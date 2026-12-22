'use client'

import { useCallback, useLayoutEffect, useRef, useState } from 'react'

interface ReadingPosition {
  row: Element
  offset: number
  scrollTop: number
}

// Rows are ordered by sequence. Only inspect a logarithmic number of DOM
// rectangles per scroll, even for long meetings with thousands of segments.
function firstVisible(el: HTMLElement, rows: HTMLCollection): ReadingPosition | null {
  const top = el.getBoundingClientRect().top
  let lo = 0
  let hi = rows.length
  while (lo < hi) {
    const mid = (lo + hi) >>> 1
    if (rows[mid].getBoundingClientRect().bottom <= top) lo = mid + 1
    else hi = mid
  }
  const row = rows[lo]
  return row ? { row, offset: row.getBoundingClientRect().top - top, scrollTop: el.scrollTop } : null
}

/** Follow by default. Only a deliberate return to the end releases a reading position. */
export function useTranscriptFollow(count: number) {
  const scrollRef = useRef<HTMLDivElement>(null)
  const bodyRef = useRef<HTMLDivElement>(null)
  const following = useRef(true)
  const position = useRef<ReadingPosition | null>(null)
  const seen = useRef(0)
  const [unread, setUnread] = useState<number | null>(null)

  const jump = useCallback(() => {
    following.current = true
    position.current = null
    const el = scrollRef.current
    if (el) el.scrollTop = el.scrollHeight
    seen.current = count
    setUnread(null)
  }, [count])

  useLayoutEffect(() => {
    const el = scrollRef.current!
    const body = bodyRef.current!
    const rows = body.getElementsByClassName('transcript-line')
    const distance = () => el.scrollHeight - el.scrollTop - el.clientHeight
    function selectionInPanel() {
      const selection = window.getSelection()
      return (
        selection &&
        !selection.isCollapsed &&
        selection.rangeCount &&
        selection.getRangeAt(0).intersectsNode(el)
      )
    }
    function sync() {
      if (!count) return jump()
      if (selectionInPanel()) following.current = false
      if (following.current) return jump()
      // Preserve the original fractional offset across reflow and late translations,
      // including on WebViews without native scroll anchoring.
      const anchor = position.current
      if (anchor && anchor.row.isConnected && el.scrollTop === anchor.scrollTop) {
        const delta = anchor.row.getBoundingClientRect().top - el.getBoundingClientRect().top - anchor.offset
        if (Math.abs(delta) > 0.5) el.scrollTop += delta
        anchor.scrollTop = el.scrollTop
      } else {
        position.current = firstVisible(el, rows)
      }
      setUnread(distance() > 4 ? Math.max(0, count - seen.current) : null)
    }
    function scroll() {
      following.current = distance() <= 4 && !selectionInPanel()
      sync()
    }
    function select() {
      if (selectionInPanel()) following.current = false
      else if (distance() <= 4) following.current = true
      sync()
    }
    sync()
    const resize = new ResizeObserver(sync)
    resize.observe(body)
    resize.observe(el)
    el.addEventListener('scroll', scroll, { passive: true })
    document.addEventListener('selectionchange', select)
    return () => {
      resize.disconnect()
      el.removeEventListener('scroll', scroll)
      document.removeEventListener('selectionchange', select)
    }
  }, [count, jump])

  return { scrollRef, bodyRef, unread, jump }
}
