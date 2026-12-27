'use client'

import { useCallback, useEffect, useRef, useState } from 'react'
import { toast } from 'sonner'
import { Loader2, Pencil, RefreshCw, UsersRound } from 'lucide-react'
import {
  apiGetRecordings,
  apiGetRecording,
  apiSaveRecordingTitle,
  apiDeleteRecording,
  startRetranscription,
  sherpaOnnxGetModels,
  cancelRetranscription,
} from '@/services/ipc'
import type { RecordingDetails, RecordingListItem } from '@/types'
import { useAppStore } from '@/state'
import { HistoryList } from '@/components/history/HistoryList'
import { RetranscriptionQueueBar } from '@/components/history/RetranscriptionQueueBar'
import { RecordingDetail, type ResultTab } from '@/components/history/RecordingDetail'
import { ImportButton } from '@/components/history/ImportButton'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
  DialogDescription,
} from '@/components/ui/dialog'
import { AsrLanguagePicker } from '@/components/models/AsrLanguagePicker'
import { AsrModelPicker, useAsrModelOptions, normalizeAsrModelName } from '@/components/models/AsrModelPicker'
import { useMessages } from '@/i18n/useMessages'
import { useHistoryFormat } from '@/components/history/format'
import { useRetranscriptionStore } from '@/stores/retranscriptionStore'
import {
  inspectSingleRetranscriptionStart,
  queueActionErrorMessageKey,
  requestStartupRecoveryRefresh,
} from '@/lib/retranscriptionQueue'

export default function HistoryPage() {
  const t = useMessages()
  const fmt = useHistoryFormat()
  const [recordings, setRecordings] = useState<RecordingListItem[]>([])
  const latest = useAppStore((s) => s.latestRecordingId)
  const result = useAppStore((s) => s.audioResult)
  const [selectedId, setSelectedId] = useState<string | null>(null)
  const [details, setDetails] = useState<RecordingDetails | null>(null)
  const [loading, setLoading] = useState(false)
  const [editingTitle, setEditingTitle] = useState(false)
  const [titleDraft, setTitleDraft] = useState('')
  // 详情 tab 提升为受控：再次识别开始时自动切到离线 tab；选中录音若有离线结果也优先离线 tab
  const [detailTab, setDetailTab] = useState<ResultTab>('realtime')

  // 离线（重）识别状态在**全局 store**（见 stores/retranscriptionStore.ts）：
  // 切页面不会丢进度，后台任务照常进行、完成后照常有提示与刷新。
  const activeMeetingId = useRetranscriptionStore((s) => s.meetingId)
  const rProgress = useRetranscriptionStore((s) => s.progress)
  const rMessage = useRetranscriptionStore((s) => s.message)
  const rPartials = useRetranscriptionStore((s) => s.partials)
  const rStopping = useRetranscriptionStore((s) => s.stopping)
  const rPaused = useRetranscriptionStore((s) => s.paused)
  const completionTick = useRetranscriptionStore((s) => s.completionTick)
  const lastResult = useRetranscriptionStore((s) => s.lastResult)
  const startRetrans = useRetranscriptionStore((s) => s.start)
  const setRetransStopping = useRetranscriptionStore((s) => s.setStopping)

  const setModels = useAppStore((s) => s.setModels)
  const [retransModel, setRetransModel] = useState('')
  // 用户是否手动选过重识别模型（手动选择后，详情刷新不再回跳覆盖——2026-09-17 修复：
  // 重识别完成后 loadDetails 触发 details 变化，旧逻辑会把用户选的远程模型重置回录音原引擎）
  const retransUserPickedRef = useRef(false)
  // 重识别 ASR 模型选择弹窗（与录音弹窗 TAB1 共用 AsrModelPicker；离线场景只列非流式模型）
  const [retransPickerOpen, setRetransPickerOpen] = useState(false)
  const [retransDraft, setRetransDraft] = useState('')
  // 离线重识别的识别语言（规范码；'auto' = 交给上游自动检测）。
  // 候选按所选模型过滤（见 AsrModelPicker 的语言行）。
  const [retransLanguage, setRetransLanguage] = useState('auto')
  const asrOptions = useAsrModelOptions('offline')
  // 录音停止跳转到本页时待自动选中的记录 id（从 store 消费一次后清空）
  const [pendingSelectId, setPendingSelectId] = useState<string | null>(null)

  const STATUS_BADGE_MAP: Record<string, { text: string; variant: 'success' | 'warning' | 'destructive' }> = {
    completed: { text: t.histStatusCompleted, variant: 'success' },
    done: { text: t.histStatusCompleted, variant: 'success' },
    pending: { text: t.histStatusPending, variant: 'warning' },
    processing: { text: t.histStatusProcessing, variant: 'warning' },
    failed: { text: t.histStatusFailed, variant: 'destructive' },
    error: { text: t.histStatusFailed, variant: 'destructive' },
    recoverable: { text: t.histStatusRecoverable, variant: 'warning' },
  }

  const SOURCE_LABEL_MAP: Record<string, string> = {
    import: t.histSourceImport,
    realtime: t.histSourceRecord,
    record: t.histSourceRecord,
    recording: t.histSourceRecord,
  }

  const listRead = useRef(0)
  const detailRead = useRef(0)
  const refresh = useCallback(async () => {
    const request = ++listRead.current
    try {
      const rows = await apiGetRecordings()
      if (request === listRead.current) setRecordings(rows)
    } catch {
      toast.error(t.histLoadListFailed)
    }
  }, [t])

  useEffect(() => {
    refresh()
    sherpaOnnxGetModels().then(setModels).catch(() => {})
  }, [refresh, setModels])

  useEffect(() => {
    if (!latest) return
    useAppStore.getState().setLatestRecordingId(null)
    setPendingSelectId(latest)
    void refresh()
  }, [latest, refresh])

  // Re-read through the normal IPC to grant playback scope on custom
  // directories. Never mount the player with a path from the event alone.
  // Reconcile stale reads as well as missed events after a WebView reload.
  const savingId = details?.status === 'saving_audio' ? details.id : null
  const pendingListId = recordings.find((r) => r.status === 'saving_audio')?.id
  useEffect(() => {
    const id = savingId ?? pendingListId
    if (!id) return
    let stale = false
    let timer: ReturnType<typeof setTimeout>
    const sync = async () => {
      try {
        if (result?.id !== id) {
          const row = (await apiGetRecordings()).find((r) => r.id === id)
          if (stale || !row) return
          if (row.status === 'saving_audio') {
            timer = setTimeout(sync, 5000)
            return
          }
        }
        const updated = await apiGetRecording(id)
        if (stale || updated.id !== id) return
        if (updated.status !== 'saving_audio') {
          const status = updated.status
          const failed = status === 'error' || status === 'recoverable'
          setRecordings((rows) => rows.map((row) => row.id === id ? { ...row, status } : row))
          setDetails((d) => {
            if (!d || d.id !== id || d.status !== 'saving_audio') return d
            const translated = new Map(updated.segments.map((s) => [s.id, s]))
            return {
              ...d, status, audio_path: failed ? null : updated.audio_path, duration_ms: updated.duration_ms,
              segments: d.segments.map((s) => {
                const fresh = translated.get(s.id)
                return !s.translation && fresh?.translation && fresh.text === s.text
                  ? { ...s, translation: fresh.translation } : s
              }),
            }
          })
          return
        }
      } catch { /* DB may be temporarily unavailable during final commit */ }
      if (!stale) timer = setTimeout(sync, 5000)
    }
    if (result?.id === id) void sync()
    else timer = setTimeout(sync, 5000)
    return () => { stale = true; clearTimeout(timer) }
  }, [result, savingId, pendingListId])

  // 列表加载完成后选中新记录
  useEffect(() => {
    if (pendingSelectId && recordings.some((r) => r.id === pendingSelectId)) {
      setSelectedId(pendingSelectId)
      setPendingSelectId(null)
    }
  }, [recordings, pendingSelectId])

  // 再次识别支持：本地已下载模型（sense-voice / x-asr）+ 远程 ASR（见 retranscription.rs）

  const loadDetails = useCallback(async (id: string) => {
    const request = ++detailRead.current
    setLoading(true)
    try {
      const d = await apiGetRecording(id)
      if (request !== detailRead.current) return
      setDetails(d)
      // 选中录音时：离线识别已有结果 → 优先展示离线 tab。
      // 目的（用户 2026-09-22 反馈）：引导用户用质量更好的离线结果去做会议总结。
      const hasOffline = (d.segments ?? []).some((s) => s.source === 'offline_asr')
      setDetailTab(hasOffline ? 'offline' : 'realtime')
    } catch {
      if (request !== detailRead.current) return
      setDetails(null)
      toast.error(t.histLoadDetailFailed)
    } finally {
      if (request === detailRead.current) setLoading(false)
    }
  }, [t])

  // 切换录音时重置编辑态并加载详情
  useEffect(() => {
    setEditingTitle(false)
    // 换了另一条录音：清除手动选择标记，允许按新录音的引擎重新解析默认模型
    retransUserPickedRef.current = false
    if (selectedId) {
      loadDetails(selectedId)
    } else {
      detailRead.current++
      setLoading(false)
      setDetails(null)
    }
  }, [selectedId, loadDetails])

  // 详情加载后：再次识别模型默认跟随该录音的 ASR 引擎或当前配置（校验仍可选）。
  // 用户手动选过模型后不再自动覆盖（避免重识别完成后回跳）。
  useEffect(() => {
    if (!details) return
    if (retransUserPickedRef.current) return
    const preferred = [details.asr_engine, useAppStore.getState().selectedModel]
      .map((n) => normalizeAsrModelName(n))
      .find((n) => n && asrOptions.isValid(n))
    setRetransModel(preferred || asrOptions.defaultChoice())
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [details])

  // 离线识别完成（可能发生在别的页面）：刷新列表；若完成的是当前录音，顺带刷新详情。
  // 用 ref 跳过首次挂载，避免无谓刷新。
  const lastTickRef = useRef(completionTick)
  useEffect(() => {
    if (completionTick === lastTickRef.current) return
    lastTickRef.current = completionTick
    refresh()
    if (lastResult?.meetingId && lastResult.meetingId === selectedId) {
      loadDetails(lastResult.meetingId)
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [completionTick])

  const handleSaveTitle = async () => {
    setEditingTitle(false)
    if (!details) return
    const title = titleDraft.trim()
    if (!title || title === details.title) return
    try {
      await apiSaveRecordingTitle(details.id, title)
      setDetails((current) => current?.id === details.id ? { ...current, title } : current)
      refresh()
      toast.success(t.histTitleSaved)
    } catch {
      toast.error(t.histSaveTitleFailed)
    }
  }

  const handleDelete = async () => {
    if (!details || details.status === 'saving_audio') return
    if (!window.confirm(t.histDeleteConfirm.replace('{title}', details.title))) return
    try {
      await apiDeleteRecording(details.id)
      toast.success(t.histDeleted)
      setSelectedId(null)
      refresh()
    } catch (e) {
      // Only show whitelisted localized reasons — raw IPC errors can carry paths.
      toast.error(t[queueActionErrorMessageKey(e, 'histDeleteFailed')])
      requestStartupRecoveryRefresh(e)
    }
  }

  const handleRetranscribe = async (chosenModel?: string) => {
    if (!details || audioUnavailable) return
    if (!details.folder_path) {
      toast.error(t.histRetranscribeNoFolder)
      return
    }
    // 弹窗「确认」会把刚选好的模型直接传进来（setState 是异步的，不能依赖 retransModel 已更新）
    const modelChoice = chosenModel ?? retransModel
    if (!modelChoice) {
      toast.error(t.histRetranscribeNoModel)
      return
    }
    const normalized = normalizeAsrModelName(modelChoice)
    const isRemote = normalized === 'remote'
    // ⚠️ 远程必须传**真实模型 id**（2026-09-22 修复 item「选了豆包却显示 deep 模型」）：
    // 旧实现恒发占位名 qwen3-asr-remote，真实模型由后端读「全局离线选择」决定。
    // 而选择器的持久化是**异步**的（persist() 不 await）——用户刚换模型就点识别时，
    // 后端可能仍读到上一个模型，于是「选了豆包、实际跑 deepgram」。
    // 现在直接把当前选择器的真实 id 传下去，后端优先采用（retranscription.rs 已支持）。
    const remoteModelId = asrOptions.remoteAsr.value
    const model = isRemote ? remoteModelId : normalized
    if (isRemote && !model) {
      toast.error(t.histRetranscribeNoModel)
      return
    }
    const provider = isRemote ? 'remote' : normalized.startsWith('x-asr-') ? 'x-asr' : 'sherpaonnx'
    const targetId = details.id
    const folderPath = details.folder_path

    // 先置识别中状态再发 IPC，避免极速完成任务先触发 complete 后又被响应覆盖。
    startRetrans(targetId, model, asrOptions.label(modelChoice))
    setDetailTab('offline')
    try {
      const res = await startRetranscription(targetId, folderPath, model, provider, retransLanguage)
      const inspection = inspectSingleRetranscriptionStart(res)
      if (!inspection.jobId) {
        // 后端跳过（隔离/已有未解决任务/归档占用）时可能成功返回空 job_id：
        // 仅清理本条录音的乐观状态，迟到的响应不能误清其他任务。
        useRetranscriptionStore.getState().conclude(targetId)
        toast.warning(t[queueActionErrorMessageKey(inspection.code, 'histRetranscribeNotQueued')])
        requestStartupRecoveryRefresh(inspection.code)
      } else if (inspection.alreadyQueued) {
        toast.info(t.histRetranscribeAlreadyQueued)
      }
    } catch (e) {
      useRetranscriptionStore.getState().conclude(targetId)
      toast.error(t[queueActionErrorMessageKey(e, 'histRetranscribeStartFailed')])
      requestStartupRecoveryRefresh(e)
    }
  }

  const isSavingAudio = details?.status === 'saving_audio'
  const audioUnavailable = isSavingAudio || details?.status === 'recoverable' || details?.status === 'error'
  const retranscribing = activeMeetingId !== null && activeMeetingId === selectedId
  const otherRecordingBusy = activeMeetingId !== null && activeMeetingId !== selectedId

  const statusBadge = details?.status && !isSavingAudio
    ? STATUS_BADGE_MAP[details.status] ?? { text: details.status, variant: 'secondary' as const }
    : null

  return (
    <div className="flex h-full flex-col gap-2 overflow-hidden px-5 pb-3 pt-2">
      <div className="flex shrink-0 items-start gap-3">
        <h1 className="shrink-0 text-base font-semibold leading-8 tracking-tight">{t.histPageTitle}</h1>
        <RetranscriptionQueueBar />
      </div>

      {/* 左右双栏 */}
      <div className="flex-1 min-h-0 flex gap-2">
        <div className="w-[230px] lg:w-[260px] shrink-0 min-h-0 flex flex-col">
          <HistoryList
            recordings={recordings}
            selectedId={selectedId}
            onSelect={setSelectedId}
            onMerged={(id) => {
              refresh()
              setSelectedId(id)
            }}
            footer={
              <ImportButton
                onImported={(id) => {
                  refresh()
                  setSelectedId(id)
                }}
              />
            }
          />
        </div>
        <div className="flex-1 min-w-0 min-h-0 flex flex-col">
          {details && !loading && (
            <header className="mb-2 shrink-0 px-2">
              <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
                <div className="flex min-w-[9rem] flex-1 items-center gap-1">
                  {editingTitle ? (
                    <Input
                      autoFocus
                      className="h-8 min-w-0 max-w-[260px]"
                      value={titleDraft}
                      // 标题会变成导出文件名（Rust 侧 sanitize_filename 截到 80 字符），
                      // 这里先限制长度，避免用户以为能随便写超长标题
                      maxLength={80}
                      onChange={(e) => setTitleDraft(e.target.value)}
                      onKeyDown={(e) => {
                        if (e.key === 'Enter') handleSaveTitle()
                        if (e.key === 'Escape') setEditingTitle(false)
                      }}
                      onBlur={handleSaveTitle}
                    />
                  ) : (
                    <>
                      <h2 title={details.title} className="min-w-0 truncate text-base font-semibold">{details.title}</h2>
                      <Button
                        variant="ghost"
                        size="icon"
                        className="h-6 w-6 shrink-0"
                        title={t.histEditTitle}
                        onClick={() => {
                          setTitleDraft(details.title)
                          setEditingTitle(true)
                        }}
                      >
                        <Pencil className="h-3 w-3" />
                      </Button>
                    </>
                  )}
                  {statusBadge && <Badge className="hidden shrink-0 lg:inline-flex" variant={statusBadge.variant}>{statusBadge.text}</Badge>}
                </div>
                <div className="ml-auto flex flex-wrap items-center justify-end gap-1.5 lg:gap-2">
                  {details.folder_path && (
                    <>
                      {!audioUnavailable && !retranscribing && !otherRecordingBusy && (
                        <span
                          id="offline-speaker-hint"
                          className="inline-flex items-center gap-1 text-xs text-muted-foreground"
                          title={t.recSpeakerHelp}
                        >
                          <UsersRound aria-hidden className="size-3.5 shrink-0 text-primary" />
                          {t.histSpeakerHint}
                        </span>
                      )}
                      {/* 离线识别：点击弹出模型选择弹窗（与录音弹窗 TAB1 共用 AsrModelPicker），
                          在弹窗里确认模型后才开始识别 */}
                      <Button
                        size="sm"
                        className="gap-1.5 px-2 lg:px-3"
                        onClick={() => {
                          setRetransDraft(
                            asrOptions.isValid(retransModel) ? retransModel : asrOptions.defaultChoice()
                          )
                          setRetransPickerOpen(true)
                        }}
                        aria-describedby={audioUnavailable || retranscribing || otherRecordingBusy ? undefined : 'offline-speaker-hint'}
                        disabled={audioUnavailable || retranscribing || otherRecordingBusy}
                        title={isSavingAudio ? t.histAudioSavingHint : audioUnavailable ? t.histAudioRecoverable : otherRecordingBusy ? t.histRetranscribeOtherBusy : t.histRetranscribeModelTitle}
                      >
                        <RefreshCw className={retranscribing ? 'h-3.5 w-3.5 animate-spin' : 'h-3.5 w-3.5'} />
                        {retranscribing
                          ? rPaused
                            ? t.histQueuePausedRecording
                            : `${t.histRetranscribing}${rProgress != null ? ` ${Math.round(rProgress)}%` : ''}`
                          : t.histRetranscribe}
                      </Button>
                      {/* 离线识别进行中：停止按钮（后端会立刻中断在途的远程请求） */}
                      {retranscribing && (
                        <Button
                          variant="destructive"
                          size="sm"
                          className="gap-1.5"
                          disabled={rStopping}
                          onClick={() => {
                            // 先进入「正在停止…」过渡态：后端会中断在途请求并发 cancelled 事件，
                            // 由全局事件复位（此前点击后界面毫无变化，用户以为按钮没用）
                            setRetransStopping(true)
                            cancelRetranscription(details.id).catch(() => setRetransStopping(false))
                          }}
                        >
                          {rStopping ? t.histRetranscribeStopping : t.histRetranscribeStop}
                        </Button>
                      )}
                    </>
                  )}
                  <Button
                    variant="ghost"
                    size="sm"
                    className="px-2 text-destructive hover:text-destructive hover:bg-destructive/10 lg:px-3"
                    disabled={isSavingAudio}
                    onClick={handleDelete}
                  >
                    {t.comDelete}
                  </Button>
                </div>
              </div>
              <p className="text-xs leading-4 text-muted-foreground [overflow-wrap:anywhere]">
                {fmt.formatCreatedAtFull(details.created_at)} · {t.histMetaDuration.replace('{duration}', fmt.formatDurationMs(details.duration_ms))} · {details.source ? SOURCE_LABEL_MAP[details.source] ?? details.source : t.histSourceUnknown}
                {/* 明确标注这是**录音时的实时引擎**，避免与下方离线识别模型混淆
                    （2026-09-22 用户反馈：选了豆包的离线模型，这里却显示 deepgram，
                     误以为「选错模型 / 跑了别的模型」） */}
                {details.asr_engine ? ` · ${t.histRealtimeEngineLabel}：${details.asr_engine}` : ''}
                {statusBadge && (
                  <Badge className="ml-2 py-0 align-middle lg:hidden" variant={statusBadge.variant}>
                    {statusBadge.text}
                  </Badge>
                )}
              </p>
              {isSavingAudio && (
                <Badge
                  role="status"
                  variant="secondary"
                  className="mt-1.5 flex h-auto w-fit max-w-full items-start gap-1.5 whitespace-normal rounded-md border-primary/20 bg-primary/10 px-2 py-1 text-left text-[11px] font-medium leading-4 text-primary"
                >
                  <Loader2 aria-hidden className="mt-0.5 h-3.5 w-3.5 shrink-0 animate-spin" />
                  <span className="min-w-0 [overflow-wrap:anywhere]">{t.histAudioSavingHint}</span>
                </Badge>
              )}
              {/* 实时进度消息：远程批量识别期间后端每 400ms 心跳一次（带「已等待 Ns」），
                  百分比与秒数都在动——避免用户在云端等待时误以为程序卡死 */}
              {retranscribing && (
                <p className="text-[11px] text-muted-foreground/80 text-right">
                  {rPaused ? (
                    t.histQueuePausedRecording
                  ) : rMessage ? (
                    <span className="tabular-nums">{rMessage}</span>
                  ) : retransModel === 'remote' ? (
                    t.histRetranscribeRemoteSlow
                  ) : null}
                </p>
              )}
              {/* 正在识别的是**另一条**录音：给出全局提示（切页面也能看到），
                  否则用户回到本页会以为任务停了 */}
              {otherRecordingBusy && (
                <p className="text-[11px] text-primary/80 text-right">
                  {rPaused ? t.histQueuePausedRecording : t.histRetranscribeOtherBusy}
                  {!rPaused && rProgress != null ? ` ${Math.round(rProgress)}%` : ''}
                </p>
              )}
            </header>
          )}

          {/* 重新转写进度 */}
          {retranscribing && !rPaused && (
            <div className="h-1.5 w-full overflow-hidden rounded-full bg-muted shrink-0">
              <div className="h-full bg-primary transition-all" style={{ width: `${rProgress ?? 0}%` }} />
            </div>
          )}

          {selectedId ? (
            <RecordingDetail
              details={details}
              loading={loading}
              onChanged={() => {
                if (selectedId) loadDetails(selectedId)
              }}
              activeTab={detailTab}
              onTabChange={setDetailTab}
              liveSegments={retranscribing && !rPaused ? rPartials : undefined}
              retranscribing={retranscribing}
              retranscribeMessage={rMessage}
            />
          ) : (
            <div className="flex-1 min-h-0 flex flex-col items-center justify-center gap-1">
              <div className="text-sm font-medium text-muted-foreground">{t.histNoSelection}</div>
              <div className="text-xs text-muted-foreground/70">{t.histNoSelectionHint}</div>
            </div>
          )}
        </div>
      </div>

      {/* 重识别 ASR 模型选择弹窗（内容与录音弹窗 TAB1 一致） */}
      <Dialog open={retransPickerOpen} onOpenChange={setRetransPickerOpen}>
        <DialogContent className="flex max-h-[92vh] max-w-2xl flex-col gap-3 overflow-hidden">
          <DialogHeader>
            <DialogTitle className="text-base">{t.histOfflineAsrModelLabel}</DialogTitle>
            <DialogDescription className="text-xs">
              {t.histRetranscribeModelTitle}
            </DialogDescription>
          </DialogHeader>
          <div className="min-h-0 space-y-3 overflow-y-auto px-1.5 py-1 custom-scrollbar">
            <AsrModelPicker
              value={retransDraft}
              onChange={setRetransDraft}
              scene="offline"
              showLanguagePicker={false}
              language={retransLanguage}
              onLanguageChange={setRetransLanguage}
            />
          </div>
          <div className="flex shrink-0 flex-wrap items-center justify-end gap-2 border-t pt-3">
            <AsrLanguagePicker
              className="mr-auto"
              value={retransLanguage}
              onChange={setRetransLanguage}
              supported={asrOptions.supportedLanguages(retransDraft)}
              showSupported={false}
            />
            <Button variant="outline" size="sm" onClick={() => setRetransPickerOpen(false)}>
              {t.comCancel}
            </Button>
            <Button
              size="sm"
              className="min-w-[96px]"
              disabled={!retransDraft || !asrOptions.isValid(retransDraft)}
              onClick={() => {
                // 手动确认后标记，详情刷新（重识别完成等）不再覆盖该选择
                retransUserPickedRef.current = true
                const chosen = normalizeAsrModelName(retransDraft)
                setRetransModel(chosen)
                setRetransPickerOpen(false)
                // 确认即开始离线识别
                handleRetranscribe(chosen)
              }}
            >
              {t.comConfirm}
            </Button>
          </div>
        </DialogContent>
      </Dialog>
    </div>
  )
}
