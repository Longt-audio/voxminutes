'use client'

import { useEffect, useMemo, useRef, useState } from 'react'
import { Button } from '@/components/ui/button'
import { Badge } from '@/components/ui/badge'
import { toast } from 'sonner'
import { useMessages } from '@/i18n/useMessages'
import {
  abandonRecoveryJob,
  cancelAllRetranscriptions,
  cancelRetranscriptionJob,
  confirmRetranscriptionJob,
  getRecordingState,
  getRetranscriptionQueue,
  onRetranscriptionProgress,
  onRetranscriptionQueueUpdated,
  recoverRetranscriptionOutputsLocally,
  retryFailedRetranscriptionJob,
} from '@/services/ipc'
import {
  countFailedChunks,
  formatMissingRanges,
  isWholeJobRedoRequired,
  jobHasLocalRecovery,
  recoveryFailureMessageKey,
  selectPendingRecoveryJobs,
  isSupersededRecovery,
} from '@/lib/retranscriptionQueue'
import { useRetranscriptionStore } from '@/stores/retranscriptionStore'
import type { RetranscriptionQueueJob } from '@/types'
import { QueueDialog } from './QueueDialog'

function folderName(path: string): string {
  const parts = path.split(/[\\/]/).filter(Boolean)
  return parts[parts.length - 1] || path
}

/** 历史页顶部的转写队列条：批量离线转写、当前任务与取消。 */
export function RetranscriptionQueueBar() {
  const t = useMessages()
  const [jobs, setJobs] = useState<RetranscriptionQueueJob[]>([])
  const [progress, setProgress] = useState<number | null>(null)
  const [dialogMode, setDialogMode] = useState<'bulk' | null>(null)
  const [pausedForRecording, setPausedForRecording] = useState(false)
  const [actionJobId, setActionJobId] = useState<string | null>(null)
  // 初始查询与实时事件共用版本号，旧查询响应不能覆盖较新的 queue event。
  const queueRevisionRef = useRef(0)

  useEffect(() => {
    let cancelled = false
    const initialRevision = queueRevisionRef.current
    getRetranscriptionQueue().then((list) => {
      if (cancelled || queueRevisionRef.current !== initialRevision) return
      setJobs(list)
      getRecordingState()
        .then((recording) => {
          if (!cancelled && queueRevisionRef.current === initialRevision) {
            setPausedForRecording(
              !!recording.is_recording && list.some((job) => job.status === 'pending' || job.status === 'running')
            )
          }
        })
        .catch(() => {})
    }).catch(() => {})
    let unlistenQueue: (() => void) | undefined
    let unlistenProgress: (() => void) | undefined
    onRetranscriptionQueueUpdated((update) => {
      queueRevisionRef.current += 1
      setJobs(update.jobs)
      setPausedForRecording(
        update.paused_for_recording ?? update.jobs.some((job) => job.pause_reason === 'recording')
      )
    })
      .then((fn) => { unlistenQueue = fn })
      .catch(() => {})
    onRetranscriptionProgress((p) => setProgress(p.progress_percentage))
      .then((fn) => { unlistenProgress = fn })
      .catch(() => {})

    return () => {
      cancelled = true
      unlistenQueue?.()
      unlistenProgress?.()
    }
  }, [])

  const running = jobs.find((job) => job.status === 'running')
  const pausedJob = jobs.find(
    (job) => job.pause_reason === 'recording' && (job.status === 'pending' || job.status === 'running')
  )
  const current = running ?? pausedJob
  const pending = jobs.filter((job) => job.status === 'pending').length
  const awaiting = useMemo(
    () => jobs.filter((job) => job.status === 'awaiting_confirmation'),
    [jobs]
  )
  const pendingRecovery = useMemo(() => selectPendingRecoveryJobs(jobs), [jobs])
  // Recovery rows have their own dedicated list below; keep the partial list to
  // canonical display-only partial results (retry failed + discard only).
  const partial = useMemo(
    () => jobs.filter((job) => job.status === 'partial' && !jobHasLocalRecovery(job)),
    [jobs]
  )
  const failed = useMemo(
    () => jobs.filter((job) => job.status === 'failed' && !jobHasLocalRecovery(job)).slice(-1)[0],
    [jobs]
  )
  const showPaused = pausedForRecording && (pending > 0 || !!running || !!pausedJob)
  const isResultExpired = (reason: string | null | undefined) =>
    reason === 'result_expired' || reason === 'idempotency_result_expired'

  const cancelCurrent = async () => {
    if (!current) return
    try {
      await cancelRetranscriptionJob(current.id)
    } catch (e) {
      toast.error(String(e))
    }
  }

  const cancelAll = async () => {
    try {
      await cancelAllRetranscriptions()
    } catch (e) {
      toast.error(String(e))
    }
  }

  /** Only a direct click reaches the confirmation IPC, which allows duplicate charging. */
  const confirmAwaiting = async (jobId: string) => {
    if (actionJobId) return
    const job = awaiting.find((item) => item.id === jobId)
    const wholeJob = isResultExpired(job?.pause_reason) && job?.redo_scope === 'whole_job'
    // Whole-job redo resends already-succeeded shards: require an explicit
    // second confirmation before sending allowWholeJobRedo:true.
    if (wholeJob && !window.confirm(t.histQueueResultExpiredWholeJobWarning)) return
    setActionJobId(jobId)
    try {
      await confirmRetranscriptionJob(jobId, { allowWholeJobRedo: wholeJob })
      toast.success(t.histQueueAwaitingConfirmed)
    } catch (e) {
      if (!wholeJob && isWholeJobRedoRequired(e)) {
        // Backend refused the safe-scope confirm and asks explicitly for a
        // whole-job redo (this may charge successful shards again).
        await refreshQueue()
        if (window.confirm(t.histQueueResultExpiredWholeJobWarning)) {
          try {
            await confirmRetranscriptionJob(jobId, { allowWholeJobRedo: true })
            toast.success(t.histQueueAwaitingConfirmed)
          } catch (retryError) {
            toast.error(String(retryError))
          }
        } else {
          toast.warning(t.histQueueWholeJobRedoRequired)
        }
        await refreshQueue()
      } else {
        toast.error(String(e))
        await refreshQueue()
      }
    } finally {
      setActionJobId(null)
    }
  }

  const retryPartial = async (jobId: string) => {
    if (actionJobId) return
    setActionJobId(jobId)
    try {
      await retryFailedRetranscriptionJob(jobId)
      toast.success(t.histQueueRetryStarted)
    } catch (e) {
      toast.error(String(e))
      // A 409 idempotency_result_expired can park the job as
      // awaiting_confirmation instead of leaving it partial; pull that state
      // in so the row stops offering failed-part retry.
      await refreshQueue()
    } finally {
      setActionJobId(null)
    }
  }

  const refreshQueue = async () => {
    try {
      const list = await getRetranscriptionQueue()
      queueRevisionRef.current += 1
      setJobs(list)
    } catch {
      // A queue-updated event may still deliver the new state.
    }
  }

  /** Cancel a parked awaiting_confirmation / partial job (explicit click only). */
  const discardParked = async (jobId: string) => {
    if (actionJobId) return
    setActionJobId(jobId)
    try {
      await cancelRetranscriptionJob(jobId)
      toast.success(t.histQueueCancelled)
      await refreshQueue()
    } catch (e) {
      toast.error(String(e))
      await refreshQueue()
    } finally {
      setActionJobId(null)
    }
  }

  /** Local-only output recovery: never calls a cloud model or charges again. */
  const recoverPartialLocally = async (jobId: string) => {
    if (actionJobId) return
    const recordingId = jobs.find((job) => job.id === jobId)?.recording_id
    setActionJobId(jobId)
    try {
      await recoverRetranscriptionOutputsLocally(jobId)
      toast.success(t.histQueueLocalRecoveryDone)
      await refreshQueue()
      useRetranscriptionStore.getState().notifyQueueChanged(recordingId)
    } catch (e) {
      // Conflicts keep the recoverable artifact; stale/consumed states are
      // reflected by refresh. Always use friendly copy, never raw error text.
      toast.error(t[recoveryFailureMessageKey(e)])
      await refreshQueue()
      useRetranscriptionStore.getState().notifyQueueChanged(recordingId)
    } finally {
      setActionJobId(null)
    }
  }

  /** Permanently abandon ONLY this pending local-recovery entry. */
  const abandonRecovery = async (jobId: string) => {
    if (actionJobId) return
    if (!window.confirm(t.histQueueAbandonRecoveryConfirm)) return
    const recordingId = jobs.find((job) => job.id === jobId)?.recording_id
    setActionJobId(jobId)
    try {
      await abandonRecoveryJob(jobId)
      toast.success(t.histQueueAbandonRecoveryDone)
      await refreshQueue()
      useRetranscriptionStore.getState().notifyQueueChanged(recordingId)
    } catch (e) {
      toast.error(String(e))
      await refreshQueue()
    } finally {
      setActionJobId(null)
    }
  }

  const pauseReasonLabel = (reason: string | null | undefined): string => {
    switch (reason) {
      case 'legacy_unknown_billing':
        return t.histQueuePauseLegacyUnknownBilling
      case 'account_mismatch':
        return t.histQueuePauseAccountMismatch
      case 'audio_mismatch':
        return t.histQueuePauseAudioMismatch
      case 'model_mismatch':
        return t.histQueuePauseModelMismatch
      case 'language_mismatch':
        return t.histQueuePauseLanguageMismatch
      case 'slicing_version_mismatch':
        return t.histQueuePauseSlicingVersionMismatch
      case 'checkpoint_corrupt':
        return t.histQueuePauseCheckpointCorrupt
      case 'checkpoint_missing':
        return t.histQueuePauseCheckpointMissing
      case 'checkpoint_version_mismatch':
        return t.histQueuePauseCheckpointVersionMismatch
      case 'checkpoint_stale':
        return t.histQueuePauseCheckpointStale
      case 'service_mismatch':
        return t.histQueuePauseServiceMismatch
      case 'result_expired':
      case 'idempotency_result_expired':
        return t.histQueuePauseResultExpired
      default:
        return t.histQueuePauseOther
    }
  }

  return (
    <div className="max-h-[28vh] overflow-y-auto custom-scrollbar min-w-0 flex-1">
      <div className="flex items-center gap-2 flex-wrap">
        {(showPaused || running || pending > 0 || awaiting.length > 0 || partial.length > 0) && (
          <span className="text-xs font-medium">{t.histQueueTitle}</span>
        )}
        {showPaused ? (
          <Badge variant="warning">{t.histQueuePausedRecording}</Badge>
        ) : running ? (
          <Badge variant="secondary">
            {t.histQueueRunning.replace('{n}', progress != null ? `${Math.round(progress)}%` : '1')}
          </Badge>
        ) : (
          <span className="text-xs text-muted-foreground">{t.histQueueIdle}</span>
        )}
        {pending > 0 && (
          <Badge variant="outline">{t.histQueuePending.replace('{n}', String(pending))}</Badge>
        )}
        {awaiting.length > 0 && <Badge variant="warning">{t.histQueueAwaitingConfirmation}</Badge>}
        {partial.length > 0 && <Badge variant="warning">{t.histQueuePartialTitle}</Badge>}
        <div className="ml-auto flex flex-wrap justify-end items-center gap-2">
          <Button size="sm" variant="outline" onClick={() => setDialogMode('bulk')}>
            {t.histQueueBatch}
          </Button>
          {current && (running || showPaused) && (
            <Button size="sm" variant="destructive" onClick={cancelCurrent}>
              {t.histQueueCancelCurrent}
            </Button>
          )}
          {(pending > 0 || awaiting.length > 0 || partial.length > 0) && (
            <Button size="sm" variant="ghost" onClick={cancelAll}>
              {t.histQueueCancelAll}
            </Button>
          )}
        </div>
      </div>
      {current && (running || showPaused) && (
        <div className="mt-1 text-xs text-muted-foreground truncate">
          {folderName(current.folder_path)}
          {running && !showPaused && progress != null ? ` · ${Math.round(progress)}%` : ''}
          {showPaused ? ` · ${t.histQueuePausedRecording}` : ''}
        </div>
      )}
      {failed && (
        <div className="mt-1 text-xs text-destructive truncate" title={failed.error || ''}>
          {folderName(failed.folder_path)} · {t.histQueueFailed}
          {failed.error ? `: ${failed.error}` : ''}
        </div>
      )}

      {pendingRecovery.length > 0 && (
        <div className="mt-1.5 space-y-1 rounded-md border border-amber-300 bg-amber-50 px-2 py-1.5 text-xs text-amber-900">
          <div className="font-medium">{t.histQueueRecoveryTitle}</div>
          {pendingRecovery.map((job) => {
            const superseded = isSupersededRecovery(job, jobs)
            const ranges = formatMissingRanges(job.missing_ranges)
            const failedChunks = countFailedChunks(job.failed_chunks)
            return (
              <div
                key={job.id}
                className="space-y-0.5 border-t border-amber-200/70 pt-1 first:border-t-0 first:pt-0"
              >
                <div className="flex flex-wrap items-center gap-2">
                  <span className="min-w-0 flex-1 truncate" title={job.folder_path}>
                    {folderName(job.folder_path)}
                    {!superseded && ` · ${job.status === 'failed' ? t.histQueueRecoveryFailedLabel : t.histQueueRecoveryPartialLabel}`}
                  </span>
                  {superseded ? (
                    <span className="text-xs">{t.histOutdatedRecovery}</span>
                  ) : (
                    <Button
                      size="sm"
                      variant="outline"
                      className="h-7 shrink-0 px-2 text-xs"
                      disabled={actionJobId !== null}
                      onClick={() => void recoverPartialLocally(job.id)}
                    >
                      {t.histQueueRecoverLocally}
                    </Button>
                  )}
                  <Button
                    size="sm"
                    variant="ghost"
                    className="h-6 shrink-0 px-2 text-xs"
                    disabled={actionJobId !== null}
                    onClick={() => void abandonRecovery(job.id)}
                  >
                    {t.histQueueAbandonRecovery}
                  </Button>
                </div>
                {!superseded && (ranges || failedChunks > 0) && (
                  <div className="leading-relaxed">
                    {ranges ? t.histQueuePartialMissing.replace('{ranges}', ranges) : ''}
                    {ranges && failedChunks > 0 ? ' · ' : ''}
                    {failedChunks > 0
                      ? t.histQueuePartialFailedChunks.replace('{n}', String(failedChunks))
                      : ''}
                  </div>
                )}
              </div>
            )
          })}
        </div>
      )}

      {awaiting.length > 0 && (
        <div className="mt-1.5 space-y-1 rounded-md border border-amber-300 bg-amber-50 px-2 py-1.5 text-xs text-amber-900">
          <div className="font-medium">{t.histQueueAwaitingTitle}</div>
          <div className="leading-relaxed">{t.histQueueAwaitingWarning}</div>
          {awaiting.map((job) => {
            const expired = isResultExpired(job.pause_reason)
            const wholeJob = expired && job.redo_scope === 'whole_job'
            return (
              <div key={job.id} className="space-y-0.5">
                <div className="flex flex-wrap items-center gap-2">
                  <span className="min-w-0 flex-1 truncate">
                    {folderName(job.folder_path)}
                    {job.pause_reason ? ` · ${pauseReasonLabel(job.pause_reason)}` : ''}
                  </span>
                  <Button
                    size="sm"
                    variant="outline"
                    className="h-6 shrink-0 px-2 text-xs"
                    disabled={actionJobId !== null}
                    onClick={() => void confirmAwaiting(job.id)}
                  >
                    {wholeJob ? t.histQueueConfirmWholeJobRedo : t.histQueueConfirmAwaiting}
                  </Button>
                  <Button
                    size="sm"
                    variant="ghost"
                    className="h-6 shrink-0 px-2 text-xs"
                    disabled={actionJobId !== null}
                    onClick={() => void discardParked(job.id)}
                  >
                    {t.histQueueDiscardParked}
                  </Button>
                </div>
                {expired && (
                  <div className="leading-relaxed">
                    {job.redo_scope === 'completed_shards'
                      ? t.histQueueResultExpiredSafeWarning
                      : job.redo_scope === 'whole_job'
                        ? t.histQueueResultExpiredWholeJobWarning
                        : t.histQueueAwaitingResultExpiredWarning}
                  </div>
                )}
              </div>
            )
          })}
        </div>
      )}

      {partial.map((job) => {
        const ranges = formatMissingRanges(job.missing_ranges)
        const failedChunks = countFailedChunks(job.failed_chunks)
        return (
          <div
            key={job.id}
            className="mt-1.5 rounded-md border border-amber-300 bg-amber-50 px-2 py-1.5 text-xs text-amber-900"
          >
            <div className="flex flex-wrap items-center gap-2">
              <span className="min-w-0 flex-1 truncate">
                {folderName(job.folder_path)} · {t.histQueuePartialTitle}
              </span>
              <Button
                size="sm"
                variant="outline"
                className="h-6 shrink-0 px-2 text-xs"
                disabled={actionJobId !== null}
                onClick={() => void retryPartial(job.id)}
              >
                {t.histQueueRetryFailed}
              </Button>
              <Button
                size="sm"
                variant="ghost"
                className="h-6 shrink-0 px-2 text-xs"
                disabled={actionJobId !== null}
                onClick={() => void discardParked(job.id)}
              >
                {t.histQueueDiscardParked}
              </Button>
            </div>
            <div className="mt-0.5 leading-relaxed">
              {ranges
                ? t.histQueuePartialMissing.replace('{ranges}', ranges)
                : t.histQueuePartialNoRanges}
              {failedChunks > 0
                ? ` · ${t.histQueuePartialFailedChunks.replace('{n}', String(failedChunks))}`
                : ''}
            </div>
          </div>
        )
      })}

      <QueueDialog
        open={dialogMode !== null}
        onOpenChange={(open) => {
          if (!open) setDialogMode(null)
        }}
        mode={dialogMode ?? 'bulk'}
      />
    </div>
  )
}
