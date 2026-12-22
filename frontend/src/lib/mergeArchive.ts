// P1-2: pure helpers for presenting a merged recording whose source archive
// failed. The merge result is committed and usable; the warning only concerns
// the source projects that were kept in place for recovery.
//
// Backend now returns both the human-readable `source_archive_warning` string
// and structured fields: `source_archive_failed_ids` / `_titles` and
// `source_archive_failed: { id, title, folder_path }[]`. Use the structured
// list when present; otherwise fall back to a snapshot of the selected sources.

export interface MergeArchiveSource {
  id: string
  title: string
  folder_path?: string | null
}

export interface MergeArchiveResultLike {
  source_archive_warning?: unknown
  source_archive_failed_ids?: unknown
  source_archive_failed_titles?: unknown
  source_archive_failed?: unknown
}

function toStringArray(value: unknown): string[] {
  if (!Array.isArray(value)) return []
  return value.filter((item): item is string => typeof item === 'string')
}

/** Return the trimmed warning string, or null when there is no warning. */
export function getSourceArchiveWarning(result: MergeArchiveResultLike | null | undefined): string | null {
  const warning = result?.source_archive_warning
  if (typeof warning !== 'string') return null
  const trimmed = warning.trim()
  return trimmed ? trimmed : null
}

/**
 * Sources that could not be archived, from the structured backend fields.
 * Returns [] when the backend did not include structured details.
 */
export function getSourceArchiveFailedSources(result: MergeArchiveResultLike | null | undefined): MergeArchiveSource[] {
  const raw = result?.source_archive_failed
  if (Array.isArray(raw)) {
    const out: MergeArchiveSource[] = []
    for (const item of raw) {
      if (!item || typeof item !== 'object') continue
      const value = item as Record<string, unknown>
      const id = typeof value.id === 'string' ? value.id : ''
      const title = typeof value.title === 'string' ? value.title : ''
      if (!id && !title) continue
      out.push({
        id,
        title,
        folder_path: typeof value.folder_path === 'string' ? value.folder_path : null,
      })
    }
    if (out.length) return out
  }
  const titles = toStringArray(result?.source_archive_failed_titles)
  const ids = toStringArray(result?.source_archive_failed_ids)
  if (titles.length) return titles.map((title, i) => ({ id: ids[i] ?? '', title }))
  if (ids.length) return ids.map((id) => ({ id, title: id }))
  return []
}

/**
 * Snapshot source titles BEFORE onMerged clears the selection: the dialog
 * keeps showing the warning after the history list drops its checked items.
 */
export function snapshotMergeSourceTitles(recordings: readonly { title?: unknown }[]): string[] {
  return recordings.map((recording) => {
    if (typeof recording.title === 'string' && recording.title.trim()) return recording.title
    return String(recording.title ?? '')
  })
}

export function snapshotMergeSources(
  recordings: readonly { id?: unknown; title?: unknown; folder_path?: unknown }[]
): MergeArchiveSource[] {
  return recordings.map((recording) => ({
    id: typeof recording.id === 'string' ? recording.id : String(recording.id ?? ''),
    title:
      typeof recording.title === 'string' && recording.title.trim()
        ? recording.title
        : String(recording.title ?? ''),
    folder_path: typeof recording.folder_path === 'string' ? recording.folder_path : null,
  }))
}

/** Prefer structured failed sources, else use the pre-merge snapshot. */
export function resolveMergeArchiveSources(
  result: MergeArchiveResultLike | null | undefined,
  fallback: readonly MergeArchiveSource[]
): MergeArchiveSource[] {
  const structured = getSourceArchiveFailedSources(result)
  if (structured.length) return structured
  return [...fallback]
}
