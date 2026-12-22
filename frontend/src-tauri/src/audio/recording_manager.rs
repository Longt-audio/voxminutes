use anyhow::Result;
use log::{debug, error, info, warn};
use std::sync::Arc;
use tokio::sync::mpsc;
use tauri::Emitter;

use super::devices::{
    default_input_device, default_output_device, list_audio_devices, AudioDevice,
};

#[cfg(target_os = "macos")]
use super::devices::get_safe_recording_devices_macos;

use super::device_monitor::{AudioDeviceMonitor, DeviceEvent, DeviceMonitorType};
use super::pipeline::{AudioPipelineManager, SharedTranscriptionFeed, TranscriptionFeed};
use super::recording_saver::{RecordingSaveOutcome, RecordingSaver};
use super::recording_state::{AudioChunk, DeviceType as RecordingDeviceType, RecordingState};
use super::stream::AudioStreamManager;

/// 录音保存失败时给前端的用户可读提示（2026-10-18 日志排查）：
/// 「No audio checkpoints」= 整场没有任何音频块（常见于没有麦克风、默认系统音频
/// 设备是 HDMI 显示器且没有播放声音）。此前只写 ERROR 日志，前端仍显示停止成功，
/// 用户不知道录音没保存。这里补发 recording-error，由全局 toast 明确告知。
fn emit_save_error<R: tauri::Runtime>(app: &tauri::AppHandle<R>, raw: &str) {
    let msg = if raw.contains("No audio checkpoints") {
        "本次录音没有采集到任何音频（麦克风或系统音频设备可能不可用），未生成录音文件。请检查设备后重试。"
    } else {
        "音频未能完成保存；文本和可恢复音频分片已保留。请在历史记录中查看恢复状态，并附日志反馈。"
    };
    let _ = app.emit("recording-error", msg.to_string());
}

/// Stream manager type enumeration
pub enum StreamManagerType {
    Standard(AudioStreamManager),
}

/// Simplified recording manager that coordinates all audio components
pub struct RecordingManager {
    state: Arc<RecordingState>,
    stream_manager: AudioStreamManager,
    pipeline_manager: AudioPipelineManager,
    recording_saver: RecordingSaver,
    device_monitor: Option<AudioDeviceMonitor>,
    device_event_receiver: Option<mpsc::UnboundedReceiver<DeviceEvent>>,
    follow_mic: bool,
    follow_system: bool,
    /// 当前转写喂送通道（录音中热切换流式引擎的换接点；停止时需显式关闭，
    /// 否则转写任务的 receiver 永远收不到 None 而无法收尾）
    transcription_feed: Option<SharedTranscriptionFeed>,
    /// 「转写消费端意外死亡」上报回调（2026-10-16，C7）。录音路径注入；
    /// 每次 start_recording 都挂到新建的 feed 上（设备重建等 restart 路径也覆盖）。
    consumer_gone_callback: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    /// 停止流时在 cleanup() 之前抢出的有效录音时长（cleanup 会把 recording_start 清空，
    /// 之后 save_recording_only 再读 get_active_recording_duration 只能得到 None）
    last_stopped_duration: Option<f64>,
}

// SAFETY: RecordingManager contains types that we've marked as Send
unsafe impl Send for RecordingManager {}

impl RecordingManager {
    /// Create a new recording manager
    pub fn new() -> Self {
        let state = RecordingState::new();
        let stream_manager = AudioStreamManager::new(state.clone());
        let pipeline_manager = AudioPipelineManager::new();
        let (device_monitor, device_event_receiver) = AudioDeviceMonitor::new();

        Self {
            state,
            stream_manager,
            pipeline_manager,
            recording_saver: RecordingSaver::new(),
            device_monitor: Some(device_monitor),
            device_event_receiver: Some(device_event_receiver),
            follow_mic: false,
            follow_system: false,
            transcription_feed: None,
            consumer_gone_callback: None,
            last_stopped_duration: None,
        }
    }

    /// 当前转写喂送通道（热切换/停止时用）；未在录音时为 None。
    pub fn get_transcription_feed(&self) -> Option<SharedTranscriptionFeed> {
        self.transcription_feed.clone()
    }

    /// 关闭转写喂送通道并摘除引用：释放 sender，让当前转写任务收 None 收尾。
    /// 必须在「等转写任务结束」之前调用，否则任务永远等不到输入结束。
    fn close_transcription_feed(&mut self) {
        if let Some(feed) = self.transcription_feed.take() {
            TranscriptionFeed::close(&feed);
        }
    }

    /// Set whether this session should follow system default input/output devices.
    pub fn set_follow_flags(&mut self, follow_mic: bool, follow_system: bool) {
        self.follow_mic = follow_mic;
        self.follow_system = follow_system;
    }

    // Remove app handle storage for now - will be passed directly when saving

    /// Start recording with specified devices
    ///
    /// # Arguments
    /// * `microphone_device` - Optional microphone device to use
    /// * `system_device` - Optional system audio device to use
    /// * `auto_save` - Whether to save audio checkpoints (true) or just transcripts/metadata (false)
    /// * `save_folder` - Base recordings directory (from the user's preferences)
    pub async fn start_recording(
        &mut self,
        microphone_device: Option<Arc<AudioDevice>>,
        system_device: Option<Arc<AudioDevice>>,
        auto_save: bool,
        follow_mic: bool,
        follow_system: bool,
        bypass_vad: bool,
        save_folder: std::path::PathBuf,
    ) -> Result<mpsc::UnboundedReceiver<AudioChunk>> {
        info!(
            "Starting recording manager (auto_save: {}, follow_mic: {}, follow_system: {})",
            auto_save, follow_mic, follow_system
        );

        // 任务会话 id（2026-09-22）：一次录音 = 网关侧的一个积分任务。
        // 本次录音期间的所有远程调用（流式识别 / 逐块翻译 / 收尾总结）都带同一个
        // `x-vox-session` 头，网关据此把几百笔小额流水聚成「一次录音」的消耗，
        // 用户中心才能看到「这次录音的识别用了多少、翻译用了多少」。
        let session = crate::task_session::start_recording_session();
        info!("📊 录音任务会话: {}", session);

        self.follow_mic = follow_mic;
        self.follow_system = follow_system;

        // Set up transcription channel
        let (transcription_sender, transcription_receiver) =
            mpsc::unbounded_channel::<AudioChunk>();
        // 共享 feed cell：管线经它喂转写；录音中可热切换（换 sender），停止时显式关闭
        let feed = TranscriptionFeed::new_shared(transcription_sender);
        // 注入「消费端意外死亡」回调（C7）：把一次性回调包成可重复注入的 Arc 闭包，
        // 这样设备重建等 restart 路径也能覆盖。
        if let Some(cb) = &self.consumer_gone_callback {
            let cb = cb.clone();
            TranscriptionFeed::set_consumer_gone_callback(&feed, Box::new(move || cb()));
        }
        self.transcription_feed = Some(feed.clone());

        // CRITICAL FIX: Create recording sender for pre-mixed audio from pipeline
        // Pipeline will mix mic + system audio professionally and send to this channel
        // Pass auto_save to control whether audio checkpoints are created
        let recording_sender = self.recording_saver.start_accumulation(auto_save, save_folder)?;

        // Start recording state first
        self.state.start_recording()?;

        // Get device information for adaptive mixing
        // The pipeline uses device kind (Bluetooth vs Wired) to apply adaptive buffering:
        // - Bluetooth: Larger buffers (80-200ms) to handle jitter
        // - Wired: Smaller buffers (20-50ms) for low latency
        let (mic_name, mic_kind) = if let Some(ref mic) = microphone_device {
            let device_kind =
                super::device_detection::InputDeviceKind::detect(&mic.name, 512, 48000);
            (mic.name.clone(), device_kind)
        } else {
            (
                "No Microphone".to_string(),
                super::device_detection::InputDeviceKind::Unknown,
            )
        };

        let (sys_name, sys_kind) = if let Some(ref sys) = system_device {
            let device_kind =
                super::device_detection::InputDeviceKind::detect(&sys.name, 512, 48000);
            (sys.name.clone(), device_kind)
        } else {
            (
                "No System Audio".to_string(),
                super::device_detection::InputDeviceKind::Unknown,
            )
        };

        // Update recording metadata with device information
        self.recording_saver.set_device_info(
            microphone_device.as_ref().map(|d| d.name.clone()),
            system_device.as_ref().map(|d| d.name.clone()),
        );

        // Start the audio processing pipeline with FFmpeg adaptive mixer
        // Pipeline will: 1) Mix mic+system audio with adaptive buffering, 2) Send mixed to recording_sender,
        // 3) Apply VAD and send speech segments to transcription (or bypass VAD for X-ASR)
        self.pipeline_manager.start(
            self.state.clone(),
            feed,
            0,                      // Ignored - using dynamic sizing internally
            48000,                  // 48kHz sample rate
            Some(recording_sender), // CRITICAL: Pass recording sender to receive pre-mixed audio
            mic_name,
            mic_kind,
            sys_name,
            sys_kind,
            bypass_vad,
        )?;

        // Give the pipeline a moment to fully initialize before starting streams
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        // Start audio streams - they send RAW unmixed chunks to pipeline for mixing
        // Pipeline handles mixing and distribution to both recording and transcription
        self.stream_manager
            .start_streams(microphone_device.clone(), system_device.clone(), None)
            .await?;

        // Start device monitoring to detect disconnects
        if let Some(ref mut monitor) = self.device_monitor {
            if let Err(e) =
                monitor.start_monitoring(microphone_device.clone(), system_device.clone())
            {
                warn!("Failed to start device monitoring: {}", e);
                // Non-fatal - continue without monitoring
            } else {
                info!("✅ Device monitoring started");
            }
        }

        info!(
            "Recording manager started successfully with {} active streams",
            self.stream_manager.active_stream_count()
        );

        // Remember which default device names we are following, so we can detect changes.
        self.state.set_current_default_names(
            if follow_mic {
                microphone_device.as_ref().map(|d| d.name.clone())
            } else {
                None
            },
            if follow_system {
                system_device.as_ref().map(|d| d.name.clone())
            } else {
                None
            },
        );
        self.state.set_waiting_for_device(false);
        self.state.set_pending_device_check(false);
        self.state.set_rebuilding_streams(false);
        self.state
            .set_stream_failed(RecordingDeviceType::Microphone, false);
        self.state
            .set_stream_failed(RecordingDeviceType::System, false);

        Ok(transcription_receiver)
    }

    /// Start recording with default devices and auto_save setting
    ///
    /// # Arguments
    /// * `auto_save` - Whether to save audio checkpoints (true) or just transcripts/metadata (false)
    ///
    /// # Platform-Specific Behavior
    ///
    /// **macOS**: Uses smart device selection that automatically overrides
    /// Bluetooth devices to built-in wired devices for stable, consistent sample rates.
    /// This prevents Core Audio/ScreenCaptureKit from delivering variable sample rate
    /// streams that cause sync issues when mixing mic + system audio.
    ///
    /// **Windows/Linux**: Uses system default devices directly without override.
    ///
    /// # macOS Bluetooth Override Strategy
    ///
    /// - Microphone: If Bluetooth → Use built-in MacBook mic
    /// - Speaker: If Bluetooth → Use built-in MacBook speaker (for ScreenCaptureKit)
    /// - Each device is checked INDEPENDENTLY
    ///
    /// Rationale: Bluetooth devices on macOS can have variable sample rates as Core Audio
    /// and the Bluetooth stack may resample dynamically. Built-in devices provide
    /// fixed, consistent sample rates for reliable audio mixing.
    ///
    /// User still hears audio via Bluetooth (playback), but recording captures
    /// via stable wired path for best quality.
    pub async fn start_recording_with_defaults_and_auto_save(
        &mut self,
        auto_save: bool,
        bypass_vad: bool,
        save_folder: std::path::PathBuf,
    ) -> Result<mpsc::UnboundedReceiver<AudioChunk>> {
        #[cfg(target_os = "macos")]
        {
            info!("🎙️ [macOS] Starting recording with smart device selection (Bluetooth override enabled)");

            // Get safe recording devices with automatic Bluetooth fallback
            // This function handles all the detection and override logic for macOS
            let (microphone_device, system_device) = get_safe_recording_devices_macos()?;

            // Wrap in Arc for sharing across threads
            let microphone_device = microphone_device.map(Arc::new);
            let system_device = system_device.map(Arc::new);

            // Ensure at least microphone is available
            if microphone_device.is_none() {
                return Err(anyhow::anyhow!(
                    "❌ No microphone device available for recording"
                ));
            }

            // Start recording with selected devices and auto_save setting
            self.start_recording(
                microphone_device,
                system_device,
                auto_save,
                true,
                true,
                bypass_vad,
                save_folder,
            )
            .await
        }

        #[cfg(not(target_os = "macos"))]
        {
            info!("Starting recording with default devices");

            // Get default devices (no Bluetooth override on Windows/Linux)
            let microphone_device = match default_input_device() {
                Ok(device) => {
                    info!("Using default microphone: {}", device.name);
                    Some(Arc::new(device))
                }
                Err(e) => {
                    warn!("No default microphone available: {}", e);
                    None
                }
            };

            let system_device = match default_output_device() {
                Ok(device) => {
                    info!("Using default system audio: {}", device.name);
                    Some(Arc::new(device))
                }
                Err(e) => {
                    warn!("No default system audio available: {}", e);
                    None
                }
            };

            // Ensure at least microphone is available
            if microphone_device.is_none() {
                return Err(anyhow::anyhow!("No microphone device available"));
            }

            self.start_recording(
                microphone_device,
                system_device,
                auto_save,
                true,
                true,
                bypass_vad,
                save_folder,
            )
            .await
        }
    }

    /// Stop recording streams without saving (for use when waiting for transcription)
    pub async fn stop_streams_only(&mut self) -> Result<()> {
        info!("Stopping recording streams only");

        // Stop device monitoring
        if let Some(ref mut monitor) = self.device_monitor {
            monitor.stop_monitoring().await;
        }

        // Stop recording state first
        self.state.stop_recording();

        // Stop audio streams
        if let Err(e) = self.stream_manager.stop_streams() {
            error!("Error stopping audio streams: {}", e);
        }

        // Stop audio pipeline
        if let Err(e) = self.pipeline_manager.stop().await {
            error!("Error stopping audio pipeline: {}", e);
        }

        // 关闭转写喂送通道，让转写任务收尾（否则 receiver 永远等不到 None）
        self.close_transcription_feed();

        debug!("Recording streams stopped successfully");
        Ok(())
    }

    /// Stop streams and force immediate pipeline flush to process all accumulated audio
    pub async fn stop_streams_and_force_flush(&mut self) -> Result<()> {
        info!("🚀 Stopping recording streams with IMMEDIATE pipeline flush");

        // CRITICAL: Stop device monitor FIRST to prevent continuous WASAPI polling on Windows
        // This fixes the slow shutdown issue where device enumeration runs for 90+ seconds
        if let Some(ref mut monitor) = self.device_monitor {
            info!("Stopping device monitor first...");
            monitor.stop_monitoring().await;
        }

        // Stop recording state first - this clears device references
        self.state.stop_recording();

        // Stop audio streams immediately
        if let Err(e) = self.stream_manager.stop_streams() {
            error!("Error stopping audio streams: {}", e);
        }

        // CRITICAL: Force pipeline to flush ALL accumulated audio before stopping
        debug!("💨 Forcing pipeline to flush accumulated audio immediately");
        if let Err(e) = self.pipeline_manager.force_flush_and_stop().await {
            error!("Error during force flush: {}", e);
        }

        // 关闭转写喂送通道，让转写任务收尾（否则 receiver 永远等不到 None）
        self.close_transcription_feed();

        // CRITICAL: Full cleanup to release all Arc references and resources
        // This ensures microphone is released even if Drop is delayed
        // cleanup() 会清空 recording_start，先把有效时长抢出来留给 save_recording_only
        self.last_stopped_duration = self.state.get_active_recording_duration();
        self.state.cleanup();

        info!("✅ Recording streams stopped with immediate flush completed");
        Ok(())
    }

    pub(crate) fn begin_audio_finalize(&mut self) {
        self.recording_saver.begin_audio_finalize();
    }

    pub(crate) fn saves_audio(&self) -> bool {
        self.recording_saver.saves_audio()
    }

    pub(crate) fn prepare_transcript(&mut self) -> Option<String> {
        self.recording_saver.prepare_transcript()
    }

    pub(crate) async fn save_recording_only<R: tauri::Runtime>(
        &mut self,
        app: &tauri::AppHandle<R>,
        transcript_error: Option<String>,
    ) -> Result<RecordingSaveOutcome> {
        debug!("Saving recording with transcript chunks");
        let recording_duration = self
            .last_stopped_duration
            .take()
            .or_else(|| self.state.get_active_recording_duration());
        info!(
            "Recording duration from state: {}",
            recording_duration.map_or_else(|| "None".to_string(), |d| format!("{:.1}s", d))
        );

        let outcome = self
            .recording_saver
            .finish_audio(app, recording_duration, transcript_error)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        match outcome.status.as_str() {
            "completed" => {
                if let Some(path) = &outcome.audio_path {
                    info!("Recording audio and text saved successfully to: {}", path);
                } else {
                    info!("Transcript-only recording saved successfully");
                }
            }
            _ => {
                let message = outcome
                    .error
                    .as_deref()
                    .unwrap_or("Recording save did not complete");
                error!("Recording save status={} error={}", outcome.status, message);
                emit_save_error(app, message);
            }
        }
        Ok(outcome)
    }

    pub(crate) fn audio_cancellation_token(&self) -> Option<tokio_util::sync::CancellationToken> {
        self.recording_saver.audio_cancellation_token()
    }

    /// 外层保存超时后必须显式回收 writer；不能依赖 Drop JoinHandle（那会 detach）。
    pub async fn abort_audio_writer_after_timeout(&mut self) -> Result<(), String> {
        self.recording_saver.abort_audio_writer().await
    }

    /// Stop recording and save audio (legacy method)
    pub async fn stop_recording<R: tauri::Runtime>(
        &mut self,
        app: &tauri::AppHandle<R>,
    ) -> Result<()> {
        info!("Stopping recording manager");

        // Get recording duration BEFORE stopping (important!)
        let recording_duration = self.state.get_active_recording_duration();
        info!(
            "Recording duration before stop: {}",
            recording_duration.map_or_else(|| "None".to_string(), |d| format!("{:.1}s", d))
        );

        // Stop recording state first
        self.state.stop_recording();

        // Stop audio streams
        if let Err(e) = self.stream_manager.stop_streams() {
            error!("Error stopping audio streams: {}", e);
        }

        // Stop audio pipeline
        if let Err(e) = self.pipeline_manager.stop().await {
            error!("Error stopping audio pipeline: {}", e);
        }

        // 关闭转写喂送通道，让转写任务收尾
        self.close_transcription_feed();

        // Save the recording with actual duration
        match self
            .recording_saver
            .stop_and_save(app, recording_duration)
            .await
        {
            Ok(outcome) if outcome.status == "completed" => {
                info!("Recording save completed: audio_path={:?}", outcome.audio_path);
            }
            Ok(outcome) => {
                let message = outcome.error.as_deref().unwrap_or("save did not complete");
                error!("Recording save status={}: {}", outcome.status, message);
                emit_save_error(app, message);
            }
            Err(e) => {
                error!("Failed to save recording: {}", e);
                emit_save_error(app, &e);
            }
        }

        info!("Recording manager stopped");
        Ok(())
    }

    /// Get recording stats from the saver
    pub fn get_recording_stats(&self) -> (usize, u32) {
        self.recording_saver.get_stats()
    }

    /// Check if currently recording
    pub fn is_recording(&self) -> bool {
        self.state.is_recording()
    }

    /// Pause the current recording session
    pub fn pause_recording(&self) -> Result<()> {
        info!("Pausing recording");
        self.state.pause_recording()
    }

    /// Resume the current recording session
    pub fn resume_recording(&self) -> Result<()> {
        info!("Resuming recording");
        self.state.resume_recording()
    }

    /// Check if recording is currently paused
    pub fn is_paused(&self) -> bool {
        self.state.is_paused()
    }

    /// Check if recording is active (recording and not paused)
    pub fn is_active(&self) -> bool {
        self.state.is_active()
    }

    /// Rebuild the audio streams using the current system default devices.
    /// Keeps the pipeline, saver, and recording session alive.
    pub async fn restart_streams_with_current_defaults(&mut self) -> Result<()> {
        info!("🔄 Rebuilding audio streams with current default devices");

        // Resolve the devices we should use now.
        let new_mic = if self.follow_mic {
            default_input_device().ok().map(Arc::new)
        } else {
            self.state.get_microphone_device()
        };

        let new_sys = if self.follow_system {
            default_output_device().ok().map(Arc::new)
        } else {
            self.state.get_system_device()
        };

        // Microphone is required. If we are following the default mic and none is
        // available, stop streams and wait instead of failing the whole session.
        if new_mic.is_none() && self.follow_mic {
            warn!("🎤 No default microphone available — entering waiting state");
            let _ = self.stream_manager.stop_streams();
            self.state.set_waiting_for_device(true);
            self.state
                .set_stream_failed(RecordingDeviceType::Microphone, false);
            self.state
                .set_stream_failed(RecordingDeviceType::System, false);
            info!("✅ Entered waiting state (no default microphone)");
            return Ok(());
        }

        self.state.set_waiting_for_device(false);

        // Stop existing streams before recreating them. A short sleep helps CPAL
        // release the previous device on Windows.
        if let Err(e) = self.stream_manager.stop_streams() {
            warn!("Error stopping streams before rebuild: {}", e);
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // Start new streams. System audio is optional: if it is missing we keep
        // recording with the microphone only.
        self.stream_manager
            .start_streams(new_mic.clone(), new_sys.clone(), None)
            .await?;

        // Update state to reflect the devices now in use.
        if let Some(ref d) = new_mic {
            self.state.set_microphone_device(d.clone());
        }
        if let Some(ref d) = new_sys {
            self.state.set_system_device(d.clone());
        }
        self.state.set_current_default_names(
            new_mic.as_ref().map(|d| d.name.clone()),
            new_sys.as_ref().map(|d| d.name.clone()),
        );
        self.state
            .set_stream_failed(RecordingDeviceType::Microphone, false);
        self.state
            .set_stream_failed(RecordingDeviceType::System, false);
        self.state.reset_recoverable_error_count();

        // Update saver metadata so the final recording knows which devices were used.
        self.recording_saver.set_device_info(
            new_mic.as_ref().map(|d| d.name.clone()),
            new_sys.as_ref().map(|d| d.name.clone()),
        );

        info!(
            "✅ Audio streams rebuilt with microphone={:?}, system={:?}",
            new_mic.as_ref().map(|d| d.name.clone()),
            new_sys.as_ref().map(|d| d.name.clone())
        );

        Ok(())
    }

    /// Request the default-device follower to check defaults on the next iteration.
    pub fn check_default_devices_now(&self) {
        self.state.set_pending_device_check(true);
    }

    /// Check if the session is currently waiting for a microphone to return.
    pub fn is_waiting_for_device(&self) -> bool {
        self.state.is_waiting_for_device()
    }

    /// Get recording statistics
    pub fn get_stats(&self) -> super::recording_state::RecordingStats {
        self.state.get_stats()
    }

    /// Get recording duration
    pub fn get_recording_duration(&self) -> Option<f64> {
        self.state.get_recording_duration()
    }

    /// Get active recording duration (excluding pauses)
    pub fn get_active_recording_duration(&self) -> Option<f64> {
        self.state.get_active_recording_duration()
    }

    /// 停止清理后保存/写库共用的有效时长：优先取 stop 时抢出的值，
    /// 不消费 last_stopped_duration，保证 save_recording_only 与历史库拿到同一数值。
    pub fn get_duration_for_save(&self) -> Option<f64> {
        self.last_stopped_duration
            .or_else(|| self.state.get_active_recording_duration())
    }

    /// Get total pause duration
    pub fn get_total_pause_duration(&self) -> f64 {
        self.state.get_total_pause_duration()
    }

    /// Get current pause duration if paused
    pub fn get_current_pause_duration(&self) -> Option<f64> {
        self.state.get_current_pause_duration()
    }

    /// Get error information
    pub fn get_error_info(&self) -> (u32, Option<super::recording_state::AudioError>) {
        (self.state.get_error_count(), self.state.get_last_error())
    }

    /// Get active stream count
    pub fn active_stream_count(&self) -> usize {
        self.stream_manager.active_stream_count()
    }

    /// Set error callback for handling errors
    pub fn set_error_callback<F>(&self, callback: F)
    where
        F: Fn(&super::recording_state::AudioError) + Send + Sync + 'static,
    {
        self.state.set_error_callback(callback);
    }

    /// 注入「转写消费端意外死亡」上报回调（C7，2026-10-16）：录音路径用它发前端
    /// 可见告警；不注入（音频测试等短会话路径）= 只留日志。
    pub fn set_consumer_gone_callback(
        &mut self,
        callback: std::sync::Arc<dyn Fn() + Send + Sync>,
    ) {
        self.consumer_gone_callback = Some(callback);
    }

    /// Check if there's a fatal error
    pub fn has_fatal_error(&self) -> bool {
        self.state.has_fatal_error()
    }

    /// Set the meeting name for this recording session
    pub fn set_meeting_name(&mut self, name: Option<String>) {
        self.recording_saver.set_meeting_name(name);
    }

    /// Add a structured transcript segment to be saved later
    pub(crate) fn transcript_sink(&self) -> super::recording_saver::TranscriptSink {
        self.recording_saver.transcript_sink()
    }

    pub fn add_transcript_segment(&self, segment: super::recording_saver::TranscriptSegment) {
        self.recording_saver.add_transcript_segment(segment);
    }

    /// Add a transcript chunk to be saved later (legacy method)
    pub fn add_transcript_chunk(&self, text: String) {
        self.recording_saver.add_transcript_chunk(text);
    }

    /// Get accumulated transcript segments from current recording session
    /// Used for syncing frontend state after page reload during active recording
    pub fn get_transcript_segments(&self) -> Vec<super::recording_saver::TranscriptSegment> {
        self.recording_saver.get_transcript_segments()
    }

    /// Get meeting name from current recording session
    /// Used for syncing frontend state after page reload during active recording
    pub fn get_meeting_name(&self) -> Option<String> {
        self.recording_saver.get_meeting_name()
    }

    /// Cleanup all resources without saving
    pub async fn cleanup_without_save(&mut self) {
        if self.is_recording() {
            debug!("Stopping recording without saving during cleanup");

            // Stop recording state first
            self.state.stop_recording();

            // Stop audio streams
            if let Err(e) = self.stream_manager.stop_streams() {
                error!("Error stopping audio streams during cleanup: {}", e);
            }

            // Stop audio pipeline
            if let Err(e) = self.pipeline_manager.stop().await {
                error!("Error stopping audio pipeline during cleanup: {}", e);
            }

            // 关闭转写喂送通道，让转写任务收尾
            self.close_transcription_feed();
        }
        self.state.cleanup();
    }

    /// Get the meeting folder path (if available)
    /// Returns None if no meeting name was set or folder structure not initialized
    pub fn get_meeting_folder(&self) -> Option<std::path::PathBuf> {
        self.recording_saver.get_meeting_folder().map(|p| p.clone())
    }

    /// Check for device events (disconnects/reconnects)
    /// Returns Some(DeviceEvent) if an event occurred, None otherwise
    pub fn poll_device_events(&mut self) -> Option<DeviceEvent> {
        if let Some(ref mut receiver) = self.device_event_receiver {
            receiver.try_recv().ok()
        } else {
            None
        }
    }

    /// Attempt to reconnect a disconnected device
    /// Returns true if reconnection successful
    pub async fn attempt_device_reconnect(
        &mut self,
        device_name: &str,
        device_type: DeviceMonitorType,
    ) -> Result<bool> {
        info!(
            "🔄 Attempting to reconnect device: {} ({:?})",
            device_name, device_type
        );

        // List current devices
        let available_devices = list_audio_devices().await?;

        // Find the device by name
        let device = available_devices
            .iter()
            .find(|d| d.name == device_name)
            .cloned();

        if let Some(device) = device {
            info!("✅ Device '{}' found, recreating stream...", device_name);

            // Determine which device to reconnect based on type
            let device_arc: Arc<AudioDevice> = Arc::new(device);
            match device_type {
                DeviceMonitorType::Microphone => {
                    // Stop existing mic stream and start new one
                    // We need to keep system audio running if it exists
                    let system_device = self.state.get_system_device();

                    // Restart streams with new microphone
                    self.stream_manager.stop_streams()?;
                    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

                    self.stream_manager
                        .start_streams(Some(device_arc.clone()), system_device, None)
                        .await?;
                    self.state.set_microphone_device(device_arc);

                    info!("✅ Microphone reconnected successfully");
                    Ok(true)
                }
                DeviceMonitorType::SystemAudio => {
                    // Stop existing system audio stream and start new one
                    let microphone_device = self.state.get_microphone_device();

                    // Restart streams with new system audio
                    self.stream_manager.stop_streams()?;
                    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

                    self.stream_manager
                        .start_streams(microphone_device, Some(device_arc.clone()), None)
                        .await?;
                    self.state.set_system_device(device_arc);

                    info!("✅ System audio reconnected successfully");
                    Ok(true)
                }
            }
        } else {
            warn!("❌ Device '{}' not yet available", device_name);
            Ok(false)
        }
    }

    /// Handle a device disconnect event
    /// Pauses recording and attempts reconnection
    pub async fn handle_device_disconnect(
        &mut self,
        device_name: String,
        device_type: DeviceMonitorType,
    ) {
        warn!(
            "📱 Device disconnected: {} ({:?})",
            device_name, device_type
        );

        // Mark state as reconnecting (keeps recording alive but in waiting state)
        let device = match device_type {
            DeviceMonitorType::Microphone => self.state.get_microphone_device(),
            DeviceMonitorType::SystemAudio => self.state.get_system_device(),
        };

        if let Some(device) = device {
            let recording_device_type = match device_type {
                DeviceMonitorType::Microphone => RecordingDeviceType::Microphone,
                DeviceMonitorType::SystemAudio => RecordingDeviceType::System,
            };
            self.state.start_reconnecting(device, recording_device_type);
        }
    }

    /// Handle a device reconnect event
    pub async fn handle_device_reconnect(
        &mut self,
        device_name: String,
        device_type: DeviceMonitorType,
    ) -> Result<()> {
        info!("📱 Device reconnected: {} ({:?})", device_name, device_type);

        // Attempt to reconnect the device
        match self
            .attempt_device_reconnect(&device_name, device_type)
            .await
        {
            Ok(true) => {
                info!("✅ Successfully reconnected device: {}", device_name);
                self.state.stop_reconnecting();
                Ok(())
            }
            Ok(false) => {
                warn!("Device reconnect attempt failed (device not yet available)");
                Err(anyhow::anyhow!("Device not available"))
            }
            Err(e) => {
                error!("Device reconnect failed: {}", e);
                Err(e)
            }
        }
    }

    /// Check if currently attempting to reconnect
    pub fn is_reconnecting(&self) -> bool {
        self.state.is_reconnecting()
    }

    /// Get reference to recording state for external access
    pub fn get_state(&self) -> &Arc<RecordingState> {
        &self.state
    }

    // Microphone mute control
    pub fn mute_microphone(&self) {
        self.state.mute_microphone();
    }

    pub fn unmute_microphone(&self) {
        self.state.unmute_microphone();
    }

    pub fn is_mic_muted(&self) -> bool {
        self.state.is_mic_muted()
    }

    pub fn toggle_mic_mute(&self) -> bool {
        self.state.toggle_mic_mute()
    }
}

impl Default for RecordingManager {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for RecordingManager {
    fn drop(&mut self) {
        // Note: Can't call async cleanup in Drop, but streams have their own Drop implementations
        self.state.cleanup();
    }
}
