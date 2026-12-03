// src/lib/lastRecordingWindow.ts
//
// 最近一次录音的起止时间窗（2026-10-16，C3 诊断包配套；2026-10-17 加持久化）。
// 用户在反馈表单选「最近一次录音期间」时，FeedbackSection 把这两个时间戳传给
// Rust 的 collect_diag_log，按行抽取该时段的**完整**日志（不再用尾部 320KB 截断，
// 10-13 事故包的缺失形态就是 40 分钟录音的前 32.4 分钟整段被裁）。
//
// ⚠️ 持久化到 localStorage（2026-10-17 实测教训）：只放内存时，用户「录音 → 重启 App
// → 去反馈」就丢失时间窗，反馈默认退回「最近 5 次运行」，事故起始段仍可能被裁。
const KEY = 'vox.lastRecordingWindow'

let startMs: number | null = null
let endMs: number | null = null

function loadFromStorage() {
  if (typeof window === 'undefined') return
  try {
    const raw = window.localStorage.getItem(KEY)
    if (!raw) return
    const v = JSON.parse(raw) as { startMs?: number; endMs?: number | null }
    if (v && typeof v.startMs === 'number' && Number.isFinite(v.startMs)) {
      startMs = v.startMs
      endMs = typeof v.endMs === 'number' && Number.isFinite(v.endMs) ? v.endMs : null
    }
  } catch {}
}

function saveToStorage() {
  if (typeof window === 'undefined') return
  try {
    if (startMs == null) window.localStorage.removeItem(KEY)
    else window.localStorage.setItem(KEY, JSON.stringify({ startMs, endMs }))
  } catch {}
}

loadFromStorage()

/** 录音开始时调用（useRecorder.startRecording 成功后）。 */
export function markRecordingStart() {
  startMs = Date.now()
  endMs = null
  saveToStorage()
}

/** 录音停止时调用（收到 recording-stopped 事件时，含托盘/关窗兜底路径）。 */
export function markRecordingStop() {
  if (startMs != null) {
    endMs = Date.now()
    saveToStorage()
  }
}

/** 最近一次录音的起止（毫秒时间戳）。未录音过返回 null；进行中 endMs 取当前时刻。 */
export function getLastRecordingWindow(): { startMs: number; endMs: number } | null {
  if (startMs == null) return null
  return { startMs, endMs: endMs ?? Date.now() }
}

/** 是否存在「足够新鲜」的录音时间窗（默认 24 小时内结束），用于反馈表单默认选项。 */
export function hasRecentRecordingWindow(maxAgeMs: number = 24 * 3600 * 1000): boolean {
  if (startMs == null) return false
  const end = endMs ?? Date.now()
  return Date.now() - end <= maxAgeMs
}
