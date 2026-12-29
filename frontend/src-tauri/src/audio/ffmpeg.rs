use ffmpeg_sidecar::{
    command::ffmpeg_is_installed,
    download::{check_latest_version, download_ffmpeg_package, ffmpeg_download_url, unpack_ffmpeg},
    paths::sidecar_dir,
    version::ffmpeg_version,
};
use log::{debug, error, info, warn};
use once_cell::sync::Lazy;
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use uuid::Uuid;
use which::which;

#[cfg(not(windows))]
const EXECUTABLE_NAME: &str = "ffmpeg";

#[cfg(windows)]
const EXECUTABLE_NAME: &str = "ffmpeg.exe";

/// Silence-to-tone 48 kHz mono lavfi input (`0.25s` silence + `1.0s` 1 kHz sine)
/// that reliably reproduces upstream FFmpeg #26844 on unpatched FFmpeg 9.1
/// (hangs at 44 bytes under default `nmr`+`cbr` @ `192k` and under `twoloop`
/// @ `64k`-`192k`), while completing in ~0.1-0.25s on FFmpeg <= 9.0.x, patched
/// FFmpeg 9.1+ snapshots containing `72844226eb8` (such as official
/// `b26a28e9f1`), and unpatched FFmpeg 9.1 under `-aac_coder nmr -aac_rc abr`.
const SELF_TEST_LAVFI_INPUT: &str = "anullsrc=r=48000:cl=mono:d=0.25[s];sine=frequency=1000:sample_rate=48000:duration=1.0[t];[s][t]concat=n=2:v=0:a=1";

const SELF_TEST_MIN_OUTPUT_BYTES: u64 = 1024;
const HELP_STDOUT_READ_LIMIT: u64 = 256 * 1024;
const PROBE_POLL_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Clone, Copy, Debug)]
struct ProbeTimeouts {
    self_test: Duration,
    help_probe: Duration,
    kill_reap: Duration,
}

impl ProbeTimeouts {
    const DEFAULT: Self = Self {
        self_test: Duration::from_secs(4),
        help_probe: Duration::from_secs(3),
        kill_reap: Duration::from_millis(500),
    };

    fn capped_to_budget(budget: Duration) -> Self {
        let step_cap = (budget / 3).max(Duration::from_millis(50));
        Self {
            self_test: Self::DEFAULT.self_test.min(step_cap),
            help_probe: Self::DEFAULT.help_probe.min(step_cap),
            kill_reap: Self::DEFAULT.kill_reap.min(step_cap),
        }
    }
}

/// Native FFmpeg AAC encoder argument mode bound to a specific FFmpeg binary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AacEncoderMode {
    /// Standard `-c:a aac`.
    ///
    /// Used whenever the binary passes the default silence-onset AAC self-test
    /// (including FFmpeg <= 9.0.x, official `b26a28e9f1` and master builds that
    /// already contain upstream fix `72844226eb8`), preserving full short-clip
    /// effective bitrate and SNR. Also used as the uncached diagnostic fallback
    /// if no candidate passes validation.
    Default,
    /// Degraded mitigation `-c:a aac -aac_coder nmr -aac_rc abr` for unpatched
    /// FFmpeg 9.1 builds affected by upstream FFmpeg #26844 (9.1 backport PR
    /// #26923).
    ///
    /// Only selected when a candidate **fails** the default `-c:a aac`
    /// silence-onset self-test, **advertises** `-aac_rc` in
    /// `ffmpeg -hide_banner -h encoder=aac`, **and passes** the same self-test
    /// under `-aac_coder nmr -aac_rc abr`.
    ///
    /// Note: in unpatched `n9.1`, the outer `aac_encode_frame` retry loop is
    /// still algorithmically unbounded without `72844226eb8`; `abr` is an
    /// empirically validated mitigation (NMR quantization targeting + slow rate
    /// servo in `aaccoder_nmr.h` reduce the probability of persistent
    /// >6141-bit frames) that trades ~12-18% lower short-clip bitrate / ~1.4 dB
    /// lower SI-SNR to avoid hanging on unpatched external/system 9.1 binaries.
    NmrAbr,
}

impl AacEncoderMode {
    pub fn ffmpeg_args(self) -> &'static [&'static str] {
        match self {
            Self::Default => &["-c:a", "aac"],
            Self::NmrAbr => &["-c:a", "aac", "-aac_coder", "nmr", "-aac_rc", "abr"],
        }
    }
}

/// Check whether `ffmpeg -hide_banner -h encoder=aac` output advertises the
/// `-aac_rc` option (introduced alongside the NMR coder in FFmpeg 9.1+).
///
/// Option presence alone does **not** imply `#26844`: this check is consulted
/// only after a candidate has already failed the default `-c:a aac` self-test,
/// to avoid passing `-aac_rc abr` to older FFmpeg (<= 9.0.x exits with code 8
/// `Unrecognized option 'aac_rc'`).
pub(crate) fn encoder_help_supports_aac_rc(help_stdout: &str) -> bool {
    help_stdout
        .lines()
        .any(|line| line.split_whitespace().next() == Some("-aac_rc"))
}

/// A resolved FFmpeg executable path paired with the validated [`AacEncoderMode`]
/// for that specific binary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedFfmpeg {
    pub path: PathBuf,
    pub aac_mode: AacEncoderMode,
}

impl ResolvedFfmpeg {
    pub fn new(path: PathBuf, aac_mode: AacEncoderMode) -> Self {
        Self { path, aac_mode }
    }

    pub fn with_default_mode(path: PathBuf) -> Self {
        Self {
            path,
            aac_mode: AacEncoderMode::Default,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub const fn aac_mode(&self) -> AacEncoderMode {
        self.aac_mode
    }

    pub fn aac_codec_args(&self) -> &'static [&'static str] {
        self.aac_mode.ffmpeg_args()
    }

    fn with_short_path(self) -> Self {
        Self {
            path: crate::win_short_path::to_short_path(&self.path),
            aac_mode: self.aac_mode,
        }
    }

    /// Test-only adapter for mock/injected `PathBuf` fixtures: reuses the
    /// validated mode cached for this exact file fingerprint if it was already
    /// resolved, otherwise defaults to [`AacEncoderMode::Default`] without
    /// spawning extra probe subprocesses or inheriting another binary's mode.
    #[cfg(test)]
    pub(crate) fn for_test_path(path: PathBuf) -> Self {
        let mode = cached_validated_mode(&path).unwrap_or(AacEncoderMode::Default);
        Self {
            path,
            aac_mode: mode,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct BinaryFingerprint {
    canonical_path: PathBuf,
    len: u64,
    modified_nanos: u128,
    #[cfg(unix)]
    dev_ino: (u64, u64),
}

impl BinaryFingerprint {
    fn of(path: &Path) -> Option<Self> {
        let canonical_path = path.canonicalize().ok()?;
        let meta = std::fs::metadata(&canonical_path).ok()?;
        if !meta.is_file() {
            return None;
        }
        let modified_nanos = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        #[cfg(unix)]
        let dev_ino = {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino())
        };
        Some(Self {
            canonical_path,
            len: meta.len(),
            modified_nanos,
            #[cfg(unix)]
            dev_ino,
        })
    }
}

#[derive(Clone, Debug)]
struct CachedDefaultFfmpeg {
    primary_path: PathBuf,
    primary_fingerprint: BinaryFingerprint,
    resolved_fingerprint: BinaryFingerprint,
    resolved: ResolvedFfmpeg,
}

static FFMPEG_PATH: Lazy<Option<PathBuf>> = Lazy::new(|| find_ffmpeg_path_internal(true));

/// Positive-only per-binary validation cache keyed by file identity + size + mtime.
/// Transient failures, timeouts, and missing files are never stored here.
static VALIDATED_BINARY_CACHE: Lazy<Mutex<HashMap<BinaryFingerprint, AacEncoderMode>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

/// Positive-only cached result of [`find_existing_ffmpeg`]. Cleared/bypassed if
/// either the primary or resolved binary changes on disk, and never populated
/// when all candidates fail validation.
static RESOLVED_EXISTING_FFMPEG: Lazy<Mutex<Option<CachedDefaultFfmpeg>>> =
    Lazy::new(|| Mutex::new(None));

/// Serializes cold-start probe subprocesses so concurrent callers share one
/// probe pass instead of racing duplicate FFmpeg self-tests.
static RESOLVE_SERIALIZE_LOCK: Lazy<Mutex<()>> = Lazy::new(|| Mutex::new(()));

static PROBE_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct ProbeTempDir {
    path: PathBuf,
}

impl ProbeTempDir {
    fn create(purpose: &str) -> std::io::Result<Self> {
        let seq = PROBE_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "voxminutes-ffmpeg-{purpose}-{}-{seq}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for ProbeTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn cached_validated_mode(program: &Path) -> Option<AacEncoderMode> {
    let fingerprint = BinaryFingerprint::of(program)?;
    let guard = VALIDATED_BINARY_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.get(&fingerprint).copied()
}

fn cache_validated_mode(program: &Path, mode: AacEncoderMode) {
    let Some(fingerprint) = BinaryFingerprint::of(program) else {
        return;
    };
    let mut guard = VALIDATED_BINARY_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.insert(fingerprint, mode);
}

fn cached_default_ffmpeg() -> Option<ResolvedFfmpeg> {
    let guard = RESOLVED_EXISTING_FFMPEG
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let cached = guard.as_ref()?;
    if BinaryFingerprint::of(&cached.primary_path).as_ref() == Some(&cached.primary_fingerprint)
        && BinaryFingerprint::of(&cached.resolved.path).as_ref()
            == Some(&cached.resolved_fingerprint)
    {
        Some(cached.resolved.clone())
    } else {
        None
    }
}

fn kill_and_reap_bounded(child: &mut Child, reap_timeout: Duration, label: &str, program: &Path) {
    if let Err(e) = child.kill() {
        if e.kind() != std::io::ErrorKind::InvalidInput {
            warn!(
                "FFmpeg {} kill failed for {}: {}",
                label,
                program.display(),
                e
            );
        }
    }
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if started.elapsed() >= reap_timeout {
                    warn!(
                        "FFmpeg {} child did not reap within {:.2}s after kill for {}",
                        label,
                        reap_timeout.as_secs_f64(),
                        program.display()
                    );
                    break;
                }
                std::thread::sleep(PROBE_POLL_INTERVAL);
            }
            Err(e) => {
                warn!(
                    "FFmpeg {} try_wait after kill failed for {}: {}",
                    label,
                    program.display(),
                    e
                );
                break;
            }
        }
    }
}

fn spawn_probe_child(
    program: &Path,
    args: &[OsString],
    stdout_path: Option<&Path>,
    label: &str,
) -> Result<Child, ()> {
    let mut attempts = 0u8;
    loop {
        let stdout_stdio = match stdout_path {
            Some(path) => match std::fs::File::create(path) {
                Ok(file) => Stdio::from(file),
                Err(e) => {
                    warn!(
                        "FFmpeg {} stdout temp file creation failed at {}: {}",
                        label,
                        path.display(),
                        e
                    );
                    return Err(());
                }
            },
            None => Stdio::null(),
        };

        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(stdout_stdio)
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }

        match command.spawn() {
            Ok(child) => return Ok(child),
            #[cfg(unix)]
            Err(e) if e.raw_os_error() == Some(26) && attempts < 4 => {
                // Brief ETXTBSY window when another thread concurrently forks
                // while a newly written executable fd is closing.
                attempts += 1;
                std::thread::sleep(PROBE_POLL_INTERVAL);
            }
            Err(e) => {
                let _ = attempts;
                warn!(
                    "FFmpeg {} spawn failed for {}: {}",
                    label,
                    program.display(),
                    e
                );
                return Err(());
            }
        }
    }
}

/// Run a short probe/self-test command without pipes or background reader
/// threads so an inherited stdout/stderr descriptor in a grandchild process can
/// never block past direct child exit or timeout.
fn run_bounded_probe(
    program: &Path,
    args: &[OsString],
    stdout_path: Option<&Path>,
    timeout: Duration,
    reap_timeout: Duration,
    label: &str,
) -> Result<ExitStatus, ()> {
    let mut child = spawn_probe_child(program, args, stdout_path, label)?;

    #[cfg(windows)]
    crate::win_job_object::assign_child_to_job(&child);

    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                if started.elapsed() >= timeout {
                    warn!(
                        "FFmpeg {} timed out after {:.2}s for {}",
                        label,
                        started.elapsed().as_secs_f64(),
                        program.display()
                    );
                    kill_and_reap_bounded(&mut child, reap_timeout, label, program);
                    return Err(());
                }
                std::thread::sleep(PROBE_POLL_INTERVAL);
            }
            Err(e) => {
                warn!(
                    "FFmpeg {} try_wait failed for {}: {}",
                    label,
                    program.display(),
                    e
                );
                kill_and_reap_bounded(&mut child, reap_timeout, label, program);
                return Err(());
            }
        }
    }
}

fn probe_supports_aac_rc(program: &Path, timeouts: ProbeTimeouts) -> Result<bool, ()> {
    let temp_dir = ProbeTempDir::create("aac-help").map_err(|e| {
        warn!(
            "FFmpeg AAC capability probe temp dir creation failed for {}: {}",
            program.display(),
            e
        );
    })?;
    let stdout_path = temp_dir.path.join("encoder_help.txt");
    let args = ["-nostdin", "-hide_banner", "-h", "encoder=aac"]
        .into_iter()
        .map(OsString::from)
        .collect::<Vec<_>>();
    let status = run_bounded_probe(
        program,
        &args,
        Some(&stdout_path),
        timeouts.help_probe,
        timeouts.kill_reap,
        "AAC capability probe",
    )?;
    if !status.success() {
        warn!(
            "FFmpeg AAC capability probe exited with {} for {}",
            status,
            program.display()
        );
        return Err(());
    }
    let file = std::fs::File::open(&stdout_path).map_err(|e| {
        warn!(
            "FFmpeg AAC capability probe output open failed at {}: {}",
            stdout_path.display(),
            e
        );
    })?;
    let mut buf = Vec::new();
    file.take(HELP_STDOUT_READ_LIMIT)
        .read_to_end(&mut buf)
        .map_err(|e| {
            warn!(
                "FFmpeg AAC capability probe output read failed at {}: {}",
                stdout_path.display(),
                e
            );
        })?;
    let help_stdout = String::from_utf8_lossy(&buf);
    Ok(encoder_help_supports_aac_rc(&help_stdout))
}

/// Encode `0.25s` silence + `1.0s` 1 kHz sine (`48 kHz` mono @ `192k`,
/// `aac_low`, `+faststart`) into a unique temporary MP4 and require exit 0 with
/// output > 1024 bytes within `timeouts.self_test`.
fn ffmpeg_self_test_with_timeouts(
    program: &Path,
    mode: AacEncoderMode,
    timeouts: ProbeTimeouts,
) -> bool {
    let temp_dir = match ProbeTempDir::create("selftest") {
        Ok(dir) => dir,
        Err(e) => {
            warn!(
                "FFmpeg AAC self-test temp dir creation failed for {}: {}",
                program.display(),
                e
            );
            return false;
        }
    };
    let output = crate::win_short_path::to_short_path(&temp_dir.path).join("selftest.mp4");

    let mut args = [
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        SELF_TEST_LAVFI_INPUT,
    ]
    .into_iter()
    .map(OsString::from)
    .collect::<Vec<_>>();
    args.extend(mode.ffmpeg_args().iter().copied().map(OsString::from));
    args.extend(
        [
            "-b:a",
            "192k",
            "-ar",
            "48000",
            "-ac",
            "1",
            "-profile:a",
            "aac_low",
            "-movflags",
            "+faststart",
            "-y",
        ]
        .into_iter()
        .map(OsString::from),
    );
    args.push(output.as_os_str().to_os_string());

    let label = match mode {
        AacEncoderMode::Default => "default AAC self-test",
        AacEncoderMode::NmrAbr => "nmr+abr AAC self-test",
    };
    let Ok(status) = run_bounded_probe(
        program,
        &args,
        None,
        timeouts.self_test,
        timeouts.kill_reap,
        label,
    ) else {
        return false;
    };

    let size = std::fs::metadata(&output).map(|m| m.len()).unwrap_or(0);
    if status.success() && size > SELF_TEST_MIN_OUTPUT_BYTES {
        true
    } else {
        warn!(
            "FFmpeg {} failed for {} (status={}, output_bytes={})",
            label,
            program.display(),
            status,
            size
        );
        false
    }
}

fn validate_single_binary_with_deadline(
    program: &Path,
    timeouts: ProbeTimeouts,
    deadline: Option<Instant>,
) -> Option<AacEncoderMode> {
    if let Some(mode) = cached_validated_mode(program) {
        return Some(mode);
    }
    if ffmpeg_self_test_with_timeouts(program, AacEncoderMode::Default, timeouts) {
        cache_validated_mode(program, AacEncoderMode::Default);
        return Some(AacEncoderMode::Default);
    }
    if deadline.is_some_and(|limit| Instant::now() >= limit) {
        return None;
    }
    if probe_supports_aac_rc(program, timeouts) == Ok(true) {
        if deadline.is_some_and(|limit| Instant::now() >= limit) {
            return None;
        }
        if ffmpeg_self_test_with_timeouts(program, AacEncoderMode::NmrAbr, timeouts) {
            warn!(
                "FFmpeg failed default AAC self-test (#26844) but passed with -aac_coder nmr -aac_rc abr mitigation: {}",
                program.display()
            );
            cache_validated_mode(program, AacEncoderMode::NmrAbr);
            return Some(AacEncoderMode::NmrAbr);
        }
    }
    None
}

/// Probe and resolve the safe [`AacEncoderMode`] for an explicit FFmpeg binary
/// path (regardless of filename).
///
/// Always tests [`AacEncoderMode::Default`] (`-c:a aac`) first; only degrades
/// to [`AacEncoderMode::NmrAbr`] when the default silence-onset self-test fails,
/// `-h encoder=aac` advertises `-aac_rc`, and the `NmrAbr` self-test passes.
/// Transient failures are not cached.
pub fn resolve_ffmpeg_binary(program: &Path) -> ResolvedFfmpeg {
    resolve_ffmpeg_binary_with_timeouts(program, ProbeTimeouts::DEFAULT)
}

fn resolve_ffmpeg_binary_with_timeouts(program: &Path, timeouts: ProbeTimeouts) -> ResolvedFfmpeg {
    if let Some(mode) = cached_validated_mode(program) {
        return ResolvedFfmpeg::new(program.to_path_buf(), mode).with_short_path();
    }
    let _guard = RESOLVE_SERIALIZE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(mode) = cached_validated_mode(program) {
        return ResolvedFfmpeg::new(program.to_path_buf(), mode).with_short_path();
    }
    match validate_single_binary_with_deadline(program, timeouts, None) {
        Some(mode) => ResolvedFfmpeg::new(program.to_path_buf(), mode).with_short_path(),
        None => {
            warn!(
                "FFmpeg binary failed AAC validation; keeping Default mode without caching for {}: subsequent calls will retry",
                program.display()
            );
            ResolvedFfmpeg::with_default_mode(program.to_path_buf()).with_short_path()
        }
    }
}

pub(crate) fn resolve_ffmpeg_binary_with_budget(
    program: &Path,
    budget: Duration,
) -> ResolvedFfmpeg {
    if let Some(mode) = cached_validated_mode(program) {
        return ResolvedFfmpeg::new(program.to_path_buf(), mode).with_short_path();
    }
    let started = Instant::now();
    let timeouts = ProbeTimeouts::capped_to_budget(budget);
    let _guard = RESOLVE_SERIALIZE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(mode) = cached_validated_mode(program) {
        return ResolvedFfmpeg::new(program.to_path_buf(), mode).with_short_path();
    }
    if started.elapsed() >= budget {
        return ResolvedFfmpeg::with_default_mode(program.to_path_buf()).with_short_path();
    }
    match validate_single_binary_with_deadline(program, timeouts, Some(started + budget)) {
        Some(mode) => ResolvedFfmpeg::new(program.to_path_buf(), mode).with_short_path(),
        None => {
            warn!(
                "FFmpeg binary failed AAC validation within {:.2}s budget; keeping Default mode without caching for {}",
                budget.as_secs_f64(),
                program.display()
            );
            ResolvedFfmpeg::with_default_mode(program.to_path_buf()).with_short_path()
        }
    }
}

pub async fn resolve_ffmpeg_binary_async(program: &Path) -> ResolvedFfmpeg {
    let program = program.to_path_buf();
    let fallback = program.clone();
    tokio::task::spawn_blocking(move || resolve_ffmpeg_binary(&program))
        .await
        .unwrap_or_else(|e| {
            warn!(
                "FFmpeg async binary resolution task failed for {}: {}",
                fallback.display(),
                e
            );
            ResolvedFfmpeg::with_default_mode(fallback).with_short_path()
        })
}

pub(crate) async fn resolve_ffmpeg_binary_with_budget_async(
    program: &Path,
    budget: Duration,
) -> ResolvedFfmpeg {
    let program = program.to_path_buf();
    let fallback = program.clone();
    tokio::task::spawn_blocking(move || resolve_ffmpeg_binary_with_budget(&program, budget))
        .await
        .unwrap_or_else(|e| {
            warn!(
                "FFmpeg async budgeted binary resolution task failed for {}: {}",
                fallback.display(),
                e
            );
            ResolvedFfmpeg::with_default_mode(fallback).with_short_path()
        })
}

pub fn find_ffmpeg_path() -> Option<PathBuf> {
    FFMPEG_PATH
        .as_ref()
        .map(|p| crate::win_short_path::to_short_path(p))
}

/// Resolve an existing local FFmpeg binary together with its validated
/// [`AacEncoderMode`], without attempting network downloads or shell config
/// edits on save/stop/recovery paths.
pub fn find_existing_ffmpeg() -> Option<ResolvedFfmpeg> {
    if let Some(cached) = cached_default_ffmpeg() {
        return Some(cached);
    }
    let _guard = RESOLVE_SERIALIZE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(cached) = cached_default_ffmpeg() {
        return Some(cached);
    }

    let Some(primary) = find_ffmpeg_path_internal(false) else {
        let mut cache = RESOLVED_EXISTING_FFMPEG
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *cache = None;
        return None;
    };
    let system_alt = system_ffmpeg_excluding(&primary);
    let (raw_resolved, is_validated) =
        resolve_candidates_with_timeouts(primary.clone(), system_alt, ProbeTimeouts::DEFAULT);
    let resolved = raw_resolved.with_short_path();

    let mut cache = RESOLVED_EXISTING_FFMPEG
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if is_validated {
        if let (Some(primary_fingerprint), Some(resolved_fingerprint)) = (
            BinaryFingerprint::of(&primary),
            BinaryFingerprint::of(&resolved.path),
        ) {
            *cache = Some(CachedDefaultFfmpeg {
                primary_path: primary,
                primary_fingerprint,
                resolved_fingerprint,
                resolved: resolved.clone(),
            });
        } else {
            *cache = None;
        }
    } else {
        *cache = None;
    }

    Some(resolved)
}

/// Async non-blocking wrapper around [`find_existing_ffmpeg`] so cold-start
/// probe/self-test subprocesses never block Tokio runtime worker threads.
pub async fn find_existing_ffmpeg_async() -> Option<ResolvedFfmpeg> {
    tokio::task::spawn_blocking(find_existing_ffmpeg)
        .await
        .unwrap_or_else(|e| {
            warn!("FFmpeg async resolution task failed: {}", e);
            None
        })
}

/// 保存/停止链路只查找已存在的二进制，绝不在停止时联网下载或改 shell 配置。
pub fn find_existing_ffmpeg_path() -> Option<PathBuf> {
    find_existing_ffmpeg().map(|resolved| resolved.path)
}

pub async fn find_existing_ffmpeg_path_async() -> Option<PathBuf> {
    find_existing_ffmpeg_async()
        .await
        .map(|resolved| resolved.path)
}

/// Cross-platform candidate selection:
/// 1. `primary` with [`AacEncoderMode::Default`] (`-c:a aac`) — zero quality change
///    for patched 9.1+/master (`b26a28e9f1`) and <= 9.0.x builds.
/// 2. `system_alt` with [`AacEncoderMode::Default`] — prefer a healthy default
///    system FFmpeg over degraded ABR if `primary` failed the default test.
/// 3. `primary` with [`AacEncoderMode::NmrAbr`] (only if `-h encoder=aac`
///    advertises `-aac_rc` and the `NmrAbr` self-test passes).
/// 4. `system_alt` with [`AacEncoderMode::NmrAbr`] (same check).
/// 5. Uncached `(primary, Default)` fallback so caller error diagnostics and
///    WAV `recoverable` preservation semantics remain intact while allowing
///    subsequent calls to re-probe.
fn resolve_candidates_with_timeouts(
    primary: PathBuf,
    system_alt: Option<PathBuf>,
    timeouts: ProbeTimeouts,
) -> (ResolvedFfmpeg, bool) {
    match cached_validated_mode(&primary) {
        Some(AacEncoderMode::Default) => {
            return (ResolvedFfmpeg::new(primary, AacEncoderMode::Default), true);
        }
        None => {
            if ffmpeg_self_test_with_timeouts(&primary, AacEncoderMode::Default, timeouts) {
                cache_validated_mode(&primary, AacEncoderMode::Default);
                info!(
                    "FFmpeg self-test passed: {} (aac_mode=Default)",
                    primary.display()
                );
                return (ResolvedFfmpeg::new(primary, AacEncoderMode::Default), true);
            }
            warn!(
                "Primary FFmpeg failed default AAC self-test: {}",
                primary.display()
            );
        }
        Some(AacEncoderMode::NmrAbr) => {
            // `primary` already required `NmrAbr` on an earlier probe; still check
            // whether an alternate system FFmpeg can run cleanly in `Default` mode
            // before settling on `NmrAbr`.
        }
    }

    if let Some(ref system) = system_alt {
        let system_default_ok = match cached_validated_mode(system) {
            Some(AacEncoderMode::Default) => true,
            Some(AacEncoderMode::NmrAbr) => false,
            None => {
                let ok = ffmpeg_self_test_with_timeouts(system, AacEncoderMode::Default, timeouts);
                if ok {
                    cache_validated_mode(system, AacEncoderMode::Default);
                }
                ok
            }
        };
        if system_default_ok {
            warn!(
                "Falling back to system FFmpeg after primary default AAC self-test failure: {} (aac_mode=Default)",
                system.display()
            );
            return (
                ResolvedFfmpeg::new(system.clone(), AacEncoderMode::Default),
                true,
            );
        }
        warn!(
            "System FFmpeg also failed default AAC self-test: {}",
            system.display()
        );
    }

    let primary_nmr_abr_ok = match cached_validated_mode(&primary) {
        Some(AacEncoderMode::NmrAbr) => true,
        Some(AacEncoderMode::Default) => unreachable!("handled above"),
        None => {
            let ok = probe_supports_aac_rc(&primary, timeouts) == Ok(true)
                && ffmpeg_self_test_with_timeouts(&primary, AacEncoderMode::NmrAbr, timeouts);
            if ok {
                cache_validated_mode(&primary, AacEncoderMode::NmrAbr);
            }
            ok
        }
    };
    if primary_nmr_abr_ok {
        warn!(
            "Primary FFmpeg failed default AAC self-test (#26844) but passed with -aac_coder nmr -aac_rc abr mitigation: {}",
            primary.display()
        );
        return (ResolvedFfmpeg::new(primary, AacEncoderMode::NmrAbr), true);
    }

    if let Some(system) = system_alt {
        let system_nmr_abr_ok = match cached_validated_mode(&system) {
            Some(AacEncoderMode::NmrAbr) => true,
            Some(AacEncoderMode::Default) => false,
            None => {
                let ok = probe_supports_aac_rc(&system, timeouts) == Ok(true)
                    && ffmpeg_self_test_with_timeouts(&system, AacEncoderMode::NmrAbr, timeouts);
                if ok {
                    cache_validated_mode(&system, AacEncoderMode::NmrAbr);
                }
                ok
            }
        };
        if system_nmr_abr_ok {
            warn!(
                "Falling back to system FFmpeg with -aac_coder nmr -aac_rc abr mitigation: {}",
                system.display()
            );
            return (ResolvedFfmpeg::new(system, AacEncoderMode::NmrAbr), true);
        }
        error!("System FFmpeg also failed AAC self-test: {}", system.display());
    }

    // Keep primary path for diagnostics and recoverable WAV preservation,
    // without caching the failure so subsequent attempts can re-probe.
    error!(
        "No FFmpeg passed AAC self-test; keeping primary path without caching for diagnostics: {}",
        primary.display()
    );
    (ResolvedFfmpeg::with_default_mode(primary), false)
}

fn system_ffmpeg_excluding(primary: &Path) -> Option<PathBuf> {
    let candidate = which(EXECUTABLE_NAME).ok()?;
    let same = match (candidate.canonicalize(), primary.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => candidate == primary,
    };
    if same {
        None
    } else {
        Some(candidate)
    }
}

fn find_ffmpeg_path_internal(allow_install: bool) -> Option<PathBuf> {
    debug!("Starting search for ffmpeg executable");

    // ============================================================
    // PRIORITY 1: Bundled Binary (Production)
    // ============================================================
    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(exe_folder) = exe_path.parent() {
            let bundled = exe_folder.join(EXECUTABLE_NAME);
            if bundled.exists() && bundled.is_file() {
                debug!("Found bundled ffmpeg: {:?}", bundled);
                return Some(bundled);
            }
        }
    }

    // ============================================================
    // PRIORITY 2: Fallback to Existing Logic
    // ============================================================

    // Check if `ffmpeg` is in the PATH environment variable
    if let Ok(path) = which(EXECUTABLE_NAME) {
        debug!("Found ffmpeg in PATH: {:?}", path);
        return Some(path);
    }
    debug!("ffmpeg not found in PATH");

    // Check in $HOME/.local/bin on macOS
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            let local_bin = PathBuf::from(home).join(".local").join("bin");
            debug!("Checking $HOME/.local/bin: {:?}", local_bin);
            let ffmpeg_in_local_bin = local_bin.join(EXECUTABLE_NAME);
            if ffmpeg_in_local_bin.exists() {
                debug!(
                    "Found ffmpeg in $HOME/.local/bin: {:?}",
                    ffmpeg_in_local_bin
                );
                return Some(ffmpeg_in_local_bin);
            }
            debug!("ffmpeg not found in $HOME/.local/bin");
        }
    }

    // Check in current working directory
    if let Ok(cwd) = std::env::current_dir() {
        debug!("Current working directory: {:?}", cwd);
        let ffmpeg_in_cwd = cwd.join(EXECUTABLE_NAME);
        if ffmpeg_in_cwd.is_file() && ffmpeg_in_cwd.exists() {
            debug!(
                "Found ffmpeg in current working directory: {:?}",
                ffmpeg_in_cwd
            );
            return Some(ffmpeg_in_cwd);
        }
        debug!("ffmpeg not found in current working directory");
    }

    // Check in the same folder as the executable
    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(exe_folder) = exe_path.parent() {
            debug!("Executable folder: {:?}", exe_folder);

            // Platform-specific checks
            #[cfg(target_os = "macos")]
            {
                let resources_folder = exe_folder.join("../Resources");
                debug!("Resources folder: {:?}", resources_folder);
                let ffmpeg_in_resources = resources_folder.join(EXECUTABLE_NAME);
                if ffmpeg_in_resources.exists() {
                    debug!(
                        "Found ffmpeg in Resources folder: {:?}",
                        ffmpeg_in_resources
                    );
                    return Some(ffmpeg_in_resources);
                }
                debug!("ffmpeg not found in Resources folder");
            }

            #[cfg(target_os = "linux")]
            {
                let lib_folder = exe_folder.join("lib");
                debug!("Lib folder: {:?}", lib_folder);
                let ffmpeg_in_lib = lib_folder.join(EXECUTABLE_NAME);
                if ffmpeg_in_lib.exists() {
                    debug!("Found ffmpeg in lib folder: {:?}", ffmpeg_in_lib);
                    return Some(ffmpeg_in_lib);
                }
                debug!("ffmpeg not found in lib folder");
            }
        }
    }

    if !allow_install {
        if let Ok(installation_dir) = sidecar_dir() {
            let direct = installation_dir.join(EXECUTABLE_NAME);
            if direct.is_file() {
                debug!("Found existing sidecar ffmpeg: {:?}", direct);
                return Some(direct);
            }
            #[cfg(windows)]
            if let Ok(entries) = std::fs::read_dir(&installation_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        for candidate in [
                            path.join("bin").join(EXECUTABLE_NAME),
                            path.join(EXECUTABLE_NAME),
                        ] {
                            if candidate.is_file() {
                                return Some(candidate);
                            }
                        }
                    }
                }
            }
        }
        debug!("ffmpeg not found locally; save path will not attempt installation");
        return None;
    }

    debug!("ffmpeg not found. installing...");

    if let Err(error) = handle_ffmpeg_installation() {
        error!("failed to install ffmpeg: {}", error);
        return None;
    }

    if let Ok(path) = which(EXECUTABLE_NAME) {
        debug!("found ffmpeg after installation: {:?}", path);
        return Some(path);
    }

    let installation_dir = sidecar_dir().map_err(|e| e.to_string()).unwrap();
    let ffmpeg_in_installation = installation_dir.join(EXECUTABLE_NAME);
    if ffmpeg_in_installation.is_file() {
        debug!("found ffmpeg in directory: {:?}", ffmpeg_in_installation);
        return Some(ffmpeg_in_installation);
    }

    // Windows often has nested structure like ffmpeg-6.0-full_build/bin/ffmpeg.exe
    #[cfg(windows)]
    {
        debug!("Searching for nested ffmpeg in {:?}", installation_dir);
        if let Ok(entries) = std::fs::read_dir(&installation_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    // Check bin/ffmpeg.exe
                    let bin_ffmpeg = path.join("bin").join(EXECUTABLE_NAME);
                    if bin_ffmpeg.exists() {
                        debug!("found ffmpeg in nested bin: {:?}", bin_ffmpeg);
                        return Some(bin_ffmpeg);
                    }
                    // Check root of subdir
                    let root_ffmpeg = path.join(EXECUTABLE_NAME);
                    if root_ffmpeg.exists() {
                        debug!("found ffmpeg in nested root: {:?}", root_ffmpeg);
                        return Some(root_ffmpeg);
                    }
                }
            }
        }
    }

    error!("ffmpeg not found even after installation");
    None // Return None if ffmpeg is not found
}

fn handle_ffmpeg_installation() -> Result<(), anyhow::Error> {
    if ffmpeg_is_installed() {
        debug!("ffmpeg is already installed");
        return Ok(());
    }

    debug!("ffmpeg not found. installing...");
    match check_latest_version() {
        Ok(version) => debug!("latest version: {}", version),
        Err(e) => debug!("skipping version check due to error: {e}"),
    }

    let download_url = ffmpeg_download_url()?;
    let destination = get_ffmpeg_install_dir()?;

    debug!("downloading from: {:?}", download_url);
    let archive_path = download_ffmpeg_package(download_url, &destination)?;
    debug!("downloaded package: {:?}", archive_path);

    debug!("extracting...");
    unpack_ffmpeg(&archive_path, &destination)?;

    let version = ffmpeg_version()?;

    debug!("done! installed ffmpeg version {}", version);
    Ok(())
}

#[cfg(target_os = "macos")]
fn get_ffmpeg_install_dir() -> Result<PathBuf, anyhow::Error> {
    let home = dirs::home_dir().ok_or_else(|| anyhow::anyhow!("couldn't find home directory"))?;

    let local_bin = home.join(".local").join("bin");

    // Create directory if it doesn't exist
    if !local_bin.exists() {
        debug!("creating .local/bin directory");
        std::fs::create_dir_all(&local_bin)?;

        // Check both .bashrc and .zshrc
        let shell_configs = vec![
            home.join(".bashrc"),
            home.join(".bash_profile"), // macOS often uses .bash_profile instead of .bashrc
            home.join(".zshrc"),
        ];

        for config in shell_configs {
            if config.exists() {
                let content = std::fs::read_to_string(&config)?;
                if !content.contains(".local/bin") {
                    debug!("adding .local/bin to PATH in {:?}", config);
                    std::fs::write(
                        config,
                        format!("{}\nexport PATH=\"$HOME/.local/bin:$PATH\"\n", content),
                    )?;
                }
            }
        }
    }

    Ok(local_bin)
}

// For other platforms, keep your existing installation directory logic
#[cfg(not(target_os = "macos"))]
fn get_ffmpeg_install_dir() -> Result<PathBuf, anyhow::Error> {
    // Your existing logic for other platforms
    sidecar_dir().map_err(|e| anyhow::anyhow!(e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    const FAST_TEST_TIMEOUTS: ProbeTimeouts = ProbeTimeouts {
        self_test: Duration::from_millis(250),
        help_probe: Duration::from_millis(500),
        kill_reap: Duration::from_millis(250),
    };

    #[cfg(windows)]
    const FAST_TEST_TIMEOUTS: ProbeTimeouts = ProbeTimeouts {
        self_test: Duration::from_millis(2000),
        help_probe: Duration::from_millis(2000),
        kill_reap: Duration::from_millis(500),
    };

    #[cfg(unix)]
    fn write_executable_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;

        let path = dir.join(name);
        let tmp = dir.join(format!(".{name}.{}.tmp", Uuid::new_v4()));
        let mut file = std::fs::File::create(&tmp).unwrap();
        file.write_all(body.as_bytes()).unwrap();
        file.sync_all().unwrap();
        let mut perms = file.metadata().unwrap().permissions();
        perms.set_mode(0o755);
        file.set_permissions(perms).unwrap();
        drop(file);
        std::fs::rename(&tmp, &path).unwrap();
        path
    }

    #[cfg(windows)]
    fn write_executable_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let script_name = if name.ends_with(".cmd") || name.ends_with(".bat") {
            name.to_string()
        } else {
            format!("{name}.cmd")
        };
        let path = dir.join(script_name);
        std::fs::write(&path, body).unwrap();
        path
    }

    /// Build a cross-platform fake FFmpeg script for behavioural unit tests.
    fn make_fake_ffmpeg(
        dir: &Path,
        stem: &str,
        advertises_aac_rc: bool,
        rejects_aac_rc_with_exit_8: bool,
        default_encode_succeeds: bool,
        default_encode_hangs: bool,
        nmr_abr_encode_succeeds: bool,
        help_call_marker: Option<&Path>,
    ) -> PathBuf {
        #[cfg(unix)]
        {
            let help_marker_cmd = help_call_marker
                .map(|m| format!(": > '{}'\n", m.display()))
                .unwrap_or_default();
            let help_line = if advertises_aac_rc {
                "  -aac_rc            <int>        E...A...... Rate-control mode (NMR coder)\n"
            } else {
                "  -aac_coder         <int>        E...A...... Coding algorithm (default twoloop)\n"
            };
            let reject_block = if rejects_aac_rc_with_exit_8 {
                "case \"$*\" in\n  *-aac_rc*) echo \"Unrecognized option 'aac_rc'.\" >&2; exit 8 ;;\nesac\n"
            } else {
                ""
            };
            let default_action = if default_encode_succeeds {
                "dd if=/dev/zero of=\"$last\" bs=2048 count=1 2>/dev/null; exit 0"
            } else if default_encode_hangs {
                "dd if=/dev/zero of=\"$last\" bs=44 count=1 2>/dev/null; exec /bin/sleep 30"
            } else {
                "dd if=/dev/zero of=\"$last\" bs=44 count=1 2>/dev/null; exit 1"
            };
            let nmr_abr_action = if nmr_abr_encode_succeeds {
                "dd if=/dev/zero of=\"$last\" bs=2048 count=1 2>/dev/null; exit 0"
            } else {
                "exit 1"
            };
            let script = format!(
                "#!/bin/sh\n{reject_block}case \"$*\" in\n  *\"encoder=aac\"*)\n    {help_marker_cmd}printf '%s' '{help_line}'\n    exit 0\n    ;;\nesac\nfor arg in \"$@\"; do last=\"$arg\"; done\ncase \"$*\" in\n  *\"-aac_coder nmr -aac_rc abr\"*)\n    {nmr_abr_action}\n    ;;\n  *)\n    {default_action}\n    ;;\nesac\n"
            );
            write_executable_script(dir, stem, &script)
        }
        #[cfg(windows)]
        {
            let help_marker_cmd = help_call_marker
                .map(|m| format!("echo called > \"{}\"\r\n", m.display()))
                .unwrap_or_default();
            let help_line = if advertises_aac_rc {
                "echo   -aac_rc            ^<int^>        E...A...... Rate-control mode"
            } else {
                "echo   -aac_coder         ^<int^>        E...A...... Coding algorithm"
            };
            let reject_block = if rejects_aac_rc_with_exit_8 {
                "echo %* | findstr /C:\"-aac_rc\" >nul && exit /b 8\r\n"
            } else {
                ""
            };
            let write_2kb =
                "(for /L %%i in (1,1,40) do @echo 0123456789012345678901234567890123456789) > \"!LAST!\"";
            let write_44b = "<nul set /p =01234567890123456789012345678901234567890123> \"!LAST!\"";
            let default_action = if default_encode_succeeds {
                format!("{write_2kb}\r\nexit /b 0")
            } else if default_encode_hangs {
                format!("{write_44b}\r\nping -n 30 127.0.0.1 >nul\r\nexit /b 1")
            } else {
                format!("{write_44b}\r\nexit /b 1")
            };
            let nmr_abr_action = if nmr_abr_encode_succeeds {
                format!("{write_2kb}\r\nexit /b 0")
            } else {
                "exit /b 1".to_string()
            };
            let script = format!(
                "@echo off\r\nsetlocal EnableDelayedExpansion\r\n{reject_block}echo %* | findstr /C:\"encoder=aac\" >nul\r\nif !errorlevel! equ 0 (\r\n{help_marker_cmd}{help_line}\r\nexit /b 0\r\n)\r\nfor %%A in (%*) do set \"LAST=%%~A\"\r\necho %* | findstr /C:\"-aac_coder nmr -aac_rc abr\" >nul\r\nif !errorlevel! equ 0 (\r\n{nmr_abr_action}\r\n)\r\n{default_action}\r\n"
            );
            write_executable_script(dir, stem, &script)
        }
    }

    #[test]
    fn encoder_help_detects_leading_aac_rc_option() {
        let help_9_1 = "\
AAC encoder AVOptions:
  -aac_coder         <int>        E...A...... Coding algorithm (from 0 to 2) (default nmr)
     twoloop         0            E...A...... Two loop searching method
     fast            1            E...A...... Fast search
     nmr             2            E...A...... Noise-to-mask ratio scalefactor trellis
  -aac_rc            <int>        E...A...... Rate-control mode (NMR coder) (from 0 to 1) (default cbr)
     cbr             0            E...A...... Constant bitrate (corridor + leaky bucket)
     abr             1            E...A...... Average bitrate (constant-quality target, slow rate servo)
";
        assert!(encoder_help_supports_aac_rc(help_9_1));
        assert_eq!(
            AacEncoderMode::NmrAbr.ffmpeg_args(),
            &["-c:a", "aac", "-aac_coder", "nmr", "-aac_rc", "abr"]
        );

        let help_9_0 = "\
AAC encoder AVOptions:
  -aac_coder         <int>        E...A...... Coding algorithm (from 0 to 1) (default twoloop)
     twoloop         0            E...A...... Two loop searching method
     fast            1            E...A...... Fast search
  -aac_pce           <boolean>    E...A...... Forces the use of PCEs (default false)
";
        assert!(!encoder_help_supports_aac_rc(help_9_0));
        assert_eq!(AacEncoderMode::Default.ffmpeg_args(), &["-c:a", "aac"]);

        let mid_line_mention = "  -aac_coder  <int>  description mentioning -aac_rc mid-line\n";
        assert!(!encoder_help_supports_aac_rc(mid_line_mention));
    }

    #[test]
    fn grandchild_inheriting_stdout_does_not_block_probe_after_child_exit() {
        let temp = tempfile::tempdir().unwrap();

        #[cfg(unix)]
        let (fail_script, ok_script, pid_files) = {
            let pid1 = temp.path().join("grandchild_fail.pid");
            let pid2 = temp.path().join("grandchild_ok.pid");
            let fail = write_executable_script(
                temp.path(),
                "ffmpeg-grandchild-fail",
                &format!(
                    "#!/bin/sh\n(/bin/sleep 20) &\necho $! > '{}'\nexit 1\n",
                    pid1.display()
                ),
            );
            let ok = write_executable_script(
                temp.path(),
                "ffmpeg-grandchild-ok",
                &format!(
                    "#!/bin/sh\nprintf '  -aac_rc            <int>        E...A......\\n'\n(/bin/sleep 20) &\necho $! > '{}'\nexit 0\n",
                    pid2.display()
                ),
            );
            (fail, ok, vec![pid1, pid2])
        };

        #[cfg(windows)]
        let (fail_script, ok_script, waitfor_signal) = {
            // Note: `waitfor.exe` only accepts alphanumeric [a-zA-Z0-9] signal
            // names (underscores/hyphens fail immediately). Redirect only stderr
            // (`2>nul`), NOT stdout (`>nul`), so the background `waitfor.exe`
            // grandchild genuinely keeps the inherited `encoder_help.txt` stdout
            // handle open for up to 15s while staying silent on stdout.
            let signal = format!("voxgc{}", std::process::id());
            let fail = write_executable_script(
                temp.path(),
                "ffmpeg-grandchild-fail",
                &format!(
                    "@echo off\r\nstart /b waitfor /t 15 {signal} 2>nul\r\nexit /b 1\r\n"
                ),
            );
            let ok = write_executable_script(
                temp.path(),
                "ffmpeg-grandchild-ok",
                &format!(
                    "@echo off\r\necho   -aac_rc            ^<int^>        E...A......\r\nstart /b waitfor /t 15 {signal} 2>nul\r\nexit /b 0\r\n"
                ),
            );
            (fail, ok, signal)
        };

        let started = Instant::now();
        assert_eq!(probe_supports_aac_rc(&fail_script, ProbeTimeouts::DEFAULT), Err(()));
        let resolved = resolve_ffmpeg_binary(&fail_script);
        assert_eq!(resolved.aac_mode, AacEncoderMode::Default);
        assert_eq!(cached_validated_mode(&fail_script), None);

        assert_eq!(
            probe_supports_aac_rc(&ok_script, ProbeTimeouts::DEFAULT),
            Ok(true)
        );
        let elapsed = started.elapsed();

        #[cfg(unix)]
        for pid_file in pid_files {
            if let Ok(raw) = std::fs::read_to_string(pid_file) {
                let pid = raw.trim();
                if !pid.is_empty() {
                    let _ = Command::new("kill").args(["-9", pid]).status();
                }
            }
        }
        #[cfg(windows)]
        {
            let _ = Command::new("waitfor")
                .args(["/si", &waitfor_signal])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }

        #[cfg(unix)]
        let max_elapsed = Duration::from_millis(1500);
        #[cfg(windows)]
        let max_elapsed = Duration::from_secs(5);

        assert!(
            elapsed < max_elapsed,
            "probe blocked on grandchild stdout fd for {elapsed:?} (limit {max_elapsed:?})"
        );
    }

    #[test]
    fn patched_ffmpeg_with_aac_rc_that_passes_default_self_test_keeps_default_mode() {
        let temp = tempfile::tempdir().unwrap();
        let help_marker = temp.path().join("help_was_called");
        // Simulates official b26a28e9f1 / master: advertises -aac_rc AND
        // passes default `-c:a aac` silence-onset self-test without hanging.
        let patched = make_fake_ffmpeg(
            temp.path(),
            "ffmpeg",
            true,
            false,
            true,
            false,
            true,
            Some(&help_marker),
        );

        let resolved = resolve_ffmpeg_binary(&patched);
        assert_eq!(resolved.aac_mode, AacEncoderMode::Default);
        assert_eq!(resolved.aac_codec_args(), &["-c:a", "aac"]);
        assert_eq!(
            cached_validated_mode(&patched),
            Some(AacEncoderMode::Default)
        );
        assert!(
            !help_marker.exists(),
            "default self-test passed; -h encoder=aac should not even be spawned"
        );
    }

    #[test]
    fn renamed_unpatched_ffmpeg9_failing_default_degrades_to_nmr_abr() {
        let temp = tempfile::tempdir().unwrap();
        // Counterexample 5a: non-standard binary stem `ffmpeg9` (which failed
        // v1's `looks_like_ffmpeg_binary` heuristic).
        // Variant 1: genuinely hangs at 44 bytes on default `-c:a aac` until
        // killed by timeout, advertises `-aac_rc`, passes `NmrAbr`.
        let hanging_ffmpeg9 = make_fake_ffmpeg(
            temp.path(),
            "ffmpeg9",
            true,
            false,
            false,
            true,
            true,
            None,
        );
        let resolved_hanging =
            resolve_ffmpeg_binary_with_timeouts(&hanging_ffmpeg9, FAST_TEST_TIMEOUTS);
        assert_eq!(resolved_hanging.aac_mode, AacEncoderMode::NmrAbr);
        assert_eq!(
            resolved_hanging.aac_codec_args(),
            &["-c:a", "aac", "-aac_coder", "nmr", "-aac_rc", "abr"]
        );

        // Variant 2: exercises the public `resolve_ffmpeg_binary` entrypoint directly.
        let sub = temp.path().join("public_entrypoint");
        std::fs::create_dir_all(&sub).unwrap();
        let public_ffmpeg9 = make_fake_ffmpeg(
            &sub,
            "ffmpeg9",
            true,
            false,
            false,
            false,
            true,
            None,
        );
        let resolved_public = resolve_ffmpeg_binary(&public_ffmpeg9);
        assert_eq!(resolved_public.aac_mode, AacEncoderMode::NmrAbr);
        assert_eq!(
            cached_validated_mode(&public_ffmpeg9),
            Some(AacEncoderMode::NmrAbr)
        );
    }

    #[test]
    fn non_ffmpeg_wrapper_around_older_ffmpeg_never_inherits_cached_9_1_mode() {
        let temp = tempfile::tempdir().unwrap();
        // First, populate cache with an unpatched 9.1 binary (NmrAbr).
        let host_9_1 = make_fake_ffmpeg(
            temp.path(),
            "ffmpeg",
            true,
            false,
            false,
            false,
            true,
            None,
        );
        assert_eq!(
            resolve_ffmpeg_binary(&host_9_1).aac_mode,
            AacEncoderMode::NmrAbr
        );

        // Unprobed test paths also stay on Default instead of inheriting `host_9_1`'s mode.
        let unprobed_wrapper = temp.path().join(".tmp_unprobed_wrapper");
        std::fs::write(&unprobed_wrapper, b"#!/bin/sh\nexit 0\n").unwrap();
        assert_eq!(
            ResolvedFfmpeg::for_test_path(unprobed_wrapper).aac_mode,
            AacEncoderMode::Default
        );
        assert_eq!(
            ResolvedFfmpeg::for_test_path(host_9_1).aac_mode,
            AacEncoderMode::NmrAbr
        );

        // Counterexample 5b: non-`ffmpeg*` temp wrapper around FFmpeg 8.0
        // (exits 8 if `-aac_rc` is passed, succeeds with plain `-c:a aac`).
        let wrapper_8_0 = make_fake_ffmpeg(
            temp.path(),
            ".tmp_wrapper_8_0",
            false,
            true,
            true,
            false,
            false,
            None,
        );
        let resolved_wrapper = resolve_ffmpeg_binary(&wrapper_8_0);
        assert_eq!(resolved_wrapper.aac_mode, AacEncoderMode::Default);
        assert_eq!(resolved_wrapper.aac_codec_args(), &["-c:a", "aac"]);
        assert_eq!(
            cached_validated_mode(&wrapper_8_0),
            Some(AacEncoderMode::Default)
        );
    }

    #[test]
    fn candidate_resolution_prefers_healthy_default_system_ffmpeg_before_nmr_abr_degradation() {
        let temp = tempfile::tempdir().unwrap();

        // Tier A: primary is unpatched 9.1 (fails Default, passes NmrAbr),
        // system_alt is healthy 9.0 / patched 9.1 (passes Default).
        // Must prefer system_alt with Default over degraded NmrAbr!
        let dir_a = temp.path().join("tier_a");
        std::fs::create_dir_all(&dir_a).unwrap();
        let primary_9_1 =
            make_fake_ffmpeg(&dir_a, "bundled_ffmpeg", true, false, false, false, true, None);
        let system_healthy =
            make_fake_ffmpeg(&dir_a, "system_ffmpeg", false, true, true, false, false, None);
        let (resolved_a, validated_a) = resolve_candidates_with_timeouts(
            primary_9_1.clone(),
            Some(system_healthy.clone()),
            FAST_TEST_TIMEOUTS,
        );
        assert!(validated_a);
        assert_eq!(resolved_a.path, system_healthy);
        assert_eq!(resolved_a.aac_mode, AacEncoderMode::Default);

        // Tier B: primary is unpatched 9.1 and no healthy Default system_alt exists ->
        // degrades primary to NmrAbr.
        let dir_b = temp.path().join("tier_b");
        std::fs::create_dir_all(&dir_b).unwrap();
        let primary_only_9_1 =
            make_fake_ffmpeg(&dir_b, "bundled_ffmpeg", true, false, false, false, true, None);
        let (resolved_b, validated_b) =
            resolve_candidates_with_timeouts(primary_only_9_1.clone(), None, FAST_TEST_TIMEOUTS);
        assert!(validated_b);
        assert_eq!(resolved_b.path, primary_only_9_1);
        assert_eq!(resolved_b.aac_mode, AacEncoderMode::NmrAbr);

        // Tier C: primary is completely broken (8.0 failing Default, no -aac_rc)
        // and system_alt is unpatched 9.1 -> falls back to system_alt with NmrAbr.
        let dir_c = temp.path().join("tier_c");
        std::fs::create_dir_all(&dir_c).unwrap();
        let primary_broken =
            make_fake_ffmpeg(&dir_c, "bundled_broken", false, true, false, false, false, None);
        let system_9_1 =
            make_fake_ffmpeg(&dir_c, "system_9_1", true, false, false, false, true, None);
        let (resolved_c, validated_c) = resolve_candidates_with_timeouts(
            primary_broken,
            Some(system_9_1.clone()),
            FAST_TEST_TIMEOUTS,
        );
        assert!(validated_c);
        assert_eq!(resolved_c.path, system_9_1);
        assert_eq!(resolved_c.aac_mode, AacEncoderMode::NmrAbr);

        // Tier D: all candidates fail -> returns unvalidated `(primary, Default)`
        // without caching the failure.
        let dir_d = temp.path().join("tier_d");
        std::fs::create_dir_all(&dir_d).unwrap();
        let both_broken_1 =
            make_fake_ffmpeg(&dir_d, "broken_1", false, false, false, false, false, None);
        let both_broken_2 =
            make_fake_ffmpeg(&dir_d, "broken_2", true, false, false, false, false, None);
        let (resolved_d, validated_d) = resolve_candidates_with_timeouts(
            both_broken_1.clone(),
            Some(both_broken_2.clone()),
            FAST_TEST_TIMEOUTS,
        );
        assert!(!validated_d);
        assert_eq!(resolved_d.path, both_broken_1);
        assert_eq!(resolved_d.aac_mode, AacEncoderMode::Default);
        assert_eq!(cached_validated_mode(&both_broken_1), None);
        assert_eq!(cached_validated_mode(&both_broken_2), None);
    }

    #[test]
    fn transient_probe_failure_is_not_permanently_cached() {
        let temp = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let target_name = "ffmpeg_retry_target";
        #[cfg(windows)]
        let target_name = "ffmpeg_retry_target.cmd";
        let target_path = temp.path().join(target_name);

        // 1. Missing binary: falls back to Default without caching.
        let missing = resolve_ffmpeg_binary(&target_path);
        assert_eq!(missing.aac_mode, AacEncoderMode::Default);
        assert_eq!(cached_validated_mode(&target_path), None);

        // 2. Broken binary (all probes fail): still not cached!
        let broken = make_fake_ffmpeg(
            temp.path(),
            target_name,
            true,
            false,
            false,
            false,
            false,
            None,
        );
        assert_eq!(broken, target_path);
        let failed = resolve_ffmpeg_binary(&target_path);
        assert_eq!(failed.aac_mode, AacEncoderMode::Default);
        assert_eq!(cached_validated_mode(&target_path), None);

        // 3. Replaced at the exact same path by a working unpatched-9.1 binary:
        // subsequent call re-probes instead of serving a poisoned negative cache.
        let recovered = make_fake_ffmpeg(
            temp.path(),
            target_name,
            true,
            false,
            false,
            false,
            true,
            None,
        );
        assert_eq!(recovered, target_path);
        let resolved = resolve_ffmpeg_binary(&target_path);
        assert_eq!(resolved.aac_mode, AacEncoderMode::NmrAbr);
        assert_eq!(
            cached_validated_mode(&target_path),
            Some(AacEncoderMode::NmrAbr)
        );
    }

    #[tokio::test]
    async fn async_resolution_runs_off_tokio_worker_and_matches_sync() {
        let temp = tempfile::tempdir().unwrap();
        let fake_9_1 = make_fake_ffmpeg(
            temp.path(),
            "ffmpeg_async_9_1",
            true,
            false,
            false,
            false,
            true,
            None,
        );
        let resolved = resolve_ffmpeg_binary_async(&fake_9_1).await;
        assert_eq!(resolved.aac_mode, AacEncoderMode::NmrAbr);

        let budgeted =
            resolve_ffmpeg_binary_with_budget_async(&fake_9_1, Duration::from_secs(5)).await;
        assert_eq!(budgeted.aac_mode, AacEncoderMode::NmrAbr);

        // Also exercise global async discovery (`Some` when FFmpeg is installed, `None` otherwise).
        let _ = find_existing_ffmpeg_async().await;
    }
}
