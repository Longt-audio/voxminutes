//! Application lifecycle coordination (P0-4 / P1-1).
//!
//! Three closely-related pieces live here so the existing command modules and
//! the tray/window event entry points all share one implementation:
//!
//! 1. **One stop/finalize path** (`stop_and_finalize` and friends). Every exit
//!    and stop entry point (frontend stop command, tray stop, tray toggle, main
//!    window close, tray quit, OS quit request) goes through the same
//!    `StopCoordinator`.  The first caller owns a worker that runs the existing
//!    `recording_commands::stop_recording` implementation and then clears the
//!    outer recording/tray/subtitle state; concurrent callers join the same
//!    flight and wait for its result.  The worker enforces the duration-scaled
//!    save budget (same helper as the save backstop), sends the existing
//!    cooperative audio-writer cancellation at its deadline and joins the owned
//!    stop task with a bounded abort grace.  Only if that second join also
//!    times out does the process exit so the OS reaps the unreapable task (the
//!    same escape hatch as the old close path).
//! 2. **Update-install guard** (`begin_update_session` / `end_update_session`
//!    / `get_app_update_status`).  A single mutex serializes the
//!    check-and-set with recording start reservation, so either a recording
//!    start wins (and the update begin is rejected) or the update session wins
//!    (and the start-recording command is rejected before doing any work).
//! 3. **Startup ordering state machine** (`StartupCoordinator`).  Queue init is
//!    refused until dependencies are ready and pre-init recovery checks have
//!    completed.  `run_ordered_startup` is the production driver: it registers
//!    candidate/failure isolation and initializes the queue after archive replay
//!    + read-only inventory, then recovers pending orphan folders serially in
//!    the background.

use log::{error, info, warn};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Manager, Runtime};

// ============================================================================
// Update-install / recording-start guard
// ============================================================================

/// Mirrors `UpdateGate::update_in_progress` for lock-free reads by the queue
/// worker and status readers.  Written only while holding the gate mutex.
static UPDATE_SESSION_ACTIVE: AtomicBool = AtomicBool::new(false);
/// True from the moment `start_recording` reserves the start until the command
/// finishes (success or error).  Mirror of `UpdateGate::recording_starting`.
static RECORDING_STARTING: AtomicBool = AtomicBool::new(false);
/// The outer UI-level "recording or stop pending" flag that used to live in
/// lib.rs.  Centralised here so every stop entry point clears the same flag.
static RECORDING_FLAG: AtomicBool = AtomicBool::new(false);
/// True while startup orphan-history recovery is being executed.
static RECOVERING: AtomicBool = AtomicBool::new(false);
/// True once a graceful exit has started.  A second exit request (second close
/// / second tray quit / second OS quit) then takes the explicit force route.
static EXIT_IN_PROGRESS: AtomicBool = AtomicBool::new(false);
/// Wakes exit orchestration when a recording-start reservation settles, so an
/// exit requested mid-start does not race past the recording it just began.
static RECORDING_START_SETTLED: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Snapshot of every signal that can make an installation unsafe.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LifecycleSignals {
    pub recording: bool,
    /// `start_recording` has reserved the start and is still awaiting setup.
    pub recording_starting: bool,
    pub paused: bool,
    pub stopping: bool,
    pub saving: bool,
    pub recovering: bool,
    pub paid_queue_active: bool,
    pub update_in_progress: bool,
}

/// JSON shape returned by `get_app_update_status` / begin / end commands.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppUpdateStatus {
    /// Any safety blocker other than the update session itself is active.
    pub blocking: bool,
    pub recording: bool,
    pub paused: bool,
    pub stopping: bool,
    pub saving: bool,
    pub recovering: bool,
    pub paid_queue_active: bool,
    pub update_in_progress: bool,
    /// True only when the status was requested with the token of the active
    /// update session owner.  Frontend rechecks must fail closed unless this
    /// is true (and `update_in_progress` is true, with no blockers).
    pub owns_update_session: bool,
    /// Only populated in the successful `begin_app_update_session` response.
    /// Always omitted from read-only status responses (`get_app_update_status`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_token: Option<String>,
    pub blockers: Vec<String>,
}

impl LifecycleSignals {
    /// Stable, machine-readable blocker tokens.  `update_in_progress` is
    /// reported separately and never appears in `blockers`.
    pub fn blockers(&self) -> Vec<String> {
        let mut blockers = Vec::new();
        if self.recording || self.recording_starting {
            blockers.push("recording".to_string());
        }
        if self.paused {
            blockers.push("paused".to_string());
        }
        if self.stopping {
            blockers.push("stopping".to_string());
        }
        if self.saving {
            blockers.push("saving".to_string());
        }
        if self.recovering {
            blockers.push("recovering".to_string());
        }
        if self.paid_queue_active {
            blockers.push("paid_queue_active".to_string());
        }
        blockers
    }

    pub fn status(&self) -> AppUpdateStatus {
        let blockers = self.blockers();
        AppUpdateStatus {
            blocking: !blockers.is_empty(),
            recording: self.recording || self.recording_starting,
            paused: self.paused,
            stopping: self.stopping,
            saving: self.saving,
            recovering: self.recovering,
            paid_queue_active: self.paid_queue_active,
            update_in_progress: self.update_in_progress,
            owns_update_session: false,
            owner_token: None,
            blockers,
        }
    }
}

/// Stable error strings for the update-session ownership protocol.
pub const UPDATE_SESSION_ALREADY_ACTIVE: &str = "update_session_already_active";
pub const UPDATE_SESSION_OWNER_MISMATCH: &str = "update_session_owner_mismatch";

/// The check-and-set state protected by a single mutex so `start_recording`
/// and `begin_app_update_session` cannot both win a race.
#[derive(Debug, Default)]
struct UpdateGate {
    update_in_progress: bool,
    recording_starting: bool,
    /// Random token of the single active update session.  Only the caller
    /// holding this exact token may release the lock.
    owner_token: Option<String>,
}

impl UpdateGate {
    /// Exclusive: a second independent caller is rejected with
    /// `update_session_already_active` and the current owner is untouched.
    /// Rejects without changing state when any blocker is present.
    fn try_begin_update(&mut self, signals: &LifecycleSignals) -> Result<(), String> {
        if self.update_in_progress {
            return Err(UPDATE_SESSION_ALREADY_ACTIVE.to_string());
        }
        let blockers = signals.blockers();
        if !blockers.is_empty() {
            return Err(format!(
                "Application update blocked by ongoing activity: {}",
                blockers.join(", ")
            ));
        }
        self.update_in_progress = true;
        self.owner_token = Some(uuid::Uuid::new_v4().to_string());
        Ok(())
    }

    /// Owner-only release.  Wrong / empty / stale tokens (including a token
    /// for an already released session) never clear the lock.
    fn end_update(&mut self, owner_token: &str) -> Result<(), &'static str> {
        if !self.update_in_progress
            || owner_token.is_empty()
            || self.owner_token.as_deref() != Some(owner_token)
        {
            return Err(UPDATE_SESSION_OWNER_MISMATCH);
        }
        self.update_in_progress = false;
        self.owner_token = None;
        Ok(())
    }

    fn try_begin_recording(&mut self, recording_active: bool) -> Result<(), String> {
        if self.update_in_progress {
            return Err(
                "An application update is in progress. Finish or cancel the update before recording."
                    .to_string(),
            );
        }
        if self.recording_starting {
            return Err("Recording is already starting".to_string());
        }
        if recording_active {
            return Err("Recording already in progress".to_string());
        }
        self.recording_starting = true;
        Ok(())
    }

    fn commit_recording(&mut self) -> bool {
        let was = self.recording_starting;
        self.recording_starting = false;
        was
    }
}

static UPDATE_GATE: std::sync::LazyLock<Mutex<UpdateGate>> =
    std::sync::LazyLock::new(|| Mutex::new(UpdateGate::default()));

fn lock_update_gate() -> std::sync::MutexGuard<'static, UpdateGate> {
    UPDATE_GATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// RAII reservation taken before `start_recording` does any work.  Dropping
/// without `commit` (error, early return, cancelled command future) releases
/// the reservation; `commit` publishes the UI-level recording flag.
pub struct RecordingStartGuard {
    active: bool,
}

impl RecordingStartGuard {
    /// Call after the underlying recording start returned `Ok`.
    pub fn commit(mut self) {
        self.active = false;
        {
            let mut gate = lock_update_gate();
            gate.commit_recording();
            RECORDING_STARTING.store(false, Ordering::SeqCst);
            if crate::audio::recording_commands::is_recording_now() {
                RECORDING_FLAG.store(true, Ordering::SeqCst);
            }
        }
        RECORDING_START_SETTLED.notify_waiters();
        // A new recording invalidates any previously finished stop flight so
        // the next stop gets a fresh session.  A still-running flight must be
        // kept (close/tray may be joining it right now).
        let _ = STOP_COORDINATOR.invalidate_finished();
    }
}

impl Drop for RecordingStartGuard {
    fn drop(&mut self) {
        if self.active {
            let mut gate = lock_update_gate();
            gate.commit_recording();
            RECORDING_STARTING.store(false, Ordering::SeqCst);
            drop(gate);
            RECORDING_START_SETTLED.notify_waiters();
        }
    }
}

/// Reserve a recording start.  Must be called (and awaited through) by every
/// command that can start a recording.  Rejected immediately while an update
/// session is held; the returned guard must be committed on success.
pub fn begin_recording_start() -> Result<RecordingStartGuard, String> {
    let mut gate = lock_update_gate();
    if EXIT_IN_PROGRESS.load(Ordering::SeqCst) {
        return Err("Application is exiting; recording cannot start".to_string());
    }
    let busy = crate::audio::recording_commands::is_recording_now()
        || STOP_COORDINATOR.in_progress();
    gate.try_begin_recording(busy)?;
    RECORDING_STARTING.store(true, Ordering::SeqCst);
    drop(gate);
    // Invalidate a previously finished stop now, not only at commit: a close
    // during this start must not join the stale finished flight and exit
    // without seeing the recording that is being set up.
    let _ = STOP_COORDINATOR.invalidate_finished();
    Ok(RecordingStartGuard { active: true })
}

/// Queue worker / recovery start hook: while true, background dispatch must
/// not start new work (local queue included; conservative for paid jobs).
pub fn update_session_blocks_background_work() -> bool {
    UPDATE_SESSION_ACTIVE.load(Ordering::SeqCst)
}

pub fn is_ui_recording_flag_set() -> bool {
    RECORDING_FLAG.load(Ordering::SeqCst)
}

/// True while the shared stop flight has not published a result yet.
pub fn stop_session_in_progress() -> bool {
    STOP_COORDINATOR.in_progress()
}

/// True while either the unified stop flight or the underlying stop state
/// machine is still running (a stop started by any entry point).
pub fn stop_or_finalize_in_progress() -> bool {
    STOP_COORDINATOR.in_progress() || crate::audio::recording_commands::is_stop_in_progress()
}

/// Used by the tray toggle and status readers: recording is active, the
/// outer recording flag is set, or a stop/finalize is still underway.
pub fn recording_or_finalizing() -> bool {
    crate::audio::recording_commands::is_recording_now()
        || RECORDING_FLAG.load(Ordering::SeqCst)
        || STOP_COORDINATOR.in_progress()
}

pub fn exit_in_progress() -> bool {
    EXIT_IN_PROGRESS.load(Ordering::SeqCst)
}

/// Predicate for one queue job.  Statuses other than `pending` / `running`
/// (e.g. awaiting confirmation or partial results) do not count as active.
fn is_paid_active_job(status: &str, provider: Option<&str>, model: Option<&str>) -> bool {
    matches!(status, "pending" | "running")
        && (provider == Some("remote")
            || model
                .map(|m| m.starts_with("qwen3-asr-remote"))
                .unwrap_or(false))
}

/// True when a paid (remote) retranscription job is pending or running.
pub fn paid_queue_active() -> bool {
    crate::audio::retranscription_queue::jobs()
        .iter()
        .any(|job| {
            is_paid_active_job(
                job.status.as_str(),
                job.provider.as_deref(),
                job.model.as_deref(),
            )
        })
}

fn current_lifecycle_signals() -> LifecycleSignals {
    use crate::audio::recording_commands as rc;
    let stopping = rc::is_stop_in_progress() || STOP_COORDINATOR.in_progress();
    LifecycleSignals {
        recording: rc::is_recording_now() || RECORDING_FLAG.load(Ordering::SeqCst),
        recording_starting: RECORDING_STARTING.load(Ordering::SeqCst),
        paused: rc::recording_pause_state().unwrap_or(false),
        stopping,
        saving: stopping || rc::is_save_in_progress(),
        recovering: RECOVERING.load(Ordering::SeqCst),
        paid_queue_active: paid_queue_active(),
        update_in_progress: UPDATE_SESSION_ACTIVE.load(Ordering::SeqCst),
    }
}

fn owns_update_session(gate: &UpdateGate, owner_token: Option<&str>) -> bool {
    gate.update_in_progress
        && owner_token
            .filter(|token| !token.is_empty())
            .map(|token| gate.owner_token.as_deref() == Some(token))
            .unwrap_or(false)
}

/// `get_app_update_status(owner_token)`: read-only; never blocks or interrupts
/// recording or checking/downloading an update.  `owns_update_session` is true
/// only when `owner_token` matches the active session owner; the owner token
/// itself is never returned here (only in the successful begin response).
pub fn get_update_status(owner_token: Option<&str>) -> AppUpdateStatus {
    let gate = lock_update_gate();
    let mut signals = current_lifecycle_signals();
    signals.update_in_progress = gate.update_in_progress;
    let mut status = signals.status();
    status.owns_update_session = owns_update_session(&gate, owner_token);
    status
}

/// Atomically check every unsafe activity and, only if none is active, take
/// the exclusive update-session lock with a fresh random owner token.
/// A second independent caller is always rejected (never success).
pub fn begin_update_session() -> Result<AppUpdateStatus, String> {
    let mut gate = lock_update_gate();
    if gate.update_in_progress {
        return Err(UPDATE_SESSION_ALREADY_ACTIVE.to_string());
    }
    let signals = current_lifecycle_signals();
    gate.try_begin_update(&signals)?;
    UPDATE_SESSION_ACTIVE.store(true, Ordering::SeqCst);
    let mut started = signals;
    started.update_in_progress = true;
    let mut status = started.status();
    status.owns_update_session = true;
    status.owner_token = gate.owner_token.clone();
    Ok(status)
}

/// Owner-only release.  Wrong / empty / stale tokens are rejected with
/// `update_session_owner_mismatch` and leave the lock untouched, so a late old
/// release can never clear a newer session.  The frontend calls this when
/// download/install fails to avoid staying locked.
pub fn end_update_session(owner_token: &str) -> Result<AppUpdateStatus, String> {
    let mut gate = lock_update_gate();
    if let Err(code) = gate.end_update(owner_token) {
        warn!("Rejected update session release: token is not the active owner");
        return Err(code.to_string());
    }
    UPDATE_SESSION_ACTIVE.store(false, Ordering::SeqCst);
    let mut signals = current_lifecycle_signals();
    signals.update_in_progress = false;
    drop(gate);
    info!("App update session ended by its owner; recording and background dispatch unblocked");
    Ok(signals.status())
}

// ============================================================================
// Unified stop / graceful exit
// ============================================================================

/// Dynamic stop wait budget: the save backstop (duration scaled, min 300s)
/// plus a fixed allowance for the bounded pre-save stages (transcript drain,
/// translation drain, config read) and post-save cleanup.
pub fn stop_wait_budget_for_duration(duration_seconds: f64) -> Duration {
    crate::audio::recording_commands::save_backstop_timeout(duration_seconds)
        .saturating_add(crate::audio::recording_commands::STOP_NON_SAVE_ALLOWANCE)
}

const STOP_CANCEL_GRACE: Duration = Duration::from_secs(20);
const STOP_ABORT_GRACE: Duration = Duration::from_secs(2);
/// Extra wait the callers allow on top of the dynamic stop budget for the
/// worker's own cancel/join/finalize bookkeeping (20s + 2s + notification).
const STOP_FINALIZE_GRACE: Duration = Duration::from_secs(60);
const PARENT_DIRECTORY_TIMEOUT: Duration = Duration::from_secs(10);
const STOP_NOTIFICATION_TIMEOUT: Duration = Duration::from_secs(5);

enum BoundedStopOutcome<T> {
    Finished(Result<T, tokio::task::JoinError>),
    /// The dynamic deadline expired; the cooperative cancel hook was called
    /// and the owned task finished within the cleanup grace.
    CancelledJoined(Result<T, tokio::task::JoinError>),
    /// Even after abort the owned task could not be joined.  The handle is
    /// still held by the caller; only process exit can reap it.
    Unreaped,
}

/// Wait for an owned stop task until `deadline`, then send the existing
/// cooperative cancel and do the same bounded join as the old close path.
/// Generic over `T` so tests can exercise it with a fake save future.
async fn await_stop_task_bounded<T: Send + 'static>(
    handle: &mut tokio::task::JoinHandle<T>,
    deadline: tokio::time::Instant,
    cancel: impl FnOnce(),
    cooperative_grace: Duration,
    abort_grace: Duration,
) -> BoundedStopOutcome<T> {
    match tokio::time::timeout_at(deadline, &mut *handle).await {
        Ok(result) => BoundedStopOutcome::Finished(result),
        Err(_) => {
            cancel();
            match crate::audio::encode::abort_and_join_bounded(
                handle,
                cooperative_grace,
                abort_grace,
            )
            .await
            {
                crate::audio::encode::BoundedJoinOutcome::Joined(result) => {
                    BoundedStopOutcome::CancelledJoined(result)
                }
                crate::audio::encode::BoundedJoinOutcome::TimedOut => {
                    BoundedStopOutcome::Unreaped
                }
            }
        }
    }
}

fn join_result_into_stop_result(
    result: Result<Result<(), String>, tokio::task::JoinError>,
) -> Result<(), String> {
    match result {
        Ok(inner) => inner,
        Err(join_error) if join_error.is_cancelled() => {
            Err("Recording stop task was cancelled before it finished".to_string())
        }
        Err(join_error) => Err(format!("Recording stop task failed to join: {join_error}")),
    }
}

/// One stop flight.  `budget` is captured when the flight is created (before
/// the recording manager is taken by the stop), so joiners use the same
/// duration-scaled budget as the save backstop rather than a fixed 180s.
struct StopFlight {
    budget: Duration,
    started_at: std::time::Instant,
    completion: tokio::sync::watch::Sender<Option<Result<(), String>>>,
}

impl StopFlight {
    fn new(budget: Duration) -> Self {
        let (completion, _) = tokio::sync::watch::channel(None);
        Self {
            budget,
            started_at: std::time::Instant::now(),
            completion,
        }
    }

    fn deadline(&self) -> tokio::time::Instant {
        tokio::time::Instant::from_std(self.started_at + self.budget)
    }

    fn remaining_budget(&self) -> Duration {
        self.budget.saturating_sub(self.started_at.elapsed())
    }

    fn is_finished(&self) -> bool {
        self.completion.borrow().is_some()
    }

    /// Resolves to the worker's published result.  A dropped sender means the
    /// worker ended without publishing (panic) - never leave callers hanging.
    async fn wait(&self) -> Result<(), String> {
        let mut rx = self.completion.subscribe();
        loop {
            if let Some(result) = rx.borrow().clone() {
                return result;
            }
            if rx.changed().await.is_err() {
                return Err(
                    "Recording stop worker ended without publishing a result; recovery data retained"
                        .to_string(),
                );
            }
        }
    }

    fn publish(&self, result: Result<(), String>) {
        // `watch::Sender::send` does NOT update the stored value when there is
        // no receiver subscribed at that instant (e.g. the stop worker finished
        // before a later close/tray-quit caller joins the same flight). That
        // would lose the terminal result and make every later joiner hang.
        // `send_replace` always publishes the value, whether or not a waiter is
        // currently subscribed.
        let _ = self.completion.send_replace(Some(result));
    }
}

#[derive(Default)]
struct StopCoordinator {
    current: Mutex<Option<Arc<StopFlight>>>,
}

impl StopCoordinator {
    /// Join the current flight (running or finished), or create a new one.
    /// Returns `(flight, created_new)`.
    fn acquire(&self, budget: Duration) -> (Arc<StopFlight>, bool) {
        let mut slot = self.current.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = slot.as_ref() {
            return (existing.clone(), false);
        }
        let flight = Arc::new(StopFlight::new(budget));
        *slot = Some(flight.clone());
        (flight, true)
    }

    /// Drop only a finished flight (rising from `RecordingStartGuard::commit`).
    /// A live flight is still being joined by exit/recovery callers, so keep it.
    fn invalidate_finished(&self) -> bool {
        let mut slot = self.current.lock().unwrap_or_else(|e| e.into_inner());
        let finished = slot.as_ref().map(|f| f.is_finished()).unwrap_or(false);
        if finished {
            *slot = None;
        }
        finished
    }

    fn in_progress(&self) -> bool {
        self.current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|f| !f.is_finished())
            .unwrap_or(false)
    }
}

static STOP_COORDINATOR: std::sync::LazyLock<StopCoordinator> =
    std::sync::LazyLock::new(StopCoordinator::default);

/// Outcome of a caller waiting for the shared stop flight.
#[derive(Debug)]
pub enum StopWaitOutcome {
    Finished(Result<(), String>),
    /// Even the worker's full budget + finalize grace elapsed before the
    /// flight published.  The caller decides how to escape (bounded cancel).
    TimedOut,
}

fn spawn_stop_worker<R: Runtime>(app: AppHandle<R>, save_path: String, flight: Arc<StopFlight>) {
    tauri::async_runtime::spawn(async move {
        let result = run_stop_worker(&app, &save_path, &flight).await;
        flight.publish(result);
    });
}

async fn ensure_parent_directory(save_path: &str) -> Result<(), String> {
    let save_path = save_path.trim();
    let placeholder = save_path.is_empty()
        || save_path == "/dev/null"
        || save_path.eq_ignore_ascii_case("nul");
    if placeholder {
        return Ok(());
    }
    let Some(parent) = std::path::Path::new(save_path).parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    #[cfg(target_os = "windows")]
    if !parent.is_absolute() {
        return Ok(());
    }
    if parent.exists() {
        return Ok(());
    }
    info!("Creating directory: {:?}", parent);
    let parent = parent.to_path_buf();
    let created = tokio::time::timeout(
        PARENT_DIRECTORY_TIMEOUT,
        tokio::task::spawn_blocking(move || std::fs::create_dir_all(&parent)),
    )
    .await;
    match created {
        Ok(Ok(Ok(()))) => Ok(()),
        Ok(Ok(Err(e))) => Err(format!("Failed to create save directory: {e}")),
        Ok(Err(e)) => Err(format!("Failed to create save directory: {e}")),
        Err(_) => Err("Timed out creating save directory".to_string()),
    }
}

/// Clear every outer state that used to be done only by the lib.rs stop
/// command.  Always runs after the owned stop task finished, success or error.
///
/// P0-4 rework: the "recording stopped successfully" notification is shown
/// only when the stop actually succeeded AND the save directory step worked.
/// Save failures (recoverable/error status), history DB failure and
/// timeout/cancel paths all return Err from the worker and must not show a
/// success notification (the stop events already carry the true status).
fn should_show_stopped_success_notification(
    stop_result: &Result<(), String>,
    directory_result: &Result<(), String>,
) -> bool {
    stop_result.is_ok() && directory_result.is_ok()
}

async fn finalize_after_stop<R: Runtime>(
    app: &AppHandle<R>,
    save_path: &str,
    stop_result: &Result<(), String>,
) -> Result<(), String> {
    RECORDING_FLAG.store(false, Ordering::SeqCst);
    crate::tray::update_tray_menu(app);
    crate::subtitle_overlay::clear_subtitle_segments_internal();

    let directory_result = ensure_parent_directory(save_path).await;
    if let Err(e) = &directory_result {
        error!("{}", e);
    }

    if should_show_stopped_success_notification(stop_result, &directory_result) {
        let state =
            app.state::<crate::notifications::commands::NotificationManagerState<R>>();
        match tokio::time::timeout(
            STOP_NOTIFICATION_TIMEOUT,
            crate::notifications::commands::show_recording_stopped_notification(app, &state),
        )
        .await
        {
            Ok(Ok(())) => info!("Successfully showed recording stopped notification"),
            Ok(Err(e)) => error!("Failed to show recording stopped notification: {}", e),
            Err(_) => warn!("Recording stopped notification timed out; continuing finalization"),
        }
    }
    directory_result
}

async fn run_stop_worker<R: Runtime>(
    app: &AppHandle<R>,
    save_path: &str,
    flight: &StopFlight,
) -> Result<(), String> {
    let deadline = flight.deadline();
    let app_for_stop = app.clone();
    let mut stop_task = tokio::spawn(async move {
        crate::audio::recording_commands::stop_recording(
            app_for_stop,
            crate::audio::recording_commands::RecordingArgs {
                // The legacy argument is not used by stop_recording_inner; the
                // outer finalization below still creates its parent directory.
                save_path: String::new(),
            },
        )
        .await
    });

    let outcome = await_stop_task_bounded(
        &mut stop_task,
        deadline,
        crate::audio::recording_commands::cancel_audio_writer_during_stop,
        STOP_CANCEL_GRACE,
        STOP_ABORT_GRACE,
    )
    .await;

    let inner_result = match outcome {
        BoundedStopOutcome::Finished(joined) => join_result_into_stop_result(joined),
        BoundedStopOutcome::CancelledJoined(joined) => {
            let base = join_result_into_stop_result(joined);
            let message = match base {
                Ok(()) => format!(
                    "Stopping recording exceeded its bounded wait of {:.1}s; audio writer was cancelled and joined; recovery data retained",
                    flight.budget.as_secs_f64()
                ),
                Err(e) => format!(
                    "Stopping recording exceeded its bounded wait of {:.1}s; audio writer was cancelled and joined ({e})",
                    flight.budget.as_secs_f64()
                ),
            };
            error!("{}", message);
            Err(message)
        }
        BoundedStopOutcome::Unreaped => {
            error!(
                "Recording stop task could not be joined after cancel + abort grace; exiting process so the OS reaps its tasks and FFmpeg children (recovery data retained)"
            );
            std::process::exit(1);
        }
    };

    // The owned stop task is gone at this point (joined, aborted+joined).  Clear
    // shared state even if it returned early with an error or was aborted, so
    // stale RECORDING_FLAG / STOP_STATE can never block the next start/stop.
    crate::audio::recording_commands::force_finish_recording_state();
    let finalize_result = finalize_after_stop(app, save_path, &inner_result).await;

    match inner_result {
        Err(e) => Err(if e.starts_with("Failed to stop recording: ") {
            e
        } else {
            format!("Failed to stop recording: {e}")
        }),
        Ok(()) => finalize_result,
    }
}

/// Request the shared stop (or join the one already running/finished) and wait
/// up to the dynamic budget plus a bounded finalize grace.
pub async fn stop_and_finalize_timed<R: Runtime>(
    app: AppHandle<R>,
    save_path: String,
    extra_wait: Duration,
) -> StopWaitOutcome {
    let duration = crate::audio::recording_commands::recording_duration_for_save().unwrap_or(0.0);
    let budget = stop_wait_budget_for_duration(duration);
    let (flight, created) = STOP_COORDINATOR.acquire(budget);
    if created {
        info!(
            "Unified stop: started new stop flight (duration={:.3}s, wait budget={:.1}s)",
            duration,
            budget.as_secs_f64()
        );
        spawn_stop_worker(app, save_path, flight.clone());
    } else {
        info!("Unified stop: joining existing stop flight (no duplicate stop/save)");
    }
    let wait_for = flight.remaining_budget().saturating_add(extra_wait);
    match tokio::time::timeout(wait_for, flight.wait()).await {
        Ok(result) => StopWaitOutcome::Finished(result),
        Err(_) => StopWaitOutcome::TimedOut,
    }
}

/// Shared stop used by the frontend stop command and tray stop handlers.
/// Always runs the finalization even when the legacy RECORDING_FLAG is stale.
pub async fn stop_and_finalize<R: Runtime>(
    app: AppHandle<R>,
    save_path: String,
) -> Result<(), String> {
    match stop_and_finalize_timed(app, save_path, STOP_FINALIZE_GRACE).await {
        StopWaitOutcome::Finished(result) => result,
        StopWaitOutcome::TimedOut => {
            error!(
                "Unified stop did not publish within its bounded wait; sending cooperative cancellation"
            );
            crate::audio::recording_commands::cancel_audio_writer_during_stop();
            Err(
                "Stopping recording did not finish within its bounded wait; cancellation was signaled and recovery data retained"
                    .to_string(),
            )
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitTrigger {
    MainWindowClose,
    TrayQuit,
    OsExitRequest,
}

impl ExitTrigger {
    fn label(self) -> &'static str {
        match self {
            ExitTrigger::MainWindowClose => "main window close",
            ExitTrigger::TrayQuit => "tray quit",
            ExitTrigger::OsExitRequest => "OS exit request",
        }
    }
}

/// Event-driven (no fixed sleep) bounded wait for an in-flight recording start
/// reservation to settle before the exit flow starts the stop flight.
async fn wait_for_recording_start_settle(max_wait: Duration) {
    let deadline = tokio::time::Instant::now() + max_wait;
    loop {
        if !RECORDING_STARTING.load(Ordering::SeqCst) {
            return;
        }
        let notified = RECORDING_START_SETTLED.notified();
        if !RECORDING_STARTING.load(Ordering::SeqCst) {
            return;
        }
        if tokio::time::timeout_at(deadline, notified).await.is_err() {
            warn!(
                "Exit requested while recording start is still settling after {:.1}s; proceeding to the unified stop",
                max_wait.as_secs_f64()
            );
            return;
        }
    }
}

/// Single entry point for every graceful exit.  The first caller starts the
/// shared stop/finalize and only calls `app.exit(0)` after it publishes; a
/// second request (second close / second quit) is the explicit force-exit
/// route.  This function is synchronous because window/tray handlers are.
pub fn request_graceful_exit<R: Runtime>(app: AppHandle<R>, trigger: ExitTrigger) {
    if EXIT_IN_PROGRESS.swap(true, Ordering::SeqCst) {
        warn!(
            "{} received while graceful exit is already in progress — forcing immediate exit (explicit second-request escape route)",
            trigger.label()
        );
        crate::audio::recording_commands::cancel_audio_writer_during_stop();
        std::process::exit(0);
    }
    info!(
        "{}: starting unified graceful exit (stop/save/finalize first, then exit)",
        trigger.label()
    );
    tauri::async_runtime::spawn(async move {
        wait_for_recording_start_settle(Duration::from_secs(15)).await;
        match stop_and_finalize_timed(app.clone(), String::new(), STOP_FINALIZE_GRACE).await {
            StopWaitOutcome::Finished(Ok(())) => {
                info!("{}: stop/finalize complete; exiting", trigger.label());
                app.exit(0);
            }
            StopWaitOutcome::Finished(Err(e)) => {
                warn!(
                    "{}: stop/finalize reported an error ({}); exiting anyway; recovery data retained",
                    trigger.label(),
                    e
                );
                app.exit(0);
            }
            StopWaitOutcome::TimedOut => {
                error!(
                    "{}: unified stop/finalize exceeded its bounded wait; cancelling audio writer and force-exiting",
                    trigger.label()
                );
                crate::audio::recording_commands::cancel_audio_writer_during_stop();
                std::process::exit(1);
            }
        }
    });
}

// ============================================================================
// P1-1 startup readiness / ordering
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupPhase {
    WaitingForDependencies,
    DependenciesReady,
    Recovering,
    RecoveryRetryPending,
    ReadyForQueue,
    QueueInitialized,
    Failed,
}

/// Pure state machine that gates `retranscription_queue::init` until the
/// model dir / database / remote config + enabled switch are ready AND orphan
/// history recovery has completed.
#[derive(Debug)]
pub struct StartupCoordinator {
    phase: StartupPhase,
    recovery_failures: u32,
    max_recovery_attempts: u32,
}

impl StartupCoordinator {
    pub fn new(max_recovery_attempts: u32) -> Self {
        Self {
            phase: StartupPhase::WaitingForDependencies,
            recovery_failures: 0,
            max_recovery_attempts: max_recovery_attempts.max(1),
        }
    }

    pub fn phase(&self) -> StartupPhase {
        self.phase
    }

    pub fn dependencies_ready(&mut self) -> Result<(), &'static str> {
        match self.phase {
            StartupPhase::WaitingForDependencies => {
                self.phase = StartupPhase::DependenciesReady;
                Ok(())
            }
            _ => Err("dependencies_ready called in an unexpected startup phase"),
        }
    }

    pub fn dependencies_failed(&mut self) -> Result<(), &'static str> {
        match self.phase {
            StartupPhase::Failed => Ok(()),
            _ => {
                self.phase = StartupPhase::Failed;
                Ok(())
            }
        }
    }

    pub fn begin_recovery(&mut self) -> Result<(), &'static str> {
        match self.phase {
            StartupPhase::DependenciesReady | StartupPhase::RecoveryRetryPending => {
                self.phase = StartupPhase::Recovering;
                Ok(())
            }
            _ => Err("begin_recovery called before dependencies were ready or while busy"),
        }
    }

    pub fn recovery_succeeded(&mut self) -> Result<(), &'static str> {
        match self.phase {
            StartupPhase::Recovering => {
                self.phase = StartupPhase::ReadyForQueue;
                Ok(())
            }
            _ => Err("recovery_succeeded called in an unexpected startup phase"),
        }
    }

    /// Returns `Ok(true)` when another recovery attempt is allowed, or
    /// `Ok(false)` once attempts are exhausted (phase becomes `Failed`).
    pub fn recovery_failed(&mut self) -> Result<bool, &'static str> {
        match self.phase {
            StartupPhase::Recovering => {
                self.recovery_failures = self.recovery_failures.saturating_add(1);
                if self.recovery_failures >= self.max_recovery_attempts {
                    self.phase = StartupPhase::Failed;
                    Ok(false)
                } else {
                    self.phase = StartupPhase::RecoveryRetryPending;
                    Ok(true)
                }
            }
            _ => Err("recovery_failed called in an unexpected startup phase"),
        }
    }

    /// Apply the result of a recovery *scan report* (P1 isolation rework).
    ///
    /// - `global_transient_errors` (DB unavailable, recordings root unreadable,
    ///   global query/commit failure) block queue init: bounded retry, then
    ///   `Failed` (queue init deferred to the next start).
    /// - `item_transient_errors` are scoped to one recording folder: bounded
    ///   retry, then the scan is accepted with those folders isolated so the
    ///   healthy queue can proceed and the failing item stays untouched.
    /// - Per-item hard failures are not counted here: they are isolated and
    ///   never block unrelated recordings or loop forever.
    pub fn recovery_scan(
        &mut self,
        global_transient_errors: usize,
        item_transient_errors: usize,
    ) -> Result<RecoveryScanOutcome, &'static str> {
        if self.phase != StartupPhase::Recovering {
            return Err("recovery_scan called in an unexpected startup phase");
        }
        if global_transient_errors == 0 && item_transient_errors == 0 {
            self.phase = StartupPhase::ReadyForQueue;
            return Ok(RecoveryScanOutcome::ReadyForQueue);
        }
        self.recovery_failures = self.recovery_failures.saturating_add(1);
        if self.recovery_failures < self.max_recovery_attempts {
            self.phase = StartupPhase::RecoveryRetryPending;
            return Ok(RecoveryScanOutcome::RetryPending);
        }
        if global_transient_errors > 0 {
            self.phase = StartupPhase::Failed;
            Ok(RecoveryScanOutcome::Failed)
        } else {
            // Only item-scoped temporary failures remain after the bounded
            // retry budget: treat them as isolated items and let healthy work
            // proceed (their files/pending jobs stay untouched).
            self.phase = StartupPhase::ReadyForQueue;
            Ok(RecoveryScanOutcome::ReadyForQueue)
        }
    }

    pub fn queue_init_allowed(&self) -> bool {
        self.phase == StartupPhase::ReadyForQueue
    }

    /// The ONLY sanctioned way to reach the point where queue init may run.
    pub fn begin_queue_init(&mut self) -> Result<(), &'static str> {
        match self.phase {
            StartupPhase::ReadyForQueue => {
                self.phase = StartupPhase::QueueInitialized;
                Ok(())
            }
            _ => Err("queue init called before dependencies + orphan recovery completed"),
        }
    }

    pub fn is_failed(&self) -> bool {
        self.phase == StartupPhase::Failed
    }
}

/// Outcome of applying a recovery scan report to the startup coordinator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryScanOutcome {
    /// Queue init is now allowed: no blocking global transient errors remain.
    /// Isolated hard items and item-transient items whose retry budget was
    /// exhausted must be registered as isolated before init.
    ReadyForQueue,
    /// Global or item-scoped transient errors: another bounded recovery
    /// attempt is allowed; queue init stays blocked for now.
    RetryPending,
    /// GLOBAL transient errors persisted through all attempts: queue init
    /// stays blocked for this process; a restart retries.
    Failed,
}

static STARTUP_COORDINATOR: std::sync::LazyLock<Mutex<StartupCoordinator>> =
    std::sync::LazyLock::new(|| Mutex::new(StartupCoordinator::new(2)));

fn with_startup<T>(f: impl FnOnce(&mut StartupCoordinator) -> T) -> T {
    let mut coordinator = STARTUP_COORDINATOR
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    f(&mut coordinator)
}

pub fn startup_dependencies_ready() -> bool {
    with_startup(|c| c.dependencies_ready().is_ok())
}

pub fn startup_dependencies_failed() -> bool {
    with_startup(|c| c.dependencies_failed().is_ok())
}

pub fn startup_begin_recovery() -> bool {
    with_startup(|c| c.begin_recovery().is_ok())
}

pub fn startup_recovery_succeeded() -> bool {
    with_startup(|c| c.recovery_succeeded().is_ok())
}

/// Returns true when the coordinator allows another recovery attempt.
pub fn startup_recovery_failed() -> bool {
    with_startup(|c| c.recovery_failed().unwrap_or(false))
}

/// Apply a detailed recovery report.  Global dependency errors block queue
/// init; item-scoped transient errors are retried then isolated.
pub fn startup_recovery_scan(
    global_transient_errors: usize,
    item_transient_errors: usize,
) -> RecoveryScanOutcome {
    with_startup(|c| {
        c.recovery_scan(global_transient_errors, item_transient_errors)
            .unwrap_or(RecoveryScanOutcome::Failed)
    })
}

pub fn startup_begin_queue_init() -> bool {
    with_startup(|c| c.begin_queue_init().is_ok())
}

pub fn startup_phase() -> StartupPhase {
    with_startup(|c| c.phase())
}

/// RAII marker for the `recovering` status flag.  It is set under the same
/// gate mutex as `begin_update_session`, so recovery either blocks the update
/// session or is refused while an update session is already held.
pub struct RecoveryGuard {
    active: bool,
}

impl Drop for RecoveryGuard {
    fn drop(&mut self) {
        if self.active {
            RECOVERING.store(false, Ordering::SeqCst);
        }
    }
}

pub fn try_begin_recovery() -> Option<RecoveryGuard> {
    let gate = lock_update_gate();
    if gate.update_in_progress || RECOVERING.swap(true, Ordering::SeqCst) {
        return None;
    }
    Some(RecoveryGuard { active: true })
}

fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

/// Summary of one combined archive-journal + orphan-history scan pass.
///
/// Global dependency failures (`global_transient_errors`) keep blocking queue
/// init until the bounded retry succeeds.  Per-item temporary failures
/// (`item_transient_errors`) are retried bounded, then the affected folders
/// are isolated and the healthy queue may proceed.  Per-item hard failures
/// are likewise isolated; they never loop or block unrelated recordings.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct RecoveryScanSummary {
    recovered: usize,
    journals_seen: usize,
    global_transient_errors: usize,
    item_transient_errors: usize,
    hard_failures: usize,
    /// Stable `folder_path` keys of recordings affected by hard OR item-
    /// transient failures in this scan (rust-recovery report field).
    isolated_folders: Vec<String>,
    /// Recording IDs resolved from the DB for `isolated_folders` so archive
    /// claims keyed by recording ID are isolated too.
    isolated_recording_ids: Vec<String>,
}

/// Aggregate the archive-journal and orphan-history reports.
///
/// Archive transient errors (journal IO/DB failures) are global/retryable and
/// keep blocking queue init.  Orphan recovery now distinguishes
/// `global_transient_errors` (still blocking) from `item_transient_errors`
/// (bounded retry, then isolate) and `hard_failures` (isolate; never block
/// healthy work).  `isolated_folders` comes from the orphan report only
/// (archive hard failures are journals, not recording folders).
#[cfg_attr(not(test), allow(dead_code))]
fn summarize_recovery_reports(
    archive: &crate::audio::recording_archive::ArchiveRecoveryReport,
    orphan: &crate::audio::orphan_recovery::OrphanRecoveryReport,
    isolated_recording_ids: Vec<String>,
) -> RecoveryScanSummary {
    RecoveryScanSummary {
        recovered: orphan.outcomes.len(),
        journals_seen: archive.journals_seen,
        global_transient_errors: archive.transient_errors.len()
            + orphan.global_transient_errors.len(),
        item_transient_errors: orphan.item_transient_errors.len(),
        hard_failures: archive.hard_failures.len() + orphan.hard_failures.len(),
        isolated_folders: orphan.isolated_folders.clone(),
        isolated_recording_ids,
    }
}

/// Internal map key matching `retranscription_queue` folder normalization
/// (trim, backslash -> '/', strip trailing slashes). On Windows the internal
/// map key is lowercased for case-insensitive matching, but the original path
/// strings (and DB `folder_path` strings) are always what we register in the
/// queue isolation registry so queue lookups match literally.
use crate::audio::retranscription_queue::normalize_isolation_folder as normalize_isolation_key;

/// One-shot lookup of `(recording_id, folder_path)` rows grouped by normalized
/// folder key. Matching in Rust by normalized `folder_path` avoids missing a DB
/// row whose stored path differs only by slashes or trailing separator — the
/// recording ID is what blocks ID-keyed delete / merge / archive claims.
async fn folder_recording_map_on_pool(
    pool: &sqlx::SqlitePool,
) -> Result<HashMap<String, Vec<(String, String)>>, String> {
    let rows = sqlx::query_as::<_, (String, Option<String>)>(
        "SELECT id, folder_path FROM recordings WHERE folder_path IS NOT NULL",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| format!("failed to load recording folder_path mappings: {e}"))?;
    let mut map: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for (id, folder) in rows {
        let Some(folder) = folder else { continue };
        if folder.trim().is_empty() || id.trim().is_empty() {
            continue;
        }
        map.entry(normalize_isolation_key(&folder))
            .or_default()
            .push((id, folder));
    }
    for values in map.values_mut() {
        values.sort();
        values.dedup();
    }
    Ok(map)
}

/// Best-effort refresh of DB recording IDs for one folder after an attempt
/// (a failed attempt may have inserted a new `recoverable` history row).
async fn recording_ids_for_folder_on_pool(
    pool: &sqlx::SqlitePool,
    folder_key: &str,
) -> Vec<String> {
    let target = normalize_isolation_key(folder_key);
    match folder_recording_map_on_pool(pool).await {
        Ok(map) => map
            .get(&target)
            .map(|rows| rows.iter().map(|(id, _)| id.clone()).collect())
            .unwrap_or_default(),
        Err(e) => {
            warn!("Startup ordering: failed to refresh recording ids for isolated folder: {}", e);
            Vec::new()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartupPipelineOutcome {
    QueueInitialized,
    RecoveryFailed,
}

fn with_startup_coordinator<T>(
    coordinator: &Mutex<StartupCoordinator>,
    f: impl FnOnce(&mut StartupCoordinator) -> T,
) -> T {
    let mut guard = coordinator.lock().unwrap_or_else(|e| e.into_inner());
    f(&mut guard)
}

/// Ordered startup driver, generic over scan/init/isolation-registration so
/// tests exercise the REAL retry/ordering logic with injected reports.
///
/// Classification per scan (`StartupCoordinator::recovery_scan`):
/// - global dependency transient errors -> bounded retry, then Failed (queue
///   init stays blocked);
/// - per-item transient errors -> bounded retry; when attempts are exhausted
///   the scan is accepted with those folders isolated and the healthy queue
///   proceeds (init exactly once, failing items left pending/untouched);
/// - per-item hard failures only -> accepted immediately, folders isolated,
///   no endless retry;
/// - ordinary `Err` from scan or panic -> bounded retry (treated as global);
/// - queue init is invoked exactly once, only after the coordinator allows
///   it; the isolation registry is replaced from the FINAL scan right before
///   init (empty lists clear previous isolation for a now-fixed recording).
#[cfg_attr(not(test), allow(dead_code))]
async fn run_startup_pipeline<F, Fut, I, S>(
    coordinator: &Mutex<StartupCoordinator>,
    mut scan: F,
    mut init_queue: I,
    mut register_isolation: S,
) -> StartupPipelineOutcome
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<RecoveryScanSummary, String>>,
    I: FnMut(),
    S: FnMut(&RecoveryScanSummary),
{
    use futures_util::FutureExt;
    let final_summary = loop {
        let entered = with_startup_coordinator(coordinator, |c| c.begin_recovery().is_ok());
        if !entered {
            error!(
                "Startup ordering: cannot enter recovery (coordinator phase={:?}); queue init stays blocked",
                with_startup_coordinator(coordinator, |c| c.phase())
            );
            return StartupPipelineOutcome::RecoveryFailed;
        }
        let Some(guard) = try_begin_recovery() else {
            error!("Startup ordering: update session or another recovery is active; retry decision follows");
            let retry =
                with_startup_coordinator(coordinator, |c| c.recovery_failed().unwrap_or(false));
            if !retry {
                return StartupPipelineOutcome::RecoveryFailed;
            }
            continue;
        };
        let outcome = std::panic::AssertUnwindSafe(scan()).catch_unwind().await;
        drop(guard);
        match outcome {
            Ok(Ok(summary)) => {
                if summary.recovered > 0 {
                    info!(
                        "Startup ordering: orphan history recovery processed {} item(s) (queue not initialized yet)",
                        summary.recovered
                    );
                }
                if summary.journals_seen > 0 {
                    info!(
                        "Startup ordering: archive journal recovery saw {} journal(s)",
                        summary.journals_seen
                    );
                }
                if summary.hard_failures > 0 {
                    warn!(
                        "Startup ordering: {} isolated per-item hard failure(s); originals preserved for inspection, not retried forever",
                        summary.hard_failures
                    );
                }
                if summary.global_transient_errors > 0 {
                    warn!(
                        "Startup ordering: {} global dependency recovery error(s); queue init stays blocked and recovery will be retried",
                        summary.global_transient_errors
                    );
                }
                if summary.item_transient_errors > 0 {
                    warn!(
                        "Startup ordering: {} item-scoped temporary recovery error(s); bounded retry, then isolate the affected folder",
                        summary.item_transient_errors
                    );
                }
                let disposition = with_startup_coordinator(coordinator, |c| {
                    c.recovery_scan(
                        summary.global_transient_errors,
                        summary.item_transient_errors,
                    )
                    .unwrap_or(RecoveryScanOutcome::Failed)
                });
                match disposition {
                    RecoveryScanOutcome::ReadyForQueue => break summary,
                    RecoveryScanOutcome::RetryPending => continue,
                    RecoveryScanOutcome::Failed => {
                        error!(
                            "Startup ordering: global dependency errors persisted after bounded retries; queue init deferred to next start"
                        );
                        return StartupPipelineOutcome::RecoveryFailed;
                    }
                }
            }
            Ok(Err(error)) => {
                // An ordinary error from the scan (not a panic) is a global
                // infrastructure failure: bounded retry, queue init blocked.
                warn!(
                    "Startup ordering: recovery scan returned an ordinary error (retryable): {}",
                    error
                );
                let disposition = with_startup_coordinator(coordinator, |c| {
                    c.recovery_scan(1, 0)
                        .unwrap_or(RecoveryScanOutcome::Failed)
                });
                match disposition {
                    RecoveryScanOutcome::RetryPending => continue,
                    _ => return StartupPipelineOutcome::RecoveryFailed,
                }
            }
            Err(payload) => {
                error!(
                    "Startup ordering: recovery panicked: {}",
                    panic_payload_message(payload.as_ref())
                );
                let retry =
                    with_startup_coordinator(coordinator, |c| c.recovery_failed().unwrap_or(false));
                if retry {
                    warn!(
                        "Startup ordering: retrying recovery after panic; queue init is still blocked"
                    );
                    continue;
                }
                error!("Startup ordering: recovery retries exhausted; queue init deferred to next start");
                return StartupPipelineOutcome::RecoveryFailed;
            }
        }
    };
    let summary = &final_summary;
    if !summary.isolated_folders.is_empty()
        || !summary.isolated_recording_ids.is_empty()
        || summary.hard_failures > 0
    {
        warn!(
            "Startup ordering: proceeding to queue init with {} isolated folder(s), {} isolated recording id(s), {} hard failure(s); originals stay untouched and their jobs are blocked",
            summary.isolated_folders.len(),
            summary.isolated_recording_ids.len(),
            summary.hard_failures
        );
    }
    // Register (replace-all) the isolation registry BEFORE queue init; an
    // empty list clears previous isolation for a now-fixed recording.
    register_isolation(summary);
    if with_startup_coordinator(coordinator, |c| c.begin_queue_init().is_ok()) {
        init_queue();
        info!(
            "Startup ordering complete: dependencies ready -> archive journal replay -> orphan recovery done -> retranscription queue initialized"
        );
        StartupPipelineOutcome::QueueInitialized
    } else {
        error!(
            "Startup ordering: coordinator refused queue init (phase={:?})",
            with_startup_coordinator(coordinator, |c| c.phase())
        );
        StartupPipelineOutcome::RecoveryFailed
    }
}

// ============================================================================
// 0.2.4 phased startup: inventory -> isolate candidates -> queue init -> background per-item recovery
// ============================================================================

/// Public phase string values for `startup_recovery_status` polling. Serialized
/// lowercase: `"checking" | "recovering" | "ready" | "failed"`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum StartupRecoveryStatusPhase {
    Checking,
    Recovering,
    Ready,
    Failed,
}

/// Path-free status snapshot polled by the frontend. Counts refer to startup
/// recovery candidates tracked in this process; healthy queue items are never
/// counted here. `pending + failed + completed` is always internally consistent
/// because per-folder states are counted from one map.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StartupRecoveryStatus {
    pub phase: StartupRecoveryStatusPhase,
    pub pending: usize,
    pub failed: usize,
    pub completed: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrackedRecoveryItemState {
    Pending,
    Failed,
    Completed,
}

#[derive(Debug, Default)]
struct StartupRecoveryStatusTracker {
    queue_initialized: bool,
    fatal_failed: bool,
    pass_running: bool,
    items: BTreeMap<String, TrackedRecoveryItemState>,
}

impl StartupRecoveryStatusTracker {
    fn snapshot(&self) -> StartupRecoveryStatus {
        let mut pending = 0usize;
        let mut failed = 0usize;
        let mut completed = 0usize;
        for state in self.items.values() {
            match state {
                TrackedRecoveryItemState::Pending => pending += 1,
                TrackedRecoveryItemState::Failed => failed += 1,
                TrackedRecoveryItemState::Completed => completed += 1,
            }
        }
        let phase = if self.fatal_failed {
            StartupRecoveryStatusPhase::Failed
        } else if !self.queue_initialized {
            StartupRecoveryStatusPhase::Checking
        } else if self.pass_running {
            StartupRecoveryStatusPhase::Recovering
        } else if failed > 0 || pending > 0 {
            StartupRecoveryStatusPhase::Failed
        } else {
            StartupRecoveryStatusPhase::Ready
        };
        StartupRecoveryStatus {
            phase,
            pending,
            failed,
            completed,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct IsolatedFolderEntry {
    folder_paths: BTreeSet<String>,
    recording_ids: BTreeSet<String>,
}

/// Per-folder isolation mirror so releasing ONE folder (or refreshing its DB
/// recording IDs) can rebuild the queue's replace-all registry without clearing
/// other pending/failed folders or non-startup callers' expectations. Lifecycle
/// is the only production writer of `set_isolated_recordings`.
#[derive(Debug, Default)]
struct RecoveryIsolationRegistry {
    entries: BTreeMap<String, IsolatedFolderEntry>,
}

impl RecoveryIsolationRegistry {
    fn entry_from_candidate(candidate: &StartupRecoveryCandidate) -> IsolatedFolderEntry {
        IsolatedFolderEntry {
            folder_paths: candidate
                .folder_paths
                .iter()
                .map(|f| f.trim().to_string())
                .filter(|f| !f.is_empty())
                .collect(),
            recording_ids: candidate
                .recording_ids
                .iter()
                .map(|id| id.trim().to_string())
                .filter(|id| !id.is_empty())
                .collect(),
        }
    }

    /// Fresh inventory sync: replace this folder's entry with current DB ids.
    fn upsert_fresh(&mut self, candidate: &StartupRecoveryCandidate) {
        self.entries.insert(
            candidate.key.clone(),
            Self::entry_from_candidate(candidate),
        );
    }

    fn merge_recording_ids(&mut self, key: &str, ids: &[String]) {
        if let Some(entry) = self.entries.get_mut(key) {
            for id in ids {
                let id = id.trim();
                if !id.is_empty() {
                    entry.recording_ids.insert(id.to_string());
                }
            }
        }
    }

    fn remove(&mut self, key: &str) {
        self.entries.remove(key);
    }

    fn clear(&mut self) {
        self.entries.clear();
    }

    /// Returns `(recording_ids, folder_paths)` matching
    /// `retranscription_queue::set_isolated_recordings` argument order.
    fn lists(&self) -> (Vec<String>, Vec<String>) {
        let mut ids = Vec::new();
        let mut folders = Vec::new();
        for entry in self.entries.values() {
            ids.extend(entry.recording_ids.iter().cloned());
            folders.extend(entry.folder_paths.iter().cloned());
        }
        ids.sort();
        ids.dedup();
        folders.sort();
        folders.dedup();
        (ids, folders)
    }
}

#[derive(Debug, Default)]
struct StartupRecoveryRuntime {
    status: StartupRecoveryStatusTracker,
    isolation: RecoveryIsolationRegistry,
}

static STARTUP_RECOVERY_RUNTIME: std::sync::LazyLock<Mutex<StartupRecoveryRuntime>> =
    std::sync::LazyLock::new(|| Mutex::new(StartupRecoveryRuntime::default()));
static STARTUP_RECOVERY_PASS_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

fn with_recovery_runtime<T>(
    runtime: &Mutex<StartupRecoveryRuntime>,
    f: impl FnOnce(&mut StartupRecoveryRuntime) -> T,
) -> T {
    let mut guard = runtime.lock().unwrap_or_else(|e| e.into_inner());
    f(&mut guard)
}

/// Path-free startup recovery status for frontend polling. Never contains
/// folder paths, recording titles or raw error messages.
pub fn startup_recovery_status() -> StartupRecoveryStatus {
    let status = with_recovery_runtime(&STARTUP_RECOVERY_RUNTIME, |rt| rt.status.snapshot());
    if status.phase != StartupRecoveryStatusPhase::Checking
        && !crate::audio::retranscription_queue::is_queue_ready()
    {
        return StartupRecoveryStatus { phase: StartupRecoveryStatusPhase::Failed, pending: 0, failed: 0, completed: status.completed };
    }
    status
}

struct PassRunningGuard<'a> {
    runtime: &'a Mutex<StartupRecoveryRuntime>,
}

impl<'a> PassRunningGuard<'a> {
    fn new(runtime: &'a Mutex<StartupRecoveryRuntime>) -> Self {
        with_recovery_runtime(runtime, |rt| rt.status.pass_running = true);
        Self { runtime }
    }
}

impl Drop for PassRunningGuard<'_> {
    fn drop(&mut self) {
        with_recovery_runtime(self.runtime, |rt| rt.status.pass_running = false);
    }
}

#[derive(Debug, Clone)]
struct StartupRecoveryCandidate {
    /// Normalized internal identity key (never serialized to frontend).
    key: String,
    folder: PathBuf,
    /// Folder strings registered in queue folder isolation (candidate path +
    /// matched DB `folder_path` strings).
    folder_paths: Vec<String>,
    /// Known DB recording IDs (registered in ID isolation so delete / merge /
    /// archive claims and retry-by-id are blocked too).
    recording_ids: Vec<String>,
}

#[derive(Debug)]
struct PhasedPrecheckReport {
    summary: RecoveryScanSummary,
    /// Candidates to attempt serially in the background after queue init.
    candidates: Vec<StartupRecoveryCandidate>,
    /// Folders isolated as failed immediately before queue init without an
    /// automatic startup synthesis pass (known-failed unchanged, intake hard /
    /// item-transient failures). Explicit retry re-attempts them.
    pre_isolated_failed: Vec<StartupRecoveryCandidate>,
}

#[derive(Debug, Clone, Default)]
struct CandidateAttemptResult {
    completed: bool,
    recording_ids: Vec<String>,
    outcomes: Vec<crate::audio::orphan_recovery::OrphanRecoveryOutcome>,
}

/// Serial per-item pass shared by the post-init startup pass and manual retry.
/// The caller holds `PassRunningGuard` and the pass lock. `settle` runs AFTER
/// isolation updates (and worker kick on success) so emitted recovery events
/// never race UI actions against stale isolation state.
async fn run_serial_candidate_pass<R, RFut, Reg, K, S, St>(
    runtime: &Mutex<StartupRecoveryRuntime>,
    candidates: Vec<StartupRecoveryCandidate>,
    recover_one: &mut R,
    register_isolation: &mut Reg,
    kick_worker: &mut K,
    should_stop: &mut S,
    settle: &mut St,
) where
    R: FnMut(StartupRecoveryCandidate) -> RFut,
    RFut: std::future::Future<Output = CandidateAttemptResult>,
    Reg: FnMut(Vec<String>, Vec<String>),
    K: FnMut(),
    S: FnMut() -> bool,
    St: FnMut(&CandidateAttemptResult),
{
    use futures_util::FutureExt;
    for candidate in candidates {
        if should_stop() {
            info!(
                "Startup ordering: serial recovery pass paused before remaining items; unprocessed items stay isolated"
            );
            break;
        }
        // Recovery guard covers ONLY real recovery work: installation and
        // recovery are mutually exclusive, and an update session can still
        // begin between items (which then defers the remaining items below).
        let guard = match try_begin_recovery() {
            Some(guard) => guard,
            None => {
                info!(
                    "Startup ordering: update session or another recovery is active; deferring remaining candidates (still isolated)"
                );
                break;
            }
        };
        let result = std::panic::AssertUnwindSafe(recover_one(candidate.clone()))
            .catch_unwind()
            .await;
        drop(guard);

        match result {
            Ok(outcome) if outcome.completed => {
                with_recovery_runtime(runtime, |rt| {
                    rt.isolation.remove(&candidate.key);
                    rt.status
                        .items
                        .insert(candidate.key.clone(), TrackedRecoveryItemState::Completed);
                });
                let (ids, folders) =
                    with_recovery_runtime(runtime, |rt| rt.isolation.lists());
                register_isolation(ids, folders);
                kick_worker();
                settle(&outcome);
            }
            Ok(outcome) => {
                with_recovery_runtime(runtime, |rt| {
                    rt.isolation
                        .merge_recording_ids(&candidate.key, &outcome.recording_ids);
                    rt.status
                        .items
                        .insert(candidate.key.clone(), TrackedRecoveryItemState::Failed);
                });
                let (ids, folders) =
                    with_recovery_runtime(runtime, |rt| rt.isolation.lists());
                register_isolation(ids, folders);
                settle(&outcome);
            }
            Err(payload) => {
                warn!(
                    "Startup ordering: per-item recovery panicked (folder kept isolated): {}",
                    panic_payload_message(payload.as_ref())
                );
                with_recovery_runtime(runtime, |rt| {
                    rt.status
                        .items
                        .insert(candidate.key.clone(), TrackedRecoveryItemState::Failed);
                });
            }
        }
    }
}

/// Phased startup pipeline: bounded pre-check (archive replay + read-only
/// inventory) under `StartupCoordinator` retry/global rules -> register merged
/// isolation -> initialize queue once -> serial background recovery of
/// candidates while healthy queue jobs run.
///
/// `run_startup_pipeline` is kept unchanged for its original contract/tests.
async fn run_phased_startup_pipeline<P, PFut, I, Reg, R, RFut, K, S, St>(
    coordinator: &Mutex<StartupCoordinator>,
    runtime: &Mutex<StartupRecoveryRuntime>,
    pass_lock: &tokio::sync::Mutex<()>,
    mut precheck: P,
    mut init_queue: I,
    mut register_isolation: Reg,
    mut recover_one: R,
    mut kick_worker: K,
    mut should_stop: S,
    mut settle: St,
) -> StartupPipelineOutcome
where
    P: FnMut() -> PFut,
    PFut: std::future::Future<Output = Result<PhasedPrecheckReport, String>>,
    I: FnMut(),
    Reg: FnMut(Vec<String>, Vec<String>),
    R: FnMut(StartupRecoveryCandidate) -> RFut,
    RFut: std::future::Future<Output = CandidateAttemptResult>,
    K: FnMut(),
    S: FnMut() -> bool,
    St: FnMut(&CandidateAttemptResult),
{
    use futures_util::FutureExt;
    let _pass_guard = pass_lock.lock().await;
    with_recovery_runtime(runtime, |rt| {
        rt.status = StartupRecoveryStatusTracker::default();
        rt.isolation.clear();
    });

    let accepted = loop {
        let entered = with_startup_coordinator(coordinator, |c| c.begin_recovery().is_ok());
        if !entered {
            error!(
                "Startup ordering: cannot enter phased pre-check (coordinator phase={:?}); queue init stays blocked",
                with_startup_coordinator(coordinator, |c| c.phase())
            );
            with_recovery_runtime(runtime, |rt| rt.status.fatal_failed = true);
            return StartupPipelineOutcome::RecoveryFailed;
        }
        // Waiting on an update is not a failed inventory. A long download
        // must not consume the retry budget and strand the queue until restart.
        let guard = loop {
            if let Some(guard) = try_begin_recovery() {
                break guard;
            }
            if exit_in_progress() {
                return StartupPipelineOutcome::RecoveryFailed;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        let outcome = std::panic::AssertUnwindSafe(precheck()).catch_unwind().await;
        drop(guard);

        match outcome {
            Ok(Ok(report)) => {
                let summary = &report.summary;
                if summary.global_transient_errors > 0 {
                    warn!(
                        "Startup ordering: phased pre-check saw {} global transient error(s); queue init blocked pending bounded retry",
                        summary.global_transient_errors
                    );
                }
                if summary.hard_failures > 0 {
                    warn!(
                        "Startup ordering: phased pre-check saw {} isolated per-item hard failure(s); originals preserved",
                        summary.hard_failures
                    );
                }
                if summary.item_transient_errors > 0 {
                    warn!(
                        "Startup ordering: phased pre-check saw {} item-scoped transient error(s)",
                        summary.item_transient_errors
                    );
                }
                let disposition = with_startup_coordinator(coordinator, |c| {
                    c.recovery_scan(
                        summary.global_transient_errors,
                        summary.item_transient_errors,
                    )
                    .unwrap_or(RecoveryScanOutcome::Failed)
                });
                match disposition {
                    RecoveryScanOutcome::ReadyForQueue => break report,
                    RecoveryScanOutcome::RetryPending => {
                        tokio::task::yield_now().await;
                        continue;
                    }
                    RecoveryScanOutcome::Failed => {
                        error!(
                            "Startup ordering: global errors persisted through bounded pre-check retries; queue init deferred to next start"
                        );
                        with_recovery_runtime(runtime, |rt| rt.status.fatal_failed = true);
                        return StartupPipelineOutcome::RecoveryFailed;
                    }
                }
            }
            Ok(Err(error)) => {
                warn!(
                    "Startup ordering: phased pre-check returned ordinary error (treated as global, bounded retry): {}",
                    error
                );
                let disposition = with_startup_coordinator(coordinator, |c| {
                    c.recovery_scan(1, 0).unwrap_or(RecoveryScanOutcome::Failed)
                });
                match disposition {
                    RecoveryScanOutcome::RetryPending => continue,
                    _ => {
                        with_recovery_runtime(runtime, |rt| rt.status.fatal_failed = true);
                        return StartupPipelineOutcome::RecoveryFailed;
                    }
                }
            }
            Err(payload) => {
                error!(
                    "Startup ordering: phased pre-check panicked: {}",
                    panic_payload_message(payload.as_ref())
                );
                let retry =
                    with_startup_coordinator(coordinator, |c| c.recovery_failed().unwrap_or(false));
                if retry {
                    continue;
                }
                with_recovery_runtime(runtime, |rt| rt.status.fatal_failed = true);
                return StartupPipelineOutcome::RecoveryFailed;
            }
        }
    };

    // Merge temporary candidate occupancy with failed/corruption isolation and
    // register BEFORE queue init (replace-all via our complete mirror).
    with_recovery_runtime(runtime, |rt| {
        rt.isolation.clear();
        rt.status.items.clear();
        for candidate in &accepted.candidates {
            rt.isolation.upsert_fresh(candidate);
            rt.status
                .items
                .insert(candidate.key.clone(), TrackedRecoveryItemState::Pending);
        }
        for candidate in &accepted.pre_isolated_failed {
            rt.isolation.upsert_fresh(candidate);
            rt.status
                .items
                .entry(candidate.key.clone())
                .or_insert(TrackedRecoveryItemState::Failed);
        }
    });
    let (ids, folders) = with_recovery_runtime(runtime, |rt| rt.isolation.lists());
    register_isolation(ids, folders);

    if !with_startup_coordinator(coordinator, |c| c.begin_queue_init().is_ok()) {
        error!(
            "Startup ordering: coordinator refused phased queue init (phase={:?})",
            with_startup_coordinator(coordinator, |c| c.phase())
        );
        with_recovery_runtime(runtime, |rt| rt.status.fatal_failed = true);
        return StartupPipelineOutcome::RecoveryFailed;
    }
    init_queue();
    with_recovery_runtime(runtime, |rt| rt.status.queue_initialized = true);
    info!(
        "Startup ordering: queue initialized after dependency/archive/inventory pre-check and isolation registration; healthy jobs unblocked"
    );

    if !accepted.candidates.is_empty() {
        let _running_guard = PassRunningGuard::new(runtime);
        run_serial_candidate_pass(
            runtime,
            accepted.candidates,
            &mut recover_one,
            &mut register_isolation,
            &mut kick_worker,
            &mut should_stop,
            &mut settle,
        )
        .await;
    }
    StartupPipelineOutcome::QueueInitialized
}

/// Manual retry pass (caller holds pass lock and has verified queue readiness).
/// Re-inventories current candidates on disk (including previously failed ones
/// regardless of unchanged failure fingerprints). Only retry existing isolated
/// folders. A missing mount or changed save root must not remove protection.
async fn run_phased_retry<In, InFut, Reg, R, RFut, K, S, St>(
    runtime: &Mutex<StartupRecoveryRuntime>,
    mut inventory: In,
    mut register_isolation: Reg,
    mut recover_one: R,
    mut kick_worker: K,
    mut should_stop: S,
    mut settle: St,
) -> Result<(), String>
where
    In: FnMut() -> InFut,
    InFut: std::future::Future<Output = Result<PhasedPrecheckReport, String>>,
    Reg: FnMut(Vec<String>, Vec<String>),
    R: FnMut(StartupRecoveryCandidate) -> RFut,
    RFut: std::future::Future<Output = CandidateAttemptResult>,
    K: FnMut(),
    S: FnMut() -> bool,
    St: FnMut(&CandidateAttemptResult),
{
    use futures_util::FutureExt;
    let running_guard = PassRunningGuard::new(runtime);
    let inventory_result = std::panic::AssertUnwindSafe(inventory()).catch_unwind().await;
    let report = match inventory_result {
        Ok(Ok(report)) if report.summary.global_transient_errors == 0 => report,
        Ok(Ok(report)) => {
            warn!(
                "Startup ordering: manual retry inventory saw {} global transient error(s); keeping existing isolation",
                report.summary.global_transient_errors
            );
            drop(running_guard);
            return Err("startup_recovery_check_failed".to_string());
        }
        Ok(Err(error)) => {
            warn!("Startup ordering: manual retry inventory failed: {}", error);
            drop(running_guard);
            return Err("startup_recovery_check_failed".to_string());
        }
        Err(payload) => {
            error!(
                "Startup ordering: manual retry inventory panicked: {}",
                panic_payload_message(payload.as_ref())
            );
            drop(running_guard);
            return Err("startup_recovery_check_failed".to_string());
        }
    };

    let mut seen = HashSet::new();
    let mut targets = Vec::new();
    let allowed = with_recovery_runtime(runtime, |rt| rt.isolation.entries.keys().cloned().collect::<BTreeSet<_>>());
    for candidate in report
        .candidates
        .into_iter()
        .chain(report.pre_isolated_failed)
    {
        if allowed.contains(&candidate.key) && seen.insert(candidate.key.clone()) {
            targets.push(candidate);
        }
    }
    if targets.is_empty() && !allowed.is_empty() {
        return Err("startup_recovery_check_failed".to_string());
    }

    with_recovery_runtime(runtime, |rt| {
        for candidate in &targets {
            rt.isolation.merge_recording_ids(&candidate.key, &candidate.recording_ids);
        }
        for candidate in &targets {
            rt.status
                .items
                .insert(candidate.key.clone(), TrackedRecoveryItemState::Pending);
        }
    });
    let (ids, folders) = with_recovery_runtime(runtime, |rt| rt.isolation.lists());
    register_isolation(ids, folders);

    run_serial_candidate_pass(
        runtime,
        targets,
        &mut recover_one,
        &mut register_isolation,
        &mut kick_worker,
        &mut should_stop,
        &mut settle,
    )
    .await;
    drop(running_guard);
    Ok(())
}

fn startup_retry_precheck_error(
    exiting: bool,
    update_active: bool,
    queue_ready_for_retry: bool,
) -> Option<&'static str> {
    if exiting {
        Some("startup_recovery_exiting")
    } else if update_active {
        Some("startup_recovery_update_active")
    } else if !queue_ready_for_retry {
        Some("startup_recovery_not_ready")
    } else {
        None
    }
}

async fn build_phased_precheck_from_inventory<R: Runtime>(
    app: &AppHandle<R>,
    inv: crate::audio::orphan_recovery::OrphanInventoryReport,
    journals_seen: usize,
    extra_global_errors: usize,
    extra_hard_failures: usize,
) -> PhasedPrecheckReport {
    let mut all_folder_keys: Vec<String> = Vec::new();
    for c in inv
        .candidates
        .iter()
        .chain(inv.known_failed.iter())
        .chain(inv.intake_failed.iter())
    {
        all_folder_keys.push(c.folder_key.clone());
    }

    let mut id_resolution_global_errors = 0usize;
    let mut folder_map: HashMap<String, Vec<(String, String)>> = HashMap::new();
    if !all_folder_keys.is_empty() {
        match app.try_state::<crate::state::AppState>() {
            Some(state) => match folder_recording_map_on_pool(state.db_manager.pool()).await {
                Ok(map) => folder_map = map,
                Err(e) => {
                    id_resolution_global_errors = 1;
                    warn!(
                        "Startup ordering: failed to resolve recording ids for isolation; treated as global retryable error: {}",
                        e
                    );
                }
            },
            None => {
                id_resolution_global_errors = 1;
                warn!(
                    "Startup ordering: AppState unavailable while resolving candidate recording ids; treated as global retryable error"
                );
            }
        }
    }

    let to_candidate =
        |c: crate::audio::orphan_recovery::OrphanRecoveryCandidate| -> StartupRecoveryCandidate {
            let norm = normalize_isolation_key(&c.folder_key);
            let mut folder_paths = vec![c.folder_key];
            let mut recording_ids = Vec::new();
            if let Some(rows) = folder_map.get(&norm) {
                for (id, db_folder) in rows {
                    recording_ids.push(id.clone());
                    folder_paths.push(db_folder.clone());
                }
            }
            folder_paths.sort();
            folder_paths.dedup();
            recording_ids.sort();
            recording_ids.dedup();
            StartupRecoveryCandidate {
                key: norm,
                folder: c.folder,
                folder_paths,
                recording_ids,
            }
        };

    let candidates: Vec<StartupRecoveryCandidate> = inv
        .candidates
        .into_iter()
        .map(|c| to_candidate(c))
        .collect();
    let mut seen_failed = HashSet::new();
    let mut pre_isolated_failed = Vec::new();
    for c in inv.known_failed.into_iter().chain(inv.intake_failed) {
        let candidate = to_candidate(c);
        if seen_failed.insert(candidate.key.clone()) {
            pre_isolated_failed.push(candidate);
        }
    }

    let isolated_folders: Vec<String> = candidates
        .iter()
        .chain(pre_isolated_failed.iter())
        .flat_map(|c| c.folder_paths.iter().cloned())
        .collect();
    let mut isolated_recording_ids: Vec<String> = candidates
        .iter()
        .chain(pre_isolated_failed.iter())
        .flat_map(|c| c.recording_ids.iter().cloned())
        .collect();
    isolated_recording_ids.sort();
    isolated_recording_ids.dedup();

    PhasedPrecheckReport {
        summary: RecoveryScanSummary {
            recovered: 0,
            journals_seen,
            global_transient_errors: inv.global_transient_errors.len()
                + extra_global_errors
                + id_resolution_global_errors,
            item_transient_errors: inv.item_transient_errors.len(),
            hard_failures: inv.hard_failures.len() + extra_hard_failures,
            isolated_folders,
            isolated_recording_ids,
        },
        candidates,
        pre_isolated_failed,
    }
}

async fn recover_one_startup_candidate<R: Runtime>(
    app: &AppHandle<R>,
    candidate: &StartupRecoveryCandidate,
) -> CandidateAttemptResult {
    let Some(state) = app.try_state::<crate::state::AppState>() else {
        warn!("Startup ordering: database state unavailable during candidate recovery; folder stays isolated");
        return CandidateAttemptResult {
            completed: false,
            recording_ids: candidate.recording_ids.clone(),
            outcomes: Vec::new(),
        };
    };
    let pool = state.db_manager.pool().clone();
    let report = crate::audio::orphan_recovery::recover_single_orphan_folder(
        &pool,
        &candidate.folder,
    )
    .await;

    let completed = report.global_transient_errors.is_empty()
        && report.item_transient_errors.is_empty()
        && report.isolated_folders.is_empty();
    if completed {
        info!("Startup ordering: candidate recovery completed/verified; releasing only its isolation");
        return CandidateAttemptResult {
            completed: true,
            recording_ids: Vec::new(),
            outcomes: report.outcomes,
        };
    }

    // Persist failure fingerprint only for non-global, non-item-transient
    // (hard / recoverable-input) failures: unchanged folders are isolated as
    // failed on later restarts instead of repeating long synthesis. Transient
    // item / DB commit errors stay eligible for automatic retry next start.
    if report.global_transient_errors.is_empty()
        && report.item_transient_errors.is_empty()
        && !report.hard_failures.is_empty()
    {
        crate::audio::orphan_recovery::remember_startup_failure_fingerprint(&candidate.folder);
    }
    let folder_key = candidate.folder.to_string_lossy().to_string();
    let recording_ids = recording_ids_for_folder_on_pool(&pool, &folder_key).await;
    warn!(
        "Startup ordering: candidate recovery failed ({} isolated folder entries remain); originals preserved, isolation kept",
        report.isolated_folders.len()
    );
    CandidateAttemptResult {
        completed: false,
        recording_ids,
        outcomes: report.outcomes,
    }
}

/// Production startup driver, called only after model dir, database, remote
/// endpoint+license config and remote-enabled switch are loaded.
///
/// Order guarantees:
/// 1. Bounded pre-check under `StartupCoordinator` global error retry rules:
///    archive crash-journal replay FIRST, then read-only candidate inventory
///    (no `try_recover_one` synthesis before queue init) + DB recording ID
///    resolution. Persistent global errors still block queue init.
/// 2. Candidate temporary occupancy (by normalized folder AND DB recording ID)
///    is merged with failed/corrupt isolation and registered before init.
/// 3. Queue init runs once (waking healthy jobs/workers immediately).
/// 4. Candidates are recovered serially in the background inside this task
///    (so `lib.rs`'s startup task abort still covers background synthesis on
///    exit). Success releases ONLY that folder's isolation and kicks the
///    worker; failure keeps isolation, materials and a failure fingerprint.
pub async fn run_ordered_startup<R: Runtime>(app: AppHandle<R>) {
    let precheck_app = app.clone();
    let init_app = app.clone();
    let recover_app = app.clone();
    let kick_app = app.clone();
    let settle_app = app.clone();
    let outcome = run_phased_startup_pipeline(
        &STARTUP_COORDINATOR,
        &STARTUP_RECOVERY_RUNTIME,
        &STARTUP_RECOVERY_PASS_LOCK,
        move || {
            let precheck_app = precheck_app.clone();
            async move {
                // Archive crash journals FIRST so completed/rolled-back
                // archives are never re-imported by orphan recovery.
                let archive_report =
                    crate::audio::recording_archive::recover_archive_journals_for_app(&precheck_app)
                        .await;
                if archive_report.journals_seen > 0 {
                    info!(
                        "Startup ordering: archive journals seen={} rolled_back={} finalized={} unresolved={} transient={} hard={}",
                        archive_report.journals_seen,
                        archive_report.rolled_back_journals.len(),
                        archive_report.finalized_journals.len(),
                        archive_report.unresolved_journals.len(),
                        archive_report.transient_errors.len(),
                        archive_report.hard_failures.len(),
                    );
                }
                for error in archive_report.transient_errors.iter().take(5) {
                    warn!("Startup ordering: archive journal transient error: {}", error);
                }
                for error in archive_report.hard_failures.iter().take(5) {
                    warn!(
                        "Startup ordering: archive journal hard failure (journal kept for inspection): {}",
                        error
                    );
                }

                let inv =
                    crate::audio::orphan_recovery::inventory_orphan_recovery_for_app(&precheck_app)
                        .await;
                for error in inv.global_transient_errors.iter().take(5) {
                    warn!(
                        "Startup ordering: orphan pre-inventory GLOBAL transient error (blocks queue init): {}",
                        error
                    );
                }
                for error in inv.item_transient_errors.iter().take(5) {
                    warn!(
                        "Startup ordering: orphan pre-inventory item transient error (isolate after bounded retry): {}",
                        error
                    );
                }
                for error in inv.hard_failures.iter().take(5) {
                    warn!(
                        "Startup ordering: orphan pre-inventory hard failure (preserved, isolated): {}",
                        error
                    );
                }
                info!(
                    "Startup ordering: pre-inventory candidates={} known_failed_unchanged={} intake_failed={} global_errors={}",
                    inv.candidates.len(),
                    inv.known_failed.len(),
                    inv.intake_failed.len(),
                    inv.global_transient_errors.len()
                );
                Ok(build_phased_precheck_from_inventory(
                    &precheck_app,
                    inv,
                    archive_report.journals_seen,
                    archive_report.transient_errors.len(),
                    archive_report.hard_failures.len(),
                )
                .await)
            }
        },
        move || {
            crate::audio::retranscription_queue::init(&init_app);
        },
        move |ids: Vec<String>, folders: Vec<String>| {
            crate::audio::retranscription_queue::set_isolated_recordings(ids, folders);
        },
        move |candidate: StartupRecoveryCandidate| {
            let recover_app = recover_app.clone();
            async move { recover_one_startup_candidate(&recover_app, &candidate).await }
        },
        move || {
            crate::audio::retranscription_queue::kick_retranscription_worker(&kick_app);
        },
        move || exit_in_progress(),
        move |result: &CandidateAttemptResult| {
            crate::audio::orphan_recovery::emit_orphan_recovered_event(&settle_app, &result.outcomes);
        },
    )
    .await;
    if outcome == StartupPipelineOutcome::RecoveryFailed {
        warn!("Startup ordering: phased startup ended without queue initialization");
    }
}

/// User-triggered retry of failed / deferred startup orphan recovery items.
///
/// Runs one serial pass and resolves when the pass finishes (`Ok(())` even if
/// individual items failed again — inspect `startup_recovery_status()` for
/// `failed` / `completed` counts; failed items stay isolated with materials
/// preserved). Returns `Err` with a stable path-free code when the pass could
/// not run:
/// - `"startup_recovery_busy"` — another startup/retry pass is running;
/// - `"startup_recovery_not_ready"` — initial queue init has not succeeded;
/// - `"startup_recovery_update_active"` — an update session holds the gate;
/// - `"startup_recovery_exiting"` — graceful exit is in progress;
/// - `"startup_recovery_check_failed"` — re-inventory hit global IO/DB errors
///   (existing isolation and materials are left untouched).
pub async fn retry_startup_recovery<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    let update_active = lock_update_gate().update_in_progress
        || UPDATE_SESSION_ACTIVE.load(Ordering::SeqCst);
    let queue_ready_for_retry = with_recovery_runtime(&STARTUP_RECOVERY_RUNTIME, |rt| {
        rt.status.queue_initialized && !rt.status.fatal_failed
    });
    if let Some(code) = startup_retry_precheck_error(
        exit_in_progress(),
        update_active,
        queue_ready_for_retry,
    ) {
        return Err(code.to_string());
    }
    let Ok(_pass_guard) = STARTUP_RECOVERY_PASS_LOCK.try_lock() else {
        return Err("startup_recovery_busy".to_string());
    };
    if let Some(code) = startup_retry_precheck_error(
        exit_in_progress(),
        lock_update_gate().update_in_progress || UPDATE_SESSION_ACTIVE.load(Ordering::SeqCst),
        true,
    ) {
        return Err(code.to_string());
    }

    let inventory_app = app.clone();
    let recover_app = app.clone();
    let kick_app = app.clone();
    let settle_app = app.clone();
    run_phased_retry(
        &STARTUP_RECOVERY_RUNTIME,
        move || {
            let inventory_app = inventory_app.clone();
            async move {
                let inv = crate::audio::orphan_recovery::inventory_orphan_recovery_for_app(
                    &inventory_app,
                )
                .await;
                Ok(build_phased_precheck_from_inventory(&inventory_app, inv, 0, 0, 0).await)
            }
        },
        move |ids: Vec<String>, folders: Vec<String>| {
            crate::audio::retranscription_queue::set_isolated_recordings(ids, folders);
        },
        move |candidate: StartupRecoveryCandidate| {
            let recover_app = recover_app.clone();
            async move { recover_one_startup_candidate(&recover_app, &candidate).await }
        },
        move || {
            crate::audio::retranscription_queue::kick_retranscription_worker(&kick_app);
        },
        move || {
            exit_in_progress()
                || UPDATE_SESSION_ACTIVE.load(Ordering::SeqCst)
                || lock_update_gate().update_in_progress
        },
        move |result: &CandidateAttemptResult| {
            crate::audio::orphan_recovery::emit_orphan_recovered_event(&settle_app, &result.outcomes);
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    // ---- update / recording gate -----------------------------------------

    #[test]
    fn update_guard_rejects_each_busy_blocker_without_setting_the_lock() {
        let cases: Vec<(&str, LifecycleSignals)> = vec![
            (
                "recording",
                LifecycleSignals {
                    recording: true,
                    ..Default::default()
                },
            ),
            (
                "recording",
                LifecycleSignals {
                    recording_starting: true,
                    ..Default::default()
                },
            ),
            (
                "paused",
                LifecycleSignals {
                    paused: true,
                    ..Default::default()
                },
            ),
            (
                "stopping",
                LifecycleSignals {
                    stopping: true,
                    ..Default::default()
                },
            ),
            (
                "saving",
                LifecycleSignals {
                    saving: true,
                    ..Default::default()
                },
            ),
            (
                "recovering",
                LifecycleSignals {
                    recovering: true,
                    ..Default::default()
                },
            ),
            (
                "paid_queue_active",
                LifecycleSignals {
                    paid_queue_active: true,
                    ..Default::default()
                },
            ),
        ];
        for (expected, signals) in cases {
            let mut gate = UpdateGate::default();
            let err = gate
                .try_begin_update(&signals)
                .expect_err("busy signals must reject begin");
            assert!(err.contains(expected), "unexpected error: {err}");
            assert!(
                !gate.update_in_progress,
                "rejected begin must not leave a lock"
            );
            assert!(
                gate.owner_token.is_none(),
                "rejected begin must not install an owner token"
            );
            let status = signals.status();
            assert!(status.blocking);
            assert!(status.blockers.iter().any(|b| b == expected));

            // No stale lock from the rejected attempt: a clean retry succeeds.
            gate.try_begin_update(&LifecycleSignals::default())
                .expect("clean retry after rejection must succeed");
            assert!(gate.update_in_progress);
        }
    }

    #[test]
    fn update_guard_blocks_recording_start_until_the_owner_ends_the_session() {
        let mut gate = UpdateGate::default();
        gate.try_begin_update(&LifecycleSignals::default())
            .unwrap();
        let token = gate
            .owner_token
            .clone()
            .expect("a successful begin issues an owner token");
        assert!(!token.is_empty());
        let err = gate
            .try_begin_recording(false)
            .expect_err("start_recording must be rejected during update session");
        assert!(err.contains("update"), "unexpected error: {err}");
        assert!(!gate.recording_starting);

        // A second independent begin is rejected and never changes the owner.
        let err = gate
            .try_begin_update(&LifecycleSignals::default())
            .expect_err("second begin must be rejected while held");
        assert_eq!(err, UPDATE_SESSION_ALREADY_ACTIVE);
        assert_eq!(gate.owner_token.as_deref(), Some(token.as_str()));

        // A wrong/non-owner token cannot release the lock.
        assert_eq!(
            gate.end_update("not-the-owner"),
            Err(UPDATE_SESSION_OWNER_MISMATCH)
        );
        assert!(gate.update_in_progress);

        // Frontend calls end after an install failure -> no stale lock.
        assert_eq!(gate.end_update(&token), Ok(()));
        assert!(!gate.update_in_progress);
        assert!(gate.owner_token.is_none());
        assert!(
            !owns_update_session(&gate, Some(token.as_str())),
            "after release the old owner must not be reported as owning the session"
        );
        assert_eq!(gate.end_update(&token), Err(UPDATE_SESSION_OWNER_MISMATCH));
        gate.try_begin_recording(false)
            .expect("recording allowed after update session ended");
        assert!(gate.recording_starting);
    }

    #[test]
    fn wrong_empty_and_stale_end_tokens_leave_lock_and_owner_untouched() {
        let mut gate = UpdateGate::default();
        gate.try_begin_update(&LifecycleSignals::default())
            .unwrap();
        let token = gate.owner_token.clone().unwrap();
        for bad in ["wrong", "", "00000000-0000-0000-0000-000000000000"] {
            assert_eq!(gate.end_update(bad), Err(UPDATE_SESSION_OWNER_MISMATCH));
            assert!(
                gate.update_in_progress,
                "a non-owner release must leave the lock set"
            );
            assert_eq!(gate.owner_token.as_deref(), Some(token.as_str()));
        }
        assert_eq!(gate.end_update(&token), Ok(()));
        assert!(!gate.update_in_progress);
        // Calling end again with the old token must not touch any future lock.
        assert_eq!(gate.end_update(&token), Err(UPDATE_SESSION_OWNER_MISMATCH));
    }

    #[test]
    fn late_old_token_cannot_release_a_newer_update_session() {
        let mut gate = UpdateGate::default();
        gate.try_begin_update(&LifecycleSignals::default())
            .unwrap();
        let old = gate.owner_token.clone().unwrap();
        assert_eq!(gate.end_update(&old), Ok(()));
        gate.try_begin_update(&LifecycleSignals::default())
            .unwrap();
        let new = gate.owner_token.clone().unwrap();
        assert_ne!(old, new, "each begin must generate a fresh token");
        assert!(owns_update_session(&gate, Some(new.as_str())));
        assert!(
            !owns_update_session(&gate, Some(old.as_str())),
            "a pre-install recheck with the old token must fail closed"
        );
        assert_eq!(gate.end_update(&old), Err(UPDATE_SESSION_OWNER_MISMATCH));
        assert!(gate.update_in_progress);
        assert_eq!(gate.owner_token.as_deref(), Some(new.as_str()));
        assert_eq!(gate.end_update(&new), Ok(()));
    }

    #[test]
    fn update_status_owner_check_is_true_only_for_the_active_token() {
        let mut gate = UpdateGate::default();
        assert!(!owns_update_session(&gate, Some("anything")));
        gate.try_begin_update(&LifecycleSignals::default())
            .unwrap();
        let token = gate.owner_token.clone().unwrap();
        assert!(owns_update_session(&gate, Some(token.as_str())));
        assert!(!owns_update_session(&gate, Some("other")));
        assert!(!owns_update_session(&gate, Some("")));
        assert!(!owns_update_session(&gate, None));

        let status = LifecycleSignals {
            update_in_progress: true,
            ..Default::default()
        }
        .status();
        assert!(!status.owns_update_session);
        assert!(status.owner_token.is_none());
    }

    #[test]
    fn concurrent_begin_requests_have_exactly_one_winner() {
        use std::sync::Barrier;
        let gate = Arc::new(Mutex::new(UpdateGate::default()));
        let barrier = Arc::new(Barrier::new(8));
        let mut threads = Vec::new();
        for _ in 0..8 {
            let gate = gate.clone();
            let barrier = barrier.clone();
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                let mut gate = gate.lock().unwrap();
                gate.try_begin_update(&LifecycleSignals::default())
                    .map(|_| gate.owner_token.clone().unwrap())
            }));
        }
        let results: Vec<Result<String, String>> = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect();
        let winners: Vec<&String> = results.iter().filter_map(|result| result.as_ref().ok()).collect();
        assert_eq!(
            winners.len(),
            1,
            "exactly one concurrent begin may win: {results:?}"
        );
        assert_eq!(
            results
                .iter()
                .filter(|result| result.as_ref().err().map(String::as_str)
                    == Some(UPDATE_SESSION_ALREADY_ACTIVE))
                .count(),
            7,
            "every other concurrent begin must get the stable already-active error"
        );
        let winner = winners[0].clone();
        let mut gate = gate.lock().unwrap();
        assert_eq!(gate.owner_token.as_deref(), Some(winner.as_str()));
        assert_eq!(gate.end_update(&winner), Ok(()));
    }

    #[test]
    fn serialized_status_shape_includes_owner_fields_but_not_the_token_read_only() {
        let value = serde_json::to_value(LifecycleSignals::default().status()).unwrap();
        for key in [
            "blocking",
            "recording",
            "paused",
            "stopping",
            "saving",
            "recovering",
            "paid_queue_active",
            "update_in_progress",
            "owns_update_session",
            "blockers",
        ] {
            assert!(value.get(key).is_some(), "missing status field {key}: {value}");
        }
        assert!(
            value.get("owner_token").is_none(),
            "read-only status must not leak the owner token"
        );
        let mut begin = LifecycleSignals::default().status();
        begin.owner_token = Some("token-example".to_string());
        begin.owns_update_session = true;
        begin.update_in_progress = true;
        let value = serde_json::to_value(begin).unwrap();
        assert_eq!(value["owner_token"], "token-example");
        assert_eq!(value["owns_update_session"], true);
        assert_eq!(value["update_in_progress"], true);
    }

    #[test]
    fn recording_start_reservation_blocks_update_begin_until_committed() {
        let mut gate = UpdateGate::default();
        gate.try_begin_recording(false).unwrap();
        assert!(
            gate.try_begin_update(&LifecycleSignals {
                recording_starting: true,
                ..Default::default()
            })
            .is_err(),
            "a competing start must win or lose atomically, never both"
        );
        assert!(!gate.update_in_progress);
        assert!(gate.commit_recording());
        assert!(!gate.recording_starting);

        // After the start guard resolves, a clean update begin works again.
        gate.try_begin_update(&LifecycleSignals::default())
            .expect("update allowed after start attempt finished");
    }

    #[test]
    fn update_status_reports_each_field_and_blocker_token() {
        let signals = LifecycleSignals {
            recording: true,
            paused: true,
            stopping: true,
            saving: true,
            recovering: true,
            paid_queue_active: true,
            update_in_progress: false,
            ..Default::default()
        };
        let status = signals.status();
        assert!(status.blocking);
        assert_eq!(
            status.blockers,
            vec![
                "recording",
                "paused",
                "stopping",
                "saving",
                "recovering",
                "paid_queue_active"
            ]
        );
        assert!(!status.update_in_progress);
        let idle = LifecycleSignals {
            update_in_progress: true,
            ..Default::default()
        }
        .status();
        assert!(!idle.blocking);
        assert!(idle.blockers.is_empty());
        assert!(idle.update_in_progress);
    }

    #[test]
    fn paid_queue_predicate_only_counts_active_remote_jobs() {
        assert!(is_paid_active_job("pending", Some("remote"), None));
        assert!(is_paid_active_job(
            "running",
            None,
            Some("qwen3-asr-remote")
        ));
        assert!(is_paid_active_job(
            "running",
            Some("remote"),
            Some("any-model")
        ));
        assert!(!is_paid_active_job(
            "pending",
            Some("sherpaonnx"),
            Some("sense-voice")
        ));
        assert!(!is_paid_active_job(
            "awaiting_confirmation",
            Some("remote"),
            None
        ));
        assert!(!is_paid_active_job("partial", Some("remote"), None));
        assert!(!is_paid_active_job("completed", Some("remote"), None));
        assert!(!is_paid_active_job("failed", Some("remote"), None));
        assert!(!is_paid_active_job("pending", None, None));
    }

    // ---- stop coordinator --------------------------------------------------

    #[test]
    fn stop_budget_is_dynamic_and_a_long_recording_exceeds_the_old_fixed_180s() {
        let duration = 7006.5;
        let budget = stop_wait_budget_for_duration(duration);
        let backstop = crate::audio::recording_commands::save_backstop_timeout(duration);
        assert!(
            budget > Duration::from_secs(180),
            "dynamic close wait must exceed the old fixed 180s limit"
        );
        assert!(backstop > Duration::from_secs(180));
        assert_eq!(
            budget,
            backstop + crate::audio::recording_commands::STOP_NON_SAVE_ALLOWANCE
        );
        assert!(stop_wait_budget_for_duration(7200.0) > stop_wait_budget_for_duration(3600.0));
        assert!(stop_wait_budget_for_duration(0.0) >= Duration::from_secs(300));
    }

    #[tokio::test]
    async fn finished_stop_flight_is_reused_immediately_after_tray_stop() {
        let coordinator = StopCoordinator::default();
        let (flight, created) = coordinator.acquire(Duration::from_secs(5));
        assert!(created);
        assert!(coordinator.in_progress());
        flight.publish(Ok(()));
        assert!(!coordinator.in_progress());

        // Close arrives after tray stop finished: same finished flight, no wait.
        let started = std::time::Instant::now();
        let (joined, created_again) = coordinator.acquire(Duration::from_secs(5));
        assert!(!created_again, "close must not start a second stop/save");
        assert!(Arc::ptr_eq(&flight, &joined));
        let result = tokio::time::timeout(Duration::from_millis(100), joined.wait())
            .await
            .expect("finished tray stop must not make close wait for a timeout");
        assert_eq!(result, Ok(()));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn concurrent_stop_callers_join_one_flight_and_all_get_its_result() {
        let coordinator = Arc::new(StopCoordinator::default());
        let (flight, created) = coordinator.acquire(Duration::from_secs(5));
        assert!(created);
        let mut waiters = Vec::new();
        for _ in 0..8 {
            let f = flight.clone();
            waiters.push(tokio::spawn(async move { f.wait().await }));
        }
        let (joined, created_again) = coordinator.acquire(Duration::from_secs(5));
        assert!(!created_again);
        assert!(Arc::ptr_eq(&flight, &joined));
        flight.publish(Err("save failed".to_string()));
        for waiter in waiters {
            assert_eq!(waiter.await.unwrap(), Err("save failed".to_string()));
        }
        assert!(!coordinator.in_progress());
    }

    #[tokio::test]
    async fn failed_finished_stop_is_still_idempotently_reused_until_a_new_recording() {
        let coordinator = StopCoordinator::default();
        let (flight, _) = coordinator.acquire(Duration::from_secs(5));
        flight.publish(Err("boom".to_string()));
        let (again, created) = coordinator.acquire(Duration::from_secs(5));
        assert!(!created);
        assert!(Arc::ptr_eq(&flight, &again));
        assert_eq!(again.wait().await, Err("boom".to_string()));
        assert!(coordinator.invalidate_finished());
        assert!(!coordinator.in_progress());
    }

    #[tokio::test]
    async fn starting_a_new_recording_invalidates_only_a_finished_stop_flight() {
        let coordinator = StopCoordinator::default();
        let (flight, _) = coordinator.acquire(Duration::from_secs(5));
        assert!(!coordinator.invalidate_finished());
        assert!(Arc::ptr_eq(&flight, &coordinator.acquire(Duration::from_secs(5)).0));
        flight.publish(Ok(()));
        assert!(coordinator.invalidate_finished());
        let (fresh, created) = coordinator.acquire(Duration::from_secs(5));
        assert!(created);
        assert!(!Arc::ptr_eq(&flight, &fresh));
    }

    #[tokio::test]
    async fn bounded_stop_wait_joins_a_fake_save_that_finishes_in_budget() {
        let cancel_calls = Arc::new(AtomicUsize::new(0));
        let canceller = cancel_calls.clone();
        let mut task = tokio::spawn(async { "saved" });
        let outcome = await_stop_task_bounded(
            &mut task,
            tokio::time::Instant::now() + Duration::from_secs(5),
            move || {
                canceller.fetch_add(1, Ordering::SeqCst);
            },
            Duration::from_millis(20),
            Duration::from_millis(20),
        )
        .await;
        assert!(matches!(outcome, BoundedStopOutcome::Finished(Ok("saved"))));
        assert_eq!(cancel_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn bounded_stop_wait_cancels_and_reaps_a_hung_fake_save_at_its_deadline() {
        let cancel_calls = Arc::new(AtomicUsize::new(0));
        let canceller = cancel_calls.clone();
        let mut task = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        let started = tokio::time::Instant::now();
        let outcome = await_stop_task_bounded(
            &mut task,
            started + Duration::from_millis(40),
            move || {
                canceller.fetch_add(1, Ordering::SeqCst);
            },
            Duration::from_millis(30),
            Duration::from_millis(30),
        )
        .await;
        assert!(
            matches!(
                outcome,
                BoundedStopOutcome::CancelledJoined(Err(ref e)) if e.is_cancelled()
            ),
            "deadline must cancel then join the hung fake save"
        );
        assert_eq!(cancel_calls.load(Ordering::SeqCst), 1);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(task.is_finished());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bounded_stop_wait_reports_unreaped_when_abort_cannot_join() {
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let mut task = tokio::spawn(async move {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
        });
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("blocking fake save started");
        let outcome = await_stop_task_bounded(
            &mut task,
            tokio::time::Instant::now() + Duration::from_millis(20),
            || {},
            Duration::from_millis(20),
            Duration::from_millis(20),
        )
        .await;
        assert!(matches!(outcome, BoundedStopOutcome::Unreaped));
        // The helper keeps the handle (caller must exit to reap in production).
        release_tx.send(()).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    }

    // ---- startup ordering --------------------------------------------------

    #[test]
    fn startup_orders_dependencies_then_recovery_then_queue_init() {
        let mut c = StartupCoordinator::new(2);
        assert_eq!(c.phase(), StartupPhase::WaitingForDependencies);
        assert!(!c.queue_init_allowed());
        assert!(c.begin_queue_init().is_err());
        assert!(c.begin_recovery().is_err());

        c.dependencies_ready().unwrap();
        assert_eq!(c.phase(), StartupPhase::DependenciesReady);
        assert!(!c.queue_init_allowed());
        assert!(c.begin_queue_init().is_err(), "queue refused before recovery");

        c.begin_recovery().unwrap();
        assert_eq!(c.phase(), StartupPhase::Recovering);
        assert!(c.begin_queue_init().is_err(), "queue refused during recovery");

        c.recovery_succeeded().unwrap();
        assert!(c.queue_init_allowed());
        c.begin_queue_init().unwrap();
        assert_eq!(c.phase(), StartupPhase::QueueInitialized);
        assert!(!c.queue_init_allowed());
        assert!(c.begin_queue_init().is_err(), "queue init cannot run twice");
    }

    #[test]
    fn startup_dependency_failure_is_terminal_and_blocks_queue_init() {
        let mut c = StartupCoordinator::new(2);
        c.dependencies_ready().unwrap();
        c.dependencies_failed().unwrap();
        assert!(c.is_failed());
        assert!(c.begin_recovery().is_err());
        assert!(!c.queue_init_allowed());
        assert!(c.begin_queue_init().is_err());
    }

    #[test]
    fn startup_recovery_failure_retries_without_opening_queue_init() {
        let mut c = StartupCoordinator::new(2);
        c.dependencies_ready().unwrap();
        c.begin_recovery().unwrap();
        assert!(c.recovery_failed().unwrap(), "first failure may retry");
        assert_eq!(c.phase(), StartupPhase::RecoveryRetryPending);
        assert!(!c.queue_init_allowed());
        assert!(c.begin_queue_init().is_err());

        c.begin_recovery().unwrap();
        c.recovery_succeeded().unwrap();
        assert!(c.queue_init_allowed());
        c.begin_queue_init().unwrap();
    }

    #[test]
    fn startup_recovery_failure_exhausts_retries_and_refuses_queue_init() {
        let mut c = StartupCoordinator::new(2);
        c.dependencies_ready().unwrap();
        c.begin_recovery().unwrap();
        assert!(c.recovery_failed().unwrap());
        c.begin_recovery().unwrap();
        assert!(
            !c.recovery_failed().unwrap(),
            "second failure exhausts the configured attempts"
        );
        assert!(c.is_failed());
        assert!(!c.queue_init_allowed());
        assert!(c.begin_queue_init().is_err());
        assert!(c.begin_recovery().is_err());
    }

    #[test]
    fn startup_rejects_out_of_order_and_duplicate_transitions() {
        let mut c = StartupCoordinator::new(2);
        assert!(c.recovery_succeeded().is_err());
        assert!(c.recovery_failed().is_err());
        c.dependencies_ready().unwrap();
        assert!(c.dependencies_ready().is_err());
        c.begin_recovery().unwrap();
        assert!(c.begin_recovery().is_err());
        assert!(c.begin_queue_init().is_err());
        c.recovery_succeeded().unwrap();
        assert!(c.recovery_succeeded().is_err());
        assert!(c.recovery_failed().is_err());
    }

    #[test]
    fn recovery_report_global_transient_errors_retry_while_queue_init_stays_blocked() {
        let mut c = StartupCoordinator::new(2);
        c.dependencies_ready().unwrap();
        c.begin_recovery().unwrap();
        assert_eq!(
            c.recovery_scan(1, 0).unwrap(),
            RecoveryScanOutcome::RetryPending,
            "ordinary transient/global errors must enter retry, not succeed"
        );
        assert_eq!(c.phase(), StartupPhase::RecoveryRetryPending);
        assert!(!c.queue_init_allowed());
        assert!(c.begin_queue_init().is_err());

        c.begin_recovery().unwrap();
        assert_eq!(
            c.recovery_scan(0, 0).unwrap(),
            RecoveryScanOutcome::ReadyForQueue
        );
        assert!(c.queue_init_allowed());
        c.begin_queue_init().unwrap();
        assert_eq!(c.phase(), StartupPhase::QueueInitialized);
        assert!(c.begin_queue_init().is_err(), "queue init may run only once");
    }

    #[test]
    fn recovery_report_hard_item_failures_do_not_block_or_retry_forever() {
        let mut c = StartupCoordinator::new(2);
        c.dependencies_ready().unwrap();
        c.begin_recovery().unwrap();
        // Isolated malformed/conflicting per-record failures are NOT transient.
        // The scan is accepted, queue init is allowed and called exactly once.
        assert_eq!(
            c.recovery_scan(0, 0).unwrap(),
            RecoveryScanOutcome::ReadyForQueue
        );
        assert!(c.queue_init_allowed());
        c.begin_queue_init().unwrap();
        assert!(c.begin_queue_init().is_err());
        assert_eq!(c.phase(), StartupPhase::QueueInitialized);
    }

    #[test]
    fn recovery_report_transient_errors_exhaust_attempts_without_infinite_retry() {
        let mut c = StartupCoordinator::new(2);
        c.dependencies_ready().unwrap();
        c.begin_recovery().unwrap();
        assert_eq!(
            c.recovery_scan(3, 0).unwrap(),
            RecoveryScanOutcome::RetryPending
        );
        c.begin_recovery().unwrap();
        assert_eq!(
            c.recovery_scan(1, 0).unwrap(),
            RecoveryScanOutcome::Failed
        );
        assert!(c.is_failed());
        assert!(!c.queue_init_allowed());
        assert!(c.begin_queue_init().is_err());
        assert!(c.begin_recovery().is_err(), "no endless retry loop");
    }

    #[test]
    fn recovery_report_item_transient_errors_exhaust_to_isolated_ready_not_global_failure() {
        let mut c = StartupCoordinator::new(2);
        c.dependencies_ready().unwrap();
        c.begin_recovery().unwrap();
        assert_eq!(
            c.recovery_scan(0, 1).unwrap(),
            RecoveryScanOutcome::RetryPending,
            "item-scoped temporary IO errors get a bounded retry first"
        );
        assert!(!c.queue_init_allowed());
        assert!(c.begin_queue_init().is_err());

        c.begin_recovery().unwrap();
        assert_eq!(
            c.recovery_scan(0, 1).unwrap(),
            RecoveryScanOutcome::ReadyForQueue,
            "after bounded retries the item is isolated and the healthy queue proceeds"
        );
        assert!(c.queue_init_allowed());
        c.begin_queue_init().unwrap();
        assert_eq!(c.phase(), StartupPhase::QueueInitialized);
    }

    #[test]
    fn recovery_report_global_error_blocks_even_after_items_were_retried() {
        let mut c = StartupCoordinator::new(2);
        c.dependencies_ready().unwrap();
        c.begin_recovery().unwrap();
        assert_eq!(
            c.recovery_scan(0, 1).unwrap(),
            RecoveryScanOutcome::RetryPending
        );
        c.begin_recovery().unwrap();
        // The second attempt still has a GLOBAL dependency failure: it must
        // fail, not be downgraded to an isolated item just because the budget
        // is now exhausted.
        assert_eq!(
            c.recovery_scan(1, 0).unwrap(),
            RecoveryScanOutcome::Failed
        );
        assert!(c.is_failed());
        assert!(!c.queue_init_allowed());
        assert!(c.begin_queue_init().is_err());
    }

    #[test]
    fn recovery_scan_is_rejected_outside_the_recovering_phase() {
        let mut c = StartupCoordinator::new(2);
        assert!(c.recovery_scan(0, 0).is_err());
        c.dependencies_ready().unwrap();
        assert!(c.recovery_scan(0, 0).is_err());
        c.begin_recovery().unwrap();
        c.recovery_scan(0, 0).unwrap();
        assert_eq!(c.phase(), StartupPhase::ReadyForQueue);
        assert!(
            c.recovery_scan(0, 0).is_err(),
            "scan applies exactly once"
        );
    }

    // ---- save-failure notification consistency (P0-4 rework) ---------------

    #[test]
    fn stopped_success_notification_is_only_shown_for_successful_stop_and_directory() {
        let ok: Result<(), String> = Ok(());
        let directory_failed: Result<(), String> =
            Err("Failed to create save directory: denied".to_string());
        assert!(should_show_stopped_success_notification(&ok, &ok));

        // Save completed with recoverable/error status -> inner Err.
        let save_recoverable: Result<(), String> = Err(
            "Recording stop did not complete: status=recoverable; history_committed=true; writer joined"
                .to_string(),
        );
        let save_error: Result<(), String> = Err(
            "Recording stop did not complete: status=error; history_committed=true; disk full"
                .to_string(),
        );
        // History DB write failure after a completed audio save.
        let history_failed: Result<(), String> = Err(
            "Recording stop did not complete: status=completed; history_committed=false; history write failed"
                .to_string(),
        );
        // Bounded deadline/cancel path.
        let timeout_cancel: Result<(), String> = Err(
            "Recording stop did not complete: status=recoverable; audio writer was cancelled and joined"
                .to_string(),
        );
        for failure in [
            &save_recoverable,
            &save_error,
            &history_failed,
            &timeout_cancel,
        ] {
            assert!(
                !should_show_stopped_success_notification(failure, &ok),
                "failure must suppress success notification: {failure:?}"
            );
            assert!(
                !should_show_stopped_success_notification(&ok, &directory_failed),
                "directory failure must suppress success notification"
            );
        }
    }

    // ---- startup pipeline retry / isolation (P1-1 / P1 isolation rework) ---

    static PIPELINE_TEST_SERIAL: Mutex<()> = Mutex::new(());

    fn pipeline_summary(
        recovered: usize,
        global_transient_errors: usize,
        item_transient_errors: usize,
        hard_failures: usize,
    ) -> RecoveryScanSummary {
        RecoveryScanSummary {
            recovered,
            journals_seen: 0,
            global_transient_errors,
            item_transient_errors,
            hard_failures,
            isolated_folders: Vec::new(),
            isolated_recording_ids: Vec::new(),
        }
    }

    fn new_pipeline_coordinator() -> Mutex<StartupCoordinator> {
        let coordinator = Mutex::new(StartupCoordinator::new(2));
        coordinator.lock().unwrap().dependencies_ready().unwrap();
        coordinator
    }

    #[tokio::test]
    async fn startup_pipeline_ordinary_scan_error_retries_and_inits_queue_once() {
        let _serial = PIPELINE_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let coordinator = new_pipeline_coordinator();
        let scans = Arc::new(AtomicUsize::new(0));
        let inits = Arc::new(AtomicUsize::new(0));
        let scans_for_scan = scans.clone();
        let inits_for_init = inits.clone();
        let outcome = run_startup_pipeline(
            &coordinator,
            move || {
                let attempt = scans_for_scan.fetch_add(1, Ordering::SeqCst);
                async move {
                    if attempt == 0 {
                        // Ordinary report error (not a panic) -> global retry.
                        Err("database is temporarily locked".to_string())
                    } else {
                        Ok(pipeline_summary(1, 0, 0, 0))
                    }
                }
            },
            move || {
                inits_for_init.fetch_add(1, Ordering::SeqCst);
            },
            |_| {},
        )
        .await;
        assert_eq!(outcome, StartupPipelineOutcome::QueueInitialized);
        assert_eq!(scans.load(Ordering::SeqCst), 2, "ordinary error must retry once");
        assert_eq!(inits.load(Ordering::SeqCst), 1, "queue init must run exactly once");
        assert_eq!(
            coordinator.lock().unwrap().phase(),
            StartupPhase::QueueInitialized
        );
    }

    #[tokio::test]
    async fn startup_pipeline_global_transient_errors_block_queue_until_clean_scan() {
        let _serial = PIPELINE_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let coordinator = new_pipeline_coordinator();
        let scans = Arc::new(AtomicUsize::new(0));
        let inits = Arc::new(AtomicUsize::new(0));
        let scans_for_scan = scans.clone();
        let inits_for_init = inits.clone();
        let inits_for_scan = inits.clone();
        let init_was_called_before_second_scan = Arc::new(AtomicUsize::new(0));
        let flag = init_was_called_before_second_scan.clone();
        let outcome = run_startup_pipeline(
            &coordinator,
            move || {
                let attempt = scans_for_scan.fetch_add(1, Ordering::SeqCst);
                let inits_seen = inits_for_scan.load(Ordering::SeqCst);
                let flag = flag.clone();
                async move {
                    if attempt == 0 {
                        // 2 GLOBAL dependency errors must block queue init.
                        Ok(pipeline_summary(1, 2, 0, 0))
                    } else {
                        flag.store(inits_seen, Ordering::SeqCst);
                        // Second scan: only isolated hard failures remain.
                        Ok(pipeline_summary(0, 0, 0, 3))
                    }
                }
            },
            move || {
                inits_for_init.fetch_add(1, Ordering::SeqCst);
            },
            |_| {},
        )
        .await;
        assert_eq!(outcome, StartupPipelineOutcome::QueueInitialized);
        assert_eq!(scans.load(Ordering::SeqCst), 2);
        assert_eq!(
            init_was_called_before_second_scan.load(Ordering::SeqCst),
            0,
            "queue init must stay blocked while global recovery errors remain"
        );
        assert_eq!(inits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn startup_pipeline_hard_item_failures_do_not_loop_and_allow_one_init() {
        let _serial = PIPELINE_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let coordinator = new_pipeline_coordinator();
        let scans = Arc::new(AtomicUsize::new(0));
        let inits = Arc::new(AtomicUsize::new(0));
        let scans_for_scan = scans.clone();
        let inits_for_init = inits.clone();
        let outcome = run_startup_pipeline(
            &coordinator,
            move || {
                scans_for_scan.fetch_add(1, Ordering::SeqCst);
                async {
                    // Isolated malformed/conflicting per-record failures only.
                    Ok(pipeline_summary(0, 0, 0, 4))
                }
            },
            move || {
                inits_for_init.fetch_add(1, Ordering::SeqCst);
            },
            |_| {},
        )
        .await;
        assert_eq!(outcome, StartupPipelineOutcome::QueueInitialized);
        assert_eq!(
            scans.load(Ordering::SeqCst),
            1,
            "hard isolated per-record failures must not cause endless retries"
        );
        assert_eq!(inits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn startup_pipeline_global_transient_errors_exhaust_without_init_or_isolation() {
        let _serial = PIPELINE_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let coordinator = new_pipeline_coordinator();
        let scans = Arc::new(AtomicUsize::new(0));
        let inits = Arc::new(AtomicUsize::new(0));
        let isolation_calls = Arc::new(AtomicUsize::new(0));
        let scans_for_scan = scans.clone();
        let inits_for_init = inits.clone();
        let isolation_for_register = isolation_calls.clone();
        let outcome = run_startup_pipeline(
            &coordinator,
            move || {
                scans_for_scan.fetch_add(1, Ordering::SeqCst);
                async {
                    // GLOBAL dependency failure persists (e.g. DB unavailable).
                    Ok(pipeline_summary(0, 1, 0, 0))
                }
            },
            move || {
                inits_for_init.fetch_add(1, Ordering::SeqCst);
            },
            move |_| {
                isolation_for_register.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await;
        assert_eq!(outcome, StartupPipelineOutcome::RecoveryFailed);
        assert_eq!(scans.load(Ordering::SeqCst), 2, "bounded retries only");
        assert_eq!(inits.load(Ordering::SeqCst), 0, "queue init must stay blocked");
        assert_eq!(
            isolation_calls.load(Ordering::SeqCst),
            0,
            "global failure must not be downgraded into item isolation"
        );
        assert_eq!(coordinator.lock().unwrap().phase(), StartupPhase::Failed);
    }

    #[tokio::test]
    async fn startup_pipeline_item_transient_errors_retry_then_isolate_and_init_once() {
        let _serial = PIPELINE_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let coordinator = new_pipeline_coordinator();
        let scans = Arc::new(AtomicUsize::new(0));
        let inits = Arc::new(AtomicUsize::new(0));
        let isolation_calls = Arc::new(AtomicUsize::new(0));
        let isolation_snapshot = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let scans_for_scan = scans.clone();
        let inits_for_init = inits.clone();
        let isos_for_scan = isolation_calls.clone();
        let isos_for_register = isolation_calls.clone();
        let snapshot_for_register = isolation_snapshot.clone();
        let events_for_scan = events.clone();
        let events_for_register = events.clone();
        let events_for_init = events.clone();
        let outcome = run_startup_pipeline(
            &coordinator,
            move || {
                scans_for_scan.fetch_add(1, Ordering::SeqCst);
                events_for_scan.lock().unwrap().push("scan");
                let iso_calls_at_scan = isos_for_scan.load(Ordering::SeqCst);
                async move {
                    // Item-scoped temporary IO failure persists for both attempts.
                    let mut summary = pipeline_summary(0, 0, 1, 0);
                    summary.isolated_folders = vec!["/recordings/Rec_bad".to_string()];
                    summary.isolated_recording_ids = vec!["rec-bad".to_string()];
                    // Isolation must only be registered after retries are over.
                    assert_eq!(iso_calls_at_scan, 0, "isolation must not register during retry");
                    Ok(summary)
                }
            },
            move || {
                inits_for_init.fetch_add(1, Ordering::SeqCst);
                events_for_init.lock().unwrap().push("init");
            },
            move |summary: &RecoveryScanSummary| {
                isos_for_register.fetch_add(1, Ordering::SeqCst);
                snapshot_for_register
                    .lock()
                    .unwrap()
                    .push(summary.isolated_folders.clone());
                events_for_register.lock().unwrap().push("isolate");
            },
        )
        .await;
        assert_eq!(outcome, StartupPipelineOutcome::QueueInitialized);
        assert_eq!(
            scans.load(Ordering::SeqCst),
            2,
            "item-scoped transient failures still get the bounded retry"
        );
        assert_eq!(
            inits.load(Ordering::SeqCst),
            1,
            "after bounded retries the failing item is isolated and healthy queue inits once"
        );
        assert_eq!(
            isolation_calls.load(Ordering::SeqCst),
            1,
            "the final scan isolation set is registered exactly once"
        );
        assert_eq!(
            isolation_snapshot.lock().unwrap().as_slice(),
            &[vec!["/recordings/Rec_bad".to_string()]]
        );
        assert_eq!(
            events.lock().unwrap().as_slice(),
            &["scan", "scan", "isolate", "init"],
            "isolation must be registered before queue init and only after retries"
        );
    }

    #[tokio::test]
    async fn startup_pipeline_item_transient_resolved_on_retry_clears_isolation() {
        let _serial = PIPELINE_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let coordinator = new_pipeline_coordinator();
        let scans = Arc::new(AtomicUsize::new(0));
        let inits = Arc::new(AtomicUsize::new(0));
        let isolated_snapshot = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let scans_for_scan = scans.clone();
        let inits_for_init = inits.clone();
        let snapshot_for_register = isolated_snapshot.clone();
        let outcome = run_startup_pipeline(
            &coordinator,
            move || {
                let attempt = scans_for_scan.fetch_add(1, Ordering::SeqCst);
                async move {
                    if attempt == 0 {
                        let mut summary = pipeline_summary(0, 0, 1, 0);
                        summary.isolated_folders = vec!["/recordings/Rec_fixed".to_string()];
                        Ok(summary)
                    } else {
                        // File got fixed on the retry: clean scan, empty isolation.
                        Ok(pipeline_summary(0, 0, 0, 0))
                    }
                }
            },
            move || {
                inits_for_init.fetch_add(1, Ordering::SeqCst);
            },
            move |summary: &RecoveryScanSummary| {
                snapshot_for_register
                    .lock()
                    .unwrap()
                    .push(summary.isolated_folders.clone());
            },
        )
        .await;
        assert_eq!(outcome, StartupPipelineOutcome::QueueInitialized);
        assert_eq!(scans.load(Ordering::SeqCst), 2);
        assert_eq!(inits.load(Ordering::SeqCst), 1);
        assert_eq!(
            isolated_snapshot.lock().unwrap().as_slice(),
            &[Vec::<String>::new()],
            "a fixed item on the final scan must replace/clear the isolation registry"
        );
        assert_eq!(coordinator.lock().unwrap().phase(), StartupPhase::QueueInitialized);
    }

    #[tokio::test]
    async fn startup_pipeline_hard_item_registers_isolation_before_init_once() {
        let _serial = PIPELINE_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let coordinator = new_pipeline_coordinator();
        let scans = Arc::new(AtomicUsize::new(0));
        let inits = Arc::new(AtomicUsize::new(0));
        let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let scans_for_scan = scans.clone();
        let inits_for_init = inits.clone();
        let events_for_scan = events.clone();
        let events_for_register = events.clone();
        let events_for_init = events.clone();
        let outcome = run_startup_pipeline(
            &coordinator,
            move || {
                scans_for_scan.fetch_add(1, Ordering::SeqCst);
                events_for_scan.lock().unwrap().push("scan");
                async {
                    // Malformed/truncated transcript is a per-item HARD failure.
                    let mut summary = pipeline_summary(0, 0, 0, 1);
                    summary.isolated_folders = vec!["/recordings/Rec_bad".to_string()];
                    summary.isolated_recording_ids = vec!["rec-bad".to_string()];
                    Ok(summary)
                }
            },
            move || {
                inits_for_init.fetch_add(1, Ordering::SeqCst);
                events_for_init.lock().unwrap().push("init");
            },
            move |summary: &RecoveryScanSummary| {
                assert_eq!(summary.isolated_folders, vec!["/recordings/Rec_bad"]);
                assert_eq!(summary.isolated_recording_ids, vec!["rec-bad"]);
                events_for_register.lock().unwrap().push("isolate");
            },
        )
        .await;
        assert_eq!(outcome, StartupPipelineOutcome::QueueInitialized);
        assert_eq!(scans.load(Ordering::SeqCst), 1);
        assert_eq!(inits.load(Ordering::SeqCst), 1);
        assert_eq!(
            events.lock().unwrap().as_slice(),
            &["scan", "isolate", "init"],
            "hard failure isolation is registered before queue init"
        );
    }

    #[tokio::test]
    async fn startup_pipeline_panic_in_scan_is_retried_not_just_ordinary_errors() {
        let _serial = PIPELINE_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let coordinator = new_pipeline_coordinator();
        let scans = Arc::new(AtomicUsize::new(0));
        let inits = Arc::new(AtomicUsize::new(0));
        let scans_for_scan = scans.clone();
        let inits_for_init = inits.clone();
        let outcome = run_startup_pipeline(
            &coordinator,
            move || {
                let attempt = scans_for_scan.fetch_add(1, Ordering::SeqCst);
                async move {
                    if attempt == 0 {
                        panic!("simulated scan panic");
                    }
                    Ok(pipeline_summary(0, 0, 0, 0))
                }
            },
            move || {
                inits_for_init.fetch_add(1, Ordering::SeqCst);
            },
            |_| {},
        )
        .await;
        assert_eq!(outcome, StartupPipelineOutcome::QueueInitialized);
        assert_eq!(scans.load(Ordering::SeqCst), 2);
        assert_eq!(inits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn startup_pipeline_refuses_scan_and_init_before_dependencies_ready() {
        let _serial = PIPELINE_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        // No dependencies_ready(): begin_recovery must be refused.
        let coordinator = Mutex::new(StartupCoordinator::new(2));
        let scans = Arc::new(AtomicUsize::new(0));
        let inits = Arc::new(AtomicUsize::new(0));
        let scans_for_scan = scans.clone();
        let inits_for_init = inits.clone();
        let outcome = run_startup_pipeline(
            &coordinator,
            move || {
                scans_for_scan.fetch_add(1, Ordering::SeqCst);
                async { Ok(pipeline_summary(0, 0, 0, 0)) }
            },
            move || {
                inits_for_init.fetch_add(1, Ordering::SeqCst);
            },
            |_| {},
        )
        .await;
        assert_eq!(outcome, StartupPipelineOutcome::RecoveryFailed);
        assert_eq!(scans.load(Ordering::SeqCst), 0);
        assert_eq!(inits.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn recovery_summary_aggregates_global_item_transient_and_hard_failures() {
        let archive = crate::audio::recording_archive::ArchiveRecoveryReport {
            journals_seen: 3,
            transient_errors: vec!["directory io error".to_string()],
            hard_failures: vec!["ambiguous journal".to_string()],
            ..Default::default()
        };
        let orphan = crate::audio::orphan_recovery::OrphanRecoveryReport {
            global_transient_errors: vec!["database unavailable".to_string()],
            item_transient_errors: vec!["busy transcript file".to_string()],
            hard_failures: vec![
                "malformed metadata".to_string(),
                "audio conflict".to_string(),
            ],
            isolated_folders: vec!["/recordings/Rec_bad".to_string()],
            ..Default::default()
        };
        let summary =
            summarize_recovery_reports(&archive, &orphan, vec!["rec-bad".to_string()]);
        assert_eq!(summary.journals_seen, 3);
        assert_eq!(
            summary.global_transient_errors, 2,
            "archive IO errors + orphan GLOBAL transient errors block/retry queue init"
        );
        assert_eq!(
            summary.item_transient_errors, 1,
            "orphan item-scoped transient errors retry then isolate"
        );
        assert_eq!(
            summary.hard_failures, 3,
            "hard isolated failures are counted but must not trigger retries"
        );
        assert_eq!(summary.isolated_folders, vec!["/recordings/Rec_bad"]);
        assert_eq!(summary.isolated_recording_ids, vec!["rec-bad"]);
        assert_eq!(summary.recovered, 0);
    }

    /// Formal port of the third-round independent counter-example: one
    /// completed text-only folder with a truncated transcripts.json must be a
    /// per-item hard failure (not a global transient that blocks every job).
    #[tokio::test]
    async fn audit3_single_corrupt_recording_should_not_block_other_jobs() {
        let _serial = PIPELINE_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let coordinator = new_pipeline_coordinator();
        let t = tempfile::tempdir().unwrap();
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let base = t.path().join("recordings");
        let folder = base.join("Rec_bad");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("metadata.json"),
            r#"{"status":"completed","audio_mode":"text_only","transcript_file":"transcripts.json","history_commit_state":"pending"}"#,
        )
        .unwrap();
        std::fs::write(folder.join("transcripts.json"), "{broken").unwrap();
        let expected_folder = folder.to_string_lossy().to_string();
        let expected_folder_for_scan = expected_folder.clone();
        let init_calls = Arc::new(AtomicUsize::new(0));
        let isolate_calls = Arc::new(AtomicUsize::new(0));
        let isolated_snapshot = Arc::new(Mutex::new(Vec::<String>::new()));
        let init_for_init = init_calls.clone();
        let isolate_for_scan = isolate_calls.clone();
        let isolate_for_register = isolate_calls.clone();
        let snapshot_for_register = isolated_snapshot.clone();
        let outcome = run_startup_pipeline(
            &coordinator,
            move || {
                let pool_for_scan = pool.clone();
                let base_for_scan = base.clone();
                let expected_folder = expected_folder_for_scan.clone();
                let isolate_for_scan = isolate_for_scan.clone();
                async move {
                    let report =
                        crate::audio::orphan_recovery::recover_orphan_recordings_report_in(
                            &pool_for_scan,
                            &base_for_scan,
                        )
                        .await;
                    assert!(
                        report.global_transient_errors.is_empty(),
                        "a single corrupt transcript must not be a GLOBAL transient: {:?}",
                        report.global_transient_errors
                    );
                    assert!(
                        report.item_transient_errors.is_empty(),
                        "malformed/truncated JSON is a hard item failure, not item transient: {:?}",
                        report.item_transient_errors
                    );
                    assert!(
                        !report.hard_failures.is_empty(),
                        "the corrupt transcript must be reported as a per-item hard failure"
                    );
                    assert!(
                        report.isolated_folders.contains(&expected_folder),
                        "the corrupt folder must be an isolation key: {:?}",
                        report.isolated_folders
                    );
                    assert_eq!(
                        isolate_for_scan.load(Ordering::SeqCst),
                        0,
                        "isolation must not be registered before the final scan is accepted"
                    );
                    let mut summary = pipeline_summary(
                        0,
                        report.global_transient_errors.len(),
                        report.item_transient_errors.len(),
                        report.hard_failures.len(),
                    );
                    summary.isolated_folders = report.isolated_folders.clone();
                    Ok(summary)
                }
            },
            move || {
                init_for_init.fetch_add(1, Ordering::SeqCst);
            },
            move |summary: &RecoveryScanSummary| {
                isolate_for_register.fetch_add(1, Ordering::SeqCst);
                snapshot_for_register
                    .lock()
                    .unwrap()
                    .extend(summary.isolated_folders.iter().cloned());
            },
        )
        .await;
        assert_eq!(outcome, StartupPipelineOutcome::QueueInitialized);
        assert_eq!(
            init_calls.load(Ordering::SeqCst),
            1,
            "corrupt recording must not block the healthy queue init"
        );
        assert_eq!(isolate_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            isolated_snapshot.lock().unwrap().as_slice(),
            &[expected_folder],
            "the corrupt folder is registered for isolation before init"
        );
        assert_eq!(
            coordinator.lock().unwrap().phase(),
            StartupPhase::QueueInitialized
        );
    }

    /// Integration with the queue isolation registry (rust-retranscription):
    /// an isolated pending job is skipped by real promotion while the next
    /// healthy pending job is promoted; replace-all with empty lists clears it.
    #[tokio::test]
    async fn queue_isolation_registry_skips_isolated_job_and_promotes_healthy_job() {
        let dir = tempfile::tempdir().unwrap();
        let queue_file = dir.path().join("queue.json");
        let make_job = |id: &str, recording_id: &str, folder: &str| {
            serde_json::from_value::<crate::audio::retranscription_queue::RetranscriptionJob>(
                serde_json::json!({
                    "id": id,
                    "recording_id": recording_id,
                    "folder_path": folder,
                    "language": null,
                    "model": "sense-voice",
                    "provider": "sherpaonnx",
                    "estimated_rtf": null,
                    "source": "manual",
                    "status": "pending",
                    "error": null,
                    "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-01T00:00:00Z",
                }),
            )
            .expect("test job JSON must deserialize as a pending RetranscriptionJob")
        };
        let bad = make_job("job-bad", "rec-bad", "/recordings/Rec_bad");
        let good = make_job("job-good", "rec-good", "/recordings/Rec_good");
        let _guard =
            crate::audio::retranscription_queue::install_test_queue_ready(queue_file, vec![bad, good])
                .expect("installed ready queue for isolation test");
        crate::audio::retranscription_queue::set_isolated_recordings(
            vec!["rec-bad".to_string()],
            vec!["/recordings/Rec_bad".to_string()],
        );
        assert!(crate::audio::retranscription_queue::is_recording_isolated(
            "rec-bad",
            Some("/recordings/Rec_bad")
        ));
        assert!(!crate::audio::retranscription_queue::is_recording_isolated(
            "rec-good",
            Some("/recordings/Rec_good")
        ));

        let request = crate::audio::retranscription_queue::RetranscriptionRequest {
            recording_id: "rec-healthy-2".to_string(),
            folder_path: "/recordings/Rec_good2".to_string(),
            language: None,
            model: Some("sense-voice".to_string()),
            provider: Some("sherpaonnx".to_string()),
            estimated_rtf: None,
            source: Some("manual".to_string()),
        };
        let started = crate::audio::retranscription_queue::joint_enqueue_and_promote(request)
            .expect("a healthy pending job must still be promoted while another is isolated");
        assert_eq!(
            started.job.recording_id, "rec-good",
            "promotion must skip the isolated pending job and pick the next healthy job"
        );
        assert_ne!(started.job.recording_id, "rec-bad");

        // Replace-all with empty lists clears isolation (fixed recording on a
        // later scan); the registry API itself must report it cleared.
        crate::audio::retranscription_queue::set_isolated_recordings(vec![], vec![]);
        assert!(!crate::audio::retranscription_queue::is_recording_isolated(
            "rec-bad",
            Some("/recordings/Rec_bad")
        ));
    }

    // ---- 0.2.4 phased startup recovery -------------------------------------

    fn phased_candidate(folder: &str, id: &str) -> StartupRecoveryCandidate {
        StartupRecoveryCandidate {
            key: normalize_isolation_key(folder),
            folder: PathBuf::from(folder),
            folder_paths: vec![folder.to_string()],
            recording_ids: if id.is_empty() {
                Vec::new()
            } else {
                vec![id.to_string()]
            },
        }
    }

    fn clean_phased_report(
        candidates: Vec<StartupRecoveryCandidate>,
        pre_isolated_failed: Vec<StartupRecoveryCandidate>,
    ) -> PhasedPrecheckReport {
        PhasedPrecheckReport {
            summary: RecoveryScanSummary::default(),
            candidates,
            pre_isolated_failed,
        }
    }

    fn phased_job_json(
        id: &str,
        recording_id: &str,
        folder: &str,
    ) -> crate::audio::retranscription_queue::RetranscriptionJob {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "recording_id": recording_id,
            "folder_path": folder,
            "language": null,
            "model": "sense-voice",
            "provider": "sherpaonnx",
            "estimated_rtf": null,
            "source": "manual",
            "status": "pending",
            "error": null,
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
        }))
        .expect("valid pending job fixture")
    }

    #[tokio::test]
    async fn phased_startup_delayed_a_leaves_healthy_b_usable_and_releases_only_a() {
        use crate::audio::retranscription_queue as queue;
        let _serial = PIPELINE_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let _queue_guard = queue::install_test_queue_ready(
            dir.path().join("queue.json"),
            vec![
                phased_job_json("job-a", "rec-a", "/recordings/Rec_A"),
                phased_job_json("job-b", "rec-b", "/recordings/Rec_B"),
            ],
        )
        .unwrap();

        let coordinator = Arc::new(new_pipeline_coordinator());
        let runtime = Arc::new(Mutex::new(StartupRecoveryRuntime::default()));
        let pass_lock = Arc::new(tokio::sync::Mutex::new(()));
        let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let kicks = Arc::new(AtomicUsize::new(0));
        let a_started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let a_release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let kick_guard_free = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let task_coordinator = coordinator.clone();
        let task_runtime = runtime.clone();
        let task_pass_lock = pass_lock.clone();
        let handle = tokio::spawn({
            let events = events.clone();
            let a_started = a_started.clone();
            let a_release = a_release.clone();
            let kicks = kicks.clone();
            let kick_guard_free = kick_guard_free.clone();
            async move {
                run_phased_startup_pipeline(
                    &task_coordinator,
                    &task_runtime,
                    &task_pass_lock,
                    {
                        let events = events.clone();
                        move || {
                            events.lock().unwrap().push("precheck");
                            async {
                                Ok(clean_phased_report(
                                    vec![phased_candidate("/recordings/Rec_A", "rec-a")],
                                    Vec::new(),
                                ))
                            }
                        }
                    },
                    {
                        let events = events.clone();
                        move || {
                            events.lock().unwrap().push("init");
                        }
                    },
                    {
                        let events = events.clone();
                        move |ids: Vec<String>, folders: Vec<String>| {
                            queue::set_isolated_recordings(ids, folders);
                            events.lock().unwrap().push("isolate");
                        }
                    },
                    move |_candidate: StartupRecoveryCandidate| {
                        let a_started = a_started.clone();
                        let a_release = a_release.clone();
                        let events = events.clone();
                        async move {
                            a_started.store(true, Ordering::SeqCst);
                            events.lock().unwrap().push("recover_start");
                            for _ in 0..2000 {
                                if a_release.load(Ordering::SeqCst) {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                            events.lock().unwrap().push("recover_end");
                            CandidateAttemptResult {
                                completed: true,
                                ..Default::default()
                            }
                        }
                    },
                    move || {
                        kick_guard_free.store(!RECOVERING.load(Ordering::SeqCst), Ordering::SeqCst);
                        kicks.fetch_add(1, Ordering::SeqCst);
                    },
                    || false,
                    |_result: &CandidateAttemptResult| {},
                )
                .await
            }
        });

        tokio::time::timeout(Duration::from_secs(5), async {
            while !a_started.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("delayed A must have entered background recovery");

        // While A is still recovering: queue already initialized, isolation and
        // order registered before init, healthy B claim/promotion unaffected.
        {
            let ev = events.lock().unwrap();
            let iso_idx = ev.iter().position(|e| *e == "isolate").unwrap();
            let init_idx = ev.iter().position(|e| *e == "init").unwrap();
            let rec_idx = ev.iter().position(|e| *e == "recover_start").unwrap();
            assert!(iso_idx < init_idx && init_idx < rec_idx, "{ev:?}");
        }
        assert!(!handle.is_finished());
        assert!(queue::is_recording_isolated("rec-a", Some("/recordings/Rec_A")));
        assert!(!queue::is_recording_isolated("rec-b", Some("/recordings/Rec_B")));
        let a_claim = queue::try_claim_recordings_for_archive(&["rec-a".to_string()]);
        assert!(
            a_claim.as_ref().err().map(String::as_str).unwrap_or("").contains("recording_isolated"),
            "delete/merge/archive claim for isolated A must be rejected: {a_claim:?}"
        );
        {
            // B is already queued and must not be archived. C is healthy and idle.
            let busy = queue::try_claim_recordings_for_archive(&["rec-b".to_string()]);
            assert_eq!(busy.unwrap_err(), "recording_busy:rec-b");
            let idle = queue::try_claim_recordings_for_archive(&["rec-c".to_string()]);
            assert!(idle.is_ok(), "healthy C must remain claimable: {idle:?}");
        }

        let request = queue::RetranscriptionRequest {
            recording_id: "rec-healthy-new".to_string(),
            folder_path: "/recordings/Rec_healthy_new".to_string(),
            language: None,
            model: Some("sense-voice".to_string()),
            provider: Some("sherpaonnx".to_string()),
            estimated_rtf: None,
            source: Some("manual".to_string()),
        };
        let promoted = queue::joint_enqueue_and_promote(request)
            .expect("healthy queue promotion works while A recovers");
        assert_eq!(
            promoted.job.recording_id, "rec-b",
            "promotion must pick healthy pending B and skip isolated A"
        );

        // Recovery guard covers real recovery: install and other recoveries blocked.
        assert!(try_begin_recovery().is_none(), "manual recovery must not overlap A");
        let update_blocked = begin_update_session();
        assert!(update_blocked.is_err(), "install/update must not start during A recovery");
        assert!(
            update_blocked.unwrap_err().contains("recovering"),
            "blocker must be the recovering guard"
        );
        assert!(!UPDATE_SESSION_ACTIVE.load(Ordering::SeqCst));
        let during = with_recovery_runtime(&runtime, |rt| rt.status.snapshot());
        assert_eq!(during.phase, StartupRecoveryStatusPhase::Recovering);
        assert_eq!((during.pending, during.failed, during.completed), (1, 0, 0));

        // Release A -> isolation released only for A, worker kicked, guard freed.
        a_release.store(true, Ordering::SeqCst);
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("phased startup must finish after A completes")
            .expect("phased task did not panic");
        assert_eq!(outcome, StartupPipelineOutcome::QueueInitialized);
        assert!(!RECOVERING.load(Ordering::SeqCst));
        let other_recovery = try_begin_recovery();
        assert!(other_recovery.is_some(), "other recovery entry points work again after pass");
        drop(other_recovery);

        assert!(!queue::is_recording_isolated("rec-a", Some("/recordings/Rec_A")));
        assert!(!queue::is_recording_isolated("rec-b", Some("/recordings/Rec_B")));
        assert_eq!(kicks.load(Ordering::SeqCst), 1);
        assert!(kick_guard_free.load(Ordering::SeqCst), "guard dropped before kick");
        let after = with_recovery_runtime(&runtime, |rt| rt.status.snapshot());
        assert_eq!(
            after,
            StartupRecoveryStatus {
                phase: StartupRecoveryStatusPhase::Ready,
                pending: 0,
                failed: 0,
                completed: 1,
            }
        );
        assert!(!get_update_status(None).recovering);
        queue::set_isolated_recordings(vec![], vec![]);
    }

    #[tokio::test]
    async fn phased_failed_items_stay_isolated_and_manual_retry_recovers_incrementally() {
        let _serial = PIPELINE_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let coordinator = new_pipeline_coordinator();
        let runtime = Mutex::new(StartupRecoveryRuntime::default());
        let pass_lock = tokio::sync::Mutex::new(());
        let last_iso: Arc<Mutex<(Vec<String>, Vec<String>)>> =
            Arc::new(Mutex::new((Vec::new(), Vec::new())));
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));

        let initial_calls = calls.clone();
        let initial_iso = last_iso.clone();
        let outcome = run_phased_startup_pipeline(
            &coordinator,
            &runtime,
            &pass_lock,
            move || {
                async {
                    Ok(clean_phased_report(
                        vec![
                            phased_candidate("/rec/A", "id-a"),
                            phased_candidate("/rec/B", "id-b"),
                        ],
                        vec![phased_candidate("/rec/C", "id-c")],
                    ))
                }
            },
            || {},
            move |ids, folders| {
                *initial_iso.lock().unwrap() = (ids, folders);
            },
            move |candidate: StartupRecoveryCandidate| {
                let name = if candidate.folder.ends_with("A") {
                    "A"
                } else if candidate.folder.ends_with("B") {
                    "B"
                } else {
                    "other"
                };
                initial_calls.lock().unwrap().push(name.to_string());
                async move {
                    CandidateAttemptResult {
                        completed: name == "B",
                        ..Default::default()
                    }
                }
            },
            || {},
            || false,
            |_result: &CandidateAttemptResult| {},
        )
        .await;
        assert_eq!(outcome, StartupPipelineOutcome::QueueInitialized);
        assert_eq!(calls.lock().unwrap().as_slice(), &["A", "B"], "C is known-failed: not auto-synthesized");
        {
            let (ids, folders) = last_iso.lock().unwrap().clone();
            assert!(ids.contains(&"id-a".to_string()) && ids.contains(&"id-c".to_string()));
            assert!(!ids.contains(&"id-b".to_string()), "succeeded B released");
            assert_eq!(folders.len(), 2);
        }
        let s1 = with_recovery_runtime(&runtime, |rt| rt.status.snapshot());
        assert_eq!(
            (s1.phase, s1.pending, s1.failed, s1.completed),
            (StartupRecoveryStatusPhase::Failed, 0, 2, 1)
        );

        // Explicit retry #1: re-attempts both failed A and pre-isolated failed C.
        // A fails again (stays isolated), C succeeds (only C released).
        let calls_before_retry = calls.lock().unwrap().len();
        let retry_calls = calls.clone();
        let retry_iso1 = last_iso.clone();
        let r1 = run_phased_retry(
            &runtime,
            || async { Ok(clean_phased_report(vec![phased_candidate("/rec/A", "id-a"), phased_candidate("/rec/Live", "id-live")], vec![phased_candidate("/rec/C", "id-c")])) },
            move |ids, folders| *retry_iso1.lock().unwrap() = (ids, folders),
            move |candidate: StartupRecoveryCandidate| {
                let is_a = candidate.folder.ends_with("A");
                retry_calls.lock().unwrap().push(if is_a { "retry:A" } else { "retry:C" }.to_string());
                async move { CandidateAttemptResult { completed: !is_a, ..Default::default() } }
            },
            || {},
            || false,
            |_result: &CandidateAttemptResult| {},
        )
        .await;
        assert_eq!(r1, Ok(()));
        assert_eq!(&calls.lock().unwrap()[calls_before_retry..], &["retry:A", "retry:C"]);
        {
            let (ids, _) = last_iso.lock().unwrap().clone();
            assert_eq!(ids, vec!["id-a".to_string()], "only failed A remains isolated");
        }
        let s2 = with_recovery_runtime(&runtime, |rt| rt.status.snapshot());
        assert_eq!(
            (s2.phase, s2.pending, s2.failed, s2.completed),
            (StartupRecoveryStatusPhase::Failed, 0, 1, 2)
        );

        // Retry #2: A now succeeds -> all isolation cleared, phase ready.
        let retry_iso2 = last_iso.clone();
        let r2 = run_phased_retry(
            &runtime,
            || async { Ok(clean_phased_report(vec![phased_candidate("/rec/A", "id-a")], Vec::new())) },
            move |ids, folders| *retry_iso2.lock().unwrap() = (ids, folders),
            move |_candidate: StartupRecoveryCandidate| async {
                CandidateAttemptResult { completed: true, ..Default::default() }
            },
            || {},
            || false,
            |_result: &CandidateAttemptResult| {},
        )
        .await;
        assert_eq!(r2, Ok(()));
        assert!(last_iso.lock().unwrap().0.is_empty() && last_iso.lock().unwrap().1.is_empty());
        let s3 = with_recovery_runtime(&runtime, |rt| rt.status.snapshot());
        assert_eq!(
            (s3.phase, s3.pending, s3.failed, s3.completed),
            (StartupRecoveryStatusPhase::Ready, 0, 0, 3)
        );

        // Retry inventory global error -> Err code, existing states/isolation untouched.
        with_recovery_runtime(&runtime, |rt| {
            rt.status.items.insert("k".into(), TrackedRecoveryItemState::Failed);
            rt.isolation.upsert_fresh(&phased_candidate("/rec/K", "id-k"));
        });
        let recover_calls_on_err = Arc::new(AtomicUsize::new(0));
        let iso_calls_on_err = Arc::new(AtomicUsize::new(0));
        let cc = recover_calls_on_err.clone();
        let ic = iso_calls_on_err.clone();
        let r3 = run_phased_retry(
            &runtime,
            || {
                async {
                    let mut rep = clean_phased_report(Vec::new(), Vec::new());
                    rep.summary.global_transient_errors = 1;
                    Ok(rep)
                }
            },
            move |_ids, _folders| {
                ic.fetch_add(1, Ordering::SeqCst);
            },
            move |_candidate: StartupRecoveryCandidate| {
                cc.fetch_add(1, Ordering::SeqCst);
                async { CandidateAttemptResult { completed: true, ..Default::default() } }
            },
            || {},
            || false,
            |_result: &CandidateAttemptResult| {},
        )
        .await;
        assert_eq!(r3, Err("startup_recovery_check_failed".to_string()));
        assert_eq!(recover_calls_on_err.load(Ordering::SeqCst), 0);
        assert_eq!(iso_calls_on_err.load(Ordering::SeqCst), 0);
        with_recovery_runtime(&runtime, |rt| {
            assert!(!rt.status.pass_running, "pass_running reset after failed inventory");
            assert_eq!(rt.status.items.get("k"), Some(&TrackedRecoveryItemState::Failed));
            assert!(rt.isolation.entries.contains_key(&normalize_isolation_key("/rec/K")));
        });
    }

    #[tokio::test]
    async fn phased_global_precheck_errors_retry_and_block_queue_init_like_legacy() {
        let _serial = PIPELINE_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());

        // Global error once then clean -> bounded retry, queue init exactly once.
        let coordinator = new_pipeline_coordinator();
        let runtime = Mutex::new(StartupRecoveryRuntime::default());
        let pass_lock = tokio::sync::Mutex::new(());
        let scans = Arc::new(AtomicUsize::new(0));
        let inits = Arc::new(AtomicUsize::new(0));
        let s_for_scan = scans.clone();
        let i_for_init = inits.clone();
        let outcome = run_phased_startup_pipeline(
            &coordinator,
            &runtime,
            &pass_lock,
            move || {
                let attempt = s_for_scan.fetch_add(1, Ordering::SeqCst);
                async move {
                    if attempt == 0 {
                        Err("database temporarily locked".to_string())
                    } else {
                        Ok(clean_phased_report(Vec::new(), Vec::new()))
                    }
                }
            },
            move || {
                i_for_init.fetch_add(1, Ordering::SeqCst);
            },
            |_ids, _folders| {},
            |_candidate: StartupRecoveryCandidate| async {
                CandidateAttemptResult { completed: true, ..Default::default() }
            },
            || {},
            || false,
            |_result: &CandidateAttemptResult| {},
        )
        .await;
        assert_eq!(outcome, StartupPipelineOutcome::QueueInitialized);
        assert_eq!(scans.load(Ordering::SeqCst), 2);
        assert_eq!(inits.load(Ordering::SeqCst), 1);
        assert_eq!(
            with_recovery_runtime(&runtime, |rt| rt.status.snapshot()),
            StartupRecoveryStatus {
                phase: StartupRecoveryStatusPhase::Ready,
                pending: 0,
                failed: 0,
                completed: 0,
            }
        );

        // Persistent GLOBAL errors -> retries exhausted, queue init blocked,
        // isolation never downgraded/registered, status phase failed.
        let coordinator2 = new_pipeline_coordinator();
        let runtime2 = Mutex::new(StartupRecoveryRuntime::default());
        let pass_lock2 = tokio::sync::Mutex::new(());
        let scans2 = Arc::new(AtomicUsize::new(0));
        let inits2 = Arc::new(AtomicUsize::new(0));
        let iso2 = Arc::new(AtomicUsize::new(0));
        let s2 = scans2.clone();
        let i2 = inits2.clone();
        let iso2_c = iso2.clone();
        let outcome2 = run_phased_startup_pipeline(
            &coordinator2,
            &runtime2,
            &pass_lock2,
            move || {
                s2.fetch_add(1, Ordering::SeqCst);
                async {
                    let mut rep = clean_phased_report(Vec::new(), Vec::new());
                    rep.summary.global_transient_errors = 1;
                    Ok(rep)
                }
            },
            move || {
                i2.fetch_add(1, Ordering::SeqCst);
            },
            move |_ids, _folders| {
                iso2_c.fetch_add(1, Ordering::SeqCst);
            },
            |_candidate: StartupRecoveryCandidate| async {
                CandidateAttemptResult { completed: true, ..Default::default() }
            },
            || {},
            || false,
            |_result: &CandidateAttemptResult| {},
        )
        .await;
        assert_eq!(outcome2, StartupPipelineOutcome::RecoveryFailed);
        assert_eq!(scans2.load(Ordering::SeqCst), 2, "bounded global retries only");
        assert_eq!(inits2.load(Ordering::SeqCst), 0);
        assert_eq!(iso2.load(Ordering::SeqCst), 0);
        assert!(coordinator2.lock().unwrap().is_failed());
        let st = with_recovery_runtime(&runtime2, |rt| rt.status.snapshot());
        assert_eq!(
            serde_json::to_value(&st).unwrap(),
            serde_json::json!({"phase": "failed", "pending": 0, "failed": 0, "completed": 0})
        );
    }

    #[tokio::test]
    async fn phased_item_panic_keeps_only_that_item_isolated_and_releases_guard() {
        let _serial = PIPELINE_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let coordinator = new_pipeline_coordinator();
        let runtime = Mutex::new(StartupRecoveryRuntime::default());
        let pass_lock = tokio::sync::Mutex::new(());
        let last_iso: Arc<Mutex<(Vec<String>, Vec<String>)>> =
            Arc::new(Mutex::new((Vec::new(), Vec::new())));
        let iso_sink = last_iso.clone();
        let outcome = run_phased_startup_pipeline(
            &coordinator,
            &runtime,
            &pass_lock,
            || async {
                Ok(clean_phased_report(
                    vec![
                        phased_candidate("/rec/Panic", "id-panic"),
                        phased_candidate("/rec/Good", "id-good"),
                    ],
                    Vec::new(),
                ))
            },
            || {},
            move |ids, folders| *iso_sink.lock().unwrap() = (ids, folders),
            move |candidate: StartupRecoveryCandidate| {
                let panics = candidate.folder.ends_with("Panic");
                async move {
                    if panics {
                        panic!("simulated per-item synthesis panic");
                    }
                    CandidateAttemptResult { completed: true, ..Default::default() }
                }
            },
            || {},
            || false,
            |_result: &CandidateAttemptResult| {},
        )
        .await;
        assert_eq!(outcome, StartupPipelineOutcome::QueueInitialized);
        assert!(!RECOVERING.load(Ordering::SeqCst));
        let (ids, folders) = last_iso.lock().unwrap().clone();
        assert_eq!(ids, vec!["id-panic".to_string()]);
        assert_eq!(folders, vec!["/rec/Panic".to_string()]);
        let st = with_recovery_runtime(&runtime, |rt| rt.status.snapshot());
        assert_eq!(
            (st.phase, st.pending, st.failed, st.completed),
            (StartupRecoveryStatusPhase::Failed, 0, 1, 1)
        );
    }

    #[tokio::test]
    async fn phased_update_between_items_defers_remaining_without_blocking_install() {
        let _serial = PIPELINE_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let _queue_guard = crate::audio::retranscription_queue::install_test_queue_ready(
            dir.path().join("queue.json"),
            Vec::new(),
        )
        .unwrap();

        let coordinator = new_pipeline_coordinator();
        let runtime = Mutex::new(StartupRecoveryRuntime::default());
        let pass_lock = tokio::sync::Mutex::new(());
        let last_iso: Arc<Mutex<(Vec<String>, Vec<String>)>> =
            Arc::new(Mutex::new((Vec::new(), Vec::new())));
        let iso_calls = Arc::new(AtomicUsize::new(0));
        let owner_token: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let b_calls = Arc::new(AtomicUsize::new(0));

        let iso_sink = last_iso.clone();
        let b_for_rec = b_calls.clone();
        let token_for_iso = owner_token.clone();
        let iso_for_iso = iso_calls.clone();
        let outcome = run_phased_startup_pipeline(
            &coordinator,
            &runtime,
            &pass_lock,
            || async {
                Ok(clean_phased_report(
                    vec![
                        phased_candidate("/rec/A", "id-a"),
                        phased_candidate("/rec/B", "id-b"),
                    ],
                    Vec::new(),
                ))
            },
            || {},
            move |ids, folders| {
                *iso_sink.lock().unwrap() = (ids, folders);
                if iso_for_iso.fetch_add(1, Ordering::SeqCst) == 1 {
                    // Second isolation update = release after A finished. Guard
                    // must already be free so an update session can begin here.
                    let status = begin_update_session().expect("update allowed between items");
                    *token_for_iso.lock().unwrap() = status.owner_token;
                }
            },
            move |candidate: StartupRecoveryCandidate| {
                if candidate.folder.ends_with("B") {
                    b_for_rec.fetch_add(1, Ordering::SeqCst);
                }
                async { CandidateAttemptResult { completed: true, ..Default::default() } }
            },
            || {},
            move || {
                UPDATE_SESSION_ACTIVE.load(Ordering::SeqCst) || lock_update_gate().update_in_progress
            },
            |_result: &CandidateAttemptResult| {},
        )
        .await;
        assert_eq!(outcome, StartupPipelineOutcome::QueueInitialized);
        assert_eq!(b_calls.load(Ordering::SeqCst), 0, "B deferred once update session began");
        assert!(UPDATE_SESSION_ACTIVE.load(Ordering::SeqCst));
        assert!(!RECOVERING.load(Ordering::SeqCst));
        {
            let (ids, _) = last_iso.lock().unwrap().clone();
            assert_eq!(ids, vec!["id-b".to_string()], "deferred B stays isolated, A released");
        }
        let st = with_recovery_runtime(&runtime, |rt| rt.status.snapshot());
        assert_eq!(
            (st.phase, st.pending, st.failed, st.completed),
            (StartupRecoveryStatusPhase::Failed, 1, 0, 1)
        );

        let token = owner_token.lock().unwrap().take().expect("owner token stored");
        end_update_session(&token).expect("clean update session release");
        assert!(!UPDATE_SESSION_ACTIVE.load(Ordering::SeqCst));
    }

    #[test]
    fn startup_recovery_status_json_shape_and_retry_precheck_codes() {
        for (phase, label) in [
            (StartupRecoveryStatusPhase::Checking, "checking"),
            (StartupRecoveryStatusPhase::Recovering, "recovering"),
            (StartupRecoveryStatusPhase::Ready, "ready"),
            (StartupRecoveryStatusPhase::Failed, "failed"),
        ] {
            let status = StartupRecoveryStatus {
                phase,
                pending: 2,
                failed: 1,
                completed: 3,
            };
            let value = serde_json::to_value(&status).unwrap();
            assert_eq!(
                value,
                serde_json::json!({
                    "phase": label,
                    "pending": 2,
                    "failed": 1,
                    "completed": 3,
                })
            );
            assert_eq!(value.as_object().unwrap().len(), 4);
        }

        let live = serde_json::to_value(startup_recovery_status()).unwrap();
        let mut keys: Vec<&str> = live.as_object().unwrap().keys().map(|k| k.as_str()).collect();
        keys.sort();
        assert_eq!(keys, vec!["completed", "failed", "pending", "phase"]);

        assert_eq!(
            startup_retry_precheck_error(true, true, false),
            Some("startup_recovery_exiting")
        );
        assert_eq!(
            startup_retry_precheck_error(false, true, false),
            Some("startup_recovery_update_active")
        );
        assert_eq!(
            startup_retry_precheck_error(false, false, false),
            Some("startup_recovery_not_ready")
        );
        assert_eq!(startup_retry_precheck_error(false, false, true), None);
    }
}
