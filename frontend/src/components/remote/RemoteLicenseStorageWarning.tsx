'use client'

import { AlertTriangle } from 'lucide-react'
import { useMessages } from '@/i18n/useMessages'
import {
  hasRemoteLicenseStorageWarning,
  remoteLicenseStorageDetailKey,
  remoteLicenseStorageWarningKeys,
  type RemoteLicenseStorageStatus,
} from '@/lib/remoteLicenseStatus'

/** P0-1: non-secret warning banner for license credential storage conflicts/failures. */
export function RemoteLicenseStorageWarning({ status }: { status: RemoteLicenseStorageStatus | null }) {
  const t = useMessages()
  if (!hasRemoteLicenseStorageWarning(status) || !status) return null
  const { titleKey, bodyKey } = remoteLicenseStorageWarningKeys(status)
  const detailKey = remoteLicenseStorageDetailKey(status)
  return (
    <div
      role="alert"
      className="rounded-md border border-amber-300 bg-amber-50 px-3 py-2 text-xs text-amber-900"
    >
      <div className="flex items-start gap-2">
        <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" />
        <div className="min-w-0 space-y-0.5">
          <div className="font-medium">{t[titleKey]}</div>
          <p className="text-[11px] leading-relaxed">{t[bodyKey]}</p>
          {detailKey && <p className="text-[11px] leading-relaxed text-amber-800/90">{t[detailKey]}</p>}
        </div>
      </div>
    </div>
  )
}
