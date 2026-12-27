//! Crash-safe archival helpers for recording folders (P1-2 / P1-3).
//!
//! Deleting a recording used to (a) resolve the recordings root from the
//! *current* preference, which breaks every recording created before the user
//! changed the save directory, and (b) rename the folder into `.archive`
//! before deleting its DB row without any way back if the DB delete failed.
//! The merge "delete sources" option also called `remove_dir_all` directly on
//! source folders after warning-only JSON writes.
//!
//! This module owns the shared, testable flow used by both call sites:
//!
//! 1. `archive_and_delete_recordings` moves folder(s) into `<root>/.archive`
//!    with canonical, component-wise path boundary checks (symlinks, `..`,
//!    Windows aliases/ADS/reserved names are rejected), then deletes all DB
//!    rows in a single transaction.  A replayable, fsync'd journal under
//!    `<root>/.archive/.recovery/` is written before the first rename; startup
//!    replay rolls moved targets back when any DB row still exists and
//!    finalizes the archive when all DB rows are gone.  Ambiguous journals
//!    are kept and never delete DB rows.
//! 2. `resolve_archive_root` accepts the current configured root, the default
//!    root, previously accepted roots remembered in `settings`, and roots
//!    derived from *registered* DB `folder_path` rows (never from a caller
//!    supplied path and never from `audio_path`).  Derived roots additionally
//!    require the registered folder to be a direct child with app artifacts,
//!    so an arbitrary parent of an arbitrary path is not trusted.
//! 3. Archive claims are acquired atomically from
//!    `retranscription_queue::try_claim_recordings_for_archive` (same lock as
//!    enqueue/confirm/retry).  The `ArchiveClaim` guard is held across all
//!    renames and the DB transaction, so the queue cannot pick a recording
//!    while it is being archived.
//! 4. `discard_uncommitted_meeting_folder` is the only recursive delete left
//!    for merge cleanup: it is limited to the freshly created `Rec_*` folder
//!    directly under the recordings root.  Source folders are never removed
//!    recursively.

use log::{info, warn};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::ffi::OsStr;
use std::fs::Metadata;
use std::io;
use std::path::{Component, Path, PathBuf};
use tauri::{AppHandle, Manager, Runtime};

/// Directory inside a recordings root that holds archived recording folders.
pub const ARCHIVE_DIR_NAME: &str = ".archive";
const RECOVERY_DIR_NAME: &str = ".recovery";
/// `settings` row remembering roots that were already accepted as the
/// historical home of registered recordings.
const TRUSTED_ROOTS_SETTING_KEY: &str = "recordings.trusted_archive_roots";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArchivedFolder {
    pub recording_id: String,
    pub source: String,
    pub archived: String,
    pub root: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ArchiveDeleteOutcome {
    pub archived: Vec<ArchivedFolder>,
    pub deleted_recording_ids: Vec<String>,
    /// Recordings whose `folder_path` was set but whose folder no longer
    /// existed (the DB row is still removed, matching the old behaviour).
    pub missing_folder_ids: Vec<String>,
}

impl ArchiveDeleteOutcome {
    pub fn archived_path_for(&self, recording_id: &str) -> Option<&str> {
        self.archived
            .iter()
            .find(|entry| entry.recording_id == recording_id)
            .map(|entry| entry.archived.as_str())
    }
}

const ARCHIVE_JOURNAL_VERSION: u32 = 1;
const ARCHIVE_JOURNAL_PHASE_MOVING: &str = "moving";
const ARCHIVE_JOURNAL_PHASE_DB_DELETE: &str = "db_delete";
const ARCHIVE_JOURNAL_ENTRY_PENDING: &str = "pending";
const ARCHIVE_JOURNAL_ENTRY_MOVED: &str = "moved";

/// One file move belonging to an archive group.  `state` is advisory only:
/// startup recovery trusts the actual source/target existence, so a crash
/// between the rename and the journal update is still handled correctly.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArchiveJournalEntry {
    pub recording_id: String,
    pub source: String,
    pub target: String,
    pub root: String,
    #[serde(default)]
    pub state: String,
}

/// Replayable crash journal.  Written+fsynced under
/// `<root>/.archive/.recovery/archive-<journal_id>.json` BEFORE the first
/// rename, updated after each move and before the DB transaction, removed
/// only after the DB commit is confirmed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArchiveJournal {
    pub version: u32,
    pub journal_id: String,
    pub group_id: String,
    pub operation: String,
    pub phase: String,
    pub created_at: String,
    pub updated_at: String,
    pub entries: Vec<ArchiveJournalEntry>,
}

impl ArchiveJournal {
    fn new(operation: &str, entries: Vec<ArchiveJournalEntry>) -> Self {
        let journal_id = uuid::Uuid::new_v4().to_string();
        let now = chrono::Utc::now().to_rfc3339();
        Self {
            version: ARCHIVE_JOURNAL_VERSION,
            group_id: journal_id.clone(),
            journal_id,
            operation: operation.to_string(),
            phase: ARCHIVE_JOURNAL_PHASE_MOVING.to_string(),
            created_at: now.clone(),
            updated_at: now,
            entries,
        }
    }

    fn touch(&mut self) {
        self.updated_at = chrono::Utc::now().to_rfc3339();
    }
}

struct ActiveArchiveJournal {
    root: PathBuf,
    journal: ArchiveJournal,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ArchiveRecoveryReport {
    pub journals_seen: usize,
    pub rolled_back_journals: Vec<String>,
    pub finalized_journals: Vec<String>,
    pub unresolved_journals: Vec<String>,
    /// IO/DB failures that may succeed on a bounded startup retry.  The
    /// lifecycle should block queue init while this is non-empty.
    pub transient_errors: Vec<String>,
    /// Invalid/ambiguous journals that must be kept for inspection; retrying
    /// immediately will not help.
    pub hard_failures: Vec<String>,
}

impl ArchiveRecoveryReport {
    /// True when startup should retry archive recovery / keep the
    /// retranscription queue blocked.
    pub fn has_transient_failures(&self) -> bool {
        !self.transient_errors.is_empty()
    }
}

/// Test-only crash injection points.  Production passes no hook; tests panic
/// at these points and catch the unwind to simulate a process crash with the
/// on-disk journal still present.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveCrashPoint {
    AfterMove(usize),
    BeforeDbDelete,
    AfterDbDelete,
}

/// Filesystem operations used by the archive flow.  Production uses
/// [`RealArchiveFs`]; tests wrap it to inject rename failures without changing
/// the production code path (no test-only branches inside the algorithm).
pub trait ArchiveFs: Sync {
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf>;
    fn symlink_metadata(&self, path: &Path) -> io::Result<Metadata>;
    fn create_dir_all(&self, path: &Path) -> io::Result<()>;
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn write_file(&self, path: &Path, contents: &[u8]) -> io::Result<()>;
}

pub struct RealArchiveFs;

impl ArchiveFs for RealArchiveFs {
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        std::fs::canonicalize(path)
    }
    fn symlink_metadata(&self, path: &Path) -> io::Result<Metadata> {
        std::fs::symlink_metadata(path)
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        std::fs::create_dir_all(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }
    fn write_file(&self, path: &Path, contents: &[u8]) -> io::Result<()> {
        std::fs::write(path, contents)
    }
}

// ───────────────────────── path validation helpers ─────────────────────────

fn path_is_within(root: &Path, candidate: &Path) -> bool {
    if candidate == root {
        return true;
    }
    #[cfg(windows)]
    {
        return windows_path_is_within(
            &root.to_string_lossy().replace('/', "\\"),
            &candidate.to_string_lossy().replace('/', "\\"),
        );
    }
    #[cfg(not(windows))]
    {
        candidate.starts_with(root)
    }
}

fn paths_equal(a: &Path, b: &Path) -> bool {
    a == b || (path_is_within(a, b) && path_is_within(b, a))
}

/// Compare two Windows-looking paths case-insensitively on component
/// boundaries.  Kept pure so the Windows semantics stay testable on macOS.
/// Leading `\\?\` / `\\?\UNC\` verbatim prefixes are normalised first.
pub fn windows_path_is_within(root: &str, candidate: &str) -> bool {
    let Some(root) = normalize_windows_for_compare(root) else {
        return false;
    };
    let Some(candidate) = normalize_windows_for_compare(candidate) else {
        return false;
    };
    if candidate == root {
        return true;
    }
    candidate.len() > root.len()
        && candidate.starts_with(&root)
        && candidate.as_bytes().get(root.len()) == Some(&b'\\')
}

fn normalize_windows_for_compare(path: &str) -> Option<String> {
    let mut s = path.replace('/', "\\");
    if let Some(rest) = s.strip_prefix("\\\\?\\") {
        let rest = rest.to_string();
        if let Some(unc) = rest.strip_prefix("UNC\\") {
            s = format!("\\\\{}", unc);
        } else {
            s = rest;
        }
    }
    while s.len() > 1 && s.ends_with('\\') {
        s.pop();
    }
    if s.is_empty() {
        return None;
    }
    Some(s.to_ascii_lowercase())
}

fn validate_windows_component(component: &str) -> Result<(), String> {
    if component.is_empty() {
        return Ok(());
    }
    if component
        .chars()
        .any(|c| c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
    {
        return Err(format!(
            "invalid Windows path component (alternate stream / illegal character): {component}"
        ));
    }
    if component.ends_with(' ') || component.ends_with('.') {
        return Err(format!(
            "invalid Windows path component (trailing dot or space): {component}"
        ));
    }
    if component == "." || component == ".." {
        return Err(format!(
            "relative path components are not allowed: {component}"
        ));
    }
    let stem = component
        .split('.')
        .next()
        .unwrap_or(component)
        .trim_end()
        .to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit()
            && stem.as_bytes()[3] != b'0');
    if reserved {
        return Err(format!("reserved Windows device name: {component}"));
    }
    Ok(())
}

/// Validate a Windows path string (both `/` and `\` separators, optional
/// `\\?\` prefix, UNC paths).  Rejects relative paths, filesystem roots,
/// parent traversal, drive-relative paths, alternate data streams, illegal
/// characters and reserved device names.  Public so tests on other platforms
/// can exercise the same rules production applies on Windows.
pub fn validate_windows_path_syntax(path: &str) -> Result<(), String> {
    if path.is_empty() || path.contains('\0') {
        return Err("empty or NUL-containing Windows path".to_string());
    }
    let mut s = path.replace('/', "\\");
    if let Some(rest) = s.strip_prefix("\\\\?\\") {
        let rest = rest.to_string();
        if let Some(unc) = rest.strip_prefix("UNC\\") {
            s = format!("\\\\{}", unc);
        } else {
            s = rest;
        }
    } else if s.starts_with("\\\\.\\") {
        return Err("Win32 device paths are not allowed".to_string());
    }
    let rest: String;
    if let Some(unc) = s.strip_prefix("\\\\") {
        let mut parts = unc.splitn(3, '\\');
        let server = parts.next().unwrap_or("");
        let share = parts.next().unwrap_or("");
        if server.is_empty() || share.is_empty() {
            return Err(format!("incomplete UNC path: {path}"));
        }
        rest = parts.next().unwrap_or("").to_string();
    } else {
        let bytes = s.as_bytes();
        if bytes.len() < 3
            || !bytes[0].is_ascii_alphabetic()
            || bytes[1] != b':'
            || bytes[2] != b'\\'
        {
            return Err(format!(
                "Windows path must be drive-absolute or UNC: {path}"
            ));
        }
        rest = s[3..].to_string();
    }
    let components: Vec<&str> = rest.split('\\').filter(|c| !c.is_empty()).collect();
    if components.is_empty() {
        return Err(format!("path points at a drive/share root: {path}"));
    }
    for component in components {
        validate_windows_component(component)?;
    }
    Ok(())
}

/// Lexical validation applied before any canonicalization.  Canonicalization
/// alone is not enough because `..` / Windows aliases would silently resolve
/// to a different directory that might still be inside a permissive root.
pub fn validate_registered_folder_path(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("empty recording folder path".to_string());
    }
    if !path.is_absolute() {
        return Err(format!(
            "recording folder path is not absolute: {}",
            path.display()
        ));
    }
    let mut normal_components = 0usize;
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                return Err(format!(
                    "'..' is not allowed in recording folder path: {}",
                    path.display()
                ))
            }
            Component::Normal(_) => normal_components += 1,
        }
    }
    if normal_components == 0 {
        return Err(format!(
            "recording folder path points at a filesystem root: {}",
            path.display()
        ));
    }
    if cfg!(windows) {
        validate_windows_path_syntax(&path.to_string_lossy())?;
    }
    Ok(())
}

fn valid_archive_root(canon_root: &Path) -> bool {
    if canon_root.parent().is_none() {
        return false;
    }
    if let Some(home) = dirs::home_dir() {
        if let Ok(home) = std::fs::canonicalize(&home) {
            if paths_equal(&home, canon_root) {
                return false;
            }
        }
    }
    true
}

/// Structural evidence that a folder is an app-created meeting folder before a
/// root derived only from a DB `folder_path` can be trusted.  Configuration
/// roots (current/default/remembered) need no such evidence.
fn folder_has_app_artifacts(folder: &Path) -> bool {
    if !folder.is_dir() {
        return false;
    }
    if folder.join("metadata.json").is_file() || folder.join("transcripts.json").is_file() {
        return true;
    }
    match std::fs::read_dir(folder) {
        Ok(entries) => entries.flatten().any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .to_ascii_lowercase()
                .starts_with("audio.")
        }),
        Err(_) => false,
    }
}

async fn load_persisted_roots(pool: &SqlitePool) -> Vec<PathBuf> {
    let raw: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
        .bind(TRUSTED_ROOTS_SETTING_KEY)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
    raw.and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .map(|roots| roots.into_iter().map(PathBuf::from).collect())
        .unwrap_or_default()
}

async fn remember_trusted_roots(pool: &SqlitePool, roots: &[PathBuf]) -> Result<(), String> {
    if roots.is_empty() {
        return Ok(());
    }
    let mut existing = load_persisted_roots(pool).await;
    let mut changed = false;
    for root in roots {
        if !existing.iter().any(|known| paths_equal(known, root)) {
            existing.push(root.clone());
            changed = true;
        }
    }
    if !changed {
        return Ok(());
    }
    let serialized = serde_json::to_string(
        &existing
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect::<Vec<_>>(),
    )
    .map_err(|e| format!("无法序列化录音根目录登记: {}", e))?;
    sqlx::query(
        "INSERT INTO settings (key, value) VALUES (?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(TRUSTED_ROOTS_SETTING_KEY)
    .bind(serialized)
    .execute(pool)
    .await
    .map_err(|e| format!("无法持久化录音根目录登记: {}", e))?;
    Ok(())
}

/// Candidate roots in trust order.  The `bool` marks candidates derived only
/// from a DB-registered `folder_path`; those require app-artifact evidence.
async fn root_candidates(pool: &SqlitePool, current_root: &Path) -> Vec<(PathBuf, bool)> {
    let mut candidates: Vec<(PathBuf, bool)> = Vec::new();
    candidates.push((current_root.to_path_buf(), false));
    candidates.push((
        crate::audio::recording_preferences::get_default_recordings_folder(),
        false,
    ));
    for root in load_persisted_roots(pool).await {
        candidates.push((root, false));
    }

    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT folder_path FROM recordings
         WHERE folder_path IS NOT NULL AND TRIM(folder_path) <> ''",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    for raw in rows {
        let folder = PathBuf::from(raw);
        // Never trust an arbitrary parent of a syntactically unsafe path.
        if validate_registered_folder_path(&folder).is_err() {
            continue;
        }
        if let Some(parent) = folder.parent() {
            if !parent.as_os_str().is_empty() {
                candidates.push((parent.to_path_buf(), true));
            }
        }
    }
    candidates
}

fn archive_recovery_dir(root: &Path) -> PathBuf {
    root.join(ARCHIVE_DIR_NAME).join(RECOVERY_DIR_NAME)
}

fn archive_journal_file_name(journal_id: &str) -> Result<String, String> {
    if journal_id.is_empty()
        || journal_id.len() > 128
        || !journal_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!("invalid archive journal id: {}", journal_id));
    }
    Ok(format!("archive-{}.json", journal_id))
}

fn sync_directory(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

fn sync_directory_best_effort(dir: &Path) {
    if let Err(e) = sync_directory(dir) {
        warn!(
            "archive journal: failed to fsync directory {}: {}",
            dir.display(),
            e
        );
    }
}

/// Atomically write (tmp + fsync + rename + dir fsync) the crash journal.
/// Must succeed before the first rename is allowed to happen.
fn write_archive_journal(root: &Path, journal: &ArchiveJournal) -> Result<PathBuf, String> {
    use std::io::Write as _;
    let root_canon = std::fs::canonicalize(root)
        .map_err(|e| format!("无法解析归档日志根目录 {}: {}", root.display(), e))?;
    let dir = archive_recovery_dir(&root_canon);
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("无法创建归档日志目录 {}: {}", dir.display(), e))?;
    let dir_canon = std::fs::canonicalize(&dir)
        .map_err(|e| format!("无法解析归档日志目录 {}: {}", dir.display(), e))?;
    if !path_is_within(&root_canon, &dir_canon) || paths_equal(&root_canon, &dir_canon) {
        return Err(format!(
            "归档日志目录越出录音根目录：{}",
            dir_canon.display()
        ));
    }
    let final_path = dir_canon.join(archive_journal_file_name(&journal.journal_id)?);
    let tmp_path = dir_canon.join(format!(
        ".archive-{}.json.tmp-{}",
        journal.journal_id,
        std::process::id()
    ));
    let bytes =
        serde_json::to_vec_pretty(journal).map_err(|e| format!("无法序列化归档日志: {}", e))?;
    let write_result = (|| -> io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp_path, &final_path)?;
        sync_directory(&dir_canon)?;
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("写入归档日志失败 {}: {}", final_path.display(), e));
    }
    Ok(final_path)
}

fn remove_archive_journal(root: &Path, journal_id: &str) -> Result<(), String> {
    let root_canon = std::fs::canonicalize(root)
        .map_err(|e| format!("无法解析归档日志根目录 {}: {}", root.display(), e))?;
    let dir = archive_recovery_dir(&root_canon);
    let dir_canon = std::fs::canonicalize(&dir)
        .map_err(|e| format!("无法解析归档日志目录 {}: {}", dir.display(), e))?;
    if !path_is_within(&root_canon, &dir_canon) || paths_equal(&root_canon, &dir_canon) {
        return Err(format!(
            "归档日志目录越出录音根目录：{}",
            dir_canon.display()
        ));
    }
    let path = dir_canon.join(archive_journal_file_name(journal_id)?);
    match std::fs::remove_file(&path) {
        Ok(()) => {
            sync_directory(&dir_canon)
                .map_err(|e| format!("fsync 归档日志目录失败 {}: {}", dir_canon.display(), e))?;
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("无法删除归档日志 {}: {}", path.display(), e)),
    }
}

/// All roots a startup recovery scan should visit: current, default,
/// remembered roots and roots derived from registered DB folder paths.
pub async fn known_archive_roots(pool: &SqlitePool, current_root: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for (candidate, _) in root_candidates(pool, current_root).await {
        if !out.iter().any(|known| paths_equal(known, &candidate)) {
            out.push(candidate);
        }
    }
    out
}

fn journal_entry_file_state(path: &Path) -> Result<bool, String> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("无法检查 {}: {}", path.display(), e)),
    }
}

/// Validate journal paths defensively: a journal is persistent data and must
/// never be able to move arbitrary files.  Returns canonical source/target.
fn validate_journal_entry_paths(entry: &ArchiveJournalEntry) -> Result<(PathBuf, PathBuf), String> {
    if entry.recording_id.trim().is_empty() {
        return Err("journal entry has an empty recording id".to_string());
    }
    let root = PathBuf::from(&entry.root);
    let source = PathBuf::from(&entry.source);
    let target = PathBuf::from(&entry.target);
    validate_registered_folder_path(&root)?;
    validate_registered_folder_path(&source)?;
    validate_registered_folder_path(&target)?;

    let root_canon = std::fs::canonicalize(&root)
        .map_err(|e| format!("无法解析日志中的录音根目录 {}: {}", root.display(), e))?;
    if !valid_archive_root(&root_canon) {
        return Err(format!(
            "日志中的录音根目录不受信任: {}",
            root_canon.display()
        ));
    }
    if root_canon.file_name() == Some(OsStr::new(ARCHIVE_DIR_NAME)) {
        return Err(format!(
            "日志中的录音根目录是归档目录: {}",
            root_canon.display()
        ));
    }
    let source_parent = source
        .parent()
        .ok_or_else(|| format!("日志源路径没有父目录: {}", source.display()))?;
    let source_parent_canon = std::fs::canonicalize(source_parent).map_err(|e| {
        format!(
            "无法解析日志源路径父目录 {}: {}",
            source_parent.display(),
            e
        )
    })?;
    if !paths_equal(&source_parent_canon, &root_canon) {
        return Err(format!(
            "日志源路径不是录音根目录的直接子目录: {}",
            source.display()
        ));
    }
    let source_name = source
        .file_name()
        .ok_or_else(|| format!("日志源路径没有文件名: {}", source.display()))?;
    let source_canon = root_canon.join(source_name);

    let archive_canon = std::fs::canonicalize(root_canon.join(ARCHIVE_DIR_NAME))
        .map_err(|e| format!("无法解析归档目录 {}: {}", root_canon.display(), e))?;
    if !path_is_within(&root_canon, &archive_canon) || paths_equal(&root_canon, &archive_canon) {
        return Err(format!(
            "日志中的归档目录越出录音根目录: {}",
            archive_canon.display()
        ));
    }
    let target_parent = target
        .parent()
        .ok_or_else(|| format!("日志目标路径没有父目录: {}", target.display()))?;
    let target_parent_canon = std::fs::canonicalize(target_parent).map_err(|e| {
        format!(
            "无法解析日志目标路径父目录 {}: {}",
            target_parent.display(),
            e
        )
    })?;
    if !paths_equal(&target_parent_canon, &archive_canon) {
        return Err(format!(
            "日志目标路径不是归档目录的直接子目录: {}",
            target.display()
        ));
    }
    let target_name = target
        .file_name()
        .ok_or_else(|| format!("日志目标路径没有文件名: {}", target.display()))?;
    let target_canon = archive_canon.join(target_name);
    if paths_equal(&source_canon, &target_canon) {
        return Err("日志源路径与目标路径相同".to_string());
    }
    Ok((source_canon, target_canon))
}

async fn recover_one_archive_journal(
    pool: &SqlitePool,
    path: &Path,
    journal: &ArchiveJournal,
    report: &mut ArchiveRecoveryReport,
) {
    let journal_label = journal.journal_id.clone();
    if journal.version != ARCHIVE_JOURNAL_VERSION || journal.entries.is_empty() {
        report
            .hard_failures
            .push(format!("journal {} unsupported or empty", journal_label));
        report.unresolved_journals.push(journal_label);
        return;
    }
    struct EntryState {
        source: PathBuf,
        target: PathBuf,
        source_exists: bool,
        target_exists: bool,
    }
    let mut states: Vec<EntryState> = Vec::with_capacity(journal.entries.len());
    for entry in &journal.entries {
        let (source, target) = match validate_journal_entry_paths(entry) {
            Ok(paths) => paths,
            Err(e) => {
                report
                    .hard_failures
                    .push(format!("journal {}: {}", journal_label, e));
                report.unresolved_journals.push(journal_label);
                return;
            }
        };
        let source_exists = match journal_entry_file_state(&source) {
            Ok(value) => value,
            Err(e) => {
                report
                    .transient_errors
                    .push(format!("journal {}: {}", journal_label, e));
                report.unresolved_journals.push(journal_label);
                return;
            }
        };
        let target_exists = match journal_entry_file_state(&target) {
            Ok(value) => value,
            Err(e) => {
                report
                    .transient_errors
                    .push(format!("journal {}: {}", journal_label, e));
                report.unresolved_journals.push(journal_label);
                return;
            }
        };
        states.push(EntryState {
            source,
            target,
            source_exists,
            target_exists,
        });
    }

    let mut any_recording_row = false;
    for entry in &journal.entries {
        let count: i64 = match sqlx::query_scalar("SELECT COUNT(*) FROM recordings WHERE id = ?")
            .bind(&entry.recording_id)
            .fetch_one(pool)
            .await
        {
            Ok(value) => value,
            Err(e) => {
                report.transient_errors.push(format!(
                    "journal {}: DB check for {} failed: {}",
                    journal_label, entry.recording_id, e
                ));
                report.unresolved_journals.push(journal_label);
                return;
            }
        };
        if count > 0 {
            any_recording_row = true;
        }
    }

    let mut ambiguous = Vec::new();
    for (index, state) in states.iter().enumerate() {
        if state.source_exists == state.target_exists {
            ambiguous.push(format!(
                "entry {} ({}) has source_exists={} target_exists={}",
                index,
                journal.entries[index].recording_id,
                state.source_exists,
                state.target_exists
            ));
        }
    }
    if !ambiguous.is_empty() {
        report.hard_failures.push(format!(
            "journal {} is ambiguous (kept, no DB or file changes): {}",
            journal_label,
            ambiguous.join("; ")
        ));
        report.unresolved_journals.push(journal_label);
        return;
    }

    // Any DB row still present means the delete transaction did not commit:
    // restore moved targets back to their original source paths.  All rows
    // gone means the transaction committed: finish any not-yet-completed
    // move towards the archive and drop the journal.
    let mut rename_failed = Vec::new();
    for state in states.iter().rev() {
        let (from, to) = if any_recording_row {
            if state.source_exists {
                continue;
            }
            (&state.target, &state.source)
        } else {
            if state.target_exists {
                continue;
            }
            (&state.source, &state.target)
        };
        match std::fs::rename(from, to) {
            Ok(()) => {
                sync_directory_best_effort(from.parent().unwrap_or(Path::new(".")));
                sync_directory_best_effort(to.parent().unwrap_or(Path::new(".")));
            }
            Err(e) => rename_failed.push(format!("{} -> {}: {}", from.display(), to.display(), e)),
        }
    }
    if !rename_failed.is_empty() {
        report.transient_errors.push(format!(
            "journal {} recovery rename failed (journal kept): {}",
            journal_label,
            rename_failed.join("; ")
        ));
        report.unresolved_journals.push(journal_label);
        return;
    }
    match std::fs::remove_file(path) {
        Ok(()) => {
            sync_directory_best_effort(path.parent().unwrap_or(Path::new(".")));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            report.transient_errors.push(format!(
                "journal {} recovered but could not be removed {}: {}",
                journal_label,
                path.display(),
                e
            ));
            report.unresolved_journals.push(journal_label);
            return;
        }
    }
    if any_recording_row {
        report.rolled_back_journals.push(journal_label);
    } else {
        report.finalized_journals.push(journal_label);
    }
}

async fn recover_archive_journals_in_root(
    pool: &SqlitePool,
    root: &Path,
    report: &mut ArchiveRecoveryReport,
) {
    let recovery = archive_recovery_dir(root);
    match std::fs::symlink_metadata(&recovery) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
        Ok(_) => {
            report.hard_failures.push(format!(
                "archive recovery path is not a real directory: {}",
                recovery.display()
            ));
            return;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return,
        Err(e) => {
            report.transient_errors.push(format!(
                "cannot access archive recovery dir {}: {}",
                recovery.display(),
                e
            ));
            return;
        }
    }
    let recovery_canon = match std::fs::canonicalize(&recovery) {
        Ok(path) => path,
        Err(e) => {
            report.transient_errors.push(format!(
                "cannot canonicalize archive recovery dir {}: {}",
                recovery.display(),
                e
            ));
            return;
        }
    };
    if !path_is_within(root, &recovery_canon) || paths_equal(root, &recovery_canon) {
        report.hard_failures.push(format!(
            "archive recovery dir escapes recordings root: {}",
            recovery_canon.display()
        ));
        return;
    }
    let mut files: Vec<PathBuf> = match std::fs::read_dir(&recovery_canon) {
        Ok(entries) => entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .map(|name| name.starts_with("archive-") && name.ends_with(".json"))
                    .unwrap_or(false)
            })
            .collect(),
        Err(e) => {
            report.transient_errors.push(format!(
                "cannot read archive recovery dir {}: {}",
                recovery_canon.display(),
                e
            ));
            return;
        }
    };
    files.sort();
    for path in files {
        report.journals_seen += 1;
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(e) => {
                report.transient_errors.push(format!(
                    "cannot read archive journal {}: {}",
                    path.display(),
                    e
                ));
                report.unresolved_journals.push(path.display().to_string());
                continue;
            }
        };
        let journal: ArchiveJournal = match serde_json::from_str(&raw) {
            Ok(journal) => journal,
            Err(e) => {
                report.hard_failures.push(format!(
                    "cannot parse archive journal {}: {}",
                    path.display(),
                    e
                ));
                report.unresolved_journals.push(path.display().to_string());
                continue;
            }
        };
        recover_one_archive_journal(pool, &path, &journal, report).await;
    }
}

/// Startup replay for all archive crash journals.
///
/// For each journal: if ANY recording row still exists (DELETE transaction did
/// not commit) moved targets are restored to their original source paths;
/// if all recording rows are gone (transaction committed) remaining source
/// folders are moved to their archived target and the journal is removed.
/// Ambiguous states (both/neither source and target present) keep the journal
/// and never delete DB rows.  This must run after DB ready and before orphan
/// recording recovery, otherwise a rolled-back completed folder might be
/// re-imported.
pub async fn recover_archive_journals(
    pool: &SqlitePool,
    roots: &[PathBuf],
) -> ArchiveRecoveryReport {
    let mut report = ArchiveRecoveryReport::default();
    let mut visited: Vec<PathBuf> = Vec::new();
    for root in roots {
        let root_canon = match std::fs::canonicalize(root) {
            Ok(path) => path,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                report.transient_errors.push(format!(
                    "cannot canonicalize archive root {}: {}",
                    root.display(),
                    e
                ));
                continue;
            }
        };
        if visited.iter().any(|known| paths_equal(known, &root_canon)) {
            continue;
        }
        visited.push(root_canon.clone());
        if !valid_archive_root(&root_canon) {
            continue;
        }
        recover_archive_journals_in_root(pool, &root_canon, &mut report).await;
    }
    report
}

/// Startup wrapper used by the lifecycle hook.  Returns an empty report (no
/// DB writes, no file changes) if AppState/DB is not ready yet; the next
/// start will replay journals again.
pub async fn recover_archive_journals_for_app<R: Runtime>(
    app: &AppHandle<R>,
) -> ArchiveRecoveryReport {
    let base = crate::audio::recording_preferences::resolved_recordings_folder(app).await;
    let Some(state) = app.try_state::<crate::state::AppState>() else {
        let mut report = ArchiveRecoveryReport::default();
        report
            .transient_errors
            .push("archive journal recovery skipped: AppState not ready".to_string());
        return report;
    };
    let pool = state.db_manager.pool();
    let roots = known_archive_roots(pool, &base).await;
    recover_archive_journals(pool, &roots).await
}

/// Resolve the recordings root the *registered* folder belonged to.
///
/// The current configured root alone is not enough after the user changes the
/// save directory (A -> B).  We try the current root, the default root, roots
/// remembered from earlier successful archives, and finally roots derived from
/// rows already registered in the recordings table.  A derived root is only
/// accepted when the folder is its direct canonical child and looks like an
/// app meeting folder.  The canonical boundary check then stays exactly as
/// strict as before.
pub async fn resolve_archive_root(
    pool: &SqlitePool,
    current_root: &Path,
    folder: &Path,
    fs: &dyn ArchiveFs,
) -> Result<PathBuf, String> {
    validate_registered_folder_path(folder)?;
    let canon_folder = fs
        .canonicalize(folder)
        .map_err(|e| format!("无法解析录音目录 {}: {}", folder.display(), e))?;
    let evidence = folder_has_app_artifacts(&canon_folder);

    for (candidate, derived) in root_candidates(pool, current_root).await {
        let Ok(canon_root) = fs.canonicalize(&candidate) else {
            continue;
        };
        match fs.symlink_metadata(&canon_root) {
            Ok(meta) if meta.is_dir() => {}
            _ => continue,
        }
        if !valid_archive_root(&canon_root) {
            continue;
        }
        if canon_root.file_name() == Some(OsStr::new(ARCHIVE_DIR_NAME)) {
            continue;
        }
        let Some(parent) = canon_folder.parent() else {
            continue;
        };
        // Component-wise boundary: the folder must be a DIRECT child of the
        // canonical root.  This catches symlink escapes and `..` traversal.
        if !paths_equal(parent, &canon_root) {
            continue;
        }
        if derived && !evidence {
            continue;
        }
        return Ok(canon_root);
    }

    Err(format!(
        "录音目录不受信任：不在已登记的录音根目录内（当前目录 {}）：{}",
        current_root.display(),
        folder.display()
    ))
}

/// Resolve the historical recordings root when the registered child folder is
/// absent.  This is deliberately separate from `resolve_archive_root`:
///
/// - the parent/root must be reachable and a directory (metadata readable);
/// - the parent must canonicalize to a known/reachable root candidate;
/// - only then is the absent direct child treated as an *explicit missing
///   folder* whose stale DB row may be removed.
///
/// If the root (or any ancestor) is missing, unmounted, moved or unreadable,
/// this returns Err so the DB row and every related record are kept.  This is
/// the P1-3 offline-old-root fix: `NotFound` for the child path alone cannot
/// tell "child deleted" apart from "the whole old drive is gone".
async fn resolve_missing_child_root(
    pool: &SqlitePool,
    current_root: &Path,
    folder: &Path,
    fs: &dyn ArchiveFs,
) -> Result<PathBuf, String> {
    let Some(parent) = folder.parent() else {
        return Err(format!("录音目录没有父目录：{}", folder.display()));
    };
    let parent_meta = match fs.symlink_metadata(parent) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(format!(
                "录音根目录或上级目录不可用（可能已离线或被移动），记录未删除：{}: {}",
                parent.display(),
                e
            ))
        }
        Err(e) => {
            return Err(format!(
                "无法访问录音根目录，记录未删除：{}: {}",
                parent.display(),
                e
            ))
        }
    };
    if !parent_meta.is_dir() && !parent_meta.file_type().is_symlink() {
        return Err(format!("录音根目录不是目录：{}", parent.display()));
    }
    let canon_parent = fs.canonicalize(parent).map_err(|e| {
        format!(
            "无法解析录音根目录，记录未删除：{}: {}",
            parent.display(),
            e
        )
    })?;
    match fs.symlink_metadata(&canon_parent) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(format!("录音根目录不是目录：{}", canon_parent.display())),
        Err(e) => {
            return Err(format!(
                "无法访问录音根目录，记录未删除：{}: {}",
                canon_parent.display(),
                e
            ))
        }
    }

    for (candidate, _derived) in root_candidates(pool, current_root).await {
        let Ok(canon_root) = fs.canonicalize(&candidate) else {
            continue;
        };
        if !paths_equal(&canon_root, &canon_parent) {
            continue;
        }
        if !valid_archive_root(&canon_root) {
            continue;
        }
        if canon_root.file_name() == Some(OsStr::new(ARCHIVE_DIR_NAME)) {
            continue;
        }
        return Ok(canon_root);
    }
    Err(format!(
        "录音目录不受信任：上级目录不是已登记的录音根目录（当前目录 {}）：{}",
        current_root.display(),
        parent.display()
    ))
}

fn sanitize_file_component(raw: &str) -> String {
    let mut out: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() {
        out.push_str("recording");
    }
    if out.len() > 80 {
        out.truncate(80);
    }
    out
}

fn choose_archive_destination(
    fs: &dyn ArchiveFs,
    canon_archive: &Path,
    canon_folder: &Path,
    recording_id: &str,
    now_timestamp: i64,
) -> Result<PathBuf, String> {
    let name = canon_folder
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| format!("无法确定录音目录名称：{}", canon_folder.display()))?;
    let id = sanitize_file_component(recording_id);
    let candidates = [
        name.to_string(),
        format!("{}-{}", name, id),
        format!("{}-{}-{}", name, id, now_timestamp),
    ];
    for candidate in candidates {
        let dest = canon_archive.join(&candidate);
        match fs.symlink_metadata(&dest) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(dest),
            Err(e) => return Err(format!("无法检查归档目标 {}: {}", dest.display(), e)),
            Ok(_) => continue,
        }
    }
    Err(format!(
        "归档目标已存在，拒绝覆盖：{}",
        canon_archive.join(name).display()
    ))
}

/// An archive claim guard (implemented by
/// `retranscription_queue::ArchiveClaim`).  Holding a claim keeps the queue's
/// enqueue/confirm/retry path from starting work for these recording ids
/// while the archive rename + DB transaction is in flight.
pub trait ArchiveClaimToken: Sync {
    fn covers(&self, recording_id: &str) -> bool;
}

impl ArchiveClaimToken for crate::audio::retranscription_queue::ArchiveClaim {
    fn covers(&self, recording_id: &str) -> bool {
        self.contains(recording_id)
    }
}

/// Roll back already-performed archive renames.  The crash journal stays in
/// place whenever a rename back fails so startup replay can finish the
/// rollback; DB rows/paths are never compensated while a journal is pending.
fn rollback_after_archive_failure(
    fs: &dyn ArchiveFs,
    done: &[ArchivedFolder],
    reason: String,
    journal: Option<&ActiveArchiveJournal>,
) -> String {
    let mut rollback_failures: Vec<String> = Vec::new();
    for entry in done.iter().rev() {
        match fs.rename(Path::new(&entry.archived), Path::new(&entry.source)) {
            Ok(()) => info!("回滚归档成功：{} -> {}", entry.archived, entry.source),
            Err(e) => {
                warn!(
                    "回滚归档失败：{} -> {}: {}（归档日志保留，等待启动重放）",
                    entry.archived, entry.source, e
                );
                rollback_failures.push(format!(
                    "{} -> {} 回滚失败: {}",
                    entry.archived, entry.source, e
                ));
            }
        }
    }
    if rollback_failures.is_empty() {
        if let Some(active) = journal {
            if let Err(e) = remove_archive_journal(&active.root, &active.journal.journal_id) {
                warn!(
                    "归档已回滚但未能删除归档日志 {}: {}",
                    active.journal.journal_id, e
                );
                return format!(
                    "{}；已回滚已归档的源录音，源工程仍完整保留；但归档日志删除失败，启动时将再次校验: {}",
                    reason, e
                );
            }
        }
        if done.is_empty() {
            format!("{}；未移动任何源录音", reason)
        } else {
            format!("{}；已回滚已归档的源录音，源工程仍完整保留", reason)
        }
    } else {
        let journal_hint = journal
            .map(|active| {
                archive_recovery_dir(&active.root)
                    .join(format!("archive-{}.json", active.journal.journal_id))
                    .display()
                    .to_string()
            })
            .unwrap_or_else(|| "未写入".to_string());
        format!(
            "{}；部分源录音已归档且回滚失败：{}（归档日志保留：{}，下次启动将自动回滚）",
            reason,
            rollback_failures.join("; "),
            journal_hint
        )
    }
}

async fn delete_recording_rows(pool: &SqlitePool, ids: &[String]) -> Result<(), String> {
    let mut conn = pool
        .acquire()
        .await
        .map_err(|e| format!("数据库连接失败: {}", e))?;
    let mut tx = sqlx::Connection::begin(&mut *conn)
        .await
        .map_err(|e| format!("无法开始删除事务: {}", e))?;
    for id in ids {
        let result = sqlx::query("DELETE FROM recordings WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("删除录音 {} 失败: {}", id, e))?;
        if result.rows_affected() != 1 {
            return Err(format!("录音记录不存在或已被删除: {}", id));
        }
    }
    tx.commit()
        .await
        .map_err(|e| format!("提交删除事务失败: {}", e))
}

/// Move source folders into their archives and delete the matching DB rows.
///
/// A replayable journal is fsynced before the first rename.  All renames
/// happen before the single DB transaction.  If anything fails before the
/// commit, the renames are undone and the journal is removed; if an undo
/// rename itself fails, the journal is kept for startup replay (DB paths are
/// left untouched so replay can restore the sources).
pub async fn archive_and_delete_recordings(
    pool: &SqlitePool,
    current_root: &Path,
    recording_ids: &[String],
    fs: &dyn ArchiveFs,
    claim: &dyn ArchiveClaimToken,
) -> Result<ArchiveDeleteOutcome, String> {
    archive_and_delete_recordings_inner(
        pool,
        current_root,
        recording_ids,
        fs,
        claim,
        "delete",
        None,
    )
    .await
}

/// Same as [`archive_and_delete_recordings`] but records a caller-provided
/// operation label in the crash journal (e.g. `merge_delete_sources`).
pub async fn archive_and_delete_recordings_with_operation(
    pool: &SqlitePool,
    current_root: &Path,
    recording_ids: &[String],
    fs: &dyn ArchiveFs,
    claim: &dyn ArchiveClaimToken,
    operation: &str,
) -> Result<ArchiveDeleteOutcome, String> {
    archive_and_delete_recordings_inner(
        pool,
        current_root,
        recording_ids,
        fs,
        claim,
        operation,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn archive_and_delete_recordings_inner(
    pool: &SqlitePool,
    current_root: &Path,
    recording_ids: &[String],
    fs: &dyn ArchiveFs,
    claim: &dyn ArchiveClaimToken,
    operation: &str,
    crash_hook: Option<&(dyn Fn(ArchiveCrashPoint) + Sync)>,
) -> Result<ArchiveDeleteOutcome, String> {
    let mut ids: Vec<String> = Vec::new();
    for id in recording_ids {
        if !ids.contains(id) {
            ids.push(id.clone());
        }
    }
    if ids.is_empty() {
        return Ok(ArchiveDeleteOutcome::default());
    }
    for id in &ids {
        if !claim.covers(id) {
            return Err(format!("录音未被归档占用声明覆盖，未归档也未删除：{}", id));
        }
    }

    // Always re-read the folder path from the database.  The caller only
    // supplies a recording id; it can never supply a path whose parent we
    // would trust.
    let mut rows: Vec<(String, Option<String>)> = Vec::new();
    for id in &ids {
        let row: Option<(Option<String>,)> =
            sqlx::query_as("SELECT folder_path FROM recordings WHERE id = ?")
                .bind(id)
                .fetch_optional(pool)
                .await
                .map_err(|e| format!("读取录音 {} 失败: {}", id, e))?;
        let Some((folder,)) = row else {
            return Err(format!("Recording not found: {}", id));
        };
        // Reject isolated recordings/folders by registered DB path before any
        // directory creation, journal write, rename or DB change. This covers
        // folder-only isolation (where claim-by-id alone cannot see the path)
        // and both direct delete and merge source deletion.
        if crate::audio::retranscription_queue::is_recording_isolated(id, folder.as_deref()) {
            return Err(format!("recording_isolated:{id}"));
        }
        rows.push((id.clone(), folder));
    }

    struct Plan {
        recording_id: String,
        source: PathBuf,
        root: PathBuf,
        archived: PathBuf,
    }

    let mut plans: Vec<Plan> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    let mut missing_roots: Vec<PathBuf> = Vec::new();
    for (id, folder) in &rows {
        let Some(folder) = folder.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let folder_path = PathBuf::from(folder);
        validate_registered_folder_path(&folder_path)
            .map_err(|e| format!("拒绝归档录音 {}：{}", id, e))?;
        match fs.symlink_metadata(&folder_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "录音目录是符号链接，拒绝归档：{}",
                        folder_path.display()
                    ));
                }
                if !meta.is_dir() {
                    return Err(format!(
                        "录音路径不是目录，记录未删除：{}",
                        folder_path.display()
                    ));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // The child is absent.  This is only an allowed explicit
                // missing-folder cleanup when its parent root is reachable
                // and trusted; an offline/unmounted/moved old root returns
                // Err here and keeps the DB row (and the whole batch stays
                // untouched because no rename happened yet).
                let root = resolve_missing_child_root(pool, current_root, &folder_path, fs)
                    .await
                    .map_err(|error| format!("{}（录音 {}）", error, id))?;
                missing_roots.push(root);
                missing.push(id.clone());
                continue;
            }
            Err(e) => {
                return Err(format!(
                    "无法访问录音目录，记录未删除 {}: {}",
                    folder_path.display(),
                    e
                ))
            }
        }

        let root = resolve_archive_root(pool, current_root, &folder_path, fs).await?;
        let canon_folder = fs
            .canonicalize(&folder_path)
            .map_err(|e| format!("无法解析录音目录 {}: {}", folder_path.display(), e))?;
        if crate::audio::retranscription_queue::is_recording_isolated(
            id,
            Some(&canon_folder.to_string_lossy()),
        ) {
            return Err(format!("recording_isolated:{id}"));
        }
        let Some(parent) = canon_folder.parent() else {
            return Err(format!("录音目录没有父目录: {}", canon_folder.display()));
        };
        if !paths_equal(parent, &root) {
            return Err(format!(
                "录音目录越出受信任的录音根目录，记录未删除：{}",
                canon_folder.display()
            ));
        }

        let archive_dir = root.join(ARCHIVE_DIR_NAME);
        fs.create_dir_all(&archive_dir)
            .map_err(|e| format!("无法创建归档目录 {}: {}", archive_dir.display(), e))?;
        let canon_archive = fs
            .canonicalize(&archive_dir)
            .map_err(|e| format!("无法解析归档目录 {}: {}", archive_dir.display(), e))?;
        // `.archive` itself could be a symlink to an outside directory.  The
        // source boundary check would still pass, so verify the destination
        // directory separately.
        if !path_is_within(&root, &canon_archive) || paths_equal(&root, &canon_archive) {
            return Err(format!(
                "归档目录越出受信任的录音根目录，拒绝归档：{}",
                canon_archive.display()
            ));
        }
        if path_is_within(&canon_archive, &canon_folder) {
            return Err(format!(
                "录音目录已经位于归档目录内，拒绝再次归档：{}",
                canon_folder.display()
            ));
        }
        let dest = choose_archive_destination(
            fs,
            &canon_archive,
            &canon_folder,
            id,
            chrono::Utc::now().timestamp(),
        )?;
        plans.push(Plan {
            recording_id: id.clone(),
            source: canon_folder,
            root,
            archived: dest,
        });
    }

    // Persist every involved historical root BEFORE the first mutation so a
    // crash after the DB rows are gone can still discover the journal.
    let mut involved_roots: Vec<PathBuf> = plans.iter().map(|plan| plan.root.clone()).collect();
    involved_roots.extend(missing_roots);
    remember_trusted_roots(pool, &involved_roots).await?;

    // Crash-replay journal: atomic+fsynced BEFORE the first rename.
    let mut active_journal: Option<ActiveArchiveJournal> = None;
    if !plans.is_empty() {
        let primary_root = plans[0].root.clone();
        let entries = plans
            .iter()
            .map(|plan| ArchiveJournalEntry {
                recording_id: plan.recording_id.clone(),
                source: plan.source.to_string_lossy().to_string(),
                target: plan.archived.to_string_lossy().to_string(),
                root: plan.root.to_string_lossy().to_string(),
                state: ARCHIVE_JOURNAL_ENTRY_PENDING.to_string(),
            })
            .collect();
        let journal = ArchiveJournal::new(operation, entries);
        write_archive_journal(&primary_root, &journal)?;
        active_journal = Some(ActiveArchiveJournal {
            root: primary_root,
            journal,
        });
    }

    let mut done: Vec<ArchivedFolder> = Vec::new();
    let mut failure: Option<String> = None;
    for (index, plan) in plans.iter().enumerate() {
        // Re-check isolation synchronously right before moving each folder; on
        // failure the normal rollback path below restores any earlier renames.
        if crate::audio::retranscription_queue::is_recording_isolated(
            &plan.recording_id,
            Some(&plan.source.to_string_lossy()),
        ) {
            failure = Some(format!("recording_isolated:{}", plan.recording_id));
            break;
        }
        // Re-check right before the rename: the folder must still be a real
        // directory, not a symlink swapped in after planning.
        match fs.symlink_metadata(&plan.source) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
            Ok(_) => {
                failure = Some(format!(
                    "录音目录在归档前发生变化，已中止：{}",
                    plan.source.display()
                ));
                break;
            }
            Err(e) => {
                failure = Some(format!(
                    "录音目录在归档前无法访问：{}: {}",
                    plan.source.display(),
                    e
                ));
                break;
            }
        }
        match fs.rename(&plan.source, &plan.archived) {
            Ok(()) => {
                info!(
                    "📦 录音目录已归档: {} -> {}",
                    plan.source.display(),
                    plan.archived.display()
                );
                done.push(ArchivedFolder {
                    recording_id: plan.recording_id.clone(),
                    source: plan.source.to_string_lossy().to_string(),
                    archived: plan.archived.to_string_lossy().to_string(),
                    root: plan.root.to_string_lossy().to_string(),
                });
                if let Some(active) = active_journal.as_mut() {
                    if let Some(entry) = active.journal.entries.get_mut(index) {
                        entry.state = ARCHIVE_JOURNAL_ENTRY_MOVED.to_string();
                    }
                    active.journal.touch();
                    if let Err(e) = write_archive_journal(&active.root, &active.journal) {
                        failure = Some(format!(
                            "更新归档日志失败（{}）: {}",
                            plan.archived.display(),
                            e
                        ));
                        break;
                    }
                }
                if let Some(hook) = crash_hook {
                    hook(ArchiveCrashPoint::AfterMove(index));
                }
            }
            Err(e) => {
                failure = Some(format!(
                    "归档录音目录失败：{} -> {}: {}",
                    plan.source.display(),
                    plan.archived.display(),
                    e
                ));
                break;
            }
        }
    }

    if let Some(reason) = failure {
        return Err(rollback_after_archive_failure(
            fs,
            &done,
            reason,
            active_journal.as_ref(),
        ));
    }

    if let Some(active) = active_journal.as_mut() {
        active.journal.phase = ARCHIVE_JOURNAL_PHASE_DB_DELETE.to_string();
        active.journal.touch();
        if let Err(e) = write_archive_journal(&active.root, &active.journal) {
            return Err(rollback_after_archive_failure(
                fs,
                &done,
                format!("更新归档日志阶段失败: {}", e),
                active_journal.as_ref(),
            ));
        }
    }
    if let Some(hook) = crash_hook {
        hook(ArchiveCrashPoint::BeforeDbDelete);
    }

    if let Err(e) = delete_recording_rows(pool, &ids).await {
        return Err(rollback_after_archive_failure(
            fs,
            &done,
            format!("删除录音数据库记录失败：{}", e),
            active_journal.as_ref(),
        ));
    }

    if let Some(hook) = crash_hook {
        hook(ArchiveCrashPoint::AfterDbDelete);
    }

    if let Some(active) = active_journal.as_ref() {
        if let Err(e) = remove_archive_journal(&active.root, &active.journal.journal_id) {
            warn!(
                "录音记录已删除但归档日志暂未删除（下次启动将完成清理）: {}",
                e
            );
        }
    }

    Ok(ArchiveDeleteOutcome {
        archived: done,
        deleted_recording_ids: ids,
        missing_folder_ids: missing,
    })
}

/// Single-recording convenience wrapper used by `api_delete_recording`.
pub async fn delete_recording_safely(
    pool: &SqlitePool,
    current_root: &Path,
    recording_id: &str,
    fs: &dyn ArchiveFs,
    claim: &dyn ArchiveClaimToken,
) -> Result<ArchiveDeleteOutcome, String> {
    let ids = [recording_id.to_string()];
    archive_and_delete_recordings(pool, current_root, &ids, fs, claim).await
}

/// Production entry point for the delete command: atomically claims the
/// recording under the queue lock, then runs the journaled archive+delete flow
/// while the guard is held.  Failures propagate their real reason/code
/// (`recording_isolated:*`, `recording_busy:*`, `recording_claimed:*`,
/// `queue_not_ready:*`, or the concrete archive/DB error) instead of wrapping
/// every failure as "recording in use by transcription queue".
pub async fn delete_recording_with_queue_claim(
    pool: &SqlitePool,
    current_root: &Path,
    recording_id: &str,
    fs: &dyn ArchiveFs,
) -> Result<ArchiveDeleteOutcome, String> {
    let ids = [recording_id.to_string()];
    let claim = crate::audio::retranscription_queue::try_claim_recordings_for_archive(&ids)?;
    delete_recording_safely(pool, current_root, recording_id, fs, &claim).await
}

/// Delete a merge folder that was created by this merge attempt and never got
/// a committed DB row.  This is the only recursive delete in the merge path:
/// it only accepts a `Rec_*` folder that is a direct child of `base_folder`,
/// with no symlink components.  Source folders are handled exclusively by
/// `archive_and_delete_recordings` (never removed).
pub fn discard_uncommitted_meeting_folder(base_folder: &Path, folder: &Path) -> Result<(), String> {
    let base = std::fs::canonicalize(base_folder)
        .map_err(|e| format!("无法解析录音根目录 {}: {}", base_folder.display(), e))?;
    let target = std::fs::canonicalize(folder)
        .map_err(|e| format!("无法解析待清理的合并目录 {}: {}", folder.display(), e))?;
    if target == base {
        return Err("refuse to remove the recordings root".to_string());
    }
    if target
        .parent()
        .map(|p| !paths_equal(p, &base))
        .unwrap_or(true)
    {
        return Err(format!(
            "refuse to remove a folder that is not a direct child of the recordings root: {}",
            target.display()
        ));
    }
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "merge folder has no name".to_string())?;
    let prefix = format!("{}_", crate::audio::audio_processing::MEETING_FOLDER_PREFIX);
    if !name.starts_with(&prefix) {
        return Err(format!(
            "refuse to remove a non-merge folder: {}",
            target.display()
        ));
    }
    match std::fs::symlink_metadata(&target) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
        _ => {
            return Err(format!(
                "merge folder is not a real directory: {}",
                target.display()
            ))
        }
    }
    std::fs::remove_dir_all(&target)
        .map_err(|e| format!("无法清理未完成的合并目录 {}: {}", target.display(), e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use futures_util::FutureExt as _;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    struct AllowAllClaim;

    impl ArchiveClaimToken for AllowAllClaim {
        fn covers(&self, _recording_id: &str) -> bool {
            true
        }
    }

    struct DenyAllClaim;

    impl ArchiveClaimToken for DenyAllClaim {
        fn covers(&self, _recording_id: &str) -> bool {
            false
        }
    }

    async fn test_pool(dir: &Path) -> SqlitePool {
        let options = SqliteConnectOptions::new()
            .filename(dir.join("test.sqlite"))
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("connect test db");
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .expect("run migrations");
        pool
    }

    async fn insert_recording(pool: &SqlitePool, id: &str, folder: &Path) {
        let now = Utc::now();
        sqlx::query(
            "INSERT INTO recordings
             (id, title, created_at, updated_at, duration_ms, audio_path, folder_path, source, status)
             VALUES (?, ?, ?, ?, 1000, NULL, ?, 'realtime', 'completed')",
        )
        .bind(id)
        .bind(format!("title-{id}"))
        .bind(now)
        .bind(now)
        .bind(folder.to_string_lossy().to_string())
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO transcript_segments (id, recording_id, text, start_ms, end_ms, speaker, source, created_at)
             VALUES (?, ?, 'segment text', 0, 1000, '1', 'realtime', ?)",
        )
        .bind(format!("{id}-seg"))
        .bind(id)
        .bind(now)
        .execute(pool)
        .await
        .unwrap();
    }

    fn make_app_folder(root: &Path, name: &str) -> PathBuf {
        let folder = root.join(name);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("audio.mp4"), b"synthetic audio").unwrap();
        std::fs::write(
            folder.join("metadata.json"),
            br#"{"version":"1.0","audio_file":"audio.mp4","status":"completed"}"#,
        )
        .unwrap();
        std::fs::write(
            folder.join("transcripts.json"),
            br#"{"version":"1.0","total_segments":0,"segments":[]}"#,
        )
        .unwrap();
        // Unique source-only artifacts that must survive archival (P1-2 report).
        std::fs::write(folder.join("speakers.json"), br#"{"1":"Alice"}"#).unwrap();
        std::fs::write(folder.join("summary.md"), b"unique summary").unwrap();
        folder
    }

    async fn delete_one(
        pool: &SqlitePool,
        root: &Path,
        id: &str,
        fs: &dyn ArchiveFs,
    ) -> Result<ArchiveDeleteOutcome, String> {
        archive_and_delete_recordings(pool, root, &[id.to_string()], fs, &AllowAllClaim).await
    }

    async fn folder_path(pool: &SqlitePool, id: &str) -> Option<String> {
        sqlx::query_scalar::<_, Option<String>>("SELECT folder_path FROM recordings WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await
            .unwrap()
            .flatten()
    }

    async fn recording_count(pool: &SqlitePool, id: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM recordings WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn segment_count(pool: &SqlitePool, id: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM transcript_segments WHERE recording_id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    fn journal_files(root: &Path) -> Vec<PathBuf> {
        let dir = root
            .canonicalize()
            .unwrap()
            .join(".archive")
            .join(".recovery");
        match std::fs::read_dir(&dir) {
            Ok(entries) => entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .map(|name| name.starts_with("archive-") && name.ends_with(".json"))
                        .unwrap_or(false)
                })
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    async fn crash_archive(
        pool: &SqlitePool,
        root: &Path,
        ids: &[String],
        hook: &(dyn Fn(ArchiveCrashPoint) + Sync),
    ) -> bool {
        let future = archive_and_delete_recordings_inner(
            pool,
            root,
            ids,
            &RealArchiveFs,
            &AllowAllClaim,
            "delete",
            Some(hook),
        );
        std::panic::AssertUnwindSafe(future)
            .catch_unwind()
            .await
            .is_err()
    }

    struct ScriptedFs {
        fail_calls: Vec<usize>,
        calls: AtomicUsize,
        fail_marker: Mutex<()>,
    }

    impl ScriptedFs {
        fn new(fail_calls: &[usize]) -> Self {
            Self {
                fail_calls: fail_calls.to_vec(),
                calls: AtomicUsize::new(0),
                fail_marker: Mutex::new(()),
            }
        }
    }

    impl ArchiveFs for ScriptedFs {
        fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
            RealArchiveFs.canonicalize(path)
        }
        fn symlink_metadata(&self, path: &Path) -> io::Result<Metadata> {
            RealArchiveFs.symlink_metadata(path)
        }
        fn create_dir_all(&self, path: &Path) -> io::Result<()> {
            RealArchiveFs.create_dir_all(path)
        }
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            let _guard = self.fail_marker.lock().unwrap();
            let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if self.fail_calls.contains(&call) {
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    format!("injected rename failure #{call}"),
                ));
            }
            RealArchiveFs.rename(from, to)
        }
        fn write_file(&self, path: &Path, contents: &[u8]) -> io::Result<()> {
            RealArchiveFs.write_file(path, contents)
        }
    }

    // ── pure path semantics (Windows rules testable on macOS) ──────────────

    #[test]
    fn windows_path_semantics_reject_traversal_ads_and_device_names() {
        assert!(validate_windows_path_syntax(r"C:\Users\me\Recordings\Rec_2026").is_ok());
        assert!(validate_windows_path_syntax(r"\\?\C:\Users\me\Recordings\Rec_2026").is_ok());
        assert!(validate_windows_path_syntax(r"\\server\share\Recordings\Rec_1").is_ok());
        for bad in [
            r"C:\Recordings\..\Windows",
            r"C:\Recordings\Rec:secret",
            r"C:\Recordings\CON",
            r"C:\Recordings\nul.txt",
            r"C:\Recordings\Rec.",
            r"C:\Recordings\Rec ",
            r"Recordings\Rec_1",
            r"C:Recordings\Rec_1",
            r"C:\",
            r"\\server\share",
            r"\\?\Volume{123}\Recordings",
        ] {
            assert!(
                validate_windows_path_syntax(bad).is_err(),
                "Windows path should be rejected: {bad}"
            );
        }
    }

    #[test]
    fn windows_path_boundary_is_case_insensitive_and_component_wise() {
        assert!(windows_path_is_within(
            r"C:\Recordings",
            r"c:\recordings\Rec_1"
        ));
        assert!(windows_path_is_within(
            r"\\?\C:\Recordings",
            r"C:\Recordings\Rec_1"
        ));
        assert!(windows_path_is_within(
            r"\\server\share\Recordings",
            r"\\SERVER\Share\Recordings\Rec_1"
        ));
        assert!(!windows_path_is_within(
            r"C:\Recordings",
            r"C:\Recordings2\Rec_1"
        ));
        assert!(!windows_path_is_within(
            r"C:\Recordings\Rec_1",
            r"C:\Recordings"
        ));
        assert!(windows_path_is_within(r"C:\Recordings", r"C:\Recordings"));
    }

    #[test]
    fn registered_folder_path_rejects_relative_and_parent_traversal() {
        assert!(validate_registered_folder_path(Path::new("/tmp/root/Rec_1")).is_ok());
        assert!(validate_registered_folder_path(Path::new("root/Rec_1")).is_err());
        assert!(validate_registered_folder_path(Path::new("/tmp/root/../outside")).is_err());
        assert!(validate_registered_folder_path(Path::new("/")).is_err());
    }

    // ── production-flow tests with temp SQLite + temp dirs ──────────────────

    #[tokio::test]
    async fn delete_uses_historical_root_after_save_directory_changed() {
        let tmp = tempfile::tempdir().unwrap();
        let root_a = tmp.path().join("A");
        let root_b = tmp.path().join("B");
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        let pool = test_pool(tmp.path()).await;
        let folder = make_app_folder(&root_a, "Rec_old");
        insert_recording(&pool, "rec-a", &folder).await;

        // The configured root is now B; the recording was registered in A.
        let outcome = delete_one(&pool, &root_b, "rec-a", &RealArchiveFs)
            .await
            .expect("historical root should resolve");

        let archived = PathBuf::from(&outcome.archived[0].archived);
        assert!(archived.starts_with(root_a.canonicalize().unwrap().join(".archive")));
        assert!(archived.join("speakers.json").exists());
        assert!(archived.join("summary.md").exists());
        assert!(!folder.exists());
        assert!(!root_b.join(".archive").exists());
        assert_eq!(recording_count(&pool, "rec-a").await, 0);
        assert_eq!(segment_count(&pool, "rec-a").await, 0);
    }

    #[tokio::test]
    async fn delete_with_current_root_archives_and_cascades() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("recordings");
        std::fs::create_dir_all(&root).unwrap();
        let pool = test_pool(tmp.path()).await;
        let folder = make_app_folder(&root, "Rec_now");
        insert_recording(&pool, "rec-now", &folder).await;

        let outcome = delete_one(&pool, &root, "rec-now", &RealArchiveFs)
            .await
            .expect("current root delete succeeds");
        let archived = PathBuf::from(&outcome.archived[0].archived);
        assert!(archived.starts_with(root.canonicalize().unwrap().join(".archive")));
        assert!(archived.join("audio.mp4").exists());
        assert_eq!(recording_count(&pool, "rec-now").await, 0);
        assert_eq!(segment_count(&pool, "rec-now").await, 0);
    }

    #[tokio::test]
    async fn db_delete_failure_rolls_back_archive_and_retry_succeeds() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("recordings");
        std::fs::create_dir_all(&root).unwrap();
        let pool = test_pool(tmp.path()).await;
        let folder = make_app_folder(&root, "Rec_retry");
        insert_recording(&pool, "rec-retry", &folder).await;

        sqlx::query(
            "CREATE TRIGGER block_delete BEFORE DELETE ON recordings
             WHEN OLD.id = 'rec-retry'
             BEGIN SELECT RAISE(ABORT, 'injected db delete failure'); END",
        )
        .execute(&pool)
        .await
        .unwrap();

        let err = delete_one(&pool, &root, "rec-retry", &RealArchiveFs)
            .await
            .expect_err("DB delete failure must fail the operation");
        assert!(err.contains("回滚"), "unexpected error: {err}");
        // Source kept in place, DB row kept, archive target not left behind.
        assert!(folder.join("audio.mp4").exists());
        assert_eq!(
            folder_path(&pool, "rec-retry").await.as_deref(),
            Some(folder.to_string_lossy().as_ref())
        );
        assert_eq!(recording_count(&pool, "rec-retry").await, 1);
        assert_eq!(segment_count(&pool, "rec-retry").await, 1);
        assert!(!root.join(".archive").join("Rec_retry").exists());
        assert!(!root.join(".archive").join("Rec_retry-rec-retry").exists());

        sqlx::query("DROP TRIGGER block_delete")
            .execute(&pool)
            .await
            .unwrap();
        let outcome = delete_one(&pool, &root, "rec-retry", &RealArchiveFs)
            .await
            .expect("retry should succeed after DB failure is gone");
        assert!(PathBuf::from(&outcome.archived[0].archived).exists());
        assert_eq!(recording_count(&pool, "rec-retry").await, 0);
    }

    #[tokio::test]
    async fn duplicate_archive_names_get_suffixes_without_overwriting() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("recordings");
        std::fs::create_dir_all(&root).unwrap();
        let pool = test_pool(tmp.path()).await;
        let folder = make_app_folder(&root, "Rec_same");
        insert_recording(&pool, "rec-1", &folder).await;

        let archive = root.canonicalize().unwrap().join(".archive");
        std::fs::create_dir_all(archive.join("Rec_same")).unwrap();
        std::fs::write(archive.join("Rec_same").join("old.txt"), b"old archive").unwrap();
        std::fs::create_dir_all(archive.join("Rec_same-rec-1")).unwrap();
        std::fs::write(
            archive.join("Rec_same-rec-1").join("old2.txt"),
            b"older archive",
        )
        .unwrap();

        let outcome = delete_one(&pool, &root, "rec-1", &RealArchiveFs)
            .await
            .expect("archive should find a third, timestamped name");
        let archived = PathBuf::from(&outcome.archived[0].archived);
        assert!(archived.starts_with(&archive));
        assert_ne!(archived, archive.join("Rec_same"));
        assert_ne!(archived, archive.join("Rec_same-rec-1"));
        assert!(archived.join("summary.md").exists());
        // Both pre-existing archives are untouched.
        assert_eq!(
            std::fs::read_to_string(archive.join("Rec_same").join("old.txt")).unwrap(),
            "old archive"
        );
        assert_eq!(
            std::fs::read_to_string(archive.join("Rec_same-rec-1").join("old2.txt")).unwrap(),
            "older archive"
        );
    }

    #[tokio::test]
    async fn duplicate_basenames_in_two_historical_roots_stay_separate() {
        let tmp = tempfile::tempdir().unwrap();
        let root_a = tmp.path().join("A");
        let root_b = tmp.path().join("B");
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        let pool = test_pool(tmp.path()).await;
        let folder_a = make_app_folder(&root_a, "Rec_same");
        let folder_b = make_app_folder(&root_b, "Rec_same");
        insert_recording(&pool, "rec-a", &folder_a).await;
        insert_recording(&pool, "rec-b", &folder_b).await;

        archive_and_delete_recordings(
            &pool,
            &root_b,
            &["rec-a".to_string(), "rec-b".to_string()],
            &RealArchiveFs,
            &AllowAllClaim,
        )
        .await
        .expect("both historical root archives succeed");
        assert!(root_a.join(".archive").join("Rec_same").exists());
        assert!(root_b.join(".archive").join("Rec_same").exists());
        assert_eq!(recording_count(&pool, "rec-a").await, 0);
        assert_eq!(recording_count(&pool, "rec-b").await, 0);
    }

    #[tokio::test]
    async fn recording_without_archive_claim_is_neither_archived_nor_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("recordings");
        std::fs::create_dir_all(&root).unwrap();
        let pool = test_pool(tmp.path()).await;
        let folder = make_app_folder(&root, "Rec_busy");
        insert_recording(&pool, "rec-busy", &folder).await;

        let err = archive_and_delete_recordings(
            &pool,
            &root,
            &["rec-busy".to_string()],
            &RealArchiveFs,
            &DenyAllClaim,
        )
        .await
        .expect_err("a recording without a covering archive claim must be refused");
        assert!(err.contains("未归档"), "unexpected error: {err}");
        assert!(folder.join("audio.mp4").exists());
        assert_eq!(recording_count(&pool, "rec-busy").await, 1);
        assert_eq!(segment_count(&pool, "rec-busy").await, 1);
        assert!(!root.join(".archive").exists());
    }

    #[tokio::test]
    async fn batch_archive_rename_failure_rolls_back_previous_moves() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("recordings");
        std::fs::create_dir_all(&root).unwrap();
        let pool = test_pool(tmp.path()).await;
        let folder_one = make_app_folder(&root, "Rec_one");
        let folder_two = make_app_folder(&root, "Rec_two");
        insert_recording(&pool, "rec-one", &folder_one).await;
        insert_recording(&pool, "rec-two", &folder_two).await;

        // Call 1 renames rec-one, call 2 (rec-two) is injected to fail, call 3
        // is the rollback rename of rec-one and succeeds.
        let fs = ScriptedFs::new(&[2]);
        let err = archive_and_delete_recordings(
            &pool,
            &root,
            &["rec-one".to_string(), "rec-two".to_string()],
            &fs,
            &AllowAllClaim,
        )
        .await
        .expect_err("injected rename failure must abort the batch");
        assert!(err.contains("回滚"), "unexpected error: {err}");
        assert!(folder_one.join("summary.md").exists());
        assert!(folder_two.join("summary.md").exists());
        assert_eq!(recording_count(&pool, "rec-one").await, 1);
        assert_eq!(recording_count(&pool, "rec-two").await, 1);
        assert_eq!(segment_count(&pool, "rec-one").await, 1);
        assert_eq!(segment_count(&pool, "rec-two").await, 1);
        assert!(!root.join(".archive").join("Rec_one").exists());
        assert!(!root.join(".archive").join("Rec_two").exists());

        // Retrying without the injected fault archives both.
        let outcome = archive_and_delete_recordings(
            &pool,
            &root,
            &["rec-one".to_string(), "rec-two".to_string()],
            &RealArchiveFs,
            &AllowAllClaim,
        )
        .await
        .expect("retry succeeds");
        assert_eq!(outcome.archived.len(), 2);
        assert_eq!(recording_count(&pool, "rec-one").await, 0);
        assert_eq!(recording_count(&pool, "rec-two").await, 0);
    }

    #[tokio::test]
    async fn failed_rollback_keeps_journal_and_startup_replay_recovers() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("recordings");
        std::fs::create_dir_all(&root).unwrap();
        let pool = test_pool(tmp.path()).await;
        let folder_one = make_app_folder(&root, "Rec_one");
        let folder_two = make_app_folder(&root, "Rec_two");
        insert_recording(&pool, "rec-one", &folder_one).await;
        insert_recording(&pool, "rec-two", &folder_two).await;

        // Call 1 moves rec-one, call 2 fails (rec-two), call 3 (the rollback of
        // rec-one) also fails -> the journal must remain for startup replay.
        let fs = ScriptedFs::new(&[2, 3]);
        let err = archive_and_delete_recordings(
            &pool,
            &root,
            &["rec-one".to_string(), "rec-two".to_string()],
            &fs,
            &AllowAllClaim,
        )
        .await
        .expect_err("rename failure must still be reported");
        assert!(err.contains("回滚失败"), "unexpected error: {err}");

        // DB row/path are unchanged; rec-one still sits in the archive while
        // rec-two is untouched.  The journal is the durable recovery record.
        assert_eq!(
            folder_path(&pool, "rec-one").await.as_deref(),
            Some(folder_one.to_string_lossy().as_ref())
        );
        assert!(!folder_one.exists());
        let archived = root
            .canonicalize()
            .unwrap()
            .join(".archive")
            .join("Rec_one");
        assert!(archived.join("summary.md").exists());
        assert_eq!(recording_count(&pool, "rec-one").await, 1);
        assert_eq!(segment_count(&pool, "rec-one").await, 1);
        assert_eq!(journal_files(&root).len(), 1, "one crash journal expected");
        assert!(folder_two.join("summary.md").exists());
        assert_eq!(recording_count(&pool, "rec-two").await, 1);

        // Startup replay: a DB row still exists, so restore the moved target.
        let report = recover_archive_journals(&pool, &[root.clone()]).await;
        assert_eq!(report.rolled_back_journals.len(), 1);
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
        assert!(folder_one.join("summary.md").exists());
        assert!(!archived.exists());
        assert!(journal_files(&root).is_empty());
        assert_eq!(recording_count(&pool, "rec-one").await, 1);
        assert_eq!(
            folder_path(&pool, "rec-one").await.as_deref(),
            Some(folder_one.to_string_lossy().as_ref())
        );
    }

    #[tokio::test]
    async fn inaccessible_recordings_root_keeps_db_row_and_folder() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().join("recordings");
            std::fs::create_dir_all(&root).unwrap();
            let pool = test_pool(tmp.path()).await;
            let folder = make_app_folder(&root, "Rec_locked");
            insert_recording(&pool, "rec-locked", &folder).await;

            let original_mode = std::fs::metadata(&root).unwrap().permissions().mode() & 0o777;
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o000)).unwrap();
            if std::fs::read_dir(&root).is_ok() {
                // Running as root/privileged: permission bits do not block us.
                std::fs::set_permissions(&root, std::fs::Permissions::from_mode(original_mode))
                    .unwrap();
                eprintln!("skipping inaccessible-directory assertion (privileged user)");
                return;
            }
            let result = delete_one(&pool, &root, "rec-locked", &RealArchiveFs).await;
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(original_mode))
                .unwrap();
            let err = result.expect_err("inaccessible directory must not be treated as missing");
            assert!(err.contains("无法访问"), "unexpected error: {err}");
            assert!(folder.join("summary.md").exists());
            assert_eq!(recording_count(&pool, "rec-locked").await, 1);
            assert_eq!(
                folder_path(&pool, "rec-locked").await.as_deref(),
                Some(folder.to_string_lossy().as_ref())
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_recording_folder_outside_root_is_rejected() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("recordings");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        let victim = outside.join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("keep.txt"), b"keep").unwrap();

        let link = root.join("Rec_link");
        symlink(&victim, &link).unwrap();
        let pool = test_pool(tmp.path()).await;
        insert_recording(&pool, "rec-link", &link).await;

        let err = delete_one(&pool, &root, "rec-link", &RealArchiveFs)
            .await
            .expect_err("symlinked recording folder must be rejected");
        assert!(err.contains("符号链接"), "unexpected error: {err}");
        assert!(victim.join("keep.txt").exists());
        assert!(std::fs::symlink_metadata(&link).is_ok());
        assert_eq!(recording_count(&pool, "rec-link").await, 1);
        assert!(!root.join(".archive").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn archive_directory_symlink_outside_root_is_rejected() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("recordings");
        let outside_archive = tmp.path().join("outside_archive");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside_archive).unwrap();
        let pool = test_pool(tmp.path()).await;
        let folder = make_app_folder(&root, "Rec_escape");
        insert_recording(&pool, "rec-escape", &folder).await;
        symlink(&outside_archive, root.join(".archive")).unwrap();

        let err = delete_one(&pool, &root, "rec-escape", &RealArchiveFs)
            .await
            .expect_err(".archive symlink escaping the root must be rejected");
        assert!(err.contains("归档目录越出"), "unexpected error: {err}");
        assert!(folder.join("summary.md").exists());
        assert_eq!(recording_count(&pool, "rec-escape").await, 1);
        assert!(!outside_archive.join("Rec_escape").exists());
    }

    #[tokio::test]
    async fn derived_root_without_app_artifacts_is_not_trusted() {
        let tmp = tempfile::tempdir().unwrap();
        let root_a = tmp.path().join("A");
        let root_b = tmp.path().join("B");
        let victim = root_a.join("some_random_folder");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("notes.txt"), b"not app data").unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        let pool = test_pool(tmp.path()).await;
        insert_recording(&pool, "rec-arbitrary", &victim).await;

        let err = delete_one(&pool, &root_b, "rec-arbitrary", &RealArchiveFs)
            .await
            .expect_err("arbitrary historical parent must not be trusted");
        assert!(err.contains("不受信任"), "unexpected error: {err}");
        assert!(victim.join("notes.txt").exists());
        assert_eq!(recording_count(&pool, "rec-arbitrary").await, 1);
        assert!(!root_a.join(".archive").exists());
    }

    #[tokio::test]
    async fn folder_path_with_parent_traversal_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("recordings");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        let outside_folder = make_app_folder(&outside, "Rec_out");
        let pool = test_pool(tmp.path()).await;
        let traversed = root
            .join("Rec_x")
            .join("..")
            .join("..")
            .join("outside")
            .join("Rec_out");
        insert_recording(&pool, "rec-traverse", &traversed).await;

        let err = delete_one(&pool, &root, "rec-traverse", &RealArchiveFs)
            .await
            .expect_err("`..` traversal must be rejected lexically");
        assert!(err.contains(".."), "unexpected error: {err}");
        assert!(outside_folder.join("summary.md").exists());
        assert_eq!(recording_count(&pool, "rec-traverse").await, 1);
    }

    #[tokio::test]
    async fn missing_folder_deletes_db_row_as_before() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("recordings");
        std::fs::create_dir_all(&root).unwrap();
        let pool = test_pool(tmp.path()).await;
        let folder = root.join("Rec_gone");
        insert_recording(&pool, "rec-gone", &folder).await;

        let outcome = delete_one(&pool, &root, "rec-gone", &RealArchiveFs)
            .await
            .expect("missing folder should only remove the DB row");
        assert!(outcome.archived.is_empty());
        assert_eq!(outcome.missing_folder_ids, vec!["rec-gone".to_string()]);
        assert_eq!(recording_count(&pool, "rec-gone").await, 0);
    }

    #[tokio::test]
    async fn already_archived_folder_is_not_archived_again() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("recordings");
        std::fs::create_dir_all(&root).unwrap();
        let pool = test_pool(tmp.path()).await;
        let folder = make_app_folder(&root, "Rec_done");
        insert_recording(&pool, "rec-done", &folder).await;
        delete_one(&pool, &root, "rec-done", &RealArchiveFs)
            .await
            .unwrap();
        let archived = root.join(".archive").join("Rec_done");

        insert_recording(&pool, "rec-done", &archived).await;
        let err = delete_one(&pool, &root, "rec-done", &RealArchiveFs)
            .await
            .expect_err("a folder already in .archive must not be archived again");
        assert!(
            err.contains("不受信任") || err.contains("归档"),
            "unexpected error: {err}"
        );
        assert!(archived.join("summary.md").exists());
        assert_eq!(recording_count(&pool, "rec-done").await, 1);
    }

    #[tokio::test]
    async fn discard_uncommitted_meeting_folder_only_accepts_rec_folder_under_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("recordings");
        std::fs::create_dir_all(&root).unwrap();
        let merged = root.join("Rec_2026-01-01_10-00-00");
        std::fs::create_dir_all(&merged).unwrap();
        std::fs::write(merged.join("audio.mp4"), b"partial").unwrap();
        discard_uncommitted_meeting_folder(&root, &merged).expect("owned merge folder removed");
        assert!(!merged.exists());

        let source = root.join("some_source");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("audio.mp4"), b"source").unwrap();
        assert!(discard_uncommitted_meeting_folder(&root, &source).is_err());
        assert!(source.join("audio.mp4").exists());

        let nested = root.join("Rec_parent").join("Rec_child");
        std::fs::create_dir_all(&nested).unwrap();
        assert!(discard_uncommitted_meeting_folder(&root, &nested).is_err());
        assert!(nested.exists());
        // The root itself is never removed.
        assert!(discard_uncommitted_meeting_folder(&root, &root).is_err());
        assert!(root.exists());
    }

    // ── crash-replay journal tests ──────────────────────────────────────────

    #[tokio::test]
    async fn crash_after_move_before_db_delete_rolls_back_on_startup() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("recordings");
        std::fs::create_dir_all(&root).unwrap();
        let pool = test_pool(tmp.path()).await;
        let folder = make_app_folder(&root, "Rec_crash");
        insert_recording(&pool, "rec-crash", &folder).await;

        let hook = |point: ArchiveCrashPoint| {
            if point == ArchiveCrashPoint::BeforeDbDelete {
                panic!("simulated crash before DB delete");
            }
        };
        assert!(
            crash_archive(&pool, &root, &["rec-crash".to_string()], &hook).await,
            "hook must panic at the requested crash point"
        );
        let archived = root
            .canonicalize()
            .unwrap()
            .join(".archive")
            .join("Rec_crash");
        assert!(!folder.exists());
        assert!(archived.join("summary.md").exists());
        assert_eq!(recording_count(&pool, "rec-crash").await, 1);
        assert_eq!(segment_count(&pool, "rec-crash").await, 1);

        let journals = journal_files(&root);
        assert_eq!(journals.len(), 1);
        let journal: ArchiveJournal =
            serde_json::from_str(&std::fs::read_to_string(&journals[0]).unwrap()).unwrap();
        assert_eq!(journal.version, ARCHIVE_JOURNAL_VERSION);
        assert_eq!(journal.operation, "delete");
        assert_eq!(journal.group_id, journal.journal_id);
        assert!(chrono::DateTime::parse_from_rfc3339(&journal.created_at).is_ok());
        assert!(chrono::DateTime::parse_from_rfc3339(&journal.updated_at).is_ok());
        assert_eq!(journal.phase, ARCHIVE_JOURNAL_PHASE_DB_DELETE);
        assert_eq!(journal.entries.len(), 1);
        assert_eq!(journal.entries[0].recording_id, "rec-crash");
        assert_eq!(journal.entries[0].state, ARCHIVE_JOURNAL_ENTRY_MOVED);
        assert!(journal.entries[0].source.ends_with("Rec_crash"));

        let report = recover_archive_journals(&pool, &[root.clone()]).await;
        assert_eq!(report.journals_seen, 1);
        assert_eq!(report.rolled_back_journals.len(), 1);
        assert!(report.finalized_journals.is_empty());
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
        assert!(folder.join("summary.md").exists());
        assert!(!archived.exists());
        assert!(journal_files(&root).is_empty());
        assert_eq!(recording_count(&pool, "rec-crash").await, 1);
        assert_eq!(segment_count(&pool, "rec-crash").await, 1);
    }

    #[tokio::test]
    async fn crash_after_db_delete_before_journal_finalize_archives_on_startup() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("recordings");
        std::fs::create_dir_all(&root).unwrap();
        let pool = test_pool(tmp.path()).await;
        let folder = make_app_folder(&root, "Rec_committed");
        insert_recording(&pool, "rec-committed", &folder).await;

        let hook = |point: ArchiveCrashPoint| {
            if point == ArchiveCrashPoint::AfterDbDelete {
                panic!("simulated crash after DB delete before journal cleanup");
            }
        };
        assert!(crash_archive(&pool, &root, &["rec-committed".to_string()], &hook,).await);
        let archived = root
            .canonicalize()
            .unwrap()
            .join(".archive")
            .join("Rec_committed");
        // DB delete committed, but the journal is still on disk.
        assert_eq!(recording_count(&pool, "rec-committed").await, 0);
        assert_eq!(segment_count(&pool, "rec-committed").await, 0);
        assert!(!folder.exists());
        assert!(archived.join("summary.md").exists());
        assert_eq!(journal_files(&root).len(), 1);

        let report = recover_archive_journals(&pool, &[root.clone()]).await;
        assert_eq!(report.finalized_journals.len(), 1);
        assert!(report.rolled_back_journals.is_empty());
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
        // Finalize keeps the archive and removes only the journal.
        assert!(archived.join("summary.md").exists());
        assert!(!folder.exists());
        assert!(journal_files(&root).is_empty());
        assert_eq!(recording_count(&pool, "rec-committed").await, 0);
    }

    #[tokio::test]
    async fn crash_after_first_of_two_moves_rolls_back_partial_batch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("recordings");
        std::fs::create_dir_all(&root).unwrap();
        let pool = test_pool(tmp.path()).await;
        let folder_one = make_app_folder(&root, "Rec_one");
        let folder_two = make_app_folder(&root, "Rec_two");
        insert_recording(&pool, "rec-one", &folder_one).await;
        insert_recording(&pool, "rec-two", &folder_two).await;

        let hook = |point: ArchiveCrashPoint| {
            if point == ArchiveCrashPoint::AfterMove(0) {
                panic!("simulated crash after first move");
            }
        };
        assert!(
            crash_archive(
                &pool,
                &root,
                &["rec-one".to_string(), "rec-two".to_string()],
                &hook,
            )
            .await
        );
        let archive = root.canonicalize().unwrap().join(".archive");
        assert!(!folder_one.exists());
        assert!(archive.join("Rec_one").join("summary.md").exists());
        assert!(folder_two.join("summary.md").exists());
        assert_eq!(recording_count(&pool, "rec-one").await, 1);
        assert_eq!(recording_count(&pool, "rec-two").await, 1);
        let journals = journal_files(&root);
        assert_eq!(journals.len(), 1);
        let journal: ArchiveJournal =
            serde_json::from_str(&std::fs::read_to_string(&journals[0]).unwrap()).unwrap();
        assert_eq!(journal.entries.len(), 2);
        assert_eq!(journal.entries[0].state, ARCHIVE_JOURNAL_ENTRY_MOVED);
        assert_eq!(journal.entries[1].state, ARCHIVE_JOURNAL_ENTRY_PENDING);

        let report = recover_archive_journals(&pool, &[root.clone()]).await;
        assert_eq!(report.rolled_back_journals.len(), 1);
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
        assert!(folder_one.join("summary.md").exists());
        assert!(folder_two.join("summary.md").exists());
        assert!(!archive.join("Rec_one").exists());
        assert!(journal_files(&root).is_empty());
        assert_eq!(recording_count(&pool, "rec-one").await, 1);
        assert_eq!(recording_count(&pool, "rec-two").await, 1);
    }

    #[tokio::test]
    async fn ambiguous_journal_is_kept_and_never_deletes_db_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("recordings");
        std::fs::create_dir_all(&root).unwrap();
        let pool = test_pool(tmp.path()).await;
        let folder = make_app_folder(&root, "Rec_ambiguous");
        insert_recording(&pool, "rec-ambiguous", &folder).await;

        let hook = |point: ArchiveCrashPoint| {
            if point == ArchiveCrashPoint::BeforeDbDelete {
                panic!("simulated crash before DB delete");
            }
        };
        assert!(crash_archive(&pool, &root, &["rec-ambiguous".to_string()], &hook,).await);
        let archived = root
            .canonicalize()
            .unwrap()
            .join(".archive")
            .join("Rec_ambiguous");
        assert!(archived.exists());
        // Make both source and target missing: recovery must not guess.
        std::fs::remove_dir_all(&archived).unwrap();
        assert!(journal_files(&root).len() == 1);

        let report = recover_archive_journals(&pool, &[root.clone()]).await;
        assert_eq!(report.unresolved_journals.len(), 1);
        assert!(!report.hard_failures.is_empty());
        assert_eq!(recording_count(&pool, "rec-ambiguous").await, 1);
        assert!(!folder.exists());
        assert_eq!(journal_files(&root).len(), 1);

        // A second startup still keeps the journal and the DB row.
        let report = recover_archive_journals(&pool, &[root.clone()]).await;
        assert_eq!(report.unresolved_journals.len(), 1);
        assert_eq!(recording_count(&pool, "rec-ambiguous").await, 1);
        assert_eq!(journal_files(&root).len(), 1);
    }

    // ── offline historical root / explicit missing child tests ─────────────

    #[tokio::test]
    async fn independent_review_offline_root_is_rejected_and_keeps_db_row() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("A");
        let current = tmp.path().join("B");
        std::fs::create_dir_all(&current).unwrap();
        let folder = make_app_folder(&root, "Rec_missing_drive");
        let pool = test_pool(tmp.path()).await;
        insert_recording(&pool, "rec-drive", &folder).await;
        let offline = tmp.path().join("unmounted");
        std::fs::rename(&root, &offline).unwrap();
        let outcome = delete_one(&pool, &current, "rec-drive", &RealArchiveFs).await;
        std::fs::rename(&offline, &root).unwrap();
        let rows = recording_count(&pool, "rec-drive").await;
        assert!(
            outcome.is_err(),
            "offline old root must not delete the DB row: {outcome:?}"
        );
        assert_eq!(rows, 1);
        assert!(folder.join("summary.md").exists());
        assert!(!root.join(".archive").exists());
    }

    #[tokio::test]
    async fn batch_with_one_offline_root_makes_no_moves_and_no_db_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let root_a = tmp.path().join("A");
        let root_b = tmp.path().join("B");
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        let pool = test_pool(tmp.path()).await;
        let folder_a = make_app_folder(&root_a, "Rec_a");
        let folder_b = make_app_folder(&root_b, "Rec_b");
        insert_recording(&pool, "rec-a", &folder_a).await;
        insert_recording(&pool, "rec-b", &folder_b).await;
        let offline = tmp.path().join("unmounted");
        std::fs::rename(&root_a, &offline).unwrap();

        let result = archive_and_delete_recordings(
            &pool,
            &root_b,
            &["rec-b".to_string(), "rec-a".to_string()],
            &RealArchiveFs,
            &AllowAllClaim,
        )
        .await;
        std::fs::rename(&offline, &root_a).unwrap();
        assert!(result.is_err());
        assert!(folder_a.join("summary.md").exists());
        assert!(folder_b.join("summary.md").exists());
        assert_eq!(recording_count(&pool, "rec-a").await, 1);
        assert_eq!(recording_count(&pool, "rec-b").await, 1);
        assert!(!root_b.join(".archive").join("Rec_b").exists());
        assert!(journal_files(&root_b).is_empty());
    }

    #[tokio::test]
    async fn missing_child_of_reachable_historical_root_still_deletes_row() {
        let tmp = tempfile::tempdir().unwrap();
        let root_a = tmp.path().join("A");
        let current = tmp.path().join("B");
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&current).unwrap();
        let pool = test_pool(tmp.path()).await;
        let missing_folder = root_a.join("Rec_gone");
        insert_recording(&pool, "rec-gone", &missing_folder).await;

        let outcome = delete_one(&pool, &current, "rec-gone", &RealArchiveFs)
            .await
            .expect("reachable root + genuinely missing child may clean the DB row");
        assert!(outcome.archived.is_empty());
        assert_eq!(outcome.missing_folder_ids, vec!["rec-gone".to_string()]);
        assert_eq!(recording_count(&pool, "rec-gone").await, 0);
        assert!(root_a.is_dir());
    }

    #[tokio::test]
    async fn journal_write_failure_prevents_any_rename_or_db_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("recordings");
        std::fs::create_dir_all(root.join(".archive")).unwrap();
        // Block the journal directory with a plain file: writing the journal
        // must fail before the first rename.
        std::fs::write(root.join(".archive").join(".recovery"), b"not a directory").unwrap();
        let pool = test_pool(tmp.path()).await;
        let folder = make_app_folder(&root, "Rec_nojournal");
        insert_recording(&pool, "rec-nojournal", &folder).await;

        let result = delete_one(&pool, &root, "rec-nojournal", &RealArchiveFs).await;
        assert!(
            result.is_err(),
            "journal write failure must abort the delete"
        );
        assert!(folder.join("summary.md").exists());
        assert!(!root.join(".archive").join("Rec_nojournal").exists());
        assert_eq!(recording_count(&pool, "rec-nojournal").await, 1);
        assert_eq!(segment_count(&pool, "rec-nojournal").await, 1);
    }

    fn queue_job_for(
        recording_id: &str,
    ) -> crate::audio::retranscription_queue::RetranscriptionJob {
        crate::audio::retranscription_queue::RetranscriptionJob {
            id: format!("job-{recording_id}"),
            recording_id: recording_id.to_string(),
            folder_path: format!("/synthetic/{recording_id}"),
            language: Some("auto".to_string()),
            model: None,
            provider: None,
            estimated_rtf: None,
            source: "manual".to_string(),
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
            account_binding: None,
            service_binding: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        }
    }

    #[tokio::test]
    async fn real_archive_claim_blocks_duplicate_claim_and_enqueue_then_delete_succeeds() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("recordings");
        std::fs::create_dir_all(&root).unwrap();
        let pool = test_pool(tmp.path()).await;
        let folder = make_app_folder(&root, "Rec_claim");
        insert_recording(&pool, "rec-claim", &folder).await;

        let _queue_guard = crate::audio::retranscription_queue::install_test_queue_ready(
            tmp.path().join("retranscription_queue.json"),
            Vec::new(),
        )
        .expect("install ready test queue");
        let ids = vec!["rec-claim".to_string()];
        let claim = crate::audio::retranscription_queue::try_claim_recordings_for_archive(&ids)
            .expect("first atomic claim should win");
        let second = crate::audio::retranscription_queue::try_claim_recordings_for_archive(&ids);
        let second_err = match second {
            Ok(_) => panic!("a second claim must lose"),
            Err(error) => error,
        };
        assert!(
            second_err.contains("recording_claimed"),
            "second claim should report recording_claimed"
        );

        // While the claim is held, enqueue under the same queue lock must skip.
        let app = tauri::test::mock_app();
        let request = crate::audio::retranscription_queue::RetranscriptionRequest {
            recording_id: "rec-claim".to_string(),
            folder_path: folder.to_string_lossy().to_string(),
            language: None,
            model: None,
            provider: None,
            estimated_rtf: None,
            source: Some("manual".to_string()),
        };
        let enqueued = crate::audio::retranscription_queue::enqueue(app.handle(), vec![request])
            .expect("enqueue call should complete");
        assert!(enqueued.is_empty(), "claimed recording must be skipped");
        assert!(crate::audio::retranscription_queue::jobs().is_empty());
        assert!(folder.join("summary.md").exists());
        assert_eq!(recording_count(&pool, "rec-claim").await, 1);

        let outcome = archive_and_delete_recordings(&pool, &root, &ids, &RealArchiveFs, &claim)
            .await
            .expect("real ArchiveClaim must satisfy the helper's claim token");
        assert_eq!(outcome.archived.len(), 1);
        assert_eq!(recording_count(&pool, "rec-claim").await, 0);
        let archived = PathBuf::from(&outcome.archived[0].archived);
        assert!(archived.join("summary.md").exists());

        drop(claim);
        let reclaimed = crate::audio::retranscription_queue::try_claim_recordings_for_archive(&ids)
            .expect("dropping the guard must release the claim");
        assert!(reclaimed.contains("rec-claim"));
    }

    #[tokio::test]
    async fn busy_queue_job_blocks_claim_and_delete_preserves_files_and_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("recordings");
        std::fs::create_dir_all(&root).unwrap();
        let pool = test_pool(tmp.path()).await;
        let folder = make_app_folder(&root, "Rec_busy_claim");
        insert_recording(&pool, "rec-busy-claim", &folder).await;
        let _queue_guard = crate::audio::retranscription_queue::install_test_queue_ready(
            tmp.path().join("retranscription_queue.json"),
            vec![queue_job_for("rec-busy-claim")],
        )
        .expect("install ready test queue with pending job");

        let result =
            delete_recording_with_queue_claim(&pool, &root, "rec-busy-claim", &RealArchiveFs).await;
        let err = result.expect_err("busy recording must not be claimed for archiving");
        assert!(
            err.contains("recording_busy"),
            "unexpected claim error: {err}"
        );
        assert!(folder.join("summary.md").exists());
        assert_eq!(recording_count(&pool, "rec-busy-claim").await, 1);
        assert_eq!(segment_count(&pool, "rec-busy-claim").await, 1);
        assert!(!root.join(".archive").exists());
        assert_eq!(journal_files(&root).len(), 0);
    }

    #[test]
    fn concurrent_archive_claims_have_exactly_one_winner() {
        let tmp = tempfile::tempdir().unwrap();
        let _queue_guard = crate::audio::retranscription_queue::install_test_queue_ready(
            tmp.path().join("retranscription_queue.json"),
            Vec::new(),
        )
        .expect("install ready test queue");
        let ids = std::sync::Arc::new(vec!["rec-race".to_string()]);
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let ids = ids.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                crate::audio::retranscription_queue::try_claim_recordings_for_archive(&ids)
            }));
        }
        let mut winners = 0usize;
        for handle in handles {
            match handle.join().expect("claim thread must not panic") {
                Ok(claim) => {
                    winners += 1;
                    drop(claim);
                }
                Err(error) => assert!(
                    error.contains("recording_claimed"),
                    "unexpected loser error: {error}"
                ),
            }
        }
        assert_eq!(winners, 1, "exactly one concurrent claim may win");
    }

    #[tokio::test]
    async fn merge_operation_label_is_persisted_in_archive_journal() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("recordings");
        std::fs::create_dir_all(&root).unwrap();
        let pool = test_pool(tmp.path()).await;
        let folder = make_app_folder(&root, "Rec_merge_journal");
        insert_recording(&pool, "rec-merge-journal", &folder).await;

        let hook = |point: ArchiveCrashPoint| {
            if point == ArchiveCrashPoint::BeforeDbDelete {
                panic!("simulated merge archive crash");
            }
        };
        let ids = vec!["rec-merge-journal".to_string()];
        let future = archive_and_delete_recordings_inner(
            &pool,
            &root,
            &ids,
            &RealArchiveFs,
            &AllowAllClaim,
            "merge_delete_sources",
            Some(&hook),
        );
        assert!(std::panic::AssertUnwindSafe(future)
            .catch_unwind()
            .await
            .is_err());
        let journals = journal_files(&root);
        assert_eq!(journals.len(), 1);
        let journal: ArchiveJournal =
            serde_json::from_str(&std::fs::read_to_string(&journals[0]).unwrap()).unwrap();
        assert_eq!(journal.operation, "merge_delete_sources");
        assert_eq!(journal.entries.len(), 1);
        let report = recover_archive_journals(&pool, &[root.clone()]).await;
        assert_eq!(report.rolled_back_journals.len(), 1);
        assert!(folder.join("summary.md").exists());
        assert_eq!(recording_count(&pool, "rec-merge-journal").await, 1);
    }

    #[tokio::test]
    async fn delete_queue_not_ready_and_claimed_keep_real_codes_without_busy_wrapper() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("recordings");
        std::fs::create_dir_all(&root).unwrap();
        let pool = test_pool(tmp.path()).await;
        let folder = make_app_folder(&root, "Rec_notready");
        insert_recording(&pool, "rec-nr", &folder).await;

        {
            let _q = crate::audio::retranscription_queue::install_test_queue_uninitialized().unwrap();
            let err = delete_recording_with_queue_claim(&pool, &root, "rec-nr", &RealArchiveFs)
                .await
                .expect_err("uninitialized queue must reject delete");
            assert!(err.starts_with("queue_not_ready"), "{err}");
            assert!(
                !err.contains("正在转写队列"),
                "queue_not_ready must not be wrapped as busy: {err}"
            );
            assert!(folder.join("summary.md").exists());
            assert_eq!(recording_count(&pool, "rec-nr").await, 1);
            assert!(!root.join(".archive").exists());
        }

        {
            let _q = crate::audio::retranscription_queue::install_test_queue_ready(
                tmp.path().join("retranscription_queue.json"),
                Vec::new(),
            )
            .unwrap();
            let ids = vec!["rec-nr".to_string()];
            let existing_claim =
                crate::audio::retranscription_queue::try_claim_recordings_for_archive(&ids)
                    .unwrap();
            let err = delete_recording_with_queue_claim(&pool, &root, "rec-nr", &RealArchiveFs)
                .await
                .expect_err("concurrent claim must reject delete");
            assert!(err.starts_with("recording_claimed"), "{err}");
            assert!(
                !err.contains("正在转写队列"),
                "recording_claimed must not be wrapped as busy: {err}"
            );
            drop(existing_claim);
            assert!(folder.join("summary.md").exists());
            assert_eq!(recording_count(&pool, "rec-nr").await, 1);
            assert!(!root.join(".archive").exists());
            assert!(journal_files(&root).is_empty());
        }
    }

    #[tokio::test]
    async fn folder_only_isolation_blocks_delete_and_merge_archive_but_not_healthy_recording() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("recordings");
        std::fs::create_dir_all(&root).unwrap();
        let pool = test_pool(tmp.path()).await;
        let folder_a = make_app_folder(&root, "Rec_iso_a");
        let folder_c = make_app_folder(&root, "Rec_ok_c");
        insert_recording(&pool, "rec-iso-a", &folder_a).await;
        insert_recording(&pool, "rec-ok-c", &folder_c).await;

        let _q = crate::audio::retranscription_queue::install_test_queue_ready(
            tmp.path().join("retranscription_queue.json"),
            Vec::new(),
        )
        .unwrap();

        // Register ONLY folder path (with trailing slash, no recording id), as
        // staged background recovery does before resolving folder identity.
        crate::audio::retranscription_queue::set_isolated_recordings(
            vec![],
            vec![format!("{}/", folder_a.to_string_lossy())],
        );

        // 1. Single delete refuses A with recording_isolated and changes nothing.
        let err = delete_recording_with_queue_claim(&pool, &root, "rec-iso-a", &RealArchiveFs)
            .await
            .expect_err("isolated folder must not be deleted");
        assert!(err.starts_with("recording_isolated"), "{err}");
        assert!(!err.contains("正在转写队列"), "{err}");
        assert!(folder_a.join("audio.mp4").exists());
        assert!(folder_a.join("summary.md").exists());
        assert_eq!(recording_count(&pool, "rec-iso-a").await, 1);
        assert!(!root.join(".archive").exists(), "no archive dir for refused delete");
        assert!(journal_files(&root).is_empty());
        // Failed claim was released (no archive_claims leak).
        let probe = crate::audio::retranscription_queue::try_claim_recordings_for_archive(&[
            "rec-iso-a".to_string(),
        ])
        .expect("failed isolated delete must release its claim guard");
        drop(probe);

        // 2. Merge source-archive helper (archive_and_delete_recordings_with_operation)
        // also refuses isolated folder even with a covering claim token.
        let merge_err = archive_and_delete_recordings_with_operation(
            &pool,
            &root,
            &["rec-iso-a".to_string()],
            &RealArchiveFs,
            &AllowAllClaim,
            "merge_delete_sources",
        )
        .await
        .expect_err("merge source archive must refuse isolated folder");
        assert!(merge_err.contains("recording_isolated"), "{merge_err}");
        assert!(folder_a.join("audio.mp4").exists());
        assert_eq!(recording_count(&pool, "rec-iso-a").await, 1);

        // 3. Healthy C is NOT blocked by A's folder-only isolation (B/C don't wait on A).
        let outcome_c = delete_recording_with_queue_claim(&pool, &root, "rec-ok-c", &RealArchiveFs)
            .await
            .expect("healthy recording delete must not wait on unrelated recovery");
        assert_eq!(outcome_c.deleted_recording_ids, vec!["rec-ok-c".to_string()]);
        assert_eq!(recording_count(&pool, "rec-ok-c").await, 0);
        assert_eq!(recording_count(&pool, "rec-iso-a").await, 1);
        assert!(folder_a.join("audio.mp4").exists());

        // 4. Once staged recovery releases A's folder from isolation, A can be deleted.
        crate::audio::retranscription_queue::set_isolated_recordings(vec![], vec![]);
        let outcome_a = delete_recording_with_queue_claim(&pool, &root, "rec-iso-a", &RealArchiveFs)
            .await
            .expect("released recording can be deleted normally");
        assert_eq!(outcome_a.deleted_recording_ids, vec!["rec-iso-a".to_string()]);
        assert_eq!(recording_count(&pool, "rec-iso-a").await, 0);
    }
}
