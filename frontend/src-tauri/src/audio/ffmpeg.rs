use ffmpeg_sidecar::{
    command::ffmpeg_is_installed,
    download::{check_latest_version, download_ffmpeg_package, ffmpeg_download_url, unpack_ffmpeg},
    paths::sidecar_dir,
    version::ffmpeg_version,
};
use log::{debug, error, info, warn};
use once_cell::sync::Lazy;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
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
/// Short negative-cache cooldown when a candidate binary genuinely fails full
/// AAC validation. Suppresses repeated multi-second probe storms across 30s
/// checkpoints and `FinalizeBudget`, while auto-invalidating in 0ms if the
/// binary file on disk is replaced/repaired (`BinaryFingerprint` changes) and
/// retrying automatically once the cooldown expires.
const FAILURE_COOLDOWN_TTL: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, Debug)]
struct ProbeTimeouts {
    default_self_test: Duration,
    help_probe: Duration,
    nmr_self_test: Duration,
    kill_reap: Duration,
}

impl ProbeTimeouts {
    const DEFAULT: Self = Self {
        default_self_test: Duration::from_secs(4),
        help_probe: Duration::from_secs(3),
        nmr_self_test: Duration::from_secs(4),
        kill_reap: Duration::from_millis(500),
    };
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
    fn capture(path: &Path) -> Option<Self> {
        let canonical_path = match path.canonicalize() {
            Ok(canon) => canon,
            Err(_) if path.components().count() == 1 => which(path).ok()?.canonicalize().ok()?,
            Err(_) => return None,
        };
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CachedProbeOutcome {
    Validated(AacEncoderMode),
    FailedCooldown { failed_at: Instant },
}

#[derive(Default)]
struct ProbeCacheState {
    outcomes: HashMap<BinaryFingerprint, CachedProbeOutcome>,
    in_flight: HashSet<BinaryFingerprint>,
}

impl ProbeCacheState {
    fn lookup_fresh(
        &mut self,
        fp: &BinaryFingerprint,
        now: Instant,
        cooldown_ttl: Duration,
    ) -> Option<CachedProbeOutcome> {
        match self.outcomes.get(fp).copied() {
            Some(outcome @ CachedProbeOutcome::Validated(_)) => Some(outcome),
            Some(outcome @ CachedProbeOutcome::FailedCooldown { failed_at }) => {
                if now.saturating_duration_since(failed_at) < cooldown_ttl {
                    Some(outcome)
                } else {
                    self.outcomes.remove(fp);
                    None
                }
            }
            None => None,
        }
    }
}

static FFMPEG_PATH: Lazy<Option<PathBuf>> = Lazy::new(|| find_ffmpeg_path_internal(true));

/// Unified per-fingerprint probe cache and in-flight deduplication table.
///
/// Keyed by [`BinaryFingerprint`] (`canonical_path + len + modified_nanos` +
/// Unix `(dev, ino)`):
/// - Concurrent callers probing the *same* binary coalesce onto one probe via
///   `in_flight` + `Condvar` (with bounded waits for budgeted callers);
/// - Concurrent callers probing *different* binaries never block each other;
/// - Replacing or repairing a binary on disk changes its fingerprint and
///   bypasses any prior `FailedCooldown` entry immediately (0ms).
static PROBE_CACHE: Lazy<(Mutex<ProbeCacheState>, Condvar)> =
    Lazy::new(|| (Mutex::new(ProbeCacheState::default()), Condvar::new()));

struct InFlightGuard {
    fingerprint: Option<BinaryFingerprint>,
}

impl InFlightGuard {
    fn new(fingerprint: BinaryFingerprint) -> Self {
        Self {
            fingerprint: Some(fingerprint),
        }
    }

    fn finish_with_outcome(&mut self, outcome: Option<CachedProbeOutcome>) {
        let Some(fp) = self.fingerprint.take() else {
            return;
        };
        let (lock, cvar) = &*PROBE_CACHE;
        let mut state = lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.in_flight.remove(&fp);
        if let Some(outcome) = outcome {
            state
                .outcomes
                .retain(|k, _| k.canonical_path != fp.canonical_path || k == &fp);
            state.outcomes.insert(fp, outcome);
        }
        cvar.notify_all();
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Some(fp) = self.fingerprint.take() {
            let (lock, cvar) = &*PROBE_CACHE;
            let mut state = lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.in_flight.remove(&fp);
            cvar.notify_all();
        }
    }
}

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
        // Best-effort cleanup: `Drop` must never panic if an outliving Windows
        // grandchild process still holds an inherited handle inside this dir.
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
fn cached_validated_mode(program: &Path) -> Option<AacEncoderMode> {
    let fingerprint = BinaryFingerprint::capture(program)?;
    let (lock, _) = &*PROBE_CACHE;
    let guard = lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match guard.outcomes.get(&fingerprint).copied() {
        Some(CachedProbeOutcome::Validated(mode)) => Some(mode),
        _ => None,
    }
}

#[cfg(test)]
fn is_in_failed_cooldown(program: &Path, cooldown_ttl: Duration) -> bool {
    let Some(fingerprint) = BinaryFingerprint::capture(program) else {
        return false;
    };
    let (lock, _) = &*PROBE_CACHE;
    let mut guard = lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    matches!(
        guard.lookup_fresh(&fingerprint, Instant::now(), cooldown_ttl),
        Some(CachedProbeOutcome::FailedCooldown { .. })
    )
}

#[cfg(test)]
fn is_probe_in_flight(program: &Path) -> bool {
    let Some(fingerprint) = BinaryFingerprint::capture(program) else {
        return false;
    };
    let (lock, _) = &*PROBE_CACHE;
    let guard = lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.in_flight.contains(&fingerprint)
}

/// Send `SIGKILL` / `TerminateProcess` and poll `try_wait` up to `reap_timeout`.
///
/// The reap wait is intentionally bounded so an unkillable kernel D-state
/// process cannot wedge audio save/finalize paths; note that on Unix
/// `std::process::Child::drop` does not call `waitpid`, so in the rare event a
/// `SIGKILL`ed child still has not reaped after `reap_timeout`, its process
/// table entry remains unawaited until D-state clears or the parent exits.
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeExecError {
    MissingBinary,
    SpawnOrIo,
    TimedOut,
}

fn spawn_probe_child(
    program: &Path,
    args: &[OsString],
    stdout_path: Option<&Path>,
    label: &str,
) -> Result<Child, ProbeExecError> {
    #[cfg(unix)]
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
                    return Err(ProbeExecError::SpawnOrIo);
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
                let kind = if e.kind() == std::io::ErrorKind::NotFound
                    && BinaryFingerprint::capture(program).is_none()
                {
                    ProbeExecError::MissingBinary
                } else {
                    ProbeExecError::SpawnOrIo
                };
                warn!(
                    "FFmpeg {} spawn failed for {}: {}",
                    label,
                    program.display(),
                    e
                );
                return Err(kind);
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
) -> Result<ExitStatus, ProbeExecError> {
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
                    return Err(ProbeExecError::TimedOut);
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
                return Err(ProbeExecError::SpawnOrIo);
            }
        }
    }
}

fn probe_supports_aac_rc_step(
    program: &Path,
    timeout: Duration,
    reap_timeout: Duration,
) -> Result<bool, ProbeExecError> {
    let temp_dir = ProbeTempDir::create("aac-help").map_err(|e| {
        warn!(
            "FFmpeg AAC capability probe temp dir creation failed for {}: {}",
            program.display(),
            e
        );
        ProbeExecError::SpawnOrIo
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
        timeout,
        reap_timeout,
        "AAC capability probe",
    )?;
    if !status.success() {
        warn!(
            "FFmpeg AAC capability probe exited with {} for {}",
            status,
            program.display()
        );
        return Ok(false);
    }
    let file = std::fs::File::open(&stdout_path).map_err(|e| {
        warn!(
            "FFmpeg AAC capability probe output open failed at {}: {}",
            stdout_path.display(),
            e
        );
        ProbeExecError::SpawnOrIo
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
            ProbeExecError::SpawnOrIo
        })?;
    let help_stdout = String::from_utf8_lossy(&buf);
    Ok(encoder_help_supports_aac_rc(&help_stdout))
}

/// Encode `0.25s` silence + `1.0s` 1 kHz sine (`48 kHz` mono @ `192k`,
/// `aac_low`, `+faststart`) into a unique temporary MP4 and require exit 0 with
/// output > 1024 bytes within `timeout`.
fn ffmpeg_self_test_step(
    program: &Path,
    mode: AacEncoderMode,
    timeout: Duration,
    reap_timeout: Duration,
) -> Result<bool, ProbeExecError> {
    let temp_dir = ProbeTempDir::create("selftest").map_err(|e| {
        warn!(
            "FFmpeg AAC self-test temp dir creation failed for {}: {}",
            program.display(),
            e
        );
        ProbeExecError::SpawnOrIo
    })?;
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
    let status = run_bounded_probe(program, &args, None, timeout, reap_timeout, label)?;

    let size = std::fs::metadata(&output).map(|m| m.len()).unwrap_or(0);
    if status.success() && size > SELF_TEST_MIN_OUTPUT_BYTES {
        Ok(true)
    } else {
        warn!(
            "FFmpeg {} failed for {} (status={}, output_bytes={})",
            label,
            program.display(),
            status,
            size
        );
        Ok(false)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProbeBudgetExceeded;

enum ProbeAttemptResult {
    Validated(AacEncoderMode),
    FailedCompleted,
    MissingBinary,
    DeadlineExceeded,
}

fn step_timeout(step_limit: Duration, deadline: Option<Instant>) -> Result<(Duration, bool), ()> {
    match deadline {
        None => Ok((step_limit, false)),
        Some(limit) => {
            let now = Instant::now();
            if now >= limit {
                Err(())
            } else {
                let remaining = limit - now;
                if remaining < step_limit {
                    Ok((remaining, true))
                } else {
                    Ok((step_limit, false))
                }
            }
        }
    }
}

/// Run the Default-first probe sequence for a single binary once ownership of
/// its `in_flight` slot has been acquired.
///
/// Requires **2 consecutive completed `Default` self-test failures** before
/// checking `-h encoder=aac` or degrading to [`AacEncoderMode::NmrAbr`], so a
/// single cold-start AV/Gatekeeper/IO hiccup on a healthy binary recovers to
/// `Default` on the immediate confirmation retry instead of caching `NmrAbr`
/// for the whole process. If an external caller `deadline` cuts any step short,
/// returns [`ProbeAttemptResult::DeadlineExceeded`] so neither `NmrAbr` nor
/// `FailedCooldown` is ever written from an incomplete probe.
fn execute_unshared_probe(
    program: &Path,
    timeouts: ProbeTimeouts,
    deadline: Option<Instant>,
) -> ProbeAttemptResult {
    // 1. Default self-test attempt #1.
    let Ok((def1_timeout, def1_clamped)) = step_timeout(timeouts.default_self_test, deadline)
    else {
        return ProbeAttemptResult::DeadlineExceeded;
    };
    match ffmpeg_self_test_step(
        program,
        AacEncoderMode::Default,
        def1_timeout,
        timeouts.kill_reap,
    ) {
        Ok(true) => {
            info!(
                "FFmpeg self-test passed: {} (aac_mode=Default)",
                program.display()
            );
            return ProbeAttemptResult::Validated(AacEncoderMode::Default);
        }
        Err(ProbeExecError::MissingBinary) => return ProbeAttemptResult::MissingBinary,
        Err(ProbeExecError::TimedOut) if def1_clamped => {
            return ProbeAttemptResult::DeadlineExceeded;
        }
        Ok(false) | Err(_) => {
            warn!(
                "FFmpeg default AAC self-test attempt 1/2 failed; running immediate confirmation retry for {}",
                program.display()
            );
        }
    }

    // 2. Immediate confirmation Default self-test attempt #2.
    let Ok((def2_timeout, def2_clamped)) = step_timeout(timeouts.default_self_test, deadline)
    else {
        return ProbeAttemptResult::DeadlineExceeded;
    };
    match ffmpeg_self_test_step(
        program,
        AacEncoderMode::Default,
        def2_timeout,
        timeouts.kill_reap,
    ) {
        Ok(true) => {
            info!(
                "FFmpeg default AAC self-test passed on confirmation retry 2/2 after transient failure: {} (aac_mode=Default)",
                program.display()
            );
            return ProbeAttemptResult::Validated(AacEncoderMode::Default);
        }
        Err(ProbeExecError::MissingBinary) => return ProbeAttemptResult::MissingBinary,
        Err(ProbeExecError::TimedOut) if def2_clamped => {
            return ProbeAttemptResult::DeadlineExceeded;
        }
        Ok(false) | Err(_) => {}
    }

    // 3. Only after 2 consecutive completed Default failures, inspect `-h encoder=aac`.
    let Ok((help_timeout, help_clamped)) = step_timeout(timeouts.help_probe, deadline) else {
        return ProbeAttemptResult::DeadlineExceeded;
    };
    let supports_aac_rc =
        match probe_supports_aac_rc_step(program, help_timeout, timeouts.kill_reap) {
            Ok(supports) => supports,
            Err(ProbeExecError::MissingBinary) => return ProbeAttemptResult::MissingBinary,
            Err(ProbeExecError::TimedOut) if help_clamped => {
                return ProbeAttemptResult::DeadlineExceeded;
            }
            Err(_) => false,
        };
    if !supports_aac_rc {
        return ProbeAttemptResult::FailedCompleted;
    }

    // 4. Validate `-aac_coder nmr -aac_rc abr` mitigation self-test.
    let Ok((nmr_timeout, nmr_clamped)) = step_timeout(timeouts.nmr_self_test, deadline) else {
        return ProbeAttemptResult::DeadlineExceeded;
    };
    match ffmpeg_self_test_step(
        program,
        AacEncoderMode::NmrAbr,
        nmr_timeout,
        timeouts.kill_reap,
    ) {
        Ok(true) => {
            warn!(
                "FFmpeg failed 2 consecutive default AAC self-tests (#26844) but passed with -aac_coder nmr -aac_rc abr mitigation: {}",
                program.display()
            );
            ProbeAttemptResult::Validated(AacEncoderMode::NmrAbr)
        }
        Err(ProbeExecError::MissingBinary) => ProbeAttemptResult::MissingBinary,
        Err(ProbeExecError::TimedOut) if nmr_clamped => ProbeAttemptResult::DeadlineExceeded,
        Ok(false) | Err(_) => ProbeAttemptResult::FailedCompleted,
    }
}

fn probe_binary_with_options(
    program: &Path,
    timeouts: ProbeTimeouts,
    deadline: Option<Instant>,
    cooldown_ttl: Duration,
) -> Result<Option<AacEncoderMode>, ProbeBudgetExceeded> {
    let Some(fingerprint) = BinaryFingerprint::capture(program) else {
        warn!(
            "FFmpeg binary not found on disk during AAC probe (skipping cache): {}",
            program.display()
        );
        return Ok(None);
    };

    let (lock, cvar) = &*PROBE_CACHE;
    let mut state = lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut in_flight_guard = loop {
        let now = Instant::now();
        if let Some(outcome) = state.lookup_fresh(&fingerprint, now, cooldown_ttl) {
            return match outcome {
                CachedProbeOutcome::Validated(mode) => Ok(Some(mode)),
                CachedProbeOutcome::FailedCooldown { .. } => {
                    debug!(
                        "Skipping FFmpeg AAC re-probe during negative cooldown for {}",
                        program.display()
                    );
                    Ok(None)
                }
            };
        }

        if state.in_flight.contains(&fingerprint) {
            match deadline {
                None => {
                    state = cvar
                        .wait_while(state, |s| s.in_flight.contains(&fingerprint))
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
                Some(limit) => {
                    let Some(wait_for) = limit.checked_duration_since(now) else {
                        return Err(ProbeBudgetExceeded);
                    };
                    if wait_for.is_zero() {
                        return Err(ProbeBudgetExceeded);
                    }
                    let (next_state, wait_res) = cvar
                        .wait_timeout_while(state, wait_for, |s| s.in_flight.contains(&fingerprint))
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    state = next_state;
                    if wait_res.timed_out() {
                        if let Some(outcome) =
                            state.lookup_fresh(&fingerprint, Instant::now(), cooldown_ttl)
                        {
                            return match outcome {
                                CachedProbeOutcome::Validated(mode) => Ok(Some(mode)),
                                CachedProbeOutcome::FailedCooldown { .. } => Ok(None),
                            };
                        }
                        return Err(ProbeBudgetExceeded);
                    }
                }
            }
            continue;
        }

        if deadline.is_some_and(|limit| now >= limit) {
            return Err(ProbeBudgetExceeded);
        }

        state.in_flight.insert(fingerprint.clone());
        break InFlightGuard::new(fingerprint.clone());
    };
    drop(state);

    match execute_unshared_probe(program, timeouts, deadline) {
        ProbeAttemptResult::Validated(mode) => {
            in_flight_guard.finish_with_outcome(Some(CachedProbeOutcome::Validated(mode)));
            Ok(Some(mode))
        }
        ProbeAttemptResult::FailedCompleted => {
            in_flight_guard.finish_with_outcome(Some(CachedProbeOutcome::FailedCooldown {
                failed_at: Instant::now(),
            }));
            Ok(None)
        }
        ProbeAttemptResult::MissingBinary => {
            in_flight_guard.finish_with_outcome(None);
            Ok(None)
        }
        ProbeAttemptResult::DeadlineExceeded => {
            in_flight_guard.finish_with_outcome(None);
            Err(ProbeBudgetExceeded)
        }
    }
}

/// Probe and resolve the safe [`AacEncoderMode`] for an explicit FFmpeg binary
/// path (regardless of filename).
///
/// Always tests [`AacEncoderMode::Default`] (`-c:a aac`) first and retries once
/// immediately on initial failure; only degrades to [`AacEncoderMode::NmrAbr`]
/// after 2 consecutive completed default self-test failures when `-h encoder=aac`
/// advertises `-aac_rc` and the `NmrAbr` self-test passes.
pub fn resolve_ffmpeg_binary(program: &Path) -> ResolvedFfmpeg {
    resolve_ffmpeg_binary_with_options(program, ProbeTimeouts::DEFAULT, FAILURE_COOLDOWN_TTL)
}

fn resolve_ffmpeg_binary_with_options(
    program: &Path,
    timeouts: ProbeTimeouts,
    cooldown_ttl: Duration,
) -> ResolvedFfmpeg {
    match probe_binary_with_options(program, timeouts, None, cooldown_ttl) {
        Ok(Some(mode)) => ResolvedFfmpeg::new(program.to_path_buf(), mode).with_short_path(),
        Ok(None) | Err(ProbeBudgetExceeded) => {
            warn!(
                "FFmpeg binary failed AAC validation; keeping Default mode for diagnostics on {}",
                program.display()
            );
            ResolvedFfmpeg::with_default_mode(program.to_path_buf()).with_short_path()
        }
    }
}

/// Budget-bounded variant of [`resolve_ffmpeg_binary`].
///
/// Coalesces same-binary concurrent probes via `Condvar::wait_timeout_while`
/// (different binaries never block each other) and returns `Err` immediately if
/// `budget` is exhausted while waiting or probing, without caching partial
/// probe state.
pub fn try_resolve_ffmpeg_binary_with_budget(
    program: &Path,
    budget: Duration,
) -> Result<ResolvedFfmpeg, String> {
    let deadline = Instant::now() + budget;
    match probe_binary_with_options(
        program,
        ProbeTimeouts::DEFAULT,
        Some(deadline),
        FAILURE_COOLDOWN_TTL,
    ) {
        Ok(Some(mode)) => Ok(ResolvedFfmpeg::new(program.to_path_buf(), mode).with_short_path()),
        Ok(None) => {
            warn!(
                "FFmpeg binary failed AAC validation within {:?} budget; keeping Default mode for {}",
                budget,
                program.display()
            );
            Ok(ResolvedFfmpeg::with_default_mode(program.to_path_buf()).with_short_path())
        }
        Err(ProbeBudgetExceeded) => Err(format!(
            "FFmpeg binary probe timed out after {:?} for {}",
            budget,
            program.display()
        )),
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

pub async fn try_resolve_ffmpeg_binary_with_budget_async(
    program: &Path,
    budget: Duration,
) -> Result<ResolvedFfmpeg, String> {
    let program = program.to_path_buf();
    let display = program.display().to_string();
    tokio::task::spawn_blocking(move || try_resolve_ffmpeg_binary_with_budget(&program, budget))
        .await
        .map_err(|e| format!("FFmpeg async binary probe task failed for {display}: {e}"))?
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
    let primary = find_ffmpeg_path_internal(false)?;
    let system_alt = system_ffmpeg_excluding(&primary);
    let (resolved, _) = resolve_candidates_with_options(
        primary,
        system_alt,
        ProbeTimeouts::DEFAULT,
        FAILURE_COOLDOWN_TTL,
    );
    Some(resolved.with_short_path())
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

/// Cross-platform candidate selection backed by the unified [`PROBE_CACHE`]:
/// 1. `primary` with [`AacEncoderMode::Default`] (`-c:a aac`) — zero quality change
///    for patched 9.1+/master (`b26a28e9f1`) and <= 9.0.x builds.
/// 2. `system_alt` with [`AacEncoderMode::Default`] — prefer a healthy default
///    system FFmpeg over degraded ABR if `primary` failed default validation.
/// 3. `primary` with [`AacEncoderMode::NmrAbr`] (after 2 consecutive default
///    failures, leading `-aac_rc` in `-h encoder=aac`, and passing `NmrAbr`).
/// 4. `system_alt` with [`AacEncoderMode::NmrAbr`] (same check).
/// 5. `(primary, Default)` diagnostic fallback (with per-fingerprint
///    `FailedCooldown` suppressing repeated probe cascades for `cooldown_ttl`).
fn resolve_candidates_with_options(
    primary: PathBuf,
    system_alt: Option<PathBuf>,
    timeouts: ProbeTimeouts,
    cooldown_ttl: Duration,
) -> (ResolvedFfmpeg, bool) {
    let primary_mode =
        probe_binary_with_options(&primary, timeouts, None, cooldown_ttl).unwrap_or(None);
    if primary_mode == Some(AacEncoderMode::Default) {
        return (ResolvedFfmpeg::new(primary, AacEncoderMode::Default), true);
    }

    if let Some(system) = system_alt {
        let system_mode =
            probe_binary_with_options(&system, timeouts, None, cooldown_ttl).unwrap_or(None);
        if system_mode == Some(AacEncoderMode::Default) {
            warn!(
                "Falling back to system FFmpeg after primary default AAC self-test failure: {} (aac_mode=Default)",
                system.display()
            );
            return (ResolvedFfmpeg::new(system, AacEncoderMode::Default), true);
        }
        if primary_mode == Some(AacEncoderMode::NmrAbr) {
            return (ResolvedFfmpeg::new(primary, AacEncoderMode::NmrAbr), true);
        }
        if system_mode == Some(AacEncoderMode::NmrAbr) {
            warn!(
                "Falling back to system FFmpeg with -aac_coder nmr -aac_rc abr mitigation: {}",
                system.display()
            );
            return (ResolvedFfmpeg::new(system, AacEncoderMode::NmrAbr), true);
        }
    } else if primary_mode == Some(AacEncoderMode::NmrAbr) {
        return (ResolvedFfmpeg::new(primary, AacEncoderMode::NmrAbr), true);
    }

    warn!(
        "No FFmpeg candidate passed AAC self-test; keeping primary path for diagnostics: {}",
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

    /// Dedicated timeout profile for tests that intentionally hang `Default`
    /// self-test: keeps `default_self_test` short (`500ms`) so the 2x
    /// confirmation timeout finishes quickly (~1s), while giving `help_probe`
    /// and `nmr_self_test` a full `4s` margin so expected-to-pass steps never
    /// flake under heavy parallel load on macOS arm64 / Windows / Linux.
    const HANG_DEFAULT_TEST_TIMEOUTS: ProbeTimeouts = ProbeTimeouts {
        default_self_test: Duration::from_millis(500),
        help_probe: Duration::from_secs(4),
        nmr_self_test: Duration::from_secs(4),
        kill_reap: Duration::from_millis(500),
    };

    #[cfg(windows)]
    static BG_TAG_SEQ: AtomicU64 = AtomicU64::new(1);

    /// RAII cleanup guard that kills and reaps every background or hanging
    /// test process (even on assertion panic) **before** [`tempfile::TempDir`]
    /// deletes the temporary directory.
    #[derive(Default)]
    struct BgProcessCleanupGuard {
        #[cfg(unix)]
        pid_logs: Vec<PathBuf>,
        #[cfg(windows)]
        win_tag_prefixes: Vec<String>,
    }

    impl BgProcessCleanupGuard {
        #[cfg(unix)]
        fn register_pid_log(&mut self, dir: &Path, name: &str) -> PathBuf {
            let log_path = dir.join(format!(
                ".{name}_{}.pids",
                Uuid::new_v4().simple()
            ));
            self.pid_logs.push(log_path.clone());
            log_path
        }

        #[cfg(windows)]
        fn register_win_waitfor_prefix(&mut self) -> String {
            let seq = BG_TAG_SEQ.fetch_add(1, Ordering::Relaxed);
            let prefix = format!("voxbg{}s{}n", std::process::id(), seq);
            self.win_tag_prefixes.push(prefix.clone());
            prefix
        }
    }

    impl Drop for BgProcessCleanupGuard {
        fn drop(&mut self) {
            #[cfg(unix)]
            {
                let mut pids = Vec::new();
                for log_path in &self.pid_logs {
                    if let Ok(raw) = std::fs::read_to_string(log_path) {
                        for token in raw.split_whitespace() {
                            if token.chars().all(|c| c.is_ascii_digit()) && !token.is_empty() {
                                pids.push(token.to_string());
                            }
                        }
                    }
                }
                if !pids.is_empty() {
                    let _ = Command::new("kill")
                        .arg("-9")
                        .args(&pids)
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                    for _ in 0..40 {
                        let any_alive = pids.iter().any(|pid| {
                            Command::new("kill")
                                .args(["-0", pid])
                                .stdout(Stdio::null())
                                .stderr(Stdio::null())
                                .status()
                                .is_ok_and(|s| s.success())
                        });
                        if !any_alive {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            }
            #[cfg(windows)]
            {
                if !self.win_tag_prefixes.is_empty() {
                    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
                    let mut sys = System::new();
                    sys.refresh_processes_specifics(
                        ProcessesToUpdate::All,
                        true,
                        ProcessRefreshKind::new().with_cmd(UpdateKind::Always),
                    );
                    for process in sys.processes().values() {
                        let matched = process.cmd().iter().any(|arg| {
                            let arg_str = arg.to_string_lossy();
                            self.win_tag_prefixes
                                .iter()
                                .any(|prefix| arg_str.contains(prefix.as_str()))
                        });
                        if matched {
                            let _ = process.kill();
                            process.wait();
                        }
                    }
                }
            }
        }
    }

    /// Struct field order guarantees `cleanup` drops **before** `temp` (`RFC 1857`).
    struct TestFixture {
        cleanup: BgProcessCleanupGuard,
        temp: tempfile::TempDir,
    }

    impl TestFixture {
        fn new() -> Self {
            Self {
                cleanup: BgProcessCleanupGuard::default(),
                temp: tempfile::tempdir().unwrap(),
            }
        }

        fn path(&self) -> &Path {
            self.temp.path()
        }
    }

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
    #[allow(clippy::too_many_arguments)]
    fn make_fake_ffmpeg(
        dir: &Path,
        stem: &str,
        advertises_aac_rc: bool,
        rejects_aac_rc_with_exit_8: bool,
        default_encode_succeeds: bool,
        default_encode_hangs: bool,
        nmr_abr_encode_succeeds: bool,
        help_call_marker: Option<&Path>,
        mut cleanup: Option<&mut BgProcessCleanupGuard>,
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
                "dd if=/dev/zero of=\"$last\" bs=2048 count=1 2>/dev/null; exit 0".to_string()
            } else if default_encode_hangs {
                let pid_record = cleanup
                    .as_mut()
                    .map(|g| {
                        let log = g.register_pid_log(dir, stem);
                        format!("printf '%s\\n' \"$$\" >> '{}'; ", log.display())
                    })
                    .unwrap_or_default();
                format!(
                    "dd if=/dev/zero of=\"$last\" bs=44 count=1 2>/dev/null; {pid_record}exec /bin/sleep 15"
                )
            } else {
                "dd if=/dev/zero of=\"$last\" bs=44 count=1 2>/dev/null; exit 1".to_string()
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
                "if not \"!ARGS:-aac_rc=!\"==\"!ARGS!\" exit /b 8\r\n"
            } else {
                ""
            };
            let write_2kb =
                "(for /L %%i in (1,1,40) do @echo 0123456789012345678901234567890123456789) > \"!LAST!\"";
            let write_44b = "<nul set /p =01234567890123456789012345678901234567890123> \"!LAST!\"";
            let default_action = if default_encode_succeeds {
                format!("{write_2kb}\r\nexit /b 0")
            } else if default_encode_hangs {
                let prefix = cleanup
                    .as_mut()
                    .expect("Windows default_encode_hangs requires BgProcessCleanupGuard")
                    .register_win_waitfor_prefix();
                let counter_file = dir.join(format!(".{stem}_{prefix}.cnt"));
                format!(
                    "{write_44b}\r\necho x>> \"{}\"\r\nfor %%C in (\"{}\") do set \"CALLNO=%%~zC\"\r\nwaitfor /t 15 {prefix}!CALLNO! 2>nul\r\nexit /b 1",
                    counter_file.display(),
                    counter_file.display()
                )
            } else {
                format!("{write_44b}\r\nexit /b 1")
            };
            let nmr_abr_action = if nmr_abr_encode_succeeds {
                format!("{write_2kb}\r\nexit /b 0")
            } else {
                "exit /b 1".to_string()
            };
            let script = format!(
                "@echo off\r\nsetlocal EnableDelayedExpansion\r\nset \"ARGS= %* \"\r\n{reject_block}if not \"!ARGS: -h =!\"==\"!ARGS!\" (\r\n{help_marker_cmd}{help_line}\r\nexit /b 0\r\n)\r\nfor %%A in (%*) do set \"LAST=%%~A\"\r\nif not \"!ARGS:-aac_coder nmr -aac_rc abr=!\"==\"!ARGS!\" (\r\n{nmr_abr_action}\r\n)\r\n{default_action}\r\n"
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
        let mut fixture = TestFixture::new();
        let dir = fixture.path().to_path_buf();

        #[cfg(unix)]
        let (fail_help, ok_help, fail_selftest) = {
            let pid_log = fixture.cleanup.register_pid_log(&dir, "grandchild");
            let fail = write_executable_script(
                &dir,
                "ffmpeg-grandchild-fail",
                &format!(
                    "#!/bin/sh\n/bin/sleep 10 </dev/null 2>/dev/null &\nprintf '%s\\n' \"$!\" >> '{}'\nexit 1\n",
                    pid_log.display()
                ),
            );
            let ok = write_executable_script(
                &dir,
                "ffmpeg-grandchild-ok",
                &format!(
                    "#!/bin/sh\nprintf '  -aac_rc            <int>        E...A......\\n'\n/bin/sleep 10 </dev/null 2>/dev/null &\nprintf '%s\\n' \"$!\" >> '{}'\nexit 0\n",
                    pid_log.display()
                ),
            );
            let selftest = write_executable_script(
                &dir,
                "ffmpeg-grandchild-selftest",
                &format!(
                    "#!/bin/sh\nfor arg in \"$@\"; do last=\"$arg\"; done\ndd if=/dev/zero of=\"$last\" bs=44 count=1 2>/dev/null\n/bin/sleep 10 </dev/null 2>/dev/null &\nprintf '%s\\n' \"$!\" >> '{}'\nexit 1\n",
                    pid_log.display()
                ),
            );
            (fail, ok, selftest)
        };

        #[cfg(windows)]
        let (fail_help, ok_help, fail_selftest) = {
            // Redirect only stderr (`2>nul`), NOT stdout (`>nul`), so each
            // background `waitfor.exe` grandchild genuinely keeps the inherited
            // stdout handle open for 10s until `BgProcessCleanupGuard` kills it.
            let p1 = fixture.cleanup.register_win_waitfor_prefix();
            let p2 = fixture.cleanup.register_win_waitfor_prefix();
            let p3 = fixture.cleanup.register_win_waitfor_prefix();
            let fail = write_executable_script(
                &dir,
                "ffmpeg-grandchild-fail",
                &format!("@echo off\r\nstart /b waitfor /t 10 {p1}1 2>nul\r\nexit /b 1\r\n"),
            );
            let ok = write_executable_script(
                &dir,
                "ffmpeg-grandchild-ok",
                &format!(
                    "@echo off\r\necho   -aac_rc            ^<int^>        E...A......\r\nstart /b waitfor /t 10 {p2}1 2>nul\r\nexit /b 0\r\n"
                ),
            );
            let selftest = write_executable_script(
                &dir,
                "ffmpeg-grandchild-selftest",
                &format!(
                    "@echo off\r\nsetlocal EnableDelayedExpansion\r\nfor %%A in (%*) do set \"LAST=%%~A\"\r\n<nul set /p =01234567890123456789012345678901234567890123> \"!LAST!\"\r\nstart /b waitfor /t 10 {p3}1 2>nul\r\nexit /b 1\r\n"
                ),
            );
            (fail, ok, selftest)
        };

        // Measure wall-clock elapsed strictly around direct lock-free probe
        // steps (never including any cache/condvar wait). Each grandchild keeps
        // stdout open for 10s; returning in <5s proves zero pipe-EOF blocking.
        let max_step_elapsed = Duration::from_secs(5);
        let probe_limit = Duration::from_secs(8);
        let reap_limit = Duration::from_millis(500);

        let t_fail = Instant::now();
        assert_eq!(
            probe_supports_aac_rc_step(&fail_help, probe_limit, reap_limit),
            Ok(false)
        );
        let elapsed_fail = t_fail.elapsed();
        assert!(
            elapsed_fail < max_step_elapsed,
            "failed capability probe blocked on grandchild stdout fd for {elapsed_fail:?}"
        );

        let t_ok = Instant::now();
        assert_eq!(
            probe_supports_aac_rc_step(&ok_help, probe_limit, reap_limit),
            Ok(true)
        );
        let elapsed_ok = t_ok.elapsed();
        assert!(
            elapsed_ok < max_step_elapsed,
            "passing capability probe blocked on grandchild stdout fd for {elapsed_ok:?}"
        );

        let t_self = Instant::now();
        assert_eq!(
            ffmpeg_self_test_step(
                &fail_selftest,
                AacEncoderMode::Default,
                probe_limit,
                reap_limit
            ),
            Ok(false)
        );
        let elapsed_self = t_self.elapsed();
        assert!(
            elapsed_self < max_step_elapsed,
            "self-test probe blocked on grandchild fd for {elapsed_self:?}"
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
            None,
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
        let mut fixture = TestFixture::new();
        let root = fixture.path().to_path_buf();
        // Counterexample 5a: non-standard binary stem `ffmpeg9` (which failed
        // v1's `looks_like_ffmpeg_binary` heuristic).
        // Variant 1: genuinely hangs at 44 bytes on default `-c:a aac` twice
        // until killed by timeout, advertises `-aac_rc`, passes `NmrAbr`.
        let hanging_ffmpeg9 = make_fake_ffmpeg(
            &root,
            "ffmpeg9",
            true,
            false,
            false,
            true,
            true,
            None,
            Some(&mut fixture.cleanup),
        );
        let resolved_hanging = resolve_ffmpeg_binary_with_options(
            &hanging_ffmpeg9,
            HANG_DEFAULT_TEST_TIMEOUTS,
            FAILURE_COOLDOWN_TTL,
        );
        assert_eq!(resolved_hanging.aac_mode, AacEncoderMode::NmrAbr);
        assert_eq!(
            resolved_hanging.aac_codec_args(),
            &["-c:a", "aac", "-aac_coder", "nmr", "-aac_rc", "abr"]
        );

        // Variant 2: exercises the public `resolve_ffmpeg_binary` entrypoint directly
        // under `ProbeTimeouts::DEFAULT` (4s / 3s / 4s).
        let sub = root.join("public_entrypoint");
        std::fs::create_dir_all(&sub).unwrap();
        let public_ffmpeg9 =
            make_fake_ffmpeg(&sub, "ffmpeg9", true, false, false, false, true, None, None);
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

        // Tier A: primary is unpatched 9.1 (fails Default 2x, passes NmrAbr),
        // system_alt is healthy 9.0 / patched 9.1 (passes Default).
        // Must prefer system_alt with Default over degraded NmrAbr!
        let dir_a = temp.path().join("tier_a");
        std::fs::create_dir_all(&dir_a).unwrap();
        let primary_9_1 = make_fake_ffmpeg(
            &dir_a,
            "bundled_ffmpeg",
            true,
            false,
            false,
            false,
            true,
            None,
            None,
        );
        let system_healthy = make_fake_ffmpeg(
            &dir_a,
            "system_ffmpeg",
            false,
            true,
            true,
            false,
            false,
            None,
            None,
        );
        let (resolved_a, validated_a) = resolve_candidates_with_options(
            primary_9_1.clone(),
            Some(system_healthy.clone()),
            ProbeTimeouts::DEFAULT,
            FAILURE_COOLDOWN_TTL,
        );
        assert!(validated_a);
        assert_eq!(resolved_a.path, system_healthy);
        assert_eq!(resolved_a.aac_mode, AacEncoderMode::Default);

        // Tier B: primary is unpatched 9.1 and no healthy Default system_alt exists ->
        // degrades primary to NmrAbr.
        let dir_b = temp.path().join("tier_b");
        std::fs::create_dir_all(&dir_b).unwrap();
        let primary_only_9_1 = make_fake_ffmpeg(
            &dir_b,
            "bundled_ffmpeg",
            true,
            false,
            false,
            false,
            true,
            None,
            None,
        );
        let (resolved_b, validated_b) = resolve_candidates_with_options(
            primary_only_9_1.clone(),
            None,
            ProbeTimeouts::DEFAULT,
            FAILURE_COOLDOWN_TTL,
        );
        assert!(validated_b);
        assert_eq!(resolved_b.path, primary_only_9_1);
        assert_eq!(resolved_b.aac_mode, AacEncoderMode::NmrAbr);

        // Tier C: primary is completely broken (8.0 failing Default, no -aac_rc)
        // and system_alt is unpatched 9.1 -> falls back to system_alt with NmrAbr.
        let dir_c = temp.path().join("tier_c");
        std::fs::create_dir_all(&dir_c).unwrap();
        let primary_broken = make_fake_ffmpeg(
            &dir_c,
            "bundled_broken",
            false,
            true,
            false,
            false,
            false,
            None,
            None,
        );
        let system_9_1 = make_fake_ffmpeg(
            &dir_c,
            "system_9_1",
            true,
            false,
            false,
            false,
            true,
            None,
            None,
        );
        let (resolved_c, validated_c) = resolve_candidates_with_options(
            primary_broken,
            Some(system_9_1.clone()),
            ProbeTimeouts::DEFAULT,
            FAILURE_COOLDOWN_TTL,
        );
        assert!(validated_c);
        assert_eq!(resolved_c.path, system_9_1);
        assert_eq!(resolved_c.aac_mode, AacEncoderMode::NmrAbr);

        // Tier D: all candidates fail -> returns unvalidated `(primary, Default)`
        // without positive validation caching, while placing broken fingerprints
        // into short negative cooldown.
        let dir_d = temp.path().join("tier_d");
        std::fs::create_dir_all(&dir_d).unwrap();
        let both_broken_1 = make_fake_ffmpeg(
            &dir_d,
            "broken_1",
            false,
            false,
            false,
            false,
            false,
            None,
            None,
        );
        let both_broken_2 = make_fake_ffmpeg(
            &dir_d,
            "broken_2",
            true,
            false,
            false,
            false,
            false,
            None,
            None,
        );
        let (resolved_d, validated_d) = resolve_candidates_with_options(
            both_broken_1.clone(),
            Some(both_broken_2.clone()),
            ProbeTimeouts::DEFAULT,
            FAILURE_COOLDOWN_TTL,
        );
        assert!(!validated_d);
        assert_eq!(resolved_d.path, both_broken_1);
        assert_eq!(resolved_d.aac_mode, AacEncoderMode::Default);
        assert_eq!(cached_validated_mode(&both_broken_1), None);
        assert_eq!(cached_validated_mode(&both_broken_2), None);
        assert!(is_in_failed_cooldown(&both_broken_1, FAILURE_COOLDOWN_TTL));
        assert!(is_in_failed_cooldown(&both_broken_2, FAILURE_COOLDOWN_TTL));
    }

    #[test]
    fn transient_probe_failure_is_not_permanently_cached() {
        let temp = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let target_name = "ffmpeg_retry_target";
        #[cfg(windows)]
        let target_name = "ffmpeg_retry_target.cmd";
        let target_path = temp.path().join(target_name);

        // 1. Missing binary: fails fast to Default without caching or cooldown.
        let missing = resolve_ffmpeg_binary(&target_path);
        assert_eq!(missing.aac_mode, AacEncoderMode::Default);
        assert_eq!(cached_validated_mode(&target_path), None);
        assert!(!is_in_failed_cooldown(&target_path, FAILURE_COOLDOWN_TTL));

        // 2. Broken binary (all probes fail): enters short fingerprint cooldown,
        // never positive-cached.
        let broken = make_fake_ffmpeg(
            temp.path(),
            target_name,
            true,
            false,
            false,
            false,
            false,
            None,
            None,
        );
        assert_eq!(broken, target_path);
        let failed = resolve_ffmpeg_binary(&target_path);
        assert_eq!(failed.aac_mode, AacEncoderMode::Default);
        assert_eq!(cached_validated_mode(&target_path), None);
        assert!(is_in_failed_cooldown(&target_path, FAILURE_COOLDOWN_TTL));

        // 3. Replaced at the exact same path by a working unpatched-9.1 binary:
        // fingerprint changes on disk so cooldown invalidates immediately (0ms)
        // and re-probes to `NmrAbr`.
        let recovered = make_fake_ffmpeg(
            temp.path(),
            target_name,
            true,
            false,
            false,
            false,
            true,
            None,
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

    /// Build a fake FFmpeg script that fails the first `fail_first_n_defaults`
    /// `Default` self-test calls (44-byte output + exit 1) before passing
    /// subsequent `Default` calls, while advertising `-aac_rc` and passing
    /// `NmrAbr`. Records every `Default` invocation in `default_calls_log` and
    /// `-h` invocation in `help_marker`.
    fn make_flaky_default_ffmpeg(
        dir: &Path,
        stem: &str,
        fail_first_n_defaults: usize,
        default_calls_log: &Path,
        help_marker: &Path,
    ) -> PathBuf {
        let flag1 = dir.join(format!(".{stem}_fail_1.done"));
        let flag2 = dir.join(format!(".{stem}_fail_2.done"));
        #[cfg(unix)]
        {
            let fail1_block = if fail_first_n_defaults >= 1 {
                format!(
                    "if [ ! -e '{}' ]; then : > '{}'; dd if=/dev/zero of=\"$last\" bs=44 count=1 2>/dev/null; exit 1; fi\n",
                    flag1.display(),
                    flag1.display()
                )
            } else {
                String::new()
            };
            let fail2_block = if fail_first_n_defaults >= 2 {
                format!(
                    "if [ ! -e '{}' ]; then : > '{}'; dd if=/dev/zero of=\"$last\" bs=44 count=1 2>/dev/null; exit 1; fi\n",
                    flag2.display(),
                    flag2.display()
                )
            } else {
                String::new()
            };
            let script = format!(
                "#!/bin/sh\ncase \"$*\" in\n  *\"encoder=aac\"*)\n    : > '{}'\n    printf '  -aac_rc            <int>        E...A......\\n'\n    exit 0\n    ;;\nesac\nfor arg in \"$@\"; do last=\"$arg\"; done\ncase \"$*\" in\n  *\"-aac_coder nmr -aac_rc abr\"*)\n    dd if=/dev/zero of=\"$last\" bs=2048 count=1 2>/dev/null\n    exit 0\n    ;;\n  *)\n    printf '1\\n' >> '{}'\n    {fail1_block}{fail2_block}dd if=/dev/zero of=\"$last\" bs=2048 count=1 2>/dev/null\n    exit 0\n    ;;\nesac\n",
                help_marker.display(),
                default_calls_log.display()
            );
            write_executable_script(dir, stem, &script)
        }
        #[cfg(windows)]
        {
            let write_2kb =
                "(for /L %%i in (1,1,40) do @echo 0123456789012345678901234567890123456789) > \"!LAST!\"";
            let write_44b = "<nul set /p =01234567890123456789012345678901234567890123> \"!LAST!\"";
            let fail1_block = if fail_first_n_defaults >= 1 {
                format!(
                    "if not exist \"{}\" (\r\necho done > \"{}\"\r\n{write_44b}\r\nexit /b 1\r\n)\r\n",
                    flag1.display(),
                    flag1.display()
                )
            } else {
                String::new()
            };
            let fail2_block = if fail_first_n_defaults >= 2 {
                format!(
                    "if not exist \"{}\" (\r\necho done > \"{}\"\r\n{write_44b}\r\nexit /b 1\r\n)\r\n",
                    flag2.display(),
                    flag2.display()
                )
            } else {
                String::new()
            };
            let script = format!(
                "@echo off\r\nsetlocal EnableDelayedExpansion\r\nset \"ARGS= %* \"\r\nif not \"!ARGS: -h =!\"==\"!ARGS!\" (\r\necho called > \"{}\"\r\necho   -aac_rc            ^<int^>        E...A......\r\nexit /b 0\r\n)\r\nfor %%A in (%*) do set \"LAST=%%~A\"\r\nif not \"!ARGS:-aac_coder nmr -aac_rc abr=!\"==\"!ARGS!\" (\r\n{write_2kb}\r\nexit /b 0\r\n)\r\necho call >> \"{}\"\r\n{fail1_block}{fail2_block}{write_2kb}\r\nexit /b 0\r\n",
                help_marker.display(),
                default_calls_log.display()
            );
            write_executable_script(dir, stem, &script)
        }
    }

    #[test]
    fn single_transient_default_failure_recovers_to_default_while_two_failures_degrade_to_nmr_abr()
    {
        let mut fixture = TestFixture::new();
        let dir = fixture.path().to_path_buf();

        // 1. Single transient Default hiccup -> immediate confirmation retry passes ->
        // resolves & caches `Default` (never degrades healthy `b26a` to `NmrAbr`).
        let log_once = dir.join("default_once.log");
        let help_once = dir.join("help_once.marker");
        let flaky_once =
            make_flaky_default_ffmpeg(&dir, "ffmpeg_flaky_once", 1, &log_once, &help_once);
        let resolved_once = resolve_ffmpeg_binary(&flaky_once);
        assert_eq!(resolved_once.aac_mode, AacEncoderMode::Default);
        assert_eq!(
            cached_validated_mode(&flaky_once),
            Some(AacEncoderMode::Default)
        );
        assert_eq!(
            std::fs::read_to_string(&log_once).unwrap().lines().count(),
            2,
            "expected initial Default failure + 1 confirmation retry"
        );
        assert!(
            !help_once.exists(),
            "-h encoder=aac must not run when confirmation Default retry passes"
        );
        // Subsequent call hits positive cache with zero extra spawns.
        assert_eq!(
            resolve_ffmpeg_binary(&flaky_once).aac_mode,
            AacEncoderMode::Default
        );
        assert_eq!(
            std::fs::read_to_string(&log_once).unwrap().lines().count(),
            2
        );

        // 2. Two consecutive completed Default failures -> degrades & caches `NmrAbr`.
        let log_twice = dir.join("default_twice.log");
        let help_twice = dir.join("help_twice.marker");
        let flaky_twice =
            make_flaky_default_ffmpeg(&dir, "ffmpeg_flaky_twice", 2, &log_twice, &help_twice);
        let resolved_twice = resolve_ffmpeg_binary(&flaky_twice);
        assert_eq!(resolved_twice.aac_mode, AacEncoderMode::NmrAbr);
        assert_eq!(
            cached_validated_mode(&flaky_twice),
            Some(AacEncoderMode::NmrAbr)
        );
        assert_eq!(
            std::fs::read_to_string(&log_twice).unwrap().lines().count(),
            2
        );
        assert!(help_twice.exists());

        // 3. Probe cut short by tight external caller budget never caches
        // `NmrAbr` OR `FailedCooldown`.
        let budget_hang = make_fake_ffmpeg(
            &dir,
            "ffmpeg_budget_cut",
            true,
            false,
            false,
            true,
            true,
            None,
            Some(&mut fixture.cleanup),
        );
        let tight = try_resolve_ffmpeg_binary_with_budget(&budget_hang, Duration::from_millis(150));
        assert!(tight.is_err(), "expected tight budget timeout error");
        assert_eq!(cached_validated_mode(&budget_hang), None);
        assert!(
            !is_in_failed_cooldown(&budget_hang, FAILURE_COOLDOWN_TTL),
            "caller budget abort must never poison FailedCooldown"
        );
    }

    #[test]
    fn failed_probe_cooldown_suppresses_respawn_invalidates_on_replace_and_retries_after_ttl() {
        let temp = tempfile::tempdir().unwrap();
        let spawn_log = temp.path().join("broken_spawns.log");

        let make_counting_broken = |name: &str| -> PathBuf {
            #[cfg(unix)]
            {
                write_executable_script(
                    temp.path(),
                    name,
                    &format!(
                        "#!/bin/sh\nprintf 'spawn\\n' >> '{}'\nexit 1\n",
                        spawn_log.display()
                    ),
                )
            }
            #[cfg(windows)]
            {
                write_executable_script(
                    temp.path(),
                    name,
                    &format!(
                        "@echo off\r\necho spawn>> \"{}\"\r\nexit /b 1\r\n",
                        spawn_log.display()
                    ),
                )
            }
        };

        let primary = make_counting_broken("cooldown_primary");
        let system = make_counting_broken("cooldown_system");

        // 1. Initial failure probes both candidates and enters cooldown.
        let (res1, val1) = resolve_candidates_with_options(
            primary.clone(),
            Some(system.clone()),
            ProbeTimeouts::DEFAULT,
            Duration::from_secs(20),
        );
        assert!(!val1);
        assert_eq!(res1.path, primary);
        assert_eq!(res1.aac_mode, AacEncoderMode::Default);
        let spawns_after_initial = std::fs::read_to_string(&spawn_log).unwrap().lines().count();
        assert!(
            spawns_after_initial >= 4,
            "expected 2x Default attempts per broken candidate, got {spawns_after_initial}"
        );

        // 2. Repeated calls within the 20s TTL spawn 0 subprocesses.
        for _ in 0..3 {
            let (res_cached, val_cached) = resolve_candidates_with_options(
                primary.clone(),
                Some(system.clone()),
                ProbeTimeouts::DEFAULT,
                Duration::from_secs(20),
            );
            assert!(!val_cached);
            assert_eq!(res_cached.path, primary);
        }
        assert_eq!(
            std::fs::read_to_string(&spawn_log).unwrap().lines().count(),
            spawns_after_initial,
            "FailedCooldown must suppress repeated probe spawns within TTL"
        );

        // 3. Post-TTL expiry re-probes deterministically (tested with 50ms TTL).
        std::thread::sleep(Duration::from_millis(70));
        let (_, val_expired) = resolve_candidates_with_options(
            primary.clone(),
            Some(system.clone()),
            ProbeTimeouts::DEFAULT,
            Duration::from_millis(50),
        );
        assert!(!val_expired);
        let spawns_after_expiry = std::fs::read_to_string(&spawn_log).unwrap().lines().count();
        assert!(
            spawns_after_expiry > spawns_after_initial,
            "expired cooldown must allow fresh re-probe"
        );

        // 4. While actively inside the freshly renewed 20s cooldown, replacing
        // `primary` on disk changes its BinaryFingerprint and recovers in 0ms!
        assert!(is_in_failed_cooldown(&primary, Duration::from_secs(20)));
        let primary_stem = primary.file_name().unwrap().to_str().unwrap();
        let replaced = make_fake_ffmpeg(
            temp.path(),
            primary_stem,
            false,
            true,
            true,
            false,
            false,
            None,
            None,
        );
        assert_eq!(replaced, primary);
        let (res_recovered, val_recovered) = resolve_candidates_with_options(
            primary.clone(),
            Some(system),
            ProbeTimeouts::DEFAULT,
            Duration::from_secs(20),
        );
        assert!(val_recovered);
        assert_eq!(res_recovered.path, primary);
        assert_eq!(res_recovered.aac_mode, AacEncoderMode::Default);
    }

    #[test]
    fn per_fingerprint_condvar_bounds_same_binary_wait_and_allows_parallel_distinct_binaries() {
        let mut fixture = TestFixture::new();
        let dir = fixture.path().to_path_buf();

        let slow_a = make_fake_ffmpeg(
            &dir,
            "ffmpeg_slow_a",
            true,
            false,
            false,
            true,
            true,
            None,
            Some(&mut fixture.cleanup),
        );
        let fast_b = make_fake_ffmpeg(
            &dir,
            "ffmpeg_fast_b",
            false,
            true,
            true,
            false,
            false,
            None,
            None,
        );

        let slow_a_bg = slow_a.clone();
        let slow_timeouts = ProbeTimeouts {
            default_self_test: Duration::from_millis(900),
            ..ProbeTimeouts::DEFAULT
        };
        let bg_handle = std::thread::spawn(move || {
            resolve_ffmpeg_binary_with_options(&slow_a_bg, slow_timeouts, FAILURE_COOLDOWN_TTL)
        });

        // Wait deterministically until `slow_a` owns its `in_flight` slot.
        let wait_start = Instant::now();
        while !is_probe_in_flight(&slow_a) {
            assert!(
                wait_start.elapsed() < Duration::from_secs(3),
                "background probe for slow_a did not enter in_flight in time"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        // 1. Same fingerprint: budgeted caller returns `Err` promptly on
        // Condvar timeout instead of blocking for the full ~1.8s background probe.
        let same_started = Instant::now();
        let same_err = try_resolve_ffmpeg_binary_with_budget(&slow_a, Duration::from_millis(120))
            .expect_err("same-binary contention must time out when budget expires");
        assert!(same_err.contains("timed out"), "unexpected error: {same_err}");
        assert!(
            same_started.elapsed() < Duration::from_millis(1200),
            "budgeted wait took too long: {:?}",
            same_started.elapsed()
        );

        // 2. Different fingerprint: `fast_b` probes concurrently without waiting
        // on `slow_a`'s in-flight probe!
        let fast_resolved = try_resolve_ffmpeg_binary_with_budget(&fast_b, Duration::from_secs(4))
            .expect("distinct binary must not be blocked by slow_a");
        assert_eq!(fast_resolved.aac_mode, AacEncoderMode::Default);

        let bg_resolved = bg_handle.join().unwrap();
        assert_eq!(bg_resolved.aac_mode, AacEncoderMode::NmrAbr);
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
            None,
        );
        let resolved = resolve_ffmpeg_binary_async(&fake_9_1).await;
        assert_eq!(resolved.aac_mode, AacEncoderMode::NmrAbr);

        let budgeted =
            try_resolve_ffmpeg_binary_with_budget_async(&fake_9_1, Duration::from_secs(10))
                .await
                .unwrap();
        assert_eq!(budgeted.aac_mode, AacEncoderMode::NmrAbr);

        // Also exercise global async discovery (`Some` when FFmpeg is installed, `None` otherwise).
        let _ = find_existing_ffmpeg_async().await;
    }
}
