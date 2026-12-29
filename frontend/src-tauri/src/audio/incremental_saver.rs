use super::encode::{
    abort_and_join_bounded, atomic_replace_file, encode_wav_audio_with_mode_cancellable,
    finalize_timeout_for_duration, run_ffmpeg_bounded_cancellable, temporary_audio_path,
    validate_audio_file, validate_audio_file_with_cancellable, write_wav_recovery,
    BoundedJoinOutcome, TemporaryFileGuard, CHECKPOINT_ENCODE_TIMEOUT, CHECKPOINT_VALIDATE_TIMEOUT,
    VOICE_AAC_BITRATE,
};
#[cfg(test)]
use super::encode::{encode_wav_audio_with_cancellable, validate_audio_file_with, FINALIZE_TIMEOUT};
#[cfg(test)]
use super::ffmpeg::find_existing_ffmpeg_path;
use super::ffmpeg::{find_existing_ffmpeg_async, ResolvedFfmpeg};
use super::recording_state::AudioChunk;
use crate::win_short_path::to_short_path_string;
use anyhow::{anyhow, Result};
use log::{error, info, warn};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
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
/// 实时编码失败后先冷却两个新 durable checkpoint；连续失败按 2、4 个分片退避。
const REALTIME_ENCODE_RETRY_BASE_CHECKPOINTS: u32 = 2;
const REALTIME_ENCODE_RETRY_MAX_CHECKPOINTS: u32 = 4;
/// 连续三次失败后不再做实时重试；完整 WAV 仍会在 finalize 走一次最终合成。
const MAX_CONSECUTIVE_REALTIME_ENCODE_FAILURES: u32 = 3;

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

enum FfmpegSource {
    /// Production mode: resolve lazily via `find_existing_ffmpeg_async` off
    /// Tokio worker threads.
    AutoResolve,
    /// Explicit binary+mode binding for unit and fault-injection tests.
    #[cfg(test)]
    Explicit(Option<ResolvedFfmpeg>),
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
    ffmpeg: FfmpegSource,
    encode_timeout: Duration,
    /// 生产为 None，按实际样本时长计算；测试构造器用 Some 注入短超时。
    finalize_timeout_override: Option<Duration>,
    /// 最多一个在飞编码；PCM writer 只负责原子 WAV 落盘，不等待此任务。
    encode_task: Option<CheckpointEncodeTask>,
    /// RecordingSaver 的外部停止超时与 Drop 共用；FFmpeg 收到后会 kill + wait。
    cancellation: CancellationToken,
    /// 失败后先熔断冷却，再在指定 durable checkpoint 半开；finalize 始终可从 WAV 重试。
    realtime_encode_failed: bool,
    realtime_encode_failures: u32,
    realtime_encode_retry_after: u32,
    /// 按输入 PCM 样本数节流的未提交尾部快照，避免每个小 chunk 都重写 WAV。
    last_tail_snapshot_sample: u64,
    /// 仅用于诊断与最终错误上下文，不再作为停止时放弃恢复的闩锁。
    recovery_error: Option<String>,
}

impl IncrementalAudioSaver {
    pub fn new(meeting_folder: PathBuf, sample_rate: u32) -> Result<Self> {
        Self::new_with_source(
            meeting_folder,
            sample_rate,
            FfmpegSource::AutoResolve,
            CHECKPOINT_ENCODE_TIMEOUT,
            None,
        )
    }

    #[cfg(test)]
    pub(crate) fn new_with_resolved_ffmpeg(
        meeting_folder: PathBuf,
        sample_rate: u32,
        ffmpeg: Option<ResolvedFfmpeg>,
        encode_timeout: Duration,
        finalize_timeout: Duration,
    ) -> Result<Self> {
        Self::new_with_source(
            meeting_folder,
            sample_rate,
            FfmpegSource::Explicit(ffmpeg),
            encode_timeout,
            Some(finalize_timeout),
        )
    }

    #[cfg(test)]
    pub(crate) fn new_with_ffmpeg(
        meeting_folder: PathBuf,
        sample_rate: u32,
        ffmpeg_path: Option<PathBuf>,
        encode_timeout: Duration,
        finalize_timeout: Duration,
    ) -> Result<Self> {
        Self::new_with_resolved_ffmpeg(
            meeting_folder,
            sample_rate,
            ffmpeg_path.map(ResolvedFfmpeg::for_test_path),
            encode_timeout,
            finalize_timeout,
        )
    }

    fn new_with_source(
        meeting_folder: PathBuf,
        sample_rate: u32,
        ffmpeg: FfmpegSource,
        encode_timeout: Duration,
        finalize_timeout_override: Option<Duration>,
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
            ffmpeg,
            encode_timeout,
            finalize_timeout_override,
            encode_task: None,
            cancellation: CancellationToken::new(),
            realtime_encode_failed: false,
            realtime_encode_failures: 0,
            realtime_encode_retry_after: 0,
            last_tail_snapshot_sample: 0,
            recovery_error: None,
        })
    }

    async fn resolve_ffmpeg(&self) -> Option<ResolvedFfmpeg> {
        match &self.ffmpeg {
            FfmpegSource::AutoResolve => find_existing_ffmpeg_async().await,
            #[cfg(test)]
            FfmpegSource::Explicit(ffmpeg) => ffmpeg.clone(),
        }
    }

    fn effective_finalize_timeout(&self) -> Duration {
        self.finalize_timeout_override.unwrap_or_else(|| {
            finalize_timeout_for_duration(self.total_samples as f64 / self.sample_rate as f64)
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
        } else if self
            .total_samples
            .saturating_sub(self.last_tail_snapshot_sample)
            >= self.sample_rate as u64
        {
            // 完整 checkpoint 仍保持原频率；这里只持久化其后的活跃尾部。
            self.persist_active_tail().await;
        }
        Ok(())
    }

    async fn persist_active_tail(&mut self) {
        let audio_data = self.buffered_samples();
        if audio_data.is_empty() {
            return;
        }
        self.last_tail_snapshot_sample = self.total_samples;
        let base_sample = self.checkpoint_samples.iter().copied().sum::<u64>();
        let tail_samples = audio_data.len() as u64;
        let path = active_tail_path(&self.checkpoints_dir, base_sample);
        let result = tokio::time::timeout(
            TAIL_WRITE_TIMEOUT,
            write_wav_recovery(&path, &audio_data, self.sample_rate),
        )
        .await;
        match result {
            Ok(Ok(())) => self.persist_recovery_manifest(Some(ActiveTailRecord {
                base_sample,
                samples: tail_samples,
            })),
            Ok(Err(error)) => warn!(
                "Active tail snapshot failed; recording continues with recovery inputs preserved: path={} error={}",
                path.display(),
                error
            ),
            Err(_) => warn!(
                "Active tail snapshot exceeded its {:.1}s bound; recording continues: path={}",
                TAIL_WRITE_TIMEOUT.as_secs_f64(),
                path.display()
            ),
        }
    }

    fn persist_recovery_manifest(&self, active_tail: Option<ActiveTailRecord>) {
        let manifest = RecoveryManifest {
            version: RECOVERY_MANIFEST_VERSION,
            sample_rate: self.sample_rate,
            chunk_samples: self.checkpoint_samples.clone(),
            active_tail,
        };
        if let Err(error) = write_recovery_manifest(&self.checkpoints_dir, &manifest) {
            // The WAV remains the authoritative recovery input. Without a
            // manifest we fall back to the legacy (header-only) validation.
            warn!(
                "Recovery sample-count evidence could not be persisted; WAV inputs remain authoritative: {}",
                error
            );
        }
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
        self.last_tail_snapshot_sample = self.total_samples;
        self.persist_recovery_manifest(None);
        if let Err(error) = remove_active_tail_snapshots(&self.checkpoints_dir) {
            // 旧 tail 的 base 已小于新完整 WAV 序列，恢复会忽略它；清理失败不影响主路径。
            warn!(
                "Active tail cleanup after durable checkpoint failed; stale offsets will be ignored: {}",
                error
            );
        }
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
            if self.realtime_encode_failures >= MAX_CONSECUTIVE_REALTIME_ENCODE_FAILURES {
                info!(
                    "Checkpoint encode deferred: index={} realtime retry limit reached; finalize will use authoritative WAV",
                    index
                );
                return Ok(());
            }
            if self.next_chunk_index < self.realtime_encode_retry_after {
                info!(
                    "Checkpoint encode deferred: index={} circuit cooling until durable next_chunk_index={} (currently {})",
                    index,
                    self.realtime_encode_retry_after,
                    self.next_chunk_index
                );
                return Ok(());
            }
            info!(
                "Checkpoint encoder entering half-open retry: index={} previous_failures={}",
                index, self.realtime_encode_failures
            );
        }
        let Some(ffmpeg) = self.resolve_ffmpeg().await else {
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
                    &ffmpeg,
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
            Ok(Ok(())) => {
                if self.realtime_encode_failed {
                    info!("Checkpoint encoder half-open retry succeeded; circuit closed");
                }
                self.realtime_encode_failed = false;
                self.realtime_encode_failures = 0;
                self.realtime_encode_retry_after = 0;
            }
            Ok(Err(e)) => {
                self.record_encode_failure(format!(
                    "checkpoint background encode/validation failed: {e}"
                ));
            }
            Err(e) => {
                self.record_encode_failure(format!(
                    "checkpoint background encode task join failed: {e}"
                ));
            }
        }
    }

    fn record_encode_failure(&mut self, message: String) {
        self.realtime_encode_failed = true;
        self.realtime_encode_failures = self.realtime_encode_failures.saturating_add(1);
        if self.realtime_encode_failures >= MAX_CONSECUTIVE_REALTIME_ENCODE_FAILURES {
            self.realtime_encode_retry_after = u32::MAX;
            error!(
                "❌ {}；WAV 保留，连续 {} 次失败后停止实时重试，finalize 仍从 WAV 合成",
                message, self.realtime_encode_failures
            );
        } else {
            let exponent = self.realtime_encode_failures.saturating_sub(1).min(1);
            let cooldown = REALTIME_ENCODE_RETRY_BASE_CHECKPOINTS
                .saturating_mul(1 << exponent)
                .min(REALTIME_ENCODE_RETRY_MAX_CHECKPOINTS);
            self.realtime_encode_retry_after = self.next_chunk_index.saturating_add(cooldown);
            error!(
                "❌ {}；WAV 保留，将在 durable next_chunk_index={} 半开重试（连续失败 {} 次）",
                message, self.realtime_encode_retry_after, self.realtime_encode_failures
            );
        }
        self.recovery_error = Some(message);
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
        let expected_duration = self.total_samples as f64 / self.sample_rate as f64;
        let finalize_timeout = self.effective_finalize_timeout();
        info!(
            "Finalizing incremental recording: writer drained, duration={:.3}s total_budget={:.1}s timeout_override={}",
            expected_duration,
            finalize_timeout.as_secs_f64(),
            self.finalize_timeout_override.is_some()
        );
        let budget = FinalizeBudget::new(finalize_timeout, self.cancellation.clone());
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

        let checkpoint_durations = self
            .checkpoint_samples
            .iter()
            .map(|samples| *samples as f64 / self.sample_rate as f64)
            .collect::<Vec<_>>();
        let final_audio_path = self.meeting_folder.join("audio.mp4");
        let ffmpeg = self
            .resolve_ffmpeg()
            .await
            .ok_or_else(|| anyhow!("FFmpeg not found for final recovery/merge"))?;
        // `total_samples` is the writer's independent sample count. It is a
        // trusted expectation here (not a transcript-derived hint): every WAV
        // sample received must be present in the recovered sequence.
        let evidence = AudioDurationEvidence {
            trusted_samples: Some(self.total_samples),
            sample_rate: Some(self.sample_rate),
            lower_bound_seconds: None,
        };
        // 完整 WAV 一次合成；只有 WAV 不完整时才校验完整 MP4 快路径。
        recover_checkpoint_audio(
            &self.meeting_folder,
            &ffmpeg,
            &evidence,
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

    pub fn total_sample_count(&self) -> u64 {
        self.total_samples
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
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
    ffmpeg: &ResolvedFfmpeg,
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
        encode_wav_audio_with_mode_cancellable(
            ffmpeg,
            wav_path,
            temp.path(),
            encode_timeout,
            cancellation.clone(),
        )
        .await?;
        validate_audio_file_with_cancellable(
            ffmpeg.path(),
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
    ffmpeg: &ResolvedFfmpeg,
    checkpoint_files: &[PathBuf],
    output: &Path,
    evidence: &AudioDurationEvidence,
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
    let mut args = ffmpeg_args(&[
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
    ]);
    args.extend(
        ffmpeg
            .aac_codec_args()
            .iter()
            .copied()
            .map(OsString::from),
    );
    args.extend(ffmpeg_args(&[
        os("-b:a"),
        os(VOICE_AAC_BITRATE),
        os("-ar"),
        os("48000"),
        os("-ac"),
        os("1"),
        os("-movflags"),
        os("+faststart"),
        os("-y"),
        temp_output.path().as_os_str().to_os_string(),
    ]));
    info!(
        "Finalize {} concat started once: checkpoints={} temp={}",
        input_kind,
        checkpoint_files.len(),
        temp_output.path().display()
    );
    let result = async {
        run_ffmpeg_bounded_cancellable(
            ffmpeg.path(),
            &args,
            None,
            budget.remaining()?,
            "finalize concat encode",
            budget.cancellation.clone(),
        )
        .await?;
        let measured = validate_audio_file_with_cancellable(
            ffmpeg.path(),
            temp_output.path(),
            None,
            budget.remaining()?,
            budget.cancellation.clone(),
        )
        .await?;
        evidence.validate_measured_seconds(measured)?;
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
    /// Authoritative sample count when recovery was validated from PCM WAV
    /// inputs (or from trusted metadata that matched them).
    #[serde(default)]
    pub audio_samples: Option<u64>,
    #[serde(default)]
    pub sample_rate: Option<u32>,
}

const RECOVERY_MANIFEST_FILE: &str = "recovery_manifest.json";
const RECOVERY_MANIFEST_VERSION: u32 = 1;

/// Independently recorded checkpoint sample counts.
///
/// The manifest is written after the corresponding WAV/active-tail file is
/// durable. A manifest that lags behind the files is acceptable (the extra
/// contiguous WAV is still real data), but a manifest that expects more
/// chunks/tail samples than exist means a chunk is missing or truncated.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RecoveryManifest {
    version: u32,
    sample_rate: u32,
    #[serde(default)]
    chunk_samples: Vec<u64>,
    #[serde(default)]
    active_tail: Option<ActiveTailRecord>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct ActiveTailRecord {
    base_sample: u64,
    samples: u64,
}

fn recovery_manifest_path(checkpoints_dir: &Path) -> PathBuf {
    checkpoints_dir.join(RECOVERY_MANIFEST_FILE)
}

fn read_recovery_manifest(checkpoints_dir: &Path) -> Result<Option<RecoveryManifest>> {
    let path = recovery_manifest_path(checkpoints_dir);
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(anyhow!("Cannot read recovery manifest: {error}")),
    };
    let manifest: RecoveryManifest = serde_json::from_str(&raw)
        .map_err(|error| anyhow!("Recovery manifest is corrupt: {error}"))?;
    if manifest.version != RECOVERY_MANIFEST_VERSION {
        return Err(anyhow!(
            "Unsupported recovery manifest version {}",
            manifest.version
        ));
    }
    if manifest.sample_rate == 0 {
        return Err(anyhow!("Recovery manifest has a zero sample rate"));
    }
    Ok(Some(manifest))
}

fn write_recovery_manifest(checkpoints_dir: &Path, manifest: &RecoveryManifest) -> Result<()> {
    use std::io::Write;
    let path = recovery_manifest_path(checkpoints_dir);
    let tmp = checkpoints_dir.join(".recovery_manifest.json.tmp");
    let bytes = serde_json::to_vec(manifest)?;
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    atomic_replace_file(&tmp, &path)?;
    Ok(())
}

fn duration_tolerance(seconds: f64) -> f64 {
    (seconds.abs() * 0.03).max(1.5)
}

/// How a duration value may be used while validating recovered audio.
///
/// * `trusted_samples` is only written after the recording's PCM samples were
///   counted independently; it must agree with the samples on disk.
/// * `lower_bound_seconds` covers legacy `duration_seconds` values (old
///   versions persisted transcript-end estimates here) and the last transcript
///   sentence end. It is a LOWER BOUND only: a longer valid recording must
///   never be rejected because text ended earlier.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct AudioDurationEvidence {
    pub trusted_samples: Option<u64>,
    pub sample_rate: Option<u32>,
    pub lower_bound_seconds: Option<f64>,
}

impl AudioDurationEvidence {
    pub(crate) fn from_metadata_value(meta: &serde_json::Value) -> Self {
        let samples = meta
            .get("audio_samples")
            .and_then(|value| value.as_u64())
            .filter(|value| *value > 0);
        let sample_rate = meta
            .get("sample_rate")
            .and_then(|value| value.as_u64())
            .filter(|value| *value > 0)
            .and_then(|value| u32::try_from(value).ok());
        // A sample count is only trusted when the matching sample rate is
        // present too; otherwise it cannot be compared with decoded audio.
        let (trusted_samples, sample_rate) = match (samples, sample_rate) {
            (Some(samples), Some(sample_rate)) => (Some(samples), Some(sample_rate)),
            _ => (None, None),
        };
        let lower_bound_seconds = meta
            .get("duration_seconds")
            .and_then(|value| value.as_f64())
            .filter(|value| value.is_finite() && *value > 0.0);
        Self {
            trusted_samples,
            sample_rate,
            lower_bound_seconds,
        }
    }

    pub(crate) fn add_lower_bound_hint(&mut self, seconds: Option<f64>) {
        if let Some(seconds) = seconds.filter(|value| value.is_finite() && *value > 0.0) {
            self.lower_bound_seconds = Some(
                self.lower_bound_seconds
                    .map(|current| current.max(seconds))
                    .unwrap_or(seconds),
            );
        }
    }

    fn validate_lower_bound(&self, measured_seconds: f64) -> Result<()> {
        if let Some(hint) = self
            .lower_bound_seconds
            .filter(|value| value.is_finite() && *value > 0.0)
        {
            let tolerance = duration_tolerance(hint);
            if measured_seconds + tolerance < hint {
                return Err(anyhow!(
                    "Recovered audio is shorter than its duration hint: hint {:.2}s, measured {:.2}s (tolerance {:.2}s)",
                    hint,
                    measured_seconds,
                    tolerance
                ));
            }
        }
        Ok(())
    }

    /// Validate authoritative PCM sample counts (`samples` at `sample_rate`).
    pub(crate) fn validate_wav_samples(&self, samples: u64, sample_rate: u32) -> Result<()> {
        if let (Some(expected), Some(expected_rate)) = (self.trusted_samples, self.sample_rate) {
            if expected_rate != sample_rate {
                return Err(anyhow!(
                    "Recovered WAV sample rate {} Hz does not match trusted metadata {} Hz",
                    sample_rate,
                    expected_rate
                ));
            }
            if samples != expected {
                return Err(anyhow!(
                    "Recovered WAV sample total does not match trusted metadata: expected {} samples, found {} samples",
                    expected,
                    samples
                ));
            }
        }
        self.validate_lower_bound(samples as f64 / sample_rate as f64)
    }

    /// Validate a decoded/measured duration (AAC output or an existing
    /// `audio.mp4`). Trusted sample counts get the codec-padding tolerance;
    /// lower bounds only reject audio that is clearly shorter than the hint.
    pub(crate) fn validate_measured_seconds(&self, measured: f64) -> Result<()> {
        if let (Some(expected), Some(expected_rate)) = (self.trusted_samples, self.sample_rate) {
            let expected_seconds = expected as f64 / expected_rate as f64;
            let tolerance = duration_tolerance(expected_seconds);
            if (measured - expected_seconds).abs() > tolerance {
                return Err(anyhow!(
                    "Audio duration mismatch against trusted sample count: expected {:.3}s ({} samples @ {} Hz), decoded {:.3}s (tolerance {:.3}s)",
                    expected_seconds,
                    expected,
                    expected_rate,
                    measured,
                    tolerance
                ));
            }
        }
        self.validate_lower_bound(measured)
    }
}

pub(crate) fn audio_duration_evidence_from_metadata_value(
    meta: &serde_json::Value,
) -> AudioDurationEvidence {
    AudioDurationEvidence::from_metadata_value(meta)
}

pub(crate) fn audio_duration_evidence_from_metadata_folder(
    meeting_folder: &Path,
) -> AudioDurationEvidence {
    std::fs::read_to_string(meeting_folder.join("metadata.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .map(|meta| AudioDurationEvidence::from_metadata_value(&meta))
        .unwrap_or_default()
}

fn active_tail_path(checkpoints_dir: &Path, base_sample: u64) -> PathBuf {
    checkpoints_dir.join(format!("active_tail_{base_sample}.recovery.wav"))
}

fn parse_active_tail_name(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    if name.contains(".tmp.") {
        return None;
    }
    let digits = name
        .strip_prefix("active_tail_")?
        .strip_suffix(".recovery.wav")?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn active_tail_snapshots(checkpoints_dir: &Path) -> Result<Vec<(u64, PathBuf)>> {
    if !checkpoints_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut snapshots = Vec::new();
    for entry in std::fs::read_dir(checkpoints_dir)? {
        let path = entry?.path();
        if let Some(base_sample) = parse_active_tail_name(&path) {
            snapshots.push((base_sample, path));
        }
    }
    snapshots.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(snapshots)
}

fn matching_active_tail(checkpoints_dir: &Path, base_sample: u64) -> Result<Option<PathBuf>> {
    let matching = active_tail_snapshots(checkpoints_dir)?
        .into_iter()
        .filter(|(snapshot_base, _)| *snapshot_base == base_sample)
        .map(|(_, path)| path)
        .collect::<Vec<_>>();
    if matching.len() > 1 {
        return Err(anyhow!(
            "Duplicate active tail snapshots for base sample {base_sample}"
        ));
    }
    Ok(matching.into_iter().next())
}

fn remove_active_tail_snapshots(checkpoints_dir: &Path) -> Result<()> {
    for (_, path) in active_tail_snapshots(checkpoints_dir)? {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

pub(crate) fn active_tail_snapshot_count(checkpoints_dir: &Path) -> u32 {
    active_tail_snapshots(checkpoints_dir)
        .map(|snapshots| snapshots.len() as u32)
        .unwrap_or(0)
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

#[derive(Debug, Clone, Copy)]
struct WavInfo {
    samples: u64,
    sample_rate: u32,
}

impl WavInfo {
    fn duration_seconds(self) -> f64 {
        self.samples as f64 / self.sample_rate as f64
    }
}

/// 读取不可变 PCM WAV 的 fmt/data chunk，样本数必须与实际文件长度一致。
fn wav_info(path: &Path) -> Result<WavInfo> {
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
    let samples = data_bytes / block_align as u64;
    let duration = samples as f64 / sample_rate as f64;
    if samples == 0 || !duration.is_finite() || duration <= 0.0 {
        return Err(anyhow!("WAV has no valid duration"));
    }
    Ok(WavInfo {
        samples,
        sample_rate,
    })
}

fn wav_duration_seconds(path: &Path) -> Result<f64> {
    wav_info(path).map(WavInfo::duration_seconds)
}

#[derive(Debug)]
struct ValidatedWavSequence {
    files: Vec<PathBuf>,
    total_samples: u64,
    sample_rate: u32,
}

#[derive(Debug)]
struct RecoveredAudio {
    measured_seconds: f64,
    total_samples: Option<u64>,
    sample_rate: Option<u32>,
}

/// Validate the full PCM recovery input: contiguous indices (enforced by
/// `scan_checkpoint_parts`), consistent sample rates, a matching active tail
/// whose base sample equals the committed sample total, and the independently
/// recorded manifest sample counts when one exists.
///
/// Returns `Ok(None)` only when at least one checkpoint has no WAV and the
/// MP4 fast path may be tried. A manifest that records more chunks or tail
/// samples than exist is a hard error (missing/truncated input), not `None`.
fn validated_wav_sequence(
    checkpoints_dir: &Path,
    parts: &[CheckpointParts],
) -> Result<Option<ValidatedWavSequence>> {
    if parts.iter().any(|part| part.wav.is_none()) {
        return Ok(None);
    }
    let manifest = read_recovery_manifest(checkpoints_dir)?;
    let mut files = Vec::with_capacity(parts.len());
    let mut chunk_samples = Vec::with_capacity(parts.len());
    let mut sample_rate = None::<u32>;
    let mut total = 0u64;
    for part in parts {
        let wav = part.wav.as_ref().expect("checked above");
        let info = wav_info(wav)
            .map_err(|e| anyhow!("Checkpoint {} WAV is incomplete: {e}", part.index))?;
        if sample_rate.is_some_and(|rate| rate != info.sample_rate) {
            return Err(anyhow!(
                "Checkpoint WAV sample rates differ across the sequence"
            ));
        }
        sample_rate = Some(info.sample_rate);
        total = total
            .checked_add(info.samples)
            .ok_or_else(|| anyhow!("Checkpoint WAV sample count overflow"))?;
        files.push(wav.clone());
        chunk_samples.push(info.samples);
    }
    if let Some(manifest) = manifest.as_ref() {
        if let Some(rate) = sample_rate {
            if rate != manifest.sample_rate {
                return Err(anyhow!(
                    "Recovery manifest sample rate {} Hz does not match checkpoint WAV {} Hz",
                    manifest.sample_rate,
                    rate
                ));
            }
        }
        if manifest.chunk_samples.len() > parts.len() {
            return Err(anyhow!(
                "Recovery manifest records {} checkpoints but only {} are present",
                manifest.chunk_samples.len(),
                parts.len()
            ));
        }
        for (index, expected) in manifest.chunk_samples.iter().enumerate() {
            if chunk_samples[index] != *expected {
                return Err(anyhow!(
                    "Checkpoint {} WAV has {} samples but the recovery manifest records {} samples",
                    index,
                    chunk_samples[index],
                    expected
                ));
            }
        }
    }
    // A tail at an offset ahead of the committed WAV samples means that some
    // committed chunk is missing. A tail behind it is a stale snapshot that
    // was already superseded by a newer durable checkpoint and must be ignored.
    for (base, _) in active_tail_snapshots(checkpoints_dir)? {
        if base > total {
            return Err(anyhow!(
                "Active tail base sample {} is ahead of committed WAV samples {}; committed chunks are missing",
                base,
                total
            ));
        }
    }
    let manifest_tail = manifest.as_ref().and_then(|value| value.active_tail);
    if let Some(tail) = matching_active_tail(checkpoints_dir, total)? {
        let tail_info = wav_info(&tail).map_err(|error| {
            anyhow!("Active tail WAV at base sample {total} is incomplete: {error}")
        })?;
        if let Some(rate) = sample_rate {
            if rate != tail_info.sample_rate {
                return Err(anyhow!(
                    "Active tail WAV sample rate does not match committed checkpoints"
                ));
            }
        } else {
            sample_rate = Some(tail_info.sample_rate);
        }
        if let Some(recorded) = manifest_tail {
            if recorded.base_sample == total && tail_info.samples < recorded.samples {
                // A manifest may lag one tail rewrite behind, but a tail with
                // fewer samples than recorded means data was lost/truncated.
                return Err(anyhow!(
                    "Active tail WAV is shorter than the recovery manifest records: expected at least {} samples, found {}",
                    recorded.samples,
                    tail_info.samples
                ));
            }
        }
        info!(
            "Active tail appended after committed WAV sequence: base_sample={} samples={} path={}",
            total,
            tail_info.samples,
            tail.display()
        );
        total = total
            .checked_add(tail_info.samples)
            .ok_or_else(|| anyhow!("Checkpoint WAV sample count overflow"))?;
        files.push(tail);
    } else if let Some(recorded) = manifest_tail {
        if recorded.base_sample == total {
            return Err(anyhow!(
                "Recovery manifest records an active tail at base sample {} ({} samples) but its snapshot is missing",
                recorded.base_sample,
                recorded.samples
            ));
        }
    }
    if files.is_empty() {
        return Err(anyhow!("No audio checkpoint files found"));
    }
    let sample_rate = sample_rate.ok_or_else(|| anyhow!("No valid WAV sample rate"))?;
    Ok(Some(ValidatedWavSequence {
        files,
        total_samples: total,
        sample_rate,
    }))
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
    manifest: Option<&RecoveryManifest>,
) -> Result<Vec<f64>> {
    if let Some(durations) = checkpoint_durations {
        if durations.len() != parts.len() || durations.iter().any(|value| *value <= 0.0) {
            return Err(anyhow!(
                "Checkpoint count/duration metadata does not match scanned inputs"
            ));
        }
        return Ok(durations.to_vec());
    }
    if let Some(manifest) = manifest {
        if manifest.chunk_samples.len() > parts.len() {
            return Err(anyhow!(
                "Recovery manifest records {} checkpoints but only {} are present",
                manifest.chunk_samples.len(),
                parts.len()
            ));
        }
    }
    parts
        .iter()
        .enumerate()
        .map(|(index, part)| {
            if let Some(manifest) = manifest {
                if let Some(samples) = manifest.chunk_samples.get(index) {
                    if let Some(wav) = part.wav.as_ref() {
                        if let Ok(info) = wav_info(wav) {
                            if info.samples != *samples {
                                return Err(anyhow!(
                                    "Checkpoint {} same-index WAV ({} samples) disagrees with the recovery manifest ({} samples)",
                                    part.index,
                                    info.samples,
                                    samples
                                ));
                            }
                        }
                    }
                    return Ok(*samples as f64 / manifest.sample_rate as f64);
                }
            }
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
    ffmpeg: &ResolvedFfmpeg,
    evidence: &AudioDurationEvidence,
    expected_chunk_count: Option<usize>,
    checkpoint_durations: Option<&[f64]>,
    budget: &FinalizeBudget,
) -> Result<RecoveredAudio> {
    budget.remaining()?;
    let checkpoints_dir = meeting_folder.join(".checkpoints");
    let parts = scan_checkpoint_parts(&checkpoints_dir)?;
    if expected_chunk_count.is_some_and(|count| count != parts.len()) {
        return Err(anyhow!(
            "Checkpoint tail/count is incomplete: writer expected {}, found {}",
            expected_chunk_count.unwrap_or(0),
            parts.len()
        ));
    }
    let output = meeting_folder.join("audio.mp4");
    let manifest = read_recovery_manifest(&checkpoints_dir)?;
    let wav_candidate = complete_wav_sequence(&parts);
    match wav_candidate {
        Ok(Some(_)) => {
            // The sequence has readable WAV headers. Tail continuity and
            // manifest sample-count failures are hard errors: do NOT let the
            // MP4 fallback hide a missing/truncated tail.
            let plan = validated_wav_sequence(&checkpoints_dir, &parts)?
                .ok_or_else(|| anyhow!("Complete WAV sequence disappeared during validation"))?;
            evidence.validate_wav_samples(plan.total_samples, plan.sample_rate)?;
            info!(
                "Finalize selected complete WAV path: {} chunks",
                plan.files.len()
            );
            let measured = concat_and_encode_checkpoints(
                ffmpeg,
                &plan.files,
                &output,
                evidence,
                budget,
                "WAV",
            )
            .await?;
            return Ok(RecoveredAudio {
                measured_seconds: measured,
                total_samples: Some(plan.total_samples),
                sample_rate: Some(plan.sample_rate),
            });
        }
        Ok(None) => info!("Complete WAV sequence unavailable; checking complete MP4 fast path"),
        Err(e) => warn!("WAV sequence is incomplete; checking complete MP4 fast path: {e}"),
    }

    if !active_tail_snapshots(&checkpoints_dir)?.is_empty() {
        return Err(anyhow!(
            "Active tail continuity cannot be verified without a complete WAV sequence; refusing MP4-only recovery"
        ));
    }
    if parts.iter().any(|part| part.mp4.is_none()) {
        return Err(anyhow!(
            "WAV sequence is incomplete and at least one checkpoint has no MP4; refusing partial recovery"
        ));
    }
    let expected = expected_mp4_durations(&parts, checkpoint_durations, manifest.as_ref())?;
    let mut files = Vec::with_capacity(parts.len());
    for (part, expected) in parts.iter().zip(expected) {
        let mp4 = part.mp4.as_ref().expect("checked above");
        let measured = validate_audio_file_with_cancellable(
            ffmpeg.path(),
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
    let measured =
        concat_and_encode_checkpoints(ffmpeg, &files, &output, evidence, budget, "MP4").await?;
    Ok(RecoveredAudio {
        measured_seconds: measured,
        total_samples: evidence.trusted_samples,
        sample_rate: evidence.sample_rate,
    })
}

fn metadata_expected_duration(meeting_folder: &Path) -> Option<f64> {
    let raw = std::fs::read_to_string(meeting_folder.join("metadata.json")).ok()?;
    let metadata: serde_json::Value = serde_json::from_str(&raw).ok()?;
    metadata
        .get("duration_seconds")
        .and_then(|value| value.as_f64())
        .filter(|value| value.is_finite() && *value > 0.0)
}

/// 仅用于恢复预算估算；实际恢复仍会单独校验连续性和匹配 tail，损坏输入不会因此完成。
fn checkpoint_wav_duration_seconds(checkpoints_dir: &Path) -> Option<f64> {
    let parts = scan_checkpoint_parts(checkpoints_dir).ok()?;
    let mut total = 0.0;
    for part in parts {
        if let Some(duration) = part
            .wav
            .as_ref()
            .and_then(|path| wav_duration_seconds(path).ok())
        {
            total += duration;
        }
    }
    if let Ok(snapshots) = active_tail_snapshots(checkpoints_dir) {
        for (_, path) in snapshots {
            if let Ok(duration) = wav_duration_seconds(&path) {
                total += duration;
            }
        }
    }
    (total.is_finite() && total > 0.0).then_some(total)
}

fn recovery_timeout(meeting_folder: &Path, expected_duration_seconds: Option<f64>) -> Duration {
    let checkpoints_dir = meeting_folder.join(".checkpoints");
    // Legacy metadata may underestimate the duration (transcript-end
    // estimate). The budget must fit the largest trustworthy observation:
    // measured checkpoint WAV samples, not just the stale hint.
    let duration = [
        expected_duration_seconds,
        metadata_expected_duration(meeting_folder),
        checkpoint_wav_duration_seconds(&checkpoints_dir),
    ]
    .into_iter()
    .flatten()
    .filter(|value| value.is_finite() && *value > 0.0)
    .reduce(f64::max);
    finalize_timeout_for_duration(duration.unwrap_or(0.0))
}

#[cfg(test)]
async fn recover_audio_from_checkpoints_with(
    meeting_folder: &Path,
    program: Option<PathBuf>,
    timeout: Duration,
) -> Result<AudioRecoveryStatus> {
    recover_audio_from_checkpoints_with_expected(meeting_folder, program, timeout, None).await
}

#[cfg(test)]
async fn recover_audio_from_checkpoints_with_expected(
    meeting_folder: &Path,
    program: Option<PathBuf>,
    timeout: Duration,
    expected_override: Option<f64>,
) -> Result<AudioRecoveryStatus> {
    recover_audio_from_checkpoints_with_resolved(
        meeting_folder,
        program.map(ResolvedFfmpeg::for_test_path),
        timeout,
        expected_override,
    )
    .await
}

async fn recover_audio_from_checkpoints_with_resolved(
    meeting_folder: &Path,
    ffmpeg: Option<ResolvedFfmpeg>,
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
                audio_samples: None,
                sample_rate: None,
            });
        }
    };
    let tail_count = active_tail_snapshot_count(&checkpoints_dir);
    if parts.is_empty() && tail_count == 0 {
        return Ok(AudioRecoveryStatus {
            status: "none".to_string(),
            chunk_count: 0,
            estimated_duration_seconds: 0.0,
            audio_file_path: None,
            message: "No audio checkpoint files found".to_string(),
            audio_samples: None,
            sample_rate: None,
        });
    }
    let chunk_count = (parts.len() as u32).saturating_add(tail_count);
    let output = meeting_folder.join("audio.mp4");
    // `expected_override` (legacy metadata or last transcript end) and the
    // metadata `duration_seconds` are lower-bound hints only. Only the
    // explicit `audio_samples` field is a trusted expectation.
    let mut evidence = audio_duration_evidence_from_metadata_folder(meeting_folder);
    evidence.add_lower_bound_hint(expected_override);
    let budget = FinalizeBudget::new(timeout, CancellationToken::new());
    let result = match ffmpeg {
        Some(ffmpeg) => {
            recover_checkpoint_audio(meeting_folder, &ffmpeg, &evidence, None, None, &budget).await
        }
        None => Err(anyhow!("FFmpeg not found for checkpoint recovery")),
    };
    match result {
        Ok(recovered) => Ok(AudioRecoveryStatus {
            status: "success".to_string(),
            chunk_count,
            estimated_duration_seconds: recovered.measured_seconds,
            audio_file_path: Some(output.to_string_lossy().to_string()),
            message: format!(
                "Recovered and validated all {chunk_count} audio chunks in original order"
            ),
            audio_samples: recovered.total_samples,
            sample_rate: recovered.sample_rate,
        }),
        Err(e) => Ok(AudioRecoveryStatus {
            status: "failed".to_string(),
            chunk_count,
            estimated_duration_seconds: 0.0,
            audio_file_path: None,
            message: format!(
                "Recovery failed; every input preserved and no partial audio is complete: {e}"
            ),
            audio_samples: None,
            sample_rate: None,
        }),
    }
}

/// 孤儿恢复传入的时长是下界提示（旧版 metadata 或转写末句），不是上限；
/// 真正的样本数校验来自连续 WAV / 匹配尾段 / 可信 `audio_samples` 元数据。
pub(crate) async fn recover_audio_from_checkpoints_expected(
    meeting_folder: &Path,
    expected_duration_seconds: Option<f64>,
) -> Result<AudioRecoveryStatus> {
    let timeout = recovery_timeout(meeting_folder, expected_duration_seconds);
    info!(
        "Starting bounded orphan audio recovery: expected_duration={:?} total_budget={:.1}s",
        expected_duration_seconds,
        timeout.as_secs_f64()
    );
    recover_audio_from_checkpoints_with_resolved(
        meeting_folder,
        find_existing_ffmpeg_async().await,
        timeout,
        expected_duration_seconds,
    )
    .await
}

#[tauri::command]
pub async fn recover_audio_from_checkpoints(
    meeting_folder: String,
    _sample_rate: u32,
) -> Result<AudioRecoveryStatus, String> {
    // A recovery started while an app-update session is active (or another
    // recovery is running) could race the installer and finalize files under
    // it. Keep the gate alive across the whole await.
    let _recovery_guard = crate::app_lifecycle::try_begin_recovery().ok_or_else(|| {
        "Application update or another recovery is already in progress".to_string()
    })?;
    let meeting_folder = Path::new(&meeting_folder);
    let timeout = recovery_timeout(meeting_folder, None);
    info!(
        "Starting bounded audio recovery for folder: {} total_budget={:.1}s",
        meeting_folder.display(),
        timeout.as_secs_f64()
    );
    recover_audio_from_checkpoints_with_resolved(
        meeting_folder,
        find_existing_ffmpeg_async().await,
        timeout,
        None,
    )
    .await
    .map_err(|e| e.to_string())
}

/// Tri-state result of validating the PCM recovery inputs in `.checkpoints`.
///
/// `NoInputs` means there is nothing audio-related to validate (legacy
/// completed dirs, text-only recordings). `Invalid` must never be collapsed
/// into `NoInputs`: cleanup and orphan recovery both refuse to trust a
/// standalone `audio.mp4` while invalid recovery inputs remain on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CheckpointSampleEvidence {
    NoInputs,
    Verified { samples: u64, sample_rate: u32 },
    Invalid,
}

/// Exact sample count of a fully validated PCM WAV sequence (including a
/// matching active tail), without treating validation failure as "no inputs".
pub(crate) fn verified_checkpoint_sample_evidence(
    meeting_folder: &Path,
) -> CheckpointSampleEvidence {
    let checkpoints_dir = meeting_folder.join(".checkpoints");
    if !checkpoints_dir.exists() {
        return CheckpointSampleEvidence::NoInputs;
    }
    let parts = match scan_checkpoint_parts(&checkpoints_dir) {
        Ok(parts) => parts,
        Err(_) => return CheckpointSampleEvidence::Invalid,
    };
    let tails = match active_tail_snapshots(&checkpoints_dir) {
        Ok(tails) => tails,
        Err(_) => return CheckpointSampleEvidence::Invalid,
    };
    let manifest = match read_recovery_manifest(&checkpoints_dir) {
        Ok(manifest) => manifest,
        Err(_) => return CheckpointSampleEvidence::Invalid,
    };
    let mut recognized = BTreeSet::new();
    for part in &parts {
        if let Some(path) = &part.wav {
            recognized.insert(path.clone());
        }
        if let Some(path) = &part.mp4 {
            recognized.insert(path.clone());
        }
    }
    for (_, path) in &tails {
        recognized.insert(path.clone());
    }
    let entries = match std::fs::read_dir(&checkpoints_dir) {
        Ok(entries) => entries,
        Err(_) => return CheckpointSampleEvidence::Invalid,
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => return CheckpointSampleEvidence::Invalid,
        };
        let path = entry.path();
        if !path.is_file() {
            // An unexpected directory/symlink inside `.checkpoints` may hold
            // recovery material we cannot validate; never delete it blindly.
            return CheckpointSampleEvidence::Invalid;
        }
        let Some(name) = path.file_name().and_then(OsStr::to_str) else {
            return CheckpointSampleEvidence::Invalid;
        };
        let lower = name.to_ascii_lowercase();
        if lower.contains(".tmp.")
            || lower.starts_with(".concat.")
            || lower == RECOVERY_MANIFEST_FILE
        {
            continue;
        }
        // A WAV/MP4 leftover whose name was not indexed by the scanner is
        // still recovery material. Never delete it based on "no inputs".
        if (lower.ends_with(".wav") || lower.ends_with(".mp4")) && !recognized.contains(&path) {
            return CheckpointSampleEvidence::Invalid;
        }
    }
    let manifest_has_records = manifest
        .as_ref()
        .is_some_and(|m| !m.chunk_samples.is_empty() || m.active_tail.is_some());
    if parts.is_empty() && tails.is_empty() {
        return if manifest_has_records {
            CheckpointSampleEvidence::Invalid
        } else {
            CheckpointSampleEvidence::NoInputs
        };
    }
    match validated_wav_sequence(&checkpoints_dir, &parts) {
        Ok(Some(plan)) => CheckpointSampleEvidence::Verified {
            samples: plan.total_samples,
            sample_rate: plan.sample_rate,
        },
        _ => CheckpointSampleEvidence::Invalid,
    }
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
    if metadata
        .get("history_commit_state")
        .and_then(|v| v.as_str())
        == Some("pending")
    {
        return Err(anyhow!(
            "Refusing checkpoint cleanup: history commit is still pending"
        ));
    }
    let checkpoint_state = verified_checkpoint_sample_evidence(meeting_folder);
    let text_only = metadata.get("audio_mode").and_then(|v| v.as_str()) == Some("text_only")
        || metadata.get("has_audio").and_then(|v| v.as_bool()) == Some(false);
    if text_only {
        // Text-only completion never requires or deletes audio artifacts.
        // Only an empty/temp-only checkpoint directory may be removed.
        return match checkpoint_state {
            CheckpointSampleEvidence::NoInputs => {
                if checkpoints_dir.exists() {
                    std::fs::remove_dir_all(&checkpoints_dir)?;
                }
                Ok(())
            }
            _ => Err(anyhow!(
                "Refusing checkpoint cleanup: text-only metadata has audio recovery inputs"
            )),
        };
    }
    if matches!(checkpoint_state, CheckpointSampleEvidence::Invalid) {
        return Err(anyhow!(
            "Refusing checkpoint cleanup: checkpoint WAV/tail inputs are incomplete, corrupt or conflict with metadata; all inputs preserved"
        ));
    }
    // Legacy `duration_seconds` (including old transcript-end estimates) is a
    // lower-bound hint only; a longer valid recording must not be rejected.
    let evidence = audio_duration_evidence_from_metadata_value(&metadata);
    let measured = validate_audio_file(&meeting_folder.join("audio.mp4"), None).await?;
    match checkpoint_state {
        CheckpointSampleEvidence::Verified {
            samples,
            sample_rate,
        } => {
            // Trusted metadata (when present) must agree with the WAV samples.
            evidence.validate_wav_samples(samples, sample_rate)?;
            // The finished audio must ALSO directly match the verified WAV
            // sample duration. Legacy metadata without audio_samples cannot
            // skip this cross-check (a 3s MP4 must not delete a 12s WAV).
            let sample_evidence = AudioDurationEvidence {
                trusted_samples: Some(samples),
                sample_rate: Some(sample_rate),
                lower_bound_seconds: evidence.lower_bound_seconds,
            };
            sample_evidence.validate_measured_seconds(measured)?;
        }
        CheckpointSampleEvidence::NoInputs => {
            evidence.validate_measured_seconds(measured)?;
        }
        CheckpointSampleEvidence::Invalid => {
            unreachable!("invalid checkpoints are handled before audio validation")
        }
    }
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
        || !recovery_files(&checkpoints_dir, ".recovery.wav").is_empty()
        || active_tail_snapshot_count(&checkpoints_dir) > 0)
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

    #[test]
    fn production_finalize_uses_duration_budget_and_test_override_stays_short() {
        let (_temp, production_folder) = folder("production dynamic finalize budget");
        let mut production = IncrementalAudioSaver::new(production_folder, 48000).unwrap();
        assert_eq!(production.effective_finalize_timeout(), FINALIZE_TIMEOUT);
        production.total_samples = (7006.5 * 48000.0) as u64;
        assert_eq!(
            production.effective_finalize_timeout(),
            finalize_timeout_for_duration(7006.5)
        );

        let (_temp, injected_folder) = folder("injected finalize budget");
        let injected = IncrementalAudioSaver::new_with_ffmpeg(
            injected_folder,
            48000,
            None,
            Duration::from_secs(1),
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(
            injected.effective_finalize_timeout(),
            Duration::from_secs(2)
        );
    }

    #[tokio::test]
    async fn production_recovery_budget_uses_metadata_then_wav_duration_fallback() {
        let (_temp, folder) = folder("dynamic recovery budget");
        std::fs::write(
            folder.join("metadata.json"),
            r#"{"duration_seconds":7006.5,"status":"recoverable"}"#,
        )
        .unwrap();
        assert_eq!(
            recovery_timeout(&folder, None),
            finalize_timeout_for_duration(7006.5)
        );
        assert_eq!(
            recovery_timeout(&folder, Some(7200.0)),
            finalize_timeout_for_duration(7200.0)
        );

        std::fs::remove_file(folder.join("metadata.json")).unwrap();
        let wav = folder.join(".checkpoints/audio_chunk_000.recovery.wav");
        write_wav_recovery(&wav, &vec![0.2; 48000], 48000)
            .await
            .unwrap();
        assert_eq!(
            checkpoint_wav_duration_seconds(&folder.join(".checkpoints")),
            Some(1.0)
        );
        assert_eq!(
            recovery_timeout(&folder, None),
            finalize_timeout_for_duration(1.0)
        );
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
                saver.ffmpeg = FfmpegSource::Explicit(None);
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
            &ResolvedFfmpeg::for_test_path(program.clone()),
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

    #[test]
    fn realtime_encoder_backoff_is_bounded_and_success_resets_circuit() {
        let (_temp, folder) = folder("realtime circuit state");
        let mut saver = IncrementalAudioSaver::new_with_ffmpeg(
            folder,
            48000,
            None,
            Duration::from_secs(1),
            Duration::from_secs(1),
        )
        .unwrap();

        saver.next_chunk_index = 1;
        saver.record_encode_failure("first injected failure".to_string());
        assert!(saver.realtime_encode_failed);
        assert_eq!(saver.realtime_encode_failures, 1);
        assert_eq!(saver.realtime_encode_retry_after, 3);

        saver.next_chunk_index = 3;
        saver.record_encode_failure("second injected failure".to_string());
        assert_eq!(saver.realtime_encode_failures, 2);
        assert_eq!(saver.realtime_encode_retry_after, 7);

        saver.next_chunk_index = 7;
        saver.record_encode_failure("third injected failure".to_string());
        assert_eq!(saver.realtime_encode_failures, 3);
        assert_eq!(saver.realtime_encode_retry_after, u32::MAX);

        saver.record_encode_result(Ok(Ok(())));
        assert!(!saver.realtime_encode_failed);
        assert_eq!(saver.realtime_encode_failures, 0);
        assert_eq!(saver.realtime_encode_retry_after, 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn checkpoint_encode_retries_after_cooldown_and_finalizes_from_preserved_wav() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let state = tempfile::tempdir().unwrap();
        let failure_marker = state.path().join("first-encode-failed");
        let script = fake_ffmpeg(&format!(
            "#!/bin/sh\ncase \"$*\" in\n  *audio_chunk_000.recovery.wav*)\n    if [ ! -f '{}' ]; then : > '{}'; exit 9; fi ;;\nesac\nexec '{}' \"$@\"\n",
            failure_marker.display(),
            failure_marker.display(),
            program.display()
        ));
        let (_temp, folder) = folder("checkpoint half-open retry");
        let mut saver = IncrementalAudioSaver::new_with_ffmpeg(
            folder.clone(),
            48000,
            Some(script.path().to_path_buf()),
            Duration::from_secs(10),
            Duration::from_secs(10),
        )
        .unwrap();
        saver.checkpoint_interval_samples = 4800;

        saver.add_chunk(chunk(0.1, 48000, 0)).await.unwrap();
        saver.reap_encode_task(true).await;
        assert!(saver.realtime_encode_failed);
        assert_eq!(saver.realtime_encode_retry_after, 3);
        assert!(folder
            .join(".checkpoints/audio_chunk_000.recovery.wav")
            .is_file());
        assert!(!folder.join(".checkpoints/audio_chunk_000.mp4").exists());

        // 只推进一个 durable checkpoint 仍在冷却，不启动第二个并发/紧密重试。
        saver.add_chunk(chunk(0.1, 48000, 1)).await.unwrap();
        assert!(saver.encode_task.is_none());
        assert!(!folder.join(".checkpoints/audio_chunk_001.mp4").exists());

        // 第二个新 WAV 落盘后进入半开；脚本已恢复，本次编码与验证应成功。
        saver.add_chunk(chunk(0.1, 48000, 2)).await.unwrap();
        assert!(saver.encode_task.is_some());
        saver.reap_encode_task(true).await;
        assert!(!saver.realtime_encode_failed);
        assert_eq!(saver.realtime_encode_failures, 0);
        assert!(folder.join(".checkpoints/audio_chunk_002.mp4").is_file());

        let output = saver.finalize().await.unwrap();
        assert!(output.is_file());
        assert!(saver.recovery_error.is_none());
        for index in 0..3 {
            assert!(folder
                .join(format!(".checkpoints/audio_chunk_{index:03}.recovery.wav"))
                .is_file());
        }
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
        saver.ffmpeg = FfmpegSource::Explicit(Some(ResolvedFfmpeg::for_test_path(program)));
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
            &ResolvedFfmpeg::for_test_path(program.clone()),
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
            &ResolvedFfmpeg::for_test_path(program.clone()),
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
            &ResolvedFfmpeg::for_test_path(program.clone()),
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

    #[tokio::test]
    async fn committed_chunk_and_matching_active_tail_recover_in_original_order() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("committed chunk plus active tail");
        let checkpoints = folder.join(".checkpoints");
        let wav = checkpoints.join("audio_chunk_000.recovery.wav");
        let tail_path = active_tail_path(&checkpoints, 96000);
        {
            let mut saver = IncrementalAudioSaver::new_with_ffmpeg(
                folder.clone(),
                48000,
                None,
                Duration::from_secs(10),
                Duration::from_secs(10),
            )
            .unwrap();
            saver.checkpoint_interval_samples = 96000;
            saver.realtime_encode_failed = true;
            saver.realtime_encode_failures = MAX_CONSECUTIVE_REALTIME_ENCODE_FAILURES;
            let mut first = chunk(2.0, 48000, 0);
            first.data.fill(0.1);
            saver.add_chunk(first).await.unwrap();
            let mut tail = chunk(1.0, 48000, 1);
            tail.data.fill(0.65);
            saver.add_chunk(tail).await.unwrap();
            assert_eq!(wav_info(&wav).unwrap().samples, 96000);
            assert_eq!(wav_info(&tail_path).unwrap().samples, 48000);
            // 不调用 finalize，直接 drop writer，模拟快照落盘后的进程强杀。
        }

        let status = recover_audio_from_checkpoints_with_expected(
            &folder,
            Some(program),
            Duration::from_secs(10),
            Some(3.0),
        )
        .await
        .unwrap();
        assert_eq!(status.status, "success", "{}", status.message);
        assert_eq!(status.chunk_count, 2);
        assert!((status.estimated_duration_seconds - 3.0).abs() < 0.2);
        let decoded = crate::audio::decoder::decode_audio_file(&folder.join("audio.mp4")).unwrap();
        assert!(decoded.samples.len() >= 144000);
        assert!((decoded.samples[12000] - 0.1).abs() < 0.12);
        assert!((decoded.samples[90000] - 0.1).abs() < 0.12);
        let late = decoded.samples[decoded.samples.len() - 12000];
        assert!((late - 0.65).abs() < 0.15, "尾部缺失或顺序错误: {late}");
        assert!(wav.is_file() && tail_path.is_file(), "恢复后仍须保留输入");
    }

    #[tokio::test]
    async fn active_tail_without_committed_chunks_recovers_short_crash() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("active tail only");
        let tail_path = active_tail_path(&folder.join(".checkpoints"), 0);
        write_wav_recovery(&tail_path, &vec![0.4f32; 24000], 48000)
            .await
            .unwrap();

        let status = recover_audio_from_checkpoints_with_expected(
            &folder,
            Some(program),
            Duration::from_secs(10),
            Some(0.5),
        )
        .await
        .unwrap();
        assert_eq!(status.status, "success", "{}", status.message);
        assert_eq!(status.chunk_count, 1);
        assert!((status.estimated_duration_seconds - 0.5).abs() < 0.2);
        assert!(folder.join("audio.mp4").is_file());
        assert!(tail_path.is_file());
    }

    #[tokio::test]
    async fn stale_active_tail_offset_is_ignored_and_never_duplicated() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("stale active tail");
        let checkpoints = folder.join(".checkpoints");
        let wav = checkpoints.join("audio_chunk_000.recovery.wav");
        let stale_tail = active_tail_path(&checkpoints, 0);
        write_wav_recovery(&wav, &vec![0.1f32; 48000], 48000)
            .await
            .unwrap();
        write_wav_recovery(&stale_tail, &vec![0.65f32; 48000], 48000)
            .await
            .unwrap();

        let mismatch = recover_audio_from_checkpoints_with_expected(
            &folder,
            Some(program.clone()),
            Duration::from_secs(10),
            Some(10.0),
        )
        .await
        .unwrap();
        assert_eq!(mismatch.status, "failed");
        assert!(!folder.join("audio.mp4").exists());
        assert!(wav.is_file() && stale_tail.is_file());

        let status = recover_audio_from_checkpoints_with_expected(
            &folder,
            Some(program),
            Duration::from_secs(10),
            Some(1.0),
        )
        .await
        .unwrap();
        assert_eq!(status.status, "success", "{}", status.message);
        assert!((status.estimated_duration_seconds - 1.0).abs() < 0.2);
        let decoded = crate::audio::decoder::decode_audio_file(&folder.join("audio.mp4")).unwrap();
        let late = decoded.samples[decoded.samples.len() - 12000];
        assert!((late - 0.1).abs() < 0.12, "旧尾部被重复拼接: {late}");
    }

    #[tokio::test]
    async fn normal_finalize_converts_active_tail_to_checkpoint_and_removes_snapshot() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("finalize active tail");
        let checkpoints = folder.join(".checkpoints");
        let mut saver = IncrementalAudioSaver::new_with_ffmpeg(
            folder.clone(),
            48000,
            Some(program.clone()),
            Duration::from_secs(10),
            Duration::from_secs(10),
        )
        .unwrap();
        saver.checkpoint_interval_samples = 10 * 48000;
        saver.realtime_encode_failed = true;
        saver.realtime_encode_failures = MAX_CONSECUTIVE_REALTIME_ENCODE_FAILURES;
        saver.add_chunk(chunk(1.0, 48000, 0)).await.unwrap();
        let tail_path = active_tail_path(&checkpoints, 0);
        assert_eq!(wav_info(&tail_path).unwrap().samples, 48000);
        saver.add_chunk(chunk(0.5, 48000, 1)).await.unwrap();

        let output = saver.finalize().await.unwrap();
        assert!(checkpoints.join("audio_chunk_000.recovery.wav").is_file());
        assert_eq!(active_tail_snapshot_count(&checkpoints), 0);
        assert!(!tail_path.exists());
        let measured =
            validate_audio_file_with(&program, &output, Some(1.5), Duration::from_secs(10))
                .await
                .unwrap();
        assert!((measured - 1.5).abs() < 0.2);
        let decoded = crate::audio::decoder::decode_audio_file(&output).unwrap();
        assert!(decoded.samples.len() >= 72000 && decoded.samples.len() < 96000);
    }

    #[tokio::test]
    async fn truncated_matching_active_tail_is_recoverable_not_completed() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("truncated active tail");
        let checkpoints = folder.join(".checkpoints");
        let wav = checkpoints.join("audio_chunk_000.recovery.wav");
        let tail_path = active_tail_path(&checkpoints, 48000);
        write_wav_recovery(&wav, &vec![0.1f32; 48000], 48000)
            .await
            .unwrap();
        write_wav_recovery(&tail_path, &vec![0.65f32; 24000], 48000)
            .await
            .unwrap();
        let mut bytes = std::fs::read(&tail_path).unwrap();
        bytes.truncate(bytes.len() - 100);
        std::fs::write(&tail_path, bytes).unwrap();
        let before = std::fs::read(&tail_path).unwrap();

        let status = recover_audio_from_checkpoints_with_expected(
            &folder,
            Some(program),
            Duration::from_secs(10),
            Some(1.5),
        )
        .await
        .unwrap();
        assert_eq!(status.status, "failed");
        assert!(
            status.message.contains("Active tail WAV"),
            "{}",
            status.message
        );
        assert!(!folder.join("audio.mp4").exists());
        assert_eq!(std::fs::read(&tail_path).unwrap(), before);
        assert!(wav.is_file());
    }

    #[tokio::test]
    async fn active_tail_cannot_be_ignored_by_mp4_fallback() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("active tail with mp4 fallback");
        let checkpoints = folder.join(".checkpoints");
        let wav = checkpoints.join("audio_chunk_000.recovery.wav");
        let mp4 = checkpoints.join("audio_chunk_000.mp4");
        let tail_path = active_tail_path(&checkpoints, 48000);
        write_wav_recovery(&wav, &vec![0.1f32; 48000], 48000)
            .await
            .unwrap();
        encode_wav_checkpoint(
            &ResolvedFfmpeg::for_test_path(program.clone()),
            &wav,
            &mp4,
            Some(1.0),
            Duration::from_secs(10),
            Duration::from_secs(10),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        std::fs::remove_file(wav).unwrap();
        std::fs::write(&tail_path, b"truncated active tail").unwrap();

        let budget = FinalizeBudget::new(Duration::from_secs(10), CancellationToken::new());
        let evidence = AudioDurationEvidence {
            lower_bound_seconds: Some(1.5),
            ..Default::default()
        };
        let resolved_program = ResolvedFfmpeg::for_test_path(program);
        let error = recover_checkpoint_audio(
            &folder,
            &resolved_program,
            &evidence,
            None,
            Some(&[1.0]),
            &budget,
        )
                .await
                .unwrap_err()
                .to_string();
        assert!(error.contains("Active tail continuity"), "{error}");
        assert!(!folder.join("audio.mp4").exists());
        assert!(mp4.is_file() && tail_path.is_file());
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
        saver.realtime_encode_failures = MAX_CONSECUTIVE_REALTIME_ENCODE_FAILURES;
        for index in 0..120u64 {
            saver.add_chunk(chunk(30.0, 48000, index)).await.unwrap();
        }
        assert_eq!(saver.next_chunk_index, 120);
        assert_eq!(saver.checkpoint_samples.len(), 120);

        // 单独挂一个真实可选 checkpoint encoder，确保正常 finalize 仍经历可选 join。
        saver.realtime_encode_failed = false;
        saver.realtime_encode_failures = 0;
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

    #[test]
    fn legacy_duration_is_lower_bound_only_and_trusted_samples_must_match() {
        let legacy = AudioDurationEvidence::from_metadata_value(&serde_json::json!({
            "duration_seconds": 10.0,
            "status": "recoverable"
        }));
        // 30s of continuous WAV with a 10s transcript-end estimate is valid.
        assert!(legacy.validate_wav_samples(30 * 48000, 48000).is_ok());
        assert!(legacy.validate_measured_seconds(30.0).is_ok());
        // Clearly shorter than the hint is still rejected (truncated input).
        assert!(legacy.validate_wav_samples(8 * 48000, 48000).is_err());
        assert!(legacy.validate_measured_seconds(5.0).is_err());

        let trusted = AudioDurationEvidence::from_metadata_value(&serde_json::json!({
            "audio_samples": 30 * 48000,
            "sample_rate": 48000,
            "duration_seconds": 10.0
        }));
        assert!(trusted.validate_wav_samples(30 * 48000, 48000).is_ok());
        assert!(trusted.validate_wav_samples(29 * 48000, 48000).is_err());
        assert!(trusted.validate_wav_samples(30 * 48000, 44100).is_err());
        assert!(trusted.validate_measured_seconds(30.02).is_ok());
        assert!(trusted.validate_measured_seconds(20.0).is_err());
        // audio_samples without a sample rate cannot be a trusted expectation.
        let incomplete = AudioDurationEvidence::from_metadata_value(&serde_json::json!({
            "audio_samples": 30 * 48000
        }));
        assert!(incomplete.trusted_samples.is_none());
    }

    #[tokio::test]
    async fn manifest_detects_missing_trailing_and_reordered_checkpoint_samples() {
        let (_temp, folder) = folder("manifest missing/reordered chunks");
        let checkpoints = folder.join(".checkpoints");
        write_wav_recovery(
            &checkpoints.join("audio_chunk_000.recovery.wav"),
            &vec![0.1; 48000],
            48000,
        )
        .await
        .unwrap();
        write_recovery_manifest(
            &checkpoints,
            &RecoveryManifest {
                version: RECOVERY_MANIFEST_VERSION,
                sample_rate: 48000,
                chunk_samples: vec![48000, 48000],
                active_tail: None,
            },
        )
        .unwrap();
        let parts = scan_checkpoint_parts(&checkpoints).unwrap();
        let error = validated_wav_sequence(&checkpoints, &parts)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("records 2 checkpoints but only 1"),
            "{error}"
        );

        // Now add a valid second chunk, but with a different sample count than
        // the manifest records: reordered/replaced chunk bytes are detected.
        write_wav_recovery(
            &checkpoints.join("audio_chunk_001.recovery.wav"),
            &vec![0.2; 96000],
            48000,
        )
        .await
        .unwrap();
        let parts = scan_checkpoint_parts(&checkpoints).unwrap();
        let error = validated_wav_sequence(&checkpoints, &parts)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(
                "Checkpoint 1 WAV has 96000 samples but the recovery manifest records 48000"
            ),
            "{error}"
        );

        write_recovery_manifest(
            &checkpoints,
            &RecoveryManifest {
                version: RECOVERY_MANIFEST_VERSION,
                sample_rate: 48000,
                chunk_samples: vec![48000, 96000],
                active_tail: None,
            },
        )
        .unwrap();
        let plan = validated_wav_sequence(&checkpoints, &parts)
            .unwrap()
            .expect("matching manifest must validate");
        assert_eq!(plan.total_samples, 144000);
        assert_eq!(plan.sample_rate, 48000);
        assert_eq!(plan.files.len(), 2);
    }

    #[tokio::test]
    async fn manifest_detects_truncated_or_missing_active_tail() {
        let (_temp, folder) = folder("manifest truncated tail");
        let checkpoints = folder.join(".checkpoints");
        write_wav_recovery(
            &checkpoints.join("audio_chunk_000.recovery.wav"),
            &vec![0.1; 48000],
            48000,
        )
        .await
        .unwrap();
        let tail = active_tail_path(&checkpoints, 48000);
        write_wav_recovery(&tail, &vec![0.3; 48000], 48000)
            .await
            .unwrap();
        write_recovery_manifest(
            &checkpoints,
            &RecoveryManifest {
                version: RECOVERY_MANIFEST_VERSION,
                sample_rate: 48000,
                chunk_samples: vec![48000],
                active_tail: Some(ActiveTailRecord {
                    base_sample: 48000,
                    samples: 48000,
                }),
            },
        )
        .unwrap();
        let parts = scan_checkpoint_parts(&checkpoints).unwrap();
        let plan = validated_wav_sequence(&checkpoints, &parts)
            .unwrap()
            .expect("matching tail must validate");
        assert_eq!(plan.total_samples, 96000);

        write_wav_recovery(&tail, &vec![0.3; 24000], 48000)
            .await
            .unwrap();
        let error = validated_wav_sequence(&checkpoints, &parts)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("shorter than the recovery manifest"),
            "{error}"
        );

        std::fs::remove_file(&tail).unwrap();
        let error = validated_wav_sequence(&checkpoints, &parts)
            .unwrap_err()
            .to_string();
        assert!(error.contains("snapshot is missing"), "{error}");
    }

    #[tokio::test]
    async fn saver_manifest_catches_missing_trailing_checkpoint_without_text_hint() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("writer manifest missing tail");
        {
            let mut saver = IncrementalAudioSaver::new_with_ffmpeg(
                folder.clone(),
                48000,
                Some(program.clone()),
                Duration::from_secs(10),
                Duration::from_secs(10),
            )
            .unwrap();
            saver.checkpoint_interval_samples = 48000;
            for id in 0..2 {
                saver.add_chunk(chunk(1.0, 48000, id)).await.unwrap();
                saver.reap_encode_task(true).await;
            }
            // Drop without finalize: simulates a crash. The manifest records
            // both 48000-sample checkpoints independently from any transcript.
        }
        let checkpoints = folder.join(".checkpoints");
        let manifest = read_recovery_manifest(&checkpoints)
            .unwrap()
            .expect("writer must persist the sample-count manifest");
        assert_eq!(manifest.chunk_samples, vec![48000, 48000]);
        std::fs::remove_file(checkpoints.join("audio_chunk_001.recovery.wav")).unwrap();
        std::fs::remove_file(checkpoints.join("audio_chunk_001.mp4")).unwrap();

        let status = recover_audio_from_checkpoints_with_expected(
            &folder,
            Some(program),
            Duration::from_secs(10),
            None,
        )
        .await
        .unwrap();
        assert_eq!(status.status, "failed", "{}", status.message);
        assert!(!folder.join("audio.mp4").exists());
        assert!(checkpoints.join("audio_chunk_000.recovery.wav").is_file());
    }

    #[tokio::test]
    async fn cleanup_accepts_long_audio_with_legacy_low_estimate_and_refuses_pending() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("cleanup legacy low estimate");
        let source = folder.join("cleanup-source.wav");
        write_wav_recovery(&source, &vec![0.2; 30 * 48000], 48000)
            .await
            .unwrap();
        let output = folder.join("audio.mp4");
        encode_wav_audio_with_cancellable(
            &program,
            &source,
            &output,
            Duration::from_secs(120),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        std::fs::write(
            folder.join("metadata.json"),
            r#"{"status":"completed","duration_seconds":10.0,"sample_rate":48000,"history_commit_state":"pending"}"#,
        )
        .unwrap();

        let pending = cleanup_checkpoints_after_validated_history(&folder)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            pending.contains("history commit is still pending"),
            "{pending}"
        );
        assert!(folder.join(".checkpoints").exists());

        // Legacy metadata: 10s was the old transcript-end estimate; the real
        // 30s output must not be rejected as "too long".
        std::fs::write(
            folder.join("metadata.json"),
            r#"{"status":"completed","duration_seconds":10.0,"sample_rate":48000}"#,
        )
        .unwrap();
        cleanup_checkpoints_after_validated_history(&folder)
            .await
            .expect("longer valid audio must satisfy a lower-bound-only legacy duration");
        assert!(!folder.join(".checkpoints").exists());
    }

    #[tokio::test]
    async fn trusted_metadata_sample_count_mismatch_is_rejected_not_tolerated() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("trusted sample mismatch");
        write_wav_recovery(
            &folder.join(".checkpoints/audio_chunk_000.recovery.wav"),
            &vec![0.2; 48000],
            48000,
        )
        .await
        .unwrap();
        std::fs::write(
            folder.join("metadata.json"),
            r#"{"status":"recoverable","duration_seconds":1.0,"sample_rate":48000,"audio_samples":100000}"#,
        )
        .unwrap();
        let status =
            recover_audio_from_checkpoints_with(&folder, Some(program), Duration::from_secs(10))
                .await
                .unwrap();
        assert_eq!(status.status, "failed");
        assert!(
            status.message.contains("trusted metadata"),
            "{}",
            status.message
        );
        assert!(!folder.join("audio.mp4").exists());
    }

    #[tokio::test]
    async fn checkpoint_sample_evidence_is_tri_state_not_collapsed_to_none() {
        let (_temp, folder) = folder("tri-state checkpoint evidence");
        let checkpoints = folder.join(".checkpoints");
        assert_eq!(
            verified_checkpoint_sample_evidence(&folder),
            CheckpointSampleEvidence::NoInputs
        );

        write_wav_recovery(
            &checkpoints.join("audio_chunk_000.recovery.wav"),
            &vec![0.1; 48000],
            48000,
        )
        .await
        .unwrap();
        assert_eq!(
            verified_checkpoint_sample_evidence(&folder),
            CheckpointSampleEvidence::Verified {
                samples: 48000,
                sample_rate: 48000
            }
        );

        // Missing index 1: must be Invalid, never NoInputs (which would let
        // cleanup delete the residual WAV).
        write_wav_recovery(
            &checkpoints.join("audio_chunk_002.recovery.wav"),
            &vec![0.2; 48000],
            48000,
        )
        .await
        .unwrap();
        assert_eq!(
            verified_checkpoint_sample_evidence(&folder),
            CheckpointSampleEvidence::Invalid
        );

        // Closing the gap makes the sequence valid again.
        write_wav_recovery(
            &checkpoints.join("audio_chunk_001.recovery.wav"),
            &vec![0.15; 48000],
            48000,
        )
        .await
        .unwrap();
        assert_eq!(
            verified_checkpoint_sample_evidence(&folder),
            CheckpointSampleEvidence::Verified {
                samples: 144000,
                sample_rate: 48000
            }
        );

        // A corrupt manifest also yields Invalid rather than falling back to
        // "no inputs".
        std::fs::write(
            checkpoints.join(RECOVERY_MANIFEST_FILE),
            b"{not valid manifest json",
        )
        .unwrap();
        assert_eq!(
            verified_checkpoint_sample_evidence(&folder),
            CheckpointSampleEvidence::Invalid
        );
    }

    #[tokio::test]
    async fn cleanup_refuses_invalid_checkpoint_inputs_and_preserves_them() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("cleanup invalid checkpoint inputs");
        let checkpoints = folder.join(".checkpoints");
        let wav0 = checkpoints.join("audio_chunk_000.recovery.wav");
        let wav2 = checkpoints.join("audio_chunk_002.recovery.wav");
        write_wav_recovery(&wav0, &vec![0.1; 48000], 48000)
            .await
            .unwrap();
        write_wav_recovery(&wav2, &vec![0.2; 48000], 48000)
            .await
            .unwrap();
        let source = folder.join("cleanup-invalid-source.wav");
        write_wav_recovery(&source, &vec![0.1; 48000], 48000)
            .await
            .unwrap();
        encode_wav_audio_with_cancellable(
            &program,
            &source,
            &folder.join("audio.mp4"),
            Duration::from_secs(120),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        std::fs::write(
            folder.join("metadata.json"),
            r#"{"status":"completed","duration_seconds":1.0,"sample_rate":48000,"audio_samples":48000,"history_commit_state":"committed"}"#,
        )
        .unwrap();
        let before0 = std::fs::read(&wav0).unwrap();
        let before2 = std::fs::read(&wav2).unwrap();

        let error = cleanup_checkpoints_after_validated_history(&folder)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("incomplete, corrupt or conflict"), "{error}");
        assert!(checkpoints.exists());
        assert_eq!(std::fs::read(&wav0).unwrap(), before0);
        assert_eq!(std::fs::read(&wav2).unwrap(), before2);
    }

    #[tokio::test]
    async fn cleanup_text_only_completion_never_requires_audio() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("text-only cleanup");
        std::fs::create_dir_all(folder.join(".checkpoints")).unwrap();
        std::fs::write(
            folder.join("metadata.json"),
            r#"{"status":"completed","audio_file":"","audio_mode":"text_only","has_audio":false,"history_commit_state":"committed"}"#,
        )
        .unwrap();
        assert!(!folder.join("audio.mp4").exists());
        cleanup_checkpoints_after_validated_history(&folder)
            .await
            .expect("text-only completion must not require audio validation");
        assert!(!folder.join(".checkpoints").exists());
    }

    #[tokio::test]
    async fn direct_cleanup_rejects_short_audio_conflicting_with_full_wav() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("cleanup direct duration conflict");
        let wav = folder.join(".checkpoints/audio_chunk_000.recovery.wav");
        write_wav_recovery(&wav, &vec![0.1; 12 * 48000], 48000)
            .await
            .unwrap();
        let short_source = folder.join("cleanup-short-source.wav");
        write_wav_recovery(&short_source, &vec![0.1; 3 * 48000], 48000)
            .await
            .unwrap();
        encode_wav_audio_with_cancellable(
            &program,
            &short_source,
            &folder.join("audio.mp4"),
            Duration::from_secs(120),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        // Legacy metadata without audio_samples: the direct WAV-vs-audio
        // sample cross-check must still reject cleanup.
        std::fs::write(
            folder.join("metadata.json"),
            r#"{"status":"completed","sample_rate":48000,"history_commit_state":"committed"}"#,
        )
        .unwrap();
        let before = std::fs::read(&wav).unwrap();
        let error = cleanup_checkpoints_after_validated_history(&folder)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("Audio duration mismatch"), "{error}");
        assert!(wav.exists());
        assert_eq!(std::fs::read(&wav).unwrap(), before);
    }

    #[tokio::test]
    async fn direct_cleanup_removes_wav_only_when_audio_matches_verified_samples() {
        let program = find_existing_ffmpeg_path().expect("测试需要本机 FFmpeg");
        let (_temp, folder) = folder("cleanup direct consistent");
        let wav = folder.join(".checkpoints/audio_chunk_000.recovery.wav");
        write_wav_recovery(&wav, &vec![0.1; 12 * 48000], 48000)
            .await
            .unwrap();
        let source = folder.join("cleanup-consistent-source.wav");
        write_wav_recovery(&source, &vec![0.1; 12 * 48000], 48000)
            .await
            .unwrap();
        encode_wav_audio_with_cancellable(
            &program,
            &source,
            &folder.join("audio.mp4"),
            Duration::from_secs(120),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        std::fs::write(
            folder.join("metadata.json"),
            r#"{"status":"completed","sample_rate":48000,"history_commit_state":"committed"}"#,
        )
        .unwrap();
        cleanup_checkpoints_after_validated_history(&folder)
            .await
            .expect("matching long MP4 and WAV may be cleaned");
        assert!(!wav.exists());
        assert!(!folder.join(".checkpoints").exists());
    }

    #[tokio::test]
    async fn direct_cleanup_retains_wav_when_audio_cannot_be_decoded() {
        let (_temp, folder) = folder("cleanup direct undecodable audio");
        let wav = folder.join(".checkpoints/audio_chunk_000.recovery.wav");
        write_wav_recovery(&wav, &vec![0.1; 48000], 48000)
            .await
            .unwrap();
        std::fs::write(folder.join("audio.mp4"), b"not a decodable mp4").unwrap();
        std::fs::write(
            folder.join("metadata.json"),
            r#"{"status":"completed","sample_rate":48000,"history_commit_state":"committed"}"#,
        )
        .unwrap();
        assert!(cleanup_checkpoints_after_validated_history(&folder)
            .await
            .is_err());
        assert!(wav.exists());
        assert!(folder.join("audio.mp4").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn finalize_concat_passes_bound_aac_mode_args() {
        use super::super::ffmpeg::AacEncoderMode;
        use std::os::unix::fs::PermissionsExt;

        for (mode, expected_fragment, forbidden_fragment) in [
            (
                AacEncoderMode::Default,
                "-c:a aac -b:a 96k",
                Some("-aac_rc"),
            ),
            (
                AacEncoderMode::NmrAbr,
                "-c:a aac -aac_coder nmr -aac_rc abr -b:a 96k",
                None,
            ),
        ] {
            let (_temp, folder) = folder("finalize bound aac mode");
            let argv_log = folder.join("concat_argv.log");
            let script_path = folder.join("mock_concat_ffmpeg.sh");
            std::fs::write(
                &script_path,
                format!(
                    "#!/bin/sh\ncase \"$*\" in\n  *\"-f null\"*)\n    printf 'out_time_us=1000000\\nprogress=end\\n'\n    exit 0\n    ;;\nesac\nprintf '%s\\n' \"$*\" >> '{}'\nfor arg in \"$@\"; do last=\"$arg\"; done\ndd if=/dev/zero of=\"$last\" bs=2048 count=1 2>/dev/null\nexit 0\n",
                    argv_log.display()
                ),
            )
            .unwrap();
            let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script_path, perms).unwrap();

            let mut saver = IncrementalAudioSaver::new_with_resolved_ffmpeg(
                folder.clone(),
                48000,
                Some(ResolvedFfmpeg::new(script_path, mode)),
                Duration::from_secs(5),
                Duration::from_secs(5),
            )
            .unwrap();
            // Keep WAV only so finalize executes `concat_and_encode_checkpoints` directly.
            saver.realtime_encode_failed = true;
            saver.realtime_encode_failures = MAX_CONSECUTIVE_REALTIME_ENCODE_FAILURES;
            saver.add_chunk(chunk(1.0, 48000, 0)).await.unwrap();
            let output = saver.finalize().await.unwrap();
            assert!(output.is_file());

            let logged = std::fs::read_to_string(&argv_log).unwrap();
            let lines = logged.lines().collect::<Vec<_>>();
            assert_eq!(lines.len(), 1, "unexpected invocations: {logged}");
            assert!(
                lines[0].contains(expected_fragment),
                "missing `{expected_fragment}` in `{}`",
                lines[0]
            );
            if let Some(forbidden) = forbidden_fragment {
                assert!(
                    !lines[0].contains(forbidden),
                    "unexpected `{forbidden}` in `{}`",
                    lines[0]
                );
            }
        }
    }
}
