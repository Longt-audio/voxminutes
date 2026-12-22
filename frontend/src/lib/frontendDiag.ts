// src/lib/frontendDiag.ts
//
// 前端状态快照（2026-10-16，C4）：诊断包此前**只有 Rust 后端日志**，
// 「我点停止没反应」这类投诉的争议点全在前端却结构性失明（后端日志证明后端在正常干活）。
// 这里维护一个内存环形缓冲（不落盘、不含转写正文/用户内容），反馈提交时由
// FeedbackSection 拼进 diag_log —— 只记状态、计数与事件类型，隐私安全。
//
// Privacy (P0-1): event details use a strict allowlist and the formatter never
// accepts transcript / translation / meeting-title text. The meeting name was
// previously printed here and could leak user content.

import { useAppStore } from '@/state'
import { useLanguageStore } from '@/stores/languageStore'
import {
  FRONTEND_DIAG_MAX_EVENTS,
  formatFrontendDiagSnapshot,
  sanitizeDiagDetail,
  sanitizeDiagKind,
  type FrontendDiagEvent,
} from './frontendDiagSnapshot'

export type { FrontendDiagEvent } from './frontendDiagSnapshot'

const events: FrontendDiagEvent[] = []

/** 记录一条前端诊断事件（环形缓冲：最多保留最近 60 条；detail 走白名单）。 */
export function recordDiagEvent(kind: string, detail?: string) {
  const safeKind = sanitizeDiagKind(kind)
  if (!safeKind) return
  const safeDetail = sanitizeDiagDetail(detail)
  events.push({
    t: Date.now(),
    kind: safeKind,
    ...(safeDetail ? { detail: safeDetail } : {}),
  })
  if (events.length > FRONTEND_DIAG_MAX_EVENTS) {
    events.splice(0, events.length - FRONTEND_DIAG_MAX_EVENTS)
  }
}

/** 生成给网关反馈附带的「前端状态快照」文本（仅元数据，无用户内容）。 */
export function buildFrontendDiagSnapshot(): string {
  const s = useAppStore.getState()
  return formatFrontendDiagSnapshot({
    now: Date.now(),
    language: useLanguageStore.getState().language,
    isRecording: s.isRecording,
    isPaused: s.isPaused,
    isProcessing: s.isProcessing,
    asrStopReason: s.asrStopReason,
    transcripts: s.transcripts,
    translations: s.translations,
    partialTranslations: s.partialTranslations,
    paragraphStarts: s.paragraphStarts,
    events,
    // meetingName intentionally omitted: it is user content.
  })
}
