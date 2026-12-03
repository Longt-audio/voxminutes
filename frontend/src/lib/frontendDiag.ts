// src/lib/frontendDiag.ts
//
// 前端状态快照（2026-10-16，C4）：诊断包此前**只有 Rust 后端日志**，
// 「我点停止没反应」这类投诉的争议点全在前端却结构性失明（后端日志证明后端在正常干活）。
// 这里维护一个内存环形缓冲（不落盘、不含转写正文/用户内容），反馈提交时由
// FeedbackSection 拼进 diag_log —— 只记状态与事件类型，隐私安全。

import { useAppStore } from '@/state'
import { useLanguageStore } from '@/stores/languageStore'

export interface FrontendDiagEvent {
  /** 事件发生时刻（Date.now()） */
  t: number
  kind: string
  detail?: string
}

const MAX_EVENTS = 60
const events: FrontendDiagEvent[] = []

/** 记录一条前端诊断事件（环形缓冲：最多保留最近 60 条）。 */
export function recordDiagEvent(kind: string, detail?: string) {
  events.push({
    t: Date.now(),
    kind,
    ...(detail ? { detail: String(detail).slice(0, 160) } : {}),
  })
  if (events.length > MAX_EVENTS) {
    events.splice(0, events.length - MAX_EVENTS)
  }
}

/** 生成给网关反馈附带的「前端状态快照」文本（无用户内容）。 */
export function buildFrontendDiagSnapshot(): string {
  const s = useAppStore.getState()
  const now = Date.now()
  const lines: string[] = []
  lines.push('==== 前端状态快照（提交反馈时生成）====')
  lines.push(`时间: ${new Date(now).toLocaleString()}`)
  lines.push(
    `录音状态: isRecording=${s.isRecording} isPaused=${s.isPaused} isProcessing=${s.isProcessing} asrStopReason=${s.asrStopReason ?? 'null'}`
  )
  lines.push(
    `转写计数: transcripts=${s.transcripts.length} translations=${s.translations.size} partialTranslations=${s.partialTranslations.size}`
  )
  lines.push(`活跃段落数: paragraphStarts=${Object.keys(s.paragraphStarts).length}`)
  lines.push(
    `界面语言: ${useLanguageStore.getState().language} · 会议名: ${s.meetingName ?? '-'}`
  )
  lines.push(`最近事件（新→旧，最多 ${MAX_EVENTS} 条，相对秒数）:`)
  if (events.length === 0) {
    lines.push('  （本次运行没有记录到事件）')
  } else {
    for (let i = events.length - 1; i >= 0; i--) {
      const e = events[i]
      const ago = ((now - e.t) / 1000).toFixed(1)
      lines.push(`  -${ago}s ${e.kind}${e.detail ? ` · ${e.detail}` : ''}`)
    }
  }
  return lines.join('\n')
}
