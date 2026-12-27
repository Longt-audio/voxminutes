// Persistent serial retranscription queue (Issue #12: batch/queue).
//
// The underlying ASR engine is a singleton, so jobs intentionally run one at a
// time. The queue survives app restarts (JSON in app data), pauses while a
// recording is active, and emits `retranscription-queue-updated` for the UI.

use chrono::Utc;
use log::{error, info, warn};
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, Runtime};
use uuid::Uuid;

use crate::state::AppState;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetranscriptionJob {
    pub id: String,
    pub recording_id: String,
    pub folder_path: String,
    pub language: Option<String>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub estimated_rtf: Option<f64>,
    /// manual | selected | bulk; legacy values remain deserializable.
    pub source: String,
    /// pending | running | completed | failed | cancelled | awaiting_confirmation | partial
    pub status: String,
    pub error: Option<String>,
    /// Set when an active job was interrupted because recording started, or a
    /// stable machine code when the job is parked in awaiting_confirmation
    /// (legacy_unknown_billing / account_mismatch / audio_mismatch /
    /// model_mismatch / language_mismatch / slicing_version_mismatch /
    /// checkpoint_corrupt / checkpoint_version_mismatch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_reason: Option<String>,
    /// Additive schema marker (0/absent = legacy queue row whose billing state
    /// is unknown). New jobs are written with RETRANSCRIPTION_RESUME_VERSION.
    #[serde(default)]
    pub resume_version: u32,
    /// Bumped only by an explicit confirmation that must discard incompatible
    /// checkpoint ids. Part of the deterministic shard request id.
    #[serde(default)]
    pub resume_epoch: u32,
    /// Durable user cancel intent for the currently running job. Persisted
    /// before the executor is signalled and restored on init.
    #[serde(default)]
    pub cancel_requested: bool,
    /// 0-based logical shards that failed in the last attempt (partial status).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_chunks: Vec<usize>,
    /// Missing original-audio intervals for a partial result.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_ranges: Vec<crate::audio::retranscription::MissingRange>,
    /// Path of the separately preserved partial result (old complete draft kept).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_result_path: Option<String>,
    /// Machine result outcome: complete | partial | failed | cancelled |
    /// awaiting_confirmation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_status: Option<String>,
    /// Result_expired confirmation scope: "completed_shards" (safe selective
    /// reuse of verified local completed shards) or "whole_job" (requires a
    /// separate explicit allow_whole_job_redo confirmation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redo_scope: Option<String>,
    /// Identity of the single produced result version (distinct from job id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_id: Option<String>,
    /// True once the queue has durably published this job as running (dispatch
    /// intent). A missing checkpoint after this point must never auto-create
    /// fresh ids; it parks as awaiting_confirmation/checkpoint_missing.
    #[serde(default)]
    pub attempt_started: bool,
    /// Non-secret one-way account fingerprint pinned at enqueue time (remote
    /// jobs only; raw license is never stored) and validated before every send.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_binding: Option<String>,
    /// Pinned endpoint/provider/effective model/language/slicer version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_binding: Option<crate::audio::retranscription::ServiceBinding>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueueEnqueueResult {
    pub enqueued: usize,
    pub skipped: usize,
    pub job_ids: Vec<String>,
    #[serde(default)]
    pub skip_reasons: std::collections::BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueueBatchPreview {
    /// Database rows without offline_asr, before file/queue validation.
    pub candidates: usize,
    /// Currently valid and not already pending/running.
    pub enqueueable: usize,
    pub skipped: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancellationReason {
    User,
    Recording,
    /// Recording folder entered isolation recovery: pause back to pending,
    /// never mark cancelled or failed and never touch its checkpoints.
    Isolation,
}

#[derive(Debug, Clone)]
enum JobCompletion {
    Success,
    Partial {
        failed_chunks: Vec<usize>,
        missing_ranges: Vec<crate::audio::retranscription::MissingRange>,
        partial_result_path: Option<String>,
    },
    Cancelled,
    Isolated,
    AwaitingConfirmation(String),
    /// Full result could not be finalized to canonical files/DB, but a durable
    /// recovery sidecar exists. Queue status is failed, result_status is
    /// recoverable, and partial_result_path points to the sidecar.
    RecoverableOutput(String),
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminalEventKind {
    Complete,
    Partial,
    Error,
    Cancelled,
}

/// Map the authoritative queue state and ASR return value to at most one
/// terminal event. Late success/error under a user cancellation is deliberately
/// collapsed to cancelled; recording-paused pending jobs emit nothing terminal.
fn terminal_event_kind<T, E>(
    final_status: Option<&str>,
    result: &Result<T, E>,
) -> Option<TerminalEventKind> {
    match final_status {
        Some("cancelled") => Some(TerminalEventKind::Cancelled),
        Some("completed") if result.is_ok() => Some(TerminalEventKind::Complete),
        Some("partial") if result.is_ok() => Some(TerminalEventKind::Partial),
        Some("failed") if result.is_err() => Some(TerminalEventKind::Error),
        _ => None,
    }
}

fn emit_terminal_event<R: Runtime>(
    app: &AppHandle<R>,
    recording_id: &str,
    final_status: Option<&str>,
    result: &Result<crate::audio::retranscription::RetranscriptionResult, anyhow::Error>,
) {
    let Some(kind) = terminal_event_kind(final_status, result) else {
        return;
    };
    match kind {
        TerminalEventKind::Complete => {
            if let Ok(res) = result {
                let _ = app.emit(
                    "retranscription-complete",
                    serde_json::json!({
                        "meeting_id": res.meeting_id.clone(),
                        "segments_count": res.segments_count,
                        "duration_seconds": res.duration_seconds,
                        "language": res.language.clone(),
                        "elapsed_seconds": res.elapsed_seconds,
                        "warnings": res.warnings.clone()
                    }),
                );
            }
        }
        TerminalEventKind::Partial => {
            if let Ok(res) = result {
                let _ = app.emit(
                    "retranscription-partial-complete",
                    serde_json::json!({
                        "meeting_id": res.meeting_id.clone(),
                        "segments_count": res.segments_count,
                        "duration_seconds": res.duration_seconds,
                        "language": res.language.clone(),
                        "elapsed_seconds": res.elapsed_seconds,
                        "warnings": res.warnings.clone(),
                        "partial": true,
                        "failed_chunks": res.failed_chunks.clone(),
                        "missing_ranges": res.missing_ranges.clone(),
                        "partial_result_path": res.partial_result_path.clone()
                    }),
                );
            }
        }
        TerminalEventKind::Error => {
            if let Err(error) = result {
                let _ = app.emit(
                    "retranscription-error",
                    crate::audio::retranscription::RetranscriptionError {
                        meeting_id: recording_id.to_string(),
                        error: error.to_string(),
                    },
                );
            }
        }
        TerminalEventKind::Cancelled => {
            if result.is_ok() {
                // A very late cancel can race an already committed result. Keep
                // that result rather than risking destructive rollback, but do
                // not present the attempt as a successful completion.
                warn!(
                    "用户取消晚于结果落盘：recording={} 保留结果，仅发送 cancelled",
                    recording_id
                );
            }
            let _ = app.emit(
                "retranscription-cancelled",
                serde_json::json!({ "meeting_id": recording_id }),
            );
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetranscriptionRequest {
    pub recording_id: String,
    pub folder_path: String,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub estimated_rtf: Option<f64>,
    #[serde(default)]
    pub source: Option<String>,
}

/// Startup readiness gate shared by every queue mutation. Commands must reject
/// with `queue_not_ready: ...` until `init` has durably loaded/validated the
/// queue, and after a failed init. A worker must never start from any other
/// state.
#[derive(Debug, Clone, PartialEq, Eq)]
enum QueueReadiness {
    Uninitialized,
    Ready,
    Failed(String),
}

impl Default for QueueReadiness {
    fn default() -> Self {
        Self::Uninitialized
    }
}

#[derive(Default, Clone)]
struct QueueState {
    jobs: VecDeque<RetranscriptionJob>,
    running_id: Option<String>,
    worker_running: bool,
    queue_file: Option<PathBuf>,
    /// Folder for per-job resume checkpoints (beside the queue JSON).
    checkpoint_dir: Option<PathBuf>,
    /// Cancellation belongs to the single running job. User cancellation must
    /// win over a recording pause even if both happen before the future returns.
    active_cancel_reason: Option<CancellationReason>,
    recording_paused: bool,
    readiness: QueueReadiness,
    /// In-memory, per-recording archive claims shared with the archive/delete
    /// path. Not persisted; released by ArchiveClaim::drop.
    archive_claims: HashSet<String>,
}

static QUEUE: once_cell::sync::Lazy<Mutex<QueueState>> =
    once_cell::sync::Lazy::new(|| Mutex::new(QueueState::default()));
/// Serializes both snapshot creation and the temp-file/rename sequence. Taking
/// the snapshot only after acquiring this lock prevents an older writer from
/// replacing a newer on-disk state. Lock order is always PERSIST -> QUEUE.
static PERSIST_LOCK: once_cell::sync::Lazy<Mutex<()>> =
    once_cell::sync::Lazy::new(|| Mutex::new(()));

/// Serializes queue-global tests (and test-only queue setup). Shared with the
/// archive-claim test helper so other modules' tests can use the real API.
#[cfg(test)]
static GLOBAL_QUEUE_TEST_LOCK: Mutex<()> = Mutex::new(());

/// P1-3 fourth-round isolation registry. Deliberately independent of QueueState
/// so lifecycle can register isolated (corrupt/unhealthy or currently-recovering)
/// recording folders BEFORE queue init and init never clears it. Both id and
/// folder sets live behind ONE mutex so replace-all is atomic (never a torn
/// new-ids/old-folders pair). Lock order when nested: PERSIST -> QUEUE -> ISOLATION
/// (never lock QUEUE or PERSIST while holding ISOLATION).
#[derive(Default)]
struct IsolationRegistry {
    recording_ids: HashSet<String>,
    folders: HashSet<String>,
}

static ISOLATION: once_cell::sync::Lazy<Mutex<IsolationRegistry>> =
    once_cell::sync::Lazy::new(|| Mutex::new(IsolationRegistry::default()));

fn isolation_guard() -> std::sync::MutexGuard<'static, IsolationRegistry> {
    // A poisoned registry still holds the last known isolation sets; keeping
    // enforcing them is safer than treating a panic as "nothing is isolated".
    ISOLATION.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn normalize_isolation_folder(folder: &str) -> String {
    let mut s = folder.trim().replace('\\', "/");
    // Windows verbatim canonical paths (`\\?\C:\...`) must match plain DB paths.
    if let Some(rest) = s.strip_prefix("//?/") {
        s = rest.to_string();
    }
    while s.len() > 1 && s.ends_with('/') {
        s.pop();
    }
    if cfg!(windows) {
        if let Some(unc) = s.strip_prefix("UNC/") {
            s = format!("//{unc}");
        }
        return s.to_lowercase();
    }
    s
}

fn isolation_contains(
    reg: &IsolationRegistry,
    recording_id: &str,
    folder_path: Option<&str>,
) -> bool {
    if !recording_id.trim().is_empty() && reg.recording_ids.contains(recording_id.trim()) {
        return true;
    }
    if let Some(folder) = folder_path {
        let folder = normalize_isolation_folder(folder);
        if !folder.is_empty() && reg.folders.contains(&folder) {
            return true;
        }
    }
    false
}

/// Replace both isolation sets atomically. Signature intentionally unchanged:
/// staged background recovery pairs this with `kick_retranscription_worker`.
pub fn set_isolated_recordings(recording_ids: Vec<String>, folder_paths: Vec<String>) {
    let ids: HashSet<String> = recording_ids
        .into_iter()
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
        .collect();
    let folders: HashSet<String> = folder_paths
        .into_iter()
        .map(|folder| normalize_isolation_folder(&folder))
        .filter(|folder| !folder.is_empty())
        .collect();
    let mut reg = isolation_guard();
    reg.recording_ids = ids;
    reg.folders = folders;
}

/// Convenience for callers that only have folder paths. Preserves any
/// recording-id set (the combined setter remains the replace-all API).
pub fn set_isolated_recording_folders(folder_paths: Vec<String>) {
    let folders: HashSet<String> = folder_paths
        .into_iter()
        .map(|folder| normalize_isolation_folder(&folder))
        .filter(|folder| !folder.is_empty())
        .collect();
    isolation_guard().folders = folders;
}

/// True when a recording is isolated by id or by normalized folder path.
pub fn is_recording_isolated(recording_id: &str, folder_path: Option<&str>) -> bool {
    let reg = isolation_guard();
    isolation_contains(&reg, recording_id, folder_path)
}

fn job_is_isolated_in(reg: &IsolationRegistry, job: &RetranscriptionJob) -> bool {
    isolation_contains(reg, &job.recording_id, Some(&job.folder_path))
}

/// Caller must NOT already hold the ISOLATION lock.
fn job_is_isolated(job: &RetranscriptionJob) -> bool {
    let reg = isolation_guard();
    job_is_isolated_in(&reg, job)
}

/// Wake the serial worker after clearing/changing the isolation registry in the
/// same session (worker exits when no eligible pending job exists).
pub fn kick_retranscription_worker<R: Runtime>(app: &AppHandle<R>) {
    ensure_worker(app);
}

fn now() -> String {
    Utc::now().to_rfc3339()
}

fn queue_not_ready(reason: &str) -> String {
    format!("queue_not_ready: {reason}")
}

fn ensure_queue_ready(state: &QueueState) -> Result<(), String> {
    match &state.readiness {
        QueueReadiness::Ready => Ok(()),
        QueueReadiness::Uninitialized => Err(queue_not_ready(
            "retranscription queue has not been initialized",
        )),
        QueueReadiness::Failed(reason) => Err(queue_not_ready(reason)),
    }
}

/// True only after `init` durably loaded and validated the queue.
pub fn is_queue_ready() -> bool {
    QUEUE
        .lock()
        .map(|state| state.readiness == QueueReadiness::Ready)
        .unwrap_or(false)
}

/// Unresolved job statuses: per-recording dedup and archive claims treat all
/// of these as occupying the recording.
fn is_unresolved_status(status: &str) -> bool {
    matches!(
        status,
        "pending" | "running" | "awaiting_confirmation" | "partial"
    )
}

/// A full result whose canonical/DB finalization failed but whose durable
/// recovery sidecar exists: status failed + result_status="recoverable" +
/// non-empty partial_result_path. This is an UNRESOLVED job: it must block new
/// enqueue/archive for the recording, must not be pruned by the 200 cap, and
/// its checkpoint/sidecar must be retained.
fn job_is_recoverable_failed(job: &RetranscriptionJob) -> bool {
    job.status == "failed"
        && job.result_status.as_deref() == Some("recoverable")
        && job
            .partial_result_path
            .as_deref()
            .map(|p| !p.trim().is_empty())
            .unwrap_or(false)
}

/// A materialized result is never an ordinary cancellation target. Only
/// the explicit abandon command may discard a pending recovery.
fn has_pending_recovery(job: &RetranscriptionJob) -> bool {
    matches!(job.status.as_str(), "failed" | "partial")
        && (job.result_status.as_deref() == Some("recoverable")
            || job
                .partial_result_path
                .as_deref()
                .is_some_and(is_recovery_sidecar_path))
}

/// Job-level unresolved predicate used by dedupe / archive claims / pruning.
fn is_unresolved_job(job: &RetranscriptionJob) -> bool {
    is_unresolved_status(&job.status) || job_is_recoverable_failed(job)
}

/// True when a partial_result_path points at the durable pending-recovery
/// sidecar (`.../partial_recovery/<job>.json`). Display-only canonical partial
/// paths and preserved-old-draft partial files are NOT recovery sidecars.
fn is_recovery_sidecar_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    let mut parts = normalized.split('/');
    let has_dir = parts.any(|part| part == "partial_recovery");
    has_dir && normalized.to_ascii_lowercase().ends_with(".json")
}

fn queue_file<R: Runtime>(app: &AppHandle<R>) -> Option<PathBuf> {
    app.path()
        .app_data_dir()
        .ok()
        .map(|dir| dir.join("retranscription_queue.json"))
}

/// Atomic + durable queue snapshot write. Temp file -> fsync -> rename so a
/// crash never leaves a half-written queue that would lose cancellation intent.
fn write_queue_atomic(path: &Path, jobs: &VecDeque<RetranscriptionJob>) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create queue dir: {e}"))?;
    }
    let text = serde_json::to_string_pretty(jobs).map_err(|e| format!("serialize queue: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    {
        use std::io::Write as _;
        let mut file = std::fs::File::create(&tmp).map_err(|e| format!("write queue tmp: {e}"))?;
        file.write_all(text.as_bytes())
            .map_err(|e| format!("write queue tmp: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("sync queue tmp: {e}"))?;
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("replace queue: {e}")
    })?;
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

/// Snapshot the current state through PERSIST -> QUEUE and surface write
/// errors. Cancellation acceptance uses `mutate_and_persist` instead.
fn persist_result() -> Result<(), String> {
    let _guard = PERSIST_LOCK
        .lock()
        .map_err(|_| "queue persist lock poisoned".to_string())?;
    let (path, jobs) = {
        let state = QUEUE
            .lock()
            .map_err(|_| "queue lock poisoned".to_string())?;
        ensure_queue_ready(&state)?;
        let path = state
            .queue_file
            .clone()
            .ok_or_else(|| queue_not_ready("queue file path is not configured"))?;
        (path, state.jobs.clone())
    };
    write_queue_atomic(&path, &jobs)
}

fn persist() {
    if let Err(e) = persist_result() {
        warn!("Failed to persist retranscription queue: {}", e);
    }
}

/// Clone the queue state, apply `f`, durably write the resulting job list and
/// only then publish it in memory. If any step fails the in-memory state is
/// unchanged (so a failed cancellation is never reported as accepted).
fn mutate_and_persist<R>(
    f: impl FnOnce(&mut QueueState) -> Result<R, String>,
) -> Result<R, String> {
    let _guard = PERSIST_LOCK
        .lock()
        .map_err(|_| "queue persist lock poisoned".to_string())?;
    let mut state = QUEUE
        .lock()
        .map_err(|_| "queue lock poisoned".to_string())?;
    ensure_queue_ready(&state)?;
    let mut candidate = state.clone();
    let outcome = f(&mut candidate)?;
    let path = candidate
        .queue_file
        .clone()
        .ok_or_else(|| queue_not_ready("queue file path is not configured"))?;
    // Temp file + fsync + rename. Only after this succeeds is the in-memory
    // state swapped (a failed write never mutates accepted state).
    write_queue_atomic(&path, &candidate.jobs)?;
    *state = candidate;
    Ok(outcome)
}

fn emit_queue<R: Runtime>(app: &AppHandle<R>) {
    let (jobs, paused_for_recording) = {
        let Ok(state) = QUEUE.lock() else {
            return;
        };
        (
            state.jobs.iter().cloned().collect::<Vec<_>>(),
            state.recording_paused,
        )
    };
    let _ = app.emit(
        "retranscription-queue-updated",
        serde_json::json!({ "jobs": jobs, "paused_for_recording": paused_for_recording }),
    );
}

/// Publish recording-driven pause transitions without holding the queue lock
/// across an await. Returns true only when the visible state changed.
fn set_recording_paused(paused: bool) -> bool {
    QUEUE
        .lock()
        .map(|mut state| {
            if state.recording_paused == paused {
                false
            } else {
                state.recording_paused = paused;
                true
            }
        })
        .unwrap_or(false)
}

fn has_pending() -> bool {
    QUEUE
        .lock()
        .map(|state| state.jobs.iter().any(|job| job.status == "pending"))
        .unwrap_or(false)
}

/// Legacy cloud queue rows were produced before shard progress / request ids
/// were persisted: their billing state is unknown, so they must never be
/// auto-resubmitted. Local jobs remain safe to auto-resume.
pub(crate) fn is_remote_job(job: &RetranscriptionJob) -> bool {
    job.provider.as_deref() == Some("remote")
        || job
            .model
            .as_deref()
            .map(|m| m.starts_with("qwen3-asr-remote"))
            .unwrap_or(false)
}

#[derive(Default, Debug, Clone, Copy)]
struct InitStats {
    restored_running: usize,
    awaiting_confirmation: usize,
    restored_cancellation: usize,
}

/// Normalize jobs loaded from disk before any worker is started.
/// - durable user-cancel intent always wins (never resurrected as pending)
/// - legacy (resume_version == 0) cloud rows go to awaiting_confirmation
/// - new-format running rows / legacy local running rows go back to pending
/// - `partial` rows stay partial (retry only via explicit command)
fn normalize_loaded_jobs(
    jobs: Vec<RetranscriptionJob>,
) -> (VecDeque<RetranscriptionJob>, InitStats, bool) {
    let mut loaded = VecDeque::new();
    let mut stats = InitStats::default();
    let mut changed = false;
    let now = now();
    for mut job in jobs {
        let before_status = job.status.clone();
        let before_pause = job.pause_reason.clone();
        let before_cancel = job.cancel_requested;
        let before_attempt = job.attempt_started;

        if job.cancel_requested {
            if matches!(job.status.as_str(), "pending" | "running") {
                job.status = "cancelled".to_string();
                job.error = None;
                job.pause_reason = None;
                job.result_status = Some("cancelled".to_string());
                stats.restored_cancellation += 1;
            }
            job.cancel_requested = false;
        }

        match job.status.as_str() {
            "running" => {
                // A row persisted as running implies dispatch intent — including
                // rows written by interim builds before `attempt_started`
                // existed. Missing checkpoints after this must not auto-restart.
                job.attempt_started = true;
                if job.resume_version == 0 && is_remote_job(&job) {
                    job.status = "awaiting_confirmation".to_string();
                    job.pause_reason = Some("legacy_unknown_billing".to_string());
                    job.result_status = Some("awaiting_confirmation".to_string());
                    stats.awaiting_confirmation += 1;
                } else {
                    // New-format cloud jobs have durable shard ids/results; a
                    // legacy/local job is safe to retry without billing risk.
                    job.status = "pending".to_string();
                    job.pause_reason = None;
                    stats.restored_running += 1;
                }
            }
            "pending" => {
                if job.resume_version == 0 && is_remote_job(&job) {
                    job.status = "awaiting_confirmation".to_string();
                    job.pause_reason = Some("legacy_unknown_billing".to_string());
                    job.result_status = Some("awaiting_confirmation".to_string());
                    stats.awaiting_confirmation += 1;
                } else {
                    job.pause_reason = None;
                }
            }
            "awaiting_confirmation" => {
                if job.pause_reason.is_none() {
                    job.pause_reason = Some("legacy_unknown_billing".to_string());
                }
            }
            "partial" => {
                job.pause_reason = None;
            }
            _ => {
                job.pause_reason = None;
                job.cancel_requested = false;
            }
        }

        if before_status != job.status
            || before_pause != job.pause_reason
            || before_cancel != job.cancel_requested
            || before_attempt != job.attempt_started
        {
            job.updated_at = now.clone();
            changed = true;
        }
        loaded.push_back(job);
    }
    (loaded, stats, changed)
}

/// P0-2 TTL consistency: before the worker may pick up a pending new-format
/// cloud job, ask `block_code` whether its checkpoint must not auto-resume
/// (stale age, unparsable/future timestamp, corrupt file). Such jobs are parked
/// as `awaiting_confirmation` WITHOUT touching the checkpoint file or its
/// completed shard results. Local jobs (and legacy rows already handled by
/// `normalize_loaded_jobs`) are untouched here.
fn park_blocked_cloud_checkpoints<F>(
    jobs: &mut VecDeque<RetranscriptionJob>,
    now: chrono::DateTime<chrono::Utc>,
    mut block_code: F,
) -> usize
where
    F: FnMut(&str, bool) -> Option<&'static str>,
{
    let mut parked = 0usize;
    for job in jobs.iter_mut() {
        if job.status != "pending" || job.resume_version == 0 || !is_remote_job(job) {
            continue;
        }
        let Some(code) = block_code(&job.id, job.attempt_started) else {
            continue;
        };
        job.status = "awaiting_confirmation".to_string();
        job.pause_reason = Some(code.to_string());
        job.result_status = Some("awaiting_confirmation".to_string());
        job.updated_at = now.to_rfc3339();
        parked += 1;
    }
    parked
}

/// Serializes init attempts (one init at a time; never two workers).
static INIT_LOCK: once_cell::sync::Lazy<Mutex<()>> = once_cell::sync::Lazy::new(|| Mutex::new(()));

fn set_queue_init_failed(reason: String) {
    if let Ok(mut state) = QUEUE.lock() {
        state.readiness = QueueReadiness::Failed(reason);
        state.worker_running = false;
        state.running_id = None;
        state.active_cancel_reason = None;
    }
}

/// Create/write/fsync/remove a probe file to prove the directory is writable.
fn probe_writable_dir(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {}", dir.display(), e))?;
    let probe = dir.join(format!(".vox-queue-write-probe-{}", Uuid::new_v4()));
    {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
            .map_err(|e| format!("write probe {}: {}", probe.display(), e))?;
        file.write_all(b"ok")
            .map_err(|e| format!("write probe {}: {}", probe.display(), e))?;
        file.sync_all()
            .map_err(|e| format!("sync probe {}: {}", probe.display(), e))?;
    }
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

/// Preserve an unparsable queue file by copying it to a timestamped backup.
/// The original file is never overwritten or deleted by this path.
fn preserve_corrupt_queue_file(path: &Path) -> Option<PathBuf> {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("retranscription_queue.json");
    let backup = path.with_file_name(format!(
        "{}.corrupt-{}.bak",
        file_name,
        chrono::Utc::now().format("%Y%m%dT%H%M%S%.3f")
    ));
    match std::fs::copy(path, &backup) {
        Ok(_) => Some(backup),
        Err(e) => {
            warn!(
                "Failed to preserve corrupt retranscription queue copy: {}",
                e
            );
            None
        }
    }
}

/// Queue-owned checkpoint cleanup. Only terminal/retired files are removed:
///   - `completed` jobs (crash happened after terminal persist, before cleanup)
///   - orphan checkpoint files whose job no longer exists in the queue
/// Checkpoints for pending/running/awaiting_confirmation/partial/failed/
/// cancelled jobs are retained (unresolved jobs must never be evicted by count).
fn cleanup_terminal_checkpoints(checkpoint_dir: &Path, jobs: &VecDeque<RetranscriptionJob>) {
    let completed_ids: Vec<String> = jobs
        .iter()
        .filter(|job| job.status == "completed")
        .map(|job| job.id.clone())
        .collect();
    for id in &completed_ids {
        let _ =
            crate::audio::retranscription::remove_retranscription_checkpoint(checkpoint_dir, id);
        crate::audio::retranscription::remove_recovery_sidecar_for_job(checkpoint_dir, id);
    }
    let known: HashSet<&str> = jobs.iter().map(|job| job.id.as_str()).collect();
    for checkpoint_id in
        crate::audio::retranscription::list_retranscription_checkpoint_ids(checkpoint_dir)
    {
        if !known.contains(checkpoint_id.as_str()) {
            let _ = crate::audio::retranscription::remove_retranscription_checkpoint(
                checkpoint_dir,
                &checkpoint_id,
            );
            let _ = crate::audio::retranscription::remove_recovery_sidecar_for_job(
                checkpoint_dir,
                &checkpoint_id,
            );
        }
    }
}

/// Load the persisted queue, validate it and mark the shared readiness gate
/// Ready. Idempotent: once Ready, later calls never replace in-memory jobs or
/// reset worker flags. Invalid JSON is quarantined (copy) and leaves the queue
/// Failed (all commands reject with `queue_not_ready: ...`).
pub fn init<R: Runtime>(app: &AppHandle<R>) {
    let Ok(_init_guard) = INIT_LOCK.lock() else {
        warn!("转写队列初始化锁不可用");
        return;
    };
    if let Ok(state) = QUEUE.lock() {
        if state.readiness == QueueReadiness::Ready {
            return;
        }
    }

    let Some(path) = queue_file(app) else {
        set_queue_init_failed("cannot resolve app data dir for the queue".to_string());
        emit_queue(app);
        return;
    };
    let parent = path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let checkpoint_dir = parent.join(crate::audio::retranscription::CHECKPOINT_DIR_NAME);

    let mut raw_jobs: Vec<RetranscriptionJob> = Vec::new();
    match std::fs::read_to_string(&path) {
        Ok(raw) => match serde_json::from_str::<Vec<RetranscriptionJob>>(&raw) {
            Ok(jobs) => raw_jobs = jobs,
            Err(e) => {
                let backup = preserve_corrupt_queue_file(&path);
                error!(
                    "转写队列文件解析失败（保留原文件，拒绝清空）: {} backup={:?}",
                    e, backup
                );
                set_queue_init_failed(format!(
                    "queue file is invalid JSON (original preserved, backup={:?})",
                    backup
                ));
                emit_queue(app);
                return;
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            set_queue_init_failed(format!("cannot read queue file: {e}"));
            emit_queue(app);
            return;
        }
    }

    // Directory readiness: create + actually write/sync a probe in both dirs.
    if let Err(e) = probe_writable_dir(&parent).and_then(|_| probe_writable_dir(&checkpoint_dir)) {
        error!("转写队列初始化目录校验失败: {}", e);
        set_queue_init_failed(format!("queue/checkpoint directory is not writable: {e}"));
        emit_queue(app);
        return;
    }

    let (mut loaded, mut stats, mut changed) = normalize_loaded_jobs(raw_jobs);
    let now = chrono::Utc::now();
    let parked = park_blocked_cloud_checkpoints(&mut loaded, now, |job_id, attempt_started| {
        crate::audio::retranscription::checkpoint_auto_resume_block(
            &checkpoint_dir,
            job_id,
            now,
            attempt_started,
        )
    });
    if parked > 0 {
        changed = true;
        stats.awaiting_confirmation += parked;
    }

    let loaded_count = loaded.len();
    let pending_count = loaded.iter().filter(|job| job.status == "pending").count();

    // Build the candidate state and durably persist normalization before Ready.
    let mut candidate = QueueState::default();
    candidate.jobs = loaded;
    candidate.queue_file = Some(path.clone());
    candidate.checkpoint_dir = Some(checkpoint_dir.clone());
    candidate.readiness = QueueReadiness::Ready;
    let need_write = changed || !path.exists();
    if need_write {
        if let Err(e) = write_queue_atomic(&path, &candidate.jobs) {
            error!("转写队列初始化写盘失败，暂不调度队列：{}", e);
            set_queue_init_failed(format!("initial queue snapshot write failed: {e}"));
            emit_queue(app);
            return;
        }
    }

    {
        let Ok(mut state) = QUEUE.lock() else {
            return;
        };
        if state.readiness == QueueReadiness::Ready {
            // Another init completed concurrently; never overwrite its state.
            return;
        }
        *state = candidate;
    }

    info!(
        "转写队列初始化：loaded={} pending={} resumed_running={} awaiting_confirmation={} restored_cancel={}",
        loaded_count,
        pending_count,
        stats.restored_running,
        stats.awaiting_confirmation,
        stats.restored_cancellation
    );
    if let Ok(state) = QUEUE.lock() {
        cleanup_terminal_checkpoints(&checkpoint_dir, &state.jobs);
    }
    emit_queue(app);
    if has_pending() {
        ensure_worker(app);
    }
}

fn build_pending_job(request: RetranscriptionRequest) -> RetranscriptionJob {
    let source = request
        .source
        .clone()
        .unwrap_or_else(|| "manual".to_string());
    let (account_binding, service_binding) =
        crate::audio::retranscription::capture_job_bindings_for_request(
            request.language.as_deref(),
            request.model.as_deref(),
            request.provider.as_deref(),
        );
    let timestamp = now();
    RetranscriptionJob {
        id: Uuid::new_v4().to_string(),
        recording_id: request.recording_id,
        folder_path: request.folder_path,
        language: request.language,
        model: request.model,
        provider: request.provider,
        estimated_rtf: request.estimated_rtf,
        source,
        status: "pending".to_string(),
        error: None,
        pause_reason: None,
        resume_version: crate::audio::retranscription::RETRANSCRIPTION_RESUME_VERSION,
        resume_epoch: 0,
        cancel_requested: false,
        failed_chunks: Vec::new(),
        missing_ranges: Vec::new(),
        partial_result_path: None,
        result_status: None,
        redo_scope: None,
        result_id: None,
        attempt_started: false,
        account_binding,
        service_binding,
        created_at: timestamp.clone(),
        updated_at: timestamp,
    }
}

fn prune_terminal_jobs(state: &mut QueueState) {
    // Keep the persisted queue bounded; completed/failed history is only
    // for UI feedback, not an audit log.
    while state.jobs.len() > 200 {
        let Some(index) = state.jobs.iter().position(|job| {
            matches!(job.status.as_str(), "completed" | "failed" | "cancelled")
                && !is_unresolved_job(job)
        }) else {
            break;
        };
        state.jobs.remove(index);
    }
}

/// Insert requests while holding the state lock. Kept separate from Tauri so
/// deduplication and insertion order can be tested without an AppHandle.
/// Batch/auto callers keep best-effort skip semantics (never Err on skips).
fn enqueue_into_state(
    state: &mut QueueState,
    requests: Vec<RetranscriptionRequest>,
) -> QueueEnqueueResult {
    let requested = requests.len();
    let mut skip_reasons = std::collections::BTreeMap::new();
    let mut job_ids = Vec::new();
    for request in requests {
        let source = request
            .source
            .clone()
            .unwrap_or_else(|| "manual".to_string());
        if is_recording_isolated(&request.recording_id, Some(&request.folder_path)) {
            info!(
                "转写队列入队跳过：recording={} source={} reason=recording_isolated",
                request.recording_id, source
            );
            *skip_reasons.entry("recording_isolated".to_owned()).or_default() += 1;
            continue;
        }
        let already_active = state
            .jobs
            .iter()
            .any(|job| job.recording_id == request.recording_id && is_unresolved_job(job));
        if already_active {
            info!(
                "转写队列入队去重：recording={} source={} reason=already_unresolved_job",
                request.recording_id, source
            );
            *skip_reasons.entry("recording_busy".to_owned()).or_default() += 1;
            continue;
        }
        if state.archive_claims.contains(&request.recording_id) {
            info!(
                "转写队列入队跳过：recording={} source={} reason=recording_claimed_for_archive",
                request.recording_id, source
            );
            *skip_reasons.entry("recording_claimed".to_owned()).or_default() += 1;
            continue;
        }
        let job = build_pending_job(request);
        job_ids.push(job.id.clone());
        state.jobs.push_back(job);
    }
    prune_terminal_jobs(state);
    QueueEnqueueResult {
        enqueued: job_ids.len(),
        skipped: requested.saturating_sub(job_ids.len()),
        job_ids,
        skip_reasons,
    }
}

fn enqueue_detailed<R: Runtime>(
    app: &AppHandle<R>,
    requests: Vec<RetranscriptionRequest>,
    fallback_source: &str,
) -> Result<QueueEnqueueResult, String> {
    let requested = requests.len();
    let source = requests
        .first()
        .and_then(|request| request.source.as_deref())
        .unwrap_or(fallback_source)
        .to_string();
    // Readiness + durable write are both mandatory: a failed write leaves the
    // in-memory queue unchanged and returns Err (no task is accepted).
    let result = mutate_and_persist(|state| Ok(enqueue_into_state(state, requests)))?;
    info!(
        "转写队列入队：source={} requested={} enqueued={} deduplicated={}",
        source, requested, result.enqueued, result.skipped
    );
    emit_queue(app);
    if !result.job_ids.is_empty() {
        ensure_worker(app);
    }
    Ok(result)
}

/// Add jobs (deduplicating unresolved recordings/claims) and start the worker.
pub fn enqueue<R: Runtime>(
    app: &AppHandle<R>,
    requests: Vec<RetranscriptionRequest>,
) -> Result<Vec<String>, String> {
    enqueue_detailed(app, requests, "manual").map(|result| result.job_ids)
}

fn single_enqueue_readiness(readiness: &QueueReadiness) -> Result<(), String> {
    match readiness {
        QueueReadiness::Ready => Ok(()),
        QueueReadiness::Uninitialized => Err("queue_not_ready".to_string()),
        QueueReadiness::Failed(reason) => {
            warn!(
                "单条入队拒绝：队列初始化失败 reason_len={}",
                reason.len()
            );
            Err("queue_failed".to_string())
        }
    }
}

/// Pure single-item state transition (called with QUEUE + ISOLATION held by the
/// durable wrapper, or local instances in tests). Never skips silently: either
/// returns a fresh real job id or one of the stable machine codes.
fn enqueue_single_into_state(
    state: &mut QueueState,
    request: RetranscriptionRequest,
    isolation: &IsolationRegistry,
) -> Result<String, String> {
    single_enqueue_readiness(&state.readiness)?;
    if request.recording_id.trim().is_empty() {
        return Err("recording_id_empty".to_string());
    }
    let isolated_by_id_or_folder =
        isolation_contains(isolation, &request.recording_id, Some(&request.folder_path));
    // Also check folder paths already recorded on jobs of this recording so a
    // folder-only isolation still matches when the caller passed an alias path.
    let isolated_by_job_folder = state
        .jobs
        .iter()
        .any(|job| job.recording_id == request.recording_id && job_is_isolated_in(isolation, job));
    if isolated_by_id_or_folder || isolated_by_job_folder {
        return Err("recording_isolated".to_string());
    }
    if state
        .jobs
        .iter()
        .any(|job| job.recording_id == request.recording_id && is_unresolved_job(job))
    {
        return Err("recording_busy".to_string());
    }
    if state.archive_claims.contains(&request.recording_id) {
        return Err("recording_claimed".to_string());
    }
    let job = build_pending_job(request);
    let job_id = job.id.clone();
    state.jobs.push_back(job);
    prune_terminal_jobs(state);
    debug_assert!(!job_id.is_empty());
    Ok(job_id)
}

/// Durable part of single enqueue (PERSIST -> QUEUE -> ISOLATION). State is
/// only swapped into memory after `write_queue_atomic` succeeds, so a failed
/// write never leaves a phantom in-memory job or returns a fake job id.
fn enqueue_single_durable(request: RetranscriptionRequest) -> Result<String, String> {
    let _persist_guard = PERSIST_LOCK
        .lock()
        .map_err(|_| "queue_failed".to_string())?;
    let mut state = QUEUE.lock().map_err(|_| "queue_failed".to_string())?;
    single_enqueue_readiness(&state.readiness)?;
    let path = state
        .queue_file
        .clone()
        .ok_or_else(|| "queue_not_ready".to_string())?;
    let mut candidate = state.clone();
    let job_id = {
        let isolation = isolation_guard();
        enqueue_single_into_state(&mut candidate, request, &isolation)?
    };
    write_queue_atomic(&path, &candidate.jobs).map_err(|e| {
        warn!(
            "单条入队持久化失败，未接受任务: error_category=queue_persist_failed reason_len={}",
            e.len()
        );
        "queue_failed".to_string()
    })?;
    *state = candidate;
    Ok(job_id)
}

/// Single-recording enqueue: atomically returns a real persisted `job_id` or a
/// stable error code (`recording_isolated`, `recording_busy`,
/// `recording_claimed`, `queue_not_ready`, `queue_failed`). Batch/auto APIs
/// (`enqueue`, `enqueue_*` commands) intentionally keep their existing shape.
pub fn enqueue_single<R: Runtime>(
    app: &AppHandle<R>,
    request: RetranscriptionRequest,
) -> Result<String, String> {
    let job_id = enqueue_single_durable(request)?;
    emit_queue(app);
    ensure_worker(app);
    Ok(job_id)
}

fn ensure_worker<R: Runtime>(app: &AppHandle<R>) {
    {
        let Ok(mut state) = QUEUE.lock() else {
            return;
        };
        if state.readiness != QueueReadiness::Ready {
            // Never start a worker before init has durably made the queue ready.
            return;
        }
        if state.worker_running {
            return;
        }
        state.worker_running = true;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        worker_loop(app).await;
    });
}

/// Mark a recording-driven cancellation without overwriting an explicit user
/// cancellation. Returns true only for the initial pause request.
fn request_recording_pause(state: &mut QueueState, job_id: &str) -> bool {
    if state.active_cancel_reason == Some(CancellationReason::User) {
        return false;
    }
    let is_running = state
        .jobs
        .iter()
        .any(|job| job.id == job_id && job.status == "running");
    if !is_running {
        return false;
    }
    let first_request = state.active_cancel_reason != Some(CancellationReason::Recording);
    state.active_cancel_reason = Some(CancellationReason::Recording);
    if let Some(job) = state.jobs.iter_mut().find(|job| job.id == job_id) {
        job.pause_reason = Some("recording".to_string());
        job.updated_at = now();
    }
    first_request
}

/// Apply a finished future to the queue. A cancellation caused by recording is
/// a pause, not a terminal job state; the entry stays at its original position.
fn finish_running_job(
    state: &mut QueueState,
    job_id: &str,
    completion: JobCompletion,
) -> Option<String> {
    let reason = state.active_cancel_reason.take();
    let final_status = if let Some(job) = state.jobs.iter_mut().find(|job| job.id == job_id) {
        // The durable cancel intent has been honoured (or the job simply ended).
        job.cancel_requested = false;
        job.redo_scope = None;
        job.result_id = None;
        if reason == Some(CancellationReason::User) {
            // Once explicit cancellation is accepted it is authoritative, even
            // if the already-running future happens to return Ok or a late error.
            job.status = "cancelled".to_string();
            job.error = None;
            job.pause_reason = None;
            job.result_status = Some("cancelled".to_string());
        } else {
            let completion = match completion {
                JobCompletion::Cancelled if reason == Some(CancellationReason::Isolation) || job_is_isolated(job) => JobCompletion::Isolated,
                other => other,
            };
            match completion {
                JobCompletion::Success => {
                    job.status = "completed".to_string();
                    job.error = None;
                    job.pause_reason = None;
                    job.failed_chunks.clear();
                    job.missing_ranges.clear();
                    job.partial_result_path = None;
                    job.result_status = Some("complete".to_string());
                }
                JobCompletion::Partial {
                    failed_chunks,
                    missing_ranges,
                    partial_result_path,
                } => {
                    job.status = "partial".to_string();
                    job.error = None;
                    job.pause_reason = None;
                    job.failed_chunks = failed_chunks;
                    job.missing_ranges = missing_ranges;
                    // A sidecar under `partial_recovery/` is a pending local
                    // rewrite (recoverable); a canonical display partial file
                    // (e.g. transcripts_offline.partial.json) is NOT locally
                    // recoverable and stays result_status="partial".
                    let is_pending_recovery = partial_result_path
                        .as_deref()
                        .map(is_recovery_sidecar_path)
                        .unwrap_or(false);
                    job.partial_result_path = partial_result_path;
                    job.result_status = Some(if is_pending_recovery {
                        "recoverable".to_string()
                    } else {
                        "partial".to_string()
                    });
                }
                JobCompletion::Cancelled if reason == Some(CancellationReason::Recording) => {
                    job.status = "pending".to_string();
                    job.error = None;
                    job.pause_reason = Some("recording".to_string());
                    job.result_status = None;
                }
                JobCompletion::Isolated => {
                    // Became isolated before committing outputs: leave the job
                    // pending for after staged recovery, never cancelled/failed.
                    job.status = "pending".to_string();
                    job.error = None;
                    job.pause_reason = Some("recording_isolated".to_string());
                    job.result_status = None;
                }
                JobCompletion::Cancelled => {
                    job.status = "cancelled".to_string();
                    job.error = None;
                    job.pause_reason = None;
                    job.result_status = Some("cancelled".to_string());
                }
                JobCompletion::AwaitingConfirmation(code) => {
                    job.status = "awaiting_confirmation".to_string();
                    job.error = None;
                    job.pause_reason = Some(code);
                    job.failed_chunks.clear();
                    job.missing_ranges.clear();
                    job.partial_result_path = None;
                    job.result_status = Some("awaiting_confirmation".to_string());
                }
                JobCompletion::RecoverableOutput(sidecar_path) => {
                    job.status = "failed".to_string();
                    job.error = None;
                    job.pause_reason = None;
                    job.failed_chunks.clear();
                    job.missing_ranges.clear();
                    job.partial_result_path = Some(sidecar_path);
                    job.result_status = Some("recoverable".to_string());
                }
                JobCompletion::Failed(error) => {
                    job.status = "failed".to_string();
                    job.error = Some(error);
                    job.pause_reason = None;
                    job.result_status = Some("failed".to_string());
                }
            }
        }
        job.updated_at = now();
        Some(job.status.clone())
    } else {
        None
    };
    state.running_id = None;
    final_status
}

/// Check recording state before the first ASR poll and between subsequent
/// polls. In particular, this closes the wider emit/persist window: recording
/// can request cancellation before decode/VAD work begins.
async fn pause_running_job_for_recording<R: Runtime>(app: &AppHandle<R>, job: &RetranscriptionJob) {
    let recording = crate::audio::recording_commands::is_recording().await;
    if set_recording_paused(recording) {
        if recording {
            info!(
                "转写队列暂停：reason=recording_started_during_job recording={}",
                job.recording_id
            );
        } else {
            info!(
                "转写队列恢复等待：reason=recording_stopped recording={}",
                job.recording_id
            );
        }
        emit_queue(app);
    }
    if !recording {
        return;
    }
    let should_cancel = QUEUE
        .lock()
        .map(|mut state| request_recording_pause(&mut state, &job.id))
        .unwrap_or(false);
    if should_cancel {
        info!(
            "转写队列请求暂停当前任务：recording={} reason=recording",
            job.recording_id
        );
        // Scoped to this job: a late signal can never cancel a newly promoted
        // job whose id differs.
        crate::audio::retranscription::cancel_retranscription_for_job(&job.id);
        let _ = app.emit(
            "retranscription-recording-paused",
            serde_json::json!({ "meeting_id": job.recording_id.clone() }),
        );
        emit_queue(app);
    }
}

/// The updater session may temporarily block all background transcription
/// work. Jobs stay queued and the worker task stays alive (polls again).
fn updater_blocks_work() -> bool {
    crate::app_lifecycle::update_session_blocks_background_work()
}

/// Durably promote the first pending job to running (attempt_started marker +
/// running status in the SAME snapshot). Returns None when no pending job. On a
/// persist error the in-memory state is unchanged (nothing is dispatched).
fn promote_next_pending_job() -> Result<Option<(RetranscriptionJob, PathBuf, bool)>, String> {
    mutate_and_persist(|state| {
        let index = {
            let iso = isolation_guard();
            state.jobs.iter().position(|job| {
                job.status == "pending"
                    && !job_is_isolated_in(&iso, job)
                    && !state.archive_claims.contains(&job.recording_id)
            })
        };
        let Some(index) = index else {
            // Keep `worker_running = true` until `stop_worker_if_idle` re-checks
            // runnable jobs atomically with clearing the flag (no missed kick).
            return Ok(None);
        };
        let job_id = state.jobs[index].id.clone();
        // Whether an ATTEMPT existed before THIS claim. The queue still writes
        // attempt_started=true now for crash safety, but the executor must use
        // this prior value to allow a brand-new/confirmed job to create its
        // first checkpoint (otherwise confirm loops forever on checkpoint_missing).
        let had_prior_attempt = state.jobs[index].attempt_started;
        let timestamp = now();
        {
            let job = &mut state.jobs[index];
            job.status = "running".to_string();
            // Persisted dispatch intent: before any checkpoint creation or
            // network access. Crash after this write => missing checkpoint parks
            // as checkpoint_missing instead of auto-creating new ids.
            job.attempt_started = true;
            job.pause_reason = None;
            job.updated_at = timestamp;
        }
        state.running_id = Some(job_id);
        state.active_cancel_reason = None;
        let checkpoint_root = state
            .checkpoint_dir
            .clone()
            .ok_or_else(|| queue_not_ready("checkpoint directory is not configured"))?;
        let snapshot = state.jobs[index].clone();
        Ok(Some((snapshot, checkpoint_root, had_prior_attempt)))
    })
}

/// Pure helper: undo a pre-dispatch promotion whose recording became isolated
/// (or archive-claimed) before the executor started. Restores `attempt_started`
/// so a brand-new job is not misclassified as `checkpoint_missing` on restart.
fn requeue_promoted_job_in_state(
    state: &mut QueueState,
    job_id: &str,
    prior_attempt_started: bool,
) -> bool {
    let mut changed = false;
    for job in state.jobs.iter_mut().filter(|j| j.id == job_id) {
        if job.status != "running" {
            continue;
        }
        if job.cancel_requested {
            job.status = "cancelled".to_string();
            job.cancel_requested = false;
            job.pause_reason = None;
            job.result_status = Some("cancelled".to_string());
        } else {
            job.status = "pending".to_string();
            job.attempt_started = prior_attempt_started;
            job.pause_reason = None;
            job.updated_at = now();
        }
        changed = true;
    }
    if state.running_id.as_deref() == Some(job_id) {
        state.running_id = None;
    }
    state.active_cancel_reason = None;
    changed
}

async fn requeue_promoted_job_durable(job_id: &str, prior_attempt_started: bool) {
    loop {
        let result = mutate_and_persist(|state| {
            Ok(requeue_promoted_job_in_state(
                state,
                job_id,
                prior_attempt_started,
            ))
        });
        match result {
            Ok(_) => break,
            Err(e) => {
                warn!(
                    "隔离任务回退 pending 写盘失败，重试且不调度: error_category=queue_persist_failed reason_len={}",
                    e.len()
                );
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
}

/// Atomically decide whether the worker may exit. `worker_running` remains true
/// while checking under QUEUE, so a concurrent `kick_retranscription_worker`
/// either sees a live worker that re-checks runnable jobs or spawns a new one.
fn stop_worker_if_idle() -> bool {
    let Ok(mut state) = QUEUE.lock() else {
        return true;
    };
    let has_runnable = {
        let iso = isolation_guard();
        state.jobs.iter().any(|job| {
            job.status == "pending"
                && !job_is_isolated_in(&iso, job)
                && !state.archive_claims.contains(&job.recording_id)
        })
    };
    if has_runnable {
        false
    } else {
        state.worker_running = false;
        true
    }
}

/// Pause the running job back to pending when its recording/folder just became
/// isolated by staged recovery. User cancellation always takes precedence.
fn pause_running_job_for_isolation<R: Runtime>(app: &AppHandle<R>, job: &RetranscriptionJob) {
    if !is_recording_isolated(&job.recording_id, Some(&job.folder_path)) {
        return;
    }
    let should_cancel = QUEUE
        .lock()
        .map(|mut state| {
            if state.active_cancel_reason == Some(CancellationReason::User) {
                return false;
            }
            let is_running = state
                .jobs
                .iter()
                .any(|j| j.id == job.id && j.status == "running");
            if !is_running {
                return false;
            }
            let first_request = state.active_cancel_reason != Some(CancellationReason::Isolation);
            state.active_cancel_reason = Some(CancellationReason::Isolation);
            first_request
        })
        .unwrap_or(false);
    if should_cancel {
        info!(
            "转写队列请求暂停当前隔离任务：recording={} reason=recording_isolated",
            job.recording_id
        );
        crate::audio::retranscription::cancel_retranscription_for_job(&job.id);
        emit_queue(app);
    }
}

/// Persist the finish/pause transition. We do NOT emit terminal events nor
/// dispatch another job until this succeeds; a transient write failure simply
/// retries (candidate state is discarded on failure, so state is unchanged).
async fn persist_finish_with_retry(job_id: &str, completion: JobCompletion) -> Option<String> {
    loop {
        match mutate_and_persist(|state| Ok(finish_running_job(state, job_id, completion.clone())))
        {
            Ok(status) => return status,
            Err(e) => {
                warn!(
                    "转写队列终态写盘失败，暂不发送终态事件/不调度下一任务: job={} error_category=queue_persist_failed reason_len={}",
                    job_id,
                    e.len()
                );
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
}

async fn worker_loop<R: Runtime>(app: AppHandle<R>) {
    loop {
        if !is_queue_ready() {
            // The readiness gate is shared with all commands. A worker never
            // starts before init; if readiness is lost, never dispatch.
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        if updater_blocks_work() {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        // Never compete with a live recording for the ASR engine/CPU. This also
        // covers the boundary before the next pending job is promoted.
        let recording = crate::audio::recording_commands::is_recording().await;
        if set_recording_paused(recording) {
            if recording {
                info!("转写队列暂停：reason=recording_started");
            } else {
                info!("转写队列恢复：reason=recording_stopped");
            }
            emit_queue(&app);
        }
        if recording {
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        }

        // Durable promotion (running + attempt_started written before dispatch).
        let promoted = match promote_next_pending_job() {
            Ok(Some(value)) => value,
            Ok(None) => {
                if stop_worker_if_idle() {
                    break;
                }
                continue;
            }
            Err(e) => {
                warn!("转写队列取任务写盘失败，暂不调度: error_category=queue_persist_failed");
                let _ = e;
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
        };
        let (job, checkpoint_root, prior_attempt_started) = promoted;
        // Re-check isolation AFTER promotion and BEFORE scoping cancel flags or
        // emitting attempt-started: an isolated job is never dispatched and is
        // durably restored to pending (preserving prior attempt_started).
        if is_recording_isolated(&job.recording_id, Some(&job.folder_path)) {
            info!(
                "转写队列任务提升后被隔离，回退 pending 且不执行：recording={}",
                job.recording_id
            );
            requeue_promoted_job_durable(&job.id, prior_attempt_started).await;
            emit_queue(&app);
            continue;
        }
        // Scope the cancel flag AFTER the durable promotion snapshot. A cancel
        // that raced into the candidate state is handled just below before any
        // dispatch happens.
        crate::audio::retranscription::prepare_retranscription_for_job(&job.id);
        emit_queue(&app);

        let cancel_after_promotion = QUEUE
            .lock()
            .map(|state| {
                state
                    .jobs
                    .iter()
                    .find(|j| j.id == job.id)
                    .map(|j| j.cancel_requested)
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        if cancel_after_promotion {
            let final_status = persist_finish_with_retry(&job.id, JobCompletion::Cancelled).await;
            let cancelled: Result<
                crate::audio::retranscription::RetranscriptionResult,
                anyhow::Error,
            > = Err(anyhow::anyhow!(
                crate::audio::retranscription::CANCELLED_SENTINEL
            ));
            emit_terminal_event(&app, &job.recording_id, final_status.as_deref(), &cancelled);
            emit_queue(&app);
            continue;
        }

        if updater_blocks_work() {
            // Blocked before dispatch: put the job back to pending without
            // starting transcription (paid or local). The worker stays alive.
            // If the revert write fails, keep retrying (never dispatch).
            loop {
                let reverted = mutate_and_persist(|state| {
                    if let Some(current) = state.jobs.iter_mut().find(|j| j.id == job.id) {
                        if current.status == "running" {
                            if current.cancel_requested {
                                current.status = "cancelled".to_string();
                                current.cancel_requested = false;
                                current.result_status = Some("cancelled".to_string());
                            } else {
                                current.status = "pending".to_string();
                            }
                            current.updated_at = now();
                        }
                    }
                    state.running_id = None;
                    state.active_cancel_reason = None;
                    Ok(())
                });
                match reverted {
                    Ok(()) => break,
                    Err(e) => {
                        warn!(
                            "转写队列回退 pending 写盘失败，暂不调度: error_category=queue_persist_failed"
                        );
                        let _ = e;
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                }
            }
            emit_queue(&app);
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        let _ = app.emit(
            "retranscription-attempt-started",
            serde_json::json!({ "meeting_id": job.recording_id.clone() }),
        );

        info!(
            "▶️ 转写队列开始：recording={} source={} model={:?}",
            job.recording_id, job.source, job.model
        );
        let retranscription = crate::audio::retranscription::start_retranscription(
            app.clone(),
            job.recording_id.clone(),
            job.folder_path.clone(),
            job.language.clone(),
            job.model.clone(),
            job.provider.clone(),
            job.estimated_rtf,
            crate::audio::retranscription::RetranscriptionRunContext {
                job_id: job.id.clone(),
                checkpoint_root: checkpoint_root.clone(),
                resume_epoch: job.resume_epoch,
                prior_attempt_started,
                account_binding: job.account_binding.clone(),
                service_binding: job.service_binding.clone(),
            },
        );
        tokio::pin!(retranscription);
        // Recording may have started while the running snapshot was emitted or
        // persisted. Check once more before the future's first poll.
        pause_running_job_for_isolation(&app, &job);
        pause_running_job_for_recording(&app, &job).await;
        let result = loop {
            tokio::select! {
                biased;
                result = &mut retranscription => break result,
                _ = tokio::time::sleep(Duration::from_millis(250)) => {
                    pause_running_job_for_isolation(&app, &job);
                    pause_running_job_for_recording(&app, &job).await;
                }
            }
        };

        let completion = classify_completion(&result);
        let completion_for_scope = completion.clone();
        let final_status = persist_finish_with_retry(&job.id, completion).await;
        if matches!(
            &completion_for_scope,
            JobCompletion::AwaitingConfirmation(code) if code == "result_expired"
        ) {
            let scope = crate::audio::retranscription::evaluate_result_expired_reuse_scope(
                &job,
                &checkpoint_root,
            );
            if let Err(e) = set_result_expired_redo_scope(&job.id, &scope) {
                warn!(
                    "result_expired redo_scope 持久化失败（确认时会重新评估）: {}",
                    e
                );
            }
            emit_queue(&app);
        }
        // Only NOW (terminal status durably persisted) may terminal events fire
        // and the checkpoint be retired.
        emit_terminal_event(&app, &job.recording_id, final_status.as_deref(), &result);
        emit_queue(&app);
        // Queue owns cleanup only AFTER the terminal state is durably persisted.
        let (terminal_job_status, terminal_result_status) = QUEUE
            .lock()
            .ok()
            .and_then(|state| {
                state
                    .jobs
                    .iter()
                    .find(|j| j.id == job.id)
                    .map(|j| (j.status.clone(), j.result_status.clone()))
            })
            .unwrap_or((final_status.clone().unwrap_or_default(), None));
        if terminal_job_status == "completed" {
            if let Err(e) = crate::audio::retranscription::remove_retranscription_checkpoint(
                &checkpoint_root,
                &job.id,
            ) {
                warn!(
                    "Failed to retire retranscription checkpoint after durable completion: {}",
                    e
                );
            }
        }
        // A canonical display-only partial (or completed) result no longer
        // needs a recovery sidecar. A `result_status=="recoverable"` partial
        // (pending local rewrite) MUST keep both sidecar and checkpoint.
        let retire_sidecar = terminal_job_status == "completed"
            || (terminal_job_status == "partial"
                && terminal_result_status.as_deref() != Some("recoverable"));
        if retire_sidecar {
            crate::audio::retranscription::remove_recovery_sidecar_for_job(
                &checkpoint_root,
                &job.id,
            );
        }

        match final_status.as_deref() {
            Some("pending") => info!(
                "⏸️ 转写队列任务已恢复为等待：recording={} reason=recording",
                job.recording_id
            ),
            Some("cancelled") => info!("转写队列任务已取消：{}", job.recording_id),
            Some("completed") => info!("✅ 转写队列完成：{}", job.recording_id),
            Some("partial") => info!(
                "⚠️ 转写队列部分完成（仅缺失分片可重试）：recording={} failed_chunks={}",
                job.recording_id,
                job.failed_chunks.len()
            ),
            Some("awaiting_confirmation") => info!(
                "⏸️ 转写队列等待用户确认：recording={} reason={}",
                job.recording_id,
                job.pause_reason.as_deref().unwrap_or("unknown")
            ),
            _ => match &result {
                Ok(_) => warn!("转写队列任务状态丢失：{}", job.recording_id),
                Err(e) => warn!(
                    "⚠️ 转写队列任务失败：{} category={}",
                    job.recording_id,
                    crate::audio::retranscription::error_category(e)
                ),
            },
        }
    }
}

/// Map a run result to the queue's completion state. Keep this a pure helper
/// so the distinction between success / partial / failure / cancel / await
/// confirmation is unit-testable.
fn classify_completion(
    result: &Result<crate::audio::retranscription::RetranscriptionResult, anyhow::Error>,
) -> JobCompletion {
    match result {
        Ok(res) if res.partial => JobCompletion::Partial {
            failed_chunks: res.failed_chunks.clone(),
            missing_ranges: res.missing_ranges.clone(),
            partial_result_path: res.partial_result_path.clone(),
        },
        Ok(_) => JobCompletion::Success,
        Err(e) if crate::audio::retranscription::is_cancelled_error(e) => JobCompletion::Cancelled,
        Err(e) if e.to_string().starts_with("recording_isolated") => JobCompletion::Isolated,
        Err(e) => {
            if let Some(code) = crate::audio::retranscription::resume_block_reason(e) {
                JobCompletion::AwaitingConfirmation(code.to_string())
            } else if let Some(sidecar_path) =
                crate::audio::retranscription::recoverable_output_path(e)
            {
                JobCompletion::RecoverableOutput(sidecar_path)
            } else {
                JobCompletion::Failed(e.to_string())
            }
        }
    }
}

#[derive(Debug, Default, Clone)]
struct CancellationOutcome {
    /// Job id whose in-flight future must be signalled after the durable write.
    cancel_running_job_id: Option<String>,
    /// Recording ids of pending jobs that were durably marked cancelled.
    cancelled_pending: Vec<String>,
}

/// Apply an explicit user cancellation to the (candidate) queue state. This
/// deliberately overrides a previous recording pause so a late return can never
/// put a user-cancelled job back into pending. The caller must make this state
/// durable *before* signalling the executor.
fn apply_user_cancellation(
    state: &mut QueueState,
    job_id: Option<&str>,
) -> Result<CancellationOutcome, String> {
    let targets: Vec<usize> = state
        .jobs
        .iter()
        .enumerate()
        .filter(|(_, job)| match job_id {
            Some(id) => job.id == id,
            None => {
                is_unresolved_job(job)
                    && !has_pending_recovery(job)
                    && !state.archive_claims.contains(&job.recording_id)
            }
        })
        .map(|(index, _)| index)
        .collect();
    if targets.is_empty() {
        return Err("No matching pending/running job".to_string());
    }
    let mut outcome = CancellationOutcome::default();
    for index in targets {
        let job = &mut state.jobs[index];
        if state.archive_claims.contains(&job.recording_id) {
            return Err(format!("recording_claimed:{}", job.recording_id));
        }
        if has_pending_recovery(job) {
            return Err("recovery_requires_explicit_abandon".to_string());
        }
        let status = job.status.clone();
        let cancellable_nonrunning = matches!(
            status.as_str(),
            "pending" | "awaiting_confirmation" | "partial"
        );
        if cancellable_nonrunning {
            // Awaiting and ordinary partial jobs can be dismissed by the
            // user; this is a durable terminal cancelled state (checkpoint is
            // retained, never auto-resumed).
            job.status = "cancelled".to_string();
            job.error = None;
            job.pause_reason = None;
            job.cancel_requested = false;
            job.result_status = Some("cancelled".to_string());
            job.updated_at = now();
            outcome.cancelled_pending.push(job.recording_id.clone());
        } else if status == "running" {
            // Persist the intent on the job row (survives a hard exit and is
            // restored as cancelled by `normalize_loaded_jobs`). The status
            // becomes terminal when the running future returns.
            job.cancel_requested = true;
            job.pause_reason = None;
            job.updated_at = now();
            outcome.cancel_running_job_id = Some(job.id.clone());
        }
    }
    if outcome.cancel_running_job_id.is_some() {
        state.active_cancel_reason = Some(CancellationReason::User);
    }
    Ok(outcome)
}

/// Backwards-compatible bool wrapper used by older tests: true means a running
/// future still has to be cancelled.
#[cfg_attr(not(test), allow(dead_code))]
fn request_user_cancellation(state: &mut QueueState, job_id: Option<&str>) -> Result<bool, String> {
    apply_user_cancellation(state, job_id).map(|outcome| outcome.cancel_running_job_id.is_some())
}

fn mark_cancelled<R: Runtime>(app: &AppHandle<R>, job_id: Option<&str>) -> Result<(), String> {
    // Acceptance == durable write succeeded. `mutate_and_persist` only swaps the
    // in-memory state after fsync+rename succeeded, so a failed write leaves the
    // queue untouched and this call returns Err (nothing was signalled/emitted).
    let outcome =
        mutate_and_persist(|state| apply_user_cancellation(state, job_id)).map_err(|e| {
            if e == "No matching pending/running job" {
                e
            } else {
                format!("取消未生效：无法可靠保存取消意图 ({e})")
            }
        })?;

    // Durable now: signal only the exact job captured in the state snapshot.
    // A late signal after the next job was promoted is ignored by the scope in
    // retranscription.rs (`cancel_retranscription_for_job`).
    if let Some(running_job_id) = &outcome.cancel_running_job_id {
        crate::audio::retranscription::cancel_retranscription_for_job(running_job_id);
    }

    // A pending job has no ASR future left to emit an event (notably after a
    // recording pause). A single-job cancel keeps the existing event contract.
    // cancel_all emits one batch event instead of N conclude/toast triggers.
    if job_id.is_some() {
        for meeting_id in &outcome.cancelled_pending {
            let _ = app.emit(
                "retranscription-cancelled",
                serde_json::json!({ "meeting_id": meeting_id }),
            );
        }
    } else if !outcome.cancelled_pending.is_empty() {
        let _ = app.emit(
            "retranscription-queue-cancelled",
            serde_json::json!({ "meeting_ids": outcome.cancelled_pending }),
        );
    }
    emit_queue(app);
    Ok(())
}

pub fn cancel_job<R: Runtime>(app: &AppHandle<R>, job_id: &str) -> Result<(), String> {
    mark_cancelled(app, Some(job_id))
}

fn active_job_id_for_recording(state: &QueueState, recording_id: &str) -> Option<String> {
    state
        .jobs
        .iter()
        .find(|job| job.recording_id == recording_id && is_unresolved_job(job))
        .map(|job| job.id.clone())
}

/// Cancel the active queue entry for one recording, rather than whichever job
/// happens to be running globally. Enqueue dedup guarantees at most one match.
pub fn cancel_recording<R: Runtime>(app: &AppHandle<R>, recording_id: &str) -> Result<(), String> {
    let job_id = {
        let state = QUEUE
            .lock()
            .map_err(|_| "queue lock poisoned".to_string())?;
        ensure_queue_ready(&state)?;
        active_job_id_for_recording(&state, recording_id)
    };
    match job_id {
        Some(id) => cancel_job(app, &id),
        None => Err(format!(
            "No pending/running retranscription for recording {}",
            recording_id
        )),
    }
}

pub fn cancel_all<R: Runtime>(app: &AppHandle<R>) -> Result<(), String> {
    mark_cancelled(app, None)
}

pub fn cancel_current<R: Runtime>(app: &AppHandle<R>) -> Result<(), String> {
    let current_id = {
        let state = QUEUE
            .lock()
            .map_err(|_| "queue lock poisoned".to_string())?;
        ensure_queue_ready(&state)?;
        state.running_id.clone().or_else(|| {
            state
                .jobs
                .iter()
                .find(|job| {
                    is_unresolved_job(job)
                        && !has_pending_recovery(job)
                        && !state.archive_claims.contains(&job.recording_id)
                })
                .map(|job| job.id.clone())
        })
    };
    match current_id {
        Some(id) => cancel_job(app, &id),
        None => Err("No retranscription in progress".to_string()),
    }
}

/// P0-2 / fourth-round result_expired mixed reuse:
/// explicit confirmation turns a parked job into pending. For a
/// `result_expired` job we first try safe selective reuse: verified local
/// completed shards keep their original request ids/results and only expired /
/// incomplete shards get new ids. If that validation fails (account/service/
/// input changed, corrupt checkpoint) we require a separate explicit
/// `allow_whole_job_redo=true` confirmation; without it we return
/// `whole_job_redo_required` and change nothing (only persist redo_scope so the
/// UI can show the stronger warning).
#[tauri::command]
pub async fn confirm_retranscription_job<R: Runtime>(
    app: AppHandle<R>,
    job_id: String,
    allow_duplicate_charge: bool,
    allow_whole_job_redo: Option<bool>,
) -> Result<(), String> {
    if !allow_duplicate_charge {
        return Err("duplicate_charge_confirmation_required".to_string());
    }
    confirm_job_durable(&job_id, allow_whole_job_redo.unwrap_or(false))?;
    emit_queue(&app);
    ensure_worker(&app);
    Ok(())
}

/// Persist a redo_scope computed after parking a result_expired job.
pub(crate) fn set_result_expired_redo_scope(job_id: &str, scope: &str) -> Result<(), String> {
    mutate_and_persist(|state| {
        if let Some(job) = state.jobs.iter_mut().find(|job| job.id == job_id) {
            if job.status == "awaiting_confirmation" {
                job.redo_scope = Some(scope.to_string());
                job.updated_at = now();
            }
        }
        Ok(())
    })
}

/// Confirm a parked job with strict ordering:
///   1. (still holding PERSIST + QUEUE) build the confirmed state
///   2. for safe result_expired reuse: write the new-epoch selective checkpoint
///      (atomic replace) BEFORE the queue snapshot; completed shard results are
///      never resent, incomplete shards get new ids
///   3. durably write the queue snapshot
///   4. after success retire old checkpoint/sidecar only for a whole-job redo
/// If the queue write fails after the selective checkpoint was written, the old
/// queue stays awaiting and a repeated confirmation accepts the already-prepared
/// checkpoint idempotently; no completed shard is ever sent again.
fn confirm_job_durable(job_id: &str, allow_whole_job_redo: bool) -> Result<(), String> {
    let _persist_guard = PERSIST_LOCK
        .lock()
        .map_err(|_| "queue persist lock poisoned".to_string())?;
    let mut state = QUEUE
        .lock()
        .map_err(|_| "queue lock poisoned".to_string())?;
    ensure_queue_ready(&state)?;
    let job_orig = state
        .jobs
        .iter()
        .find(|job| job.id == job_id)
        .cloned()
        .ok_or_else(|| format!("No retranscription job {job_id}"))?;
    if job_orig.status != "awaiting_confirmation" {
        return Err(format!(
            "Job is not awaiting confirmation (status={})",
            job_orig.status
        ));
    }
    if job_is_isolated(&job_orig) {
        return Err(format!("recording_isolated:{}", job_orig.recording_id));
    }
    if state.archive_claims.contains(&job_orig.recording_id) {
        return Err(format!("recording_claimed:{}", job_orig.recording_id));
    }
    if state.jobs.iter().any(|other| {
        other.id != job_orig.id
            && other.recording_id == job_orig.recording_id
            && is_unresolved_job(other)
    }) {
        return Err(format!("recording_busy:{}", job_orig.recording_id));
    }
    let (account_binding, service_binding) =
        crate::audio::retranscription::capture_job_bindings_for_request(
            job_orig.language.as_deref(),
            job_orig.model.as_deref(),
            job_orig.provider.as_deref(),
        );
    let checkpoint_root = state
        .checkpoint_dir
        .clone()
        .ok_or_else(|| queue_not_ready("checkpoint directory is not configured"))?;
    let is_result_expired = job_orig.pause_reason.as_deref() == Some("result_expired");

    if is_result_expired {
        let already_whole = job_orig.redo_scope.as_deref() == Some("whole_job");
        if !already_whole {
            let bindings_unchanged = job_orig.account_binding.is_some()
                && job_orig.account_binding == account_binding
                && job_orig.service_binding == service_binding;
            let safe = bindings_unchanged
                && crate::audio::retranscription::evaluate_result_expired_reuse_scope(
                    &job_orig,
                    &checkpoint_root,
                ) == "completed_shards";
            if safe && !allow_whole_job_redo {
                // Durable new-epoch progress FIRST (atomic checkpoint replace).
                crate::audio::retranscription::prepare_selective_result_expired_checkpoint(
                    &job_orig,
                    &checkpoint_root,
                )?;
                let mut candidate = state.clone();
                {
                    let job = candidate
                        .jobs
                        .iter_mut()
                        .find(|job| job.id == job_id)
                        .ok_or_else(|| "Job disappeared from queue".to_string())?;
                    apply_confirmed_resume(job, account_binding, service_binding)?;
                }
                let path = candidate
                    .queue_file
                    .clone()
                    .ok_or_else(|| queue_not_ready("queue file path is not configured"))?;
                write_queue_atomic(&path, &candidate.jobs)?;
                // Keep the new selective checkpoint; no old-epoch cleanup that could lose completed shards.
                *state = candidate;
                return Ok(());
            }
            if !allow_whole_job_redo {
                // Eligibility invalid or UI did not request whole-job redo: make
                // the stronger scope visible, change nothing else, and refuse.
                if job_orig.redo_scope.as_deref() != Some("whole_job") {
                    let mut candidate = state.clone();
                    if let Some(job) = candidate.jobs.iter_mut().find(|job| job.id == job_id) {
                        job.redo_scope = Some("whole_job".to_string());
                        job.updated_at = now();
                    }
                    let path = candidate
                        .queue_file
                        .clone()
                        .ok_or_else(|| queue_not_ready("queue file path is not configured"))?;
                    write_queue_atomic(&path, &candidate.jobs)?;
                    *state = candidate;
                }
                return Err("whole_job_redo_required".to_string());
            }
            // allow_whole_job_redo=true falls through to the old whole-job redo.
        } else if !allow_whole_job_redo {
            return Err("whole_job_redo_required".to_string());
        }
    }

    // Whole-job redo (or legacy incompatibility confirmation): bump epoch,
    // rebind to current account/service, write queue snapshot FIRST, then retire
    // old checkpoint/sidecar. On write failure the old state/progress is intact.
    let mut candidate = state.clone();
    {
        let job = candidate
            .jobs
            .iter_mut()
            .find(|job| job.id == job_id)
            .ok_or_else(|| "Job disappeared from queue".to_string())?;
        apply_confirmed_resume(job, account_binding, service_binding)?;
    }
    let path = candidate
        .queue_file
        .clone()
        .ok_or_else(|| queue_not_ready("queue file path is not configured"))?;
    write_queue_atomic(&path, &candidate.jobs)?;
    if let Err(e) =
        crate::audio::retranscription::remove_retranscription_checkpoint(&checkpoint_root, job_id)
    {
        warn!(
            "确认后旧检查点清理失败（新 epoch 已持久化，旧 epoch 会被运行时忽略）: {}",
            e
        );
    }
    crate::audio::retranscription::remove_recovery_sidecar_for_job(&checkpoint_root, job_id);
    *state = candidate;
    Ok(())
}

/// Pure state transition used by confirm (and tests): parked -> pending,
/// epoch bumped, dispatch marker cleared, rebound to the current account/service.
fn apply_confirmed_resume(
    job: &mut RetranscriptionJob,
    account_binding: Option<String>,
    service_binding: Option<crate::audio::retranscription::ServiceBinding>,
) -> Result<(), String> {
    if job.status != "awaiting_confirmation" {
        return Err("Job is no longer awaiting confirmation".to_string());
    }
    job.resume_epoch = job.resume_epoch.saturating_add(1);
    job.resume_version = crate::audio::retranscription::RETRANSCRIPTION_RESUME_VERSION;
    job.status = "pending".to_string();
    job.pause_reason = None;
    job.error = None;
    job.cancel_requested = false;
    job.failed_chunks.clear();
    job.missing_ranges.clear();
    job.partial_result_path = None;
    job.result_status = None;
    job.redo_scope = None;
    job.result_id = None;
    job.attempt_started = false;
    job.account_binding = account_binding;
    job.service_binding = service_binding;
    job.updated_at = now();
    Ok(())
}

/// P1-4: retry ONLY the failed logical shards of a `partial` job. Completed
/// shard results and their request ids stay in the checkpoint and are reused.
#[tauri::command]
pub async fn retry_failed_retranscription_job<R: Runtime>(
    app: AppHandle<R>,
    job_id: String,
) -> Result<(), String> {
    let (checkpoint_dir, recording_id) = {
        let state = QUEUE.lock().map_err(|_| "Queue lock failed".to_string())?;
        ensure_queue_ready(&state)?;
        let job = state
            .jobs
            .iter()
            .find(|job| job.id == job_id)
            .ok_or_else(|| format!("No retranscription job {job_id}"))?;
        if job_is_isolated(job) {
            return Err(format!("recording_isolated:{}", job.recording_id));
        }
        if !is_retryable_result_job(job) {
            return Err(format!("Job is not retryable (status={})", job.status));
        }
        if state.archive_claims.contains(&job.recording_id) {
            return Err(format!("recording_claimed:{}", job.recording_id));
        }
        if state.jobs.iter().any(|other| {
            other.id != job.id && other.recording_id == job.recording_id && is_unresolved_job(other)
        }) {
            return Err(format!("recording_busy:{}", job.recording_id));
        }
        (state.checkpoint_dir.clone(), job.recording_id.clone())
    };
    let root = checkpoint_dir.ok_or_else(|| "Checkpoint directory unavailable".to_string())?;
    crate::audio::retranscription::require_readable_retranscription_checkpoint(&root, &job_id)?;
    mutate_and_persist(|state| {
        let job_folder = state
            .jobs
            .iter()
            .find(|job| job.id == job_id)
            .map(|job| job.folder_path.clone())
            .ok_or_else(|| "Job disappeared from queue".to_string())?;
        // Re-check isolation inside the durable mutation, not only in the
        // pre-check above, so retry cannot race staged recovery isolation.
        if is_recording_isolated(&recording_id, Some(&job_folder)) {
            return Err(format!("recording_isolated:{recording_id}"));
        }
        if state.archive_claims.contains(&recording_id) {
            return Err(format!("recording_claimed:{recording_id}"));
        }
        if state.jobs.iter().any(|other| {
            other.id != job_id && other.recording_id == recording_id && is_unresolved_job(other)
        }) {
            return Err(format!("recording_busy:{recording_id}"));
        }
        let job = state
            .jobs
            .iter_mut()
            .find(|job| job.id == job_id)
            .ok_or_else(|| "Job disappeared from queue".to_string())?;
        if !is_retryable_result_job(job) {
            return Err("Job is no longer retryable".to_string());
        }
        job.status = "pending".to_string();
        job.pause_reason = None;
        job.error = None;
        job.cancel_requested = false;
        job.result_status = None;
        job.updated_at = now();
        Ok(())
    })?;
    emit_queue(&app);
    ensure_worker(&app);
    Ok(())
}

/// After the local-only output recovery has durably materialized canonical
/// files and DB state from the recovery sidecar, reflect that outcome in the
/// persisted queue. No provider is called and no shard is charged.
///
/// * full result -> `completed` (button disappears, normal history refresh)
/// * partial result -> `partial` with `result_status="partial"`; only retry of
///   genuinely failed cloud shards remains. The consumed sidecar path is
///   cleared so the UI stops offering local recovery for it.
pub fn mark_outputs_recovered_locally<R: Runtime>(
    app: &AppHandle<R>,
    job_id: &str,
    recovered_is_partial: bool,
) -> Result<(), String> {
    mutate_and_persist(|state| {
        let Some(job) = state.jobs.iter_mut().find(|job| job.id == job_id) else {
            return Err("Job not found in queue".to_string());
        };
        apply_local_recovery_outcome(job, recovered_is_partial)
    })?;
    emit_queue(app);
    Ok(())
}

fn apply_local_recovery_outcome(
    job: &mut RetranscriptionJob,
    recovered_is_partial: bool,
) -> Result<(), String> {
    if job.status == "completed" || job.status == "cancelled" {
        return Ok(());
    }
    if job.status == "pending" || job.status == "running" {
        return Err("Job is active; cannot mark outputs recovered".to_string());
    }
    job.status = if recovered_is_partial {
        "partial".to_string()
    } else {
        "completed".to_string()
    };
    job.result_status = Some(if recovered_is_partial {
        "partial".to_string()
    } else {
        "complete".to_string()
    });
    job.error = None;
    job.pause_reason = None;
    job.cancel_requested = false;
    job.partial_result_path = None;
    if !recovered_is_partial {
        job.failed_chunks.clear();
        job.missing_ranges.clear();
    }
    job.updated_at = now();
    Ok(())
}

/// A partial result (retry only failed shards) OR a failed full result whose
/// canonical outputs could not be written but whose durable sidecar exists
/// (`result_status="recoverable"`, `partial_result_path=<sidecar>`). Both are
/// accepted by `retry_failed_retranscription_job`; all shard results are reused
/// from the checkpoint (no provider call / no re-charge).
fn is_retryable_result_job(job: &RetranscriptionJob) -> bool {
    job.status == "partial"
        || (job.status == "failed"
            && job.result_status.as_deref() == Some("recoverable")
            && job.partial_result_path.is_some())
}

pub fn jobs() -> Vec<RetranscriptionJob> {
    QUEUE
        .lock()
        .map(|state| state.jobs.iter().cloned().collect())
        .unwrap_or_default()
}

pub fn is_active() -> bool {
    QUEUE
        .lock()
        .map(|state| {
            state
                .jobs
                .iter()
                .any(|job| matches!(job.status.as_str(), "pending" | "running"))
        })
        .unwrap_or(false)
}

/// True for an active (pending/running) job that costs money (cloud ASR).
/// `awaiting_confirmation` / `partial` are deliberately not active.
pub fn is_paid_job(job: &RetranscriptionJob) -> bool {
    matches!(job.status.as_str(), "pending" | "running") && is_remote_job(job)
}

pub fn has_active_paid_job() -> bool {
    QUEUE
        .lock()
        .map(|state| state.jobs.iter().any(is_paid_job))
        .unwrap_or(false)
}

/// Per-recording archive claim guard. Holding it blocks enqueue/confirm/retry
/// and any other archive claim for the same recordings. Drop releases claims.
#[derive(Debug)]
pub struct ArchiveClaim {
    ids: Vec<String>,
}

impl ArchiveClaim {
    pub fn recording_ids(&self) -> &[String] {
        &self.ids
    }

    pub fn contains(&self, recording_id: &str) -> bool {
        self.ids.iter().any(|id| id == recording_id)
    }
}

impl Drop for ArchiveClaim {
    fn drop(&mut self) {
        if let Ok(mut state) = QUEUE.lock() {
            for id in &self.ids {
                state.archive_claims.remove(id);
            }
        }
    }
}

/// Atomically claim recordings for archive/delete under the same QUEUE lock as
/// enqueue/confirm/retry. Fails (non-blocking) with `queue_not_ready:`,
/// `recording_isolated:<id>` (id or known folder isolated),
/// `recording_busy:<id>` (unresolved retranscription job) or
/// `recording_claimed:<id>` (another live claim). Inserting nothing on failure.
pub fn try_claim_recordings_for_archive(ids: &[String]) -> Result<ArchiveClaim, String> {
    let mut unique: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for raw in ids {
        let id = raw.trim();
        if id.is_empty() {
            return Err("recording_id_empty".to_string());
        }
        if seen.insert(id.to_string()) {
            unique.push(id.to_string());
        }
    }
    let mut state = QUEUE
        .lock()
        .map_err(|_| "queue lock poisoned".to_string())?;
    ensure_queue_ready(&state)?;
    // Hold ISOLATION across check + claim insertion so staged recovery cannot
    // interleave between an id check and the claim becoming visible.
    let iso = isolation_guard();
    for id in &unique {
        // Id isolation, plus folder-only isolation on a folder already known to
        // belong to this recording via queue jobs. Unrelated folder-only
        // isolation never blocks a healthy recording.
        let folder_isolated = state.jobs.iter().any(|job| {
            job.recording_id == *id && isolation_contains(&iso, "", Some(&job.folder_path))
        });
        if isolation_contains(&iso, id, None) || folder_isolated {
            return Err(format!("recording_isolated:{id}"));
        }
        if state.archive_claims.contains(id) {
            return Err(format!("recording_claimed:{id}"));
        }
        if state
            .jobs
            .iter()
            .any(|job| job.recording_id == *id && is_unresolved_job(job))
        {
            return Err(format!("recording_busy:{id}"));
        }
    }
    for id in &unique {
        state.archive_claims.insert(id.clone());
    }
    drop(iso);
    Ok(ArchiveClaim { ids: unique })
}

/// Snapshot of a queue job for local recovery validation.
#[derive(Debug, Clone)]
pub(crate) struct RecoveryJobSnapshot {
    pub recording_id: String,
    pub folder_path: String,
    pub status: String,
    pub result_status: Option<String>,
    pub partial_result_path: Option<String>,
}

pub(crate) fn recovery_job_snapshot(job_id: &str) -> Result<Option<RecoveryJobSnapshot>, String> {
    let state = QUEUE
        .lock()
        .map_err(|_| "queue lock poisoned".to_string())?;
    ensure_queue_ready(&state)?;
    Ok(state
        .jobs
        .iter()
        .find(|job| job.id == job_id)
        .map(|job| RecoveryJobSnapshot {
            recording_id: job.recording_id.clone(),
            folder_path: job.folder_path.clone(),
            status: job.status.clone(),
            result_status: job.result_status.clone(),
            partial_result_path: job.partial_result_path.clone(),
        }))
}

/// Claim a recording for local offline-output recovery. Unlike archive claims,
/// the unresolved job currently owning the recording is allowed (and must be
/// this `job_id`). Rejects when a newer task/completed job exists, another
/// claim is active, or the job is not in a recoverable/finalized state.
/// Must be called before ANY file/DB write of recovery.
pub(crate) fn try_claim_recording_for_recovery(
    recording_id: &str,
    job_id: &str,
) -> Result<ArchiveClaim, String> {
    if recording_id.trim().is_empty() {
        return Err("recording_id_empty".to_string());
    }
    let mut state = QUEUE
        .lock()
        .map_err(|_| "queue lock poisoned".to_string())?;
    ensure_queue_ready(&state)?;
    let iso = isolation_guard();
    if state.archive_claims.contains(recording_id) {
        return Err(format!("recording_claimed:{recording_id}"));
    }
    let job = state
        .jobs
        .iter()
        .find(|job| job.id == job_id)
        .ok_or_else(|| format!("recovery_job_missing:{job_id}"))?;
    if job.recording_id != recording_id {
        return Err("recovery_job_recording_mismatch".to_string());
    }
    if job_is_isolated_in(&iso, job) {
        return Err(format!("recording_isolated:{}", job.recording_id));
    }
    let candidate =
        job.status == "partial" || job.status == "completed" || job_is_recoverable_failed(job);
    if !candidate {
        return Err(format!("recovery_job_not_recoverable:{}", job.status));
    }
    // A newer unresolved or completed job for the same recording makes this
    // recovery stale (old sidecar must never overwrite newer draft).
    let newer = state.jobs.iter().any(|other| {
        other.id != job.id
            && other.recording_id == recording_id
            && (is_unresolved_job(other)
                || other.created_at > job.created_at
                || (other.status == "completed" && other.updated_at > job.updated_at))
    });
    if newer {
        return Err("recovery_job_stale_newer_job".to_string());
    }
    state.archive_claims.insert(recording_id.to_string());
    drop(iso);
    Ok(ArchiveClaim {
        ids: vec![recording_id.to_string()],
    })
}

/// Persist the queue state after local recovery materialized canonical files +
/// DB. Called ONLY after DB owner == job_id (materialized) or for idempotent
/// retry; the sidecar must not be deleted before this succeeds.
pub(crate) fn finalize_recovered_job(job_id: &str, is_partial: bool) -> Result<(), String> {
    mutate_and_persist(|state| {
        let job = state
            .jobs
            .iter_mut()
            .find(|job| job.id == job_id)
            .ok_or_else(|| format!("recovery_job_missing:{job_id}"))?;
        if is_partial {
            if job.status == "partial" && job.result_status.as_deref() != Some("recoverable") {
                // Already finalized (duplicate click / after queue-persist crash).
                return Ok(());
            }
            if !(job.status == "partial" || job_is_recoverable_failed(job)) {
                return Err(format!("recovery_job_not_recoverable:{}", job.status));
            }
            job.status = "partial".to_string();
            job.result_status = Some("partial".to_string());
            job.error = None;
            job.pause_reason = None;
            job.cancel_requested = false;
            job.partial_result_path = None;
            job.updated_at = now();
            Ok(())
        } else {
            if job.status == "completed" {
                return Ok(());
            }
            if job.status != "failed" && job.status != "partial" {
                return Err(format!("recovery_job_not_recoverable:{}", job.status));
            }
            job.status = "completed".to_string();
            job.result_status = Some("complete".to_string());
            job.error = None;
            job.pause_reason = None;
            job.cancel_requested = false;
            job.failed_chunks.clear();
            job.missing_ranges.clear();
            job.partial_result_path = None;
            job.updated_at = now();
            Ok(())
        }
    })
}

/// Record explicit conflict feedback without hiding/consuming the recoverable
/// result. Leaves status/result_status/partial_result_path intact.
pub(crate) fn record_recovery_conflict(job_id: &str, detail: &str) -> Result<(), String> {
    mutate_and_persist(|state| {
        if let Some(job) = state.jobs.iter_mut().find(|job| job.id == job_id) {
            if job.status != "completed" {
                job.error = Some(detail.to_string());
                job.updated_at = now();
            }
        }
        Ok(())
    })
}

/// Durably hide a recovery sidecar whose validation proved stale (newer draft
/// / user edit). Never touches the newer DB rows/files.
pub(crate) fn mark_recovery_job_stale(job_id: &str) -> Result<(), String> {
    mutate_and_persist(|state| {
        if let Some(job) = state.jobs.iter_mut().find(|job| job.id == job_id) {
            if job.status != "completed" {
                job.result_status = Some("stale".to_string());
                job.partial_result_path = None;
                job.error = None;
                job.pause_reason = None;
                job.updated_at = now();
            }
        }
        Ok(())
    })
}

/// Test-only: install a ready queue backed by a temp `queue_file` (no
/// AppHandle), holding the shared global test lock. The returned guard resets
/// QUEUE on Drop. Other modules can use this to exercise real claim/enqueue
/// interactions.
#[cfg(test)]
pub(crate) struct TestQueueGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl Drop for TestQueueGuard {
    fn drop(&mut self) {
        if let Ok(mut state) = QUEUE.lock() {
            *state = QueueState::default();
        }
        *isolation_guard() = IsolationRegistry::default();
    }
}

#[cfg(test)]
pub(crate) fn set_test_queue_file_path(path: PathBuf) {
    if let Ok(mut state) = QUEUE.lock() {
        state.queue_file = Some(path);
    }
}

/// Test seam for the joint queue->executor harness: performs the REAL enqueue
/// durable mutation and the REAL promotion (attempt marker + prior flag).
#[cfg(test)]
pub(crate) struct JointQueueStart {
    pub job: RetranscriptionJob,
    pub checkpoint_root: PathBuf,
    pub prior_attempt_started: bool,
}

#[cfg(test)]
pub(crate) fn joint_enqueue_and_promote(
    request: RetranscriptionRequest,
) -> Result<JointQueueStart, String> {
    mutate_and_persist(|state| Ok(enqueue_into_state(state, vec![request])))?;
    let Some((job, checkpoint_root, prior_attempt_started)) = promote_next_pending_job()? else {
        return Err("joint_enqueue_and_promote: no pending job".to_string());
    };
    Ok(JointQueueStart {
        job,
        checkpoint_root,
        prior_attempt_started,
    })
}

#[cfg(test)]
pub(crate) fn audit4_park_result_expired(id: &str) -> String {
    mutate_and_persist(|s| {
        Ok(finish_running_job(
            s,
            id,
            JobCompletion::AwaitingConfirmation("result_expired".into()),
        ))
    })
    .unwrap();
    let (job, root) = {
        let state = QUEUE.lock().unwrap();
        let job = state.jobs.iter().find(|j| j.id == id).unwrap().clone();
        let root = state.checkpoint_dir.clone().unwrap();
        (job, root)
    };
    let scope = crate::audio::retranscription::evaluate_result_expired_reuse_scope(&job, &root);
    set_result_expired_redo_scope(id, &scope).unwrap();
    scope
}

#[cfg(test)]
pub(crate) fn audit4_confirm(id: &str, allow_whole_job_redo: bool) -> Result<(), String> {
    confirm_job_durable(id, allow_whole_job_redo)
}

#[cfg(test)]
pub(crate) fn audit3_confirm_expired(id: &str) -> (u32, bool) {
    mutate_and_persist(|s| {
        Ok(finish_running_job(
            s,
            id,
            JobCompletion::AwaitingConfirmation("result_expired".into()),
        ))
    })
    .unwrap();
    let (job, root) = {
        let state = QUEUE.lock().unwrap();
        let job = state.jobs.iter().find(|j| j.id == id).unwrap().clone();
        let root = state.checkpoint_dir.clone().unwrap();
        (job, root)
    };
    let scope = crate::audio::retranscription::evaluate_result_expired_reuse_scope(&job, &root);
    set_result_expired_redo_scope(id, &scope).unwrap();
    confirm_job_durable(id, false).unwrap();
    let (next, _, prior) = promote_next_pending_job().unwrap().unwrap();
    assert_eq!(next.id, id);
    (next.resume_epoch, prior)
}

#[cfg(test)]
pub(crate) fn install_test_queue_ready(
    queue_file: PathBuf,
    initial_jobs: Vec<RetranscriptionJob>,
) -> Result<TestQueueGuard, String> {
    let lock = GLOBAL_QUEUE_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let jobs: VecDeque<RetranscriptionJob> = initial_jobs.into_iter().collect();
    write_queue_atomic(&queue_file, &jobs)?;
    let checkpoint_dir = queue_file
        .parent()
        .map(|dir| dir.join(crate::audio::retranscription::CHECKPOINT_DIR_NAME));
    let mut state = QUEUE
        .lock()
        .map_err(|_| "queue lock poisoned".to_string())?;
    *state = QueueState {
        jobs,
        queue_file: Some(queue_file),
        checkpoint_dir,
        readiness: QueueReadiness::Ready,
        ..Default::default()
    };
    drop(state);
    *isolation_guard() = IsolationRegistry::default();
    Ok(TestQueueGuard { _lock: lock })
}

#[cfg(test)]
pub(crate) fn install_test_queue_uninitialized() -> Result<TestQueueGuard, String> {
    install_test_queue_not_ready(QueueReadiness::Uninitialized)
}

#[cfg(test)]
pub(crate) fn install_test_queue_init_failed(
    reason: &str,
) -> Result<TestQueueGuard, String> {
    install_test_queue_not_ready(QueueReadiness::Failed(reason.to_string()))
}

#[cfg(test)]
fn install_test_queue_not_ready(readiness: QueueReadiness) -> Result<TestQueueGuard, String> {
    let lock = GLOBAL_QUEUE_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    {
        let mut state = QUEUE
            .lock()
            .map_err(|_| "queue lock poisoned".to_string())?;
        *state = QueueState {
            readiness,
            ..Default::default()
        };
    }
    *isolation_guard() = IsolationRegistry::default();
    Ok(TestQueueGuard { _lock: lock })
}

/// Result of an explicit single-job `abandon_retranscription_recovery` call.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecoveryAbandonInfo {
    pub job_id: String,
    pub recording_id: String,
    /// Always "abandoned" (persisted as status=cancelled, result_status=abandoned).
    pub status: String,
    pub affected_sidecar_path: Option<String>,
    pub affected_checkpoint_path: Option<String>,
    pub removed_sidecar: bool,
    pub removed_checkpoint: bool,
    /// True: official DB rows, transcripts_offline.json and metadata.json untouched.
    pub protected_official_outputs: bool,
    /// True: every other job's checkpoint/sidecar/state untouched.
    pub other_jobs_untouched: bool,
}

/// Persist first, then remove only this job's recovery sidecar and checkpoint.
/// Never touches official DB transcript rows / files / metadata or other jobs.
pub(crate) fn abandon_retranscription_recovery_durable(
    job_id: &str,
) -> Result<RecoveryAbandonInfo, String> {
    let (info, checkpoint_root) = mutate_and_persist(|state| {
        ensure_queue_ready(state)?;
        let checkpoint_root = state
            .checkpoint_dir
            .clone()
            .ok_or_else(|| queue_not_ready("checkpoint directory is not configured"))?;
        let job = state
            .jobs
            .iter_mut()
            .find(|job| job.id == job_id)
            .ok_or_else(|| format!("No retranscription job {job_id}"))?;
        let checkpoint_path =
            crate::audio::retranscription::retranscription_checkpoint_path_for_job(
                &checkpoint_root,
                job_id,
            )
            .to_string_lossy()
            .to_string();
        let sidecar_path =
            crate::audio::retranscription::recovery_sidecar_path(&checkpoint_root, job_id);
        if job.status == "cancelled" && job.result_status.as_deref() == Some("abandoned") {
            return Ok((
                RecoveryAbandonInfo {
                    job_id: job.id.clone(),
                    recording_id: job.recording_id.clone(),
                    status: "abandoned".to_string(),
                    affected_sidecar_path: None,
                    affected_checkpoint_path: None,
                    removed_sidecar: false,
                    removed_checkpoint: false,
                    protected_official_outputs: true,
                    other_jobs_untouched: true,
                },
                checkpoint_root,
            ));
        }
        if state.archive_claims.contains(&job.recording_id) {
            return Err(format!("recording_claimed:{}", job.recording_id));
        }
        let recoverable = (job.status == "failed" || job.status == "partial")
            && job.result_status.as_deref() == Some("recoverable")
            && job
                .partial_result_path
                .as_deref()
                .map(|p| !p.trim().is_empty())
                .unwrap_or(false);
        if !recoverable {
            return Err(format!(
                "abandon_retranscription_recovery: job is not an unresolved local recovery (status={}, result_status={:?})",
                job.status, job.result_status
            ));
        }
        let original_sidecar = job.partial_result_path.clone();
        job.status = "cancelled".to_string();
        job.result_status = Some("abandoned".to_string());
        job.error = None;
        job.pause_reason = None;
        job.cancel_requested = false;
        job.partial_result_path = None;
        job.failed_chunks.clear();
        job.missing_ranges.clear();
        job.redo_scope = None;
        job.result_id = None;
        job.updated_at = now();
        Ok((
            RecoveryAbandonInfo {
                job_id: job.id.clone(),
                recording_id: job.recording_id.clone(),
                status: "abandoned".to_string(),
                affected_sidecar_path: original_sidecar,
                affected_checkpoint_path: Some(checkpoint_path.clone()),
                removed_sidecar: false,
                removed_checkpoint: false,
                protected_official_outputs: true,
                other_jobs_untouched: true,
            },
            checkpoint_root,
        ))
    })?;
    // Durable state is now terminal. Cleanup is limited to this job's two
    // expected recovery artifacts (never arbitrary paths, never official data).
    let mut info = info;
    let sidecar_expected =
        crate::audio::retranscription::recovery_sidecar_path(&checkpoint_root, job_id);
    match std::fs::remove_file(&sidecar_expected) {
        Ok(()) => info.removed_sidecar = true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => warn!("abandon: sidecar cleanup failed for {}: {}", job_id, e),
    }
    let checkpoint_expected =
        crate::audio::retranscription::retranscription_checkpoint_path_for_job(
            &checkpoint_root,
            job_id,
        );
    match std::fs::remove_file(&checkpoint_expected) {
        Ok(()) => info.removed_checkpoint = true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => warn!("abandon: checkpoint cleanup failed for {}: {}", job_id, e),
    }
    Ok(info)
}

#[tauri::command]
pub async fn abandon_retranscription_recovery<R: Runtime>(
    app: AppHandle<R>,
    job_id: String,
) -> Result<RecoveryAbandonInfo, String> {
    let info = abandon_retranscription_recovery_durable(&job_id)?;
    emit_queue(&app);
    Ok(info)
}

#[tauri::command]
pub async fn get_retranscription_queue() -> Result<Vec<RetranscriptionJob>, String> {
    Ok(jobs())
}

#[tauri::command]
pub async fn enqueue_retranscriptions<R: Runtime>(
    app: AppHandle<R>,
    requests: Vec<RetranscriptionRequest>,
) -> Result<Vec<String>, String> {
    enqueue(&app, requests)
}

#[tauri::command]
pub async fn cancel_retranscription_job<R: Runtime>(
    app: AppHandle<R>,
    job_id: String,
) -> Result<(), String> {
    cancel_job(&app, &job_id)
}

#[tauri::command]
pub async fn cancel_all_retranscriptions<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    cancel_all(&app)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct QueueRecording {
    id: String,
    folder_path: Option<String>,
    created_at: String,
}

/// Shared bulk query for preview and enqueue. "Untranscribed" intentionally
/// means no offline_asr segments, even when realtime text already exists.
async fn untranscribed_recordings(pool: &sqlx::SqlitePool) -> Result<Vec<QueueRecording>, String> {
    sqlx::query_as::<_, (String, Option<String>, String)>(
        "SELECT r.id, r.folder_path, r.created_at FROM recordings r \
         WHERE r.folder_path IS NOT NULL AND trim(r.folder_path) <> '' \
         AND COALESCE(r.status, '') <> 'saving_audio' \
         AND NOT EXISTS (SELECT 1 FROM transcript_segments s \
                         WHERE s.recording_id = r.id AND s.source = 'offline_asr') \
         ORDER BY r.created_at ASC, r.id ASC",
    )
    .fetch_all(pool)
    .await
    .map(|rows| {
        rows.into_iter()
            .map(|(id, folder_path, created_at)| QueueRecording {
                id,
                folder_path,
                created_at,
            })
            .collect()
    })
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn preview_untranscribed_recordings(
    state: tauri::State<'_, AppState>,
) -> Result<QueueBatchPreview, String> {
    let rows = untranscribed_recordings(state.db_manager.pool()).await?;
    let candidates = rows.len();
    let active: HashSet<String> = QUEUE
        .lock()
        .map(|state| {
            state
                .jobs
                .iter()
                .filter(|job| is_unresolved_job(job))
                .map(|job| job.recording_id.clone())
                .chain(state.archive_claims.iter().cloned())
                .collect()
        })
        .unwrap_or_default();
    let mut enqueueable = 0usize;
    for row in &rows {
        if active.contains(&row.id)
            || is_recording_isolated(&row.id, row.folder_path.as_deref())
        {
            continue;
        }
        let has_audio = row
            .folder_path
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(|path| crate::audio::retranscription::find_audio_file(Path::new(path)).is_ok())
            .unwrap_or(false);
        if has_audio {
            enqueueable += 1;
        }
    }
    let preview = QueueBatchPreview {
        candidates,
        enqueueable,
        skipped: candidates.saturating_sub(enqueueable),
    };
    info!(
        "批量转写预览：candidates={} enqueueable={} skipped={} oldest={:?} newest={:?}",
        preview.candidates,
        preview.enqueueable,
        preview.skipped,
        rows.first().map(|row| row.created_at.as_str()),
        rows.last().map(|row| row.created_at.as_str())
    );
    Ok(preview)
}

#[tauri::command]
pub async fn enqueue_selected_retranscriptions<R: Runtime>(
    app: AppHandle<R>,
    state: tauri::State<'_, AppState>,
    recording_ids: Vec<String>,
    model: Option<String>,
    language: Option<String>,
    provider: Option<String>,
    estimated_rtf: Option<f64>,
) -> Result<QueueEnqueueResult, String> {
    let mut skipped = 0usize;
    let mut isolated = 0usize;
    let mut selected = HashSet::new();
    for id in &recording_ids {
        if !selected.insert(id.clone()) {
            skipped += 1;
            info!("选中入队跳过：recording={} reason=duplicate_selection", id);
        }
    }

    // The database is authoritative for both membership and folder_path. No
    // filesystem path is accepted from the frontend for this command.
    let rows = if selected.is_empty() {
        Vec::new()
    } else {
        sqlx::query_as::<_, (String, Option<String>, String)>(
            "SELECT id, folder_path, created_at FROM recordings ORDER BY created_at ASC, id ASC",
        )
        .fetch_all(state.db_manager.pool())
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|(id, _, _)| selected.contains(id))
        .map(|(id, folder_path, created_at)| QueueRecording {
            id,
            folder_path,
            created_at,
        })
        .collect::<Vec<_>>()
    };
    let found: HashSet<String> = rows.iter().map(|row| row.id.clone()).collect();
    for id in &selected {
        if !found.contains(id) {
            skipped += 1;
            info!("选中入队跳过：recording={} reason=recording_not_found", id);
        }
    }

    let mut requests = Vec::new();
    for row in rows {
        let Some(folder_path) = row.folder_path.filter(|path| !path.trim().is_empty()) else {
            skipped += 1;
            info!(
                "选中入队跳过：recording={} reason=missing_folder_path",
                row.id
            );
            continue;
        };
        if is_recording_isolated(&row.id, Some(&folder_path)) {
            isolated += 1;
            info!("选中入队跳过：recording={} reason=recording_isolated", row.id);
            continue;
        }
        if let Err(error) = crate::audio::retranscription::find_audio_file(Path::new(&folder_path))
        {
            skipped += 1;
            info!(
                "选中入队跳过：recording={} reason=audio_not_found error={}",
                row.id, error
            );
            continue;
        }
        requests.push(RetranscriptionRequest {
            recording_id: row.id,
            folder_path,
            language: language.clone(),
            model: model.clone(),
            provider: provider.clone(),
            estimated_rtf,
            source: Some("selected".to_string()),
        });
    }

    let mut result = enqueue_detailed(&app, requests, "selected")?;
    result.skipped += skipped + isolated;
    if isolated > 0 { *result.skip_reasons.entry("recording_isolated".into()).or_default() += isolated; }
    if skipped > 0 { result.skip_reasons.insert("other".into(), skipped); }
    info!(
        "选中入队完成：requested={} enqueued={} skipped={}",
        recording_ids.len(),
        result.enqueued,
        result.skipped
    );
    Ok(result)
}

#[tauri::command]
pub async fn enqueue_untranscribed_recordings<R: Runtime>(
    app: AppHandle<R>,
    state: tauri::State<'_, AppState>,
    model: Option<String>,
    language: Option<String>,
    provider: Option<String>,
    estimated_rtf: Option<f64>,
    detailed: Option<bool>,
) -> Result<serde_json::Value, String> {
    let rows = untranscribed_recordings(state.db_manager.pool()).await?;
    let candidates = rows.len();
    let mut isolated = 0usize;
    let mut missing_audio = 0usize;
    let mut requests = Vec::new();
    for row in rows {
        let Some(folder_path) = row.folder_path.filter(|path| !path.trim().is_empty()) else {
            continue;
        };
        if is_recording_isolated(&row.id, Some(&folder_path)) {
            isolated += 1;
            info!("批量入队跳过：recording={} reason=recording_isolated", row.id);
            continue;
        }
        if let Err(error) = crate::audio::retranscription::find_audio_file(Path::new(&folder_path))
        {
            missing_audio += 1;
            info!(
                "批量入队跳过：recording={} reason=audio_not_found error={}",
                row.id, error
            );
            continue;
        }
        requests.push(RetranscriptionRequest {
            recording_id: row.id,
            folder_path,
            language: language.clone(),
            model: model.clone(),
            provider: provider.clone(),
            estimated_rtf,
            source: Some("bulk".to_string()),
        });
    }
    let skipped = candidates - requests.len();
    let mut result = enqueue_detailed(&app, requests, "bulk")?;
    result.skipped += skipped;
    if isolated > 0 { *result.skip_reasons.entry("recording_isolated".into()).or_default() += isolated; }
    if skipped > isolated { result.skip_reasons.insert("other".into(), skipped - isolated); }
    info!(
        "批量入队完成：candidates={} enqueued={} deduplicated={} missing_audio={}",
        candidates, result.enqueued, result.skipped, missing_audio
    );
    if detailed.unwrap_or(false) {
        Ok(serde_json::json!(result))
    } else {
        Ok(serde_json::json!(result.enqueued))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn global_queue_lock() -> std::sync::MutexGuard<'static, ()> {
        GLOBAL_QUEUE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn request(id: &str, source: &str) -> RetranscriptionRequest {
        RetranscriptionRequest {
            recording_id: id.to_string(),
            folder_path: format!("/recordings/{id}"),
            language: Some("auto".to_string()),
            model: Some("sense-voice".to_string()),
            provider: Some("sherpaonnx".to_string()),
            estimated_rtf: None,
            source: Some(source.to_string()),
        }
    }

    fn job(id: &str, recording_id: &str, status: &str) -> RetranscriptionJob {
        RetranscriptionJob {
            id: id.to_string(),
            recording_id: recording_id.to_string(),
            folder_path: format!("/recordings/{recording_id}"),
            language: Some("auto".to_string()),
            model: Some("sense-voice".to_string()),
            provider: Some("sherpaonnx".to_string()),
            estimated_rtf: None,
            source: "selected".to_string(),
            status: status.to_string(),
            error: None,
            pause_reason: None,
            resume_version: crate::audio::retranscription::RETRANSCRIPTION_RESUME_VERSION,
            resume_epoch: 0,
            cancel_requested: false,
            failed_chunks: Vec::new(),
            missing_ranges: Vec::new(),
            partial_result_path: None,
            result_status: None,
            redo_scope: None,
            result_id: None,
            attempt_started: false,
            account_binding: None,
            service_binding: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        }
    }

    #[test]
    fn enqueue_deduplicates_active_recordings_and_preserves_insertion_order() {
        let mut state = QueueState::default();
        state.jobs.push_back(job("pending-1", "pending", "pending"));
        state.jobs.push_back(job("running-1", "running", "running"));
        state.jobs.push_back(job("done-1", "done", "completed"));
        state.running_id = Some("running-1".to_string());

        let result = enqueue_into_state(
            &mut state,
            vec![
                request("pending", "selected"),
                request("running", "selected"),
                request("done", "selected"),
                request("new", "selected"),
                request("new", "selected"),
            ],
        );

        assert_eq!(result.enqueued, 2);
        assert_eq!(result.skipped, 3);
        assert_eq!(result.skip_reasons["recording_busy"], 3);
        assert_eq!(result.job_ids.len(), 2);
        let added: Vec<_> = state
            .jobs
            .iter()
            .filter(|job| result.job_ids.contains(&job.id))
            .map(|job| job.recording_id.as_str())
            .collect();
        assert_eq!(added, vec!["done", "new"]);
        assert_eq!(state.jobs.len(), 5);
    }

    #[test]
    fn recording_cancellation_restores_same_job_to_pending_without_error() {
        let mut state = QueueState::default();
        state.jobs.push_back(job("job-1", "first", "running"));
        state.jobs.push_back(job("job-2", "second", "pending"));
        state.running_id = Some("job-1".to_string());

        assert!(request_recording_pause(&mut state, "job-1"));
        assert!(!request_recording_pause(&mut state, "job-1"));
        assert_eq!(
            finish_running_job(&mut state, "job-1", JobCompletion::Cancelled).as_deref(),
            Some("pending")
        );

        assert_eq!(state.jobs[0].id, "job-1");
        assert_eq!(state.jobs[0].status, "pending");
        assert_eq!(state.jobs[0].pause_reason.as_deref(), Some("recording"));
        assert_eq!(state.jobs[0].error, None);
        assert_eq!(state.jobs[1].status, "pending");
        assert_eq!(state.running_id, None);
        assert_eq!(state.active_cancel_reason, None);
    }

    #[test]
    fn explicit_user_cancel_overrides_recording_pause() {
        let mut state = QueueState::default();
        state.jobs.push_back(job("job-1", "first", "running"));
        state.running_id = Some("job-1".to_string());
        assert!(request_recording_pause(&mut state, "job-1"));

        assert!(request_user_cancellation(&mut state, Some("job-1")).unwrap());
        assert_eq!(state.active_cancel_reason, Some(CancellationReason::User));
        assert!(!request_recording_pause(&mut state, "job-1"));
        assert_eq!(
            finish_running_job(&mut state, "job-1", JobCompletion::Cancelled).as_deref(),
            Some("cancelled")
        );
        assert_eq!(state.jobs[0].status, "cancelled");
        assert_eq!(state.jobs[0].pause_reason, None);
        assert_eq!(state.jobs[0].error, None);
    }

    #[test]
    fn user_can_cancel_a_job_after_it_was_paused_to_pending() {
        let mut state = QueueState::default();
        state.jobs.push_back(job("job-1", "first", "running"));
        state.running_id = Some("job-1".to_string());
        request_recording_pause(&mut state, "job-1");
        finish_running_job(&mut state, "job-1", JobCompletion::Cancelled);
        assert_eq!(state.jobs[0].status, "pending");

        assert!(!request_user_cancellation(&mut state, Some("job-1")).unwrap());
        assert_eq!(state.jobs[0].status, "cancelled");
        assert_eq!(state.jobs[0].pause_reason, None);
    }

    #[test]
    fn user_cancel_is_terminal_even_for_late_success_or_error() {
        for completion in [
            JobCompletion::Success,
            JobCompletion::Failed("late engine error".to_string()),
        ] {
            let mut state = QueueState::default();
            state.jobs.push_back(job("job-1", "first", "running"));
            state.running_id = Some("job-1".to_string());
            request_user_cancellation(&mut state, Some("job-1")).unwrap();

            assert_eq!(
                finish_running_job(&mut state, "job-1", completion).as_deref(),
                Some("cancelled")
            );
            assert_eq!(state.jobs[0].status, "cancelled");
            assert_eq!(state.jobs[0].error, None);
        }
    }

    #[test]
    fn recording_cancellation_targets_its_own_job_not_global_current() {
        let mut state = QueueState::default();
        state
            .jobs
            .push_back(job("running-a", "recording-a", "running"));
        state
            .jobs
            .push_back(job("pending-b", "recording-b", "pending"));
        state.running_id = Some("running-a".to_string());

        assert_eq!(
            active_job_id_for_recording(&state, "recording-b").as_deref(),
            Some("pending-b")
        );
        assert_eq!(
            active_job_id_for_recording(&state, "recording-a").as_deref(),
            Some("running-a")
        );
        assert_eq!(active_job_id_for_recording(&state, "missing"), None);
    }

    #[test]
    fn terminal_event_follows_final_state_for_late_success_and_failure() {
        let success: Result<(), &str> = Ok(());
        let failure: Result<(), &str> = Err("late engine error");

        assert_eq!(
            terminal_event_kind(Some("cancelled"), &success),
            Some(TerminalEventKind::Cancelled)
        );
        assert_eq!(
            terminal_event_kind(Some("cancelled"), &failure),
            Some(TerminalEventKind::Cancelled)
        );
        assert_eq!(
            terminal_event_kind(Some("completed"), &success),
            Some(TerminalEventKind::Complete)
        );
        assert_eq!(
            terminal_event_kind(Some("failed"), &failure),
            Some(TerminalEventKind::Error)
        );
        assert_eq!(terminal_event_kind(Some("pending"), &failure), None);
        assert_eq!(terminal_event_kind(Some("completed"), &failure), None);
        assert_eq!(terminal_event_kind(Some("failed"), &success), None);
    }

    #[test]
    fn concurrent_persist_writers_leave_latest_complete_snapshot() {
        let _global = global_queue_lock();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("retranscription_queue.json");
        {
            let mut state = QUEUE.lock().unwrap();
            *state = QueueState::default();
            state.queue_file = Some(path.clone());
            state.readiness = QueueReadiness::Ready;
        }

        let mut writers = Vec::new();
        for writer in 0..6 {
            writers.push(std::thread::spawn(move || {
                for iteration in 0..20 {
                    {
                        let mut state = QUEUE.lock().unwrap();
                        state.jobs = VecDeque::from([job("job-1", "recording", "pending")]);
                        state.jobs[0].updated_at = format!("writer-{writer}-iteration-{iteration}");
                    }
                    persist();
                }
            }));
        }
        for writer in writers {
            writer.join().unwrap();
        }

        let expected = QUEUE.lock().unwrap().jobs[0].updated_at.clone();
        let raw = std::fs::read_to_string(&path).unwrap();
        let persisted: Vec<RetranscriptionJob> = serde_json::from_str(&raw).unwrap();
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].updated_at, expected);
        assert!(!path.with_extension("json.tmp").exists());
        *QUEUE.lock().unwrap() = QueueState::default();
    }

    #[tokio::test]
    async fn bulk_query_filters_only_offline_results_and_orders_oldest_first() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::query(
            "CREATE TABLE recordings (id TEXT PRIMARY KEY, folder_path TEXT, created_at TEXT NOT NULL, status TEXT)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("CREATE TABLE transcript_segments (recording_id TEXT NOT NULL, source TEXT)")
            .execute(&pool)
            .await
            .unwrap();

        let recordings = [
            ("newest", Some("/newest"), "2026-01-03T00:00:00Z"),
            ("tie-b", Some("/tie-b"), "2026-01-04T00:00:00Z"),
            ("old", Some("/old"), "2026-01-01T00:00:00Z"),
            ("realtime", Some("/realtime"), "2026-01-02T00:00:00Z"),
            ("tie-a", Some("/tie-a"), "2026-01-04T00:00:00Z"),
            ("offline", Some("/offline"), "2025-01-01T00:00:00Z"),
            ("no-folder", None, "2025-01-02T00:00:00Z"),
        ];
        for (id, folder, created_at) in recordings {
            sqlx::query("INSERT INTO recordings (id, folder_path, created_at) VALUES (?, ?, ?)")
                .bind(id)
                .bind(folder)
                .bind(created_at)
                .execute(&pool)
                .await
                .unwrap();
        }
        sqlx::query("INSERT INTO recordings (id, folder_path, created_at) VALUES ('empty-folder', '', '2025-01-02T00:00:00Z')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO transcript_segments (recording_id, source) VALUES ('offline', 'offline_asr'), ('realtime', 'realtime')")
            .execute(&pool)
            .await
            .unwrap();

        sqlx::query("INSERT INTO recordings (id,folder_path,created_at,status) VALUES ('still-saving','/saving','2025-01-01','saving_audio')")
            .execute(&pool).await.unwrap();
        let rows = untranscribed_recordings(&pool).await.unwrap();
        assert!(rows.iter().all(|r| r.id != "still-saving"));
        let ids: Vec<_> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, vec!["old", "realtime", "newest", "tie-a", "tie-b"]);
        assert!(rows
            .windows(2)
            .all(|pair| pair[0].created_at <= pair[1].created_at));
    }

    // ────────────────────────────────────────────────────────────────────────
    // P0-2: legacy confirmation, durable cancel intent, failure handling
    // ────────────────────────────────────────────────────────────────────────

    fn legacy_cloud_job(id: &str, status: &str) -> RetranscriptionJob {
        let mut j = job(id, "rec-legacy", status);
        j.provider = Some("remote".to_string());
        j.model = Some("doubao-asr".to_string());
        j.resume_version = 0;
        j
    }

    #[test]
    fn legacy_cloud_jobs_await_confirmation_while_local_jobs_auto_resume() {
        let legacy_cloud_running = legacy_cloud_job("legacy-cloud-running", "running");
        let legacy_cloud_pending = legacy_cloud_job("legacy-cloud-pending", "pending");
        let mut legacy_local_running = job("legacy-local-running", "rec-local", "running");
        legacy_local_running.resume_version = 0;
        let new_cloud_running = job("new-cloud-running", "rec-new-cloud", "running");
        let cancelled = legacy_cloud_job("cancelled-jid", "cancelled");
        let partial = job("partial-jid", "rec-partial", "partial");
        let await_pending = legacy_cloud_job("await-jid", "awaiting_confirmation");

        let (loaded, stats, changed) = normalize_loaded_jobs(vec![
            legacy_cloud_running,
            legacy_cloud_pending,
            legacy_local_running,
            new_cloud_running,
            cancelled,
            partial,
            await_pending,
        ]);
        assert!(changed);
        assert_eq!(stats.awaiting_confirmation, 2);
        assert_eq!(stats.restored_running, 2);
        let by_id = |id: &str| loaded.iter().find(|j| j.id == id).unwrap();
        assert_eq!(
            by_id("legacy-cloud-running").status,
            "awaiting_confirmation"
        );
        assert_eq!(
            by_id("legacy-cloud-running").pause_reason.as_deref(),
            Some("legacy_unknown_billing"),
            "must warn about possible duplicate charge"
        );
        assert_eq!(
            by_id("legacy-cloud-pending").status,
            "awaiting_confirmation"
        );
        assert_eq!(
            by_id("legacy-cloud-pending").pause_reason.as_deref(),
            Some("legacy_unknown_billing")
        );
        assert_eq!(by_id("legacy-local-running").status, "pending");
        assert_eq!(by_id("legacy-local-running").pause_reason, None);
        assert_eq!(by_id("new-cloud-running").status, "pending");
        assert_eq!(by_id("cancelled-jid").status, "cancelled");
        assert_eq!(by_id("partial-jid").status, "partial");
        assert_eq!(by_id("await-jid").status, "awaiting_confirmation");
        // awaiting/partial are not active and the worker only promotes pending.
        assert!(!loaded
            .iter()
            .any(|j| j.id == "legacy-cloud-running" && j.status == "pending"));
        assert!(!loaded
            .iter()
            .any(|j| j.id == "partial-jid" && j.status == "pending"));
    }

    #[test]
    fn user_cancel_intent_survives_hard_exit_and_is_not_resurrected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("retranscription_queue.json");
        let mut state = QueueState {
            queue_file: Some(path.clone()),
            ..Default::default()
        };
        state.jobs.push_back(job("job-1", "rec-1", "running"));
        state.running_id = Some("job-1".to_string());

        // Simulate the durable mutation mark_cancelled performs.
        let outcome = apply_user_cancellation(&mut state, Some("job-1")).unwrap();
        assert_eq!(outcome.cancel_running_job_id.as_deref(), Some("job-1"));
        assert_eq!(
            state.jobs[0].status, "running",
            "status only flips when the future returns"
        );
        assert!(
            state.jobs[0].cancel_requested,
            "cancel intent must be persisted on the row"
        );
        assert_eq!(state.active_cancel_reason, Some(CancellationReason::User));
        write_queue_atomic(&path, &state.jobs).unwrap();

        // Hard exit right here, BEFORE the executor is signalled: read the raw
        // file back exactly like init does on the next process start.
        let raw = std::fs::read_to_string(&path).unwrap();
        let persisted: Vec<RetranscriptionJob> = serde_json::from_str(&raw).unwrap();
        assert_eq!(persisted[0].status, "running");
        assert!(persisted[0].cancel_requested);

        let (loaded, stats, changed) = normalize_loaded_jobs(persisted);
        assert!(changed);
        assert_eq!(loaded[0].status, "cancelled");
        assert!(!loaded[0].cancel_requested);
        assert_eq!(loaded[0].pause_reason, None);
        assert_eq!(stats.restored_cancellation, 1);
        assert!(
            !loaded.iter().any(|j| j.status == "pending"),
            "a durably cancelled job must never be auto-resumed"
        );
    }

    #[test]
    fn cancellation_persist_failure_returns_error_and_leaves_state_unchanged() {
        let _global = global_queue_lock();
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, b"x").unwrap();
        // parent of the queue file is a regular file -> create_dir_all fails.
        let bad_queue_path = blocker.join("retranscription_queue.json");
        {
            let mut state = QUEUE.lock().unwrap();
            *state = QueueState::default();
            state.queue_file = Some(bad_queue_path.clone());
            state.readiness = QueueReadiness::Ready;
            state.jobs.push_back(job("job-1", "rec-1", "running"));
            state.running_id = Some("job-1".to_string());
        }
        let error = mutate_and_persist(|state| apply_user_cancellation(state, Some("job-1")))
            .expect_err("persist failure must surface");
        assert!(!error.is_empty());
        {
            let state = QUEUE.lock().unwrap();
            assert_eq!(state.jobs[0].status, "running");
            assert!(
                !state.jobs[0].cancel_requested,
                "failed cancel must not be accepted"
            );
            assert_eq!(state.active_cancel_reason, None);
            assert_eq!(state.running_id.as_deref(), Some("job-1"));
        }
        *QUEUE.lock().unwrap() = QueueState::default();
    }

    #[test]
    fn cancel_wins_over_recording_pause_and_batch_cancel_persists_every_target() {
        let mut state = QueueState::default();
        state.jobs.push_back(job("pending-1", "a", "pending"));
        state.jobs.push_back(job("running-1", "b", "running"));
        state.jobs.push_back(job("done-1", "c", "completed"));
        state.running_id = Some("running-1".to_string());

        // Recording pause requested first...
        assert!(request_recording_pause(&mut state, "running-1"));
        assert_eq!(state.jobs[1].pause_reason.as_deref(), Some("recording"));
        // ...then the user explicitly cancels everything.
        let outcome = apply_user_cancellation(&mut state, None).unwrap();
        assert_eq!(outcome.cancelled_pending, vec!["a".to_string()]);
        assert_eq!(outcome.cancel_running_job_id.as_deref(), Some("running-1"));
        assert_eq!(state.active_cancel_reason, Some(CancellationReason::User));
        assert_eq!(state.jobs[0].status, "cancelled");
        assert_eq!(state.jobs[1].status, "running");
        assert!(state.jobs[1].cancel_requested);
        assert_eq!(state.jobs[1].pause_reason, None);
        assert_eq!(state.jobs[2].status, "completed");
        // A late recording pause cannot undo the user cancel.
        assert!(!request_recording_pause(&mut state, "running-1"));
        assert_eq!(
            finish_running_job(&mut state, "running-1", JobCompletion::Cancelled).as_deref(),
            Some("cancelled")
        );
        assert!(!state.jobs[1].cancel_requested);

        // Batch persistence: reloading the written file yields the same
        // terminal/pending state (and running cancel is restored as cancelled).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        write_queue_atomic(&path, &state.jobs).unwrap();
        let persisted: Vec<RetranscriptionJob> =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let (loaded, stats, _) = normalize_loaded_jobs(persisted);
        // The running job was already terminal cancelled when this snapshot was
        // written (finish_running_job cleared cancel_requested); nothing pending.
        assert_eq!(stats.restored_cancellation, 0);
        assert_eq!(loaded[0].status, "cancelled");
        assert_eq!(loaded[1].status, "cancelled");
        assert_eq!(loaded[2].status, "completed");
    }

    #[test]
    fn terminal_event_partial_and_awaiting_confirmation_are_distinct() {
        let success: Result<(), &str> = Ok(());
        let failure: Result<(), &str> = Err("late engine error");
        assert_eq!(
            terminal_event_kind(Some("partial"), &success),
            Some(TerminalEventKind::Partial)
        );
        assert_eq!(terminal_event_kind(Some("partial"), &failure), None);
        assert_eq!(
            terminal_event_kind(Some("awaiting_confirmation"), &success),
            None
        );
        assert_eq!(
            terminal_event_kind(Some("awaiting_confirmation"), &failure),
            None
        );
    }

    #[test]
    fn partial_completion_is_classified_separately_from_success_and_failure() {
        let partial = crate::audio::retranscription::RetranscriptionResult {
            meeting_id: "rec".to_string(),
            segments_count: 1,
            duration_seconds: 10.0,
            language: None,
            elapsed_seconds: 1.0,
            warnings: vec![],
            partial: true,
            failed_chunks: vec![1],
            missing_ranges: vec![crate::audio::retranscription::MissingRange {
                start_ms: 4000.0,
                end_ms: 6000.0,
            }],
            partial_result_path: Some("/tmp/partial.json".to_string()),
        };
        let completion = classify_completion(&Ok(partial.clone()));
        match completion {
            JobCompletion::Partial {
                failed_chunks,
                missing_ranges,
                partial_result_path,
            } => {
                assert_eq!(failed_chunks, vec![1]);
                assert_eq!(missing_ranges.len(), 1);
                assert_eq!(partial_result_path.as_deref(), Some("/tmp/partial.json"));
            }
            other => panic!("expected Partial, got {other:?}"),
        }
        let mut complete = partial;
        complete.partial = false;
        complete.failed_chunks.clear();
        complete.missing_ranges.clear();
        complete.partial_result_path = None;
        assert!(matches!(
            classify_completion(&Ok(complete)),
            JobCompletion::Success
        ));
        assert!(matches!(
            classify_completion(&Err(anyhow::anyhow!(
                crate::audio::retranscription::CANCELLED_SENTINEL
            ))),
            JobCompletion::Cancelled
        ));
        assert!(matches!(
            classify_completion(&Err(anyhow::anyhow!("boom"))),
            JobCompletion::Failed(_)
        ));
    }

    // ────────────────────────────────────────────────────────────────────────
    // P0-2 TTL consistency: stale new-format cloud checkpoints park for
    // confirmation; local jobs remain age-independent.
    // ────────────────────────────────────────────────────────────────────────

    fn new_format_cloud_job(id: &str) -> RetranscriptionJob {
        let mut j = job(id, "rec-ttl", "pending");
        j.provider = Some("remote".to_string());
        j.model = Some("doubao-asr".to_string());
        j.resume_version = crate::audio::retranscription::RETRANSCRIPTION_RESUME_VERSION;
        j
    }

    #[test]
    fn checkpoint_age_policy_parks_stale_cloud_but_fresh_cloud_and_local_auto_resume() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-19T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let fresh_stamp = (now - chrono::Duration::hours(1)).to_rfc3339();
        let stale_stamp = (now - chrono::Duration::days(8)).to_rfc3339();
        assert!(crate::audio::retranscription::checkpoint_created_at_is_fresh(&fresh_stamp, now));
        assert!(!crate::audio::retranscription::checkpoint_created_at_is_fresh(&stale_stamp, now));
        assert!(!crate::audio::retranscription::checkpoint_created_at_is_fresh("not-a-date", now));
        assert!(
            !crate::audio::retranscription::checkpoint_created_at_is_fresh(
                &(now + chrono::Duration::hours(1)).to_rfc3339(),
                now
            )
        );

        let fresh_cloud = new_format_cloud_job("fresh-cloud");
        let stale_cloud = new_format_cloud_job("stale-cloud");
        let mut stale_local = job("stale-local", "rec-local", "pending");
        stale_local.resume_version = crate::audio::retranscription::RETRANSCRIPTION_RESUME_VERSION;
        let legacy_cloud = legacy_cloud_job("legacy-cloud", "pending");
        // Normalization runs first on load (legacy cloud becomes awaiting_confirmation).
        let (mut jobs, _stats, _changed) = normalize_loaded_jobs(vec![
            fresh_cloud.clone(),
            stale_cloud.clone(),
            stale_local.clone(),
            legacy_cloud.clone(),
        ]);
        let mut calls: Vec<String> = Vec::new();
        let parked = park_blocked_cloud_checkpoints(&mut jobs, now, |job_id, _attempted| {
            calls.push(job_id.to_string());
            let created_at = match job_id {
                "fresh-cloud" => &fresh_stamp,
                "stale-cloud" => &stale_stamp,
                _ => return None,
            };
            if crate::audio::retranscription::checkpoint_created_at_is_fresh(created_at, now) {
                None
            } else {
                Some("checkpoint_stale")
            }
        });
        assert_eq!(parked, 1);
        assert_eq!(
            calls,
            vec!["fresh-cloud".to_string(), "stale-cloud".to_string()]
        );
        // Fresh new-format cloud checkpoint keeps auto-resuming.
        assert_eq!(jobs[0].status, "pending");
        // Stale one is parked (not active, no dispatch) with the machine code.
        assert_eq!(jobs[1].status, "awaiting_confirmation");
        assert_eq!(jobs[1].pause_reason.as_deref(), Some("checkpoint_stale"));
        assert!(!is_active_job_status(&jobs[1].status));
        // Local job auto-resumes regardless of age (never even checked).
        assert_eq!(jobs[2].status, "pending");
        // Legacy cloud was already parked by normalize_loaded_jobs and is untouched.
        assert_eq!(jobs[3].status, "awaiting_confirmation");
        assert_eq!(
            jobs[3].pause_reason.as_deref(),
            Some("legacy_unknown_billing")
        );
    }

    fn is_active_job_status(status: &str) -> bool {
        matches!(status, "pending" | "running")
    }

    #[test]
    fn confirming_a_stale_checkpoint_starts_a_fresh_epoch() {
        let mut job = new_format_cloud_job("stale-confirmed");
        job.status = "awaiting_confirmation".to_string();
        job.pause_reason = Some("checkpoint_stale".to_string());
        job.resume_epoch = 0;
        job.failed_chunks = vec![1];
        job.result_status = Some("awaiting_confirmation".to_string());
        job.attempt_started = true;
        let binding = crate::audio::retranscription::ServiceBinding {
            endpoint: "https://gw.example".to_string(),
            provider: "remote".to_string(),
            model: "doubao-asr".to_string(),
            language: Some("zh".to_string()),
            slicing_version: Some(1),
        };
        apply_confirmed_resume(
            &mut job,
            Some("acct-new".to_string()),
            Some(binding.clone()),
        )
        .unwrap();
        assert_eq!(job.status, "pending");
        assert_eq!(
            job.resume_epoch, 1,
            "epoch bump makes all derived shard ids new"
        );
        assert!(
            !job.attempt_started,
            "confirmed fresh epoch clears the dispatch marker"
        );
        assert_eq!(job.account_binding.as_deref(), Some("acct-new"));
        assert_eq!(job.service_binding, Some(binding));
        assert_eq!(job.pause_reason, None);
        assert_eq!(job.result_status, None);
        assert!(job.failed_chunks.is_empty());
        assert_eq!(
            job.resume_version,
            crate::audio::retranscription::RETRANSCRIPTION_RESUME_VERSION
        );
        // Only awaiting_confirmation jobs may be confirmed.
        assert!(apply_confirmed_resume(&mut job, None, None).is_err());
    }

    // ────────────────────────────────────────────────────────────────────────
    // Independent review rework regressions (P0-2 / P1-1)
    // ────────────────────────────────────────────────────────────────────────

    #[test]
    fn independent_review_missing_checkpoint_parks_new_format_running_cloud() {
        let temp = tempfile::tempdir().unwrap();
        let mut j = job("job-old", "rec", "running");
        j.provider = Some("remote".into());
        j.model = Some("doubao-asr".into());
        j.created_at = "2025-01-01T00:00:00Z".into();
        let (mut loaded, _, _) = normalize_loaded_jobs(vec![j]);
        assert!(
            loaded[0].attempt_started,
            "a persisted running row implies dispatch intent"
        );
        let now = chrono::Utc::now();
        let parked = park_blocked_cloud_checkpoints(&mut loaded, now, |id, attempted| {
            crate::audio::retranscription::checkpoint_auto_resume_block(
                temp.path(),
                id,
                now,
                attempted,
            )
        });
        assert_eq!(parked, 1);
        assert_eq!(loaded[0].status, "awaiting_confirmation");
        assert_eq!(
            loaded[0].pause_reason.as_deref(),
            Some("checkpoint_missing")
        );
    }

    #[test]
    fn never_attempted_fresh_cloud_may_start_while_attempted_missing_checkpoint_parks() {
        let temp = tempfile::tempdir().unwrap();
        let now = chrono::Utc::now();
        let mut fresh = job("job-fresh", "rec-fresh", "pending");
        fresh.provider = Some("remote".into());
        fresh.model = Some("doubao-asr".into());
        fresh.attempt_started = false;
        let (mut loaded, _, _) = normalize_loaded_jobs(vec![fresh]);
        let parked = park_blocked_cloud_checkpoints(&mut loaded, now, |id, attempted| {
            crate::audio::retranscription::checkpoint_auto_resume_block(
                temp.path(),
                id,
                now,
                attempted,
            )
        });
        assert_eq!(parked, 0);
        assert_eq!(loaded[0].status, "pending");
        // Crash after `running + attempt_started` was persisted but before any
        // checkpoint was created: restart must park, never auto-create new ids.
        let mut crashed = job("job-crashed", "rec-crashed", "running");
        crashed.provider = Some("remote".into());
        crashed.model = Some("doubao-asr".into());
        crashed.resume_version = crate::audio::retranscription::RETRANSCRIPTION_RESUME_VERSION;
        let (mut loaded, _, _) = normalize_loaded_jobs(vec![crashed]);
        let parked = park_blocked_cloud_checkpoints(&mut loaded, now, |id, attempted| {
            crate::audio::retranscription::checkpoint_auto_resume_block(
                temp.path(),
                id,
                now,
                attempted,
            )
        });
        assert_eq!(parked, 1);
        assert_eq!(loaded[0].status, "awaiting_confirmation");
        assert_eq!(
            loaded[0].pause_reason.as_deref(),
            Some("checkpoint_missing")
        );
    }

    #[test]
    fn independent_review_no_persist_path_rejects_cancel_without_accepting_it() {
        let _global = global_queue_lock();
        {
            let mut state = QUEUE.lock().unwrap();
            *state = QueueState::default();
            state.jobs.push_back(job("a", "b", "running"));
            state.running_id = Some("a".to_string());
        }
        // Uninitialized queue (the independent probe's state) is rejected.
        let result = mutate_and_persist(|q| request_user_cancellation(q, Some("a")));
        assert!(result.is_err());
        assert!(result.unwrap_err().starts_with("queue_not_ready"));
        assert!(!QUEUE.lock().unwrap().jobs[0].cancel_requested);
        // Even a Ready queue without a persistence path must not accept cancel.
        QUEUE.lock().unwrap().readiness = QueueReadiness::Ready;
        let result = mutate_and_persist(|q| request_user_cancellation(q, Some("a")));
        assert!(result.is_err());
        assert!(result.unwrap_err().starts_with("queue_not_ready"));
        {
            let state = QUEUE.lock().unwrap();
            assert_eq!(state.jobs[0].status, "running");
            assert!(!state.jobs[0].cancel_requested);
            assert_eq!(state.active_cancel_reason, None);
            assert_eq!(state.running_id.as_deref(), Some("a"));
        }
        *QUEUE.lock().unwrap() = QueueState::default();
    }

    #[test]
    fn queue_ready_gate_rejects_archive_claims_before_init() {
        let _global = global_queue_lock();
        *QUEUE.lock().unwrap() = QueueState::default();
        let error = match try_claim_recordings_for_archive(&["rec-1".to_string()]) {
            Ok(_) => panic!("uninitialized queue must reject claims"),
            Err(e) => e,
        };
        assert!(error.starts_with("queue_not_ready"), "{error}");
    }

    #[test]
    fn archive_claim_blocks_enqueue_and_second_claim_until_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let _ready = install_test_queue_ready(dir.path().join("queue.json"), Vec::new()).unwrap();
        let ids = vec!["rec-1".to_string()];
        let claim = try_claim_recordings_for_archive(&ids).unwrap();
        assert!(claim.contains("rec-1"));
        assert!(!claim.contains("rec-2"));
        match try_claim_recordings_for_archive(&ids) {
            Err(e) => assert_eq!(e, "recording_claimed:rec-1"),
            Ok(_) => panic!("second concurrent claim must fail immediately"),
        }
        // Enqueue of a claimed recording is skipped consistently.
        let skipped = mutate_and_persist(|state| {
            Ok(enqueue_into_state(state, vec![request("rec-1", "manual")]))
        })
        .unwrap();
        assert_eq!(skipped.enqueued, 0);
        assert_eq!(skipped.skipped, 1);
        // Dropping the guard releases the claim atomically.
        drop(claim);
        let enqueued = mutate_and_persist(|state| {
            Ok(enqueue_into_state(state, vec![request("rec-1", "manual")]))
        })
        .unwrap();
        assert_eq!(enqueued.enqueued, 1);
        // A pending retranscription job now blocks a new archive claim.
        match try_claim_recordings_for_archive(&ids) {
            Err(e) => assert_eq!(e, "recording_busy:rec-1"),
            Ok(_) => panic!("unresolved retranscription job must block archive claim"),
        }
    }

    #[test]
    fn await_and_partial_can_be_cancelled_and_dismissed() {
        let mut state = QueueState::default();
        state
            .jobs
            .push_back(job("await-jid", "rec-a", "awaiting_confirmation"));
        state.jobs.push_back(job("partial-jid", "rec-b", "partial"));
        let outcome = apply_user_cancellation(&mut state, None).unwrap();
        assert_eq!(outcome.cancelled_pending.len(), 2);
        assert!(outcome.cancel_running_job_id.is_none());
        for job in &state.jobs {
            assert_eq!(job.status, "cancelled");
            assert_eq!(job.pause_reason, None);
            assert_eq!(job.result_status.as_deref(), Some("cancelled"));
        }
    }

    #[test]
    fn queue_cleanup_retires_only_completed_or_orphan_checkpoints() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for id in ["done", "pending", "partial", "awaiting", "orphan"] {
            std::fs::write(root.join(format!("{id}.json")), b"{}").unwrap();
        }
        let mut jobs = VecDeque::new();
        jobs.push_back(job("done", "r1", "completed"));
        jobs.push_back(job("pending", "r2", "pending"));
        jobs.push_back(job("partial", "r3", "partial"));
        jobs.push_back(job("awaiting", "r4", "awaiting_confirmation"));
        cleanup_terminal_checkpoints(root, &jobs);
        assert!(
            !root.join("done.json").exists(),
            "completed checkpoint retired after terminal persist"
        );
        assert!(
            !root.join("orphan.json").exists(),
            "orphan/retired checkpoint pruned"
        );
        assert!(
            root.join("pending.json").exists(),
            "unresolved pending checkpoint MUST be retained"
        );
        assert!(
            root.join("partial.json").exists(),
            "partial checkpoint MUST be retained for retry"
        );
        assert!(
            root.join("awaiting.json").exists(),
            "awaiting checkpoint MUST be retained"
        );
    }

    #[test]
    fn corrupt_queue_file_is_copied_to_backup_and_original_is_preserved() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("retranscription_queue.json");
        std::fs::write(&path, b"this is not json").unwrap();
        let backup = preserve_corrupt_queue_file(&path).expect("backup copy");
        assert!(backup.exists());
        assert_ne!(backup, path);
        assert_eq!(std::fs::read(&path).unwrap(), b"this is not json");
        assert_eq!(std::fs::read(&backup).unwrap(), b"this is not json");
    }

    #[test]
    fn init_write_probe_rejects_non_writable_path() {
        let temp = tempfile::tempdir().unwrap();
        let blocker = temp.path().join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        assert!(probe_writable_dir(&blocker).is_err());
        assert!(probe_writable_dir(&temp.path().join("new-dir")).is_ok());
        assert!(temp.path().join("new-dir").is_dir());
    }

    #[test]
    fn failed_recoverable_output_job_is_retryable_and_exposes_recovery_path() {
        // classify_completion maps the structured recoverable error to the
        // failed+result_status="recoverable"+partial_result_path job state.
        let err = anyhow::Error::new(crate::audio::retranscription::RecoverableOutputError {
            sidecar_path: std::path::PathBuf::from("/tmp/job-sidecar.json"),
            detail: "canonical output blocked".to_string(),
        });
        let result: Result<crate::audio::retranscription::RetranscriptionResult, anyhow::Error> =
            Err(err);
        let completion = classify_completion(&result);
        match completion {
            JobCompletion::RecoverableOutput(path) => {
                assert_eq!(path, "/tmp/job-sidecar.json")
            }
            other => panic!("expected RecoverableOutput, got {other:?}"),
        }
        let mut state = QueueState::default();
        state.jobs.push_back(job("job-rec", "rec", "running"));
        state.running_id = Some("job-rec".to_string());
        let status = finish_running_job(
            &mut state,
            "job-rec",
            JobCompletion::RecoverableOutput("/tmp/job-sidecar.json".to_string()),
        );
        assert_eq!(status.as_deref(), Some("failed"));
        let finished = &state.jobs[0];
        assert_eq!(finished.status, "failed");
        assert_eq!(finished.result_status.as_deref(), Some("recoverable"));
        assert_eq!(
            finished.partial_result_path.as_deref(),
            Some("/tmp/job-sidecar.json"),
            "frontend can key the local recovery entry on this pair"
        );
        assert_eq!(finished.error, None);
        assert!(
            is_retryable_result_job(finished),
            "retry_failed accepts this failed job"
        );
        let mut plain_failed = finished.clone();
        plain_failed.result_status = Some("failed".to_string());
        plain_failed.partial_result_path = None;
        assert!(!is_retryable_result_job(&plain_failed));
        let mut partial = finished.clone();
        partial.status = "partial".to_string();
        partial.result_status = Some("partial".to_string());
        assert!(is_retryable_result_job(&partial));
    }

    #[test]
    fn local_output_recovery_updates_persisted_job_shape_without_network() {
        let mut full = job("job-full", "rec-full", "failed");
        full.result_status = Some("recoverable".to_string());
        full.partial_result_path = Some("/tmp/sidecar-full.json".to_string());
        full.failed_chunks = vec![1];
        full.missing_ranges = vec![crate::audio::retranscription::MissingRange {
            start_ms: 1000.0,
            end_ms: 2000.0,
        }];
        apply_local_recovery_outcome(&mut full, false).unwrap();
        assert_eq!(full.status, "completed");
        assert_eq!(full.result_status.as_deref(), Some("complete"));
        assert!(full.partial_result_path.is_none());
        assert!(full.failed_chunks.is_empty() && full.missing_ranges.is_empty());
        assert_eq!(full.error, None);
        assert!(!is_retryable_result_job(&full));
        // Repeating on an already-completed job is harmless.
        apply_local_recovery_outcome(&mut full, false).unwrap();
        assert_eq!(full.status, "completed");

        let mut partial = job("job-partial", "rec-partial", "partial");
        partial.result_status = Some("recoverable".to_string());
        partial.partial_result_path = Some("/tmp/sidecar-partial.json".to_string());
        partial.failed_chunks = vec![1];
        partial.missing_ranges = vec![crate::audio::retranscription::MissingRange {
            start_ms: 2000.0,
            end_ms: 4000.0,
        }];
        apply_local_recovery_outcome(&mut partial, true).unwrap();
        assert_eq!(partial.status, "partial");
        assert_eq!(partial.result_status.as_deref(), Some("partial"));
        assert!(partial.partial_result_path.is_none());
        assert_eq!(partial.failed_chunks, vec![1]);
        assert_eq!(partial.missing_ranges.len(), 1);
        assert!(is_retryable_result_job(&partial));

        let mut active = job("job-active", "rec-active", "running");
        assert!(apply_local_recovery_outcome(&mut active, false).is_err());
        assert_eq!(active.status, "running");
    }

    #[test]
    fn review2_cloud_start_and_confirm_loops_fresh_epoch() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("queue.json");
        let _guard = install_test_queue_ready(path.clone(), vec![]).unwrap();
        crate::audio::retranscription::set_test_remote_env(Some(
            crate::audio::retranscription::TestRemoteEnv {
                license: "review2-license-A".to_string(),
                endpoint: "http://127.0.0.1:9".to_string(),
                offline_model: "doubao-asr".to_string(),
                enabled: true,
            },
        ));
        let mut req = request("rec", "manual");
        req.provider = Some("remote".into());
        req.model = Some("doubao-asr".into());
        mutate_and_persist(|q| Ok(enqueue_into_state(q, vec![req]))).unwrap();
        let mut passed = false;
        for round in 0..2 {
            let (job, root, prior_attempt) = promote_next_pending_job().unwrap().unwrap();
            let disk: Vec<RetranscriptionJob> =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert!(disk[0].attempt_started, "disk dispatch intent must be true");
            assert_eq!(
                prior_attempt,
                round > 0,
                "prior attempt distinguishes fresh claim vs previous attempts"
            );
            let context = crate::audio::retranscription::RetranscriptionRunContext {
                job_id: job.id.clone(),
                checkpoint_root: root,
                resume_epoch: job.resume_epoch,
                prior_attempt_started: prior_attempt,
                account_binding: job.account_binding.clone(),
                service_binding: job.service_binding.clone(),
            };
            let outcome = crate::audio::retranscription::review2_preflight(context);
            if outcome.is_ok() {
                passed = true;
                break;
            }
            let reason = crate::audio::retranscription::resume_block_reason(&outcome.unwrap_err())
                .unwrap()
                .to_string();
            mutate_and_persist(|q| {
                finish_running_job(q, &job.id, JobCompletion::AwaitingConfirmation(reason));
                let j = &mut q.jobs[0];
                apply_confirmed_resume(j, job.account_binding.clone(), job.service_binding.clone())
            })
            .unwrap();
        }
        assert!(
            passed,
            "fresh cloud first claim (and confirmed epoch) must preflight Ok"
        );
        crate::audio::retranscription::set_test_remote_env(None);
    }

    #[test]
    fn confirm_durable_persists_state_before_cleanup_and_failed_write_keeps_old_progress() {
        crate::audio::retranscription::set_test_remote_env(Some(
            crate::audio::retranscription::TestRemoteEnv {
                license: "review2-license-A".to_string(),
                endpoint: "http://127.0.0.1:9".to_string(),
                offline_model: "doubao-asr".to_string(),
                enabled: true,
            },
        ));
        let tmp = tempfile::tempdir().unwrap();
        let queue_path = tmp.path().join("queue.json");
        let cp_root = tmp
            .path()
            .join(crate::audio::retranscription::CHECKPOINT_DIR_NAME);
        std::fs::create_dir_all(&cp_root).unwrap();
        let mut j = new_format_cloud_job("confirm-jid");
        j.status = "awaiting_confirmation".to_string();
        j.pause_reason = Some("account_mismatch".to_string());
        j.attempt_started = true;
        j.resume_epoch = 0;
        let cp_file = cp_root.join("confirm-jid.json");
        std::fs::write(&cp_file, b"{\"old\":true}").unwrap();
        let _guard = install_test_queue_ready(queue_path.clone(), vec![j]).unwrap();

        // Force the queue snapshot write to fail: state/checkpoint must stay.
        let bad = tmp.path().join("blocked").join("queue.json");
        std::fs::write(tmp.path().join("blocked"), b"x").unwrap();
        QUEUE.lock().unwrap().queue_file = Some(bad);
        let err = confirm_job_durable("confirm-jid", false).expect_err("persist failure must Err");
        assert!(!err.is_empty());
        {
            let state = QUEUE.lock().unwrap();
            assert_eq!(state.jobs[0].status, "awaiting_confirmation");
            assert_eq!(state.jobs[0].resume_epoch, 0);
            assert!(state.jobs[0].attempt_started);
        }
        assert!(
            cp_file.exists(),
            "failed confirm must not delete old checkpoint"
        );
        // Restore a writable path and confirm: epoch+1/attempt false persisted
        // FIRST, then old checkpoint file is cleaned up.
        QUEUE.lock().unwrap().queue_file = Some(queue_path.clone());
        confirm_job_durable("confirm-jid", false).unwrap();
        let state = QUEUE.lock().unwrap();
        assert_eq!(state.jobs[0].status, "pending");
        assert_eq!(state.jobs[0].resume_epoch, 1);
        assert!(!state.jobs[0].attempt_started);
        assert!(
            !cp_file.exists(),
            "old epoch checkpoint cleaned only after durable state"
        );
        let disk: Vec<RetranscriptionJob> =
            serde_json::from_slice(&std::fs::read(&queue_path).unwrap()).unwrap();
        assert_eq!(disk[0].resume_epoch, 1);
        assert_eq!(disk[0].status, "pending");
        assert!(!disk[0].attempt_started);
        crate::audio::retranscription::set_test_remote_env(None);
    }

    #[test]
    fn review2_recoverable_can_be_superseded() {
        let mut q = QueueState::default();
        let mut old = job("job-full", "rec-full", "failed");
        old.result_status = Some("recoverable".into());
        old.partial_result_path = Some("job-full.sidecar".into());
        q.jobs.push_back(old);
        let new = enqueue_into_state(&mut q, vec![request("rec-full", "manual")]);
        assert_eq!(new.enqueued, 0);
        assert!(is_unresolved_job(&q.jobs[0]));
    }

    #[test]
    fn review2_recoverable_retention() {
        let mut q = QueueState::default();
        let mut old = job("job-full", "rec-full", "failed");
        old.result_status = Some("recoverable".into());
        old.partial_result_path = Some("job-full.sidecar".into());
        q.jobs.push_back(old);
        enqueue_into_state(
            &mut q,
            (0..200)
                .map(|i| request(&format!("other-{i}"), "manual"))
                .collect(),
        );
        let retained = q.jobs.iter().any(|j| j.id == "job-full");
        assert!(retained, "recoverable job must survive 200-entry pruning");
    }

    #[test]
    fn review2_partial_recovery_indicator_separates_sidecar_from_display_partial() {
        let mut q = QueueState::default();
        q.jobs.push_back(job("job-p", "rec-p", "running"));
        let c = JobCompletion::Partial {
            failed_chunks: vec![1],
            missing_ranges: vec![],
            partial_result_path: Some("partial_recovery/job-p.json".into()),
        };
        finish_running_job(&mut q, "job-p", c);
        assert_eq!(q.jobs[0].result_status.as_deref(), Some("recoverable"));
        assert_eq!(q.jobs[0].status, "partial");

        let mut q2 = QueueState::default();
        q2.jobs.push_back(job("job-d", "rec-d", "running"));
        let display = JobCompletion::Partial {
            failed_chunks: vec![1],
            missing_ranges: vec![],
            partial_result_path: Some("transcripts_offline.partial.json".into()),
        };
        finish_running_job(&mut q2, "job-d", display);
        assert_eq!(
            q2.jobs[0].result_status.as_deref(),
            Some("partial"),
            "display-only partial file is NOT locally recoverable"
        );
    }

    #[test]
    fn recovery_claim_blocks_enqueue_and_archive_until_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        let mut j = job("job-rec", "rec-rec", "partial");
        j.result_status = Some("recoverable".to_string());
        j.partial_result_path = Some("partial_recovery/job-rec.json".to_string());
        let _guard = install_test_queue_ready(tmp.path().join("queue.json"), vec![j]).unwrap();
        let claim = try_claim_recording_for_recovery("rec-rec", "job-rec").unwrap();
        let mut skipped = 0;
        mutate_and_persist(|q| {
            skipped = enqueue_into_state(q, vec![request("rec-rec", "manual")]).skipped;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            skipped, 1,
            "enqueue must be skipped while recovery claim active"
        );
        assert!(try_claim_recordings_for_archive(&["rec-rec".to_string()])
            .unwrap_err()
            .starts_with("recording_claimed"));
        drop(claim);
        // After the claim drops, a new archive claim is still blocked by the
        // unresolved (recoverable) job itself.
        assert!(try_claim_recordings_for_archive(&["rec-rec".to_string()])
            .unwrap_err()
            .starts_with("recording_busy"));
    }

    #[test]
    fn abandon_recovery_is_single_job_durable_and_frees_recording() {
        let tmp = tempfile::tempdir().unwrap();
        let queue_path = tmp.path().join("queue.json");
        let root = tmp
            .path()
            .join(crate::audio::retranscription::CHECKPOINT_DIR_NAME);
        let sidecar = crate::audio::retranscription::recovery_sidecar_path(&root, "job-ab");
        std::fs::create_dir_all(sidecar.parent().unwrap()).unwrap();
        std::fs::write(&sidecar, b"{\"job_id\":\"job-ab\"}").unwrap();
        let mut ab = job("job-ab", "rec-ab", "failed");
        ab.result_status = Some("recoverable".into());
        ab.partial_result_path = Some(sidecar.to_string_lossy().to_string());
        let mut other = job("job-other", "rec-other", "completed");
        other.result_status = Some("complete".into());
        let _q = install_test_queue_ready(queue_path.clone(), vec![ab, other]).unwrap();
        let ab_ckpt =
            crate::audio::retranscription::retranscription_checkpoint_path_for_job(&root, "job-ab");
        let other_ckpt = crate::audio::retranscription::retranscription_checkpoint_path_for_job(
            &root,
            "job-other",
        );
        std::fs::create_dir_all(ab_ckpt.parent().unwrap()).unwrap();
        std::fs::write(&ab_ckpt, b"ab").unwrap();
        std::fs::write(&other_ckpt, b"other").unwrap();

        let info = abandon_retranscription_recovery_durable("job-ab").unwrap();
        assert_eq!(info.job_id, "job-ab");
        assert_eq!(info.status, "abandoned");
        assert!(info.removed_sidecar && info.removed_checkpoint);
        assert!(info.protected_official_outputs && info.other_jobs_untouched);
        assert_eq!(
            info.affected_sidecar_path.as_deref(),
            Some(sidecar.to_string_lossy().as_ref())
        );
        assert!(!sidecar.exists());
        assert!(!ab_ckpt.exists());
        assert!(
            other_ckpt.exists(),
            "other job checkpoint must be untouched"
        );
        let snap = recovery_job_snapshot("job-ab").unwrap().unwrap();
        assert_eq!(snap.status, "cancelled");
        assert_eq!(snap.result_status.as_deref(), Some("abandoned"));
        assert_eq!(snap.partial_result_path, None);
        // Idempotent second call.
        let again = abandon_retranscription_recovery_durable("job-ab").unwrap();
        assert!(!again.removed_sidecar && !again.removed_checkpoint);
        // Recording is free for a new task (no unresolved job remains).
        let (enqueued, skipped) = mutate_and_persist(|state| {
            let r = enqueue_into_state(state, vec![request("rec-ab", "manual")]);
            Ok((r.enqueued, r.skipped))
        })
        .unwrap();
        assert_eq!((enqueued, skipped), (1, 0));
    }

    #[test]
    fn abandon_persist_failure_keeps_recoverable_state_and_files() {
        let tmp = tempfile::tempdir().unwrap();
        let queue_path = tmp.path().join("queue.json");
        let root = tmp
            .path()
            .join(crate::audio::retranscription::CHECKPOINT_DIR_NAME);
        let sidecar = crate::audio::retranscription::recovery_sidecar_path(&root, "job-ab");
        std::fs::create_dir_all(sidecar.parent().unwrap()).unwrap();
        std::fs::write(&sidecar, b"{}").unwrap();
        let mut ab = job("job-ab", "rec-ab", "partial");
        ab.result_status = Some("recoverable".into());
        ab.partial_result_path = Some(sidecar.to_string_lossy().to_string());
        let _q = install_test_queue_ready(queue_path.clone(), vec![ab]).unwrap();
        let ckpt =
            crate::audio::retranscription::retranscription_checkpoint_path_for_job(&root, "job-ab");
        std::fs::create_dir_all(ckpt.parent().unwrap()).unwrap();
        std::fs::write(&ckpt, b"x").unwrap();
        let blocker = tmp.path().join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        set_test_queue_file_path(blocker.join("queue.json"));
        let err = abandon_retranscription_recovery_durable("job-ab").unwrap_err();
        assert!(!err.is_empty());
        let snap = recovery_job_snapshot("job-ab").unwrap().unwrap();
        assert_eq!(snap.status, "partial");
        assert_eq!(snap.result_status.as_deref(), Some("recoverable"));
        assert!(sidecar.exists() && ckpt.exists());
        set_test_queue_file_path(queue_path.clone());
        let info = abandon_retranscription_recovery_durable("job-ab").unwrap();
        assert!(info.removed_sidecar && info.removed_checkpoint);
        assert!(!sidecar.exists() && !ckpt.exists());
    }

    #[test]
    fn isolation_registry_replace_all_skips_isolated_but_promotes_healthy_job() {
        let tmp = tempfile::tempdir().unwrap();
        let _q = install_test_queue_ready(tmp.path().join("queue.json"), vec![]).unwrap();
        set_isolated_recordings(vec![], vec!["/recordings/rec-iso/".to_string()]);
        assert!(is_recording_isolated("rec-iso", Some("/recordings/rec-iso")));
        let (enqueued, skipped) = mutate_and_persist(|state| {
            let r = enqueue_into_state(
                state,
                vec![request("rec-iso", "manual"), request("rec-ok", "manual")],
            );
            Ok((r.enqueued, r.skipped))
        })
        .unwrap();
        assert_eq!((enqueued, skipped), (1, 1));
        // Also register by recording id for archive-claim-by-id callers.
        set_isolated_recordings(
            vec!["rec-iso".to_string()],
            vec!["/recordings/rec-iso".to_string()],
        );
        assert!(try_claim_recordings_for_archive(&["rec-iso".to_string()])
            .unwrap_err()
            .starts_with("recording_isolated"));
        let healthy = promote_next_pending_job().unwrap().unwrap();
        assert_eq!(healthy.0.recording_id, "rec-ok");
        mutate_and_persist(|state| {
            state.jobs.push_back(job("iso-job", "rec-iso", "pending"));
            Ok(())
        })
        .unwrap();
        drop(healthy);
        // rec-ok is now running; the isolated pending job must not be promoted.
        assert!(promote_next_pending_job().unwrap().is_none());
        set_isolated_recordings(vec![], vec![]);
        assert!(!is_recording_isolated("rec-iso", Some("/recordings/rec-iso")));
    }

    #[test]
    fn single_enqueue_state_returns_real_job_or_stable_codes() {
        let iso = IsolationRegistry::default();
        let mut uninit = QueueState::default();
        assert_eq!(
            enqueue_single_into_state(&mut uninit, request("rec-a", "manual"), &iso),
            Err("queue_not_ready".to_string())
        );
        assert!(uninit.jobs.is_empty());
        uninit.readiness = QueueReadiness::Failed("corrupt".to_string());
        assert_eq!(
            enqueue_single_into_state(&mut uninit, request("rec-a", "manual"), &iso),
            Err("queue_failed".to_string())
        );
        assert!(uninit.jobs.is_empty());

        let mut state = QueueState {
            readiness: QueueReadiness::Ready,
            ..Default::default()
        };
        // Positive: real, non-empty job id backed by an actual pending job.
        let first_id = enqueue_single_into_state(&mut state, request("rec-ok", "manual"), &iso)
            .expect("healthy single enqueue succeeds");
        assert!(!first_id.is_empty());
        assert!(state
            .jobs
            .iter()
            .any(|j| j.id == first_id && j.recording_id == "rec-ok" && j.status == "pending"));
        let count_after_first = state.jobs.len();

        // Unresolved existing jobs -> recording_busy; completed history does not block.
        for status in ["pending", "running", "awaiting_confirmation", "partial"] {
            let mut s = QueueState {
                readiness: QueueReadiness::Ready,
                ..Default::default()
            };
            s.jobs.push_back(job("j1", "rec-busy", status));
            assert_eq!(
                enqueue_single_into_state(&mut s, request("rec-busy", "manual"), &iso),
                Err("recording_busy".to_string()),
                "status={status} must report recording_busy"
            );
            assert_eq!(s.jobs.len(), 1, "busy rejection must not insert a job");
        }
        let mut rec_failed = job("j-rec-fail", "rec-rec-fail", "failed");
        rec_failed.result_status = Some("recoverable".to_string());
        rec_failed.partial_result_path = Some("partial_recovery/j-rec-fail.json".to_string());
        let mut s = QueueState {
            readiness: QueueReadiness::Ready,
            ..Default::default()
        };
        s.jobs.push_back(rec_failed);
        assert_eq!(
            enqueue_single_into_state(&mut s, request("rec-rec-fail", "manual"), &iso),
            Err("recording_busy".to_string())
        );
        state.jobs.push_back(job("done-ok", "rec-done", "completed"));
        assert!(enqueue_single_into_state(&mut state, request("rec-done", "manual"), &iso).is_ok());

        // Archive claim -> recording_claimed.
        state.archive_claims.insert("rec-claimed".to_string());
        assert_eq!(
            enqueue_single_into_state(&mut state, request("rec-claimed", "manual"), &iso),
            Err("recording_claimed".to_string())
        );
        assert!(!state
            .jobs
            .iter()
            .any(|j| j.recording_id == "rec-claimed"));

        // Isolated by id or normalized folder -> recording_isolated (never skipped silently).
        let mut folders_only = HashSet::new();
        folders_only.insert("/recordings/rec-folder-iso".to_string());
        folders_only.insert("/recordings/rec-via-job".to_string());
        let custom_iso = IsolationRegistry {
            recording_ids: HashSet::from(["rec-id-iso".to_string()]),
            folders: folders_only,
        };
        assert_eq!(
            enqueue_single_into_state(&mut state, request("rec-id-iso", "manual"), &custom_iso),
            Err("recording_isolated".to_string())
        );
        assert_eq!(
            enqueue_single_into_state(&mut state, request("rec-folder-iso", "manual"), &custom_iso),
            Err("recording_isolated".to_string())
        );
        // Existing completed job carries the isolated folder even when caller passed an alias.
        let mut alias_job = job("j-alias", "rec-via-job", "completed");
        alias_job.folder_path = "/recordings/rec-via-job".to_string();
        state.jobs.push_back(alias_job);
        let mut alias_req = request("rec-via-job", "manual");
        alias_req.folder_path = "/somewhere/else/alias".to_string();
        assert_eq!(
            enqueue_single_into_state(&mut state, alias_req, &custom_iso),
            Err("recording_isolated".to_string())
        );
        assert!(!state
            .jobs
            .iter()
            .any(|j| j.id != "j-alias" && j.recording_id == "rec-via-job"));
        assert!(state.jobs.len() >= count_after_first);
    }

    #[test]
    fn enqueue_single_durable_persists_and_never_fakes_success_on_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let queue_path = tmp.path().join("queue.json");
        let _q = install_test_queue_ready(queue_path.clone(), vec![]).unwrap();

        let job_id = enqueue_single_durable(request("rec-real", "manual"))
            .expect("durable single enqueue succeeds");
        assert!(!job_id.trim().is_empty());
        assert!(jobs().iter().any(|j| j.id == job_id));
        let disk: Vec<RetranscriptionJob> =
            serde_json::from_slice(&std::fs::read(&queue_path).unwrap()).unwrap();
        assert_eq!(disk.len(), 1);
        assert_eq!(disk[0].id, job_id, "returned job_id must be durably persisted");

        // Folder-only isolation rejects without adding to memory or disk.
        set_isolated_recordings(vec![], vec!["/recordings/rec-folder-iso/".to_string()]);
        assert_eq!(
            enqueue_single_durable(request("rec-folder-iso", "manual")),
            Err("recording_isolated".to_string())
        );
        assert_eq!(
            enqueue_single_durable(request("rec-real", "manual")),
            Err("recording_busy".to_string())
        );
        let claim = try_claim_recordings_for_archive(&["rec-claimed".to_string()]).unwrap();
        assert_eq!(
            enqueue_single_durable(request("rec-claimed", "manual")),
            Err("recording_claimed".to_string())
        );
        drop(claim);
        let disk_after_rejects: Vec<RetranscriptionJob> =
            serde_json::from_slice(&std::fs::read(&queue_path).unwrap()).unwrap();
        assert_eq!(disk_after_rejects.len(), 1);

        // Persist failure -> queue_failed, and NO phantom in-memory job is left behind.
        let blocker = tmp.path().join("blocker");
        std::fs::write(&blocker, b"not a dir").unwrap();
        set_test_queue_file_path(blocker.join("queue.json"));
        assert_eq!(
            enqueue_single_durable(request("rec-persist-fail", "manual")),
            Err("queue_failed".to_string())
        );
        assert_eq!(jobs().len(), 1, "failed persist must not publish job in memory");
        assert!(!jobs().iter().any(|j| j.recording_id == "rec-persist-fail"));
        let disk_unchanged: Vec<RetranscriptionJob> =
            serde_json::from_slice(&std::fs::read(&queue_path).unwrap()).unwrap();
        assert_eq!(disk_unchanged.len(), 1);
        assert_eq!(disk_unchanged[0].id, job_id);
    }

    #[test]
    fn enqueue_single_public_command_paths_report_queue_not_ready_and_queue_failed() {
        let app = tauri::test::mock_app();
        {
            let _q = install_test_queue_uninitialized().unwrap();
            let err = enqueue_single(app.handle(), request("rec-a", "manual")).unwrap_err();
            assert_eq!(err, "queue_not_ready");
            assert!(jobs().is_empty());
        }
        {
            let _q = install_test_queue_init_failed("queue file is invalid JSON").unwrap();
            let err = enqueue_single(app.handle(), request("rec-a", "manual")).unwrap_err();
            assert_eq!(err, "queue_failed");
            assert!(jobs().is_empty());
        }
    }

    #[test]
    fn worker_isolation_requeue_and_pause_never_fail_or_cancel_isolated_job() {
        // Pure finish path: isolation-triggered cancel intent parks back to pending.
        let mut q = QueueState {
            readiness: QueueReadiness::Ready,
            ..Default::default()
        };
        let mut running = job("j-run", "rec-iso-finish", "running");
        running.attempt_started = true;
        q.jobs.push_back(running);
        q.running_id = Some("j-run".to_string());
        q.active_cancel_reason = Some(CancellationReason::Isolation);
        let final_status = finish_running_job(&mut q, "j-run", JobCompletion::Cancelled);
        assert_eq!(final_status.as_deref(), Some("pending"));
        assert_eq!(q.jobs[0].status, "pending");
        assert!(q.running_id.is_none());

        // An isolation error can arrive after the registry has been released.
        q.jobs[0].status = "running".into();
        q.running_id = Some("j-run".into());
        q.active_cancel_reason = None;
        let completion = classify_completion(&Err(anyhow::anyhow!("recording_isolated")));
        assert_eq!(finish_running_job(&mut q, "j-run", completion).as_deref(), Some("pending"));

        // Pre-dispatch requeue restores prior attempt_started (fresh job stays fresh).
        let mut running2 = job("j-run2", "rec-run2", "running");
        running2.attempt_started = true;
        q.jobs.push_back(running2);
        q.running_id = Some("j-run2".to_string());
        q.active_cancel_reason = Some(CancellationReason::Isolation);
        assert!(requeue_promoted_job_in_state(&mut q, "j-run2", false));
        let j2 = q.jobs.iter().find(|j| j.id == "j-run2").unwrap();
        assert_eq!(j2.status, "pending");
        assert!(!j2.attempt_started);
        assert!(q.running_id.is_none());
        assert!(q.active_cancel_reason.is_none());

        // Explicit user cancellation still wins over isolation pause.
        let mut running3 = job("j-user", "rec-user", "running");
        running3.cancel_requested = true;
        q.jobs.push_back(running3);
        assert!(requeue_promoted_job_in_state(&mut q, "j-user", false));
        assert_eq!(
            q.jobs.iter().find(|j| j.id == "j-user").unwrap().status,
            "cancelled"
        );

        // Global promotion + idle-stop checks: isolated pending stays pending while
        // healthy pending is promoted; isolated-only queue lets worker stop cleanly.
        let tmp = tempfile::tempdir().unwrap();
        let jobs_init = vec![
            job("j-iso", "rec-iso", "pending"),
            job("j-healthy", "rec-healthy", "pending"),
        ];
        let _guard = install_test_queue_ready(tmp.path().join("queue.json"), jobs_init).unwrap();
        // Folder-only isolation (with trailing slash) must match job's folder path.
        set_isolated_recordings(vec![], vec!["/recordings/rec-iso/".to_string()]);
        {
            let mut st = QUEUE.lock().unwrap();
            st.worker_running = true;
        }
        let promoted = promote_next_pending_job().unwrap().expect("healthy job promoted");
        assert_eq!(promoted.0.recording_id, "rec-healthy");
        assert_eq!(
            jobs().iter().find(|j| j.id == "j-iso").unwrap().status,
            "pending"
        );
        // Even if caller forgets to re-kick, stop_worker_if_idle sees remaining state:
        // with only isolated pending left (rec-healthy is now running), worker can stop.
        assert!(stop_worker_if_idle());
        assert!(!QUEUE.lock().unwrap().worker_running);

        // Runnable pending job prevents idle exit and keeps worker_running true.
        mutate_and_persist(|st| {
            if let Some(j) = st.jobs.iter_mut().find(|j| j.id == "j-healthy") {
                j.status = "pending".to_string();
            }
            Ok(())
        })
        .unwrap();
        set_isolated_recordings(vec![], vec![]);
        QUEUE.lock().unwrap().worker_running = true;
        assert!(
            !stop_worker_if_idle(),
            "runnable pending job must keep worker alive"
        );
        assert!(QUEUE.lock().unwrap().worker_running);
        // Archive claim on a pending recording prevents worker promotion.
        set_isolated_recordings(vec!["rec-iso".to_string()], vec![]);
        QUEUE.lock()
            .unwrap()
            .archive_claims
            .insert("rec-healthy".to_string());
        assert!(promote_next_pending_job().unwrap().is_none());
        assert!(stop_worker_if_idle());
        assert_eq!(
            jobs().iter().find(|j| j.id == "j-healthy").unwrap().status,
            "pending"
        );
        QUEUE.lock().unwrap().archive_claims.clear();
        let after_claim = promote_next_pending_job().unwrap().expect("promotable once unclaimed");
        assert_eq!(after_claim.0.recording_id, "rec-healthy");
    }

    #[tokio::test]
    async fn retry_and_recovery_claim_and_archive_claim_respect_folder_isolation() {
        let tmp = tempfile::tempdir().unwrap();
        let mut part = job("j-part", "rec-part", "partial");
        part.result_status = Some("recoverable".to_string());
        part.partial_result_path = Some("partial_recovery/j-part.json".to_string());
        let _guard =
            install_test_queue_ready(tmp.path().join("queue.json"), vec![part]).unwrap();
        // Register ONLY folder path (no recording id), as staged recovery does
        // for folders whose identity is not yet resolved.
        set_isolated_recordings(vec![], vec!["/recordings/rec-part/".to_string()]);

        let app = tauri::test::mock_app();
        let retry_err = retry_failed_retranscription_job(app.handle().clone(), "j-part".to_string())
            .await
            .expect_err("isolated partial job retry must be rejected");
        assert!(retry_err.starts_with("recording_isolated"), "{retry_err}");
        assert_eq!(jobs()[0].status, "partial");

        let rec_err = try_claim_recording_for_recovery("rec-part", "j-part")
            .expect_err("isolated folder recovery claim must be rejected");
        assert!(rec_err.starts_with("recording_isolated"), "{rec_err}");
        assert!(!QUEUE.lock().unwrap().archive_claims.contains("rec-part"));

        // Once isolation is cleared, both recovery claim and enqueue single succeed.
        set_isolated_recordings(vec![], vec![]);
        let claim = try_claim_recording_for_recovery("rec-part", "j-part")
            .expect("healthy partial recovery claim succeeds after release");
        drop(claim);
        // Retry now fails only because synthetic checkpoint file is absent, not isolation.
        let err_after = retry_failed_retranscription_job(app.handle().clone(), "j-part".to_string())
            .await
            .expect_err("no checkpoint file on disk");
        assert!(!err_after.starts_with("recording_isolated"), "{err_after}");
        assert_eq!(jobs()[0].status, "partial");
    }

    #[test]
    fn isolation_registry_concurrent_replace_all_is_never_torn() {
        let _global = global_queue_lock();
        let mut handles = Vec::new();
        for tid in 0..4 {
            handles.push(std::thread::spawn(move || {
                for iter in 0..150 {
                    let id = format!("gen-{tid}-{iter}");
                    let folder = format!("/iso/{id}");
                    set_isolated_recordings(vec![id], vec![folder]);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        {
            let reg = isolation_guard();
            assert_eq!(reg.recording_ids.len(), reg.folders.len());
            for id in &reg.recording_ids {
                assert!(reg.folders.contains(&format!("/iso/{id}")));
            }
            for folder in &reg.folders {
                let id = folder.strip_prefix("/iso/").unwrap();
                assert!(reg.recording_ids.contains(id));
            }
        }
        set_isolated_recordings(vec![], vec![]);
        assert!(!is_recording_isolated("gen-0-0", Some("/iso/gen-0-0")));
        *QUEUE.lock().unwrap() = QueueState::default();
    }
}
