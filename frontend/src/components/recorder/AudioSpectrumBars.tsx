'use client'

import { useAppStore } from '@/state'
import { cn } from '@/lib/utils'

/** Real spectrum only. Silent bands rest on the centre line. */
export function AudioSpectrumBars({ className = '' }: { className?: string }) {
  const spectrum = useAppStore((s) => s.audioSpectrum)
  const count = spectrum.length || 48

  return (
    <svg aria-hidden="true" className={cn('block h-full w-full text-[hsl(var(--brand))]', className)}
      viewBox={`0 0 ${count * 6} 28`} preserveAspectRatio="none">
      {Array.from({ length: count }, (_, i) => {
        const level = Math.max(0, Math.min(1, spectrum[i] || 0))
        const height = 2.5 + level * 25
        return <rect key={i} x={i * 6 + 1.75} y={(28 - height) / 2} width="2.5" height={height} rx="1.25"
          fill="currentColor" opacity={0.22 + level * 0.78} />
      })}
    </svg>
  )
}
