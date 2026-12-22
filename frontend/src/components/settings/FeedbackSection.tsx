'use client'

import { useCallback, useEffect, useState } from 'react'
import { toast } from 'sonner'
import { open as openDialog } from '@tauri-apps/plugin-dialog'
import {
  submitFeedback,
  collectDiagLogRange,
  collectManualLogs,
  getLogDir,
  openLogFolder,
  type DiagLogRange,
} from '@/services/ipc'
import { Button } from '@/components/ui/button'
import { useMessages } from '@/i18n/useMessages'
import { buildFrontendDiagSnapshot } from '@/lib/frontendDiag'
import { planFeedbackAttachments } from '@/lib/feedbackAttachments'
import { getLastRecordingWindow, hasRecentRecordingWindow } from '@/lib/lastRecordingWindow'
import { useFeedbackDraftStore, type FeedbackLogRange } from '@/stores/feedbackDraftStore'

/** 日志附加范围下拉框的取值。 */
type LogRangeKey = FeedbackLogRange

function toDiagRange(key: LogRangeKey): DiagLogRange {
  if (key === 'recording') {
    const w = getLastRecordingWindow()
    return w ? { sinceMs: w.startMs, untilMs: w.endMs } : { maxFiles: 5 }
  }
  return key === 'day' ? { sinceHours: 24 } : { maxFiles: Number(key) }
}

/** 取路径末段做展示（同时兼容 macOS/Linux 的 / 与 Windows 的 \）。 */
function baseName(p: string): string {
  return p.split(/[\\/]/).filter(Boolean).pop() ?? p
}

/**
 * 意见反馈（用户中心右侧栏卡片）：内容 + 截图 + 联系方式 + 诊断日志 + 提交。
 *
 * 诊断日志（默认不附带，必须由用户主动勾选；可选范围 + 支持手动附加日志文件）：
 * 软件发布后我们拿不到用户机器上的日志文件，用户口述的「识别不了了」又不带关键信息
 * （关闭码、重连次数、看门狗判定）。勾选后才会由 Rust 侧收集最近日志尾部（仅元数据，
 * 不含转写/翻译正文），也可以用下拉框改附加范围（最近 1/2/5 次运行、最近一天），
 * 或通过「附加日志文件…」手动挑文件（对话框默认定位到应用日志目录，多选 .log，
 * 同样脱敏后并入上传）。
 */
export function FeedbackSection() {
  const t = useMessages()
  const feedback = useFeedbackDraftStore((s) => s.feedback)
  const screenshot = useFeedbackDraftStore((s) => s.screenshot)
  const contact = useFeedbackDraftStore((s) => s.contact)
  const attachLog = useFeedbackDraftStore((s) => s.attachLog)
  const logRange = useFeedbackDraftStore((s) => s.logRange)
  const manualLogPaths = useFeedbackDraftStore((s) => s.manualLogPaths)
  const setFeedback = useFeedbackDraftStore((s) => s.setFeedback)
  const setScreenshot = useFeedbackDraftStore((s) => s.setScreenshot)
  const setContact = useFeedbackDraftStore((s) => s.setContact)
  const setAttachLog = useFeedbackDraftStore((s) => s.setAttachLog)
  const setLogRange = useFeedbackDraftStore((s) => s.setLogRange)
  const addManualLogPaths = useFeedbackDraftStore((s) => s.addManualLogPaths)
  const removeManualLogPath = useFeedbackDraftStore((s) => s.removeManualLogPath)
  const clearAfterSuccessfulSubmit = useFeedbackDraftStore((s) => s.clearAfterSuccessfulSubmit)
  // diagLog 可重建、submitting 是瞬时状态，继续留在组件内。
  const [diagLog, setDiagLog] = useState<string | null>(null)
  const [submitting, setSubmitting] = useState(false)
  // The recording window is stored locally and is unavailable in exported HTML.
  const [mounted, setMounted] = useState(false)
  useEffect(() => setMounted(true), [])

  useEffect(() => {
    let cancelled = false
    if (!attachLog) {
      setDiagLog(null)
      return () => { cancelled = true }
    }
    // A range change invalidates the previously collected text; never submit
    // a wider window than the one currently selected while the new one loads.
    setDiagLog(null)
    collectDiagLogRange(toDiagRange(logRange))
      .then((value) => { if (!cancelled) setDiagLog(value) })
      .catch(() => { if (!cancelled) setDiagLog(null) })
    return () => { cancelled = true }
  }, [attachLog, logRange])

  const handleScreenshot = (e: React.ChangeEvent<HTMLInputElement>) => {
    const file = e.target.files?.[0]
    if (!file) return
    const reader = new FileReader()
    reader.onload = () => setScreenshot(reader.result as string)
    reader.readAsDataURL(file)
    e.target.value = ''
  }

  /** 「附加日志文件…」：文件对话框默认定位到应用日志目录（Rust 侧定位，macOS/Windows/dev 通用），多选 .log。 */
  const handlePickLogs = useCallback(async () => {
    try {
      const logDir = await getLogDir().catch(() => null)
      const picked = await openDialog({
        multiple: true,
        defaultPath: logDir ?? undefined,
        filters: [{ name: 'Log', extensions: ['log'] }],
      })
      if (!picked) return
      const paths = (Array.isArray(picked) ? picked : [picked]).filter(
        (p): p is string => typeof p === 'string' && !!p
      )
      if (!paths.length) return
      addManualLogPaths(paths)
    } catch (e) {
      toast.error(String(e))
    }
  }, [addManualLogPaths])

  const handleSubmit = async () => {
    if (!feedback.trim()) {
      toast.error(t.accFeedbackEmpty)
      return
    }
    setSubmitting(true)
    try {
      const attachments = planFeedbackAttachments({ attachLog, manualLogPaths, screenshot })
      // 自动日志：优先用预收集的；还没收集好（或失败）且用户勾选了，就现场再试一次，
      // 仍拿不到就当没勾选（收集函数本身也只在极端情况下抛）
      const parts: string[] = []
      if (attachments.collectAutoLog) {
        const auto = diagLog ?? (await collectDiagLogRange(toDiagRange(logRange)).catch(() => null))
        if (auto) parts.push(auto)
      }
      if (attachments.collectFrontendSnapshot) {
        // 前端状态快照（2026-10-16，C4）：诊断包此前只有 Rust 日志，
        // 「点停止没反应」这类争议全在前端 —— 附带快照让后端日志与前端状态对齐。
        parts.push(buildFrontendDiagSnapshot())
      }
      // 手动附加的日志文件：Rust 侧读取 + 脱敏，头部标注「用户手动附加」
      if (attachments.manualLogPaths.length) {
        const manual = await collectManualLogs(attachments.manualLogPaths).catch(() => null)
        if (manual) parts.push(manual)
      }
      const log = parts.length ? parts.join('\n') : null
      await submitFeedback(feedback.trim(), attachments.screenshot, contact.trim() || null, log)
      toast.success(t.accFeedbackSent)
      clearAfterSuccessfulSubmit()
    } catch (e) {
      toast.error(t.accFeedbackFailed.replace('{error}', String(e)))
    } finally {
      setSubmitting(false)
    }
  }

  return (
    <div className="rounded-xl border border-input/75 p-4">
      <div className="text-sm font-medium">{t.accFeedback}</div>
      <textarea
        className="mt-2 h-24 w-full rounded-md border border-input bg-background p-2 text-sm"
        value={feedback}
        onChange={(e) => setFeedback(e.target.value)}
        placeholder={t.accFeedbackPlaceholder}
      />
      {/* 截图附件：标注清楚是「附加截图」，避免与下方的日志文件混淆 */}
      <div className="mt-2 flex flex-wrap items-center gap-2 text-xs">
        <label className="relative cursor-pointer rounded-md bg-muted/70 px-2.5 py-1.5 hover:bg-accent focus-within:ring-2 focus-within:ring-ring">
          {t.accScreenshotAttach}
          <input type="file" className="sr-only" accept="image/*" onChange={handleScreenshot} />
        </label>
        {screenshot && (
          <>
            <span className="text-muted-foreground">{t.accScreenshotAttached}</span>
            <button
              type="button"
              className="shrink-0 px-1 text-muted-foreground/70 hover:text-foreground"
              title={t.comClose}
              aria-label={t.comClose}
              onClick={() => setScreenshot(null)}
            >
              ×
            </button>
          </>
        )}
      </div>
      {/* 手动附加日志文件：对话框默认定位到应用日志目录，多选 .log，可逐个移除 */}
      <div className="mt-2 flex flex-col gap-1">
        <div className="flex flex-wrap items-center gap-2">
          <Button
            variant="outline"
            size="sm"
            className="h-7 w-fit px-2 text-xs"
            disabled={!attachLog}
            onClick={handlePickLogs}
          >
            {t.accAttachLogs}
          </Button>
          {/* 一键打开日志文件夹：用户报障时不用自己去找 %LOCALAPPDATA%\VoxMinutes\logs */}
          <Button
            variant="outline"
            size="sm"
            className="h-7 w-fit px-2 text-xs"
            onClick={() => {
              openLogFolder()
                .then((p) => toast.success(p))
                .catch((e) => toast.error(String(e)))
            }}
          >
            {t.accOpenLogFolder}
          </Button>
        </div>
        {manualLogPaths.length > 0 && (
          <div className="flex flex-col gap-0.5">
            {manualLogPaths.map((p) => (
              <div key={p} className="flex items-center gap-1 text-xs text-muted-foreground">
                <span className="min-w-0 flex-1 truncate" title={p}>
                  {baseName(p)}
                </span>
                <button
                  type="button"
                  className="shrink-0 px-1 text-muted-foreground/70 hover:text-foreground"
                  onClick={() => removeManualLogPath(p)}
                >
                  ×
                </button>
              </div>
            ))}
          </div>
        )}
      </div>
      <input
        className="mt-2 w-full rounded-md border border-input bg-background p-2 text-sm"
        type="email"
        value={contact}
        onChange={(e) => setContact(e.target.value)}
        placeholder={t.accContact}
      />
      {/* 2026-10-02 用户要求：反馈只收邮箱，并说明「为什么值得留」——
          ① 邮箱是唯一能回复到人的方式（此前后台大量反馈没留联系方式，想回复都找不到人）
          ② 问题被采纳额外送 20 积分（积分由管理员通过邮箱发放） */}
      <p className="mt-1.5 text-xs leading-relaxed text-muted-foreground">{t.accContactHint}</p>
      {/* 自动附加日志 + 范围下拉（最近 1/2/5 次运行、最近一天） */}
      <div className="mt-3 flex flex-wrap items-center gap-2 text-xs text-muted-foreground">
        <label className="flex min-w-[130px] flex-1 items-center gap-2">
          <input type="checkbox" checked={attachLog} onChange={(e) => setAttachLog(e.target.checked)} />
          <span className="min-w-0">{t.accDiagAttach}</span>
        </label>
        <select
          className="h-6 shrink-0 rounded-md border border-input bg-background px-1 text-xs"
          value={logRange}
          disabled={!attachLog}
          onChange={(e) => setLogRange(e.target.value as LogRangeKey)}
        >
          <option value="1">{t.accDiagRange1}</option>
          <option value="2">{t.accDiagRange2}</option>
          <option value="5">{t.accDiagRange5}</option>
          <option value="day">{t.accDiagRangeDay}</option>
          {mounted && hasRecentRecordingWindow() && (
            <option value="recording">{t.accDiagRangeRecording}</option>
          )}
        </select>
      </div>
      <Button className="mt-3" disabled={submitting} onClick={handleSubmit}>
        {submitting ? t.comLoading : t.accSubmit}
      </Button>
      <p className="mt-3 text-xs text-muted-foreground/80">{t.accLogHint}</p>
    </div>
  )
}
