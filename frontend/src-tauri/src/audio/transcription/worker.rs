// audio/transcription/worker.rs
//
// Transcription worker that processes VAD audio chunks through Sherpa-ONNX.

use super::engine::TranscriptionEngine;
use super::provider::TranscriptionError;
use crate::audio::AudioChunk;
use log::{error, info, warn};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Runtime};

// Sequence counter for transcript updates
static SEQUENCE_COUNTER: AtomicU64 = AtomicU64::new(0);

// Speech detection flag - reset per recording session
static SPEECH_DETECTED_EMITTED: AtomicBool = AtomicBool::new(false);

/// Reset the speech detected flag for a new recording session
pub fn reset_speech_detected_flag() {
    SPEECH_DETECTED_EMITTED.store(false, Ordering::SeqCst);
    info!(
        "🔍 SPEECH_DETECTED_EMITTED reset to: {}",
        SPEECH_DETECTED_EMITTED.load(Ordering::SeqCst)
    );
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct TranscriptUpdate {
    pub text: String,
    pub timestamp: String,
    pub source: String,
    pub sequence_id: u64,
    pub chunk_start_time: f64,
    pub is_partial: bool,
    pub confidence: f32,
    pub audio_start_time: f64,
    pub audio_end_time: f64,
    pub duration: f64,
    /// 流式管线（flow.rs）所属段落 id：停顿分段。VAD 分段路径（SenseVoice 等）为 None。
    #[serde(default)]
    pub paragraph_id: Option<u64>,
}

/// Transcription task ensuring ZERO chunk loss
pub fn start_transcription_task<R: Runtime>(
    app: AppHandle<R>,
    transcription_receiver: tokio::sync::mpsc::UnboundedReceiver<AudioChunk>,
) -> tokio::task::JoinHandle<()> {
    start_transcription_task_impl(app, transcription_receiver, None, true)
}

/// 录音中热切换流式引擎：复用已建好的引擎重启转写任务。
/// 不重置翻译会话（在译队列继续）；各流式序列号计数器先对齐到较大值，
/// 避免新引擎输出与旧引擎撞 sequence_id（前端按 sequence_id 替换/排序）。
pub fn start_transcription_task_with_engine<R: Runtime>(
    app: AppHandle<R>,
    transcription_receiver: tokio::sync::mpsc::UnboundedReceiver<AudioChunk>,
    engine: TranscriptionEngine,
) -> tokio::task::JoinHandle<()> {
    let m = super::x_asr_provider::current_xasr_sequence()
        .max(super::remote_asr_streaming_provider::current_remote_stream_sequence())
        .max(super::flow::current_flow_sequence());
    super::x_asr_provider::set_xasr_sequence(m);
    super::remote_asr_streaming_provider::set_remote_stream_sequence(m);
    super::flow::set_flow_sequence(m);
    start_transcription_task_impl(app, transcription_receiver, Some(engine), false)
}

fn start_transcription_task_impl<R: Runtime>(
    app: AppHandle<R>,
    transcription_receiver: tokio::sync::mpsc::UnboundedReceiver<AudioChunk>,
    prebuilt_engine: Option<TranscriptionEngine>,
    reset_session: bool,
) -> tokio::task::JoinHandle<()> {
    // 外层只做「监督」：把真正的转写主体再 spawn 一层，这样**任务 panic 会被立刻
    // 观察到**并上报前端，而不是等到停止录音时才在 JoinHandle 上发现。
    // 2026-09-22 事故：flow.rs 的越界 panic 让转写任务静默死掉 13 秒（管线随后
    // 「consumer gone」不再喂音频），用户只看到「说到一半就再不出字」，日志里也只有
    // 停止录音时才打的一条 WARN —— 完全不知道识别已经挂了。
    let watch_app = app.clone();
    tokio::spawn(async move {
        let inner = tokio::spawn(transcription_body(
            app,
            transcription_receiver,
            prebuilt_engine,
            reset_session,
        ));
        if let Err(e) = inner.await {
            error!(
                "❌ 转写任务异常退出（panic/取消）: {}",
                if e.is_cancelled() { "cancelled" } else { "panic" }
            );
            let _ = watch_app.emit(
                "transcription-error",
                serde_json::json!({
                    "error": "transcription_task_aborted",
                    "userMessage": "语音识别已异常停止（录音仍在继续）。请停止录音后重新开始，或切换识别模型。",
                    "actionable": true
                }),
            );
        }
    })
}

async fn transcription_body<R: Runtime>(
    app: AppHandle<R>,
    transcription_receiver: tokio::sync::mpsc::UnboundedReceiver<AudioChunk>,
    prebuilt_engine: Option<TranscriptionEngine>,
    reset_session: bool,
) {
    {
        info!("🚀 Starting transcription task with Sherpa-ONNX");

        // 新录音开始：sequence 重新计数，清空待译队列与已见集合（热切换重启时跳过）
        if reset_session {
            crate::translation::reset_translation_session();
            super::flow::reset_flow_sequence();
        }

        // Initialize transcription engine
        let transcription_engine = match prebuilt_engine {
            Some(engine) => engine,
            None => match super::engine::get_or_init_transcription_engine(&app).await {
                Ok(engine) => engine,
                Err(e) => {
                    error!("Failed to initialize transcription engine: {}", e);
                    let _ = app.emit("transcription-error", serde_json::json!({
                        "error": e,
                        "userMessage": "Recording failed: Unable to initialize speech recognition. Please check your model settings.",
                        "actionable": true
                    }));
                    return;
                }
            },
        };

        let engine_name = transcription_engine.provider_name();
        info!("Using transcription engine: {}", engine_name);

        // ── X-ASR streaming branch (bypasses chunk worker) ──
        if engine_name == "x-asr" {
            info!("🎙️ X-ASR detected — entering streaming mode");
            if reset_session {
                super::x_asr_provider::reset_xasr_sequence_counter();
            }
            if let TranscriptionEngine::Provider(provider_arc) = &transcription_engine {
                if let Some(xasr) = provider_arc
                    .as_any()
                    .downcast_ref::<super::x_asr_provider::XAsrProvider>()
                {
                    xasr.run_streaming(transcription_receiver, app).await;
                    info!("🎙️ X-ASR streaming task completed");
                    return;
                }
            }
            error!("X-ASR provider downcast failed — falling back to chunk mode (will fail)");
        }

        // ── 远程流式 ASR branch（真·实时，走网关 WebSocket） ──
        if engine_name == "Remote ASR Streaming" {
            info!("🌐 远程流式 ASR detected — entering streaming mode");
            if reset_session {
                super::remote_asr_streaming_provider::reset_remote_stream_sequence();
            }
            if let TranscriptionEngine::Provider(provider_arc) = &transcription_engine {
                if let Some(remote_stream) = provider_arc.as_any().downcast_ref::<super::remote_asr_streaming_provider::RemoteAsrStreamingProvider>() {
                    remote_stream.run_streaming(transcription_receiver, app).await;
                    info!("🌐 远程流式 ASR streaming task completed");
                    return;
                }
            }
            error!(
                "远程流式 ASR provider downcast failed — falling back to chunk mode (will fail)"
            );
        }

        // Single worker mode for ordered emission
        const NUM_WORKERS: usize = 1;
        let (work_sender, work_receiver) = tokio::sync::mpsc::unbounded_channel::<AudioChunk>();
        let work_receiver = Arc::new(tokio::sync::Mutex::new(work_receiver));

        let chunks_queued = Arc::new(AtomicU64::new(0));
        let chunks_completed = Arc::new(AtomicU64::new(0));
        let input_finished = Arc::new(AtomicBool::new(false));

        info!(
            "📊 Starting {} transcription worker (serial mode)",
            NUM_WORKERS
        );

        // Spawn worker tasks
        let mut worker_handles = Vec::new();
        for worker_id in 0..NUM_WORKERS {
            let engine_clone = match &transcription_engine {
                TranscriptionEngine::Provider(p) => TranscriptionEngine::Provider(p.clone()),
            };
            let app_clone = app.clone();
            let work_receiver_clone = work_receiver.clone();
            let chunks_completed_clone = chunks_completed.clone();
            let input_finished_clone = input_finished.clone();
            let chunks_queued_clone = chunks_queued.clone();

            let worker_handle = tokio::spawn(async move {
                info!("👷 Worker {} started", worker_id);

                let initial_model_loaded = engine_clone.is_model_loaded().await;
                let current_model = engine_clone
                    .get_current_model()
                    .await
                    .unwrap_or_else(|| "unknown".to_string());

                if initial_model_loaded {
                    info!(
                        "✅ Worker {}: model '{}' is loaded and ready",
                        worker_id, current_model
                    );
                } else {
                    warn!(
                        "⚠️ Worker {}: model not loaded - chunks may be skipped",
                        worker_id
                    );
                }

                loop {
                    let chunk = {
                        let mut receiver = work_receiver_clone.lock().await;
                        receiver.recv().await
                    };

                    match chunk {
                        Some(chunk) => {
                            let should_log_this_chunk = chunk.chunk_id % 10 == 0;

                            if should_log_this_chunk {
                                info!(
                                    "👷 Worker {} processing chunk {} with {} samples",
                                    worker_id,
                                    chunk.chunk_id,
                                    chunk.data.len()
                                );
                            }

                            if !engine_clone.is_model_loaded().await {
                                warn!("⚠️ Worker {}: Model unloaded, but continuing to preserve chunk {}", worker_id, chunk.chunk_id);
                                chunks_completed_clone.fetch_add(1, Ordering::SeqCst);
                                continue;
                            }

                            let chunk_timestamp = chunk.timestamp;
                            let chunk_duration = chunk.data.len() as f64 / chunk.sample_rate as f64;

                            // Pre-generate sequence_id so streaming providers can use it
                            // for partial updates before transcribe() returns
                            let sequence_id = SEQUENCE_COUNTER.fetch_add(1, Ordering::SeqCst);
                            let audio_start_time = chunk_timestamp;
                            let audio_end_time = chunk_timestamp + chunk_duration;

                            // Set chunk context on the engine so the streaming provider
                            // can emit partial transcript-update events with correct metadata
                            engine_clone.set_chunk_context(
                                sequence_id,
                                chunk_timestamp,
                                audio_start_time,
                                audio_end_time,
                                chunk_duration,
                            );

                            let transcribe_started = std::time::Instant::now();
                            match transcribe_chunk_with_provider(&engine_clone, chunk, &app_clone)
                                .await
                            {
                                Ok((transcript, confidence_opt, is_partial)) => {
                                    if !transcript.trim().is_empty() {
                                        // 日志可能被用户作为诊断附件上传：只记录元数据，
                                        // 绝不记录转写正文。
                                        info!(
                                            "✅ Worker {} transcribed: {}",
                                            worker_id,
                                            transcript_summary_for_log(
                                                &transcript,
                                                &format!(
                                                    "model={}, confidence={:?}, partial={}, elapsed_ms={}",
                                                    current_model,
                                                    confidence_opt,
                                                    is_partial,
                                                    transcribe_started.elapsed().as_millis()
                                                ),
                                            )
                                        );

                                        // Emit speech-detected event
                                        if !SPEECH_DETECTED_EMITTED.load(Ordering::SeqCst) {
                                            SPEECH_DETECTED_EMITTED.store(true, Ordering::SeqCst);
                                            let _ = app_clone.emit(
                                                "speech-detected",
                                                serde_json::json!({
                                                    "message": "Speech activity detected"
                                                }),
                                            );
                                        }

                                        let update = TranscriptUpdate {
                                            text: transcript,
                                            timestamp: format_current_timestamp(),
                                            source: "Audio".to_string(),
                                            sequence_id,
                                            chunk_start_time: chunk_timestamp,
                                            is_partial,
                                            confidence: confidence_opt.unwrap_or(0.85),
                                            audio_start_time,
                                            audio_end_time,
                                            duration: chunk_duration,
                                            paragraph_id: None,
                                        };

                                        match app_clone.emit("transcript-update", &update) {
                                            Ok(_) => info!(
                                                "Worker {}: ✅ Emitted transcript-update seq={}",
                                                worker_id, sequence_id
                                            ),
                                            Err(e) => error!(
                                                "Worker {}: Failed to emit transcript update: {}",
                                                worker_id, e
                                            ),
                                        }

                                        // Queue for translation (no-op when disabled)
                                        if !is_partial {
                                            crate::translation::queue_translation(
                                                &app_clone,
                                                &update.text,
                                                sequence_id,
                                            );
                                        }
                                    }
                                }
                                Err(e) => match e {
                                    TranscriptionError::AudioTooShort { .. } => {
                                        info!("Worker {}: {}", worker_id, e);
                                        chunks_completed_clone.fetch_add(1, Ordering::SeqCst);
                                        continue;
                                    }
                                    TranscriptionError::ModelNotLoaded => {
                                        warn!(
                                            "Worker {}: Model unloaded during transcription",
                                            worker_id
                                        );
                                        chunks_completed_clone.fetch_add(1, Ordering::SeqCst);
                                        continue;
                                    }
                                    _ => {
                                        // 上游/引擎错误文案可能回显内容：日志只记类别（状态码见结构化字段）。
                                        warn!(
                                            "Worker {}: Transcription failed: category={} remote_status={:?}",
                                            worker_id,
                                            e.error_category(),
                                            e.remote_status()
                                        );
                                        let _ =
                                            app_clone.emit("transcription-warning", e.to_string());
                                    }
                                },
                            }

                            let completed =
                                chunks_completed_clone.fetch_add(1, Ordering::SeqCst) + 1;
                            let queued = chunks_queued_clone.load(Ordering::SeqCst);

                            if completed % 5 == 0 || should_log_this_chunk {
                                info!(
                                    "Worker {}: Progress {}/{} chunks ({:.1}%)",
                                    worker_id,
                                    completed,
                                    queued,
                                    (completed as f64 / queued.max(1) as f64 * 100.0)
                                );
                            }

                            let progress_percentage = if queued > 0 {
                                (completed as f64 / queued as f64 * 100.0) as u32
                            } else {
                                100
                            };

                            let _ = app_clone.emit("transcription-progress", serde_json::json!({
                                "worker_id": worker_id,
                                "chunks_completed": completed,
                                "chunks_queued": queued,
                                "progress_percentage": progress_percentage,
                                "message": format!("Worker {} processing... ({}/{})", worker_id, completed, queued)
                            }));
                        }
                        None => {
                            if input_finished_clone.load(Ordering::SeqCst) {
                                let final_queued = chunks_queued_clone.load(Ordering::SeqCst);
                                let final_completed = chunks_completed_clone.load(Ordering::SeqCst);

                                if final_completed >= final_queued {
                                    info!(
                                        "👷 Worker {} finishing - all {}/{} chunks processed",
                                        worker_id, final_completed, final_queued
                                    );
                                    break;
                                } else {
                                    warn!("👷 Worker {} detected potential chunk loss: {}/{} completed, waiting...", worker_id, final_completed, final_queued);
                                    tokio::time::sleep(tokio::time::Duration::from_millis(5)).await;
                                }
                            } else {
                                tokio::time::sleep(tokio::time::Duration::from_millis(1)).await;
                            }
                        }
                    }
                }

                info!("👷 Worker {} completed", worker_id);
            });

            worker_handles.push(worker_handle);
        }

        // Main dispatcher: receive chunks and distribute to workers
        let mut receiver = transcription_receiver;
        'dispatch: while let Some(chunk) = receiver.recv().await {
            // Split over-long VAD segments so SenseVoice commits text
            // incrementally instead of as one huge block (see split_long_chunk)
            for chunk in split_long_chunk(chunk) {
                let queued = chunks_queued.fetch_add(1, Ordering::SeqCst) + 1;
                info!(
                    "📥 Dispatching chunk {} to workers (total queued: {})",
                    chunk.chunk_id, queued
                );

                if let Err(_) = work_sender.send(chunk) {
                    error!("❌ Failed to send chunk to workers - this should not happen!");
                    break 'dispatch;
                }
            }
        }

        // Signal that input is finished
        input_finished.store(true, Ordering::SeqCst);
        drop(work_sender);

        let total_chunks_queued = chunks_queued.load(Ordering::SeqCst);
        info!(
            "📭 Input finished with {} total chunks queued.",
            total_chunks_queued
        );

        let _ = app.emit("transcription-queue-complete", serde_json::json!({
            "total_chunks": total_chunks_queued,
            "message": format!("{} chunks queued for processing - waiting for completion", total_chunks_queued)
        }));

        // Wait for all workers to complete
        for (worker_id, handle) in worker_handles.into_iter().enumerate() {
            if let Err(e) = handle.await {
                error!(
                    "❌ Worker {} aborted: {}",
                    worker_id,
                    if e.is_cancelled() { "cancelled" } else { "panic" }
                );
            } else {
                info!("✅ Worker {} completed successfully", worker_id);
            }
        }

        // Final verification
        let final_queued = chunks_queued.load(Ordering::SeqCst);
        let final_completed = chunks_completed.load(Ordering::SeqCst);

        if final_queued == final_completed {
            info!(
                "🎉 ALL {} chunks processed successfully - ZERO chunks lost!",
                final_completed
            );
        } else {
            error!(
                "❌ Chunk loss detected: {} queued, {} completed",
                final_queued, final_completed
            );
            let _ = app.emit(
                "transcript-chunk-loss-detected",
                serde_json::json!({
                    "chunks_queued": final_queued,
                    "chunks_completed": final_completed,
                    "chunks_lost": final_queued - final_completed,
                    "message": "Some transcript chunks may have been lost during shutdown"
                }),
            );
        }

        info!("✅ Transcription task completed");
    }
}

/// Maximum length of a VAD segment sent to transcription in one shot.
/// SenseVoice is offline (pseudo-streaming): text is committed only when a whole
/// VAD segment finishes, so very long segments (e.g. continuous news broadcast
/// with BGM, where silero can emit a single 60s+ segment) would surface as one
/// huge block of text and translation. Split anything longer at low-energy
/// points so results stream out incrementally.
const MAX_TRANSCRIPTION_SEGMENT_SAMPLES: usize = 15 * 16000; // 15s at 16kHz

/// Split an over-long VAD chunk into ≤15s sub-chunks at low-energy points.
/// Sub-chunks carry corrected timestamps so transcript/translation segments get
/// proper audio time ranges. Short chunks pass through unchanged (resampled to
/// 16kHz if needed, so the worker skips its own resampling).
fn split_long_chunk(chunk: AudioChunk) -> Vec<AudioChunk> {
    let data = if chunk.sample_rate != 16000 {
        crate::audio::audio_processing::resample_audio(&chunk.data, chunk.sample_rate, 16000)
    } else {
        chunk.data
    };

    if data.len() <= MAX_TRANSCRIPTION_SEGMENT_SAMPLES {
        return vec![AudioChunk {
            data,
            sample_rate: 16000,
            ..chunk
        }];
    }

    let duration_s = data.len() as f64 / 16000.0;
    let segment = crate::audio::vad::SpeechSegment {
        samples: data,
        start_timestamp_ms: chunk.timestamp * 1000.0,
        end_timestamp_ms: chunk.timestamp * 1000.0 + duration_s * 1000.0,
        confidence: 1.0,
    };
    let parts =
        crate::audio::common::split_segment_at_silence(&segment, MAX_TRANSCRIPTION_SEGMENT_SAMPLES);
    info!(
        "✂️ Split long VAD segment {:.1}s → {} parts",
        duration_s,
        parts.len()
    );

    parts
        .into_iter()
        .map(|part| AudioChunk {
            data: part.samples,
            sample_rate: 16000,
            timestamp: part.start_timestamp_ms / 1000.0,
            chunk_id: chunk.chunk_id,
            device_type: chunk.device_type.clone(),
        })
        .collect()
}

/// Transcribe audio chunk using the Sherpa-ONNX provider
async fn transcribe_chunk_with_provider<R: Runtime>(
    engine: &TranscriptionEngine,
    chunk: AudioChunk,
    app: &AppHandle<R>,
) -> std::result::Result<(String, Option<f32>, bool), TranscriptionError> {
    let transcription_data = if chunk.sample_rate != 16000 {
        crate::audio::audio_processing::resample_audio(&chunk.data, chunk.sample_rate, 16000)
    } else {
        chunk.data
    };

    let speech_samples = transcription_data;

    if speech_samples.is_empty() {
        warn!(
            "Audio chunk {} is empty, skipping transcription",
            chunk.chunk_id
        );
        return Err(TranscriptionError::AudioTooShort {
            samples: 0,
            minimum: 1600,
        });
    }

    let energy: f32 =
        speech_samples.iter().map(|&x| x * x).sum::<f32>() / speech_samples.len() as f32;
    info!(
        "Processing speech audio chunk {} with {} samples (energy: {:.6})",
        chunk.chunk_id,
        speech_samples.len(),
        energy
    );

    match engine {
        TranscriptionEngine::Provider(provider) => {
            let language = crate::get_language_preference_internal();

            let transcribe_started = std::time::Instant::now();
            match provider.transcribe(speech_samples, language).await {
                Ok(result) => {
                    let cleaned_text = result.text.trim().to_string();
                    if cleaned_text.is_empty() {
                        return Ok((String::new(), result.confidence, result.is_partial));
                    }

                    info!(
                        "{} transcription complete for chunk {}: {}",
                        provider.provider_name(),
                        chunk.chunk_id,
                        transcript_summary_for_log(
                            &cleaned_text,
                            &format!(
                                "elapsed_ms={}",
                                transcribe_started.elapsed().as_millis()
                            ),
                        )
                    );

                    Ok((cleaned_text, result.confidence, result.is_partial))
                }
                Err(e) => {
                    error!(
                        "Transcription failed for chunk {}: category={} remote_status={:?}",
                        chunk.chunk_id,
                        e.error_category(),
                        e.remote_status()
                    );
                    let _ = app.emit(
                        "transcription-error",
                        &serde_json::json!({
                            "error": e.to_string(),
                            "userMessage": format!("Transcription failed: {}", e),
                            "actionable": false
                        }),
                    );
                    Err(e)
                }
            }
        }
    }
}

/// A content-free summary of a transcription result, used by log sites.
///
/// Logs and diagnostic attachments are uploaded with user feedback; transcript
/// text (and excerpts of it) must never appear there. Keep only counts and the
/// caller-supplied metadata (model, confidence, elapsed, ...).
fn transcript_summary_for_log(transcript: &str, metadata: &str) -> String {
    let chars = transcript.chars().count();
    let lines = transcript.lines().count().max(1);
    if metadata.is_empty() {
        format!("{} chars, {} lines", chars, lines)
    } else {
        format!("{} chars, {} lines ({})", chars, lines, metadata)
    }
}

/// Format current timestamp (wall-clock time)
fn format_current_timestamp() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();

    let hours = (now.as_secs() / 3600) % 24;
    let minutes = (now.as_secs() / 60) % 60;
    let seconds = now.as_secs() % 60;

    format!("{:02}:{:02}:{:02}", hours, minutes, seconds)
}

#[cfg(test)]
mod tests {
    use super::transcript_summary_for_log;

    #[test]
    fn transcript_log_summary_keeps_metadata_and_omits_text() {
        let marker = "SYNTHETIC_MEETING_MARKER_worker_7e21";
        let transcript = format!("{} first line\n{} second line", marker, marker);
        let out = transcript_summary_for_log(
            &transcript,
            "model=sense-voice, confidence=Some(0.9), partial=false, elapsed_ms=12",
        );
        assert!(!out.contains(marker), "transcript leaked into log summary: {out}");
        assert!(!out.contains("first line") && !out.contains("second line"));
        assert!(out.contains("model=sense-voice"));
        assert!(out.contains("confidence=Some(0.9)"));
        assert!(out.contains("partial=false"));
        assert!(out.contains("elapsed_ms=12"));
        assert!(out.contains(&format!("{} chars", transcript.chars().count())));
        assert!(out.contains("2 lines"));
    }
}
