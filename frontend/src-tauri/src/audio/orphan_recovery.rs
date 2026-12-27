// 启动时恢复 recording/recoverable/error 录音；只有音频成品、DB 与 metadata 全部验证后才 completed。
// 同时补查已完成但历史未提交 / 检查点未清理的目录，使完成流程可重入、崩溃后可收敛。
use log::{info, warn};
use sqlx::SqlitePool;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Emitter, Manager, Runtime};

#[derive(Debug, Clone)]
pub struct OrphanRecoveryOutcome {
    pub folder: String,
    pub title: String,
    pub chunk_count: u32,
    pub audio_recovered: bool,
    // A validated source can fail to encode or replace a busy output. The
    // environment can change without any change to the source fingerprint.
    retryable_output_error: bool,
    pub status: String,
}

/// Detailed result of one startup recovery scan.
///
/// * `transient_errors` is the compatibility union of global + item transient.
/// * `global_transient_errors` (DB unavailable, recordings root unreadable,
///   global query/commit failure) must keep blocking queue init.
/// * `item_transient_errors` are scoped to one recording folder and may be
///   retried a bounded number of times before that folder is isolated.
/// * `hard_failures` are permanent per-folder conditions (malformed metadata
///   or transcript JSON/schema, incomplete/corrupt checkpoint inputs, audio
///   conflicts); their files are preserved and other folders proceed.
/// * `isolated_folders` lists the stable `folder_path` keys implicated by
///   hard OR item-transient failures in this scan (never global errors).
/// * `issues` carries the same per-folder detail in structured form.
#[derive(Debug, Clone, Default)]
pub struct OrphanRecoveryReport {
    pub outcomes: Vec<OrphanRecoveryOutcome>,
    pub transient_errors: Vec<String>,
    pub hard_failures: Vec<String>,
    pub global_transient_errors: Vec<String>,
    pub item_transient_errors: Vec<String>,
    pub isolated_folders: Vec<String>,
    pub issues: Vec<RecoveryIssue>,
}

#[derive(Debug, Clone)]
pub struct RecoveryIssue {
    pub folder_path: String,
    pub reason: String,
    /// `true` = permanent per-item hard failure; `false` = item-scoped
    /// transient failure (retryable; isolate after bounded attempts).
    pub persistent: bool,
}

#[derive(Debug)]
enum RecoveryFailure {
    /// Scoped to the one folder being scanned (IO busy, missing claimed file,
    /// metadata write IO). Retryable, then isolatable.
    Transient(String),
    /// Infrastructure/global failure: DB unavailable or global query/commit.
    Global(String),
    /// Permanent per-folder failure: malformed JSON/schema/conflict.
    Hard(String),
}

fn push_global_transient(report: &mut OrphanRecoveryReport, message: String) {
    report.transient_errors.push(message.clone());
    report.global_transient_errors.push(message);
}

fn record_isolated_issue(
    report: &mut OrphanRecoveryReport,
    folder: &str,
    reason: String,
    persistent: bool,
) {
    if !report.isolated_folders.iter().any(|known| known == folder) {
        report.isolated_folders.push(folder.to_string());
    }
    report.issues.push(RecoveryIssue {
        folder_path: folder.to_string(),
        reason,
        persistent,
    });
}

/// Resolve the recordings root and DB pool shared by startup scans. Returns
/// `Ok(None)` when the root does not exist yet (normal first-run "no work"
/// state) and `Err(message)` for GLOBAL preconditions (root IO / AppState).
async fn orphan_scan_context<R: Runtime>(
    app: &AppHandle<R>,
) -> Result<Option<(SqlitePool, PathBuf)>, String> {
    let base = crate::audio::recording_preferences::resolved_recordings_folder(app).await;
    match std::fs::metadata(&base) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            let message = format!("recordings root is not a directory: {}", base.display());
            warn!("孤儿录音恢复：{}", message);
            return Err(message);
        }
        // 首次启动/尚未录音时目录可能不存在：这是正常的“无工作”状态。
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => {
            let message = format!("cannot stat recordings root {}: {error}", base.display());
            warn!("孤儿录音恢复：{}", message);
            return Err(message);
        }
    }
    // 数据库/AppState 尚未就绪时不得猜测或改写任何完成状态；保留材料下次再试。
    let Some(state) = app.try_state::<crate::state::AppState>() else {
        warn!("孤儿录音恢复：数据库尚未就绪，保留全部恢复材料等待下次启动");
        return Err("database state is not ready for orphan recording recovery".to_string());
    };
    Ok(Some((state.db_manager.pool().clone(), base)))
}

/// Emit the existing recovery event shape so UI history listeners refresh
/// identically whether items were recovered in the legacy full scan or in the
/// phased per-item startup worker. No-op when `outcomes` is empty.
pub(crate) fn emit_orphan_recovered_event<R: Runtime>(
    app: &AppHandle<R>,
    outcomes: &[OrphanRecoveryOutcome],
) {
    if outcomes.is_empty() {
        return;
    }
    info!(
        "🧩 孤儿录音恢复扫描：{} 条待处理记录",
        outcomes.len()
    );
    let payload = serde_json::json!({
        "count": outcomes.len(),
        "recordings": outcomes
            .iter()
            .map(|o| serde_json::json!({
                "title": o.title,
                "folder_path": o.folder,
                "status": o.status,
                "audio_recovered": o.audio_recovered,
            }))
            .collect::<Vec<_>>(),
    });
    let _ = app.emit("orphan-recordings-recovered", payload);
}

pub async fn recover_orphan_recordings_report<R: Runtime>(
    app: AppHandle<R>,
) -> OrphanRecoveryReport {
    let (pool, base) = match orphan_scan_context(&app).await {
        Ok(Some(context)) => context,
        Ok(None) => return OrphanRecoveryReport::default(),
        Err(message) => {
            let mut report = OrphanRecoveryReport::default();
            push_global_transient(&mut report, message);
            return report;
        }
    };
    let report = recover_orphan_recordings_report_in(&pool, &base).await;
    emit_orphan_recovered_event(&app, &report.outcomes);
    report
}

pub async fn recover_orphan_recordings<R: Runtime>(
    app: AppHandle<R>,
) -> Vec<OrphanRecoveryOutcome> {
    recover_orphan_recordings_report(app).await.outcomes
}

/// Pool-based report version of the startup scan, used by
/// `recover_orphan_recordings_report` and by tests with a temporary SQLite DB.
pub(crate) async fn recover_orphan_recordings_report_in(
    pool: &SqlitePool,
    base: &Path,
) -> OrphanRecoveryReport {
    let mut report = OrphanRecoveryReport::default();
    let dirs = match std::fs::read_dir(base) {
        Ok(rd) => rd
            .filter_map(|e| e.ok())
            // 删除录音归档目录不是待恢复录音；不排除的话，状态仍为
            // recording/recoverable 的旧归档可能在启动时被重新捡回来。
            .filter(|e| e.file_name() != ".archive")
            .filter(|e| e.path().is_dir())
            .map(|e| e.path())
            .collect::<Vec<_>>(),
        Err(e) => {
            let message = format!("孤儿录音恢复：无法读取录音目录 {}: {}", base.display(), e);
            warn!("{}", message);
            push_global_transient(&mut report, message);
            return report;
        }
    };

    for folder in dirs {
        let result = try_recover_one(pool, &folder).await;
        record_single_folder_result(&mut report, &folder, result);
    }
    if report.outcomes.is_empty()
        && report.transient_errors.is_empty()
        && report.hard_failures.is_empty()
    {
        info!("🧩 孤儿录音恢复扫描完成：没有待处理记录");
    }
    report
}

/// Backwards-compatible Vec wrapper (existing tests / call sites).
pub(crate) async fn recover_orphan_recordings_in(
    pool: &SqlitePool,
    base: &Path,
) -> Vec<OrphanRecoveryOutcome> {
    recover_orphan_recordings_report_in(pool, base)
        .await
        .outcomes
}

fn record_single_folder_result(
    report: &mut OrphanRecoveryReport,
    folder: &Path,
    result: Result<Option<OrphanRecoveryOutcome>, RecoveryFailure>,
) {
    match result {
        Ok(Some(outcome)) => {
            if outcome.retryable_output_error {
                let reason = format!("{}: output temporarily unavailable after source validation", outcome.folder);
                report.transient_errors.push(reason.clone());
                report.item_transient_errors.push(reason.clone());
                record_isolated_issue(report, &outcome.folder, reason, false);
            } else if outcome.status != "completed" {
                let reason = format!(
                    "{}: recovery inputs incomplete, corrupt or conflicting; kept recoverable",
                    outcome.folder
                );
                report.hard_failures.push(reason.clone());
                record_isolated_issue(report, &outcome.folder, reason, true);
            }
            report.outcomes.push(outcome);
        }
        Ok(None) => {}
        Err(RecoveryFailure::Transient(e)) => {
            report.transient_errors.push(e.clone());
            report.item_transient_errors.push(e.clone());
            record_isolated_issue(report, &folder.to_string_lossy(), e, false);
        }
        Err(RecoveryFailure::Global(e)) => push_global_transient(report, e),
        Err(RecoveryFailure::Hard(e)) => {
            report.hard_failures.push(e.clone());
            record_isolated_issue(report, &folder.to_string_lossy(), e, true);
        }
    }
}

/// Run `try_recover_one` for exactly ONE folder (used by the phased startup
/// worker after queue init). Classification and error semantics are shared
/// verbatim with the legacy full scan; other folders are never touched.
pub(crate) async fn recover_single_orphan_folder(
    pool: &SqlitePool,
    folder: &Path,
) -> OrphanRecoveryReport {
    let mut report = OrphanRecoveryReport::default();
    let result = try_recover_one(pool, folder).await;
    record_single_folder_result(&mut report, folder, result);
    report
}

/// Lightweight metadata for a candidate directory identified before any
/// `try_recover_one` synthesis runs.
#[derive(Debug, Clone)]
pub(crate) struct OrphanRecoveryCandidate {
    pub folder: PathBuf,
    pub folder_key: String,
}

/// Read-only pre-inventory result for phased startup.
///
/// * `candidates`: folders that need a recovery attempt and have no unchanged
///   prior failure fingerprint; isolate temporarily, then attempt serially in
///   the background after queue init.
/// * `known_failed`: previously failed permanently with identical recovery
///   inputs; isolate as failed and do NOT re-synthesize on this startup.
/// * `intake_failed`: intake hard / item-transient failures (e.g. malformed
///   `metadata.json`); isolate immediately, count as failed, no synthesis.
/// * `global_transient_errors`: root / DB lookup failures; caller applies the
///   existing bounded global retry before queue init.
#[derive(Debug, Clone, Default)]
pub(crate) struct OrphanInventoryReport {
    pub candidates: Vec<OrphanRecoveryCandidate>,
    pub known_failed: Vec<OrphanRecoveryCandidate>,
    pub intake_failed: Vec<OrphanRecoveryCandidate>,
    pub hard_failures: Vec<String>,
    pub item_transient_errors: Vec<String>,
    pub global_transient_errors: Vec<String>,
}

/// App-level pre-inventory (read-only; never synthesizes audio or writes files).
pub(crate) async fn inventory_orphan_recovery_for_app<R: Runtime>(
    app: &AppHandle<R>,
) -> OrphanInventoryReport {
    match orphan_scan_context(app).await {
        Ok(Some((pool, base))) => inventory_orphan_recovery_in(&pool, &base).await,
        Ok(None) => OrphanInventoryReport::default(),
        Err(message) => OrphanInventoryReport {
            global_transient_errors: vec![message],
            ..Default::default()
        },
    }
}

// A user can start recording before startup inventory finishes. Never treat a
// recording created by this process as an orphan during that scan.
static NEW_FOLDERS: std::sync::Mutex<Vec<std::path::PathBuf>> = std::sync::Mutex::new(Vec::new());

pub(super) fn exclude_new_recording(folder: &Path) {
    if !super::retranscription_queue::is_queue_ready() {
        NEW_FOLDERS.lock().unwrap_or_else(|e| e.into_inner()).push(folder.to_owned());
    }
}

pub(crate) async fn inventory_orphan_recovery_in(
    pool: &SqlitePool,
    base: &Path,
) -> OrphanInventoryReport {
    let mut report = OrphanInventoryReport::default();
    let mut dirs = Vec::new();
    let entries = match std::fs::read_dir(base) {
        Ok(entries) => entries,
        Err(e) => {
            report.global_transient_errors.push(format!("recordings directory unavailable: {e}"));
            return report;
        }
    };
    for entry in entries {
        match entry.and_then(|entry| Ok((entry.file_type()?, entry))) {
            Ok((kind, entry)) if kind.is_dir() && entry.file_name() != ".archive" => dirs.push(entry.path()),
            Ok(_) => {}
            Err(e) => report.global_transient_errors.push(format!("recording entry unavailable: {e}")),
        }
    }
    let mut cleanup = Vec::new();
    dirs.sort();

    for folder in dirs {
        let folder_key = folder.to_string_lossy().to_string();
        let candidate = OrphanRecoveryCandidate {
            folder: folder.clone(),
            folder_key: folder_key.clone(),
        };
        let intake = inspect_recovery_intake(pool, &folder).await;
        if NEW_FOLDERS.lock().unwrap_or_else(|e| e.into_inner()).contains(&folder) {
            continue;
        }
        match intake {
            Ok(RecoveryIntake::Skip) => {}
            Ok(RecoveryIntake::Candidate(info)) => {
                let fingerprint = recovery_input_fingerprint(&folder, &info.meta);
                let stored = info
                    .meta
                    .get(STARTUP_RECOVERY_FINGERPRINT_KEY)
                    .and_then(|v| v.as_str());
                if stored == Some(fingerprint.as_str()) {
                    report.known_failed.push(candidate);
                } else if info.cleanup_only {
                    // Residual checkpoints still need validation before cleanup.
                    // Resolve these before long orphan audio synthesis.
                    cleanup.push(candidate);
                } else {
                    report.candidates.push(candidate);
                }
            }
            Err(RecoveryFailure::Hard(message)) => {
                report.hard_failures.push(message);
                report.intake_failed.push(candidate);
            }
            Err(RecoveryFailure::Transient(message)) => {
                report.item_transient_errors.push(message);
                report.intake_failed.push(candidate);
            }
            Err(RecoveryFailure::Global(message)) => {
                report.global_transient_errors.push(message);
            }
        }
    }
    cleanup.append(&mut report.candidates);
    report.candidates = cleanup;
    report
}

pub(crate) const STARTUP_RECOVERY_FINGERPRINT_KEY: &str =
    "startup_recovery_failure_fingerprint";

fn file_stamp(path: &Path) -> (u64, u128) {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            (meta.len(), mtime)
        }
        _ => (0, 0),
    }
}

/// Fingerprint of recovery-relevant inputs at rest. Excludes volatile metadata
/// fields written by the recovery attempt itself (`recovery_error`, timestamps,
/// `history_commit_state`) and excludes `metadata.json` mtime, so a failed
/// attempt leaves a stable fingerprint that matches the next startup inventory.
fn recovery_input_fingerprint(folder: &Path, meta: &serde_json::Value) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    "orphan-startup-fingerprint-v2".hash(&mut hasher);
    folder.file_name().map(|n| n.to_string_lossy()).hash(&mut hasher);
    for key in [
        "status",
        "audio_mode",
        "has_audio",
        "audio_file",
        "audio_samples",
        "sample_rate",
        "duration_source",
        "duration_seconds",
        "transcript_file",
    ] {
        key.hash(&mut hasher);
        meta.get(key)
            .unwrap_or(&serde_json::Value::Null)
            .to_string()
            .hash(&mut hasher);
    }
    file_stamp(&folder.join("transcripts.json")).hash(&mut hasher);
    file_stamp(&folder.join("audio.mp4")).hash(&mut hasher);
    let checkpoints_dir = folder.join(".checkpoints");
    let mut entries: Vec<(String, bool, u64, u128)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&checkpoints_dir) {
        for entry in rd.filter_map(|e| e.ok()) {
            let path = entry.path();
            let len = entry.metadata().ok().map(|m| m.len()).unwrap_or(0);
            let mtime = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            entries.push((
                entry.file_name().to_string_lossy().to_string(),
                path.is_dir(),
                len,
                mtime,
            ));
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Persist the failure fingerprint into an existing valid `metadata.json` so
/// the next startup can isolate the unchanged failed folder without repeating
/// long audio synthesis. Best-effort: never creates `metadata.json` and never
/// touches malformed metadata; all recovery materials are left intact.
pub(crate) fn remember_startup_failure_fingerprint(folder: &Path) {
    let metadata_path = folder.join("metadata.json");
    let Ok(raw) = std::fs::read_to_string(&metadata_path) else {
        return;
    };
    let Ok(mut meta) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return;
    };
    if !meta.is_object() {
        return;
    }
    // Checkpoint readers may report a sharing violation as invalid data.
    // Never memoize such a failure based on size/mtime alone.
    match std::fs::read_dir(folder.join(".checkpoints")) {
        Ok(entries) => {
            for entry in entries {
                let Ok(entry) = entry else { return };
                let Ok(kind) = entry.file_type() else { return };
                if kind.is_file() && std::fs::File::open(entry.path()).is_err() {
                    return;
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return,
    }
    let fingerprint = recovery_input_fingerprint(folder, &meta);
    if let Some(obj) = meta.as_object_mut() {
        obj.insert(
            STARTUP_RECOVERY_FINGERPRINT_KEY.to_string(),
            serde_json::Value::String(fingerprint),
        );
    }
    if let Err(e) = write_metadata_atomic(folder, &meta) {
        warn!(
            "孤儿恢复：记录失败指纹失败（不影响隔离与原件保留）: {}",
            e
        );
    }
}

fn metadata_deleted(meta: &serde_json::Value) -> bool {
    matches!(
        meta.get("status").and_then(|s| s.as_str()),
        Some("deleted" | "archived")
    ) || meta.get("deleted").and_then(|v| v.as_bool()) == Some(true)
        || meta.get("deleted_at").is_some_and(|value| !value.is_null())
}

async fn history_row_count(pool: &SqlitePool, folder_path: &str) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM recordings WHERE folder_path = ?")
        .bind(folder_path)
        .fetch_one(pool)
        .await
}

struct RecoveryIntakeInfo {
    meta: serde_json::Value,
    folder_str: String,
    chunk_count: u32,
    audio_path: PathBuf,
    audio_exists: bool,
    is_completed: bool,
    text_only: bool,
    audio_mode_text_only: bool,
    cleanup_only: bool,
}

enum RecoveryIntake {
    Skip,
    Candidate(RecoveryIntakeInfo),
}

/// Cheap, side-effect-free pre-check shared by pre-inventory and
/// `try_recover_one`. Mirrors every early `Ok(None)` return and intake error of
/// `try_recover_one` so inventory never isolates or defers a folder that legacy
/// recovery would leave untouched, and never misses one it would process.
async fn inspect_recovery_intake(
    pool: &SqlitePool,
    folder: &Path,
) -> Result<RecoveryIntake, RecoveryFailure> {
    let metadata_path = folder.join("metadata.json");
    if !metadata_path.try_exists().map_err(|e| RecoveryFailure::Transient(format!("metadata inaccessible: {e}")))? {
        return Ok(RecoveryIntake::Skip);
    }
    let raw = std::fs::read_to_string(&metadata_path).map_err(|e| {
        RecoveryFailure::Hard(format!(
            "读取 metadata.json 失败（{}）: {e}",
            folder.display()
        ))
    })?;
    let meta: serde_json::Value = serde_json::from_str(&raw).map_err(|e| {
        RecoveryFailure::Hard(format!(
            "解析 metadata.json 失败（{}）: {e}",
            folder.display()
        ))
    })?;
    if metadata_deleted(&meta) {
        return Ok(RecoveryIntake::Skip);
    }
    let previous_status = meta
        .get("status")
        .and_then(|s| s.as_str())
        .map(str::to_string);
    let is_completed = previous_status.as_deref() == Some("completed");
    let is_incomplete = matches!(
        previous_status.as_deref(),
        Some("recording" | "recoverable" | "error")
    );
    if !is_completed && !is_incomplete {
        return Ok(RecoveryIntake::Skip);
    }

    let checkpoints_dir = folder.join(".checkpoints");
    let chunk_count = count_recovery_inputs(&checkpoints_dir);
    let has_inputs = chunk_count > 0;
    let folder_str = folder.to_string_lossy().to_string();
    let audio_path = folder.join("audio.mp4");
    let audio_exists = audio_path.try_exists().map_err(|e| {
        RecoveryFailure::Transient(format!("audio path unavailable ({:?})", e.kind()))
    })?;
    let audio_file_empty = meta
        .get("audio_file")
        .and_then(|v| v.as_str())
        .map(|value| value.trim().is_empty())
        .unwrap_or(true);
    let audio_mode_text_only = meta.get("audio_mode").and_then(|v| v.as_str()) == Some("text_only")
        || meta.get("has_audio").and_then(|v| v.as_bool()) == Some(false);
    let audio_mode_audio = meta.get("audio_mode").and_then(|v| v.as_str()) == Some("audio")
        || meta.get("has_audio").and_then(|v| v.as_bool()) == Some(true);
    let trusted_audio_claim = meta.get("audio_samples").and_then(|v| v.as_u64()).is_some()
        || meta.get("duration_source").and_then(|v| v.as_str()) == Some("audio_samples");
    // 老版纯文本完成：status completed、audio_file 空/null、无音频/检查点。
    let text_only = is_completed
        && !audio_exists
        && !has_inputs
        && !audio_mode_audio
        && (audio_file_empty || audio_mode_text_only)
        && !trusted_audio_claim;
    let pending = meta.get("history_commit_state").and_then(|v| v.as_str()) == Some("pending");

    let history_exists = if is_completed {
        history_row_count(pool, &folder_str).await.map_err(|e| {
            RecoveryFailure::Global(format!(
                "History folder lookup failed（{}）: {e}",
                folder.display()
            ))
        })? > 0
    } else {
        false
    };

    if text_only {
        // 历史已存在且无 pending：已收敛，无需每次启动改写。
        if history_exists && !pending {
            return Ok(RecoveryIntake::Skip);
        }
    } else if is_completed {
        if !audio_exists && !has_inputs {
            // completed 声称有音频，却没有成品也没有检查点：不确定状态，保持原样。
            return Ok(RecoveryIntake::Skip);
        }
        // 已完成目录只在三种未收敛情形下继续处理：
        // 待写库标记、残留检查点（清理重试）、历史行缺失。
        if !pending && !has_inputs && history_exists {
            return Ok(RecoveryIntake::Skip);
        }
    } else if !has_inputs {
        // recoverable/recording 且无任何检查点输入：不确定，保持原状态和证据。
        return Ok(RecoveryIntake::Skip);
    }
    // 已完成、历史已存在、无 pending：只剩清理重试。若残余检查点无法验证，
    // 保持原 completed 状态不变（只推迟清理），不要把用户看到的完成录音降级。
    let cleanup_only = is_completed && !pending && history_exists && audio_exists;

    Ok(RecoveryIntake::Candidate(RecoveryIntakeInfo {
        meta,
        folder_str,
        chunk_count,
        audio_path,
        audio_exists,
        is_completed,
        text_only,
        audio_mode_text_only,
        cleanup_only,
    }))
}

async fn try_recover_one(
    pool: &SqlitePool,
    folder: &Path,
) -> Result<Option<OrphanRecoveryOutcome>, RecoveryFailure> {
    let RecoveryIntakeInfo {
        mut meta,
        folder_str,
        chunk_count,
        audio_path,
        audio_exists,
        is_completed,
        text_only,
        audio_mode_text_only,
        cleanup_only,
    } = match inspect_recovery_intake(pool, folder).await? {
        RecoveryIntake::Skip => return Ok(None),
        RecoveryIntake::Candidate(info) => info,
    };

    let title = meta
        .get("meeting_name")
        .and_then(|s| s.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            folder
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "未命名录音".to_string())
        });
    let transcript_file_hint = meta
        .get("transcript_file")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    let transcript_file_declares_none = match meta.get("transcript_file") {
        None => false,
        Some(value) => value.is_null() || value.as_str().is_some_and(|s| s.trim().is_empty()),
    };
    // completed 目录若声称有 transcript（或显式 text-only）却读不到快照：
    // 视为暂时不可读并推迟整个恢复，不能把历史提交成 0 段。录音中/可恢复
    // 目录尚无 transcripts.json 则是合法无文字情况（writer 从未落盘）。
    let require_transcript_snapshot = is_completed
        && (!transcript_file_hint.is_empty()
            || ((text_only || audio_mode_text_only) && !transcript_file_declares_none));
    let segments = load_transcript_segments(folder, require_transcript_snapshot)?;
    let text_hint = segments
        .iter()
        .map(|segment| segment.audio_end_time)
        .filter(|end| end.is_finite() && *end > 0.0)
        .max_by(f64::total_cmp);
    let mut duration_secs = meta
        .get("duration_seconds")
        .and_then(|d| d.as_f64())
        .filter(|d| d.is_finite() && *d > 0.0)
        .unwrap_or(0.0);
    let now = chrono::Utc::now().to_rfc3339();

    // ---------------------------------------------------------------------
    // 纯文本完成：不要求 audio.mp4 / 检查点，不触碰任何音频材料。
    // ---------------------------------------------------------------------
    if text_only {
        let text_duration = text_hint.or_else(|| {
            meta.get("duration_seconds")
                .and_then(|d| d.as_f64())
                .filter(|d| d.is_finite() && *d > 0.0)
        });
        if let Some(obj) = meta.as_object_mut() {
            obj.insert("status".to_string(), serde_json::json!("completed"));
            obj.insert("audio_mode".to_string(), serde_json::json!("text_only"));
            obj.insert("has_audio".to_string(), serde_json::json!(false));
            if let Some(secs) = text_duration {
                obj.insert("duration_seconds".to_string(), serde_json::json!(secs));
            }
            obj.insert(
                "history_commit_state".to_string(),
                serde_json::json!("pending"),
            );
            obj.insert("recovered_at".to_string(), serde_json::json!(now));
            obj.insert("completed_at".to_string(), serde_json::json!(now));
            obj.remove("recovery_error");
            obj.remove(STARTUP_RECOVERY_FINGERPRINT_KEY);
        }
        write_metadata_atomic(folder, &meta).map_err(|e| RecoveryFailure::Transient(e))?;
        let duration_ms = text_duration.map(|secs| (secs * 1000.0).round() as i64);
        commit_recovered_history(
            pool,
            &folder_str,
            &title,
            duration_ms,
            &segments,
            "completed",
            None,
        )
        .await
        .map_err(RecoveryFailure::Global)?;
        if let Err(e) = mark_history_committed(folder) {
            warn!(
                "纯文本历史已提交，但 metadata committed 标记写入失败（下次启动重试）：{}",
                e
            );
        }
        info!(
            "🧩 孤儿录音按仅文本模式恢复并登记历史：{}（{} 段）",
            title,
            segments.len()
        );
        return Ok(Some(OrphanRecoveryOutcome {
            folder: folder_str,
            title,
            chunk_count,
            audio_recovered: false,
            retryable_output_error: false,
            status: "completed".to_string(),
        }));
    }

    // ---------------------------------------------------------------------
    // 音频恢复：任何 WAV/tail 输入存在时，不允许仅凭可解码的短 audio.mp4 完成。
    // ---------------------------------------------------------------------
    let mut audio_recovered = false;
    let mut audio_samples: Option<u64> = None;
    let mut sample_rate: Option<u32> = None;
    let mut recovery_error = None;
    let mut retryable_output_error = false;

    // 旧版 metadata.duration_seconds 可能是转写末句估算；仅当下界提示使用。
    let mut evidence =
        crate::audio::incremental_saver::audio_duration_evidence_from_metadata_value(&meta);
    evidence.add_lower_bound_hint(text_hint);
    // An exclusive lock can affect a finished output even if there are no
    // WAV inputs. Preserve the pending marker and the original DB state.
    if audio_exists {
        std::fs::File::open(&audio_path).map_err(|e| {
            RecoveryFailure::Transient(format!("existing audio inaccessible ({:?})", e.kind()))
        })?;
    }
    let checkpoint_state =
        crate::audio::incremental_saver::verified_checkpoint_sample_evidence(folder);

    match checkpoint_state {
        crate::audio::incremental_saver::CheckpointSampleEvidence::Invalid => {
            if cleanup_only {
                return Err(RecoveryFailure::Hard(format!(
                    "{}: completed recording has invalid residual checkpoint inputs; cleanup deferred, state preserved",
                    folder.display()
                )));
            }
            // 有恢复输入但无法证明连续/完整，或与可信证据冲突。不要只信
            // audio.mp4，也不要尝试 MP4 fallback 或清理；所有原件保持。
            recovery_error = Some(
                "checkpoint WAV/tail inputs are incomplete, corrupt or conflict with recovery evidence; refusing to accept standalone audio.mp4".to_string(),
            );
            warn!(
                "孤儿恢复：检查点恢复材料不完整/损坏/冲突，拒绝单独采信 audio.mp4，保留全部原件：{}",
                folder.display()
            );
        }
        crate::audio::incremental_saver::CheckpointSampleEvidence::Verified {
            samples,
            sample_rate: verified_rate,
        } => {
            // 可信 metadata 必须与完整 WAV 的权威样本数一致；否则冲突保持 recoverable。
            if let Err(error) = evidence.validate_wav_samples(samples, verified_rate) {
                if cleanup_only {
                    return Err(RecoveryFailure::Hard(format!(
                        "{}: completed recording's trusted metadata conflicts with its WAV samples; cleanup deferred, state preserved: {error}",
                        folder.display()
                    )));
                }
                recovery_error = Some(format!(
                    "trusted metadata conflicts with the validated WAV samples: {error}"
                ));
            } else {
                let sample_evidence = crate::audio::incremental_saver::AudioDurationEvidence {
                    trusted_samples: Some(samples),
                    sample_rate: Some(verified_rate),
                    lower_bound_seconds: evidence.lower_bound_seconds,
                };
                // 已有 audio.mp4 必须先与完整 WAV 样本数交叉一致，才可复用；
                // 否则从完整 WAV 重建（短成品冲突）。
                if audio_exists {
                    match crate::audio::encode::validate_audio_file(&audio_path, None).await {
                        Ok(measured) => match sample_evidence.validate_measured_seconds(measured) {
                            Ok(()) => {
                                audio_recovered = true;
                                audio_samples = Some(samples);
                                sample_rate = Some(verified_rate);
                                duration_secs = samples as f64 / verified_rate as f64;
                            }
                            Err(error) => {
                                warn!(
                                    "孤儿恢复：已有 audio.mp4 与完整 WAV 样本数不一致，将从完整 WAV 重建：{}",
                                    error
                                );
                            }
                        },
                        Err(error) => {
                            warn!(
                                "孤儿恢复：已有 audio.mp4 无法通过解码，将从完整 WAV 重建：{}",
                                error
                            );
                        }
                    }
                }
                if !audio_recovered {
                    match crate::audio::incremental_saver::recover_audio_from_checkpoints_expected(
                        folder, text_hint,
                    )
                    .await
                    {
                        Ok(status) if status.status == "success" => {
                            match (status.audio_samples, status.sample_rate) {
                                (Some(actual_samples), Some(actual_rate))
                                    if actual_samples == samples
                                        && actual_rate == verified_rate =>
                                {
                                    audio_recovered = true;
                                    audio_samples = Some(samples);
                                    sample_rate = Some(verified_rate);
                                    duration_secs = samples as f64 / verified_rate as f64;
                                    recovery_error = None;
                                }
                                _ => {
                                    recovery_error = Some(format!(
                                        "recovered audio sample count did not match validated WAV evidence (expected {samples} samples @ {verified_rate} Hz)"
                                    ));
                                }
                            }
                        }
                        Ok(status) => {
                            retryable_output_error = true;
                            recovery_error = Some(status.message);
                        }
                        Err(e) => {
                            retryable_output_error = true;
                            recovery_error = Some(e.to_string());
                        }
                    }
                }
            }
        }
        crate::audio::incremental_saver::CheckpointSampleEvidence::NoInputs => {
            if audio_exists {
                match crate::audio::encode::validate_audio_file(&audio_path, None).await {
                    Ok(measured) => match evidence.validate_measured_seconds(measured) {
                        Ok(()) => {
                            audio_recovered = true;
                            duration_secs = measured;
                            if let (Some(samples), Some(rate)) =
                                (evidence.trusted_samples, evidence.sample_rate)
                            {
                                audio_samples = Some(samples);
                                sample_rate = Some(rate);
                            }
                            info!(
                                "孤儿恢复：已有 audio.mp4 已通过完整验证：{}",
                                folder.display()
                            );
                        }
                        Err(error) => {
                            recovery_error =
                                Some(format!("existing audio.mp4 is invalid: {error}"));
                            warn!(
                                "孤儿恢复：已有成品不满足可信时长证据，保留全部原件：{}",
                                folder.display()
                            );
                        }
                    },
                    // Validation may race a new file lock or a temporary
                    // decoder failure. No alternate input exists. Downgrading
                    // to recoverable here would skip the next startup scan.
                    Err(_) => return Err(RecoveryFailure::Transient(
                        "finished audio could not be read or decoded; pending history retained".into(),
                    )),
                }
            } else {
                recovery_error =
                    Some("No audio.mp4 and no checkpoint recovery inputs were found".to_string());
            }
        }
    }

    if !audio_recovered && cleanup_only {
        if retryable_output_error {
            return Err(RecoveryFailure::Transient(
                "validated checkpoints retained; output unavailable during cleanup".into(),
            ));
        }
        return Err(RecoveryFailure::Hard(format!(
            "{}: completed recording's audio could not be verified for cleanup; state preserved: {}",
            folder.display(),
            recovery_error
                .as_deref()
                .unwrap_or("no recovery error recorded")
        )));
    }

    let save_status = if audio_recovered {
        "completed"
    } else {
        "recoverable"
    };
    let audio_path_string = if audio_recovered {
        Some(audio_path.to_string_lossy().to_string())
    } else {
        None
    };

    if let Some(obj) = meta.as_object_mut() {
        obj.remove(STARTUP_RECOVERY_FINGERPRINT_KEY);
        obj.insert("status".to_string(), serde_json::json!(save_status));
        if audio_recovered {
            obj.insert(
                "duration_seconds".to_string(),
                serde_json::json!(duration_secs),
            );
            obj.insert(
                "audio_file".to_string(),
                serde_json::json!(audio_path_string),
            );
            if let Some(samples) = audio_samples {
                obj.insert("audio_samples".to_string(), serde_json::json!(samples));
                obj.insert(
                    "duration_source".to_string(),
                    serde_json::json!("audio_samples"),
                );
            }
            if let Some(rate) = sample_rate {
                obj.insert("sample_rate".to_string(), serde_json::json!(rate));
            }
            // 音频已验证完成，但历史提交尚未确认：写 pending 状态，随后 commit。
            obj.insert(
                "history_commit_state".to_string(),
                serde_json::json!("pending"),
            );
            obj.insert("recovered_at".to_string(), serde_json::json!(now));
            obj.insert("completed_at".to_string(), serde_json::json!(now));
            obj.remove("recovery_error");
            obj.remove(STARTUP_RECOVERY_FINGERPRINT_KEY);
        } else {
            // 失败分支只更新 status / recovery_error。绝不移除
            // audio_samples / duration_source / sample_rate / duration_seconds /
            // audio_file / history_commit_state 等已记录证据（复审 P0-3）。
            obj.insert(
                "recovery_error".to_string(),
                serde_json::json!(recovery_error),
            );
        }
    }
    write_metadata_atomic(folder, &meta).map_err(RecoveryFailure::Transient)?;

    let history_duration_ms = if audio_recovered {
        Some((duration_secs * 1000.0).round() as i64)
    } else {
        meta.get("duration_seconds")
            .and_then(|d| d.as_f64())
            .filter(|d| d.is_finite() && *d > 0.0)
            .map(|d| (d * 1000.0).round() as i64)
    };
    commit_recovered_history(
        pool,
        &folder_str,
        &title,
        history_duration_ms,
        &segments,
        save_status,
        audio_path_string.as_deref(),
    )
    .await
    .map_err(RecoveryFailure::Global)?;

    if audio_recovered {
        // DB 已提交后才写 committed 标记；清理函数也会拒绝 pending 状态。
        if let Err(e) = mark_history_committed(folder) {
            warn!(
                "恢复成品/历史已提交，但 metadata committed 标记写入失败（下次启动重试）：{}",
                e
            );
        }
        if let Err(e) =
            crate::audio::incremental_saver::cleanup_checkpoints_after_validated_history(folder)
                .await
        {
            warn!(
                "恢复成品/状态已提交；checkpoint 清理留待下次（不影响恢复事实）：{}",
                e
            );
        }
        info!(
            "🧩 孤儿录音已验证恢复并登记历史：{}（{} 段）",
            title,
            segments.len()
        );
    } else {
        warn!(
            "🧩 孤儿录音已按 recoverable 登记文本；音频尚未恢复，所有输入保留：{} {}",
            title,
            recovery_error
                .as_deref()
                .unwrap_or("no recovery error recorded")
        );
    }

    Ok(Some(OrphanRecoveryOutcome {
        folder: folder_str,
        title,
        chunk_count,
        audio_recovered,
        retryable_output_error,
        status: save_status.to_string(),
    }))
}

/// 只有音频完成、历史行提交成功之后才调用：把 metadata 标记为已提交。
/// 重复调用是幂等的；失败时保留 pending（下次启动继续重放提交）。
pub(crate) fn mark_history_committed(folder: &Path) -> Result<(), String> {
    let metadata_path = folder.join("metadata.json");
    let raw = std::fs::read_to_string(&metadata_path)
        .map_err(|e| format!("读取 metadata.json 失败: {e}"))?;
    let mut meta: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("解析 metadata.json 失败: {e}"))?;
    if meta.get("status").and_then(|s| s.as_str()) != Some("completed") {
        return Err("refusing committed marker: metadata is not completed".to_string());
    }
    if let Some(obj) = meta.as_object_mut() {
        obj.insert(
            "history_commit_state".to_string(),
            serde_json::json!("committed"),
        );
        obj.insert(
            "history_committed_at".to_string(),
            serde_json::json!(chrono::Utc::now().to_rfc3339()),
        );
    }
    write_metadata_atomic(folder, &meta)
}

/// Atomic metadata write (fsync temp file + rename, same temp name as existing writers).
fn write_metadata_atomic(folder: &Path, meta: &serde_json::Value) -> Result<(), String> {
    use std::io::Write;
    let tmp = folder.join(".metadata.json.tmp");
    let text = serde_json::to_string_pretty(meta).map_err(|e| e.to_string())?;
    let mut file =
        std::fs::File::create(&tmp).map_err(|e| format!("写回 metadata.json 失败: {e}"))?;
    file.write_all(text.as_bytes())
        .map_err(|e| format!("写回 metadata.json 失败: {e}"))?;
    file.sync_all()
        .map_err(|e| format!("同步 metadata.json 失败: {e}"))?;
    drop(file);
    std::fs::rename(&tmp, folder.join("metadata.json"))
        .map_err(|e| format!("替换 metadata.json 失败: {e}"))
}

/// Recovery-specific history commit.
///
/// * finds/reuses the one row for `folder_path` (never creates a second row);
/// * never touches the row's title (user edits win);
/// * adds only missing recovered realtime segments, matched by their stable
///   stored id (`recording_id::segment_id`). Existing rows — including user
///   edits, translated text, and offline_asr drafts — are never overwritten;
/// * verifies every recovered snapshot id exists before committing, so a
///   partial realtime subset is completed rather than treated as "full";
/// * is idempotent and runs in a single SQLite transaction.
async fn commit_recovered_history(
    pool: &SqlitePool,
    folder_path: &str,
    title: &str,
    duration_ms: Option<i64>,
    segments: &[crate::audio::recording_saver::TranscriptSegment],
    status: &str,
    audio_path: Option<&str>,
) -> Result<(), String> {
    use crate::database::models::Recording;

    let mut tx = pool
        .begin()
        .await
        .map_err(|e| format!("History transaction begin failed: {e}"))?;

    let existing: Option<Recording> = sqlx::query_as::<_, Recording>(
        "SELECT * FROM recordings WHERE folder_path = ? ORDER BY created_at DESC LIMIT 1",
    )
    .bind(folder_path)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| format!("History folder lookup failed: {e}"))?;

    // A crash or write failure can leave the early snapshot without the
    // tail translations already written to transcripts.json. Backfill only
    // unchanged, untranslated realtime rows during this same transaction.
    if let Some(previous) = existing.as_ref() {
        if matches!(previous.status.as_deref(), Some("saving_audio" | "recoverable" | "error"))
            && previous.source.as_deref() == Some("realtime") && previous.audio_path.is_none()
        {
            super::early_history::fill_empty_translations(&mut tx, &previous.id, segments)
                .await.map_err(|e| format!("History translation reconciliation failed: {e}"))?;
        }
    }

    let recording_id = match existing {
        Some(recording) => {
            // Preserve title / source / language / asr_engine; only reconcile
            // the completion fields. audio_path uses COALESCE so a failed
            // retry does not erase a previously recorded valid path.
            sqlx::query(
                "UPDATE recordings
                 SET duration_ms = COALESCE(?, duration_ms), audio_path = COALESCE(?, audio_path), status = ?, updated_at = ?
                 WHERE id = ?",
            )
            .bind(duration_ms)
            .bind(audio_path)
            .bind(status)
            .bind(chrono::Utc::now())
            .bind(&recording.id)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("History save-state update failed: {e}"))?;
            recording.id
        }
        None => {
            let id = format!("recording-{}", uuid::Uuid::new_v4());
            let now = chrono::Utc::now();
            sqlx::query(
                "INSERT INTO recordings
                 (id, title, created_at, updated_at, duration_ms, audio_path, folder_path, source, asr_engine, language, status)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&id)
            .bind(title)
            .bind(now)
            .bind(now)
            .bind(duration_ms)
            .bind(audio_path)
            .bind(folder_path)
            .bind("realtime")
            .bind(Option::<String>::None)
            .bind(Option::<String>::None)
            .bind(status)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("History create_recording failed: {e}"))?;
            id
        }
    };

    let existing_ids: Vec<String> =
        sqlx::query_scalar("SELECT id FROM transcript_segments WHERE recording_id = ?")
            .bind(&recording_id)
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| format!("History transcript lookup failed: {e}"))?;
    let existing_before = existing_ids.len();
    let mut present: HashSet<String> = existing_ids.into_iter().collect();
    let mut inserted = 0usize;
    let mut snapshot_ids = Vec::with_capacity(segments.len());

    for segment in segments {
        let segment_id = if segment.id.is_empty() {
            format!("seg_{}", segment.sequence_id)
        } else {
            segment.id.clone()
        };
        let stored_id = format!("{recording_id}::{segment_id}");
        snapshot_ids.push((stored_id.clone(), segment_id.clone()));
        // 已存在（同 recording 的命名空间 id，或旧版裸 id）就保留全部用户
        // 编辑/译文/来源，绝不替换；只补缺失的实时稿。
        if present.contains(&stored_id) || present.contains(&segment_id) {
            continue;
        }
        let translation = if !segment.translation.is_empty() {
            segment.translation.clone()
        } else {
            crate::translation::final_translation(segment.sequence_id).unwrap_or_default()
        };
        let end_ms = if segment.audio_end_time > 0.0 {
            Some((segment.audio_end_time * 1000.0).round() as i64)
        } else {
            None
        };
        sqlx::query(
            "INSERT INTO transcript_segments
             (id, recording_id, text, start_ms, end_ms, speaker, source, translation, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&stored_id)
        .bind(&recording_id)
        .bind(&segment.text)
        .bind((segment.audio_start_time * 1000.0).round() as i64)
        .bind(end_ms)
        .bind(Option::<String>::None)
        .bind("realtime")
        .bind(translation)
        .bind(chrono::Utc::now())
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("History insert transcript failed: {e}"))?;
        present.insert(stored_id);
        inserted += 1;
    }

    let snapshot_complete = snapshot_ids
        .iter()
        .all(|(stored_id, raw_id)| present.contains(stored_id) || present.contains(raw_id));
    if !snapshot_complete {
        return Err(
            "Recovered transcript snapshot is incomplete after merge; history not marked complete"
                .to_string(),
        );
    }

    tx.commit()
        .await
        .map_err(|e| format!("History commit failed: {e}"))?;
    info!(
        "Recovered history committed: recording_id={} status={} segments_in_input={} inserted={} existing_before={} snapshot_complete={}",
        recording_id,
        status,
        segments.len(),
        inserted,
        existing_before,
        snapshot_complete
    );
    Ok(())
}

fn count_recovery_inputs(checkpoints_dir: &Path) -> u32 {
    count_checkpoint_chunks(&checkpoints_dir.to_path_buf()).saturating_add(
        crate::audio::incremental_saver::active_tail_snapshot_count(checkpoints_dir),
    )
}

fn count_checkpoint_chunks(checkpoints_dir: &PathBuf) -> u32 {
    let Ok(rd) = std::fs::read_dir(checkpoints_dir) else {
        return 0;
    };
    rd.filter_map(|e| e.ok())
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.starts_with("audio_chunk_")
                && (name.ends_with(".mp4") || name.ends_with(".recovery.wav"))
                && !name.contains(".tmp.")
        })
        .count() as u32
}

fn recovered_segment_has_valid_range(
    segment: &crate::audio::recording_saver::TranscriptSegment,
) -> bool {
    segment.audio_start_time.is_finite()
        && segment.audio_end_time.is_finite()
        && segment.duration.is_finite()
        && segment.audio_start_time >= 0.0
        && segment.audio_end_time > segment.audio_start_time
        && segment.duration > 0.0
}

fn load_transcript_segments(
    folder: &Path,
    require_existing_snapshot: bool,
) -> Result<Vec<crate::audio::recording_saver::TranscriptSegment>, RecoveryFailure> {
    let path = folder.join("transcripts.json");
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if require_existing_snapshot {
                return Err(RecoveryFailure::Transient(format!(
                    "transcripts.json is missing for a completed recording ({}): {error}",
                    path.display()
                )));
            }
            // 录音中/可恢复目录尚无转写快照：无文字或 writer 尚未落盘，合法空稿。
            return Ok(Vec::new());
        }
        Err(error) => {
            return Err(RecoveryFailure::Transient(format!(
                "transcripts.json is unavailable ({}): {error}",
                path.display()
            )))
        }
    };
    let v = serde_json::from_str::<serde_json::Value>(&raw).map_err(|error| {
        RecoveryFailure::Hard(format!(
            "transcripts.json is malformed ({}): {error}",
            path.display()
        ))
    })?;
    let Some(items) = v.get("segments").cloned() else {
        return Err(RecoveryFailure::Hard(format!(
            "transcripts.json is missing a segments array ({})",
            path.display()
        )));
    };
    let segs =
        serde_json::from_value::<Vec<crate::audio::recording_saver::TranscriptSegment>>(items)
            .map_err(|error| {
                RecoveryFailure::Hard(format!(
                    "transcripts.json segments schema is invalid ({}): {error}",
                    path.display()
                ))
            })?;
    let total = segs.len();
    let filtered: Vec<_> = segs
        .into_iter()
        .filter(recovered_segment_has_valid_range)
        .collect();
    if filtered.len() != total {
        warn!(
            "孤儿录音：transcripts.json 清理 {} 条零时长/非法时间段片段（{} 段保留）",
            total - filtered.len(),
            filtered.len()
        );
        if let Err(e) =
            crate::audio::recording_saver::write_transcripts_json_snapshot(folder, &filtered)
        {
            warn!(
                "孤儿录音：清理后的 transcripts.json 写回失败（继续按过滤结果恢复历史）: {}",
                e
            );
        }
    }
    Ok(filtered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::encode::write_wav_recovery;
    use crate::audio::recording_saver::TranscriptSegment;
    use crate::database::models::{DateTimeUtc, TranscriptSegment as DbTranscriptSegment};
    use crate::database::repositories::recording::RecordingsRepository;
    use crate::database::repositories::transcript_segment::TranscriptSegmentsRepository;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    use std::time::Duration;

    const RATE: u32 = 48000;

    async fn open_pool(path: &Path) -> SqlitePool {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(options)
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool
    }

    fn recording_dir(base: &Path, name: &str) -> PathBuf {
        let folder = base.join(name);
        std::fs::create_dir_all(folder.join(".checkpoints")).unwrap();
        folder
    }

    async fn write_checkpoint(folder: &Path, name: &str, seconds: f64, value: f32) -> PathBuf {
        let path = folder.join(".checkpoints").join(name);
        write_wav_recovery(
            &path,
            &vec![value; (seconds * RATE as f64).round() as usize],
            RATE,
        )
        .await
        .unwrap();
        path
    }

    fn segment(id: &str, text: &str, start: f64, end: f64, translation: &str) -> TranscriptSegment {
        TranscriptSegment {
            id: id.to_string(),
            text: text.to_string(),
            audio_start_time: start,
            audio_end_time: end,
            duration: end - start,
            display_time: format!("[{:.0}]", start),
            confidence: 0.9,
            sequence_id: 0,
            translation: translation.to_string(),
        }
    }

    fn write_transcripts(folder: &Path, segments: &[TranscriptSegment]) {
        crate::audio::recording_saver::write_transcripts_json_snapshot(folder, segments).unwrap();
    }

    fn write_metadata(folder: &Path, meta: serde_json::Value) {
        std::fs::write(
            folder.join("metadata.json"),
            serde_json::to_string_pretty(&meta).unwrap(),
        )
        .unwrap();
    }

    fn read_metadata(folder: &Path) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(folder.join("metadata.json")).unwrap())
            .unwrap()
    }

    async fn encode_fixture_audio(folder: &Path, seconds: f64) {
        let program =
            crate::audio::ffmpeg::find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let source = folder.join("fixture-source.wav");
        write_wav_recovery(
            &source,
            &vec![0.15f32; (seconds * RATE as f64).round() as usize],
            RATE,
        )
        .await
        .unwrap();
        crate::audio::encode::encode_wav_audio_with_cancellable(
            &program,
            &source,
            &folder.join("audio.mp4"),
            Duration::from_secs(120),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
        std::fs::remove_file(&source).unwrap();
    }

    async fn row_counts(pool: &SqlitePool) -> (i64, i64) {
        let recordings: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM recordings")
            .fetch_one(pool)
            .await
            .unwrap();
        let segments: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM transcript_segments")
            .fetch_one(pool)
            .await
            .unwrap();
        (recordings, segments)
    }

    async fn seed_history(
        pool: &SqlitePool,
        folder: &Path,
        title: &str,
        segments: &[DbTranscriptSegment],
    ) -> String {
        let folder_str = folder.to_string_lossy().to_string();
        let id = RecordingsRepository::create_recording(
            pool,
            title,
            None,
            None,
            Some("realtime"),
            None,
            Some(&folder_str),
            Some("completed"),
        )
        .await
        .unwrap();
        if !segments.is_empty() {
            TranscriptSegmentsRepository::replace_segments(pool, &id, segments)
                .await
                .unwrap();
        }
        id
    }

    fn db_segment(
        recording_id: &str,
        id: &str,
        text: &str,
        source: &str,
        translation: &str,
    ) -> DbTranscriptSegment {
        DbTranscriptSegment {
            id: id.to_string(),
            recording_id: recording_id.to_string(),
            text: text.to_string(),
            start_ms: 0,
            end_ms: Some(1000),
            speaker: None,
            source: Some(source.to_string()),
            translation: translation.to_string(),
            created_at: DateTimeUtc(chrono::Utc::now()),
        }
    }

    #[tokio::test]
    async fn orphan_recovers_30s_wav_when_last_sentence_ends_at_10s() {
        let temp = tempfile::tempdir().unwrap();
        let pool = open_pool(&temp.path().join("history.sqlite")).await;
        let base = temp.path().join("recordings");
        let folder = recording_dir(&base, "Rec_long_silence");
        write_checkpoint(&folder, "audio_chunk_000.recovery.wav", 30.0, 0.1).await;
        // Old version: metadata.duration_seconds was the transcript-end estimate.
        write_metadata(
            &folder,
            serde_json::json!({
                "status": "recoverable",
                "meeting_name": "长静音录音",
                "duration_seconds": 10.0,
                "sample_rate": 48000
            }),
        );
        write_transcripts(
            &folder,
            &[segment("seg_0", "只有前十秒有文字", 0.0, 10.0, "")],
        );

        let outcomes = recover_orphan_recordings_in(&pool, &base).await;
        assert_eq!(outcomes.len(), 1);
        assert!(
            outcomes[0].audio_recovered,
            "10s text must not bound a 30s WAV"
        );
        assert_eq!(outcomes[0].status, "completed");

        let audio = folder.join("audio.mp4");
        assert!(audio.is_file());
        let decoded = crate::audio::decoder::decode_audio_file(&audio).unwrap();
        assert!(
            decoded.samples.len() as f64 / RATE as f64 > 29.5,
            "成品必须保留完整 30s 音频，实际 {} samples",
            decoded.samples.len()
        );
        let meta = read_metadata(&folder);
        assert_eq!(meta["status"], "completed");
        assert_eq!(meta["history_commit_state"], "committed");
        assert_eq!(meta["audio_samples"], 30u64 * RATE as u64);
        assert!((meta["duration_seconds"].as_f64().unwrap() - 30.0).abs() < 0.2);
        assert!(
            !folder.join(".checkpoints").exists(),
            "恢复材料只在历史提交后清理"
        );
        assert_eq!(row_counts(&pool).await, (1, 1));
        let row =
            RecordingsRepository::get_by_folder_path(&pool, folder.to_string_lossy().as_ref())
                .await
                .unwrap()
                .unwrap();
        assert_eq!(row.status.as_deref(), Some("completed"));
        assert!((row.duration_ms.unwrap() as f64 - 30_000.0).abs() < 500.0);

        // 第二次启动：已收敛目录不再处理，也不会产生第二行。
        assert!(recover_orphan_recordings_in(&pool, &base).await.is_empty());
        assert_eq!(row_counts(&pool).await, (1, 1));
    }

    #[tokio::test]
    async fn orphan_accepts_long_silence_no_text_and_tail_only_recordings() {
        let temp = tempfile::tempdir().unwrap();
        let pool = open_pool(&temp.path().join("history.sqlite")).await;
        let base = temp.path().join("recordings");

        // 长静音：文字止于 3s，音频 30s。
        let silence = recording_dir(&base, "Rec_silence");
        write_checkpoint(&silence, "audio_chunk_000.recovery.wav", 30.0, 0.05).await;
        write_metadata(
            &silence,
            serde_json::json!({"status": "recording", "meeting_name": "长静音"}),
        );
        write_transcripts(&silence, &[segment("seg_0", "早停", 0.0, 3.0, "")]);

        // 完全无文字、无 metadata.duration_seconds。
        let no_text = recording_dir(&base, "Rec_no_text");
        write_checkpoint(&no_text, "audio_chunk_000.recovery.wav", 4.0, 0.05).await;
        write_metadata(
            &no_text,
            serde_json::json!({"status": "recording", "meeting_name": "无文字"}),
        );

        // 仅尾段（没有 committed WAV chunk）。
        let tail_only = recording_dir(&base, "Rec_tail_only");
        write_checkpoint(&tail_only, "active_tail_0.recovery.wav", 2.0, 0.4).await;
        write_metadata(
            &tail_only,
            serde_json::json!({"status": "recording", "meeting_name": "仅尾段"}),
        );
        write_transcripts(&tail_only, &[segment("seg_0", "尾段", 0.0, 1.5, "")]);

        let outcomes = recover_orphan_recordings_in(&pool, &base).await;
        assert_eq!(outcomes.len(), 3, "{outcomes:?}");
        assert!(outcomes
            .iter()
            .all(|o| o.audio_recovered && o.status == "completed"));
        assert!(silence.join("audio.mp4").is_file());
        assert!(no_text.join("audio.mp4").is_file());
        assert!(tail_only.join("audio.mp4").is_file());
        assert_eq!(
            read_metadata(&silence)["audio_samples"],
            30u64 * RATE as u64
        );
        assert_eq!(read_metadata(&no_text)["audio_samples"], 4u64 * RATE as u64);
        assert_eq!(
            read_metadata(&tail_only)["audio_samples"],
            2u64 * RATE as u64
        );
        assert_eq!(row_counts(&pool).await.0, 3, "三场录音各一条历史");
    }

    #[tokio::test]
    async fn orphan_rejects_missing_middle_chunk_and_does_not_write_text_duration() {
        let temp = tempfile::tempdir().unwrap();
        let pool = open_pool(&temp.path().join("history.sqlite")).await;
        let base = temp.path().join("recordings");
        let folder = recording_dir(&base, "Rec_gap");
        write_checkpoint(&folder, "audio_chunk_000.recovery.wav", 1.0, 0.1).await;
        // index 1 缺失
        write_checkpoint(&folder, "audio_chunk_002.recovery.wav", 1.0, 0.2).await;
        write_metadata(
            &folder,
            serde_json::json!({"status": "recording", "meeting_name": "缺片"}),
        );
        write_transcripts(&folder, &[segment("seg_0", "文字到 4 秒", 0.0, 4.0, "")]);

        let outcomes = recover_orphan_recordings_in(&pool, &base).await;
        assert_eq!(outcomes.len(), 1);
        assert!(!outcomes[0].audio_recovered);
        assert_eq!(outcomes[0].status, "recoverable");
        assert!(!folder.join("audio.mp4").exists());
        assert!(folder
            .join(".checkpoints/audio_chunk_000.recovery.wav")
            .is_file());
        assert!(folder
            .join(".checkpoints/audio_chunk_002.recovery.wav")
            .is_file());
        let meta = read_metadata(&folder);
        assert_eq!(meta["status"], "recoverable");
        assert!(
            meta.get("duration_seconds")
                .and_then(|v| v.as_f64())
                .is_none(),
            "失败时不得把转写末句 4s 当 duration 写回 metadata: {meta}"
        );
        let (rows, _) = row_counts(&pool).await;
        assert_eq!(rows, 1);
    }

    #[tokio::test]
    async fn orphan_rejects_truncated_wav_and_duplicate_checkpoint_index() {
        let temp = tempfile::tempdir().unwrap();
        let pool = open_pool(&temp.path().join("history.sqlite")).await;
        let base = temp.path().join("recordings");

        let truncated = recording_dir(&base, "Rec_truncated");
        let wav = write_checkpoint(&truncated, "audio_chunk_000.recovery.wav", 1.0, 0.1).await;
        let mut bytes = std::fs::read(&wav).unwrap();
        bytes.truncate(bytes.len() - 100);
        std::fs::write(&wav, &bytes).unwrap();
        write_metadata(
            &truncated,
            serde_json::json!({"status": "recording", "meeting_name": "截断"}),
        );

        let duplicate = recording_dir(&base, "Rec_duplicate");
        let duplicate_wav =
            write_checkpoint(&duplicate, "audio_chunk_000.recovery.wav", 1.0, 0.1).await;
        std::fs::copy(
            &duplicate_wav,
            duplicate.join(".checkpoints/audio_chunk_0.recovery.wav"),
        )
        .unwrap();
        write_metadata(
            &duplicate,
            serde_json::json!({"status": "recording", "meeting_name": "重复"}),
        );

        let outcomes = recover_orphan_recordings_in(&pool, &base).await;
        assert_eq!(outcomes.len(), 2);
        assert!(outcomes.iter().all(|o| !o.audio_recovered));
        assert!(!truncated.join("audio.mp4").exists());
        assert!(!duplicate.join("audio.mp4").exists());
        assert_eq!(std::fs::read(&wav).unwrap(), bytes, "损坏输入原样保留");
        assert!(duplicate
            .join(".checkpoints/audio_chunk_0.recovery.wav")
            .is_file());
    }

    #[tokio::test]
    async fn orphan_cleans_completed_pending_directory_after_restart_twice() {
        let temp = tempfile::tempdir().unwrap();
        let pool = open_pool(&temp.path().join("history.sqlite")).await;
        let base = temp.path().join("recordings");
        let folder = recording_dir(&base, "Rec_pending");
        write_checkpoint(&folder, "audio_chunk_000.recovery.wav", 2.0, 0.2).await;
        write_transcripts(&folder, &[segment("seg_0", "完成但待写库", 0.0, 1.0, "")]);
        // 已 finalize（audio.mp4 存在）、metadata 已写 completed + pending，
        // 但历史库尚未写入：模拟 audio finalize 后立刻退出。
        encode_fixture_audio(&folder, 2.0).await;
        write_metadata(
            &folder,
            serde_json::json!({
                "status": "completed",
                "meeting_name": "待写库录音",
                "duration_seconds": 2.0,
                "sample_rate": 48000,
                "audio_samples": 96000,
                "duration_source": "audio_samples",
                "history_commit_state": "pending"
            }),
        );
        assert_eq!(row_counts(&pool).await.0, 0);

        let outcomes = recover_orphan_recordings_in(&pool, &base).await;
        assert_eq!(outcomes.len(), 1);
        assert!(outcomes[0].audio_recovered);
        assert_eq!(outcomes[0].status, "completed");
        assert_eq!(row_counts(&pool).await, (1, 1));
        let meta = read_metadata(&folder);
        assert_eq!(meta["history_commit_state"], "committed");
        assert!(!folder.join(".checkpoints").exists());
        assert!(folder.join("audio.mp4").is_file());

        // restart twice: no second history row / segment, nothing left to do.
        assert!(recover_orphan_recordings_in(&pool, &base).await.is_empty());
        assert_eq!(row_counts(&pool).await, (1, 1));
    }

    #[tokio::test]
    async fn pending_output_without_checkpoints_retries_after_decode_becomes_available() {
        let temp = tempfile::tempdir().unwrap();
        let pool = open_pool(&temp.path().join("history.sqlite")).await;
        let base = temp.path().join("recordings");
        let folder = base.join("Rec_pending_only");
        std::fs::create_dir_all(&folder).unwrap();
        write_transcripts(&folder, &[segment("seg_0", "synthetic", 0.0, 1.0, "")]);
        let meta = serde_json::json!({
            "status": "completed", "history_commit_state": "pending",
            "audio_file": "audio.mp4", "duration_seconds": 1.0, "sample_rate": 48000
        });
        write_metadata(&folder, meta.clone());
        let audio = folder.join("audio.mp4");
        std::fs::write(&audio, b"not yet decodable").unwrap();
        let report = recover_single_orphan_folder(&pool, &folder).await;
        assert_eq!(report.item_transient_errors.len(), 1);
        assert!(report.hard_failures.is_empty());
        assert_eq!(report.isolated_folders.len(), 1);
        assert_eq!(read_metadata(&folder), meta);
        assert_eq!(row_counts(&pool).await, (0, 0));
        assert_eq!(std::fs::read(&audio).unwrap(), b"not yet decodable");

        std::fs::remove_file(&audio).unwrap();
        encode_fixture_audio(&folder, 1.0).await;
        let inv = inventory_orphan_recovery_in(&pool, &base).await;
        assert_eq!(inv.candidates.len(), 1);
        let report = recover_single_orphan_folder(&pool, &folder).await;
        assert_eq!(report.outcomes[0].status, "completed");
        assert_eq!(read_metadata(&folder)["history_commit_state"], "committed");
        assert!(inventory_orphan_recovery_in(&pool, &base).await.candidates.is_empty());
        assert_eq!(row_counts(&pool).await, (1, 1));
    }

    #[tokio::test]
    async fn completed_directory_with_missing_history_and_no_checkpoints_is_reimported_once() {
        let temp = tempfile::tempdir().unwrap();
        let pool = open_pool(&temp.path().join("history.sqlite")).await;
        let base = temp.path().join("recordings");
        let folder = base.join("Rec_completed_no_row");
        std::fs::create_dir_all(&folder).unwrap();
        encode_fixture_audio(&folder, 1.0).await;
        write_transcripts(&folder, &[segment("seg_0", "旧完成目录", 0.0, 1.0, "")]);
        write_metadata(
            &folder,
            serde_json::json!({
                "status": "completed",
                "meeting_name": "旧完成目录",
                "duration_seconds": 1.0,
                "sample_rate": 48000
            }),
        );
        assert_eq!(row_counts(&pool).await.0, 0);

        let outcomes = recover_orphan_recordings_in(&pool, &base).await;
        assert_eq!(outcomes.len(), 1);
        assert!(outcomes[0].audio_recovered);
        assert_eq!(row_counts(&pool).await, (1, 1));
        assert_eq!(read_metadata(&folder)["history_commit_state"], "committed");
        assert!(recover_orphan_recordings_in(&pool, &base).await.is_empty());
        assert_eq!(row_counts(&pool).await, (1, 1));
    }

    #[tokio::test]
    async fn db_unavailable_after_audio_finalize_leaves_pending_and_retries_after_restart() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("history.sqlite");
        let pool = open_pool(&db_path).await;
        let base = temp.path().join("recordings");
        let folder = recording_dir(&base, "Rec_db_down");
        write_checkpoint(&folder, "audio_chunk_000.recovery.wav", 1.5, 0.2).await;
        write_transcripts(
            &folder,
            &[segment("seg_0", "数据库暂时不可用", 0.0, 1.0, "")],
        );
        write_metadata(
            &folder,
            serde_json::json!({"status": "recording", "meeting_name": "数据库故障"}),
        );

        // Simulate the DB becoming unavailable at commit time.
        pool.close().await;
        let failed = recover_orphan_recordings_report_in(&pool, &base).await;
        assert!(failed.outcomes.is_empty());
        assert!(
            !failed.transient_errors.is_empty(),
            "DB commit failure must be reported as transient for startup retry"
        );
        assert_eq!(failed.global_transient_errors.len(), 1);
        assert!(failed.item_transient_errors.is_empty());
        assert!(failed.isolated_folders.is_empty());
        let meta = read_metadata(&folder);
        assert_eq!(meta["status"], "completed");
        assert_eq!(meta["history_commit_state"], "pending");
        assert!(meta.get("audio_samples").and_then(|v| v.as_u64()).is_some());
        assert!(folder.join("audio.mp4").is_file());
        assert!(
            folder.join(".checkpoints").exists(),
            "历史未确认前不得清理恢复材料"
        );

        // Restart with a working database: pending state replays the commit.
        let pool = open_pool(&db_path).await;
        let outcomes = recover_orphan_recordings_in(&pool, &base).await;
        assert_eq!(outcomes.len(), 1);
        assert!(outcomes[0].audio_recovered);
        assert_eq!(row_counts(&pool).await, (1, 1));
        assert_eq!(read_metadata(&folder)["history_commit_state"], "committed");
        assert!(!folder.join(".checkpoints").exists());
    }

    #[tokio::test]
    async fn partial_history_row_without_segments_is_completed_without_duplicate_row_and_keeps_title(
    ) {
        let temp = tempfile::tempdir().unwrap();
        let pool = open_pool(&temp.path().join("history.sqlite")).await;
        let base = temp.path().join("recordings");
        let folder = recording_dir(&base, "Rec_partial_row");
        write_checkpoint(&folder, "audio_chunk_000.recovery.wav", 1.0, 0.2).await;
        write_transcripts(
            &folder,
            &[
                segment("seg_0", "第一段", 0.0, 0.5, "第一段译文"),
                segment("seg_1", "第二段", 0.5, 1.0, ""),
            ],
        );
        encode_fixture_audio(&folder, 1.0).await;
        write_metadata(
            &folder,
            serde_json::json!({
                "status": "completed",
                "meeting_name": "自动标题",
                "duration_seconds": 1.0,
                "sample_rate": 48000,
                "history_commit_state": "pending"
            }),
        );
        // 历史上已有一行（用户标题），但段落事务尚未提交：0 段落。
        let seeded = seed_history(&pool, &folder, "用户手动改的标题", &[]).await;

        let outcomes = recover_orphan_recordings_in(&pool, &base).await;
        assert_eq!(outcomes.len(), 1);
        assert!(outcomes[0].audio_recovered);
        assert_eq!(row_counts(&pool).await, (1, 2));
        let row =
            RecordingsRepository::get_by_folder_path(&pool, folder.to_string_lossy().as_ref())
                .await
                .unwrap()
                .unwrap();
        assert_eq!(row.id, seeded);
        assert_eq!(row.title, "用户手动改的标题", "恢复不得覆盖用户标题");
        assert_eq!(row.status.as_deref(), Some("completed"));
        let segments = TranscriptSegmentsRepository::get_segments_by_recording(&pool, &seeded)
            .await
            .unwrap();
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].text, "第一段");
        assert!(
            segments.iter().any(|s| s.translation == "第一段译文"),
            "transcript translation must survive recovery"
        );
    }

    #[tokio::test]
    async fn recovery_preserves_existing_offline_transcript_translations_summary_and_title() {
        let temp = tempfile::tempdir().unwrap();
        let pool = open_pool(&temp.path().join("history.sqlite")).await;
        let base = temp.path().join("recordings");
        let folder = recording_dir(&base, "Rec_preserve");
        write_checkpoint(&folder, "audio_chunk_000.recovery.wav", 1.0, 0.2).await;
        write_transcripts(
            &folder,
            &[segment("seg_0", "实时原文", 0.0, 1.0, "实时译文")],
        );
        encode_fixture_audio(&folder, 1.0).await;
        write_metadata(
            &folder,
            serde_json::json!({
                "status": "completed",
                "meeting_name": "旧会议名",
                "duration_seconds": 1.0,
                "sample_rate": 48000,
                "history_commit_state": "pending"
            }),
        );
        let seeded = seed_history(
            &pool,
            &folder,
            "用户自定义标题",
            &[db_segment(
                "",
                "offline-1",
                "历史离线转写稿",
                "offline_asr",
                "历史离线译文",
            )],
        )
        .await;
        let realtime_summary = folder.join("_summary_realtime.md");
        let offline_summary = folder.join("_summary_offline.md");
        let speaker_file = folder.join("speakers.json");
        std::fs::write(&realtime_summary, "实时纪要内容").unwrap();
        std::fs::write(&offline_summary, "离线纪要内容").unwrap();
        std::fs::write(&speaker_file, r#"{"1":"Alice"}"#).unwrap();

        let outcomes = recover_orphan_recordings_in(&pool, &base).await;
        assert_eq!(outcomes.len(), 1);
        assert!(outcomes[0].audio_recovered);
        let (rows, segments) = row_counts(&pool).await;
        assert_eq!((rows, segments), (1, 2), "离线稿保留并补入缺失的实时稿");
        let row =
            RecordingsRepository::get_by_folder_path(&pool, folder.to_string_lossy().as_ref())
                .await
                .unwrap()
                .unwrap();
        assert_eq!(row.id, seeded);
        assert_eq!(row.title, "用户自定义标题");
        let preserved = TranscriptSegmentsRepository::get_segments_by_recording(&pool, &seeded)
            .await
            .unwrap();
        assert_eq!(preserved.len(), 2);
        let offline = preserved
            .iter()
            .find(|s| s.source.as_deref() == Some("offline_asr"))
            .expect("offline historical transcript must be preserved");
        assert_eq!(offline.text, "历史离线转写稿");
        assert_eq!(offline.translation, "历史离线译文");
        let realtime = preserved
            .iter()
            .find(|s| s.source.as_deref() == Some("realtime"))
            .expect("missing recovered realtime segment must be inserted");
        assert_eq!(realtime.text, "实时原文");
        assert_eq!(realtime.translation, "实时译文");
        assert_eq!(
            std::fs::read_to_string(&realtime_summary).unwrap(),
            "实时纪要内容"
        );
        assert_eq!(
            std::fs::read_to_string(&offline_summary).unwrap(),
            "离线纪要内容"
        );
        assert_eq!(
            std::fs::read_to_string(&speaker_file).unwrap(),
            r#"{"1":"Alice"}"#
        );
        assert_eq!(read_metadata(&folder)["history_commit_state"], "committed");
        assert!(!folder.join(".checkpoints").exists());
        // Rerun must not duplicate the merged rows.
        assert!(recover_orphan_recordings_in(&pool, &base).await.is_empty());
        assert_eq!(row_counts(&pool).await, (1, 2));
    }

    #[tokio::test]
    async fn completed_recording_with_invalid_residual_checkpoints_defers_cleanup_without_downgrade(
    ) {
        let temp = tempfile::tempdir().unwrap();
        let pool = open_pool(&temp.path().join("history.sqlite")).await;
        let base = temp.path().join("recordings");
        let folder = recording_dir(&base, "Rec_cleanup_invalid");
        write_checkpoint(&folder, "audio_chunk_000.recovery.wav", 1.0, 0.2).await;
        write_checkpoint(&folder, "audio_chunk_002.recovery.wav", 1.0, 0.2).await;
        encode_fixture_audio(&folder, 1.0).await;
        write_metadata(
            &folder,
            serde_json::json!({
                "status": "completed",
                "meeting_name": "已完成录音",
                "duration_seconds": 1.0,
                "sample_rate": RATE,
                "history_commit_state": "committed"
            }),
        );
        seed_history(
            &pool,
            &folder,
            "已完成录音",
            &[db_segment("", "seg_0", "已有历史稿", "realtime", "")],
        )
        .await;
        let before = std::fs::read(folder.join("metadata.json")).unwrap();

        let report = recover_orphan_recordings_report_in(&pool, &base).await;
        assert!(report.outcomes.is_empty());
        assert!(report.transient_errors.is_empty());
        assert_eq!(report.hard_failures.len(), 1, "{:?}", report.hard_failures);
        assert_eq!(
            std::fs::read(folder.join("metadata.json")).unwrap(),
            before,
            "cleanup-only retry must not downgrade an already completed recording"
        );
        assert!(folder
            .join(".checkpoints/audio_chunk_000.recovery.wav")
            .exists());
        assert!(folder
            .join(".checkpoints/audio_chunk_002.recovery.wav")
            .exists());
        assert_eq!(row_counts(&pool).await, (1, 1));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cleanup_failure_is_retried_on_next_start_without_duplicate_history() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let pool = open_pool(&temp.path().join("history.sqlite")).await;
        let base = temp.path().join("recordings");
        let folder = recording_dir(&base, "Rec_cleanup_retry");
        write_checkpoint(&folder, "audio_chunk_000.recovery.wav", 1.0, 0.2).await;
        write_transcripts(&folder, &[segment("seg_0", "清理重试", 0.0, 1.0, "")]);
        encode_fixture_audio(&folder, 1.0).await;
        write_metadata(
            &folder,
            serde_json::json!({
                "status": "completed",
                "meeting_name": "清理重试",
                "duration_seconds": 1.0,
                "sample_rate": 48000,
                "audio_samples": 48000,
                "history_commit_state": "pending"
            }),
        );

        // Make cleanup fail: directory is not writable so remove_dir_all fails.
        let checkpoints = folder.join(".checkpoints");
        std::fs::set_permissions(&checkpoints, std::fs::Permissions::from_mode(0o555)).unwrap();
        let outcomes = recover_orphan_recordings_in(&pool, &base).await;
        assert_eq!(outcomes.len(), 1);
        assert!(outcomes[0].audio_recovered);
        assert!(
            checkpoints.exists(),
            "cleanup failure must leave recovery inputs"
        );
        assert_eq!(read_metadata(&folder)["history_commit_state"], "committed");
        assert_eq!(row_counts(&pool).await, (1, 1));

        std::fs::set_permissions(&checkpoints, std::fs::Permissions::from_mode(0o755)).unwrap();
        let outcomes = recover_orphan_recordings_in(&pool, &base).await;
        assert_eq!(
            outcomes.len(),
            1,
            "completed+checkpoint dir must be retried"
        );
        assert!(!checkpoints.exists());
        assert_eq!(
            row_counts(&pool).await,
            (1, 1),
            "retry must not add a second row/segment"
        );
        assert!(recover_orphan_recordings_in(&pool, &base).await.is_empty());
    }

    #[tokio::test]
    async fn archived_and_deleted_recordings_are_not_reimported() {
        let temp = tempfile::tempdir().unwrap();
        let pool = open_pool(&temp.path().join("history.sqlite")).await;
        let base = temp.path().join("recordings");
        std::fs::create_dir_all(&base).unwrap();

        // Archived: folder lives under <root>/.archive, as produced by delete.
        let archived = base.join(".archive").join("Rec_archived");
        std::fs::create_dir_all(archived.join(".checkpoints")).unwrap();
        write_checkpoint(&archived, "audio_chunk_000.recovery.wav", 1.0, 0.2).await;
        write_metadata(
            &archived,
            serde_json::json!({"status": "recoverable", "meeting_name": "已归档"}),
        );
        write_transcripts(&archived, &[segment("seg_0", "归档", 0.0, 1.0, "")]);

        // An explicit deleted marker on a top-level directory (defensive guard).
        let deleted = recording_dir(&base, "Rec_deleted");
        write_checkpoint(&deleted, "audio_chunk_000.recovery.wav", 1.0, 0.2).await;
        write_metadata(
            &deleted,
            serde_json::json!({"status": "deleted", "meeting_name": "已删除"}),
        );

        let outcomes = recover_orphan_recordings_in(&pool, &base).await;
        assert!(
            outcomes.is_empty(),
            "archived/deleted must not be resurrected: {outcomes:?}"
        );
        assert!(!archived.join("audio.mp4").exists());
        assert!(!deleted.join("audio.mp4").exists());
        assert_eq!(row_counts(&pool).await, (0, 0));
    }

    #[test]
    fn recovered_transcript_drops_zero_duration_partial_and_rewrites_snapshot() {
        use crate::audio::recording_saver::TranscriptSegment;
        let temp = tempfile::tempdir().unwrap();
        let segs = vec![
            TranscriptSegment {
                id: "seg_0".to_string(),
                text: "第一段".to_string(),
                audio_start_time: 0.5,
                audio_end_time: 2.0,
                duration: 1.5,
                display_time: "[00:00]".to_string(),
                confidence: 0.9,
                sequence_id: 0,
                translation: String::new(),
            },
            TranscriptSegment {
                id: "seg_1".to_string(),
                text: "第二段".to_string(),
                audio_start_time: 2.0,
                audio_end_time: 4.0,
                duration: 2.0,
                display_time: "[00:02]".to_string(),
                confidence: 0.9,
                sequence_id: 1,
                translation: String::new(),
            },
            TranscriptSegment {
                id: "seg_2".to_string(),
                text: "现".to_string(),
                audio_start_time: 4.0,
                audio_end_time: 4.0,
                duration: 0.0,
                display_time: "[00:04]".to_string(),
                confidence: 0.9,
                sequence_id: 2,
                translation: String::new(),
            },
        ];
        let raw = serde_json::json!({"version": "1.0", "segments": segs});
        std::fs::write(
            temp.path().join("transcripts.json"),
            serde_json::to_string_pretty(&raw).unwrap(),
        )
        .unwrap();
        let loaded = load_transcript_segments(temp.path(), false).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded.last().unwrap().id, "seg_1");
        let rewritten: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(temp.path().join("transcripts.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(rewritten["segments"].as_array().unwrap().len(), 2);
        assert!(rewritten["segments"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["duration"].as_f64().unwrap() > 0.0));
    }

    #[test]
    fn active_tail_only_directory_is_an_orphan_recovery_candidate() {
        let temp = tempfile::tempdir().unwrap();
        let checkpoints = temp.path().join(".checkpoints");
        std::fs::create_dir(&checkpoints).unwrap();
        std::fs::write(
            checkpoints.join("active_tail_0.recovery.wav"),
            b"synthetic recovery input",
        )
        .unwrap();
        std::fs::write(
            checkpoints.join("active_tail_0.tmp.ignored.recovery.wav"),
            b"incomplete temporary input",
        )
        .unwrap();

        assert_eq!(count_checkpoint_chunks(&checkpoints), 0);
        assert_eq!(count_recovery_inputs(&checkpoints), 1);
    }

    #[tokio::test]
    async fn independent_review_conflicting_audio() {
        let temp = tempfile::tempdir().unwrap();
        let pool = open_pool(&temp.path().join("history.sqlite")).await;
        let mut safe = true;
        for missing in [true, false] {
            let base = temp.path().join(format!("recordings-{missing}"));
            let folder = recording_dir(&base, "Rec_fixture");
            let wav = write_checkpoint(&folder, "audio_chunk_000.recovery.wav", 12.0, 0.1).await;
            if missing {
                write_checkpoint(&folder, "audio_chunk_002.recovery.wav", 6.0, 0.1).await;
            }
            encode_fixture_audio(&folder, 3.0).await;
            write_metadata(
                &folder,
                serde_json::json!({"status": "recoverable", "sample_rate": RATE}),
            );
            let _ = recover_orphan_recordings_in(&pool, &base).await;
            let m = read_metadata(&folder);
            println!(
                "REVIEW gap={missing} wav_retained={} metadata={m}",
                wav.exists()
            );
            safe &= (m["status"] != "completed" && wav.exists())
                || m["duration_seconds"].as_f64().unwrap_or(0.) >= 11.9;
        }
        assert!(safe);
    }

    #[tokio::test]
    async fn independent_review_text_only() {
        let temp = tempfile::tempdir().unwrap();
        let pool = open_pool(&temp.path().join("history.sqlite")).await;
        let base = temp.path().join("recordings");
        let folder = recording_dir(&base, "Rec_fixture");
        write_transcripts(&folder, &[segment("seg_0", "hello", 0., 10., "")]);
        write_metadata(
            &folder,
            serde_json::json!({"status": "completed", "audio_file": ""}),
        );
        let _ = recover_orphan_recordings_in(&pool, &base).await;
        println!(
            "REVIEW text-only rows={:?} metadata={}",
            row_counts(&pool).await,
            read_metadata(&folder)
        );
        assert_eq!(read_metadata(&folder)["status"], "completed");
    }

    #[tokio::test]
    async fn independent_review_repeated_recovery() {
        let temp = tempfile::tempdir().unwrap();
        let pool = open_pool(&temp.path().join("history.sqlite")).await;
        let base = temp.path().join("recordings");
        let folder = recording_dir(&base, "Rec_fixture");
        let wav = write_checkpoint(&folder, "audio_chunk_000.recovery.wav", 12.0, 0.1).await;
        write_checkpoint(&folder, "audio_chunk_002.recovery.wav", 6.0, 0.1).await;
        encode_fixture_audio(&folder, 3.0).await;
        write_metadata(
            &folder,
            serde_json::json!({
                "status": "recoverable",
                "sample_rate": RATE,
                "audio_samples": 30 * RATE,
                "duration_source": "audio_samples"
            }),
        );
        for run in 1..=2 {
            let _ = recover_orphan_recordings_in(&pool, &base).await;
            let m = read_metadata(&folder);
            println!(
                "REVIEW run={run} trusted_samples={} status={} wav_retained={}",
                m["audio_samples"],
                m["status"],
                wav.exists()
            );
            assert_eq!(
                m["audio_samples"],
                30 * RATE,
                "failure must keep trusted evidence"
            );
            assert_eq!(m["duration_source"], "audio_samples");
            assert_eq!(m["sample_rate"], RATE);
            assert_eq!(m["status"], "recoverable");
        }
        assert!(wav.exists() && read_metadata(&folder)["status"] != "completed");
    }

    #[tokio::test]
    async fn conflicting_mp4_and_continuous_wav_rebuilds_full_audio_consistent_with_history() {
        let temp = tempfile::tempdir().unwrap();
        let pool = open_pool(&temp.path().join("history.sqlite")).await;
        let base = temp.path().join("recordings");
        let folder = recording_dir(&base, "Rec_conflict_rebuild");
        write_checkpoint(&folder, "audio_chunk_000.recovery.wav", 12.0, 0.1).await;
        encode_fixture_audio(&folder, 3.0).await;
        write_transcripts(&folder, &[segment("seg_0", "完整长录音", 0.0, 12.0, "")]);
        write_metadata(
            &folder,
            serde_json::json!({"status": "recoverable", "meeting_name": "冲突重建", "sample_rate": RATE}),
        );
        let report = recover_orphan_recordings_report_in(&pool, &base).await;
        assert!(
            report.transient_errors.is_empty(),
            "{:?}",
            report.transient_errors
        );
        assert!(
            report.hard_failures.is_empty(),
            "{:?}",
            report.hard_failures
        );
        assert_eq!(report.outcomes.len(), 1);
        assert!(report.outcomes[0].audio_recovered);
        let meta = read_metadata(&folder);
        assert_eq!(meta["status"], "completed");
        assert_eq!(meta["audio_samples"], 12u64 * RATE as u64);
        assert!(
            (meta["duration_seconds"].as_f64().unwrap() - 12.0).abs() < 0.2,
            "must be rebuilt from the full 12s WAV, not the 3s MP4: {meta}"
        );
        assert_eq!(meta["history_commit_state"], "committed");
        let decoded = crate::audio::decoder::decode_audio_file(&folder.join("audio.mp4")).unwrap();
        assert!(
            decoded.samples.len() as f64 / RATE as f64 > 11.5,
            "final audio must be the full WAV: {} samples",
            decoded.samples.len()
        );
        let row =
            RecordingsRepository::get_by_folder_path(&pool, folder.to_string_lossy().as_ref())
                .await
                .unwrap()
                .unwrap();
        assert_eq!(row.status.as_deref(), Some("completed"));
        assert!((row.duration_ms.unwrap() as f64 - 12_000.0).abs() < 500.0);
        assert_eq!(row_counts(&pool).await, (1, 1));
        assert!(!folder.join(".checkpoints").exists());
    }

    #[tokio::test]
    async fn conflicting_mp4_with_missing_chunk_preserves_every_original() {
        let temp = tempfile::tempdir().unwrap();
        let pool = open_pool(&temp.path().join("history.sqlite")).await;
        let base = temp.path().join("recordings");
        let folder = recording_dir(&base, "Rec_conflict_gap");
        let wav0 = write_checkpoint(&folder, "audio_chunk_000.recovery.wav", 12.0, 0.1).await;
        let wav2 = write_checkpoint(&folder, "audio_chunk_002.recovery.wav", 6.0, 0.1).await;
        encode_fixture_audio(&folder, 3.0).await;
        write_metadata(
            &folder,
            serde_json::json!({"status": "recoverable", "meeting_name": "缺片冲突", "sample_rate": RATE}),
        );
        let before0 = std::fs::read(&wav0).unwrap();
        let before2 = std::fs::read(&wav2).unwrap();
        let before_audio = std::fs::read(folder.join("audio.mp4")).unwrap();

        let report = recover_orphan_recordings_report_in(&pool, &base).await;
        assert_eq!(report.outcomes.len(), 1);
        assert!(!report.outcomes[0].audio_recovered);
        assert_eq!(report.outcomes[0].status, "recoverable");
        assert_eq!(report.hard_failures.len(), 1);
        assert!(report.transient_errors.is_empty());
        let meta = read_metadata(&folder);
        assert_eq!(meta["status"], "recoverable");
        assert_eq!(std::fs::read(&wav0).unwrap(), before0);
        assert_eq!(std::fs::read(&wav2).unwrap(), before2);
        assert_eq!(
            std::fs::read(folder.join("audio.mp4")).unwrap(),
            before_audio,
            "the pre-existing short MP4 is an original too; keep it on failure"
        );
        assert!(folder.join(".checkpoints").exists());
    }

    #[tokio::test]
    async fn text_only_completed_directory_is_recorded_completed_without_audio() {
        let temp = tempfile::tempdir().unwrap();
        let pool = open_pool(&temp.path().join("history.sqlite")).await;
        let base = temp.path().join("recordings");
        let folder = recording_dir(&base, "Rec_text_only_mode");
        write_transcripts(
            &folder,
            &[
                segment("seg_0", "纯文本第一段", 0.0, 4.0, ""),
                segment("seg_1", "纯文本第二段", 4.0, 10.0, ""),
            ],
        );
        write_metadata(
            &folder,
            serde_json::json!({"status": "completed", "audio_file": "", "meeting_name": "纯文本会议"}),
        );
        assert!(!folder.join("audio.mp4").exists());

        let report = recover_orphan_recordings_report_in(&pool, &base).await;
        assert!(
            report.transient_errors.is_empty(),
            "{:?}",
            report.transient_errors
        );
        assert!(
            report.hard_failures.is_empty(),
            "{:?}",
            report.hard_failures
        );
        assert_eq!(report.outcomes.len(), 1);
        assert_eq!(report.outcomes[0].status, "completed");
        assert!(!report.outcomes[0].audio_recovered);
        let meta = read_metadata(&folder);
        assert_eq!(meta["status"], "completed");
        assert_eq!(meta["audio_mode"], "text_only");
        assert_eq!(meta["has_audio"], false);
        assert_eq!(meta["history_commit_state"], "committed");
        assert!(!folder.join("audio.mp4").exists());
        let row =
            RecordingsRepository::get_by_folder_path(&pool, folder.to_string_lossy().as_ref())
                .await
                .unwrap()
                .unwrap();
        assert_eq!(row.status.as_deref(), Some("completed"));
        assert_eq!(
            row.audio_path, None,
            "text-only history must have audio_path NULL"
        );
        assert_eq!(row.duration_ms, Some(10_000));
        assert_eq!(row_counts(&pool).await, (1, 2));

        // Second restart: text-only completed + history present is converged.
        assert!(recover_orphan_recordings_in(&pool, &base).await.is_empty());
        assert_eq!(row_counts(&pool).await, (1, 2));
    }

    #[tokio::test]
    async fn recoverable_without_checkpoint_inputs_is_left_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        let pool = open_pool(&temp.path().join("history.sqlite")).await;
        let base = temp.path().join("recordings");
        let folder = recording_dir(&base, "Rec_uncertain_no_inputs");
        write_transcripts(&folder, &[segment("seg_0", "不确定状态", 0.0, 5.0, "")]);
        write_metadata(
            &folder,
            serde_json::json!({
                "status": "recoverable",
                "duration_seconds": 7.0,
                "sample_rate": RATE,
                "audio_samples": 7 * RATE,
                "duration_source": "audio_samples"
            }),
        );
        let before = std::fs::read(folder.join("metadata.json")).unwrap();
        let report = recover_orphan_recordings_report_in(&pool, &base).await;
        assert!(report.outcomes.is_empty());
        assert!(report.transient_errors.is_empty());
        assert!(report.hard_failures.is_empty());
        assert_eq!(
            std::fs::read(folder.join("metadata.json")).unwrap(),
            before,
            "uncertain state without inputs must not be rewritten"
        );
        assert_eq!(row_counts(&pool).await, (0, 0));
    }

    #[tokio::test]
    async fn late_translation_write_failure_defers_audio_and_replays_without_overwriting_edits() {
        use crate::audio::early_history::{stage, commit_audio};
        let temp = tempfile::tempdir().unwrap();
        let pool = open_pool(&temp.path().join("history.sqlite")).await;
        let snapshot = [segment("a","first",0.0,1.0,""),segment("b","second",1.0,2.0,"")];
        stage(&pool,"r","/test","test",None,&snapshot).await.unwrap();
        let translated = [segment("a","first",0.0,1.0,"late"),segment("b","second",1.0,2.0,"other")];
        sqlx::query("UPDATE transcript_segments SET translation='edited' WHERE id='r::b'").execute(&pool).await.unwrap();
        sqlx::query("CREATE TRIGGER block_fill BEFORE UPDATE OF translation ON transcript_segments BEGIN SELECT RAISE(ABORT,'test'); END;").execute(&pool).await.unwrap();
        assert!(!commit_audio(&pool,"r","/test","completed",Some("/audio"),None,&translated).await.unwrap());
        let status: String = sqlx::query_scalar("SELECT status FROM recordings WHERE audio_path IS NULL").fetch_one(&pool).await.unwrap();
        assert_eq!(status,"recoverable");
        sqlx::query("DROP TRIGGER block_fill").execute(&pool).await.unwrap();
        super::commit_recovered_history(&pool,"/test","test",None,&translated,"completed",Some("/audio")).await.unwrap();
        let values:Vec<String> = sqlx::query_scalar("SELECT translation FROM transcript_segments ORDER BY id").fetch_all(&pool).await.unwrap();
        assert_eq!(values,vec!["late","edited"]);
    }

    #[tokio::test]
    async fn merged_history_adds_missing_realtime_segment_without_overwriting_user_edits() {
        let temp = tempfile::tempdir().unwrap();
        let pool = open_pool(&temp.path().join("history.sqlite")).await;
        let base = temp.path().join("recordings");
        let folder = recording_dir(&base, "Rec_partial_realtime");
        write_checkpoint(&folder, "audio_chunk_000.recovery.wav", 1.0, 0.2).await;
        write_transcripts(
            &folder,
            &[
                segment("seg_0", "机器原始第一段", 0.0, 0.5, "机器译文一"),
                segment("seg_1", "机器原始第二段", 0.5, 1.0, "机器译文二"),
            ],
        );
        write_metadata(
            &folder,
            serde_json::json!({
                "status": "recoverable",
                "meeting_name": "部分历史",
                "sample_rate": RATE
            }),
        );
        let seeded = seed_history(
            &pool,
            &folder,
            "用户改过的标题",
            &[db_segment(
                "",
                "seg_0",
                "用户编辑后的第一段",
                "realtime",
                "用户编辑后的译文",
            )],
        )
        .await;

        let report = recover_orphan_recordings_report_in(&pool, &base).await;
        assert!(
            report.hard_failures.is_empty(),
            "{:?}",
            report.hard_failures
        );
        assert_eq!(report.outcomes.len(), 1);
        assert!(report.outcomes[0].audio_recovered);
        let (rows, segment_count) = row_counts(&pool).await;
        assert_eq!(
            (rows, segment_count),
            (1, 2),
            "missing realtime seg_1 must be added"
        );
        let row =
            RecordingsRepository::get_by_folder_path(&pool, folder.to_string_lossy().as_ref())
                .await
                .unwrap()
                .unwrap();
        assert_eq!(row.id, seeded);
        assert_eq!(row.title, "用户改过的标题");
        let merged = TranscriptSegmentsRepository::get_segments_by_recording(&pool, &seeded)
            .await
            .unwrap();
        let edited = merged
            .iter()
            .find(|s| s.id.ends_with("::seg_0"))
            .expect("existing seg_0 present");
        assert_eq!(
            edited.text, "用户编辑后的第一段",
            "user-edited text must win"
        );
        assert_eq!(edited.translation, "用户编辑后的译文");
        let added = merged
            .iter()
            .find(|s| s.id.ends_with("::seg_1"))
            .expect("missing seg_1 inserted");
        assert_eq!(added.text, "机器原始第二段");
        assert_eq!(added.source.as_deref(), Some("realtime"));
        assert_eq!(added.translation, "机器译文二");

        // Rerun: stable IDs prevent duplicates and keep edits.
        assert!(recover_orphan_recordings_in(&pool, &base).await.is_empty());
        assert_eq!(row_counts(&pool).await, (1, 2));
        let merged_again = TranscriptSegmentsRepository::get_segments_by_recording(&pool, &seeded)
            .await
            .unwrap();
        assert_eq!(
            merged_again
                .iter()
                .find(|s| s.id.ends_with("::seg_0"))
                .unwrap()
                .text,
            "用户编辑后的第一段"
        );
    }

    #[tokio::test]
    async fn recovery_report_separates_transient_and_hard_failures() {
        let temp = tempfile::tempdir().unwrap();
        let pool = open_pool(&temp.path().join("history.sqlite")).await;
        let base = temp.path().join("recordings");
        let bad_meta = recording_dir(&base, "Rec_bad_metadata");
        std::fs::write(bad_meta.join("metadata.json"), b"{not json").unwrap();
        let gap = recording_dir(&base, "Rec_report_gap");
        write_checkpoint(&gap, "audio_chunk_000.recovery.wav", 1.0, 0.1).await;
        write_checkpoint(&gap, "audio_chunk_002.recovery.wav", 1.0, 0.2).await;
        write_metadata(
            &gap,
            serde_json::json!({"status": "recoverable", "meeting_name": "缺片报告"}),
        );

        let report = recover_orphan_recordings_report_in(&pool, &base).await;
        assert!(
            report.transient_errors.is_empty(),
            "{:?}",
            report.transient_errors
        );
        assert_eq!(report.hard_failures.len(), 2, "{:?}", report.hard_failures);
        assert_eq!(report.outcomes.len(), 1);
        assert_eq!(report.outcomes[0].status, "recoverable");
        assert!(report.global_transient_errors.is_empty());
        assert!(report.item_transient_errors.is_empty());
        assert_eq!(report.isolated_folders.len(), 2);
        assert_eq!(report.issues.len(), 2);
        assert!(report.issues.iter().all(|issue| issue.persistent));

        let missing =
            recover_orphan_recordings_report_in(&pool, &temp.path().join("no-such-root")).await;
        assert_eq!(missing.outcomes.len(), 0);
        assert_eq!(missing.hard_failures.len(), 0);
        assert_eq!(missing.transient_errors.len(), 1);
        assert_eq!(missing.global_transient_errors.len(), 1);
        assert!(missing.item_transient_errors.is_empty());
        assert!(missing.isolated_folders.is_empty());
    }

    #[tokio::test]
    async fn review2_direct_cleanup() {
        let t = tempfile::tempdir().unwrap();
        let folder = recording_dir(t.path(), "Rec_short");
        let wav = write_checkpoint(&folder, "audio_chunk_000.recovery.wav", 12.0, 0.1).await;
        encode_fixture_audio(&folder, 3.0).await;
        write_metadata(
            &folder,
            serde_json::json!({"status": "completed", "sample_rate": RATE, "history_commit_state": "committed"}),
        );
        let res =
            crate::audio::incremental_saver::cleanup_checkpoints_after_validated_history(&folder)
                .await;
        println!(
            "REVIEW2 direct_cleanup={res:?} wav_retained={}",
            wav.exists()
        );
        assert!(wav.exists());
    }

    #[tokio::test]
    async fn review2_unavailable_transcript_at_restart() {
        let t = tempfile::tempdir().unwrap();
        let pool = open_pool(&t.path().join("history.sqlite")).await;
        let base = t.path().join("recordings");
        let folder = recording_dir(&base, "Rec_pending");
        encode_fixture_audio(&folder, 3.0).await;
        write_metadata(
            &folder,
            serde_json::json!({"status": "completed", "audio_file": "audio.mp4", "history_commit_state": "pending"}),
        );
        let path = folder.join("transcripts.json");
        write_transcripts(&folder, &[segment("seg_0", "fixture", 0., 1., "")]);
        let blocked = folder.join("transcripts.blocked");
        std::fs::rename(&path, &blocked).unwrap();
        std::fs::create_dir(&path).unwrap();
        let report = recover_orphan_recordings_report_in(&pool, &base).await;
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&blocked, &path).unwrap();
        let second = recover_orphan_recordings_report_in(&pool, &base).await;
        let counts = row_counts(&pool).await;
        println!(
            "REVIEW2 unavailable_transcript first_transient={} status={} second_outcomes={} rows={counts:?}",
            report.transient_errors.len(),
            read_metadata(&folder)["history_commit_state"],
            second.outcomes.len()
        );
        assert_eq!(counts, (1, 1));
    }

    #[tokio::test]
    async fn valid_empty_transcript_snapshot_still_recovers_audio() {
        let t = tempfile::tempdir().unwrap();
        let pool = open_pool(&t.path().join("history.sqlite")).await;
        let base = t.path().join("recordings");
        let folder = recording_dir(&base, "Rec_empty_snapshot");
        encode_fixture_audio(&folder, 1.0).await;
        write_transcripts(&folder, &[]);
        write_metadata(
            &folder,
            serde_json::json!({
                "status": "completed",
                "audio_file": "audio.mp4",
                "transcript_file": "transcripts.json",
                "history_commit_state": "pending"
            }),
        );
        let report = recover_orphan_recordings_report_in(&pool, &base).await;
        assert!(
            report.transient_errors.is_empty(),
            "{:?}",
            report.transient_errors
        );
        assert_eq!(report.outcomes.len(), 1);
        assert!(report.outcomes[0].audio_recovered);
        assert_eq!(row_counts(&pool).await, (1, 0));
        assert_eq!(read_metadata(&folder)["history_commit_state"], "committed");
    }

    #[tokio::test]
    async fn completed_audio_with_no_transcript_snapshot_recovers_as_valid_empty_text() {
        let t = tempfile::tempdir().unwrap();
        let pool = open_pool(&t.path().join("history.sqlite")).await;
        let base = t.path().join("recordings");
        let folder = recording_dir(&base, "Rec_no_snapshot");
        encode_fixture_audio(&folder, 1.0).await;
        write_metadata(
            &folder,
            serde_json::json!({
                "status": "completed",
                "audio_file": "audio.mp4",
                "history_commit_state": "pending"
            }),
        );
        assert!(!folder.join("transcripts.json").exists());
        let report = recover_orphan_recordings_report_in(&pool, &base).await;
        assert!(
            report.transient_errors.is_empty(),
            "{:?}",
            report.transient_errors
        );
        assert_eq!(report.outcomes.len(), 1);
        assert!(report.outcomes[0].audio_recovered);
        assert_eq!(row_counts(&pool).await, (1, 0));
    }

    #[tokio::test]
    async fn pure_text_unreadable_transcript_defers_then_recovers_after_restore() {
        let t = tempfile::tempdir().unwrap();
        let pool = open_pool(&t.path().join("history.sqlite")).await;
        let base = t.path().join("recordings");
        let folder = recording_dir(&base, "Rec_text_unreadable");
        write_transcripts(&folder, &[segment("seg_0", "恢复后的文字", 0., 6., "译文")]);
        write_metadata(
            &folder,
            serde_json::json!({"status": "completed", "audio_file": "", "meeting_name": "纯文本"}),
        );
        let path = folder.join("transcripts.json");
        let blocked = folder.join("transcripts.blocked");
        std::fs::rename(&path, &blocked).unwrap();
        std::fs::create_dir(&path).unwrap();
        let before = std::fs::read(folder.join("metadata.json")).unwrap();
        let first = recover_orphan_recordings_report_in(&pool, &base).await;
        assert_eq!(first.outcomes.len(), 0);
        assert_eq!(
            first.transient_errors.len(),
            1,
            "{:?}",
            first.transient_errors
        );
        assert_eq!(std::fs::read(folder.join("metadata.json")).unwrap(), before);
        assert_eq!(row_counts(&pool).await, (0, 0));

        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&blocked, &path).unwrap();
        let second = recover_orphan_recordings_report_in(&pool, &base).await;
        assert!(
            second.transient_errors.is_empty(),
            "{:?}",
            second.transient_errors
        );
        assert_eq!(second.outcomes.len(), 1);
        assert_eq!(read_metadata(&folder)["audio_mode"], "text_only");
        assert_eq!(row_counts(&pool).await, (1, 1));
        let row =
            RecordingsRepository::get_by_folder_path(&pool, folder.to_string_lossy().as_ref())
                .await
                .unwrap()
                .unwrap();
        assert_eq!(row.status.as_deref(), Some("completed"));
        assert_eq!(row.audio_path, None);
    }

    #[tokio::test]
    async fn unavailable_transcript_variants_defer_whole_recovery_before_mutation() {
        let t = tempfile::tempdir().unwrap();
        let pool = open_pool(&t.path().join("history.sqlite")).await;
        let base = t.path().join("recordings");
        let folder = recording_dir(&base, "Rec_variants");
        encode_fixture_audio(&folder, 1.0).await;
        write_metadata(
            &folder,
            serde_json::json!({
                "status": "completed",
                "audio_file": "audio.mp4",
                "transcript_file": "transcripts.json",
                "history_commit_state": "pending"
            }),
        );
        let path = folder.join("transcripts.json");
        let before = std::fs::read(folder.join("metadata.json")).unwrap();
        let folder_key = folder.to_string_lossy().to_string();

        for bad in [
            "{not valid json",
            r#"{"segments":"not-an-array"}"#,
            r#"{"segments":[{"id":"seg_0","text":1}]}"#,
        ] {
            std::fs::write(&path, bad).unwrap();
            let report = recover_orphan_recordings_report_in(&pool, &base).await;
            assert_eq!(report.outcomes.len(), 0, "must not commit for {bad}");
            assert!(
                report.transient_errors.is_empty(),
                "malformed transcript is a hard item failure, not transient: {bad}"
            );
            assert_eq!(report.hard_failures.len(), 1, "{:?}", report.hard_failures);
            assert!(report.global_transient_errors.is_empty());
            assert!(report.item_transient_errors.is_empty());
            assert_eq!(report.isolated_folders, vec![folder_key.clone()]);
            assert_eq!(report.issues.len(), 1);
            assert!(report.issues[0].persistent);
            assert_eq!(
                std::fs::read(folder.join("metadata.json")).unwrap(),
                before,
                "no mutation for {bad}"
            );
            assert_eq!(row_counts(&pool).await, (0, 0));
        }

        std::fs::remove_file(&path).unwrap();
        let missing = recover_orphan_recordings_report_in(&pool, &base).await;
        assert_eq!(missing.outcomes.len(), 0);
        assert_eq!(missing.transient_errors.len(), 1);
        assert_eq!(missing.item_transient_errors.len(), 1);
        assert!(missing.global_transient_errors.is_empty());
        assert!(missing.hard_failures.is_empty());
        assert_eq!(missing.isolated_folders, vec![folder_key.clone()]);
        assert!(!missing.issues[0].persistent);
        std::fs::create_dir(&path).unwrap();
        let directory = recover_orphan_recordings_report_in(&pool, &base).await;
        assert_eq!(directory.outcomes.len(), 0);
        assert_eq!(directory.transient_errors.len(), 1);
        assert_eq!(directory.item_transient_errors.len(), 1);
        assert!(directory.global_transient_errors.is_empty());
        assert!(directory.hard_failures.is_empty());
        assert_eq!(directory.isolated_folders, vec![folder_key]);
        assert_eq!(std::fs::read(folder.join("metadata.json")).unwrap(), before);
        assert_eq!(row_counts(&pool).await, (0, 0));

        std::fs::remove_dir(&path).unwrap();
        write_transcripts(&folder, &[segment("seg_0", "恢复", 0., 1., "")]);
        let restored = recover_orphan_recordings_report_in(&pool, &base).await;
        assert!(
            restored.transient_errors.is_empty(),
            "{:?}",
            restored.transient_errors
        );
        assert_eq!(restored.outcomes.len(), 1);
        assert!(restored.isolated_folders.is_empty());
        assert!(restored.issues.is_empty());
        assert_eq!(row_counts(&pool).await, (1, 1));
        assert_eq!(read_metadata(&folder)["history_commit_state"], "committed");
    }

    #[tokio::test]
    async fn audit3_single_corrupt_recording_is_isolated_while_healthy_recording_recovers() {
        let t = tempfile::tempdir().unwrap();
        let pool = open_pool(&t.path().join("history.sqlite")).await;
        let base = t.path().join("recordings");
        let bad = recording_dir(&base, "Rec_bad");
        write_metadata(
            &bad,
            serde_json::json!({
                "status": "completed",
                "audio_mode": "text_only",
                "transcript_file": "transcripts.json",
                "history_commit_state": "pending"
            }),
        );
        std::fs::write(bad.join("transcripts.json"), "{broken").unwrap();
        let bad_before = std::fs::read(bad.join("metadata.json")).unwrap();
        let bad_key = bad.to_string_lossy().to_string();

        let good = recording_dir(&base, "Rec_good");
        encode_fixture_audio(&good, 1.0).await;
        write_transcripts(&good, &[segment("seg_0", "健康录音", 0., 1., "")]);
        write_metadata(
            &good,
            serde_json::json!({
                "status": "completed",
                "audio_file": "audio.mp4",
                "transcript_file": "transcripts.json",
                "history_commit_state": "pending"
            }),
        );

        let first = recover_orphan_recordings_report_in(&pool, &base).await;
        assert_eq!(
            first.outcomes.len(),
            1,
            "healthy recording must still recover"
        );
        assert!(first.outcomes[0].audio_recovered);
        assert!(
            first.transient_errors.is_empty(),
            "{:?}",
            first.transient_errors
        );
        assert!(first.global_transient_errors.is_empty());
        assert!(first.item_transient_errors.is_empty());
        assert_eq!(first.hard_failures.len(), 1, "{:?}", first.hard_failures);
        assert_eq!(first.isolated_folders, vec![bad_key.clone()]);
        assert_eq!(first.issues.len(), 1);
        assert!(first.issues[0].persistent);
        assert_eq!(row_counts(&pool).await, (1, 1));
        assert_eq!(
            std::fs::read(bad.join("metadata.json")).unwrap(),
            bad_before
        );
        assert!(
            RecordingsRepository::get_by_folder_path(&pool, &bad_key)
                .await
                .unwrap()
                .is_none(),
            "corrupt recording must not get an empty history row"
        );

        // Second restart while still broken: same isolation, healthy history
        // committed once and not duplicated.
        let second = recover_orphan_recordings_report_in(&pool, &base).await;
        assert_eq!(second.outcomes.len(), 0);
        assert!(second.transient_errors.is_empty());
        assert_eq!(second.hard_failures.len(), 1);
        assert_eq!(second.isolated_folders, vec![bad_key.clone()]);
        assert_eq!(row_counts(&pool).await, (1, 1));
        assert_eq!(
            std::fs::read(bad.join("metadata.json")).unwrap(),
            bad_before
        );

        // Repair the transcript: next scan recovers it once with text/translation.
        write_transcripts(
            &bad,
            &[segment("seg_0", "修好的文字", 0., 5., "修好的译文")],
        );
        let third = recover_orphan_recordings_report_in(&pool, &base).await;
        assert!(
            third.transient_errors.is_empty(),
            "{:?}",
            third.transient_errors
        );
        assert!(third.hard_failures.is_empty(), "{:?}", third.hard_failures);
        assert_eq!(third.outcomes.len(), 1);
        assert!(third.isolated_folders.is_empty());
        assert!(third.issues.is_empty());
        assert_eq!(row_counts(&pool).await, (2, 2));
        assert_eq!(read_metadata(&bad)["history_commit_state"], "committed");
        let bad_row = RecordingsRepository::get_by_folder_path(&pool, &bad_key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bad_row.status.as_deref(), Some("completed"));
        assert_eq!(bad_row.audio_path, None);
        assert_eq!(bad_row.duration_ms, Some(5_000));
        let bad_segments =
            TranscriptSegmentsRepository::get_segments_by_recording(&pool, &bad_row.id)
                .await
                .unwrap();
        assert_eq!(bad_segments.len(), 1);
        assert_eq!(bad_segments[0].text, "修好的文字");
        assert_eq!(bad_segments[0].translation, "修好的译文");

        let fourth = recover_orphan_recordings_report_in(&pool, &base).await;
        assert_eq!(fourth.outcomes.len(), 0);
        assert_eq!(fourth.hard_failures.len(), 0);
        assert!(fourth.isolated_folders.is_empty());
        assert_eq!(row_counts(&pool).await, (2, 2));
    }

    #[tokio::test]
    async fn item_transient_isolation_key_is_stable_until_transcript_restored() {
        let t = tempfile::tempdir().unwrap();
        let pool = open_pool(&t.path().join("history.sqlite")).await;
        let base = t.path().join("recordings");
        let folder = recording_dir(&base, "Rec_item_transient");
        encode_fixture_audio(&folder, 1.0).await;
        write_transcripts(&folder, &[segment("seg_0", "恢复后", 0., 1., "")]);
        write_metadata(
            &folder,
            serde_json::json!({
                "status": "completed",
                "audio_file": "audio.mp4",
                "transcript_file": "transcripts.json",
                "history_commit_state": "pending"
            }),
        );
        let folder_key = folder.to_string_lossy().to_string();
        let path = folder.join("transcripts.json");
        let blocked = folder.join("transcripts.blocked");
        std::fs::rename(&path, &blocked).unwrap();
        std::fs::create_dir(&path).unwrap();
        let before = std::fs::read(folder.join("metadata.json")).unwrap();

        for _ in 0..2 {
            let report = recover_orphan_recordings_report_in(&pool, &base).await;
            assert_eq!(report.outcomes.len(), 0);
            assert_eq!(report.transient_errors.len(), 1);
            assert_eq!(report.item_transient_errors.len(), 1);
            assert!(report.global_transient_errors.is_empty());
            assert!(report.hard_failures.is_empty());
            assert_eq!(report.isolated_folders, vec![folder_key.clone()]);
            assert_eq!(report.issues.len(), 1);
            assert!(!report.issues[0].persistent);
            assert_eq!(std::fs::read(folder.join("metadata.json")).unwrap(), before);
            assert_eq!(row_counts(&pool).await, (0, 0));
        }

        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&blocked, &path).unwrap();
        let restored = recover_orphan_recordings_report_in(&pool, &base).await;
        assert!(restored.transient_errors.is_empty());
        assert!(restored.hard_failures.is_empty());
        assert_eq!(restored.outcomes.len(), 1);
        assert!(restored.isolated_folders.is_empty());
        assert_eq!(row_counts(&pool).await, (1, 1));
        assert_eq!(read_metadata(&folder)["history_commit_state"], "committed");
    }

    #[test]
    fn verified_source_with_busy_output_is_isolated_but_not_parked_across_restarts() {
        let folder = Path::new("Rec_busy_output");
        let mut report = OrphanRecoveryReport::default();
        record_single_folder_result(&mut report, folder, Ok(Some(OrphanRecoveryOutcome {
            folder: folder.to_string_lossy().into_owned(),
            chunk_count: 2,
            title: "synthetic".into(),
            audio_recovered: false,
            retryable_output_error: true,
            status: "recoverable".into(),
        })));
        assert_eq!(report.item_transient_errors.len(), 1);
        assert_eq!(report.isolated_folders.len(), 1);
        assert_eq!(report.outcomes.len(), 1);
        assert!(report.global_transient_errors.is_empty());
        assert!(report.hard_failures.is_empty());
    }

    #[tokio::test]
    async fn phased_inventory_and_failure_fingerprint_skip_unchanged_failed_on_restart() {
        let temp = tempfile::tempdir().unwrap();
        let pool = open_pool(&temp.path().join("history.sqlite")).await;
        let base = temp.path().join("recordings");

        // Gap in checkpoint sequence -> Invalid sample evidence -> recoverable
        // failure BEFORE any FFmpeg synthesis; inputs are preserved.
        let gap = recording_dir(&base, "Rec_gap_fp");
        let wav0 = write_checkpoint(&gap, "audio_chunk_000.recovery.wav", 1.0, 0.1).await;
        let wav2 = write_checkpoint(&gap, "audio_chunk_002.recovery.wav", 1.0, 0.2).await;
        write_transcripts(&gap, &[segment("seg_0", "缺片", 0.0, 1.0, "")]);
        write_metadata(
            &gap,
            serde_json::json!({"status": "recoverable", "meeting_name": "缺片指纹"}),
        );
        let gap_key = gap.to_string_lossy().to_string();

        let bad_meta = recording_dir(&base, "Rec_bad_meta_fp");
        std::fs::write(bad_meta.join("metadata.json"), b"{not json").unwrap();
        let bad_key = bad_meta.to_string_lossy().to_string();

        let inv1 = inventory_orphan_recovery_in(&pool, &base).await;
        assert!(inv1.global_transient_errors.is_empty());
        assert_eq!(inv1.candidates.len(), 1, "{inv1:?}");
        assert_eq!(inv1.candidates[0].folder_key, gap_key);
        assert!(inv1.known_failed.is_empty());
        assert_eq!(inv1.intake_failed.len(), 1);
        assert_eq!(inv1.intake_failed[0].folder_key, bad_key);
        assert_eq!(inv1.hard_failures.len(), 1);

        let first = recover_single_orphan_folder(&pool, &gap).await;
        assert_eq!(first.outcomes.len(), 1);
        assert_eq!(first.outcomes[0].status, "recoverable");
        assert!(!first.outcomes[0].audio_recovered);
        assert_eq!(first.hard_failures.len(), 1);
        assert_eq!(first.isolated_folders, vec![gap_key.clone()]);
        assert_eq!(row_counts(&pool).await, (1, 1));

        remember_startup_failure_fingerprint(&gap);
        assert!(read_metadata(&gap)[STARTUP_RECOVERY_FINGERPRINT_KEY].is_string());
        remember_startup_failure_fingerprint(&bad_meta);
        assert_eq!(
            std::fs::read_to_string(bad_meta.join("metadata.json")).unwrap(),
            "{not json",
            "malformed metadata must never be rewritten by fingerprint bookkeeping"
        );

        // Simulated restart: unchanged failed folder is known-failed (isolate
        // without re-synthesizing), intake hard failure is isolated directly.
        let inv2 = inventory_orphan_recovery_in(&pool, &base).await;
        assert!(inv2.candidates.is_empty(), "{inv2:?}");
        assert_eq!(inv2.known_failed.len(), 1);
        assert_eq!(inv2.known_failed[0].folder_key, gap_key);
        assert_eq!(inv2.intake_failed.len(), 1);
        assert_eq!(inv2.intake_failed[0].folder_key, bad_key);

        // Explicit retry still re-attempts the failed folder and is idempotent
        // in history; materials stay untouched on repeated failure.
        let retry = recover_single_orphan_folder(&pool, &gap).await;
        assert_eq!(retry.outcomes.len(), 1);
        assert_eq!(retry.outcomes[0].status, "recoverable");
        assert_eq!(row_counts(&pool).await, (1, 1), "no duplicate history row/segment");
        assert!(wav0.is_file() && wav2.is_file());
        assert_eq!(read_metadata(&gap)["status"], "recoverable");

        // Non-startup legacy full scan is unaffected by startup fingerprints.
        let legacy = recover_orphan_recordings_report_in(&pool, &base).await;
        assert_eq!(legacy.hard_failures.len(), 2, "{:?}", legacy.hard_failures);
        assert_eq!(legacy.isolated_folders.len(), 2);
        assert!(legacy.global_transient_errors.is_empty());

        // Changing recovery inputs invalidates the failure fingerprint so the
        // next automatic startup tries the folder again.
        write_checkpoint(&gap, "audio_chunk_001.recovery.wav", 1.0, 0.15).await;
        let inv3 = inventory_orphan_recovery_in(&pool, &base).await;
        assert_eq!(inv3.candidates.len(), 1, "{inv3:?}");
        assert_eq!(inv3.candidates[0].folder_key, gap_key);
        assert!(inv3.known_failed.is_empty());
    }

    #[tokio::test]
    async fn recover_single_orphan_folder_recovers_only_target_text_only_without_audio_tools() {
        let temp = tempfile::tempdir().unwrap();
        let pool = open_pool(&temp.path().join("history.sqlite")).await;
        let base = temp.path().join("recordings");

        let make_pending_text = |name: &str| {
            let folder = base.join(name);
            std::fs::create_dir_all(&folder).unwrap();
            write_transcripts(&folder, &[segment("seg_0", name, 0.0, 2.0, "")]);
            write_metadata(
                &folder,
                serde_json::json!({
                    "status": "completed",
                    "audio_file": "",
                    "history_commit_state": "pending"
                }),
            );
            folder
        };
        let p1 = make_pending_text("Rec_p1");
        let p2 = make_pending_text("Rec_p2");
        let p2_key = p2.to_string_lossy().to_string();

        let healthy = base.join("Rec_converged_text");
        std::fs::create_dir_all(&healthy).unwrap();
        write_transcripts(&healthy, &[segment("seg_0", "健康", 0.0, 1.0, "")]);
        write_metadata(
            &healthy,
            serde_json::json!({"status": "completed", "audio_file": "", "history_commit_state": "committed"}),
        );
        seed_history(&pool, &healthy, "健康录音", &[]).await;

        let inv1 = inventory_orphan_recovery_in(&pool, &base).await;
        let mut candidate_keys: Vec<String> = inv1
            .candidates
            .iter()
            .map(|c| c.folder_key.clone())
            .collect();
        candidate_keys.sort();
        let mut expected = vec![
            p1.to_string_lossy().to_string(),
            p2_key.clone(),
        ];
        expected.sort();
        assert_eq!(candidate_keys, expected, "converged folder must not be a candidate");
        assert!(inv1.known_failed.is_empty() && inv1.intake_failed.is_empty());

        let report = recover_single_orphan_folder(&pool, &p1).await;
        assert_eq!(report.outcomes.len(), 1);
        assert_eq!(report.outcomes[0].status, "completed");
        assert!(report.isolated_folders.is_empty() && report.hard_failures.is_empty());
        assert_eq!(read_metadata(&p1)["history_commit_state"], "committed");
        assert!(read_metadata(&p1)
            .get(STARTUP_RECOVERY_FINGERPRINT_KEY)
            .is_none());
        assert_eq!(
            read_metadata(&p2)["history_commit_state"], "pending",
            "other folder must remain untouched"
        );
        assert!(RecordingsRepository::get_by_folder_path(&pool, &p2_key)
            .await
            .unwrap()
            .is_none());
        assert_eq!(row_counts(&pool).await.0, 2);

        let inv2 = inventory_orphan_recovery_in(&pool, &base).await;
        assert_eq!(inv2.candidates.len(), 1);
        assert_eq!(inv2.candidates[0].folder_key, p2_key);
    }
}
