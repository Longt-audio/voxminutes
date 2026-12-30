use super::ffmpeg::{
    find_existing_ffmpeg_async, find_existing_ffmpeg_path_async,
    try_resolve_ffmpeg_binary_with_budget_async, ResolvedFfmpeg,
};
use super::AudioDevice;
use crate::win_short_path::to_short_path;
use log::{debug, error, info, warn};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub const CHECKPOINT_ENCODE_TIMEOUT: Duration = Duration::from_secs(45);
/// 单个 checkpoint MP4 的全流验证上限；与 finalize 总预算解耦，避免可选任务吃掉停止预算。
pub const CHECKPOINT_VALIDATE_TIMEOUT: Duration = Duration::from_secs(20);
/// 整段 finalize/recovery 的最短总预算，也可作为测试的显式故障注入值。
pub const FINALIZE_TIMEOUT: Duration = Duration::from_secs(120);
/// 即使 metadata 损坏，整段 finalize/recovery 也不会无界等待。
pub const MAX_FINALIZE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// 单声道语音 AAC：相对 192k 减半输出写盘量，保留 +faststart 兼容性语义。
pub const VOICE_AAC_BITRATE: &str = "96k";
pub const VALIDATE_TIMEOUT: Duration = Duration::from_secs(45);
const FINALIZE_SECONDS_PER_AUDIO_SECOND: f64 = 0.15;
const IO_JOIN_TIMEOUT: Duration = Duration::from_secs(2);
const STDERR_TAIL_LIMIT: usize = 64 * 1024;
const FFMPEG_PROGRESS_LOG_INTERVAL: Duration = Duration::from_secs(5);
const STDIN_WRITE_CHUNK: usize = 64 * 1024;
/// Independent cold-start binary probe budget for explicit `program: &Path`
/// encoding entrypoints, kept separate from the caller's encode `limit` so
/// probe self-tests or same-binary contention never consume or clamp the
/// actual encode execution budget.
const DEFAULT_EXPLICIT_RESOLVE_BUDGET: Duration = Duration::from_secs(15);

/// 整段合成预算 = 120s + 录音秒数 × 0.15，最长 30 分钟。
/// 同机 32 分钟合成约 41s，116.8 分钟按比例至少约 145s；0.15 的斜率再为
/// 慢盘、全流解码验证和临时文件原子提交保留余量。非法时长回退最短预算。
pub fn finalize_timeout_for_duration(duration_seconds: f64) -> Duration {
    if !duration_seconds.is_finite() || duration_seconds <= 0.0 {
        return FINALIZE_TIMEOUT;
    }
    let seconds = (FINALIZE_TIMEOUT.as_secs_f64()
        + duration_seconds * FINALIZE_SECONDS_PER_AUDIO_SECOND)
        .clamp(
            FINALIZE_TIMEOUT.as_secs_f64(),
            MAX_FINALIZE_TIMEOUT.as_secs_f64(),
        );
    Duration::from_secs_f64(seconds)
}

pub struct AudioInput {
    pub data: Arc<Vec<f32>>,
    pub sample_rate: u32,
    pub channels: u16,
    pub device: Arc<AudioDevice>,
}

/// 外层 abort runner 时也不能留下永久的进度监控 task。
struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) enum BoundedJoinOutcome<T> {
    Joined(Result<T, tokio::task::JoinError>),
    /// 所有权仍由调用方持有；绝不能把此时返回误报为 cleanup 完成。
    TimedOut,
}

/// 先给协作取消一段时间，再请求 abort 并做第二次有界 join。
/// 两次都超时不无界等待、不 drop handle；调用方必须继续保留它或终止整个进程。
pub(crate) async fn abort_and_join_bounded<T: Send + 'static>(
    handle: &mut JoinHandle<T>,
    cooperative_grace: Duration,
    abort_grace: Duration,
) -> BoundedJoinOutcome<T> {
    if let Ok(result) = tokio::time::timeout(cooperative_grace, &mut *handle).await {
        return BoundedJoinOutcome::Joined(result);
    }
    handle.abort();
    match tokio::time::timeout(abort_grace, &mut *handle).await {
        Ok(result) => BoundedJoinOutcome::Joined(result),
        Err(_) => BoundedJoinOutcome::TimedOut,
    }
}

#[derive(Debug)]
pub enum FfmpegRunError {
    Spawn(std::io::Error),
    Timeout { operation: String, limit: Duration },
    Cancelled { operation: String },
    Io(String),
    NonZero { status: ExitStatus, stderr: String },
}

impl fmt::Display for FfmpegRunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn(e) => write!(f, "FFmpeg spawn failed: {e}"),
            Self::Timeout { operation, limit } => write!(
                f,
                "FFmpeg {operation} timed out after {:.1}s; child was killed and waited",
                limit.as_secs_f64()
            ),
            Self::Cancelled { operation } => {
                write!(
                    f,
                    "FFmpeg {operation} was cancelled; child was killed and waited"
                )
            }
            Self::Io(message) => f.write_str(message),
            Self::NonZero { status, stderr } => {
                write!(f, "FFmpeg exited with {status}: {stderr}")
            }
        }
    }
}

impl std::error::Error for FfmpegRunError {}

#[derive(Debug, Default)]
pub struct CapturedPipe {
    pub tail: Vec<u8>,
    pub total_bytes: u64,
}

impl CapturedPipe {
    pub fn tail_lossy(&self) -> String {
        String::from_utf8_lossy(&self.tail).to_string()
    }
}

#[derive(Debug)]
pub struct FfmpegOutput {
    pub stdout: CapturedPipe,
    pub stderr: CapturedPipe,
}

fn append_tail(captured: &mut CapturedPipe, chunk: &[u8]) {
    captured.total_bytes = captured.total_bytes.saturating_add(chunk.len() as u64);
    if chunk.len() >= STDERR_TAIL_LIMIT {
        captured.tail.clear();
        captured
            .tail
            .extend_from_slice(&chunk[chunk.len() - STDERR_TAIL_LIMIT..]);
        return;
    }
    let overflow = captured
        .tail
        .len()
        .saturating_add(chunk.len())
        .saturating_sub(STDERR_TAIL_LIMIT);
    if overflow > 0 {
        captured.tail.drain(..overflow);
    }
    captured.tail.extend_from_slice(chunk);
}

async fn drain_pipe<R>(mut reader: R, activity: Arc<AtomicU64>) -> Result<CapturedPipe, String>
where
    R: AsyncRead + Unpin,
{
    let mut captured = CapturedPipe::default();
    let mut buffer = [0u8; 8192];
    loop {
        let count = reader
            .read(&mut buffer)
            .await
            .map_err(|e| format!("FFmpeg pipe read failed: {e}"))?;
        if count == 0 {
            return Ok(captured);
        }
        activity.fetch_add(count as u64, Ordering::Relaxed);
        append_tail(&mut captured, &buffer[..count]);
    }
}

fn configure_no_window(command: &mut Command) {
    #[cfg(not(target_os = "windows"))]
    let _ = command;
    #[cfg(target_os = "windows")]
    {
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
}

async fn join_pipe_task<T>(
    name: &str,
    task: &mut JoinHandle<Result<T, String>>,
) -> Result<T, String> {
    match tokio::time::timeout(IO_JOIN_TIMEOUT, &mut *task).await {
        Ok(Ok(result)) => result,
        Ok(Err(join_error)) => Err(format!("FFmpeg {name} task failed: {join_error}")),
        Err(_) => {
            task.abort();
            let _ = task.await;
            Err(format!(
                "FFmpeg {name} drain did not finish after child exit"
            ))
        }
    }
}

async fn finish_io_tasks(
    stdin_task: &mut JoinHandle<Result<(), String>>,
    stdout_task: &mut JoinHandle<Result<CapturedPipe, String>>,
    stderr_task: &mut JoinHandle<Result<CapturedPipe, String>>,
) -> Result<FfmpegOutput, FfmpegRunError> {
    // 三个管道并发回收，共享各自的 2s 上限，不在清理阶段顺序叠加三次等待。
    let (stdin_result, stdout_result, stderr_result) = tokio::join!(
        join_pipe_task("stdin", stdin_task),
        join_pipe_task("stdout", stdout_task),
        join_pipe_task("stderr", stderr_task),
    );
    stdin_result.map_err(FfmpegRunError::Io)?;
    let stdout = stdout_result.map_err(FfmpegRunError::Io)?;
    let stderr = stderr_result.map_err(FfmpegRunError::Io)?;
    debug!(
        "FFmpeg pipes drained: stdout={} bytes (tail {}), stderr={} bytes (tail {})",
        stdout.total_bytes,
        stdout.tail.len(),
        stderr.total_bytes,
        stderr.tail.len()
    );
    Ok(FfmpegOutput { stdout, stderr })
}

async fn kill_and_wait(child: &mut Child, operation: &str) -> Result<ExitStatus, FfmpegRunError> {
    warn!("FFmpeg {}: sending kill", operation);
    // 即使 kill 与正常退出发生竞态，也必须继续 wait/reap，不能提前返回留僵尸。
    let kill_error = match child.start_kill() {
        Ok(()) => None,
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => None,
        Err(e) => Some(e),
    };
    let status = match tokio::time::timeout(IO_JOIN_TIMEOUT, child.wait()).await {
        Ok(result) => result
            .map_err(|e| FfmpegRunError::Io(format!("FFmpeg wait after kill failed: {e}")))?,
        Err(_) => {
            return Err(FfmpegRunError::Io(format!(
                "FFmpeg wait after kill exceeded {:.1}s",
                IO_JOIN_TIMEOUT.as_secs_f64()
            )))
        }
    };
    if let Some(e) = kill_error {
        warn!("FFmpeg {}: kill reported {}, but child was reaped", operation, e);
    }
    info!(
        "FFmpeg {}: killed child reaped, status={}",
        operation, status
    );
    Ok(status)
}

fn diagnostic_output_path(args: &[OsString]) -> Option<PathBuf> {
    let last = args.last()?;
    if last == "-" || last.to_string_lossy().starts_with("pipe:") {
        return None;
    }
    let path = PathBuf::from(last);
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    matches!(extension.as_str(), "mp4" | "wav" | "mp3" | "m4a").then_some(path)
}

fn diagnostic_file_state(path: Option<&PathBuf>) -> String {
    let Some(path) = path else {
        return "output=n/a".to_string();
    };
    match std::fs::metadata(path) {
        Ok(metadata) => format!(
            "output={} size={} mtime={:?}",
            path.display(),
            metadata.len(),
            metadata.modified().ok()
        ),
        Err(e) => format!("output={} stat_error={}", path.display(), e),
    }
}

/// 所有录音保存、恢复与解码共用的有界 FFmpeg 执行器。
/// stdin 写入和 stdout/stderr 排空并发执行；任何超时都显式 kill + wait。
pub async fn run_ffmpeg_bounded(
    program: &Path,
    args: &[OsString],
    stdin_data: Option<Vec<u8>>,
    limit: Duration,
    operation: &str,
) -> Result<FfmpegOutput, FfmpegRunError> {
    run_ffmpeg_bounded_inner(program, args, stdin_data, limit, operation, None).await
}

/// 与 `run_ffmpeg_bounded` 相同，但允许 writer/外部停止超时主动取消。
/// 取消不是简单 abort future：仍由本函数 kill + wait 子进程并收完 I/O task。
pub async fn run_ffmpeg_bounded_cancellable(
    program: &Path,
    args: &[OsString],
    stdin_data: Option<Vec<u8>>,
    limit: Duration,
    operation: &str,
    cancellation: CancellationToken,
) -> Result<FfmpegOutput, FfmpegRunError> {
    run_ffmpeg_bounded_inner(
        program,
        args,
        stdin_data,
        limit,
        operation,
        Some(cancellation),
    )
    .await
}

async fn run_ffmpeg_bounded_inner(
    program: &Path,
    args: &[OsString],
    stdin_data: Option<Vec<u8>>,
    limit: Duration,
    operation: &str,
    cancellation: Option<CancellationToken>,
) -> Result<FfmpegOutput, FfmpegRunError> {
    if cancellation
        .as_ref()
        .is_some_and(CancellationToken::is_cancelled)
    {
        return Err(FfmpegRunError::Cancelled {
            operation: operation.to_string(),
        });
    }
    info!(
        "FFmpeg spawn: operation={} program={} stdin_bytes={} timeout={:.1}s",
        operation,
        program.display(),
        stdin_data.as_ref().map_or(0, Vec::len),
        limit.as_secs_f64()
    );
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(if stdin_data.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    configure_no_window(&mut command);

    let mut child = command.spawn().map_err(|e| {
        error!("FFmpeg spawn failed: operation={} error={}", operation, e);
        FfmpegRunError::Spawn(e)
    })?;
    // OS-level last resort: if the Tauri parent exits (including force-kill
    // or crash), Windows closes the job handle and kills FFmpeg with it.
    // `kill_on_drop` and the explicit timeout/kill path still handle normal
    // operation; this only covers exit paths that bypass Rust cleanup.
    #[cfg(windows)]
    if let Some(handle) = child.raw_handle() {
        crate::win_job_object::assign_raw_handle_to_job(
            handle as crate::win_job_object::HANDLE,
        );
    }
    let child_id = child.id().unwrap_or(0);
    info!("FFmpeg spawned: operation={} pid={}", operation, child_id);

    let mut stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdin_bytes = stdin_data.as_ref().map_or(0, Vec::len) as u64;
    let stdin_written = Arc::new(AtomicU64::new(0));
    let stdout_bytes = Arc::new(AtomicU64::new(0));
    let stderr_bytes = Arc::new(AtomicU64::new(0));
    let mut stdin_task = {
        let stdin_written = stdin_written.clone();
        tokio::spawn(async move {
            if let (Some(mut pipe), Some(data)) = (stdin.take(), stdin_data) {
                info!("FFmpeg stdin: writing {} bytes", data.len());
                for chunk in data.chunks(STDIN_WRITE_CHUNK) {
                    pipe.write_all(chunk)
                        .await
                        .map_err(|e| format!("FFmpeg stdin write failed: {e}"))?;
                    stdin_written.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                }
                pipe.shutdown()
                    .await
                    .map_err(|e| format!("FFmpeg stdin shutdown failed: {e}"))?;
                info!(
                    "FFmpeg stdin: completed and closed ({} bytes)",
                    stdin_written.load(Ordering::Relaxed)
                );
            }
            Ok(())
        })
    };
    let mut stdout_task = {
        let activity = stdout_bytes.clone();
        tokio::spawn(async move {
            match stdout {
                Some(pipe) => drain_pipe(pipe, activity).await,
                None => Ok(CapturedPipe::default()),
            }
        })
    };
    let mut stderr_task = {
        let activity = stderr_bytes.clone();
        tokio::spawn(async move {
            match stderr {
                Some(pipe) => drain_pipe(pipe, activity).await,
                None => Ok(CapturedPipe::default()),
            }
        })
    };

    let output_path = diagnostic_output_path(args);
    let mut monitor = {
        let operation = operation.to_string();
        let stdin_written = stdin_written.clone();
        let stdout_bytes = stdout_bytes.clone();
        let stderr_bytes = stderr_bytes.clone();
        AbortOnDrop(tokio::spawn(async move {
            let mut interval = tokio::time::interval(FFMPEG_PROGRESS_LOG_INTERVAL);
            interval.tick().await; // 第一次立即 tick 不记日志。
            loop {
                interval.tick().await;
                info!(
                    "FFmpeg progress: operation={} stdin={}/{} stdout={} stderr={} {}",
                    operation,
                    stdin_written.load(Ordering::Relaxed),
                    stdin_bytes,
                    stdout_bytes.load(Ordering::Relaxed),
                    stderr_bytes.load(Ordering::Relaxed),
                    diagnostic_file_state(output_path.as_ref())
                );
            }
        }))
    };
    enum WaitOutcome {
        Exited(std::io::Result<ExitStatus>),
        Cancelled,
    }
    let wait_result = tokio::time::timeout(limit, async {
        tokio::select! {
            result = child.wait() => WaitOutcome::Exited(result),
            _ = async {
                if let Some(token) = cancellation.as_ref() {
                    token.cancelled().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => WaitOutcome::Cancelled,
        }
    })
    .await;
    monitor.0.abort();
    let _ = (&mut monitor.0).await;
    let status = match wait_result {
        Ok(WaitOutcome::Exited(Err(e))) => {
            let _ = finish_io_tasks(&mut stdin_task, &mut stdout_task, &mut stderr_task).await;
            return Err(FfmpegRunError::Io(format!(
                "FFmpeg wait failed for {operation}: {e}"
            )));
        }
        Ok(WaitOutcome::Exited(Ok(status))) => status,
        Ok(WaitOutcome::Cancelled) => {
            let kill_result = kill_and_wait(&mut child, operation).await;
            let _ = finish_io_tasks(&mut stdin_task, &mut stdout_task, &mut stderr_task).await;
            kill_result?;
            return Err(FfmpegRunError::Cancelled {
                operation: operation.to_string(),
            });
        }
        Err(_) => {
            let kill_result = kill_and_wait(&mut child, operation).await;
            // 子进程已回收，管道应当 EOF；仍需把 I/O task 收干净。
            let _ = finish_io_tasks(&mut stdin_task, &mut stdout_task, &mut stderr_task).await;
            kill_result?;
            return Err(FfmpegRunError::Timeout {
                operation: operation.to_string(),
                limit,
            });
        }
    };
    info!(
        "FFmpeg wait completed: operation={} status={}",
        operation, status
    );
    let output = finish_io_tasks(&mut stdin_task, &mut stdout_task, &mut stderr_task).await?;
    info!(
        "FFmpeg completed: operation={} stdin={}/{} stdout={} stderr={} progress_out_time={:?}",
        operation,
        stdin_written.load(Ordering::Relaxed),
        stdin_bytes,
        output.stdout.total_bytes,
        output.stderr.total_bytes,
        progress_duration_seconds(&output.stdout)
    );
    if !status.success() {
        return Err(FfmpegRunError::NonZero {
            status,
            stderr: output.stderr.tail_lossy(),
        });
    }
    Ok(output)
}

/// 同步识别器使用的适配层：在独立 OS 线程运行同一个有界异步执行器并 join。
/// 不依赖调用方是否已有 Tokio runtime，也不会在 current_thread runtime 上 block_in_place。
pub fn run_ffmpeg_bounded_blocking(
    program: &Path,
    args: &[OsString],
    stdin_data: Option<Vec<u8>>,
    limit: Duration,
    operation: &str,
) -> Result<FfmpegOutput, FfmpegRunError> {
    let program = program.to_path_buf();
    let args = args.to_vec();
    let operation = operation.to_string();
    std::thread::Builder::new()
        .name("ffmpeg-bounded-runner".to_string())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| FfmpegRunError::Io(format!("FFmpeg runtime creation failed: {e}")))?;
            runtime.block_on(run_ffmpeg_bounded(
                &program, &args, stdin_data, limit, &operation,
            ))
        })
        .map_err(|e| FfmpegRunError::Io(format!("FFmpeg runner thread spawn failed: {e}")))?
        .join()
        .map_err(|_| FfmpegRunError::Io("FFmpeg runner thread panicked".to_string()))?
}

fn ffmpeg_args<I, S>(items: I) -> Vec<OsString>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    items
        .into_iter()
        .map(|item| item.as_ref().to_os_string())
        .collect()
}

/// 使用真实输出路径参数执行 PCM → AAC，但调用方负责临时文件与原子提交。
pub async fn encode_single_audio_with(
    program: &Path,
    data: &[u8],
    sample_rate: u32,
    channels: u16,
    output_path: &Path,
    limit: Duration,
) -> anyhow::Result<()> {
    if data.is_empty() {
        anyhow::bail!("No audio data provided for encoding");
    }
    let ffmpeg =
        try_resolve_ffmpeg_binary_with_budget_async(program, DEFAULT_EXPLICIT_RESOLVE_BUDGET)
            .await
            .map_err(anyhow::Error::msg)?;
    encode_single_audio_with_mode(&ffmpeg, data, sample_rate, channels, output_path, limit).await
}

pub async fn encode_single_audio_with_mode(
    ffmpeg: &ResolvedFfmpeg,
    data: &[u8],
    sample_rate: u32,
    channels: u16,
    output_path: &Path,
    limit: Duration,
) -> anyhow::Result<()> {
    if data.is_empty() {
        anyhow::bail!("No audio data provided for encoding");
    }
    let output_arg = match (output_path.parent(), output_path.file_name()) {
        (Some(parent), Some(name)) => to_short_path(parent).join(name),
        _ => output_path.to_path_buf(),
    };
    let sample_rate = sample_rate.to_string();
    let channels = channels.to_string();
    let mut args = ffmpeg_args([
        OsStr::new("-y"),
        OsStr::new("-v"),
        OsStr::new("error"),
        OsStr::new("-xerror"),
        OsStr::new("-f"),
        OsStr::new("f32le"),
        OsStr::new("-ar"),
        OsStr::new(&sample_rate),
        OsStr::new("-ac"),
        OsStr::new(&channels),
        OsStr::new("-i"),
        OsStr::new("pipe:0"),
    ]);
    args.extend(
        ffmpeg
            .aac_codec_args()
            .iter()
            .copied()
            .map(OsString::from),
    );
    args.extend(ffmpeg_args([
        OsStr::new("-b:a"),
        OsStr::new(VOICE_AAC_BITRATE),
        OsStr::new("-profile:a"),
        OsStr::new("aac_low"),
        OsStr::new("-movflags"),
        OsStr::new("+faststart"),
        OsStr::new("-f"),
        OsStr::new("mp4"),
        output_arg.as_os_str(),
    ]));
    run_ffmpeg_bounded(
        ffmpeg.path(),
        &args,
        Some(data.to_vec()),
        limit,
        "checkpoint encode",
    )
    .await?;
    Ok(())
}

/// 从已原子落盘的 WAV 编码 checkpoint。实时保存不再把大块 PCM 写入 FFmpeg stdin，
/// 因此 Windows 管道异常不会同时阻断 PCM writer 与唯一恢复材料的落盘。
pub async fn encode_wav_audio_with(
    program: &Path,
    wav_path: &Path,
    output_path: &Path,
    limit: Duration,
) -> anyhow::Result<()> {
    let ffmpeg =
        try_resolve_ffmpeg_binary_with_budget_async(program, DEFAULT_EXPLICIT_RESOLVE_BUDGET)
            .await
            .map_err(anyhow::Error::msg)?;
    encode_wav_audio_with_mode_inner(&ffmpeg, wav_path, output_path, limit, None).await
}

pub async fn encode_wav_audio_with_mode(
    ffmpeg: &ResolvedFfmpeg,
    wav_path: &Path,
    output_path: &Path,
    limit: Duration,
) -> anyhow::Result<()> {
    encode_wav_audio_with_mode_inner(ffmpeg, wav_path, output_path, limit, None).await
}

pub async fn encode_wav_audio_with_cancellable(
    program: &Path,
    wav_path: &Path,
    output_path: &Path,
    limit: Duration,
    cancellation: CancellationToken,
) -> anyhow::Result<()> {
    if cancellation.is_cancelled() {
        return Err(FfmpegRunError::Cancelled {
            operation: "checkpoint WAV encode".to_string(),
        }
        .into());
    }
    let ffmpeg = tokio::select! {
        biased;
        _ = cancellation.cancelled() => {
            return Err(FfmpegRunError::Cancelled {
                operation: "checkpoint WAV encode".to_string(),
            }
            .into());
        }
        resolved = try_resolve_ffmpeg_binary_with_budget_async(
            program,
            DEFAULT_EXPLICIT_RESOLVE_BUDGET,
        ) => resolved.map_err(anyhow::Error::msg)?,
    };
    encode_wav_audio_with_mode_inner(
        &ffmpeg,
        wav_path,
        output_path,
        limit,
        Some(cancellation),
    )
    .await
}

pub async fn encode_wav_audio_with_mode_cancellable(
    ffmpeg: &ResolvedFfmpeg,
    wav_path: &Path,
    output_path: &Path,
    limit: Duration,
    cancellation: CancellationToken,
) -> anyhow::Result<()> {
    encode_wav_audio_with_mode_inner(ffmpeg, wav_path, output_path, limit, Some(cancellation))
        .await
}

async fn encode_wav_audio_with_mode_inner(
    ffmpeg: &ResolvedFfmpeg,
    wav_path: &Path,
    output_path: &Path,
    limit: Duration,
    cancellation: Option<CancellationToken>,
) -> anyhow::Result<()> {
    let output_arg = match (output_path.parent(), output_path.file_name()) {
        (Some(parent), Some(name)) => to_short_path(parent).join(name),
        _ => output_path.to_path_buf(),
    };
    let wav_arg = match (wav_path.parent(), wav_path.file_name()) {
        (Some(parent), Some(name)) => to_short_path(parent).join(name),
        _ => wav_path.to_path_buf(),
    };
    let mut args = ffmpeg_args([
        OsStr::new("-nostdin"),
        OsStr::new("-y"),
        OsStr::new("-v"),
        OsStr::new("error"),
        OsStr::new("-xerror"),
        OsStr::new("-progress"),
        OsStr::new("pipe:1"),
        OsStr::new("-i"),
        wav_arg.as_os_str(),
    ]);
    args.extend(
        ffmpeg
            .aac_codec_args()
            .iter()
            .copied()
            .map(OsString::from),
    );
    args.extend(ffmpeg_args([
        OsStr::new("-b:a"),
        OsStr::new(VOICE_AAC_BITRATE),
        OsStr::new("-profile:a"),
        OsStr::new("aac_low"),
        OsStr::new("-movflags"),
        OsStr::new("+faststart"),
        OsStr::new("-f"),
        OsStr::new("mp4"),
        output_arg.as_os_str(),
    ]));
    match cancellation {
        Some(token) => {
            run_ffmpeg_bounded_cancellable(
                ffmpeg.path(),
                &args,
                None,
                limit,
                "checkpoint WAV encode",
                token,
            )
            .await?
        }
        None => {
            run_ffmpeg_bounded(ffmpeg.path(), &args, None, limit, "checkpoint WAV encode").await?
        }
    };
    Ok(())
}

pub async fn encode_single_audio(
    data: &[u8],
    sample_rate: u32,
    channels: u16,
    output_path: &PathBuf,
) -> anyhow::Result<()> {
    let ffmpeg = find_existing_ffmpeg_async().await.ok_or_else(|| {
        anyhow::anyhow!("FFmpeg not found. Install FFmpeg before saving recordings; no download is attempted during stop.")
    })?;
    encode_single_audio_with_mode(
        &ffmpeg,
        data,
        sample_rate,
        channels,
        output_path,
        CHECKPOINT_ENCODE_TIMEOUT,
    )
    .await
}

/// 临时文件即使在外层 timeout、cancellation 或 Drop 中也会被清理。
/// 原子 rename 后路径已不存在，Drop 的 remove_file 自然为空操作。
pub(crate) struct TemporaryFileGuard {
    path: PathBuf,
}

impl TemporaryFileGuard {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TemporaryFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub fn temporary_audio_path(final_path: &Path) -> anyhow::Result<PathBuf> {
    let parent = final_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Audio output has no parent directory"))?;
    let stem = final_path
        .file_stem()
        .and_then(OsStr::to_str)
        .unwrap_or("audio");
    let extension = final_path
        .extension()
        .and_then(OsStr::to_str)
        .unwrap_or("mp4");
    Ok(parent.join(format!(".{stem}.{}.tmp.{extension}", uuid::Uuid::new_v4())))
}

#[cfg(not(target_os = "windows"))]
pub fn atomic_replace_file(temp: &Path, destination: &Path) -> anyhow::Result<()> {
    std::fs::rename(temp, destination).map_err(Into::into)
}

#[cfg(target_os = "windows")]
pub fn atomic_replace_file(temp: &Path, destination: &Path) -> anyhow::Result<()> {
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };
    let from: Vec<u16> = std::os::windows::ffi::OsStrExt::encode_wide(temp.as_os_str())
        .chain(std::iter::once(0))
        .collect();
    let to: Vec<u16> = std::os::windows::ffi::OsStrExt::encode_wide(destination.as_os_str())
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        MoveFileExW(
            PCWSTR(from.as_ptr()),
            PCWSTR(to.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
        .map_err(|e| anyhow::anyhow!("Atomic MoveFileExW failed: {e}"))?;
    }
    Ok(())
}

fn progress_duration_seconds(stdout: &CapturedPipe) -> Option<f64> {
    let text = stdout.tail_lossy();
    let mut micros = None;
    for line in text.lines() {
        if let Some(value) = line
            .strip_prefix("out_time_us=")
            .or_else(|| line.strip_prefix("out_time_ms="))
        {
            if let Ok(value) = value.trim().parse::<f64>() {
                micros = Some(value);
            }
        }
    }
    micros.map(|value| value / 1_000_000.0)
}

/// 非空 + 全流解码 + 时长验证；不依赖机器额外安装 ffprobe。
pub async fn validate_audio_file_with(
    program: &Path,
    path: &Path,
    expected_duration_seconds: Option<f64>,
    limit: Duration,
) -> anyhow::Result<f64> {
    validate_audio_file_with_inner(program, path, expected_duration_seconds, limit, None).await
}

pub async fn validate_audio_file_with_cancellable(
    program: &Path,
    path: &Path,
    expected_duration_seconds: Option<f64>,
    limit: Duration,
    cancellation: CancellationToken,
) -> anyhow::Result<f64> {
    validate_audio_file_with_inner(
        program,
        path,
        expected_duration_seconds,
        limit,
        Some(cancellation),
    )
    .await
}

async fn validate_audio_file_with_inner(
    program: &Path,
    path: &Path,
    expected_duration_seconds: Option<f64>,
    limit: Duration,
    cancellation: Option<CancellationToken>,
) -> anyhow::Result<f64> {
    let size = std::fs::metadata(path)
        .map_err(|e| anyhow::anyhow!("Audio output stat failed: {e}"))?
        .len();
    if size == 0 {
        anyhow::bail!("Audio output is empty: {}", path.display());
    }
    let args = ffmpeg_args([
        OsStr::new("-nostdin"),
        OsStr::new("-v"),
        OsStr::new("error"),
        OsStr::new("-xerror"),
        OsStr::new("-progress"),
        OsStr::new("pipe:1"),
        OsStr::new("-i"),
        path.as_os_str(),
        OsStr::new("-map"),
        OsStr::new("0:a:0"),
        OsStr::new("-f"),
        OsStr::new("null"),
        OsStr::new("-"),
    ]);
    let output = match cancellation {
        Some(token) => {
            run_ffmpeg_bounded_cancellable(
                program,
                &args,
                None,
                limit,
                "audio decode validation",
                token,
            )
            .await
        }
        None => run_ffmpeg_bounded(program, &args, None, limit, "audio decode validation").await,
    }
    .map_err(|e| anyhow::anyhow!("Audio decode validation failed: {e}"))?;
    let measured = progress_duration_seconds(&output.stdout)
        .or_else(|| crate::audio::decoder::probe_audio_duration(path).ok())
        .filter(|duration| duration.is_finite() && *duration > 0.01)
        .ok_or_else(|| anyhow::anyhow!("Audio output has no valid audio duration"))?;
    if let Some(expected) =
        expected_duration_seconds.filter(|value| value.is_finite() && *value > 0.0)
    {
        let tolerance = (expected * 0.03).max(1.5);
        if (measured - expected).abs() > tolerance {
            anyhow::bail!(
                "Audio duration mismatch: expected {:.2}s, decoded {:.2}s (tolerance {:.2}s)",
                expected,
                measured,
                tolerance
            );
        }
    }
    info!(
        "Audio output validated: path={} bytes={} duration={:.3}s expected={:?}",
        path.display(),
        size,
        measured,
        expected_duration_seconds
    );
    Ok(measured)
}

pub async fn validate_audio_file(
    path: &Path,
    expected_duration_seconds: Option<f64>,
) -> anyhow::Result<f64> {
    let program = find_existing_ffmpeg_path_async()
        .await
        .ok_or_else(|| anyhow::anyhow!("FFmpeg not found for audio validation"))?;
    validate_audio_file_with(&program, path, expected_duration_seconds, VALIDATE_TIMEOUT).await
}

pub async fn write_wav_recovery(
    destination: &Path,
    samples: &[f32],
    sample_rate: u32,
) -> anyhow::Result<()> {
    if samples.is_empty() {
        anyhow::bail!("Cannot write empty WAV recovery");
    }
    let temp = TemporaryFileGuard::new(temporary_audio_path(destination)?);
    let data_size = (samples.len() * 2) as u32;
    let mut bytes = Vec::with_capacity(44 + data_size as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_size).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&sample_rate.to_le_bytes());
    bytes.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_size.to_le_bytes());
    for sample in samples {
        let value = (sample.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    let mut file = tokio::fs::File::create(temp.path()).await?;
    file.write_all(&bytes).await?;
    file.sync_all().await?;
    drop(file);
    atomic_replace_file(temp.path(), destination)?;
    info!(
        "PCM recovery WAV committed: {} samples -> {}",
        samples.len(),
        destination.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finalize_timeout_scales_with_duration_and_stays_bounded() {
        for invalid in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(finalize_timeout_for_duration(invalid), FINALIZE_TIMEOUT);
        }
        assert_eq!(finalize_timeout_for_duration(30.0), Duration::from_secs_f64(124.5));
        assert_eq!(
            finalize_timeout_for_duration(32.0 * 60.0),
            Duration::from_secs(408)
        );
        let two_hours = finalize_timeout_for_duration(2.0 * 60.0 * 60.0);
        assert_eq!(two_hours, Duration::from_secs(1200));
        assert!(two_hours >= Duration::from_secs(600));
        assert!(two_hours <= MAX_FINALIZE_TIMEOUT);
        assert_eq!(
            finalize_timeout_for_duration(7006.5),
            Duration::from_secs_f64(1170.975)
        );
        for huge in [24.0 * 60.0 * 60.0, 1.0e100, f64::MAX] {
            assert_eq!(finalize_timeout_for_duration(huge), MAX_FINALIZE_TIMEOUT);
        }
    }

    #[tokio::test]
    async fn spawn_failure_is_structured_and_bounded() {
        let missing = std::env::temp_dir().join(format!(
            "vox-missing-ffmpeg-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let started = std::time::Instant::now();
        let result = run_ffmpeg_bounded(
            &missing,
            &[],
            None,
            Duration::from_millis(100),
            "spawn failure injection",
        )
        .await;
        assert!(matches!(result, Err(FfmpegRunError::Spawn(_))));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[cfg(unix)]
    fn fake_ffmpeg(body: &str) -> tempfile::NamedTempFile {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(body.as_bytes()).unwrap();
        file.flush().unwrap();
        let mut permissions = file.as_file().metadata().unwrap().permissions();
        permissions.set_mode(0o755);
        file.as_file().set_permissions(permissions).unwrap();
        file
    }

    #[cfg(unix)]
    fn pid_is_alive_or_zombie(pid: &str) -> Option<String> {
        let output = std::process::Command::new("ps")
            .args(["-p", pid, "-o", "stat="])
            .output()
            .ok()?;
        let status = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if status.is_empty() {
            None
        } else {
            Some(status)
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ffmpeg_that_never_reads_stdin_is_killed_and_reaped() {
        let script = fake_ffmpeg("#!/bin/sh\nexec /bin/sleep 30\n");
        let started = std::time::Instant::now();
        let result = run_ffmpeg_bounded(
            script.path(),
            &[],
            Some(vec![1u8; 4 * 1024 * 1024]),
            Duration::from_millis(150),
            "stdin refusal injection",
        )
        .await;
        assert!(matches!(result, Err(FfmpegRunError::Timeout { .. })));
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stderr_is_drained_concurrently_and_memory_is_bounded() {
        let script = fake_ffmpeg(
            "#!/bin/sh\nwhile :; do printf '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\\n' >&2; done\n",
        );
        let result = run_ffmpeg_bounded(
            script.path(),
            &[],
            Some(vec![2u8; 2 * 1024 * 1024]),
            Duration::from_millis(200),
            "stderr flood injection",
        )
        .await;
        assert!(matches!(result, Err(FfmpegRunError::Timeout { .. })));
        // 本测试通过有界返回证明 drain 没有互相死锁；append_tail 的容量再做直接验证。
        let mut captured = CapturedPipe::default();
        for _ in 0..1000 {
            append_tail(&mut captured, &[7u8; 1024]);
        }
        assert_eq!(captured.tail.len(), STDERR_TAIL_LIMIT);
        assert!(captured.total_bytes > STDERR_TAIL_LIMIT as u64);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn never_exiting_child_leaves_no_process_or_zombie() {
        let pid_file = tempfile::NamedTempFile::new().unwrap();
        let script = fake_ffmpeg(&format!(
            "#!/bin/sh\necho $$ > '{}'\nexec /bin/sleep 30\n",
            pid_file.path().display()
        ));
        let result = run_ffmpeg_bounded(
            script.path(),
            &[],
            None,
            // The child must first be scheduled and write its PID before the
            // forced-kill path is exercised. 500 ms was too tight for `/bin/sh`
            // startup under load (and on some macOS hosts), leaving the file
            // empty even though the never-exiting child was killed and reaped.
            // Keep the assertion identical; give only the instrumentation a
            // realistic scheduling window. Production timeout paths are covered
            // separately with short injected limits.
            Duration::from_secs(5),
            "never exit injection",
        )
        .await;
        assert!(matches!(result, Err(FfmpegRunError::Timeout { .. })));
        let pid = std::fs::read_to_string(pid_file.path()).unwrap();
        let pid = pid.trim();
        assert!(!pid.is_empty());
        assert_eq!(
            pid_is_alive_or_zombie(pid),
            None,
            "pid {pid} 仍存活或为僵尸"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn non_zero_exit_is_not_success() {
        let script = fake_ffmpeg("#!/bin/sh\nprintf 'injected encoder failure' >&2\nexit 23\n");
        let result = run_ffmpeg_bounded(
            script.path(),
            &[],
            None,
            Duration::from_secs(2),
            "nonzero exit injection",
        )
        .await;
        match result {
            Err(FfmpegRunError::NonZero { status, stderr }) => {
                assert_eq!(status.code(), Some(23));
                assert!(stderr.contains("injected encoder failure"));
            }
            other => panic!("预期非零退出，实际 {other:?}"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn successful_child_drains_stdin_and_output() {
        let script = fake_ffmpeg("#!/bin/sh\n/bin/cat > /dev/null\nprintf 'ok'\n");
        let output = run_ffmpeg_bounded(
            script.path(),
            &[],
            Some(vec![3u8; 1024 * 1024]),
            Duration::from_secs(2),
            "success injection",
        )
        .await
        .unwrap();
        assert_eq!(output.stdout.tail_lossy(), "ok");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn external_cancellation_kills_reaps_and_joins_instead_of_detaching() {
        let pid_file = tempfile::NamedTempFile::new().unwrap();
        let script = fake_ffmpeg(&format!(
            "#!/bin/sh\necho $$ > '{}'\nexec /bin/sleep 30\n",
            pid_file.path().display()
        ));
        let cancellation = CancellationToken::new();
        let runner_cancel = cancellation.clone();
        let program = script.path().to_path_buf();
        let mut runner = tokio::spawn(async move {
            run_ffmpeg_bounded_cancellable(
                &program,
                &[],
                None,
                Duration::from_secs(30),
                "external cancellation injection",
                runner_cancel,
            )
            .await
        });
        for _ in 0..100 {
            if !std::fs::read_to_string(pid_file.path())
                .unwrap_or_default()
                .trim()
                .is_empty()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        cancellation.cancel();
        let result = tokio::time::timeout(Duration::from_secs(4), &mut runner)
            .await
            .expect("cancel 后必须有界 join")
            .unwrap();
        assert!(matches!(result, Err(FfmpegRunError::Cancelled { .. })));
        let pid = std::fs::read_to_string(pid_file.path()).unwrap();
        assert_eq!(pid_is_alive_or_zombie(pid.trim()), None);
        assert!(runner.is_finished());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn second_join_timeout_returns_without_dropping_or_waiting_unbounded() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let mut task = tokio::spawn(async move {
            let _ = started_tx.send(());
            // 模拟在同步 OS/第三方调用里：abort 只能等下一次 async 取消点。
            std::thread::sleep(Duration::from_millis(500));
            Ok::<(), String>(())
        });
        started_rx.await.unwrap();
        let started = std::time::Instant::now();
        let outcome = abort_and_join_bounded(
            &mut task,
            Duration::from_millis(20),
            Duration::from_millis(20),
        )
        .await;
        assert!(matches!(outcome, BoundedJoinOutcome::TimedOut));
        assert!(started.elapsed() < Duration::from_millis(300));
        assert!(!task.is_finished(), "测试前提：同步阻塞尚未结束");
        // handle 没有被 helper 消费或 drop；阻塞结束后仍可由 owner join。
        let _ = (&mut task).await;
        assert!(task.is_finished());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn encode_single_and_wav_pass_exact_aac_mode_argv_without_cross_binary_leakage() {
        use super::super::ffmpeg::AacEncoderMode;
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let argv_log = temp.path().join("argv.log");
        let recorder = temp.path().join("recorder.sh");
        std::fs::write(
            &recorder,
            format!(
                "#!/bin/sh\n/bin/cat > /dev/null\nprintf '%s\\n' \"$*\" >> '{}'\nfor arg in \"$@\"; do last=\"$arg\"; done\ndd if=/dev/zero of=\"$last\" bs=2048 count=1 2>/dev/null\nexit 0\n",
                argv_log.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&recorder).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&recorder, perms).unwrap();

        let wav_in = temp.path().join("in.wav");
        write_wav_recovery(&wav_in, &[0.1f32; 4800], 48000)
            .await
            .unwrap();

        // 1. Explicit Default vs NmrAbr mode binding on both PCM and WAV callsites.
        let default_ffmpeg = ResolvedFfmpeg::new(recorder.clone(), AacEncoderMode::Default);
        let nmr_abr_ffmpeg = ResolvedFfmpeg::new(recorder.clone(), AacEncoderMode::NmrAbr);

        encode_single_audio_with_mode(
            &default_ffmpeg,
            &[0u8; 4096],
            48000,
            1,
            &temp.path().join("single_default.mp4"),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        encode_single_audio_with_mode(
            &nmr_abr_ffmpeg,
            &[0u8; 4096],
            48000,
            1,
            &temp.path().join("single_abr.mp4"),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        encode_wav_audio_with_mode(
            &default_ffmpeg,
            &wav_in,
            &temp.path().join("wav_default.mp4"),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        encode_wav_audio_with_mode(
            &nmr_abr_ffmpeg,
            &wav_in,
            &temp.path().join("wav_abr.mp4"),
            Duration::from_secs(5),
        )
        .await
        .unwrap();

        let logged = std::fs::read_to_string(&argv_log).unwrap();
        let lines = logged.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), 4);
        assert!(lines[0].contains("-i pipe:0 -c:a aac -b:a 96k"));
        assert!(!lines[0].contains("-aac_rc"));
        assert!(lines[1].contains("-i pipe:0 -c:a aac -aac_coder nmr -aac_rc abr -b:a 96k"));
        assert!(lines[2].contains("-c:a aac -b:a 96k"));
        assert!(!lines[2].contains("-aac_rc"));
        assert!(lines[3].contains("-c:a aac -aac_coder nmr -aac_rc abr -b:a 96k"));

        // 2. End-to-end `encode_*_with(&Path)`: renamed `ffmpeg9` failing default
        // self-test gets `NmrAbr`, followed immediately by an 8.0-style wrapper
        // that exits 8 if `-aac_rc` is ever leaked across binaries.
        let ffmpeg9_log = temp.path().join("ffmpeg9.log");
        let ffmpeg9 = temp.path().join("ffmpeg9");
        std::fs::write(
            &ffmpeg9,
            format!(
                "#!/bin/sh\n/bin/cat > /dev/null\ncase \"$*\" in\n  *\"encoder=aac\"*) printf '  -aac_rc <int>\\n'; exit 0 ;;\nesac\nprintf '%s\\n' \"$*\" >> '{}'\nfor arg in \"$@\"; do last=\"$arg\"; done\ncase \"$*\" in\n  *\"-aac_coder nmr -aac_rc abr\"*) dd if=/dev/zero of=\"$last\" bs=2048 count=1 2>/dev/null; exit 0 ;;\n  *) dd if=/dev/zero of=\"$last\" bs=44 count=1 2>/dev/null; exit 1 ;;\nesac\n",
                ffmpeg9_log.display()
            ),
        )
        .unwrap();
        let mut perms9 = std::fs::metadata(&ffmpeg9).unwrap().permissions();
        perms9.set_mode(0o755);
        std::fs::set_permissions(&ffmpeg9, perms9).unwrap();

        encode_single_audio_with(
            &ffmpeg9,
            &[0u8; 4096],
            48000,
            1,
            &temp.path().join("from_ffmpeg9.mp4"),
            Duration::from_secs(10),
        )
        .await
        .unwrap();
        let ffmpeg9_calls = std::fs::read_to_string(&ffmpeg9_log).unwrap();
        assert!(
            ffmpeg9_calls
                .lines()
                .last()
                .unwrap()
                .contains("-c:a aac -aac_coder nmr -aac_rc abr -b:a 96k"),
            "unexpected ffmpeg9 calls: {ffmpeg9_calls}"
        );

        let wrapper8 = temp.path().join(".tmp_wrapper_ffmpeg8");
        std::fs::write(
            &wrapper8,
            "#!/bin/sh\n/bin/cat > /dev/null\ncase \"$*\" in\n  *-aac_rc*) echo \"Unrecognized option 'aac_rc'\" >&2; exit 8 ;;\n  *\"encoder=aac\"*) printf '  -aac_coder <int>\\n'; exit 0 ;;\nesac\nfor arg in \"$@\"; do last=\"$arg\"; done\ndd if=/dev/zero of=\"$last\" bs=2048 count=1 2>/dev/null\nexit 0\n",
        )
        .unwrap();
        let mut perms8 = std::fs::metadata(&wrapper8).unwrap().permissions();
        perms8.set_mode(0o755);
        std::fs::set_permissions(&wrapper8, perms8).unwrap();

        encode_wav_audio_with(
            &wrapper8,
            &wav_in,
            &temp.path().join("from_wrapper8.mp4"),
            Duration::from_secs(10),
        )
        .await
        .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_duration_exceeding_encode_limit_does_not_starve_encode_or_block_cancellation() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;

        fn write_atomic_script(dir: &Path, name: &str, body: &str) -> PathBuf {
            let path = dir.join(name);
            let tmp = dir.join(format!(".{name}.{}.tmp", uuid::Uuid::new_v4()));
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

        struct HangingScriptCleanup {
            script_path: PathBuf,
            pid_log: PathBuf,
        }

        impl Drop for HangingScriptCleanup {
            fn drop(&mut self) {
                // Remove script first so confirmation retry #2 sees a missing
                // binary and exits immediately without spawning a 2nd child.
                let _ = std::fs::remove_file(&self.script_path);
                if let Ok(raw) = std::fs::read_to_string(&self.pid_log) {
                    for pid in raw.split_whitespace() {
                        if !pid.is_empty() {
                            let _ = std::process::Command::new("kill")
                                .args(["-9", pid])
                                .status();
                        }
                    }
                }
            }
        }

        let temp = tempfile::tempdir().unwrap();

        // 1. Cold probe sleeps 2.0s (> caller's 1.5s encode `limit`, < 4.0s
        // probe timeout), and actual encode sleeps 0.2s (so v2's `.max(10ms)`
        // clamp would deterministically time out!). Under v3, probe uses an
        // independent resolve budget and the encode receives its full 1.5s limit.
        let slow_probe_encoder = write_atomic_script(
            temp.path(),
            "slow_probe_encoder.sh",
            "#!/bin/sh\ncase \"$*\" in\n  *\"-f lavfi\"*)\n    /bin/sleep 2\n    for arg in \"$@\"; do last=\"$arg\"; done\n    dd if=/dev/zero of=\"$last\" bs=2048 count=1 2>/dev/null\n    exit 0\n    ;;\nesac\n/bin/cat > /dev/null\n/bin/sleep 0.2\nfor arg in \"$@\"; do last=\"$arg\"; done\ndd if=/dev/zero of=\"$last\" bs=2048 count=1 2>/dev/null\nexit 0\n",
        );
        let out_mp4 = temp.path().join("unstarved_encode.mp4");
        encode_single_audio_with(
            &slow_probe_encoder,
            &[0u8; 4096],
            48000,
            1,
            &out_mp4,
            Duration::from_millis(1500),
        )
        .await
        .expect("cold probe exceeding encode limit must not clamp encode timeout to 10ms");
        assert!(std::fs::metadata(&out_mp4).unwrap().len() >= 2048);

        // 2. `encode_wav_audio_with_cancellable` aborts promptly on cancellation
        // even while `program`'s cold probe is still running.
        let wav_in = temp.path().join("cancel_in.wav");
        write_wav_recovery(&wav_in, &[0.1f32; 4800], 48000)
            .await
            .unwrap();
        let pid_log = temp.path().join("hanging_probe.pids");
        let hanging_probe = write_atomic_script(
            temp.path(),
            "hanging_probe_ffmpeg.sh",
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$$\" >> '{}'\nexec /bin/sleep 15\n",
                pid_log.display()
            ),
        );
        let _cleanup = HangingScriptCleanup {
            script_path: hanging_probe.clone(),
            pid_log: pid_log.clone(),
        };

        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();
        let pid_log_wait = pid_log.clone();
        tokio::spawn(async move {
            for _ in 0..100 {
                if std::fs::read_to_string(&pid_log_wait)
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            cancel_trigger.cancel();
        });

        let cancel_started = std::time::Instant::now();
        let err = encode_wav_audio_with_cancellable(
            &hanging_probe,
            &wav_in,
            &temp.path().join("cancelled.mp4"),
            Duration::from_secs(10),
            cancel,
        )
        .await
        .expect_err("cancellation during cold probe must abort encode_wav_audio_with_cancellable");
        assert!(
            matches!(
                err.downcast_ref::<FfmpegRunError>(),
                Some(FfmpegRunError::Cancelled { .. })
            ),
            "expected FfmpegRunError::Cancelled, got {err:?}"
        );
        assert!(
            cancel_started.elapsed() < Duration::from_secs(4),
            "cancellation waited too long: {:?}",
            cancel_started.elapsed()
        );
    }
}
