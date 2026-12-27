'use client'

import { useCallback, useEffect, useRef, useState } from 'react'
import { check, type Update } from '@tauri-apps/plugin-updater'
import { relaunch } from '@tauri-apps/plugin-process'
import { LATEST_DOWNLOAD_URL, OFFICIAL_WEBSITE_URL } from '@/lib/site'
import { compareSemver } from '@/lib/semver'
import type { AppUpdateBlocker } from '@/lib/appUpdateGuard'
import { appUpdateGuard } from '@/services/appUpdateSession'
import { openExternalUrl } from '@/services/ipc'

/**
 * 应用内自动更新（2026-09-30 接入）。
 *
 * 设计要点：
 *   · **一切失败都要有兜底出口**：升级链路上任何一步（检查 / 下载 / 安装）
 *     出问题，用户都能退回到「下载完整安装包」和「去官网」——
 *     这条链路跨了 VPS、网络、签名校验、NSIS 安装器四个环节，
 *     任何一个环节在用户机器上翻车都不该让用户卡死。
 *   · 下载与安装拆开（`download()` -> 后端状态复查 -> `install()` -> `relaunch()`），
 *     进度用 `download` 的回调事件算，Started 给总长度、Progress 给增量。
 *   · 下载前与安装前都经 appUpdateGuard 检查录音/保存/恢复/付费任务；后端
 *     update session 同时阻止下载期间新开始录音。
 *   · 安装完成后 `relaunch()`；Windows 上 NSIS 会先结束进程，relaunch 可能不执行，
 *     所以调用处要容忍「进程直接消失」。
 */
export type UpdatePhase =
  | { kind: 'idle' }
  | { kind: 'checking' }
  | { kind: 'latest' }
  | { kind: 'available'; version: string; notes?: string }
  | { kind: 'downloading'; version: string; received: number; total?: number }
  | { kind: 'installing'; version: string }
  | { kind: 'blocked'; version: string; blockers: AppUpdateBlocker[] }
  | { kind: 'error'; stage: 'check' | 'update'; message: string }

export interface AppUpdater {
  phase: UpdatePhase
  /** 检查更新；有新版则进入 available */
  checkNow: () => Promise<void>
  /** 下载并安装；成功后重启应用。传入 expectedVersion 时校验与已获取资源一致，不一致则重新检查 */
  installNow: (expectedVersion?: string) => Promise<void>
  /** 回到 idle（用户收起提示时用） */
  reset: () => void
  /** 兜底：下载完整安装包（VPS 直供） */
  downloadFullInstaller: () => void
  /** 兜底：去官网（含 GitHub 备用源） */
  openWebsite: () => void
}

/** 两个版本号是否指向同一版本（忽略常见前导 v；非法 SemVer 退回字符串比较） */
export function isSameAppVersion(a: string, b: string): boolean {
  if (a === b) return true
  if (!a || !b) return false
  const cmp = compareSemver(a, b)
  if (cmp !== null) return cmp === 0
  return a.trim().replace(/^[vV]/, '') === b.trim().replace(/^[vV]/, '')
}

export function useAppUpdater(options?: { autoCheck?: boolean }): AppUpdater {
  const [phase, setPhase] = useState<UpdatePhase>({ kind: 'idle' })
  // check() 返回的 Update 是 Tauri 资源，必须持有并在替换/安装后释放
  const updateRef = useRef<Update | null>(null)
  const phaseRef = useRef<UpdatePhase>(phase)
  const mountedRef = useRef(true)
  // 检查代次：并发/过期 check 结果不得覆盖新结果或误关新资源
  const checkSeqRef = useRef(0)
  // Guard against concurrent install clicks in this hook instance.
  const installInFlightRef = useRef(false)

  const setPhaseSync = useCallback((next: UpdatePhase) => {
    phaseRef.current = next
    if (mountedRef.current) setPhase(next)
  }, [])

  const releaseUpdate = useCallback(async () => {
    const u = updateRef.current
    updateRef.current = null
    if (u) {
      try {
        await u.close()
      } catch {
        /* 资源已释放，忽略 */
      }
    }
  }, [])

  const checkNow = useCallback(async () => {
    if (!mountedRef.current) return
    // 下载/安装进行中不做并发 check，避免关闭正在使用的 Update 资源
    if (installInFlightRef.current) return
    const seq = ++checkSeqRef.current
    setPhaseSync({ kind: 'checking' })
    try {
      const u = await check()
      // 过期检查（已有更新的一次 check / reset / 卸载）或期间开始了安装：只释放自己这份资源
      if (seq !== checkSeqRef.current || !mountedRef.current || installInFlightRef.current) {
        if (u) {
          try {
            await u.close()
          } catch {
            /* 忽略释放失败 */
          }
        }
        return
      }
      const prev = updateRef.current
      if (u?.available) {
        updateRef.current = u
        setPhaseSync({ kind: 'available', version: u.version, notes: u.body ?? undefined })
      } else {
        updateRef.current = null
        setPhaseSync({ kind: 'latest' })
      }
      // 同步换好引用与 phase 后再异步释放旧资源，避免中间态无资源可装
      if (prev && prev !== u) {
        void prev.close().catch(() => {})
      }
      if (!u?.available && u) {
        void u.close().catch(() => {})
      }
    } catch (e) {
      if (seq !== checkSeqRef.current || !mountedRef.current || installInFlightRef.current) return
      // 检查失败最常见的原因：VPS 暂时不可达 / latest.json 还没发布。
      // 这不影响使用，给出口而不是死胡同。
      setPhaseSync({ kind: 'error', stage: 'check', message: String(e) })
    }
  }, [setPhaseSync])

  const installNow = useCallback(
    async (expectedVersion?: string) => {
      if (installInFlightRef.current || !mountedRef.current) return
      const u = updateRef.current
      if (!u) {
        // 没有待安装资源（例如自动检查尚未成功）：重新检查而不是死路报错
        await checkNow()
        return
      }
      const phaseVersion =
        phaseRef.current.kind === 'available' || phaseRef.current.kind === 'blocked'
          ? phaseRef.current.version
          : undefined
      if (
        (expectedVersion !== undefined && !isSameAppVersion(u.version, expectedVersion)) ||
        (phaseVersion !== undefined && !isSameAppVersion(u.version, phaseVersion))
      ) {
        // 提示版本与已获取安装资源版本不一致：释放旧资源并重新检查，绝不安装错版本
        if (updateRef.current === u) updateRef.current = null
        try {
          await u.close()
        } catch {
          /* 忽略释放失败 */
        }
        await checkNow()
        return
      }
      installInFlightRef.current = true
      const version = u.version
      let received = 0
      let total: number | undefined
      let lockHeld = false
      let needRecheck = false
      try {
        // Atomic check + lock right before the download starts. The backend
        // rejects when recording/saving/recovery/paid work is active, or when
        // another update session already holds the lock.
        const begun = await appUpdateGuard.begin()
        if (!begun.ok) {
          // 未拿到授权锁：绝不调用 end() 释放别人的锁
          setPhaseSync(
            begun.blockers.length > 0 || !begun.message
              ? { kind: 'blocked', version, blockers: begun.blockers }
              : { kind: 'error', stage: 'update', message: begun.message ?? 'update blocked' }
          )
          return
        }
        lockHeld = true
        if (updateRef.current !== u) {
          needRecheck = true
          return
        }
        setPhaseSync({ kind: 'downloading', version, received: 0 })
        // ⚠️ 这里**不能**传 { restartAfterInstall } —— 该选项在本项目锁定的
        // 2.10.x（与 Rust crate tauri-plugin-updater 2.10.1 对齐的那版）里不存在，
        // 只在更高版本的 DownloadOptions 里才有。下载与安装拆开：两次之间要
        // 重查后端状态，安装成功后才显式 relaunch()。
        await u.download((ev) => {
          if (ev.event === 'Started') {
            total = ev.data.contentLength
            setPhaseSync({ kind: 'downloading', version, received: 0, total })
          } else if (ev.event === 'Progress') {
            received += ev.data.chunkLength
            setPhaseSync({ kind: 'downloading', version, received, total })
          }
        })
        if (
          updateRef.current !== u ||
          (expectedVersion !== undefined && !isSameAppVersion(version, expectedVersion))
        ) {
          needRecheck = true
          return
        }
        // Recheck right before installation. Our session owns the lock, so the
        // backend status still reports update_in_progress; only real work blocks.
        const recheck = await appUpdateGuard.recheck()
        if (!recheck.ok) {
          setPhaseSync(
            recheck.blockers.length > 0
              ? { kind: 'blocked', version, blockers: recheck.blockers }
              : { kind: 'error', stage: 'update', message: recheck.message ?? 'update blocked' }
          )
          return
        }
        // 用户已确认「立即更新并重启」：页面/标签卸载不中途打断已进入安装阶段的流程
        setPhaseSync({ kind: 'installing', version })
        await u.install()
        // Windows 上 NSIS 安装器通常已经把进程结束了；能走到这里说明还活着，
        // 主动重启一次，保证用户看到的是新版本。
        await relaunch()
      } catch (e) {
        setPhaseSync({ kind: 'error', stage: 'update', message: String(e) })
      } finally {
        // 所有未中断的退出路径统一释放自己持有的锁（含安装后进程未退出的情况），防止泄漏锁
        if (lockHeld) {
          lockHeld = false
          await appUpdateGuard.end()
        }
        installInFlightRef.current = false
        if (needRecheck) {
          if (updateRef.current === u) updateRef.current = null
          try {
            await u.close()
          } catch {
            /* 忽略释放失败 */
          }
          await checkNow()
        } else if (!mountedRef.current && updateRef.current === u) {
          // 卸载后才结束的流程：此时再释放 Update 资源，不在下载中途 close
          updateRef.current = null
          try {
            await u.close()
          } catch {
            /* 忽略释放失败 */
          }
        }
      }
    },
    [checkNow, setPhaseSync]
  )

  const reset = useCallback(() => {
    checkSeqRef.current += 1
    setPhaseSync({ kind: 'idle' })
    if (!installInFlightRef.current) void releaseUpdate()
  }, [releaseUpdate, setPhaseSync])

  const downloadFullInstaller = useCallback(() => {
    void openExternalUrl(LATEST_DOWNLOAD_URL).catch(() => {})
  }, [])

  const openWebsite = useCallback(() => {
    if (OFFICIAL_WEBSITE_URL) void openExternalUrl(OFFICIAL_WEBSITE_URL).catch(() => {})
  }, [])

  useEffect(() => {
    mountedRef.current = true
    return () => {
      mountedRef.current = false
      checkSeqRef.current += 1
      // 安装/下载进行中不 close Update 资源，避免卸载页面中途中断下载或安装；
      // 进行中的 installNow 会在 finally 里自行释放锁与资源。
      if (!installInFlightRef.current) void releaseUpdate()
    }
  }, [releaseUpdate])

  useEffect(() => {
    if (options?.autoCheck) void checkNow()
  }, [options?.autoCheck, checkNow])

  return { phase, checkNow, installNow, reset, downloadFullInstaller, openWebsite }
}

/** 把「已下载字节 / 总字节」算成 0~100 的整数；总长度未知时返回 null（走不确定进度条） */
export function progressPercent(received: number, total?: number): number | null {
  if (!total || total <= 0) return null
  return Math.max(0, Math.min(100, Math.round((received / total) * 100)))
}
