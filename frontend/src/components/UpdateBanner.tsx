'use client'

import { useCallback, useEffect, useRef, useState } from 'react'
import { getVersion } from '@tauri-apps/api/app'
import { X, Rocket } from 'lucide-react'
import { fetchRemoteMessages, openExternalUrl, type RemoteLatestVersion } from '@/services/ipc'
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from '@/components/ui/dialog'
import { Button } from '@/components/ui/button'
import { LATEST_DOWNLOAD_URL } from '@/lib/site'
import { isSameAppVersion, progressPercent, useAppUpdater } from '@/hooks/useAppUpdater'
import { useMessages } from '@/i18n/useMessages'
import { useLanguageStore } from '@/stores/languageStore'
import { pickLangSegment } from '@/lib/langSegment'
import { isNewerVersion } from '@/lib/semver'

/** 轮询间隔（毫秒）：客户端定时向网关拉取最新版本号，版本更高才显示横幅。 */
const POLL_INTERVAL_MS = 60_000

/** 自动检查失败后或清单版本与公告不一致时的自动重试冷却（避免紧密重试循环） */
const AUTO_CHECK_COOLDOWN_MS = 30_000

/** localStorage 键：用户确认「不再提示」后彻底禁用更新横幅 */
const NEVER_REMIND_KEY = 'vox:updateBanner.neverRemind'

/** 软件更新提醒横幅：客户端定时轮询网关 latest-version，高于当前版本时显示在页面最上方。
 *  逻辑：后台「版本更新」发布版本号 → 客户端每 60s（+启动时）拉取 → 更高才显示。
 *  关闭 X：本次会话内记住该版本号（新版本出现会再次显示）；
 *  「不再提示」：弹确认框，确认后写 localStorage 彻底禁用更新横幅。 */
export function UpdateBanner() {
  const t = useMessages()
  const lang = useLanguageStore((s) => s.language)
  const [latest, setLatest] = useState<RemoteLatestVersion | null>(null)
  const [current, setCurrent] = useState('')
  const [dismissedVersion, setDismissedVersion] = useState<string | null>(null)
  // 「不再提示」彻底禁用（localStorage 持久化，挂载后读取避免 SSR/水合不一致）
  const [neverRemind, setNeverRemind] = useState(false)
  const [neverConfirmOpen, setNeverConfirmOpen] = useState(false)
  const pollSeqRef = useRef(0)
  const mountedRef = useRef(true)
  const currentRef = useRef('')
  const langRef = useRef(lang)
  langRef.current = lang

  useEffect(() => {
    try {
      setNeverRemind(localStorage.getItem(NEVER_REMIND_KEY) === '1')
    } catch {
      // localStorage 不可用时按未禁用处理
    }
  }, [])

  const poll = useCallback(async (cur: string) => {
    if (!cur) return
    const seq = ++pollSeqRef.current
    const reqLang = langRef.current
    try {
      const res = await fetchRemoteMessages()
      // 丢弃卸载后、被更新一轮取代或跨语言的迟到响应，防止旧轮询覆盖新结果
      if (!mountedRef.current || seq !== pollSeqRef.current || reqLang !== langRef.current) return
      const lv = res?.latestVersion ?? null
      // 版本撤回（latestVersion 为空）或不再高于当前版本时，立即清空过期 latest
      if (lv && cur && isNewerVersion(lv.version, cur)) {
        setLatest(lv)
      } else {
        setLatest(null)
      }
    } catch {
      // 网关未配置/不可达：静默忽略（保留已展示状态，下次轮询再校准）
    }
  }, [])

  useEffect(() => {
    mountedRef.current = true
    let cancelled = false
    let timer: ReturnType<typeof setInterval> | null = null
    ;(async () => {
      let cur = ''
      try {
        cur = await getVersion()
      } catch {
        cur = ''
      }
      // getVersion 异步返回前若已卸载，绝不遗留 interval 或发起无效轮询
      if (cancelled || !mountedRef.current) return
      currentRef.current = cur
      if (cur) setCurrent(cur)
      timer = setInterval(() => {
        if (currentRef.current) void poll(currentRef.current)
      }, POLL_INTERVAL_MS)
    })()
    return () => {
      cancelled = true
      mountedRef.current = false
      pollSeqRef.current += 1
      if (timer !== null) clearInterval(timer)
    }
  }, [poll])

  // 首次拿到当前版本时拉一次；切换语言时按新语言重拉（不重建定时器）
  useEffect(() => {
    if (current) void poll(current)
  }, [lang, current, poll])

  // 确认「不再提示」：持久化禁用，之后任何新版本都不再提醒
  const handleNeverRemind = () => {
    try {
      localStorage.setItem(NEVER_REMIND_KEY, '1')
    } catch {
      // 写入失败也至少在本次会话内禁用
    }
    setNeverRemind(true)
    setNeverConfirmOpen(false)
  }

  // 已关闭的版本不再显示；新版本出现则重新显示；「不再提示」后彻底不显示
  const show =
    !neverRemind && latest && current && isNewerVersion(latest.version, current) && dismissedVersion !== latest.version
  // ⚠️ 这里必须在 early return 之前调用 hook（React 规则）。
  // 横幅可见时自动检查（失败/版本替换/版本不一致自动重试），这样「立即更新并重启」
  // 点下去就有对应版本的 Update 资源可装（否则用户得先去设置页检查一次，体验割裂）。
  const updater = useAppUpdater({ autoCheck: false })
  const { phase, checkNow, installNow } = updater
  const lastAutoCheckAtRef = useRef(0)
  const autoAttempts = useRef(0)
  const lastAutoTargetRef = useRef('')

  // 横幅可见时自动检查；版本替换立即重查；检查失败或清单版本与提示不一致时限频重试。
  // 定时器随卸载/收起/进入下载安装自动清理，不会遗留旧定时器。
  useEffect(() => {
    if (!show || !latest) return
    if (phase.kind === 'checking' || phase.kind === 'downloading' || phase.kind === 'installing') return
    const target = latest.version
    const hasMatchingResource =
      (phase.kind === 'available' || phase.kind === 'blocked') &&
      isSameAppVersion(phase.version, target)
    if (hasMatchingResource) return

    const now = Date.now()
    const targetChanged = lastAutoTargetRef.current !== target
    if (targetChanged) autoAttempts.current = 0
    if (autoAttempts.current >= 3) return
    const dueAt = targetChanged ? now : lastAutoCheckAtRef.current + AUTO_CHECK_COOLDOWN_MS
    const runCheck = () => {
      autoAttempts.current += 1
      lastAutoTargetRef.current = target
      lastAutoCheckAtRef.current = Date.now()
      void checkNow()
    }
    if (dueAt <= now) {
      runCheck()
      return
    }
    const timer = setTimeout(runCheck, dueAt - now)
    return () => clearTimeout(timer)
  }, [show, latest, phase, checkNow])

  const phaseVersion =
    phase.kind === 'available' ||
    phase.kind === 'blocked' ||
    phase.kind === 'downloading' ||
    phase.kind === 'installing'
      ? phase.version
      : null
  const versionMismatch =
    !!latest && !!phaseVersion && !isSameAppVersion(phaseVersion, latest.version)
  // 主按钮只在「提示版本」与「已获取安装资源版本」一致时提供，避免装错版本
  const installReady =
    !!latest &&
    (phase.kind === 'available' || phase.kind === 'blocked') &&
    isSameAppVersion(phase.version, latest.version)

  if (!show || !latest) return null

  return (
    <>
      <div className="flex shrink-0 items-center gap-2 border-b border-emerald-300 bg-emerald-50 px-4 py-1.5 text-[13px] text-emerald-900">
        <Rocket className="h-4 w-4 shrink-0" />
        <span className="flex-1 min-w-0">
          <span className="font-medium">{t.updNewVersion.replace('{version}', latest.version)}</span>
          <span className="text-emerald-800/90">{t.updCurrentVersion.replace('{version}', current)}</span>
          {latest.release_notes && (
            <span className="text-emerald-800/80"> · {pickLangSegment(latest.release_notes, lang)}</span>
          )}
          {phase.kind === 'blocked' && (
            <span className="block text-amber-800">
              {phase.blockers.includes('owner_lost') ? t.setUpdOwnerLost : t.setUpdBlocked}
            </span>
          )}
          {phase.kind === 'error' && (
            <span className="block text-amber-800">
              {phase.stage === 'check'
                ? t.setAboutCheckFailed
                : t.setUpdFailed.replace('{error}', phase.message.slice(0, 80))}{' '}
              {t.setUpdManualHint}
            </span>
          )}
          {versionMismatch && phase.kind !== 'error' && phase.kind !== 'blocked' && (
            <span className="block text-emerald-800/80">{t.setUpdManualHint}</span>
          )}
        </span>
        {phase.kind === 'checking' && (
          <span className="shrink-0 whitespace-nowrap text-emerald-800">{t.setAboutChecking}</span>
        )}
        {/* 主按钮：立即更新并重启（仅在提示版本与已签名清单资源版本一致时展示）。
            手动下载始终保留为次入口。 */}
        {installReady && (
          <button
            type="button"
            className="shrink-0 whitespace-nowrap rounded-md bg-emerald-600 px-2.5 py-1 font-medium text-white hover:bg-emerald-700"
            onClick={() => void installNow(latest.version)}
          >
            {t.setUpdNow}
          </button>
        )}
        {(phase.kind === 'error' || versionMismatch || phase.kind === 'latest') && (
          <button
            type="button"
            className="shrink-0 whitespace-nowrap font-medium underline underline-offset-2 hover:text-emerald-700"
            onClick={() => {
              void checkNow()
            }}
          >
            {t.setUpdRetry}
          </button>
        )}
        {phase.kind === 'downloading' && (
          <span className="shrink-0 whitespace-nowrap tabular-nums text-emerald-800">
            {t.setUpdDownloading.replace(
              '{percent}',
              String(progressPercent(phase.received, phase.total) ?? 0)
            )}
          </span>
        )}
        {phase.kind === 'installing' && (
          <span className="shrink-0 whitespace-nowrap text-emerald-800">{t.setUpdInstalling}</span>
        )}
        {(latest.download_url || LATEST_DOWNLOAD_URL) && (
          // 必须走 Rust 的 open_external_url：WebView2 / WKWebView 里
          // `<a target="_blank">` 会触发 NewWindowRequested，而 Tauri 没有注册
          // on_new_window 处理器 → 请求被静默取消（点了完全没反应）。
          <button
            type="button"
            className="shrink-0 whitespace-nowrap font-medium underline underline-offset-2 hover:text-emerald-700"
            onClick={() => void openExternalUrl(latest.download_url || LATEST_DOWNLOAD_URL).catch(() => {})}
          >
            {t.comDownload}
          </button>
        )}
        {/* 彻底禁用更新提醒（弱化小字，点击需二次确认，避免误点）；
            whitespace-nowrap：英文 "Don't show again" 较长，换行会被 py-2 的行高截断 */}
        <button
          type="button"
          className="shrink-0 whitespace-nowrap text-xs text-emerald-800/50 underline-offset-2 hover:text-emerald-800/80 hover:underline"
          onClick={() => setNeverConfirmOpen(true)}
        >
          {t.comNeverRemind}
        </button>
        <button
          className="shrink-0 opacity-60 hover:opacity-100"
          onClick={() => setDismissedVersion(latest.version)}
          title={t.comClose}
        >
          <X className="h-4 w-4" />
        </button>
      </div>

      {/* 「不再提示」二次确认：说明关闭后将不再提醒任何新版本 */}
      <Dialog open={neverConfirmOpen} onOpenChange={setNeverConfirmOpen}>
        <DialogContent className="max-w-sm">
          <DialogHeader>
            <DialogTitle className="text-base">{t.updNeverTitle}</DialogTitle>
            <DialogDescription>{t.updNeverDesc}</DialogDescription>
          </DialogHeader>
          <div className="flex justify-end gap-2 pt-1">
            <Button variant="ghost" size="sm" onClick={() => setNeverConfirmOpen(false)}>
              {t.comCancel}
            </Button>
            <Button size="sm" onClick={handleNeverRemind}>
              {t.comConfirm}
            </Button>
          </div>
        </DialogContent>
      </Dialog>
    </>
  )
}
