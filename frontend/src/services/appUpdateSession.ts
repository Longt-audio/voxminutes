// Real wiring for the update/install guard.
//
// Preferred path: the Rust lifecycle commands atomically check + lock, return
// an exclusive `owner_token`, expose owner-verified state for the pre-install
// recheck, and release the lock only with that token on error.
// Older backends without those commands fall back to the pre-existing
// `get_recording_state` and `get_retranscription_queue` commands. That
// fallback cannot observe startup orphan recovery and cannot lock the backend
// against a concurrent recording start (the frontend `startRecording` guard
// covers the same-window race); the new commands close those gaps.

import { invoke } from '@tauri-apps/api/core'
import {
  createAppUpdateGuard,
  isPaidRetranscriptionJob,
  type AppUpdateLegacyStatus,
} from '@/lib/appUpdateGuard'
import { getRecordingState, getRetranscriptionQueue } from '@/services/ipc'

function isCommandUnavailable(error: unknown): boolean {
  const raw = (error as { message?: unknown } | null)?.message ?? error
  const message = String(raw).toLowerCase()
  return (
    message.includes('not found') ||
    message.includes('unknown command') ||
    message.includes('not registered') ||
    message.includes('no such command')
  )
}

/** Best-effort state check using commands that already exist in 0.2.3. */
async function readLegacyStatus(): Promise<AppUpdateLegacyStatus | null> {
  try {
    const [state, jobs] = await Promise.all([
      getRecordingState(),
      getRetranscriptionQueue().catch(() => []),
    ])
    return {
      recording:
        !!state.is_recording ||
        !!state.is_stopping ||
        !!state.is_active ||
        !!state.is_waiting_for_device,
      paused: !!state.is_paused,
      stopping: !!state.is_stopping,
      // get_recording_state keeps is_stopping true for the whole stop/save
      // flow; there is no separate legacy saving probe.
      saving: !!state.is_stopping,
      // No legacy command exposes startup orphan recovery.
      recovering: false,
      paid_queue_active: jobs.some(isPaidRetranscriptionJob),
    }
  } catch {
    return null
  }
}

export const appUpdateGuard = createAppUpdateGuard({
  beginSession: () => invoke('begin_app_update_session'),
  endSession: async (ownerToken) => {
    // New backend: owner_token is mandatory; wrong/stale token is an error and
    // leaves the current lock untouched. Older backend: no-token fallback.
    if (ownerToken) await invoke('end_app_update_session', { ownerToken })
    else await invoke('end_app_update_session')
  },
  getStatus: async (ownerToken) => {
    // Pass the token so the backend reports owns_update_session. Pre-begin
    // status checks omit the argument.
    if (ownerToken) return invoke('get_app_update_status', { ownerToken })
    return invoke('get_app_update_status')
  },
  legacyStatus: readLegacyStatus,
  isCommandUnavailable,
})

/**
 * Synchronous frontend guard for starting a recording. The backend session is
 * authoritative; this blocks the obvious same-window race while the download /
 * install is running.
 */
export function isAppUpdateInProgress(): boolean {
  return appUpdateGuard.isActive()
}
