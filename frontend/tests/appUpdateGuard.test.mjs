import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import {
  createAppUpdateGuard,
  extractUpdateOwnerToken,
  getUpdateBlockers,
  hasActiveAppWork,
  isPaidRetranscriptionJob,
  normalizeAppUpdateStatus,
  parseBlockersFromError,
} from '../src/lib/appUpdateGuard.ts'

function idleStatus(overrides = {}) {
  return {
    blocking: false,
    recording: false,
    paused: false,
    stopping: false,
    saving: false,
    recovering: false,
    paid_queue_active: false,
    update_in_progress: false,
    blockers: [],
    ...overrides,
  }
}

function harness(overrides = {}) {
  let status = idleStatus()
  let beginError = null
  let acquire = true
  const log = { begin: 0, end: 0, status: 0, legacy: 0 }
  const deps = {
    beginSession: async () => {
      log.begin++
      if (beginError) throw beginError
      if (!acquire) throw new Error('recording is active')
      // Contract: acquiring the session returns this own-lock status.
      return idleStatus({ update_in_progress: true, blocking: false, blockers: [] })
    },
    endSession: async () => {
      log.end++
    },
    getStatus: async () => {
      log.status++
      return status
    },
    legacyStatus: async () => {
      log.legacy++
      return { ...status }
    },
    isCommandUnavailable: (e) => /not found/i.test(String(e)),
    ...overrides,
  }
  return {
    deps,
    log,
    setStatus(next) {
      status = next
    },
    setBeginError(next) {
      beginError = next
      if (!next) acquire = true
    },
    setAcquire(value) {
      acquire = value
    },
  }
}

test('status blocker derivation covers recording, saving, recovery and paid queue', () => {
  assert.equal(hasActiveAppWork(normalizeAppUpdateStatus(idleStatus())), false)
  assert.deepEqual(getUpdateBlockers(normalizeAppUpdateStatus(idleStatus({ recording: true }))), ['recording'])
  assert.deepEqual(
    getUpdateBlockers(
      normalizeAppUpdateStatus(
        idleStatus({ saving: true, recovering: true, paid_queue_active: true })
      )
    ),
    ['saving', 'recovering', 'paid_queue']
  )
  assert.deepEqual(getUpdateBlockers(normalizeAppUpdateStatus(idleStatus({ paused: true }))), ['paused'])
  assert.deepEqual(getUpdateBlockers(normalizeAppUpdateStatus(idleStatus({ stopping: true }))), ['stopping'])
  // The backend's stable token for the paid queue is `paid_queue_active`.
  assert.deepEqual(
    getUpdateBlockers(
      normalizeAppUpdateStatus(
        idleStatus({ blocking: true, paid_queue_active: true, blockers: ['paid_queue_active'] })
      )
    ),
    ['paid_queue']
  )
  // A malformed/partial status must not be treated as blocking.
  assert.deepEqual(getUpdateBlockers(normalizeAppUpdateStatus(null)), [])
})

test('our own update_in_progress lock does not block the pre-install recheck', () => {
  const ownLock = normalizeAppUpdateStatus(
    idleStatus({ update_in_progress: true, blocking: true, blockers: ['update_in_progress'] })
  )
  assert.deepEqual(getUpdateBlockers(ownLock), ['update_in_progress'])
  assert.deepEqual(getUpdateBlockers(ownLock, false), [])
})

test('paid job detection only catches queued/running remote jobs', () => {
  assert.equal(isPaidRetranscriptionJob({ status: 'pending', provider: 'remote' }), true)
  assert.equal(isPaidRetranscriptionJob({ status: 'running', model: 'qwen3-asr-remote' }), true)
  assert.equal(isPaidRetranscriptionJob({ status: 'pending', provider: 'sherpaonnx', model: 'sense-voice' }), false)
  assert.equal(isPaidRetranscriptionJob({ status: 'completed', provider: 'remote' }), false)
  assert.equal(isPaidRetranscriptionJob({ status: 'pending', provider: 'x-asr' }), false)
})

test('begin acquires a session, recheck permits own lock and blocks real work', async () => {
  const h = harness()
  let changes = []
  const guard = createAppUpdateGuard({ ...h.deps, onActiveChange: (v) => changes.push(v) })
  assert.equal(guard.isActive(), false)

  const begun = await guard.begin()
  assert.deepEqual(begun, { ok: true, mode: 'backend' })
  assert.equal(guard.isActive(), true)
  assert.deepEqual(changes, [true])

  h.setStatus(idleStatus({ update_in_progress: true, blocking: true, blockers: ['update_in_progress'] }))
  assert.deepEqual(await guard.recheck(), { ok: true })

  h.setStatus(idleStatus({ recording: true, update_in_progress: true, blocking: true }))
  const blocked = await guard.recheck()
  assert.equal(blocked.ok, false)
  assert.deepEqual(blocked.blockers, ['recording'])

  await guard.end()
  assert.equal(guard.isActive(), false)
  assert.deepEqual(changes, [true, false])
  assert.equal(h.log.end, 1)
})

test('successful begin accepts the backend own-lock status (blocking=false, blockers=[])', async () => {
  const guard = createAppUpdateGuard({
    beginSession: async () => idleStatus({ update_in_progress: true, blocking: false, blockers: [] }),
    endSession: async () => {},
    getStatus: async () => idleStatus({ update_in_progress: true, blocking: false, blockers: [] }),
  })
  const begun = await guard.begin()
  assert.deepEqual(begun, { ok: true, mode: 'backend' })
  assert.equal(guard.isActive(), true)
  // Our own update_in_progress flag must not make the recheck fail either.
  assert.deepEqual(await guard.recheck(), { ok: true })
  await guard.end()
})

test('begin refuses when the backend reports busy and acquires no lock', async () => {
  const h = harness({ beginSession: async () => idleStatus({ recording: true, blocking: true }) })
  const guard = createAppUpdateGuard(h.deps)
  const result = await guard.begin()
  assert.equal(result.ok, false)
  assert.deepEqual(result.blockers, ['recording'])
  assert.equal(guard.isActive(), false)
  // No proven grant -> the failed attempt must never call endSession.
  assert.equal(h.log.end, 0)
})

test('begin rejection reads structured blockers from get_app_update_status', async () => {
  const h = harness()
  h.setBeginError(new Error('blocked by active work'))
  const guard = createAppUpdateGuard({
    ...h.deps,
    getStatus: async () => idleStatus({ saving: true, paid_queue_active: true }),
  })
  const result = await guard.begin()
  assert.equal(result.ok, false)
  assert.ok(result.blockers.includes('saving'))
  assert.ok(result.blockers.includes('paid_queue'))
  assert.equal(guard.isActive(), false)
})

test('begin rejection with no structured blocker exposes an error message', async () => {
  const guard = createAppUpdateGuard({
    beginSession: async () => {
      throw new Error('unexpected backend failure')
    },
    endSession: async () => {},
    getStatus: async () => {
      throw new Error('status also unavailable')
    },
  })
  const result = await guard.begin()
  assert.equal(result.ok, false)
  assert.deepEqual(result.blockers, [])
  assert.match(result.message, /unexpected backend failure/)
})

test('concurrent begin calls cannot both hold the session', async () => {
  const h = harness()
  const guard = createAppUpdateGuard(h.deps)
  const first = await guard.begin()
  assert.equal(first.ok, true)
  const second = await guard.begin()
  assert.equal(second.ok, false)
  assert.deepEqual(second.blockers, ['update_in_progress'])
  assert.equal(h.log.begin, 1)
})

test('two simultaneous begin() calls are single-flight BEFORE the async IPC resolves', async () => {
  let release
  const gate = new Promise((resolve) => { release = resolve })
  let beginCalls = 0
  let endCalls = 0
  let locked = false
  const guard = createAppUpdateGuard({
    beginSession: async () => {
      beginCalls++
      await gate
      locked = true
      // Mirrors the old repeatable backend to prove the frontend reservation alone works.
      return idleStatus({ update_in_progress: true, blocking: false, blockers: [] })
    },
    getStatus: async () => idleStatus({ update_in_progress: locked, blocking: false, blockers: [] }),
    endSession: async () => {
      endCalls++
      locked = false
    },
  })
  const firstPromise = guard.begin()
  // Reservation is synchronous: recording must be blocked while begin is in flight.
  assert.equal(guard.isActive(), true)
  const secondPromise = guard.begin()
  assert.equal(beginCalls, 1, 'second begin must not call beginSession')
  const second = await secondPromise
  assert.equal(second.ok, false)
  assert.deepEqual(second.blockers, ['update_in_progress'])
  release()
  const first = await firstPromise
  assert.deepEqual(first, { ok: true, mode: 'backend' })
  assert.equal(beginCalls, 1)
  assert.equal(guard.isActive(), true)
  await guard.end()
  assert.equal(endCalls, 1, 'exactly one owner release')
  assert.equal(locked, false)
  assert.equal(guard.isActive(), false)
})

function ownerBackend() {
  let owner = null
  let seq = 0
  const calls = { begin: 0, end: 0, status: 0, endTokens: [] }
  const deps = {
    beginSession: async () => {
      calls.begin++
      if (owner) throw new Error('update_session_already_active')
      owner = `owner-${++seq}`
      return {
        ...idleStatus({ update_in_progress: true, blocking: false, blockers: [] }),
        owner_token: owner,
        owns_update_session: true,
      }
    },
    getStatus: async (token) => ({
      ...idleStatus({ update_in_progress: !!owner, blocking: false, blockers: [] }),
      owns_update_session: !!owner && token === owner,
    }),
    endSession: async (token) => {
      calls.end++
      calls.endTokens.push(token)
      if (!owner || token !== owner) throw new Error('update_session_owner_mismatch')
      owner = null
    },
  }
  return {
    deps,
    calls,
    get owner() { return owner },
    stealOwner(value) { owner = value },
  }
}

test('owner token contract: begin stores the token, recheck verifies it, end passes it', async () => {
  const backend = ownerBackend()
  const guard = createAppUpdateGuard(backend.deps)
  const begun = await guard.begin()
  assert.deepEqual(begun, { ok: true, mode: 'backend' })
  assert.equal(backend.owner, 'owner-1')

  assert.deepEqual(await guard.recheck(), { ok: true })
  await guard.end()
  assert.deepEqual(backend.calls.endTokens, ['owner-1'])
  assert.equal(backend.calls.end, 1)
  assert.equal(backend.owner, null)
  // A second end is a no-op: a released/ownerless guard owns nothing.
  await guard.end()
  assert.equal(backend.calls.end, 1)
})

test('recheck fails closed when ownership is lost or expired, and stale end cannot clear the new owner', async () => {
  const backend = ownerBackend()
  const guard = createAppUpdateGuard(backend.deps)
  await guard.begin()
  backend.stealOwner('someone-else')

  const result = await guard.recheck()
  assert.equal(result.ok, false)
  assert.deepEqual(result.blockers, ['owner_lost'])
  assert.match(result.message, /owner/i)

  // end() uses our stale token; backend rejects it and the real owner remains.
  await guard.end()
  assert.equal(backend.calls.end, 1)
  assert.equal(backend.calls.endTokens[0], 'owner-1')
  assert.equal(backend.owner, 'someone-else')
  assert.equal(guard.isActive(), false)
})

test('recheck fails closed when update_in_progress is no longer true despite owns=true', async () => {
  const backend = ownerBackend()
  const guard = createAppUpdateGuard({
    ...backend.deps,
    getStatus: async (token) => ({
      ...idleStatus({ update_in_progress: false, blocking: false, blockers: [] }),
      owns_update_session: token === backend.owner,
    }),
  })
  await guard.begin()
  const result = await guard.recheck()
  assert.equal(result.ok, false)
  assert.deepEqual(result.blockers, ['owner_lost'])
})

test('a rejected second guard cannot release the winner and late end calls are no-ops', async () => {
  const backend = ownerBackend()
  const winner = createAppUpdateGuard(backend.deps)
  const loser = createAppUpdateGuard(backend.deps)
  assert.equal((await winner.begin()).ok, true)
  assert.equal(backend.owner, 'owner-1')

  const rejected = await loser.begin()
  assert.equal(rejected.ok, false)
  assert.ok(rejected.blockers.includes('update_in_progress'))
  assert.equal(backend.calls.begin, 2)
  assert.equal(backend.calls.end, 0, 'rejected begin must not release')

  // Late end() from the failed guard owns nothing and never calls the backend.
  await loser.end()
  assert.equal(backend.calls.end, 0)
  assert.equal(backend.owner, 'owner-1')

  // Winner is still valid and is the only caller that may release.
  assert.deepEqual(await winner.recheck(), { ok: true })
  await winner.end()
  assert.equal(backend.calls.end, 1)
  assert.equal(backend.calls.endTokens[0], 'owner-1')
  assert.equal(backend.owner, null)
})

test('owner token extraction supports flat and nested status payloads', () => {
  assert.equal(extractUpdateOwnerToken({ owner_token: 'flat-token' }), 'flat-token')
  assert.equal(extractUpdateOwnerToken({ ownerToken: 'camel-token' }), 'camel-token')
  assert.equal(extractUpdateOwnerToken({ status: { owner_token: 'nested-token' } }), 'nested-token')
  assert.equal(extractUpdateOwnerToken({ owner_token: '' }), null)
  assert.equal(extractUpdateOwnerToken({}), null)
})

test('update_session_already_active rejection maps to the blocked update_in_progress reason', () => {
  assert.ok(parseBlockersFromError('update_session_already_active').includes('update_in_progress'))
})

test('useAppUpdater shares the singleton guard and releases on download failure / owner loss', () => {
  const hook = readFileSync(new URL('../src/hooks/useAppUpdater.ts', import.meta.url), 'utf8')
  // Module singleton, not a per-hook/per-instance guard: both UpdateBanner and
  // AboutSection hooks therefore race on the same synchronous reservation.
  assert.match(hook, /import \{ appUpdateGuard \} from '@\/services\/appUpdateSession'/)
  assert.doesNotMatch(hook, /createAppUpdateGuard/)
  assert.match(hook, /await appUpdateGuard\.begin\(\)/)
  assert.match(hook, /await u\.download\(/)
  assert.match(hook, /await appUpdateGuard\.recheck\(\)/)
  assert.match(hook, /await u\.install\(\)/)
  assert.match(hook, /await appUpdateGuard\.end\(\)/)
  // owner_lost is surfaced with its own translated message in both entry points.
  const banner = readFileSync(new URL('../src/components/UpdateBanner.tsx', import.meta.url), 'utf8')
  const about = readFileSync(new URL('../src/components/settings/AboutSection.tsx', import.meta.url), 'utf8')
  assert.match(banner, /blockers\.includes\('owner_lost'\)/)
  assert.match(about, /blockers\.includes\('owner_lost'\)/)
})

test('missing lifecycle commands fall back to existing recording/queue state', async () => {
  let legacy = { recording: false, paused: false, stopping: false, saving: false, recovering: false, paid_queue_active: false }
  const h = harness({
    beginSession: async () => {
      throw new Error('Command begin_app_update_session not found')
    },
    legacyStatus: async () => legacy,
  })
  const guard = createAppUpdateGuard(h.deps)

  const begun = await guard.begin()
  assert.deepEqual(begun, { ok: true, mode: 'legacy' })
  assert.equal(guard.isActive(), true)

  legacy = { ...legacy, paid_queue_active: true }
  const blocked = await guard.recheck()
  assert.equal(blocked.ok, false)
  assert.deepEqual(blocked.blockers, ['paid_queue'])

  await guard.end()
  // Legacy mode has no backend lock to release.
  assert.equal(h.log.end, 0)
  assert.equal(guard.isActive(), false)
})

test('missing lifecycle commands + legacy busy state blocks without acquiring', async () => {
  const guard = createAppUpdateGuard({
    beginSession: async () => {
      throw new Error('unknown command begin_app_update_session')
    },
    endSession: async () => {},
    getStatus: async () => idleStatus(),
    legacyStatus: async () => ({ ...idleStatus(), recording: true }),
    isCommandUnavailable: (e) => /unknown command/i.test(String(e)),
  })
  const result = await guard.begin()
  assert.equal(result.ok, false)
  assert.deepEqual(result.blockers, ['recording'])
  assert.equal(guard.isActive(), false)
})

test('recheck fails closed when status cannot be read', async () => {
  const h = harness()
  const guard = createAppUpdateGuard({
    ...h.deps,
    getStatus: async () => {
      throw new Error('status unavailable')
    },
  })
  assert.equal((await guard.begin()).ok, true)
  const result = await guard.recheck()
  assert.equal(result.ok, false)
  assert.match(result.message, /status unavailable/)
})

test('parseBlockersFromError recognizes blocker tokens without treating every "update" word as a blocker', () => {
  assert.ok(parseBlockersFromError('update blocked: recording and recovering').includes('recording'))
  assert.ok(parseBlockersFromError('update blocked: recording and recovering').includes('recovering'))
  assert.deepEqual(parseBlockersFromError('app update failed'), [])
  assert.ok(parseBlockersFromError('another update is in progress').includes('update_in_progress'))
})
