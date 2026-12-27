use anyhow::Result;
use log::{error, info, warn};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Runtime};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// 增量写盘合并窗口（2026-09-29）。
///
/// 背景：`transcripts.json` 原来**每一个** `transcript-update`（含 partial）就全量重写
/// 一次，而且发生在 Tauri 事件监听器（同步）与 `RECORDING_MANAGER` 锁内。实测一场
/// 16 分钟录音写盘 **870 次 / 约 22MB**，1 小时录音单次快照就有 ~210KB。
///
/// 现在改为「后台线程合并写」：调用方只做一次 `try_send`（O(1)、不持锁、不碰磁盘），
/// 真正的序列化 + 写临时文件 + rename 全部在独立线程里，并把窗口期内的多次变更合并成
/// 一次写。崩溃时最多丢这一个窗口的内容（停止录音的最终写盘仍走同步路径，不受影响）。
const TRANSCRIPT_WRITE_COALESCE_MS: u64 = 1500;

/// 串行化 transcripts.json 的写盘：后台合并写与停止时的最终写共用同一把锁，
/// 否则两者会同时写 `.transcripts.json.tmp` 互相踩。
static TRANSCRIPT_WRITE_LOCK: Mutex<()> = Mutex::new(());

/// 后台合并写线程的句柄。
///
/// 生命周期：`RecordingSaver::initialize_meeting_folder` 时启动（此时会议目录已知），
/// 停止录音时 `shutdown()`（先停后台写，再做带译文的最终写，避免旧快照覆盖新文件），
/// 若整个 saver 被丢弃则 sender 随之析构，线程自然退出。
struct TranscriptIncrementalWriter {
    tx: Option<Arc<std::sync::mpsc::Sender<()>>>,
    handle: Option<std::thread::JoinHandle<()>>,
    /// 测试用：本 writer 自己成功落盘的次数。必须是每个 writer 独立的计数：
    /// 旧实现用全进程静态计数，其他测试的增量写/最终写会污染合并写断言，
    /// 导致全量串行与并行运行都随机失败（单跑该用例才通过）。
    #[cfg(test)]
    writes: Arc<std::sync::atomic::AtomicUsize>,
}

impl TranscriptIncrementalWriter {
    fn start(folder: PathBuf, segments: Arc<Mutex<Vec<TranscriptSegment>>>) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        #[cfg(test)]
        let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        #[cfg(test)]
        let writes_for_thread = writes.clone();
        let handle = std::thread::Builder::new()
            .name("transcript-json-writer".to_string())
            .spawn(move || {
                // recv() 收到一次「脏」信号后先等一个合并窗口，再把窗口内的信号全部吸收，
                // 然后写一次最新快照。sender 全部析构后 recv() 返回 Err，线程退出。
                while rx.recv().is_ok() {
                    std::thread::sleep(std::time::Duration::from_millis(
                        TRANSCRIPT_WRITE_COALESCE_MS,
                    ));
                    while rx.try_recv().is_ok() {}
                    let snapshot = match segments.lock() {
                        Ok(guard) => guard.clone(),
                        Err(e) => {
                            warn!("增量写 transcripts.json：段落锁中毒，跳过本次写盘: {}", e);
                            continue;
                        }
                    };
                    if let Err(e) = write_transcripts_json_snapshot(&folder, &snapshot) {
                        warn!("增量写 transcripts.json 失败: {}", e);
                    } else {
                        #[cfg(test)]
                        writes_for_thread.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                }
            })
            .ok();
        Self {
            tx: Some(Arc::new(tx)),
            handle,
            #[cfg(test)]
            writes,
        }
    }

    /// 仅统计这个 writer 实际成功落盘的次数（不受其他测试/其他 writer 干扰）。
    #[cfg(test)]
    fn successful_write_count(&self) -> usize {
        self.writes.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 标记「有变更待写」。非阻塞、不碰磁盘；后台线程会合并写。
    fn mark_dirty(&self) {
        if let Some(tx) = &self.tx {
            // send 到无界通道且消费端只做 try_recv 排空，不会阻塞、
            // 也不会因为消费端忙而堆积（每轮都排空）。
            let _ = tx.send(());
        }
    }

    /// 停止后台写线程，并等待可能在飞的写盘结束（保证随后可以安全地做最终写）。
    fn shutdown(&mut self) {
        self.tx = None; // 析构 sender → recv() 返回 Err → 线程退出
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// 把一份段落快照原子写入 `transcripts.json`（temp + rename）。
///
/// 所有写盘（后台合并写 / 停止时的最终写 / auto-save 关闭时的补写）都必须经过这里，
/// 由 `TRANSCRIPT_WRITE_LOCK` 串行化：两者共用同一个 `.transcripts.json.tmp`，
/// 并发写会互相踩。成功只记 debug（后台写频率高，避免刷日志）。
pub(crate) fn write_transcripts_json_snapshot(
    folder: &Path,
    segments: &[TranscriptSegment],
) -> Result<()> {
    let _serialize_guard = TRANSCRIPT_WRITE_LOCK.lock();

    let transcript_path = folder.join("transcripts.json");
    let temp_path = folder.join(".transcripts.json.tmp");

    let json = serde_json::json!({
        "version": "1.0",
        "segments": segments,
        "last_updated": chrono::Utc::now().to_rfc3339(),
        "total_segments": segments.len()
    });

    let json_string = serde_json::to_string_pretty(&json).map_err(|e| {
        error!("Failed to serialize transcripts to JSON: {}", e);
        anyhow::anyhow!("JSON serialization failed: {}", e)
    })?;

    std::fs::write(&temp_path, &json_string).map_err(|e| {
        error!(
            "Failed to write transcript temp file to {}: {}",
            temp_path.display(),
            e
        );
        anyhow::anyhow!("Failed to write temp file: {}", e)
    })?;

    if !temp_path.exists() {
        error!(
            "Temp transcript file does not exist after write: {}",
            temp_path.display()
        );
        return Err(anyhow::anyhow!("Temp file verification failed"));
    }

    std::fs::rename(&temp_path, &transcript_path).map_err(|e| {
        error!(
            "Failed to rename transcript file from {} to {}: {}",
            temp_path.display(),
            transcript_path.display(),
            e
        );
        anyhow::anyhow!("Failed to rename transcript file: {}", e)
    })?;

    log::debug!(
        "增量写 transcripts.json：{} 段（后台合并写）",
        segments.len()
    );
    Ok(())
}

use super::audio_processing::create_meeting_folder;
use super::encode::{abort_and_join_bounded, BoundedJoinOutcome};
use super::incremental_saver::IncrementalAudioSaver;
use super::recording_state::AudioChunk;

/// 把录音内秒数格式化为 `[mm:ss]` / `[h:mm:ss]`，用于 transcripts.json 的
/// `display_time`。旧实现直接写入 UTC 墙钟（如 05:14），既不是本地时间也不是
/// 录音内时间；这里统一改为相对录音起点的时间轴。
pub fn format_audio_display_time(seconds: f64) -> String {
    let total = if seconds.is_finite() && seconds > 0.0 {
        seconds.floor() as u64
    } else {
        0
    };
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let secs = total % 60;
    if hours > 0 {
        format!("[{}:{:02}:{:02}]", hours, minutes, secs)
    } else {
        format!("[{:02}:{:02}]", minutes, secs)
    }
}

/// 删除历史记录时，把录音目录移动到 `<recordings_root>/.archive/`，而不是
/// 只删数据库行、把 WAV/transcripts.json 留在磁盘上。
///
/// 安全约束：
/// - 只允许移动录音根目录内的目录；canonicalize 后做组件级 starts_with，
///   防止 `..`、符号链接或手工构造的 folder_path 把任意目录移走；
/// - 根目录本身、已在 `.archive` 内的目录拒绝处理；
/// - 目标重名时追加 recording_id / 时间戳，绝不覆盖已有归档。
///
/// 返回 `Ok(None)` 表示目录本来就不存在（只需删数据库行）。
pub fn archive_recording_folder(
    recordings_root: &Path,
    folder: &Path,
    recording_id: &str,
) -> Result<Option<PathBuf>> {
    if !folder.exists() {
        return Ok(None);
    }
    let root = recordings_root.canonicalize()?;
    let source = folder.canonicalize()?;
    if source == root || !source.starts_with(&root) {
        anyhow::bail!(
            "recording folder is outside recordings root: {}",
            source.display()
        );
    }
    if !source.is_dir() {
        anyhow::bail!("recording path is not a directory: {}", source.display());
    }
    let archive = root.join(".archive");
    if source.starts_with(&archive) {
        anyhow::bail!("recording folder is already archived: {}", source.display());
    }
    std::fs::create_dir_all(&archive)?;

    let name = source
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or("recording");
    let mut dest = archive.join(name);
    if dest.exists() {
        dest = archive.join(format!("{}-{}", name, recording_id));
    }
    if dest.exists() {
        dest = archive.join(format!(
            "{}-{}-{}",
            name,
            recording_id,
            chrono::Utc::now().timestamp()
        ));
    }
    if dest.exists() {
        anyhow::bail!("archive target already exists: {}", dest.display());
    }

    std::fs::rename(&source, &dest)?;
    info!(
        "📦 录音目录已归档: {} -> {}",
        source.display(),
        dest.display()
    );
    Ok(Some(dest))
}

/// Structured transcript segment for JSON export
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptSegment {
    pub id: String,
    pub text: String,
    pub audio_start_time: f64, // Seconds from recording start
    pub audio_end_time: f64,   // Seconds from recording start
    pub duration: f64,         // Segment duration in seconds
    pub display_time: String,  // Formatted time for display like "[02:15]"
    pub confidence: f32,
    pub sequence_id: u64,
    /// 段落最终译文（录音停止、最终写盘时由翻译模块回填；增量写期间为空串）
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub translation: String,
}

/// Meeting metadata structure
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeetingMetadata {
    pub version: String,
    pub meeting_id: Option<String>,
    pub meeting_name: Option<String>,
    pub created_at: String,
    pub completed_at: Option<String>,
    pub duration_seconds: Option<f64>,
    pub devices: DeviceInfo,
    pub audio_file: String,
    pub transcript_file: String,
    pub sample_rate: u32,
    pub status: String, // "recording", "completed", "error"
    /// Writer's independently counted PCM samples (trusted duration source).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_samples: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_source: Option<String>,
    /// Set to `pending` after audio finalize and to `committed` only after the
    /// history row was confirmed. Startup recovery uses this to resume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_commit_state: Option<String>,
    /// Explicit completion mode: `"audio"` (audio.mp4 expected) or
    /// `"text_only"` (auto-save off / transcript-only recordings).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_audio: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub microphone: Option<String>,
    pub system_audio: Option<String>,
}

const AUDIO_WRITER_QUEUE_CAPACITY: usize = 32;

enum AudioWriterCommand {
    Chunk(AudioChunk),
    Finish(tokio::sync::oneshot::Sender<Result<Option<PathBuf>, String>>),
}

/// 有界 PCM 写入口。队列满时 pipeline 等待背压，不得静默丢音频或无限占内存。
#[derive(Clone)]
pub struct RecordingAudioSender {
    inner: mpsc::Sender<AudioWriterCommand>,
}

impl RecordingAudioSender {
    pub async fn send(&self, chunk: AudioChunk) -> Result<(), String> {
        self.inner
            .send(AudioWriterCommand::Chunk(chunk))
            .await
            .map_err(|_| "Audio writer is closed; PCM was not accepted".to_string())
    }

    async fn finish(
        self,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<Option<PathBuf>, String>>, String> {
        let (reply, receiver) = tokio::sync::oneshot::channel();
        self.inner
            .send(AudioWriterCommand::Finish(reply))
            .await
            .map_err(|_| "Audio writer closed before Finish".to_string())?;
        Ok(receiver)
    }
}

#[derive(Debug, Clone)]
pub struct RecordingSaveOutcome {
    pub audio_path: Option<String>,
    pub status: String,
    pub error: Option<String>,
}

/// New recording saver using incremental saving strategy
pub struct RecordingSaver {
    audio_sender: Option<RecordingAudioSender>,
    audio_writer: Option<tokio::task::JoinHandle<Result<Option<PathBuf>, String>>>,
    /// 与 writer task 共享，writer 结束后仍能回收嵌套 checkpoint encoder。
    incremental_saver: Option<Arc<tokio::sync::Mutex<IncrementalAudioSaver>>>,
    audio_cancellation: Option<CancellationToken>,
    last_audio_result: Option<Result<Option<PathBuf>, String>>,
    #[cfg(test)]
    ffmpeg_for_test: Option<PathBuf>,
    auto_save: bool,
    checkpoint_count: Arc<std::sync::atomic::AtomicU32>,
    meeting_folder: Option<PathBuf>,
    meeting_name: Option<String>,
    metadata: Option<MeetingMetadata>,
    transcript_segments: Arc<Mutex<Vec<TranscriptSegment>>>,
    /// 增量写盘的后台合并写线程（见 `TRANSCRIPT_WRITE_COALESCE_MS`）。
    /// 会议目录确定后启动；停止录音时先 shutdown 再做最终写。
    transcript_writer: Option<TranscriptIncrementalWriter>,
}

pub(crate) type TranscriptSink = Box<dyn Fn(TranscriptSegment) + Send + Sync + 'static>;

impl RecordingSaver {
    pub fn new() -> Self {
        Self {
            audio_sender: None,
            audio_writer: None,
            incremental_saver: None,
            audio_cancellation: None,
            last_audio_result: None,
            #[cfg(test)]
            ffmpeg_for_test: None,
            auto_save: false,
            checkpoint_count: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            meeting_folder: None,
            meeting_name: None,
            metadata: None,
            transcript_segments: Arc::new(Mutex::new(Vec::new())),
            transcript_writer: None,
        }
    }

    /// Set the meeting name for this recording session
    pub fn set_meeting_name(&mut self, name: Option<String>) {
        self.meeting_name = name;
    }

    /// Set device information in metadata
    pub fn set_device_info(&mut self, mic_name: Option<String>, sys_name: Option<String>) {
        if let Some(ref mut metadata) = self.metadata {
            metadata.devices.microphone = mic_name;
            metadata.devices.system_audio = sys_name;

            // Write updated metadata to disk if folder exists
            if let Some(folder) = &self.meeting_folder {
                let metadata_clone = metadata.clone();
                if let Err(e) = self.write_metadata(folder, &metadata_clone) {
                    warn!("Failed to update metadata with device info: {}", e);
                }
            }
        }
    }

    /// The stop coordinator takes the manager *before* ASR drains. Bind
    /// events to this session instead of looking up the global manager. A
    /// weak sender cannot keep the incremental writer alive during join.
    pub(crate) fn transcript_sink(&self) -> TranscriptSink {
        let segments = self.transcript_segments.clone();
        let dirty = self.transcript_writer.as_ref()
            .and_then(|writer| writer.tx.as_ref()).map(Arc::downgrade);
        Box::new(move |segment| {
            Self::upsert_segment(&segments, segment);
            if let Some(tx) = dirty.as_ref().and_then(|tx| tx.upgrade()) {
                let _ = tx.send(());
            }
        })
    }

    fn upsert_segment(target: &Mutex<Vec<TranscriptSegment>>, segment: TranscriptSegment) {
        match target.lock() {
            Ok(mut segments) => {
                if let Some(existing) = segments.iter_mut().find(|s| s.sequence_id == segment.sequence_id) {
                    *existing = segment;
                } else {
                    segments.push(segment);
                }
            }
            Err(_) => error!("Failed to lock transcript segments"),
        }
    }

    pub fn add_transcript_segment(&self, segment: TranscriptSegment) {
        Self::upsert_segment(&self.transcript_segments, segment);

        // 增量落盘：只标记「脏」，真正的全量快照由后台线程合并写（见
        // TRANSCRIPT_WRITE_COALESCE_MS 的说明）。这里不再做任何磁盘 I/O——
        // 原来在事件监听器里同步全量重写，会把转写管线与 RECORDING_MANAGER 锁一起拖住。
        if let Some(writer) = &self.transcript_writer {
            writer.mark_dirty();
        } else if let Some(folder) = &self.meeting_folder {
            // 兜底：会议目录已就绪但写线程没起来（理论上不会发生），保持旧行为。
            if let Err(e) = self.write_transcripts_json(folder) {
                warn!("Failed to write incremental transcript update: {}", e);
            }
        }
    }

    /// Legacy method for backward compatibility - converts text to basic segment
    pub fn add_transcript_chunk(&self, text: String) {
        let segment = TranscriptSegment {
            id: format!("seg_{}", chrono::Utc::now().timestamp_millis()),
            text,
            audio_start_time: 0.0,
            audio_end_time: 0.0,
            duration: 0.0,
            display_time: "[00:00]".to_string(),
            confidence: 1.0,
            sequence_id: 0,
            translation: String::new(),
        };
        self.add_transcript_segment(segment);
    }

    /// Start accumulation with optional incremental saving
    ///
    /// # Arguments
    /// * `auto_save` - If true, creates checkpoints and enables saving. If false, audio chunks are discarded.
    /// * `base_folder` - Base directory under which the meeting folder is created
    ///   (the user's configured recordings folder).
    ///
    /// Meeting-folder initialization failure is returned as an error instead of
    /// being logged and silently dropped: with the old behavior recording would
    /// start "successfully" but nothing was ever written to disk.
    pub fn start_accumulation(
        &mut self,
        auto_save: bool,
        base_folder: PathBuf,
    ) -> Result<RecordingAudioSender> {
        self.auto_save = auto_save;
        self.checkpoint_count
            .store(0, std::sync::atomic::Ordering::SeqCst);
        if auto_save {
            info!("Initializing single-owner audio writer (auto-save ENABLED)");
        } else {
            info!("Starting transcript-only recording (auto-save DISABLED)");
        }

        if let Some(name) = self.meeting_name.clone() {
            self.initialize_meeting_folder(&base_folder, &name, auto_save)?;
        }

        #[cfg(not(test))]
        let mut incremental_saver = if auto_save {
            let folder = self.meeting_folder.clone().ok_or_else(|| {
                anyhow::anyhow!("Meeting folder missing before audio writer start")
            })?;
            Some(IncrementalAudioSaver::new(folder, 48000)?)
        } else {
            None
        };
        #[cfg(test)]
        let mut incremental_saver = if auto_save {
            let folder = self.meeting_folder.clone().ok_or_else(|| {
                anyhow::anyhow!("Meeting folder missing before audio writer start")
            })?;
            Some(IncrementalAudioSaver::new_with_ffmpeg(
                folder,
                48000,
                self.ffmpeg_for_test.clone(),
                std::time::Duration::from_secs(2),
                std::time::Duration::from_secs(2),
            )?)
        } else {
            None
        };
        let cancellation = CancellationToken::new();
        if let Some(saver) = incremental_saver.as_mut() {
            saver.set_cancellation_token(cancellation.clone());
        }
        let incremental_saver =
            incremental_saver.map(|saver| Arc::new(tokio::sync::Mutex::new(saver)));
        self.incremental_saver = incremental_saver.clone();
        self.audio_cancellation = Some(cancellation.clone());
        let (sender, mut receiver) =
            mpsc::channel::<AudioWriterCommand>(AUDIO_WRITER_QUEUE_CAPACITY);
        let sender = RecordingAudioSender { inner: sender };
        self.audio_sender = Some(sender.clone());
        let checkpoint_count = self.checkpoint_count.clone();
        self.audio_writer = Some(tokio::spawn(async move {
            info!("Audio writer started: single IncrementalAudioSaver owner, no saver mutex");
            let mut chunks_received = 0u64;
            let mut samples_received = 0u64;
            let mut finish_reply = None;
            let mut result = loop {
                let command = tokio::select! {
                    _ = cancellation.cancelled() => {
                        warn!("Audio writer cancelled by owner; joining nested encoder before exit");
                        break Err("Audio writer cancelled; recovery inputs preserved".to_string());
                    }
                    command = receiver.recv() => command,
                };
                let Some(command) = command else {
                    break Err("Audio writer channel closed without Finish".to_string());
                };
                match command {
                    AudioWriterCommand::Chunk(chunk) => {
                        chunks_received += 1;
                        samples_received += chunk.data.len() as u64;
                        let queue_remaining = receiver.capacity();
                        if queue_remaining <= 4 || chunks_received % 32 == 0 {
                            info!(
                                "Audio writer queue: remaining={}/{} chunks_received={} samples_received={}",
                                queue_remaining,
                                AUDIO_WRITER_QUEUE_CAPACITY,
                                chunks_received,
                                samples_received
                            );
                        }
                        if let Some(saver) = incremental_saver.as_ref() {
                            let mut saver = saver.lock().await;
                            if let Err(e) = saver.add_chunk(chunk).await {
                                error!(
                                    "Audio writer failed; recoverable inputs must be preserved: {}",
                                    e
                                );
                                break Err(format!("Audio writer failed: {e}"));
                            }
                            checkpoint_count.store(
                                saver.get_checkpoint_count(),
                                std::sync::atomic::Ordering::SeqCst,
                            );
                        }
                    }
                    AudioWriterCommand::Finish(reply) => {
                        info!(
                            "Writer shutdown: Finish received after {} chunks / {} samples; queue remaining={}/{}; finalizing drained PCM",
                            chunks_received,
                            samples_received,
                            receiver.capacity(),
                            AUDIO_WRITER_QUEUE_CAPACITY
                        );
                        let result = match incremental_saver.as_ref() {
                            Some(saver) => {
                                let mut saver = saver.lock().await;
                                saver.finalize().await.map(Some).map_err(|e| e.to_string())
                            }
                            None => Ok(None),
                        };
                        if let Err(e) = &result {
                            error!("Audio finalize returned recoverable/error: {}", e);
                        }
                        finish_reply = Some(reply);
                        break result;
                    }
                }
            };
            // 无论是正常 Finish、取消、队列关闭还是 add_chunk 失败，writer 返回前都必须
            // 确认嵌套 encoder 已 join；失败结果也不得绕过这层清理。
            if let Some(saver) = incremental_saver.as_ref() {
                let cleanup_error = {
                    let mut saver = saver.lock().await;
                    saver.abort_and_join_encode_task().await
                };
                if let Err(cleanup_error) = cleanup_error {
                    error!("Nested encoder cleanup incomplete: {}", cleanup_error);
                    result = match result {
                        Ok(_) => Err(cleanup_error.to_string()),
                        Err(original) => Err(format!(
                            "{original}; nested encoder cleanup: {cleanup_error}"
                        )),
                    };
                }
            }
            if let Some(reply) = finish_reply {
                let _ = reply.send(result.clone());
            }
            info!("Writer shutdown: writer task ending after nested encoder cleanup");
            result
        }));
        Ok(sender)
    }

    /// Initialize meeting folder structure and metadata
    ///
    /// # Arguments
    /// * `base_folder` - Base recordings directory (from the user's preferences)
    /// * `meeting_name` - Name of the meeting
    /// * `create_checkpoints` - Whether to create .checkpoints/ directory and IncrementalAudioSaver
    fn initialize_meeting_folder(
        &mut self,
        base_folder: &PathBuf,
        meeting_name: &str,
        create_checkpoints: bool,
    ) -> Result<()> {
        // Create meeting folder structure (with or without .checkpoints/ subdirectory)
        // 文件夹名固定 Rec_ 前缀（语言无关）；会议标题仍记在 metadata.meeting_name
        let meeting_folder = create_meeting_folder(
            base_folder,
            super::audio_processing::MEETING_FOLDER_PREFIX,
            create_checkpoints,
        )?;

        if create_checkpoints {
            info!(
                "✅ Checkpoint directory initialized for single-owner writer: {}",
                meeting_name
            );
        } else {
            info!("⚠️  Skipped incremental audio saver (auto-save disabled)");
        }

        // Create initial metadata
        let metadata = MeetingMetadata {
            version: "1.0".to_string(),
            meeting_id: None, // Will be set by backend
            meeting_name: Some(meeting_name.to_string()),
            created_at: chrono::Utc::now().to_rfc3339(),
            completed_at: None,
            duration_seconds: None,
            devices: DeviceInfo {
                microphone: None, // Could be enhanced to store actual device names
                system_audio: None,
            },
            audio_file: if create_checkpoints {
                "audio.mp4".to_string()
            } else {
                "".to_string()
            },
            transcript_file: "transcripts.json".to_string(),
            sample_rate: 48000,
            status: "recording".to_string(),
            audio_samples: None,
            duration_source: None,
            history_commit_state: None,
            audio_mode: None,
            has_audio: None,
        };

        // Register before metadata becomes visible to the cold-start scan.
        super::orphan_recovery::exclude_new_recording(&meeting_folder);
        // Write initial metadata.json
        self.write_metadata(&meeting_folder, &metadata)?;

        self.meeting_folder = Some(meeting_folder.clone());
        self.metadata = Some(metadata);

        // 目录确定后启动后台合并写线程（每个会议目录一个；停止录音时 shutdown）。
        if let Some(mut old) = self.transcript_writer.take() {
            old.shutdown();
        }
        self.transcript_writer = Some(TranscriptIncrementalWriter::start(
            meeting_folder,
            self.transcript_segments.clone(),
        ));

        Ok(())
    }

    /// Write metadata.json to disk (atomic write with temp file)
    fn write_metadata(&self, folder: &PathBuf, metadata: &MeetingMetadata) -> Result<()> {
        let metadata_path = folder.join("metadata.json");
        let temp_path = folder.join(".metadata.json.tmp");

        let json_string = serde_json::to_string_pretty(metadata)?;
        std::fs::write(&temp_path, json_string)?;
        std::fs::rename(&temp_path, &metadata_path)?; // Atomic

        Ok(())
    }

    /// Write transcripts.json to disk (atomic write with temp file and validation)
    fn write_transcripts_json(&self, folder: &PathBuf) -> Result<()> {
        // Clone segments to avoid holding lock during I/O
        let segments_clone = if let Ok(segments) = self.transcript_segments.lock() {
            segments.clone()
        } else {
            error!("Failed to lock transcript segments for writing");
            return Err(anyhow::anyhow!("Failed to lock transcript segments"));
        };

        write_transcripts_json_snapshot(folder, &segments_clone)?;
        info!(
            "✅ Successfully wrote transcripts.json with {} segments",
            segments_clone.len()
        );
        Ok(())
    }

    // in frontend/src-tauri/src/audio/recording_saver.rs
    pub fn get_stats(&self) -> (usize, u32) {
        (
            self.checkpoint_count
                .load(std::sync::atomic::Ordering::SeqCst) as usize,
            48000,
        )
    }

    async fn abort_nested_encoder(&mut self) -> Result<(), String> {
        let Some(saver) = self.incremental_saver.clone() else {
            return Ok(());
        };
        let mut saver = saver.lock().await;
        saver
            .abort_and_join_encode_task()
            .await
            .map_err(|e| e.to_string())
    }

    /// Pipeline producers have stopped. Queue Finish in FIFO order without
    /// waiting for AAC. If the channel is full, the bounded join path below
    /// retains the sender and will send Finish once space opens up.
    pub(crate) fn begin_audio_finalize(&mut self) {
        if let Some(sender) = &self.audio_sender {
            let (reply, _) = tokio::sync::oneshot::channel();
            if sender.inner.try_send(AudioWriterCommand::Finish(reply)).is_ok() {
                self.audio_sender.take();
            }
        }
    }

    async fn shutdown_audio_writer(&mut self) -> Result<Option<PathBuf>, String> {
        if self.audio_sender.is_none()
            && self
                .audio_cancellation
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
        {
            if let Some(result) = &self.last_audio_result {
                // 上次清理若连第二次 join 都超时，handle 仍保留；重复停止不得无界等待。
                return result.clone();
            }
        }
        if self.audio_writer.is_none() {
            if let Some(result) = &self.last_audio_result {
                info!("Writer shutdown: repeated stop returns the previous outcome");
                return result.clone();
            }
        }
        info!("Writer shutdown: closing sender and sending Finish");
        if let Some(sender) = self.audio_sender.take() {
            match sender.finish().await {
                Ok(receiver) => {
                    // Finish 只需排队；最终结果由下方 writer JoinHandle 返回。reply 不再二次等待。
                    drop(receiver);
                }
                Err(e) => warn!("Writer shutdown: Finish could not be sent: {}", e),
            }
        }
        // 通过 &mut 等待，handle 在所有 await 期间都留在 self；外层 timeout drop future 后
        // abort_audio_writer 仍找得到同一 writer，不会把 JoinHandle 局部 drop 成 detach。
        let Some(handle) = self.audio_writer.as_mut() else {
            return Ok(None);
        };
        let mut result = match handle.await {
            Ok(result) => {
                info!("Writer shutdown: writer JoinHandle awaited");
                result
            }
            Err(e) => Err(format!("Audio writer task join failed: {e}")),
        };
        self.audio_writer.take();
        if let Err(cleanup_error) = self.abort_nested_encoder().await {
            result = match result {
                Ok(_) => Err(format!("Nested encoder cleanup failed: {cleanup_error}")),
                Err(original) => Err(format!(
                    "{original}; nested encoder cleanup: {cleanup_error}"
                )),
            };
        }
        self.last_audio_result = Some(result.clone());
        result
    }

    pub(crate) fn audio_cancellation_token(&self) -> Option<CancellationToken> {
        self.audio_cancellation.clone()
    }

    /// 外层 save backstop/Drop 的显式收尾：取消 + kill/wait FFmpeg + 有界 join writer。
    pub async fn abort_audio_writer(&mut self) -> Result<(), String> {
        // 给嵌套 encoder 的 5s + 2s 清理留下完整时间，不让外层先于它 abort。
        self.abort_audio_writer_with_limits(
            std::time::Duration::from_secs(8),
            std::time::Duration::from_secs(2),
        )
        .await
    }

    async fn abort_audio_writer_with_limits(
        &mut self,
        cooperative_grace: std::time::Duration,
        abort_grace: std::time::Duration,
    ) -> Result<(), String> {
        self.audio_sender.take();
        if let Some(cancellation) = &self.audio_cancellation {
            cancellation.cancel();
        }
        if self.audio_writer.is_none() {
            // writer join 后可能正在等待嵌套 encoder；外层 timeout 打断那一刻后，
            // 这里仍必须进入共享 saver，不能因 writer=None 误报 cleanup 完成。
            let nested_cleanup = self.abort_nested_encoder().await;
            self.last_audio_result = Some(Err(
                "Audio save was cancelled before completion; recovery inputs preserved".to_string(),
            ));
            return nested_cleanup;
        }
        let outcome = {
            let handle = self.audio_writer.as_mut().expect("checked above");
            abort_and_join_bounded(handle, cooperative_grace, abort_grace).await
        };
        self.last_audio_result = Some(Err(
            "Audio save was cancelled before completion; recovery inputs preserved".to_string(),
        ));
        match outcome {
            BoundedJoinOutcome::Joined(result) => {
                self.audio_writer.take();
                let nested_cleanup = self.abort_nested_encoder().await;
                match (result, nested_cleanup) {
                    (_, Err(cleanup)) => Err(format!(
                        "Audio writer joined but nested encoder cleanup is incomplete: {cleanup}"
                    )),
                    (Ok(_), Ok(())) => Ok(()),
                    (Err(e), Ok(())) => Err(format!(
                        "Audio writer joined with cancellation/abort error: {e}"
                    )),
                }
            }
            BoundedJoinOutcome::TimedOut => Err(
                "Audio writer did not finish after bounded abort; JoinHandle retained for retry"
                    .to_string(),
            ),
        }
    }

    /// 文本、音频、metadata 分阶段提交；音频失败不能把文本一起拖丢。
    pub async fn stop_and_save<R: Runtime>(
        &mut self,
        app: &AppHandle<R>,
        recording_duration: Option<f64>,
    ) -> Result<RecordingSaveOutcome, String> {
        let transcript_error = self.prepare_transcript();
        self.finish_audio(app, recording_duration, transcript_error).await
    }

    pub(crate) fn saves_audio(&self) -> bool {
        self.auto_save
    }

    pub(crate) fn prepare_transcript(&mut self) -> Option<String> {
        info!("Stopping recording saver: transcript writer first, then audio writer drain");

        if let Some(mut writer) = self.transcript_writer.take() {
            writer.shutdown();
            info!("Transcript writer shutdown completed");
        }
        if let Ok(mut segments) = self.transcript_segments.lock() {
            for seg in segments.iter_mut() {
                if seg.translation.is_empty() {
                    if let Some(t) = crate::translation::final_translation(seg.sequence_id) {
                        seg.translation = t;
                    }
                }
            }
        }

        if let Some(folder) = &self.meeting_folder {
            match self.write_transcripts_json(folder) {
                Ok(()) => {
                    let path = folder.join("transcripts.json");
                    if path.is_file() {
                        info!("History transcript file verified: {}", path.display());
                        None
                    } else {
                        Some("Transcript file verification failed".to_string())
                    }
                }
                Err(e) => {
                    error!("❌ Final transcript save failed: {}", e);
                    Some(format!("Failed to save transcripts: {e}"))
                }
            }
        } else {
            Some("Meeting folder missing for transcript save".to_string())
        }
    }

    pub(crate) async fn finish_audio<R: Runtime>(
        &mut self,
        app: &AppHandle<R>,
        recording_duration: Option<f64>,
        transcript_error: Option<String>,
    ) -> Result<RecordingSaveOutcome, String> {
        let audio_result = self.shutdown_audio_writer().await;
        let (audio_path, audio_error) = match audio_result {
            Ok(path) => {
                if let Some(path) = &path {
                    info!("✅ Audio finalize validated: {}", path.display());
                }
                (path, None)
            }
            Err(e) => {
                error!("❌ Audio save recoverable/error: {}", e);
                (None, Some(e))
            }
        };

        let status = if transcript_error.is_some() {
            "error"
        } else if audio_error.is_some() {
            "recoverable"
        } else {
            "completed"
        }
        .to_string();
        let audio_path_string = audio_path.as_ref().map(|p| p.to_string_lossy().to_string());
        let outcome_error = transcript_error.or(audio_error);

        // Trusted sample count from the writer (independent of transcript
        // sentence timing). Only available after a successful audio finalize.
        let trusted_samples = if audio_path.is_some() {
            match &self.incremental_saver {
                Some(saver) => {
                    let saver = saver.lock().await;
                    let samples = saver.total_sample_count();
                    let sample_rate = saver.sample_rate();
                    (samples > 0 && sample_rate > 0).then_some((samples, sample_rate))
                }
                None => None,
            }
        } else {
            None
        };

        if let (Some(folder), Some(mut metadata)) = (&self.meeting_folder, self.metadata.clone()) {
            metadata.status = status.clone();
            metadata.completed_at = if status == "completed" {
                Some(chrono::Utc::now().to_rfc3339())
            } else {
                None
            };
            metadata.audio_file = audio_path_string.clone().unwrap_or_default();
            metadata.duration_seconds = trusted_samples
                .map(|(samples, rate)| samples as f64 / rate as f64)
                .or_else(|| {
                    audio_path.as_ref().and_then(|path| {
                        crate::audio::decoder::probe_audio_duration(path)
                            .ok()
                            .filter(|d| *d > 0.0)
                    })
                })
                // Clock/recording duration is only a fallback hint. The last
                // transcript sentence end is NEVER used as the duration:
                // trailing silence / transcript lag must not shorten it.
                .or_else(|| recording_duration.filter(|d| *d > 0.0));
            metadata.audio_samples = trusted_samples.map(|(samples, _)| samples);
            metadata.duration_source = trusted_samples.map(|_| "audio_samples".to_string());
            if status == "completed" {
                let has_finished_audio = audio_path.is_some();
                metadata.audio_mode = Some(if has_finished_audio {
                    "audio".to_string()
                } else {
                    "text_only".to_string()
                });
                metadata.has_audio = Some(has_finished_audio);
            } else {
                metadata.audio_mode = None;
                metadata.has_audio = None;
            }
            metadata.history_commit_state = (status == "completed").then(|| "pending".to_string());
            if let Err(e) = self.write_metadata(folder, &metadata) {
                error!("❌ Failed to persist {} metadata: {}", status, e);
                return Err(format!("Failed to update {status} metadata: {e}"));
            }
            info!(
                "History metadata persisted: status={} folder={}",
                status,
                folder.display()
            );
            self.metadata = Some(metadata);
        }

        if status == "completed" {
            if let Some(path) = &audio_path {
                let save_event = serde_json::json!({
                    "audio_file": path.to_string_lossy(),
                    "transcript_file": self.meeting_folder.as_ref()
                        .map(|f| f.join("transcripts.json").to_string_lossy().to_string()),
                    "meeting_name": self.meeting_name,
                    "meeting_folder": self.meeting_folder.as_ref()
                        .map(|f| f.to_string_lossy().to_string())
                });
                if let Err(e) = app.emit("recording-saved", &save_event) {
                    warn!("Failed to emit recording-saved event: {}", e);
                }
            }
            if let Ok(mut segments) = self.transcript_segments.lock() {
                segments.clear();
            }
        } else {
            warn!(
                "Recording save did not complete: status={} error={:?}; recovery data retained",
                status, outcome_error
            );
        }

        Ok(RecordingSaveOutcome {
            audio_path: audio_path_string,
            status,
            error: outcome_error,
        })
    }

    /// Get the meeting folder path (for passing to backend)
    pub fn get_meeting_folder(&self) -> Option<&PathBuf> {
        self.meeting_folder.as_ref()
    }

    /// Get accumulated transcript segments (for reload sync)
    pub fn get_transcript_segments(&self) -> Vec<TranscriptSegment> {
        if let Ok(segments) = self.transcript_segments.lock() {
            segments.clone()
        } else {
            Vec::new()
        }
    }

    /// Get meeting name (for reload sync)
    pub fn get_meeting_name(&self) -> Option<String> {
        self.meeting_name.clone()
    }
}

impl Default for RecordingSaver {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for RecordingSaver {
    fn drop(&mut self) {
        // 同步 Drop 只能做最后防线，不能冒充 async join/reap 已完成。
        // 正常停止、外层 backstop 和关窗都必须在到达这里前调用 abort_audio_writer。
        self.audio_sender.take();
        if let Some(cancellation) = &self.audio_cancellation {
            cancellation.cancel();
        }
        if let Some(handle) = self.audio_writer.take() {
            handle.abort();
        }
    }
}

#[cfg(test)]
mod transcript_writer_tests {
    use super::*;

    #[test]
    fn display_time_is_recording_relative() {
        assert_eq!(format_audio_display_time(0.0), "[00:00]");
        assert_eq!(format_audio_display_time(31.9), "[00:31]");
        assert_eq!(format_audio_display_time(3661.0), "[1:01:01]");
    }

    #[test]
    fn archive_moves_recording_folder_under_archive() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Recordings");
        let rec = root.join("Rec_2026-12-10_13-14-17");
        std::fs::create_dir_all(&rec).unwrap();
        std::fs::write(rec.join("transcripts.json"), b"{}").unwrap();

        let archived = archive_recording_folder(&root, &rec, "rec-1")
            .unwrap()
            .expect("folder should be archived");
        let canonical_root = root.canonicalize().unwrap();
        assert!(archived.starts_with(canonical_root.join(".archive")));
        assert!(!rec.exists(), "原目录必须已被移走");
        assert!(archived.join("transcripts.json").exists());
    }

    #[test]
    fn archive_rejects_folder_outside_recordings_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Recordings");
        std::fs::create_dir_all(&root).unwrap();
        let outside = dir.path().join("Outside");
        std::fs::create_dir_all(&outside).unwrap();

        assert!(archive_recording_folder(&root, &outside, "rec-1").is_err());
        assert!(outside.exists(), "越界目录不得被移动");
    }

    fn seg(seq: u64, text: &str) -> TranscriptSegment {
        TranscriptSegment {
            id: format!("seg_{}", seq),
            text: text.to_string(),
            audio_start_time: 0.0,
            audio_end_time: 0.0,
            duration: 0.0,
            display_time: "[00:00]".to_string(),
            confidence: 1.0,
            sequence_id: seq,
            translation: String::new(),
        }
    }

    fn read_segments(folder: &Path) -> Vec<TranscriptSegment> {
        let raw = std::fs::read_to_string(folder.join("transcripts.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        serde_json::from_value(v["segments"].clone()).unwrap()
    }

    /// 合并写：短时间内的多次变更只落盘少数几次，且最终文件是最新快照。
    #[test]
    fn incremental_writer_coalesces_and_lands_latest_snapshot() {
        let dir = std::env::temp_dir().join(format!(
            "vox_transcript_writer_{}_{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let segments = Arc::new(Mutex::new(Vec::<TranscriptSegment>::new()));
        let mut writer = TranscriptIncrementalWriter::start(dir.clone(), segments.clone());

        // 模拟 partial：1.5 秒窗口内连续 20 次变更（真实场景约 1~3 次/秒）
        for i in 0..20u64 {
            segments.lock().unwrap().push(seg(i, &format!("片段{}", i)));
            writer.mark_dirty();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        // 等后台线程把最后一个窗口写完
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut landed = Vec::new();
        while std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(100));
            if dir.join("transcripts.json").exists() {
                landed = read_segments(&dir);
                if landed.len() == 20 {
                    break;
                }
            }
        }

        assert_eq!(landed.len(), 20, "最终快照必须是全部 20 段");
        assert_eq!(landed[19].text, "片段19");

        // 关键回归：20 次变更绝不应该写 20 次盘（合并窗口 1.5s / 变更间隔 20ms）
        // Count only this writer's successful background writes: the old
        // process-wide static counter included writes from other tests and
        // made this assertion depend on test scheduling.
        let writes = writer.successful_write_count();
        assert!(
            writes >= 1 && writes <= 5,
            "20 次变更应被合并成 1~5 次写盘，实际 {} 次",
            writes
        );

        writer.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// shutdown 之后不再有后台写：最终写盘（带译文）不会被旧快照覆盖。
    #[test]
    fn shutdown_stops_background_writes_before_final_write() {
        let dir = std::env::temp_dir().join(format!(
            "vox_transcript_writer_stop_{}_{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let segments = Arc::new(Mutex::new(vec![seg(1, "原文")]));
        let mut writer = TranscriptIncrementalWriter::start(dir.clone(), segments.clone());
        writer.mark_dirty();
        std::thread::sleep(std::time::Duration::from_millis(200)); // 让它在飞
        writer.shutdown();

        // 模拟停止流程：回填译文后做最终同步写
        segments.lock().unwrap()[0].translation = "译文".to_string();
        let snapshot = segments.lock().unwrap().clone();
        write_transcripts_json_snapshot(&dir, &snapshot).unwrap();

        // 再等一会儿：shutdown 之后不应再有任何后台写把译文抹掉
        std::thread::sleep(std::time::Duration::from_millis(300));
        let landed = read_segments(&dir);
        assert_eq!(landed.len(), 1);
        assert_eq!(landed[0].translation, "译文", "最终写盘后不得被旧快照覆盖");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod audio_writer_tests {
    use super::*;
    use crate::audio::ffmpeg::find_existing_ffmpeg_path;
    use crate::audio::recording_state::DeviceType;

    fn chunk(seconds: f64, id: u64) -> AudioChunk {
        AudioChunk {
            data: vec![if id % 2 == 0 { 0.2 } else { 0.4 }; (seconds * 48000.0) as usize],
            sample_rate: 48000,
            timestamp: id as f64 * seconds,
            chunk_id: id,
            device_type: DeviceType::Microphone,
        }
    }

    fn start_saver(base: &Path, program: PathBuf) -> (RecordingSaver, RecordingAudioSender) {
        let mut saver = RecordingSaver::new();
        saver.set_meeting_name(Some("writer-test".to_string()));
        saver.ffmpeg_for_test = Some(program);
        let sender = saver.start_accumulation(true, base.to_path_buf()).unwrap();
        (saver, sender)
    }

    #[tokio::test]
    async fn audio_can_finish_during_translation_without_losing_the_join() {
        let temp = tempfile::tempdir().unwrap();
        let program = find_existing_ffmpeg_path().expect("测试需要 FFmpeg");
        let (mut saver, sender) = start_saver(temp.path(), program);
        sender.send(chunk(1.0,0)).await.unwrap();
        drop(sender);
        saver.begin_audio_finalize();
        saver.begin_audio_finalize();
        assert!(saver.audio_sender.is_none());
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            while !saver.audio_writer.as_ref().unwrap().is_finished() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        let path = saver.shutdown_audio_writer().await.unwrap().unwrap();
        assert!(path.is_file());
        assert_eq!(saver.shutdown_audio_writer().await.unwrap(), Some(path));
    }

    #[tokio::test]
    async fn finish_drains_backlog_and_repeated_stop_returns_same_completed_audio() {
        let temp = tempfile::tempdir().unwrap();
        let program = find_existing_ffmpeg_path().expect("测试需要 FFmpeg");
        let (mut saver, sender) = start_saver(temp.path(), program.clone());
        for id in 0..200 {
            sender.send(chunk(0.01, id)).await.unwrap();
        }
        drop(sender);
        let path = saver
            .shutdown_audio_writer()
            .await
            .unwrap()
            .expect("必须生成音频");
        let measured = crate::audio::encode::validate_audio_file_with(
            &program,
            &path,
            Some(2.0),
            std::time::Duration::from_secs(10),
        )
        .await
        .unwrap();
        assert!((measured - 2.0).abs() < 0.3, "不得截断队列尾音：{measured}");
        let repeated = saver.shutdown_audio_writer().await.unwrap().unwrap();
        assert_eq!(repeated, path);
        assert!(path.parent().unwrap().join(".checkpoints").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn audio_failure_still_persists_transcript_and_translation() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let mut script = tempfile::NamedTempFile::new().unwrap();
        script.write_all(b"#!/bin/sh\nexit 9\n").unwrap();
        script.flush().unwrap();
        let mut permissions = script.as_file().metadata().unwrap().permissions();
        permissions.set_mode(0o755);
        script.as_file().set_permissions(permissions).unwrap();

        let temp = tempfile::tempdir().unwrap();
        let (mut saver, sender) = start_saver(temp.path(), script.path().to_path_buf());
        saver.add_transcript_segment(TranscriptSegment {
            id: "seg-with-translation".to_string(),
            text: "source text".to_string(),
            audio_start_time: 0.0,
            audio_end_time: 0.1,
            duration: 0.1,
            display_time: "[00:00]".to_string(),
            confidence: 0.9,
            sequence_id: 42,
            translation: "saved translation".to_string(),
        });
        sender.send(chunk(0.1, 0)).await.unwrap();
        drop(sender);
        let app = tauri::test::mock_app();
        let outcome = saver.stop_and_save(app.handle(), Some(0.1)).await.unwrap();
        assert_eq!(outcome.status, "recoverable");
        let folder = saver.get_meeting_folder().unwrap();
        let transcript = std::fs::read_to_string(folder.join("transcripts.json")).unwrap();
        assert!(transcript.contains("source text"));
        assert!(transcript.contains("saved translation"));
        let metadata = std::fs::read_to_string(folder.join("metadata.json")).unwrap();
        assert!(metadata.contains("recoverable"));
        assert!(!folder.join("audio.mp4").exists());
        assert!(folder
            .join(".checkpoints/audio_chunk_000.recovery.wav")
            .is_file());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_during_hung_encode_with_backlog_is_bounded_recoverable_and_idempotent() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let mut script = tempfile::NamedTempFile::new().unwrap();
        script
            .write_all(b"#!/bin/sh\nexec /bin/sleep 30\n")
            .unwrap();
        script.flush().unwrap();
        let mut permissions = script.as_file().metadata().unwrap().permissions();
        permissions.set_mode(0o755);
        script.as_file().set_permissions(permissions).unwrap();

        let temp = tempfile::tempdir().unwrap();
        let (mut saver, sender) = start_saver(temp.path(), script.path().to_path_buf());
        let feeding_started = std::time::Instant::now();
        for id in 0..61 {
            sender.send(chunk(0.5, id)).await.unwrap();
        }
        assert!(
            feeding_started.elapsed() < std::time::Duration::from_millis(1500),
            "后台 FFmpeg 卡死不得重新阻塞 PCM writer / 上行背压: {:?}",
            feeding_started.elapsed()
        );
        drop(sender);
        let started = std::time::Instant::now();
        let first = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            saver.shutdown_audio_writer(),
        )
        .await
        .expect("停止必须有界返回");
        assert!(first.is_err(), "FFmpeg 卡死不得报告 completed");
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        let repeated = saver.shutdown_audio_writer().await;
        assert_eq!(first.unwrap_err(), repeated.unwrap_err());

        let folder = saver.get_meeting_folder().unwrap();
        let recovery0 = folder.join(".checkpoints/audio_chunk_000.recovery.wav");
        let recovery1 = folder.join(".checkpoints/audio_chunk_001.recovery.wav");
        assert!(
            recovery0.is_file() && recovery1.is_file(),
            "30s + 0.5s 都必须保留"
        );
        let program = find_existing_ffmpeg_path().expect("验证 WAV 需要 FFmpeg");
        let first_duration = crate::audio::encode::validate_audio_file_with(
            &program,
            &recovery0,
            Some(30.0),
            std::time::Duration::from_secs(10),
        )
        .await
        .unwrap();
        let tail_duration = crate::audio::encode::validate_audio_file_with(
            &program,
            &recovery1,
            Some(0.5),
            std::time::Duration::from_secs(10),
        )
        .await
        .unwrap();
        assert!((first_duration - 30.0).abs() < 0.3);
        assert!((tail_duration - 0.5).abs() < 0.3);
        assert!(!folder.join("audio.mp4").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn outer_timeout_can_reclaim_cancel_join_writer_and_repeat_stop_without_detached_work() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let pid_file = tempfile::NamedTempFile::new().unwrap();
        let mut script = tempfile::NamedTempFile::new().unwrap();
        script
            .write_all(
                format!(
                    "#!/bin/sh\necho $$ > '{}'\nfor arg in \"$@\"; do last=$arg; done\n: > \"$last\"\nexec /bin/sleep 30\n",
                    pid_file.path().display()
                )
                .as_bytes(),
            )
            .unwrap();
        script.flush().unwrap();
        let mut permissions = script.as_file().metadata().unwrap().permissions();
        permissions.set_mode(0o755);
        script.as_file().set_permissions(permissions).unwrap();

        let temp = tempfile::tempdir().unwrap();
        let (mut saver, sender) = start_saver(temp.path(), script.path().to_path_buf());
        sender.send(chunk(30.5, 0)).await.unwrap();
        for _ in 0..100 {
            if !std::fs::read_to_string(pid_file.path())
                .unwrap_or_default()
                .trim()
                .is_empty()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        drop(sender);
        // 外层 timeout 必须真正获胜，而不是等内部 2s 超时；随后显式清理同一 writer。
        let outer = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            saver.shutdown_audio_writer(),
        )
        .await;
        assert!(outer.is_err(), "测试必须覆盖外层 future 被取消");
        assert!(
            saver.audio_writer.is_some(),
            "timeout 后 JoinHandle 必须仍可由 owner 回收"
        );
        let started = std::time::Instant::now();
        saver.abort_audio_writer().await.unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert!(saver.audio_writer.is_none());
        let first_error = saver.last_audio_result.clone().unwrap().unwrap_err();
        let repeated = saver.shutdown_audio_writer().await.unwrap_err();
        assert_eq!(repeated, first_error);

        let pid = std::fs::read_to_string(pid_file.path()).unwrap();
        let alive = std::process::Command::new("ps")
            .args(["-p", pid.trim(), "-o", "stat="])
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&alive.stdout).trim().is_empty());
        let folder = saver.get_meeting_folder().unwrap();
        for directory in [folder.clone(), folder.join(".checkpoints")] {
            for entry in std::fs::read_dir(directory).unwrap() {
                let name = entry.unwrap().file_name().to_string_lossy().to_string();
                assert!(
                    !name.contains(".tmp.") && !name.starts_with(".concat."),
                    "残留 {name}"
                );
            }
        }
        assert!(folder
            .join(".checkpoints/audio_chunk_000.recovery.wav")
            .is_file());
        assert!(!folder.join("audio.mp4").exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn writer_second_join_timeout_retains_handle_and_can_be_retried() {
        let mut saver = RecordingSaver::new();
        saver.audio_cancellation = Some(CancellationToken::new());
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        saver.audio_writer = Some(tokio::spawn(async move {
            let _ = started_tx.send(());
            std::thread::sleep(std::time::Duration::from_millis(500));
            Ok::<Option<PathBuf>, String>(None)
        }));
        started_rx.await.unwrap();
        let started = std::time::Instant::now();
        let error = saver
            .abort_audio_writer_with_limits(
                std::time::Duration::from_millis(20),
                std::time::Duration::from_millis(20),
            )
            .await
            .unwrap_err();
        assert!(error.contains("JoinHandle retained"), "{error}");
        assert!(started.elapsed() < std::time::Duration::from_millis(300));
        assert!(saver.audio_writer.is_some(), "第二次超时不得 drop 所有权");
        let repeated = saver.shutdown_audio_writer().await.unwrap_err();
        assert!(repeated.contains("cancelled before completion"));

        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        let _ = saver
            .abort_audio_writer_with_limits(
                std::time::Duration::from_secs(1),
                std::time::Duration::from_secs(1),
            )
            .await;
        assert!(
            saver.audio_writer.is_none(),
            "阻塞结束后同一 handle 必须可重试 join"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn abort_after_writer_join_still_cleans_nested_encoder() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let pid_file = tempfile::NamedTempFile::new().unwrap();
        let mut script = tempfile::NamedTempFile::new().unwrap();
        script
            .write_all(
                format!(
                    "#!/bin/sh\necho $$ > '{}'\nfor arg in \"$@\"; do last=$arg; done\n: > \"$last\"\nexec /bin/sleep 30\n",
                    pid_file.path().display()
                )
                .as_bytes(),
            )
            .unwrap();
        script.flush().unwrap();
        let mut permissions = script.as_file().metadata().unwrap().permissions();
        permissions.set_mode(0o755);
        script.as_file().set_permissions(permissions).unwrap();

        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("already-joined-writer");
        std::fs::create_dir_all(folder.join(".checkpoints")).unwrap();
        let mut incremental = IncrementalAudioSaver::new_with_ffmpeg(
            folder.clone(),
            48000,
            Some(script.path().to_path_buf()),
            std::time::Duration::from_secs(30),
            std::time::Duration::from_secs(30),
        )
        .unwrap();
        incremental.add_chunk(chunk(30.0, 0)).await.unwrap();
        for _ in 0..100 {
            if !std::fs::read_to_string(pid_file.path())
                .unwrap_or_default()
                .trim()
                .is_empty()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let mut saver = RecordingSaver::new();
        saver.incremental_saver = Some(Arc::new(tokio::sync::Mutex::new(incremental)));
        saver.audio_cancellation = Some(CancellationToken::new());
        assert!(
            saver.audio_writer.is_none(),
            "精确模拟 writer 已 join 的竞态"
        );

        saver.abort_audio_writer().await.unwrap();
        let pid = std::fs::read_to_string(pid_file.path()).unwrap();
        let process = std::process::Command::new("ps")
            .args(["-p", pid.trim(), "-o", "stat="])
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&process.stdout).trim().is_empty(),
            "writer=None 不得跳过嵌套 FFmpeg 清理"
        );
        for entry in std::fs::read_dir(folder.join(".checkpoints")).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            assert!(!name.contains(".tmp.") && !name.starts_with(".concat."));
        }
    }

    #[tokio::test]
    async fn completed_stop_writes_pending_history_with_sample_count_duration() {
        let temp = tempfile::tempdir().unwrap();
        let program = find_existing_ffmpeg_path().expect("测试需要 FFmpeg");
        let (mut saver, sender) = start_saver(temp.path(), program);
        saver.add_transcript_segment(TranscriptSegment {
            id: "seg_0".to_string(),
            text: "文字只到 0.2 秒".to_string(),
            audio_start_time: 0.0,
            audio_end_time: 0.2,
            duration: 0.2,
            display_time: "[00:00]".to_string(),
            confidence: 0.9,
            sequence_id: 0,
            translation: String::new(),
        });
        sender.send(chunk(1.0, 0)).await.unwrap();
        drop(sender);
        let app = tauri::test::mock_app();
        // Pass a deliberately lower old-style recording_duration: the trusted
        // sample count (48000 = 1.0s) must determine metadata duration.
        let outcome = saver.stop_and_save(app.handle(), Some(0.2)).await.unwrap();
        assert_eq!(outcome.status, "completed");
        let folder = saver.get_meeting_folder().unwrap().clone();
        let meta: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(folder.join("metadata.json")).unwrap())
                .unwrap();
        assert_eq!(meta["status"], "completed");
        assert_eq!(meta["audio_samples"], 48000);
        assert_eq!(meta["duration_source"], "audio_samples");
        assert_eq!(meta["history_commit_state"], "pending");
        assert!(
            (meta["duration_seconds"].as_f64().unwrap() - 1.0).abs() < 0.25,
            "sample duration must win over text/clock: {meta}"
        );
        assert!(
            folder.join(".checkpoints").exists(),
            "checkpoint cleanup belongs to the history-commit caller"
        );

        crate::audio::orphan_recovery::mark_history_committed(&folder).unwrap();
        let meta: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(folder.join("metadata.json")).unwrap())
                .unwrap();
        assert_eq!(meta["history_commit_state"], "committed");
        crate::audio::incremental_saver::cleanup_checkpoints_after_validated_history(&folder)
            .await
            .unwrap();
        assert!(!folder.join(".checkpoints").exists());
    }

    #[tokio::test]
    async fn text_only_save_persists_explicit_audio_mode_marker() {
        let temp = tempfile::tempdir().unwrap();
        let mut saver = RecordingSaver::new();
        saver.set_meeting_name(Some("text-only-marker".to_string()));
        let _sender = saver
            .start_accumulation(false, temp.path().to_path_buf())
            .unwrap();
        saver.add_transcript_segment(TranscriptSegment {
            id: "seg_0".to_string(),
            text: "仅文字录音".to_string(),
            audio_start_time: 0.0,
            audio_end_time: 1.0,
            duration: 1.0,
            display_time: "[00:00]".to_string(),
            confidence: 0.9,
            sequence_id: 0,
            translation: String::new(),
        });
        let app = tauri::test::mock_app();
        let outcome = saver.stop_and_save(app.handle(), Some(1.0)).await.unwrap();
        assert_eq!(outcome.status, "completed");
        assert!(outcome.audio_path.is_none());
        let folder = saver.get_meeting_folder().unwrap().clone();
        let meta: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(folder.join("metadata.json")).unwrap())
                .unwrap();
        assert_eq!(meta["status"], "completed");
        assert_eq!(meta["audio_mode"], "text_only");
        assert_eq!(meta["has_audio"], false);
        assert_eq!(meta["history_commit_state"], "pending");
        assert!(!folder.join("audio.mp4").exists());
        assert!(!folder.join(".checkpoints").exists());
    }
}
