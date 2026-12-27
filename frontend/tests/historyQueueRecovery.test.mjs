import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import {
  STARTUP_RECOVERY_POLL_MS,
  StartupRecoveryMonitor,
  classifyQueueActionError,
  formatEnqueueSkipReasons,
  inspectSingleRetranscriptionStart,
  normalizeStartupRecoveryStatus,
  queueActionErrorMessageKey,
  shouldRefreshStartupRecovery,
  startupRecoveryProgressText,
  startupRecoveryView,
  summarizeEnqueueResult,
} from '../src/lib/retranscriptionQueue.ts'
import { useRetranscriptionStore } from '../src/stores/retranscriptionStore.ts'
import { HISTORY_MESSAGES } from '../src/i18n/areas/history.ts'

const LANGUAGES = ['en', 'zh', 'zh-Hant', 'ko', 'ja']

const NEW_I18N_KEYS = [
  'histStartupRecoveryChecking',
  'histStartupRecoveryProgress',
  'histStartupRecoveryFailedCount',
  'histStartupRecoveryFailed',
  'histStartupRecoveryHealthyHint',
  'histStartupRecoveryRetry',
  'histQueueErrorNotReady',
  'histQueueErrorQueueFailed',
  'histQueueErrorIsolated',
  'histQueueErrorBusy',
  'histQueueErrorClaimed',
  'histQueueActionFailed',
  'histQueueEnqueueFailed',
  'histRetranscribeNotQueued',
  'histRetranscribeAlreadyQueued',
  'histQueueSkipReasonsLabel',
  'histQueueSkipReasonNotReady',
  'histQueueSkipReasonFailed',
  'histQueueSkipReasonIsolated',
  'histQueueSkipReasonBusy',
  'histQueueSkipReasonClaimed',
  'histQueueSkipReasonMissingAudio',
  'histQueueSkipReasonOther',
]

const CODE_TO_KEY = {
  queue_not_ready: 'histQueueErrorNotReady',
  queue_failed: 'histQueueErrorQueueFailed',
  recording_isolated: 'histQueueErrorIsolated',
  recording_busy: 'histQueueErrorBusy',
  recording_claimed: 'histQueueErrorClaimed',
}

function deferred() {
  let resolve
  let reject
  const promise = new Promise((res, rej) => {
    resolve = res
    reject = rej
  })
  return { promise, resolve, reject }
}

async function flushMicrotasks(times = 6) {
  for (let i = 0; i < times; i += 1) await Promise.resolve()
}

function createFakeTimers() {
  let nextId = 1
  const timers = new Map()
  return {
    timers,
    setTimer: (fn, ms) => {
      const id = nextId++
      timers.set(id, { fn, ms })
      return id
    },
    clearTimer: (id) => {
      timers.delete(id)
    },
    async fireAll() {
      const batch = [...timers.values()]
      timers.clear()
      for (const t of batch) t.fn()
      await flushMicrotasks()
    },
  }
}

test('new recovery/error i18n keys exist in all five languages with required placeholders', () => {
  const placeholders = {
    histStartupRecoveryProgress: ['{completed}', '{pending}'],
    histStartupRecoveryFailedCount: ['{n}'],
    histQueueSkipReasonsLabel: ['{reasons}'],
    histQueueSkipReasonNotReady: ['{n}'],
    histQueueSkipReasonFailed: ['{n}'],
    histQueueSkipReasonIsolated: ['{n}'],
    histQueueSkipReasonBusy: ['{n}'],
    histQueueSkipReasonClaimed: ['{n}'],
    histQueueSkipReasonMissingAudio: ['{n}'],
    histQueueSkipReasonOther: ['{n}'],
  }
  for (const lang of LANGUAGES) {
    const messages = HISTORY_MESSAGES[lang]
    for (const key of NEW_I18N_KEYS) {
      assert.equal(typeof messages[key], 'string', `${lang} missing ${key}`)
      assert.ok(messages[key].trim().length > 0, `${lang} ${key} is empty`)
      for (const ph of placeholders[key] ?? []) {
        assert.ok(messages[key].includes(ph), `${lang} ${key} missing placeholder ${ph}`)
      }
    }
  }
  // Compact English copy stays free of verbose boilerplate.
  assert.ok(HISTORY_MESSAGES.en.histStartupRecoveryProgress.length < 50)
  assert.equal(HISTORY_MESSAGES.en.histStartupRecoveryRetry, 'Retry')
})

test('startup recovery status normalizes defensively and never shows idle before ready', () => {
  assert.equal(normalizeStartupRecoveryStatus(null), null)
  assert.equal(normalizeStartupRecoveryStatus('ready'), null)
  assert.equal(normalizeStartupRecoveryStatus({}), null)
  assert.equal(normalizeStartupRecoveryStatus({ phase: 'idle' }), null)
  assert.deepEqual(
    normalizeStartupRecoveryStatus({ phase: 'recovering', pending: 2.8, failed: -4, completed: '3' }),
    { phase: 'recovering', pending: 2, failed: 0, completed: 3 }
  )

  // Before the first status IPC resolves, status is null and must render checking, not idle.
  const initial = startupRecoveryView(null)
  assert.equal(initial.phase, 'checking')
  assert.equal(initial.showIdle, false)

  assert.equal(startupRecoveryView({ phase: 'checking', pending: 0, failed: 0, completed: 0 }).showIdle, false)
  const recovering = startupRecoveryView({ phase: 'recovering', pending: 2, failed: 0, completed: 1 })
  assert.equal(recovering.showIdle, false)
  assert.equal(recovering.showHealthyHint, true)
  const failed = startupRecoveryView({ phase: 'failed', pending: 1, failed: 1, completed: 0 })
  assert.equal(failed.showIdle, false)
  assert.equal(failed.canRetry, true)
  assert.equal(startupRecoveryView({ phase: 'failed', pending: 1, failed: 1, completed: 0 }, true).canRetry, false)
  assert.equal(startupRecoveryView({ phase: 'ready', pending: 0, failed: 0, completed: 3 }).showIdle, true)

  const labels = {
    progress: HISTORY_MESSAGES.en.histStartupRecoveryProgress,
    failedCount: HISTORY_MESSAGES.en.histStartupRecoveryFailedCount,
  }
  assert.equal(
    startupRecoveryProgressText({ completed: 2, pending: 3, failed: 0 }, labels),
    'Recovering: 2 done, 3 pending'
  )
  assert.equal(
    startupRecoveryProgressText({ completed: 2, pending: 3, failed: 1 }, labels),
    'Recovering: 2 done, 3 pending · 1 failed'
  )
})

test('all five backend codes map across string/Error/object shapes without leaking private text', () => {
  for (const [code, expectedKey] of Object.entries(CODE_TO_KEY)) {
    const leaky = `/Users/alice/SecretMeeting-张三/${code}.wav`
    const samples = [
      code,
      `Error: ${code}: failed at ${leaky}`,
      `{"code":"${code}","message":"${leaky}"}`,
      { code, message: leaky },
      { reason: code, folder_path: '/Users/alice' },
      { error: { code, message: leaky } },
    ]
    const errWithCode = new Error(leaky)
    errWithCode.code = code
    samples.push(errWithCode)

    for (const sample of samples) {
      assert.equal(classifyQueueActionError(sample), code)
      assert.equal(queueActionErrorMessageKey(sample, 'histDeleteFailed'), expectedKey)
      for (const lang of LANGUAGES) {
        const text = HISTORY_MESSAGES[lang][queueActionErrorMessageKey(sample, 'histDeleteFailed')]
        assert.ok(text.length > 0)
        assert.ok(!text.includes('alice') && !text.includes('SecretMeeting') && !text.includes('.wav'))
        assert.ok(!text.includes('/Users/') && !text.includes('/home/') && !text.includes('张三'))
        assert.ok(!text.includes(code), `${lang} message should be human copy, not raw code ${code}`)
      }
    }
  }

  // Unknown codes/errors fall back to safe caller copy, never raw error text.
  const unknown = 'network timeout at https://internal.example.com/private/recording-xyz'
  assert.equal(classifyQueueActionError(unknown), null)
  assert.equal(queueActionErrorMessageKey(unknown, 'histDeleteFailed'), 'histDeleteFailed')
  assert.equal(classifyQueueActionError('myqueue_not_ready_suffix'), null)
  assert.equal(shouldRefreshStartupRecovery('queue_not_ready'), true)
  assert.equal(shouldRefreshStartupRecovery({ code: 'queue_failed' }), true)
  assert.equal(shouldRefreshStartupRecovery('recording_busy'), false)
  assert.equal(shouldRefreshStartupRecovery(unknown), false)
})

test('single retranscribe start inspection requires a non-empty job_id and detects dedup', () => {
  assert.deepEqual(inspectSingleRetranscriptionStart({ job_id: 'job-1', message: 'ok' }), {
    jobId: 'job-1',
    code: null,
    alreadyQueued: false,
  })
  assert.equal(inspectSingleRetranscriptionStart({ job_id: '  job-2 ' }).jobId, 'job-2')
  for (const empty of ['', '   ', null, undefined]) {
    assert.equal(inspectSingleRetranscriptionStart({ job_id: empty }).jobId, null)
  }
  assert.equal(inspectSingleRetranscriptionStart({}).jobId, null)

  const isolated = inspectSingleRetranscriptionStart({
    job_id: null,
    reason: 'recording_isolated',
    message: '/Users/alice/private.wav is isolated',
  })
  assert.equal(isolated.jobId, null)
  assert.equal(isolated.code, 'recording_isolated')
  assert.equal(queueActionErrorMessageKey(isolated.code, 'histRetranscribeNotQueued'), 'histQueueErrorIsolated')

  const busyFromMessage = inspectSingleRetranscriptionStart({
    job_id: '',
    message: 'archive busy: recording_busy for /Users/alice/private.wav',
  })
  assert.equal(busyFromMessage.jobId, null)
  assert.equal(busyFromMessage.code, 'recording_busy')

  const unknownSkip = inspectSingleRetranscriptionStart({ job_id: null, reason: 'secret_internal_folder_name' })
  assert.equal(unknownSkip.jobId, null)
  assert.equal(unknownSkip.code, null)
  const fallbackText = HISTORY_MESSAGES.en[queueActionErrorMessageKey(unknownSkip.code, 'histRetranscribeNotQueued')]
  assert.ok(!fallbackText.includes('secret_internal_folder_name'))

  // Dedup with an existing job id still reports queued/tracking plus guidance.
  const dedup = inspectSingleRetranscriptionStart({ job_id: 'existing-job', deduplicated: true })
  assert.equal(dedup.jobId, 'existing-job')
  assert.equal(dedup.alreadyQueued, true)
  const claimedNoJob = inspectSingleRetranscriptionStart({ job_id: null, code: 'recording_claimed' })
  assert.equal(claimedNoJob.alreadyQueued, true)
  assert.equal(queueActionErrorMessageKey(claimedNoJob.code, 'histRetranscribeNotQueued'), 'histQueueErrorClaimed')
})

test('batch enqueue summary handles legacy counts, per-item results, and skip reasons safely', () => {
  assert.deepEqual(summarizeEnqueueResult(4), { enqueued: 4, skipped: 0, reasons: {} })
  assert.deepEqual(summarizeEnqueueResult({ enqueued: 2, skipped: 3 }), {
    enqueued: 2,
    skipped: 3,
    reasons: {},
  })

  const summary = summarizeEnqueueResult({
    enqueued: 1,
    skipped: 4,
    results: [
      { recording_id: 'r1', job_id: 'job-a' },
      { recording_id: 'r2', job_id: null, reason: 'recording_isolated', error: '/Users/alice/secret.wav' },
      { recording_id: 'r3', job_id: null, reason: 'recording_claimed' },
      { recording_id: 'r4', job_id: null, error: 'recording_busy at /Users/alice/other.wav' },
      { recording_id: 'r5', job_id: '' },
    ],
  })
  assert.equal(summary.enqueued, 1)
  assert.equal(summary.skipped, 4)
  assert.deepEqual(summary.reasons, {
    recording_isolated: 1,
    recording_claimed: 1,
    recording_busy: 1,
    other: 1,
  })
  const enReasons = formatEnqueueSkipReasons(HISTORY_MESSAGES.en, summary.reasons)
  assert.equal(enReasons, '1 recovering, 1 busy, 1 already queued, 1 unavailable')
  assert.ok(!enReasons.includes('/Users/') && !enReasons.includes('secret'))

  for (const lang of LANGUAGES) {
    const reasonsText = formatEnqueueSkipReasons(HISTORY_MESSAGES[lang], summary.reasons)
    assert.ok(reasonsText.includes('1') && reasonsText.length > 0)
    const label = HISTORY_MESSAGES[lang].histQueueSkipReasonsLabel.replace('{reasons}', reasonsText)
    assert.ok(!label.includes('{reasons}'))
  }

  // Top-level skip reason map fallback when per-item list is absent.
  const mapped = summarizeEnqueueResult({
    enqueued: 0,
    skipped: 3,
    skip_reasons: { recording_claimed: 2, queue_not_ready: 1 },
  })
  assert.equal(mapped.reasons.recording_claimed, 2)
  assert.equal(mapped.reasons.queue_not_ready, 1)

  const audioAndDedup = summarizeEnqueueResult({
    results: [
      { job_id: null, reason: 'missing_audio' },
      { job_id: null, reason: 'already_queued' },
    ],
  })
  assert.equal(audioAndDedup.skipped, 2, 'derived skipped count from item list')
  assert.equal(audioAndDedup.reasons.missing_audio, 1)
  assert.equal(audioAndDedup.reasons.recording_claimed, 1)
  assert.equal(
    formatEnqueueSkipReasons(HISTORY_MESSAGES.en, audioAndDedup.reasons),
    '1 already queued, 1 missing audio'
  )
})

test('StartupRecoveryMonitor polls at low frequency without overlap and never degrades to idle on errors', async () => {
  assert.ok(STARTUP_RECOVERY_POLL_MS >= 3000, 'status polling must be low frequency')
  const timers = createFakeTimers()
  const fetches = []
  const changes = []
  const payloads = [
    { phase: 'checking', pending: 3, failed: 0, completed: 0 },
    { phase: 'recovering', pending: 2, failed: 0, completed: 1 },
    new Error('temporary status read failure'),
    { phase: 'ready', pending: 0, failed: 0, completed: 3 },
  ]
  let fetchIndex = 0
  const monitor = new StartupRecoveryMonitor({
    fetchStatus: () => {
      fetches.push(fetchIndex)
      const item = payloads[fetchIndex++]
      return item instanceof Error ? Promise.reject(item) : Promise.resolve(item)
    },
    retry: () => Promise.resolve(),
    onChange: (status, retrying) => changes.push({ status, retrying }),
    setTimer: timers.setTimer,
    clearTimer: timers.clearTimer,
  })

  monitor.start()
  await flushMicrotasks()
  assert.equal(fetches.length, 1)
  assert.equal(timers.timers.size, 1)
  assert.deepEqual([...timers.timers.values()][0].ms, STARTUP_RECOVERY_POLL_MS)
  assert.equal(monitor.getStatus().phase, 'checking')
  assert.equal(startupRecoveryView(monitor.getStatus()).showIdle, false)

  // Fire scheduled low-frequency timer -> recovering progress, still not idle.
  await timers.fireAll()
  assert.equal(fetches.length, 2)
  assert.equal(monitor.getStatus().phase, 'recovering')
  assert.equal(monitor.getStatus().completed, 1)
  assert.equal(startupRecoveryView(monitor.getStatus()).showIdle, false)

  // Poll rejects -> keeps last known non-idle status and keeps polling.
  await timers.fireAll()
  assert.equal(fetches.length, 3)
  assert.equal(monitor.getStatus().phase, 'recovering')
  assert.equal(timers.timers.size, 1)

  // Next poll reaches ready -> idle allowed, and jobs refresh hook can observe it.
  await timers.fireAll()
  assert.equal(monitor.getStatus().phase, 'ready')
  assert.equal(startupRecoveryView(monitor.getStatus()).showIdle, true)
  assert.ok(changes.length >= 3)
  assert.equal(timers.timers.size, 0, 'clean ready state stops polling')
  assert.equal(startupRecoveryView({phase:'ready', pending:1, failed:0, completed:0}).canRetry, true)
  assert.equal(startupRecoveryView({phase:'failed', pending:0, failed:0, completed:0}).showHealthyHint, false)
  monitor.dispose()
  assert.equal(timers.timers.size, 0)
  await timers.fireAll()
  assert.equal(fetches.length, 4, 'disposed monitor must not poll again')
})

test('StartupRecoveryMonitor does not stack timer polls while a fetch is slow or failing at startup', async () => {
  const timers = createFakeTimers()
  const first = deferred()
  let calls = 0
  const monitor = new StartupRecoveryMonitor({
    fetchStatus: () => {
      calls += 1
      return calls === 1 ? first.promise : Promise.reject(new Error('still starting'))
    },
    retry: () => Promise.resolve(),
    onChange: () => {},
    setTimer: timers.setTimer,
    clearTimer: timers.clearTimer,
  })
  monitor.start()
  await flushMicrotasks()
  assert.equal(calls, 1)
  assert.equal(timers.timers.size, 0, 'no timer scheduled while fetch is still in flight')
  assert.equal(startupRecoveryView(monitor.getStatus()).showIdle, false)

  // Explicit refresh while in flight coalesces into a single follow-up poll.
  void monitor.pollNow()
  void monitor.pollNow()
  first.resolve({ phase: 'checking', pending: 1, failed: 0, completed: 0 })
  await flushMicrotasks(12)
  assert.equal(calls, 2, 'coalesced follow-up runs once, not twice')
  assert.equal(timers.timers.size, 1)

  // Subsequent poll rejection keeps last non-idle checking status and reschedules polling.
  await timers.fireAll()
  assert.equal(calls, 3)
  assert.equal(monitor.getStatus()?.phase, 'checking')
  assert.equal(startupRecoveryView(monitor.getStatus()).showIdle, false)
  assert.equal(timers.timers.size, 1)
  monitor.dispose()

  // Pure rejection before any status has ever succeeded also stays non-idle checking.
  const timersB = createFakeTimers()
  const failing = new StartupRecoveryMonitor({
    fetchStatus: () => Promise.reject(new Error('command not ready')),
    retry: () => Promise.resolve(),
    onChange: () => {},
    setTimer: timersB.setTimer,
    clearTimer: timersB.clearTimer,
  })
  failing.start()
  await flushMicrotasks()
  assert.equal(failing.getStatus(), null)
  assert.equal(startupRecoveryView(failing.getStatus()).phase, 'checking')
  assert.equal(startupRecoveryView(failing.getStatus()).showIdle, false)
  assert.equal(timersB.timers.size, 1)
  failing.dispose()
})

test('retry_startup_recovery runs without args, shows immediate non-idle checking, ignores stale responses', async () => {
  const timers = createFakeTimers()
  const retryCalls = []
  const notifications = []
  const pendingFetches = []
  const monitor = new StartupRecoveryMonitor({
    fetchStatus: () => {
      const d = deferred()
      pendingFetches.push(d)
      return d.promise
    },
    retry: (...args) => {
      retryCalls.push(args)
      return Promise.resolve()
    },
    onChange: (status, retrying) => notifications.push({ status, retrying }),
    setTimer: timers.setTimer,
    clearTimer: timers.clearTimer,
  })

  monitor.start()
  pendingFetches[0].resolve({ phase: 'failed', pending: 1, failed: 2, completed: 0 })
  await flushMicrotasks()
  assert.equal(startupRecoveryView(monitor.getStatus(), monitor.isRetrying()).canRetry, true)

  // Leave an old status poll in flight, then trigger retry.
  void monitor.pollNow()
  assert.equal(pendingFetches.length, 2)
  const retryDone = monitor.retry()
  assert.equal(retryCalls.length, 1)
  assert.deepEqual(retryCalls[0], [], 'retry_startup_recovery must be invoked with no arguments')
  assert.equal(monitor.isRetrying(), true)
  assert.equal(startupRecoveryView(monitor.getStatus(), monitor.isRetrying()).phase, 'checking')
  assert.equal(startupRecoveryView(monitor.getStatus(), monitor.isRetrying()).showIdle, false)

  // Concurrent retry click is ignored while a retry is already in flight.
  let concurrentResult = null
  void monitor.retry().then((value) => { concurrentResult = value })
  assert.equal(retryCalls.length, 1)

  await flushMicrotasks()
  assert.equal(concurrentResult, false)
  assert.equal(retryCalls.length, 1)
  assert.equal(pendingFetches.length, 3, 'post-retry poll starts immediately without waiting for interval')
  // Even if post-retry status equals the placeholder checking payload, retrying must reset in UI.
  pendingFetches[2].resolve({ phase: 'checking', pending: 0, failed: 0, completed: 0 })
  const ok = await retryDone
  assert.equal(ok, true)
  assert.equal(monitor.isRetrying(), false)
  assert.equal(notifications.at(-1).retrying, false)
  assert.equal(monitor.getStatus().phase, 'checking')

  // Follow-up poll moves to recovering; late pre-retry failure response must not overwrite it.
  void monitor.pollNow()
  await flushMicrotasks()
  pendingFetches[3].resolve({ phase: 'recovering', pending: 1, failed: 0, completed: 2 })
  await flushMicrotasks()
  assert.equal(monitor.getStatus().phase, 'recovering')

  // Late response from before retry must NOT overwrite post-retry state or clear it to idle.
  pendingFetches[1].resolve({ phase: 'failed', pending: 0, failed: 99, completed: 0 })
  await flushMicrotasks()
  assert.equal(monitor.getStatus().phase, 'recovering')
  assert.equal(monitor.getStatus().completed, 2)
  monitor.dispose()

  // Rejected retry IPC resolves false (caller toasts) and still re-reads status.
  const timers2 = createFakeTimers()
  const m2 = new StartupRecoveryMonitor({
    fetchStatus: () => Promise.resolve({ phase: 'failed', pending: 1, failed: 1, completed: 0 }),
    retry: () => Promise.reject(new Error('retry boom at /Users/alice/secret')),
    onChange: () => {},
    setTimer: timers2.setTimer,
    clearTimer: timers2.clearTimer,
  })
  m2.start()
  await flushMicrotasks()
  const ok2 = await m2.retry()
  assert.equal(ok2, false)
  assert.equal(m2.isRetrying(), false)
  assert.equal(m2.getStatus().phase, 'failed')
  m2.dispose()
  assert.equal(timers2.timers.size, 0)
})

test('retranscriptionStore conclude(id) never clears another task or post-completion state', () => {
  const store = useRetranscriptionStore.getState()
  store.conclude()

  store.start('rec-B', 'remote', 'Remote')
  store.setProgress({ meeting_id: 'rec-B', stage: 'transcribing', progress_percentage: 55, message: 'B working' })
  // Late failure for A arrives while B is active -> B state is untouched.
  useRetranscriptionStore.getState().conclude('rec-A')
  let state = useRetranscriptionStore.getState()
  assert.equal(state.meetingId, 'rec-B')
  assert.equal(state.progress, 55)
  assert.equal(state.message, 'B working')

  // Ultra-fast completion of A already cleared meetingId -> late failure conclude('rec-A') is a no-op.
  useRetranscriptionStore.getState().conclude()
  useRetranscriptionStore.getState().start('rec-A', 'remote', 'Remote')
  useRetranscriptionStore.getState().finish({
    meeting_id: 'rec-A',
    segments_count: 2,
    duration_seconds: 3,
    language: 'en',
    elapsed_seconds: 1,
    warnings: [],
  })
  assert.equal(useRetranscriptionStore.getState().meetingId, null)
  const beforeLateFailure = useRetranscriptionStore.getState()
  useRetranscriptionStore.getState().conclude('rec-A')
  assert.equal(useRetranscriptionStore.getState(), beforeLateFailure)

  // Matching id still clears, and no-arg conclude still force-resets.
  useRetranscriptionStore.getState().start('rec-A', 'remote', 'Remote')
  useRetranscriptionStore.getState().conclude('rec-A')
  assert.equal(useRetranscriptionStore.getState().meetingId, null)
  useRetranscriptionStore.getState().start('rec-C', 'remote', 'Remote')
  useRetranscriptionStore.getState().conclude()
  assert.equal(useRetranscriptionStore.getState().meetingId, null)
})

test('IPC and history UI wiring matches backend contract and privacy/race rules', () => {
  const ipc = readFileSync(new URL('../src/services/ipc.ts', import.meta.url), 'utf8')
  assert.match(ipc, /invoke<StartupRecoveryStatus>\('get_startup_recovery_status'\)/)
  assert.match(ipc, /invoke\('retry_startup_recovery'\)/)
  assert.doesNotMatch(ipc, /retry_startup_recovery',\s*\{/)

  const page = readFileSync(new URL('../src/app/history/page.tsx', import.meta.url), 'utf8')
  const retransBlock = page.slice(page.indexOf('const handleRetranscribe'), page.indexOf('const isSavingAudio'))
  const startIdx = retransBlock.indexOf('startRetrans(targetId')
  const ipcIdx = retransBlock.indexOf('await startRetranscription(')
  assert.ok(startIdx > 0 && ipcIdx > startIdx, 'status must be set before IPC to avoid fast-completion race')
  assert.match(retransBlock, /inspectSingleRetranscriptionStart\(res\)/)
  assert.match(retransBlock, /!inspection\.jobId/)
  assert.match(retransBlock, /\.conclude\(targetId\)/)
  assert.doesNotMatch(retransBlock, /\.conclude\(\)/)
  assert.doesNotMatch(retransBlock, /String\(e\)/)

  const deleteBlock = page.slice(page.indexOf('const handleDelete'), page.indexOf('const handleRetranscribe'))
  assert.match(deleteBlock, /queueActionErrorMessageKey\(e, 'histDeleteFailed'\)/)
  assert.doesNotMatch(deleteBlock, /String\(e\)/)

  const queueBar = readFileSync(
    new URL('../src/components/history/RetranscriptionQueueBar.tsx', import.meta.url),
    'utf8'
  )
  assert.doesNotMatch(queueBar, /setInterval|setTimeout/)
  assert.match(queueBar, /new StartupRecoveryMonitor\(/)
  assert.match(queueBar, /getStartupRecoveryStatus\(\)/)
  assert.match(queueBar, /retryStartupRecovery\(\)/)
  assert.match(queueBar, /startupRecoveryProgressText\(/)
  assert.match(queueBar, /handleRetryRecovery/)
  assert.equal((queueBar.match(/t\.histQueueIdle/g) ?? []).length, 1)
  assert.match(
    queueBar,
    /\{recovery\.phase !== 'ready' \? \([\s\S]*?\) : showPaused \? \([\s\S]*?\) : running \? \([\s\S]*?\) : \([\s\S]*?t\.histQueueIdle/
  )
  assert.doesNotMatch(queueBar, /\$\{failed\.error\}|title=\{failed\.error/)

  const queueDialog = readFileSync(
    new URL('../src/components/history/QueueDialog.tsx', import.meta.url),
    'utf8'
  )
  assert.match(queueDialog, /summarizeEnqueueResult\(/)
  assert.match(queueDialog, /formatEnqueueSkipReasons\(t, summary\.reasons\)/)
  assert.match(queueDialog, /queueActionErrorMessageKey\(error, 'histQueueEnqueueFailed'\)/)
  assert.doesNotMatch(queueDialog, /toast\.error\(String\(error\)\)/)

  // Healthy recordings must remain operable during recovery (buttons not gated on recovery phase).
  assert.doesNotMatch(page, /disabled=\{[^}]*recovery/i)
})
