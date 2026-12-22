'use client'

import { useEffect, useRef } from 'react'
import { useRouter } from 'next/navigation'
import { toast } from 'sonner'
import { markRecordingStart, markRecordingStop } from '@/lib/lastRecordingWindow'
import { recordDiagEvent } from '@/lib/frontendDiag'
import { useMessages } from '@/i18n/useMessages'
import {
  getRecordingState,
  onRecordingPaused,
  onRecordingHistoryReady,
  onRecordingResumed,
  onRecordingStarted,
  onRecordingStopped,
  onRecordingShutdownProgress,
} from '@/services/ipc'
import { useAppStore } from '@/state'

/**
 * 录音状态的**全局**同步（2026-09-24）。
 *
 * 为什么单独抽出来：录音/识别本身都在 Rust 侧跑（切页面、最小化都不受影响），
 * 但「isRecording / isPaused」这两个 store 状态原来是靠 `useRecorder`（挂在录音页
 * `RecorderPanel`）里的监听维持的 —— 切到别的页面就退订，于是：
 *   · 从托盘/系统推送停止录音时，别的页面看到的还是「录音中」（全局指示条卡住）；
 *   · 暂停/继续状态在跨页面时发散。
 * 文字先入库时由这里负责导航和最终提示。未分阶段的录音沿用录音页原有保存流程。
 */
export function useRecordingStateSync() {
  const router = useRouter()
  const messages = useMessages()
  const current = useRef(messages)
  current.current = messages
  useEffect(() => {
    let disposed = false
    let unlisteners: Array<() => void> = []

    const register = async () => {
      const { setRecording, setPaused, setProcessing, setShutdownProgress } = useAppStore.getState()
      const us = await Promise.all([
        onRecordingStarted(() => {
          markRecordingStart()
          recordDiagEvent('recording_started')
          setRecording(true)
        }),
        onRecordingHistoryReady((id) => {
          if (disposed || !id) return
          setRecording(false)
          setPaused(false)
          setProcessing(true)
          useAppStore.setState({ savingAudioId: id, latestRecordingId: id })
          router.push('/history')
        }),
        onRecordingStopped((payload) => {
          if (disposed) return
          markRecordingStop()
          recordDiagEvent('recording_stopped')
          setPaused(false)
          if (payload.folder_path) useAppStore.getState().setMeetingFolderPath(payload.folder_path)
          if (payload.recording_id) {
            const ready = payload.status === 'completed' && !!payload.audio_path && !payload.error
            useAppStore.setState({
              savingAudioId: null,
              audioResult: {
                id: payload.recording_id,
                status: ready ? 'completed' : payload.status === 'recoverable' ? 'recoverable' : 'error',
              },
            })
            if (ready) toast.success(current.current.histAudioReady)
            else if (payload.status === 'error') toast.error(current.current.recAudioSaveError, { duration: 10000 })
            else toast.warning(current.current.recAudioRecoverable, { duration: 10000 })
          }
          setRecording(false)
          setProcessing(false)
          setShutdownProgress(null)
        }),
        onRecordingPaused(() => setPaused(true)),
        onRecordingResumed(() => setPaused(false)),
        onRecordingShutdownProgress((progress) => {
          if (progress.stage === 'complete' || progress.stage === 'recoverable' || progress.stage === 'error') {
            setProcessing(false)
            setShutdownProgress(null)
          } else {
            setProcessing(true)
            setShutdownProgress(typeof progress.progress === 'number' ? progress.progress : null, progress.stage)
          }
        }),
      ])
      if (disposed) {
        us.forEach((u) => {
          try { u() } catch {}
        })
        return
      }
      unlisteners = us
      // 与后端核对一次（页面重挂载/热重载后状态不会丢）
      try {
        const state = await getRecordingState()
        setRecording(!!state.is_recording && !useAppStore.getState().savingAudioId)
        setPaused(!!state.is_paused)
        setProcessing(!!state.is_stopping)
      } catch {}
    }

    void register()
    return () => {
      disposed = true
      unlisteners.forEach((u) => {
        try { u() } catch {}
      })
      unlisteners = []
    }
  }, [router])
}
