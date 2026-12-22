import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import {
  classifyRecoveryFailure,
  countFailedChunks,
  findLatestPartialJobId,
  formatMissingRanges,
  formatQueueTimestamp,
  hasDurableLocalRecoveryIndicator,
  hasUnconsumedRecoverySidecar,
  isAwaitingConfirmationStatus,
  isPartialOfflineResult,
  isPartialStatus,
  isWholeJobRedoRequired,
  jobHasLocalRecovery,
  parseMissingRanges,
  recoveryFailureMessageKey,
  resolveLocalRecoveryJobId,
  selectDetailRecoveryJob,
  selectPendingRecoveryJobs,
} from '../src/lib/retranscriptionQueue.ts'
import { useRetranscriptionStore } from '../src/stores/retranscriptionStore.ts'
import { HISTORY_MESSAGES } from '../src/i18n/areas/history.ts'
import { SETTINGS_MESSAGES } from '../src/i18n/areas/settings.ts'
import { RECORDER_MESSAGES } from '../src/i18n/areas/recorder.ts'

test('missing ranges format as readable time ranges and tolerate missing/invalid fields', () => {
  assert.equal(formatQueueTimestamp(0), '0:00')
  assert.equal(formatQueueTimestamp(65_000), '1:05')
  assert.equal(formatQueueTimestamp(3_665_000), '1:01:05')
  assert.equal(
    formatMissingRanges([
      { start_ms: 1000, end_ms: 65_000 },
      { start_ms: 90_000, end_ms: 125_000 },
    ]),
    '0:01–1:05, 1:30–2:05'
  )
  assert.equal(formatMissingRanges(null), '')
  assert.equal(formatMissingRanges([{ start_ms: 'x', end_ms: 1 }]), '')
  assert.equal(formatMissingRanges([{ start_ms: 65_000, end_ms: 1000 }]), '0:01–1:05')
})

test('failed chunk count accepts an index array or a numeric count', () => {
  assert.equal(countFailedChunks([1, 3, 5]), 3)
  assert.equal(countFailedChunks(4), 4)
  assert.equal(countFailedChunks('2'), 2)
  assert.equal(countFailedChunks(null), 0)
  assert.equal(countFailedChunks('nope'), 0)
})

test('new queue statuses are detected without treating them as pending/running', () => {
  assert.equal(isAwaitingConfirmationStatus('awaiting_confirmation'), true)
  assert.equal(isPartialStatus('partial'), true)
  assert.equal(isAwaitingConfirmationStatus('pending'), false)
  assert.equal(isPartialStatus('completed'), false)
})

test('partial-result details parse JSON-or-array missing ranges and detect partial status', () => {
  assert.deepEqual(parseMissingRanges('[{"start_ms":1000,"end_ms":2000}]'), [
    { start_ms: 1000, end_ms: 2000 },
  ])
  assert.deepEqual(parseMissingRanges([{ start_ms: 0, end_ms: 500 }]), [{ start_ms: 0, end_ms: 500 }])
  assert.deepEqual(parseMissingRanges('not json'), [])
  assert.deepEqual(parseMissingRanges(null), [])
  assert.deepEqual(parseMissingRanges([{ start_ms: 'bad', end_ms: 1 }]), [])
  assert.equal(isPartialOfflineResult({ offline_result_status: 'partial' }), true)
  assert.equal(isPartialOfflineResult({ offline_result_status: 'partial_preserved' }), true)
  assert.equal(isPartialOfflineResult({ offline_partial_path: '/tmp/partial.json' }), true)
  assert.equal(isPartialOfflineResult({ offline_result_status: 'complete', offline_partial_path: '  ' }), false)
  assert.equal(isPartialOfflineResult({}), false)
})

test('detail local recovery picks only jobs carrying a durable recovery sidecar indicator', () => {
  const jobs = [
    {
      id: 'old', recording_id: 'r1', status: 'failed', result_status: 'recoverable',
      partial_result_path: '/tmp/old.json', created_at: '2026-01-01', updated_at: '2026-01-01',
    },
    {
      id: 'new', recording_id: 'r1', status: 'partial', result_status: 'recoverable',
      partial_result_path: '/tmp/new.json', created_at: '2026-01-02', updated_at: '2026-01-03',
    },
    {
      id: 'other', recording_id: 'r2', status: 'failed', result_status: 'recoverable',
      partial_result_path: '/tmp/other.json', updated_at: '2026-01-04',
    },
    { id: 'complete', recording_id: 'r1', status: 'completed', updated_at: '2025-12-31' },
  ]
  assert.equal(findLatestPartialJobId(jobs, 'r1'), 'new')
  assert.equal(findLatestPartialJobId(jobs, 'r3'), null)
  assert.equal(
    findLatestPartialJobId(
      [{ id: 'path-only', recording_id: 'r1', status: 'completed', partial_result_path: '/tmp/p.json' }],
      'r1'
    ),
    null
  )
  assert.equal(
    findLatestPartialJobId(
      [{
        id: 'path-only-recoverable',
        recording_id: 'r1',
        status: 'completed',
        result_status: 'recoverable',
        partial_result_path: '/tmp/p.json',
      }],
      'r1'
    ),
    null
  )
  // A partial job whose canonical files were written successfully, an awaiting
  // task, or a plain failed task has no sidecar and must not offer local recovery.
  assert.equal(
    findLatestPartialJobId(
      [
        { id: 'p', recording_id: 'r1', status: 'partial', updated_at: '2026-01-01' },
        { id: 'f', recording_id: 'r1', status: 'failed', updated_at: '2026-01-02' },
        { id: 'a', recording_id: 'r1', status: 'awaiting_confirmation', updated_at: '2026-01-03' },
      ],
      'r1'
    ),
    null
  )
})

test('a newer completed draft supersedes an older recoverable job (ui.mjs regression)', () => {
  const jobs = [
    {
      id: 'job-full',
      recording_id: 'rec-full',
      status: 'failed',
      result_status: 'recoverable',
      partial_result_path: 'partial_recovery/job-full.json',
      updated_at: '2026-12-19T10:00:00Z',
    },
    {
      id: 'job-new',
      recording_id: 'rec-full',
      status: 'completed',
      result_status: 'complete',
      updated_at: '2026-12-19T11:00:00Z',
    },
  ]
  assert.equal(findLatestPartialJobId(jobs, 'rec-full'), null)
  // If the newest job is the recoverable one, it is returned.
  assert.equal(findLatestPartialJobId([jobs[0]], 'rec-full'), 'job-full')
  // created_at is used when updated_at is absent; newest still wins.
  assert.equal(
    findLatestPartialJobId(
      [
        {
          id: 'old-created',
          recording_id: 'rec-created',
          status: 'failed',
          result_status: 'recoverable',
          partial_result_path: 'partial_recovery/old.json',
          created_at: '2026-01-01T00:00:00Z',
        },
        { id: 'new-created', recording_id: 'rec-created', status: 'completed', created_at: '2026-02-01T00:00:00Z' },
      ],
      'rec-created'
    ),
    null
  )
  // Defensive sidecar-path recognition: pending partial sidecar is visible
  // even when an older backend still says result_status='partial'.
  assert.equal(
    jobHasLocalRecovery({
      id: 'job-p',
      status: 'partial',
      result_status: 'partial',
      partial_result_path: 'partial_recovery/job-p.json',
    }),
    true
  )
})

test('review-3 ui3: pending recovery across all recordings is visible; old owner does not hide newer B', () => {
  const A = {
    id: 'A',
    recording_id: 'r',
    status: 'completed',
    updated_at: '2026-12-19T09:00:00Z',
  }
  const B = {
    id: 'B',
    recording_id: 'r',
    status: 'failed',
    updated_at: '2026-12-19T10:00:00Z',
    result_status: 'recoverable',
    partial_result_path: '/tmp/partial_recovery/B.json',
  }
  const C = {
    id: 'C',
    recording_id: 'other',
    status: 'failed',
    updated_at: '2026-12-19T11:00:00Z',
    result_status: 'recoverable',
    partial_result_path: 'partial_recovery/C.json',
  }
  const jobs = [A, B, C]

  // The official owner is still old A, but newer B must be selectable.
  assert.equal(resolveLocalRecoveryJobId(jobs, 'r', 'A'), 'B')
  assert.equal(resolveLocalRecoveryJobId(jobs, 'r', null), 'B')
  assert.equal(selectDetailRecoveryJob(jobs, 'r')?.id, 'B')
  // Unrelated C is ignored when resolving r, and visible via its own recording.
  assert.equal(selectDetailRecoveryJob(jobs, 'other')?.id, 'C')
  // QueueBar must expose every pending recovery entry across all recordings.
  assert.deepEqual(selectPendingRecoveryJobs(jobs).map((job) => job.id), ['B', 'C'])

  // Canonical display-only partial is NOT a pending recovery entry.
  const canonical = [
    {
      id: 'P',
      recording_id: 'r',
      status: 'partial',
      result_status: 'partial',
      partial_result_path: 'transcripts_offline.partial.json',
      updated_at: '2026-12-19T12:00:00Z',
    },
  ]
  assert.equal(selectDetailRecoveryJob(canonical, 'r'), null)
  assert.deepEqual(selectPendingRecoveryJobs(canonical), [])

  // A newer completed draft still prevents an older recoverable A from showing.
  const newerCompleted = { ...A, id: 'new', updated_at: '2026-12-19T13:00:00Z' }
  assert.equal(resolveLocalRecoveryJobId([B, newerCompleted], 'r', 'B'), null)
})

test('only partial/failed jobs with a durable sidecar indicator offer local recovery', () => {
  assert.equal(jobHasLocalRecovery({ id: 'p', status: 'partial' }), false)
  assert.equal(jobHasLocalRecovery({ id: 'a', status: 'awaiting_confirmation' }), false)
  assert.equal(jobHasLocalRecovery({ id: 'p0', status: 'partial', result_status: 'partial' }), false)
  // Canonical display-only partial: path exists but is not an unconsumed
  // partial_recovery sidecar, so no local-recovery button.
  assert.equal(
    jobHasLocalRecovery({
      id: 'p-display',
      status: 'partial',
      result_status: 'partial',
      partial_result_path: '/data/rec/transcripts_offline.partial.json',
    }),
    false
  )
  // Defensive path-segment fallback accepts actual partial_recovery files
  // (including Windows separators), only for partial/failed jobs.
  assert.equal(
    jobHasLocalRecovery({
      id: 'p-sidecar',
      status: 'partial',
      result_status: 'partial',
      partial_result_path: '/checkpoints/partial_recovery/job-p.json',
    }),
    true
  )
  assert.equal(
    jobHasLocalRecovery({
      id: 'p-win',
      status: 'failed',
      result_status: 'partial',
      partial_result_path: 'C:\\checkpoints\\partial_recovery\\job-p.json',
    }),
    true
  )
  assert.equal(
    hasUnconsumedRecoverySidecar({
      id: 'awaiting-with-path',
      status: 'awaiting_confirmation',
      result_status: 'recoverable',
      partial_result_path: 'partial_recovery/job.json',
    }),
    false
  )
  assert.equal(jobHasLocalRecovery({ id: 'f0', status: 'failed' }), false)
  assert.equal(jobHasLocalRecovery({ id: 'f1', status: 'failed', result_status: 'failed', partial_result_path: '/tmp/recovery.json' }), false)
  assert.equal(jobHasLocalRecovery({ id: 'f2', status: 'failed', result_status: 'recoverable' }), false)
  assert.equal(
    jobHasLocalRecovery({
      id: 'f3',
      status: 'failed',
      result_status: 'recoverable',
      partial_result_path: '/tmp/recovery.json',
    }),
    true
  )
  // The recoverable+path pair works for partial as well as failed, but never
  // for an already completed/cancelled or active job.
  assert.equal(
    jobHasLocalRecovery({
      id: 'partial-recoverable',
      status: 'partial',
      result_status: 'recoverable',
      partial_result_path: '/tmp/recovery.json',
    }),
    true
  )
  assert.equal(
    jobHasLocalRecovery({
      id: 'completed-with-stale-path',
      status: 'completed',
      result_status: 'recoverable',
      partial_result_path: '/tmp/recovery.json',
    }),
    false
  )
  assert.equal(hasDurableLocalRecoveryIndicator({ id: 'x', status: 'completed' }), false)

  // Non-recoverable failed jobs must not be picked for detail local recovery.
  assert.equal(
    findLatestPartialJobId(
      [
        { id: 'plain-failed', recording_id: 'r1', status: 'failed', updated_at: '2026-02-01' },
        {
          id: 'recoverable-failed',
          recording_id: 'r1',
          status: 'failed',
          result_status: 'recoverable',
          partial_result_path: '/tmp/recovery.json',
          updated_at: '2026-02-02',
        },
      ],
      'r1'
    ),
    'recoverable-failed'
  )
  assert.equal(
    findLatestPartialJobId(
      [{ id: 'plain-failed', recording_id: 'r1', status: 'failed', updated_at: '2026-02-01' }],
      'r1'
    ),
    null
  )
})

test('recovery conflict stays recoverable; stale and whole-job-required codes classify', () => {
  assert.equal(classifyRecoveryFailure('recovery_conflict: official draft changed'), 'conflict')
  assert.equal(
    recoveryFailureMessageKey('recovery_conflict: official draft changed'),
    'histQueueRecoveryConflictError'
  )
  assert.equal(classifyRecoveryFailure(new Error('recovery_stale: applied output changed')), 'stale')
  assert.equal(recoveryFailureMessageKey('recovery_job_not_recoverable'), 'histQueueRecoveryStaleError')
  assert.equal(isWholeJobRedoRequired('whole_job_redo_required'), true)
  assert.equal(isWholeJobRedoRequired('something else'), false)
})

test('queue recovery/abandon notification bumps history refresh tick and reloads the recording', () => {
  useRetranscriptionStore.getState().conclude()
  const before = useRetranscriptionStore.getState().completionTick
  useRetranscriptionStore.getState().notifyQueueChanged('rec-recovered')
  const state = useRetranscriptionStore.getState()
  assert.equal(state.completionTick, before + 1)
  assert.equal(state.lastResult?.meetingId, 'rec-recovered')
})

function seedAttempt(meetingId = 'meeting-1') {
  const store = useRetranscriptionStore.getState()
  store.conclude()
  store.start(meetingId, 'remote', 'Remote')
  store.setProgress({
    meeting_id: meetingId,
    stage: 'transcribing',
    progress_percentage: 40,
    message: 'in progress',
  })
}

test('partial terminal result resets the attempt but is flagged partial, not complete', () => {
  useRetranscriptionStore.getState().conclude()
  seedAttempt('meeting-1')
  const before = useRetranscriptionStore.getState().completionTick

  useRetranscriptionStore.getState().partialComplete({
    meeting_id: 'meeting-1',
    segments_count: 7,
    duration_seconds: 120,
    language: 'zh',
    elapsed_seconds: 9,
    warnings: ['2 chunks failed'],
    partial: true,
    failed_chunks: [2, 4],
    missing_ranges: [{ start_ms: 30_000, end_ms: 45_000 }],
    partial_result_path: '/tmp/partial.json',
  })

  const state = useRetranscriptionStore.getState()
  assert.equal(state.meetingId, null)
  assert.equal(state.progress, null)
  assert.equal(state.partials.length, 0)
  assert.equal(state.stopping, false)
  assert.equal(state.paused, false)
  assert.equal(state.completionTick, before + 1)
  assert.equal(state.lastResult?.meetingId, 'meeting-1')
  assert.equal(state.lastResult?.segmentsCount, 7)
  assert.equal(state.lastResult?.partial, true)
  assert.deepEqual(state.lastResult?.warnings, ['2 chunks failed'])
})

test('another queue job partial result refreshes without clearing the active attempt', () => {
  useRetranscriptionStore.getState().conclude()
  seedAttempt('meeting-1')
  useRetranscriptionStore.getState().partialComplete({
    meeting_id: 'meeting-2',
    segments_count: 3,
    duration_seconds: 30,
    partial: true,
  })
  const state = useRetranscriptionStore.getState()
  assert.equal(state.meetingId, 'meeting-1')
  assert.equal(state.progress, 40)
  assert.equal(state.lastResult?.meetingId, 'meeting-2')
  assert.equal(state.lastResult?.partial, true)
  useRetranscriptionStore.getState().conclude()
})

test('partial event uses the partial path and warning toast, never the completion path', () => {
  const source = readFileSync(
    new URL('../src/hooks/useRetranscriptionEvents.ts', import.meta.url),
    'utf8'
  )
  assert.match(source, /onRetranscriptionPartialComplete\(/)
  assert.match(source, /onRetranscriptionPartialComplete\(\(r\) => \{\s*useRetranscriptionStore\.getState\(\)\.partialComplete\(r\)/)
  assert.match(source, /toast\.warning\(t\.histRetranscribePartialDone/)
  assert.match(source, /histQueuePartialMissing/)
  // `finish` stays exclusively in the unchanged complete handler.
  const finishCalls = source.match(/\.finish\(/g) ?? []
  assert.equal(finishCalls.length, 1)
})

test('confirm IPC only sends allowDuplicateCharge (and whole-job flag) from explicit UI actions', () => {
  const ipc = readFileSync(new URL('../src/services/ipc.ts', import.meta.url), 'utf8')
  assert.match(ipc, /export async function confirmRetranscriptionJob\(/)
  assert.match(ipc, /allowDuplicateCharge: true/)
  assert.match(ipc, /allowWholeJobRedo === true \? \{ allowWholeJobRedo: true \}/)
  assert.match(ipc, /invoke\('retry_failed_retranscription_job', \{ jobId \}\)/)
  assert.match(ipc, /invoke<AbandonRecoveryResult>\('abandon_retranscription_recovery', \{ jobId \}\)/)
  assert.match(ipc, /listen<RetranscriptionPartialComplete>\('retranscription-partial-complete'/)

  // No other file may auto-pass allowDuplicateCharge or call confirm on a timer.
  const queueBar = readFileSync(
    new URL('../src/components/history/RetranscriptionQueueBar.tsx', import.meta.url),
    'utf8'
  )
  assert.match(queueBar, /onClick=\{\(\) => void confirmAwaiting\(job\.id\)\}/)
  assert.match(queueBar, /onClick=\{\(\) => void retryPartial\(job\.id\)\}/)
  assert.doesNotMatch(queueBar, /allowDuplicateCharge/)
  assert.doesNotMatch(queueBar, /setInterval|setTimeout/)
  // The awaiting-confirmation copy warns about duplicate charge before the button.
  assert.match(queueBar, /histQueueAwaitingWarning/)
  assert.match(queueBar, /histQueueConfirmAwaiting/)
  // Mixed-expiry confirmation scopes: whole_job requires a second explicit
  // confirmation before allowWholeJobRedo:true is sent.
  assert.match(queueBar, /job\.redo_scope === 'whole_job'/)
  assert.match(queueBar, /window\.confirm\(t\.histQueueResultExpiredWholeJobWarning\)/)
  assert.match(queueBar, /confirmRetranscriptionJob\(jobId, \{ allowWholeJobRedo: true \}\)/)
  assert.match(queueBar, /isWholeJobRedoRequired\(e\)/)
  assert.match(queueBar, /histQueueResultExpiredSafeWarning/)
  assert.match(queueBar, /histQueueConfirmWholeJobRedo/)
})

test('pending recovery list exposes per-item recovery and confirmed abandon; canonical partial stays retry/discard', () => {
  const ipc = readFileSync(new URL('../src/services/ipc.ts', import.meta.url), 'utf8')
  assert.match(ipc, /invoke\('recover_retranscription_outputs_locally', \{ jobId \}\)/)
  assert.match(ipc, /invoke<AbandonRecoveryResult>\('abandon_retranscription_recovery', \{ jobId \}\)/)

  const queueBar = readFileSync(
    new URL('../src/components/history/RetranscriptionQueueBar.tsx', import.meta.url),
    'utf8'
  )
  assert.match(queueBar, /selectPendingRecoveryJobs\(jobs\)/)
  assert.match(queueBar, /pendingRecovery\.map\(\(job\) =>/)
  assert.match(queueBar, /onClick=\{\(\) => void abandonRecovery\(job\.id\)\}/)
  assert.match(queueBar, /window\.confirm\(t\.histQueueAbandonRecoveryConfirm\)/)
  assert.match(queueBar, /abandonRecoveryJob\(jobId\)/)
  assert.match(queueBar, /histQueueAbandonRecovery/)
  assert.match(queueBar, /histQueueRecoveryTitle/)
  assert.match(queueBar, /histQueueRecoveryPartialLabel/)
  assert.match(queueBar, /histQueueRecoveryFailedLabel/)
  assert.match(queueBar, /onClick=\{\(\) => void recoverPartialLocally\(job\.id\)\}/)
  assert.match(queueBar, /recoverRetranscriptionOutputsLocally\(jobId\)/)
  assert.match(queueBar, /histQueueRecoverLocally/)
  assert.match(queueBar, /getRetranscriptionQueue\(\)/)
  assert.match(queueBar, /await refreshQueue\(\)/)
  assert.match(queueBar, /histQueueAwaitingResultExpiredWarning/)
  assert.match(queueBar, /case 'result_expired'/)
  assert.match(queueBar, /recoveryFailureMessageKey\(e\)/)
  assert.match(queueBar, /notifyQueueChanged/)
  assert.match(queueBar, /await abandonRecoveryJob\(jobId\)/)
  // The old unconditional partial-row local-recovery button is gone.
  assert.doesNotMatch(queueBar, /jobHasLocalRecovery\(job\) && \(/)
  assert.match(queueBar, /pending > 0 \|\| awaiting\.length > 0 \|\| partial\.length > 0/)
})

test('recording detail distinguishes partial offline results and recovers locally by job id', () => {
  const detail = readFileSync(
    new URL('../src/components/history/RecordingDetail.tsx', import.meta.url),
    'utf8'
  )
  assert.match(detail, /isPartialOfflineResult\(details\)/)
  assert.match(detail, /parseMissingRanges\(details\.offline_missing_ranges\)/)
  assert.match(detail, /histOfflinePartialTitle/)
  assert.match(detail, /histOfflinePartialBody/)
  assert.match(detail, /histOfflinePartialOldPreserved/)
  assert.match(detail, /getRetranscriptionQueue\(\)/)
  assert.match(detail, /selectDetailRecoveryJob\(jobs, details\.id\)\?\.id \?\? null/)
  assert.match(detail, /recoveryFailureMessageKey\(e\)/)
  assert.match(detail, /recoverRetranscriptionOutputsLocally\(partialJobId\)/)
  assert.match(detail, /onClick=\{\(\) => void handleRecoverPartial\(\)\}/)
  assert.match(detail, /\{partialJobId && \(/)
  assert.match(detail, /histOfflineRecoveryTitle/)
  assert.match(detail, /histOfflineRecoveryBody/)
  assert.match(detail, /!offlinePartial && partialJobId/)
  assert.match(detail, /recoveryRefreshTick/)

  const types = readFileSync(new URL('../src/types/index.ts', import.meta.url), 'utf8')
  assert.match(types, /offline_result_status\?: 'complete' \| 'partial' \| 'partial_preserved' \| string \| null/)
  assert.match(types, /offline_missing_ranges\?: RetranscriptionMissingRange\[\] \| null/)
  assert.match(types, /offline_partial_path\?: string \| null/)
  assert.match(types, /has_preserved_complete_draft\?: boolean/)
  assert.equal((types.match(/offline_result_job_id\?: string \| null/g) ?? []).length, 2)
})

test('new i18n copy exists in all five languages', () => {
  const keys = [
    'histRetranscribePartialDone',
    'histQueueAwaitingConfirmation',
    'histQueueAwaitingTitle',
    'histQueueAwaitingWarning',
    'histQueueConfirmAwaiting',
    'histQueueAwaitingConfirmed',
    'histQueuePartialTitle',
    'histQueuePartialMissing',
    'histQueuePartialNoRanges',
    'histQueuePartialFailedChunks',
    'histQueueRetryFailed',
    'histQueueRetryStarted',
    'histQueueDiscardParked',
    'histQueueRecoverLocally',
    'histQueueLocalRecoveryDone',
    'histOfflinePartialTitle',
    'histOfflinePartialBody',
    'histOfflinePartialOldPreserved',
    'histOfflineRecoveryTitle',
    'histOfflineRecoveryBody',
    'histQueuePauseLegacyUnknownBilling',
    'histQueuePauseAccountMismatch',
    'histQueuePauseAudioMismatch',
    'histQueuePauseModelMismatch',
    'histQueuePauseLanguageMismatch',
    'histQueuePauseSlicingVersionMismatch',
    'histQueuePauseCheckpointCorrupt',
    'histQueuePauseCheckpointMissing',
    'histQueuePauseCheckpointVersionMismatch',
    'histQueuePauseCheckpointStale',
    'histQueuePauseServiceMismatch',
    'histQueuePauseResultExpired',
    'histQueuePauseOther',
    'histQueueAwaitingResultExpiredWarning',
    'histQueueRecoveryTitle',
    'histQueueRecoveryPartialLabel',
    'histQueueRecoveryFailedLabel',
    'histQueueAbandonRecovery',
    'histQueueAbandonRecoveryConfirm',
    'histQueueAbandonRecoveryDone',
    'histQueueRecoveryConflictError',
    'histQueueRecoveryStaleError',
    'histQueueRecoveryGenericError',
    'histQueueResultExpiredSafeWarning',
    'histQueueResultExpiredWholeJobWarning',
    'histQueueWholeJobRedoRequired',
    'histQueueConfirmWholeJobRedo',
    'setUpdBlocked',
    'setUpdOwnerLost',
    'recUpdateInProgress',
  ]
  const languages = ['en', 'zh', 'zh-Hant', 'ko', 'ja']
  for (const lang of languages) {
    const messages = {
      ...HISTORY_MESSAGES[lang],
      ...SETTINGS_MESSAGES[lang],
      ...RECORDER_MESSAGES[lang],
    }
    for (const key of keys) {
      assert.equal(typeof messages[key], 'string', `${lang} missing ${key}`)
      assert.ok(messages[key].trim().length > 0, `${lang} ${key} is empty`)
    }
  }
})
