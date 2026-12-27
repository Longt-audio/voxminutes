'use client'

import { useEffect, useMemo, useState } from 'react'
import { Loader2 } from 'lucide-react'
import { toast } from 'sonner'
import type { RecordingListItem, RetranscriptionBatchPreview, RetranscriptionQueueJob } from '@/types'
import {
  enqueueSelectedRetranscriptions,
  enqueueUntranscribedRecordings,
  getRetranscriptionQueue,
  previewUntranscribedRecordings,
} from '@/services/ipc'
import { AsrLanguagePicker } from '@/components/models/AsrLanguagePicker'
import { AsrModelPicker, normalizeAsrModelName, useAsrModelOptions } from '@/components/models/AsrModelPicker'
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from '@/components/ui/dialog'
import { Button } from '@/components/ui/button'
import { Badge } from '@/components/ui/badge'
import { useMessages } from '@/i18n/useMessages'
import { useHistoryFormat } from './format'
import {
  formatEnqueueSkipReasons,
  queueActionErrorMessageKey,
  requestStartupRecoveryRefresh,
  summarizeEnqueueResult,
} from '@/lib/retranscriptionQueue'

export type QueueDialogMode = 'selected' | 'bulk'

interface QueueDialogProps {
  open: boolean
  onOpenChange: (open: boolean) => void
  mode: QueueDialogMode
  /** selected 模式的选中项；组件按创建时间从旧到新展示并入队 */
  recordings?: RecordingListItem[]
  onSuccess?: () => void
}

/** 多选入队和全局批量共用的模型/语言确认弹窗。 */
export function QueueDialog({ open, onOpenChange, mode, recordings = [], onSuccess }: QueueDialogProps) {
  const t = useMessages()
  const fmt = useHistoryFormat()
  const asrOptions = useAsrModelOptions('offline')
  const [modelChoice, setModelChoice] = useState('')
  const [language, setLanguage] = useState('auto')
  const [submitting, setSubmitting] = useState(false)
  const [preview, setPreview] = useState<RetranscriptionBatchPreview | null>(null)
  const [queueJobs, setQueueJobs] = useState<RetranscriptionQueueJob[]>([])

  const sorted = useMemo(
    () => [...recordings].sort((a, b) => a.created_at.localeCompare(b.created_at) || a.id.localeCompare(b.id)),
    [recordings]
  )
  const queuedIds = useMemo(
    () => new Set(queueJobs.filter((job) => job.status === 'pending' || job.status === 'running').map((job) => job.recording_id)),
    [queueJobs]
  )
  const offlineCount = sorted.filter((recording) => recording.has_offline).length
  const defaultModel = asrOptions.defaultChoice()

  useEffect(() => {
    if (!open) return
    let active = true
    setSubmitting(false)
    setModelChoice('')
    setLanguage('auto')
    setPreview(null)
    setQueueJobs([])

    if (mode === 'bulk') {
      previewUntranscribedRecordings()
        .then((value) => {
          if (active) setPreview(value)
        })
        .catch((error) => {
          if (!active) return
          toast.error(t[queueActionErrorMessageKey(error, 'histQueueEnqueueFailed')])
          requestStartupRecoveryRefresh(error)
          onOpenChange(false)
        })
    } else if (mode === 'selected') {
      getRetranscriptionQueue()
        .then((jobs) => {
          if (active) setQueueJobs(jobs)
        })
        .catch(() => {})
    }
    return () => {
      active = false
    }
    // 每次打开都重新读取后端预览/队列，避免把旧数量当成真值。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, mode])

  useEffect(() => {
    if (open && !modelChoice && defaultModel) setModelChoice(defaultModel)
  }, [open, modelChoice, defaultModel])

  const handleConfirm = async () => {
    if (submitting) return
    if (!modelChoice || !asrOptions.isValid(modelChoice)) {
      toast.error(t.histRetranscribeNoModel)
      return
    }
    const normalized = normalizeAsrModelName(modelChoice)
    const isRemote = normalized === 'remote'
    const model = isRemote ? asrOptions.remoteAsr.value : normalized
    const provider = isRemote ? 'remote' : normalized.startsWith('x-asr-') ? 'x-asr' : 'sherpaonnx'
    if (!model) {
      toast.error(t.histRetranscribeNoModel)
      return
    }

    setSubmitting(true)
    try {
      const summary = mode === 'selected'
        ? summarizeEnqueueResult(
            await enqueueSelectedRetranscriptions(sorted.map((recording) => recording.id), model, provider, language)
          )
        : summarizeEnqueueResult(await enqueueUntranscribedRecordings(model, provider, language))
      const reasonsText = summary.skipped > 0 ? formatEnqueueSkipReasons(t, summary.reasons) : ''
      const skipDescription = reasonsText
        ? { description: t.histQueueSkipReasonsLabel.replace('{reasons}', reasonsText) }
        : undefined

      if (summary.enqueued === 0 && summary.skipped === 0) {
        if (mode === 'bulk') toast.info(t.histQueueBatchNone)
        else toast.info(t.histQueueEnqueueResult.replace('{enqueued}', '0').replace('{skipped}', '0'))
      } else if (summary.skipped > 0) {
        // Partial/total skip: report both counts and localized reason breakdown.
        const message = t.histQueueEnqueueResult
          .replace('{enqueued}', String(summary.enqueued))
          .replace('{skipped}', String(summary.skipped))
        if (summary.enqueued > 0) toast.warning(message, skipDescription)
        else toast.info(message, skipDescription)
      } else if (mode === 'selected') {
        toast.success(t.histQueueEnqueueResult.replace('{enqueued}', String(summary.enqueued)).replace('{skipped}', '0'))
      } else {
        toast.success(t.histQueueBatchStarted.replace('{n}', String(summary.enqueued)))
      }
      onOpenChange(false)
      onSuccess?.()
    } catch (error) {
      toast.error(t[queueActionErrorMessageKey(error, 'histQueueEnqueueFailed')])
      requestStartupRecoveryRefresh(error)
    } finally {
      setSubmitting(false)
    }
  }

  const title = mode === 'selected' ? t.histQueueAddTitle : t.histQueueBatch
  const confirmLabel = mode === 'selected' ? t.histQueueConfirmSelected : t.histQueueConfirmBulk
  const confirmDisabled =
    submitting ||
    !modelChoice ||
    !asrOptions.isValid(modelChoice) ||
    (mode === 'selected' && sorted.length === 0) ||
    (mode === 'bulk' && (preview === null || preview.enqueueable === 0))

  return (
    <Dialog open={open} onOpenChange={(next) => !submitting && onOpenChange(next)}>
      <DialogContent className="flex max-h-[92vh] max-w-2xl flex-col gap-3 overflow-hidden">
        <DialogHeader>
          <DialogTitle className="text-base">{title}</DialogTitle>
          <DialogDescription className="text-xs">
            {mode === 'selected'
              ? t.histQueueSelectedScope.replace('{n}', String(sorted.length))
              : preview === null
                ? t.histQueuePreviewLoading
                : t.histQueueBulkScope.replace('{n}', String(preview.enqueueable))}
          </DialogDescription>
        </DialogHeader>
        <div className="min-h-0 space-y-3 overflow-y-auto px-1.5 py-1 custom-scrollbar">
          {mode === 'selected' && (
            <>
              <div className="max-h-[180px] overflow-y-auto custom-scrollbar rounded-md border divide-y">
                {sorted.map((recording, index) => (
                  <div key={recording.id} className="flex items-center gap-2 px-3 py-2">
                    <span className="w-4 shrink-0 text-right text-xs text-muted-foreground">{index + 1}.</span>
                    <div className="min-w-0 flex-1">
                      <div className="truncate text-xs font-medium">{recording.title}</div>
                      <div className="text-xs text-muted-foreground">{fmt.formatCreatedAtFull(recording.created_at)}</div>
                    </div>
                    <div className="flex shrink-0 flex-wrap justify-end gap-1">
                      {recording.has_offline && <Badge variant="success" className="px-1.5 py-0 text-[10px]">{t.histOfflineReady}</Badge>}
                      {!recording.folder_path && <Badge variant="warning" className="px-1.5 py-0 text-[10px]">{t.histFileMissing}</Badge>}
                      {queuedIds.has(recording.id) && <Badge variant="secondary" className="px-1.5 py-0 text-[10px]">{t.histQueueAlreadyQueued}</Badge>}
                    </div>
                  </div>
                ))}
              </div>
              <p className="text-xs leading-relaxed text-muted-foreground">{t.histQueueSkipHint}</p>
              {offlineCount > 0 && (
                <p className="rounded-md bg-amber-50 px-3 py-2 text-xs leading-relaxed text-amber-800">
                  {t.histQueueRetranscribeWarning.replace('{n}', String(offlineCount))}
                </p>
              )}
            </>
          )}

          {mode === 'bulk' && (
            <div className="space-y-1.5 rounded-md bg-muted/40 px-3 py-2 text-xs leading-relaxed text-muted-foreground">
              <p>{t.histQueueBulkRealtime}</p>
              <p>{t.histQueueOrder}</p>
              {preview && preview.skipped > 0 && (
                <p>
                  {t.histQueueBulkSkipDetail
                    .replace('{candidates}', String(preview.candidates))
                    .replace('{skipped}', String(preview.skipped))}
                </p>
              )}
              {preview?.enqueueable === 0 && <p>{t.histQueueBatchNone}</p>}
            </div>
          )}
          {mode === 'selected' && <p className="text-xs text-muted-foreground">{t.histQueueOrder}</p>}

          <div className="space-y-2">
            <div className="text-xs font-medium">{t.histOfflineAsrModelLabel}</div>
            <AsrModelPicker
              value={modelChoice}
              onChange={setModelChoice}
              scene="offline"
              showLanguagePicker={false}
              language={language}
              onLanguageChange={setLanguage}
            />
          </div>
        </div>
        <div className="flex shrink-0 flex-wrap items-center justify-end gap-2 border-t pt-3">
          <AsrLanguagePicker
            className="mr-auto"
            value={language}
            onChange={setLanguage}
            supported={asrOptions.supportedLanguages(modelChoice)}
            showSupported={false}
          />
          <Button variant="ghost" size="sm" onClick={() => onOpenChange(false)} disabled={submitting}>
            {t.comCancel}
          </Button>
          <Button size="sm" className="gap-1.5" onClick={handleConfirm} disabled={confirmDisabled}>
            {submitting && <Loader2 className="h-3.5 w-3.5 animate-spin" />}
            {confirmLabel}
          </Button>
        </div>
      </DialogContent>
    </Dialog>
  )
}
