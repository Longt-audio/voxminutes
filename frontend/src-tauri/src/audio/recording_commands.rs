// audio/recording_commands.rs
//
// Slim Tauri command layer for recording functionality.
// Delegates to transcription and recording modules for actual implementation.

use anyhow::Result;
use log::{error, info, warn};
use serde::{Deserialize, Serialize};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tokio::task::JoinHandle;

use super::{
    default_input_device,  // Get default microphone
    default_output_device, // Get default system audio
    parse_audio_device,
    DeviceEvent,
    DeviceMonitorType,
    RecordingDeviceType,
    RecordingManager,
};

// Import transcription modules
use super::transcription::{self, reset_speech_detected_flag};

// Re-export TranscriptUpdate for backward compatibility
pub use super::transcription::TranscriptUpdate;

// ============================================================================
// GLOBAL STATE
// ============================================================================

// Simple recording state tracking
static IS_RECORDING: AtomicBool = AtomicBool::new(false);

const SAVE_BACKSTOP_MIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
const SAVE_BACKSTOP_CLEANUP_RESERVE: std::time::Duration = std::time::Duration::from_secs(120);

/// Bounded allowance for the non-save stages of a stop (transcript/translation
/// drain, config read) and post-save cleanup.  The close/quit wait budget is
/// the duration-scaled save backstop plus this allowance (P0-4).
pub const STOP_NON_SAVE_ALLOWANCE: std::time::Duration = std::time::Duration::from_secs(120);

/// 外层必须晚于内部动态 finalize 预算，并留下 writer/FFmpeg 的有界清理时间。
/// 关窗/托盘退出也必须使用同一个动态预算（经 `app_lifecycle::stop_wait_budget_for_duration`）。
pub fn save_backstop_timeout(duration_seconds: f64) -> std::time::Duration {
    let finalize = super::encode::finalize_timeout_for_duration(duration_seconds);
    SAVE_BACKSTOP_MIN_TIMEOUT.max(finalize.saturating_add(SAVE_BACKSTOP_CLEANUP_RESERVE))
}

// Global recording manager and transcription task to keep them alive during recording
static RECORDING_MANAGER: Mutex<Option<RecordingManager>> = Mutex::new(None);
static TRANSCRIPTION_TASK: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

// Listener ID for proper cleanup - prevents microphone from staying active after recording stops
static TRANSCRIPT_LISTENER_ID: Mutex<Option<tauri::EventId>> = Mutex::new(None);

// Default-device follower task handle and stop signal.
// Spun up when the user is following system default devices during recording.
static DEFAULT_DEVICE_FOLLOWER_STOP: Mutex<Option<Arc<tokio::sync::Notify>>> = Mutex::new(None);
static DEFAULT_DEVICE_FOLLOWER_HANDLE: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

// ============================================================================
// PUBLIC TYPES
// ============================================================================

#[derive(Debug, Deserialize)]
pub struct RecordingArgs {
    pub save_path: String,
}

#[derive(Debug, Serialize, Clone)]
pub struct TranscriptionStatus {
    pub chunks_in_queue: usize,
    pub is_processing: bool,
    pub last_activity_ms: u64,
}

/// 仅把带有效正时长的 partial 写入 transcripts.json / 历史快照；零时长 partial
/// 只用于实时 UI，等音频时钟推进并更新后再落盘，避免强杀恢复后留下零时长尾段。
fn transcript_segment_from_update(
    update: &TranscriptUpdate,
) -> Option<crate::audio::recording_saver::TranscriptSegment> {
    let duration_valid = update.duration.is_finite()
        && update.duration > 0.0
        && update.audio_start_time.is_finite()
        && update.audio_end_time.is_finite()
        && update.audio_end_time > update.audio_start_time;
    if update.is_partial && !duration_valid {
        return None;
    }
    Some(crate::audio::recording_saver::TranscriptSegment {
        id: format!("seg_{}", update.sequence_id),
        text: update.text.clone(),
        audio_start_time: update.audio_start_time,
        audio_end_time: update.audio_end_time,
        duration: update.duration,
        // 录音内相对时间，避免把 UTC 墙钟写进 transcripts.json
        display_time: crate::audio::recording_saver::format_audio_display_time(
            update.audio_start_time,
        ),
        confidence: update.confidence,
        sequence_id: update.sequence_id,
        translation: String::new(), // 译文在最终写盘时回填
    })
}

fn listen_to_session<R: Runtime>(
    app: &AppHandle<R>,
    sink: super::recording_saver::TranscriptSink,
) -> tauri::EventId {
    use tauri::Listener;
    app.listen("transcript-update", move |event: tauri::Event| {
        if let Ok(update) = serde_json::from_str::<TranscriptUpdate>(event.payload()) {
            let Some(segment) = transcript_segment_from_update(&update) else {
                return;
            };
            sink(segment);
        }
    })
}

fn register_transcript_update_listener<R: Runtime>(
    app: &AppHandle<R>,
    sink: super::recording_saver::TranscriptSink,
) {
    use tauri::Listener;
    let listener_id = listen_to_session(app, sink);
    let mut global_listener = TRANSCRIPT_LISTENER_ID.lock().unwrap();
    if let Some(previous) = global_listener.replace(listener_id) {
        app.unlisten(previous);
    }
    info!("✅ Transcript-update event listener registered for history persistence");
}

// ============================================================================
// DEFAULT-DEVICE FOLLOWER HELPERS
// ============================================================================

/// Spawn the background task that watches system default devices and rebuilds
/// streams when they change. The task locks the global `RECORDING_MANAGER` when
/// it needs to perform a rebuild.
fn spawn_default_device_follower<R: Runtime>(
    app: AppHandle<R>,
    state: Arc<crate::audio::recording_state::RecordingState>,
    follow_mic: bool,
    follow_system: bool,
) {
    let stop = Arc::new(tokio::sync::Notify::new());
    {
        let mut global_stop = DEFAULT_DEVICE_FOLLOWER_STOP.lock().unwrap();
        *global_stop = Some(stop.clone());
    }

    let handle = tokio::spawn(default_device_follower_loop(
        state,
        stop,
        follow_mic,
        follow_system,
        app,
    ));

    {
        let mut global_handle = DEFAULT_DEVICE_FOLLOWER_HANDLE.lock().unwrap();
        *global_handle = Some(handle);
    }
}

/// Signal the follower task to stop and wait briefly for it to finish.
async fn stop_default_device_follower() {
    {
        let mut stop = DEFAULT_DEVICE_FOLLOWER_STOP.lock().unwrap();
        if let Some(s) = stop.take() {
            s.notify_one();
        }
    }

    let handle = {
        let mut handle = DEFAULT_DEVICE_FOLLOWER_HANDLE.lock().unwrap();
        handle.take()
    };

    if let Some(h) = handle {
        let _ = tokio::time::timeout(tokio::time::Duration::from_secs(2), h).await;
    }
}

/// Background loop: poll default input/output devices and rebuild streams when
/// they change, while keeping the recording session alive.
async fn default_device_follower_loop<R: Runtime>(
    state: Arc<crate::audio::recording_state::RecordingState>,
    stop: Arc<tokio::sync::Notify>,
    follow_mic: bool,
    follow_system: bool,
    app: AppHandle<R>,
) {
    use std::time::{Duration, Instant};

    let mut mic_last: Option<String> = None;
    let mut sys_last: Option<String> = None;
    let mut mic_changed_at: Option<Instant> = None;
    let mut sys_changed_at: Option<Instant> = None;

    info!(
        "🎧 Default-device follower started (follow_mic={}, follow_system={})",
        follow_mic, follow_system
    );

    loop {
        tokio::select! {
            _ = stop.notified() => {
                info!("🎧 Default-device follower stopping");
                break;
            }
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }

        if !state.is_recording() || state.is_rebuilding_streams() {
            continue;
        }

        let paused = state.is_paused();
        let pending = state.is_pending_device_check();
        if paused && !pending {
            continue;
        }
        if pending {
            state.set_pending_device_check(false);
        }

        let (stored_mic, stored_sys) = state.get_current_default_names();
        let current_mic = if follow_mic {
            default_input_device().ok().map(|d| d.name)
        } else {
            stored_mic.clone()
        };
        let current_sys = if follow_system {
            default_output_device().ok().map(|d| d.name)
        } else {
            stored_sys.clone()
        };

        let mic_force = follow_mic && state.is_stream_failed(RecordingDeviceType::Microphone);
        let sys_force = follow_system && state.is_stream_failed(RecordingDeviceType::System);

        // Debounced change detection. A device name must be stable for 2 seconds
        // before we actually rebuild, preventing rapid toggles.
        let mut mic_stable_changed = false;
        let mut sys_stable_changed = false;
        if !paused {
            if stored_mic != current_mic {
                if mic_last == current_mic
                    && mic_changed_at
                        .map(|t| t.elapsed() >= Duration::from_secs(2))
                        .unwrap_or(false)
                {
                    mic_stable_changed = true;
                } else if mic_last != current_mic {
                    mic_changed_at = Some(Instant::now());
                }
            } else {
                mic_changed_at = None;
            }

            if stored_sys != current_sys {
                if sys_last == current_sys
                    && sys_changed_at
                        .map(|t| t.elapsed() >= Duration::from_secs(2))
                        .unwrap_or(false)
                {
                    sys_stable_changed = true;
                } else if sys_last != current_sys {
                    sys_changed_at = Some(Instant::now());
                }
            } else {
                sys_changed_at = None;
            }
        }
        mic_last = current_mic.clone();
        sys_last = current_sys.clone();

        let defaults_changed = stored_mic != current_mic || stored_sys != current_sys;
        let needs_rebuild = mic_force
            || sys_force
            || mic_stable_changed
            || sys_stable_changed
            || (pending && defaults_changed);
        if !needs_rebuild {
            continue;
        }

        // If the microphone disappeared and we are following it, stop streams and
        // wait. Do not fail the recording session.
        if follow_mic && current_mic.is_none() && !state.is_waiting_for_device() {
            warn!("🎤 Default microphone disappeared — entering waiting state");
            state.set_rebuilding_streams(true);
            let rebuild_result = rebuild_streams_locked().await;
            state.set_rebuilding_streams(false);
            if rebuild_result.is_ok() {
                let _ = app.emit(
                    "waiting-for-audio-device",
                    serde_json::json!({
                        "microphone": serde_json::Value::Null,
                        "system_audio": current_sys,
                    }),
                );
            }
            continue;
        }

        // If we were waiting and a microphone is back, rebuild immediately.
        if state.is_waiting_for_device() {
            if current_mic.is_some() {
                info!("🎤 Default microphone returned — rebuilding streams");
                state.set_waiting_for_device(false);
                state.set_rebuilding_streams(true);
                let _ = rebuild_streams_locked().await;
                state.set_rebuilding_streams(false);
                notify_device_changed_and_restart_monitor(&app, &state).await;
            }
            continue;
        }

        // Normal case: default device changed (stable) or CPAL reported an error.
        info!("🎧 Default device change detected (mic_force={}, sys_force={}, mic_changed={}, sys_changed={}, pending={}) — rebuilding",
              mic_force, sys_force, mic_stable_changed, sys_stable_changed, pending);
        state.set_rebuilding_streams(true);
        match rebuild_streams_locked().await {
            Ok(()) => {
                notify_device_changed_and_restart_monitor(&app, &state).await;
            }
            Err(e) => {
                error!("❌ Failed to rebuild streams with current defaults: {}", e);
            }
        }
        state.set_rebuilding_streams(false);
    }

    info!("🎧 Default-device follower stopped");
}

/// Emit `default-device-changed` and restart the level monitor with the devices
/// currently in use.
async fn notify_device_changed_and_restart_monitor<R: Runtime>(
    app: &AppHandle<R>,
    state: &crate::audio::recording_state::RecordingState,
) {
    let mic_name = state.get_microphone_device().map(|d| d.name.clone());
    let sys_name = state.get_system_device().map(|d| d.name.clone());

    let _ = app.emit(
        "default-device-changed",
        serde_json::json!({
            "microphone": mic_name,
            "system_audio": sys_name,
        }),
    );

    if mic_name.is_some() || sys_name.is_some() {
        let _ = crate::audio::simple_level_monitor::stop_monitoring().await;
        let _ =
            crate::audio::simple_level_monitor::start_monitoring(app.clone(), mic_name, sys_name)
                .await;
    }
}

/// 当前录音实际使用的 (麦克风, 系统音频) 设备名；没有进行中的录音时返回 `None`。
pub fn current_recording_device_names() -> Option<(Option<String>, Option<String>)> {
    // 可能由 async Tauri 命令调用：锁被录音启动/停止/设备重建占用时立即回退默认设备，
    // 不在 tokio worker 上阻塞等待 std::Mutex。
    let guard = RECORDING_MANAGER.try_lock().ok()?;
    let manager = guard.as_ref()?;
    let state = manager.get_state();
    if !state.is_recording() {
        return None;
    }
    Some((
        state.get_microphone_device().map(|d| d.name.clone()),
        state.get_system_device().map(|d| d.name.clone()),
    ))
}

/// Lock the global recording manager and ask it to rebuild streams with the
/// current default devices. Runs in a blocking task so the std Mutex can be held
/// across the async rebuild.
async fn rebuild_streams_locked() -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        tokio::runtime::Handle::current().block_on(async {
            let mut guard = RECORDING_MANAGER.lock().unwrap();
            if let Some(manager) = guard.as_mut() {
                manager.restart_streams_with_current_defaults().await
            } else {
                Err(anyhow::anyhow!("Recording manager not available"))
            }
        })
    })
    .await
    .map_err(|e| format!("Rebuild task panicked: {}", e))?
    .map_err(|e| e.to_string())
}

// ============================================================================
// RECORDING COMMANDS
// ============================================================================

/// Start recording with default devices
pub async fn start_recording<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    start_recording_with_meeting_name(app, None).await
}

/// Start recording with default devices and optional meeting name
pub async fn start_recording_with_meeting_name<R: Runtime>(
    app: AppHandle<R>,
    meeting_name: Option<String>,
) -> Result<(), String> {
    info!(
        "Starting recording with default devices, meeting: {:?}",
        meeting_name
    );

    // Check if already recording
    let current_recording_state = IS_RECORDING.load(Ordering::SeqCst);
    info!("🔍 IS_RECORDING state check: {}", current_recording_state);
    if current_recording_state {
        return Err("Recording already in progress".to_string());
    }

    // Validate that transcription models are available before starting recording
    info!("🔍 Validating transcription model availability before starting recording...");
    if let Err(validation_error) = transcription::validate_transcription_model_ready(&app).await {
        error!("Model validation failed: {}", validation_error);

        // Emit error event for frontend - actionable: false to show toast instead of modal
        // (download progress is already shown in top-right toast)
        let _ = app.emit("transcription-error", serde_json::json!({
            "error": validation_error,
            "userMessage": "Recording cannot start: Transcription model is still downloading. Please wait for the download to complete.",
            "actionable": false
        }));

        return Err(validation_error);
    }
    info!("✅ Transcription model validation passed");

    // Async-first approach - no more blocking operations!
    info!("🚀 Starting async recording initialization");

    // Create new recording manager
    let mut manager = RecordingManager::new();

    // Load recording preferences to get auto_save AND device preferences AND save folder
    let (auto_save, preferred_mic_name, preferred_system_name, save_folder) =
        match super::recording_preferences::load_recording_preferences(&app).await {
            Ok(prefs) => {
                info!("📋 Loaded recording preferences: auto_save={}, preferred_mic={:?}, preferred_system={:?}, save_folder={:?}",
                      prefs.auto_save, prefs.preferred_mic_device, prefs.preferred_system_device, prefs.save_folder);
                let folder = if prefs.save_folder.as_os_str().is_empty() {
                    super::recording_preferences::get_default_recordings_folder()
                } else {
                    prefs.save_folder
                };
                (
                    prefs.auto_save,
                    prefs.preferred_mic_device,
                    prefs.preferred_system_device,
                    folder,
                )
            }
            Err(e) => {
                warn!(
                    "Failed to load recording preferences, using defaults: {}",
                    e
                );
                (
                    true,
                    None,
                    None,
                    super::recording_preferences::get_default_recordings_folder(),
                )
            }
        };

    // ============================================================================
    // MICROPHONE DEVICE RESOLUTION: Preference → Default → None (optional)
    // ============================================================================
    let microphone_device = match preferred_mic_name {
        Some(ref pref_name) => {
            info!("🎤 Attempting to use preferred microphone: '{}'", pref_name);
            match parse_audio_device(&pref_name) {
                Ok(device) => {
                    info!("✅ Using preferred microphone: '{}'", device.name);
                    Some(Arc::new(device))
                }
                Err(e) => {
                    warn!(
                        "⚠️ Preferred microphone '{}' not available: {}",
                        pref_name, e
                    );
                    warn!("   Falling back to system default microphone...");
                    match default_input_device() {
                        Ok(device) => {
                            info!("✅ Using default microphone: '{}'", device.name);
                            Some(Arc::new(device))
                        }
                        Err(default_err) => {
                            warn!("⚠️ No microphone available (preferred and default both failed): {}", default_err);
                            warn!("   Recording will continue with system audio only");
                            None // Microphone is optional
                        }
                    }
                }
            }
        }
        None => {
            info!("🎤 No microphone preference set, using system default");
            match default_input_device() {
                Ok(device) => {
                    info!("✅ Using default microphone: '{}'", device.name);
                    Some(Arc::new(device))
                }
                Err(e) => {
                    warn!("⚠️ No default microphone available: {}", e);
                    warn!("   Recording will continue with system audio only");
                    None // Microphone is optional
                }
            }
        }
    };

    // ============================================================================
    // SYSTEM AUDIO DEVICE RESOLUTION: Preference → Default → None (optional)
    // ============================================================================
    let system_device = match preferred_system_name {
        Some(ref pref_name) => {
            info!(
                "🔊 Attempting to use preferred system audio: '{}'",
                pref_name
            );
            match parse_audio_device(&pref_name) {
                Ok(device) => {
                    info!("✅ Using preferred system audio: '{}'", device.name);
                    Some(Arc::new(device))
                }
                Err(e) => {
                    warn!(
                        "⚠️ Preferred system audio '{}' not available: {}",
                        pref_name, e
                    );
                    warn!("   Falling back to system default...");
                    match default_output_device() {
                        Ok(device) => {
                            info!("✅ Using default system audio: '{}'", device.name);
                            Some(Arc::new(device))
                        }
                        Err(default_err) => {
                            warn!("⚠️ No system audio available (preferred and default both failed): {}", default_err);
                            warn!("   Recording will continue with microphone only");
                            None // System audio is optional
                        }
                    }
                }
            }
        }
        None => {
            info!("🔊 No system audio preference set, using system default");
            match default_output_device() {
                Ok(device) => {
                    info!("✅ Using default system audio: '{}'", device.name);
                    Some(Arc::new(device))
                }
                Err(e) => {
                    warn!("⚠️ No default system audio available: {}", e);
                    warn!("   Recording will continue with microphone only");
                    None // System audio is optional
                }
            }
        }
    };

    // At least one audio source (microphone or system audio) is required
    if microphone_device.is_none() && system_device.is_none() {
        error!("❌ No audio devices available (neither microphone nor system audio)");
        return Err(
            "No audio devices available: neither a microphone nor a system audio device was found"
                .to_string(),
        );
    }

    // Configure default-device following: only follow when the user has not
    // manually picked a preferred device.
    let follow_mic = preferred_mic_name.is_none();
    let follow_system = preferred_system_name.is_none();
    manager.set_follow_flags(follow_mic, follow_system);

    // Always ensure a meeting name is set so incremental saver initializes
    let effective_meeting_name = meeting_name.clone().unwrap_or_else(|| {
        // 与录音文件夹一致的 Rec_ 前缀（语言无关），例：Rec_2025-10-03_08-25-23
        let now = chrono::Local::now();
        format!("Rec_{}", now.format("%Y-%m-%d_%H-%M-%S"))
    });
    manager.set_meeting_name(Some(effective_meeting_name));

    // Set up error callback
    let app_for_error = app.clone();
    manager.set_error_callback(move |error| {
        let _ = app_for_error.emit("recording-error", error.user_message());
    });

    // 转写消费端意外死亡 → 用户可见告警（C7，2026-10-16）。
    // 10-13 事故里「连接活着、消费端已死」的 43 秒用户完全无感；
    // 这里复用 transcription-warning 通道（前端全局 toast，带 code 走 i18n）。
    // 音频测试路径不注入（会话短、由测试弹窗自己报错）。
    let app_for_feed_dead = app.clone();
    manager.set_consumer_gone_callback(std::sync::Arc::new(move || {
        let _ = app_for_feed_dead.emit(
            "transcription-warning",
            serde_json::json!({ "code": "consumer_gone", "message": "" }).to_string(),
        );
    }));

    // Start recording with resolved devices (replaces start_recording_with_defaults_and_auto_save call)
    // 在此之前先克隆设备名，用于后续音频电平监控
    let mic_name_for_monitoring = microphone_device.as_ref().map(|d| d.name.clone());
    let sys_name_for_monitoring = system_device.as_ref().map(|d| d.name.clone());

    // Determine if X-ASR is selected (requires VAD bypass for continuous streaming)
    let bypass_vad =
        match crate::api::api::api_get_transcript_config(app.clone(), app.clone().state(), None)
            .await
        {
            // X-ASR 与「远程流式 ASR」都需要持续音频流 → 绕过 VAD 分段
            Ok(Some(config)) => {
                config.model.starts_with("x-asr-")
                    || ((config.model == "qwen3-asr-remote"
                        || config.model.starts_with("qwen3-asr-remote")
                        || config.provider == "remote-qwen3-asr")
                        && crate::audio::transcription::engine::is_remote_asr_streaming())
            }
            _ => false,
        };
    if bypass_vad {
        info!("🎙️ 流式模式（X-ASR 或远程流式）：VAD 将被绕过，持续喂音频");
    }

    let transcription_receiver = manager
        .start_recording(
            microphone_device,
            system_device,
            auto_save,
            follow_mic,
            follow_system,
            bypass_vad,
            save_folder,
        )
        .await
        .map_err(|e| format!("Failed to start recording: {}", e))?;

    // Keep a handle to the state for the default-device follower before moving
    // the manager into the global static.
    let state_for_follower = manager.get_state().clone();
    register_transcript_update_listener(&app, manager.transcript_sink());

    // Store the manager globally to keep it alive
    {
        let mut global_manager = RECORDING_MANAGER.lock().unwrap();
        *global_manager = Some(manager);
    }

    // Start watching system default devices if we are following them.
    if follow_mic || follow_system {
        spawn_default_device_follower(app.clone(), state_for_follower, follow_mic, follow_system);
    }

    // Set recording flag and reset speech detection flag
    info!("🔍 Setting IS_RECORDING to true and resetting SPEECH_DETECTED_EMITTED");
    IS_RECORDING.store(true, Ordering::SeqCst);
    STOP_STATE.store(STOP_IDLE, Ordering::SeqCst);
    reset_speech_detected_flag(); // Reset for new recording session

    // Start optimized parallel transcription task and store handle
    let task_handle = transcription::start_transcription_task(app.clone(), transcription_receiver);
    {
        let mut global_task = TRANSCRIPTION_TASK.lock().unwrap();
        *global_task = Some(task_handle);
    }


    // Emit success event
    app.emit(
        "recording-started",
        serde_json::json!({
            "message": "Recording started successfully with parallel processing",
            "devices": ["Default Microphone", "Default System Audio"],
            "workers": 3,
            "language": crate::get_language_preference_internal()
                .unwrap_or_else(|| "auto".to_string())
        }),
    )
    .map_err(|e| e.to_string())?;

    // Update tray menu to reflect recording state
    crate::tray::update_tray_menu(&app);

    // 启动音频电平监控
    if mic_name_for_monitoring.is_some() || sys_name_for_monitoring.is_some() {
        let _ = crate::audio::simple_level_monitor::start_monitoring(
            app.clone(),
            mic_name_for_monitoring.clone(),
            sys_name_for_monitoring.clone(),
        )
        .await;
    }

    info!("✅ Recording started successfully with async-first approach");

    Ok(())
}

/// 录音中热切换流式 ASR 引擎（仅限流式↔流式：X-ASR ↔ 远程流式）。
/// 前端先持久化新选择（transcript config + 远程模型选择），再调本命令。
/// 原则：录音管线完全不动（采集/保存不受影响），只重启转写子系统：
/// 换新 sender（旧 sender 释放 → 旧任务收 None 优雅收尾），新引擎新通道新任务。
pub async fn switch_streaming_asr_model<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    if !IS_RECORDING.load(Ordering::SeqCst) {
        // 未在录音：选择已被前端持久化，下次录音生效，无需动作
        return Ok(());
    }

    // 1. 读当前（新）配置，确认目标是流式家族
    let config = crate::api::api::api_get_transcript_config(app.clone(), app.clone().state(), None)
        .await
        .map_err(|e| format!("读取转写配置失败: {}", e))?
        .ok_or_else(|| "未找到转写配置".to_string())?;
    let is_xasr = config.model.starts_with("x-asr-");
    let is_remote =
        config.model.starts_with("qwen3-asr-remote") || config.provider == "remote-qwen3-asr";
    let is_streaming = is_xasr || (is_remote && transcription::engine::is_remote_asr_streaming());
    if !is_streaming {
        return Err(
            "录音中仅支持切换流式模型（X-ASR / 远程流式）；该模型将在下次录音生效".to_string(),
        );
    }

    // 2. 先验证并建好新引擎——失败则现有链路完全不动（旧引擎继续转写）
    transcription::validate_transcription_model_ready(&app)
        .await
        .map_err(|e| format!("新模型不可用: {}", e))?;
    let engine = transcription::engine::get_or_init_transcription_engine(&app)
        .await
        .map_err(|e| format!("新引擎初始化失败: {}", e))?;
    let engine_name = engine.provider_name().to_string();
    if engine_name != "x-asr" && engine_name != "Remote ASR Streaming" {
        return Err(format!("引擎 {} 不支持录音中切换", engine_name));
    }

    // 3. 换 feed 的 sender：旧 sender 在此释放，旧转写任务收 None 后自行收尾
    let feed = {
        let guard = RECORDING_MANAGER.lock().unwrap();
        guard.as_ref().and_then(|m| m.get_transcription_feed())
    };
    let Some(feed) = feed else {
        return Err("当前录音没有可切换的转写通道".to_string());
    };
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    super::pipeline::TranscriptionFeed::swap_sender(&feed, tx);

    // 4. 重启转写任务：不重置翻译会话；序列号与旧引擎输出对齐
    let handle = transcription::start_transcription_task_with_engine(app.clone(), rx, engine);
    {
        let mut global_task = TRANSCRIPTION_TASK.lock().unwrap();
        *global_task = Some(handle);
    }

    info!("🔀 录音中切换流式 ASR 引擎完成: {}", engine_name);
    let _ = app.emit(
        "asr-engine-switched",
        serde_json::json!({ "engine": engine_name }),
    );
    Ok(())
}

/// Start recording with specific devices
pub async fn start_recording_with_devices<R: Runtime>(
    app: AppHandle<R>,
    mic_device_name: Option<String>,
    system_device_name: Option<String>,
) -> Result<(), String> {
    start_recording_with_devices_and_meeting(app, mic_device_name, system_device_name, None).await
}

/// Start recording with specific devices and optional meeting name
pub async fn start_recording_with_devices_and_meeting<R: Runtime>(
    app: AppHandle<R>,
    mic_device_name: Option<String>,
    system_device_name: Option<String>,
    meeting_name: Option<String>,
) -> Result<(), String> {
    info!(
        "Starting recording with specific devices: mic={:?}, system={:?}, meeting={:?}",
        mic_device_name, system_device_name, meeting_name
    );

    // Check if already recording
    let current_recording_state = IS_RECORDING.load(Ordering::SeqCst);
    info!("🔍 IS_RECORDING state check: {}", current_recording_state);
    if current_recording_state {
        return Err("Recording already in progress".to_string());
    }

    // Validate that transcription models are available before starting recording
    info!("🔍 Validating transcription model availability before starting recording...");
    if let Err(validation_error) = transcription::validate_transcription_model_ready(&app).await {
        error!("Model validation failed: {}", validation_error);

        // Emit error event for frontend - actionable: false to show toast instead of modal
        // (download progress is already shown in top-right toast)
        let _ = app.emit("transcription-error", serde_json::json!({
            "error": validation_error,
            "userMessage": "Recording cannot start: Transcription model is still downloading. Please wait for the download to complete.",
            "actionable": false
        }));

        return Err(validation_error);
    }
    info!("✅ Transcription model validation passed");

    // Parse devices（显式选择：无 (input)/(output) 后缀时按用途推断类型，如 macOS 的 "Mac mini扬声器"）
    let mic_device = if let Some(ref name) = mic_device_name {
        Some(Arc::new(
            crate::audio::devices::configuration::AudioDevice::from_name_with_hint(
                name,
                &crate::audio::devices::configuration::DeviceType::Input,
            )
            .map_err(|e| format!("Invalid microphone device '{}': {}", name, e))?,
        ))
    } else {
        None
    };

    let system_device = if let Some(ref name) = system_device_name {
        Some(Arc::new(
            crate::audio::devices::configuration::AudioDevice::from_name_with_hint(
                name,
                &crate::audio::devices::configuration::DeviceType::Output,
            )
            .map_err(|e| format!("Invalid system device '{}': {}", name, e))?,
        ))
    } else {
        None
    };

    // Async-first approach for custom devices - no more blocking operations!
    info!("🚀 Starting async recording initialization with custom devices");

    // Create new recording manager
    let mut manager = RecordingManager::new();

    // When a device name is explicitly provided we treat it as a fixed choice;
    // otherwise we follow the system default for that device.
    let follow_mic = mic_device_name.is_none();
    let follow_system = system_device_name.is_none();
    manager.set_follow_flags(follow_mic, follow_system);

    // Load recording preferences to check auto_save setting and save folder
    let (auto_save, save_folder) =
        match super::recording_preferences::load_recording_preferences(&app).await {
            Ok(prefs) => {
                info!(
                    "📋 Loaded recording preferences: auto_save={}, save_folder={:?}",
                    prefs.auto_save, prefs.save_folder
                );
                let folder = if prefs.save_folder.as_os_str().is_empty() {
                    super::recording_preferences::get_default_recordings_folder()
                } else {
                    prefs.save_folder
                };
                (prefs.auto_save, folder)
            }
            Err(e) => {
                warn!(
                    "Failed to load recording preferences, defaulting to auto_save=true: {}",
                    e
                );
                (
                    true, // Default to saving if preferences can't be loaded
                    super::recording_preferences::get_default_recordings_folder(),
                )
            }
        };

    // Always ensure a meeting name is set so incremental saver initializes
    let effective_meeting_name = meeting_name.clone().unwrap_or_else(|| {
        // 与录音文件夹一致的 Rec_ 前缀（语言无关）
        let now = chrono::Local::now();
        format!("Rec_{}", now.format("%Y-%m-%d_%H-%M-%S"))
    });
    manager.set_meeting_name(Some(effective_meeting_name));

    // Set up error callback
    let app_for_error = app.clone();
    manager.set_error_callback(move |error| {
        let _ = app_for_error.emit("recording-error", error.user_message());
    });

    // 转写消费端意外死亡 → 用户可见告警（C7，2026-10-16）。
    // 10-13 事故里「连接活着、消费端已死」的 43 秒用户完全无感；
    // 这里复用 transcription-warning 通道（前端全局 toast，带 code 走 i18n）。
    // 音频测试路径不注入（会话短、由测试弹窗自己报错）。
    let app_for_feed_dead = app.clone();
    manager.set_consumer_gone_callback(std::sync::Arc::new(move || {
        let _ = app_for_feed_dead.emit(
            "transcription-warning",
            serde_json::json!({ "code": "consumer_gone", "message": "" }).to_string(),
        );
    }));

    // Start recording with specified devices and auto_save setting
    // Determine if X-ASR is selected (requires VAD bypass for continuous streaming)
    let bypass_vad =
        match crate::api::api::api_get_transcript_config(app.clone(), app.clone().state(), None)
            .await
        {
            // X-ASR 与「远程流式 ASR」都需要持续音频流 → 绕过 VAD 分段
            Ok(Some(config)) => {
                config.model.starts_with("x-asr-")
                    || ((config.model == "qwen3-asr-remote"
                        || config.model.starts_with("qwen3-asr-remote")
                        || config.provider == "remote-qwen3-asr")
                        && crate::audio::transcription::engine::is_remote_asr_streaming())
            }
            _ => false,
        };
    if bypass_vad {
        info!("🎙️ 流式模式（X-ASR 或远程流式）：VAD 将被绕过，持续喂音频");
    }

    let transcription_receiver = manager
        .start_recording(
            mic_device,
            system_device,
            auto_save,
            follow_mic,
            follow_system,
            bypass_vad,
            save_folder,
        )
        .await
        .map_err(|e| format!("Failed to start recording: {}", e))?;

    // Keep a handle to the state for the default-device follower before moving
    // the manager into the global static.
    let state_for_follower = manager.get_state().clone();
    register_transcript_update_listener(&app, manager.transcript_sink());

    // Store the manager globally to keep it alive
    {
        let mut global_manager = RECORDING_MANAGER.lock().unwrap();
        *global_manager = Some(manager);
    }

    // Start watching system default devices if we are following them.
    if follow_mic || follow_system {
        spawn_default_device_follower(app.clone(), state_for_follower, follow_mic, follow_system);
    }

    // Set recording flag and reset speech detection flag
    info!("🔍 Setting IS_RECORDING to true and resetting SPEECH_DETECTED_EMITTED");
    IS_RECORDING.store(true, Ordering::SeqCst);
    STOP_STATE.store(STOP_IDLE, Ordering::SeqCst);
    reset_speech_detected_flag(); // Reset for new recording session

    // Start optimized parallel transcription task and store handle
    let task_handle = transcription::start_transcription_task(app.clone(), transcription_receiver);
    {
        let mut global_task = TRANSCRIPTION_TASK.lock().unwrap();
        *global_task = Some(task_handle);
    }


    // Emit success event — 先 clone 设备名，后续监测还需要用到
    let mic_name_for_emit = mic_device_name.clone();
    let sys_name_for_emit = system_device_name.clone();
    app.emit(
        "recording-started",
        serde_json::json!({
            "message": "Recording started with custom devices and parallel processing",
            "devices": [
                mic_name_for_emit.unwrap_or_else(|| "Default Microphone".to_string()),
                sys_name_for_emit.unwrap_or_else(|| "Default System Audio".to_string())
            ],
            "workers": 3,
            "language": crate::get_language_preference_internal()
                .unwrap_or_else(|| "auto".to_string())
        }),
    )
    .map_err(|e| e.to_string())?;

    // Update tray menu to reflect recording state
    crate::tray::update_tray_menu(&app);

    // 启动音频电平监控：优先用录音实际打开的设备（未指定的一路会回落到系统默认）
    let (monitor_mic, monitor_sys) = current_recording_device_names()
        .unwrap_or_else(|| (mic_device_name.clone(), system_device_name.clone()));
    if monitor_mic.is_some() || monitor_sys.is_some() {
        let _ = crate::audio::simple_level_monitor::start_monitoring(
            app.clone(),
            monitor_mic,
            monitor_sys,
        )
        .await;
    }

    info!("✅ Recording started with custom devices using async-first approach");

    Ok(())
}

/// 停止中守卫（2026-10-16，A4）：关窗兜底与前端点「停止」可能并发触发停止流程，
/// 重入会重复走合并/写库。第一个进入者执行，其余**立即返回**（等第一次收尾即可）。
/// 停止状态用单个 AtomicU8 一次发布，避免 provider 读到「正在停止」与
/// 「是否暂停停止」两个不同时刻的布尔值。停止完成后也用独立终态保留来源，
/// 直到下一场录音开始，不能提前清成丢失暂停信息的通用 IDLE。
static STOP_STATE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
/// 关窗 180s 到期时向当前停止会话发协作取消；句柄仍由停止任务持有并可 join。
static STOP_AUDIO_CANCELLATION: Mutex<Option<tokio_util::sync::CancellationToken>> = Mutex::new(None);
/// True while `stop_recording_inner` is executing (the save/finalize phase).
/// Used by the update-install guard so it never treats a stop in progress as
/// idle.  Cleared by a drop guard on every return path.
static SAVE_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

struct SavePhaseGuard;

impl Drop for SavePhaseGuard {
    fn drop(&mut self) {
        SAVE_IN_PROGRESS.store(false, Ordering::SeqCst);
    }
}

/// Whether a stop/save/finalize currently holds the recording manager.
pub fn is_save_in_progress() -> bool {
    SAVE_IN_PROGRESS.load(Ordering::SeqCst)
}

/// Synchronous recording flag for lifecycle/status readers (same value as
/// `is_recording()` without needing an async context).
pub fn is_recording_now() -> bool {
    IS_RECORDING.load(Ordering::SeqCst)
}

/// Duration snapshot used by the close/quit wait budget.  Returns None once
/// the stop flow has taken the manager (the stop session captures its own
/// budget at creation, so later joiners never re-read a 0 duration).
pub fn recording_duration_for_save() -> Option<f64> {
    let guard = RECORDING_MANAGER.lock().ok()?;
    guard.as_ref()?.get_duration_for_save()
}

/// Emergency, idempotent cleanup after the owned stop task has finished
/// (normal return, error or bounded abort).  Never leaves IS_RECORDING true
/// or STOP_STATE stuck in "running".  In the abnormal cases it releases any
/// manager still held so the microphone is not left open.
pub fn force_finish_recording_state() {
    let was_recording = IS_RECORDING.swap(false, Ordering::SeqCst);
    let previous = STOP_STATE.load(Ordering::SeqCst);
    let abnormal_running = previous == STOP_RUNNING || previous == STOP_PAUSED;
    if abnormal_running || (was_recording && previous == STOP_IDLE) {
        warn!(
            "force_finish_recording_state: clearing leftover recording state (was_recording={}, stop_state={})",
            was_recording, previous
        );
        STOP_STATE.store(
            if previous == STOP_PAUSED || previous == STOP_FINISHED_PAUSED {
                STOP_FINISHED_PAUSED
            } else {
                STOP_FINISHED_RUNNING
            },
            Ordering::SeqCst,
        );
        if let Ok(mut token) = STOP_AUDIO_CANCELLATION.lock() {
            token.take();
        }
        if let Ok(mut manager) = RECORDING_MANAGER.lock() {
            let _ = manager.take();
        }
    }
}

const STOP_IDLE: u8 = 0;
const STOP_RUNNING: u8 = 1;
const STOP_PAUSED: u8 = 2;
const STOP_FINISHED_RUNNING: u8 = 3;
const STOP_FINISHED_PAUSED: u8 = 4;

fn decode_stop_state(state: u8) -> (bool, bool) {
    match state {
        STOP_RUNNING => (true, false),
        STOP_PAUSED => (true, true),
        STOP_FINISHED_PAUSED => (false, true),
        _ => (false, false),
    }
}

/// Compose the truthful final result of a stop.  `Ok` is returned only when the
/// audio save actually completed without error AND history was committed.
/// Recoverable/error save outcomes and DB history failures keep the existing
/// terminal progress + `recording-stopped` events (emitted by the caller) but
/// must also be surfaced as an Err to the command/tray/exit callers so they can
/// suppress a false "recording stopped successfully" notification.
fn stop_result_from_parts(
    save_status: &str,
    save_error: Option<&str>,
    history_committed: bool,
) -> Result<(), String> {
    if save_status == "completed" && save_error.is_none() && history_committed {
        return Ok(());
    }
    let reason = save_error.unwrap_or("no error detail").chars().take(500).collect::<String>();
    Err(format!(
        "Recording stop did not complete: status={}; history_committed={}; {}",
        save_status, history_committed, reason
    ))
}

/// 单次读取停止快照：(stop_in_progress, stop_was_paused)。
pub fn stop_state_snapshot() -> (bool, bool) {
    decode_stop_state(STOP_STATE.load(Ordering::SeqCst))
}

/// Stop recording with optimized graceful shutdown ensuring NO transcript chunks are lost
pub async fn stop_recording<R: Runtime>(
    app: AppHandle<R>,
    args: RecordingArgs,
) -> Result<(), String> {
    let next_state = {
        // 与 pause/resume 共用 manager 锁：快照发布与状态读取在同一把锁内完成；
        // 发布后，新的暂停/恢复会被拒绝，不会在停止途中继续改变控制状态。
        let manager_guard = RECORDING_MANAGER.lock().unwrap();
        let next_state = if manager_guard
            .as_ref()
            .map(|manager| manager.is_paused())
            .unwrap_or(false)
        {
            STOP_PAUSED
        } else {
            STOP_RUNNING
        };
        if STOP_STATE
            .compare_exchange(STOP_IDLE, next_state, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            warn!("stop_recording 重复调用：已有停止流程在执行，直接返回（第二次点关闭/停止不会再触发一遍）");
            return Ok(());
        }
        *STOP_AUDIO_CANCELLATION.lock().unwrap() = manager_guard
            .as_ref()
            .and_then(RecordingManager::audio_cancellation_token);
        next_state
    };
    let result = stop_recording_inner(app, args).await;
    STOP_AUDIO_CANCELLATION.lock().unwrap().take();
    // 停止结束也保留暂停来源；等待超时只 drop JoinHandle，provider 可能仍存活，
    // 不能让它在 STOP 复位后把暂停停止误判为运行中停止。
    STOP_STATE.store(
        if next_state == STOP_PAUSED {
            STOP_FINISHED_PAUSED
        } else {
            STOP_FINISHED_RUNNING
        },
        Ordering::SeqCst,
    );
    result
}

/// 是否有停止流程正在执行（A4 关窗兜底与命令层共用，判断重复调用）。
pub fn is_stop_in_progress() -> bool {
    stop_state_snapshot().0
}

/// 关窗硬截止使用：只发取消信号，停止任务本身仍由调用方 join。
pub fn cancel_audio_writer_during_stop() {
    if let Some(token) = STOP_AUDIO_CANCELLATION.lock().unwrap().as_ref() {
        token.cancel();
    }
}

/// 停止收尾时页面重新挂载不得重新启动电平监控。
pub fn audio_level_monitoring_allowed() -> bool {
    !is_stop_in_progress()
}

async fn stop_recording_inner<R: Runtime>(
    app: AppHandle<R>,
    _args: RecordingArgs,
) -> Result<(), String> {
    info!(
        "🛑 Starting optimized recording shutdown - ensuring ALL transcript chunks are preserved"
    );

    // Check if recording is active
    if !IS_RECORDING.load(Ordering::SeqCst) {
        info!("Recording was not active");
        return Ok(());
    }
    SAVE_IN_PROGRESS.store(true, Ordering::SeqCst);
    let _save_phase_guard = SavePhaseGuard;

    // Emit shutdown progress to frontend
    let _ = app.emit(
        "recording-shutdown-progress",
        serde_json::json!({
            "stage": "stopping_audio",
            "message": "Stopping audio capture...",
            "progress": 20
        }),
    );

    // Stop the default-device follower first so it doesn't try to rebuild streams
    // while we are tearing everything down.
    stop_default_device_follower().await;

    // Step 1: Stop audio capture immediately (no more new chunks) with proper error handling
    let manager_for_cleanup = {
        let mut global_manager = RECORDING_MANAGER.lock().unwrap();
        global_manager.take()
    };

    let stop_result = if let Some(mut manager) = manager_for_cleanup {
        // Use FORCE FLUSH to immediately process all accumulated audio - eliminates 30s delay!
        info!("🚀 Using FORCE FLUSH to eliminate pipeline accumulation delays");
        let result = manager.stop_streams_and_force_flush().await;
        // Store manager back for later cleanup
        let manager_for_cleanup = Some(manager);
        (result, manager_for_cleanup)
    } else {
        warn!("No recording manager found to stop");
        (Ok(()), None)
    };

    let (stop_result, manager_for_cleanup) = stop_result;

    match stop_result {
        Ok(_) => {
            info!("✅ Audio streams stopped successfully - no more chunks will be created");
        }
        Err(e) => {
            use tauri::Listener;
            if let Some(listener_id) = TRANSCRIPT_LISTENER_ID.lock().unwrap().take() {
                app.unlisten(listener_id);
            }
            error!("❌ Failed to stop audio streams: {}", e);
            // The manager was taken and is dropped on this error path; make
            // sure IS_RECORDING is not left true so a later stop/start is not
            // skipped as "already recording".  Checkpoints stay for recovery.
            IS_RECORDING.store(false, Ordering::SeqCst);
            return Err(format!("Failed to stop audio streams: {}", e));
        }
    }

    // Step 1.5: 转写事件监听**不能在这里摘掉**（2026-09-22 修复）。
    //
    // 旧实现先 `app.unlisten(TRANSCRIPT_LISTENER_ID)` 再等转写任务收尾，于是收尾阶段
    // 由流式管线 `finish()` 闭合的最后几个单元**没人落盘**：实测 14:09:10.347 摘监听、
    // 14:09:11.359 会话收尾（提交了 seq=32..35 四个单元并各自完成译文），
    // 而 transcripts.json / DB 里只有到 seq=31 —— 最后 ~15 秒的原文永久丢失，
    // 用户看到的现象正是「有译文但没有对应原文 / 末尾少一段」。
    // 现在把摘监听挪到「等转写任务跑完」之后（见下面 Step 2.5）。

    // Step 2: Signal transcription workers to finish processing ALL queued chunks
    let _ = app.emit(
        "recording-shutdown-progress",
        serde_json::json!({
            "stage": "processing_transcripts",
            "message": "Processing remaining transcript chunks...",
            "progress": 40
        }),
    );

    // Wait for transcription task with enhanced progress monitoring (NO TIMEOUT - we must process all chunks)
    let transcription_task = {
        let mut global_task = TRANSCRIPTION_TASK.lock().unwrap();
        global_task.take()
    };

    if let Some(task_handle) = transcription_task {
        // 2026-09-30：这里以前声称 "no timeout"，实际下面写的是 600s ——
        // 真机实测停止录音卡 24.3s / 19.0s（见 f1 日志 18:27、18:33 两次），
        // 用户感知就是「点了停止半天没反应」。改成有上限的等待并诚实记录丢弃量。
        info!("⏳ 等待转写管线收尾（上限 20s；超时则带着已完成的部分收尾）");

        // Enhanced progress monitoring during shutdown
        let progress_app = app.clone();
        let progress_task = tokio::spawn(async move {
            let last_update = std::time::Instant::now();

            loop {
                tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;

                // Emit periodic progress updates during shutdown
                let elapsed = last_update.elapsed().as_secs();
                let _ = progress_app.emit(
                    "recording-shutdown-progress",
                    serde_json::json!({
                        "stage": "processing_transcripts",
                        "message": format!("Processing transcripts... ({}s elapsed)", elapsed),
                        "progress": 40,
                        "detailed": true,
                        "elapsed_seconds": elapsed
                    }),
                );
            }
        });

        // 等待上限 20s（原为 600s）。取 20s 的依据：真机观测到的最慢一次收尾是 24.3s，
        // 其中绝大多数时间花在等上游返回最后几个 chunk；20s 能覆盖正常情况，
        // 又不会让用户面对「停止后干等几分钟」。超时不会崩，只是尾部可能少几段。
        let drain_started = std::time::Instant::now();
        match tokio::time::timeout(
            tokio::time::Duration::from_secs(20),
            task_handle,
        )
        .await
        {
            Ok(Ok(())) => {
                info!(
                    "✅ 转写管线收尾完成（耗时 {:.1}s，无数据丢失）",
                    drain_started.elapsed().as_secs_f64()
                );
            }
            Ok(Err(e)) => {
                warn!("⚠️ Transcription task completed with error: {:?}", e);
                // Continue anyway - the worker may have processed most chunks
            }
            Err(_) => {
                warn!(
                    "⏱️ 转写管线收尾超过 20s 仍未完成，带着已完成的部分收尾（尾部可能少几段文字）。\
                     若频繁出现，通常是上游流式识别迟迟不给 final —— 可查日志里的『首字延迟/心跳』。"
                );
            }
        }

        // Stop progress monitoring
        progress_task.abort();
    } else {
        info!("ℹ️ No transcription task found to wait for");
    }

    // Step 2.5: 转写任务已结束 → 现在才摘 transcript-update 监听（见 Step 1.5 的说明：
    // 收尾阶段 flow.finish() 还会提交最后几个单元，必须让监听活到那一刻）。
    {
        use tauri::Listener;
        if let Some(listener_id) = TRANSCRIPT_LISTENER_ID.lock().unwrap().take() {
            app.unlisten(listener_id);
            info!("✅ Transcript-update listener removed（收尾单元已全部落盘）");
        }
    }

    // Once the last ASR listener has drained, publish text before waiting
    // for remote translation retries, AAC encoding or playback validation.
    let mut manager_for_cleanup = manager_for_cleanup;
    let mut staged = None;
    let text_start = std::time::Instant::now();
    if let Some(manager) = manager_for_cleanup.as_mut() {
        if manager.saves_audio() {
            // Overlap the existing encoder with DB staging and translation
            // retries. Its original JoinHandle stays with the stop coordinator.
            manager.begin_audio_finalize();
            let meeting_folder = manager.get_meeting_folder();
            let meeting_name = manager.get_meeting_name();
            let duration_snapshot = manager.get_duration_for_save().unwrap_or(0.0);
            let transcript_error = manager.prepare_transcript();
            let segments_snapshot = manager.get_transcript_segments();
            if transcript_error.is_none() && !segments_snapshot.is_empty() {
                if let (Some(path), Some(title)) = (&meeting_folder, &meeting_name) {
                    let id = format!("recording-{}", uuid::Uuid::new_v4());
                    let folder = path.to_string_lossy();
                    let duration = (duration_snapshot > 0.0)
                        .then(|| (duration_snapshot * 1000.0).round() as i64);
                    // Claim before publishing. Failed staging leaves the original
                    // single-phase path intact, including its history fallback.
                    if let Ok(claim) = crate::audio::retranscription_queue::try_claim_recordings_for_archive(
                        std::slice::from_ref(&id),
                    ) {
                        let state = app.state::<crate::state::AppState>();
                        let publication = crate::audio::early_history::Publication::start(&id);
                        match crate::audio::early_history::stage(
                            state.db_manager.pool(), &id, &folder, title, duration, &segments_snapshot,
                        ).await {
                            Ok(()) => {
                                info!("History text committed after ASR drain: segments={} elapsed_ms={}",
                                    segments_snapshot.len(), text_start.elapsed().as_millis());
                                let _ = app.emit("recording-history-ready", serde_json::json!({
                                    "recording_id": id,
                                }));
                                staged = Some((id, claim, publication));
                            }
                            Err(e) => warn!("Early history unavailable, using final save: {}", e),
                        }
                    }
                }
            }
        }
    }

    // Step 2.6: 排空翻译队列（2026-09-24）。尾部几个单元的定稿译文是在转写收尾
    // （Step 2 的 flow.finish()）时才入队的，翻译 worker 异步消费——不等它跑完，
    // 下面的写库 / 写 transcripts.json / emit recording-stopped 都拿不到尾部译文，
    // 历史记录里末尾几段会永久缺译文（前端收到 recording-stopped 时 store 里也没有）。
    let drain_translations = crate::translation::TRANSLATION_ENABLED.load(Ordering::SeqCst);
    if drain_translations {
        let _ = app.emit(
            "recording-shutdown-progress",
            serde_json::json!({
                "stage": "finishing_translations",
                "message": "Finishing translations (normal cleanup, not stalled)...",
                "progress": 55
            }),
        );
        if // 20s → 10s：真机实测这一步单独吃掉 15.8s（18:33 那次停止录音）。
            // 尾部译文晚到一点可以接受，让用户干等十几秒不行。
            crate::translation::drain_pending_translations(std::time::Duration::from_secs(10))
            .await
        {
            info!("✅ 翻译队列已排空，最终译文随段落持久化");
        } else {
            warn!("⏱️ 翻译队列排空等待超时（20s），尾部段落的译文可能缺失");
        }

        // Step 2.7: 补译缺失的定稿译文（2026-09-27，B2；2026-09-28 改为多轮收敛）。
        // drain 只保证「队列里的」任务跑完；**失败的**定稿翻译（如网关 429、清洗后为空）
        // 不在队列里也没人管——2026-09-26 晚一次 20 分钟录音因此永久丢失 27 段译文。
        // 这里把「本应翻译但 FINAL_TRANSLATIONS 里没有」的段落重新入队，循环补译：
        // 每轮 drain 后重新清点，收敛（无缺失或无进展）或达到轮数上限（3 轮）才停。
        // 只在远程引擎下做：429/撞并发是网关特有的失败形态；本地/自定义引擎的失败
        // 语义不同（本地失败重发多半再失败），不动它们的行为。
        // 上限后仍缺的段落打 WARN 列出 seq —— 停止流程不能无限等。
        if crate::translation::current_engine() == "remote" {
            // ⚠️ 2026-10-16（A3）：整个补译阶段有**总时间预算** —— 10-13 事故就是补译
            // 拖了 34.23s、用户等不及关窗，音频合并/写库全没跑、历史里丢了整场录音。
            // 到点即停（在飞的请求交给后台 worker 自然结束），照常走保存与写库；
            // 仍缺译的段落下次停止时仍会尝试补，不会因此丢原文。
            const RETRANSLATE_TOTAL_BUDGET_SECS: u64 = 25;
            // segment 快照在 async 块**外**取：manager 含 cpal Stream（非 Sync），
            // 它的借用若跨 await，会让整个停止流程的 future 失去 Send（E0277）。
            let segment_pairs: Vec<(u64, String)> = manager_for_cleanup
                .as_ref()
                .map(|m| {
                    m.get_transcript_segments()
                        .into_iter()
                        .map(|s| (s.sequence_id, s.text))
                        .collect()
                })
                .unwrap_or_default();
            let retranslate_timed_out = tokio::time::timeout(
                std::time::Duration::from_secs(RETRANSLATE_TOTAL_BUDGET_SECS),
                async {
            const MAX_RETRANSLATE_ROUNDS: usize = 3;
            let mut prev_missing_count = usize::MAX;
            for round in 1..=MAX_RETRANSLATE_ROUNDS {
                let missing = crate::translation::missing_final_translations(&segment_pairs);
                if missing.is_empty() {
                    if round > 1 {
                        info!("✅ 补译完成，全部段落已有定稿译文");
                    }
                    break;
                }
                // 无进展收敛：上一轮补译后缺失数没减少（全是重试后仍失败/仍空的段落），
                // 再补同样的轮次也不会有变化，提前停。
                if missing.len() >= prev_missing_count {
                    let seqs: Vec<u64> = missing.iter().map(|(s, _)| *s).collect();
                    warn!(
                        "⚠️ 补译第 {} 轮后无进展，仍缺定稿译文的段落 seq={:?}（这些段落的历史记录将没有译文）",
                        round - 1,
                        seqs
                    );
                    break;
                }
                info!(
                    "🔄 停止录音：{} 个段落缺失定稿译文，重新入队补译（第 {}/{} 轮）",
                    missing.len(),
                    round,
                    MAX_RETRANSLATE_ROUNDS
                );
                for (seq, text) in &missing {
                    crate::translation::queue_translation(&app, text, *seq);
                }
                if !crate::translation::drain_pending_translations(
                    std::time::Duration::from_secs(20),
                )
                .await
                {
                    warn!("⏱️ 补译第 {} 轮排空等待超时（20s）", round);
                }
                prev_missing_count = missing.len();
                if round == MAX_RETRANSLATE_ROUNDS {
                    let still_missing =
                        crate::translation::missing_final_translations(&segment_pairs);
                    if !still_missing.is_empty() {
                        let seqs: Vec<u64> = still_missing.iter().map(|(s, _)| *s).collect();
                        warn!(
                            "⚠️ 补译已达轮数上限（{} 轮），仍缺定稿译文的段落 seq={:?}（这些段落的历史记录将没有译文）",
                            MAX_RETRANSLATE_ROUNDS,
                            seqs
                        );
                    } else {
                        info!("✅ 补译完成，全部段落已有定稿译文");
                    }
                }
            }
                },
            )
            .await
            .is_err();
            if retranslate_timed_out {
                warn!(
                    "⏱️ 补译总预算（{}s）用尽，仍在等译文：停止补译，照常保存与写库（缺译段落的历史记录将没有译文）",
                    RETRANSLATE_TOTAL_BUDGET_SECS
                );
            }
        }
    }

    // The reusable ASR engine stays loaded. No provider lookup or unload
    // is needed on the critical path to the audio history commit.
    // Step 4: Finalize recording state and cleanup resources safely
    let _ = app.emit(
        "recording-shutdown-progress",
        serde_json::json!({
            "stage": "finalizing",
            "message": "Draining audio, validating the recording, then writing history...",
            "progress": 90
        }),
    );

    // Perform final cleanup with the manager if available
    let mut save_outcome: Option<crate::audio::recording_saver::RecordingSaveOutcome> = None;
    // The StopCoordinator still owns the writer, exit/update guards and
    // cancellation until audio is validated. Only the UI can finish early.
    let mut fallback_id = None;
    let (meeting_folder, meeting_name, raw_segments, recording_seconds) =
        if let Some(mut manager) = manager_for_cleanup {
            info!("🧹 Performing final cleanup and saving recording data");

            // Extract meeting info BEFORE async operations
            let meeting_folder = manager.get_meeting_folder();
            let meeting_name = manager.get_meeting_name();
            // 段落与时长也要在保存**之前**取：保存流程可能会重置内部状态
            let transcript_error = if staged.is_some() && !drain_translations {
                None // the first snapshot is already final
            } else {
                manager.prepare_transcript()
            };
            let segments_snapshot = manager.get_transcript_segments();
            let duration_snapshot = manager.get_duration_for_save().unwrap_or(0.0);

            let backstop_timeout = save_backstop_timeout(duration_snapshot);
            info!(
                "Saving recording with duration-scaled backstop: duration={:.3}s backstop={:.1}s (finalize budget + up to {:.0}s cleanup reserve, minimum {:.0}s)",
                duration_snapshot,
                backstop_timeout.as_secs_f64(),
                SAVE_BACKSTOP_CLEANUP_RESERVE.as_secs_f64(),
                SAVE_BACKSTOP_MIN_TIMEOUT.as_secs_f64()
            );
            match tokio::time::timeout(
                backstop_timeout,
                manager.save_recording_only(&app, transcript_error),
            )
            .await
            {
                Ok(Ok(outcome)) => {
                    if outcome.status == "completed" {
                        info!("✅ Recording audio/text save completed during cleanup");
                    } else {
                        warn!(
                            "⚠️ Recording save status={} (text/recovery data preserved): {:?}",
                            outcome.status, outcome.error
                        );
                    }
                    save_outcome = Some(outcome);
                }
                Ok(Err(e)) => {
                    warn!(
                        "⚠️ Error during recording cleanup (transcripts preserved): {}",
                        e
                    );
                    save_outcome = Some(crate::audio::recording_saver::RecordingSaveOutcome {
                        audio_path: None,
                        status: "recoverable".to_string(),
                        error: Some(e.to_string()),
                    });
                }
                Err(_) => {
                    warn!(
                        "⏱️ File I/O backstop timeout reached during save after {:.1}s; cancelling and joining writer before recoverable status",
                        backstop_timeout.as_secs_f64()
                    );
                    let cleanup = manager.abort_audio_writer_after_timeout().await;
                    if let Err(e) = &cleanup {
                        error!("Audio writer cleanup after backstop timed out/failed: {}", e);
                    }
                    save_outcome = Some(crate::audio::recording_saver::RecordingSaveOutcome {
                        audio_path: None,
                        status: "recoverable".to_string(),
                        error: Some(match cleanup {
                            Ok(()) => format!("Save backstop timeout after {:.1}s; writer joined and checkpoints preserved", backstop_timeout.as_secs_f64()),
                            Err(e) => format!("Save backstop timeout after {:.1}s; writer cleanup error: {e}; checkpoints preserved", backstop_timeout.as_secs_f64()),
                        }),
                    });
                }
            }

            // 原始段落（未经前端「按段落合并」）+ 时长：稍后写一份到历史库兜底
            (meeting_folder, meeting_name, segments_snapshot, duration_snapshot)
        } else {
            info!("ℹ️ No recording manager available for cleanup");
            (None, None, Vec::new(), 0.0)
        };

    // Set recording flag to false
    info!("🔍 Setting IS_RECORDING to false");
    IS_RECORDING.store(false, Ordering::SeqCst);

    // 停止音频电平监控
    let _ = crate::audio::simple_level_monitor::stop_monitoring().await;

    // Step 4.5: Prepare metadata for the final history commit.
    let (folder_path_str, meeting_name_str) = match (&meeting_folder, &meeting_name) {
        (Some(path), Some(name)) => (Some(path.to_string_lossy().to_string()), Some(name.clone())),
        _ => (None, None),
    };

    info!("📤 Preparing recording metadata for frontend save");
    info!("   folder_path: {:?}", folder_path_str);
    info!("   meeting_name: {:?}", meeting_name_str);

    // A staged row already owns the transcript. Only the fallback creates
    // a full history row here. Never report available audio before commit.
    let (mut save_status, mut audio_path, mut save_error) = save_outcome
        .map(|outcome| (outcome.status, outcome.audio_path, outcome.error))
        .unwrap_or_else(|| {
            (
                "recoverable".to_string(),
                None,
                Some("No save outcome returned; recovery inputs retained".to_string()),
            )
        });
    let mut history_committed = false;
    if let (Some(folder), Some(name)) = (folder_path_str.as_deref(), meeting_name_str.as_deref()) {
        let last_segment_secs = raw_segments
            .iter()
            .map(|s| s.audio_end_time)
            .fold(0.0_f64, f64::max);
        let secs = if recording_seconds > 0.0 {
            recording_seconds
        } else {
            last_segment_secs
        };
        let duration_ms = if secs > 0.0 {
            Some((secs * 1000.0).round() as i64)
        } else {
            None
        };
        let history = if let Some((id, _, _)) = &staged {
            let state = app.state::<crate::state::AppState>();
            let pool = state.db_manager.pool();
            if save_status != "completed" {
                audio_path = None;
            }
            crate::audio::early_history::commit_audio(
                pool, id, folder, &save_status, audio_path.as_deref(), duration_ms,
                if drain_translations { &raw_segments } else { &[] },
            ).await.map(|committed_requested_status| {
                if !committed_requested_status {
                    save_status = "recoverable".into();
                    save_error = Some("Audio history commit deferred to recovery".into());
                    audio_path = None;
                }
            })
        } else {
            persist_recording_to_history_db(
                &app, folder, name, duration_ms, &raw_segments, &save_status, audio_path.as_deref(),
            ).await.map(|id| fallback_id = Some(id))
        };
        match history {
            Ok(()) if save_status == "completed" => {
                history_committed = true;
                // P0-3 (rust-recovery): persist the "history committed" marker
                // only after the DB row succeeded, before checkpoint cleanup.
                // A marker write failure is non-fatal: the DB is authoritative
                // and startup recovery will replay idempotently.
                if let Err(e) = crate::audio::orphan_recovery::mark_history_committed(
                    std::path::Path::new(folder),
                ) {
                    warn!(
                        "Completed history committed but metadata history_commit_state marker failed: {}",
                        e
                    );
                }
                if let Err(e) = crate::audio::incremental_saver::cleanup_checkpoints_after_validated_history(
                    std::path::Path::new(folder),
                )
                .await
                {
                    warn!("Completed history committed but checkpoint cleanup was deferred: {}", e);
                }
            }
            Ok(()) => {
                history_committed = true;
                warn!("History committed with non-completed audio status={}; checkpoints retained", save_status);
            }
            Err(e) => {
                error!("History write failed: {}; checkpoints retained and no success will be reported", e);
                save_status = "error".to_string();
                save_error = Some(e);
            }
        }
    }
    // Single source of truth for success: the same value drives the terminal
    // event stage ("complete" vs error status), the final returned Result and
    // (via the outer lifecycle) the stopped-success notification decision.
    let final_stop_result =
        stop_result_from_parts(&save_status, save_error.as_deref(), history_committed);
    let stop_succeeded = final_stop_result.is_ok();

    // Release the archive/queue claim before advertising available audio.
    let staged_id = staged.map(|(id, claim, publication)| {
        info!("Audio history outcome after ASR drain: status={} elapsed_ms={}",
            save_status, text_start.elapsed().as_millis());
        drop(claim);
        drop(publication);
        id
    });
    // Step 5: Complete shutdown
    let _ = app.emit(
        "recording-shutdown-progress",
        serde_json::json!({
            "stage": if stop_succeeded { "complete" } else { save_status.as_str() },
            "message": if stop_succeeded {
                "Recording stopped successfully".to_string()
            } else {
                format!("Recording saved with status={}; recovery data retained", save_status)
            },
            "progress": 100,
            "status": save_status.clone(),
            "error": save_error.clone(),
        }),
    );

    // Frontend writes only if the backend could not persist a history row.
    app.emit(
        "recording-stopped",
        serde_json::json!({
            "message": "Recording stopped",
            "recording_id": staged_id,
            "committed_id": fallback_id,
            "folder_path": folder_path_str,
            "meeting_name": meeting_name_str,
            "status": save_status.clone(),
            "audio_path": if history_committed { audio_path } else { None },
            "error": save_error.clone(),
        }),
    )
    .map_err(|e| e.to_string())?;

    // Update tray menu to reflect stopped state
    crate::tray::update_tray_menu(&app);

    if stop_succeeded {
        info!("🎉 Recording stopped successfully with ZERO transcript chunks lost");
    } else {
        warn!(
            "Recording shutdown finished without false success: status={} error={:?}; text/recovery data retained",
            save_status, save_error
        );
    }
    // P0-4 rework: truthful result.  Recoverable/error save status or a history
    // write failure used to return Ok here, which made the outer lifecycle
    // show a success notification.  Events/tray state above are already emitted.
    final_stop_result
}

/// Single-phase fallback for text-only recordings and unavailable early history.
/// Return the committed id so the WebView does not replace the same text again.
pub(crate) async fn persist_recording_to_history_db<R: Runtime>(
    app: &AppHandle<R>,
    folder_path: &str,
    title: &str,
    duration_ms: Option<i64>,
    segments: &[crate::audio::recording_saver::TranscriptSegment],
    status: &str,
    audio_path: Option<&str>,
) -> Result<String, String> {
    use crate::database::models::{DateTimeUtc, TranscriptSegment as DbSegment};
    use crate::database::repositories::recording::RecordingsRepository;
    use crate::database::repositories::transcript_segment::TranscriptSegmentsRepository;

    log::info!(
        "History write started: folder={} status={} audio_path={:?} segments={}",
        folder_path,
        status,
        audio_path,
        segments.len()
    );
    let state = app.state::<crate::state::AppState>();
    let pool = state.db_manager.pool();
    let recording_id = match RecordingsRepository::get_by_folder_path(pool, folder_path).await {
        Ok(Some(rec)) => rec.id,
        Ok(None) => RecordingsRepository::create_recording(
            pool,
            title,
            duration_ms,
            audio_path,
            Some("realtime"),
            None,
            Some(folder_path),
            Some(status),
        )
        .await
        .map_err(|e| format!("History create_recording failed: {e}"))?,
        Err(e) => return Err(format!("History folder lookup failed: {e}")),
    };

    RecordingsRepository::update_recording_save_state(
        pool,
        &recording_id,
        duration_ms,
        audio_path,
        status,
    )
    .await
    .map_err(|e| format!("History save-state update failed: {e}"))?;

    let db_segments: Vec<DbSegment> = segments
        .iter()
        .map(|s| DbSegment {
            id: if s.id.is_empty() {
                format!("seg_{}", s.sequence_id)
            } else {
                s.id.clone()
            },
            recording_id: recording_id.clone(),
            text: s.text.clone(),
            start_ms: (s.audio_start_time * 1000.0).round() as i64,
            end_ms: if s.audio_end_time > 0.0 {
                Some((s.audio_end_time * 1000.0).round() as i64)
            } else {
                None
            },
            speaker: None,
            source: Some("realtime".to_string()),
            translation: if !s.translation.is_empty() {
                s.translation.clone()
            } else {
                crate::translation::final_translation(s.sequence_id).unwrap_or_default()
            },
            created_at: DateTimeUtc(chrono::Utc::now()),
        })
        .collect();
    TranscriptSegmentsRepository::replace_segments(pool, &recording_id, &db_segments)
        .await
        .map_err(|e| format!("History replace_segments failed: {e}"))?;
    log::info!(
        "History write committed: recording_id={} status={} segments={}",
        recording_id,
        status,
        db_segments.len()
    );
    Ok(recording_id)
}

/// Check if recording is active
pub async fn is_recording() -> bool {
    IS_RECORDING.load(Ordering::SeqCst)
}

/// Get recording statistics
pub async fn get_transcription_status() -> TranscriptionStatus {
    TranscriptionStatus {
        chunks_in_queue: 0,
        is_processing: IS_RECORDING.load(Ordering::SeqCst),
        last_activity_ms: 0,
    }
}

/// Pause the current recording
#[tauri::command]
pub async fn pause_recording<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    info!("Pausing recording");

    // Check if currently recording
    if !IS_RECORDING.load(Ordering::SeqCst) {
        return Err("No recording is currently active".to_string());
    }
    if is_stop_in_progress() {
        return Err("Recording is stopping; cannot pause now".to_string());
    }

    // Access the recording manager and pause it
    let manager_guard = RECORDING_MANAGER.lock().unwrap();
    // stop 快照与这里使用同一把锁，获取锁后必须再检查一次。
    if is_stop_in_progress() {
        return Err("Recording is stopping; cannot pause now".to_string());
    }
    if let Some(manager) = manager_guard.as_ref() {
        manager.pause_recording().map_err(|e| e.to_string())?;

        // Emit pause event to frontend
        app.emit(
            "recording-paused",
            serde_json::json!({
                "message": "Recording paused"
            }),
        )
        .map_err(|e| e.to_string())?;

        // Update tray menu to reflect paused state
        crate::tray::update_tray_menu(&app);

        info!("Recording paused successfully");
        Ok(())
    } else {
        Err("No recording manager found".to_string())
    }
}

/// Resume the current recording
#[tauri::command]
pub async fn resume_recording<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    info!("Resuming recording");

    // Check if currently recording
    if !IS_RECORDING.load(Ordering::SeqCst) {
        return Err("No recording is currently active".to_string());
    }
    if is_stop_in_progress() {
        return Err("Recording is stopping; cannot resume now".to_string());
    }

    // Access the recording manager and resume it
    let manager_guard = RECORDING_MANAGER.lock().unwrap();
    if is_stop_in_progress() {
        return Err("Recording is stopping; cannot resume now".to_string());
    }
    if let Some(manager) = manager_guard.as_ref() {
        manager.resume_recording().map_err(|e| e.to_string())?;

        // If the default device changed while paused, rebuild now.
        manager.check_default_devices_now();

        // Emit resume event to frontend
        app.emit(
            "recording-resumed",
            serde_json::json!({
                "message": "Recording resumed"
            }),
        )
        .map_err(|e| e.to_string())?;

        // Update tray menu to reflect resumed state
        crate::tray::update_tray_menu(&app);

        info!("Recording resumed successfully");
        Ok(())
    } else {
        Err("No recording manager found".to_string())
    }
}

/// 返回 manager 自身的 (is_recording, is_paused) 快照；None 表示 manager 已被取走。
/// 同时看两个值可识别 report_error 直接 state.stop_recording() 的内部停录：
/// 此时命令层 IS_RECORDING 可能尚未清理，不能再据此判为 Running。
pub fn recording_lifecycle_state() -> Option<(bool, bool)> {
    let manager_guard = RECORDING_MANAGER.lock().unwrap();
    manager_guard
        .as_ref()
        .map(|manager| (manager.is_recording(), manager.is_paused()))
}

/// 返回当前录音的暂停状态；None 表示 manager 已被停止流程取走。
pub fn recording_pause_state() -> Option<bool> {
    recording_lifecycle_state().map(|(_, paused)| paused)
}

/// 非阻塞读取 (是否暂停, 麦克风是否静音)；拿不到锁或没有录音时返回 None。
/// 供电平监控循环使用，不能在锁上阻塞 tokio 线程；失败时调用方沿用上一次的值。
pub fn try_recording_flags() -> Option<(bool, bool)> {
    let guard = RECORDING_MANAGER.try_lock().ok()?;
    let manager = guard.as_ref()?;
    Some((manager.is_paused(), manager.is_mic_muted()))
}

/// Check if recording is currently paused
#[tauri::command]
pub async fn is_recording_paused() -> bool {
    recording_pause_state().unwrap_or(false)
}

/// Get detailed recording state
#[tauri::command]
pub async fn get_recording_state() -> serde_json::Value {
    let is_recording = IS_RECORDING.load(Ordering::SeqCst);
    let manager_guard = RECORDING_MANAGER.lock().unwrap();

    if let Some(manager) = manager_guard.as_ref() {
        serde_json::json!({
            "is_recording": is_recording,
            "is_stopping": is_stop_in_progress(),
            "is_paused": manager.is_paused(),
            "is_active": manager.is_active(),
            "is_waiting_for_device": manager.is_waiting_for_device(),
            "recording_duration": manager.get_recording_duration(),
            "active_duration": manager.get_active_recording_duration(),
            "total_pause_duration": manager.get_total_pause_duration(),
            "current_pause_duration": manager.get_current_pause_duration()
        })
    } else {
        serde_json::json!({
            "is_recording": is_recording,
            "is_stopping": is_stop_in_progress(),
            "is_paused": false,
            "is_active": false,
            "recording_duration": null,
            "active_duration": null,
            "total_pause_duration": 0.0,
            "current_pause_duration": null
        })
    }
}

/// Get the meeting folder path for the current recording
/// Returns the path if a meeting name was set and folder structure initialized
#[tauri::command]
pub async fn get_meeting_folder_path() -> Result<Option<String>, String> {
    let manager_guard = RECORDING_MANAGER.lock().unwrap();
    if let Some(manager) = manager_guard.as_ref() {
        Ok(manager
            .get_meeting_folder()
            .map(|p| p.to_string_lossy().to_string()))
    } else {
        Ok(None)
    }
}

/// Get accumulated transcript segments from current recording session
/// Used for syncing frontend state after page reload during active recording
#[tauri::command]
pub async fn get_transcript_history(
) -> Result<Vec<crate::audio::recording_saver::TranscriptSegment>, String> {
    let manager_guard = RECORDING_MANAGER.lock().unwrap();

    if let Some(manager) = manager_guard.as_ref() {
        Ok(manager.get_transcript_segments())
    } else {
        Ok(Vec::new()) // No recording active, return empty
    }
}

/// Get meeting name from current recording session
/// Used for syncing frontend state after page reload during active recording
#[tauri::command]
pub async fn get_recording_meeting_name() -> Result<Option<String>, String> {
    let manager_guard = RECORDING_MANAGER.lock().unwrap();

    if let Some(manager) = manager_guard.as_ref() {
        Ok(manager.get_meeting_name())
    } else {
        Ok(None)
    }
}

/// 当前录音已存储段落的 (sequence_id, text) 列表（供开启翻译时补译）。
/// 无录音进行时返回空列表。
pub fn committed_segment_texts() -> Vec<(u64, String)> {
    let manager_guard = RECORDING_MANAGER.lock().unwrap();
    if let Some(manager) = manager_guard.as_ref() {
        manager
            .get_transcript_segments()
            .into_iter()
            .map(|s| (s.sequence_id, s.text))
            .collect()
    } else {
        Vec::new()
    }
}

// ============================================================================
// MICROPHONE MUTE COMMANDS
// ============================================================================

/// Set microphone mute state
#[tauri::command]
pub async fn set_mic_mute<R: Runtime>(app: AppHandle<R>, enabled: bool) -> Result<bool, String> {
    let manager_guard = RECORDING_MANAGER.lock().unwrap();
    if let Some(manager) = manager_guard.as_ref() {
        if enabled {
            manager.mute_microphone();
        } else {
            manager.unmute_microphone();
        }
        let new_state = manager.is_mic_muted();
        let _ = app.emit(
            "mic-mute-changed",
            serde_json::json!({ "muted": new_state }),
        );
        Ok(new_state)
    } else {
        Err("No active recording".to_string())
    }
}

/// Get current microphone mute state
#[tauri::command]
pub async fn get_mic_mute() -> Result<bool, String> {
    let manager_guard = RECORDING_MANAGER.lock().unwrap();
    if let Some(manager) = manager_guard.as_ref() {
        Ok(manager.is_mic_muted())
    } else {
        Err("No active recording".to_string())
    }
}

/// Toggle microphone mute state
#[tauri::command]
pub async fn toggle_mic_mute<R: Runtime>(app: AppHandle<R>) -> Result<bool, String> {
    let manager_guard = RECORDING_MANAGER.lock().unwrap();
    if let Some(manager) = manager_guard.as_ref() {
        let new_state = manager.toggle_mic_mute();
        let _ = app.emit(
            "mic-mute-changed",
            serde_json::json!({ "muted": new_state }),
        );
        Ok(new_state)
    } else {
        Err("No active recording".to_string())
    }
}

// ============================================================================
// DEVICE MONITORING COMMANDS (AirPods/Bluetooth disconnect/reconnect support)
// ============================================================================

/// Response structure for device events
#[derive(Debug, Serialize, Clone)]
#[serde(tag = "type")]
pub enum DeviceEventResponse {
    DeviceDisconnected {
        device_name: String,
        device_type: String,
    },
    DeviceReconnected {
        device_name: String,
        device_type: String,
    },
    DeviceListChanged,
}

impl From<DeviceEvent> for DeviceEventResponse {
    fn from(event: DeviceEvent) -> Self {
        match event {
            DeviceEvent::DeviceDisconnected {
                device_name,
                device_type,
            } => DeviceEventResponse::DeviceDisconnected {
                device_name,
                device_type: format!("{:?}", device_type),
            },
            DeviceEvent::DeviceReconnected {
                device_name,
                device_type,
            } => DeviceEventResponse::DeviceReconnected {
                device_name,
                device_type: format!("{:?}", device_type),
            },
            DeviceEvent::DeviceListChanged => DeviceEventResponse::DeviceListChanged,
        }
    }
}

/// Reconnection status information
#[derive(Debug, Serialize, Clone)]
pub struct ReconnectionStatus {
    pub is_reconnecting: bool,
    pub disconnected_device: Option<DisconnectedDeviceInfo>,
}

/// Information about a disconnected device
#[derive(Debug, Serialize, Clone)]
pub struct DisconnectedDeviceInfo {
    pub name: String,
    pub device_type: String,
}

/// Poll for audio device events (disconnect/reconnect)
/// Should be called periodically (every 1-2 seconds) by frontend during recording
#[tauri::command]
pub async fn poll_audio_device_events() -> Result<Option<DeviceEventResponse>, String> {
    let mut manager_guard = RECORDING_MANAGER.lock().unwrap();

    if let Some(manager) = manager_guard.as_mut() {
        if let Some(event) = manager.poll_device_events() {
            info!("📱 Device event polled: {:?}", event);
            Ok(Some(event.into()))
        } else {
            Ok(None)
        }
    } else {
        // Not recording, no events
        Ok(None)
    }
}

/// Get current reconnection status
/// Returns whether the system is attempting to reconnect and which device
#[tauri::command]
pub async fn get_reconnection_status() -> Result<ReconnectionStatus, String> {
    let manager_guard = RECORDING_MANAGER.lock().unwrap();

    if let Some(manager) = manager_guard.as_ref() {
        let state = manager.get_state();
        let disconnected_device = state
            .get_disconnected_device()
            .map(|(device, device_type)| DisconnectedDeviceInfo {
                name: device.name.clone(),
                device_type: format!("{:?}", device_type),
            });

        Ok(ReconnectionStatus {
            is_reconnecting: manager.is_reconnecting(),
            disconnected_device,
        })
    } else {
        // Not recording, no reconnection in progress
        Ok(ReconnectionStatus {
            is_reconnecting: false,
            disconnected_device: None,
        })
    }
}

/// Get information about the active audio output device
/// Used to warn users about Bluetooth playback issues
#[tauri::command]
pub async fn get_active_audio_output() -> Result<super::playback_monitor::AudioOutputInfo, String> {
    super::playback_monitor::get_active_audio_output()
        .await
        .map_err(|e| format!("Failed to get audio output info: {}", e))
}

/// Manually trigger device reconnection attempt
/// Useful for UI "Retry" button
#[tauri::command]
pub async fn attempt_device_reconnect(
    device_name: String,
    device_type: String,
) -> Result<bool, String> {
    // Parse device type first
    let monitor_type = match device_type.as_str() {
        "Microphone" => DeviceMonitorType::Microphone,
        "SystemAudio" => DeviceMonitorType::SystemAudio,
        _ => return Err(format!("Invalid device type: {}", device_type)),
    };

    // Check if recording is active
    {
        let manager_guard = RECORDING_MANAGER.lock().unwrap();
        if manager_guard.is_none() {
            return Err("Recording not active".to_string());
        }
    } // Release lock

    // Spawn blocking task to handle the async reconnection
    let result = tokio::task::spawn_blocking(move || {
        tokio::runtime::Handle::current().block_on(async {
            let mut manager_guard = RECORDING_MANAGER.lock().unwrap();
            if let Some(manager) = manager_guard.as_mut() {
                manager
                    .attempt_device_reconnect(&device_name, monitor_type)
                    .await
            } else {
                Err(anyhow::anyhow!("Recording not active"))
            }
        })
    })
    .await
    .map_err(|e| format!("Task join error: {}", e))?;

    match result {
        Ok(success) => {
            if success {
                info!("✅ Manual reconnection successful");
            } else {
                warn!("❌ Manual reconnection failed - device not available");
            }
            Ok(success)
        }
        Err(e) => {
            error!("Manual reconnection error: {}", e);
            Err(e.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        audio_level_monitoring_allowed, decode_stop_state, save_backstop_timeout, Ordering,
        SAVE_BACKSTOP_CLEANUP_RESERVE, SAVE_BACKSTOP_MIN_TIMEOUT, STOP_FINISHED_PAUSED,
        STOP_FINISHED_RUNNING, STOP_PAUSED, STOP_RUNNING, STOP_STATE,
    };
    use crate::audio::encode::finalize_timeout_for_duration;

    #[test]
    fn save_backstop_scales_after_finalize_and_reserves_cleanup_time() {
        for short_or_invalid in [0.0, -1.0, f64::NAN, 30.0] {
            assert_eq!(
                save_backstop_timeout(short_or_invalid),
                SAVE_BACKSTOP_MIN_TIMEOUT
            );
        }
        for duration in [32.0 * 60.0, 7006.5, 24.0 * 60.0 * 60.0] {
            let finalize = finalize_timeout_for_duration(duration);
            let backstop = save_backstop_timeout(duration);
            assert_eq!(backstop, finalize + SAVE_BACKSTOP_CLEANUP_RESERVE);
            assert!(backstop > finalize);
        }
        assert_eq!(
            save_backstop_timeout(7006.5),
            std::time::Duration::from_secs_f64(1290.975)
        );
    }

    #[test]
    fn finished_stop_states_preserve_pause_origin() {
        assert_eq!(decode_stop_state(STOP_RUNNING), (true, false));
        assert_eq!(decode_stop_state(STOP_PAUSED), (true, true));
        assert_eq!(decode_stop_state(STOP_FINISHED_RUNNING), (false, false));
        assert_eq!(decode_stop_state(STOP_FINISHED_PAUSED), (false, true));
    }

    #[test]
    fn page_mount_cannot_restart_level_monitor_during_shutdown() {
        let previous = STOP_STATE.load(Ordering::SeqCst);
        STOP_STATE.store(STOP_RUNNING, Ordering::SeqCst);
        assert!(!audio_level_monitoring_allowed());
        STOP_STATE.store(STOP_FINISHED_RUNNING, Ordering::SeqCst);
        assert!(audio_level_monitoring_allowed());
        STOP_STATE.store(previous, Ordering::SeqCst);
    }

    #[test]
    fn session_sink_collects_late_final_after_manager_is_taken() {
        use tauri::{Emitter, Listener};
        let app = tauri::test::mock_app();
        let mut slot = Some(super::super::recording_saver::RecordingSaver::new());
        let sink = slot.as_ref().unwrap().transcript_sink();
        let listener = super::listen_to_session(app.handle(), sink);
        app.emit("transcript-update", transcript_update(true, 1.0, 2.0)).unwrap();
        let stopping = slot.take().unwrap();
        let mut last = transcript_update(false, 1.0, 2.2);
        last.text = "final words".to_string();
        app.emit("transcript-update", last).unwrap();
        app.unlisten(listener);
        let saved = stopping.get_transcript_segments();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].text, "final words");
        assert_eq!(saved[0].audio_end_time, 2.2);
    }

    fn transcript_update(is_partial: bool, start: f64, end: f64) -> super::TranscriptUpdate {
        super::TranscriptUpdate {
            text: "测试".to_string(),
            timestamp: "00:00:00".to_string(),
            source: "Audio".to_string(),
            sequence_id: 7,
            chunk_start_time: start,
            is_partial,
            confidence: 0.9,
            audio_start_time: start,
            audio_end_time: end,
            duration: end - start,
            paragraph_id: Some(1),
        }
    }

    #[test]
    fn zero_duration_partial_is_not_persisted_to_history_snapshot() {
        let update = transcript_update(true, 9.919, 9.919);
        assert!(super::transcript_segment_from_update(&update).is_none());
        let negative = transcript_update(true, 9.919, 9.500);
        assert!(super::transcript_segment_from_update(&negative).is_none());
    }

    #[test]
    fn positive_partial_and_final_updates_are_persisted() {
        let partial = transcript_update(true, 5.0, 5.6);
        let seg = super::transcript_segment_from_update(&partial).expect("positive partial persisted");
        assert_eq!(seg.id, "seg_7");
        assert!((seg.duration - 0.6).abs() < 1e-6);
        let final_update = transcript_update(false, 9.919, 9.919);
        assert!(
            super::transcript_segment_from_update(&final_update).is_some(),
            "final tail text must not be silently dropped"
        );
    }

    #[test]
    fn stop_result_is_err_for_recoverable_save_error_and_uncommitted_history() {
        // Only a completed, error-free save with committed history is success.
        assert!(super::stop_result_from_parts("completed", None, true).is_ok());

        let recoverable =
            super::stop_result_from_parts("recoverable", Some("writer joined; checkpoints kept"), true)
                .expect_err("recoverable save must not return Ok");
        assert!(recoverable.contains("status=recoverable"));
        assert!(recoverable.contains("history_committed=true"));

        let save_error = super::stop_result_from_parts("error", Some("disk full"), true)
            .expect_err("error save must not return Ok");
        assert!(save_error.contains("status=error"));
        assert!(save_error.contains("disk full"));

        // Save completed but the history DB write failed -> still an error.
        let history_failed = super::stop_result_from_parts("completed", None, false)
            .expect_err("missing history commit must not return Ok");
        assert!(history_failed.contains("history_committed=false"));

        // Completed status with a residual error string is not success either.
        assert!(super::stop_result_from_parts("completed", Some("history write failed"), true).is_err());
    }
}
