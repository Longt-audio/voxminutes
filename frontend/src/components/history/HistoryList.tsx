'use client'

import { useEffect, useState, type ReactNode } from 'react'
import { toast } from 'sonner'
import { FolderOpen, Loader2, X } from 'lucide-react'
import type { RecordingListItem } from '@/types'
import { openRecordingFolder } from '@/services/ipc'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { cn } from '@/lib/utils'
import { useMessages } from '@/i18n/useMessages'
import { useHistoryFormat } from './format'
import { MergeDialog } from './MergeDialog'
import { QueueDialog } from './QueueDialog'

interface HistoryListProps {
  recordings: RecordingListItem[]
  selectedId: string | null
  onSelect: (id: string) => void
  /** 列表卡片底部内容（导入按钮） */
  footer?: ReactNode
  /** 合并成功后回调（参数为新工程 id） */
  onMerged?: (id: string) => void
}

/** 左栏录音列表 + 多选合并 + 底部操作区 */
export function HistoryList({ recordings, selectedId, onSelect, footer, onMerged }: HistoryListProps) {
  const t = useMessages()
  const fmt = useHistoryFormat()
  // 合并多选：选中的工程 id 集合
  const [checkedIds, setCheckedIds] = useState<string[]>([])
  const [mergeOpen, setMergeOpen] = useState(false)
  const [queueOpen, setQueueOpen] = useState(false)

  // 列表刷新后剔除已不存在的选中项（如合并后删除原工程）
  useEffect(() => {
    setCheckedIds((prev) => {
      const alive = prev.filter((id) =>
        recordings.some((r) => r.id === id && r.status !== 'saving_audio')
      )
      return alive.length === prev.length ? prev : alive
    })
  }, [recordings])

  const toggleChecked = (id: string) => {
    setCheckedIds((prev) => (prev.includes(id) ? prev.filter((x) => x !== id) : [...prev, id]))
  }

  const handleOpenFolder = async (id: string) => {
    try {
      await openRecordingFolder(id)
    } catch {
      toast.error(t.histOpenFolderFailed)
    }
  }

  const checkedRecordings = recordings.filter(
    (r) => checkedIds.includes(r.id) && r.status !== 'saving_audio'
  )

  return (
    <div className="flex-1 min-h-0 flex flex-col gap-2 border-r pr-4 py-2">
      <div className="shrink-0 text-xs text-muted-foreground">{t.histListCount.replace('{count}', String(recordings.length))}</div>

      <div className="flex-1 min-h-0 overflow-y-auto custom-scrollbar flex flex-col gap-1">
        {recordings.length === 0 ? (
          <div className="py-8 text-center">
            <div className="text-sm font-medium text-muted-foreground">{t.histListEmptyTitle}</div>
            <div className="mt-1 text-xs text-muted-foreground/70">{t.histListEmptyHint}</div>
          </div>
        ) : (
          recordings.map((r) => {
            const checked = checkedIds.includes(r.id)
            const savingAudio = r.status === 'saving_audio'
            return (
              <div
                key={r.id}
                role="button"
                aria-pressed={selectedId === r.id}
                tabIndex={0}
                className={cn(
                  'group w-full text-left rounded-md px-2.5 py-2 transition-colors hover:bg-muted/60 shrink-0 cursor-pointer flex items-center gap-1.5',
                  selectedId === r.id && 'bg-accent text-accent-foreground hover:bg-accent'
                )}
                onClick={() => onSelect(r.id)}
                onKeyDown={(e) => {
                  if (e.target !== e.currentTarget) return
                  if (e.key === 'Enter' || e.key === ' ') {
                    e.preventDefault()
                    onSelect(r.id)
                  }
                }}
              >
                {/* 合并选择框：hover / 已勾选 / 已有选中项时显示；音频保存中禁止多选合并 */}
                {!savingAudio && (
                  <input
                    type="checkbox"
                    aria-label={t.histMerge}
                    className={cn(
                      'h-3.5 w-3.5 shrink-0 accent-primary cursor-pointer transition-opacity',
                      checked || checkedIds.length > 0 ? 'opacity-100' : 'opacity-0 group-hover:opacity-100 focus-visible:opacity-100'
                    )}
                    checked={checked}
                    onChange={() => toggleChecked(r.id)}
                    onClick={(e) => e.stopPropagation()}
                  />
                )}
                <div className="flex-1 min-w-0">
                  <div className="flex items-center gap-1.5">
                    <div className="min-w-0 flex-1 truncate text-[13px] font-medium leading-5" title={r.title}>{r.title}</div>
                    {savingAudio && (
                      <Badge variant="secondary" className="shrink-0 gap-1 whitespace-normal border-primary/20 bg-primary/10 px-1.5 py-0 text-[11px] text-primary">
                        <Loader2 aria-hidden className="h-2.5 w-2.5 shrink-0 animate-spin" />
                        {t.histSavingAudio}
                      </Badge>
                    )}
                    {r.status === 'recoverable' && (
                      <Badge variant="warning" className="shrink-0 whitespace-normal px-1.5 py-0 text-[11px]">
                        {t.histStatusRecoverable}
                      </Badge>
                    )}
                    {r.has_offline && <Badge variant="success" className="shrink-0 px-1.5 py-0 text-[11px]">{t.histOfflineReady}</Badge>}
                    {(r.offline_result_status === 'partial' || r.offline_result_status === 'partial_preserved') && (
                      <Badge variant="warning" className="shrink-0 px-1.5 py-0 text-[11px]">
                        {t.histQueuePartialTitle}
                      </Badge>
                    )}
                  </div>
                  <div className="mt-1 flex items-center justify-between gap-2">
                    <span className="text-[11px] text-muted-foreground leading-tight">{fmt.formatCreatedAt(r.created_at)}</span>
                    {!r.folder_path && <Badge variant="warning">{t.histFileMissing}</Badge>}
                  </div>
                </div>
                {r.folder_path && (
                  <Button
                    variant="ghost"
                    size="icon"
                    className="h-6 w-6 shrink-0 opacity-0 group-hover:opacity-100 focus-visible:opacity-100 transition-opacity"
                    title={t.histOpenFolder}
                    onClick={(e) => {
                      e.stopPropagation()
                      handleOpenFolder(r.id)
                    }}
                  >
                    <FolderOpen className="h-3 w-3" />
                  </Button>
                )}
              </div>
            )
          })
        )}
      </div>

      {/* 多选工具条：入队与合并是两个独立入口，合并逻辑保持不变。 */}
      {checkedIds.length > 0 && (
        <div className="shrink-0 flex items-start gap-1.5 border-t border-border/60 pt-2">
          <div className="grid min-w-0 flex-1 grid-cols-2 gap-1.5">
            <Button
              size="sm"
              variant="secondary"
              className="h-auto min-h-7 whitespace-normal px-1.5 py-1 text-xs leading-tight"
              onClick={() => setQueueOpen(true)}
            >
              {t.histQueueAddSelected.replace('{n}', String(checkedIds.length))}
            </Button>
            <Button
              size="sm"
              className="h-auto min-h-7 whitespace-normal px-1.5 py-1 text-xs leading-tight"
              disabled={checkedIds.length < 2}
              title={checkedIds.length < 2 ? t.histMergeNeedTwo : undefined}
              onClick={() => {
                if (checkedIds.length < 2) {
                  toast.error(t.histMergeNeedTwo)
                  return
                }
                setMergeOpen(true)
              }}
            >
              {t.histMergeSelected.replace('{n}', String(checkedIds.length))}
            </Button>
          </div>
          <Button
            variant="ghost"
            size="icon"
            className="h-7 w-7 shrink-0"
            title={t.histMergeClear}
            onClick={() => setCheckedIds([])}
          >
            <X className="h-3.5 w-3.5" />
          </Button>
        </div>
      )}

      {footer && <div className="shrink-0 border-t border-border/60 pt-2">{footer}</div>}

      <MergeDialog
        open={mergeOpen}
        onOpenChange={setMergeOpen}
        recordings={checkedRecordings}
        onMerged={(id) => {
          setCheckedIds([])
          onMerged?.(id)
        }}
      />
      <QueueDialog
        open={queueOpen}
        onOpenChange={setQueueOpen}
        mode="selected"
        recordings={checkedRecordings}
        onSuccess={() => setCheckedIds([])}
      />
    </div>
  )
}
