'use client'

// src/hooks/useOrphanRecoveryNotice.ts
//
// 孤儿录音恢复提示（2026-10-16，A5）：启动时 Rust 扫描到「中断但文件完整」的录音
// （metadata.json status=recording 且有 checkpoint 分片），合并音频并登记进历史后
// 发 `orphan-recordings-recovered` 事件 —— 这里给用户一条可见 toast + 记诊断事件。
// 挂载在 AppShell（全局）。

import { useEffect, useRef } from 'react'
import { toast } from 'sonner'
import { onOrphanRecordingsRecovered } from '@/services/ipc'
import { useMessages } from '@/i18n/useMessages'
import { recordDiagEvent } from '@/lib/frontendDiag'

export function useOrphanRecoveryNotice() {
  const t = useMessages()
  const tRef = useRef(t)
  tRef.current = t

  useEffect(() => {
    let disposed = false
    let unlisten: (() => void) | undefined
    onOrphanRecordingsRecovered((p) => {
      if (!p || !p.count) return
      recordDiagEvent('orphan_recovered', String(p.count))
      toast.success(tRef.current.recOrphanRecovered.replace('{n}', String(p.count)), {
        duration: 10000,
      })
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
}
