/** Match the centred, round-ended bars of the installed VoxMinutes icon. */
export function SpectrumMark() {
  return (
    <span aria-hidden="true" className="spectrum-mark grid size-[26px] shrink-0 place-items-center rounded-[8px] bg-[hsl(var(--brand))]">
      <svg width="18" height="18" viewBox="0 0 24 24" stroke="white" strokeWidth="2.7" strokeLinecap="round">
        <path d="M2.5 9.5v5M7.25 6.5v11M12 8.5v7M16.75 6.5v11M21.5 9v6" />
      </svg>
    </span>
  )
}
