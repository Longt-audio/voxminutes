// Retranscription module - allows re-processing stored audio with Sherpa-ONNX (SenseVoice)

mod checkpoint;
mod timeline;

use super::common::create_transcript_segments;
use super::constants::AUDIO_EXTENSIONS;
use crate::audio::audio_processing::audio_to_mono;
use crate::audio::decoder::{decode_audio_file, probe_audio_duration};
use crate::audio::transcription::provider::{
    PinnedRemoteConfig, TranscriptResult, TranscriptionError, TranscriptionProvider,
};
use crate::audio::vad::get_speech_chunks_with_config;
use crate::state::AppState;
use anyhow::{anyhow, Result};
use checkpoint::{
    account_fingerprint, audio_file_fingerprint, shard_input_fingerprint, shard_request_id,
    validate_checkpoint, CheckpointExpectation, CheckpointLoad, CheckpointStore, JobCheckpoint,
    JobFingerprint, ResumeBlockReason, ShardState,
};
use log::{debug, info, warn};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tauri::{AppHandle, Emitter, Manager, Runtime};
use timeline::{map_utterances, sort_entries, validate_entries, ChunkTimeline, TimePiece};
use uuid::Uuid;

/// Bump whenever the chunk slicing changes (boundaries, inserted gap, splitting)
/// so a persisted checkpoint produced by an older slicer is never reused.
pub(crate) const RETRANSCRIPTION_SLICING_VERSION: u32 = 2;
/// Schema marker written into new queue jobs: 0/absent = legacy job whose
/// billing state is unknown (cloud rows need explicit user confirmation).
pub(crate) const RETRANSCRIPTION_RESUME_VERSION: u32 = 1;
/// Folder (under app data, beside the queue JSON) for job checkpoints.
pub(crate) const CHECKPOINT_DIR_NAME: &str = "retranscription_checkpoints";

/// Global flag to track if retranscription is in progress
static RETRANSCRIPTION_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

/// Global flag to signal cancellation
static RETRANSCRIPTION_CANCELLED: AtomicBool = AtomicBool::new(false);

/// Which logical queue job owns the global cancellation flag. A late signal
/// for job A must never cancel job B that was promoted in the meantime.
static ACTIVE_RETRANSCRIPTION_JOB: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// 取消哨兵：取消路径统一用它。队列据此区分录音暂停与用户取消，
/// 并在最终 job 状态确定后发送对应终态事件。
pub const CANCELLED_SENTINEL: &str = "Retranscription cancelled";

fn cancelled_error() -> anyhow::Error {
    anyhow!(CANCELLED_SENTINEL)
}

pub(crate) fn is_cancelled_error(e: &anyhow::Error) -> bool {
    e.to_string().contains(CANCELLED_SENTINEL)
}

/// VAD uses its own error text for a cooperative stop. Preserve the queue's
/// cancellation sentinel so recording pauses and user cancellations are not
/// misclassified as failed transcription jobs.
fn map_vad_processing_error(error: impl std::fmt::Display, cancelled: bool) -> anyhow::Error {
    if cancelled {
        cancelled_error()
    } else {
        anyhow!("VAD processing failed: {}", error)
    }
}

/// 取消轮询 future：以 100ms 粒度等待全局取消标记置位。
/// 与 `tokio::select!` 搭配使用，可以在**长耗时的远程请求返回之前**把它中断掉。
///
/// 2026-09-20 日志排查：远程离线识别（qwen 文件转写实测 60~110s）期间，
/// 旧实现只在整块音频转写**结束之后**才检查取消标记，于是
/// ①「停止识别」按钮点了完全没反应（UI 一直停在「识别中 x%」）；
/// ② 任务继续占着 RETRANSCRIPTION_IN_PROGRESS，用户换模型重新识别只会被
///    「Retranscription already in progress」挡掉 → 看起来「所有离线远程模型都失败」；
/// ③ 等它终于跑完，又被完成后的取消检查丢掉结果（白等 100 秒）。
async fn wait_cancelled() {
    loop {
        if RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

struct RetranscriptionGuard;

impl RetranscriptionGuard {
    fn acquire() -> Result<Self, String> {
        if RETRANSCRIPTION_IN_PROGRESS
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err("Retranscription already in progress".to_string());
        }
        Ok(RetranscriptionGuard)
    }
}

impl Drop for RetranscriptionGuard {
    fn drop(&mut self) {
        RETRANSCRIPTION_IN_PROGRESS.store(false, Ordering::SeqCst);
    }
}

// Slightly shorter redemption time for offline retranscription so short
// leading speech (e.g. greetings, confirmations) is less likely to be
// swallowed by VAD, while still avoiding fragmenting normal sentences.
const VAD_REDEMPTION_TIME_MS: u32 = 1500;

/// Local SenseVoice path: more sensitive silero pass so quiet/short utterances
/// (e.g. greetings buried under applause) are not dropped from offline results.
/// Values tuned on real recordings via the vad_real_recording_threshold_sweep
/// test: the most sensitive (positive, negative) pair that still does not stick
/// in-speech through sustained applause, with a shorter redemption time.
const LOCAL_VAD_THRESHOLDS: (f32, f32) = (0.35, 0.25);
const LOCAL_VAD_REDEMPTION_TIME_MS: u32 = 800;

/// 耗时模型：(固定开销秒, RTF)。真实耗时 ≈ `固定开销 + RTF × 语音秒数`。
///
/// 2026-09-22 修「进度条走到一半突然结束」：远程识别的**固定开销**（建连、提交、
/// 轮询、模型加载）常常比识别本身还大 —— 实测 43.5s 语音的 MiMo 一共用了 7.5s，
/// 其中约 5s 是固定开销。旧模型只有 RTF，把 expected 估成 `43.5×0.06 = 2.6s`，
/// 于是心跳在 2.6s 就把条子爬到 95%，后面 5s 一直"卡"在高位，看起来像「到一半
/// 突然完成」。同时它也让转写阶段在总进度里的占比失真。
struct DurationModel {
    /// 与语音长度无关的固定开销（秒）
    fixed_secs: f64,
    /// 每秒钟语音的处理时间
    rtf: f64,
}

impl DurationModel {
    fn expected_secs(&self, speech_sec: f64) -> f64 {
        (self.fixed_secs + self.rtf * speech_sec).max(1.0)
    }
}

/// 远程离线（批量）模型的耗时模型。数值来自 2026-09-22 线上多轮实测。
fn remote_offline_model(model_id: &str) -> DurationModel {
    if model_id.contains("filetrans") {
        // qwen 异步文件转写：提交 + 3s 轮询，364s 音频实测 37.6s
        DurationModel {
            fixed_secs: 15.0,
            rtf: 0.06,
        }
    } else if model_id.contains("doubao") {
        // 豆包录音文件识别：364s 音频实测 33.5s（带语种提示）
        DurationModel {
            fixed_secs: 3.0,
            rtf: 0.09,
        }
    } else if model_id.contains("deepgram") {
        // Deepgram 批量：直连无跨境腿，364s 实测 10.6s
        DurationModel {
            fixed_secs: 1.5,
            rtf: 0.025,
        }
    } else if model_id.contains("mimo") {
        // MiMo 批量：43.5s 实测 7.5s（固定开销占比高），194s 实测 13s
        DurationModel {
            fixed_secs: 5.0,
            rtf: 0.05,
        }
    } else {
        // 未知远程模型：保守（宁可进度走得慢，也不要「看着卡死」）
        DurationModel {
            fixed_secs: 5.0,
            rtf: 0.3,
        }
    }
}

/// Test-only thread-local remote environment so integration tests can point
/// the real production pipeline at an isolated mock gateway without touching
/// engine globals / credentials / user config. Nothing here is compiled in
/// non-test builds; production wrappers below call the normal engine getters.
#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct TestRemoteEnv {
    pub license: String,
    pub endpoint: String,
    pub offline_model: String,
    pub enabled: bool,
}

#[cfg(test)]
thread_local! {
    static TEST_REMOTE_ENV: std::cell::RefCell<Option<TestRemoteEnv>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_test_remote_env(env: Option<TestRemoteEnv>) {
    TEST_REMOTE_ENV.with(|cell| {
        *cell.borrow_mut() = env;
    });
}

#[cfg(test)]
fn test_remote_env() -> Option<TestRemoteEnv> {
    TEST_REMOTE_ENV.with(|cell| cell.borrow().clone())
}

pub(crate) fn active_remote_snapshot() -> crate::audio::transcription::RemoteRequestConfigSnapshot {
    #[cfg(test)]
    if let Some(env) = test_remote_env() {
        let license = env.license;
        let endpoint = env.endpoint;
        let api_base = if endpoint.is_empty() {
            String::new()
        } else {
            format!("{}/v1", endpoint.trim_end_matches('/'))
        };
        let account = if license.is_empty() {
            String::new()
        } else {
            account_fingerprint(&license)
        };
        return crate::audio::transcription::RemoteRequestConfigSnapshot {
            endpoint,
            api_base,
            model: String::new(),
            offline_model: env.offline_model,
            asr_mode: String::new(),
            translate_model: String::new(),
            translate_rt_model: String::new(),
            summary_model: String::new(),
            tts_model: String::new(),
            license,
            account_fingerprint: account,
            remote_enabled: env.enabled,
            credential_conflict: false,
        };
    }
    crate::audio::transcription::snapshot_remote_request_config()
}

pub(crate) fn active_remote_license() -> String {
    active_remote_snapshot().license
}

pub(crate) fn active_remote_endpoint() -> String {
    active_remote_snapshot().endpoint
}

pub(crate) fn active_remote_offline_model() -> String {
    active_remote_snapshot().offline_model
}

pub(crate) fn active_remote_api_base() -> Option<String> {
    let snapshot = active_remote_snapshot();
    if snapshot.api_base.is_empty() {
        None
    } else {
        Some(snapshot.api_base)
    }
}

pub(crate) fn active_remote_enabled() -> bool {
    let snapshot = active_remote_snapshot();
    snapshot.remote_enabled && !snapshot.credential_conflict
}

/// Default duration model when no benchmark is available.
fn default_duration_model(
    model: Option<&str>,
    provider: Option<&str>,
    remote_snapshot: Option<&crate::audio::transcription::RemoteRequestConfigSnapshot>,
) -> DurationModel {
    let is_remote = provider == Some("remote")
        || model
            .map(|m| m.starts_with("qwen3-asr-remote"))
            .unwrap_or(false);
    if is_remote {
        // Use the SAME remote config snapshot as the request decision/binding.
        let offline = remote_snapshot
            .map(|s| s.offline_model.clone())
            .unwrap_or_default();
        return remote_offline_model(&offline);
    }
    if model.map(|m| m.starts_with("x-asr-")).unwrap_or(false) {
        DurationModel {
            fixed_secs: 0.3,
            rtf: 0.03,
        }
    } else {
        // Local Sherpa-ONNX SenseVoice
        DurationModel {
            fixed_secs: 0.5,
            rtf: 0.35,
        }
    }
}

/// Estimate fixed/overhead stage durations based on the total audio duration.
/// These coefficients are tuned from observed runs: decode + VAD together is
/// roughly 2-4% of the audio duration on typical meeting recordings.
fn estimate_stage_durations(duration_seconds: f64) -> (f64, f64, f64) {
    // 实测：解码 ≈0.006×时长 + 0.5s（364s→2.7s、53s→0.8s）；
    //       VAD   ≈0.005×时长 + 0.15s（364s→2.1s、53s→0.4s）。
    // save 从 5.0s 降到 0.3s —— **这是「进度条到一半突然结束」的主因**：保存阶段
    // 实际只要几十毫秒，却按 5s 预约了整条进度的一半以上（53s 音频那次 save 占比 57%），
    // 于是转写一结束条子立刻从 ~43% 跳到 100%。现在只留 0.3s 余量。
    let decode = duration_seconds * 0.006 + 0.5;
    let vad = duration_seconds * 0.005 + 0.15;
    let save = 0.3;
    (decode, vad, save)
}

/// Tracks dynamic progress and ETA for offline retranscription.
#[derive(Clone)]
struct ProgressEstimator {
    inner: std::sync::Arc<std::sync::Mutex<ProgressEstimatorInner>>,
}

struct ProgressEstimatorInner {
    start_time: Instant,
    decode_est: f64,
    vad_est: f64,
    save_est: f64,
    rtf: f64,
    /// 与语音长度无关的固定开销（秒），见 DurationModel
    fixed_overhead_secs: f64,
    total_speech_sec: f64,
    chunk_process_times: Vec<f64>,
    processed_speech_sec: f64,
}

impl ProgressEstimator {
    fn new(
        start_time: Instant,
        duration_seconds: f64,
        total_speech_sec: f64,
        rtf: f64,
        fixed_overhead_secs: f64,
    ) -> Self {
        let (decode_est, vad_est, save_est) = estimate_stage_durations(duration_seconds);
        Self {
            inner: std::sync::Arc::new(std::sync::Mutex::new(ProgressEstimatorInner {
                start_time,
                decode_est,
                vad_est,
                save_est,
                rtf,
                fixed_overhead_secs,
                total_speech_sec,
                chunk_process_times: Vec::new(),
                processed_speech_sec: 0.0,
            })),
        }
    }

    fn record_decode_done(&self, actual_sec: f64) {
        let mut inner = self.inner.lock().unwrap();
        inner.decode_est = actual_sec.max(0.1);
    }

    fn record_vad_done(&self, actual_sec: f64) {
        let mut inner = self.inner.lock().unwrap();
        inner.vad_est = actual_sec.max(0.1);
    }

    fn set_total_speech_sec(&self, total_speech_sec: f64) {
        let mut inner = self.inner.lock().unwrap();
        inner.total_speech_sec = total_speech_sec;
    }

    fn record_chunk(&self, speech_sec: f64, process_time: f64) {
        let mut inner = self.inner.lock().unwrap();
        inner
            .chunk_process_times
            .push(process_time / speech_sec.max(0.1));
        inner.processed_speech_sec += speech_sec;
    }

    fn progress_pct(&self, stage: &str, stage_fraction: f64) -> u32 {
        let inner = self.inner.lock().unwrap();
        let (d, v, t, s) = {
            let transcribe_est = inner.fixed_overhead_secs + inner.total_speech_sec * inner.rtf;
            let total = inner.decode_est + inner.vad_est + transcribe_est + inner.save_est;
            if total <= 0.0 {
                (0.05, 0.05, 0.85, 0.05)
            } else {
                let d = inner.decode_est / total;
                let v = inner.vad_est / total;
                let s = inner.save_est / total;
                let t = 1.0 - d - v - s;
                (d, v, t, s)
            }
        };
        let frac = match stage {
            "decoding" => stage_fraction.clamp(0.0, 1.0) * d,
            "vad" => d + stage_fraction.clamp(0.0, 1.0) * v,
            "transcribing" => {
                // 已完成的 chunk 占比 + 当前 chunk 的「进行中」估计（由心跳传入 0~1）。
                // 远程批量模型会把整段语音合成 1 个 chunk，processed_speech_sec 在
                // 调用返回前恒为 0 —— 只用已完成占比的话百分比会一直冻结在一个值上
                // （2026-09-20 用户实测「卡死在 8%」）。心跳按已用时间给一个双曲爬升的
                // 估计值填进来，保证条永远在动；chunk 真正完成后 processed 会接管，
                // 且 (done + in_flight) 恒不大于 1，进度不会回退。
                let done = if inner.total_speech_sec > 0.0 {
                    (inner.processed_speech_sec / inner.total_speech_sec).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let in_flight = stage_fraction.clamp(0.0, 1.0) * (1.0 - done);
                d + v + (done + in_flight).clamp(0.0, 1.0) * t
            }
            "saving" => d + v + t + stage_fraction.clamp(0.0, 1.0) * s,
            "complete" => 1.0,
            _ => 0.0,
        };
        (frac * 100.0).clamp(0.0, 100.0) as u32
    }

    fn estimated_remaining(&self, stage: &str, stage_fraction: f64) -> f64 {
        let inner = self.inner.lock().unwrap();
        match stage {
            "decoding" => {
                (1.0 - stage_fraction.clamp(0.0, 1.0)) * inner.decode_est
                    + inner.vad_est
                    + inner.total_speech_sec * inner.rtf
                    + inner.save_est
            }
            "vad" => {
                (1.0 - stage_fraction.clamp(0.0, 1.0)) * inner.vad_est
                    + inner.total_speech_sec * inner.rtf
                    + inner.save_est
            }
            "transcribing" => {
                let remaining_speech =
                    (inner.total_speech_sec - inner.processed_speech_sec).max(0.0);
                let eff_rtf = if inner.chunk_process_times.is_empty() {
                    inner.rtf
                } else {
                    let window = inner.chunk_process_times.len().min(5);
                    let sum: f64 = inner.chunk_process_times.iter().rev().take(window).sum();
                    sum / window as f64
                };
                let fixed_left = if inner.processed_speech_sec <= 0.0 {
                    inner.fixed_overhead_secs
                } else {
                    0.0
                };
                remaining_speech * eff_rtf + fixed_left + inner.save_est
            }
            "saving" => (1.0 - stage_fraction.clamp(0.0, 1.0)) * inner.save_est,
            "complete" => 0.0,
            _ => 0.0,
        }
    }

    fn elapsed_secs(&self) -> f64 {
        let inner = self.inner.lock().unwrap();
        inner.start_time.elapsed().as_secs_f64()
    }

    /// 该段语音的预计耗时（固定开销 + RTF×语音秒数）——心跳的爬升基准。
    fn expected_secs_for(&self, speech_sec: f64) -> f64 {
        let inner = self.inner.lock().unwrap();
        (inner.fixed_overhead_secs + inner.rtf * speech_sec).max(1.0)
    }
}

/// 转写单个 chunk 期间的心跳：每 400ms 按「已用时间」发一次进度。
///
/// 为什么需要：远程批量模型（豆包录音文件识别 / qwen 异步文件转写 / mimo 批量）
/// 会把整段语音合并成 **1 个 chunk**，`processed_speech_sec` 在整个远程调用返回前
/// 恒为 0 → 页面百分比只在 VAD 结束时算过一次就再也不动（2026-09-20 用户实测：
/// 「卡死在百分之八」，而实际后台正在正常等待云端结果，mimo 甚至只差 1.1 秒就出结果）。
///
/// 进度用双曲爬升 `elapsed / (elapsed + expected)`：无论估计准不准，条永远在动、
/// 也永远不会提前到 100%（expected = 该 chunk 语音时长 × 模型 RTF 提示值）。
/// 消息里带上「已等待 Ns」，用户能直接看到还在推进。
struct ProgressHeartbeat {
    stop: Arc<AtomicBool>,
}

impl ProgressHeartbeat {
    fn start<R: Runtime>(
        app: AppHandle<R>,
        meeting_id: String,
        estimator: ProgressEstimator,
        chunk_index: usize,
        chunks_count: usize,
        speech_sec: f64,
        label: &'static str,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_task = stop.clone();
        tauri::async_runtime::spawn(async move {
            let started = Instant::now();
            let expected = estimator.expected_secs_for(speech_sec);
            let mut tick = tokio::time::interval(std::time::Duration::from_millis(400));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                if stop_for_task.load(Ordering::SeqCst) {
                    break;
                }
                let elapsed = started.elapsed().as_secs_f64();
                // 进度曲线：到「预计耗时」时逼近 0.95，之后缓慢爬向 0.99。
                //
                // 为什么不用双曲 `elapsed/(elapsed+expected)`（2026-09-22 用户实测
                // 「进度条才走到一半就突然识别完成」）：该曲线在 elapsed == expected
                // 时只有 0.5，而真实耗时通常≈expected → 条子停在半路，chunk 一返回
                // 就由 50% 跳到 100%。改成线性逼近后，完成时刻的条子已在 ~95%，
                // 收尾只跳几个百分点。
                let x = elapsed / expected;
                let frac = if x <= 1.0 {
                    x * 0.95
                } else {
                    0.95 + 0.04 * (1.0 - (-(x - 1.0)).exp())
                };
                let message = format!(
                    "{}（第 {}/{} 段 · 已等待 {:.0}s）",
                    label,
                    chunk_index + 1,
                    chunks_count,
                    elapsed
                );
                emit_progress(
                    &app,
                    &meeting_id,
                    "transcribing",
                    frac,
                    &message,
                    &estimator,
                    Some(chunks_count),
                    Some(chunk_index),
                );
            }
        });
        Self { stop }
    }
}

impl Drop for ProgressHeartbeat {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetranscriptionProgress {
    pub meeting_id: String,
    pub stage: String,
    pub progress_percentage: u32,
    pub message: String,
    pub elapsed_seconds: Option<f64>,
    pub estimated_remaining_seconds: Option<f64>,
    pub chunks_total: Option<usize>,
    pub chunks_processed: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetranscriptionResult {
    pub meeting_id: String,
    pub segments_count: usize,
    pub duration_seconds: f64,
    pub language: Option<String>,
    pub elapsed_seconds: f64,
    /// 用户可见告警（上游内容风控部分拦截 / 档位降级 / 部分分片失败…）
    #[serde(default)]
    pub warnings: Vec<String>,
    /// True when at least one logical shard failed but usable text was kept.
    #[serde(default)]
    pub partial: bool,
    /// 0-based indices of the logical shards that failed.
    #[serde(default)]
    pub failed_chunks: Vec<usize>,
    /// Original-audio intervals whose shards are missing from this result.
    #[serde(default)]
    pub missing_ranges: Vec<MissingRange>,
    /// Path of the separately written partial result when an older complete
    /// offline draft was left untouched.
    #[serde(default)]
    pub partial_result_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetranscriptionError {
    pub meeting_id: String,
    pub error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetranscriptionPartial {
    pub meeting_id: String,
    pub chunk_index: usize,
    pub chunks_total: usize,
    pub text: String,
    pub start_ms: f64,
    pub end_ms: f64,
}

pub fn is_retranscription_in_progress() -> bool {
    RETRANSCRIPTION_IN_PROGRESS.load(Ordering::SeqCst)
}

/// Clear the previous attempt's cancellation state. The queue calls this while
/// holding its state lock, immediately before publishing a job as running.
/// `start_retranscription` deliberately does not reset these atomics: a user
/// cancellation between that publication and the future's first poll must survive.
pub(crate) fn prepare_retranscription() {
    RETRANSCRIPTION_CANCELLED.store(false, Ordering::SeqCst);
}

/// Publish the job that is about to run and clear the previous cancellation
/// flag. Called by the queue while holding its state lock, immediately before
/// the job is marked running.
pub(crate) fn prepare_retranscription_for_job(job_id: &str) {
    if let Ok(mut active) = ACTIVE_RETRANSCRIPTION_JOB.lock() {
        *active = Some(job_id.to_string());
    }
    RETRANSCRIPTION_CANCELLED.store(false, Ordering::SeqCst);
}

/// Cancel only the given logical job. If the queue already promoted the next
/// job, the scope no longer matches and the late signal is ignored.
pub(crate) fn cancel_retranscription_for_job(job_id: &str) {
    let active = ACTIVE_RETRANSCRIPTION_JOB
        .lock()
        .ok()
        .and_then(|active| active.clone());
    if active.as_deref() == Some(job_id) {
        RETRANSCRIPTION_CANCELLED.store(true, Ordering::SeqCst);
    } else {
        debug!(
            "忽略过期的取消信号: target_job={} active_scope_changed=true",
            job_id
        );
    }
}

pub fn cancel_retranscription() {
    RETRANSCRIPTION_CANCELLED.store(true, Ordering::SeqCst);
}

/// Interrupt the active ASR task so a new recording can use the engine. The
/// queue will restore its job to pending; do not emit the user-facing cancelled
/// event for this interruption. An explicit user cancel always takes precedence.
pub fn cancel_retranscription_for_recording() {
    RETRANSCRIPTION_CANCELLED.store(true, Ordering::SeqCst);
}

/// Context handed by the persistent queue: the job id (stable identity for
/// derived shard request ids), the checkpoint root, and the explicit
/// confirmation epoch.
#[derive(Debug, Clone)]
pub struct RetranscriptionRunContext {
    pub job_id: String,
    pub checkpoint_root: PathBuf,
    pub resume_epoch: u32,
    /// Whether a dispatch attempt existed BEFORE this queue claim. The queue
    /// always persists `job.attempt_started=true` at claim time for crash
    /// safety, but a brand-new/confirmed claim must still be allowed to create
    /// its first checkpoint. `prior_attempt_started` is the value captured
    /// before that claim write: true only after a previous claim/attempt.
    pub prior_attempt_started: bool,
    /// SHA-256 fingerprint of the remote license at enqueue time (never raw).
    pub account_binding: Option<String>,
    /// Pinned service identity at enqueue time (endpoint/provider/model/
    /// language/slicer version) for remote jobs.
    pub service_binding: Option<ServiceBinding>,
}

/// Non-secret service identity pinned at enqueue time. A change in any field
/// (or in the account fingerprint) stops the job before every send/retry; the
/// job is parked as awaiting_confirmation instead of submitting across
/// accounts/services.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServiceBinding {
    pub endpoint: String,
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub slicing_version: Option<u32>,
}

/// Missing original-audio interval of a partially failed retranscription.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MissingRange {
    pub start_ms: f64,
    pub end_ms: f64,
}

/// Error raised when an existing checkpoint cannot be safely reused. The
/// queue turns this into `status = awaiting_confirmation` + a machine
/// `pause_reason` code without sending any request.
#[derive(Debug)]
pub(crate) struct ResumeBlocked {
    pub reason: ResumeBlockReason,
    pub detail: String,
}

impl std::fmt::Display for ResumeBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Saved retranscription progress cannot be reused ({})",
            self.reason.code()
        )
    }
}

impl std::error::Error for ResumeBlocked {}

fn resume_blocked(reason: ResumeBlockReason, detail: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(ResumeBlocked {
        reason,
        detail: detail.into(),
    })
}

/// Stable machine code when `error` is a `ResumeBlocked`; None otherwise.
pub(crate) fn resume_block_reason(error: &anyhow::Error) -> Option<&'static str> {
    error
        .downcast_ref::<ResumeBlocked>()
        .map(|blocked| blocked.reason.code())
}

/// Content-free error category for logs. Never includes error text (which can
/// embed upstream response details); the user-facing message still does.
pub(crate) fn error_category(error: &anyhow::Error) -> &'static str {
    if is_cancelled_error(error) {
        "cancelled"
    } else if let Some(code) = resume_block_reason(error) {
        code
    } else {
        "transcription_failed"
    }
}

/// Pure age decision for a validated cloud checkpoint (tests inject `now`).
/// True only inside the conservative auto-resume window; invalid and
/// implausibly-future timestamps are false.
pub(crate) fn checkpoint_created_at_is_fresh(
    created_at: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    checkpoint::checkpoint_age_ok(created_at, now).is_ok()
}

/// Init-time pre-scheduling check for a pending new-format cloud job. Returns a
/// pause code when the job's checkpoint exists but must not auto-resume (stale
/// age, unreadable/bad timestamp, corrupt JSON). `None` means there is no
/// checkpoint yet (new attempt, safe to run with deterministic ids) or the
/// checkpoint age is fresh. Fingerprint/plan validation still happens at run
/// time before any shard result is reused.
pub(crate) fn checkpoint_auto_resume_block(
    root: &Path,
    job_id: &str,
    now: chrono::DateTime<chrono::Utc>,
    attempt_started: bool,
) -> Option<&'static str> {
    match CheckpointStore::new(root).load(job_id) {
        CheckpointLoad::Missing => {
            if attempt_started {
                // A persisted dispatch marker but no checkpoint: we cannot
                // prove which shards were already charged. Never auto-create
                // fresh ids; wait for explicit confirmation.
                Some(ResumeBlockReason::CheckpointMissing.code())
            } else {
                None
            }
        }
        CheckpointLoad::Corrupt(_) => Some(ResumeBlockReason::CheckpointCorrupt.code()),
        CheckpointLoad::Valid(checkpoint) => {
            checkpoint::checkpoint_age_ok(&checkpoint.created_at, now)
                .err()
                .map(|reason| reason.code())
        }
    }
}

/// One-way account fingerprint helper for the remote provider's pre-send
/// validation. Never exposes or stores the raw license.
pub(crate) fn remote_account_fingerprint(license: &str) -> String {
    account_fingerprint(license)
}

/// Currently-resolved effective language for a job request. Mirrors the
/// resolution performed at run time; used for the enqueue-time service binding
/// so a preference change between enqueue and send is detected.
pub(crate) fn resolved_language_for_request(language: Option<&str>) -> Option<String> {
    let provided = language.map(str::trim).filter(|l| !l.is_empty());
    match provided {
        Some(l) if l != "auto" => Some(l.to_string()),
        Some(_) => None,
        None => crate::get_language_preference_internal()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty() && l != "auto"),
    }
}

/// Effective model id for a remote offline job (placeholder -> persisted model).
fn effective_remote_model_for_binding(model: Option<&str>, snapshot_offline_model: &str) -> String {
    model
        .map(str::trim)
        .filter(|m| !m.is_empty() && !m.starts_with("qwen3-asr-remote"))
        .map(str::to_string)
        .unwrap_or_else(|| snapshot_offline_model.to_string())
}

/// True when a request targets the metered remote batch gateway.
pub(crate) fn is_remote_request(provider: Option<&str>, model: Option<&str>) -> bool {
    provider == Some("remote")
        || model
            .map(|m| m.starts_with("qwen3-asr-remote"))
            .unwrap_or(false)
}

/// Capture the non-secret account/service binding at enqueue time. Local jobs
/// get (None, None) and never touch credentials/config.
pub(crate) fn capture_job_bindings_for_request(
    language: Option<&str>,
    model: Option<&str>,
    provider: Option<&str>,
) -> (Option<String>, Option<ServiceBinding>) {
    if !is_remote_request(provider, model) {
        return (None, None);
    }
    let snapshot = active_remote_snapshot();
    let account = Some(snapshot.account_fingerprint.clone());
    let binding = ServiceBinding {
        endpoint: snapshot.endpoint.clone(),
        provider: "remote".to_string(),
        model: effective_remote_model_for_binding(model, &snapshot.offline_model),
        language: resolved_language_for_request(language),
        slicing_version: Some(RETRANSCRIPTION_SLICING_VERSION),
    };
    (account, Some(binding))
}

/// Validate the enqueue-time binding against the live environment. Called at
/// job start, before every shard send and before every automatic retry. Any
/// mismatch returns a ResumeBlockReason so the queue parks the job without a
/// network call. Missing bindings (older new-format jobs) are conservative too.
/// Pure binding comparison (tests inject the current account/service; the
/// production validation below reads them from the live environment). Any
/// mismatch parks the job before a send/retry.
fn binding_mismatch_reason(
    context: &RetranscriptionRunContext,
    current_account: &str,
    current_service: &ServiceBinding,
) -> Option<ResumeBlockReason> {
    let Some(stored_account) = context.account_binding.as_ref() else {
        return Some(ResumeBlockReason::AccountMismatch);
    };
    if stored_account != current_account {
        return Some(ResumeBlockReason::AccountMismatch);
    }
    let Some(stored_service) = context.service_binding.as_ref() else {
        return Some(ResumeBlockReason::ServiceMismatch);
    };
    if stored_service.endpoint != current_service.endpoint
        || stored_service.provider != current_service.provider
        || stored_service.model != current_service.model
    {
        return Some(ResumeBlockReason::ServiceMismatch);
    }
    if stored_service.language != current_service.language {
        return Some(ResumeBlockReason::LanguageMismatch);
    }
    if stored_service.slicing_version != current_service.slicing_version {
        return Some(ResumeBlockReason::SlicingVersionMismatch);
    }
    None
}

pub(crate) fn validate_remote_binding_now(
    context: &RetranscriptionRunContext,
    language: &Option<String>,
    model: Option<&str>,
    provider: Option<&str>,
) -> Result<(), ResumeBlockReason> {
    let snapshot = active_remote_snapshot();
    let current_account = snapshot.account_fingerprint.clone();
    let current_service = ServiceBinding {
        endpoint: snapshot.endpoint.clone(),
        provider: "remote".to_string(),
        model: effective_remote_model_for_binding(model, &snapshot.offline_model),
        language: language.clone(),
        slicing_version: Some(RETRANSCRIPTION_SLICING_VERSION),
    };
    let _ = provider;
    match binding_mismatch_reason(context, &current_account, &current_service) {
        Some(reason) => Err(reason),
        None => Ok(()),
    }
}

/// Checkpoint file job ids (for queue-owned terminal/orphan cleanup).
pub(crate) fn list_retranscription_checkpoint_ids(root: &Path) -> Vec<String> {
    CheckpointStore::new(root).list_job_ids()
}

/// Remove a recovery sidecar for a job the queue has retired (best effort at
/// this boundary; callers log/ignore failures).
pub(crate) fn remove_recovery_sidecar_for_job(root: &Path, job_id: &str) {
    let _ = remove_recovery_sidecar(root, job_id);
}

/// Queue-facing checkpoint helpers (the checkpoint module itself stays private
/// to retranscription).
pub(crate) fn remove_retranscription_checkpoint(root: &Path, job_id: &str) -> Result<(), String> {
    CheckpointStore::new(root).remove(job_id)
}

/// A partial job can only "retry failed shards only" when its checkpoint is
/// still readable. Missing/corrupt checkpoints surface a clear error instead
/// of silently resubmitting every shard.
pub(crate) fn require_readable_retranscription_checkpoint(
    root: &Path,
    job_id: &str,
) -> Result<(), String> {
    match CheckpointStore::new(root).load(job_id) {
        CheckpointLoad::Valid(checkpoint) => {
            if checkpoint.job_id == job_id {
                Ok(())
            } else {
                Err("checkpoint_corrupt: checkpoint belongs to another job".to_string())
            }
        }
        CheckpointLoad::Missing => Err(
            "checkpoint_missing: saved shard progress not found; start a new transcription"
                .to_string(),
        ),
        CheckpointLoad::Corrupt(detail) => Err(format!("checkpoint_corrupt: {detail}")),
    }
}

/// Start retranscription of a meeting's audio
pub async fn start_retranscription<R: Runtime>(
    app: AppHandle<R>,
    meeting_id: String,
    meeting_folder_path: String,
    language: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    estimated_rtf: Option<f64>,
    context: RetranscriptionRunContext,
) -> Result<RetranscriptionResult> {
    // Defense in depth for direct callers; the queue also gates promotion and
    // re-checks before dispatch. Never acquire the singleton ASR guard for an
    // isolated folder that staged background recovery is working on.
    if crate::audio::retranscription_queue::is_recording_isolated(
        &meeting_id,
        Some(&meeting_folder_path),
    ) {
        return Err(anyhow!(
            "recording_isolated: recording is isolated for recovery: {}",
            meeting_id
        ));
    }
    let _guard = RetranscriptionGuard::acquire().map_err(|e| anyhow!(e))?;

    // 任务会话（2026-09-22）：一次离线重识别 = 网关侧一个积分任务。
    // 本次重识别的所有 chunk 识别（以及随后对结果的逐句翻译）都带同一个
    // `x-vox-session` 头，用户中心显示为「一次离线识别：语音识别 X 积分 / 翻译 Y 积分」。
    // 见 src/task_session.rs。
    info!(
        "📊 离线重识别任务会话: {}",
        crate::task_session::start_retranscribe_session()
    );

    let result = run_retranscription(
        app.clone(),
        meeting_id.clone(),
        meeting_folder_path,
        language,
        model,
        provider,
        estimated_rtf,
        context,
    )
    .await;

    super::common::unload_engine_after_batch().await;

    // Terminal events are emitted by retranscription_queue only after it has
    // applied the final job state. Otherwise a late user cancellation could
    // produce complete/error followed by a contradictory cancelled queue state.
    result
}

pub(crate) fn find_audio_file(folder: &Path) -> Result<PathBuf> {
    // Folder-only isolation must also block folder-consuming callers that do
    // not pass a recording id or take an archive claim (e.g. merge source
    // validation calls this before any concat/DB/rename work). Never touch an
    // isolated folder that staged background recovery is currently rewriting.
    if crate::audio::retranscription_queue::is_recording_isolated(
        "",
        Some(&folder.to_string_lossy()),
    ) || std::fs::canonicalize(folder)
        .ok()
        .is_some_and(|canon| {
            crate::audio::retranscription_queue::is_recording_isolated(
                "",
                Some(&canon.to_string_lossy()),
            )
        })
    {
        return Err(anyhow!(
            "recording_isolated: recording folder is isolated for recovery: {}",
            folder.display()
        ));
    }
    let candidates = [
        "audio.mp4",
        "audio.m4a",
        "audio.wav",
        "audio.mp3",
        "audio.flac",
        "audio.ogg",
        "recording.mp4",
        "audio.mkv",
        "audio.webm",
        "audio.wma",
    ];

    for name in candidates {
        let path = folder.join(name);
        if path.exists() {
            return Ok(path);
        }
    }

    if let Ok(entries) = std::fs::read_dir(folder) {
        for entry in entries.flatten() {
            let path = entry.path();
            if let Some(ext) = path.extension() {
                let ext = ext.to_string_lossy().to_lowercase();
                if AUDIO_EXTENSIONS.contains(&ext.as_str()) {
                    return Ok(path);
                }
            }
        }
    }

    let checkpoints = folder.join(".checkpoints");
    let has_recovery_inputs = std::fs::read_dir(&checkpoints)
        .map(|entries| {
            entries.filter_map(|entry| entry.ok()).any(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with("audio_chunk_")
                    && (name.ends_with(".mp4") || name.ends_with(".recovery.wav"))
                    && !name.contains(".tmp.")
            })
        })
        .unwrap_or(false);
    if has_recovery_inputs {
        return Err(anyhow!(
            "Audio is recoverable but not completed; recover the preserved checkpoints before retranscription: {}",
            folder.display()
        ));
    }

    Err(anyhow!("No audio file found in: {}", folder.display()))
}

/// A logical shard plus its compressed→original timeline and identity.
#[derive(Clone)]
struct PreparedChunk {
    samples: Vec<f32>,
    timeline: ChunkTimeline,
}

impl PreparedChunk {
    /// Original-audio speech bounds (first piece start .. last piece end).
    fn bounds(&self) -> (f64, f64) {
        self.timeline.source_span()
    }

    fn speech_seconds(&self) -> f64 {
        self.samples.len() as f64 / 16000.0
    }
}

fn single_piece_chunk(
    samples: Vec<f32>,
    source_start_ms: f64,
    source_end_ms: f64,
) -> PreparedChunk {
    let timeline = ChunkTimeline::from_single(samples.len(), source_start_ms, source_end_ms);
    PreparedChunk { samples, timeline }
}

/// Builds one merged chunk while recording exactly where each original VAD
/// segment lives inside the compressed uploaded audio.
#[derive(Default)]
struct ChunkAccumulator {
    samples: Vec<f32>,
    pieces: Vec<TimePiece>,
}

impl ChunkAccumulator {
    fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    fn len(&self) -> usize {
        self.samples.len()
    }

    fn encoded_ms(&self) -> f64 {
        self.samples.len() as f64 * 1000.0 / timeline::ENCODED_SAMPLE_RATE
    }

    fn push_segment(&mut self, segment: &crate::audio::vad::SpeechSegment, gap_samples: usize) {
        if !self.samples.is_empty() {
            self.samples
                .extend(std::iter::repeat(0.0f32).take(gap_samples));
        }
        let encoded_start = self.encoded_ms();
        let encoded_end =
            encoded_start + segment.samples.len() as f64 * 1000.0 / timeline::ENCODED_SAMPLE_RATE;
        self.pieces.push(TimePiece::new(
            encoded_start,
            encoded_end,
            segment.start_timestamp_ms,
            segment.end_timestamp_ms,
        ));
        self.samples.extend_from_slice(&segment.samples);
    }

    fn finish(&mut self) -> Option<PreparedChunk> {
        if self.samples.is_empty() {
            self.pieces.clear();
            return None;
        }
        let samples = std::mem::take(&mut self.samples);
        let pieces = std::mem::take(&mut self.pieces);
        Some(PreparedChunk {
            samples,
            timeline: ChunkTimeline::new(pieces),
        })
    }
}

/// Effective model name that is actually sent to the provider (placeholder
/// frontend ids resolve to the persisted offline remote model). Persisted in
/// the checkpoint so a model change is detected before resuming.
fn effective_model_for_job(
    model: Option<&str>,
    is_remote: bool,
    is_xasr: bool,
    snapshot_offline_model: &str,
) -> String {
    let trimmed = model.map(str::trim).filter(|m| !m.is_empty());
    if is_remote {
        trimmed
            .filter(|m| !m.starts_with("qwen3-asr-remote"))
            .map(str::to_string)
            .unwrap_or_else(|| snapshot_offline_model.to_string())
    } else if is_xasr {
        trimmed.unwrap_or("x-asr-480ms").to_string()
    } else {
        trimmed.unwrap_or("sense-voice").to_string()
    }
}

/// What the transcription loop should do for one shard of a checked checkpoint.
#[derive(Debug)]
enum ShardAction<'a> {
    /// Already completed in a previous attempt: reuse its result, do not call
    /// the provider (no new upload / no new charge).
    Reuse(&'a TranscriptResult),
    /// Pending or failed: send it with this stable request id.
    Request(&'a str),
}

fn shard_action<'a>(checkpoint: &'a JobCheckpoint, index: usize) -> Option<ShardAction<'a>> {
    let shard = checkpoint.shards.get(index)?;
    match (shard.state, shard.result.as_ref()) {
        (ShardState::Completed, Some(result)) => Some(ShardAction::Reuse(result)),
        _ => Some(ShardAction::Request(shard.request_id.as_str())),
    }
}

/// Persist one shard's terminal state atomically. Any error must be surfaced:
/// silently continuing would let the next restart resubmit a paid shard (or
/// reuse a stale completed result).
fn persist_shard_checkpoint(
    store: &CheckpointStore,
    checkpoint: &mut JobCheckpoint,
    index: usize,
    state: ShardState,
    result: Option<TranscriptResult>,
    error: Option<String>,
) -> Result<(), String> {
    let now = chrono::Utc::now().to_rfc3339();
    let Some(shard) = checkpoint.shards.get_mut(index) else {
        return Err(format!("checkpoint has no shard {index}"));
    };
    shard.state = state;
    shard.result = result;
    shard.error = error;
    shard.updated_at = now.clone();
    checkpoint.updated_at = now;
    store.save(checkpoint)
}

/// Append one shard's transcript result using the explicit timeline mapping.
/// Utterances (including overlapping speakers) are never dropped or shifted
/// behind the previous sentence. A text-only result covers the real mapped
/// speech span instead of the old gap-inflated chunk end.
fn append_result_entries(
    entries: &mut Vec<super::common::TranscriptEntry>,
    chunk: &PreparedChunk,
    result: &TranscriptResult,
    source_audio_duration_ms: f64,
) {
    if !result.utterances.is_empty() {
        entries.extend(map_utterances(
            &chunk.timeline,
            &result.utterances,
            source_audio_duration_ms,
        ));
        return;
    }
    let text = result.text.trim();
    if text.is_empty() {
        return;
    }
    let (start_ms, end_ms) = chunk.bounds();
    let limit = source_audio_duration_ms.max(0.0);
    let start_ms = start_ms.clamp(0.0, limit);
    let end_ms = end_ms.clamp(start_ms, limit);
    entries.push(super::common::TranscriptEntry {
        text: text.to_string(),
        start_ms,
        end_ms,
        speaker: String::new(),
    });
}

/// Production checkpoint preflight + fresh-checkpoint creation. Used by
/// run_retranscription and by the queue->executor regression tests so they
/// exercise the real decision code:
///   - a brand-new/confirmed claim (prior_attempt_started=false) may create its
///     first checkpoint even though the persisted job.attempt_started is true;
///   - a previous attempt with no reusable checkpoint (prior=true) parks as
///     checkpoint_missing;
///   - epoch mismatch (confirmed fresh epoch) discards old shards;
///   - validated checkpoints are reused.
#[allow(clippy::too_many_arguments)]
fn prepare_checkpoint_for_attempt(
    checkpoint_store: &CheckpointStore,
    context: &RetranscriptionRunContext,
    expectation: &CheckpointExpectation<'_>,
    recording_id: &str,
    fingerprint: &JobFingerprint,
    input_fingerprints: &[String],
    request_ids: &[String],
    is_remote: bool,
) -> Result<JobCheckpoint, anyhow::Error> {
    let loaded_checkpoint = match checkpoint_store.load(&context.job_id) {
        CheckpointLoad::Missing => None,
        CheckpointLoad::Corrupt(detail) => {
            return Err(resume_blocked(ResumeBlockReason::CheckpointCorrupt, detail));
        }
        CheckpointLoad::Valid(checkpoint) => {
            if checkpoint.resume_epoch < context.resume_epoch {
                None
            } else if checkpoint.resume_epoch > context.resume_epoch {
                return Err(resume_blocked(
                    ResumeBlockReason::CheckpointCorrupt,
                    "checkpoint epoch is ahead of the job epoch",
                ));
            } else {
                validate_checkpoint(&checkpoint, expectation).map_err(|reason| {
                    resume_blocked(reason, "checkpoint fingerprint/plan mismatch")
                })?;
                Some(checkpoint)
            }
        }
    };
    if loaded_checkpoint.is_none() && is_remote && context.prior_attempt_started {
        return Err(resume_blocked(
            ResumeBlockReason::CheckpointMissing,
            "attempted cloud job has no usable checkpoint",
        ));
    }
    let checkpoint_now = chrono::Utc::now().to_rfc3339();
    match loaded_checkpoint {
        Some(checkpoint) => Ok(checkpoint),
        None => {
            let fresh = JobCheckpoint::new(
                &context.job_id,
                recording_id,
                context.resume_epoch,
                fingerprint.clone(),
                input_fingerprints,
                request_ids,
                &checkpoint_now,
            );
            checkpoint_store
                .save(&fresh)
                .map_err(|e| anyhow!("Failed to persist retranscription checkpoint: {}", e))?;
            Ok(fresh)
        }
    }
}

/// Validate that a result_expired checkpoint may be selectively reused for the
/// SAME job: identity/fingerprint/bindings/current audio bytes and request-id
/// derivation must all match. Accepts both the original epoch and the already
/// prepared (epoch+1, reused_from_epoch=Some(old)) state for idempotent confirm.
fn validate_expired_reuse_checkpoint(
    job: &crate::audio::retranscription_queue::RetranscriptionJob,
    checkpoint: &JobCheckpoint,
) -> Result<(), String> {
    if checkpoint.job_id != job.id || checkpoint.recording_id != job.recording_id {
        return Err("result_expired_checkpoint_identity".to_string());
    }
    if checkpoint.schema_version != checkpoint::CHECKPOINT_SCHEMA_VERSION {
        return Err("result_expired_checkpoint_version".to_string());
    }
    let Some(account) = job.account_binding.as_deref() else {
        return Err("result_expired_missing_account".to_string());
    };
    let Some(service) = job.service_binding.as_ref() else {
        return Err("result_expired_missing_service".to_string());
    };
    let fp = &checkpoint.fingerprint;
    if fp.account.as_deref() != Some(account)
        || fp.model != service.model
        || fp.provider != service.provider
        || fp.language != service.language
        || Some(fp.slicing_version) != service.slicing_version
    {
        return Err("result_expired_checkpoint_binding_mismatch".to_string());
    }
    if service.provider != "remote" {
        return Err("result_expired_not_remote".to_string());
    }
    let audio_path = find_audio_file(Path::new(&job.folder_path))
        .map_err(|_| "result_expired_audio_missing".to_string())?;
    let live_audio = audio_file_fingerprint(&audio_path)
        .map_err(|_| "result_expired_audio_fingerprint".to_string())?;
    if live_audio != fp.audio {
        return Err("result_expired_audio_changed".to_string());
    }
    if checkpoint.chunks_total == 0
        || checkpoint.chunks_total != checkpoint.shards.len()
        || checkpoint.shards.is_empty()
    {
        return Err("result_expired_checkpoint_shards".to_string());
    }
    let old_epoch = job.resume_epoch;
    let (effective_epoch, already_prepared) =
        if checkpoint.resume_epoch == old_epoch && checkpoint.reused_from_epoch.is_none() {
            (old_epoch, false)
        } else if checkpoint.resume_epoch == old_epoch.saturating_add(1)
            && checkpoint.reused_from_epoch == Some(old_epoch)
        {
            (checkpoint.resume_epoch, true)
        } else {
            return Err("result_expired_checkpoint_epoch".to_string());
        };
    for (index, shard) in checkpoint.shards.iter().enumerate() {
        if shard.index != index || shard.input_fingerprint.is_empty() {
            return Err("result_expired_checkpoint_shard_shape".to_string());
        }
        let old_formula = shard_request_id(&job.id, old_epoch, index, &shard.input_fingerprint);
        let new_formula =
            shard_request_id(&job.id, effective_epoch, index, &shard.input_fingerprint);
        let id_ok = if already_prepared {
            if shard.state == ShardState::Completed {
                shard.request_id == old_formula
            } else if shard.state == ShardState::Pending {
                shard.result.is_none() && shard.request_id == new_formula
            } else {
                false
            }
        } else {
            shard.request_id == old_formula
        };
        if !id_ok {
            return Err("result_expired_checkpoint_request_id".to_string());
        }
        if shard.state == ShardState::Completed && shard.result.is_none() {
            return Err("result_expired_checkpoint_missing_result".to_string());
        }
    }
    Ok(())
}

/// Return the confirmation scope for a parked result_expired job. Safe means
/// every completed local shard can be preserved with its original request id;
/// everything else requires an explicitly confirmed whole-job redo.
pub(crate) fn evaluate_result_expired_reuse_scope(
    job: &crate::audio::retranscription_queue::RetranscriptionJob,
    checkpoint_root: &Path,
) -> String {
    // A changed account/endpoint/model/language binding can never be stitched
    // onto the old checkpoint; only an explicit whole-job redo is allowed.
    let (current_account, current_service) = capture_job_bindings_for_request(
        job.language.as_deref(),
        job.model.as_deref(),
        job.provider.as_deref(),
    );
    if job.account_binding != current_account || job.service_binding != current_service {
        return "whole_job".to_string();
    }
    let store = CheckpointStore::new(checkpoint_root);
    let safe = match store.load(&job.id) {
        CheckpointLoad::Valid(cp) => validate_expired_reuse_checkpoint(job, &cp).is_ok(),
        _ => false,
    };
    if safe {
        "completed_shards".to_string()
    } else {
        "whole_job".to_string()
    }
}

/// Durably write the epoch+1 checkpoint for a safe result_expired confirmation.
/// Completed shards keep their original request ids/results; every incomplete
/// shard gets a NEW-epoch request id and Pending state. Atomic replace happens
/// before the queue snapshot; a repeated confirmation is idempotent (accepts
/// the already-prepared checkpoint without touching completed results).
pub(crate) fn prepare_selective_result_expired_checkpoint(
    job: &crate::audio::retranscription_queue::RetranscriptionJob,
    checkpoint_root: &Path,
) -> Result<(), String> {
    let store = CheckpointStore::new(checkpoint_root);
    let checkpoint = match store.load(&job.id) {
        CheckpointLoad::Valid(cp) => cp,
        CheckpointLoad::Missing => return Err("result_expired_checkpoint_missing".to_string()),
        CheckpointLoad::Corrupt(_) => return Err("result_expired_checkpoint_corrupt".to_string()),
    };
    validate_expired_reuse_checkpoint(job, &checkpoint)?;
    let old_epoch = job.resume_epoch;
    if checkpoint.resume_epoch == old_epoch.saturating_add(1) {
        return Ok(()); // already prepared by an earlier confirmation before queue persist failed
    }
    let new_epoch = old_epoch.saturating_add(1);
    let now = chrono::Utc::now().to_rfc3339();
    let mut next = checkpoint.clone();
    next.resume_epoch = new_epoch;
    next.reused_from_epoch = Some(old_epoch);
    next.created_at = now.clone();
    next.updated_at = now.clone();
    for shard in &mut next.shards {
        if shard.state == ShardState::Completed {
            // Preserve the original sent request id and verified local result.
            continue;
        }
        shard.state = ShardState::Pending;
        shard.result = None;
        shard.error = None;
        shard.request_id =
            shard_request_id(&job.id, new_epoch, shard.index, &shard.input_fingerprint);
        shard.updated_at = now.clone();
    }
    store
        .save(&next)
        .map_err(|e| format!("result_expired_checkpoint_save_failed: {e}"))
}

/// Test seam: invoke the EXACT production checkpoint preflight with a dummy
/// expectation. It is only meaningful for missing/fresh checkpoint tests
/// (valid checkpoints fail dummy validation). Used by the queue->executor
/// fresh-start/confirm loop regression.
#[cfg(test)]
pub(crate) fn review2_preflight(context: RetranscriptionRunContext) -> Result<()> {
    let store = CheckpointStore::new(&context.checkpoint_root);
    let fingerprint = JobFingerprint {
        account: context.account_binding.clone(),
        audio: "review2-audio".to_string(),
        model: "review2-model".to_string(),
        language: None,
        slicing_version: 1,
        provider: "remote".to_string(),
    };
    let inputs = vec!["review2-input".to_string()];
    let ids = vec!["review2-id".to_string()];
    let expectation = CheckpointExpectation {
        job_id: &context.job_id,
        recording_id: "review2-rec",
        fingerprint: &fingerprint,
        input_fingerprints: &inputs,
        request_ids: &ids,
    };
    prepare_checkpoint_for_attempt(
        &store,
        &context,
        &expectation,
        "review2-rec",
        &fingerprint,
        &inputs,
        &ids,
        true,
    )
    .map(|_| ())
}

/// Everything the production checkpointed shard loop needs (without VAD /
/// decode/UI orchestration). Used by run_retranscription and the queue->executor
/// integration harness so both execute the exact same loop.
struct ShardLoopContext<'a, R: Runtime> {
    app: &'a AppHandle<R>,
    meeting_id: &'a str,
    estimator: &'a ProgressEstimator,
    chunks: &'a [PreparedChunk],
    chunks_count: usize,
    source_audio_duration_ms: f64,
    is_remote: bool,
    context: &'a RetranscriptionRunContext,
    language: &'a Option<String>,
    model: Option<&'a str>,
    provider: Option<&'a str>,
    pinned_remote: Option<&'a PinnedRemoteConfig>,
    transcription_provider: &'a dyn TranscriptionProvider,
    checkpoint_store: &'a CheckpointStore,
    shard_request_ids: &'a [String],
}

#[allow(clippy::too_many_arguments)]
async fn transcribe_main_shards<R: Runtime>(
    loop_ctx: &ShardLoopContext<'_, R>,
    checkpoint: &mut JobCheckpoint,
    all_transcripts: &mut Vec<super::common::TranscriptEntry>,
    chunk_failures: &mut Vec<String>,
    user_warnings: &mut Vec<String>,
) -> Result<()> {
    let app = loop_ctx.app;
    let meeting_id = loop_ctx.meeting_id.to_string();
    let estimator = loop_ctx.estimator;
    let chunks = loop_ctx.chunks;
    let chunks_count = loop_ctx.chunks_count;
    let source_audio_duration_ms = loop_ctx.source_audio_duration_ms;
    let is_remote = loop_ctx.is_remote;
    let context = loop_ctx.context;
    let language = loop_ctx.language;
    let model = loop_ctx.model;
    let provider = loop_ctx.provider;
    let pinned_remote = loop_ctx.pinned_remote;
    let transcription_provider = loop_ctx.transcription_provider;
    let checkpoint_store = loop_ctx.checkpoint_store;
    let shard_request_ids = loop_ctx.shard_request_ids;
    for (i, chunk) in chunks.iter().enumerate() {
        if RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst) {
            return Err(cancelled_error());
        }

        let speech_sec = chunk.speech_seconds();
        let chunk_start = Instant::now();
        let (raw_start_ms, raw_end_ms) = chunk.bounds();
        let chunk_start_ms = raw_start_ms.clamp(0.0, source_audio_duration_ms);
        let chunk_end_ms = raw_end_ms.clamp(chunk_start_ms, source_audio_duration_ms);

        // Resume: a completed shard is never uploaded / charged again.
        if let Some(ShardAction::Reuse(cached)) = shard_action(checkpoint, i) {
            for warning in &cached.warnings {
                if !user_warnings.contains(warning) {
                    user_warnings.push(warning.clone());
                }
            }
            append_result_entries(all_transcripts, chunk, cached, source_audio_duration_ms);
            let trimmed = cached.text.trim();
            if !trimmed.is_empty() {
                emit_partial(
                    &app,
                    &meeting_id,
                    i,
                    chunks_count,
                    trimmed,
                    chunk_start_ms,
                    chunk_end_ms,
                );
            }
            debug!(
                "复用已完成分片 {}/{}（不重发、不重复计费）: chars={}",
                i + 1,
                chunks_count,
                cached.text.chars().count()
            );
            estimator.record_chunk(speech_sec, 0.0);
            emit_progress(
                &app,
                &meeting_id,
                "transcribing",
                0.0,
                &format!(
                    "转写中 {}/{} ({:.0}s 音频)...",
                    i + 1,
                    chunks_count,
                    speech_sec
                ),
                &estimator,
                Some(chunks_count),
                Some(i + 1),
            );
            continue;
        }

        // 用户点「停止识别」时立刻中断本段。远程批量识别（qwen 文件转写
        // 提交+轮询、豆包录音文件识别）单段可达 60~110s，必须能中途掐断。
        // 同时开心跳：远程调用期间 processed_speech_sec 恒为 0，没有心跳
        // 百分比就会一直冻结在 VAD 结束时的那个值（「卡死在 8%」）。
        if is_remote {
            validate_remote_binding_now(&context, &language, model.as_deref(), provider.as_deref())
                .map_err(|reason| {
                    resume_blocked(reason, "account/service binding changed before shard send")
                })?;
        }
        let heartbeat = ProgressHeartbeat::start(
            app.clone(),
            meeting_id.clone(),
            estimator.clone(),
            i,
            chunks_count,
            speech_sec,
            if is_remote {
                "云端识别中"
            } else {
                "本地识别中"
            },
        );
        let request_id = shard_request_ids[i].as_str();
        let transcribe_result = tokio::select! {
            r = transcription_provider.transcribe_pinned(
                chunk.samples.clone(),
                language.clone(),
                Some(request_id),
                pinned_remote,
            ) => r,
            _ = wait_cancelled() => {
                info!("重识别已被用户取消（第 {}/{} 段，已等待 {:.1}s）",
                    i + 1, chunks_count, chunk_start.elapsed().as_secs_f64());
                return Err(cancelled_error());
            }
            // 等待期心跳（2026-09-25）：远程批量单段可达 60~110s，提交后到响应之间
            // 此前没有任何日志（70s 真空），无法区分「卡在上传」还是「卡在上游轮询」。
            // reqwest 的 send() 无法拆分上传/等响应两段，这里一条覆盖全程。
            // 该分支永不返回，只负责打日志；不影响请求与取消语义。
            _ = async {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                    if is_remote {
                        info!(
                            "离线识别 chunk {}/{} 已提交，等待上游响应（已等待 {:.0}s）",
                            i + 1,
                            chunks_count,
                            chunk_start.elapsed().as_secs_f64()
                        );
                    }
                }
            } => unreachable!("等待期心跳循环不会返回"),
        };
        drop(heartbeat);

        // ── 失败自动重试一次（2026-09-30 用户要求；P0-2 收紧）──────────────
        // 只对可重试类别（网络/超时/429/5xx）自动重试一次，且 MUST 复用同一个
        // x-vox-request-id（同一逻辑分片）：已结算的请求由网关重放、不重复扣费。
        // 401/403 鉴权失败、402 余额不足、400/409/413 等终态错误不重试。
        let transcribe_result = match transcribe_result {
            Ok(r) => Ok(r),
            Err(first_err) => {
                let retryable = !first_err.to_string().contains("取消")
                    && match &first_err {
                        // Remote configuration problems use EngineFailed as well;
                        // never auto-retry those for the metered cloud provider.
                        TranscriptionError::EngineFailed(_) if is_remote => false,
                        other => other.retryable(),
                    };
                if !retryable {
                    warn!(
                        "离线识别第 {}/{} 段失败，不自动重试: category={} status={:?}",
                        i + 1,
                        chunks_count,
                        first_err.error_category(),
                        first_err.remote_status()
                    );
                    Err(first_err)
                } else {
                    warn!(
                            "⚠️ 离线识别第 {}/{} 段失败，2 秒后自动重试一次（复用同一请求编号）: category={} status={:?}",
                            i + 1,
                            chunks_count,
                            first_err.error_category(),
                            first_err.remote_status()
                        );
                    tokio::select! {
                        _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {}
                        _ = wait_cancelled() => {
                            info!("重识别已被用户取消（第 {}/{} 段重试等待期间）", i + 1, chunks_count);
                            return Err(cancelled_error());
                        }
                    }
                    if is_remote {
                        validate_remote_binding_now(
                            &context,
                            &language,
                            model.as_deref(),
                            provider.as_deref(),
                        )
                        .map_err(|reason| {
                            resume_blocked(
                                reason,
                                "account/service binding changed before automatic retry",
                            )
                        })?;
                    }
                    let retry = tokio::select! {
                        r = transcription_provider.transcribe_pinned(
                            chunk.samples.clone(),
                            language.clone(),
                            Some(request_id),
                            pinned_remote,
                        ) => r,
                        _ = wait_cancelled() => {
                            info!("重识别已被用户取消（第 {}/{} 段重试期间）", i + 1, chunks_count);
                            return Err(cancelled_error());
                        }
                    };
                    match &retry {
                        Ok(_) => info!("✅ 离线识别第 {}/{} 段重试成功", i + 1, chunks_count),
                        Err(e) => warn!(
                            "❌ 离线识别第 {}/{} 段重试仍失败: category={} status={:?}",
                            i + 1,
                            chunks_count,
                            e.error_category(),
                            e.remote_status()
                        ),
                    }
                    retry
                }
            }
        };

        // Gateway 24h idempotency record expired (409): never auto-retry
        // this request id / create a new one silently. Park for explicit
        // confirmation (result_expired); a confirmed new epoch uses new ids.
        if let Err(err) = &transcribe_result {
            if err.is_idempotency_result_expired() {
                return Err(resume_blocked(
                    ResumeBlockReason::ResultExpired,
                    "gateway idempotency result expired (explicit confirmation required)",
                ));
            }
        }
        // A provider detected the account/service changed between our last
        // validation and the actual send: park the job (awaiting_confirmation)
        // instead of counting the shard as failed or resubmitting.
        if let Err(TranscriptionError::RemoteBindingChanged(code)) = &transcribe_result {
            if let Some(reason) = ResumeBlockReason::from_code(code) {
                return Err(resume_blocked(
                    reason,
                    "account/service binding changed before remote send",
                ));
            }
        }

        match transcribe_result {
            Ok(result) => {
                for w in &result.warnings {
                    if !user_warnings.contains(w) {
                        user_warnings.push(w.clone());
                    }
                }
                let trimmed = result.text.trim().to_string();
                if !trimmed.is_empty() {
                    // Only length/utterance-count, never transcript content
                    // (logs can be exported by feedback).
                    debug!(
                        "Chunk {}/{} ({:.0}s): chars={} utterances={}",
                        i + 1,
                        chunks_count,
                        speech_sec,
                        trimmed.chars().count(),
                        result.utterances.len()
                    );
                    emit_partial(
                        &app,
                        &meeting_id,
                        i,
                        chunks_count,
                        &trimmed,
                        chunk_start_ms,
                        chunk_end_ms,
                    );
                }
                // Utterances are mapped through the explicit compressed→
                // original timeline; text-only chunks use the real source
                // span instead of the old gap-inflated end.
                append_result_entries(all_transcripts, chunk, &result, source_audio_duration_ms);
                persist_shard_checkpoint(
                    checkpoint_store,
                    checkpoint,
                    i,
                    ShardState::Completed,
                    Some(result),
                    None,
                )
                .map_err(|e| anyhow!("Failed to persist retranscription checkpoint: {}", e))?;
            }
            Err(e) => {
                warn!(
                    "Transcription failed on chunk {}/{}: category={} status={:?}",
                    i + 1,
                    chunks_count,
                    e.error_category(),
                    e.remote_status()
                );
                chunk_failures.push(format!("第 {}/{} 段: {}", i + 1, chunks_count, e));
                persist_shard_checkpoint(
                    checkpoint_store,
                    checkpoint,
                    i,
                    ShardState::Failed,
                    None,
                    Some(e.error_category().to_string()),
                )
                .map_err(|e| anyhow!("Failed to persist retranscription checkpoint: {}", e))?;
            }
        }
        let chunk_time = chunk_start.elapsed().as_secs_f64();
        estimator.record_chunk(speech_sec, chunk_time);
        emit_progress(
            &app,
            &meeting_id,
            "transcribing",
            0.0,
            &format!(
                "转写中 {}/{} ({:.0}s 音频)...",
                i + 1,
                chunks_count,
                speech_sec
            ),
            &estimator,
            Some(chunks_count),
            Some(i + 1),
        );
    }

    Ok(())
}

async fn run_retranscription<R: Runtime>(
    app: AppHandle<R>,
    meeting_id: String,
    meeting_folder_path: String,
    language: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    estimated_rtf: Option<f64>,
    context: RetranscriptionRunContext,
) -> Result<RetranscriptionResult> {
    // Cancellation can be requested after the queue publishes running but
    // before this future is first polled. Honor it before probing or decoding.
    if RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst) {
        return Err(cancelled_error());
    }
    let start_time = Instant::now();
    // 语言语义（2026-09-22 随「按模型过滤的识别语言选择」明确）：
    //   · 前端**明确传了值** → 一律以它为准：具体语言码照用，'auto' 表示「明确不要语言提示」，
    //     **不再回落全局偏好**——否则「先录了中文（全局偏好=zh），再去离线重识别一段英文」
    //     会把 zh 当作英文录音的语言提示，比不传还糟。
    //   · 完全没传（旧客户端 / 导入等路径）→ 沿用用户的语言偏好（中文/English/自动），
    //     因为云端离线模型「已知语种」比「自动检测」明显更快也更稳（豆包实测
    //     说话人分离+指定语种 6.2~6.5s，而开 enable_auto_lang 的档位经常卡住）。
    let language = {
        let provided = language.as_deref().map(str::trim).filter(|l| !l.is_empty());
        let resolved = match provided {
            Some(l) => {
                if l == "auto" {
                    None
                } else {
                    Some(l.to_string())
                }
            }
            None => crate::get_language_preference_internal()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty() && l != "auto"),
        };
        if resolved.is_some() {
            info!("Retranscription language hint: {:?}", resolved);
        }
        resolved
    };
    // 记录本次离线识别实际使用的模型（metadata.json / 历史页展示用）——在 model 被移动前算好
    // Take ONE consistent remote config snapshot for this run's early
    // validation + pinned request config + model/duration decisions. Never read
    // endpoint/license/model via separate getters (they could span versions).
    let is_remote = provider.as_deref() == Some("remote")
        || model
            .as_deref()
            .map(|m| m.starts_with("qwen3-asr-remote"))
            .unwrap_or(false);
    let remote_snapshot = if is_remote {
        Some(active_remote_snapshot())
    } else {
        None
    };
    let model_used_for_metadata = model
        .as_deref()
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty() && !m.starts_with("qwen3-asr-remote"))
        .unwrap_or_else(|| {
            remote_snapshot
                .as_ref()
                .map(|s| s.offline_model.clone())
                .unwrap_or_default()
        });
    let folder_path = PathBuf::from(&meeting_folder_path);
    let audio_path = find_audio_file(&folder_path)?;

    info!("Starting retranscription for meeting {}", meeting_id);

    let is_xasr = model
        .as_deref()
        .map(|m| m.starts_with("x-asr-"))
        .unwrap_or(false);
    if let Some(snapshot) = remote_snapshot.as_ref() {
        if !snapshot.remote_enabled || snapshot.credential_conflict {
            return Err(anyhow!(
                "远程识别服务已关闭（用户中心 → 远程服务），请改用本地模型后重试。"
            ));
        }
        if snapshot.endpoint.is_empty() {
            return Err(anyhow!(
                "Remote ASR endpoint not configured. Please set the remote ASR URL in Settings."
            ));
        }
        info!(
            "Using remote ASR for retranscription: {}",
            snapshot.endpoint
        );
        if snapshot.license.is_empty() {
            return Err(anyhow!(
                "远程服务未配置（缺少授权码）。请在设置中重新填写远程服务授权码。"
            ));
        }
    }

    // P0-2 account/service binding: validate at job start, before decoding and
    // any network access. The request uses this pinned in-memory snapshot, never
    // a later re-read of the global config. The raw license is never persisted.
    let pinned_remote = if let Some(snapshot) = remote_snapshot.as_ref() {
        let current_service = ServiceBinding {
            endpoint: snapshot.endpoint.clone(),
            provider: "remote".to_string(),
            model: effective_remote_model_for_binding(model.as_deref(), &snapshot.offline_model),
            language: language.clone(),
            slicing_version: Some(RETRANSCRIPTION_SLICING_VERSION),
        };
        if let Some(reason) =
            binding_mismatch_reason(&context, &snapshot.account_fingerprint, &current_service)
        {
            return Err(resume_blocked(
                reason,
                "account/service binding changed before job start",
            ));
        }
        if snapshot.api_base.is_empty() {
            return Err(anyhow!("Remote ASR endpoint not configured"));
        }
        Some(crate::audio::transcription::provider::PinnedRemoteConfig {
            api_base: snapshot.api_base.trim_end_matches('/').to_string(),
            account_fingerprint: snapshot.account_fingerprint.clone(),
            license: snapshot.license.clone(),
        })
    } else {
        None
    };

    let dur_model = default_duration_model(
        model.as_deref(),
        provider.as_deref(),
        remote_snapshot.as_ref(),
    );
    // 前端可传 estimated_rtf 覆盖斜率（历史行为），固定开销仍用模型内置值
    let rtf = estimated_rtf.unwrap_or(dur_model.rtf);
    info!(
        "Retranscription duration model: fixed={:.1}s rtf={:.3}",
        dur_model.fixed_secs, rtf
    );

    // Probe audio duration from metadata before full decode so we can show a
    // realistic ETA from the very first progress event.
    let duration_seconds = probe_audio_duration(&audio_path).unwrap_or_else(|e| {
        warn!("Failed to probe audio duration: {}, using 0", e);
        0.0
    });
    info!("Probed audio duration: {:.2}s", duration_seconds);

    // Create estimator with the probed duration; speech estimate is 80% of total.
    let estimator = ProgressEstimator::new(
        start_time,
        duration_seconds,
        duration_seconds * 0.8,
        rtf,
        dur_model.fixed_secs,
    );
    emit_progress(
        &app,
        &meeting_id,
        "decoding",
        0.0,
        "解码音频文件...",
        &estimator,
        None,
        None,
    );

    if RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst) {
        return Err(cancelled_error());
    }

    let path_for_decode = audio_path.clone();
    let decoded = tokio::task::spawn_blocking(move || decode_audio_file(&path_for_decode))
        .await
        .map_err(|e| anyhow!("Decode task panicked: {}", e))??;

    info!(
        "Decoded audio: {:.2}s, {}Hz, {} channels",
        decoded.duration_seconds, decoded.sample_rate, decoded.channels
    );
    let decoded_duration_seconds = decoded.duration_seconds;

    if RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst) {
        return Err(cancelled_error());
    }

    // Convert to mono + normalize, but skip resampling — VAD will handle it internally
    let vad_sample_rate = decoded.sample_rate;
    let audio_samples = tokio::task::spawn_blocking(move || {
        let mono = if decoded.channels > 1 {
            audio_to_mono(&decoded.samples, decoded.channels)
        } else {
            decoded.samples
        };
        let max_abs = mono
            .iter()
            .filter(|s| s.is_finite())
            .map(|s| s.abs())
            .fold(0.0f32, f32::max);
        let mut mono = if max_abs > 1.0 {
            let scale = 1.0 / max_abs;
            mono.into_iter().map(|s| s * scale).collect()
        } else {
            mono
        };
        for s in &mut mono {
            if !s.is_finite() {
                *s = 0.0;
            } else {
                *s = s.clamp(-1.0, 1.0);
            }
        }
        mono
    })
    .await
    .map_err(|e| anyhow!("Mono conversion panicked: {}", e))?;
    info!(
        "Preprocessed audio: {}Hz, {} samples ({:.1}s)",
        vad_sample_rate,
        audio_samples.len(),
        audio_samples.len() as f64 / vad_sample_rate as f64
    );
    // Authoritative upper bound for mapped utterance timestamps. The probe can
    // be slightly off for odd containers, so keep the largest trustworthy
    // duration (probe, container metadata, actual decoded sample count).
    let actual_duration_seconds = audio_samples.len() as f64 / vad_sample_rate.max(1) as f64;
    let source_audio_duration_ms = duration_seconds
        .max(decoded_duration_seconds)
        .max(actual_duration_seconds)
        * 1000.0;

    // Record actual decode + preprocessing time and advance to VAD stage.
    let decode_actual_sec = start_time.elapsed().as_secs_f64();
    estimator.record_decode_done(decode_actual_sec);
    emit_progress(
        &app,
        &meeting_id,
        "decoding",
        1.0,
        "预处理完成",
        &estimator,
        None,
        None,
    );

    emit_progress(
        &app,
        &meeting_id,
        "vad",
        0.0,
        "VAD: 过滤静音, 检测语音段落...",
        &estimator,
        None,
        None,
    );

    if RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst) {
        return Err(cancelled_error());
    }

    let app_for_vad = app.clone();
    let meeting_id_for_vad = meeting_id.clone();
    let estimator_for_vad = estimator.clone();
    let vad_start = Instant::now();

    // Local SenseVoice uses a tuned, more sensitive VAD pass (see constants);
    // remote / X-ASR keep the previous defaults.
    let (vad_redemption_ms, vad_thresholds) = if is_remote || is_xasr {
        (VAD_REDEMPTION_TIME_MS, None)
    } else {
        (LOCAL_VAD_REDEMPTION_TIME_MS, Some(LOCAL_VAD_THRESHOLDS))
    };

    let speech_segments = tokio::task::spawn_blocking(move || {
        get_speech_chunks_with_config(
            &audio_samples,
            vad_sample_rate,
            vad_redemption_ms,
            vad_thresholds,
            |vad_progress, segments_found| {
                let stage_fraction = vad_progress as f64 / 100.0;
                emit_progress(
                    &app_for_vad,
                    &meeting_id_for_vad,
                    "vad",
                    stage_fraction,
                    &format!(
                        "Detecting speech segments... {}% ({} found)",
                        vad_progress, segments_found
                    ),
                    &estimator_for_vad,
                    None,
                    None,
                );
                !RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst)
            },
        )
    })
    .await
    .map_err(|e| anyhow!("VAD task panicked: {}", e))?
    .map_err(|e| map_vad_processing_error(e, RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst)))?;

    let total_segments = speech_segments.len();
    let vad_actual_sec = vad_start.elapsed().as_secs_f64();
    let total_speech_sec: f64 = speech_segments
        .iter()
        .map(|s| (s.end_timestamp_ms - s.start_timestamp_ms) / 1000.0)
        .sum();
    estimator.record_vad_done(vad_actual_sec);
    estimator.set_total_speech_sec(total_speech_sec);
    info!(
        "VAD detected {} speech segments, total speech {:.1}s, VAD took {:.1}s",
        total_segments, total_speech_sec, vad_actual_sec
    );

    if total_segments == 0 {
        warn!("No speech detected in audio");
        return Err(anyhow!("No speech detected in audio file"));
    }

    // 远程批量：3 分钟/段。两个理由：
    //  ① 内联 base64 上游（MiMo 的 input_audio.data）有 10MB 上限——16kHz 单声道 WAV
    //     3 分钟 = 5.76MB（base64 后 ≈7.7MB）安全；6 分钟 = 11.2MB（base64 15MB）必被拒，
    //     2026-09-22 实测 MiMo 正是报 `input_audio.data exceeds maximum size of 10MB`
    //     而「一个结果都没有」。
    //  ② 进度 = 已完成 chunk 占比，段越少「最后一跳」越大；3 分钟粒度让 6 分钟会议
    //     有 2~3 段，进度条与取消响应都真实得多。
    const REMOTE_CHUNK_DURATION_SECS: u32 = 180;
    // X-ASR 是本地模型、处理很快，保留大盘子减少段间开销。
    const XASR_CHUNK_DURATION_SECS: u32 = 600;
    const LOCAL_CHUNK_DURATION_SECS: u32 = 120; // 2 min for local SenseVoice
    const VAD_GAP_SAMPLES: usize = 800; // 50ms silence gap between merged segments
    const MIN_SEGMENT_SAMPLES: usize = 1600; // skip VAD artifacts < 100ms

    // Local SenseVoice is further chunked inside SherpaOnnxProvider, but keeping
    // the top-level chunks smaller gives the UI progress updates more frequently
    // and keeps memory spikes low. Remote/X-ASR can take larger chunks.
    let chunk_duration_secs: u32 = if is_remote {
        REMOTE_CHUNK_DURATION_SECS
    } else if is_xasr {
        XASR_CHUNK_DURATION_SECS
    } else {
        LOCAL_CHUNK_DURATION_SECS
    };
    let chunk_samples: usize = chunk_duration_secs as usize * 16000;

    let mut chunks: Vec<PreparedChunk> = Vec::new();

    if is_remote || is_xasr {
        // Merge consecutive VAD segments into large chunks so every model gets ample
        // context. Safety: if a single VAD segment exceeds the chunk limit (e.g. 2
        // hours of continuous speech with no pause), it is split at chunk_samples
        // boundaries to prevent unbounded memory use or REST request timeouts.
        //
        // Every chunk carries an explicit compressed→original timeline. The old
        // code only remembered chunk.start_timestamp_ms: a merged chunk inserts a
        // 50 ms synthetic gap and drops the real pause, so provider offsets for
        // everything after a long silence were wrong (P1-5).
        let mut acc = ChunkAccumulator::default();

        for segment in &speech_segments {
            if segment.samples.len() < MIN_SEGMENT_SAMPLES {
                continue;
            }

            // Extremely long VAD segment: split into chunk-sized sub-chunks,
            // preferring silence boundaries so we don't cut mid-sentence.
            if segment.samples.len() > chunk_samples {
                if let Some(chunk) = acc.finish() {
                    chunks.push(chunk);
                }
                let ranges = crate::audio::chunking::split_at_silence(
                    &segment.samples,
                    16000,
                    chunk_duration_secs as f64,
                    1.0, // ±1s search radius
                    0.2, // 200ms silence window
                    0.5, // 500ms minimum tail
                );
                let ms_per_sample = (segment.end_timestamp_ms - segment.start_timestamp_ms)
                    / segment.samples.len() as f64;
                for (start, end) in ranges {
                    if end <= start {
                        continue;
                    }
                    let source_start = segment.start_timestamp_ms + start as f64 * ms_per_sample;
                    let source_end = segment.start_timestamp_ms + end as f64 * ms_per_sample;
                    chunks.push(single_piece_chunk(
                        segment.samples[start..end].to_vec(),
                        source_start,
                        source_end,
                    ));
                }
                continue;
            }

            let needed = if acc.is_empty() {
                segment.samples.len()
            } else {
                VAD_GAP_SAMPLES + segment.samples.len()
            };

            if !acc.is_empty() && acc.len() + needed > chunk_samples {
                if let Some(chunk) = acc.finish() {
                    chunks.push(chunk);
                }
            }
            acc.push_segment(segment, VAD_GAP_SAMPLES);
        }
        if let Some(chunk) = acc.finish() {
            chunks.push(chunk);
        }
    } else {
        // Local SenseVoice: transcribe each VAD speech segment individually so the
        // saved segments keep real speech boundaries and timestamps. Merging them
        // into large chunks used to produce one giant segment per chunk; the
        // provider already windows long audio internally, and per-segment chunks
        // also give finer progress updates.
        for segment in &speech_segments {
            if segment.samples.len() < MIN_SEGMENT_SAMPLES {
                continue;
            }

            if segment.samples.len() > chunk_samples {
                // Extremely long single segment: split at silence boundaries.
                let ranges = crate::audio::chunking::split_at_silence(
                    &segment.samples,
                    16000,
                    chunk_duration_secs as f64,
                    1.0, // ±1s search radius
                    0.2, // 200ms silence window
                    0.5, // 500ms minimum tail
                );
                let ms_per_sample = (segment.end_timestamp_ms - segment.start_timestamp_ms)
                    / segment.samples.len() as f64;
                for (start, end) in ranges {
                    if end <= start {
                        continue;
                    }
                    let source_start = segment.start_timestamp_ms + start as f64 * ms_per_sample;
                    let source_end = segment.start_timestamp_ms + end as f64 * ms_per_sample;
                    chunks.push(single_piece_chunk(
                        segment.samples[start..end].to_vec(),
                        source_start,
                        source_end,
                    ));
                }
            } else {
                chunks.push(single_piece_chunk(
                    segment.samples.clone(),
                    segment.start_timestamp_ms,
                    segment.end_timestamp_ms,
                ));
            }
        }
    }

    if is_remote || is_xasr {
        info!(
            "Merged {} VAD segments into {} large chunks ({}s speech max/chunk)",
            total_segments,
            chunks.len(),
            chunk_duration_secs
        );
    } else {
        info!(
            "Prepared {} per-VAD-segment chunks from {} VAD segments for local SenseVoice",
            chunks.len(),
            total_segments
        );
    }

    if chunks.is_empty() {
        return Err(anyhow!("No speech detected after VAD"));
    }

    let chunks_count = chunks.len();
    let chunk_total_speech_sec: f64 = chunks
        .iter()
        .map(|c| c.samples.len() as f64 / 16000.0)
        .sum();
    estimator.set_total_speech_sec(chunk_total_speech_sec);
    info!(
        "Chunk speech total: {:.1}s across {} chunks",
        chunk_total_speech_sec, chunks_count
    );

    let effective_model = effective_model_for_job(
        model.as_deref(),
        is_remote,
        is_xasr,
        remote_snapshot
            .as_ref()
            .map(|s| s.offline_model.as_str())
            .unwrap_or(""),
    );
    let provider_kind = if is_remote {
        "remote"
    } else if is_xasr {
        "x-asr"
    } else {
        "local"
    };
    let account_identity = if is_remote {
        validate_remote_binding_now(&context, &language, model.as_deref(), provider.as_deref())
            .map_err(|reason| {
                resume_blocked(reason, "account/service binding changed after decode")
            })?;
        let Some(bound) = context.account_binding.clone() else {
            return Err(resume_blocked(
                ResumeBlockReason::AccountMismatch,
                "remote job has no account binding",
            ));
        };
        Some(bound)
    } else {
        None
    };
    let audio_identity = audio_file_fingerprint(&audio_path)
        .map_err(|e| anyhow!("Failed to fingerprint audio file: {}", e))?;
    let fingerprint = JobFingerprint {
        account: account_identity,
        audio: audio_identity,
        model: effective_model.clone(),
        language: language.clone(),
        slicing_version: RETRANSCRIPTION_SLICING_VERSION,
        provider: provider_kind.to_string(),
    };
    let shard_input_fingerprints: Vec<String> = chunks
        .iter()
        .enumerate()
        .map(|(index, chunk)| {
            shard_input_fingerprint(
                &fingerprint.audio,
                &fingerprint.model,
                &fingerprint.provider,
                fingerprint.language.as_deref(),
                fingerprint.slicing_version,
                index,
                &chunk.samples,
            )
        })
        .collect();
    let shard_request_ids: Vec<String> = shard_input_fingerprints
        .iter()
        .enumerate()
        .map(|(index, input_fp)| {
            shard_request_id(&context.job_id, context.resume_epoch, index, input_fp)
        })
        .collect();
    let checkpoint_store = CheckpointStore::new(&context.checkpoint_root);
    let checkpoint_expectation = CheckpointExpectation {
        job_id: &context.job_id,
        recording_id: &meeting_id,
        fingerprint: &fingerprint,
        input_fingerprints: &shard_input_fingerprints,
        request_ids: &shard_request_ids,
    };
    let mut checkpoint = prepare_checkpoint_for_attempt(
        &checkpoint_store,
        &context,
        &checkpoint_expectation,
        &meeting_id,
        &fingerprint,
        &shard_input_fingerprints,
        &shard_request_ids,
        is_remote,
    )?;
    info!(
        "离线识别分片计划: job={} chunks={} resume_epoch={} completed={} failed={}",
        context.job_id,
        chunks_count,
        context.resume_epoch,
        checkpoint
            .shards
            .iter()
            .filter(|s| s.state == ShardState::Completed)
            .count(),
        checkpoint
            .shards
            .iter()
            .filter(|s| s.state == ShardState::Failed)
            .count()
    );
    if is_remote {
        if let Err(reason) =
            checkpoint::checkpoint_age_ok(&checkpoint.created_at, chrono::Utc::now())
        {
            return Err(resume_blocked(
                reason,
                "checkpoint is outside the safe auto-resume window",
            ));
        }
    }

    let mut all_transcripts: Vec<super::common::TranscriptEntry> = Vec::new();
    let mut chunk_failures: Vec<String> = Vec::new();
    let mut user_warnings: Vec<String> = Vec::new();

    if is_xasr {
        use crate::audio::transcription::x_asr_provider::XAsrProvider;
        let xasr_model = model.clone().unwrap_or_else(|| "x-asr-480ms".to_string());
        if !crate::sherpa_onnx_engine::commands::is_xasr_engine_loaded() {
            if let Err(e) =
                crate::sherpa_onnx_engine::commands::sherpa_onnx_load_model(xasr_model.clone())
                    .await
            {
                return Err(anyhow!("Failed to load X-ASR model: {}", e));
            }
        }
        let engine = crate::sherpa_onnx_engine::commands::get_or_init_xasr_engine()
            .map_err(|e| anyhow!("X-ASR engine not ready: {}", e))?;
        let xasr_provider = XAsrProvider::new_with_engine(xasr_model, engine);

        emit_progress(
            &app,
            &meeting_id,
            "transcribing",
            0.0,
            &format!("X-ASR: {} 个大段, 准备发送...", chunks_count),
            &estimator,
            Some(chunks_count),
            Some(0),
        );

        let total_speech_sec: f64 = chunks
            .iter()
            .map(|c| c.samples.len() as f64 / 16000.0)
            .sum();
        estimator.set_total_speech_sec(total_speech_sec);

        for (i, chunk) in chunks.iter().enumerate() {
            if RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst) {
                return Err(cancelled_error());
            }

            let speech_sec = chunk.speech_seconds();
            let chunk_start = Instant::now();
            let (chunk_start_ms, chunk_end_ms) = chunk.bounds();
            let chunk_start_ms = chunk_start_ms.clamp(0.0, source_audio_duration_ms);
            let chunk_end_ms = chunk_end_ms.clamp(chunk_start_ms, source_audio_duration_ms);

            if let Some(ShardAction::Reuse(cached)) = shard_action(&checkpoint, i) {
                let trimmed = cached.text.trim().to_string();
                if !trimmed.is_empty() {
                    all_transcripts.push(super::common::TranscriptEntry {
                        text: trimmed.clone(),
                        start_ms: chunk_start_ms,
                        end_ms: chunk_end_ms,
                        speaker: String::new(),
                    });
                    emit_partial(
                        &app,
                        &meeting_id,
                        i,
                        chunks_count,
                        &trimmed,
                        chunk_start_ms,
                        chunk_end_ms,
                    );
                }
                debug!("X-ASR 复用已完成分片 {}/{}（未重发）", i + 1, chunks_count);
                estimator.record_chunk(speech_sec, 0.0);
                emit_progress(
                    &app,
                    &meeting_id,
                    "transcribing",
                    0.0,
                    &format!(
                        "X-ASR 转写中 {}/{} ({:.0}s 音频)...",
                        i + 1,
                        chunks_count,
                        speech_sec
                    ),
                    &estimator,
                    Some(chunks_count),
                    Some(i + 1),
                );
                continue;
            }

            const XASR_PAD: usize = 8000;
            let mut padded = vec![0.0f32; XASR_PAD + chunk.samples.len() + XASR_PAD];
            padded[XASR_PAD..XASR_PAD + chunk.samples.len()].copy_from_slice(&chunk.samples);

            let pcm_i16: Vec<i16> = padded
                .iter()
                .map(|&s| (s.clamp(-1.0, 1.0) * 32767.0) as i16)
                .collect();
            let temp_wav = folder_path.join(format!("_xasr_temp_{}.wav", i));
            write_wav_file(&temp_wav, &pcm_i16, 16000, 1)?;

            let heartbeat = ProgressHeartbeat::start(
                app.clone(),
                meeting_id.clone(),
                estimator.clone(),
                i,
                chunks_count,
                speech_sec,
                "X-ASR 识别中",
            );
            let xasr_result = tokio::select! {
                r = xasr_provider.transcribe_file(&temp_wav) => r,
                _ = wait_cancelled() => {
                    info!("重识别已被用户取消（X-ASR 第 {}/{} 段）", i + 1, chunks_count);
                    let _ = std::fs::remove_file(&temp_wav);
                    return Err(cancelled_error());
                }
            };
            drop(heartbeat);
            match xasr_result {
                Ok(text) => {
                    let _ = std::fs::remove_file(&temp_wav);
                    let trimmed = text.trim().to_string();
                    if !trimmed.is_empty() {
                        debug!(
                            "X-ASR chunk {}/{} ({:.0}s): chars={}",
                            i + 1,
                            chunks_count,
                            speech_sec,
                            trimmed.chars().count()
                        );
                        all_transcripts.push(super::common::TranscriptEntry {
                            text: trimmed.clone(),
                            start_ms: chunk_start_ms,
                            end_ms: chunk_end_ms,
                            speaker: String::new(),
                        });
                        emit_partial(
                            &app,
                            &meeting_id,
                            i,
                            chunks_count,
                            &trimmed,
                            chunk_start_ms,
                            chunk_end_ms,
                        );
                    }
                    let completed = crate::audio::transcription::provider::TranscriptResult {
                        text: trimmed,
                        confidence: None,
                        is_partial: false,
                        utterances: Vec::new(),
                        warnings: Vec::new(),
                    };
                    persist_shard_checkpoint(
                        &checkpoint_store,
                        &mut checkpoint,
                        i,
                        ShardState::Completed,
                        Some(completed),
                        None,
                    )
                    .map_err(|e| anyhow!("Failed to persist retranscription checkpoint: {}", e))?;
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&temp_wav);
                    warn!(
                        "X-ASR chunk {}/{} failed: category=x_asr_failed",
                        i + 1,
                        chunks_count
                    );
                    chunk_failures.push(format!("第 {}/{} 段: {}", i + 1, chunks_count, e));
                    persist_shard_checkpoint(
                        &checkpoint_store,
                        &mut checkpoint,
                        i,
                        ShardState::Failed,
                        None,
                        Some("x_asr_failed".to_string()),
                    )
                    .map_err(|e| anyhow!("Failed to persist retranscription checkpoint: {}", e))?;
                }
            }
            let chunk_time = chunk_start.elapsed().as_secs_f64();
            estimator.record_chunk(speech_sec, chunk_time);
            emit_progress(
                &app,
                &meeting_id,
                "transcribing",
                0.0,
                &format!(
                    "X-ASR 转写中 {}/{} ({:.0}s 音频)...",
                    i + 1,
                    chunks_count,
                    speech_sec
                ),
                &estimator,
                Some(chunks_count),
                Some(i + 1),
            );
        }
    } else {
        emit_progress(
            &app,
            &meeting_id,
            "transcribing",
            0.0,
            &format!("加载识别引擎... ({} 个大段)", chunks_count),
            &estimator,
            Some(chunks_count),
            Some(0),
        );

        let transcription_provider =
            get_or_init_sherpa_onnx(model.clone(), provider.clone()).await?;

        let total_speech_sec: f64 = chunks
            .iter()
            .map(|c| c.samples.len() as f64 / 16000.0)
            .sum();
        estimator.set_total_speech_sec(total_speech_sec);

        let shard_loop = ShardLoopContext {
            app: &app,
            meeting_id: &meeting_id,
            estimator: &estimator,
            chunks: &chunks,
            chunks_count,
            source_audio_duration_ms,
            is_remote,
            context: &context,
            language: &language,
            model: model.as_deref(),
            provider: provider.as_deref(),
            pinned_remote: pinned_remote.as_ref(),
            transcription_provider: transcription_provider.as_ref(),
            checkpoint_store: &checkpoint_store,
            shard_request_ids: &shard_request_ids,
        };
        transcribe_main_shards(
            &shard_loop,
            &mut checkpoint,
            &mut all_transcripts,
            &mut chunk_failures,
            &mut user_warnings,
        )
        .await?;
    }

    // Stable chronological order; overlapping speakers are kept and are
    // allowed to overlap (start is non-decreasing, end >= start, within audio).
    sort_entries(&mut all_transcripts);
    if let Err(detail) = validate_entries(&all_transcripts, source_audio_duration_ms) {
        warn!("离线识别时间戳校验失败: {}", detail);
    }

    let transcribed_count = all_transcripts.len();
    info!(
        "Transcription complete: {} segments transcribed",
        transcribed_count
    );

    // 部分分片失败：结果不完整但可用 → 作为用户可见告警（不报错、保留结果）
    if transcribed_count > 0 && !chunk_failures.is_empty() {
        user_warnings.push(format!(
            "有 {} 段音频识别失败，结果可能不完整：{}",
            chunk_failures.len(),
            chunk_failures[0]
        ));
    }

    // 一段结果都没拿到 → 明确报错，**不要**继续走保存（见 chunk_failures 注释）。
    if transcribed_count == 0 {
        let detail = chunk_failures
            .first()
            .cloned()
            .unwrap_or_else(|| "所有分片均未返回识别结果".to_string());
        warn!(
            "离线识别未取得任何结果（{} 个分片，{} 个失败）：{}",
            chunks_count,
            chunk_failures.len(),
            detail
        );
        return Err(anyhow!(
            "离线识别未取得任何结果（{} 段音频全部失败）：{}",
            chunks_count,
            detail
        ));
    }

    // 注意：这里**故意不再**因为取消标记而丢弃结果。
    // 取消现在由上面的 select! 在每段转写**进行中**中断（真正能中断长耗时远程请求），
    // 能走到这里说明全部音频已经识别成功。旧实现在这里丢弃结果，导致
    // 「用户点停止 → 请求跑完 → 8 段结果被扔掉」：白等 100 秒 + 空结果
    // （2026-09-20 日志 15:04:03「Transcription complete: 8 segments」紧接
    // 「Retranscription failed: Retranscription cancelled」）。已经做完的工作应当保存。
    if RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst) {
        info!("识别已完成，忽略迟到的取消请求（保存结果而不是丢弃）");
    }

    emit_progress(
        &app,
        &meeting_id,
        "saving",
        0.0,
        "保存转录结果到数据库...",
        &estimator,
        None,
        None,
    );

    let segments = create_transcript_segments(&all_transcripts);

    let app_state = app
        .try_state::<AppState>()
        .ok_or_else(|| anyhow!("App state not available"))?;
    let pool = app_state.db_manager.pool();

    // ── P1-4: partial shard failure must never clobber a previous complete
    // offline draft (DB rows / transcripts_offline.json / metadata.json).
    // Completed shards stay in the checkpoint so a retry only resends the
    // failed shards (with their same request ids).
    let failed_chunks: Vec<usize> = checkpoint.failed_chunk_indexes();
    let is_partial = !failed_chunks.is_empty();
    let missing_ranges =
        missing_ranges_for_chunks(&chunks, &failed_chunks, source_audio_duration_ms);

    let audio_filename = audio_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("audio.mp4")
        .to_string();
    // Never write canonical files / sidecar / DB rows into a folder that entered
    // isolation recovery during transcription. The queue maps this marker back
    // to `pending` so the task runs later (or resumes from checkpoint).
    if crate::audio::retranscription_queue::is_recording_isolated(
        &meeting_id,
        Some(&folder_path.to_string_lossy()),
    ) {
        return Err(anyhow!(
            "recording_isolated: recording became isolated before saving outputs: {}",
            meeting_id
        ));
    }
    let elapsed_before_meta = start_time.elapsed().as_secs_f64();
    let save_outcome = save_offline_transcript_result(
        pool,
        OfflineSaveRequest {
            recording_id: &meeting_id,
            job_id: &context.job_id,
            folder: &folder_path,
            checkpoint_root: &context.checkpoint_root,
            segments: &segments,
            duration_seconds,
            elapsed_seconds: elapsed_before_meta,
            audio_filename: &audio_filename,
            model_used: &model_used_for_metadata,
            warnings: &user_warnings,
            is_partial,
            missing_ranges: &missing_ranges,
            failed_chunks: &failed_chunks,
        },
    )
    .await?;
    let partial_result_path = match &save_outcome {
        OfflineSaveOutcome::PartialPreserved(path)
        | OfflineSaveOutcome::PartialRecoverable(path) => Some(path.to_string_lossy().to_string()),
        OfflineSaveOutcome::PartialStored | OfflineSaveOutcome::Complete => None,
    };
    if matches!(save_outcome, OfflineSaveOutcome::PartialRecoverable(_)) {
        user_warnings.push(
            "部分识别结果已保存，但结果文件未能写入原目录；已保留本地恢复副本，稍后可在不重新识别的情况下恢复。"
                .to_string(),
        );
    }
    emit_progress(
        &app,
        &meeting_id,
        "saving",
        0.5,
        "写入转录文件...",
        &estimator,
        None,
        None,
    );

    let elapsed = start_time.elapsed();
    info!(
        "离线识别完成: 音频 {:.1}s / {:.1} 分钟，识别耗时 {:.1}s（模型 {}，partial={}）",
        duration_seconds,
        duration_seconds / 60.0,
        elapsed.as_secs_f64(),
        model_used_for_metadata,
        is_partial
    );
    if is_partial {
        emit_progress(
            &app,
            &meeting_id,
            "complete",
            1.0,
            &format!(
                "识别完成（部分分片失败，共耗时 {:.1}s）",
                elapsed.as_secs_f64()
            ),
            &estimator,
            None,
            None,
        );
    } else {
        emit_progress(
            &app,
            &meeting_id,
            "complete",
            1.0,
            &format!("识别完成，共耗时 {:.1}s", elapsed.as_secs_f64()),
            &estimator,
            None,
            None,
        );
        // Checkpoint retirement is owned by the queue: it happens only AFTER
        // the terminal (completed) queue state is durably persisted. A crash
        // before that keeps all completed shard results and resumes without
        // any provider call. Do NOT remove the checkpoint here.
    }

    Ok(RetranscriptionResult {
        meeting_id,
        segments_count: segments.len(),
        duration_seconds,
        language,
        elapsed_seconds: elapsed.as_secs_f64(),
        warnings: user_warnings,
        partial: is_partial,
        failed_chunks: if is_partial {
            failed_chunks
        } else {
            Vec::new()
        },
        missing_ranges: if is_partial {
            missing_ranges
        } else {
            Vec::new()
        },
        partial_result_path,
    })
}

/// Inputs for the production save/commit path. Kept as a struct so tests can
/// exercise the exact same helper with a temp SQLite pool and folder.
struct OfflineSaveRequest<'a> {
    recording_id: &'a str,
    job_id: &'a str,
    folder: &'a Path,
    checkpoint_root: &'a Path,
    segments: &'a [crate::api::TranscriptSegment],
    duration_seconds: f64,
    elapsed_seconds: f64,
    audio_filename: &'a str,
    model_used: &'a str,
    warnings: &'a [String],
    is_partial: bool,
    missing_ranges: &'a [MissingRange],
    failed_chunks: &'a [usize],
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OfflineSaveOutcome {
    Complete,
    /// A previous complete offline draft was left untouched and the usable new
    /// partial result was written to its own canonical partial file.
    PartialPreserved(PathBuf),
    /// No previous draft existed, so the partial (flagged) canonical files and
    /// DB partial state were stored.
    PartialStored,
    /// Canonical output files could not be written (e.g. target blocked), but
    /// the usable partial result + missing ranges were durably persisted in the
    /// DB partial state and a recovery sidecar. NEVER reports full completion.
    PartialRecoverable(PathBuf),
}

/// Structured error: the offline result was durably written (sidecar) but
/// canonical files/DB final state could not be completed. The queue records
/// `result_status="recoverable"` + `partial_result_path=<sidecar>` so the local
/// recovery command (no network, no re-charge) can finalize it.
#[derive(Debug)]
pub(crate) struct RecoverableOutputError {
    pub sidecar_path: PathBuf,
    pub detail: String,
}

impl std::fmt::Display for RecoverableOutputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "offline output write failed; local recovery available at {} ({})",
            self.sidecar_path.display(),
            self.detail
        )
    }
}

impl std::error::Error for RecoverableOutputError {}

fn recoverable_output_error(sidecar_path: &Path, detail: impl std::fmt::Display) -> anyhow::Error {
    anyhow::Error::new(RecoverableOutputError {
        sidecar_path: sidecar_path.to_path_buf(),
        detail: detail.to_string(),
    })
}

/// Sidecar path when `error` is a recoverable offline-output failure.
pub(crate) fn recoverable_output_path(error: &anyhow::Error) -> Option<String> {
    error
        .downcast_ref::<RecoverableOutputError>()
        .map(|e| e.sidecar_path.to_string_lossy().to_string())
}

/// Durable local recovery document, stored under
/// `<checkpoint_root>/partial_recovery/<job>.json` (atomic temp+fsync+rename).
/// It lets the user materialize canonical transcripts/metadata and final DB
/// state later WITHOUT re-running any provider request or re-charging.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RecoverySidecar {
    version: u32,
    /// Unique id for this single save/result version (NOT the job id). Written
    /// into the queue job on completion so a retry of the same job produces a
    /// distinct result.
    #[serde(default)]
    result_id: String,
    job_id: String,
    recording_id: String,
    folder_path: String,
    audio_filename: String,
    duration_seconds: f64,
    elapsed_seconds: f64,
    model_used: String,
    warnings: Vec<String>,
    segments: Vec<crate::api::TranscriptSegment>,
    missing_ranges: Vec<MissingRange>,
    failed_chunks: Vec<usize>,
    is_partial: bool,
    preserved_previous_draft: bool,
    /// Expected official offline-state fingerprint/owner BEFORE this save.
    /// Used by local recovery to reject stale sidecars after newer drafts,
    /// user edits or translations.
    expected_offline_job_id: Option<String>,
    expected_offline_fingerprint: String,
    expected_recording_updated_at: String,
    /// Optimistic revision of the baseline official state (v4 result identity).
    #[serde(default)]
    base_revision: i64,
    #[serde(default)]
    base_rows_digest: String,
    /// True once the DB state has been produced from this sidecar (either by
    /// the save fallback or by a successful recovery materialization). The
    /// applied fingerprints detect user edits/newer drafts after that point.
    #[serde(default)]
    applied: bool,
    #[serde(default)]
    applied_offline_fingerprint: Option<String>,
    #[serde(default)]
    applied_recording_updated_at: Option<String>,
    created_at: String,
}

#[derive(Debug, Clone)]
struct OfficialOfflineSnapshot {
    offline_result_job_id: Option<String>,
    offline_result_status: Option<String>,
    offline_missing_ranges: Option<String>,
    offline_partial_path: Option<String>,
    revision: i64,
    updated_at: String,
    folder_path: Option<String>,
    fingerprint: String,
    rows_digest: String,
}

/// Stable fingerprint of the official offline result state: current
/// `recordings.updated_at` + every offline_asr row's text/time/speaker/source/
/// translation (including realtime? only offline official rows). Any newer
/// save, user edit to offline text or translation changes this.
async fn snapshot_official_offline_state(
    pool: &sqlx::SqlitePool,
    recording_id: &str,
) -> Result<Option<OfficialOfflineSnapshot>> {
    type Row = (
        String,
        String,
        i64,
        Option<i64>,
        Option<String>,
        Option<String>,
        String,
    );
    let rec: Option<(
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
        Option<String>,
        Option<String>,
    )> = sqlx::query_as(
        "SELECT offline_result_job_id, offline_result_status, offline_missing_ranges, \
                offline_partial_path, offline_result_revision, CAST(updated_at AS TEXT), folder_path \
           FROM recordings WHERE id = ?",
    )
    .bind(recording_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| anyhow!("Failed to read official offline state: {}", e))?;
    let Some((
        offline_result_job_id,
        offline_result_status,
        offline_missing_ranges,
        offline_partial_path,
        revision,
        updated_at,
        folder_path,
    )) = rec
    else {
        return Ok(None);
    };
    let updated_at = updated_at.unwrap_or_default();
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, text, start_ms, end_ms, speaker, source, COALESCE(translation, '') \
             FROM transcript_segments WHERE recording_id = ? AND source = 'offline_asr' \
             ORDER BY id",
    )
    .bind(recording_id)
    .fetch_all(pool)
    .await
    .map_err(|e| anyhow!("Failed to read official offline segments: {}", e))?;
    let rows_digest = offline_rows_digest(recording_id, &rows)?;
    let payload = serde_json::to_vec(&(
        recording_id.to_string(),
        updated_at.clone(),
        folder_path.clone(),
        offline_result_job_id.clone(),
        offline_result_status.clone(),
        offline_missing_ranges.clone(),
        offline_partial_path.clone(),
        revision,
        rows_digest.clone(),
    ))?;
    Ok(Some(OfficialOfflineSnapshot {
        offline_result_job_id,
        offline_result_status,
        offline_missing_ranges,
        offline_partial_path,
        revision,
        updated_at,
        folder_path,
        fingerprint: checkpoint::sha256_hex(&payload),
        rows_digest,
    }))
}

fn offline_rows_digest(
    recording_id: &str,
    rows: &[(
        String,
        String,
        i64,
        Option<i64>,
        Option<String>,
        Option<String>,
        String,
    )],
) -> Result<String> {
    Ok(checkpoint::sha256_hex(&serde_json::to_vec(&(
        recording_id.to_string(),
        rows,
    ))?))
}

/// Rows that the sidecar's target DB state must contain (ids/text/times/
/// speaker/source, empty translation because replace_offline_segments_in_db
/// inserts fresh rows). For a partial_preserved result the old complete rows
/// stay untouched, so the baseline row digest remains the target row digest.
fn expected_target_rows_digest(sidecar: &RecoverySidecar) -> Result<String> {
    if sidecar.is_partial && sidecar.preserved_previous_draft {
        return Ok(sidecar.base_rows_digest.clone());
    }
    let mut rows: Vec<(
        String,
        String,
        i64,
        Option<i64>,
        Option<String>,
        Option<String>,
        String,
    )> = sidecar
        .segments
        .iter()
        .map(|seg| {
            (
                seg.id.clone(),
                seg.text.clone(),
                seg.audio_start_time
                    .map(|s| (s * 1000.0) as i64)
                    .unwrap_or(0),
                seg.audio_end_time.map(|e| (e * 1000.0) as i64),
                seg.speaker.clone(),
                Some("offline_asr".to_string()),
                String::new(),
            )
        })
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    offline_rows_digest(&sidecar.recording_id, &rows)
}

fn sidecar_final_partial_path(sidecar: &RecoverySidecar) -> Option<String> {
    if sidecar.is_partial && sidecar.preserved_previous_draft {
        Some(
            PathBuf::from(&sidecar.folder_path)
                .join(PARTIAL_TRANSCRIPTS_FILE)
                .to_string_lossy()
                .to_string(),
        )
    } else {
        None
    }
}

fn missing_ranges_json(missing_ranges: &[MissingRange]) -> Result<String> {
    Ok(serde_json::to_string(missing_ranges)?)
}

fn snapshot_matches_target(
    sidecar_path: &Path,
    snapshot: &OfficialOfflineSnapshot,
    sidecar: &RecoverySidecar,
    is_final: bool,
) -> bool {
    if snapshot.offline_result_job_id.as_deref() != Some(sidecar.job_id.as_str()) {
        return false;
    }
    let target_rows = match expected_target_rows_digest(sidecar) {
        Ok(v) => v,
        Err(_) => return false,
    };
    if snapshot.rows_digest != target_rows {
        return false;
    }
    let status = if sidecar.is_partial {
        if sidecar.preserved_previous_draft {
            "partial_preserved"
        } else {
            "partial"
        }
    } else {
        "complete"
    };
    if snapshot.offline_result_status.as_deref() != Some(status) {
        return false;
    }
    let expected_missing = match missing_ranges_json(&sidecar.missing_ranges) {
        Ok(v) => v,
        Err(_) => return false,
    };
    if snapshot.offline_missing_ranges.as_deref() != Some(expected_missing.as_str()) {
        return false;
    }
    let expected_path = if is_final {
        sidecar_final_partial_path(sidecar)
    } else if sidecar.is_partial {
        Some(sidecar_path.to_string_lossy().to_string())
    } else {
        None
    };
    snapshot.offline_partial_path == expected_path
}

/// The post-save DB state written by the fallback paths (DB target already
/// applied, canonical files still missing). This path is stored in the sidecar.
fn snapshot_matches_fallback_target(
    sidecar_path: &Path,
    snapshot: &OfficialOfflineSnapshot,
    sidecar: &RecoverySidecar,
) -> bool {
    snapshot_matches_target(sidecar_path, snapshot, sidecar, false)
}

/// Detect either fully-applied or fallback-applied target from actual content
/// (fingerprint/columns/rows), independent of an `applied` boolean flag.
fn snapshot_matches_any_target(
    sidecar_path: &Path,
    snapshot: &OfficialOfflineSnapshot,
    sidecar: &RecoverySidecar,
) -> bool {
    snapshot_matches_target(sidecar_path, snapshot, sidecar, true)
        || snapshot_matches_target(sidecar_path, snapshot, sidecar, false)
}

pub(crate) fn retranscription_checkpoint_path_for_job(
    checkpoint_root: &Path,
    job_id: &str,
) -> PathBuf {
    CheckpointStore::new(checkpoint_root).path_for(job_id)
}

pub(crate) fn recovery_sidecar_path(checkpoint_root: &Path, job_id: &str) -> PathBuf {
    CheckpointStore::new(checkpoint_root.join("partial_recovery")).path_for(job_id)
}

fn write_recovery_sidecar(checkpoint_root: &Path, sidecar: &RecoverySidecar) -> Result<PathBuf> {
    let path = recovery_sidecar_path(checkpoint_root, &sidecar.job_id);
    checkpoint::write_json_atomic(&path, sidecar)
        .map_err(|e| anyhow!("Failed to persist recovery sidecar: {}", e))?;
    Ok(path)
}

fn remove_recovery_sidecar(checkpoint_root: &Path, job_id: &str) -> Result<()> {
    let path = recovery_sidecar_path(checkpoint_root, job_id);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(anyhow!("Failed to remove recovery sidecar: {}", e)),
    }
}

fn load_recovery_sidecar(checkpoint_root: &Path, job_id: &str) -> Result<Option<RecoverySidecar>> {
    let path = recovery_sidecar_path(checkpoint_root, job_id);
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(anyhow!("Failed to read recovery sidecar: {}", e)),
    };
    let sidecar: RecoverySidecar = serde_json::from_str(&raw)
        .map_err(|e| anyhow!("Corrupt recovery sidecar ({}): {}", path.display(), e))?;
    Ok(Some(sidecar))
}

/// Update only the additive offline-result columns on a recording row. Used for
/// the `partial_preserved` case where the old complete transcript rows, files
/// and metadata must stay byte-for-byte untouched.
async fn update_offline_result_columns(
    pool: &sqlx::SqlitePool,
    recording_id: &str,
    offline_result_status: &str,
    missing_ranges: &[MissingRange],
    offline_partial_path: Option<&str>,
    offline_result_job_id: Option<&str>,
    expected_revision: i64,
    expected_updated_at: &str,
) -> Result<()> {
    let missing_json = serde_json::to_string(missing_ranges)?;
    let now = chrono::Utc::now();
    let result = sqlx::query(
        "UPDATE recordings SET offline_result_status = ?, offline_missing_ranges = ?, offline_partial_path = ?, offline_result_job_id = ?, offline_result_revision = COALESCE(offline_result_revision,0) + 1, updated_at = ? \
         WHERE id = ? AND COALESCE(offline_result_revision,0) = ? AND CAST(updated_at AS TEXT) = ?",
    )
    .bind(offline_result_status)
    .bind(missing_json)
    .bind(offline_partial_path)
    .bind(offline_result_job_id)
    .bind(now)
    .bind(recording_id)
    .bind(expected_revision)
    .bind(expected_updated_at)
    .execute(pool)
    .await
    .map_err(|e| anyhow!("Failed to update offline result metadata: {}", e))?;
    if result.rows_affected() != 1 {
        return Err(anyhow!(
            "offline_result_conflict: official offline state changed during commit"
        ));
    }
    Ok(())
}

/// The single production commit helper for a finished offline retranscription.
///
/// Storage ordering is deliberate:
///   1. write a durable recovery sidecar (safe local recovery location)
///   2. stage/write canonical transcripts + metadata atomically (fsync+rename)
///   3. only then commit the final DB state (offline_result_status / ranges /
///      status, or the official transcript rows for a full result)
/// If a canonical target is blocked/unwritable for a partial result, the DB is
/// still marked `partial` (never `completed`) with ranges + sidecar path and
/// the caller gets `PartialRecoverable`. For a full result a canonical write
/// failure returns Err: DB is not marked complete and checkpoint+sidecar stay
/// for local recovery. No false "completed" is ever reported.
/// Serializes all official offline-result commits (save, recovery, and the
/// history inline edit/save APIs). Held across validation + file writes + DB
/// CAS so an editor cannot interleave between the check and final write.
static OFFLINE_RESULT_COMMIT_LOCK: once_cell::sync::Lazy<tokio::sync::Mutex<()>> =
    once_cell::sync::Lazy::new(|| tokio::sync::Mutex::new(()));
#[cfg(test)]
thread_local! {
    static BEFORE_RECOVERY_CAS_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_before_recovery_cas_hook(hook: Box<dyn FnOnce()>) {
    BEFORE_RECOVERY_CAS_HOOK.with(|cell| *cell.borrow_mut() = Some(hook));
}

fn run_before_recovery_cas_hook() {
    #[cfg(test)]
    BEFORE_RECOVERY_CAS_HOOK.with(|cell| {
        if let Some(hook) = cell.borrow_mut().take() {
            hook();
        }
    });
}

pub(crate) async fn lock_offline_result_commit() -> tokio::sync::MutexGuard<'static, ()> {
    OFFLINE_RESULT_COMMIT_LOCK.lock().await
}

/// Undo only successful atomic replacements in this commit. An unreadable
/// existing file must never be confused with a newly created output.
#[derive(Default)]
struct CanonicalWrites {
    changed: Vec<(PathBuf, Option<tempfile::TempPath>)>,
}

impl CanonicalWrites {
    fn replace(&mut self, path: PathBuf, write: impl FnOnce() -> Result<()>) -> Result<()> {
        let original = match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => {
                let mut source = std::fs::File::open(&path)?;
                let mut backup = tempfile::Builder::new()
                    .prefix(".vox-rollback-")
                    .tempfile_in(
                        path.parent()
                            .ok_or_else(|| anyhow!("missing output directory"))?,
                    )?;
                std::io::copy(&mut source, &mut backup)?;
                backup.as_file().sync_all()?;
                Some(backup.into_temp_path())
            }
            Ok(_) => return Err(anyhow!("not a regular output file: {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        // All three writers use write_json_atomic and return success after rename.
        write()?;
        self.changed.push((path, original));
        Ok(())
    }

    fn rollback(&mut self) -> Result<()> {
        let mut failures = Vec::new();
        for (path, original) in self.changed.drain(..).rev() {
            if let Some(backup) = original {
                if let Err(mut e) = backup.persist(&path) {
                    // Keep the synchronized copy even if Windows still holds the target.
                    e.path.disable_cleanup(true);
                    failures.push(format!(
                        "{}: {} (backup {})",
                        path.display(),
                        e.error,
                        e.path.display()
                    ));
                }
            } else if let Err(e) = std::fs::remove_file(&path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    failures.push(format!("{}: {}", path.display(), e));
                }
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(anyhow!("offline_rollback_failed: {}", failures.join(", ")))
        }
    }

    fn undo_error(&mut self, cause: anyhow::Error) -> anyhow::Error {
        match self.rollback() {
            Ok(()) => cause,
            Err(rollback) => anyhow!("{rollback}; original error: {cause}"),
        }
    }

    fn needs_write(path: &Path, only_missing: bool) -> Result<bool> {
        if !only_missing {
            return Ok(true);
        }
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.is_file() => Ok(false),
            Ok(_) => Err(anyhow!("not a regular output file: {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Err(e) => Err(e.into()),
        }
    }

    fn write_outputs(&mut self, sidecar: &RecoverySidecar, only_missing: bool) -> Result<()> {
        let folder = Path::new(&sidecar.folder_path);
        if sidecar.is_partial && sidecar.preserved_previous_draft {
            let path = folder.join(PARTIAL_TRANSCRIPTS_FILE);
            if Self::needs_write(&path, only_missing)? {
                self.replace(path, || {
                    write_partial_transcripts_json(
                        folder,
                        &sidecar.segments,
                        &sidecar.missing_ranges,
                        &sidecar.failed_chunks,
                        &sidecar.job_id,
                    )
                    .map(|_| ())
                })?;
            }
            return Ok(());
        }
        let transcript = folder.join("transcripts_offline.json");
        if Self::needs_write(&transcript, only_missing)? {
            self.replace(transcript, || {
                write_offline_transcripts_json(
                    folder,
                    &sidecar.segments,
                    sidecar.is_partial,
                    &sidecar.missing_ranges,
                )
            })?;
        }
        let metadata = folder.join("metadata.json");
        if Self::needs_write(&metadata, only_missing)? {
            self.replace(metadata, || {
                write_retranscription_metadata(
                    folder,
                    &sidecar.recording_id,
                    sidecar.duration_seconds,
                    sidecar.elapsed_seconds,
                    &sidecar.audio_filename,
                    &sidecar.model_used,
                    &sidecar.warnings,
                    sidecar.is_partial,
                    &sidecar.missing_ranges,
                )
            })?;
        }
        Ok(())
    }
}

async fn save_offline_transcript_result(
    pool: &sqlx::SqlitePool,
    request: OfflineSaveRequest<'_>,
) -> Result<OfflineSaveOutcome> {
    let _commit_guard = lock_offline_result_commit().await;
    let previous_draft =
        has_previous_offline_draft(pool, request.recording_id, request.folder).await?;
    let preserve_previous_draft = request.is_partial && previous_draft;
    // Snapshot the official offline state BEFORE any writes. A later recovery
    // validates against this fingerprint so an older sidecar can never
    // overwrite a newer draft / user edits / translations.
    let prior_snapshot = snapshot_official_offline_state(pool, request.recording_id)
        .await?
        .ok_or_else(|| {
            anyhow!(
                "Recording not found for offline save: {}",
                request.recording_id
            )
        })?;

    let mut sidecar = RecoverySidecar {
        version: 1,
        result_id: Uuid::new_v4().to_string(),
        job_id: request.job_id.to_string(),
        recording_id: request.recording_id.to_string(),
        folder_path: request.folder.to_string_lossy().to_string(),
        audio_filename: request.audio_filename.to_string(),
        duration_seconds: request.duration_seconds,
        elapsed_seconds: request.elapsed_seconds,
        model_used: request.model_used.to_string(),
        warnings: request.warnings.to_vec(),
        segments: request.segments.to_vec(),
        missing_ranges: request.missing_ranges.to_vec(),
        failed_chunks: request.failed_chunks.to_vec(),
        is_partial: request.is_partial,
        preserved_previous_draft: preserve_previous_draft,
        expected_offline_job_id: prior_snapshot.offline_result_job_id.clone(),
        expected_offline_fingerprint: prior_snapshot.fingerprint.clone(),
        expected_recording_updated_at: prior_snapshot.updated_at.clone(),
        base_revision: prior_snapshot.revision,
        base_rows_digest: prior_snapshot.rows_digest.clone(),
        applied: false,
        applied_offline_fingerprint: None,
        applied_recording_updated_at: None,
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    let sidecar_path = write_recovery_sidecar(request.checkpoint_root, &sidecar)?;
    let mut writes = CanonicalWrites::default();
    let fallback = match writes.write_outputs(&sidecar, false) {
        Ok(()) => false,
        Err(cause) => {
            if let Err(rollback) = writes.rollback() {
                return Err(recoverable_output_error(
                    &sidecar_path,
                    format!("{rollback}; original error: {cause}"),
                ));
            }
            if !request.is_partial {
                return Err(recoverable_output_error(&sidecar_path, cause));
            }
            // Retain the partial result without pointing the DB at missing files.
            true
        }
    };

    let partial_path = if fallback {
        Some(sidecar_path.to_string_lossy().into_owned())
    } else {
        sidecar_final_partial_path(&sidecar)
    };
    let updated = if preserve_previous_draft {
        update_offline_result_columns(
            pool,
            request.recording_id,
            "partial_preserved",
            request.missing_ranges,
            partial_path.as_deref(),
            Some(request.job_id),
            prior_snapshot.revision,
            &prior_snapshot.updated_at,
        )
        .await
    } else {
        replace_offline_segments_in_db(
            pool,
            request.recording_id,
            request.segments,
            request.duration_seconds,
            if request.is_partial {
                "partial"
            } else {
                "complete"
            },
            request.missing_ranges,
            partial_path.as_deref(),
            Some(request.job_id),
            prior_snapshot.revision,
            &prior_snapshot.updated_at,
        )
        .await
    };
    if let Err(e) = updated {
        return Err(recoverable_output_error(
            &sidecar_path,
            writes.undo_error(e),
        ));
    }
    if let Err(e) = mark_sidecar_applied(pool, request.checkpoint_root, &mut sidecar).await {
        warn!("Failed to mark recovery sidecar applied: {}", e);
    }
    if fallback {
        Ok(OfflineSaveOutcome::PartialRecoverable(sidecar_path))
    } else if preserve_previous_draft {
        Ok(OfflineSaveOutcome::PartialPreserved(
            request.folder.join(PARTIAL_TRANSCRIPTS_FILE),
        ))
    } else if request.is_partial {
        Ok(OfflineSaveOutcome::PartialStored)
    } else {
        let _ = std::fs::remove_file(request.folder.join(PARTIAL_TRANSCRIPTS_FILE));
        Ok(OfflineSaveOutcome::Complete)
    }
}

fn same_canonical_folder(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// Record that the current DB state was produced from this sidecar. This flag
/// is only an informative fingerprint: recovery validates actual target content
/// and fields, so a failed marker rewrite can never weaken validation.
async fn mark_sidecar_applied(
    pool: &sqlx::SqlitePool,
    checkpoint_root: &Path,
    sidecar: &mut RecoverySidecar,
) -> Result<()> {
    let Some(snapshot) = snapshot_official_offline_state(pool, &sidecar.recording_id).await? else {
        return Err(anyhow!("recording missing while marking recovery applied"));
    };
    sidecar.applied = true;
    sidecar.applied_offline_fingerprint = Some(snapshot.fingerprint);
    sidecar.applied_recording_updated_at = Some(snapshot.updated_at);
    write_recovery_sidecar(checkpoint_root, sidecar)?;
    Ok(())
}

/// Write canonical files + commit the target DB state with optimistic CAS on
/// (offline_result_revision, updated_at). The files are restored from captured
/// bytes if the CAS fails, so a concurrent edit can never observe/lose a
/// half-overwritten official draft.
///
/// `fallback_already_applied` means the DB rows/state were already written by
/// the save fallback (partial path = sidecar) and only canonical files + final
/// columns (path cleared / canonical partial path) remain.
async fn apply_sidecar_with_cas(
    pool: &sqlx::SqlitePool,
    sidecar: &RecoverySidecar,
    snapshot: &OfficialOfflineSnapshot,
    fallback_already_applied: bool,
) -> Result<()> {
    let folder = PathBuf::from(&sidecar.folder_path);
    let mut writes = CanonicalWrites::default();
    let result: Result<()> = async {
        writes.write_outputs(sidecar, false)?;
        run_before_recovery_cas_hook();
        if sidecar.is_partial && sidecar.preserved_previous_draft {
            let path = sidecar_final_partial_path(sidecar)
                .ok_or_else(|| anyhow!("missing final partial path"))?;
            update_offline_result_columns(
                pool,
                &sidecar.recording_id,
                "partial_preserved",
                &sidecar.missing_ranges,
                Some(&path),
                Some(&sidecar.job_id),
                snapshot.revision,
                &snapshot.updated_at,
            )
            .await?;
        } else if sidecar.is_partial {
            if fallback_already_applied {
                update_offline_result_columns(
                    pool,
                    &sidecar.recording_id,
                    "partial",
                    &sidecar.missing_ranges,
                    None,
                    Some(&sidecar.job_id),
                    snapshot.revision,
                    &snapshot.updated_at,
                )
                .await?;
            } else {
                replace_offline_segments_in_db(
                    pool,
                    &sidecar.recording_id,
                    &sidecar.segments,
                    sidecar.duration_seconds,
                    "partial",
                    &sidecar.missing_ranges,
                    None,
                    Some(&sidecar.job_id),
                    snapshot.revision,
                    &snapshot.updated_at,
                )
                .await?;
            }
        } else {
            replace_offline_segments_in_db(
                pool,
                &sidecar.recording_id,
                &sidecar.segments,
                sidecar.duration_seconds,
                "complete",
                &[],
                None,
                Some(&sidecar.job_id),
                snapshot.revision,
                &snapshot.updated_at,
            )
            .await?;
        }
        Ok(())
    }
    .await;
    if let Err(e) = result {
        return Err(writes.undo_error(e));
    }
    if !sidecar.is_partial {
        let _ = std::fs::remove_file(folder.join(PARTIAL_TRANSCRIPTS_FILE));
    }
    Ok(())
}

/// Materialize canonical transcripts/metadata + final DB state from the durable
/// recovery sidecar. NO provider/network access (never re-charges).
///
/// Fourth-round result-version state machine:
///   * current == baseline snapshot  -> write canonical files + CAS DB target
///   * current == fallback target    -> canonical files missing (partial
///     save fallback): write files + CAS final columns only
///   * current == applied target     -> DO NOT rewrite files/DB/timestamps; only
///     repair missing canonical files, then retry durable queue finalize
///   * anything else (edit/translation/new draft) -> recovery_conflict error,
///     official data stays untouched, sidecar/new result stays recoverable
/// If a queue persist fails after apply, the next call is the applied-target
/// branch (no rewrite), so repeated queue failures cannot turn into "stale".
pub(crate) async fn recover_retranscription_outputs(
    pool: &sqlx::SqlitePool,
    checkpoint_root: &Path,
    job_id: &str,
) -> Result<bool> {
    let _commit_guard = lock_offline_result_commit().await;
    let sidecar = load_recovery_sidecar(checkpoint_root, job_id)?;
    let Some(mut sidecar) = sidecar else {
        // Idempotent duplicate click / crash after queue persist but before
        // sidecar deletion: job already finalized and sidecar consumed -> Ok.
        let Some(job) = crate::audio::retranscription_queue::recovery_job_snapshot(job_id)
            .map_err(|e| anyhow!(e))?
        else {
            return Err(anyhow!(
                "No offline recovery sidecar found for job {} under {}",
                job_id,
                checkpoint_root.display()
            ));
        };
        let finalized = job.status == "completed"
            || (job.status == "partial" && job.result_status.as_deref() != Some("recoverable"));
        if finalized {
            return Ok(job.status == "partial");
        }
        return Err(anyhow!(
            "No offline recovery sidecar found for job {} under {}",
            job_id,
            checkpoint_root.display()
        ));
    };
    if sidecar.job_id != job_id {
        return Err(anyhow!("recovery_sidecar_not_owned_by_job"));
    }
    // Claim the recording BEFORE any file/DB write (shared with enqueue/archive).
    let _claim = crate::audio::retranscription_queue::try_claim_recording_for_recovery(
        &sidecar.recording_id,
        job_id,
    )
    .map_err(|e| anyhow!("recovery_claimed_rejected: {}", e))?;
    let Some(job) = crate::audio::retranscription_queue::recovery_job_snapshot(job_id)
        .map_err(|e| anyhow!(e))?
    else {
        return Err(anyhow!("recovery_job_missing:{}", job_id));
    };
    if job.recording_id != sidecar.recording_id {
        return Err(anyhow!("recovery_job_recording_mismatch"));
    }
    let sidecar_folder = PathBuf::from(&sidecar.folder_path);
    let job_folder = PathBuf::from(&job.folder_path);
    if !same_canonical_folder(&sidecar_folder, &job_folder) {
        return Err(anyhow!("recovery_folder_mismatch"));
    }
    let job_finalized = if sidecar.is_partial {
        job.status == "partial" && job.result_status.as_deref() != Some("recoverable")
    } else {
        job.status == "completed"
    };
    if !job_finalized {
        let expected_sidecar = recovery_sidecar_path(checkpoint_root, job_id);
        let path_ok = job
            .partial_result_path
            .as_deref()
            .map(PathBuf::from)
            .map(|p| p == expected_sidecar)
            .unwrap_or(false);
        let status_ok = job.status == "partial" || job.status == "failed";
        if !status_ok || job.result_status.as_deref() != Some("recoverable") || !path_ok {
            return Err(anyhow!("recovery_job_not_recoverable"));
        }
    }

    // Validate DB state BEFORE writing anything.
    let Some(snapshot) = snapshot_official_offline_state(pool, &sidecar.recording_id).await? else {
        let _ = crate::audio::retranscription_queue::mark_recovery_job_stale(job_id);
        return Err(anyhow!("recovery_stale: recording missing or archived"));
    };
    let db_folder_matches = snapshot
        .folder_path
        .as_deref()
        .map(PathBuf::from)
        .map(|p| same_canonical_folder(&p, &sidecar_folder))
        .unwrap_or(false);
    if !db_folder_matches || !sidecar_folder.is_dir() {
        let _ = crate::audio::retranscription_queue::mark_recovery_job_stale(job_id);
        return Err(anyhow!(
            "recovery_stale: recording folder changed or missing"
        ));
    }
    let sidecar_path = recovery_sidecar_path(checkpoint_root, job_id);
    let baseline_matches = snapshot.offline_result_job_id == sidecar.expected_offline_job_id
        && snapshot.updated_at == sidecar.expected_recording_updated_at
        && snapshot.fingerprint == sidecar.expected_offline_fingerprint;
    let final_target_matches = snapshot_matches_target(&sidecar_path, &snapshot, &sidecar, true);
    let fallback_target_matches =
        snapshot_matches_target(&sidecar_path, &snapshot, &sidecar, false);

    if !baseline_matches && !final_target_matches && !fallback_target_matches {
        // Never overwrite a manual edit, translation-only edit, or a newer draft.
        // Do NOT mark stale/consume the sidecar: the new result remains findable
        // and the user gets an explicit conflict error.
        let detail = format!(
            "recovery_conflict: official transcript or translation changed after this result was created; new result kept at {}",
            sidecar_path.display()
        );
        let _ = crate::audio::retranscription_queue::record_recovery_conflict(job_id, &detail);
        return Err(anyhow!(detail));
    }

    if final_target_matches {
        // DB is already exactly this result. Do NOT rewrite official files or
        // bump revision/timestamp; only repair missing canonical files.
        let mut writes = CanonicalWrites::default();
        if let Err(e) = writes.write_outputs(&sidecar, true) {
            return Err(writes.undo_error(e));
        }
        if !sidecar.is_partial {
            let _ = std::fs::remove_file(sidecar_folder.join(PARTIAL_TRANSCRIPTS_FILE));
        }
    } else if fallback_target_matches {
        // Save fallback already committed target rows/columns (partial path is
        // the sidecar): write canonical files and finalize columns with CAS.
        let applied = apply_sidecar_with_cas(pool, &sidecar, &snapshot, true).await;
        if let Err(e) = applied {
            if e.to_string().contains("offline_result_conflict") {
                let detail = format!(
                    "recovery_conflict: official offline state changed during local recovery; new result kept at {}",
                    sidecar_path.display()
                );
                let _ =
                    crate::audio::retranscription_queue::record_recovery_conflict(job_id, &detail);
                return Err(anyhow!(detail));
            }
            return Err(e);
        }
    } else if baseline_matches {
        // Baseline unchanged: materialize target (files first, then CAS DB).
        let applied = apply_sidecar_with_cas(pool, &sidecar, &snapshot, false).await;
        if let Err(e) = applied {
            if e.to_string().contains("offline_result_conflict") {
                let detail = format!(
                    "recovery_conflict: official offline state changed during local recovery; new result kept at {}",
                    sidecar_path.display()
                );
                let _ =
                    crate::audio::retranscription_queue::record_recovery_conflict(job_id, &detail);
                return Err(anyhow!(detail));
            }
            return Err(e);
        }
    }

    // Refresh the applied-marker fingerprint; validation never trusts this flag
    // alone (it compares actual target content/fields above).
    if let Err(e) = mark_sidecar_applied(pool, checkpoint_root, &mut sidecar).await {
        warn!("Failed to persist recovery applied marker (content validation remains authoritative): {}", e);
    }
    // Queue state must be durably finalized BEFORE the sidecar is consumed.
    crate::audio::retranscription_queue::finalize_recovered_job(job_id, sidecar.is_partial)
        .map_err(|e| anyhow!("recovery_queue_persist_failed: {}", e))?;
    let _ = remove_recovery_sidecar(checkpoint_root, job_id);
    info!(
        "Local recovery materialized offline outputs without any provider call: job={} recording={} partial={}",
        job_id, sidecar.recording_id, sidecar.is_partial
    );
    Ok(sidecar.is_partial)
}

/// File name of the separately preserved partial result (when an older complete
/// offline draft must stay untouched). Not read by the history page; the queue
/// exposes its path through `partial_result_path`.
pub(crate) const PARTIAL_TRANSCRIPTS_FILE: &str = "transcripts_offline.partial.json";

/// Missing original-audio ranges of failed logical shards, sorted and merged.
fn missing_ranges_for_chunks(
    chunks: &[PreparedChunk],
    failed_chunks: &[usize],
    source_audio_duration_ms: f64,
) -> Vec<MissingRange> {
    let limit = source_audio_duration_ms.max(0.0);
    let mut ranges: Vec<MissingRange> = failed_chunks
        .iter()
        .filter_map(|index| chunks.get(*index))
        .map(|chunk| {
            let (start, end) = chunk.bounds();
            let start = start.clamp(0.0, limit);
            let end = end.clamp(start, limit);
            MissingRange {
                start_ms: start,
                end_ms: end,
            }
        })
        .collect();
    ranges.sort_by(|a, b| {
        a.start_ms
            .partial_cmp(&b.start_ms)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut merged: Vec<MissingRange> = Vec::new();
    for range in ranges {
        if let Some(last) = merged.last_mut() {
            if range.start_ms <= last.end_ms {
                if range.end_ms > last.end_ms {
                    last.end_ms = range.end_ms;
                }
                continue;
            }
        }
        merged.push(range);
    }
    merged
}

/// Is there an existing offline draft that a partial new run must not clobber?
/// Any of: DB rows, the offline transcript file, or retranscription metadata.
async fn has_previous_offline_draft(
    pool: &sqlx::SqlitePool,
    recording_id: &str,
    folder: &Path,
) -> Result<bool> {
    let row_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM transcript_segments WHERE recording_id = ? AND source = 'offline_asr'",
    )
    .bind(recording_id)
    .fetch_one(pool)
    .await
    .map_err(|e| anyhow!("Failed to check existing offline segments: {}", e))?;
    if row_count > 0 {
        return Ok(true);
    }
    if folder.join("transcripts_offline.json").is_file() {
        return Ok(true);
    }
    if let Ok(raw) = std::fs::read_to_string(folder.join("metadata.json")) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) {
            let retranscribed = value
                .get("retranscribed_at")
                .and_then(|v| v.as_str())
                .map(|v| !v.trim().is_empty())
                .unwrap_or(false);
            let partial = value
                .get("retranscription_partial")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if retranscribed || partial {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Replace all offline_asr rows for one recording and persist the additive
/// offline-result state in one transaction. `offline_result_status` is
/// `complete` or `partial`; legacy rows have NULL and are treated as the old
/// complete baseline. The recordings.status column mirrors it (`completed` /
/// `partial`).
async fn replace_offline_segments_in_db(
    pool: &sqlx::SqlitePool,
    recording_id: &str,
    segments: &[crate::api::TranscriptSegment],
    duration_seconds: f64,
    offline_result_status: &str,
    missing_ranges: &[MissingRange],
    offline_partial_path: Option<&str>,
    offline_result_job_id: Option<&str>,
    expected_revision: i64,
    expected_updated_at: &str,
) -> Result<()> {
    let recording_status = if offline_result_status == "complete" {
        "completed"
    } else {
        "partial"
    };
    let missing_json = serde_json::to_string(missing_ranges)?;
    let mut conn = pool
        .acquire()
        .await
        .map_err(|e| anyhow!("DB error: {}", e))?;
    let mut tx = sqlx::Connection::begin(&mut *conn)
        .await
        .map_err(|e| anyhow!("Failed to start transaction: {}", e))?;
    let now = chrono::Utc::now();

    // Only delete previous offline_asr segments, keep realtime ones
    sqlx::query(
        "DELETE FROM transcript_segments WHERE recording_id = ? AND source = 'offline_asr'",
    )
    .bind(recording_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| anyhow!("Failed to delete existing offline segments: {}", e))?;

    for segment in segments {
        sqlx::query(
            "INSERT INTO transcript_segments (id, recording_id, text, start_ms, end_ms, speaker, source, created_at)
             VALUES (?, ?, ?, ?, ?, ?, 'offline_asr', ?)",
        )
        .bind(&segment.id)
        .bind(recording_id)
        .bind(&segment.text)
        .bind(segment.audio_start_time.map(|s| (s * 1000.0) as i64).unwrap_or(0))
        .bind(segment.audio_end_time.map(|e| (e * 1000.0) as i64))
        .bind(segment.speaker.as_deref())
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|e| anyhow!("Failed to insert transcript segment: {}", e))?;
    }

    // Mark the recording's offline result state and persist the probed audio
    // duration (imported recordings stay 'pending' and duration-less without this).
    let update = sqlx::query(
        "UPDATE recordings SET status = ?, duration_ms = ?, updated_at = ?, offline_result_status = ?, offline_missing_ranges = ?, offline_partial_path = ?, offline_result_job_id = ?, offline_result_revision = COALESCE(offline_result_revision,0) + 1 \
         WHERE id = ? AND COALESCE(offline_result_revision,0) = ? AND CAST(updated_at AS TEXT) = ?",
    )
    .bind(recording_status)
    .bind((duration_seconds * 1000.0) as i64)
    .bind(now)
    .bind(offline_result_status)
    .bind(&missing_json)
    .bind(offline_partial_path)
    .bind(offline_result_job_id)
    .bind(recording_id)
    .bind(expected_revision)
    .bind(expected_updated_at)
    .execute(&mut *tx)
    .await
    .map_err(|e| anyhow!("Failed to update recording status/duration: {}", e))?;
    if update.rows_affected() != 1 {
        return Err(anyhow!(
            "offline_result_conflict: official offline state changed during commit"
        ));
    }

    tx.commit()
        .await
        .map_err(|e| anyhow!("Failed to commit transaction: {}", e))?;
    Ok(())
}

/// Write raw i16 PCM to a WAV file.
fn write_wav_file(path: &Path, samples: &[i16], sample_rate: u32, channels: u16) -> Result<()> {
    use std::io::Write;
    let mut file = std::fs::File::create(path)?;
    let data_size = (samples.len() * std::mem::size_of::<i16>()) as u32;
    let file_size = 44 + data_size;

    // WAV header
    file.write_all(b"RIFF")?;
    file.write_all(&(file_size - 8).to_le_bytes())?;
    file.write_all(b"WAVE")?;

    // fmt chunk
    file.write_all(b"fmt ")?;
    file.write_all(&16u32.to_le_bytes())?; // chunk size
    file.write_all(&1u16.to_le_bytes())?; // PCM format
    file.write_all(&channels.to_le_bytes())?;
    file.write_all(&sample_rate.to_le_bytes())?;
    let byte_rate = sample_rate * channels as u32 * 2;
    file.write_all(&byte_rate.to_le_bytes())?;
    file.write_all(&(channels * 2).to_le_bytes())?; // block align
    file.write_all(&16u16.to_le_bytes())?; // bits per sample

    // data chunk
    file.write_all(b"data")?;
    file.write_all(&data_size.to_le_bytes())?;
    for &s in samples {
        file.write_all(&s.to_le_bytes())?;
    }

    Ok(())
}

fn emit_progress<R: Runtime>(
    app: &AppHandle<R>,
    meeting_id: &str,
    stage: &str,
    stage_fraction: f64,
    message: &str,
    estimator: &ProgressEstimator,
    chunks_total: Option<usize>,
    chunks_processed: Option<usize>,
) {
    let progress = estimator.progress_pct(stage, stage_fraction);
    let elapsed_secs = estimator.elapsed_secs();
    let estimated_remaining = if stage == "complete" {
        None
    } else {
        let remaining = estimator.estimated_remaining(stage, stage_fraction);
        if remaining > 0.0 {
            Some(remaining)
        } else {
            None
        }
    };

    let _ = app.emit(
        "retranscription-progress",
        RetranscriptionProgress {
            meeting_id: meeting_id.to_string(),
            stage: stage.to_string(),
            progress_percentage: progress,
            message: message.to_string(),
            elapsed_seconds: Some(elapsed_secs),
            estimated_remaining_seconds: estimated_remaining,
            chunks_total,
            chunks_processed,
        },
    );
}

fn emit_partial<R: Runtime>(
    app: &AppHandle<R>,
    meeting_id: &str,
    chunk_index: usize,
    chunks_total: usize,
    text: &str,
    start_ms: f64,
    end_ms: f64,
) {
    let _ = app.emit(
        "retranscription-partial",
        RetranscriptionPartial {
            meeting_id: meeting_id.to_string(),
            chunk_index,
            chunks_total,
            text: text.to_string(),
            start_ms,
            end_ms,
        },
    );
}

/// Get or initialize the transcription engine (local Sherpa-ONNX or remote ASR)
async fn get_or_init_sherpa_onnx(
    model: Option<String>,
    provider: Option<String>,
) -> Result<Arc<dyn crate::audio::transcription::provider::TranscriptionProvider>> {
    use crate::audio::transcription::remote_asr_provider::RemoteAsrProvider;

    // Determine if remote ASR should be used:
    // 1) provider is explicitly "remote", or
    // 2) model name starts with "qwen3-asr-remote" (defense in depth)
    let is_remote = provider.as_deref() == Some("remote")
        || model
            .as_deref()
            .map(|m| m.starts_with("qwen3-asr-remote"))
            .unwrap_or(false);

    if is_remote {
        let snapshot = active_remote_snapshot();
        let endpoint = snapshot.endpoint;
        // 离线重识别走独立的「离线远程模型」选择（非流式），与实时转录的流式选择分开。
        // 前端传的是占位名 qwen3-asr-remote（真实选择已持久化到 asr_offline）；
        // 若某路径传了真实模型 id，则直接采用（防御性支持）。
        let model_name = model
            .as_deref()
            .map(|m| m.trim())
            .filter(|m| !m.is_empty() && !m.starts_with("qwen3-asr-remote"))
            .map(|m| m.to_string())
            .unwrap_or(snapshot.offline_model);
        if endpoint.is_empty() {
            // 内置默认地址兜底下实际不可达，保留作防御
            return Err(anyhow!(
                "Remote ASR endpoint not configured. Please set the remote ASR URL in Settings."
            ));
        }
        if model_name.is_empty() {
            return Err(anyhow!(
                "离线语音识别未选择远程模型：请先选择非流式的远程语音识别模型（流式模型不能用于离线重识别）"
            ));
        }
        // 离线字段来自目录的 batch 列表，旧配置回退也先检查 mode。
        // 网关在预扣之前校验真实模式，不从任意型号字符串推断协议。
        info!(
            "Using remote ASR for retranscription: {} (model: {})",
            endpoint, model_name
        );
        let remote_provider =
            RemoteAsrProvider::create_with_model_detection(&endpoint, &model_name, false)
                .await
                .map_err(|e| {
                    anyhow!("Failed to initialize remote ASR for retranscription: {}", e)
                })?;
        info!("Remote ASR health check passed");
        return Ok(Arc::new(remote_provider));
    }

    // Use specified local model, defaulting to "sense-voice"
    let model_name = model.unwrap_or_else(|| "sense-voice".to_string());

    if !crate::sherpa_onnx_engine::commands::sherpa_onnx_is_model_loaded()
        .await
        .unwrap_or(false)
    {
        info!(
            "Auto-loading Sherpa-ONNX model for retranscription: {}",
            model_name
        );
        crate::sherpa_onnx_engine::commands::sherpa_onnx_load_model(model_name)
            .await
            .map_err(|e| anyhow!("Failed to load Sherpa-ONNX model: {}", e))?;
    }

    let engine = crate::sherpa_onnx_engine::commands::get_or_init_engine()
        .map_err(|e| anyhow!("Sherpa-ONNX engine not ready: {}", e))?;
    let sherpa_provider =
        crate::audio::transcription::sherpa_onnx_provider::SherpaOnnxProvider::new(engine);
    Ok(Arc::new(sherpa_provider))
}

fn write_retranscription_metadata(
    folder: &Path,
    meeting_id: &str,
    duration_seconds: f64,
    elapsed_seconds: f64,
    audio_filename: &str,
    model_used: &str,
    warnings: &[String],
    partial: bool,
    missing_ranges: &[MissingRange],
) -> Result<()> {
    let metadata_path = folder.join("metadata.json");
    let now = chrono::Utc::now().to_rfc3339();

    let json = if metadata_path.exists() {
        let existing = std::fs::read_to_string(&metadata_path)?;
        let mut value: serde_json::Value = serde_json::from_str(&existing)?;
        if let Some(obj) = value.as_object_mut() {
            obj.insert("retranscribed_at".to_string(), serde_json::json!(now));
            obj.insert("status".to_string(), serde_json::json!("completed"));
            obj.insert(
                "transcript_file".to_string(),
                serde_json::json!("transcripts_offline.json"),
            );
            obj.insert("source".to_string(), serde_json::json!("offline_asr"));
            // 音频时长与识别耗时（历史页展示「音频 X 分 Y 秒 · 识别用时 Z 秒」）。
            //
            // ⚠️ 2026-09-22 修复：旧实现在「metadata.json 已存在」分支里**从不更新
            // duration_seconds** —— 录音流程写下的 `duration_seconds: 0.0` 会一直留着，
            // 即使这里已经探测到真实时长（364.22s）。用户因此看不到音频长度。
            if duration_seconds > 0.0 {
                obj.insert(
                    "duration_seconds".to_string(),
                    serde_json::json!(duration_seconds),
                );
            }
            if elapsed_seconds > 0.0 {
                obj.insert(
                    "retranscribe_elapsed_seconds".to_string(),
                    serde_json::json!(elapsed_seconds),
                );
            }
            if !model_used.is_empty() {
                obj.insert(
                    "retranscribed_model".to_string(),
                    serde_json::json!(model_used),
                );
            }
            // ⚠️ 2026-09-25 修复：必须**无条件**写入，哪怕 `warnings` 是空数组。
            //
            // 旧实现是 `if !warnings.is_empty() { obj.insert(...) }`，于是：
            //   ① 用 MiMo 识别 → 命中内容审核 → 写下 "MiMo 上游内容审核拦截了 1/2 段音频…"；
            //   ② 换豆包重新识别 → 这次没有告警 → **不覆盖** → 旧告警永久留在 metadata.json；
            //   ③ 历史页每次打开都从 metadata.json 读出来显示 → 用户看到「换模型重识别后
            //      告警还在」，误以为这次也被拦截了（2026-09-25 用户实测反馈）。
            //
            // 「本次没有告警」是正常且最常见的成功情形，恰恰最需要把上一次的清掉。
            // 对比上面几个字段（duration_seconds / model_used）：它们的"空值"只在异常时出现，
            // 所以保留判断无妨；而 warnings 的空值是**正常态**，判断就是错的。
            obj.insert(
                "retranscription_warnings".to_string(),
                serde_json::json!(warnings),
            );
            // P1-4: a partial result (written only when there was no previous
            // draft to protect) must be explicitly flagged. A complete run
            // always clears the previous flags.
            obj.insert(
                "retranscription_partial".to_string(),
                serde_json::json!(partial),
            );
            obj.insert(
                "retranscription_missing_ranges".to_string(),
                serde_json::json!(missing_ranges),
            );
        }
        value
    } else {
        serde_json::json!({
            "version": "1.0",
            "meeting_id": meeting_id,
            "created_at": now,
            "completed_at": now,
            "retranscribed_at": now,
            "duration_seconds": duration_seconds,
            "retranscribe_elapsed_seconds": elapsed_seconds,
            "audio_file": audio_filename,
            "transcript_file": "transcripts_offline.json",
            "status": "completed",
            "source": "retranscription",
            "retranscribed_model": model_used,
            "retranscription_warnings": warnings,
            "retranscription_partial": partial,
            "retranscription_missing_ranges": missing_ranges
        })
    };

    checkpoint::write_json_atomic(&metadata_path, &json)
        .map_err(|e| anyhow!("Failed to write metadata.json: {}", e))?;

    info!("Wrote metadata.json to {}", metadata_path.display());
    Ok(())
}

fn offline_transcripts_payload(
    segments: &[crate::api::TranscriptSegment],
    partial: bool,
    missing_ranges: &[MissingRange],
) -> serde_json::Value {
    serde_json::json!({
        "version": "1.0",
        "source": "offline_asr",
        "last_updated": chrono::Utc::now().to_rfc3339(),
        "partial": partial,
        "missing_ranges": missing_ranges,
        "total_segments": segments.len(),
        "segments": segments.iter().enumerate().map(|(i, s)| {
            serde_json::json!({
                "id": s.id,
                "text": s.text,
                "timestamp": s.timestamp,
                "audio_start_time": s.audio_start_time,
                "audio_end_time": s.audio_end_time,
                "duration": s.duration,
                "speaker": s.speaker,
                "sequence_id": i
            })
        }).collect::<Vec<_>>()
    })
}

/// Write the usable partial result (with missing intervals) to its OWN file so
/// the previous complete transcripts_offline.json / metadata.json stay intact.
fn write_partial_transcripts_json(
    folder: &Path,
    segments: &[crate::api::TranscriptSegment],
    missing_ranges: &[MissingRange],
    failed_chunks: &[usize],
    job_id: &str,
) -> Result<PathBuf> {
    let path = folder.join(PARTIAL_TRANSCRIPTS_FILE);
    let mut json = offline_transcripts_payload(segments, true, missing_ranges);
    if let Some(obj) = json.as_object_mut() {
        obj.insert(
            "failed_chunks".to_string(),
            serde_json::json!(failed_chunks),
        );
        obj.insert("job_id".to_string(), serde_json::json!(job_id));
        obj.insert(
            "preserved_previous_complete_draft".to_string(),
            serde_json::json!(true),
        );
    }
    checkpoint::write_json_atomic(&path, &json)
        .map_err(|e| anyhow!("Failed to write partial transcripts: {}", e))?;
    info!(
        "Wrote partial offline transcripts ({} segments, {} missing ranges) to {}",
        segments.len(),
        missing_ranges.len(),
        path.display()
    );
    Ok(path)
}

/// Write offline ASR transcripts to transcripts_offline.json (separate from realtime transcripts.json)
fn write_offline_transcripts_json(
    folder: &Path,
    segments: &[crate::api::TranscriptSegment],
    partial: bool,
    missing_ranges: &[MissingRange],
) -> Result<()> {
    let transcript_path = folder.join("transcripts_offline.json");
    let json = offline_transcripts_payload(segments, partial, missing_ranges);
    checkpoint::write_json_atomic(&transcript_path, &json)
        .map_err(|e| anyhow!("Failed to write transcripts_offline.json: {}", e))?;
    info!(
        "Wrote transcripts_offline.json with {} segments (partial={}) to {}",
        segments.len(),
        partial,
        transcript_path.display()
    );
    Ok(())
}

// Tauri commands

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetranscriptionStarted {
    pub meeting_id: String,
    pub message: String,
    /// `start_retranscription_command` always returns `Some(non-empty job_id)`
    /// on `Ok` and `Err(stable_code)` on failure; `Option` stays for wire compat.
    #[serde(default)]
    pub job_id: Option<String>,
}

#[tauri::command]
pub async fn start_retranscription_command<R: Runtime>(
    app: AppHandle<R>,
    meeting_id: String,
    meeting_folder_path: String,
    language: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    estimated_rtf: Option<f64>,
) -> Result<RetranscriptionStarted, String> {
    if crate::audio::merge::is_merge_in_progress() {
        return Err("A merge operation is in progress".to_string());
    }

    // Single-item enqueue is atomic: it returns a real persisted job_id or a
    // stable error code, never `Ok` with a missing/empty job_id.
    let job_id = crate::audio::retranscription_queue::enqueue_single(
        &app,
        crate::audio::retranscription_queue::RetranscriptionRequest {
            recording_id: meeting_id.clone(),
            folder_path: meeting_folder_path,
            language,
            model,
            provider,
            estimated_rtf,
            source: Some("manual".to_string()),
        },
    )?;

    Ok(RetranscriptionStarted {
        meeting_id,
        message: "Retranscription queued".to_string(),
        job_id: Some(job_id),
    })
}

#[tauri::command]
pub async fn cancel_retranscription_command<R: Runtime>(
    app: AppHandle<R>,
    recording_id: Option<String>,
) -> Result<(), String> {
    match recording_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        Some(id) => crate::audio::retranscription_queue::cancel_recording(&app, id),
        // Backward compatibility for older callers that did not pass an id.
        None => crate::audio::retranscription_queue::cancel_current(&app),
    }
}

#[tauri::command]
pub async fn is_retranscription_in_progress_command() -> bool {
    crate::audio::retranscription_queue::is_active() || is_retranscription_in_progress()
}

/// Materialize canonical transcript/metadata files and final DB state from the
/// durable recovery sidecar. Performs NO provider call / network request and
/// never re-charges a shard. Idempotent; used after a canonical-output write
/// failure is fixed (or a full-result write failed and the job is still failed).
#[tauri::command]
pub async fn recover_retranscription_outputs_locally<R: Runtime>(
    app: AppHandle<R>,
    job_id: String,
) -> Result<(), String> {
    let state = app
        .try_state::<AppState>()
        .ok_or_else(|| "App state not available".to_string())?;
    let checkpoint_root = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("Failed to resolve app data dir: {}", e))?
        .join(CHECKPOINT_DIR_NAME);
    let recovered_partial =
        recover_retranscription_outputs(state.db_manager.pool(), &checkpoint_root, &job_id)
            .await
            .map_err(|e| e.to_string())?;
    // Files and DB are now durable. Reflect the local outcome in the persisted
    // queue too, so the UI cannot keep offering a recovery button for a sidecar
    // that was already consumed (and a completed full result stops showing as
    // failed). No provider/network work happens here.
    crate::audio::retranscription_queue::mark_outputs_recovered_locally(
        &app,
        &job_id,
        recovered_partial,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serializes the few tests touching the global cancellation flag.
    static CANCEL_FLAG_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 2026-09-25 用户实测回归：**换模型重新识别后，上一次的识别告警仍然显示**。
    ///
    /// 真实场景：先用 MiMo → 命中内容审核 → 写下
    /// "MiMo 上游内容审核拦截了 1/2 段音频…"；再换豆包重识别（这次没有告警）→
    /// 旧实现因为 `if !warnings.is_empty()` **不覆盖**该字段 → 历史页每次从
    /// metadata.json 读出来照旧显示，用户以为这次也被拦截了。
    ///
    /// 这个测试钉住的是：**空告警也必须落盘**（把上一次的清掉）。
    #[test]
    fn empty_warnings_clear_previous_warnings_in_metadata() {
        let dir = tempfile::tempdir().expect("tempdir");
        let folder = dir.path();

        // ① 第一次识别：有告警（模拟 MiMo 内容审核拦截）
        let first = vec!["MiMo 上游内容审核拦截了 1/2 段音频，这部分内容未能识别".to_string()];
        write_retranscription_metadata(
            folder,
            "m1",
            166.0,
            12.0,
            "audio.wav",
            "MiMo-ASR",
            &first,
            false,
            &[],
        )
        .expect("first write");

        let read = |f: &Path| -> Vec<String> {
            let raw = std::fs::read_to_string(f.join("metadata.json")).expect("read metadata");
            let v: serde_json::Value = serde_json::from_str(&raw).expect("parse metadata");
            v.get("retranscription_warnings")
                .and_then(|w| w.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default()
        };
        assert_eq!(read(folder), first, "第一次的告警应落盘");

        // ② 第二次重识别：**没有告警**（换豆包成功）→ 必须把上一次的清掉
        write_retranscription_metadata(
            folder,
            "m1",
            166.0,
            9.0,
            "audio.wav",
            "Doubao-ASR",
            &[],
            false,
            &[],
        )
        .expect("second write");
        assert!(
            read(folder).is_empty(),
            "重新识别无告警时，旧告警必须被清掉，实际 {:?}",
            read(folder)
        );

        // ③ 第三次又有告警 → 正常写回（确认不是"永远写空"）
        let third = vec!["部分分片失败".to_string()];
        write_retranscription_metadata(
            folder,
            "m1",
            166.0,
            11.0,
            "audio.wav",
            "MiMo-ASR",
            &third,
            false,
            &[],
        )
        .expect("third write");
        assert_eq!(read(folder), third, "新告警应正常落盘");

        // ④ 顺带确认：其它字段没有被这次改动带坏（模型名每次都要更新）
        let raw = std::fs::read_to_string(folder.join("metadata.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            v.get("retranscribed_model").and_then(|m| m.as_str()),
            Some("MiMo-ASR")
        );
    }

    #[test]
    fn recoverable_checkpoints_are_not_reported_as_plain_missing_audio() {
        let dir = tempfile::tempdir().expect("tempdir");
        let folder = dir.path();
        std::fs::create_dir(folder.join(".checkpoints")).unwrap();
        let recovery = folder.join(".checkpoints/audio_chunk_000.recovery.wav");
        std::fs::write(&recovery, b"preserved").unwrap();
        let error = find_audio_file(folder).unwrap_err().to_string();
        assert!(error.contains("recoverable"), "{error}");
        assert!(
            error.contains("recover the preserved checkpoints"),
            "{error}"
        );
        assert!(recovery.is_file());
    }

    /// 2026-09-22 用户实测回归：「离线识别进度条到 50% 左右突然结束」。
    ///
    /// 真实数据（53s 音频 / 43.5s 语音 / MiMo）：解码 0.8s、VAD 0.4s、识别 7.5s、保存 ~0.05s。
    /// 旧模型把「保存」按固定 5s 预约 → 保存阶段独占 57% 进度、识别阶段只剩 30%，
    /// 于是识别一结束条子就从 ~43% 跳到 100%。现在保存只留 0.3s 余量 +
    /// 识别用「固定开销 5s + 0.05×语音」估 → 接近完成时条子应已在 90% 以上。
    #[test]
    fn progress_reflects_transcribe_time_not_save_reserve() {
        let est = ProgressEstimator::new(Instant::now(), 52.82, 52.82 * 0.8, 0.05, 5.0);
        est.record_decode_done(0.8);
        est.record_vad_done(0.4);
        est.set_total_speech_sec(43.5);

        // 识别进行中（心跳爬到 95%）：应已接近满格
        let during = est.progress_pct("transcribing", 0.95);
        assert!(during >= 85, "识别接近完成时进度应 ≥85%，实际 {}", during);

        // 分片真正返回后（processed = 全部语音）：不应低于识别结束前太多
        est.record_chunk(43.5, 7.5);
        let after_chunk = est.progress_pct("transcribing", 0.0);
        assert!(after_chunk >= 90, "分片完成后应 ≥90%，实际 {}", after_chunk);

        // 保存阶段只占很小一段，且进度不得回退
        let saving = est.progress_pct("saving", 0.0);
        assert!(
            saving >= after_chunk,
            "进度不得回退：{} → {}",
            after_chunk,
            saving
        );
        assert_eq!(est.progress_pct("complete", 1.0), 100);
    }

    /// 远程模型的耗时模型必须体现「固定开销」：43.5s 语音的 MiMo 实测 7.5s，
    /// 单靠 RTF 会估成 2.6s（心跳提前爬满、ETA 骗人）。
    #[test]
    fn remote_duration_model_includes_fixed_overhead() {
        let mimo = remote_offline_model("mimo-v2.5-asr");
        let e1 = mimo.expected_secs(43.5);
        assert!(
            (6.0..=9.0).contains(&e1),
            "MiMo 43.5s 语音应估 6~9s，实际 {:.1}s",
            e1
        );
        let e2 = mimo.expected_secs(194.0);
        assert!(
            (12.0..=18.0).contains(&e2),
            "MiMo 194s 语音应估 12~18s，实际 {:.1}s",
            e2
        );

        let dg = remote_offline_model("deepgram-nova-3");
        let e3 = dg.expected_secs(174.0);
        assert!(
            (4.0..=9.0).contains(&e3),
            "Deepgram 174s 应估 4~9s，实际 {:.1}s",
            e3
        );
    }

    #[test]
    fn test_create_transcript_segments_empty() {
        let transcripts: Vec<crate::audio::common::TranscriptEntry> = vec![];
        let segments = create_transcript_segments(&transcripts);
        assert!(segments.is_empty());
    }

    #[test]
    fn test_create_transcript_segments_single() {
        let transcripts = vec![crate::audio::common::TranscriptEntry {
            text: "Hello world".to_string(),
            start_ms: 0.0,
            end_ms: 1500.0,
            speaker: String::new(),
        }];
        let segments = create_transcript_segments(&transcripts);

        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].text, "Hello world");
        assert_eq!(segments[0].audio_start_time, Some(0.0));
        assert_eq!(segments[0].audio_end_time, Some(1.5));
        assert_eq!(segments[0].duration, Some(1.5));
    }

    #[test]
    fn test_cancellation_flag() {
        let _flag_guard = CANCEL_FLAG_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        RETRANSCRIPTION_CANCELLED.store(false, Ordering::SeqCst);
        RETRANSCRIPTION_IN_PROGRESS.store(false, Ordering::SeqCst);
        assert!(!is_retranscription_in_progress());
        cancel_retranscription();
        assert!(RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst));
        RETRANSCRIPTION_CANCELLED.store(false, Ordering::SeqCst);
    }

    /// 「停止识别」必须能中断**在途**的长耗时请求：wait_cancelled + select! 是关键。
    /// 旧实现只在整块音频转写结束后才检查取消标记，远程文件转写要跑 60~110s，
    /// 期间点停止完全没反应（2026-09-20 用户实测）。
    #[tokio::test]
    async fn test_wait_cancelled_interrupts_inflight_work() {
        let _flag_guard = CANCEL_FLAG_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        RETRANSCRIPTION_CANCELLED.store(false, Ordering::SeqCst);
        // 模拟一个 30s 的在途远程请求：取消后应远快于 30s 返回
        let started = Instant::now();
        let flag_setter = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            cancel_retranscription();
        });
        let outcome = tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => "completed",
            _ = wait_cancelled() => "cancelled",
        };
        let _ = flag_setter.await;
        assert_eq!(outcome, "cancelled");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "取消应在 200ms 内生效，实测 {:?}",
            started.elapsed()
        );
        RETRANSCRIPTION_CANCELLED.store(false, Ordering::SeqCst);
    }

    #[test]
    fn test_cancelled_error_is_recognized() {
        assert!(is_cancelled_error(&cancelled_error()));
        assert!(!is_cancelled_error(&anyhow!("boom")));
    }

    #[test]
    fn vad_stop_is_classified_as_cancelled_only_when_flag_is_set() {
        let cancelled = map_vad_processing_error("VAD interrupted", true);
        assert!(is_cancelled_error(&cancelled));

        let failure = map_vad_processing_error("invalid audio", false);
        assert!(!is_cancelled_error(&failure));
        assert!(failure.to_string().contains("VAD processing failed"));
        assert!(failure.to_string().contains("invalid audio"));
    }

    // ────────────────────────────────────────────────────────────────────────
    // P0-2: stable logical-shard ids + durable checkpoint resume
    // ────────────────────────────────────────────────────────────────────────

    fn test_fingerprint() -> JobFingerprint {
        JobFingerprint {
            account: Some(account_fingerprint("synthetic-license-A")),
            audio: "audio-0123456789".to_string(),
            model: "doubao-asr".to_string(),
            language: Some("zh".to_string()),
            slicing_version: RETRANSCRIPTION_SLICING_VERSION,
            provider: "remote".to_string(),
        }
    }

    fn test_shard_result(text: &str) -> TranscriptResult {
        TranscriptResult {
            text: text.to_string(),
            confidence: None,
            is_partial: false,
            utterances: Vec::new(),
            warnings: Vec::new(),
        }
    }

    fn three_shard_plan(job_id: &str, fingerprint: &JobFingerprint) -> (Vec<String>, Vec<String>) {
        let inputs: Vec<String> = (0..3)
            .map(|i| {
                shard_input_fingerprint(
                    &fingerprint.audio,
                    &fingerprint.model,
                    &fingerprint.provider,
                    fingerprint.language.as_deref(),
                    fingerprint.slicing_version,
                    i,
                    &[i as f32, 0.5],
                )
            })
            .collect();
        let ids: Vec<String> = (0..3)
            .map(|i| shard_request_id(job_id, 0, i, &inputs[i]))
            .collect();
        (inputs, ids)
    }

    #[test]
    fn interrupted_third_shard_resumes_without_resending_first_two_same_third_id() {
        let dir = tempfile::tempdir().unwrap();
        let store = CheckpointStore::new(dir.path());
        let fingerprint = test_fingerprint();
        let (inputs, ids) = three_shard_plan("job-A", &fingerprint);

        let mut cp = JobCheckpoint::new(
            "job-A",
            "rec-A",
            0,
            fingerprint.clone(),
            &inputs,
            &ids,
            "2026-01-01T00:00:00Z",
        );
        // Recording interrupted during the third shard: 0 and 1 were persisted
        // as completed BEFORE the interruption; 2 is still pending.
        for i in 0..2 {
            cp.shards[i].state = ShardState::Completed;
            cp.shards[i].result = Some(test_shard_result(&format!("cached-{i}")));
        }
        store.save(&cp).unwrap();

        // "process restart": drop everything except the temp directory.
        let reopened = CheckpointStore::new(dir.path());
        let CheckpointLoad::Valid(loaded) = reopened.load("job-A") else {
            panic!("checkpoint should reload after restart");
        };
        let reopened_inputs = inputs.clone();
        let reopened_ids = ids.clone();
        let expectation = CheckpointExpectation {
            job_id: "job-A",
            recording_id: "rec-A",
            fingerprint: &fingerprint,
            input_fingerprints: &reopened_inputs,
            request_ids: &reopened_ids,
        };
        validate_checkpoint(&loaded, &expectation).expect("same identity must validate");

        // First two shards: reuse cached results, never request again.
        for i in 0..2 {
            match shard_action(&loaded, i) {
                Some(ShardAction::Reuse(result)) => {
                    assert_eq!(result.text, format!("cached-{i}"));
                }
                other => panic!("shard {i} must be reused, got {other:?}"),
            }
        }
        // Third shard: same request id as the interrupted attempt (derived from
        // job id + epoch + exact input), so a lost response is replayed free.
        match shard_action(&loaded, 2) {
            Some(ShardAction::Request(request_id)) => {
                assert_eq!(request_id, ids[2]);
                assert_eq!(
                    request_id,
                    shard_request_id("job-A", 0, 2, &inputs[2]),
                    "restart re-derives the exact same id for the same logical shard"
                );
            }
            other => panic!("third shard must be re-requested, got {other:?}"),
        }
    }

    #[test]
    fn response_lost_retry_reuses_same_id_after_failed_checkpoint_reload() {
        let dir = tempfile::tempdir().unwrap();
        let store = CheckpointStore::new(dir.path());
        let fingerprint = test_fingerprint();
        let (inputs, ids) = three_shard_plan("job-lost", &fingerprint);
        let mut cp = JobCheckpoint::new(
            "job-lost",
            "rec-lost",
            0,
            fingerprint.clone(),
            &inputs,
            &ids,
            "2026-01-01T00:00:00Z",
        );
        for i in 0..2 {
            cp.shards[i].state = ShardState::Completed;
            cp.shards[i].result = Some(test_shard_result("ok"));
        }
        // First attempt of shard 2 failed after the gateway may already have
        // settled it (e.g. response lost / connection reset).
        cp.shards[2].state = ShardState::Failed;
        cp.shards[2].error = Some("remote_transport".to_string());
        store.save(&cp).unwrap();

        let CheckpointLoad::Valid(reloaded) = store.load("job-lost") else {
            panic!("checkpoint should reload");
        };
        let expectation = CheckpointExpectation {
            job_id: "job-lost",
            recording_id: "rec-lost",
            fingerprint: &fingerprint,
            input_fingerprints: &inputs,
            request_ids: &ids,
        };
        validate_checkpoint(&reloaded, &expectation).unwrap();
        let Some(ShardAction::Request(retry_id)) = shard_action(&reloaded, 2) else {
            panic!("failed shard must be retried");
        };
        assert_eq!(retry_id, ids[2], "retry must reuse the original request id");
        assert_eq!(shard_action(&reloaded, 0).is_some(), true);
        assert!(matches!(
            shard_action(&reloaded, 0),
            Some(ShardAction::Reuse(_))
        ));
    }

    #[test]
    fn new_explicit_job_gets_new_shard_ids_and_bad_checkpoint_blocks_reuse() {
        let fingerprint = test_fingerprint();
        let (inputs_a, ids_a) = three_shard_plan("job-A", &fingerprint);
        let (inputs_b, ids_b) = three_shard_plan("job-B", &fingerprint);
        assert_eq!(inputs_a, inputs_b, "same audio/model/language/slicer");
        for i in 0..3 {
            assert_ne!(ids_a[i], ids_b[i], "new explicit job must use new ids");
        }

        let cp = JobCheckpoint::new(
            "job-A",
            "rec-A",
            0,
            fingerprint.clone(),
            &inputs_a,
            &ids_a,
            "2026-01-01T00:00:00Z",
        );
        let mut other_fp = fingerprint.clone();
        other_fp.account = Some(account_fingerprint("synthetic-license-B"));
        let expectation = CheckpointExpectation {
            job_id: "job-A",
            recording_id: "rec-A",
            fingerprint: &other_fp,
            input_fingerprints: &inputs_a,
            request_ids: &ids_a,
        };
        assert_eq!(
            validate_checkpoint(&cp, &expectation),
            Err(ResumeBlockReason::AccountMismatch)
        );

        // A confirmed fresh attempt bumps the epoch -> new ids.
        let new_epoch_ids: Vec<String> = (0..3)
            .map(|i| shard_request_id("job-A", 1, i, &inputs_a[i]))
            .collect();
        for i in 0..3 {
            assert_ne!(new_epoch_ids[i], ids_a[i]);
        }
    }

    // ────────────────────────────────────────────────────────────────────────
    // P1-4: real save/commit helper + temp SQLite + real files
    // ────────────────────────────────────────────────────────────────────────

    async fn temp_db_pool(dir: &Path) -> sqlx::SqlitePool {
        let db_path = dir.join("test.sqlite");
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}?mode=rwc", db_path.display()))
            .await
            .expect("open temp sqlite");
        sqlx::query(
            "CREATE TABLE recordings (id TEXT PRIMARY KEY, status TEXT, duration_ms INTEGER, updated_at TEXT, folder_path TEXT, offline_result_status TEXT, offline_missing_ranges TEXT, offline_partial_path TEXT, offline_result_job_id TEXT, offline_result_revision INTEGER NOT NULL DEFAULT 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE transcript_segments (id TEXT PRIMARY KEY, recording_id TEXT, text TEXT, start_ms INTEGER, end_ms INTEGER, speaker TEXT, source TEXT, created_at TEXT, translation TEXT NOT NULL DEFAULT '')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TRIGGER trg_offline_segment_edit_revision AFTER UPDATE OF text, translation ON transcript_segments WHEN OLD.source = 'offline_asr' BEGIN UPDATE recordings SET offline_result_revision = COALESCE(offline_result_revision,0)+1 WHERE id = OLD.recording_id; END",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    fn new_test_segments() -> Vec<crate::api::TranscriptSegment> {
        create_transcript_segments(&[super::super::common::TranscriptEntry {
            text: "新可用片段".to_string(),
            start_ms: 0.0,
            end_ms: 2000.0,
            speaker: "1".to_string(),
        }])
    }

    fn recovery_test_job(
        job_id: &str,
        recording_id: &str,
        folder: &Path,
        status: &str,
        result_status: Option<&str>,
        partial_result_path: Option<&str>,
    ) -> crate::audio::retranscription_queue::RetranscriptionJob {
        crate::audio::retranscription_queue::RetranscriptionJob {
            id: job_id.to_string(),
            recording_id: recording_id.to_string(),
            folder_path: folder.to_string_lossy().to_string(),
            language: Some("auto".to_string()),
            model: Some("doubao-asr".to_string()),
            provider: Some("remote".to_string()),
            estimated_rtf: None,
            source: "manual".to_string(),
            status: status.to_string(),
            error: None,
            pause_reason: None,
            resume_version: 1,
            resume_epoch: 0,
            cancel_requested: false,
            failed_chunks: Vec::new(),
            missing_ranges: Vec::new(),
            partial_result_path: partial_result_path.map(str::to_string),
            result_status: result_status.map(str::to_string),
            redo_scope: None,
            result_id: None,
            attempt_started: true,
            account_binding: None,
            service_binding: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        }
    }

    async fn seed_old_complete_draft(pool: &sqlx::SqlitePool, folder: &Path) {
        sqlx::query("INSERT INTO recordings (id, status, duration_ms, updated_at) VALUES ('rec-partial', 'completed', 10000, 'old')")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO transcript_segments (id, recording_id, text, start_ms, end_ms, speaker, source, created_at) VALUES ('old-offline', 'rec-partial', '旧完整稿', 0, 9000, NULL, 'offline_asr', 'old'), ('rt', 'rec-partial', '实时稿', 0, 1000, NULL, 'realtime', 'old')")
            .execute(pool)
            .await
            .unwrap();
        std::fs::write(
            folder.join("transcripts_offline.json"),
            b"{\"segments\":[\"old\"]}",
        )
        .unwrap();
        std::fs::write(
            folder.join("metadata.json"),
            b"{\"status\":\"completed\",\"retranscribed_at\":\"2026-01-01T00:00:00Z\"}",
        )
        .unwrap();
    }

    #[tokio::test]
    async fn partial_failure_with_old_draft_preserves_db_files_metadata_and_saves_partial_separately(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("recording");
        std::fs::create_dir_all(&folder).unwrap();
        let pool = temp_db_pool(dir.path()).await;
        seed_old_complete_draft(&pool, &folder).await;
        let old_transcript = std::fs::read(folder.join("transcripts_offline.json")).unwrap();
        let old_metadata = std::fs::read(folder.join("metadata.json")).unwrap();
        let segments = new_test_segments();
        let missing = vec![MissingRange {
            start_ms: 5000.0,
            end_ms: 8000.0,
        }];
        assert!(has_previous_offline_draft(&pool, "rec-partial", &folder)
            .await
            .unwrap());

        let outcome = save_offline_transcript_result(
            &pool,
            OfflineSaveRequest {
                recording_id: "rec-partial",
                job_id: "job-partial",
                folder: &folder,
                checkpoint_root: dir.path(),
                segments: &segments,
                duration_seconds: 10.0,
                elapsed_seconds: 1.0,
                audio_filename: "audio.wav",
                model_used: "doubao-asr",
                warnings: &["1 段失败".to_string()],
                is_partial: true,
                missing_ranges: &missing,
                failed_chunks: &[1],
            },
        )
        .await
        .unwrap();

        let OfflineSaveOutcome::PartialPreserved(path) = outcome else {
            panic!("partial result with old draft must be preserved separately");
        };
        assert_eq!(path, folder.join(PARTIAL_TRANSCRIPTS_FILE));
        // DB rows: old offline draft and realtime rows untouched.
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT text, source FROM transcript_segments WHERE recording_id = 'rec-partial' ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![
                ("旧完整稿".to_string(), "offline_asr".to_string()),
                ("实时稿".to_string(), "realtime".to_string()),
            ]
        );
        let status: (String, i64) =
            sqlx::query_as("SELECT status, duration_ms FROM recordings WHERE id = 'rec-partial'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status, ("completed".to_string(), 10000));
        // Old files byte-for-byte untouched.
        assert_eq!(
            std::fs::read(folder.join("transcripts_offline.json")).unwrap(),
            old_transcript
        );
        assert_eq!(
            std::fs::read(folder.join("metadata.json")).unwrap(),
            old_metadata
        );
        // New usable result is available separately with missing intervals.
        let partial: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(partial["partial"], serde_json::json!(true));
        assert_eq!(partial["total_segments"], serde_json::json!(1));
        assert_eq!(
            partial["segments"][0]["text"],
            serde_json::json!("新可用片段")
        );
        assert_eq!(
            partial["missing_ranges"][0]["start_ms"],
            serde_json::json!(5000.0)
        );
        assert_eq!(
            partial["missing_ranges"][0]["end_ms"],
            serde_json::json!(8000.0)
        );
        assert_eq!(partial["failed_chunks"], serde_json::json!([1]));
    }

    #[tokio::test]
    async fn partial_failure_without_old_draft_stores_flagged_partial_result() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("recording");
        std::fs::create_dir_all(&folder).unwrap();
        let pool = temp_db_pool(dir.path()).await;
        sqlx::query("INSERT INTO recordings (id, status, duration_ms, updated_at, folder_path) VALUES ('rec-new', 'pending', 0, 'old', ?)")
            .bind(folder.to_string_lossy().to_string())
            .execute(&pool)
            .await
            .unwrap();
        assert!(!has_previous_offline_draft(&pool, "rec-new", &folder)
            .await
            .unwrap());
        let segments = new_test_segments();
        let missing = vec![MissingRange {
            start_ms: 2000.0,
            end_ms: 4000.0,
        }];
        let outcome = save_offline_transcript_result(
            &pool,
            OfflineSaveRequest {
                recording_id: "rec-new",
                job_id: "job-new",
                folder: &folder,
                checkpoint_root: dir.path(),
                segments: &segments,
                duration_seconds: 10.0,
                elapsed_seconds: 1.0,
                audio_filename: "audio.wav",
                model_used: "doubao-asr",
                warnings: &[],
                is_partial: true,
                missing_ranges: &missing,
                failed_chunks: &[1],
            },
        )
        .await
        .unwrap();
        assert_eq!(outcome, OfflineSaveOutcome::PartialStored);
        let rows: Vec<String> =
            sqlx::query_scalar("SELECT text FROM transcript_segments WHERE recording_id='rec-new' AND source='offline_asr'")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(rows, vec!["新可用片段".to_string()]);
        let transcripts: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(folder.join("transcripts_offline.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(transcripts["partial"], serde_json::json!(true));
        assert_eq!(
            transcripts["missing_ranges"][0]["end_ms"],
            serde_json::json!(4000.0)
        );
        let metadata: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(folder.join("metadata.json")).unwrap())
                .unwrap();
        assert_eq!(metadata["retranscription_partial"], serde_json::json!(true));
        assert_eq!(
            metadata["retranscription_missing_ranges"][0]["start_ms"],
            serde_json::json!(2000.0)
        );
        // Now an old (partial-flagged) draft exists -> the next partial must not
        // overwrite it and goes to the separate partial file.
        assert!(has_previous_offline_draft(&pool, "rec-new", &folder)
            .await
            .unwrap());
        let outcome2 = save_offline_transcript_result(
            &pool,
            OfflineSaveRequest {
                recording_id: "rec-new",
                job_id: "job-new",
                folder: &folder,
                checkpoint_root: dir.path(),
                segments: &segments,
                duration_seconds: 10.0,
                elapsed_seconds: 1.0,
                audio_filename: "audio.wav",
                model_used: "doubao-asr",
                warnings: &[],
                is_partial: true,
                missing_ranges: &missing,
                failed_chunks: &[1],
            },
        )
        .await
        .unwrap();
        assert!(matches!(outcome2, OfflineSaveOutcome::PartialPreserved(_)));

        // A subsequent COMPLETE result replaces the draft and clears partial flags.
        let outcome3 = save_offline_transcript_result(
            &pool,
            OfflineSaveRequest {
                recording_id: "rec-new",
                job_id: "job-new",
                folder: &folder,
                checkpoint_root: dir.path(),
                segments: &segments,
                duration_seconds: 10.0,
                elapsed_seconds: 1.0,
                audio_filename: "audio.wav",
                model_used: "doubao-asr",
                warnings: &[],
                is_partial: false,
                missing_ranges: &[],
                failed_chunks: &[],
            },
        )
        .await
        .unwrap();
        assert_eq!(outcome3, OfflineSaveOutcome::Complete);
        assert!(!folder.join(PARTIAL_TRANSCRIPTS_FILE).exists());
        let metadata: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(folder.join("metadata.json")).unwrap())
                .unwrap();
        assert_eq!(
            metadata["retranscription_partial"],
            serde_json::json!(false)
        );
        assert_eq!(
            metadata["retranscription_missing_ranges"],
            serde_json::json!([])
        );
    }

    // ────────────────────────────────────────────────────────────────────────
    // P1-5: mapped times exported into transcripts_offline.json
    // ────────────────────────────────────────────────────────────────────────

    #[test]
    fn long_silence_mapped_utterance_exports_exact_original_times() {
        let timeline = ChunkTimeline::new(vec![
            TimePiece::new(0.0, 2000.0, 1000.0, 3000.0),
            TimePiece::new(2050.0, 4050.0, 30000.0, 32000.0),
        ]);
        let utterances = vec![crate::audio::transcription::provider::TranscriptUtterance {
            text: "跨段句子".to_string(),
            start_ms: 1500,
            end_ms: 3050,
            speaker: "2".to_string(),
        }];
        let mut entries = map_utterances(&timeline, &utterances, 60_000.0);
        sort_entries(&mut entries);
        assert!(validate_entries(&entries, 60_000.0).is_ok());
        let segments = create_transcript_segments(&entries);
        assert_eq!(segments[0].audio_start_time, Some(2.5));
        assert_eq!(segments[0].audio_end_time, Some(31.0));
        assert_eq!(segments[0].speaker.as_deref(), Some("2"));

        let dir = tempfile::tempdir().unwrap();
        write_offline_transcripts_json(dir.path(), &segments, false, &[]).unwrap();
        let exported: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("transcripts_offline.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            exported["segments"][0]["audio_start_time"],
            serde_json::json!(2.5)
        );
        assert_eq!(
            exported["segments"][0]["audio_end_time"],
            serde_json::json!(31.0)
        );
        assert_eq!(exported["segments"][0]["speaker"], serde_json::json!("2"));
    }

    #[test]
    fn scoped_cancel_signal_cannot_hit_the_next_job() {
        let _flag_guard = CANCEL_FLAG_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        RETRANSCRIPTION_CANCELLED.store(false, Ordering::SeqCst);
        prepare_retranscription_for_job("job-a");
        // A late signal for a different job must not set the flag for job-a.
        cancel_retranscription_for_job("job-b");
        assert!(!RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst));
        // The matching job still gets cancelled.
        cancel_retranscription_for_job("job-a");
        assert!(RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst));
        // The queue promotes job-b: preparing clears the previous attempt flag...
        prepare_retranscription_for_job("job-b");
        assert!(!RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst));
        // ...and a late signal for job-a (e.g. after the old job ended) is ignored.
        cancel_retranscription_for_job("job-a");
        assert!(
            !RETRANSCRIPTION_CANCELLED.load(Ordering::SeqCst),
            "stale cancel signal must not cancel the newly promoted job"
        );
        RETRANSCRIPTION_CANCELLED.store(false, Ordering::SeqCst);
    }

    #[test]
    fn resume_block_reason_codes_are_stable_and_content_free() {
        let cases = [
            (ResumeBlockReason::AccountMismatch, "account_mismatch"),
            (ResumeBlockReason::AudioMismatch, "audio_mismatch"),
            (ResumeBlockReason::ModelMismatch, "model_mismatch"),
            (ResumeBlockReason::LanguageMismatch, "language_mismatch"),
            (
                ResumeBlockReason::SlicingVersionMismatch,
                "slicing_version_mismatch",
            ),
            (
                ResumeBlockReason::CheckpointVersionMismatch,
                "checkpoint_version_mismatch",
            ),
            (ResumeBlockReason::CheckpointCorrupt, "checkpoint_corrupt"),
        ];
        for (reason, code) in cases {
            let error = resume_blocked(reason, "detail-here");
            assert_eq!(resume_block_reason(&error), Some(code));
            assert_eq!(error_category(&error), code);
            assert!(
                !error.to_string().contains("detail-here"),
                "message stays generic"
            );
        }
        assert_eq!(resume_block_reason(&anyhow!("boom")), None);
        assert_eq!(error_category(&cancelled_error()), "cancelled");
    }

    #[test]
    fn stale_cloud_checkpoint_parks_without_modifying_completed_shards() {
        let dir = tempfile::tempdir().unwrap();
        let store = CheckpointStore::new(dir.path());
        let fingerprint = test_fingerprint();
        let (inputs, ids) = three_shard_plan("job-stale", &fingerprint);
        let old = "2026-01-01T00:00:00Z";
        let mut cp = JobCheckpoint::new(
            "job-stale",
            "rec-stale",
            0,
            fingerprint.clone(),
            &inputs,
            &ids,
            old,
        );
        cp.shards[0].state = ShardState::Completed;
        cp.shards[0].result = Some(test_shard_result("kept-result"));
        cp.created_at = old.to_string();
        store.save(&cp).unwrap();

        let now = chrono::DateTime::parse_from_rfc3339("2026-12-19T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        // Init-time check: stale checkpoint -> park code, no request sent.
        assert_eq!(
            checkpoint_auto_resume_block(dir.path(), "job-stale", now, false),
            Some("checkpoint_stale")
        );
        // The checkpoint file, its shard plan and the completed shard result
        // are left intact (the job can be confirmed to start a fresh epoch).
        let CheckpointLoad::Valid(loaded) = store.load("job-stale") else {
            panic!("checkpoint must stay readable");
        };
        assert_eq!(loaded.created_at, old);
        assert_eq!(loaded.shards[0].state, ShardState::Completed);
        assert_eq!(
            loaded.shards[0].result.as_ref().unwrap().text,
            "kept-result"
        );
        assert_eq!(loaded.shards[0].request_id, ids[0]);

        // Within the window the same checkpoint is allowed to auto-resume.
        let mut fresh = loaded.clone();
        fresh.created_at = (now - chrono::Duration::hours(1)).to_rfc3339();
        store.save(&fresh).unwrap();
        assert_eq!(
            checkpoint_auto_resume_block(dir.path(), "job-stale", now, false),
            None
        );

        // Missing checkpoint = new attempt (no old ids to expire).
        assert_eq!(
            checkpoint_auto_resume_block(dir.path(), "never-started", now, false),
            None
        );

        // Unparsable created_at is conservative -> stale.
        let mut bad = loaded;
        bad.created_at = "not-a-date".to_string();
        store.save(&bad).unwrap();
        assert_eq!(
            checkpoint_auto_resume_block(dir.path(), "job-stale", now, false),
            Some("checkpoint_stale")
        );

        // Corrupt JSON keeps the distinct corrupt code (still not runnable).
        std::fs::write(store.path_for("job-corrupt"), b"{broken").unwrap();
        assert_eq!(
            checkpoint_auto_resume_block(dir.path(), "job-corrupt", now, false),
            Some("checkpoint_corrupt")
        );
        // Missing checkpoint: fine for a never-attempted fresh task, but an
        // attempted cloud job must park as checkpoint_missing (never new ids).
        assert_eq!(
            checkpoint_auto_resume_block(dir.path(), "never-attempted", now, false),
            None
        );
        assert_eq!(
            checkpoint_auto_resume_block(dir.path(), "attempted-missing", now, true),
            Some("checkpoint_missing")
        );
    }

    #[tokio::test]
    async fn independent_review_partial_write_error_is_partial_db_and_recovers_without_network() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("recording");
        std::fs::create_dir_all(&folder).unwrap();
        let pool = temp_db_pool(dir.path()).await;
        sqlx::query("INSERT INTO recordings (id, status, duration_ms, updated_at, folder_path) VALUES ('rec-new', 'pending', 0, 'old', ?)")
            .bind(folder.to_string_lossy().to_string())
            .execute(&pool)
            .await
            .unwrap();
        assert!(!has_previous_offline_draft(&pool, "rec-new", &folder)
            .await
            .unwrap());
        let segments = new_test_segments();
        let missing = vec![MissingRange {
            start_ms: 2000.0,
            end_ms: 4000.0,
        }];
        // Canonical targets blocked by same-named directories (review probe).
        std::fs::create_dir(folder.join("transcripts_offline.json")).unwrap();
        std::fs::create_dir(folder.join("metadata.json")).unwrap();
        let checkpoint_root = dir.path().join(CHECKPOINT_DIR_NAME);
        let outcome = save_offline_transcript_result(
            &pool,
            OfflineSaveRequest {
                recording_id: "rec-new",
                job_id: "job-new",
                folder: &folder,
                checkpoint_root: &checkpoint_root,
                segments: &segments,
                duration_seconds: 10.0,
                elapsed_seconds: 1.0,
                audio_filename: "audio.wav",
                model_used: "doubao-asr",
                warnings: &[],
                is_partial: true,
                missing_ranges: &missing,
                failed_chunks: &[1],
            },
        )
        .await;
        // Must never report full success/completed when markers could not be written.
        let outcome = outcome.expect("partial state can still be durably persisted");
        assert!(matches!(outcome, OfflineSaveOutcome::PartialRecoverable(_)));
        let (status, offline_status, ranges_json, partial_path): (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = sqlx::query_as(
            "SELECT status, offline_result_status, offline_missing_ranges, offline_partial_path FROM recordings WHERE id='rec-new'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            status, "partial",
            "must not mark recordings.status completed"
        );
        assert_eq!(offline_status.as_deref(), Some("partial"));
        assert!(ranges_json.as_deref().unwrap_or("").contains("2000"));
        assert!(partial_path
            .unwrap_or_default()
            .contains("partial_recovery"));
        // Sidecar exists and contains usable text + missing intervals.
        let sidecar_path = recovery_sidecar_path(&checkpoint_root, "job-new");
        assert!(sidecar_path.is_file());
        let sidecar: RecoverySidecar =
            serde_json::from_str(&std::fs::read_to_string(&sidecar_path).unwrap()).unwrap();
        assert_eq!(sidecar.segments[0].text, "新可用片段");
        assert_eq!(sidecar.missing_ranges[0].start_ms, 2000.0);
        let _q = crate::audio::retranscription_queue::install_test_queue_ready(
            dir.path().join("queue.json"),
            vec![recovery_test_job(
                "job-new",
                "rec-new",
                &folder,
                "partial",
                Some("recoverable"),
                Some(&sidecar_path.to_string_lossy()),
            )],
        )
        .unwrap();

        // Unblock the canonical targets and recover locally: no provider call is
        // made by this helper (pure file + DB materialization).
        std::fs::remove_dir(folder.join("transcripts_offline.json")).unwrap();
        std::fs::remove_dir(folder.join("metadata.json")).unwrap();
        recover_retranscription_outputs(&pool, &checkpoint_root, "job-new")
            .await
            .unwrap();
        let qjob = crate::audio::retranscription_queue::recovery_job_snapshot("job-new")
            .unwrap()
            .unwrap();
        assert_eq!(qjob.status, "partial");
        assert_eq!(qjob.result_status.as_deref(), Some("partial"));
        assert_eq!(qjob.partial_result_path, None);
        let (status, offline_status): (String, Option<String>) = sqlx::query_as(
            "SELECT status, offline_result_status FROM recordings WHERE id='rec-new'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(status, "partial");
        assert_eq!(offline_status.as_deref(), Some("partial"));
        let transcripts: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(folder.join("transcripts_offline.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(transcripts["partial"], serde_json::json!(true));
        assert_eq!(
            transcripts["segments"][0]["text"],
            serde_json::json!("新可用片段")
        );
        let metadata: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(folder.join("metadata.json")).unwrap())
                .unwrap();
        assert_eq!(metadata["retranscription_partial"], serde_json::json!(true));
        assert!(
            !sidecar_path.exists(),
            "recovery sidecar retired after success"
        );
    }

    #[tokio::test]
    async fn full_result_write_failure_is_not_completed_and_local_recovery_finalizes() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("recording");
        std::fs::create_dir_all(&folder).unwrap();
        let pool = temp_db_pool(dir.path()).await;
        sqlx::query("INSERT INTO recordings (id, status, duration_ms, updated_at, folder_path) VALUES ('rec-full', 'pending', 0, 'old', ?)")
            .bind(folder.to_string_lossy().to_string())
            .execute(&pool)
            .await
            .unwrap();
        let segments = new_test_segments();
        std::fs::create_dir(folder.join("transcripts_offline.json")).unwrap();
        let checkpoint_root = dir.path().join(CHECKPOINT_DIR_NAME);
        let failed = save_offline_transcript_result(
            &pool,
            OfflineSaveRequest {
                recording_id: "rec-full",
                job_id: "job-full",
                folder: &folder,
                checkpoint_root: &checkpoint_root,
                segments: &segments,
                duration_seconds: 10.0,
                elapsed_seconds: 1.0,
                audio_filename: "audio.wav",
                model_used: "doubao-asr",
                warnings: &[],
                is_partial: false,
                missing_ranges: &[],
                failed_chunks: &[],
            },
        )
        .await;
        let failed = failed.expect_err("full result must not be reported complete");
        let recoverable_path = recoverable_output_path(&failed)
            .expect("structured recoverable output error exposes the sidecar path");
        assert_eq!(
            PathBuf::from(&recoverable_path),
            recovery_sidecar_path(&checkpoint_root, "job-full")
        );
        let (status, offline_status): (String, Option<String>) = sqlx::query_as(
            "SELECT status, offline_result_status FROM recordings WHERE id='rec-full'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(status, "pending", "DB must not be marked completed");
        assert_eq!(offline_status, None);
        assert!(recovery_sidecar_path(&checkpoint_root, "job-full").is_file());
        assert!(std::fs::remove_dir(folder.join("transcripts_offline.json")).is_ok());
        let _q = crate::audio::retranscription_queue::install_test_queue_ready(
            dir.path().join("queue.json"),
            vec![recovery_test_job(
                "job-full",
                "rec-full",
                &folder,
                "failed",
                Some("recoverable"),
                Some(&sidecar_path_for_full(&checkpoint_root)),
            )],
        )
        .unwrap();

        recover_retranscription_outputs(&pool, &checkpoint_root, "job-full")
            .await
            .unwrap();
        let qjob = crate::audio::retranscription_queue::recovery_job_snapshot("job-full")
            .unwrap()
            .unwrap();
        assert_eq!(qjob.status, "completed");
        assert_eq!(qjob.result_status.as_deref(), Some("complete"));
        assert_eq!(qjob.partial_result_path, None);
        let (status, offline_status): (String, Option<String>) = sqlx::query_as(
            "SELECT status, offline_result_status FROM recordings WHERE id='rec-full'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(status, "completed");
        assert_eq!(offline_status.as_deref(), Some("complete"));
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT text FROM transcript_segments WHERE recording_id='rec-full' AND source='offline_asr'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows, vec!["新可用片段".to_string()]);
        assert!(!recovery_sidecar_path(&checkpoint_root, "job-full").exists());
    }

    fn sidecar_path_for_full(checkpoint_root: &Path) -> String {
        recovery_sidecar_path(checkpoint_root, "job-full")
            .to_string_lossy()
            .to_string()
    }

    #[test]
    fn binding_mismatch_reports_account_service_language_and_missing_binding() {
        let mut context = RetranscriptionRunContext {
            job_id: "job".to_string(),
            checkpoint_root: PathBuf::from("/tmp/checkpoints"),
            resume_epoch: 0,
            prior_attempt_started: false,
            account_binding: Some("acct-A".to_string()),
            service_binding: Some(ServiceBinding {
                endpoint: "https://gw.example".to_string(),
                provider: "remote".to_string(),
                model: "doubao-asr".to_string(),
                language: Some("zh".to_string()),
                slicing_version: Some(RETRANSCRIPTION_SLICING_VERSION),
            }),
        };
        let service = context.service_binding.clone().unwrap();
        assert_eq!(binding_mismatch_reason(&context, "acct-A", &service), None);
        // A task bound to account A is never submitted under account B.
        assert_eq!(
            binding_mismatch_reason(&context, "acct-B", &service),
            Some(ResumeBlockReason::AccountMismatch)
        );
        let mut changed = service.clone();
        changed.endpoint = "https://other.example".to_string();
        assert_eq!(
            binding_mismatch_reason(&context, "acct-A", &changed),
            Some(ResumeBlockReason::ServiceMismatch)
        );
        let mut changed = service.clone();
        changed.model = "other-model".to_string();
        assert_eq!(
            binding_mismatch_reason(&context, "acct-A", &changed),
            Some(ResumeBlockReason::ServiceMismatch)
        );
        let mut changed = service.clone();
        changed.language = Some("en".to_string());
        assert_eq!(
            binding_mismatch_reason(&context, "acct-A", &changed),
            Some(ResumeBlockReason::LanguageMismatch)
        );
        let mut changed = service.clone();
        changed.slicing_version = Some(RETRANSCRIPTION_SLICING_VERSION + 1);
        assert_eq!(
            binding_mismatch_reason(&context, "acct-A", &changed),
            Some(ResumeBlockReason::SlicingVersionMismatch)
        );
        // Older new-format jobs without a binding are conservative too.
        context.account_binding = None;
        assert_eq!(
            binding_mismatch_reason(&context, "acct-A", &service),
            Some(ResumeBlockReason::AccountMismatch)
        );
        context.account_binding = Some("acct-A".to_string());
        context.service_binding = None;
        assert_eq!(
            binding_mismatch_reason(&context, "acct-A", &service),
            Some(ResumeBlockReason::ServiceMismatch)
        );
    }

    #[test]
    fn completed_shards_survive_crash_before_terminal_persist_and_reuse_all() {
        let dir = tempfile::tempdir().unwrap();
        let store = CheckpointStore::new(dir.path());
        let fingerprint = test_fingerprint();
        let (inputs, ids) = three_shard_plan("job-crash", &fingerprint);
        let mut cp = JobCheckpoint::new(
            "job-crash",
            "rec-crash",
            0,
            fingerprint.clone(),
            &inputs,
            &ids,
            "2026-01-01T00:00:00Z",
        );
        for i in 0..3 {
            cp.shards[i].state = ShardState::Completed;
            cp.shards[i].result = Some(test_shard_result(&format!("result-{i}")));
        }
        store.save(&cp).unwrap();

        // Simulated hard exit AFTER all shards completed / were saved, but BEFORE
        // the queue persisted the terminal completed status (checkpoint untouched).
        let reopened = CheckpointStore::new(dir.path());
        let CheckpointLoad::Valid(loaded) = reopened.load("job-crash") else {
            panic!("checkpoint must survive the crash (no early retire)");
        };
        let expectation = CheckpointExpectation {
            job_id: "job-crash",
            recording_id: "rec-crash",
            fingerprint: &fingerprint,
            input_fingerprints: &inputs,
            request_ids: &ids,
        };
        validate_checkpoint(&loaded, &expectation).unwrap();
        for i in 0..3 {
            match shard_action(&loaded, i) {
                Some(ShardAction::Reuse(result)) => {
                    assert_eq!(result.text, format!("result-{i}"))
                }
                other => panic!("completed shard {i} must be reused, got {other:?}"),
            }
        }
        // Still on disk until the queue's terminal-status-persisted cleanup.
        assert!(matches!(
            reopened.load("job-crash"),
            CheckpointLoad::Valid(_)
        ));
        reopened.remove("job-crash").unwrap();
        assert!(matches!(
            reopened.load("job-crash"),
            CheckpointLoad::Missing
        ));
    }

    #[tokio::test]
    async fn review2_stale_sidecar_after_newer_draft_does_not_overwrite_new_final() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("recording");
        std::fs::create_dir_all(&folder).unwrap();
        let pool = temp_db_pool(dir.path()).await;
        sqlx::query("INSERT INTO recordings (id, status, duration_ms, updated_at, folder_path) VALUES ('rec-full', 'pending', 0, 'old', ?)")
            .bind(folder.to_string_lossy().to_string())
            .execute(&pool)
            .await
            .unwrap();
        let checkpoint_root = dir.path().join(CHECKPOINT_DIR_NAME);
        let segments = new_test_segments();
        std::fs::create_dir(folder.join("transcripts_offline.json")).unwrap();
        let failed = save_offline_transcript_result(
            &pool,
            OfflineSaveRequest {
                recording_id: "rec-full",
                job_id: "job-full",
                folder: &folder,
                checkpoint_root: &checkpoint_root,
                segments: &segments,
                duration_seconds: 10.0,
                elapsed_seconds: 1.0,
                audio_filename: "audio.wav",
                model_used: "doubao-asr",
                warnings: &[],
                is_partial: false,
                missing_ranges: &[],
                failed_chunks: &[],
            },
        )
        .await
        .expect_err("full result must not be reported complete");
        assert!(recoverable_output_path(&failed).is_some());
        std::fs::remove_dir(folder.join("transcripts_offline.json")).unwrap();

        // New task B writes a fresh complete official draft.
        let mut new_segments = new_test_segments();
        new_segments[0].text = "NEW_FINAL".to_string();
        save_offline_transcript_result(
            &pool,
            OfflineSaveRequest {
                recording_id: "rec-full",
                job_id: "job-new",
                folder: &folder,
                checkpoint_root: &checkpoint_root,
                segments: &new_segments,
                duration_seconds: 10.0,
                elapsed_seconds: 1.0,
                audio_filename: "audio.wav",
                model_used: "doubao-asr",
                warnings: &[],
                is_partial: false,
                missing_ranges: &[],
                failed_chunks: &[],
            },
        )
        .await
        .unwrap();

        // Old sidecar A still exists; recovery must refuse without altering B.
        let sidecar = recovery_sidecar_path(&checkpoint_root, "job-full");
        let _q = crate::audio::retranscription_queue::install_test_queue_ready(
            dir.path().join("queue.json"),
            vec![recovery_test_job(
                "job-full",
                "rec-full",
                &folder,
                "failed",
                Some("recoverable"),
                Some(&sidecar.to_string_lossy()),
            )],
        )
        .unwrap();
        let result = recover_retranscription_outputs(&pool, &checkpoint_root, "job-full").await;
        assert!(result.is_err(), "stale recovery must fail, got {result:?}");
        let text: String = sqlx::query_scalar(
            "SELECT text FROM transcript_segments WHERE recording_id='rec-full' AND source='offline_asr'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let saved = std::fs::read_to_string(folder.join("transcripts_offline.json")).unwrap();
        assert_eq!(text, "NEW_FINAL");
        assert!(saved.contains("NEW_FINAL"));
        let qjob = crate::audio::retranscription_queue::recovery_job_snapshot("job-full")
            .unwrap()
            .unwrap();
        assert_eq!(
            qjob.result_status.as_deref(),
            Some("recoverable"),
            "a conflict keeps the new result recoverable/findable; it must not hide it as stale"
        );
        assert!(qjob.partial_result_path.is_some());
        assert!(
            sidecar.exists(),
            "conflict sidecar is not consumed over newer data"
        );
    }

    #[tokio::test]
    async fn review2_user_edit_or_translation_after_sidecar_makes_recovery_stale() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("recording");
        std::fs::create_dir_all(&folder).unwrap();
        let pool = temp_db_pool(dir.path()).await;
        sqlx::query("INSERT INTO recordings (id, status, duration_ms, updated_at, folder_path) VALUES ('rec-edit', 'pending', 0, 'old', ?)")
            .bind(folder.to_string_lossy().to_string())
            .execute(&pool)
            .await
            .unwrap();
        let checkpoint_root = dir.path().join(CHECKPOINT_DIR_NAME);
        let missing = vec![MissingRange {
            start_ms: 2000.0,
            end_ms: 4000.0,
        }];
        let segments = new_test_segments();
        std::fs::create_dir(folder.join("transcripts_offline.json")).unwrap();
        std::fs::create_dir(folder.join("metadata.json")).unwrap();
        let outcome = save_offline_transcript_result(
            &pool,
            OfflineSaveRequest {
                recording_id: "rec-edit",
                job_id: "job-edit",
                folder: &folder,
                checkpoint_root: &checkpoint_root,
                segments: &segments,
                duration_seconds: 10.0,
                elapsed_seconds: 1.0,
                audio_filename: "audio.wav",
                model_used: "doubao-asr",
                warnings: &[],
                is_partial: true,
                missing_ranges: &missing,
                failed_chunks: &[1],
            },
        )
        .await
        .unwrap();
        assert!(matches!(outcome, OfflineSaveOutcome::PartialRecoverable(_)));
        let sidecar = recovery_sidecar_path(&checkpoint_root, "job-edit");
        std::fs::remove_dir(folder.join("transcripts_offline.json")).unwrap();
        std::fs::remove_dir(folder.join("metadata.json")).unwrap();

        // User edits offline text + translation after the partial was saved.
        sqlx::query("UPDATE transcript_segments SET text='USER_EDIT', translation='USER_TR' WHERE recording_id='rec-edit' AND source='offline_asr'")
            .execute(&pool)
            .await
            .unwrap();
        let _q = crate::audio::retranscription_queue::install_test_queue_ready(
            dir.path().join("queue.json"),
            vec![recovery_test_job(
                "job-edit",
                "rec-edit",
                &folder,
                "partial",
                Some("recoverable"),
                Some(&sidecar.to_string_lossy()),
            )],
        )
        .unwrap();
        let result = recover_retranscription_outputs(&pool, &checkpoint_root, "job-edit").await;
        assert!(
            result.is_err(),
            "user-edited official result must not be overwritten"
        );
        let (text, translation): (String, String) = sqlx::query_as(
            "SELECT text, translation FROM transcript_segments WHERE recording_id='rec-edit' AND source='offline_asr'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(text, "USER_EDIT");
        assert_eq!(translation, "USER_TR");
        assert!(!folder.join("transcripts_offline.json").exists());
    }

    #[tokio::test]
    async fn recovery_reentrant_after_queue_persist_failure_finishes_idempotently() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("recording");
        std::fs::create_dir_all(&folder).unwrap();
        let pool = temp_db_pool(dir.path()).await;
        sqlx::query("INSERT INTO recordings (id, status, duration_ms, updated_at, folder_path) VALUES ('rec-re', 'pending', 0, 'old', ?)")
            .bind(folder.to_string_lossy().to_string())
            .execute(&pool)
            .await
            .unwrap();
        let checkpoint_root = dir.path().join(CHECKPOINT_DIR_NAME);
        let segments = new_test_segments();
        std::fs::create_dir(folder.join("transcripts_offline.json")).unwrap();
        let failed = save_offline_transcript_result(
            &pool,
            OfflineSaveRequest {
                recording_id: "rec-re",
                job_id: "job-re",
                folder: &folder,
                checkpoint_root: &checkpoint_root,
                segments: &segments,
                duration_seconds: 10.0,
                elapsed_seconds: 1.0,
                audio_filename: "audio.wav",
                model_used: "doubao-asr",
                warnings: &[],
                is_partial: false,
                missing_ranges: &[],
                failed_chunks: &[],
            },
        )
        .await
        .expect_err("full result must not be complete");
        assert!(recoverable_output_path(&failed).is_some());
        std::fs::remove_dir(folder.join("transcripts_offline.json")).unwrap();
        let sidecar = recovery_sidecar_path(&checkpoint_root, "job-re");
        let queue_path = dir.path().join("queue.json");
        let _q = crate::audio::retranscription_queue::install_test_queue_ready(
            queue_path.clone(),
            vec![recovery_test_job(
                "job-re",
                "rec-re",
                &folder,
                "failed",
                Some("recoverable"),
                Some(&sidecar.to_string_lossy()),
            )],
        )
        .unwrap();

        // Simulate queue persistence failure AFTER materialize: point the
        // queue snapshot at an unwritable location.
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        crate::audio::retranscription_queue::set_test_queue_file_path(blocker.join("queue.json"));
        let first = recover_retranscription_outputs(&pool, &checkpoint_root, "job-re").await;
        assert!(first.is_err(), "queue persist failure must surface");
        assert!(
            sidecar.exists(),
            "sidecar must remain until queue is durable"
        );
        // DB was materialized by this job (owner) and queue still recoverable.
        let (text, offline_status, owner): (String, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT s.text, r.offline_result_status, r.offline_result_job_id FROM transcript_segments s JOIN recordings r ON r.id=s.recording_id WHERE s.recording_id='rec-re' AND s.source='offline_asr'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(text, "新可用片段");
        assert_eq!(offline_status.as_deref(), Some("complete"));
        assert_eq!(owner.as_deref(), Some("job-re"));
        let qjob = crate::audio::retranscription_queue::recovery_job_snapshot("job-re")
            .unwrap()
            .unwrap();
        assert_eq!(qjob.result_status.as_deref(), Some("recoverable"));

        // Restore queue path (simulated restart readiness) and click again:
        // no network/provider needed; finishes queue update + consumes sidecar.
        crate::audio::retranscription_queue::set_test_queue_file_path(queue_path.clone());
        recover_retranscription_outputs(&pool, &checkpoint_root, "job-re")
            .await
            .unwrap();
        let qjob = crate::audio::retranscription_queue::recovery_job_snapshot("job-re")
            .unwrap()
            .unwrap();
        assert_eq!(qjob.status, "completed");
        assert_eq!(qjob.result_status.as_deref(), Some("complete"));
        assert!(!sidecar.exists());
        // Duplicate click after success: idempotent Ok(false), no error.
        assert_eq!(
            recover_retranscription_outputs(&pool, &checkpoint_root, "job-re")
                .await
                .unwrap(),
            false
        );
    }

    // ────────────────────────────────────────────────────────────────────────
    // Joint queue -> executor -> real RemoteAsrProvider -> local HTTP mock
    // gateway tests (no real network / credentials / charges).
    // ────────────────────────────────────────────────────────────────────────
    #[derive(Clone, Debug, PartialEq)]
    enum MockGatewayAction {
        Success,
        LoseSettled,
        Block,
        Expired409,
    }

    struct MockGatewayState {
        requests: Vec<String>,
        settled: std::collections::HashMap<String, String>,
        charges: usize,
        expired_hits: usize,
        actions: std::collections::VecDeque<MockGatewayAction>,
    }

    struct MockGateway {
        endpoint: String,
        state: std::sync::Arc<std::sync::Mutex<MockGatewayState>>,
    }

    impl MockGateway {
        fn start(actions: Vec<MockGatewayAction>) -> Self {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let state = std::sync::Arc::new(std::sync::Mutex::new(MockGatewayState {
                requests: Vec::new(),
                settled: std::collections::HashMap::new(),
                charges: 0,
                expired_hits: 0,
                actions: actions.into(),
            }));
            let st = state.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { continue };
                    let st = st.clone();
                    std::thread::spawn(move || handle_mock_gateway(stream, st));
                }
            });
            Self {
                endpoint: format!("http://{}", addr),
                state,
            }
        }

        fn requests(&self) -> Vec<String> {
            self.state.lock().unwrap().requests.clone()
        }
        fn charges(&self) -> usize {
            self.state.lock().unwrap().charges
        }
        fn expired_hits(&self) -> usize {
            self.state.lock().unwrap().expired_hits
        }
    }

    fn write_mock_http(stream: &mut std::net::TcpStream, status: u16, body: &str, replay: bool) {
        use std::io::Write as _;
        let reason = if status == 200 { "OK" } else { "Conflict" };
        let mut resp = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            status,
            reason,
            body.len()
        );
        if replay {
            resp.push_str("X-Idempotent-Replay: 1\r\n");
        }
        resp.push_str("\r\n");
        resp.push_str(body);
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.flush();
    }

    fn handle_mock_gateway(
        mut stream: std::net::TcpStream,
        state: std::sync::Arc<std::sync::Mutex<MockGatewayState>>,
    ) {
        use std::io::Read as _;
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
        let mut buf: Vec<u8> = Vec::new();
        let mut header_done: Option<usize> = None;
        let mut content_len = 0usize;
        loop {
            let mut tmp = [0u8; 4096];
            match stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if header_done.is_none() {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_done = Some(pos + 4);
                            let head = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
                            for line in head.lines() {
                                if let Some(v) = line.strip_prefix("content-length:") {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                    if let Some(h) = header_done {
                        if buf.len() >= h + content_len {
                            break;
                        }
                    }
                }
                Err(_) => break,
            }
        }
        let head_end = header_done.unwrap_or(buf.len());
        let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
        let request_id = head
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("x-vox-request-id") {
                    Some(v.trim().to_string())
                } else {
                    None
                }
            })
            .unwrap_or_default();
        let (action, body) = {
            let mut st = state.lock().unwrap();
            st.requests.push(request_id.clone());
            if let Some(body) = st.settled.get(&request_id).cloned() {
                drop(st);
                write_mock_http(&mut stream, 200, &body, true);
                return;
            }
            let action = st.actions.pop_front().unwrap_or(MockGatewayAction::Success);
            let mut response_body = None;
            match action {
                MockGatewayAction::Success | MockGatewayAction::LoseSettled => {
                    let b = format!(
                        "{{\"text\":\"ok-{}\",\"utterances\":[],\"warnings\":[]}}",
                        request_id
                    );
                    st.settled.insert(request_id.clone(), b.clone());
                    st.charges += 1;
                    if action == MockGatewayAction::Success {
                        response_body = Some(b);
                    }
                }
                MockGatewayAction::Expired409 => {
                    st.expired_hits += 1;
                    response_body = Some(
                        "{\"error\":{\"type\":\"idempotency_result_expired\",\"message\":\"expired\"}}"
                            .to_string(),
                    );
                }
                MockGatewayAction::Block => {
                    response_body = None;
                }
            }
            (action, response_body)
        };
        match action {
            MockGatewayAction::Success => {
                write_mock_http(&mut stream, 200, body.as_deref().unwrap_or("{}"), false)
            }
            MockGatewayAction::LoseSettled => {
                // Settled + charged above, but the response is lost (close hard).
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
            MockGatewayAction::Expired409 => {
                write_mock_http(&mut stream, 409, body.as_deref().unwrap_or("{}"), false)
            }
            MockGatewayAction::Block => {
                // Hold the connection so the executor can be cancelled mid-shard.
                std::thread::sleep(std::time::Duration::from_secs(3));
            }
        }
    }

    struct JointFixture {
        _queue: crate::audio::retranscription_queue::TestQueueGuard,
        job_id: String,
        recording_id: String,
        context: RetranscriptionRunContext,
        chunks: Vec<PreparedChunk>,
        fingerprint: JobFingerprint,
        input_fps: Vec<String>,
        request_ids: Vec<String>,
        checkpoint: JobCheckpoint,
        store: CheckpointStore,
        language: Option<String>,
    }

    fn joint_fixture(tmp: &Path, endpoint: &str) -> JointFixture {
        crate::audio::retranscription::set_test_remote_env(Some(TestRemoteEnv {
            license: "license-A".to_string(),
            endpoint: endpoint.to_string(),
            offline_model: "doubao-asr".to_string(),
            enabled: true,
        }));
        let queue = crate::audio::retranscription_queue::install_test_queue_ready(
            tmp.join("queue.json"),
            Vec::new(),
        )
        .unwrap();
        let folder = tmp.join("recording");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("audio.wav"),
            b"RIFF\x24\x00\x00\x00WAVEjoint-audio",
        )
        .unwrap();
        let req = crate::audio::retranscription_queue::RetranscriptionRequest {
            recording_id: "rec-joint".to_string(),
            folder_path: folder.to_string_lossy().to_string(),
            language: Some("auto".to_string()),
            model: Some("doubao-asr".to_string()),
            provider: Some("remote".to_string()),
            estimated_rtf: None,
            source: Some("manual".to_string()),
        };
        let started = crate::audio::retranscription_queue::joint_enqueue_and_promote(req).unwrap();
        let job = started.job;
        let root = started.checkpoint_root;
        let prior = started.prior_attempt_started;
        assert!(!prior, "fresh job must have no prior attempt");
        let context = RetranscriptionRunContext {
            job_id: job.id.clone(),
            checkpoint_root: root.clone(),
            resume_epoch: job.resume_epoch,
            prior_attempt_started: prior,
            account_binding: job.account_binding.clone(),
            service_binding: job.service_binding.clone(),
        };
        let chunks: Vec<PreparedChunk> = (0..3)
            .map(|i| {
                single_piece_chunk(
                    vec![0.02f32; 1600],
                    1000.0 + i as f64 * 2000.0,
                    2000.0 + i as f64 * 2000.0,
                )
            })
            .collect();
        let language = context
            .service_binding
            .as_ref()
            .and_then(|b| b.language.clone());
        let fingerprint = JobFingerprint {
            account: context.account_binding.clone(),
            audio: audio_file_fingerprint(&folder.join("audio.wav")).unwrap(),
            model: "doubao-asr".to_string(),
            language: language.clone(),
            slicing_version: RETRANSCRIPTION_SLICING_VERSION,
            provider: "remote".to_string(),
        };
        let input_fps: Vec<String> = chunks
            .iter()
            .enumerate()
            .map(|(i, c)| {
                shard_input_fingerprint(
                    &fingerprint.audio,
                    &fingerprint.model,
                    &fingerprint.provider,
                    fingerprint.language.as_deref(),
                    fingerprint.slicing_version,
                    i,
                    &c.samples,
                )
            })
            .collect();
        let request_ids: Vec<String> = input_fps
            .iter()
            .enumerate()
            .map(|(i, fp)| shard_request_id(&job.id, context.resume_epoch, i, fp))
            .collect();
        let store = CheckpointStore::new(&root);
        let expectation = CheckpointExpectation {
            job_id: &job.id,
            recording_id: "rec-joint",
            fingerprint: &fingerprint,
            input_fingerprints: &input_fps,
            request_ids: &request_ids,
        };
        let checkpoint = prepare_checkpoint_for_attempt(
            &store,
            &context,
            &expectation,
            "rec-joint",
            &fingerprint,
            &input_fps,
            &request_ids,
            true,
        )
        .unwrap();
        JointFixture {
            _queue: queue,
            job_id: job.id,
            recording_id: "rec-joint".to_string(),
            context,
            chunks,
            fingerprint,
            input_fps,
            request_ids,
            checkpoint,
            store,
            language,
        }
    }

    fn joint_pinned(fixture: &JointFixture, endpoint: &str) -> PinnedRemoteConfig {
        PinnedRemoteConfig {
            api_base: format!("{}/v1", endpoint.trim_end_matches('/')),
            account_fingerprint: fixture.context.account_binding.clone().unwrap(),
            license: "license-A".to_string(),
        }
    }

    async fn run_joint_shards(
        fixture: &JointFixture,
        app: &tauri::AppHandle<tauri::test::MockRuntime>,
        provider: &dyn TranscriptionProvider,
        pinned: &PinnedRemoteConfig,
        context: &RetranscriptionRunContext,
        request_ids: &[String],
        checkpoint: &mut JobCheckpoint,
    ) -> (
        Result<()>,
        Vec<super::super::common::TranscriptEntry>,
        Vec<String>,
        Vec<String>,
    ) {
        let estimator = ProgressEstimator::new(Instant::now(), 10.0, 8.0, 0.2, 0.1);
        let mut all = Vec::new();
        let mut failures = Vec::new();
        let mut warnings = Vec::new();
        let loop_ctx = ShardLoopContext {
            app,
            meeting_id: &fixture.recording_id,
            estimator: &estimator,
            chunks: &fixture.chunks,
            chunks_count: fixture.chunks.len(),
            source_audio_duration_ms: 100_000.0,
            is_remote: true,
            context,
            language: &fixture.language,
            model: Some("doubao-asr"),
            provider: Some("remote"),
            pinned_remote: Some(pinned),
            transcription_provider: provider,
            checkpoint_store: &fixture.store,
            shard_request_ids: request_ids,
        };
        let result = transcribe_main_shards(
            &loop_ctx,
            checkpoint,
            &mut all,
            &mut failures,
            &mut warnings,
        )
        .await;
        (result, all, failures, warnings)
    }

    #[tokio::test]
    async fn joint_fresh_cloud_shard_sent_once_with_exact_request_id() {
        let _cancel_flag_guard = CANCEL_FLAG_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let gateway = MockGateway::start(Vec::new());
        let mut fixture = joint_fixture(tmp.path(), &gateway.endpoint);
        let pinned = joint_pinned(&fixture, &gateway.endpoint);
        let provider =
            crate::audio::transcription::remote_asr_provider::RemoteAsrProvider::new_local_mock(
                format!("{}/v1", gateway.endpoint),
                "doubao-asr".to_string(),
            );
        let app = tauri::test::mock_app();
        let handle = app.handle().clone();
        prepare_retranscription_for_job(&fixture.job_id);
        let mut checkpoint = fixture.checkpoint.clone();
        let (result, all, failures, _) = run_joint_shards(
            &fixture,
            &handle,
            &provider,
            &pinned,
            &fixture.context,
            &fixture.request_ids,
            &mut checkpoint,
        )
        .await;
        assert!(result.is_ok(), "{result:?}");
        assert!(failures.is_empty());
        assert_eq!(
            gateway.requests(),
            fixture.request_ids,
            "each shard request id sent exactly once"
        );
        assert_eq!(gateway.charges(), 3);
        assert_eq!(all.len(), 3);
        assert!(all[0].text.starts_with("ok-"));
        assert!(checkpoint
            .shards
            .iter()
            .all(|s| s.state == ShardState::Completed));
        set_test_remote_env(None);
    }

    #[tokio::test]
    async fn joint_third_shard_interrupt_restart_reuses_two_and_same_third_id() {
        let _cancel_flag_guard = CANCEL_FLAG_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let gateway = MockGateway::start(vec![
            MockGatewayAction::Success,
            MockGatewayAction::Success,
            MockGatewayAction::Block,
            MockGatewayAction::Success,
        ]);
        let mut fixture = joint_fixture(tmp.path(), &gateway.endpoint);
        let pinned = joint_pinned(&fixture, &gateway.endpoint);
        let provider =
            crate::audio::transcription::remote_asr_provider::RemoteAsrProvider::new_local_mock(
                format!("{}/v1", gateway.endpoint),
                "doubao-asr".to_string(),
            );
        let app = tauri::test::mock_app();
        let handle = app.handle().clone();
        prepare_retranscription_for_job(&fixture.job_id);
        let job_id = fixture.job_id.clone();
        let state = gateway.state.clone();
        let watcher = std::thread::spawn(move || {
            for _ in 0..1000 {
                if state.lock().unwrap().requests.len() >= 3 {
                    crate::audio::retranscription::cancel_retranscription_for_job(&job_id);
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        });
        let mut checkpoint = fixture.checkpoint.clone();
        let (result, _, _, _) = run_joint_shards(
            &fixture,
            &handle,
            &provider,
            &pinned,
            &fixture.context,
            &fixture.request_ids,
            &mut checkpoint,
        )
        .await;
        assert!(
            result.is_err(),
            "third shard interruption must stop the run"
        );
        assert!(is_cancelled_error(&result.unwrap_err()));
        watcher.join().unwrap();
        assert_eq!(gateway.requests(), fixture.request_ids);
        let CheckpointLoad::Valid(reloaded) = fixture.store.load(&fixture.job_id) else {
            panic!("checkpoint should survive restart");
        };
        assert_eq!(reloaded.shards[0].state, ShardState::Completed);
        assert_eq!(reloaded.shards[1].state, ShardState::Completed);
        assert_eq!(reloaded.shards[2].state, ShardState::Pending);

        // Simulated restart: same context/epoch, dispatch already existed ->
        // prior_attempt_started=true; first two must be Reuse (no requests).
        let mut restarted_ctx = fixture.context.clone();
        restarted_ctx.prior_attempt_started = true;
        prepare_retranscription_for_job(&fixture.job_id);
        let mut checkpoint2 = reloaded;
        let (result2, all2, failures2, _) = run_joint_shards(
            &fixture,
            &handle,
            &provider,
            &pinned,
            &restarted_ctx,
            &fixture.request_ids,
            &mut checkpoint2,
        )
        .await;
        assert!(result2.is_ok(), "{result2:?}");
        assert!(failures2.is_empty());
        assert_eq!(all2.len(), 3);
        let mut expected = fixture.request_ids.clone();
        expected.push(fixture.request_ids[2].clone());
        assert_eq!(
            gateway.requests(),
            expected,
            "first two shards must not be resent; third retries with the same id"
        );
        assert_eq!(gateway.charges(), 3);
        set_test_remote_env(None);
    }

    #[tokio::test]
    async fn joint_settled_response_lost_retry_same_id_replays_without_double_charge() {
        let _cancel_flag_guard = CANCEL_FLAG_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let gateway = MockGateway::start(vec![MockGatewayAction::LoseSettled]);
        let mut fixture = joint_fixture(tmp.path(), &gateway.endpoint);
        let pinned = joint_pinned(&fixture, &gateway.endpoint);
        let provider =
            crate::audio::transcription::remote_asr_provider::RemoteAsrProvider::new_local_mock(
                format!("{}/v1", gateway.endpoint),
                "doubao-asr".to_string(),
            );
        let app = tauri::test::mock_app();
        let handle = app.handle().clone();
        prepare_retranscription_for_job(&fixture.job_id);
        let mut checkpoint = fixture.checkpoint.clone();
        let (result, all, failures, _) = run_joint_shards(
            &fixture,
            &handle,
            &provider,
            &pinned,
            &fixture.context,
            &fixture.request_ids,
            &mut checkpoint,
        )
        .await;
        assert!(result.is_ok(), "{result:?}");
        assert!(failures.is_empty());
        assert_eq!(all.len(), 3);
        let reqs = gateway.requests();
        assert_eq!(reqs[0], fixture.request_ids[0]);
        assert_eq!(
            reqs[1], fixture.request_ids[0],
            "retry must reuse the same id"
        );
        assert_eq!(&reqs[2..], &fixture.request_ids[1..]);
        assert_eq!(
            gateway.charges(),
            3,
            "settled lost response must not be charged twice"
        );
        set_test_remote_env(None);
    }

    #[tokio::test]
    async fn joint_409_result_expired_parks_without_retry_then_new_epoch_sends_new_ids() {
        let _cancel_flag_guard = CANCEL_FLAG_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let gateway = MockGateway::start(vec![MockGatewayAction::Expired409]);
        let mut fixture = joint_fixture(tmp.path(), &gateway.endpoint);
        let pinned = joint_pinned(&fixture, &gateway.endpoint);
        let provider =
            crate::audio::transcription::remote_asr_provider::RemoteAsrProvider::new_local_mock(
                format!("{}/v1", gateway.endpoint),
                "doubao-asr".to_string(),
            );
        let app = tauri::test::mock_app();
        let handle = app.handle().clone();
        prepare_retranscription_for_job(&fixture.job_id);
        let mut checkpoint = fixture.checkpoint.clone();
        let (result, _, _, _) = run_joint_shards(
            &fixture,
            &handle,
            &provider,
            &pinned,
            &fixture.context,
            &fixture.request_ids,
            &mut checkpoint,
        )
        .await;
        let err = result.expect_err("409 result_expired must not auto retry");
        assert_eq!(resume_block_reason(&err), Some("result_expired"));
        assert_eq!(
            gateway.requests(),
            vec![fixture.request_ids[0].clone()],
            "no automatic retry/new id"
        );
        assert_eq!(gateway.charges(), 0);
        assert_eq!(gateway.expired_hits(), 1);

        // Explicit confirmation: new epoch, discard old checkpoint -> new ids.
        fixture.context.resume_epoch += 1;
        fixture.context.prior_attempt_started = false;
        fixture.store.remove(&fixture.job_id).unwrap();
        let new_ids: Vec<String> = fixture
            .input_fps
            .iter()
            .enumerate()
            .map(|(i, fp)| shard_request_id(&fixture.job_id, fixture.context.resume_epoch, i, fp))
            .collect();
        for (old, new) in fixture.request_ids.iter().zip(new_ids.iter()) {
            assert_ne!(old, new);
        }
        let expectation = CheckpointExpectation {
            job_id: &fixture.job_id,
            recording_id: "rec-joint",
            fingerprint: &fixture.fingerprint,
            input_fingerprints: &fixture.input_fps,
            request_ids: &new_ids,
        };
        let mut checkpoint2 = prepare_checkpoint_for_attempt(
            &fixture.store,
            &fixture.context,
            &expectation,
            "rec-joint",
            &fixture.fingerprint,
            &fixture.input_fps,
            &new_ids,
            true,
        )
        .unwrap();
        prepare_retranscription_for_job(&fixture.job_id);
        let (result2, all2, failures2, _) = run_joint_shards(
            &fixture,
            &handle,
            &provider,
            &pinned,
            &fixture.context,
            &new_ids,
            &mut checkpoint2,
        )
        .await;
        assert!(result2.is_ok(), "{result2:?}");
        assert!(failures2.is_empty());
        assert_eq!(all2.len(), 3);
        let after = gateway.requests();
        assert_eq!(after.len(), 4);
        assert_eq!(&after[1..], &new_ids[..], "confirmed epoch sends new ids");
        assert_eq!(gateway.charges(), 3);
        set_test_remote_env(None);
    }

    /// Provider wrapper that flips the test account to B after the first
    /// successful shard, to prove the next shard validation blocks before send.
    struct SwitchAfterFirstProvider {
        inner: crate::audio::transcription::remote_asr_provider::RemoteAsrProvider,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl TranscriptionProvider for SwitchAfterFirstProvider {
        async fn transcribe(
            &self,
            audio: Vec<f32>,
            language: Option<String>,
        ) -> Result<TranscriptResult, TranscriptionError> {
            self.transcribe_with_request_id(audio, language, None).await
        }
        async fn transcribe_with_request_id(
            &self,
            audio: Vec<f32>,
            language: Option<String>,
            request_id: Option<&str>,
        ) -> Result<TranscriptResult, TranscriptionError> {
            self.transcribe_pinned(audio, language, request_id, None)
                .await
        }
        async fn transcribe_pinned(
            &self,
            audio: Vec<f32>,
            language: Option<String>,
            request_id: Option<&str>,
            pinned: Option<&PinnedRemoteConfig>,
        ) -> Result<TranscriptResult, TranscriptionError> {
            let r = self
                .inner
                .transcribe_pinned(audio, language, request_id, pinned)
                .await;
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if r.is_ok() {
                if let Some(p) = pinned {
                    set_test_remote_env(Some(TestRemoteEnv {
                        license: "license-B".to_string(),
                        endpoint: p.api_base.trim_end_matches("/v1").to_string(),
                        offline_model: "doubao-asr".to_string(),
                        enabled: true,
                    }));
                }
            }
            r
        }
        async fn is_model_loaded(&self) -> bool {
            true
        }
        async fn get_current_model(&self) -> Option<String> {
            Some("doubao-asr".to_string())
        }
        fn provider_name(&self) -> &'static str {
            "remote"
        }
    }

    #[tokio::test]
    async fn joint_account_switch_mid_job_never_sends_a_shard_to_b() {
        let _cancel_flag_guard = CANCEL_FLAG_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let gateway = MockGateway::start(Vec::new());
        let mut fixture = joint_fixture(tmp.path(), &gateway.endpoint);
        let pinned = joint_pinned(&fixture, &gateway.endpoint);
        let provider = SwitchAfterFirstProvider {
            inner:
                crate::audio::transcription::remote_asr_provider::RemoteAsrProvider::new_local_mock(
                    format!("{}/v1", gateway.endpoint),
                    "doubao-asr".to_string(),
                ),
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let app = tauri::test::mock_app();
        let handle = app.handle().clone();
        prepare_retranscription_for_job(&fixture.job_id);
        let mut checkpoint = fixture.checkpoint.clone();
        let (result, _, _, _) = run_joint_shards(
            &fixture,
            &handle,
            &provider,
            &pinned,
            &fixture.context,
            &fixture.request_ids,
            &mut checkpoint,
        )
        .await;
        let err = result.expect_err("account switch must stop before next shard");
        assert_eq!(resume_block_reason(&err), Some("account_mismatch"));
        assert_eq!(gateway.requests(), vec![fixture.request_ids[0].clone()]);
        assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        set_test_remote_env(None);
    }

    #[tokio::test]
    async fn audit3_same_job_partial_retry_after_edit() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("recording");
        std::fs::create_dir_all(&folder).unwrap();
        let pool = temp_db_pool(dir.path()).await;
        sqlx::query("INSERT INTO recordings (id, status, duration_ms, updated_at, folder_path) VALUES ('rec-re', 'pending', 0, 'old', ?)")
            .bind(folder.to_string_lossy().to_string())
            .execute(&pool)
            .await
            .unwrap();
        let checkpoint_root = dir.path().join(CHECKPOINT_DIR_NAME);
        let segments = new_test_segments();
        let _partial = save_offline_transcript_result(
            &pool,
            OfflineSaveRequest {
                recording_id: "rec-re",
                job_id: "job-re",
                folder: &folder,
                checkpoint_root: &checkpoint_root,
                segments: &segments,
                duration_seconds: 10.0,
                elapsed_seconds: 1.0,
                audio_filename: "audio.wav",
                model_used: "doubao-asr",
                warnings: &[],
                is_partial: true,
                missing_ranges: &[MissingRange {
                    start_ms: 2000.,
                    end_ms: 4000.,
                }],
                failed_chunks: &[1],
            },
        )
        .await
        .unwrap();
        let old = folder.join("transcripts_offline.json");
        std::fs::rename(&old, folder.join("preserved.json")).unwrap();
        std::fs::create_dir(&old).unwrap();
        let mut segments = new_test_segments();
        segments[0].text = "RETRY_RESULT".into();
        let failed = save_offline_transcript_result(
            &pool,
            OfflineSaveRequest {
                recording_id: "rec-re",
                job_id: "job-re",
                folder: &folder,
                checkpoint_root: &checkpoint_root,
                segments: &segments,
                duration_seconds: 10.0,
                elapsed_seconds: 1.0,
                audio_filename: "audio.wav",
                model_used: "doubao-asr",
                warnings: &[],
                is_partial: false,
                missing_ranges: &[],
                failed_chunks: &[],
            },
        )
        .await
        .expect_err("full result must not be complete");
        assert!(recoverable_output_path(&failed).is_some());
        std::fs::remove_dir(folder.join("transcripts_offline.json")).unwrap();
        let sidecar = recovery_sidecar_path(&checkpoint_root, "job-re");
        let queue_path = dir.path().join("queue.json");
        let _q = crate::audio::retranscription_queue::install_test_queue_ready(
            queue_path.clone(),
            vec![recovery_test_job(
                "job-re",
                "rec-re",
                &folder,
                "failed",
                Some("recoverable"),
                Some(&sidecar.to_string_lossy()),
            )],
        )
        .unwrap();

        std::fs::rename(folder.join("preserved.json"), &old).unwrap();
        sqlx::query("UPDATE transcript_segments SET text='USER_EDIT',translation='USER_TRANSLATION' WHERE recording_id='rec-re' AND source='offline_asr'").execute(&pool).await.unwrap();
        sqlx::query("UPDATE recordings SET updated_at=CURRENT_TIMESTAMP WHERE id='rec-re'")
            .execute(&pool)
            .await
            .unwrap();
        let before = std::fs::read(&old).unwrap();
        let side = load_recovery_sidecar(&checkpoint_root, "job-re")
            .unwrap()
            .unwrap();
        let res = recover_retranscription_outputs(&pool, &checkpoint_root, "job-re").await;
        let (t, tr): (String, String) = sqlx::query_as("SELECT text,translation FROM transcript_segments WHERE recording_id='rec-re' AND source='offline_asr'").fetch_one(&pool).await.unwrap();
        let preserved = std::fs::read(&old).unwrap() == before;
        assert!(
            res.is_err() && t == "USER_EDIT" && tr == "USER_TRANSLATION" && preserved,
            "res={res:?} text={t} tr={tr} preserved={preserved} old_owner={:?} applied={}",
            side.expected_offline_job_id,
            side.applied
        );
    }

    #[tokio::test]
    async fn audit3_repeated_queue_failure() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("recording");
        std::fs::create_dir_all(&folder).unwrap();
        let pool = temp_db_pool(dir.path()).await;
        sqlx::query("INSERT INTO recordings (id, status, duration_ms, updated_at, folder_path) VALUES ('rec-re', 'pending', 0, 'old', ?)")
            .bind(folder.to_string_lossy().to_string())
            .execute(&pool)
            .await
            .unwrap();
        let checkpoint_root = dir.path().join(CHECKPOINT_DIR_NAME);
        let segments = new_test_segments();
        std::fs::create_dir(folder.join("transcripts_offline.json")).unwrap();
        let failed = save_offline_transcript_result(
            &pool,
            OfflineSaveRequest {
                recording_id: "rec-re",
                job_id: "job-re",
                folder: &folder,
                checkpoint_root: &checkpoint_root,
                segments: &segments,
                duration_seconds: 10.0,
                elapsed_seconds: 1.0,
                audio_filename: "audio.wav",
                model_used: "doubao-asr",
                warnings: &[],
                is_partial: false,
                missing_ranges: &[],
                failed_chunks: &[],
            },
        )
        .await
        .expect_err("full result must not be complete");
        assert!(recoverable_output_path(&failed).is_some());
        std::fs::remove_dir(folder.join("transcripts_offline.json")).unwrap();
        let sidecar = recovery_sidecar_path(&checkpoint_root, "job-re");
        let queue_path = dir.path().join("queue.json");
        let _q = crate::audio::retranscription_queue::install_test_queue_ready(
            queue_path.clone(),
            vec![recovery_test_job(
                "job-re",
                "rec-re",
                &folder,
                "failed",
                Some("recoverable"),
                Some(&sidecar.to_string_lossy()),
            )],
        )
        .unwrap();

        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        crate::audio::retranscription_queue::set_test_queue_file_path(blocker.join("queue.json"));
        let first = recover_retranscription_outputs(&pool, &checkpoint_root, "job-re").await;
        assert!(first.is_err(), "queue persist failure must surface");
        assert!(
            sidecar.exists(),
            "sidecar must remain until queue is durable"
        );
        let (text, offline_status, owner): (String, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT s.text, r.offline_result_status, r.offline_result_job_id FROM transcript_segments s JOIN recordings r ON r.id=s.recording_id WHERE s.recording_id='rec-re' AND s.source='offline_asr'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(text, "新可用片段");
        assert_eq!(offline_status.as_deref(), Some("complete"));
        assert_eq!(owner.as_deref(), Some("job-re"));
        let qjob = crate::audio::retranscription_queue::recovery_job_snapshot("job-re")
            .unwrap()
            .unwrap();
        assert_eq!(qjob.result_status.as_deref(), Some("recoverable"));

        // Simulate an applied-marker write failure: the flag/fingerprints are
        // absent, but actual DB target content must still be recognized (no
        // rewrite, no stale false-positive).
        let mut side = load_recovery_sidecar(&checkpoint_root, "job-re")
            .unwrap()
            .unwrap();
        side.applied = false;
        side.applied_offline_fingerprint = None;
        side.applied_recording_updated_at = None;
        std::fs::write(&sidecar, serde_json::to_vec(&side).unwrap()).unwrap();

        let second = recover_retranscription_outputs(&pool, &checkpoint_root, "job-re").await;
        assert!(second.is_err());
        crate::audio::retranscription_queue::set_test_queue_file_path(queue_path.clone());
        let third = recover_retranscription_outputs(&pool, &checkpoint_root, "job-re").await;
        let job = crate::audio::retranscription_queue::recovery_job_snapshot("job-re")
            .unwrap()
            .unwrap();
        assert!(
            third.is_ok() && job.status == "completed" && !sidecar.exists(),
            "second={second:?} third={third:?} queue={:?} sidecar={}",
            job.result_status,
            sidecar.exists()
        );
    }

    #[tokio::test]
    async fn audit3_mixed_expiry_reuses_completed_shard_and_only_renews_expired_ids() {
        let _cancel_flag_guard = CANCEL_FLAG_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let gateway = MockGateway::start(vec![
            MockGatewayAction::Success,
            MockGatewayAction::Expired409,
        ]);
        let mut fixture = joint_fixture(tmp.path(), &gateway.endpoint);
        let pinned = joint_pinned(&fixture, &gateway.endpoint);
        let provider =
            crate::audio::transcription::remote_asr_provider::RemoteAsrProvider::new_local_mock(
                format!("{}/v1", gateway.endpoint),
                "doubao-asr".to_string(),
            );
        let app = tauri::test::mock_app();
        let handle = app.handle().clone();
        prepare_retranscription_for_job(&fixture.job_id);
        let mut checkpoint = fixture.checkpoint.clone();
        let (result, _, _, _) = run_joint_shards(
            &fixture,
            &handle,
            &provider,
            &pinned,
            &fixture.context,
            &fixture.request_ids,
            &mut checkpoint,
        )
        .await;
        let err = result.expect_err("409 result_expired must not auto retry");
        assert_eq!(resume_block_reason(&err), Some("result_expired"));
        assert_eq!(gateway.requests(), fixture.request_ids[..2].to_vec());
        assert_eq!(gateway.charges(), 1);
        assert_eq!(gateway.expired_hits(), 1);

        // REAL confirm state transition (same helper used by the command core):
        // safe selective reuse must preserve shard0's completed result + old id.
        let (epoch, prior) =
            crate::audio::retranscription_queue::audit3_confirm_expired(&fixture.job_id);
        assert_eq!(epoch, fixture.context.resume_epoch + 1);
        assert!(!prior);
        let prepared = match fixture.store.load(&fixture.job_id) {
            CheckpointLoad::Valid(cp) => cp,
            _ => panic!("selective checkpoint must exist after confirmation"),
        };
        assert_eq!(prepared.resume_epoch, epoch);
        assert_eq!(prepared.reused_from_epoch, Some(0));
        let confirmed_ids: Vec<String> = prepared
            .shards
            .iter()
            .map(|s| s.request_id.clone())
            .collect();
        assert_eq!(confirmed_ids[0], fixture.request_ids[0]);
        assert_eq!(prepared.shards[0].state, ShardState::Completed);
        assert!(prepared.shards[0].result.is_some());
        for i in 1..3 {
            assert_ne!(confirmed_ids[i], fixture.request_ids[i]);
            assert_eq!(prepared.shards[i].state, ShardState::Pending);
        }
        fixture.context.resume_epoch = epoch;
        fixture.context.prior_attempt_started = prior;
        // Match run_retranscription: the expected plan uses the NEW epoch for
        // every index. Only validated completed shards can keep their old id.
        let current_ids: Vec<_> = fixture
            .input_fps
            .iter()
            .enumerate()
            .map(|(i, fp)| shard_request_id(&fixture.job_id, epoch, i, fp))
            .collect();
        let expectation = CheckpointExpectation {
            job_id: &fixture.job_id,
            recording_id: "rec-joint",
            fingerprint: &fixture.fingerprint,
            input_fingerprints: &fixture.input_fps,
            request_ids: &current_ids,
        };
        let mut checkpoint2 = prepare_checkpoint_for_attempt(
            &fixture.store,
            &fixture.context,
            &expectation,
            "rec-joint",
            &fixture.fingerprint,
            &fixture.input_fps,
            &current_ids,
            true,
        )
        .unwrap();
        prepare_retranscription_for_job(&fixture.job_id);
        let (result2, all2, failures2, _) = run_joint_shards(
            &fixture,
            &handle,
            &provider,
            &pinned,
            &fixture.context,
            &current_ids,
            &mut checkpoint2,
        )
        .await;
        assert!(result2.is_ok(), "{result2:?}");
        assert!(failures2.is_empty());
        assert_eq!(all2.len(), 3);
        let after = gateway.requests();
        assert_eq!(after[0], fixture.request_ids[0]);
        assert_eq!(after[1], fixture.request_ids[1]);
        assert_eq!(&after[2..], &confirmed_ids[1..]);
        assert!(!after[2..].contains(&confirmed_ids[0]));
        assert_eq!(gateway.charges(), 3);
        set_test_remote_env(None);
    }

    #[tokio::test]
    async fn audit4_translation_only_edit_same_timestamp_is_conflict_not_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("recording");
        std::fs::create_dir_all(&folder).unwrap();
        let pool = temp_db_pool(dir.path()).await;
        sqlx::query("INSERT INTO recordings (id, status, duration_ms, updated_at, folder_path) VALUES ('rec-tr', 'completed', 1000, 'old', ?)")
            .bind(folder.to_string_lossy().to_string())
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO transcript_segments (id, recording_id, text, start_ms, end_ms, speaker, source, translation, created_at) VALUES ('seg-old','rec-tr','OLD',0,1000,NULL,'offline_asr','', 'old')")
            .execute(&pool)
            .await
            .unwrap();
        let checkpoint_root = dir.path().join(CHECKPOINT_DIR_NAME);
        let old_path = folder.join("transcripts_offline.json");
        let before_file = b"OLD_CANONICAL_BYTES".to_vec();
        std::fs::write(&old_path, &before_file).unwrap();
        std::fs::rename(&old_path, folder.join("preserved.json")).unwrap();
        std::fs::create_dir(&old_path).unwrap();
        let mut seg = new_test_segments();
        seg[0].text = "NEW_RESULT".into();
        let failed = save_offline_transcript_result(
            &pool,
            OfflineSaveRequest {
                recording_id: "rec-tr",
                job_id: "job-tr",
                folder: &folder,
                checkpoint_root: &checkpoint_root,
                segments: &seg,
                duration_seconds: 10.0,
                elapsed_seconds: 1.0,
                audio_filename: "audio.wav",
                model_used: "doubao-asr",
                warnings: &[],
                is_partial: false,
                missing_ranges: &[],
                failed_chunks: &[],
            },
        )
        .await
        .expect_err("full result must fail while canonical path is blocked");
        assert!(recoverable_output_path(&failed).is_some());
        std::fs::remove_dir(&old_path).unwrap();
        std::fs::rename(folder.join("preserved.json"), &old_path).unwrap();
        // Translation-only edit, text unchanged, recordings.updated_at unchanged.
        sqlx::query(
            "UPDATE transcript_segments SET translation='USER_TRANSLATION' WHERE id='seg-old'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let sidecar = recovery_sidecar_path(&checkpoint_root, "job-tr");
        let _q = crate::audio::retranscription_queue::install_test_queue_ready(
            dir.path().join("queue.json"),
            vec![recovery_test_job(
                "job-tr",
                "rec-tr",
                &folder,
                "failed",
                Some("recoverable"),
                Some(&sidecar.to_string_lossy()),
            )],
        )
        .unwrap();
        let res = recover_retranscription_outputs(&pool, &checkpoint_root, "job-tr").await;
        assert!(res.is_err(), "translation-only edit must conflict: {res:?}");
        let (text, translation): (String, String) =
            sqlx::query_as("SELECT text, translation FROM transcript_segments WHERE id='seg-old'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(text, "OLD");
        assert_eq!(translation, "USER_TRANSLATION");
        assert_eq!(std::fs::read(&old_path).unwrap(), before_file);
        assert!(sidecar.exists());
    }

    #[tokio::test]
    async fn audit4_concurrent_edit_before_cas_conflicts_and_restores_canonical_files() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("recording");
        std::fs::create_dir_all(&folder).unwrap();
        let pool = temp_db_pool(dir.path()).await;
        sqlx::query("INSERT INTO recordings (id, status, duration_ms, updated_at, folder_path) VALUES ('rec-cc', 'completed', 1000, 'old', ?)")
            .bind(folder.to_string_lossy().to_string())
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO transcript_segments (id, recording_id, text, start_ms, end_ms, speaker, source, translation, created_at) VALUES ('seg-old','rec-cc','OLD',0,1000,NULL,'offline_asr','', 'old')")
            .execute(&pool)
            .await
            .unwrap();
        let checkpoint_root = dir.path().join(CHECKPOINT_DIR_NAME);
        let old_path = folder.join("transcripts_offline.json");
        let before_file = b"OLD_BYTES_FOR_CONCURRENT_CAS".to_vec();
        std::fs::write(&old_path, &before_file).unwrap();
        std::fs::rename(&old_path, folder.join("preserved.json")).unwrap();
        std::fs::create_dir(&old_path).unwrap();
        let mut seg = new_test_segments();
        seg[0].text = "NEW_RESULT_CONCURRENT".into();
        let failed = save_offline_transcript_result(
            &pool,
            OfflineSaveRequest {
                recording_id: "rec-cc",
                job_id: "job-cc",
                folder: &folder,
                checkpoint_root: &checkpoint_root,
                segments: &seg,
                duration_seconds: 10.0,
                elapsed_seconds: 1.0,
                audio_filename: "audio.wav",
                model_used: "doubao-asr",
                warnings: &[],
                is_partial: false,
                missing_ranges: &[],
                failed_chunks: &[],
            },
        )
        .await
        .expect_err("full result must fail while blocked");
        assert!(recoverable_output_path(&failed).is_some());
        std::fs::remove_dir(&old_path).unwrap();
        std::fs::rename(folder.join("preserved.json"), &old_path).unwrap();
        let sidecar = recovery_sidecar_path(&checkpoint_root, "job-cc");
        let _q = crate::audio::retranscription_queue::install_test_queue_ready(
            dir.path().join("queue.json"),
            vec![recovery_test_job(
                "job-cc",
                "rec-cc",
                &folder,
                "failed",
                Some("recoverable"),
                Some(&sidecar.to_string_lossy()),
            )],
        )
        .unwrap();
        // Simulate an editor bypassing the in-process lock: edit AFTER files are
        // staged/written but BEFORE the CAS DB commit.
        let pool2 = pool.clone();
        set_before_recovery_cas_hook(Box::new(move || {
            let p = pool2.clone();
            let t = std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(async {
                    sqlx::query(
                        "UPDATE transcript_segments SET text='CONCURRENT_EDIT' WHERE id='seg-old'",
                    )
                    .execute(&p)
                    .await
                    .unwrap();
                });
            });
            t.join().unwrap();
        }));
        let res = recover_retranscription_outputs(&pool, &checkpoint_root, "job-cc").await;
        assert!(
            res.is_err(),
            "CAS must conflict with concurrent edit: {res:?}"
        );
        let text: String =
            sqlx::query_scalar("SELECT text FROM transcript_segments WHERE id='seg-old'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(text, "CONCURRENT_EDIT");
        assert_eq!(
            std::fs::read(&old_path).unwrap(),
            before_file,
            "canonical bytes must be restored when the DB CAS loses"
        );
        let qjob = crate::audio::retranscription_queue::recovery_job_snapshot("job-cc")
            .unwrap()
            .unwrap();
        assert_eq!(qjob.result_status.as_deref(), Some("recoverable"));
    }

    #[tokio::test]
    async fn audit4_mixed_expiry_scope_invalidated_by_binding_audio_corrupt_checkpoint() {
        let tmp = tempfile::tempdir().unwrap();
        let gateway = MockGateway::start(Vec::new());
        let fixture = joint_fixture(tmp.path(), &gateway.endpoint);
        let job = crate::audio::retranscription_queue::jobs()
            .into_iter()
            .find(|j| j.id == fixture.job_id)
            .unwrap();
        // Baseline prepared checkpoint (all pending) is structurally reusable.
        assert_eq!(
            evaluate_result_expired_reuse_scope(&job, &fixture.context.checkpoint_root),
            "completed_shards"
        );
        let mut changed_account = job.clone();
        changed_account.account_binding = Some("acct-other".to_string());
        assert_eq!(
            evaluate_result_expired_reuse_scope(&changed_account, &fixture.context.checkpoint_root),
            "whole_job"
        );
        let mut changed_service = job.clone();
        changed_service.service_binding.as_mut().unwrap().endpoint =
            "https://other.example".to_string();
        assert_eq!(
            evaluate_result_expired_reuse_scope(&changed_service, &fixture.context.checkpoint_root),
            "whole_job"
        );
        // Corrupt checkpoint file.
        let path = retranscription_checkpoint_path_for_job(
            &fixture.context.checkpoint_root,
            &fixture.job_id,
        );
        let original = std::fs::read(&path).unwrap();
        std::fs::write(&path, b"{broken").unwrap();
        assert_eq!(
            evaluate_result_expired_reuse_scope(&job, &fixture.context.checkpoint_root),
            "whole_job"
        );
        // Changed input fingerprint/request-id derivation.
        std::fs::write(&path, &original).unwrap();
        let CheckpointLoad::Valid(mut cp) = fixture.store.load(&fixture.job_id) else {
            panic!()
        };
        cp.shards[0].input_fingerprint = "changed-input".to_string();
        std::fs::write(&path, serde_json::to_vec(&cp).unwrap()).unwrap();
        assert_eq!(
            evaluate_result_expired_reuse_scope(&job, &fixture.context.checkpoint_root),
            "whole_job"
        );
        // Changed audio bytes.
        std::fs::write(&path, &original).unwrap();
        std::fs::write(
            std::path::Path::new(&job.folder_path).join("audio.wav"),
            b"changed audio bytes",
        )
        .unwrap();
        assert_eq!(
            evaluate_result_expired_reuse_scope(&job, &fixture.context.checkpoint_root),
            "whole_job"
        );
        set_test_remote_env(None);
    }

    #[tokio::test]
    async fn audit4_result_expired_whole_job_needs_separate_confirmation_and_cancel_keeps_checkpoint(
    ) {
        let _cancel_flag_guard = CANCEL_FLAG_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let gateway = MockGateway::start(Vec::new());
        let fixture = joint_fixture(tmp.path(), &gateway.endpoint);
        let job_id = fixture.job_id.clone();
        let cp_path =
            retranscription_checkpoint_path_for_job(&fixture.context.checkpoint_root, &job_id);
        // Corrupt/invalid checkpoint => whole-job redo only.
        std::fs::remove_file(&cp_path).unwrap();
        let scope = crate::audio::retranscription_queue::audit4_park_result_expired(&job_id);
        assert_eq!(scope, "whole_job");
        let err = crate::audio::retranscription_queue::audit4_confirm(&job_id, false)
            .expect_err("whole job redo needs explicit second confirmation");
        assert_eq!(err, "whole_job_redo_required");
        let job = crate::audio::retranscription_queue::jobs()
            .into_iter()
            .find(|j| j.id == job_id)
            .unwrap();
        assert_eq!(job.status, "awaiting_confirmation");
        assert_eq!(job.resume_epoch, 0);
        crate::audio::retranscription_queue::audit4_confirm(&job_id, true).unwrap();
        let job = crate::audio::retranscription_queue::jobs()
            .into_iter()
            .find(|j| j.id == job_id)
            .unwrap();
        assert_eq!(job.status, "pending");
        assert_eq!(job.resume_epoch, 1);
        assert_eq!(job.redo_scope, None);
        set_test_remote_env(None);
        drop(fixture); // release GLOBAL_QUEUE_TEST_LOCK before installing the next queue

        // Cancel confirmation path: no dispatch, checkpoint remains for possible
        // manual inspection; job becomes cancelled and cannot be confirmed.
        let tmp2 = tempfile::tempdir().unwrap();
        let gateway2 = MockGateway::start(Vec::new());
        let fixture2 = joint_fixture(tmp2.path(), &gateway2.endpoint);
        let job2 = fixture2.job_id.clone();
        crate::audio::retranscription_queue::audit4_park_result_expired(&job2);
        let app = tauri::test::mock_app();
        crate::audio::retranscription_queue::cancel_job(&app.handle().clone(), &job2).unwrap();
        let j2 = crate::audio::retranscription_queue::jobs()
            .into_iter()
            .find(|j| j.id == job2)
            .unwrap();
        assert_eq!(j2.status, "cancelled");
        assert_eq!(gateway2.requests().len(), 0);
        let cp2 = retranscription_checkpoint_path_for_job(&fixture2.context.checkpoint_root, &job2);
        assert!(cp2.exists(), "cancel confirmation preserves old checkpoint");
        assert!(crate::audio::retranscription_queue::audit4_confirm(&job2, false).is_err());
        set_test_remote_env(None);
    }

    #[tokio::test]
    async fn audit4_result_expired_confirm_queue_failure_preserves_merged_checkpoint_for_retry() {
        let _cancel_flag_guard = CANCEL_FLAG_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let gateway = MockGateway::start(Vec::new());
        let fixture = joint_fixture(tmp.path(), &gateway.endpoint);
        let job_id = fixture.job_id.clone();
        let _ = crate::audio::retranscription_queue::audit4_park_result_expired(&job_id);
        let cp_before = fixture.store.load(&job_id);
        assert!(matches!(cp_before, CheckpointLoad::Valid(_)));
        let blocker = tmp.path().join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        crate::audio::retranscription_queue::set_test_queue_file_path(
            blocker.join("queuedir_does_not_exist").join("queue.json"),
        );
        let err = crate::audio::retranscription_queue::audit4_confirm(&job_id, false)
            .expect_err("queue persist failure must surface");
        assert!(err.contains("create queue dir") || err.contains("queue"));
        let job_still = crate::audio::retranscription_queue::jobs()
            .into_iter()
            .find(|j| j.id == job_id)
            .unwrap();
        assert_eq!(job_still.status, "awaiting_confirmation");
        assert_eq!(job_still.resume_epoch, 0);
        // New-epoch selective checkpoint was durably prepared BEFORE the failed
        // queue write; retry must accept it idempotently (no epoch double bump).
        let CheckpointLoad::Valid(prepared) = fixture.store.load(&job_id) else {
            panic!()
        };
        assert_eq!(prepared.resume_epoch, 1);
        assert_eq!(prepared.reused_from_epoch, Some(0));
        crate::audio::retranscription_queue::set_test_queue_file_path(
            tmp.path().join("queue.json"),
        );
        crate::audio::retranscription_queue::audit4_confirm(&job_id, false).unwrap();
        let job_after = crate::audio::retranscription_queue::jobs()
            .into_iter()
            .find(|j| j.id == job_id)
            .unwrap();
        assert_eq!(job_after.status, "pending");
        assert_eq!(job_after.resume_epoch, 1);
        set_test_remote_env(None);
    }

    async fn review4_fixture(root: &Path) -> (sqlx::SqlitePool, PathBuf, PathBuf) {
        let folder = root.join("recording");
        std::fs::create_dir(&folder).unwrap();
        let db_path = root.join("test.sqlite");
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}?mode=rwc", db_path.display()))
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        sqlx::query("INSERT INTO recordings (id,title,created_at,updated_at,status,folder_path) VALUES ('r','demo',CURRENT_TIMESTAMP,'old','pending',?)")
        .bind(folder.to_string_lossy().to_string()).execute(&pool).await.unwrap();
        (pool, folder, root.join(CHECKPOINT_DIR_NAME))
    }

    async fn review4_save(
        pool: &sqlx::SqlitePool,
        folder: &Path,
        root: &Path,
        partial: bool,
    ) -> Result<OfflineSaveOutcome> {
        let missing = [MissingRange {
            start_ms: 2000.,
            end_ms: 3000.,
        }];
        save_offline_transcript_result(
            pool,
            OfflineSaveRequest {
                recording_id: "r",
                job_id: "j",
                folder,
                checkpoint_root: root,
                segments: &new_test_segments(),
                duration_seconds: 10.,
                elapsed_seconds: 1.,
                audio_filename: "audio.wav",
                model_used: "test",
                warnings: &[],
                is_partial: partial,
                missing_ranges: if partial { &missing } else { &[] },
                failed_chunks: if partial { &[1] } else { &[] },
            },
        )
        .await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn review4_read_error_never_deletes_prior_outputs() {
        use std::os::unix::fs::PermissionsExt;
        for partial in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (pool, folder, root) = review4_fixture(dir.path()).await;
            let path = folder.join(if partial {
                "transcripts_offline.json"
            } else {
                "metadata.json"
            });
            let original = br#"{"segments":[],"meeting_name":"old"}"#;
            std::fs::write(&path, original).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0)).unwrap();
            // Privileged CI can bypass mode bits. A separate portable test
            // exercises a non-regular target and both rollback branches.
            if std::fs::read(&path).is_ok() {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
                continue;
            }
            if partial {
                std::fs::create_dir(folder.join(PARTIAL_TRANSCRIPTS_FILE)).unwrap();
            }
            let result = review4_save(&pool, &folder, &root, partial).await;
            if partial {
                assert!(matches!(
                    result,
                    Ok(OfflineSaveOutcome::PartialRecoverable(_))
                ));
            } else {
                assert!(recoverable_output_path(&result.unwrap_err()).is_some());
                assert!(!folder.join("transcripts_offline.json").exists());
            }
            assert!(path.is_file());
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), original);
            assert!(recovery_sidecar_path(&root, "j").exists());
        }
    }

    #[test]
    fn review4_rollback_keeps_previous_bytes_when_restore_is_blocked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("original.json");
        std::fs::write(&path, b"old").unwrap();
        let mut writes = CanonicalWrites::default();
        writes
            .replace(path.clone(), || {
                std::fs::write(&path, b"new")?;
                Ok(())
            })
            .unwrap();
        std::fs::rename(&path, dir.path().join("moved")).unwrap();
        std::fs::create_dir(&path).unwrap();
        let err = writes.rollback().unwrap_err();
        assert!(err.to_string().contains("offline_rollback_failed"));
        let backup = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .find(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".vox-rollback-")
            })
            .unwrap();
        assert_eq!(std::fs::read(backup.path()).unwrap(), b"old");
        assert!(path.is_dir());
    }

    #[tokio::test]
    async fn review4_second_file_failure_rolls_back_only_changed_outputs() {
        let tmp = tempfile::tempdir().unwrap();
        let (pool, folder, root) = review4_fixture(tmp.path()).await;
        let old = folder.join("transcripts_offline.json");
        let metadata = folder.join("metadata.json");
        std::fs::create_dir(&metadata).unwrap();
        for existing in [false, true] {
            if existing {
                std::fs::write(&old, b"original").unwrap();
            }
            let err = review4_save(&pool, &folder, &root, false)
                .await
                .unwrap_err();
            assert!(recoverable_output_path(&err).is_some());
            assert!(metadata.is_dir());
            assert_eq!(old.exists(), existing);
            if existing {
                assert_eq!(std::fs::read(&old).unwrap(), b"original");
            }
        }
    }

    #[tokio::test]
    async fn review4_recovery_and_abandon_have_one_winner() {
        use crate::audio::retranscription_queue as rq;
        for abandon_first in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let (pool, folder, root) = review4_fixture(tmp.path()).await;
            let primary = folder.join("transcripts_offline.json");
            std::fs::create_dir(&primary).unwrap();
            let failure = review4_save(&pool, &folder, &root, false)
                .await
                .unwrap_err();
            std::fs::remove_dir(&primary).unwrap();
            let sc = recoverable_output_path(&failure).unwrap();
            let q = tmp.path().join("queue.json");
            let _guard = rq::install_test_queue_ready(
                q.clone(),
                vec![recovery_test_job(
                    "j",
                    "r",
                    &folder,
                    "failed",
                    Some("recoverable"),
                    Some(&sc),
                )],
            )
            .unwrap();
            if abandon_first {
                rq::abandon_retranscription_recovery_durable("j").unwrap();
            } else {
                set_before_recovery_cas_hook(Box::new(|| {
                    let err = rq::abandon_retranscription_recovery_durable("j").unwrap_err();
                    assert!(err.starts_with("recording_claimed"));
                    let app = tauri::test::mock_app();
                    assert!(rq::cancel_job(app.handle(), "j").is_err());
                }));
            }
            let res = recover_retranscription_outputs(&pool, &root, "j").await;
            let db: String = sqlx::query_scalar("SELECT status FROM recordings WHERE id='r'")
                .fetch_one(&pool)
                .await
                .unwrap();
            let disk: Vec<rq::RetranscriptionJob> =
                serde_json::from_slice(&std::fs::read(q).unwrap()).unwrap();
            assert_eq!(res.is_ok(), !abandon_first);
            assert_eq!(primary.is_file(), !abandon_first);
            assert!(!Path::new(&sc).exists());
            assert_eq!(
                db,
                if abandon_first {
                    "pending"
                } else {
                    "completed"
                }
            );
            assert_eq!(
                disk[0].status,
                if abandon_first {
                    "cancelled"
                } else {
                    "completed"
                }
            );
        }
    }

    #[tokio::test]
    async fn review4_bulk_cancel_preserves_both_recovery_kinds() {
        use crate::audio::retranscription_queue as rq;
        let tmp = tempfile::tempdir().unwrap();
        let q = tmp.path().join("queue.json");
        let mut jobs = vec![recovery_test_job(
            "other",
            "other",
            tmp.path(),
            "pending",
            None,
            None,
        )];
        for id in ["partial", "failed"] {
            let sc = recovery_sidecar_path(&tmp.path().join(CHECKPOINT_DIR_NAME), id);
            std::fs::create_dir_all(sc.parent().unwrap()).unwrap();
            std::fs::write(&sc, b"{}").unwrap();
            jobs.push(recovery_test_job(
                id,
                id,
                tmp.path(),
                id,
                Some("recoverable"),
                sc.to_str(),
            ));
        }
        let guard = rq::install_test_queue_ready(q.clone(), jobs).unwrap();
        let app = tauri::test::mock_app();
        assert!(rq::cancel_job(app.handle(), "failed").is_err());
        rq::cancel_all(app.handle()).unwrap();
        drop(guard);
        let disk: Vec<rq::RetranscriptionJob> =
            serde_json::from_slice(&std::fs::read(&q).unwrap()).unwrap();
        assert_eq!(disk[0].status, "cancelled");
        let _restart = rq::install_test_queue_ready(q, disk).unwrap();
        for id in ["partial", "failed"] {
            let _claim = rq::try_claim_recording_for_recovery(id, id).unwrap();
            let job = rq::recovery_job_snapshot(id).unwrap().unwrap();
            assert_eq!(job.status, id);
            assert_eq!(job.result_status.as_deref(), Some("recoverable"));
            assert!(Path::new(job.partial_result_path.as_deref().unwrap()).exists());
        }
    }

    #[tokio::test]
    async fn review4_partial_retries_after_three_queue_failures_and_restart() {
        use crate::audio::retranscription_queue as rq;
        for preserve in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let (pool, folder, root) = review4_fixture(tmp.path()).await;
            let primary = folder.join("transcripts_offline.json");
            if preserve {
                std::fs::write(&primary, b"old").unwrap();
            }
            let blocked = if preserve {
                folder.join(PARTIAL_TRANSCRIPTS_FILE)
            } else {
                primary.clone()
            };
            std::fs::create_dir(&blocked).unwrap();
            let OfflineSaveOutcome::PartialRecoverable(sc) =
                review4_save(&pool, &folder, &root, true).await.unwrap()
            else {
                panic!("expected recovery")
            };
            std::fs::remove_dir(&blocked).unwrap();
            let q = tmp.path().join("queue.json");
            let guard = rq::install_test_queue_ready(
                q.clone(),
                vec![recovery_test_job(
                    "j",
                    "r",
                    &folder,
                    "partial",
                    Some("recoverable"),
                    sc.to_str(),
                )],
            )
            .unwrap();
            let blocker = tmp.path().join("blocker");
            std::fs::write(&blocker, b"x").unwrap();
            rq::set_test_queue_file_path(blocker.join("queue.json"));
            for _ in 0..3 {
                let err = recover_retranscription_outputs(&pool, &root, "j")
                    .await
                    .unwrap_err();
                assert!(err.to_string().contains("recovery_queue_persist_failed"));
                assert!(sc.exists());
            }
            drop(guard);
            let disk = serde_json::from_slice(&std::fs::read(&q).unwrap()).unwrap();
            let _restart = rq::install_test_queue_ready(q, disk).unwrap();
            assert!(recover_retranscription_outputs(&pool, &root, "j")
                .await
                .unwrap());
            assert_eq!(
                rq::recovery_job_snapshot("j")
                    .unwrap()
                    .unwrap()
                    .result_status
                    .as_deref(),
                Some("partial")
            );
            assert!(!sc.exists() && blocked.is_file());
            if preserve {
                assert_eq!(std::fs::read(&primary).unwrap(), b"old");
            }
        }
    }

    fn single_test_job(id: &str, recording_id: &str, folder: &str, status: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "recording_id": recording_id,
            "folder_path": folder,
            "language": "auto",
            "model": "sense-voice",
            "provider": "sherpaonnx",
            "estimated_rtf": null,
            "source": "manual",
            "status": status,
            "error": null,
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
        })
    }

    async fn call_single_cmd<R: Runtime>(
        app: &tauri::AppHandle<R>,
        meeting_id: &str,
        folder: &str,
    ) -> Result<RetranscriptionStarted, String> {
        start_retranscription_command(
            app.clone(),
            meeting_id.to_string(),
            folder.to_string(),
            Some("auto".to_string()),
            Some("sense-voice".to_string()),
            Some("sherpaonnx".to_string()),
            None,
        )
        .await
    }

    #[tokio::test]
    async fn start_retranscription_command_never_fakes_success_and_returns_stable_codes() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_app();

        {
            let _q = crate::audio::retranscription_queue::install_test_queue_uninitialized().unwrap();
            let err = call_single_cmd(app.handle(), "rec-a", "/recordings/rec-a")
                .await
                .expect_err("uninitialized queue must not return Ok");
            assert_eq!(err, "queue_not_ready");
            assert!(crate::audio::retranscription_queue::jobs().is_empty());
        }

        {
            let _q = crate::audio::retranscription_queue::install_test_queue_init_failed("bad json")
                .unwrap();
            let err = call_single_cmd(app.handle(), "rec-a", "/recordings/rec-a")
                .await
                .expect_err("failed init must not return Ok");
            assert_eq!(err, "queue_failed");
            assert!(crate::audio::retranscription_queue::jobs().is_empty());
        }

        let busy_job: crate::audio::retranscription_queue::RetranscriptionJob =
            serde_json::from_value(single_test_job(
                "job-busy",
                "rec-busy",
                "/recordings/rec-busy",
                "pending",
            ))
            .unwrap();
        let _q = crate::audio::retranscription_queue::install_test_queue_ready(
            tmp.path().join("queue.json"),
            vec![busy_job],
        )
        .unwrap();

        // Isolated by recording id.
        crate::audio::retranscription_queue::set_isolated_recordings(
            vec!["rec-id-iso".to_string()],
            vec![],
        );
        let err = call_single_cmd(app.handle(), "rec-id-iso", "/recordings/rec-id-iso")
            .await
            .expect_err("isolated id must reject");
        assert_eq!(err, "recording_isolated");

        // Isolated by folder path ONLY (trailing slash / backslash normalization).
        crate::audio::retranscription_queue::set_isolated_recordings(
            vec![],
            vec!["\\recordings\\rec-folder-iso\\".to_string()],
        );
        let err = call_single_cmd(app.handle(), "rec-folder-iso", "/recordings/rec-folder-iso")
            .await
            .expect_err("isolated folder must reject");
        assert_eq!(err, "recording_isolated");

        // Healthy sibling is NOT blocked by someone else's isolation.
        crate::audio::retranscription_queue::set_isolated_recordings(
            vec![],
            vec!["/recordings/unrelated-recovering".to_string()],
        );
        // Existing pending job -> recording_busy (no duplicate job inserted).
        let err = call_single_cmd(app.handle(), "rec-busy", "/recordings/rec-busy")
            .await
            .expect_err("unresolved existing job must report recording_busy");
        assert_eq!(err, "recording_busy");

        // Archive claim -> recording_claimed.
        crate::audio::retranscription_queue::set_isolated_recordings(vec![], vec![]);
        let claim = crate::audio::retranscription_queue::try_claim_recordings_for_archive(&[
            "rec-claimed".to_string(),
        ])
        .unwrap();
        let err = call_single_cmd(app.handle(), "rec-claimed", "/recordings/rec-claimed")
            .await
            .expect_err("archive claim must report recording_claimed");
        assert_eq!(err, "recording_claimed");
        drop(claim);

        // None of the rejected calls may have inserted a phantom job.
        let jobs = crate::audio::retranscription_queue::jobs();
        assert_eq!(jobs.len(), 1, "only pre-existing busy job remains: {jobs:?}");
        assert_eq!(jobs[0].recording_id, "rec-busy");
    }

    #[tokio::test]
    async fn isolated_folder_is_blocked_in_audio_lookup_and_executor_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let _q = crate::audio::retranscription_queue::install_test_queue_uninitialized().unwrap();
        let folder_a = tmp.path().join("Rec_iso_src");
        let folder_b = tmp.path().join("Rec_ok_src");
        std::fs::create_dir_all(&folder_a).unwrap();
        std::fs::create_dir_all(&folder_b).unwrap();
        std::fs::write(folder_a.join("audio.mp4"), b"audio-a").unwrap();
        std::fs::write(folder_b.join("audio.mp4"), b"audio-b").unwrap();

        // Folder-only isolation blocks folder consumers such as merge source
        // validation even though audio.mp4 exists; healthy folder still works.
        crate::audio::retranscription_queue::set_isolated_recordings(
            vec![],
            vec![folder_a.to_string_lossy().to_string()],
        );
        let err = find_audio_file(&folder_a).unwrap_err().to_string();
        assert!(err.starts_with("recording_isolated"), "{err}");
        let ok_b = find_audio_file(&folder_b).expect("healthy folder audio lookup unaffected");
        assert_eq!(ok_b, folder_b.join("audio.mp4"));

        // Executor entry refuses before probing files or acquiring engine guard.
        // Use a nonexistent folder path: the error must be recording_isolated,
        // proving isolation fired before audio discovery/decoding.
        let app = tauri::test::mock_app();
        let nonexistent_folder = tmp.path().join("does-not-exist");
        crate::audio::retranscription_queue::set_isolated_recordings(
            vec![],
            vec![nonexistent_folder.to_string_lossy().to_string()],
        );
        let exec_err = start_retranscription(
            app.handle().clone(),
            "rec-exec-iso".to_string(),
            nonexistent_folder.to_string_lossy().to_string(),
            None,
            None,
            None,
            None,
            RetranscriptionRunContext {
                job_id: "job-exec-iso".to_string(),
                checkpoint_root: tmp.path().join("ckpt"),
                resume_epoch: 0,
                prior_attempt_started: false,
                account_binding: None,
                service_binding: None,
            },
        )
        .await
        .expect_err("isolated recording must be rejected by executor entry");
        assert!(exec_err.to_string().starts_with("recording_isolated"), "{exec_err}");
    }
}
