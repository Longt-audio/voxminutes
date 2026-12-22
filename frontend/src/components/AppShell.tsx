'use client'

import Link from 'next/link'
import { usePathname, useRouter } from 'next/navigation'
import { useEffect, useRef, useState } from 'react'
import { getVersion } from '@tauri-apps/api/app'
import { FileText, History, Settings, Minus, Square, X, Copy, Languages, Eraser, User, Volume2, AlertTriangle } from 'lucide-react'
import { getCurrentWindow } from '@tauri-apps/api/window'
import { toast } from 'sonner'
import { Button } from '@/components/ui/button'
import { useMessages } from '@/i18n/useMessages'
import { useModelLoadingToasts } from '@/hooks/useModelLoadingToasts'
import { useTranscripts } from '@/hooks/useTranscripts'
import { useRecordingStateSync } from '@/hooks/useRecordingStateSync'
import { useTranscriptionStatus } from '@/hooks/useTranscriptionStatus'
import { useTranscriptionErrorToasts } from '@/hooks/useTranscriptionErrorToasts'
import { useRetranscriptionEvents } from '@/hooks/useRetranscriptionEvents'
import { useOrphanRecoveryNotice } from '@/hooks/useOrphanRecoveryNotice'
import { useRecordingTimer } from '@/hooks/useRecorder'
import { WelcomeDialog } from '@/components/onboarding/WelcomeDialog'
import { RemoteMessages } from '@/components/RemoteMessages'
import { UpdateBanner } from '@/components/UpdateBanner'
import { ImportantNoticeBanner } from '@/components/ImportantNoticeBanner'
import { LowCreditBanner } from '@/components/LowCreditBanner'
import { clearAllModelBackends, warmRemoteStreaming, onRecordingError } from '@/services/ipc'
import { recordDiagEvent } from '@/lib/frontendDiag'
import { useRemoteCatalogStore } from '@/stores/remoteCatalogStore'
import { useAppStore } from '@/state'
import { useTranslatePageStore } from '@/stores/translatePageStore'
// ⚠️ 必须由**客户端组件**引入前端日志桥：以前它只在 app/layout.tsx（Server Component）
// 里 import，模块只在 Node 侧求值一次（那里没有 window → isTauri=false），
// 浏览器端根本没被执行 → 前端 console.error/warn 从来没进过 app_*.log
// （2026-09-26 排查白屏事故时发现：整个日志里 0 条前端日志）。
// AppShell 是 'use client'，浏览器端会真正求值并接管 console。
import '@/services/logger'
import { SpectrumMark } from './SpectrumMark'

/**
 * VoxMinutes 应用外壳：无边框窗口的自定义标题栏（拖动区 + 导航 + 窗口控制按钮）。
 * MVP 只有三个入口：实时转录 / 历史记录 / 设置。
 */

const NAV_ITEMS = [
  { href: '/', msgKey: 'navTranscribe', icon: FileText },
  { href: '/history', msgKey: 'navHistory', icon: History },
  { href: '/translate', msgKey: 'navTranslate', icon: Languages },
  { href: '/tts', msgKey: 'navTts', icon: Volume2 },
  { href: '/settings', msgKey: 'navSettings', icon: Settings },
  { href: '/account', msgKey: 'navAccount', icon: User },
] as const

const appWindow = () => getCurrentWindow()

function formatDuration(totalSeconds: number): string {
  const pad = (n: number) => String(n).padStart(2, '0')
  const h = Math.floor(totalSeconds / 3600)
  const m = Math.floor((totalSeconds % 3600) / 60)
  const s = totalSeconds % 60
  return `${pad(h)}:${pad(m)}:${pad(s)}`
}

function WindowControls() {
  const [maximized, setMaximized] = useState(false)
  const t = useMessages()

  useEffect(() => {
    let generation = 0
    const refresh = async () => {
      const request = ++generation
      const value = await appWindow().isMaximized().catch(() => false)
      if (request !== generation) return
      document.documentElement.toggleAttribute('data-maximized', value)
      setMaximized(value)
    }
    void refresh()
    const unlisten = appWindow().onResized(refresh)
    return () => {
      generation++
      unlisten.then((fn) => fn()).catch(() => {})
    }
  }, [])

  return (
    <div className="flex items-center self-stretch">
      <button
        className="h-full w-11 focus-visible:-outline-offset-2 flex items-center justify-center text-muted-foreground transition-colors hover:bg-muted hover:text-foreground"
        onClick={() => appWindow().minimize().catch(() => {})}
        title={t.winMinimize}
      >
        <Minus className="h-4 w-4" />
      </button>
      <button
        className="h-full w-11 focus-visible:-outline-offset-2 flex items-center justify-center text-muted-foreground transition-colors hover:bg-muted hover:text-foreground"
        onClick={() => appWindow().toggleMaximize().catch(() => {})}
        title={maximized ? t.winRestore : t.winMaximize}
      >
        {maximized ? <Copy className="h-3.5 w-3.5" /> : <Square className="h-3.5 w-3.5" />}
      </button>
      <button
        className="h-full w-11 focus-visible:-outline-offset-2 flex items-center justify-center text-muted-foreground transition-colors hover:bg-destructive hover:text-white"
        onClick={() => appWindow().close().catch(() => {})}
        title={t.winClose}
      >
        <X className="h-4 w-4" />
      </button>
    </div>
  )
}

export function AppShell({ children }: { children: React.ReactNode }) {
  const router = useRouter()
  const rawPathname = usePathname()
  const pathname = rawPathname.replace(/\/$/, '') || '/'
  const t = useMessages()
  useModelLoadingToasts()
  useTranscriptionErrorToasts()
  // 实时转写事件全局监听（2026-09-24）：以前这个订阅挂在录音页的 TranscriptPanel 里，
  // **切到别的页面就退订**→ 那段音频虽然照常识别/落盘，界面上却永久缺一截
  // （用户实测「切页面时音频没被识别」，其实文件里是完整的）。挂到 AppShell 后
  // 面板只负责渲染 store，不再拥有订阅。
  useTranscripts()
  // 录音状态全局同步（切页面后指示条/状态不丢；录音页仍负责保存与跳转）
  useRecordingStateSync()
  // 识别链路状态（2026-09-29）：识别因积分不足等原因停止后，界面必须看得出来
  // （此前胶囊一直显示「实时转写中」，用户以为还在识别）
  useTranscriptionStatus()
  // 离线（重）识别事件全局监听：切页面不丢进度、完成仍有提示（见该 hook 注释）
  useRetranscriptionEvents()
  // 孤儿录音恢复提示（2026-10-16，A5：启动时恢复中断录音后给用户可见提示）
  useOrphanRecoveryNotice()
  // 录音错误全局监听（2026-10-16，P1-① 第 4 项）：后端 recording-error 事件
  // （可恢复音频错误累计 / 设备异常）此前**没有任何前端消费者** —— 自动停录时
  // 用户完全无感（10-12「半死录音」状态）。这里做全局 toast + 诊断留痕。
  const tRef = useRef(t)
  tRef.current = t
  useEffect(() => {
    let disposed = false
    let unlisten: (() => void) | undefined
    onRecordingError((msg) => {
      // Never store the raw backend error prose in the diagnostic snapshot:
      // only the event kind is metadata, the message may contain user text.
      recordDiagEvent('recording_error')
      toast.error(tRef.current.recRecordingError.replace('{error}', msg), { duration: 10000 })
    })
      .then((fn) => {
        if (disposed) fn()
        else unlisten = fn
      })
      .catch(() => {})
    return () => {
      disposed = true
      unlisten?.()
    }
  }, [])

  // 版本号从 Tauri 运行时读取（跟随 tauri.conf.json，不再硬编码）
  const [version, setVersion] = useState('')
  useEffect(() => {
    getVersion().then(setVersion).catch(() => {})
  }, [])

  // 远程模型目录：初次强刷 + 60s 轮询（后台改了前端实时生效），卸载时停止
  useEffect(() => {
    const catalog = useRemoteCatalogStore.getState()
    catalog.startPolling()
    void catalog.refresh(true)
    return () => useRemoteCatalogStore.getState().stopPolling()
  }, [])

  // 流式识别通道提前预热（fire-and-forget）：把 ~3.5s 的跨境握手挪到启动后的空闲时间，
  // 点「开始录音」时命中 5 分钟预检缓存即免等待。未配置远程时后端直接跳过。
  useEffect(() => {
    warmRemoteStreaming()
  }, [])

  // 录音进行中的全局指示（2026-09-24）：录音/识别都在 Rust 侧跑，切页面不受影响；
  // 这里只做「看得见」——底部栏右侧常驻「● 时长 实时转写中」，任何页面可见，
  // 点击回到实时转录页。时长与录音页主计时器共用 recordingDuration（暂停时冻结）；
  // 计时器全局挂载在这里，切到别的页面也不会停走。
  const isRecording = useAppStore((s) => s.isRecording)
  const isPaused = useAppStore((s) => s.isPaused)
  const recordingDuration = useAppStore((s) => s.recordingDuration)
  const asrStopReason = useAppStore((s) => s.asrStopReason)
  // 暂停只覆盖健康/重连提示；积分、配置和真实采集故障优先，不能被暂停文案掩盖。
  const showPaused =
    isPaused && (!asrStopReason || asrStopReason === 'reconnecting')
  useRecordingTimer()

  // 「识别已停止」胶囊文案：原因来自 Rust 事件（积分不足/服务不可用/重连中/采集异常），
  // 点击仍回到实时转录页（那里可切模型或停止录音）。
  const stoppedText =
    asrStopReason === 'credits'
      ? t.recAsrStoppedCredits
      : asrStopReason === 'config' || asrStopReason === 'unavailable'
        ? t.recAsrStoppedConfig
        : asrStopReason === 'reconnecting'
          ? t.recAsrReconnecting
          : asrStopReason === 'audio_stalled'
            ? t.recAsrStoppedAudioStalled
            : t.recAsrStopped
  const stoppedTitle = stoppedText
  const showStopped = !!asrStopReason && !showPaused

  // 清空：实时转录/翻译页的显示文本随时可清（纯显示态，不影响后端录音数据与已保存文件）；
  // 模型后台只在非录音时清（录音中本地 ASR/翻译模型正在工作，卸载会中断转写——用户已拍板）
  const handleClearMemory = async () => {
    const recording = useAppStore.getState().isRecording
    useAppStore.getState().clearTranscripts()
    useTranslatePageStore.getState().setInput('')
    useTranslatePageStore.getState().setOutput('')
    if (recording) {
      toast.success(t.setClearTextDone)
      return
    }
    try {
      await clearAllModelBackends()
      toast.success(t.setClearAllDone)
    } catch (e) {
      toast.error(t.setClearFailed.replace('{error}', String(e)))
    }
  }

  return (
    <div className="app-frame flex h-screen flex-col overflow-hidden bg-background">
      <header
        data-tauri-drag-region
        className="flex items-center justify-between pl-5 h-[54px] shrink-0 bg-card select-none"
      >
        <div data-tauri-drag-region className="flex items-center gap-5 min-w-0">
          {/* Logo */}
          <div data-tauri-drag-region className="flex items-center gap-2">
            <SpectrumMark />
            <h1 data-tauri-drag-region className="text-[14px] font-semibold tracking-tight">
              VoxMinutes
            </h1>
          </div>

          {/* 导航（按钮间隙也作为拖动区） */}
          <nav data-tauri-drag-region className="flex items-center gap-0.5">
            {NAV_ITEMS.map(({ href, msgKey, icon: Icon }) => {
              const active = pathname === href || pathname.startsWith(href + '/')
              return (
                <Button
                  key={href}
                  variant="ghost"
                  size="sm"
                  className={`h-[31px] rounded-full gap-1.5 px-2 lg:px-3 [&_svg]:size-[15px] ${active ? 'bg-accent text-primary font-semibold' : 'text-muted-foreground'}`}
                  asChild
                >
                  <Link href={href} aria-current={active ? 'page' : undefined}>
                    <Icon className="hidden lg:block" /> {t[msgKey]}
                  </Link>
                </Button>
              )
            })}
          </nav>
        </div>

        <div data-tauri-drag-region className="flex items-center gap-3 self-stretch">
          <Button
            variant="ghost"
            size="sm"
            className="h-8 px-2 gap-1.5 text-xs text-muted-foreground"
            onClick={handleClearMemory}
            aria-label={t.setClearMemoryShort}
            title={t.setClearMemoryHint}
          >
            <Eraser className="h-3.5 w-3.5" />
            <span className="hidden lg:inline">{t.setClearMemoryShort}</span>
          </Button>
          <WindowControls />
        </div>
      </header>

      {/* 软件更新提醒横幅（页首，新版本可用时显示）+ 重要信息推送（网关下发，同一条关闭后不再弹出）
          + 积分不足提醒（低于阈值时显示，三条横幅文档流内上下堆叠） */}
      <div className="max-h-[24vh] shrink-0 overflow-y-auto custom-scrollbar">
        <LowCreditBanner />
        <ImportantNoticeBanner />
        <UpdateBanner />
      </div>

      <main className="flex-1 min-h-0 overflow-hidden relative">{children}</main>

      {/* 欢迎弹窗：欢迎词 + 公告 + 远程/本地模型设置（每次启动弹出，可勾选不再打开） */}
      <WelcomeDialog />

      {/* 底部栏：左侧技巧/推送轮播；右侧录音中指示（点击回实时转录页）+ 版本号 */}
      <footer className="shrink-0 h-8 flex items-center justify-between gap-3 bg-card select-none px-5 min-w-0">
        <RemoteMessages />
        <div className="flex shrink-0 items-center gap-3">
          {isRecording && (
            <button
              type="button"
              onClick={() => router.push('/')}
              className={
                showStopped
                  ? 'flex items-center gap-1.5 rounded-full px-2 py-0.5 text-[11px] font-medium text-amber-700 transition-colors hover:bg-muted dark:text-amber-400'
                  : 'flex items-center gap-1.5 rounded-full px-2 py-0.5 text-[11px] font-medium text-muted-foreground transition-colors hover:bg-muted dark:text-red-400'
              }
              title={showPaused ? t.recPaused : showStopped ? stoppedTitle : t.recBackToLive}
            >
              {showStopped ? (
                // 识别已停止：不再脉冲（脉冲=还在识别），改成静态三角，颜色转琥珀
                <AlertTriangle className="h-3 w-3" />
              ) : (
                <span className={showPaused ? 'h-1.5 w-1.5 rounded-full bg-amber-500' : 'h-1.5 w-1.5 rounded-full bg-red-500 animate-pulse'} />
              )}
              <span className="tabular-nums">{formatDuration(recordingDuration)}</span>
              <span>{showPaused ? t.recPaused : showStopped ? stoppedText : t.recLiveTranscribing}</span>
            </button>
          )}
          {version && (
            <span className="text-[11px] tabular-nums text-muted-foreground/60">v{version}</span>
          )}
        </div>
      </footer>
    </div>
  )
}
