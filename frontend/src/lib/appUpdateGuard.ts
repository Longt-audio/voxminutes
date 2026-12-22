// Pure update/install protection coordinator.
//
// Installing an update restarts the app. It must not race an in-progress
// recording, its stop/save phase, startup orphan recovery or a paid cloud
// retranscription job. The Rust lifecycle commands (planned contract):
//
//   get_app_update_status()      -> AppUpdateStatus
//   begin_app_update_session()   -> AppUpdateStatus (rejects when busy, else
//                                   atomically marks update_in_progress and
//                                   blocks new recording/recovery/paid work)
//   end_app_update_session()     -> ()
//
// Exclusive ownership (P0-4 rework): a successful begin also returns
// `owner_token: string`. Release must pass `{ ownerToken }`, and recheck calls
// `get_app_update_status({ ownerToken })` which reports `owns_update_session`.
// A caller that did not receive a grant never calls end.
//
// This module owns no Tauri imports so the decision logic can be unit-tested
// with dependency injection. `services/appUpdateSession.ts` wires the real
// commands plus a fallback that uses only pre-existing commands when an older
// backend does not know the new ones.

export interface AppUpdateStatus {
  blocking: boolean
  recording: boolean
  paused: boolean
  stopping: boolean
  saving: boolean
  recovering: boolean
  paid_queue_active: boolean
  update_in_progress: boolean
  blockers: string[]
  /**
   * Only meaningful when getStatus was called with an owner token (or the
   * backend includes it): true = this renderer still owns the update session.
   * null = backend did not report ownership (older/no-token contract).
   */
  owns_update_session: boolean | null
}

export type AppUpdateBlocker =
  | 'recording'
  | 'paused'
  | 'stopping'
  | 'saving'
  | 'recovering'
  | 'paid_queue'
  | 'update_in_progress'
  | 'owner_lost'
  | 'busy'

export type AppUpdateSessionMode = 'backend' | 'legacy'

export interface AppUpdateLegacyStatus {
  recording?: boolean
  paused?: boolean
  stopping?: boolean
  saving?: boolean
  recovering?: boolean
  paid_queue_active?: boolean
  update_in_progress?: boolean
}

function asBool(value: unknown): boolean {
  return value === true
}

/** Accept either a flat status object or `{ status: {...}, owner_token }`. */
function unwrapStatusObject(raw: unknown): Record<string, unknown> {
  if (!raw || typeof raw !== 'object') return {}
  const value = raw as Record<string, unknown>
  if (value.status && typeof value.status === 'object') return value.status as Record<string, unknown>
  return value
}

export function normalizeAppUpdateStatus(raw: unknown): AppUpdateStatus {
  const value = unwrapStatusObject(raw)
  const blockers = Array.isArray(value.blockers)
    ? value.blockers.filter((item): item is string => typeof item === 'string')
    : []
  const rawOwns = value.owns_update_session ?? value.ownsUpdateSession
  return {
    blocking: asBool(value.blocking),
    recording: asBool(value.recording),
    paused: asBool(value.paused),
    stopping: asBool(value.stopping),
    saving: asBool(value.saving),
    recovering: asBool(value.recovering),
    paid_queue_active: asBool(value.paid_queue_active),
    update_in_progress: asBool(value.update_in_progress),
    blockers,
    owns_update_session: typeof rawOwns === 'boolean' ? rawOwns : null,
  }
}

/**
 * Extract the exclusive update-session token returned by a successful
 * begin_app_update_session. Supports flat status+token and `{ status, owner_token }`.
 */
export function extractUpdateOwnerToken(raw: unknown): string | null {
  if (!raw || typeof raw !== 'object') return null
  const value = raw as Record<string, unknown>
  for (const key of ['owner_token', 'ownerToken']) {
    const token = value[key]
    if (typeof token === 'string' && token.trim()) return token
  }
  const nested = value.status
  if (nested && typeof nested === 'object') return extractUpdateOwnerToken(nested)
  return null
}

function mapBlockerToken(raw: string): AppUpdateBlocker | null {
  const token = raw.toLowerCase()
  if (token.includes('record')) return 'recording'
  if (token.includes('paus')) return 'paused'
  if (token.includes('stop')) return 'stopping'
  if (token.includes('sav')) return 'saving'
  if (token.includes('recover')) return 'recovering'
  if (token.includes('paid') || token.includes('queue')) return 'paid_queue'
  if (token.includes('update')) return 'update_in_progress'
  return null
}

/**
 * Derive blockers from the authoritative status flags (plus any free-form
 * blocker tokens the backend returns). `update_in_progress` is excluded while
 * rechecking a session we already hold — otherwise our own lock would always
 * look like a conflict.
 */
export function getUpdateBlockers(status: AppUpdateStatus, includeUpdateInProgress = true): AppUpdateBlocker[] {
  const out = new Set<AppUpdateBlocker>()
  if (status.recording) out.add('recording')
  if (status.paused) out.add('paused')
  if (status.stopping) out.add('stopping')
  if (status.saving) out.add('saving')
  if (status.recovering) out.add('recovering')
  if (status.paid_queue_active) out.add('paid_queue')
  if (status.update_in_progress && includeUpdateInProgress) out.add('update_in_progress')
  for (const raw of status.blockers) {
    const mapped = mapBlockerToken(raw)
    if (!mapped) continue
    if (!includeUpdateInProgress && mapped === 'update_in_progress') continue
    out.add(mapped)
  }
  if (status.blocking && out.size === 0 && !status.update_in_progress) out.add('busy')
  return Array.from(out)
}

export function hasActiveAppWork(status: AppUpdateStatus): boolean {
  return Boolean(status.recording || status.paused || status.stopping || status.saving || status.recovering || status.paid_queue_active)
}

/** True for a queued/running job that will call the paid cloud retranscription API. */
export function isPaidRetranscriptionJob(job: {
  status?: string | null
  provider?: string | null
  model?: string | null
}): boolean {
  if (job.status !== 'pending' && job.status !== 'running') return false
  const provider = (job.provider ?? '').toLowerCase()
  const model = (job.model ?? '').toLowerCase()
  return (
    provider === 'remote' ||
    provider === 'qwen3-asr-remote' ||
    model === 'remote' ||
    model.startsWith('qwen3-asr-remote')
  )
}

export function parseBlockersFromError(error: unknown): AppUpdateBlocker[] {
  const raw = String((error as { message?: unknown } | null)?.message ?? error ?? '').toLowerCase()
  const text = raw.replace(/[^a-z0-9]+/g, ' ')
  const out = new Set<AppUpdateBlocker>()
  for (const word of text.split(/\s+/)) {
    // A generic "update" word in an error message is not a blocker token.
    if (word.includes('update')) continue
    const mapped = mapBlockerToken(word)
    if (mapped) out.add(mapped)
  }
  if (
    raw.includes('update_session_already_active') ||
    raw.includes('already_active') ||
    /update[ _-]?in[ _-]?progress|another update|update[ _-]?session/.test(raw)
  ) {
    out.add('update_in_progress')
  }
  // `blocking` on its own still tells us a blocker exists.
  if (out.size === 0 && (text.includes('busy') || text.includes('block'))) out.add('busy')
  return Array.from(out)
}

function errorMessage(error: unknown): string {
  if (error instanceof Error) return error.message
  if (typeof error === 'string') return error
  try {
    return JSON.stringify(error)
  } catch {
    return String(error)
  }
}

export interface AppUpdateGuardDeps {
  /** Atomically check + lock. Resolves with a status when accepted. */
  beginSession: () => Promise<unknown>
  /**
   * Release the backend lock on error/cancel. Must be called only after a
   * successful begin grant, with the owner token that begin returned (null
   * for the older no-token command contract).
   */
  endSession: (ownerToken: string | null) => Promise<unknown>
  /** Read fresh backend state (used for the pre-install recheck). */
  getStatus: (ownerToken: string | null) => Promise<unknown>
  /**
   * Existing-command fallback for backends that do not yet register the three
   * new lifecycle commands. Returns null when it cannot inspect state.
   */
  legacyStatus?: () => Promise<AppUpdateLegacyStatus | null>
  isCommandUnavailable?: (error: unknown) => boolean
  onActiveChange?: (active: boolean) => void
}

export type AppUpdateBeginResult =
  | { ok: true; mode: AppUpdateSessionMode }
  | { ok: false; blockers: AppUpdateBlocker[]; message?: string }

export type AppUpdateRecheckResult =
  | { ok: true }
  | { ok: false; blockers: AppUpdateBlocker[]; message?: string }

export interface AppUpdateGuard {
  begin: () => Promise<AppUpdateBeginResult>
  recheck: () => Promise<AppUpdateRecheckResult>
  end: () => Promise<void>
  isActive: () => boolean
  mode: () => AppUpdateSessionMode | null
}

export function createAppUpdateGuard(deps: AppUpdateGuardDeps): AppUpdateGuard {
  // `pending` is a synchronous reservation set BEFORE awaiting the backend IPC.
  // It is the frontend mutex: a second concurrent begin returns immediately
  // without calling beginSession. isActive() also covers pending so the
  // recording guard can never start a recording while a grant is in flight.
  let state: 'idle' | 'pending' | 'active' = 'idle'
  let currentMode: AppUpdateSessionMode | null = null
  let ownerToken: string | null = null
  let attempt = 0

  function notifyActive(active: boolean) {
    deps.onActiveChange?.(active)
  }

  function clearReservation() {
    if (state === 'idle') return
    state = 'idle'
    currentMode = null
    ownerToken = null
    notifyActive(false)
  }

  async function legacyCheck(includeUpdateInProgress: boolean): Promise<AppUpdateRecheckResult | null> {
    if (!deps.legacyStatus) return null
    let legacy: AppUpdateLegacyStatus | null
    try {
      legacy = await deps.legacyStatus()
    } catch (error) {
      return { ok: false, blockers: [], message: errorMessage(error) }
    }
    if (!legacy) return null
    const blockers = getUpdateBlockers(normalizeAppUpdateStatus(legacy), includeUpdateInProgress)
    if (blockers.length > 0) return { ok: false, blockers }
    return { ok: true }
  }

  async function begin(): Promise<AppUpdateBeginResult> {
    // Synchronous reservation BEFORE any await. Even if the backend begin is
    // idempotent/repeatable, only this caller may call beginSession.
    if (state !== 'idle') return { ok: false, blockers: ['update_in_progress'] }
    state = 'pending'
    currentMode = null
    ownerToken = null
    const myAttempt = ++attempt
    notifyActive(true)

    let raw: unknown
    try {
      raw = await deps.beginSession()
    } catch (error) {
      if (state !== 'pending' || myAttempt !== attempt) {
        return { ok: false, blockers: ['update_in_progress'] }
      }
      // Older backends without the lifecycle commands: read pre-existing
      // recording/queue state and take no backend update lock.
      if (deps.isCommandUnavailable?.(error)) {
        const legacy = await legacyCheck(true)
        if (state !== 'pending' || myAttempt !== attempt) {
          return { ok: false, blockers: ['update_in_progress'] }
        }
        if (legacy) {
          if (legacy.ok) {
            currentMode = 'legacy'
            state = 'active'
            return { ok: true, mode: 'legacy' }
          }
          clearReservation()
          return {
            ok: false,
            blockers: legacy.blockers,
            ...(legacy.message ? { message: legacy.message } : {}),
          }
        }
      }

      // Rejection: read structured status (or parse the error) to explain why.
      // A rejected attempt was granted NO ownership, so it must never call
      // endSession (that could release a concurrent winner's lock).
      let blockers = parseBlockersFromError(error)
      try {
        const status = normalizeAppUpdateStatus(await deps.getStatus(null))
        const fromStatus = getUpdateBlockers(status, true)
        blockers = Array.from(new Set([...blockers, ...fromStatus]))
      } catch {
        // keep blockers parsed from the rejection text
      }
      clearReservation()
      if (blockers.length > 0) return { ok: false, blockers }
      return { ok: false, blockers: [], message: errorMessage(error) }
    }

    if (state !== 'pending' || myAttempt !== attempt) {
      // Defensive: this attempt no longer owns the reservation. We cannot
      // prove we were not granted, so never release on its behalf.
      return { ok: false, blockers: ['update_in_progress'] }
    }

    // The command resolving means this call was granted the session; its own
    // update_in_progress flag is expected and ignored.
    const status = normalizeAppUpdateStatus(raw)
    const blockers = getUpdateBlockers(status, false)
    const token = extractUpdateOwnerToken(raw)
    if (blockers.length > 0) {
      // Defensive: a success-shaped reply still reported real work. This call
      // only releases a grant it can prove it owns (an owner token); a
      // tokenless busy reply may belong to another session and is just cleared.
      if (token !== null) {
        try {
          await deps.endSession(token)
        } catch {
          // ignore release failure
        }
      }
      clearReservation()
      return { ok: false, blockers }
    }

    ownerToken = token
    currentMode = 'backend'
    state = 'active'
    return { ok: true, mode: 'backend' }
  }

  async function recheck(): Promise<AppUpdateRecheckResult> {
    if (state !== 'active') return { ok: false, blockers: [], message: 'no active update session' }
    if (currentMode === 'legacy') {
      const legacy = await legacyCheck(false)
      if (legacy) return legacy
      return { ok: false, blockers: [], message: 'legacy update guard unavailable' }
    }
    try {
      const status = normalizeAppUpdateStatus(await deps.getStatus(ownerToken))
      // When the backend issued an owner token, ownership must be confirmed by
      // the status endpoint. Missing/false ownership fails closed.
      if (
        ownerToken !== null &&
        (status.owns_update_session !== true || status.update_in_progress !== true)
      ) {
        return {
          ok: false,
          blockers: ['owner_lost'],
          message: 'update session owner lost or expired',
        }
      }
      // We hold the session, so ignore our own update_in_progress flag.
      const blockers = getUpdateBlockers(status, false)
      if (blockers.length > 0) return { ok: false, blockers }
      return { ok: true }
    } catch (error) {
      return { ok: false, blockers: [], message: errorMessage(error) }
    }
  }

  async function end(): Promise<void> {
    // Only an active, granted session may release. Pending reservations and
    // failed/rejected attempts own nothing and must not clear a winner.
    if (state !== 'active') return
    const mode = currentMode
    const token = ownerToken
    state = 'idle'
    currentMode = null
    ownerToken = null
    notifyActive(false)
    if (mode === 'backend') {
      try {
        await deps.endSession(token)
      } catch {
        // Lock release is best-effort; backend resets the lock on restart.
      }
    }
  }

  return {
    begin,
    recheck,
    end,
    // Pending counts as active: the recording guard must not start capturing
    // while a begin IPC is in flight.
    isActive: () => state !== 'idle',
    mode: () => currentMode,
  }
}
