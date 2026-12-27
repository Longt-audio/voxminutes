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

// ── 0.2.4 startup queue recovery & safe queue error mapping ──────────────────

export type StartupRecoveryPhase = 'checking' | 'recovering' | 'ready' | 'failed'

export interface StartupRecoveryStatus {
  phase: StartupRecoveryPhase
  pending: number
  failed: number
  completed: number
}

export const STARTUP_RECOVERY_POLL_MS = 5000
export const STARTUP_RECOVERY_REFRESH_EVENT = 'vox:startup-recovery-refresh'

const STARTUP_RECOVERY_PHASES: readonly StartupRecoveryPhase[] = [
  'checking',
  'recovering',
  'ready',
  'failed',
]

function nonNegativeInt(value: unknown): number {
  const n = typeof value === 'string' && value.trim() !== '' ? Number(value) : value
  return typeof n === 'number' && Number.isFinite(n) ? Math.max(0, Math.floor(n)) : 0
}

/** Defensive parse of get_startup_recovery_status payload; invalid phase -> null. */
export function normalizeStartupRecoveryStatus(raw: unknown): StartupRecoveryStatus | null {
  if (!raw || typeof raw !== 'object') return null
  const obj = raw as Record<string, unknown>
  const phase = obj.phase
  if (typeof phase !== 'string' || !STARTUP_RECOVERY_PHASES.includes(phase as StartupRecoveryPhase)) {
    return null
  }
  return {
    phase: phase as StartupRecoveryPhase,
    pending: nonNegativeInt(obj.pending),
    failed: nonNegativeInt(obj.failed),
    completed: nonNegativeInt(obj.completed),
  }
}

function sameStartupRecoveryStatus(
  a: StartupRecoveryStatus | null,
  b: StartupRecoveryStatus | null
): boolean {
  if (a === b) return true
  if (!a || !b) return false
  return a.phase === b.phase && a.pending === b.pending && a.failed === b.failed && a.completed === b.completed
}

export interface StartupRecoveryView {
  phase: StartupRecoveryPhase
  /** Only true once the backend explicitly reports phase === 'ready'. */
  showIdle: boolean
  canRetry: boolean
  showHealthyHint: boolean
}

/** Unknown status (before first poll response) must never be presented as idle. */
export function startupRecoveryView(
  status: StartupRecoveryStatus | null,
  retrying = false
): StartupRecoveryView {
  const phase = status?.phase === 'ready' && status.pending > 0 ? 'failed' : status?.phase ?? 'checking'
  const isolated = !!status && status.pending + status.failed > 0
  return {
    phase,
    showIdle: phase === 'ready',
    canRetry: phase === 'failed' && isolated && !retrying,
    showHealthyHint: phase === 'recovering' || (phase === 'failed' && isolated),
  }
}

/** Compact progress text without fragile percentage math. */
export function startupRecoveryProgressText(
  status: Pick<StartupRecoveryStatus, 'completed' | 'pending' | 'failed'>,
  labels: { progress: string; failedCount: string }
): string {
  const base = labels.progress
    .replace('{completed}', String(nonNegativeInt(status.completed)))
    .replace('{pending}', String(nonNegativeInt(status.pending)))
  if (status.failed > 0) {
    return `${base} · ${labels.failedCount.replace('{n}', String(nonNegativeInt(status.failed)))}`
  }
  return base
}

export type QueueActionErrorCode =
  | 'queue_not_ready'
  | 'queue_failed'
  | 'recording_isolated'
  | 'recording_busy'
  | 'recording_claimed'

const QUEUE_CODE_PATTERNS: Array<[QueueActionErrorCode, RegExp]> = [
  ['queue_not_ready', /\bqueue_not_ready\b/],
  ['queue_failed', /\bqueue_failed\b/],
  ['recording_isolated', /\brecording_isolated\b/],
  ['recording_busy', /\brecording_busy\b/],
  ['recording_claimed', /\brecording_claimed\b/],
]

function collectErrorText(error: unknown, depth: number): string {
  if (depth > 3 || error == null) return ''
  if (typeof error === 'string') return error
  if (error instanceof Error) {
    const code = (error as { code?: unknown }).code
    const cause = (error as { cause?: unknown }).cause
    return [
      error.message,
      typeof code === 'string' ? code : '',
      collectErrorText(cause, depth + 1),
    ].filter(Boolean).join(' ')
  }
  if (typeof error === 'object') {
    const obj = error as Record<string, unknown>
    const parts: string[] = []
    for (const key of ['code', 'error_code', 'kind', 'reason', 'skip_reason', 'error', 'message', 'status']) {
      const value = obj[key]
      if (typeof value === 'string') parts.push(value)
      else if (value && typeof value === 'object' && (key === 'error' || key === 'code')) {
        parts.push(collectErrorText(value, depth + 1))
      }
    }
    return parts.join(' ')
  }
  return ''
}

/**
 * Extract only whitelisted queue/recovery error codes. Raw backend strings are
 * never returned, so callers can safely map them to localized copy without
 * leaking paths, titles, or transcript snippets.
 */
export function classifyQueueActionError(error: unknown): QueueActionErrorCode | null {
  const text = collectErrorText(error, 0).toLowerCase()
  if (!text) return null
  for (const [code, pattern] of QUEUE_CODE_PATTERNS) {
    if (pattern.test(text)) return code
  }
  return null
}

export type QueueActionErrorMessageKey =
  | 'histQueueErrorNotReady'
  | 'histQueueErrorQueueFailed'
  | 'histQueueErrorIsolated'
  | 'histQueueErrorBusy'
  | 'histQueueErrorClaimed'

export function queueActionErrorCodeMessageKey(code: QueueActionErrorCode): QueueActionErrorMessageKey {
  switch (code) {
    case 'queue_not_ready': return 'histQueueErrorNotReady'
    case 'queue_failed': return 'histQueueErrorQueueFailed'
    case 'recording_isolated': return 'histQueueErrorIsolated'
    case 'recording_busy': return 'histQueueErrorBusy'
    case 'recording_claimed': return 'histQueueErrorClaimed'
  }
}

export function queueActionErrorMessageKey<F extends string = 'histQueueActionFailed'>(
  error: unknown,
  fallbackKey?: F
): QueueActionErrorMessageKey | F {
  const code = classifyQueueActionError(error)
  if (code) return queueActionErrorCodeMessageKey(code)
  return (fallbackKey ?? 'histQueueActionFailed') as F
}

export function shouldRefreshStartupRecovery(error: unknown): boolean {
  const code = classifyQueueActionError(error)
  return code === 'queue_not_ready' || code === 'queue_failed'
}

/** Ask the mounted history queue bar to re-poll recovery status immediately. */
export function requestStartupRecoveryRefresh(error?: unknown): void {
  if (error !== undefined && !shouldRefreshStartupRecovery(error)) return
  if (typeof window === 'undefined' || typeof window.dispatchEvent !== 'function') return
  window.dispatchEvent(new Event(STARTUP_RECOVERY_REFRESH_EVENT))
}

export interface SingleEnqueueInspection {
  jobId: string | null
  code: QueueActionErrorCode | null
  alreadyQueued: boolean
}

/**
 * Inspect start_retranscription_command's resolved payload. Backend may resolve
 * OK with an empty job_id when the recording was skipped (isolated / claimed /
 * archive-busy). Only a non-empty job_id counts as queued.
 */
export function inspectSingleRetranscriptionStart(raw: unknown): SingleEnqueueInspection {
  if (!raw || typeof raw !== 'object') return { jobId: null, code: null, alreadyQueued: false }
  const obj = raw as Record<string, unknown>
  const rawJobId = typeof obj.job_id === 'string'
    ? obj.job_id
    : typeof obj.jobId === 'string'
      ? obj.jobId
      : ''
  const jobId = rawJobId.trim() ? rawJobId.trim() : null
  const code = classifyQueueActionError(obj.reason)
    ?? classifyQueueActionError(obj.code)
    ?? classifyQueueActionError(obj.error)
    ?? classifyQueueActionError(obj.skip_reason)
    ?? (jobId ? null : classifyQueueActionError(obj.status) ?? classifyQueueActionError(obj.message))
  const alreadyQueued =
    obj.existing === true ||
    obj.deduplicated === true ||
    obj.already_queued === true ||
    obj.status === 'existing' ||
    obj.status === 'already_queued' ||
    code === 'recording_claimed'
  return { jobId, code, alreadyQueued }
}

export type EnqueueSkipReasonKey = QueueActionErrorCode | 'missing_audio' | 'other'
export type EnqueueSkipReasons = Partial<Record<EnqueueSkipReasonKey, number>>

/** Recognize safe batch skip reason codes only; never returns raw strings. */
function classifyBatchSkipReason(item: unknown): EnqueueSkipReasonKey | null {
  const errorCode = classifyQueueActionError(item)
  if (errorCode) return errorCode
  const text = collectErrorText(item, 0).toLowerCase()
  if (/\balready_queued\b/.test(text)) return 'recording_claimed'
  if (/\b(missing_audio|no_audio|audio_missing)\b/.test(text)) return 'missing_audio'
  return null
}

export interface EnqueueSummary {
  enqueued: number
  skipped: number
  reasons: EnqueueSkipReasons
}

function itemJobId(item: Record<string, unknown>): string | null {
  const raw = typeof item.job_id === 'string'
    ? item.job_id
    : typeof item.jobId === 'string'
      ? item.jobId
      : ''
  return raw.trim() ? raw.trim() : null
}

/**
 * Normalize batch enqueue results across payload shapes:
 * - legacy bulk number (added count)
 * - { enqueued, skipped, results?: [...], skip_reasons?: {...} }
 * Per-item entries with a valid job_id are queued; entries without a job_id are
 * treated as skipped and their whitelisted reason codes aggregated.
 */
export function summarizeEnqueueResult(raw: unknown): EnqueueSummary {
  if (typeof raw === 'number') return { enqueued: nonNegativeInt(raw), skipped: 0, reasons: {} }
  if (!raw || typeof raw !== 'object') return { enqueued: 0, skipped: 0, reasons: {} }
  const obj = raw as Record<string, unknown>
  const items = Array.isArray(obj.results)
    ? obj.results
    : Array.isArray(obj.items)
      ? obj.items
      : null

  let itemEnqueued = 0
  let itemSkipped = 0
  const itemReasons: EnqueueSkipReasons = {}
  if (items) {
    for (const entry of items) {
      if (!entry || typeof entry !== 'object') continue
      const item = entry as Record<string, unknown>
      if (itemJobId(item)) {
        itemEnqueued += 1
      } else {
        itemSkipped += 1
        const bucket: EnqueueSkipReasonKey = classifyBatchSkipReason(item) ?? 'other'
        itemReasons[bucket] = (itemReasons[bucket] ?? 0) + 1
      }
    }
  }

  const enqueued = typeof obj.enqueued === 'number' ? nonNegativeInt(obj.enqueued) : itemEnqueued
  const skipped = typeof obj.skipped === 'number' ? nonNegativeInt(obj.skipped) : itemSkipped

  let reasons: EnqueueSkipReasons = itemReasons
  if (Object.keys(reasons).length === 0) {
    const map = obj.skip_reasons ?? obj.reasons
    if (map && typeof map === 'object' && !Array.isArray(map)) {
      const mapped: EnqueueSkipReasons = {}
      for (const [key, value] of Object.entries(map as Record<string, unknown>)) {
        const n = nonNegativeInt(value)
        if (n <= 0) continue
        const bucket: EnqueueSkipReasonKey = classifyBatchSkipReason(key) ?? 'other'
        mapped[bucket] = (mapped[bucket] ?? 0) + n
      }
      reasons = mapped
    }
  }

  const counted = Object.values(reasons).reduce<number>((sum, n) => sum + (n ?? 0), 0)
  if (counted > 0 && counted < skipped) {
    reasons = { ...reasons, other: (reasons.other ?? 0) + (skipped - counted) }
  } else if (counted === 0) {
    reasons = {}
  }

  return { enqueued, skipped, reasons }
}

export interface QueueSkipReasonLabels {
  histQueueSkipReasonNotReady: string
  histQueueSkipReasonFailed: string
  histQueueSkipReasonIsolated: string
  histQueueSkipReasonBusy: string
  histQueueSkipReasonClaimed: string
  histQueueSkipReasonMissingAudio: string
  histQueueSkipReasonOther: string
}

/** Localized skip-reason breakdown; contains only labels and counts, never raw errors. */
export function formatEnqueueSkipReasons(
  labels: QueueSkipReasonLabels,
  reasons: EnqueueSkipReasons
): string {
  const entries: Array<[EnqueueSkipReasonKey, keyof QueueSkipReasonLabels]> = [
    ['queue_not_ready', 'histQueueSkipReasonNotReady'],
    ['queue_failed', 'histQueueSkipReasonFailed'],
    ['recording_isolated', 'histQueueSkipReasonIsolated'],
    ['recording_busy', 'histQueueSkipReasonBusy'],
    ['recording_claimed', 'histQueueSkipReasonClaimed'],
    ['missing_audio', 'histQueueSkipReasonMissingAudio'],
    ['other', 'histQueueSkipReasonOther'],
  ]
  const parts: string[] = []
  for (const [key, labelKey] of entries) {
    const n = reasons[key] ?? 0
    if (n > 0) parts.push(labels[labelKey].replace('{n}', String(n)))
  }
  return parts.join(', ')
}

export interface StartupRecoveryMonitorOptions {
  fetchStatus: () => Promise<unknown>
  retry: () => Promise<unknown>
  onChange: (status: StartupRecoveryStatus | null, retrying: boolean) => void
  pollMs?: number
  setTimer?: (fn: () => void, ms: number) => ReturnType<typeof setTimeout>
  clearTimer?: (handle: ReturnType<typeof setTimeout>) => void
}

/**
 * Low-frequency, single-flight poller for startup queue recovery.
 * - Never schedules overlapping timer polls (next poll runs after settle).
 * - Retry immediately shows non-idle checking, invalidates stale in-flight reads,
 *   and re-polls as soon as retry_startup_recovery settles.
 * - Polling errors never downgrade the UI to idle/ready.
 */
export class StartupRecoveryMonitor {
  private readonly fetchStatusFn: () => Promise<unknown>
  private readonly retryFn: () => Promise<unknown>
  private readonly onChange: (status: StartupRecoveryStatus | null, retrying: boolean) => void
  private readonly pollMs: number
  private readonly setTimerFn: (fn: () => void, ms: number) => ReturnType<typeof setTimeout>
  private readonly clearTimerFn: (handle: ReturnType<typeof setTimeout>) => void

  private timer: ReturnType<typeof setTimeout> | null = null
  private activeToken: object | null = null
  private activePromise: Promise<void> | null = null
  private again = false
  private seq = 0
  private consecutiveFailures = 0
  private started = false
  private disposed = false
  private status: StartupRecoveryStatus | null = null
  private retrying = false

  constructor(options: StartupRecoveryMonitorOptions) {
    this.fetchStatusFn = options.fetchStatus
    this.retryFn = options.retry
    this.onChange = options.onChange
    this.pollMs = options.pollMs ?? STARTUP_RECOVERY_POLL_MS
    this.setTimerFn = options.setTimer ?? ((fn, ms) => setTimeout(fn, ms))
    this.clearTimerFn = options.clearTimer ?? ((handle) => clearTimeout(handle))
  }

  getStatus(): StartupRecoveryStatus | null {
    return this.status
  }

  isRetrying(): boolean {
    return this.retrying
  }

  start(): void {
    if (this.started || this.disposed) return
    this.started = true
    void this.pollNow()
  }

  private emit(): void {
    this.onChange(this.status, this.retrying)
  }

  private clearTimer(): void {
    if (this.timer !== null) {
      this.clearTimerFn(this.timer)
      this.timer = null
    }
  }

  private scheduleNext(): void {
    this.clearTimer()
    if (this.disposed || !this.started) return
    if (this.status?.phase === 'ready' && this.status.pending === 0 && !this.retrying) return
    this.timer = this.setTimerFn(() => {
      this.timer = null
      void this.pollNow()
    }, this.pollMs)
  }

  pollNow(): Promise<void> {
    if (this.disposed) return Promise.resolve()
    if (this.activeToken && this.activePromise) {
      this.again = true
      return this.activePromise
    }
    this.clearTimer()
    const token = {}
    const mySeq = this.seq
    this.activeToken = token
    const promise = (async () => {
      try {
        const raw = await this.fetchStatusFn()
        if (this.disposed || mySeq !== this.seq || this.activeToken !== token) return
        const next = normalizeStartupRecoveryStatus(raw)
        if (!next) throw new Error('invalid_status')
        this.consecutiveFailures = 0
        if (!sameStartupRecoveryStatus(this.status, next)) {
          this.status = next
          this.emit()
        }
      } catch {
        if (this.disposed || mySeq !== this.seq || this.activeToken !== token) return
        if (++this.consecutiveFailures === 3) {
          this.status = { phase: 'failed', pending: 0, failed: 0, completed: 0 }
          this.emit()
        }
      } finally {
        if (this.activeToken !== token) return
        this.activeToken = null
        this.activePromise = null
        if (this.disposed) return
        if (this.again) {
          this.again = false
          void this.pollNow()
        } else {
          this.scheduleNext()
        }
      }
    })()
    this.activePromise = promise
    return promise
  }

  /** Trigger retry_startup_recovery (no args); returns whether the invoke succeeded. */
  async retry(): Promise<boolean> {
    if (this.disposed || this.retrying) return false
    this.seq += 1
    this.activeToken = null
    this.activePromise = null
    this.again = false
    this.clearTimer()
    this.retrying = true
    this.status = { phase: 'checking', pending: 0, failed: 0, completed: 0 }
    this.emit()
    this.scheduleNext()
    let ok = true
    try {
      await this.retryFn()
    } catch {
      ok = false
    }
    if (this.disposed) return ok
    this.retrying = false
    this.emit()
    await this.pollNow()
    return ok
  }

  dispose(): void {
    if (this.disposed) return
    this.disposed = true
    this.seq += 1
    this.activeToken = null
    this.activePromise = null
    this.again = false
    this.clearTimer()
  }
}
