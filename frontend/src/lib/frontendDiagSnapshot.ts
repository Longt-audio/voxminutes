// Pure formatting/redaction for the frontend diagnostic snapshot.
//
// Keep this module free of path aliases and Tauri/DOM imports so Node unit
// tests can import the exact formatter the app calls. The snapshot is
// metadata-only: it reports counts and state flags, never transcript text,
// translation text, meeting titles or arbitrary error prose.

export interface FrontendDiagEvent {
  /** Event time (Date.now()). */
  t: number
  kind: string
  detail?: string
}

const SAFE_DIAG_DETAILS = new Set([
  'running',
  'credits',
  'config',
  'unavailable',
  'reconnecting',
  'audio_stalled',
  'ended',
])

/**
 * Allowlist for free-form detail. Known status enums, numeric counters and
 * the fixed `peak=` format pass; anything else (an error message, a title,
 * transcript prose) is dropped. This is deliberately not a blocklist.
 */
export function sanitizeDiagDetail(detail: unknown): string | undefined {
  if (typeof detail !== 'string') return undefined
  const value = detail.trim()
  if (!value) return undefined
  if (SAFE_DIAG_DETAILS.has(value)) return value
  if (/^\d{1,9}$/.test(value)) return value
  if (/^peak=\d(?:\.\d{1,4})?$/.test(value)) return value
  return undefined
}

/** Diagnostic event kinds are code identifiers; reject anything else. */
export function sanitizeDiagKind(kind: unknown): string | undefined {
  if (typeof kind !== 'string') return undefined
  return /^[a-z][a-z0-9_]{0,40}$/.test(kind) ? kind : undefined
}

export interface FrontendDiagSnapshotInput {
  now: number
  language: string
  isRecording: boolean
  isPaused: boolean
  isProcessing: boolean
  asrStopReason: string | null
  transcripts: readonly unknown[]
  translations: { size: number }
  partialTranslations: { size: number }
  paragraphStarts: Record<string, unknown>
  events: readonly FrontendDiagEvent[]
  /** Accepted by callers for compatibility but never written to the output. */
  meetingName?: string | null
}

export const FRONTEND_DIAG_MAX_EVENTS = 60

/** Format the metadata-only snapshot shipped with feedback (no user content). */
export function formatFrontendDiagSnapshot(input: FrontendDiagSnapshotInput): string {
  const lines: string[] = []
  lines.push('==== 前端状态快照（提交反馈时生成）====')
  lines.push(`时间: ${new Date(input.now).toLocaleString()}`)
  lines.push(
    `录音状态: isRecording=${input.isRecording} isPaused=${input.isPaused} isProcessing=${input.isProcessing} asrStopReason=${input.asrStopReason ?? 'null'}`
  )
  lines.push(
    `转写计数: transcripts=${input.transcripts.length} translations=${input.translations.size} partialTranslations=${input.partialTranslations.size}`
  )
  lines.push(`活跃段落数: paragraphStarts=${Object.keys(input.paragraphStarts).length}`)
  // Deliberately no meeting name / title here: it is user content.
  lines.push(`界面语言: ${input.language}`)
  lines.push(`最近事件（新→旧，最多 ${FRONTEND_DIAG_MAX_EVENTS} 条，相对秒数）:`)
  const recent = input.events.slice(-FRONTEND_DIAG_MAX_EVENTS)
  if (recent.length === 0) {
    lines.push('  （本次运行没有记录到事件）')
  } else {
    for (let i = recent.length - 1; i >= 0; i--) {
      const e = recent[i]
      const kind = sanitizeDiagKind(e.kind) ?? 'event'
      const detail = sanitizeDiagDetail(e.detail)
      const ago = ((input.now - e.t) / 1000).toFixed(1)
      lines.push(`  -${ago}s ${kind}${detail ? ` · ${detail}` : ''}`)
    }
  }
  return lines.join('\n')
}
