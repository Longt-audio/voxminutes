use super::encode::{
    abort_and_join_bounded, atomic_replace_file, encode_wav_audio_with_cancellable,
    run_ffmpeg_bounded_cancellable, temporary_audio_path, validate_audio_file,
    validate_audio_file_with, validate_audio_file_with_cancellable, write_wav_recovery,
    BoundedJoinOutcome, TemporaryFileGuard, CHECKPOINT_ENCODE_TIMEOUT, CHECKPOINT_VALIDATE_TIMEOUT,
    FINALIZE_TIMEOUT,
};
use super::ffmpeg::find_existing_ffmpeg_path;
use super::recording_state::AudioChunk;
use crate::win_short_path::to_short_path_string;
use anyhow::{anyhow, Result};
use log::{error, info, warn};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// 完整 WAV 已是权威产物；可选 encoder 只给极短自然收尾机会，随后取消并 kill/reap。
const OPTIONAL_ENCODER_GRACE: Duration = Duration::from_secs(1);
const OPTIONAL_ENCODER_ABORT_GRACE: Duration = Duration::from_secs(2);
/// 尾片 WAV 写盘也必须有界，不能无限占用 finalize 总预算。
const TAIL_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
/// MP4 快路径等待在飞 encoder 时预留的清理时间（协作取消 + abort join）。
const FINALIZE_CLEANUP_RESERVE: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct AudioData {
    data: Vec<f32>,
}

struct CheckpointEncodeTask {
    handle: JoinHandle<Result<()>>,
    cancel: CancellationToken,
}

struct FinalizeBudget {
    deadline: tokio::time::Instant,
    limit: Duration,
    cancellation: CancellationToken,
}

impl FinalizeBudget {
    fn new(limit: Duration, cancellation: CancellationToken) -> Self {
        Self {
            deadline: tokio::time::Instant::now() + limit,
            limit,
            cancellation,
        }
    }

    fn remaining(&self) -> Result<Duration> {
        if self.cancellation.is_cancelled() {
            return Err(anyhow!(
                "Audio finalize/recovery was cancelled by its writer owner"
            ));
        }
        let remaining = self
            .deadline
            .saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(anyhow!(
                "Audio finalize/recovery exceeded its total {:.1}s budget",
                self.limit.as_secs_f64()
            ));
        }
        Ok(remaining)
    }
}

/// 尾片 WAV 写盘的可取消/有界外壳；超时后 future 被 drop，TemporaryFileGuard 清理半成品。
async fn run_bounded_tail_write<F>(
    future: F,
    limit: Duration,
    cancellation: &CancellationToken,
) -> Result<()>
where
    F: Future<Output = Result<()>>,
{
    tokio::select! {
        result = future => result,
        _ = cancellation.cancelled() => Err(anyhow!(
            "Audio tail WAV write was cancelled by its writer owner"
        )),
        _ = tokio::time::sleep(limit) => Err(anyhow!(
            "Audio tail WAV write exceeded its {:.1}s bound; recovery inputs preserved",
            limit.as_secs_f64()
        )),
    }
}

/// 由单一 writer task 拥有的增量保存器；不再与停止任务共享一把 FFmpeg 锁。
pub struct IncrementalAudioSaver {
    checkpoint_buffer: Vec<AudioData>,
    checkpoint_interval_samples: usize,
    checkpoint_count: u32,
    next_chunk_index: u32,
    /// 正常 finalize 的独立逐片期望样本数；崩溃恢复不新增 manifest 状态机。
    checkpoint_samples: Vec<u64>,
    checkpoints_dir: PathBuf,
    meeting_folder: PathBuf,
    sample_rate: u32,
    total_samples: u64,
    ffmpeg_path: Option<PathBuf>,
    encode_timeout: Duration,
    finalize_timeout: Duration,
    /// 最多一个在飞编码；PCM writer 只负责原子 WAV 落盘，不等待此任务。
    encode_task: Option<CheckpointEncodeTask>,
    /// RecordingSaver 的外部停止超时与 Drop 共用；FFmpeg 收到后会 kill + wait。
    cancellation: CancellationToken,
    /// 实时阶段一次失败后不再逐分片撞同一个坏编码器；finalize 仍会从 WAV 重试。
    realtime_encode_failed: bool,
    /// 仅用于诊断与最终错误上下文，不再作为停止时放弃恢复的闩锁。
    recovery_error: Option<String>,
}

impl IncrementalAudioSaver {
    pub fn new(meeting_folder: PathBuf, sample_rate: u32) -> Result<Self> {
        Self::new_with_ffmpeg(
            meeting_folder,
            sample_rate,
            find_existing_ffmpeg_path(),
            CHECKPOINT_ENCODE_TIMEOUT,
            FINALIZE_TIMEOUT,
        )
    }

    pub(crate) fn new_with_ffmpeg(
        meeting_folder: PathBuf,
        sample_rate: u32,
        ffmpeg_path: Option<PathBuf>,
        encode_timeout: Duration,
        finalize_timeout: Duration,
    ) -> Result<Self> {
        let checkpoints_dir = meeting_folder.join(".checkpoints");
        if !checkpoints_dir.is_dir() {
            return Err(anyhow!(
                "Checkpoints directory does not exist: {}",
                checkpoints_dir.display()
            ));
        }
        Ok(Self {
            checkpoint_buffer: Vec::new(),
            checkpoint_interval_samples: sample_rate as usize * 30,
            checkpoint_count: 0,
            next_chunk_index: 0,
            checkpoint_samples: Vec::new(),
            checkpoints_dir,
            meeting_folder,
            sample_rate,
            total_samples: 0,
            ffmpeg_path,
            encode_timeout,
            finalize_timeout,
            encode_task: None,
            cancellation: CancellationToken::new(),
            realtime_encode_failed: false,
            recovery_error: None,
        })
    }

    pub(crate) fn set_cancellation_token(&mut self, cancellation: CancellationToken) {
        self.cancellation = cancellation;
    }

    pub async fn add_chunk(&mut self, chunk: AudioChunk) -> Result<()> {
        self.total_samples = self.total_samples.saturating_add(chunk.data.len() as u64);
        self.checkpoint_buffer.push(AudioData { data: chunk.data });
        let buffered: usize = self.checkpoint_buffer.iter().map(|c| c.data.len()).sum();
        if buffered >= self.checkpoint_interval_samples {
            self.save_checkpoint().await?;
            self.checkpoint_buffer.clear();
        }
        Ok(())
    }

    fn buffered_samples(&self) -> Vec<f32> {
        self.checkpoint_buffer
            .iter()
            .flat_map(|chunk| chunk.data.iter().copied())
            .collect()
    }

    async fn save_checkpoint(&mut self) -> Result<()> {
        self.save_checkpoint_inner(true).await
    }

    async fn save_checkpoint_inner(&mut self, schedule_realtime_encode: bool) -> Result<()> {
        let audio_data = self.buffered_samples();
        if audio_data.is_empty() {
            warn!("Attempted to save empty checkpoint, skipping");
            return Ok(());
        }
        let index = self.next_chunk_index;
        let duration_seconds = audio_data.len() as f64 / self.sample_rate as f64;
        let recovery_path = self
            .checkpoints_dir
            .join(format!("audio_chunk_{index:03}.recovery.wav"));

        // 可靠性顺序不可反过来：先让这一段 PCM 成为不可变、原子可见的 WAV，
        // 再启动任何外部编码器。MP4 只是 WAV 的可选优化产物，不是唯一恢复材料。
        write_wav_recovery(&recovery_path, &audio_data, self.sample_rate).await?;
        self.checkpoint_samples.push(audio_data.len() as u64);
        self.checkpoint_count += 1;
        self.next_chunk_index += 1;
        info!(
            "Checkpoint WAV durable: index={} duration={:.3}s samples={} path={}",
            index,
            duration_seconds,
            audio_data.len(),
            recovery_path.display()
        );
        if !schedule_realtime_encode {
            return Ok(());
        }

        self.reap_encode_task(false).await;
        if self.encode_task.is_some() {
            info!(
                "Checkpoint encode deferred: index={} still has one bounded encoder in flight",
                index
            );
            return Ok(());
        }
        if self.realtime_encode_failed {
            info!(
                "Checkpoint encode deferred: index={} realtime encoder circuit is open; finalize will retry from WAV",
                index
            );
            return Ok(());
        }
        let Some(program) = self.ffmpeg_path.clone() else {
            self.recovery_error =
                Some("FFmpeg not found locally; all checkpoints preserved as WAV".to_string());
            return Ok(());
        };

        let checkpoint_path = self
            .checkpoints_dir
            .join(format!("audio_chunk_{index:03}.mp4"));
        let encode_timeout = self.encode_timeout;
        // 分片验证不能用 finalize 总预算：否则一个卡住的可选验证会吃掉整段停止预算。
        // 生产值为 20s；测试注入的短 encode_timeout 继续生效，便于故障注入。
        let validation_timeout = self.encode_timeout.min(CHECKPOINT_VALIDATE_TIMEOUT);
        info!(
            "Checkpoint encode scheduled from durable WAV: index={} duration={:.3}s validation_timeout={:.1}s",
            index,
            duration_seconds,
            validation_timeout.as_secs_f64()
        );
        let cancel = self.cancellation.child_token();
        let task_cancellation = cancel.clone();
        self.encode_task = Some(CheckpointEncodeTask {
            handle: tokio::spawn(async move {
                encode_wav_checkpoint(
                    &program,
                    &recovery_path,
                    &checkpoint_path,
                    Some(duration_seconds),
                    encode_timeout,
                    validation_timeout,
                    task_cancellation,
                )
                .await
            }),
            cancel,
        });
        Ok(())
    }

    fn record_encode_result(
        &mut self,
        result: std::result::Result<Result<()>, tokio::task::JoinError>,
    ) {
        match result {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let message = format!("checkpoint background encode/validation failed: {e}");
                error!("❌ {}；WAV 保留，停止时允许重试", message);
                self.realtime_encode_failed = true;
                self.recovery_error = Some(message);
            }
            Err(e) => {
                let message = format!("checkpoint background encode task join failed: {e}");
                error!("❌ {}；WAV 保留，停止时允许重试", message);
                self.realtime_encode_failed = true;
                self.recovery_error = Some(message);
            }
        }
    }

    /// wait=false 只回收已经完成的结果，绝不等待正在运行的编码器。
    async fn reap_encode_task(&mut self, wait: bool) {
        let should_reap = self
            .encode_task
            .as_ref()
            .is_some_and(|task| wait || task.handle.is_finished());
        if !should_reap {
            return;
        }
        let Some(task) = self.encode_task.take() else {
            return;
        };
        let result = task.handle.await;
        self.record_encode_result(result);
    }

    /// 完整 WAV 序列是 finalize 的主路径；扫描只读 WAV 头，不启动/等待任何编码器。
    fn has_complete_wav_sequence(&self) -> bool {
        let checkpoints_dir = self.meeting_folder.join(".checkpoints");
        match scan_checkpoint_parts(&checkpoints_dir) {
            Ok(parts) if parts.len() == self.next_chunk_index as usize => {
                matches!(complete_wav_sequence(&parts), Ok(Some(_)))
            }
            _ => false,
        }
    }

    /// 完整 WAV 已可独立完成成品；可选 encoder 只给极短自然收尾机会。
    /// 卡住时主动 cancel + kill/reap，并把清理失败限制在本函数内，绝不阻塞 WAV 合成。
    async fn reclaim_optional_encoder_after_wav(&mut self) {
        if self.encode_task.is_none() {
            return;
        }
        let finished = {
            let task = self.encode_task.as_mut().expect("checked above");
            tokio::time::timeout(OPTIONAL_ENCODER_GRACE, &mut task.handle).await
        };
        if let Ok(result) = finished {
            self.encode_task.take();
            self.record_encode_result(result);
            return;
        }

        let outcome = {
            let task = self.encode_task.as_mut().expect("checked above");
            task.cancel.cancel();
            abort_and_join_bounded(
                &mut task.handle,
                OPTIONAL_ENCODER_ABORT_GRACE,
                OPTIONAL_ENCODER_ABORT_GRACE,
            )
            .await
        };
        match outcome {
            BoundedJoinOutcome::Joined(result) => {
                self.encode_task.take();
                match result {
                    Ok(Ok(())) => info!(
                        "Optional checkpoint encoder finished before complete WAV finalize"
                    ),
                    Ok(Err(e)) => warn!(
                        "Optional checkpoint encoder stopped after complete WAV; WAV remains authoritative: {e}"
                    ),
                    Err(e) => warn!(
                        "Optional checkpoint encoder join failed after complete WAV; WAV remains authoritative: {e}"
                    ),
                }
            }
            BoundedJoinOutcome::TimedOut => {
                // 保留句柄给 writer 的最终 abort_and_join 重试；不得在这里重新启动后台编码。
                warn!(
                    "Optional checkpoint encoder still running after bounded cancel/abort; complete WAV finalize continues and JoinHandle is retained for retry"
                );
            }
        }
    }

    /// 只有 WAV 不完整、确实需要 MP4 快路径时才等待在飞 encoder。
    /// 等待和清理都从同一个 finalize 总预算里扣除，并为 cancel/abort 预留时间。
    async fn join_encode_task_for_finalize(&mut self, budget: &FinalizeBudget) -> Result<()> {
        if self.encode_task.is_none() {
            return Ok(());
        }
        let remaining = budget.remaining().unwrap_or(Duration::ZERO);
        let wait = remaining.saturating_sub(FINALIZE_CLEANUP_RESERVE);
        if !wait.is_zero() {
            let joined = {
                let task = self.encode_task.as_mut().expect("checked above");
                tokio::time::timeout(wait, &mut task.handle).await
            };
            if let Ok(result) = joined {
                self.encode_task.take();
                self.record_encode_result(result);
                return Ok(());
            }
        }

        let cleanup_budget = budget.remaining().unwrap_or(Duration::ZERO);
        let cooperative = cleanup_budget.min(OPTIONAL_ENCODER_ABORT_GRACE);
        let abort = cleanup_budget
            .saturating_sub(cooperative)
            .min(OPTIONAL_ENCODER_ABORT_GRACE);
        let outcome = {
            let task = self.encode_task.as_mut().expect("checked above");
            task.cancel.cancel();
            abort_and_join_bounded(&mut task.handle, cooperative, abort).await
        };
        match outcome {
            BoundedJoinOutcome::Joined(result) => {
                self.encode_task.take();
                self.record_encode_result(result);
                Err(anyhow!(
                    "Audio is recoverable but not completed: finalize total budget/cancellation reached before MP4 fast path; checkpoint encoder was joined and recovery inputs preserved"
                ))
            }
            BoundedJoinOutcome::TimedOut => Err(anyhow!(
                "Audio is recoverable but not completed: checkpoint encoder did not finish after cooperative cancel and abort grace; JoinHandle retained for retry and recovery inputs preserved"
            )),
        }
    }

    /// writer 的每个退出路径都必须先确认嵌套 encoder 已回收。
    /// 第二次 join 仍超时时保留 `encode_task`，由上层返回错误并允许再次清理。
    pub(crate) async fn abort_and_join_encode_task(&mut self) -> Result<()> {
        self.abort_and_join_encode_task_with_limits(Duration::from_secs(5), Duration::from_secs(2))
            .await
    }

    async fn abort_and_join_encode_task_with_limits(
        &mut self,
        cooperative_grace: Duration,
        abort_grace: Duration,
    ) -> Result<()> {
        self.cancellation.cancel();
        if self.encode_task.is_none() {
            return Ok(());
        }
        let outcome = {
            let task = self.encode_task.as_mut().expect("checked above");
            task.cancel.cancel();
            abort_and_join_bounded(&mut task.handle, cooperative_grace, abort_grace).await
        };
        match outcome {
            BoundedJoinOutcome::Joined(result) => {
                self.encode_task.take();
                self.record_encode_result(result);
                Ok(())
            }
            BoundedJoinOutcome::TimedOut => Err(anyhow!(
                "Nested checkpoint encoder is still running after bounded abort; JoinHandle retained"
            )),
        }
    }

    /// 成品验证成功后返回；绝不在此处删除 checkpoints，清理由历史状态提交方执行。
    pub async fn finalize(&mut self) -> Result<PathBuf> {
        info!("Finalizing incremental recording: writer drained, flushing tail");
        let budget = FinalizeBudget::new(self.finalize_timeout, self.cancellation.clone());
        if !self.checkpoint_buffer.is_empty() {
            // 尾片只需持久化 WAV；最终完整序列会一次合成，不再启动额外分片编码。
            // 写盘同样受总预算与取消约束，超时后 TemporaryFileGuard 清理半成品。
            let tail_limit = budget.remaining()?.min(TAIL_WRITE_TIMEOUT);
            run_bounded_tail_write(
                self.save_checkpoint_inner(false),
                tail_limit,
                &budget.cancellation,
            )
            .await?;
            self.checkpoint_buffer.clear();
        }
        if self.total_samples == 0 || self.next_chunk_index == 0 {
            let buffered: usize = self.checkpoint_buffer.iter().map(|c| c.data.len()).sum();
            error!(
                "❌ 音频检查点数为 0：buffer={} 块 / {} 采样点，总接收={} 采样点",
                self.checkpoint_buffer.len(),
                buffered,
                self.total_samples
            );
            return Err(anyhow!(
                "No audio checkpoints to merge - recording may have failed"
            ));
        }
        // 先按实际 WAV/MP4 完整性选择主路径。完整 WAV 不依赖可选 encoder，
        // 因此绝不在 WAV 合成前无条件 join；只有需要 MP4 快路径才在预算内等待编码器。
        if self.has_complete_wav_sequence() {
            self.reclaim_optional_encoder_after_wav().await;
        } else {
            self.join_encode_task_for_finalize(&budget).await?;
        }

        let expected_duration = self.total_samples as f64 / self.sample_rate as f64;
        let checkpoint_durations = self
            .checkpoint_samples
            .iter()
            .map(|samples| *samples as f64 / self.sample_rate as f64)
            .collect::<Vec<_>>();
        let final_audio_path = self.meeting_folder.join("audio.mp4");
        let program = self
            .ffmpeg_path
            .clone()
            .ok_or_else(|| anyhow!("FFmpeg not found for final recovery/merge"))?;
        // 完整 WAV 一次合成；只有 WAV 不完整时才校验完整 MP4 快路径。
        recover_checkpoint_audio(
            &self.meeting_folder,
            &program,
            Some(expected_duration),
            Some(self.next_chunk_index as usize),
            Some(&checkpoint_durations),
            &budget,
        )
        .await
        .map_err(|e| {
            if let Some(previous) = &self.recovery_error {
                anyhow!("Audio is recoverable but not completed: {e}; earlier encode error: {previous}; checkpoints and WAV fallbacks were preserved")
            } else {
                anyhow!("Audio is recoverable but not completed: {e}; checkpoints and WAV fallbacks were preserved")
            }
        })?;
        if let Some(previous) = self.recovery_error.take() {
            info!(
                "Earlier checkpoint encode error recovered from durable WAV at finalize: {}",
                previous
            );
        }
        info!(
            "Finalized recording without deleting recovery inputs: {}",
            final_audio_path.display()
        );
        Ok(final_audio_path)
    }

    pub fn get_meeting_folder(&self) -> &PathBuf {
        &self.meeting_folder
    }

    pub fn get_checkpoint_count(&self) -> u32 {
        self.checkpoint_count
    }
}

impl Drop for IncrementalAudioSaver {
    fn drop(&mut self) {
        // 可控退出必须先走 abort_and_join_encode_task；同步 Drop 仅是最后防线。
        self.cancellation.cancel();
        if let Some(task) = &self.encode_task {
            task.cancel.cancel();
            task.handle.abort();
        }
    }
}

async fn encode_wav_checkpoint(
    program: &Path,
    wav_path: &Path,
    checkpoint_path: &Path,
    expected_duration_seconds: Option<f64>,
    encode_timeout: Duration,
    validation_timeout: Duration,
    cancellation: CancellationToken,
) -> Result<()> {
    let temp = TemporaryFileGuard::new(temporary_audio_path(checkpoint_path)?);
    info!(
        "Checkpoint encode started from WAV: wav={} temp={} expected={:?}",
        wav_path.display(),
        temp.path().display(),
        expected_duration_seconds
    );
    let result = async {
        encode_wav_audio_with_cancellable(
            program,
            wav_path,
            temp.path(),
            encode_timeout,
            cancellation.clone(),
        )
        .await?;
        validate_audio_file_with_cancellable(
            program,
            temp.path(),
            expected_duration_seconds,
            validation_timeout,
            cancellation,
        )
        .await?;
        atomic_replace_file(temp.path(), checkpoint_path)?;
        info!(
            "Checkpoint MP4 committed and decoded: {}",
            checkpoint_path.display()
        );
        Result::<()>::Ok(())
    }
    .await;
    result
}

fn ffmpeg_args(items: &[OsString]) -> Vec<OsString> {
    items.to_vec()
}

fn os(value: &str) -> OsString {
    OsString::from(value)
}

/// 完整输入序列只走一次 concat + AAC encode；输出和 concat 清单均由 guard 清理。
async fn concat_and_encode_checkpoints(
    program: &Path,
    checkpoint_files: &[PathBuf],
    output: &Path,
    expected_duration_seconds: Option<f64>,
    budget: &FinalizeBudget,
    input_kind: &str,
) -> Result<f64> {
    if checkpoint_files.is_empty() {
        return Err(anyhow!("No checkpoint files to concatenate"));
    }
    let parent = output
        .parent()
        .ok_or_else(|| anyhow!("Final audio has no parent directory"))?;
    let checkpoints_dir = parent.join(".checkpoints");
    std::fs::create_dir_all(&checkpoints_dir)?;
    let concat_file = TemporaryFileGuard::new(
        checkpoints_dir.join(format!(".concat.{}.txt", uuid::Uuid::new_v4())),
    );
    let mut list_content = String::new();
    for path in checkpoint_files {
        let canonical = path.canonicalize()?;
        let short_path = to_short_path_string(&canonical);
        list_content.push_str(&format!("file '{}'\n", short_path.replace('\'', "'\\''")));
    }
    tokio::fs::write(concat_file.path(), list_content).await?;
    let temp_output = TemporaryFileGuard::new(temporary_audio_path(output)?);
    let concat_arg = to_short_path_string(concat_file.path());
    let args = ffmpeg_args(&[
        os("-nostdin"),
        os("-v"),
        os("error"),
        os("-xerror"),
        os("-f"),
        os("concat"),
        os("-safe"),
        os("0"),
        os("-i"),
        OsString::from(&concat_arg),
        os("-c:a"),
        os("aac"),
        os("-b:a"),
        os("192k"),
        os("-ar"),
        os("48000"),
        os("-ac"),
        os("1"),
        os("-movflags"),
        os("+faststart"),
        os("-y"),
        temp_output.path().as_os_str().to_os_string(),
    ]);
    info!(
        "Finalize {} concat started once: checkpoints={} temp={}",
        input_kind,
        checkpoint_files.len(),
        temp_output.path().display()
    );
    let result = async {
        run_ffmpeg_bounded_cancellable(
            program,
            &args,
            None,
            budget.remaining()?,
            "finalize concat encode",
            budget.cancellation.clone(),
        )
        .await?;
        let measured = validate_audio_file_with_cancellable(
            program,
            temp_output.path(),
            expected_duration_seconds,
            budget.remaining()?,
            budget.cancellation.clone(),
        )
        .await?;
        budget.remaining()?;
        atomic_replace_file(temp_output.path(), output)?;
        info!("Finalize atomic replace committed: {}", output.display());
        Ok(measured)
    }
    .await;
    if result.is_err() {
        warn!(
            "Finalize failed; preserving {} checkpoints and all recovery inputs",
            checkpoint_files.len()
        );
    }
    result
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioRecoveryStatus {
    pub status: String,
    pub chunk_count: u32,
    pub estimated_duration_seconds: f64,
    pub audio_file_path: Option<String>,
    pub message: String,
}

fn recovery_files(checkpoints_dir: &Path, extension: &str) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(checkpoints_dir) else {
        return Vec::new();
    };
    let mut files = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            let name = path.file_name().and_then(OsStr::to_str).unwrap_or("");
            name.starts_with("audio_chunk_")
                && name.ends_with(extension)
                && !name.contains(".tmp.")
                && !name.contains(".recovery.mp4")
        })
        .collect::<Vec<_>>();
    files.sort();
    files
}

#[derive(Debug, Default, Clone)]
struct CheckpointParts {
    index: u32,
    mp4: Option<PathBuf>,
    wav: Option<PathBuf>,
}

fn parse_checkpoint_name(path: &Path) -> Option<(u32, bool)> {
    let name = path.file_name()?.to_str()?;
    if name.contains(".tmp.") {
        return None;
    }
    let rest = name.strip_prefix("audio_chunk_")?;
    let (digits, is_wav) = if let Some(digits) = rest.strip_suffix(".recovery.wav") {
        (digits, true)
    } else if let Some(digits) = rest.strip_suffix(".mp4") {
        // `.recovery.mp4` 是历史临时命名，不是 PCM WAV 恢复材料。
        if digits.ends_with(".recovery") {
            return None;
        }
        (digits, false)
    } else {
        return None;
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((digits.parse().ok()?, is_wav))
}

fn scan_checkpoint_parts(checkpoints_dir: &Path) -> Result<Vec<CheckpointParts>> {
    let mut by_index = BTreeMap::<u32, CheckpointParts>::new();
    if checkpoints_dir.is_dir() {
        for entry in std::fs::read_dir(checkpoints_dir)? {
            let path = entry?.path();
            let Some((index, is_wav)) = parse_checkpoint_name(&path) else {
                continue;
            };
            let part = by_index.entry(index).or_insert_with(|| CheckpointParts {
                index,
                ..CheckpointParts::default()
            });
            let slot = if is_wav { &mut part.wav } else { &mut part.mp4 };
            if slot.replace(path).is_some() {
                return Err(anyhow!("Duplicate checkpoint index {index}"));
            }
        }
    }
    let parts = by_index.into_values().collect::<Vec<_>>();
    for (expected, part) in parts.iter().enumerate() {
        if part.index != expected as u32 {
            return Err(anyhow!(
                "Checkpoint sequence is incomplete: expected index {expected}, found {}",
                part.index
            ));
        }
        if part.mp4.is_none() && part.wav.is_none() {
            return Err(anyhow!("Checkpoint {} has no recovery input", part.index));
        }
    }
    Ok(parts)
}

fn ensure_expected_total(expected: Option<f64>, measured: f64) -> Result<()> {
    if let Some(expected) = expected.filter(|value| value.is_finite() && *value > 0.0) {
        let tolerance = (expected * 0.03).max(1.5);
        if (measured - expected).abs() > tolerance {
            return Err(anyhow!(
                "Checkpoint input duration mismatch: expected {:.3}s, got {:.3}s (tolerance {:.3}s)",
                expected,
                measured,
                tolerance
            ));
        }
    }
    Ok(())
}

/// 读取不可变 PCM WAV 的 fmt/data chunk，样本数必须与实际文件长度一致。
fn wav_duration_seconds(path: &Path) -> Result<f64> {
    let mut file = std::fs::File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut riff = [0u8; 12];
    file.read_exact(&mut riff)
        .map_err(|e| anyhow!("WAV header is truncated: {e}"))?;
    if &riff[..4] != b"RIFF" || &riff[8..] != b"WAVE" {
        return Err(anyhow!("WAV RIFF/WAVE header is invalid"));
    }
    let mut format = None::<(u32, u16)>;
    let mut data_bytes = None::<u64>;
    loop {
        let offset = file.stream_position()?;
        if offset == file_len {
            break;
        }
        if offset + 8 > file_len {
            return Err(anyhow!("WAV chunk header is truncated"));
        }
        let mut header = [0u8; 8];
        file.read_exact(&mut header)?;
        let size = u32::from_le_bytes(header[4..8].try_into()?) as u64;
        let payload_offset = file.stream_position()?;
        if payload_offset.saturating_add(size) > file_len {
            return Err(anyhow!("WAV chunk data is truncated"));
        }
        match &header[..4] {
            b"fmt " => {
                if size < 16 {
                    return Err(anyhow!("WAV fmt chunk is too short"));
                }
                let mut fmt = [0u8; 16];
                file.read_exact(&mut fmt)?;
                let audio_format = u16::from_le_bytes(fmt[0..2].try_into()?);
                let channels = u16::from_le_bytes(fmt[2..4].try_into()?);
                let sample_rate = u32::from_le_bytes(fmt[4..8].try_into()?);
                let block_align = u16::from_le_bytes(fmt[12..14].try_into()?);
                let bits = u16::from_le_bytes(fmt[14..16].try_into()?);
                if audio_format != 1 || channels != 1 || bits != 16 || sample_rate == 0 {
                    return Err(anyhow!(
                        "WAV must be mono PCM16 with a non-zero sample rate"
                    ));
                }
                format = Some((sample_rate, block_align));
            }
            b"data" => {
                if data_bytes.replace(size).is_some() {
                    return Err(anyhow!("WAV has duplicate data chunks"));
                }
            }
            _ => {}
        }
        file.seek(SeekFrom::Start(payload_offset + size + (size % 2)))?;
    }
    let (sample_rate, block_align) = format.ok_or_else(|| anyhow!("WAV fmt chunk is missing"))?;
    let data_bytes = data_bytes.ok_or_else(|| anyhow!("WAV data chunk is missing"))?;
    if data_bytes == 0 || block_align == 0 || data_bytes % block_align as u64 != 0 {
        return Err(anyhow!("WAV sample data is empty or misaligned"));
    }
    let duration = data_bytes as f64 / block_align as f64 / sample_rate as f64;
    if !duration.is_finite() || duration <= 0.0 {
        return Err(anyhow!("WAV has no valid duration"));
    }
    Ok(duration)
}

/// 返回 Some 仅表示 index 连续且每个分片都有结构完整、样本数可读的 WAV。
fn complete_wav_sequence(parts: &[CheckpointParts]) -> Result<Option<(Vec<PathBuf>, Vec<f64>)>> {
    if parts.iter().any(|part| part.wav.is_none()) {
        return Ok(None);
    }
    let mut files = Vec::with_capacity(parts.len());
    let mut durations = Vec::with_capacity(parts.len());
    for part in parts {
        let wav = part.wav.as_ref().expect("checked above");
        let duration = wav_duration_seconds(wav)
            .map_err(|e| anyhow!("Checkpoint {} WAV is incomplete: {e}", part.index))?;
        files.push(wav.clone());
        durations.push(duration);
    }
    Ok(Some((files, durations)))
}

/// MP4 快路径只使用独立期望值：正常 writer 保存的逐片样本数，或同 index 有效 WAV。
/// 不把总时长平均分摊，也不假设所有历史输入都严格 30 秒。
fn expected_mp4_durations(
    parts: &[CheckpointParts],
    checkpoint_durations: Option<&[f64]>,
) -> Result<Vec<f64>> {
    if let Some(durations) = checkpoint_durations {
        if durations.len() != parts.len() || durations.iter().any(|value| *value <= 0.0) {
            return Err(anyhow!(
                "Checkpoint count/duration metadata does not match scanned inputs"
            ));
        }
        return Ok(durations.to_vec());
    }
    parts
        .iter()
        .map(|part| {
            part.wav
                .as_ref()
                .and_then(|path| wav_duration_seconds(path).ok())
                .ok_or_else(|| {
                    anyhow!(
                        "Checkpoint {} MP4 has no independent expected duration; recoverable",
                        part.index
                    )
                })
        })
        .collect()
}

/// 只有两条主路径：完整 WAV 一次合成；否则完整 MP4 逐片校验后一次合成。
/// 不补逐片 MP4、不做全量重建重试；任何输入不完整都保持 recoverable。
async fn recover_checkpoint_audio(
    meeting_folder: &Path,
    program: &Path,
    expected_duration_seconds: Option<f64>,
    expected_chunk_count: Option<usize>,
    checkpoint_durations: Option<&[f64]>,
    budget: &FinalizeBudget,
) -> Result<f64> {
    budget.remaining()?;
    let checkpoints_dir = meeting_folder.join(".checkpoints");
    let parts = scan_checkpoint_parts(&checkpoints_dir)?;
    if parts.is_empty() {
        return Err(anyhow!("No audio checkpoint files found"));
    }
    if expected_chunk_count.is_some_and(|count| count != parts.len()) {
        return Err(anyhow!(
            "Checkpoint tail/count is incomplete: writer expected {}, found {}",
            expected_chunk_count.unwrap_or(0),
            parts.len()
        ));
    }
    let output = meeting_folder.join("audio.mp4");
    let wav_candidate = complete_wav_sequence(&parts);
    match wav_candidate {
        Ok(Some((files, durations))) => {
            ensure_expected_total(expected_duration_seconds, durations.iter().sum())?;
            info!(
                "Finalize selected complete WAV path: {} chunks",
                files.len()
            );
            return concat_and_encode_checkpoints(
                program,
                &files,
                &output,
                expected_duration_seconds,
                budget,
                "WAV",
            )
            .await;
        }
        Ok(None) => info!("Complete WAV sequence unavailable; checking complete MP4 fast path"),
        Err(e) => warn!("WAV sequence is incomplete; checking complete MP4 fast path: {e}"),
    }

    if parts.iter().any(|part| part.mp4.is_none()) {
        return Err(anyhow!(
            "WAV sequence is incomplete and at least one checkpoint has no MP4; refusing partial recovery"
        ));
    }
    let expected = expected_mp4_durations(&parts, checkpoint_durations)?;
    let mut files = Vec::with_capacity(parts.len());
    for (part, expected) in parts.iter().zip(expected) {
        let mp4 = part.mp4.as_ref().expect("checked above");
        let measured = validate_audio_file_with_cancellable(
            program,
            mp4,
            Some(expected),
            budget.remaining()?,
            budget.cancellation.clone(),
        )
        .await
        .map_err(|e| anyhow!("Checkpoint {} MP4 validation failed: {e}", part.index))?;
        // AAC frame/priming 是几十毫秒量级；逐片不能沿用最终成品最少 1.5s 的宽容差。
        const CHECKPOINT_DURATION_TOLERANCE_SECONDS: f64 = 0.25;
        if (measured - expected).abs() > CHECKPOINT_DURATION_TOLERANCE_SECONDS {
            return Err(anyhow!(
                "Checkpoint {} MP4 validation failed: expected {:.3}s, decoded {:.3}s (checkpoint tolerance {:.2}s)",
                part.index,
                expected,
                measured,
                CHECKPOINT_DURATION_TOLERANCE_SECONDS
            ));
        }
        files.push(mp4.clone());
    }
    info!(
        "Finalize selected validated MP4 path: {} chunks",
        files.len()
    );
    concat_and_encode_checkpoints(
        program,
        &files,
        &output,
        expected_duration_seconds,
        budget,
        "MP4",
    )
    .await
}

fn metadata_expected_duration(meeting_folder: &Path) -> Option<f64> {
    let raw = std::fs::read_to_string(meeting_folder.join("metadata.json")).ok()?;
    let metadata: serde_json::Value = serde_json::from_str(&raw).ok()?;
    metadata
        .get("duration_seconds")
        .and_then(|value| value.as_f64())
        .filter(|value| value.is_finite() && *value > 0.0)
}

async fn recover_audio_from_checkpoints_with(
    meeting_folder: &Path,
    program: Option<PathBuf>,
    timeout: Duration,
) -> Result<AudioRecoveryStatus> {
    recover_audio_from_checkpoints_with_expected(meeting_folder, program, timeout, None).await
}

async fn recover_audio_from_checkpoints_with_expected(
    meeting_folder: &Path,
    program: Option<PathBuf>,
    timeout: Duration,
    expected_override: Option<f64>,
) -> Result<AudioRecoveryStatus> {
    let checkpoints_dir = meeting_folder.join(".checkpoints");
    let parts = match scan_checkpoint_parts(&checkpoints_dir) {
        Ok(parts) => parts,
        Err(e) => {
            return Ok(AudioRecoveryStatus {
                status: "failed".to_string(),
                chunk_count: 0,
                estimated_duration_seconds: 0.0,
                audio_file_path: None,
                message: format!("Recovery refused incomplete checkpoints; inputs preserved: {e}"),
            });
        }
    };
    if parts.is_empty() {
        return Ok(AudioRecoveryStatus {
            status: "none".to_string(),
            chunk_count: 0,
            estimated_duration_seconds: 0.0,
            audio_file_path: None,
            message: "No audio checkpoint files found".to_string(),
        });
    }
    let chunk_count = parts.len() as u32;
    let output = meeting_folder.join("audio.mp4");
    let expected = expected_override
        .filter(|value| value.is_finite() && *value > 0.0)
        .or_else(|| metadata_expected_duration(meeting_folder));
    let budget = FinalizeBudget::new(timeout, CancellationToken::new());
    let result = match program {
        Some(program) => {
            recover_checkpoint_audio(meeting_folder, &program, expected, None, None, &budget).await
        }
        None => Err(anyhow!("FFmpeg not found for checkpoint recovery")),
    };
    match result {
        Ok(duration) => Ok(AudioRecoveryStatus {
            status: "success".to_string(),
            chunk_count,
            estimated_duration_seconds: duration,
            audio_file_path: Some(output.to_string_lossy().to_string()),
            message: format!(
                "Recovered and validated all {chunk_count} audio chunks in original order"
            ),
        }),
        Err(e) => Ok(AudioRecoveryStatus {
            status: "failed".to_string(),
            chunk_count,
            estimated_duration_seconds: 0.0,
            audio_file_path: None,
            message: format!(
                "Recovery failed; every input preserved and no partial audio is complete: {e}"
            ),
        }),
    }
}

/// 孤儿恢复把 metadata 或 transcripts 推导出的总时长显式传入，不接受“可解码即成功”。
pub(crate) async fn recover_audio_from_checkpoints_expected(
    meeting_folder: &Path,
    expected_duration_seconds: Option<f64>,
) -> Result<AudioRecoveryStatus> {
    recover_audio_from_checkpoints_with_expected(
        meeting_folder,
        find_existing_ffmpeg_path(),
        FINALIZE_TIMEOUT,
        expected_duration_seconds,
    )
    .await
}

#[tauri::command]
pub async fn recover_audio_from_checkpoints(
    meeting_folder: String,
    _sample_rate: u32,
) -> Result<AudioRecoveryStatus, String> {
    info!(
        "Starting bounded audio recovery for folder: {}",
        meeting_folder
    );
    recover_audio_from_checkpoints_with(
        Path::new(&meeting_folder),
        find_existing_ffmpeg_path(),
        FINALIZE_TIMEOUT,
    )
    .await
    .map_err(|e| e.to_string())
}

/// 只有调用方已经提交完成历史后才可调用；函数再次验证 metadata 与成品。
pub async fn cleanup_checkpoints_after_validated_history(meeting_folder: &Path) -> Result<()> {
    let checkpoints_dir = meeting_folder.join(".checkpoints");
    if !checkpoints_dir.exists() {
        // auto-save=false 的文本-only 完成没有音频，也没有需要清理的分片。
        return Ok(());
    }
    let metadata_path = meeting_folder.join("metadata.json");
    let metadata: serde_json::Value = serde_json::from_str(
        &tokio::fs::read_to_string(&metadata_path)
            .await
            .map_err(|e| anyhow!("Cannot verify metadata before checkpoint cleanup: {e}"))?,
    )?;
    if metadata.get("status").and_then(|v| v.as_str()) != Some("completed") {
        return Err(anyhow!(
            "Refusing checkpoint cleanup: metadata is not completed"
        ));
    }
    let expected = metadata
        .get("duration_seconds")
        .and_then(|v| v.as_f64())
        .filter(|value| *value > 0.0);
    validate_audio_file(&meeting_folder.join("audio.mp4"), expected).await?;
    let checkpoints_dir = meeting_folder.join(".checkpoints");
    if checkpoints_dir.exists() {
        std::fs::remove_dir_all(&checkpoints_dir)?;
        info!(
            "Checkpoints removed only after validated audio and completed state: {}",
            meeting_folder.display()
        );
    }
    Ok(())
}

#[tauri::command]
pub async fn cleanup_checkpoints(meeting_folder: String) -> Result<(), String> {
    cleanup_checkpoints_after_validated_history(Path::new(&meeting_folder))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn has_audio_checkpoints(meeting_folder: String) -> Result<bool, String> {
    let checkpoints_dir = Path::new(&meeting_folder).join(".checkpoints");
    Ok(!recovery_files(&checkpoints_dir, ".mp4").is_empty()
        || !recovery_files(&checkpoints_dir, ".recovery.wav").is_empty())
}

#[cfg(test)]
mod tests {
    use super::super::recording_state::DeviceType;
    use super::*;

    fn chunk(seconds: f64, sample_rate: u32, id: u64) -> AudioChunk {
        AudioChunk {
            data: vec![0.25f32; (seconds * sample_rate as f64) as usize],
            sample_rate,
            timestamp: id as f64 * seconds,
            chunk_id: id,
            device_type: DeviceType::Microphone,
        }
    }

    fn folder(name: &str) -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join(name);
        std::fs::create_dir_all(folder.join(".checkpoints")).unwrap();
        (temp, folder)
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

    fn temporary_artifacts(folder: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for directory in [folder.to_path_buf(), folder.join(".checkpoints")] {
            if let Ok(entries) = std::fs::read_dir(directory) {
                found.extend(
                    entries
                        .filter_map(|entry| entry.ok().map(|e| e.path()))
                        .filter(|path| {
                            let name = path.file_name().and_then(OsStr::to_str).unwrap_or("");
                            name.contains(".tmp.") || name.starts_with(".concat.")
                        }),
                );
            }
        }
        found
    }

    #[cfg(unix)]
    fn pid_gone(pid: &str) -> bool {
        std::process::Command::new("ps")
            .args(["-p", pid, "-o", "stat="])
            .output()
            .ok()
            .is_some_and(|output| String::from_utf8_lossy(&output.stdout).trim().is_empty())
    }

    #[tokio::test]
    async fn checkpoint_creation_35_and_115_seconds_preserves_inputs_until_history_commit() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        for seconds in [35.0_f64, 115.0_f64] {
            let (_temp, folder) = folder("timed recording");
            let mut saver = IncrementalAudioSaver::new_with_ffmpeg(
                folder.clone(),
                48000,
                Some(program.clone()),
                Duration::from_secs(20),
                Duration::from_secs(30),
            )
            .unwrap();
            let chunks = (seconds * 2.0) as u64;
            for id in 0..chunks {
                saver.add_chunk(chunk(0.5, 48000, id)).await.unwrap();
            }
            assert_eq!(
                saver.get_checkpoint_count(),
                (seconds / 30.0).floor() as u32
            );
            let final_path = saver.finalize().await.unwrap();
            let measured = validate_audio_file_with(
                &program,
                &final_path,
                Some(seconds),
                Duration::from_secs(30),
            )
            .await
            .unwrap();
            assert!((measured - seconds).abs() < 1.5);
            assert!(
                folder.join(".checkpoints").exists(),
                "历史提交前不得删除分片"
            );
            assert!(final_path.metadata().unwrap().len() > 0);
        }
    }

    #[tokio::test]
    async fn text_only_completion_needs_no_audio_or_checkpoint_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("text-only");
        std::fs::create_dir_all(&folder).unwrap();
        assert!(cleanup_checkpoints_after_validated_history(&folder)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn test_empty_recording() {
        let (_temp, folder) = folder("empty");
        let mut saver = IncrementalAudioSaver::new(folder.clone(), 48000).unwrap();
        let result = saver.finalize().await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("No audio checkpoints"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_checkpoint_encoding_preserves_wav_and_never_finalizes() {
        let script = fake_ffmpeg("#!/bin/sh\n/bin/cat > /dev/null\nexit 9\n");
        let (_temp, folder) = folder("encoder failure");
        let mut saver = IncrementalAudioSaver::new_with_ffmpeg(
            folder.clone(),
            48000,
            Some(script.path().to_path_buf()),
            Duration::from_secs(1),
            Duration::from_secs(1),
        )
        .unwrap();
        saver.checkpoint_interval_samples = 4800;
        saver.add_chunk(chunk(0.2, 48000, 0)).await.unwrap();
        assert!(folder
            .join(".checkpoints/audio_chunk_000.recovery.wav")
            .is_file());
        let error = saver.finalize().await.unwrap_err().to_string();
        assert!(error.contains("recoverable"));
        assert!(!folder.join("audio.mp4").exists());
        assert!(folder
            .join(".checkpoints/audio_chunk_000.recovery.wav")
            .is_file());
    }

    #[tokio::test]
    async fn merge_failure_and_disk_replace_failure_preserve_checkpoints() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        for fail_with_disk_directory in [false, true] {
            let (_temp, folder) = folder("merge failure");
            let mut saver = IncrementalAudioSaver::new_with_ffmpeg(
                folder.clone(),
                48000,
                Some(program.clone()),
                Duration::from_secs(20),
                Duration::from_secs(2),
            )
            .unwrap();
            saver.checkpoint_interval_samples = 4800;
            saver.add_chunk(chunk(0.1, 48000, 0)).await.unwrap();
            if fail_with_disk_directory {
                std::fs::create_dir(folder.join("audio.mp4")).unwrap();
            } else {
                saver.ffmpeg_path = None;
            }
            let result = saver.finalize().await;
            assert!(result.is_err());
            assert!(folder.join(".checkpoints/audio_chunk_000.mp4").is_file());
        }
    }

    #[tokio::test]
    async fn mixed_mp4_and_recovery_wav_is_not_reported_as_complete_recovery() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("mixed checkpoint formats");
        let mut saver = IncrementalAudioSaver::new_with_ffmpeg(
            folder.clone(),
            48000,
            Some(program.clone()),
            Duration::from_secs(20),
            Duration::from_secs(2),
        )
        .unwrap();
        saver.checkpoint_interval_samples = 4800;
        saver.add_chunk(chunk(0.1, 48000, 0)).await.unwrap();
        saver.reap_encode_task(true).await;
        assert!(folder.join(".checkpoints/audio_chunk_000.mp4").is_file());
        // 模拟编码器在后续分片失效后写入的损坏 WAV；它包含尚未进入 MP4 的尾音。
        std::fs::write(
            folder.join(".checkpoints/audio_chunk_001.recovery.wav"),
            b"recoverable tail",
        )
        .unwrap();

        let status = recover_audio_from_checkpoints_with(
            &folder,
            Some(program.clone()),
            Duration::from_secs(10),
        )
        .await
        .unwrap();
        assert_eq!(status.status, "failed", "混合格式不得被当成完整恢复");
        assert!(
            !folder.join("audio.mp4").exists(),
            "不得生成只含前段 MP4 的假成品"
        );
        assert!(folder.join(".checkpoints/audio_chunk_000.mp4").is_file());
        assert!(folder
            .join(".checkpoints/audio_chunk_001.recovery.wav")
            .is_file());
    }

    #[tokio::test]
    async fn corrupted_checkpoint_is_not_deleted_or_marked_as_audio() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("corrupt checkpoint");
        let mut saver = IncrementalAudioSaver::new_with_ffmpeg(
            folder.clone(),
            48000,
            Some(program),
            Duration::from_secs(20),
            Duration::from_secs(2),
        )
        .unwrap();
        saver.checkpoint_interval_samples = 4800;
        saver.add_chunk(chunk(0.1, 48000, 0)).await.unwrap();
        saver.reap_encode_task(true).await;
        let checkpoint = folder.join(".checkpoints/audio_chunk_000.mp4");
        std::fs::write(&checkpoint, b"not an mp4").unwrap();
        // 没有 WAV 冗余时，损坏的唯一分片绝不能被跳过或标完成。
        std::fs::remove_file(folder.join(".checkpoints/audio_chunk_000.recovery.wav")).unwrap();
        assert!(saver.finalize().await.is_err());
        assert_eq!(std::fs::read(&checkpoint).unwrap(), b"not an mp4");
        assert!(!folder.join("audio.mp4").is_file());
    }

    #[tokio::test]
    async fn complete_wav_recovers_every_chunk_in_original_order_despite_mp4_redundancy() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("valid mixed ordered recovery");
        let checkpoints = folder.join(".checkpoints");
        let first = vec![0.1f32; 24000];
        let second = vec![0.65f32; 24000];
        let wav0 = checkpoints.join("audio_chunk_000.recovery.wav");
        let wav1 = checkpoints.join("audio_chunk_001.recovery.wav");
        write_wav_recovery(&wav0, &first, 48000).await.unwrap();
        write_wav_recovery(&wav1, &second, 48000).await.unwrap();
        encode_wav_checkpoint(
            &program,
            &wav0,
            &checkpoints.join("audio_chunk_000.mp4"),
            Some(0.5),
            Duration::from_secs(10),
            Duration::from_secs(10),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let status =
            recover_audio_from_checkpoints_with(&folder, Some(program), Duration::from_secs(10))
                .await
                .unwrap();
        assert_eq!(status.status, "success");
        assert_eq!(status.chunk_count, 2);
        assert!((status.estimated_duration_seconds - 1.0).abs() < 0.2);
        let decoded = crate::audio::decoder::decode_audio_file(&folder.join("audio.mp4")).unwrap();
        assert!(decoded.samples.len() >= 48000);
        let early = decoded.samples[12000];
        let late = decoded.samples[decoded.samples.len() - 12000];
        assert!((early - 0.1).abs() < 0.12, "首分片顺序错误: {early}");
        assert!((late - 0.65).abs() < 0.15, "尾分片缺失或顺序错误: {late}");
        assert!(
            wav0.is_file() && wav1.is_file(),
            "恢复成功也不能在这里删输入"
        );
    }

    #[tokio::test]
    async fn all_wav_recovery_validates_expected_duration_and_preserves_inputs() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("all wav recovery");
        let checkpoints = folder.join(".checkpoints");
        for (index, seconds) in [0.2, 0.3, 0.4].into_iter().enumerate() {
            write_wav_recovery(
                &checkpoints.join(format!("audio_chunk_{index:03}.recovery.wav")),
                &vec![0.2 + index as f32 * 0.2; (seconds * 48000.0) as usize],
                48000,
            )
            .await
            .unwrap();
        }
        std::fs::write(
            folder.join("metadata.json"),
            r#"{"duration_seconds":0.9,"status":"recoverable"}"#,
        )
        .unwrap();
        let status =
            recover_audio_from_checkpoints_with(&folder, Some(program), Duration::from_secs(10))
                .await
                .unwrap();
        assert_eq!(status.status, "success");
        assert_eq!(status.chunk_count, 3);
        assert!((status.estimated_duration_seconds - 0.9).abs() < 0.2);
        assert!(checkpoints.join("audio_chunk_002.recovery.wav").is_file());
    }

    #[tokio::test]
    async fn all_wav_duration_mismatch_is_recoverable_not_completed() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("all wav duration mismatch");
        let wav = folder.join(".checkpoints/audio_chunk_000.recovery.wav");
        write_wav_recovery(&wav, &vec![0.2; 24000], 48000)
            .await
            .unwrap();
        std::fs::write(
            folder.join("metadata.json"),
            r#"{"duration_seconds":10.0,"status":"recoverable"}"#,
        )
        .unwrap();
        let status =
            recover_audio_from_checkpoints_with(&folder, Some(program), Duration::from_secs(10))
                .await
                .unwrap();
        assert_eq!(status.status, "failed");
        assert!(!folder.join("audio.mp4").is_file());
        assert!(wav.is_file());
    }

    #[tokio::test]
    async fn missing_checkpoint_index_cannot_produce_partial_completed_audio() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("checkpoint gap");
        let checkpoints = folder.join(".checkpoints");
        for index in [0, 2] {
            write_wav_recovery(
                &checkpoints.join(format!("audio_chunk_{index:03}.recovery.wav")),
                &vec![0.2; 4800],
                48000,
            )
            .await
            .unwrap();
        }
        let status =
            recover_audio_from_checkpoints_with(&folder, Some(program), Duration::from_secs(10))
                .await
                .unwrap();
        assert_eq!(status.status, "failed");
        assert!(!folder.join("audio.mp4").is_file());
        assert!(checkpoints.join("audio_chunk_000.recovery.wav").is_file());
        assert!(checkpoints.join("audio_chunk_002.recovery.wav").is_file());
    }

    #[tokio::test]
    async fn complete_wav_ignores_corrupt_mp4_before_completion() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("wav repairs mp4");
        let mut saver = IncrementalAudioSaver::new_with_ffmpeg(
            folder.clone(),
            48000,
            Some(program),
            Duration::from_secs(10),
            Duration::from_secs(10),
        )
        .unwrap();
        saver.checkpoint_interval_samples = 4800;
        saver.add_chunk(chunk(0.2, 48000, 0)).await.unwrap();
        saver.reap_encode_task(true).await;
        let checkpoint = folder.join(".checkpoints/audio_chunk_000.mp4");
        std::fs::write(&checkpoint, b"corrupt mp4").unwrap();
        let wav = folder.join(".checkpoints/audio_chunk_000.recovery.wav");
        let wav_before = std::fs::read(&wav).unwrap();
        let output = saver.finalize().await.unwrap();
        assert!(validate_audio_file_with(
            &find_existing_ffmpeg_path().unwrap(),
            &output,
            Some(0.2),
            Duration::from_secs(10),
        )
        .await
        .is_ok());
        assert_eq!(std::fs::read(wav).unwrap(), wav_before);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn complete_wav_survives_optional_encoder_stuck_in_checkpoint_validation() {
        let real = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let pid_file = tempfile::NamedTempFile::new().unwrap();
        let script = fake_ffmpeg(&format!(
            "#!/bin/sh\ncase \"$*\" in\n  *audio_chunk_000*)\n    case \"$*\" in\n      *\"-f null\"*) echo $$ > '{}'; exec /bin/sleep 30 ;;\n    esac\n    ;;\nesac\nexec '{}' \"$@\"\n",
            pid_file.path().display(),
            real.display()
        ));
        let (_temp, folder) = folder("complete wav with stuck optional validation");
        let mut saver = IncrementalAudioSaver::new_with_ffmpeg(
            folder.clone(),
            48000,
            Some(script.path().to_path_buf()),
            Duration::from_secs(30),
            // 审核故障注入口径：finalize 总预算 5s，旧实现会被可选 validation 吃光。
            Duration::from_secs(5),
        )
        .unwrap();
        saver.checkpoint_interval_samples = 4800;
        saver.add_chunk(chunk(0.2, 48000, 0)).await.unwrap();

        for _ in 0..250 {
            if !std::fs::read_to_string(pid_file.path())
                .unwrap_or_default()
                .trim()
                .is_empty()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let pid = std::fs::read_to_string(pid_file.path()).unwrap_or_default();
        assert!(
            !pid.trim().is_empty(),
            "可选 encoder 未进入卡住的 checkpoint validation"
        );

        let started = std::time::Instant::now();
        let output = saver
            .finalize()
            .await
            .expect("完整 WAV 必须成功，不得因可选 encoder 卡住而 recoverable");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "超出 finalize 预算: {elapsed:?}"
        );
        assert!(saver.encode_task.is_none(), "可选 encoder 必须有界回收");
        assert!(
            pid_gone(pid.trim()),
            "卡住的 validation PID {} 仍存活",
            pid.trim()
        );
        assert!(temporary_artifacts(&folder).is_empty());
        assert!(folder
            .join(".checkpoints/audio_chunk_000.recovery.wav")
            .is_file());
        let measured = validate_audio_file_with(&real, &output, Some(0.2), Duration::from_secs(10))
            .await
            .unwrap();
        assert!((measured - 0.2).abs() < 0.2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn incomplete_wav_with_stuck_optional_encoder_returns_recoverable_within_budget() {
        let real = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let pid_file = tempfile::NamedTempFile::new().unwrap();
        let script = fake_ffmpeg(&format!(
            "#!/bin/sh\ncase \"$*\" in\n  *audio_chunk_001*)\n    case \"$*\" in\n      *\"-f null\"*) echo $$ > '{}'; exec /bin/sleep 30 ;;\n    esac\n    ;;\nesac\nexec '{}' \"$@\"\n",
            pid_file.path().display(),
            real.display()
        ));
        let (_temp, folder) = folder("incomplete wav with stuck optional validation");
        let mut saver = IncrementalAudioSaver::new_with_ffmpeg(
            folder.clone(),
            48000,
            Some(script.path().to_path_buf()),
            Duration::from_secs(30),
            Duration::from_secs(5),
        )
        .unwrap();
        saver.checkpoint_interval_samples = 4800;
        saver.add_chunk(chunk(0.2, 48000, 0)).await.unwrap();
        for _ in 0..250 {
            if folder.join(".checkpoints/audio_chunk_000.mp4").is_file() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(folder.join(".checkpoints/audio_chunk_000.mp4").is_file());

        saver.add_chunk(chunk(0.2, 48000, 1)).await.unwrap();
        for _ in 0..250 {
            if !std::fs::read_to_string(pid_file.path())
                .unwrap_or_default()
                .trim()
                .is_empty()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let pid = std::fs::read_to_string(pid_file.path()).unwrap_or_default();
        assert!(
            !pid.trim().is_empty(),
            "第二个可选 encoder 未卡在 validation"
        );

        // 让 WAV 序列不完整，迫使 finalize 需要 MP4 快路径。
        let tail_wav = folder.join(".checkpoints/audio_chunk_001.recovery.wav");
        let mut bytes = std::fs::read(&tail_wav).unwrap();
        bytes.truncate(bytes.len() - 100);
        std::fs::write(&tail_wav, bytes).unwrap();

        let started = std::time::Instant::now();
        let error = saver.finalize().await.unwrap_err().to_string();
        let elapsed = started.elapsed();
        assert!(error.contains("recoverable"), "{error}");
        assert!(
            error.contains("retained for retry") || error.contains("was joined"),
            "{error}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "超出 finalize 预算: {elapsed:?}"
        );
        assert!(!folder.join("audio.mp4").exists());
        assert!(folder
            .join(".checkpoints/audio_chunk_000.recovery.wav")
            .is_file());
        assert!(tail_wav.is_file());
        assert!(saver.encode_task.is_none(), "可取消的 encoder 应被有界回收");
        assert!(
            pid_gone(pid.trim()),
            "卡住的 validation PID {} 仍存活",
            pid.trim()
        );
        assert!(temporary_artifacts(&folder).is_empty());
    }

    #[tokio::test]
    async fn tail_write_bound_returns_without_waiting_for_blocked_disk() {
        let token = CancellationToken::new();
        let started = std::time::Instant::now();
        let error = run_bounded_tail_write(
            std::future::pending::<Result<()>>(),
            Duration::from_millis(50),
            &token,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("exceeded"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn one_transient_encode_timeout_does_not_stick_or_destroy_final_audio() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("transient encoder recovery");
        let script = fake_ffmpeg("#!/bin/sh\nexec /bin/sleep 30\n");
        let mut saver = IncrementalAudioSaver::new_with_ffmpeg(
            folder.clone(),
            48000,
            Some(script.path().to_path_buf()),
            Duration::from_millis(250),
            Duration::from_secs(10),
        )
        .unwrap();
        saver.checkpoint_interval_samples = 4800;
        saver.add_chunk(chunk(0.2, 48000, 0)).await.unwrap();
        saver.reap_encode_task(true).await;
        assert!(saver.realtime_encode_failed);
        assert!(saver.recovery_error.is_some());
        assert!(folder
            .join(".checkpoints/audio_chunk_000.recovery.wav")
            .is_file());
        assert!(!folder.join(".checkpoints/audio_chunk_000.mp4").exists());

        // 外部瞬时故障消失；旧 recovery_error 不得阻止停止阶段使用同一不可变 WAV 重试。
        saver.ffmpeg_path = Some(program);
        let output = saver.finalize().await.unwrap();
        assert!(output.is_file());
        assert!(folder
            .join(".checkpoints/audio_chunk_000.recovery.wav")
            .is_file());
        assert!(saver.recovery_error.is_none(), "成功恢复后不得保留粘滞错误");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn complete_wav_ignores_decodable_truncated_mp4_and_encodes_exactly_once() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("wav priority truncated mp4");
        let checkpoints = folder.join(".checkpoints");
        for (index, value) in [0.1f32, 0.65].into_iter().enumerate() {
            write_wav_recovery(
                &checkpoints.join(format!("audio_chunk_{index:03}.recovery.wav")),
                &vec![value; 48000],
                48000,
            )
            .await
            .unwrap();
        }
        // 同 index MP4 只有 0.2s，仍可正常解码；旧路径会误用它，新路径必须忽略。
        let short_wav = folder.join("short.wav");
        write_wav_recovery(&short_wav, &vec![0.9; 9600], 48000)
            .await
            .unwrap();
        encode_wav_checkpoint(
            &program,
            &short_wav,
            &checkpoints.join("audio_chunk_000.mp4"),
            Some(0.2),
            Duration::from_secs(10),
            Duration::from_secs(10),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        std::fs::write(
            folder.join("metadata.json"),
            r#"{"duration_seconds":2.0,"status":"recoverable"}"#,
        )
        .unwrap();

        let log = tempfile::NamedTempFile::new().unwrap();
        let wrapper = fake_ffmpeg(&format!(
            "#!/bin/sh\necho \"$@\" >> '{}'\nexec '{}' \"$@\"\n",
            log.path().display(),
            program.display()
        ));
        let started = std::time::Instant::now();
        let status = recover_audio_from_checkpoints_with(
            &folder,
            Some(wrapper.path().to_path_buf()),
            Duration::from_secs(30),
        )
        .await
        .unwrap();
        assert_eq!(status.status, "success");
        assert!((status.estimated_duration_seconds - 2.0).abs() < 0.2);
        let calls = std::fs::read_to_string(log.path()).unwrap();
        assert_eq!(
            calls
                .lines()
                .filter(|line| line.contains("-f concat"))
                .count(),
            1
        );
        assert_eq!(
            calls.lines().count(),
            2,
            "一次 concat/encode + 一次成品全流验证"
        );
        assert!(started.elapsed() < Duration::from_secs(30));
        let decoded = crate::audio::decoder::decode_audio_file(&folder.join("audio.mp4")).unwrap();
        assert!((decoded.samples[12000] - 0.1).abs() < 0.12);
        assert!((decoded.samples[decoded.samples.len() - 12000] - 0.65).abs() < 0.15);
        assert!(temporary_artifacts(&folder).is_empty());
    }

    #[tokio::test]
    async fn mp4_fast_path_rejects_decodable_truncated_chunk_with_independent_duration() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("truncated mp4 fast path");
        let mut saver = IncrementalAudioSaver::new_with_ffmpeg(
            folder.clone(),
            48000,
            Some(program.clone()),
            Duration::from_secs(10),
            Duration::from_secs(10),
        )
        .unwrap();
        saver.checkpoint_interval_samples = 48000;
        saver.add_chunk(chunk(1.0, 48000, 0)).await.unwrap();
        saver.reap_encode_task(true).await;
        saver.add_chunk(chunk(1.0, 48000, 1)).await.unwrap();
        saver.reap_encode_task(true).await;
        // 让 WAV 序列不完整，迫使走 MP4 快路径；writer 内仍有逐片独立期望 1s。
        std::fs::remove_file(folder.join(".checkpoints/audio_chunk_001.recovery.wav")).unwrap();
        let short_wav = folder.join("short.wav");
        write_wav_recovery(&short_wav, &vec![0.2; 9600], 48000)
            .await
            .unwrap();
        encode_wav_checkpoint(
            &program,
            &short_wav,
            &folder.join(".checkpoints/audio_chunk_000.mp4"),
            Some(0.2),
            Duration::from_secs(10),
            Duration::from_secs(10),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let error = saver.finalize().await.unwrap_err().to_string();
        assert!(
            error.contains("Checkpoint 0 MP4 validation failed"),
            "{error}"
        );
        assert!(!folder.join("audio.mp4").is_file());
        assert!(folder
            .join(".checkpoints/audio_chunk_000.recovery.wav")
            .is_file());
        assert!(temporary_artifacts(&folder).is_empty());
    }

    #[tokio::test]
    async fn mp4_fast_path_succeeds_only_with_all_independent_durations() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("valid mp4 fast path");
        let mut saver = IncrementalAudioSaver::new_with_ffmpeg(
            folder.clone(),
            48000,
            Some(program.clone()),
            Duration::from_secs(10),
            Duration::from_secs(10),
        )
        .unwrap();
        saver.checkpoint_interval_samples = 24000;
        for id in 0..2 {
            saver.add_chunk(chunk(0.5, 48000, id)).await.unwrap();
            saver.reap_encode_task(true).await;
        }
        std::fs::remove_file(folder.join(".checkpoints/audio_chunk_001.recovery.wav")).unwrap();
        let output = saver.finalize().await.unwrap();
        let measured =
            validate_audio_file_with(&program, &output, Some(1.0), Duration::from_secs(10))
                .await
                .unwrap();
        assert!((measured - 1.0).abs() < 0.2);
    }

    #[tokio::test]
    async fn valid_mp4_without_independent_expected_duration_is_not_completed() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("mp4 without independent duration");
        let checkpoints = folder.join(".checkpoints");
        let wav = checkpoints.join("audio_chunk_000.recovery.wav");
        write_wav_recovery(&wav, &vec![0.2; 24000], 48000)
            .await
            .unwrap();
        encode_wav_checkpoint(
            &program,
            &wav,
            &checkpoints.join("audio_chunk_000.mp4"),
            Some(0.5),
            Duration::from_secs(10),
            Duration::from_secs(10),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        std::fs::remove_file(wav).unwrap();
        std::fs::write(
            folder.join("metadata.json"),
            r#"{"duration_seconds":0.5,"status":"recoverable"}"#,
        )
        .unwrap();
        let status =
            recover_audio_from_checkpoints_with(&folder, Some(program), Duration::from_secs(10))
                .await
                .unwrap();
        assert_eq!(status.status, "failed");
        assert!(status.message.contains("no independent expected duration"));
        assert!(!folder.join("audio.mp4").is_file());
    }

    #[tokio::test]
    async fn missing_tail_is_rejected_by_writer_chunk_count_even_when_remaining_indices_are_contiguous(
    ) {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("missing tail");
        let mut saver = IncrementalAudioSaver::new_with_ffmpeg(
            folder.clone(),
            48000,
            Some(program),
            Duration::from_secs(10),
            Duration::from_secs(10),
        )
        .unwrap();
        saver.checkpoint_interval_samples = 4800;
        for id in 0..2 {
            saver.add_chunk(chunk(0.2, 48000, id)).await.unwrap();
            saver.reap_encode_task(true).await;
        }
        std::fs::remove_file(folder.join(".checkpoints/audio_chunk_001.recovery.wav")).unwrap();
        std::fs::remove_file(folder.join(".checkpoints/audio_chunk_001.mp4")).unwrap();
        let error = saver.finalize().await.unwrap_err().to_string();
        assert!(error.contains("tail/count is incomplete"), "{error}");
        assert!(!folder.join("audio.mp4").is_file());
    }

    #[tokio::test]
    async fn truncated_wav_data_and_duplicate_indices_are_recoverable() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, truncated_folder) = folder("truncated wav");
        let wav = truncated_folder.join(".checkpoints/audio_chunk_000.recovery.wav");
        write_wav_recovery(&wav, &vec![0.2; 4800], 48000)
            .await
            .unwrap();
        let mut bytes = std::fs::read(&wav).unwrap();
        bytes.truncate(bytes.len() - 100);
        std::fs::write(&wav, bytes).unwrap();
        let status = recover_audio_from_checkpoints_with(
            &truncated_folder,
            Some(program.clone()),
            Duration::from_secs(10),
        )
        .await
        .unwrap();
        assert_eq!(status.status, "failed");
        assert!(!truncated_folder.join("audio.mp4").exists());

        let (_temp, duplicate_folder) = folder("duplicate index");
        let duplicate_wav = duplicate_folder.join(".checkpoints/audio_chunk_000.recovery.wav");
        write_wav_recovery(&duplicate_wav, &vec![0.2; 4800], 48000)
            .await
            .unwrap();
        std::fs::copy(
            &duplicate_wav,
            duplicate_folder.join(".checkpoints/audio_chunk_0.recovery.wav"),
        )
        .unwrap();
        let duplicate = recover_audio_from_checkpoints_with(
            &duplicate_folder,
            Some(program),
            Duration::from_secs(10),
        )
        .await
        .unwrap();
        assert_eq!(duplicate.status, "failed");
        assert!(duplicate.message.contains("Duplicate checkpoint index"));
    }

    #[tokio::test]
    async fn explicit_orphan_expected_duration_is_used_even_without_metadata() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("orphan expected override");
        let wav = folder.join(".checkpoints/audio_chunk_000.recovery.wav");
        write_wav_recovery(&wav, &vec![0.2; 24000], 48000)
            .await
            .unwrap();
        let status = recover_audio_from_checkpoints_with_expected(
            &folder,
            Some(program),
            Duration::from_secs(10),
            Some(10.0),
        )
        .await
        .unwrap();
        assert_eq!(status.status, "failed");
        assert!(!folder.join("audio.mp4").exists());
        assert!(wav.is_file());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn permanently_hung_concat_obeys_total_budget_kills_child_and_cleans_temporary_files() {
        let real = find_existing_ffmpeg_path().expect("生成夹具需要本机 FFmpeg");
        let (_temp, folder) = folder("hung concat");
        let wav = folder.join(".checkpoints/audio_chunk_000.recovery.wav");
        write_wav_recovery(&wav, &vec![0.2; 4800], 48000)
            .await
            .unwrap();
        let pid_file = tempfile::NamedTempFile::new().unwrap();
        let script = fake_ffmpeg(&format!(
            "#!/bin/sh\necho $$ > '{}'\nfor arg in \"$@\"; do last=$arg; done\n: > \"$last\"\nexec /bin/sleep 30\n",
            pid_file.path().display()
        ));
        let started = std::time::Instant::now();
        let status = recover_audio_from_checkpoints_with(
            &folder,
            Some(script.path().to_path_buf()),
            Duration::from_millis(250),
        )
        .await
        .unwrap();
        assert_eq!(status.status, "failed");
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "{:?}",
            started.elapsed()
        );
        let pid = std::fs::read_to_string(pid_file.path()).unwrap();
        assert!(
            pid_gone(pid.trim()),
            "FFmpeg pid {} 仍存活或为僵尸",
            pid.trim()
        );
        assert!(temporary_artifacts(&folder).is_empty());
        assert!(wav.is_file());
        assert!(!folder.join("audio.mp4").exists());
        drop(real);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nested_encoder_second_join_timeout_retains_handle_and_can_be_retried() {
        let (_temp, folder) = folder("nested join timeout");
        let mut saver = IncrementalAudioSaver::new_with_ffmpeg(
            folder,
            48000,
            None,
            Duration::from_secs(1),
            Duration::from_secs(1),
        )
        .unwrap();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let cancel = CancellationToken::new();
        saver.encode_task = Some(CheckpointEncodeTask {
            handle: tokio::spawn(async move {
                let _ = started_tx.send(());
                std::thread::sleep(Duration::from_millis(500));
                Ok(())
            }),
            cancel,
        });
        started_rx.await.unwrap();
        let error = saver
            .abort_and_join_encode_task_with_limits(
                Duration::from_millis(20),
                Duration::from_millis(20),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("JoinHandle retained"), "{error}");
        assert!(saver.encode_task.is_some());
        tokio::time::sleep(Duration::from_millis(600)).await;
        saver
            .abort_and_join_encode_task_with_limits(Duration::from_secs(1), Duration::from_secs(1))
            .await
            .unwrap();
        assert!(saver.encode_task.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn drop_during_hung_checkpoint_encode_aborts_monitor_cleans_temp_and_kills_child() {
        let (_temp, folder) = folder("drop hung encode");
        let pid_file = tempfile::NamedTempFile::new().unwrap();
        let script = fake_ffmpeg(&format!(
            "#!/bin/sh\necho $$ > '{}'\nfor arg in \"$@\"; do last=$arg; done\n: > \"$last\"\nexec /bin/sleep 30\n",
            pid_file.path().display()
        ));
        let mut saver = IncrementalAudioSaver::new_with_ffmpeg(
            folder.clone(),
            48000,
            Some(script.path().to_path_buf()),
            Duration::from_secs(30),
            Duration::from_secs(30),
        )
        .unwrap();
        saver.checkpoint_interval_samples = 4800;
        saver.add_chunk(chunk(0.2, 48000, 0)).await.unwrap();
        for _ in 0..100 {
            if !std::fs::read_to_string(pid_file.path())
                .unwrap_or_default()
                .trim()
                .is_empty()
                && !temporary_artifacts(&folder).is_empty()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let pid = std::fs::read_to_string(pid_file.path()).unwrap();
        assert!(!pid.trim().is_empty());
        assert!(!temporary_artifacts(&folder).is_empty());
        drop(saver);
        for _ in 0..100 {
            if pid_gone(pid.trim()) && temporary_artifacts(&folder).is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(pid_gone(pid.trim()));
        assert!(temporary_artifacts(&folder).is_empty());
        assert!(folder
            .join(".checkpoints/audio_chunk_000.recovery.wav")
            .is_file());
    }

    /// 48 kHz 1 小时正常 finalize（120 × 30s WAV + 一个真实可选 encoder 在飞）。
    /// 不进入默认快速套件；本会话显式运行并记录耗时/内存/临时文件。
    #[tokio::test]
    #[ignore = "one-hour 48kHz normal finalize fixture; run explicitly"]
    async fn one_hour_48khz_normal_finalize_with_optional_join_stays_within_budget() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("one hour 48k normal finalize");
        let mut saver = IncrementalAudioSaver::new_with_ffmpeg(
            folder.clone(),
            48000,
            Some(program.clone()),
            CHECKPOINT_ENCODE_TIMEOUT,
            FINALIZE_TIMEOUT,
        )
        .unwrap();
        saver.checkpoint_interval_samples = 30 * 48000;
        // 夹具生成阶段只写权威 WAV，避免把 120 次实时编码计入测试时长。
        saver.realtime_encode_failed = true;
        for index in 0..120u64 {
            saver.add_chunk(chunk(30.0, 48000, index)).await.unwrap();
        }
        assert_eq!(saver.next_chunk_index, 120);
        assert_eq!(saver.checkpoint_samples.len(), 120);

        // 单独挂一个真实可选 checkpoint encoder，确保正常 finalize 仍经历可选 join。
        saver.realtime_encode_failed = false;
        saver.add_chunk(chunk(0.2, 48000, 120)).await.unwrap();
        saver.save_checkpoint_inner(true).await.unwrap();
        saver.checkpoint_buffer.clear();
        assert!(saver.encode_task.is_some());

        let started = std::time::Instant::now();
        let output = saver.finalize().await.unwrap();
        let elapsed = started.elapsed();
        assert!(elapsed < FINALIZE_TIMEOUT, "总预算耗尽: {elapsed:?}");
        assert!(
            saver.encode_task.is_none(),
            "正常完成的可选 encoder 应被回收"
        );
        assert!(temporary_artifacts(&folder).is_empty());
        let measured =
            validate_audio_file_with(&program, &output, Some(3600.2), Duration::from_secs(30))
                .await
                .unwrap();
        assert!((measured - 3600.2).abs() < 2.0, "成品时长错误: {measured}");
        let checkpoint_bytes: u64 = std::fs::read_dir(folder.join(".checkpoints"))
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| entry.metadata().ok())
            .map(|metadata| metadata.len())
            .sum();
        eprintln!(
            "one-hour 48kHz normal finalize: elapsed={elapsed:?}, output={} bytes, checkpoint_input={} bytes",
            output.metadata().unwrap().len(),
            checkpoint_bytes
        );
    }

    /// 真实 1 小时 PCM 夹具（120 × 30s），不进入默认快速套件；本会话显式运行并记录耗时/内存。
    #[tokio::test]
    #[ignore = "one-hour real FFmpeg fixture; run explicitly"]
    async fn one_hour_real_wav_fixture_finishes_within_total_budget_without_temp_files() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("one hour real fixture");
        let checkpoints = folder.join(".checkpoints");
        for index in 0..120 {
            let value = if index % 2 == 0 { 0.1 } else { 0.2 };
            write_wav_recovery(
                &checkpoints.join(format!("audio_chunk_{index:03}.recovery.wav")),
                &vec![value; 30 * 8000],
                8000,
            )
            .await
            .unwrap();
        }
        std::fs::write(
            folder.join("metadata.json"),
            r#"{"duration_seconds":3600.0,"status":"recoverable"}"#,
        )
        .unwrap();
        let started = std::time::Instant::now();
        let status =
            recover_audio_from_checkpoints_with(&folder, Some(program.clone()), FINALIZE_TIMEOUT)
                .await
                .unwrap();
        let elapsed = started.elapsed();
        assert_eq!(
            status.status, "success",
            "{}; elapsed={elapsed:?}",
            status.message
        );
        assert!(elapsed < FINALIZE_TIMEOUT, "总预算耗尽: {elapsed:?}");
        assert!((status.estimated_duration_seconds - 3600.0).abs() < 2.0);
        assert!(temporary_artifacts(&folder).is_empty());
        info!(
            "one-hour fixture: elapsed={elapsed:?}, output={} bytes",
            folder.join("audio.mp4").metadata().unwrap().len()
        );
    }
}
