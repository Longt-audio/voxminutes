'use client'

import { cn } from '@/lib/utils'

interface RemoteServiceSwitchProps {
  checked: boolean
  onChange: (checked: boolean) => void
  label: string
  onLabel: string
  offLabel: string
  disabled?: boolean
  className?: string
}

/** 原生 button 实现的远程服务开关：保留 Enter / Space 键盘操作与足够的点击区域。 */
export function RemoteServiceSwitch({
  checked,
  onChange,
  label,
  onLabel,
  offLabel,
  disabled = false,
  className,
}: RemoteServiceSwitchProps) {
  return (
    <button
      type="button"
      role="switch"
      aria-checked={checked}
      aria-label={label}
      disabled={disabled}
      onClick={() => onChange(!checked)}
      className={cn(
        'flex min-h-11 w-full items-center gap-3 rounded-md border border-border/70 bg-background px-3 py-2 text-left text-sm font-medium transition-colors',
        'hover:border-primary/50 hover:bg-accent/40 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2',
        'disabled:cursor-not-allowed disabled:opacity-60',
        className,
      )}
    >
      <span className="min-w-0 flex-1">{label}</span>
      <span
        aria-hidden="true"
        className={cn(
          'relative h-6 w-11 shrink-0 rounded-full border transition-colors',
          checked ? 'border-primary bg-primary' : 'border-input bg-muted',
        )}
      >
        <span
          className={cn(
            'absolute top-0.5 h-[18px] w-[18px] rounded-full bg-background shadow-sm transition-transform',
            checked ? 'translate-x-[22px]' : 'translate-x-0.5',
          )}
        />
      </span>
      <span
        aria-hidden="true"
        className={cn('w-14 shrink-0 text-xs font-semibold', checked ? 'text-primary' : 'text-muted-foreground')}
      >
        {checked ? onLabel : offLabel}
      </span>
    </button>
  )
}
