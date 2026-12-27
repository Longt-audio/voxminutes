'use client'

import { useCallback, useEffect, useRef, useState } from 'react'
import { Megaphone, X } from 'lucide-react'
import { fetchImportantNotice, type ImportantNotice } from '@/services/ipc'
import { useMessages } from '@/i18n/useMessages'
import { useLanguageStore } from '@/stores/languageStore'
import { pickLangSegment } from '@/lib/langSegment'

/** 轮询间隔（毫秒）：与 UpdateBanner 同一节奏。 */
const POLL_INTERVAL_MS = 60_000

/** localStorage 键：已关闭通知的指纹（updated_at 优先，否则文本哈希）。
 *  同一条内容关闭后不再弹出；后台改文本（updated_at 变化）后重新显示。 */
const DISMISSED_KEY = 'vox:importantNotice.dismissed'

/** 简单字符串哈希（updated_at 缺失时的文本指纹兜底）。 */
function hashText(s: string): string {
  let h = 0
  for (let i = 0; i < s.length; i++) {
    h = (h * 31 + s.charCodeAt(i)) | 0
  }
  return `h${h}`
}

/**
 * 公告结果防旧覆盖判定（纯函数，便于单测）：
 * 1) 只接受最新一代请求（seq === latestSeq）的结果，丢弃慢到的旧请求；
 * 2) 非空新公告若 updated_at 严格早于当前公告的 updated_at，视为旧快照，不覆盖；
 * 3) 空 text 代表后台撤回，最新一代请求中始终放行（不被更新时间比较挡住）。
 */
export function shouldApplyNoticeUpdate(
  prev: { text: string; updated_at?: string | null } | null,
  next: { text: string; updated_at?: string | null },
  seq: number,
  latestSeq: number
): boolean {
  if (seq !== latestSeq) return false
  const nextText = next && typeof next.text === 'string' ? next.text.trim() : ''
  if (!nextText) return true
  if (!prev || typeof prev.text !== 'string' || !prev.text.trim()) return true
  const prevAt = Date.parse(prev.updated_at || '')
  const nextAt = Date.parse(next.updated_at || '')
  if (Number.isFinite(prevAt) && Number.isFinite(nextAt) && nextAt < prevAt) return false
  return true
}

/** 重要信息推送横幅：客户端定时轮询网关 important-notice，text 非空才显示在页面顶部。
 *  关闭 X：按 updated_at（或原始文本指纹）持久记住，同一条内容不再弹出；
 *  空 text / 拉取失败 / 网关未配置 → 完全不渲染（不占位）。 */
export function ImportantNoticeBanner() {
  const t = useMessages()
  const lang = useLanguageStore((s) => s.language)
  const [notice, setNotice] = useState<ImportantNotice | null>(null)
  const [dismissed, setDismissed] = useState<string | null>(null)
  const noticeRef = useRef<ImportantNotice | null>(null)
  const pollSeqRef = useRef(0)
  const mountedRef = useRef(true)

  useEffect(() => {
    try {
      setDismissed(localStorage.getItem(DISMISSED_KEY))
    } catch {
      // localStorage 不可用时按未关闭处理
    }
  }, [])

  const poll = useCallback(async () => {
    const seq = ++pollSeqRef.current
    try {
      // 不带 lang 拉取原始五段（或四段）原文，展示时按当前界面语言本地切分：
      // 切换语言立即生效，不会因某语言请求失败而残留先前单语结果。
      const res = await fetchImportantNotice()
      if (!mountedRef.current || seq !== pollSeqRef.current) return
      if (shouldApplyNoticeUpdate(noticeRef.current, res, seq, pollSeqRef.current)) {
        // text 为空串 = 后台撤下，不再显示
        const next = res && typeof res.text === 'string' && res.text.trim() ? res : null
        noticeRef.current = next
        setNotice(next)
      }
    } catch {
      // 网关未配置/不可达：保持现状（本地仍按新语言切分已有原文），静默忽略
    }
  }, [])

  useEffect(() => {
    mountedRef.current = true
    return () => {
      mountedRef.current = false
      pollSeqRef.current += 1
    }
  }, [])

  // 定时轮询只随挂载建立一次：切换语言不销毁重建定时器，也不遗留旧定时器
  useEffect(() => {
    const timer = setInterval(() => void poll(), POLL_INTERVAL_MS)
    return () => {
      clearInterval(timer)
    }
  }, [poll])

  // 启动与切换语言时立即校验一次原文（本地切分本身已即时随 lang 更新）
  useEffect(() => {
    void poll()
  }, [lang, poll])

  if (!notice) return null

  // 原始「中文|English|한국어|日本語[|繁體中文]」按当前界面语言本地切分；单段原文原样显示
  const text = pickLangSegment(notice.text, lang)
  if (!text) return null

  // 指纹：updated_at 优先（语言切换不会因译文不同而重复弹出）；缺失时用文本哈希
  const fingerprint = notice.updated_at || hashText(notice.text)
  if (dismissed === fingerprint) return null

  const handleDismiss = () => {
    try {
      localStorage.setItem(DISMISSED_KEY, fingerprint)
    } catch {
      // 写入失败也至少在本次会话内关闭
    }
    setDismissed(fingerprint)
  }

  return (
    <div className="flex shrink-0 items-start gap-2 border-b border-amber-300 bg-amber-50 px-4 py-1.5 text-[13px] text-amber-900">
      <Megaphone className="mt-0.5 h-4 w-4 shrink-0" />
      <span className="flex-1 min-w-0 whitespace-pre-line">
        <span className="font-medium">{t.noticeLabel}</span>
        <span className="text-amber-800/90"> · {text}</span>
      </span>
      <button
        className="shrink-0 opacity-60 hover:opacity-100"
        onClick={handleDismiss}
        title={t.comClose}
      >
        <X className="h-4 w-4" />
      </button>
    </div>
  )
}
