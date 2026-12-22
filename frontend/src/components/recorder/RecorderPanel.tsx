'use client'

import Link from 'next/link'
import { useEffect, useRef, useState } from 'react'
import * as Tooltip from '@radix-ui/react-tooltip'
import { createPortal } from 'react-dom'
import { toast } from 'sonner'
import { Cpu, Globe2, ChevronDown, Mic, Square, Pause, Play, MicOff, Speaker, Languages, Captions, Info, AlertTriangle } from 'lucide-react'
import { useAppStore } from '@/state'
import { useRemoteModelChoiceStore } from '@/stores/remoteModelChoiceStore'
import { useRecorder, REMOTE_ASR_PLACEHOLDER } from '@/hooks/useRecorder'
import { useAudioLevel } from '@/hooks/useAudioLevel'
import {
  sherpaOnnxGetModels,
  onModelDownloadProgress,
  getDownloadableModels,
  getDefaultAudioDevices,
  apiGetTranscriptConfig,
  apiSaveTranscriptConfig,
  switchAsrModel,
  setLanguagePreference,
  setMicMute as ipcSetMicMute,
  openSystemSoundSettings,
  getTranslationEnabled,
  getTranslationTargetLang,
  getTranslationEngine,
  setTranslationEnabled as ipcSetTranslationEnabled,
  setTranslationTargetLang as ipcSetTranslationTargetLang,
  setTranslationEngine as ipcSetTranslationEngine,
  setTranslationHomeLang,
  toggleSubtitleWindow,
  getRemoteEnabled,
  apiGetSettings,
  apiSaveSetting,
  onAudioSilenceWarning,
  onAudioSilenceCleared,
} from '@/services/ipc'
import type { SilenceWarning } from '@/types'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { AudioSpectrumBars } from './AudioSpectrumBars'
import { RecordingSetupDialog, type RecordingSetup } from './RecordingSetupDialog'
import { useMessages } from '@/i18n/useMessages'
import { useLanguageStore } from '@/stores/languageStore'
import { getTranslateTargetLangs, translateTargetLangLabel, defaultTargetLang } from '@/lib/translateTargetLangs'
import { availableTranslationEngines, fetchCustomApiConfigured } from '@/lib/translationEngines'
import { useRemoteModelChoice, remoteModelDisplayName, formatModelPrice } from '@/lib/remoteModelChoice'
import { useAsrModelOptions } from '@/components/models/AsrModelPicker'
import { languageLabel, LOCAL_ASR_LANGUAGE_SUPPORT } from '@/lib/asrLanguages'
import { pickLangSegment } from '@/lib/langSegment'
import { cn } from '@/lib/utils'
import type { ModelInfo, TranslationEngine, DownloadableModelInfo } from '@/types'

function formatDuration(totalSeconds: number): string {
  const pad = (n: number) => String(n).padStart(2, '0')
  const h = Math.floor(totalSeconds / 3600)
  const m = Math.floor((totalSeconds % 3600) / 60)
  const s = totalSeconds % 60
  return `${pad(h)}:${pad(m)}:${pad(s)}`
}

/** 初始化模型列表并回填已保存的模型选择 */
function useRecorderInit() {
  const setModels = useAppStore((s) => s.setModels)
  const setSelectedModel = useAppStore((s) => s.setSelectedModel)

  useEffect(() => {
    sherpaOnnxGetModels()
      .then((list) => {
        setModels(list)
        return list
      })
      .catch(() => [] as ModelInfo[])
      .then(async (list) => {
        // On a return from Settings, don't overwrite a running session with a saved preference.
        const hasSessionModel = () => {
          const s = useAppStore.getState()
          return s.isRecording && !!s.selectedModel
        }
        if (hasSessionModel()) return
        try {
          const cfg = await apiGetTranscriptConfig()
          if (hasSessionModel()) return
          if (cfg?.model) {
            // 远程占位名（qwen3-asr-remote*）不在本地模型列表里，需单独识别——
            // 否则会被下面的 firstAvailable 兜底成 X-ASR，导致信息卡显示与实际引擎不符
            const isRemoteCfg =
              cfg.provider === 'remote-qwen3-asr' || cfg.model.startsWith('qwen3-asr-remote')
            if (isRemoteCfg || list.some((m) => m.name === cfg.model)) {
              setSelectedModel(cfg.model)
              return
            }
          }
        } catch {}
        // ── 默认选中谁（用户 2026-09-30 明确的四档规则）────────────────────
        //   1. 上次选过且仍然可用        → 用它（上面的 cfg 分支已 return）
        //   2. 远程服务已开启            → 选推荐的远程流式模型
        //   3. 否则                      → 第一个【已安装】的本地模型
        //   4. 都没有                    → 不选（此前会回退到 DEFAULT_ASR_MODEL，
        //      而那是个**没下载**的模型名，新机器上等于默认选了个用不了的模型）
        const remoteOn = await getRemoteEnabled().catch(() => false)
        if (hasSessionModel()) return
        if (remoteOn) {
          setSelectedModel(REMOTE_ASR_PLACEHOLDER)
          return
        }
        const firstAvailable = list.find((m) => !m.hidden && !m.is_remote && m.status !== 'Missing')
        setSelectedModel(firstAvailable?.name ?? '')
      })

    getDefaultAudioDevices()
      .then((d) => useAppStore.getState().setDefaultDevices(d))
      .catch(() => {})

    // 同步后端翻译开关状态
    getTranslationEnabled()
      .then((v) => useAppStore.getState().setTranslateEnabled(v))
      .catch(() => {})
    // 先按当前 UI 语言设置翻译 home（后端据此决定默认目标语言，不重置当前 target），再读 target
    const home = useLanguageStore.getState().language
    Promise.all([
      getTranslationEngine().catch(() => null),
      setTranslationHomeLang(home).catch(() => {}),
    ])
      .then(([engine]) => {
        if (engine) useAppStore.getState().setTranslationEngine(engine)
        return getTranslationTargetLang().catch(() => null)
      })
      .then((l) => {
        if (l === null) return
        const engine = useAppStore.getState().translationEngine
        // 后端同步来的值若已不在可选项内（引擎变化），回退默认目标并写回后端
        const target = getTranslateTargetLangs(engine).includes(l) ? l : defaultTargetLang(home)
        useAppStore.getState().setTranslateTargetLang(target)
        if (target !== l) ipcSetTranslationTargetLang(target).catch(() => {})
      })
  }, [setModels, setSelectedModel])

  // 模型下载完成后刷新模型列表（修复：引导下载完模型仍显示「未下载」/ 不自动选中）
  useEffect(() => {
    let disposed = false
    let unlisten: (() => void) | undefined
    onModelDownloadProgress((p) => {
      if (p.stage === 'done') {
        sherpaOnnxGetModels()
          .then((list) => {
            setModels(list)
            // 若当前未选中任何可用模型，自动选中第一个已下载的
            // （远程占位名不在本地列表里但同样是有效选择，不能因此被改回本地模型）
            const cur = useAppStore.getState().selectedModel
            const isRemoteSel = cur === 'remote' || cur.startsWith('qwen3-asr-remote')
            const stillAvailable = isRemoteSel || list.some((m) => m.name === cur && m.status !== 'Missing')
            if (!stillAvailable && !useAppStore.getState().isRecording) {
              const first = list.find((m) => !m.hidden && !m.is_remote && m.status !== 'Missing')
              if (first) setSelectedModel(first.name)
            }
          })
          .catch(() => {})
      }
    }).then((fn) => {
      if (disposed) fn()
      else unlisten = fn
    })
    return () => {
      disposed = true
      unlisten?.()
    }
  }, [setModels, setSelectedModel])
}

// Keep the primary action distinct from toggles, even with a red theme.
const SOFT_ACTIVE_BTN = 'bg-accent text-accent-foreground hover:bg-accent'
const TOOL_BTN = 'h-9 w-full justify-start gap-2.5 rounded-md px-2.5 font-medium text-secondary-foreground'
const ICON_BTN = 'size-9 rounded-md p-0'

function ToolHint({ label, children }: { label?: string; children: React.ReactElement }) {
  if (!label) return children
  return (
    <Tooltip.Root>
      <Tooltip.Trigger asChild>{children}</Tooltip.Trigger>
      <Tooltip.Portal>
        <Tooltip.Content side="right" sideOffset={8} className="z-[110] rounded-lg border bg-popover px-2.5 py-1.5 text-xs shadow-sm">
          {label}
        </Tooltip.Content>
      </Tooltip.Portal>
    </Tooltip.Root>
  )
}

export function RecorderControls({ modelSlot }: { modelSlot: HTMLElement | null }) {
  const { isRecording, isPaused, isProcessing, shutdownProgress, shutdownMessage, startRecording, stopRecording, togglePause } = useRecorder()
  useRecorderInit()
  const compact = !!modelSlot && isRecording
  const t = useMessages()

  const selectedModel = useAppStore((s) => s.selectedModel)
  const asrLanguage = useAppStore((s) => s.asrLanguage)
  const localModels = useAppStore((s) => s.models)
  const isMicMuted = useAppStore((s) => s.isMicMuted)
  const setMicMuted = useAppStore((s) => s.setMicMuted)
  const defaultDevices = useAppStore((s) => s.defaultDevices)
  const translateEnabled = useAppStore((s) => s.translateEnabled)
  const translateTargetLang = useAppStore((s) => s.translateTargetLang)
  const translationEngine = useAppStore((s) => s.translationEngine)
  const setTranslateEnabled = useAppStore((s) => s.setTranslateEnabled)
  const setTranslateTargetLang = useAppStore((s) => s.setTranslateTargetLang)
  const setTranslationEngine = useAppStore((s) => s.setTranslationEngine)

  const [setupOpen, setSetupOpen] = useState(false)
  const [subtitleVisible, setSubtitleVisible] = useState(false)
  const [infoOpen, setInfoOpen] = useState(false)
  // Position the portal beside the trigger and keep it visible on resize.
  const infoBtnRef = useRef<HTMLButtonElement | null>(null)
  const infoRef = useRef<HTMLDivElement | null>(null)
  const [translationModels, setTranslationModels] = useState<DownloadableModelInfo[] | null>(null)
  const [remoteEnabled, setRemoteEnabled] = useState(false)
  const [customApiConfigured, setCustomApiConfigured] = useState(false)
  const home = useLanguageStore((s) => s.language)

  // 当前识别模型（录音信息区与热切换回落共用）
  const { remoteAsr } = useAsrModelOptions('realtime')
  // 录音中切换翻译模型：远程部分列出全部具体翻译模型（排除推理模型，与录音前设置弹窗同一口径）
  const remoteTranslate = useRemoteModelChoice('translate_rt', { excludeReasoning: true, usage: 'rt_translate' })

  // ── 录音中热切换流式 ASR 模型（流式↔流式：X-ASR / 远程流式）──
  const [asrSwitching, setAsrSwitching] = useState(false)
  const isRemoteAsrSelected = selectedModel === 'remote' || selectedModel.startsWith('qwen3-asr-remote')
  const currentAsrIsStreaming = isRemoteAsrSelected || selectedModel.startsWith('x-asr-')
  // 下拉选项：本地仅流式 X-ASR（SenseVoice 是 VAD 伪实时，不支持录音中切换）+ 远程流式
  const localStreamingModels = localModels.filter(
    (m) => m.name.startsWith('x-asr-') && m.status !== 'Missing'
  )
  const sessionAsrId = useAppStore((s) => s.recordingRemoteAsrId)
  const savedAsrId = useRemoteModelChoiceStore((s) => s.values.asr)
  // remoteAsr.value is a picker default. Without a catalogue it is empty, and
  // after a refresh it can be the first recommendation, not the running model.
  const remoteId = sessionAsrId || savedAsrId.trim()
  const currentRemoteId = remoteId === 'remote' || remoteId === REMOTE_ASR_PLACEHOLDER ? '' : remoteId
  const asrSwitchValue = isRemoteAsrSelected ? `remote:${currentRemoteId}` : selectedModel
  const selectedRemoteAsr = remoteAsr.models.find((m) => m.id === currentRemoteId)
  const remoteName = selectedRemoteAsr
    ? remoteModelDisplayName(selectedRemoteAsr)
    : currentRemoteId || (remoteAsr.loading ? t.comLoading : t.recRemoteUnknown)
  const hasCurrentOption = isRemoteAsrSelected
    ? remoteEnabled && !!selectedRemoteAsr
    : localStreamingModels.some((m) => m.name === selectedModel)

  // Sessions already running when the page loads did not go through startRecording here.
  useEffect(() => {
    if (isRecording && isRemoteAsrSelected && !sessionAsrId && currentRemoteId && !asrSwitching) {
      useAppStore.setState({ recordingRemoteAsrId: currentRemoteId })
    }
  }, [isRecording, isRemoteAsrSelected, sessionAsrId, currentRemoteId, asrSwitching])
  const asrLanguageDisplay = asrLanguage === 'auto' ? t.recLangAuto : languageLabel(asrLanguage, home)

  // 热切换前先按「目标模型」判断语言支持。远程流式 provider 在
  // switch_streaming_asr_model 内部创建时就固化了 language；如果等切换完成后再
  // setLanguagePreference('auto')，当前会话已经用旧语言建好了，UI 与实际请求会不一致。
  const targetSupportedLanguages = (v: string): string[] => {
    if (v.startsWith('remote:')) {
      const id = v.slice('remote:'.length)
      return remoteAsr.models.find((m) => m.id === id)?.language_codes ?? []
    }
    if (v.startsWith('x-asr-')) return LOCAL_ASR_LANGUAGE_SUPPORT['x-asr'] ?? []
    return []
  }

  const handleAsrSwitch = async (v: string) => {
    if (asrSwitching) return
    const prevModel = selectedModel
    const prevRemoteId = currentRemoteId
    const prevLanguage = useAppStore.getState().asrLanguage
    let languageReset = false
    setAsrSwitching(true)
    try {
      // 必须在持久化新模型/调用 switchAsrModel 之前完成：新 provider 创建时读的就是
      // 这个全局语言偏好。目标语言列表为空（目录未加载/模型未声明）时不冒险回落。
      const currentLanguage = prevLanguage
      const targetLanguages = targetSupportedLanguages(v)
      if (
        currentLanguage !== 'auto' &&
        targetLanguages.length > 0 &&
        !targetLanguages.includes(currentLanguage)
      ) {
        await setLanguagePreference('auto')
        useAppStore.getState().setAsrLanguage('auto')
        languageReset = true
      }
      // 先持久化新选择（后端切换命令读的就是这份配置）。
      // remoteAsr.set 内部已带 asr_mode 持久化（远端模型选择走全局 store），
      // 这里不再重复调 IPC，避免两份写入互相覆盖。
      // 但真实远程模型 id 仍随 apiSaveTranscriptConfig/switchAsrModel 显式传给后端
      // （2026-09-28 竞态修复：set 的持久化是异步的，切换命令不能赌它已落盘）。
      if (v.startsWith('remote:')) {
        const id = v.slice('remote:'.length)
        remoteAsr.set(id)
        await apiSaveTranscriptConfig('remote-qwen3-asr', 'qwen3-asr-remote', null, id)
      } else {
        await apiSaveTranscriptConfig('x-asr', v, null)
      }
      // 再触发后端热切换（录音管线不动，只重启转写子系统）
      await switchAsrModel(v.startsWith('remote:') ? v.slice('remote:'.length) : null)
      useAppStore.setState({
        selectedModel: v.startsWith('remote:') ? REMOTE_ASR_PLACEHOLDER : v,
        recordingRemoteAsrId: v.startsWith('remote:') ? v.slice('remote:'.length) : '',
      })
      toast.success(t.recAsrSwitched)
      if (languageReset) toast.info(t.recLangResetByModel)
    } catch (e) {
      // 切换失败：回滚持久化配置与界面选择，仍在跑的旧引擎不受影响。
      // 语言也必须回滚：旧 provider 仍用切换前的语言，否则 UI 会显示 auto 但实际不是。
      if (languageReset) {
        await setLanguagePreference(prevLanguage).catch(() => {})
        useAppStore.getState().setAsrLanguage(prevLanguage)
      }
      try {
        if (prevModel === 'remote' || prevModel.startsWith('qwen3-asr-remote')) {
          if (prevRemoteId) remoteAsr.set(prevRemoteId)
          await apiSaveTranscriptConfig('remote-qwen3-asr', 'qwen3-asr-remote', null, prevRemoteId || null)
        } else {
          await apiSaveTranscriptConfig(prevModel.startsWith('x-asr-') ? 'x-asr' : 'sherpaonnx', prevModel, null)
        }
      } catch {}
      useAppStore.getState().setSelectedModel(prevModel)
      toast.error(t.recAsrSwitchFailed.replace('{error}', e instanceof Error ? e.message : String(e)))
    } finally {
      setAsrSwitching(false)
    }
  }

  useEffect(() => {
    getDownloadableModels()
      .then(setTranslationModels)
      .catch(() => setTranslationModels([]))
    getRemoteEnabled()
      .then(setRemoteEnabled)
      .catch(() => setRemoteEnabled(false))
  }, [])

  // 自定义 API 引擎是否在引擎下拉中显示（开启翻译时刷新一次，设置页改动后可见）
  useEffect(() => {
    fetchCustomApiConfigured()
      .then(setCustomApiConfigured)
      .catch(() => setCustomApiConfigured(false))
  }, [translateEnabled])

  // 未加载完成时先显示全部引擎，加载后按已下载过滤
  const translationEngines = translationModels === null
    ? (['opus', 'hymt2'] as const)
    : availableTranslationEngines(translationModels)

  const handleSubtitleToggle = async () => {
    const next = !subtitleVisible
    setSubtitleVisible(next)
    try {
      setSubtitleVisible(await toggleSubtitleWindow())
    } catch {
      setSubtitleVisible(!next)
    }
  }

  const handleTranslateToggle = () => {
    const next = !translateEnabled
    setTranslateEnabled(next)
    ipcSetTranslationEnabled(next).catch(() => setTranslateEnabled(!next))
  }

  const handleTargetLangChange = (lang: string) => {
    const prev = translateTargetLang
    setTranslateTargetLang(lang)
    ipcSetTranslationTargetLang(lang).catch(() => setTranslateTargetLang(prev))
  }

  const handleEngineChange = (engine: TranslationEngine) => {
    const prev = translationEngine
    setTranslationEngine(engine)
    ipcSetTranslationEngine(engine).catch(() => setTranslationEngine(prev))
    // 切换引擎后若当前目标语言不再可用（如 hymt2 的日语切到 opus），回退默认目标
    if (!getTranslateTargetLangs(engine).includes(translateTargetLang)) {
      const fallback = defaultTargetLang(home)
      setTranslateTargetLang(fallback)
      ipcSetTranslationTargetLang(fallback).catch(() => {})
    }
  }

  // 翻译模型下拉：本地引擎（opus/hymt2）与自定义 API 原样；远程展开为具体模型（remote:<id>）。
  // 选远程项时先持久化远程子模型选择（全局 store，与其他使用处同步），再切引擎到 remote。
  const handleTranslateModelSelect = (v: string) => {
    if (v.startsWith('remote:')) {
      remoteTranslate.set(v.slice('remote:'.length))
      if (translationEngine !== 'remote') handleEngineChange('remote')
    } else {
      handleEngineChange(v as TranslationEngine)
    }
  }
  const translateModelValue =
    translationEngine === 'remote' ? `remote:${remoteTranslate.value}` : translationEngine
  const translateModelOptionValues = [
    ...(translationEngines.includes('opus') ? ['opus'] : []),
    ...(translationEngines.includes('hymt2') ? ['hymt2'] : []),
    ...(remoteEnabled ? remoteTranslate.models.map((m) => `remote:${m.id}`) : []),
    ...(customApiConfigured ? ['custom-api'] : []),
  ]

  // 目标语言选项按引擎动态生成（全量，不排除 home）；zh/en 沿用既有文案，其余用语言名
  const targetLangOptions = getTranslateTargetLangs(translationEngine).map((code) => ({
    code,
    name:
      code === 'en'
        ? t.recTranslateToEn
        : code === 'zh'
          ? t.recTranslateToZh
          : translateTargetLangLabel(code, t),
  }))

  const handleConfirmSetup = (setup: RecordingSetup) => {
    // 只更新 store：set_mic_mute 需要活动录音（开始前调用会失败），
    // 录音开始后由 useRecorder 的 onRecordingStarted 把该状态下发到音频管线
    setMicMuted(setup.micMuted)
    // 记住这次选的识别模型 —— 此前只在 useRecorder.startRecording 里落库，
    // 结果是「在确认弹窗里换了模型但没真按开始录音」= 选择丢失（用户 2026-09-30 反馈）。
    // 这里改成确认时就写，做到「没开始录音也记住」。
    if (setup.modelName) {
      // ⚠️ 必须先归一化（2026-10-02 真机 bug）：
      //   AsrModelPicker 会把模型名归一化成字面量 'remote'
      //   （见 AsrModelPicker.normalizeAsrModelName），而这里原先直接拿它去
      //   startsWith('qwen3-asr-remote') → **判成非远程** → 存成
      //   provider='sherpaonnx', model='remote' 这种错配，
      //   下次启动本地引擎就会去加载一个名叫 "remote" 的本地模型，必然失败。
      //   日志实证：api_save_transcript_config called (native): provider='sherpaonnx', model='remote'
      const normalized = setup.modelName === 'remote' ? REMOTE_ASR_PLACEHOLDER : setup.modelName
      const isRemote = normalized.startsWith(REMOTE_ASR_PLACEHOLDER)
      apiSaveTranscriptConfig(
        isRemote ? 'remote-qwen3-asr' : normalized.startsWith('x-asr-') ? 'x-asr' : 'sherpaonnx',
        normalized,
        null,
        isRemote ? remoteAsr.value || null : null
      ).catch(() => {})
    }
    startRecording({
      modelName: setup.modelName,
      micDeviceName: setup.micDeviceName,
      systemDeviceName: setup.systemDeviceName,
      language: setup.language,
    })
  }

  const handleToggleMicMute = async () => {
    const next = !isMicMuted
    setMicMuted(next)
    try {
      await ipcSetMicMute(next)
    } catch {
      setMicMuted(!next)
    }
  }

  // 切换录音状态时收起信息展示卡
  useEffect(() => {
    setInfoOpen(false)
  }, [isRecording])

  // Anchor beside the rail, clamped to the viewport even on short windows.
  useEffect(() => {
    if (!infoOpen) return
    const button = infoBtnRef.current
    const card = infoRef.current
    if (!button || !card) return
    const position = () => {
      const r = button.getBoundingClientRect()
      card.style.left = Math.min(r.right + 12, window.innerWidth - card.offsetWidth - 12) + 'px'
      card.style.top = Math.max(12, Math.min(r.bottom, window.innerHeight - 84) - card.offsetHeight) + 'px'
      card.style.visibility = 'visible'
    }
    const escape = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setInfoOpen(false)
    }
    const outside = (e: PointerEvent) => {
      if (!button.contains(e.target as Node) && !card.contains(e.target as Node)) setInfoOpen(false)
    }
    position()
    const observer = new ResizeObserver(position)
    observer.observe(card)
    window.addEventListener('scroll', position, true)
    window.addEventListener('resize', position)
    document.addEventListener('keydown', escape)
    document.addEventListener('pointerdown', outside)
    return () => {
      observer.disconnect()
      window.removeEventListener('scroll', position, true)
      window.removeEventListener('resize', position)
      document.removeEventListener('keydown', escape)
      document.removeEventListener('pointerdown', outside)
    }
  }, [infoOpen, compact, translateEnabled])

  // 信息展示卡数据（selectedModel 在 startRecording 时已回写为实际使用的模型）
  const infoModelDisplay = isRemoteAsrSelected
    ? remoteName
    : selectedModel === 'x-asr-480ms'
      ? t.recModelXAsr + t.mdLocalSuffix
      : selectedModel === 'sense-voice'
        ? t.recModelSenseVoice + t.mdLocalSuffix
        : selectedModel || t.recNoModel
  const infoModeLabel = currentAsrIsStreaming ? t.recBadgeStreaming : t.recBadgeBatch
  const modelTitle = isRemoteAsrSelected && currentRemoteId && currentRemoteId !== infoModelDisplay
    ? `${infoModelDisplay} · ${currentRemoteId}`
    : infoModelDisplay
  // 支持语言：远程取网关目录下发的 languages（四段式按界面语言取段）；本地用既有文案
  const infoModelLangs = isRemoteAsrSelected
    ? pickLangSegment(selectedRemoteAsr?.languages?.trim() || '', home)
    : selectedModel.startsWith('x-asr-')
      ? t.recLangsXAsr
      : selectedModel === 'sense-voice'
        ? t.recLangsSenseVoice
        : ''
  // 模型简介：远程用网关显示名+计费说明；本地用既有介绍文案
  const infoModelDesc = isRemoteAsrSelected
    ? selectedRemoteAsr
      ? `${t.recBadgeRemote} · ${formatModelPrice(selectedRemoteAsr, t)}`
      : ''
    : selectedModel.startsWith('x-asr-')
      ? t.recXAsrDesc
      : selectedModel === 'sense-voice'
        ? t.recSenseVoiceDesc
        : ''
  const infoEngineLabel =
    translationEngine === 'opus'
      ? t.recEngineOpus
      : translationEngine === 'hymt2'
        ? t.recEngineHymt2
        : translationEngine === 'remote'
          ? t.recEngineRemote
          : t.recEngineCustomApi
  const infoTargetLang =
    targetLangOptions.find((o) => o.code === translateTargetLang)?.name || translateTargetLang
  const infoRemoteStatus = !remoteEnabled
    ? t.recInfoRemoteDisabled
    : remoteAsr.models.length > 0
      ? t.recInfoRemoteOnline
      : t.recInfoRemoteOffline

  // Move the same native model selector into the status row in icon mode.
  const modelChooser = (
    <div className={cn('flex flex-col gap-1', !compact && 'mt-3')}>
      <label className={compact ? 'sr-only' : 'pl-2 text-[11px] text-muted-foreground'} htmlFor="live-asr">{t.recAsrSwitchLabel}</label>
      {/* A wrapping label keeps the model visible. Retain the native keyboard and popup menu. */}
      <div className={cn('relative flex min-h-9 items-center gap-1 rounded-lg border border-input bg-white px-2 focus-within:ring-2 focus-within:ring-ring',
        compact ? 'py-0.5' : 'py-1.5')}>
        <div className="min-w-0 flex-1">
          <span aria-hidden="true" data-live-model className={cn('block break-words font-medium',
            compact ? 'truncate text-[11px] leading-[15px]' : 'text-xs leading-[17px]')}>
            {infoModelDisplay}
          </span>
          {compact && (
            <span className="block truncate text-[10px] leading-[13px] text-muted-foreground" title={asrLanguageDisplay}>
              {asrLanguageDisplay}
            </span>
          )}
        </div>
        {currentAsrIsStreaming && <ChevronDown aria-hidden className="size-3.5 shrink-0 text-muted-foreground" />}
        <select
          className="absolute inset-0 h-full w-full cursor-pointer text-xs opacity-0 disabled:cursor-default"
          id="live-asr"
          value={asrSwitchValue}
          disabled={asrSwitching || !currentAsrIsStreaming}
          title={currentAsrIsStreaming ? modelTitle : `${modelTitle} · ${t.recAsrSwitchStreamingOnly}`}
          onChange={(e) => {
            const v = e.target.value
            if (v && v !== asrSwitchValue) void handleAsrSwitch(v)
          }}
        >
          {localStreamingModels.map((m) => (
            <option key={m.name} value={m.name}>
              {m.name.startsWith('x-asr-') ? 'X-ASR' : m.name}
              {t.mdLocalSuffix}
            </option>
          ))}
          {remoteEnabled &&
            remoteAsr.models.map((m) => (
              <option key={m.id} value={`remote:${m.id}`}>
                {remoteModelDisplayName(m)}
              </option>
            ))}
          {!hasCurrentOption && <option value={asrSwitchValue}>{infoModelDisplay}</option>}
        </select>
      </div>
      {asrSwitching && <span className="text-xs text-muted-foreground px-0.5">{t.recAsrSwitching}</span>}
    </div>
  )
  const savingAudio = useAppStore((s) => !!s.savingAudioId)
  const stopLabel = isProcessing
    ? shutdownProgress != null && shutdownProgress > 0
      ? `${t.recStopSaving} ${Math.round(shutdownProgress)}%`
      : t.recStopSaving
    : t.recStop

  return (
    <Tooltip.Provider delayDuration={250}>
      <div className={cn('flex shrink-0 flex-col gap-1.5', compact ? 'w-9' : 'w-[146px]')}>
        {/* 主按钮 */}
        {isRecording ? (
          <ToolHint label={compact ? stopLabel : undefined}>
            <Button
              variant="ghost"
              size="sm"
              className={cn(compact ? ICON_BTN : TOOL_BTN,
                'bg-destructive/[0.08] text-destructive hover:bg-destructive/[0.14] hover:text-destructive')}
              onClick={stopRecording}
              disabled={isProcessing}
            >
              <span className="grid size-4 shrink-0 place-items-center">
                <Square className="!size-3 fill-current" />
              </span>
              <span className={compact ? 'sr-only' : undefined}>{stopLabel}</span>
            </Button>
          </ToolHint>
        ) : (
          <Button size="sm" className="h-10 w-full rounded-full px-3 text-[13px] font-semibold" onClick={() => setSetupOpen(true)} disabled={isProcessing}>
            <Mic className="h-4 w-4" />
            {savingAudio ? t.recStopSaving : isProcessing ? t.recPreparing : t.recStart}
          </Button>
        )}
        {isRecording && isProcessing && shutdownMessage && (
          <p role="status" title={shutdownMessage} className="text-center text-xs text-muted-foreground">
            {compact ? (shutdownProgress != null ? `${Math.round(shutdownProgress)}%` : '…') : shutdownMessage}
          </p>
        )}

        {isRecording && (
          <>
            <div className={cn('mt-1 flex', compact ? 'flex-col gap-1.5' : 'flex-wrap gap-1')}>
              <ToolHint label={compact ? (isPaused ? t.recResume : t.recPause) : undefined}>
                <Button variant="ghost" size="sm" className={compact ? ICON_BTN : 'flex-1 gap-1.5 px-1'} onClick={togglePause}>
                  {isPaused ? <Play className="h-4 w-4" /> : <Pause className="h-4 w-4" />}
                  <span className={compact ? 'sr-only' : undefined}>{isPaused ? t.recResume : t.recPause}</span>
                </Button>
              </ToolHint>
              <ToolHint label={compact ? (isMicMuted ? t.recMuted : t.recMute) : undefined}>
                <Button
                  variant="ghost"
                  size="sm"
                  aria-pressed={isMicMuted}
                  className={cn(compact ? ICON_BTN : 'flex-1 gap-1.5 px-1', isMicMuted && SOFT_ACTIVE_BTN)}
                  onClick={handleToggleMicMute}
                >
                  {isMicMuted ? <MicOff className="h-4 w-4" /> : <Mic className="h-4 w-4" />}
                  <span className={compact ? 'sr-only' : undefined}>{isMicMuted ? t.recMuted : t.recMute}</span>
                </Button>
              </ToolHint>
            </div>

            {compact ? createPortal(modelChooser, modelSlot) : modelChooser}
            {!compact && (
              <div className="mb-3 mt-1 flex w-full flex-col gap-1 px-2 py-1.5">
                <span className="text-[11px] text-muted-foreground">{t.recRecogLang}</span>
                <span className="truncate px-0.5 text-xs font-medium" title={asrLanguageDisplay}>
                  {asrLanguageDisplay}
                </span>
              </div>
            )}
            <ToolHint label={compact ? (translateEnabled ? t.recTranslating : t.recTranslate) : undefined}>
              <Button
                variant="ghost"
                size="sm"
                className={cn(compact ? ICON_BTN : TOOL_BTN, translateEnabled && SOFT_ACTIVE_BTN)}
                aria-pressed={translateEnabled}
                onClick={handleTranslateToggle}
                title={compact ? undefined : t.recTranslateTitle}
              >
                <Languages className="h-4 w-4" />
                <span className={compact ? 'sr-only' : undefined}>{translateEnabled ? t.recTranslating : t.recTranslate}</span>
              </Button>
            </ToolHint>
            <ToolHint label={compact ? t.recSubtitle : undefined}>
              <Button
                variant="ghost"
                size="sm"
                className={cn(compact ? ICON_BTN : TOOL_BTN, subtitleVisible && SOFT_ACTIVE_BTN)}
                aria-pressed={subtitleVisible}
                onClick={handleSubtitleToggle}
                title={compact ? undefined : t.recSubtitleTitle}
              >
                <Captions className="h-4 w-4" />
                <span className={compact ? 'sr-only' : undefined}>{t.recSubtitle}</span>
              </Button>
            </ToolHint>
            {translateEnabled && (
              <>
                <ToolHint label={compact ? `${t.recTargetLang} · ${infoTargetLang}` : undefined}>
                  <div className={compact ? 'relative grid size-9 place-items-center rounded-lg hover:bg-muted focus-within:ring-2 focus-within:ring-ring' : undefined}>
                    {compact && <Globe2 className="size-4" />}
                    <select
                      aria-label={t.recTargetLang}
                      className={compact ? 'absolute inset-0 size-full cursor-pointer opacity-0' : 'h-8 w-full rounded-lg bg-muted/70 px-2 text-xs hover:bg-muted'}
                      value={translateTargetLang}
                      onChange={(e) => handleTargetLangChange(e.target.value)}
                      title={t.recTargetLang}
                    >
                      {targetLangOptions.map((o) => (
                        <option key={o.code} value={o.code}>
                          {o.name}
                        </option>
                      ))}
                    </select>
                  </div>
                </ToolHint>
                <ToolHint label={compact ? `${t.recTranslateModelLabel} · ${infoEngineLabel}` : undefined}>
                  <div className={compact ? 'relative grid size-9 place-items-center rounded-lg hover:bg-muted focus-within:ring-2 focus-within:ring-ring' : 'flex flex-col gap-1'}>
                    {compact && <Cpu className="size-4" />}
                    <label htmlFor="live-translation-model" className={compact ? 'sr-only' : 'pl-2 text-[11px] text-muted-foreground'}>{t.recTranslateModelLabel}</label>
                    <select
                      className={compact ? 'absolute inset-0 size-full cursor-pointer opacity-0' : 'h-8 w-full rounded-lg border border-input bg-white px-2 text-xs hover:bg-muted/50'}
                      id="live-translation-model"
                      value={translateModelValue}
                      onChange={(e) => handleTranslateModelSelect(e.target.value)}
                      title={t.recTranslateModelLabel}
                    >
                      {translationEngines.includes('opus') && <option value="opus">{t.recEngineOpus}</option>}
                      {translationEngines.includes('hymt2') && <option value="hymt2">{t.recEngineHymt2}</option>}
                      {/* 远程翻译模型逐个列出（display_name），不再是笼统的一个「远程模型」 */}
                      {remoteEnabled && remoteTranslate.models.length > 0 && (
                        <optgroup label={t.recAsrGroupRemote}>
                          {remoteTranslate.models.map((m) => (
                            <option key={m.id} value={`remote:${m.id}`}>
                              {remoteModelDisplayName(m)}
                            </option>
                          ))}
                        </optgroup>
                      )}
                      {customApiConfigured && <option value="custom-api">{t.recEngineCustomApi}</option>}
                      {/* 兜底：当前值不在选项里（如远程目录未加载完）时显示占位，避免 select 空白 */}
                      {!translateModelOptionValues.includes(translateModelValue) && (
                        <option value={translateModelValue}>
                          {translationEngine === 'remote' ? t.recEngineRemote : translateModelValue}
                        </option>
                      )}
                    </select>
                  </div>
                </ToolHint>
              </>
            )}

            {/* 打开 Windows 音频设备设置页（仅录音中显示） */}
            <ToolHint label={compact ? t.recAudioDevices : undefined}>
              <Button
                variant="ghost"
                size="sm"
                className={compact ? ICON_BTN : TOOL_BTN}
                title={compact ? undefined : t.recOpenSoundTitle}
                onClick={() => openSystemSoundSettings().catch(() => {})}
              >
                <Speaker className="h-4 w-4" />
                <span className={compact ? 'sr-only' : undefined}>{t.recAudioDevices}</span>
              </Button>
            </ToolHint>
          </>
        )}

        {/* 信息展示：录音开始后才出现，固定排在所有控制按钮最下面；悬浮卡显示当前会话详情。
            用 Portal 挂到 body（fixed 定位）——左栏容器是 overflow-y-auto，
            旧 absolute 方案超出栏宽的部分会被整体裁剪（2026-09-17 用户反馈「展示区域不全」的根因）。 */}
        {isRecording && (
          <div className="relative">
            <ToolHint label={compact ? t.recInfoToggle : undefined}>
              <Button
                ref={infoBtnRef}
                variant="ghost"
                size="sm"
                className={cn(
                  compact ? ICON_BTN : TOOL_BTN,
                'text-muted-foreground',
                  infoOpen && 'bg-accent text-foreground'
                )}
                aria-expanded={infoOpen} aria-controls="recorder-info"
                onClick={() => setInfoOpen((v) => !v)}
              >
                <Info className="h-3.5 w-3.5" />
                <span className={compact ? 'sr-only' : undefined}>{t.recInfoToggle}</span>
              </Button>
            </ToolHint>
            {infoOpen && createPortal(
              <div
                className="fixed z-[100] w-[280px] break-words space-y-2 rounded-md border bg-popover p-3 text-[11px] text-muted-foreground shadow-xl"
                id="recorder-info" ref={infoRef}
                style={{ visibility: 'hidden', maxHeight: 'calc(100vh - 24px)', overflowY: 'auto' }}
              >
                {/* 语音识别：模型名 + 流式/非流式 + 支持语言 + 模型简介 */}
                <div className="space-y-0.5">
                  <p>
                    <span className="font-medium text-foreground">{t.recLabelAsr}</span>
                    {modelTitle} · {infoModeLabel}
                  </p>
                  {infoModelLangs && (
                    <p className="text-muted-foreground/80">
                      <span className="font-medium text-foreground">{t.recLabelLangs}</span>
                      {infoModelLangs}
                    </p>
                  )}
                  {infoModelDesc && <p className="leading-relaxed text-muted-foreground/70">{infoModelDesc}</p>}
                </div>
                <div className="border-t border-border/50" />
                <p>
                  <span className="font-medium text-foreground">{t.recTranslate}: </span>
                  {translateEnabled ? `${infoEngineLabel} · ${infoTargetLang}` : t.recInfoTranslateOff}
                </p>
                <p className="break-all" title={defaultDevices.microphone || t.recNoDevice}>
                  <span className="font-medium text-foreground">{t.recLabelMic}</span>
                  {defaultDevices.microphone || t.recNoDevice}
                </p>
                <p className="break-all" title={defaultDevices.speaker || t.recNoDevice}>
                  <span className="font-medium text-foreground">{t.recLabelSpeaker}</span>
                  {defaultDevices.speaker || t.recNoDevice}
                </p>
                <p>
                  <span className="font-medium text-foreground">{t.recInfoRemoteLabel}: </span>
                  {infoRemoteStatus}
                </p>
              </div>,
              document.body
            )}
          </div>
        )}

        <RecordingSetupDialog open={setupOpen} onOpenChange={setSetupOpen} onConfirm={handleConfirmSetup} />
      </div>
    </Tooltip.Provider>
  )
}

/** 单路迷你电平条（原始 RMS，开方缩放便于观察） */
/**
 * 单路电平条。muted=true 时进入「已静音」外观：
 *   整体压暗 + 灰白 45° 斜纹铺满 + 红色 MicOff 图标。
 * 为什么用斜纹而不是单纯变色：变色在深色主题下容易被误读成「音量小」，
 * 斜纹是通用的「已屏蔽」符号语言，12px 宽度下也能一眼区分（2026-09-30 用户要求）。
 */
function LevelMeter({
  label,
  value,
  title,
  muted = false,
}: {
  label: string
  value: number
  title: string
  muted?: boolean
}) {
  const h = Math.min(1, Math.sqrt(Math.max(0, value)) * 1.5)
  return (
    <div className={cn('flex items-center gap-1', muted && 'opacity-60')} title={title}>
      <span className="text-[10px] text-muted-foreground">{label}</span>
      <div className="h-5 w-1.5 rounded-sm bg-muted overflow-hidden flex flex-col-reverse">
        {muted ? (
          // 满格斜纹：表示「这条路被切断了」，与音量大小无关
          <div
            className="w-full"
            style={{
              height: '100%',
              backgroundImage:
                'repeating-linear-gradient(45deg, rgba(115,115,125,0.75) 0 2px, rgba(0,0,0,0) 2px 4px)',
            }}
          />
        ) : (
          <div className="w-full bg-primary transition-[height] duration-75" style={{ height: `${h * 100}%` }} />
        )}
      </div>
      {muted && <MicOff className="h-3 w-3 shrink-0 text-destructive" />}
    </div>
  )
}

/** 用户点过「不再显示」后置 true，之后不再展示麦克风静音提示 */
const MIC_HINT_DISMISSED_KEY = 'recorder.micHintDismissed'

/**
 * 录音中「连续没有声音」提醒（后端 simple_level_monitor 检测，30 秒无声推一次、
 * 有声音后推 cleared）。以前录了 9 分钟全是静音界面也毫无提示，用户只能事后发现没字。
 */
function useSilenceWarning(isRecording: boolean) {
  const [warning, setWarning] = useState<SilenceWarning | null>(null)

  useEffect(() => {
    let disposed = false
    const unlistens: Array<() => void> = []
    const keep = (p: Promise<() => void>) =>
      p.then((fn) => (disposed ? fn() : unlistens.push(fn))).catch(() => {})
    keep(onAudioSilenceWarning((w) => setWarning(w)))
    keep(onAudioSilenceCleared(() => setWarning(null)))
    return () => {
      disposed = true
      unlistens.forEach((fn) => fn())
    }
  }, [])

  useEffect(() => {
    if (!isRecording) setWarning(null)
  }, [isRecording])

  return { warning, dismiss: () => setWarning(null) }
}

function SilenceWarningBanner({
  warning,
  isMicMuted,
  onUnmute,
  onDismiss,
}: {
  warning: SilenceWarning
  isMicMuted: boolean
  onUnmute: () => void
  onDismiss: () => void
}) {
  const t = useMessages()
  const playing = warning.playing_device
  return (
    <div
      role="alert"
      className="flex items-start gap-2 rounded-md border border-amber-200 bg-amber-50 px-3 py-2 text-amber-800"
    >
      <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0 text-amber-600" />
      <div className="min-w-0 flex-1 space-y-0.5 text-xs leading-relaxed">
        <div className="font-medium">
          {t.recSilenceTitle.replaceAll('{n}', String(warning.silent_secs))}
        </div>
        <div>{t.recSilenceBody}</div>
        {playing && (
          <div>
            {t.recSilencePlayingHint
              .replaceAll('{dev}', playing)
              .replaceAll('{sys}', warning.system_device ?? '')}
          </div>
        )}
        {isMicMuted ? (
          <div>{t.recSilenceMicMuted}</div>
        ) : (
          warning.mic_device && (
            <div>{t.recSilenceMicNoSignal.replaceAll('{mic}', warning.mic_device)}</div>
          )
        )}
      </div>
      <div className="flex shrink-0 flex-col items-stretch gap-1">
        <button
          type="button"
          className="whitespace-nowrap rounded border border-amber-300 bg-white px-2 py-0.5 text-[11px] hover:bg-amber-100"
          onClick={() => openSystemSoundSettings().catch(() => {})}
        >
          {t.recSoundSettings}
        </button>
        {isMicMuted && (
          <button
            type="button"
            className="whitespace-nowrap rounded border border-amber-300 bg-white px-2 py-0.5 text-[11px] hover:bg-amber-100"
            onClick={onUnmute}
          >
            {t.recSilenceUnmute}
          </button>
        )}
        <button
          type="button"
          className="whitespace-nowrap rounded px-2 py-0.5 text-[11px] text-amber-700 hover:bg-amber-100"
          onClick={onDismiss}
        >
          {t.recSilenceDismiss}
        </button>
      </div>
    </div>
  )
}

/** 右栏上方信息行：空闲时显示录制来源提示；录音时显示计时 + 双路电平 + 真实频谱 */
export function RecorderInfo() {
  const isRecording = useAppStore((s) => s.isRecording)
  const isPaused = useAppStore((s) => s.isPaused)
  const recordingDuration = useAppStore((s) => s.recordingDuration)
  const audioLevels = useAppStore((s) => s.audioLevels)
  const models = useAppStore((s) => s.models)
  const isMicMuted = useAppStore((s) => s.isMicMuted)
  const setMicMuted = useAppStore((s) => s.setMicMuted)
  const t = useMessages()
  // 静音提示可被用户永久关掉（设置项 recorder.micHintDismissed）
  const [hintDismissed, setHintDismissed] = useState(false)

  useEffect(() => {
    apiGetSettings()
      .then((st) => setHintDismissed(!!st[MIC_HINT_DISMISSED_KEY]))
      .catch(() => {})
  }, [])

  const dismissMicHint = () => {
    setHintDismissed(true)
    apiSaveSetting(MIC_HINT_DISMISSED_KEY, 'true').catch(() => {})
  }

  useAudioLevel()
  const silence = useSilenceWarning(isRecording)

  /** 点提示语直接取消静音（省得用户去找按钮）。失败则回滚，避免状态与后端不一致。 */
  const handleUnmuteMic = async () => {
    setMicMuted(false)
    try {
      await ipcSetMicMute(false)
    } catch {
      setMicMuted(true)
    }
  }

  const anyModelInstalled = models.some((m) => !m.hidden && !m.is_remote && m.status !== 'Missing')

  if (!isRecording) {
    // 空闲时在开始按钮旁提示录制来源（开始录音后此区域被计时器替换，提示自然消失）；
    // 未安装模型时同时显示警告
    return (
      <div className="flex flex-col gap-2">
        <p className="flex min-h-8 items-center text-xs text-muted-foreground">
          {t.recSourceHint}
        </p>
        {!anyModelInstalled && (
          <div className="rounded-md border border-amber-200 bg-amber-50 px-4 py-3">
            <div className="text-sm font-medium text-amber-800">{t.recNoModelTitle}</div>
            <div className="mt-0.5 text-sm text-amber-700">
              {t.recNoModelPre}{' '}
              <Link href="/settings" className="text-primary underline">
                {t.recNoModelLink}
              </Link>{' '}
              {t.recNoModelPost}
            </div>
          </div>
        )}
      </div>
    )
  }

  return (
    <div className="flex w-full flex-col gap-2">
    <div className="flex gap-3 items-center min-h-8 w-full">
      <span className="sh-rec-dot text-red-500 shrink-0" />
      <span className="font-mono text-[18px] font-medium tracking-tight leading-none tabular-nums">
        {formatDuration(recordingDuration)}
      </span>
      {isPaused && <Badge variant="warning">{t.recPaused}</Badge>}
      {/* 顺序：系统音频在左、麦克风在右 —— 这样静音提示紧挨着麦克风条（2026-09-30 用户要求） */}
      <div className="flex items-center gap-2 shrink-0">
        <LevelMeter label={t.recSysShort} value={audioLevels.system} title={t.recSysLevelTitle} />
        <LevelMeter
          label={t.recMicShort}
          value={audioLevels.mic}
          title={isMicMuted ? t.recMicMutedHint : t.recMicLevelTitle}
          muted={isMicMuted}
        />
      </div>
      {/* Allow the hint to wrap on narrow windows, including longer translations. */}
      {isMicMuted && !hintDismissed && (
        <div className="flex min-w-0 flex-1 basis-40 max-w-[326px] items-center gap-2">
          <button
            type="button"
            onClick={handleUnmuteMic}
            title={t.recMicMutedHint}
            className="min-w-0 flex-1 text-left text-[11px] leading-[1.35] text-muted-foreground hover:text-foreground hover:underline"
          >
            {t.recMicMutedHint}
          </button>
          {/* 「不再显示」用**明确的文字**而不是小 ✕（2026-10-01 改）：
              上一版是 10px 半透明的 ✕，用户实际使用中**完全没注意到**，
              反馈「让你加的关闭功能也没有」。文字按钮一眼可见，不会再被漏掉。
              点击后写入设置 recorder.micHintDismissed，永久不再显示。 */}
          <button
            type="button"
            onClick={dismissMicHint}
            title={t.recMicMutedHintDismiss}
            className="shrink-0 whitespace-nowrap rounded-md bg-muted/60 px-2 py-1 text-[11px] leading-none text-muted-foreground hover:bg-muted hover:text-foreground"
          >
            {t.recMicMutedHintDismiss}
          </button>
        </div>
      )}
      {/* 能量条：ml-auto 整体靠右与计时/指示灯拉开间距；flex-1 加宽、max-w 限宽、min-w 防窄窗口溢出 */}
      <div className={cn("ml-auto min-w-[62px] max-w-[360px] flex-1 px-2 h-7", isPaused && "hidden lg:block")}>
        <AudioSpectrumBars />
      </div>
    </div>
    {silence.warning && (
      <SilenceWarningBanner
        warning={silence.warning}
        isMicMuted={isMicMuted}
        onUnmute={handleUnmuteMic}
        onDismiss={silence.dismiss}
      />
    )}
    </div>
  )
}
