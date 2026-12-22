'use client'

import { useState } from 'react'
import { PanelLeftClose, PanelLeftOpen } from 'lucide-react'
import { useMessages } from '@/i18n/useMessages'
import { Button } from '@/components/ui/button'
import { useAppStore } from '@/state'
import { RecorderControls, RecorderInfo } from '@/components/recorder/RecorderPanel'
import { TranscriptPanel } from '@/components/recorder/TranscriptPanel'
import { FloatingBallToggle } from '@/components/FloatingBallToggle'
import { cn } from '@/lib/utils'

export default function HomePage() {
  const recording = useAppStore((s) => s.isRecording)
  const hasText = useAppStore((s) => s.transcripts.length > 0)
  const idle = !recording && !hasText
  const compact = useAppStore((s) => s.isRecording && s.recorderCollapsed)
  const [modelSlot, setModelSlot] = useState<HTMLDivElement | null>(null)
  const t = useMessages()
  const toggleLabel = compact ? t.recExpand : t.recCollapse
  return (
    <div className={cn('relative grid h-full gap-y-3 pr-5 pb-2 pt-3', compact ? 'gap-x-3 pl-3' : 'gap-x-5 pl-5',
      idle ? 'grid-rows-[1fr_auto_1fr] justify-items-center' : 'grid-cols-[auto_minmax(0,1fr)] grid-rows-[auto_minmax(0,1fr)]')}>
      {/* Keep the recorder and its event subscriptions mounted across state changes. */}
      <div id="recording-controls" className={cn('custom-scrollbar overflow-y-auto p-0.5',
        recording && 'row-span-2 border-r border-border/70', recording && (compact ? 'pr-3' : 'pr-5'), idle && 'row-start-2')}>
        <RecorderControls modelSlot={compact ? modelSlot : null} />
      </div>
      <div className={cn('flex min-h-9 min-w-0 items-center justify-between gap-3', idle && 'row-start-3 self-start')}>
        {recording && (
          <Button variant="ghost" size="icon" className="size-8 shrink-0 text-muted-foreground"
            title={toggleLabel} aria-label={toggleLabel} aria-expanded={!compact} aria-controls="recording-controls"
            onClick={() => useAppStore.setState({ recorderCollapsed: !compact })}>
            {compact ? <PanelLeftOpen /> : <PanelLeftClose />}
          </Button>
        )}
        <div className={cn('min-w-0 flex-1', idle && 'max-w-md text-center [&_p]:justify-center')}>
          <RecorderInfo />
        </div>
        {compact && <div ref={setModelSlot} className="w-[180px] shrink-0" />}
        <div className={idle ? 'absolute right-5 top-3' : undefined}>
          <FloatingBallToggle />
        </div>
      </div>
      <div className={cn('flex min-h-0 min-w-0 flex-col',
        idle ? 'row-start-1 w-full self-end' : !recording && 'col-span-2')}>
        <TranscriptPanel />
      </div>
    </div>
  )
}
