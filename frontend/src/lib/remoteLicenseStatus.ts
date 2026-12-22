// Pure helpers for the non-secret remote license storage status / error codes.
//
// The backend's `remote_license_storage_status` returns only metadata:
// { state, conflict, code, active } — never the license itself. `setRemoteConfig`
// can reject with stable code strings (sometimes with a detail suffix); map
// those codes to localized messages instead of displaying raw error text.

export type RemoteLicenseStorageState = 'ok' | 'conflict' | 'read_failed' | 'save_failed' | 'unavailable'

export interface RemoteLicenseStorageStatus {
  state: RemoteLicenseStorageState
  conflict: boolean
  code: string | null
  active: boolean
}

const STORAGE_STATES = new Set<RemoteLicenseStorageState>([
  'ok',
  'conflict',
  'read_failed',
  'save_failed',
  'unavailable',
])

export function normalizeRemoteLicenseStorageStatus(raw: unknown): RemoteLicenseStorageStatus {
  const value = (raw && typeof raw === 'object' ? raw : {}) as Record<string, unknown>
  const state = typeof value.state === 'string' && STORAGE_STATES.has(value.state as RemoteLicenseStorageState)
    ? (value.state as RemoteLicenseStorageState)
    : 'unavailable'
  return {
    state,
    conflict: value.conflict === true,
    code: typeof value.code === 'string' && value.code.trim() ? value.code : null,
    active: value.active === true,
  }
}

export function hasRemoteLicenseStorageWarning(status: RemoteLicenseStorageStatus | null | undefined): boolean {
  return !!status && (status.state !== 'ok' || status.conflict === true)
}

export type RemoteLicenseErrorKind =
  | 'license_conflict'
  | 'credential_write_failed'
  | 'credential_readback_failed'
  | 'credential_migration_failed'
  | 'credential_read_failed'
  | 'remote_config_save_failed'
  | 'registration_superseded'
  | 'registration_license_save_failed'
  | 'credential_cleanup_pending'
  | 'credential_rollback_failed'
  | 'unknown'

const ERROR_CODE_ORDER: Exclude<RemoteLicenseErrorKind, 'unknown'>[] = [
  'license_conflict',
  'credential_write_failed',
  'credential_readback_failed',
  'credential_migration_failed',
  'credential_read_failed',
  'remote_config_save_failed',
  'registration_superseded',
  'registration_license_save_failed',
  'credential_cleanup_pending',
  'credential_rollback_failed',
]

/** Older/alternate backend spellings that mean the same failure kind. */
const ERROR_CODE_ALIASES: Record<string, RemoteLicenseErrorKind> = {
  credential_readback_mismatch: 'credential_readback_failed',
  credential_fallback_write_failed: 'credential_write_failed',
  plaintext_cleanup_pending: 'credential_cleanup_pending',
  conflict_marker_cleanup_pending: 'credential_cleanup_pending',
}

function rawErrorText(error: unknown): string {
  if (typeof error === 'string') return error
  if (error && typeof error === 'object') {
    const value = error as { code?: unknown; message?: unknown }
    const parts: string[] = []
    if (typeof value.code === 'string') parts.push(value.code)
    if (typeof value.message === 'string') parts.push(value.message)
    if (parts.length) return parts.join(' ')
  }
  return String(error ?? '')
}

/** Extract the first recognized stable error code from an Error/string. */
export function classifyRemoteLicenseError(error: unknown): RemoteLicenseErrorKind {
  const text = rawErrorText(error).toLowerCase()
  for (const code of ERROR_CODE_ORDER) {
    if (text.includes(code)) return code
  }
  for (const [alias, kind] of Object.entries(ERROR_CODE_ALIASES)) {
    if (text.includes(alias)) return kind
  }
  return 'unknown'
}

/** Also handles a bare status code string (e.g. status.code). */
export function classifyRemoteLicenseErrorCode(code: string | null | undefined): RemoteLicenseErrorKind {
  if (!code) return 'unknown'
  return classifyRemoteLicenseError(code)
}

export type RemoteLicenseErrorMessageKey =
  | 'accRemoteErrLicenseConflict'
  | 'accRemoteErrCredentialWriteFailed'
  | 'accRemoteErrCredentialReadbackFailed'
  | 'accRemoteErrCredentialMigrationFailed'
  | 'accRemoteErrCredentialReadFailed'
  | 'accRemoteErrRemoteConfigSaveFailed'
  | 'accRemoteErrRegistrationSuperseded'
  | 'accRemoteErrRegistrationLicenseSaveFailed'
  | 'accRemoteErrCredentialCleanupPending'
  | 'accRemoteErrCredentialRollbackFailed'
  | 'accRemoteErrUnknown'

export function remoteLicenseErrorMessageKey(kind: RemoteLicenseErrorKind): RemoteLicenseErrorMessageKey {
  switch (kind) {
    case 'license_conflict':
      return 'accRemoteErrLicenseConflict'
    case 'credential_write_failed':
      return 'accRemoteErrCredentialWriteFailed'
    case 'credential_readback_failed':
      return 'accRemoteErrCredentialReadbackFailed'
    case 'credential_migration_failed':
      return 'accRemoteErrCredentialMigrationFailed'
    case 'credential_read_failed':
      return 'accRemoteErrCredentialReadFailed'
    case 'remote_config_save_failed':
      return 'accRemoteErrRemoteConfigSaveFailed'
    case 'registration_superseded':
      return 'accRemoteErrRegistrationSuperseded'
    case 'registration_license_save_failed':
      return 'accRemoteErrRegistrationLicenseSaveFailed'
    case 'credential_cleanup_pending':
      return 'accRemoteErrCredentialCleanupPending'
    case 'credential_rollback_failed':
      return 'accRemoteErrCredentialRollbackFailed'
    default:
      return 'accRemoteErrUnknown'
  }
}

export function remoteLicenseErrorMessageKeyForError(error: unknown): RemoteLicenseErrorMessageKey {
  return remoteLicenseErrorMessageKey(classifyRemoteLicenseError(error))
}

export type RemoteLicenseStorageTitleKey =
  | 'accRemoteStorageConflictTitle'
  | 'accRemoteStorageFailureTitle'
  | 'accRemoteStorageCleanupTitle'

export type RemoteLicenseStorageBodyKey =
  | 'accRemoteStorageConflictBody'
  | 'accRemoteStorageFailureReadBody'
  | 'accRemoteStorageFailureSaveBody'
  | 'accRemoteStorageFailureUnavailableBody'
  | 'accRemoteStorageCleanupBody'

/** Banner title/body selection for a non-ok storage status. */
export function remoteLicenseStorageWarningKeys(status: RemoteLicenseStorageStatus): {
  titleKey: RemoteLicenseStorageTitleKey
  bodyKey: RemoteLicenseStorageBodyKey
} {
  if (status.conflict || status.state === 'conflict') {
    return { titleKey: 'accRemoteStorageConflictTitle', bodyKey: 'accRemoteStorageConflictBody' }
  }
  // state is 'save_failed' for cleanup-pending codes, but the new credential
  // WAS saved+read back; only old-file cleanup is pending. Show the verified
  // switch copy, not the "account switch cannot be confirmed" failure copy.
  if (classifyRemoteLicenseErrorCode(status.code) === 'credential_cleanup_pending') {
    return { titleKey: 'accRemoteStorageCleanupTitle', bodyKey: 'accRemoteStorageCleanupBody' }
  }
  if (status.state === 'read_failed') {
    return { titleKey: 'accRemoteStorageFailureTitle', bodyKey: 'accRemoteStorageFailureReadBody' }
  }
  if (status.state === 'save_failed') {
    return { titleKey: 'accRemoteStorageFailureTitle', bodyKey: 'accRemoteStorageFailureSaveBody' }
  }
  return { titleKey: 'accRemoteStorageFailureTitle', bodyKey: 'accRemoteStorageFailureUnavailableBody' }
}

/** Code detail line to show under the banner (unknown codes are omitted). */
export function remoteLicenseStorageDetailKey(
  status: RemoteLicenseStorageStatus
): RemoteLicenseErrorMessageKey | null {
  if (!status.code) return null
  const kind = classifyRemoteLicenseErrorCode(status.code)
  if (kind === 'unknown') return null
  if ((status.conflict || status.state === 'conflict') && kind === 'license_conflict') return null
  return remoteLicenseErrorMessageKey(kind)
}
