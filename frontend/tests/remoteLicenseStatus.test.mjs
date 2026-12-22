import test from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import {
  classifyRemoteLicenseError,
  classifyRemoteLicenseErrorCode,
  hasRemoteLicenseStorageWarning,
  normalizeRemoteLicenseStorageStatus,
  remoteLicenseErrorMessageKey,
  remoteLicenseErrorMessageKeyForError,
  remoteLicenseStorageDetailKey,
  remoteLicenseStorageWarningKeys,
} from '../src/lib/remoteLicenseStatus.ts'
import { ACCOUNT_MESSAGES } from '../src/i18n/areas/account.ts'

test('storage status normalization treats missing/unknown state as unavailable and never leaks secrets', () => {
  assert.deepEqual(
    normalizeRemoteLicenseStorageStatus({ state: 'conflict', conflict: true, code: 'license_conflict', active: true }),
    { state: 'conflict', conflict: true, code: 'license_conflict', active: true }
  )
  assert.deepEqual(normalizeRemoteLicenseStorageStatus(null), {
    state: 'unavailable',
    conflict: false,
    code: null,
    active: false,
  })
  assert.equal(normalizeRemoteLicenseStorageStatus({ state: 'bogus', conflict: 'yes' }).state, 'unavailable')
  assert.equal(normalizeRemoteLicenseStorageStatus({ state: 'bogus', conflict: 'yes' }).conflict, false)
})

test('warning condition is state !== ok or conflict', () => {
  assert.equal(hasRemoteLicenseStorageWarning(null), false)
  assert.equal(hasRemoteLicenseStorageWarning({ state: 'ok', conflict: false, code: null, active: true }), false)
  assert.equal(hasRemoteLicenseStorageWarning({ state: 'ok', conflict: true, code: null, active: true }), true)
  for (const state of ['conflict', 'read_failed', 'save_failed', 'unavailable']) {
    assert.equal(
      hasRemoteLicenseStorageWarning({ state, conflict: false, code: null, active: true }),
      true,
      state
    )
  }
})

test('stable error codes map to friendly five-language messages (raw suffix ignored)', () => {
  const cases = [
    ['license_conflict', 'accRemoteErrLicenseConflict'],
    ['credential_write_failed', 'accRemoteErrCredentialWriteFailed'],
    ['credential_readback_failed', 'accRemoteErrCredentialReadbackFailed'],
    ['credential_migration_failed', 'accRemoteErrCredentialMigrationFailed'],
    ['credential_read_failed', 'accRemoteErrCredentialReadFailed'],
    ['remote_config_save_failed', 'accRemoteErrRemoteConfigSaveFailed'],
    ['registration_superseded', 'accRemoteErrRegistrationSuperseded'],
    ['registration_license_save_failed: license issued but could not persist', 'accRemoteErrRegistrationLicenseSaveFailed'],
  ]
  for (const [raw, expectedKey] of cases) {
    assert.equal(classifyRemoteLicenseError(raw), raw.split(':')[0])
    assert.equal(remoteLicenseErrorMessageKeyForError(raw), expectedKey, raw)
    assert.equal(remoteLicenseErrorMessageKey(classifyRemoteLicenseError(new Error(raw))), expectedKey, raw)
  }
  assert.equal(classifyRemoteLicenseError('some unexpected failure'), 'unknown')
  assert.equal(
    classifyRemoteLicenseError(Object.assign(new Error('wrapper'), { code: 'credential_read_failed' })),
    'credential_read_failed'
  )
  assert.equal(remoteLicenseErrorMessageKey('unknown'), 'accRemoteErrUnknown')
  assert.equal(classifyRemoteLicenseErrorCode(null), 'unknown')
  assert.equal(classifyRemoteLicenseErrorCode('credential_read_failed'), 'credential_read_failed')

  // Backend aliases collapse into the same friendly readback/write messages.
  assert.equal(classifyRemoteLicenseError('credential_readback_mismatch'), 'credential_readback_failed')
  assert.equal(remoteLicenseErrorMessageKeyForError('credential_readback_mismatch'), 'accRemoteErrCredentialReadbackFailed')
  assert.equal(classifyRemoteLicenseError('credential_fallback_write_failed'), 'credential_write_failed')
  assert.equal(remoteLicenseErrorMessageKeyForError('credential_fallback_write_failed'), 'accRemoteErrCredentialWriteFailed')

  // Cleanup-pending is NOT an unverified-switch failure: specific verified-save copy.
  for (const cleanupCode of ['plaintext_cleanup_pending', 'conflict_marker_cleanup_pending']) {
    assert.equal(classifyRemoteLicenseError(cleanupCode), 'credential_cleanup_pending')
    assert.equal(remoteLicenseErrorMessageKeyForError(cleanupCode), 'accRemoteErrCredentialCleanupPending')
  }
  // Rollback verification failure is a conflict/attention state, never unknown.
  assert.equal(classifyRemoteLicenseError('credential_rollback_failed'), 'credential_rollback_failed')
  assert.equal(
    remoteLicenseErrorMessageKeyForError('credential_rollback_failed'),
    'accRemoteErrCredentialRollbackFailed'
  )
})

test('banner chooses conflict vs read/save/unavailable wording and omits unknown detail codes', () => {
  const conflict = normalizeRemoteLicenseStorageStatus({
    state: 'conflict',
    conflict: true,
    code: 'license_conflict',
  })
  assert.deepEqual(remoteLicenseStorageWarningKeys(conflict), {
    titleKey: 'accRemoteStorageConflictTitle',
    bodyKey: 'accRemoteStorageConflictBody',
  })
  assert.equal(remoteLicenseStorageDetailKey(conflict), null)
  const rollback = normalizeRemoteLicenseStorageStatus({
    state: 'conflict',
    conflict: true,
    code: 'credential_rollback_failed',
    active: false,
  })
  assert.deepEqual(remoteLicenseStorageWarningKeys(rollback), {
    titleKey: 'accRemoteStorageConflictTitle',
    bodyKey: 'accRemoteStorageConflictBody',
  })
  assert.equal(remoteLicenseStorageDetailKey(rollback), 'accRemoteErrCredentialRollbackFailed')

  const read = normalizeRemoteLicenseStorageStatus({ state: 'read_failed', code: 'credential_read_failed' })
  assert.deepEqual(remoteLicenseStorageWarningKeys(read), {
    titleKey: 'accRemoteStorageFailureTitle',
    bodyKey: 'accRemoteStorageFailureReadBody',
  })
  assert.equal(remoteLicenseStorageDetailKey(read), 'accRemoteErrCredentialReadFailed')

  const save = normalizeRemoteLicenseStorageStatus({ state: 'save_failed', code: 'credential_write_failed' })
  assert.equal(remoteLicenseStorageWarningKeys(save).bodyKey, 'accRemoteStorageFailureSaveBody')

  // Backend reports cleanup-pending with state 'save_failed' + active=true;
  // the banner must use verified-save cleanup copy, never the failure copy.
  for (const code of ['plaintext_cleanup_pending', 'conflict_marker_cleanup_pending']) {
    const cleanup = normalizeRemoteLicenseStorageStatus({ state: 'save_failed', code, active: true })
    assert.deepEqual(remoteLicenseStorageWarningKeys(cleanup), {
      titleKey: 'accRemoteStorageCleanupTitle',
      bodyKey: 'accRemoteStorageCleanupBody',
    })
    assert.equal(remoteLicenseStorageDetailKey(cleanup), 'accRemoteErrCredentialCleanupPending')
    assert.notEqual(remoteLicenseStorageWarningKeys(cleanup).bodyKey, 'accRemoteStorageFailureSaveBody')
  }

  const unavailable = normalizeRemoteLicenseStorageStatus({ state: 'unavailable', code: 'not_loaded' })
  assert.equal(remoteLicenseStorageWarningKeys(unavailable).bodyKey, 'accRemoteStorageFailureUnavailableBody')
  assert.equal(remoteLicenseStorageDetailKey(unavailable), null)
})

test('all new credential status/error copy exists in all five languages', () => {
  const keys = [
    'accRemoteErrLicenseConflict',
    'accRemoteErrCredentialWriteFailed',
    'accRemoteErrCredentialReadbackFailed',
    'accRemoteErrCredentialMigrationFailed',
    'accRemoteErrCredentialReadFailed',
    'accRemoteErrRemoteConfigSaveFailed',
    'accRemoteErrRegistrationSuperseded',
    'accRemoteErrRegistrationLicenseSaveFailed',
    'accRemoteErrCredentialCleanupPending',
    'accRemoteErrCredentialRollbackFailed',
    'accRemoteErrUnknown',
    'accRemoteStorageConflictTitle',
    'accRemoteStorageConflictBody',
    'accRemoteStorageFailureTitle',
    'accRemoteStorageFailureReadBody',
    'accRemoteStorageFailureSaveBody',
    'accRemoteStorageFailureUnavailableBody',
    'accRemoteStorageCleanupTitle',
    'accRemoteStorageCleanupBody',
  ]
  for (const lang of ['en', 'zh', 'zh-Hant', 'ko', 'ja']) {
    for (const key of keys) {
      assert.equal(typeof ACCOUNT_MESSAGES[lang][key], 'string', `${lang} missing ${key}`)
      assert.ok(ACCOUNT_MESSAGES[lang][key].trim().length > 0, `${lang} ${key} is empty`)
    }
  }
})

test('IPC and both UI entry points consume the non-secret status/banner and mapped errors', () => {
  const ipc = readFileSync(new URL('../src/services/ipc.ts', import.meta.url), 'utf8')
  assert.match(ipc, /export async function getRemoteLicenseStorageStatus\(\): Promise<RemoteLicenseStorageStatus>/)
  assert.match(ipc, /invoke<RemoteLicenseStorageStatus>\('remote_license_storage_status'\)/)
  const types = readFileSync(new URL('../src/types/index.ts', import.meta.url), 'utf8')
  assert.match(types, /export interface RemoteLicenseStorageStatus/)
  assert.match(types, /state: RemoteLicenseStorageState/)

  const section = readFileSync(
    new URL('../src/components/settings/RemoteServiceSection.tsx', import.meta.url),
    'utf8'
  )
  assert.match(section, /getRemoteLicenseStorageStatus\(\)/)
  assert.match(section, /RemoteLicenseStorageWarning status=\{licenseStorage\}/)
  assert.match(section, /refreshLicenseStorage\(\)/)
  assert.match(section, /onRemoteConfigChanged/)

  const welcome = readFileSync(
    new URL('../src/components/onboarding/WelcomeDialog.tsx', import.meta.url),
    'utf8'
  )
  assert.match(welcome, /getRemoteLicenseStorageStatus\(\)/)
  assert.match(welcome, /RemoteLicenseStorageWarning status=\{licenseStorage\}/)
  assert.match(welcome, /toast\.error\(t\[remoteLicenseErrorMessageKey\(classifyRemoteLicenseError\(e\)\)\]\)/)
  assert.match(welcome, /dispatchRemoteConfigChanged\(\{\}\)/)
  assert.match(welcome, /refreshLicenseStorage\(\)/)

  // The other (currently unrendered) setRemoteConfig caller and the claim
  // button also map stable credential errors instead of dumping raw error text.
  const asr = readFileSync(new URL('../src/components/settings/RemoteAsrSection.tsx', import.meta.url), 'utf8')
  assert.match(asr, /remoteLicenseErrorMessageKey\(classifyRemoteLicenseError\(e\)\)/)
  const claim = readFileSync(
    new URL('../src/components/remote/ClaimCreditsButton.tsx', import.meta.url),
    'utf8'
  )
  assert.match(claim, /classifyRemoteLicenseError\(e\)/)
  assert.match(claim, /remoteLicenseErrorMessageKey\(kind\)/)
})
