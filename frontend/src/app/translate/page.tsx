'use client'

import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import Link from 'next/link'
import { ArrowRight, ArrowLeftRight, Copy, Check, ChevronDown, Loader2, X, Volume2, Download, Settings2 } from 'lucide-react'
import { toast } from 'sonner'
import type { UnlistenFn } from '@tauri-apps/api/event'
import { Button } from '@/components/ui/button'
import { translateText, getTranslationEngine, setTranslationEngine as ipcSetTranslationEngine, getTranslationTargetLang, setTranslationTargetLang as ipcSetTranslationTargetLang, setTranslationHomeLang, onTranslateTextStream, ttsSynthesize, saveTtsAudio } from '@/services/ipc'
import { useTranslatePageStore } from '@/stores/translatePageStore'
import { useLanguageStore } from '@/stores/languageStore'
import { useTtsDefaultVoiceStore, resolveTtsConfig, type TtsResolutionError } from '@/stores/ttsDefaultVoiceStore'
import { useRemoteCatalogStore } from '@/stores/remoteCatalogStore'
import { detectSpokenLanguage } from '@/lib/spokenLanguage'
import { useMessages } from '@/i18n/useMessages'
import type { Messages } from '@/i18n/messages'
import { getTranslateTargetLangs, translateTargetLangLabel, defaultTargetLang } from '@/lib/translateTargetLangs'
import { useRemoteModelChoice, remoteModelDisplayName } from '@/lib/remoteModelChoice'
import { ModelPickerDialog } from '@/components/translate/ModelPickerDialog'
import type { TranslationEngine } from '@/types'

function ttsResolutionMessage(code: TtsResolutionError, t: Messages): string {
  switch (code) {
    case 'catalog-loading': return t.trTtsCatalogUnavailable
    case 'model-unavailable': return t.trTtsModelUnavailable
    case 'unsupported-language': return t.trTtsUnsupportedCombination
    case 'invalid-voice': return t.trTtsInvalidVoice
  }
}

/** 把 base64 音频解码为 Blob URL（供 <audio> 播放） */
function base64ToBlobUrl(base64: string, mime: string): { url: string; blob: Blob } {
  const byteChars = atob(base64)
  const byteNums = new Array(byteChars.length)
  for (let i = 0; i < byteChars.length; i++) {
    byteNums[i] = byteChars.charCodeAt(i)
  }
  const blob = new Blob([new Uint8Array(byteNums)], { type: mime })
  return { url: URL.createObjectURL(blob), blob }
}

export default function TranslatePage() {
  const t = useMessages()
  // 输入/输出放在全局 store，切换页面后返回不丢失
  const input = useTranslatePageStore((s) => s.input)
  const output = useTranslatePageStore((s) => s.output)
  const targetLang = useTranslatePageStore((s) => s.targetLang)
  const sourceLang = useTranslatePageStore((s) => s.sourceLang)
  const setInput = useTranslatePageStore((s) => s.setInput)
  const setOutput = useTranslatePageStore((s) => s.setOutput)
  const setTargetLang = useTranslatePageStore((s) => s.setTargetLang)
  const setSourceLang = useTranslatePageStore((s) => s.setSourceLang)

  const [translating, setTranslating] = useState(false)
  const [copied, setCopied] = useState(false)
  const [modelMissing, setModelMissing] = useState(false)
  const [engine, setEngine] = useState<TranslationEngine>('opus')
  const [modelPickerOpen, setModelPickerOpen] = useState(false)

  // ── TTS 播放（远程语音合成，走网关 /v1/audio/speech） ──────────────────────────
  const [ttsLoading, setTtsLoading] = useState<'source' | 'target' | null>(null)
  const [savingAudio, setSavingAudio] = useState(false)
  const [ttsAudio, setTtsAudio] = useState<{
    url: string
    base64: string
    mime: string
    label: string
    fileName: string
  } | null>(null)
  const audioRef = useRef<HTMLAudioElement | null>(null)
  // 当前 Blob URL：新建前先 revoke，避免内存泄漏
  const ttsUrlRef = useRef<string | null>(null)

  // 远程翻译模型（engine 为 remote 时在翻译页直接选择，与后端远程模型同步）
  const remoteTranslate = useRemoteModelChoice('translate', { excludeReasoning: true, usage: 'translate_manual' })
  // 远程模型目录（全局 store）：按语种配置是唯一 TTS 路由来源，不读旧全局 tts_model。
  const catalogModels = useRemoteCatalogStore((s) => s.models)
  // 请求代际：取消时 +1，迟到结果比对不一致则丢弃
  const requestIdRef = useRef(0)
  // 当前流式请求的 request_id：匹配才接受 delta，取消/结束后置空
  const streamRequestIdRef = useRef<string | null>(null)
  // 翻译前的旧输出：取消/失败时恢复
  const prevOutputRef = useRef('')

  // 同步后端翻译引擎与目标语言（内存态，不做持久化）：
  // 先按当前 UI 语言设置 home，再读 target；返回值非法时回退默认目标并写回后端
  useEffect(() => {
    let cancelled = false
    ;(async () => {
      const home = useLanguageStore.getState().language
      const engine = await getTranslationEngine().catch(() => 'opus' as TranslationEngine)
      if (cancelled) return
      setEngine(engine)
      await setTranslationHomeLang(home).catch(() => {})
      const l = await getTranslationTargetLang().catch(() => null)
      if (cancelled || l === null) return
      const target = getTranslateTargetLangs(engine).includes(l) ? l : defaultTargetLang(home)
      setTargetLang(target)
      if (target !== l) ipcSetTranslationTargetLang(target).catch(() => {})
    })()
    return () => {
      cancelled = true
    }
  }, [setTargetLang])

  // 订阅 translate-text-stream：匹配的 delta 追加到输出区（opus 引擎不发此事件）
  useEffect(() => {
    let unlisten: UnlistenFn | null = null
    let cancelled = false
    onTranslateTextStream((e) => {
      if (e.request_id !== streamRequestIdRef.current) return
      setOutput(useTranslatePageStore.getState().output + e.delta)
    }).then((fn) => {
      if (cancelled) fn()
      else unlisten = fn
    })
    return () => {
      cancelled = true
      unlisten?.()
    }
  }, [setOutput])

  const handleEngineChange = useCallback((next: TranslationEngine) => {
    setEngine((prev) => {
      ipcSetTranslationEngine(next).catch(() => setEngine(prev))
      return next
    })
    // 切换引擎后若当前目标语言不再可用（如 hymt2 的日语切到 opus），回退默认目标
    const home = useLanguageStore.getState().language
    if (!getTranslateTargetLangs(next).includes(useTranslatePageStore.getState().targetLang)) {
      const fallback = defaultTargetLang(home)
      setTargetLang(fallback)
      ipcSetTranslationTargetLang(fallback).catch(() => {})
    }
  }, [setTargetLang])

  // 模型选择按钮的显示名：本地引擎带「（本地）」后缀，远程用模型显示名
  const currentModelLabel = useMemo(() => {
    if (engine === 'remote') {
      const m = remoteTranslate.models.find((mm) => mm.id === remoteTranslate.value)
      return m ? remoteModelDisplayName(m) : t.trRemoteModel
    }
    if (engine === 'opus') return `OPUS-MT${t.mdLocalSuffix}`
    if (engine === 'hymt2') return `Hy-MT2${t.mdLocalSuffix}`
    return t.recEngineCustomApi
  }, [engine, remoteTranslate.models, remoteTranslate.value, t])

  // 目标语言切换：同时写 store 与后端全局值，失败回滚
  const handleTargetLangChange = useCallback((lang: string) => {
    const prev = useTranslatePageStore.getState().targetLang
    setTargetLang(lang)
    ipcSetTranslationTargetLang(lang).catch(() => setTargetLang(prev))
  }, [setTargetLang])

  // 目标语言选项按引擎动态生成（全量，不排除 home；源语言==目标语言时后端返回原文）
  const targetLangOptions = useMemo(
    () =>
      getTranslateTargetLangs(engine).map((code) => ({
        code,
        name: translateTargetLangLabel(code, t),
      })),
    [engine, t]
  )

  const detectedSourceLang = useMemo(() => detectSpokenLanguage(input), [input])
  const inputIsZh = sourceLang === 'auto' ? detectedSourceLang === 'zh' : sourceLang === 'zh'
  const sourceLabel = input.trim()
    ? sourceLang === 'auto'
      ? detectedSourceLang
        ? translateTargetLangLabel(detectedSourceLang, t)
        : t.trAutoDetect
      : translateTargetLangLabel(sourceLang, t)
    : t.trAutoDetect
  const targetLabel = translateTargetLangLabel(targetLang, t)
  const showSwap =
    !!input.trim() && ((targetLang === 'en' && inputIsZh) || (targetLang === 'zh' && (sourceLang === 'en' || (sourceLang === 'auto' && detectedSourceLang === 'en'))))

  const handleSwap = useCallback(() => {
    setInput(output)
    setOutput(input)
  }, [input, output, setInput, setOutput])

  const handleTranslate = useCallback(async () => {
    const text = input.trim()
    if (!text || translating) return
    const requestId = ++requestIdRef.current
    const streamId = crypto.randomUUID()
    streamRequestIdRef.current = streamId
    const prevOutput = useTranslatePageStore.getState().output
    prevOutputRef.current = prevOutput
    setTranslating(true)
    setModelMissing(false)
    setOutput('') // 流式期间从空开始累积 delta
    try {
      const direction = sourceLang === 'auto' ? 'auto' as const : `${sourceLang}-${targetLang}` as const
      const result = await translateText(text, direction, targetLang, streamId)
      if (requestId === requestIdRef.current) {
        setOutput(result) // 以 invoke 返回的完整译文为准收尾
      }
    } catch (e) {
      if (requestId !== requestIdRef.current) return // 已取消，静默丢弃
      setOutput(prevOutput) // 失败时丢弃已流入的部分译文，恢复原输出
      const msg = e instanceof Error ? e.message : String(e)
      if (msg.includes('未安装') || msg.includes('缺失') || msg.includes('not installed')) {
        setModelMissing(true)
      }
      toast.error(t.trTranslateFailed, { description: msg })
    } finally {
      if (streamRequestIdRef.current === streamId) {
        streamRequestIdRef.current = null
      }
      if (requestId === requestIdRef.current) {
        setTranslating(false)
      }
    }
  }, [input, translating, sourceLang, targetLang, setOutput, t])

  const handleCancel = useCallback(() => {
    // 前端取消：作废当前请求，迟到的翻译结果和流式 delta 直接忽略
    requestIdRef.current++
    streamRequestIdRef.current = null
    setOutput(prevOutputRef.current) // 丢弃已流入的部分译文，恢复翻译前输出
    setTranslating(false)
  }, [setOutput])

  const handleCopy = useCallback(async () => {
    if (!output) return
    try {
      await navigator.clipboard.writeText(output)
      setCopied(true)
      setTimeout(() => setCopied(false), 1500)
    } catch {
      toast.error(t.trCopyFailed)
    }
  }, [output, t])

  // ── TTS：播放原文 / 译文 ─────────────────────────────────────────────────────
  const handleTtsPlay = useCallback(
    async (kind: 'source' | 'target') => {
      const text = kind === 'source' ? input : output
      if (!text.trim() || ttsLoading) return
      setTtsLoading(kind)
      try {
        const spokenLang = kind === 'source'
          ? sourceLang === 'auto'
            ? detectedSourceLang
            : sourceLang
          : targetLang
        if (!spokenLang) {
          toast.error(t.trTtsSourceLanguageUnknown)
          return
        }
        const resolution = resolveTtsConfig(
          spokenLang,
          catalogModels,
          useTtsDefaultVoiceStore.getState().byLang[spokenLang],
        )
        if (resolution.error) {
          toast.error(t.trTtsFailed, { description: ttsResolutionMessage(resolution.error, t) })
          return
        }
        if (resolution.notice) toast.warning(t.trTtsFallbackNotice)
        const cfg = resolution.config
        const result = await ttsSynthesize(
          text.trim(),
          cfg.voice || undefined,
          cfg.model,
          cfg.instructions,
          spokenLang,
        )
        if (ttsUrlRef.current) URL.revokeObjectURL(ttsUrlRef.current)
        const { url } = base64ToBlobUrl(result.audio_base64, result.content_type)
        ttsUrlRef.current = url
        const label = `${kind === 'source' ? sourceLabel : targetLabel} · ${cfg.model}`
        const stamp = Date.now()
        setTtsAudio({
          url,
          base64: result.audio_base64,
          mime: result.content_type,
          label,
          fileName: `vox_tts_${kind}_${stamp}`,
        })
      } catch (e) {
        const msg = e instanceof Error ? e.message : String(e)
        toast.error(t.trTtsFailed, { description: msg })
      } finally {
        setTtsLoading(null)
      }
    },
    [input, output, ttsLoading, sourceLang, detectedSourceLang, catalogModels, targetLang, sourceLabel, targetLabel, t]
  )

  const handleTtsDownload = useCallback(async () => {
    if (!ttsAudio || savingAudio) return
    setSavingAudio(true)
    try {
      const path = await saveTtsAudio(ttsAudio.base64, ttsAudio.fileName, ttsAudio.mime)
      if (path) toast.success(t.trTtsSaved.replace('{path}', path))
    } catch (e) {
      const msg = e instanceof Error ? e.message : String(e)
      toast.error(t.trTtsFailed, { description: msg })
    } finally {
      setSavingAudio(false)
    }
  }, [ttsAudio, savingAudio, t])

  // 合成完成后自动播放；卸载时释放 Blob URL
  useEffect(() => {
    if (ttsAudio) {
      audioRef.current?.play().catch(() => {})
    }
  }, [ttsAudio])
  useEffect(
    () => () => {
      if (ttsUrlRef.current) URL.revokeObjectURL(ttsUrlRef.current)
    },
    []
  )

  return (
    <div className="h-full flex flex-col bg-background px-5 pt-5 pb-5 gap-4 overflow-y-auto custom-scrollbar">
      {/* 页头：标题 */}
      <header className="shrink-0">
        <h1 className="text-xl font-semibold">{t.trTitle}</h1>
      </header>

      {/* 语言指示 + 交换 + 翻译按钮（同一行） */}
      <div className="flex flex-wrap items-center gap-3 shrink-0">
        <select
          aria-label={t.trAutoDetect}
          className="h-8 max-w-[150px] rounded-lg bg-muted/70 px-2 text-sm font-medium"
          value={sourceLang}
          onChange={(event) => setSourceLang(event.target.value)}
        >
          <option value="auto">{t.trAutoDetect}{input.trim() && detectedSourceLang ? ` · ${sourceLabel}` : ''}</option>
          {targetLangOptions.map((option) => (
            <option key={option.code} value={option.code}>{option.name}</option>
          ))}
        </select>
        {showSwap ? (
          <Button variant="outline" size="sm" className="gap-1.5" onClick={handleSwap} title={t.trSwapTitle}>
            <ArrowLeftRight className="h-3.5 w-3.5" />
            {t.trSwap}
          </Button>
        ) : (
          <ArrowRight aria-hidden className="size-4 text-muted-foreground" />
        )}

        <select
          aria-label={t.trTargetLang}
          className="h-8 rounded-lg bg-muted/70 px-2 text-sm font-medium"
          value={targetLang}
          onChange={(e) => handleTargetLangChange(e.target.value)}
          title={t.trTargetLang}
        >
          {targetLangOptions.map((o) => (
            <option key={o.code} value={o.code}>
              {o.name}
            </option>
          ))}
        </select>

        {/* 模型选择：标题与按钮同行垂直居中，点击弹出卡片式模型选择弹窗 */}
        <div className="flex items-center gap-2">
          <span className="shrink-0 text-xs text-muted-foreground">{t.trModelLabel}</span>
          <button
            type="button"
            onClick={() => setModelPickerOpen(true)}
            title={t.trPickModel}
            className="flex h-8 max-w-[220px] items-center gap-1.5 rounded-lg bg-muted/70 px-2 text-xs hover:text-foreground"
          >
            <span className="truncate">{currentModelLabel}</span>
            <ChevronDown className="h-3.5 w-3.5 shrink-0 text-muted-foreground" />
          </button>
        </div>

        {/* 模型与设置子页面入口 */}
        <Link
          href="/translate/models"
          title={t.trModelSettings}
          className="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg bg-muted/70 text-muted-foreground hover:text-foreground"
        >
          <Settings2 className="h-3.5 w-3.5" />
        </Link>

        <div className="flex-1" />

        {translating ? (
          <>
            <Button disabled className="min-w-[96px]">
              <Loader2 className="h-4 w-4 animate-spin" /> {t.trTranslating}
            </Button>
            <Button variant="outline" onClick={handleCancel} className="gap-1">
              <X className="h-4 w-4" />
              {t.comCancel}
            </Button>
          </>
        ) : (
          <>
            <Button onClick={handleTranslate} disabled={!input.trim()} className="min-w-[96px]">
              {t.trTranslate}
            </Button>
            <span className="text-xs text-muted-foreground">{t.trShortcutHint}</span>
          </>
        )}
      </div>

      {/* 模型缺失提示 */}
      {modelMissing && (
        <div className="rounded-md border border-amber-200 bg-amber-50 px-4 py-3 shrink-0">
          <div className="text-sm font-medium text-amber-800">{t.trModelMissingTitle}</div>
          <div className="mt-0.5 text-sm text-amber-700">
            {t.trModelMissingPre}
            <Link href="/settings" className="text-primary underline">
              {t.trModelMissingLink}
            </Link>
            {t.trModelMissingPost}
          </div>
        </div>
      )}

      {/* 输入 / 输出 */}
      <div className="flex-1 grid grid-cols-1 auto-rows-fr md:grid-cols-2 min-h-[420px] md:min-h-[204px] gap-3">
        <div data-translation-panel="source" className="flex min-w-0 min-h-0 flex-col rounded-xl border border-input transition-colors focus-within:border-primary/65">
          <div className="flex items-center justify-between px-3 py-2">
            <span className="text-xs font-medium text-muted-foreground">{sourceLabel}</span>
            <div className="flex items-center gap-2">
              <span className="text-xs text-muted-foreground/70">
                {t.trCharCount.replace('{count}', String(input.length))}
              </span>
              <button
                className="text-xs text-muted-foreground hover:text-foreground flex items-center gap-1 disabled:opacity-40"
                onClick={() => handleTtsPlay('source')}
                disabled={!input.trim() || ttsLoading !== null}
                title={t.trPlaySource}
              >
                {ttsLoading === 'source' ? (
                  <Loader2 className="h-3 w-3 animate-spin" />
                ) : (
                  <Volume2 className="h-3 w-3" />
                )}
                {ttsLoading === 'source' ? t.trTtsLoading : t.trPlaySource}
              </button>
            </div>
          </div>
          <textarea
            className="flex-1 min-h-0 resize-none bg-transparent px-3 pb-3 pt-1 text-sm leading-relaxed rounded-b-xl focus-visible:outline-none custom-scrollbar"
            placeholder={t.trInputPlaceholder}
            value={input}
            onChange={(e) => setInput(e.target.value)}
            onKeyDown={(e) => {
              if ((e.ctrlKey || e.metaKey) && e.key === 'Enter') {
                e.preventDefault()
                handleTranslate()
              }
            }}
          />
        </div>

        <div data-translation-panel="target" className="flex min-w-0 min-h-0 flex-col rounded-xl border border-input">
          <div className="flex items-center justify-between px-3 py-2">
            <span className="text-xs font-medium text-muted-foreground">{targetLabel}</span>
            <div className="flex items-center gap-3">
              <button
                className="text-xs text-muted-foreground hover:text-foreground flex items-center gap-1 disabled:opacity-40"
                onClick={() => handleTtsPlay('target')}
                disabled={!output || ttsLoading !== null}
                title={t.trPlayTarget}
              >
                {ttsLoading === 'target' ? (
                  <Loader2 className="h-3 w-3 animate-spin" />
                ) : (
                  <Volume2 className="h-3 w-3" />
                )}
                {ttsLoading === 'target' ? t.trTtsLoading : t.trPlayTarget}
              </button>
              <button
                className="text-xs text-muted-foreground hover:text-foreground flex items-center gap-1 disabled:opacity-40"
                onClick={handleCopy}
                disabled={!output}
              >
                {copied ? <Check className="h-3 w-3" /> : <Copy className="h-3 w-3" />}
                {copied ? t.comCopied : t.comCopy}
              </button>
            </div>
          </div>
          <div className="flex-1 min-h-0 px-3 pb-3 pt-1 text-sm leading-relaxed overflow-y-auto custom-scrollbar whitespace-pre-wrap [overflow-wrap:anywhere]">
            {output ? (
              // 流式期间 delta 已写入 output，直接可读
              output
            ) : translating ? (
              <span className="text-muted-foreground flex items-center gap-2">
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
                {t.trTranslating}
              </span>
            ) : (
              <span className="text-muted-foreground/50">{t.trOutputPlaceholder}</span>
            )}
          </div>
        </div>
      </div>

      {/* TTS 播放器：合成完成后显示，可播放 / 下载保存音频 */}
      {ttsAudio && (
        <div className="shrink-0 px-3 py-2 flex items-center gap-3">
          <span className="text-xs font-medium text-muted-foreground shrink-0">{ttsAudio.label}</span>
          <audio ref={audioRef} controls src={ttsAudio.url} className="flex-1 min-w-0 h-9" />
          <Button
            variant="outline"
            size="sm"
            className="gap-1.5 shrink-0"
            onClick={handleTtsDownload}
            disabled={savingAudio}
          >
            {savingAudio ? (
              <Loader2 className="h-3.5 w-3.5 animate-spin" />
            ) : (
              <Download className="h-3.5 w-3.5" />
            )}
            {savingAudio ? t.trTtsSaving : t.comDownload}
          </Button>
        </div>
      )}

      {/* 模型选择弹窗：卡片点选即切换引擎并关闭 */}
      <ModelPickerDialog
        open={modelPickerOpen}
        onOpenChange={setModelPickerOpen}
        value={{ engine, remoteModel: remoteTranslate.value }}
        onChange={(next) => {
          if (next.engine) handleEngineChange(next.engine)
          if (next.remoteModel) remoteTranslate.set(next.remoteModel)
        }}
      />
    </div>
  )
}
