'use client'

import { useEffect, useState } from 'react'
import { Check } from 'lucide-react'
import { useMessages } from '@/i18n/useMessages'
import { SpectrumMark } from '@/components/SpectrumMark'

declare global {
  interface Window {
    setVoxPalette: (value: string) => boolean
  }
}

export function AppearanceSection() {
  const t = useMessages()
  const [current, setCurrent] = useState('garnet')
  const [temporary, setTemporary] = useState(false)
  useEffect(() => {
    const sync = () => setCurrent(document.documentElement.dataset.palette || 'garnet')
    sync()
    window.addEventListener('vox-palette', sync)
    return () => window.removeEventListener('vox-palette', sync)
  }, [])
  const choices = [
    ['garnet', t.setGarnet],
    ['coral', t.setCoral],
    ['blue', t.setBlue],
    ['teal', t.setTeal],
    ['iris', t.setIris],
  ]

  return (
    <section className="space-y-8 pt-2">
      <fieldset>
        <legend className="text-sm font-semibold">{t.setThemeColor}</legend>
        <p className="mt-1 text-xs text-muted-foreground">{t.setThemeHint}</p>
        <div className="mt-5 flex flex-wrap gap-x-3 gap-y-4">
          {choices.map(([id, name]) => (
            <label key={id} data-palette={id} className="group relative flex w-24 cursor-pointer flex-col items-center gap-2.5 rounded-xl py-3 hover:bg-muted/50">
              <input type="radio" name="palette" className="peer sr-only" value={id}
                checked={current === id} onChange={() => setTemporary(!window.setVoxPalette(id))} />
              <span className="grid size-9 place-items-center rounded-full bg-[hsl(var(--brand))] text-white transition-transform group-hover:scale-105 peer-checked:ring-2 peer-checked:ring-primary peer-checked:ring-offset-[3px] peer-focus-visible:outline peer-focus-visible:outline-2 peer-focus-visible:outline-offset-[7px] peer-focus-visible:outline-foreground">
                {current === id && <Check aria-hidden className="size-4" strokeWidth={3} />}
              </span>
              <span className="text-xs text-muted-foreground peer-checked:font-semibold peer-checked:text-primary">{name}</span>
            </label>
          ))}
        </div>
        {temporary && <p role="status" className="mt-3 text-xs text-amber-800">{t.setThemeTemporary}</p>}
      </fieldset>
      <div aria-hidden="true" className="flex max-w-[528px] items-center gap-2 rounded-2xl bg-accent px-6 py-5">
        <SpectrumMark />
        <span className="text-sm font-semibold tracking-tight">VoxMinutes</span>
        <div className="mx-5 flex min-w-0 flex-1 items-center justify-center gap-[3px]">
          {[5, 7, 13, 18, 11, 7, 13, 25, 31, 14, 10, 22, 29, 16, 7, 11, 19, 13, 5, 7, 4].map((height, i) => (
            <span key={i} className="w-[3px] rounded-full bg-[hsl(var(--brand))]" style={{ height }} />
          ))}
        </div>
        <span className="text-xs font-medium text-accent-foreground">{t.setThemePreview}</span>
      </div>
    </section>
  )
}
