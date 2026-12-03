'use client'

// src/hooks/useSilenceWarning.ts
//
// 录音中「双路电平持续全零」主动提醒（2026-10-16，P2 遗留 — gateway §44.4）：
// 用户最常见的空录音形态是麦克风权限没给 / 选了 BlackHole 空声道 / 系统音频设备
// 不可用 —— 整场录下来 0 字节音频，却没有任何提示（audioActive 早已算好但无人消费）。
//
// 挂载在 AppShell（全局）：录音且未暂停时，从 audio-levels 事件里跟踪最近 8 秒的
// 两路 RMS 峰值；持续接近零 → 提示一次（每场录音只提示一次）。
// 纯提醒，不碰音频/录音本身。

import { useEffect } from 'react'
import { toast } from 'sonner'
import { onAudioLevels } from '@/services/ipc'
import { useMessages } from '@/i18n/useMessages'
import { useAppStore } from '@/state'
import { recordDiagEvent } from '@/lib/frontendDiag'

/** 「全零」判定阈值：两路峰值都低于它才算静音（rms_level 0..1 口径）。 */
const SILENCE_RMS_EPSILON = 0.001
/** 持续观察窗口（毫秒） */
const SILENCE_WINDOW_MS = 8000

export function useSilenceWarning() {
  const t = useMessages()
  const isRecording = useAppStore((s) => s.isRecording)
  const isPaused = useAppStore((s) => s.isPaused)

  useEffect(() => {
    if (!isRecording || isPaused) return
    let disposed = false
    let unlisten: (() => void) | undefined
    let windowStart = Date.now()
    let peak = 0
    let warned = false

    const tick = (mic: number, sys: number) => {
      peak = Math.max(peak, mic, sys)
      const now = Date.now()
      if (now - windowStart < SILENCE_WINDOW_MS) return
      if (!warned && peak <= SILENCE_RMS_EPSILON) {
        warned = true
        recordDiagEvent('silence_warning', `peak=${peak.toFixed(4)}`)
        toast.warning(t.recNoSoundDetected, { duration: 10000 })
      }
      windowStart = now
      peak = 0
    }

    onAudioLevels((update) => {
      const mic = update.levels.find((l) => l.device_type === 'input')?.rms_level ?? 0
      const sys = update.levels.find((l) => l.device_type === 'output')?.rms_level ?? 0
      tick(mic, sys)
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
    // t 变化（切界面语言）时重挂只为文案，重置窗口无副作用
  }, [isRecording, isPaused, t])
}
