// Pure helpers for the retranscription queue UI (P0-2).
//
// The backend may send failed_chunks as an array (chunk indices) or a count;
// missing_ranges as [{start_ms,end_ms}]. Keep formatting defensive because
// older queue snapshots may omit these additive fields.

export interface RetranscriptionMissingRange {
  start_ms: number
  end_ms: number
}

export function countFailedChunks(failedChunks: unknown): number {
  if (Array.isArray(failedChunks)) return failedChunks.length
  if (typeof failedChunks === 'number' && Number.isFinite(failedChunks)) {
    return Math.max(0, Math.floor(failedChunks))
  }
  if (typeof failedChunks === 'string' && /^\d+$/.test(failedChunks)) return Number(failedChunks)
  return 0
}

export function formatQueueTimestamp(ms: number): string {
  const totalSeconds = Math.max(0, Math.round(Number.isFinite(ms) ? ms / 1000 : 0))
  const hours = Math.floor(totalSeconds / 3600)
  const minutes = Math.floor((totalSeconds % 3600) / 60)
  const seconds = totalSeconds % 60
  const ss = String(seconds).padStart(2, '0')
  return hours > 0 ? `${hours}:${String(minutes).padStart(2, '0')}:${ss}` : `${minutes}:${ss}`
}

/** Format missing audio ranges as `m:ss–m:ss, …`; invalid/empty input -> ''. */
export function formatMissingRanges(ranges: unknown): string {
  if (!Array.isArray(ranges)) return ''
  const parts: string[] = []
  for (const raw of ranges) {
    if (!raw || typeof raw !== 'object') continue
    const range = raw as { start_ms?: unknown; end_ms?: unknown }
    const start = Number(range.start_ms)
    const end = Number(range.end_ms)
    if (!Number.isFinite(start) || !Number.isFinite(end)) continue
    const from = Math.max(0, Math.min(start, end))
    const to = Math.max(0, Math.max(start, end))
    parts.push(`${formatQueueTimestamp(from)}–${formatQueueTimestamp(to)}`)
  }
  return parts.join(', ')
}

/**
 * Parse missing ranges from either a JSON string (`offline_missing_ranges`) or
 * an already-structured array. Invalid entries are dropped.
 */
export function parseMissingRanges(raw: unknown): RetranscriptionMissingRange[] {
  let value = raw
  if (typeof value === 'string') {
    const trimmed = value.trim()
    if (!trimmed) return []
    try {
      value = JSON.parse(trimmed)
    } catch {
      return []
    }
  }
  if (!Array.isArray(value)) return []
  const out: RetranscriptionMissingRange[] = []
  for (const item of value) {
    if (!item || typeof item !== 'object') continue
    const range = item as { start_ms?: unknown; end_ms?: unknown }
    const start = Number(range.start_ms)
    const end = Number(range.end_ms)
    if (!Number.isFinite(start) || !Number.isFinite(end)) continue
    out.push({ start_ms: start, end_ms: end })
  }
  return out
}

/** True when a recording's offline result should be presented as partial. */
export function isPartialOfflineResult(info: {
  offline_result_status?: unknown
  offline_partial_path?: unknown
}): boolean {
  if (info.offline_result_status === 'partial' || info.offline_result_status === 'partial_preserved') {
    return true
  }
  return typeof info.offline_partial_path === 'string' && info.offline_partial_path.trim() !== ''
}

export interface PartialQueueJobLike {
  id: string
  recording_id?: string
  status?: string
  result_status?: string | null
  partial_result_path?: string | null
  updated_at?: string
  created_at?: string
}

/**
 * True only when the job still has an unconsumed local-materialization sidecar.
 * The backend sets `result_status="recoverable"` + a non-empty
 * `partial_result_path` for pending sidecars (partial-with-sidecar and failed
 * full-result canonical failures). As a defensive fallback we also recognize
 * the actual `partial_recovery/` checkpoint directory path, but only for
 * `partial`/`failed` jobs — never for completed/cancelled/awaiting rows.
 *
 * Canonical display-only partial results (result_status `partial`, path not in
 * partial_recovery) must NOT advertise local recovery.
 */
export function hasUnconsumedRecoverySidecar(job: PartialQueueJobLike): boolean {
  if (job.status !== 'partial' && job.status !== 'failed') return false
  const rawPath = typeof job.partial_result_path === 'string' ? job.partial_result_path.trim() : ''
  if (!rawPath) return false
  if (job.result_status === 'recoverable') return true
  const normalized = rawPath.replace(/\\/g, '/')
  return normalized.split('/').includes('partial_recovery')
}

/** Backwards-compatible alias for the exact unconsumed-sidecar predicate. */
export function hasDurableLocalRecoveryIndicator(job: PartialQueueJobLike): boolean {
  return hasUnconsumedRecoverySidecar(job)
}

/**
 * Whether the queue row should offer the local-only recovery command. Only a
 * truly unconsumed sidecar qualifies; canonical partial rows keep retry/discard
 * but no local recovery button.
 */
export function jobHasLocalRecovery(job: PartialQueueJobLike): boolean {
  return hasUnconsumedRecoverySidecar(job)
}

/**
 * Return every job that still has a durable, unconsumed local-recovery sidecar
 * across all recordings (partial-with-sidecar and failed full-result). Input
 * order is preserved for a stable, deterministic UI list.
 */
export function selectPendingRecoveryJobs<T extends PartialQueueJobLike>(jobs: readonly T[]): T[] {
  return jobs.filter((job): job is T => jobHasLocalRecovery(job))
}

/** Only a confirmed newer completed result blocks local recovery. Do not
 * infer obsolescence from a failed/cancelled retry or an ambiguous timestamp. */
export function isSupersededRecovery(job: PartialQueueJobLike, jobs: readonly PartialQueueJobLike[]): boolean {
  if (!job.recording_id || !jobHasLocalRecovery(job)) return false
  const time = (row: PartialQueueJobLike) => Date.parse(row.updated_at || row.created_at || '')
  return jobs.some((other) => other.recording_id === job.recording_id && other.id !== job.id &&
    other.status === 'completed' && time(other) > time(job))
}

/**
 * Pick the newest queue job for a recording across ALL jobs, then check
 * whether that newest job still has an unconsumed recovery sidecar.
 * - older A completed + newer B failed/recoverable -> B
 * - older A recoverable + newer B completed -> null (A must not override B)
 * - jobs belonging to other recordings are ignored.
 */
export function selectDetailRecoveryJob<T extends PartialQueueJobLike>(
  jobs: readonly T[],
  recordingId: string
): T | null {
  let newest: T | null = null
  for (const job of jobs) {
    if (job.recording_id !== recordingId) continue
    if (!newest) {
      newest = job
      continue
    }
    const stamp = (item: PartialQueueJobLike) => item.updated_at || item.created_at || ''
    if (stamp(job) >= stamp(newest)) newest = job
  }
  if (!newest) return null
  return jobHasLocalRecovery(newest) ? newest : null
}

/**
 * ID wrapper around selectDetailRecoveryJob (kept for existing callers and
 * the review-2 ui.mjs probe).
 */
export function findLatestPartialJobId(
  jobs: readonly PartialQueueJobLike[],
  recordingId: string
): string | null {
  return selectDetailRecoveryJob(jobs, recordingId)?.id ?? null
}

/**
 * Backwards-compatible ID wrapper used by older callers. The optional
 * ownerJobId is accepted for API compatibility but intentionally NOT used as a
 * gate: a newer pending recovery task B must remain visible even while the
 * official recording state is still owned by older job A. The newest-job rule
 * in selectDetailRecoveryJob still prevents an old sidecar from overriding a
 * newer completed draft.
 */
export function resolveLocalRecoveryJobId(
  jobs: readonly PartialQueueJobLike[],
  recordingId: string,
  _ownerJobId?: string | null
): string | null {
  return selectDetailRecoveryJob(jobs, recordingId)?.id ?? null
}

export type RecoveryFailureKind =
  | 'conflict'
  | 'stale'
  | 'not_recoverable'
  | 'queue_persist'
  | 'unknown'

function recoveryErrorText(error: unknown): string {
  if (typeof error === 'string') return error
  if (error && typeof error === 'object') {
    const value = error as { code?: unknown; message?: unknown }
    const parts: string[] = []
    if (typeof value.code === 'string') parts.push(value.code)
    if (typeof value.message === 'string') parts.push(value.message)
    if (parts.length) return parts.join(' ')
  }
  return String(error ?? '')
}

/**
 * Classify stable local-recovery error codes from the backend. A conflict is
 * NOT automatically stale: the UI refreshes but must keep the recoverable
 * entry unless the backend durably marks it stale.
 */
export function classifyRecoveryFailure(error: unknown): RecoveryFailureKind {
  const text = recoveryErrorText(error).toLowerCase()
  if (text.includes('recovery_conflict') || text.includes('conflict')) return 'conflict'
  if (text.includes('recovery_stale') || text.includes('stale')) return 'stale'
  if (text.includes('not_recoverable') || text.includes('not recoverable')) return 'not_recoverable'
  if (text.includes('recovery_queue_persist_failed') || text.includes('queue_persist')) return 'queue_persist'
  return 'unknown'
}

export type RecoveryFailureMessageKey =
  | 'histQueueRecoveryConflictError'
  | 'histQueueRecoveryStaleError'
  | 'histQueueRecoveryGenericError'

export function recoveryFailureMessageKey(error: unknown): RecoveryFailureMessageKey {
  const kind = classifyRecoveryFailure(error)
  if (kind === 'conflict') return 'histQueueRecoveryConflictError'
  if (kind === 'stale' || kind === 'not_recoverable') return 'histQueueRecoveryStaleError'
  return 'histQueueRecoveryGenericError'
}

/** Backend says a whole-job redo needs its own explicit confirmation. */
export function isWholeJobRedoRequired(error: unknown): boolean {
  return recoveryErrorText(error).toLowerCase().includes('whole_job_redo_required')
}

export type QueueJobStatus =
  | 'pending'
  | 'running'
  | 'completed'
  | 'failed'
  | 'cancelled'
  | 'awaiting_confirmation'
  | 'partial'

export function isAwaitingConfirmationStatus(status: unknown): boolean {
  return status === 'awaiting_confirmation'
}

export function isPartialStatus(status: unknown): boolean {
  return status === 'partial'
}
