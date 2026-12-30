// Merge recordings module - combine >=2 recordings into one new recording.
// Audio files are concatenated with FFmpeg; transcript segments are copied
// with their timestamps shifted by each preceding recording's audio duration,
// so the merged recording behaves like a normal one (incl. offline
// re-transcription via the meeting folder's audio.mp4 + metadata.json).

use anyhow::{anyhow, Result};
use log::{info, warn};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::{AppHandle, Runtime};
use uuid::Uuid;

use super::audio_processing::create_meeting_folder;
use super::decoder::probe_audio_duration;
use super::ffmpeg::find_existing_ffmpeg_async as ffmpeg_for_merge_async;
#[cfg(test)]
use super::ffmpeg::find_existing_ffmpeg as ffmpeg_for_merge;
use super::recording_archive::ArchiveClaimToken;
use super::recording_preferences::resolved_recordings_folder;
use super::retranscription::{find_audio_file, is_retranscription_in_progress};
use crate::database::models::Recording;
use crate::database::repositories::recording::{RecordingWithSegments, RecordingsRepository};
use crate::state::AppState;
use crate::win_short_path::{to_short_path, to_short_path_string};

/// Global flag to track if a merge is in progress (mutually exclusive with
/// retranscription; retranscription.rs checks `is_merge_in_progress`).
static MERGE_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

struct MergeGuard;

impl MergeGuard {
    fn acquire() -> Result<Self, String> {
        if MERGE_IN_PROGRESS
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err("A merge operation is already in progress".to_string());
        }
        Ok(MergeGuard)
    }
}

impl Drop for MergeGuard {
    fn drop(&mut self) {
        MERGE_IN_PROGRESS.store(false, Ordering::SeqCst);
    }
}

pub fn is_merge_in_progress() -> bool {
    MERGE_IN_PROGRESS.load(Ordering::SeqCst)
}

/// Default marker template (Chinese) used when the frontend does not pass one.
/// Placeholders: {n} = part index (2-based), {title} = source recording title,
/// {time} = source recording's original local start time.
const DEFAULT_MARKER_TEMPLATE: &str = "—— 第 {n} 段会议「{title}」，原开始时间 {time} ——";

/// A source recording prepared for merging.
struct MergeSource {
    recording: Recording,
    segments: Vec<crate::database::models::TranscriptSegment>,
    audio_path: PathBuf,
    /// Audio duration in milliseconds (probed / metadata fallback).
    duration_ms: i64,
}

/// Compute cumulative start offsets (ms) for each part plus the total duration.
fn compute_offsets_ms(durations_ms: &[i64]) -> (Vec<i64>, i64) {
    let mut offsets = Vec::with_capacity(durations_ms.len());
    let mut total: i64 = 0;
    for d in durations_ms {
        offsets.push(total);
        total += d;
    }
    (offsets, total)
}

/// Render a junction marker text from a template with {n}/{title}/{time}
/// placeholders.
fn render_marker_text(template: &str, n: usize, title: &str, time: &str) -> String {
    template
        .replace("{n}", &n.to_string())
        .replace("{title}", title)
        .replace("{time}", time)
}

/// Determine a recording's audio duration in ms: probe the file, then fall
/// back to metadata.json's duration_seconds, then the DB duration_ms.
fn resolve_duration_ms(
    source_folder: &Path,
    audio_path: &Path,
    recording: &Recording,
) -> Result<i64> {
    if let Ok(d) = probe_audio_duration(audio_path) {
        if d > 0.0 {
            return Ok((d * 1000.0).round() as i64);
        }
    }
    // metadata.json fallback
    let meta_path = source_folder.join("metadata.json");
    if let Ok(content) = std::fs::read_to_string(&meta_path) {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) {
            if let Some(d) = json.get("duration_seconds").and_then(|v| v.as_f64()) {
                if d > 0.0 {
                    return Ok((d * 1000.0).round() as i64);
                }
            }
        }
    }
    if let Some(d) = recording.duration_ms {
        if d > 0 {
            return Ok(d);
        }
    }
    Err(anyhow!("无法确定工程「{}」的音频时长", recording.title))
}

/// Concatenate audio files with bounded FFmpeg, validation, and atomic commit.
async fn concat_audio_files(
    inputs: &[PathBuf],
    output: &Path,
    expected_seconds: f64,
) -> Result<()> {
    let ffmpeg = ffmpeg_for_merge_async()
        .await
        .ok_or_else(|| anyhow!("FFmpeg not found locally; merge was not started"))?;
    let ffmpeg_path = ffmpeg.path.clone();
    let operation_timeout = super::encode::finalize_timeout_for_duration(expected_seconds);
    info!(
        "History merge timeout: duration={:.3}s budget={:.1}s",
        expected_seconds,
        operation_timeout.as_secs_f64()
    );
    let list_file = output
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!(".merge_concat_{}.txt", Uuid::new_v4()));
    let mut list_content = String::new();
    for input in inputs {
        let canonical = input.canonicalize()?;
        let short = to_short_path_string(&canonical);
        list_content.push_str(&format!("file '{}'\n", short.replace('\'', "'\\''")));
    }
    tokio::fs::write(&list_file, &list_content).await?;
    let temp_output = super::encode::temporary_audio_path(output)?;
    let output_arg = match (temp_output.parent(), temp_output.file_name()) {
        (Some(parent), Some(name)) => to_short_path(parent).join(name),
        _ => temp_output.clone(),
    }
    .to_string_lossy()
    .to_string();
    let list_arg = to_short_path_string(&list_file);

    let run = |codec_args: &[&'static str]| {
        let list_arg = list_arg.clone();
        let output_arg = output_arg.clone();
        let ffmpeg_path = ffmpeg_path.clone();
        let codec_args = codec_args
            .iter()
            .map(|value| value.to_string())
            .collect::<Vec<_>>();
        async move {
            let mut args = vec![
                "-nostdin".to_string(),
                "-v".to_string(),
                "error".to_string(),
                "-xerror".to_string(),
                "-f".to_string(),
                "concat".to_string(),
                "-safe".to_string(),
                "0".to_string(),
                "-i".to_string(),
                list_arg,
            ];
            args.extend(codec_args);
            args.push("-y".to_string());
            args.push(output_arg);
            let args = args
                .into_iter()
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>();
            super::encode::run_ffmpeg_bounded(
                &ffmpeg_path,
                &args,
                None,
                operation_timeout,
                "history recording merge",
            )
            .await
        }
    };

    let copy_result = run(&["-c", "copy"]).await;
    if let Err(e) = &copy_result {
        warn!("History merge stream-copy failed; retrying with AAC: {}", e);
        let _ = std::fs::remove_file(&temp_output);
    }
    if copy_result.is_err() {
        let mut aac_args: Vec<&'static str> = ffmpeg.aac_codec_args().to_vec();
        aac_args.extend(["-b:a", "128k", "-ar", "48000", "-ac", "1"]);
        run(&aac_args)
            .await
            .map_err(|e| anyhow!("FFmpeg concat re-encode failed: {e}"))?;
    }
    let validation = async {
        super::encode::validate_audio_file_with(
            &ffmpeg_path,
            &temp_output,
            Some(expected_seconds),
            operation_timeout,
        )
        .await?;
        super::encode::atomic_replace_file(&temp_output, output)?;
        Result::<()>::Ok(())
    }
    .await;
    let _ = std::fs::remove_file(&temp_output);
    let _ = std::fs::remove_file(&list_file);
    validation?;
    Ok(())
}

/// Write metadata.json for the merged meeting folder.
fn write_merge_metadata(
    folder: &Path,
    meeting_id: &str,
    meeting_name: &str,
    created_at: &str,
    duration_seconds: f64,
    merged_from: &[String],
) -> Result<()> {
    let metadata_path = folder.join("metadata.json");
    let temp_path = folder.join(".metadata.json.tmp");
    let now = chrono::Utc::now().to_rfc3339();

    let json = serde_json::json!({
        "version": "1.0",
        "meeting_id": meeting_id,
        "meeting_name": meeting_name,
        "created_at": created_at,
        "completed_at": now,
        "duration_seconds": duration_seconds,
        "devices": { "microphone": null, "system_audio": null },
        "audio_file": "audio.mp4",
        "transcript_file": "transcripts.json",
        "sample_rate": 48000,
        "status": "completed",
        "source": "merged",
        "merged_from": merged_from,
    });

    std::fs::write(&temp_path, serde_json::to_string_pretty(&json)?)?;
    std::fs::rename(&temp_path, &metadata_path)?;
    Ok(())
}

/// Write transcripts_offline.json for the merged offline segments (same shape
/// as retranscription.rs's offline file).
fn write_merged_offline_transcripts_json(
    folder: &Path,
    segments: &[crate::api::TranscriptSegment],
) -> Result<()> {
    let transcript_path = folder.join("transcripts_offline.json");
    let temp_path = folder.join(".transcripts_offline.json.tmp");

    let json = serde_json::json!({
        "version": "1.0",
        "source": "offline_asr",
        "last_updated": chrono::Utc::now().to_rfc3339(),
        "total_segments": segments.len(),
        "segments": segments.iter().enumerate().map(|(i, s)| {
            serde_json::json!({
                "id": s.id,
                "text": s.text,
                "timestamp": s.timestamp,
                "audio_start_time": s.audio_start_time,
                "audio_end_time": s.audio_end_time,
                "duration": s.duration,
                "sequence_id": i
            })
        }).collect::<Vec<_>>()
    });

    std::fs::write(&temp_path, serde_json::to_string_pretty(&json)?)?;
    std::fs::rename(&temp_path, &transcript_path)?;
    Ok(())
}

/// Thin Tauri wrapper: concurrency guards + user-configured recordings folder.
/// All real work lives in `merge_recordings_core` (unit-testable).
#[tauri::command]
pub async fn api_merge_recordings<R: Runtime>(
    app: AppHandle<R>,
    state: tauri::State<'_, AppState>,
    recording_ids: Vec<String>,
    title: Option<String>,
    delete_sources: bool,
    marker_template: Option<String>,
) -> Result<serde_json::Value, String> {
    info!(
        "api_merge_recordings called: {} recordings, delete_sources={}",
        recording_ids.len(),
        delete_sources
    );

    if is_retranscription_in_progress() {
        return Err(
            "A re-transcription is in progress. Please wait for it to finish before merging."
                .to_string(),
        );
    }
    let _guard = MergeGuard::acquire()?;

    // P1-3: atomically claim every source for archiving BEFORE any merge work,
    // under the same queue lock used by enqueue/confirm/retry.  The guard is
    // held through the merged output commit and the source archive/DB delete.
    let source_claim = if delete_sources {
        Some(
            crate::audio::retranscription_queue::try_claim_recordings_for_archive(&recording_ids)
                .map_err(|e| format!("录音正在转写队列中使用，无法合并并删除源工程：{}", e))?,
        )
    } else {
        None
    };

    // 合并产物建在用户配置的录音目录下（与实时录音/导入一致），
    // 此前硬编码默认目录导致设置不生效。
    let base_folder = resolved_recordings_folder(&app).await;
    merge_recordings_core(
        state.db_manager.pool(),
        &base_folder,
        &recording_ids,
        title,
        delete_sources,
        marker_template.as_deref(),
        source_claim
            .as_ref()
            .map(|claim| claim as &dyn ArchiveClaimToken),
    )
    .await
}

/// Core merge logic, independent of the Tauri runtime: takes a DB pool and
/// the recordings base folder explicitly so integration tests can point both
/// at a tempdir.
pub(crate) async fn merge_recordings_core(
    pool: &sqlx::SqlitePool,
    base_folder: &Path,
    recording_ids: &[String],
    title: Option<String>,
    delete_sources: bool,
    marker_template: Option<&str>,
    source_claim: Option<&dyn ArchiveClaimToken>,
) -> Result<serde_json::Value, String> {
    merge_recordings_core_with_hook(
        pool,
        base_folder,
        recording_ids,
        title,
        delete_sources,
        marker_template,
        source_claim,
        None,
    )
    .await
}

/// Same as [`merge_recordings_core`] with an optional callback that runs after
/// the merged audio has been verified and immediately before the merged JSON
/// files are written.  Production always passes `None`; tests use it to inject
/// a real file-write failure through the production flow.
async fn merge_recordings_core_with_hook(
    pool: &sqlx::SqlitePool,
    base_folder: &Path,
    recording_ids: &[String],
    title: Option<String>,
    delete_sources: bool,
    marker_template: Option<&str>,
    source_claim: Option<&dyn ArchiveClaimToken>,
    before_files: Option<&(dyn Fn(&Path) + Send + Sync)>,
) -> Result<serde_json::Value, String> {
    if recording_ids.len() < 2 {
        return Err("At least two recordings are required to merge".to_string());
    }

    // 1. Load + validate all sources, then sort by created_at ascending.
    let mut sources: Vec<MergeSource> = Vec::with_capacity(recording_ids.len());
    for id in recording_ids {
        let RecordingWithSegments {
            recording,
            segments,
        } = RecordingsRepository::get_recording(pool, id)
            .await
            .map_err(|e| format!("Failed to load recording {}: {}", id, e))?
            .ok_or_else(|| format!("Recording not found: {}", id))?;

        let folder = recording
            .folder_path
            .clone()
            .filter(|f| !f.trim().is_empty())
            .ok_or_else(|| format!("工程「{}」没有关联的会议文件夹，无法合并", recording.title))?;
        let folder_path = PathBuf::from(&folder);
        let audio_path = find_audio_file(&folder_path).map_err(|_| {
            format!(
                "工程「{}」的文件夹中找不到音频文件，无法合并",
                recording.title
            )
        })?;

        sources.push(MergeSource {
            duration_ms: 0, // filled after sorting
            recording,
            segments,
            audio_path,
        });
    }

    // P1-3: the externally acquired archive claim must cover every source
    // before any merge work starts.  This replaces the old snapshot check.
    if delete_sources {
        let Some(claim) = source_claim else {
            return Err("缺少归档占用声明，无法合并并删除源工程".to_string());
        };
        for source in &sources {
            if !claim.covers(&source.recording.id) {
                return Err(format!(
                    "录音「{}」不在归档占用声明内，无法合并并删除源工程。请等待转写结束或取消后重试。",
                    source.recording.title
                ));
            }
        }
    }
    sources.sort_by(|a, b| a.recording.created_at.0.cmp(&b.recording.created_at.0));

    // Resolve durations in sorted order, then build the cumulative offsets.
    for source in sources.iter_mut() {
        let folder = PathBuf::from(source.recording.folder_path.as_deref().unwrap_or_default());
        source.duration_ms = resolve_duration_ms(&folder, &source.audio_path, &source.recording)
            .map_err(|e| e.to_string())?;
    }
    let durations: Vec<i64> = sources.iter().map(|s| s.duration_ms).collect();
    let (offsets_ms, total_ms) = compute_offsets_ms(&durations);

    let first = &sources[0].recording;
    let merged_title = title
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| format!("合并：{} 等{}段", first.title, sources.len()));
    let merged_id = format!("recording-{}", Uuid::new_v4());

    // 2. Create the new meeting folder（文件夹名固定 Rec_ 前缀，语言无关）
    let meeting_folder = create_meeting_folder(
        &base_folder.to_path_buf(),
        super::audio_processing::MEETING_FOLDER_PREFIX,
        false,
    )
    .map_err(|e| format!("Failed to create merged meeting folder: {}", e))?;
    let merged_audio_path = meeting_folder.join("audio.mp4");

    // From here on, clean up the folder on failure.
    let merge_result = run_merge(
        pool,
        base_folder,
        &sources,
        &offsets_ms,
        total_ms,
        &merged_id,
        &merged_title,
        &meeting_folder,
        &merged_audio_path,
        marker_template.unwrap_or(DEFAULT_MARKER_TEMPLATE),
        delete_sources,
        before_files,
        source_claim,
    )
    .await;

    if let Err(e) = &merge_result {
        warn!("Merge failed, cleaning up folder: {}", e);
        // This is the freshly-created, uncommitted merged folder only.
        // Source folders are never recursively deleted (P1-2).
        if let Err(cleanup_error) =
            crate::audio::recording_archive::discard_uncommitted_meeting_folder(
                base_folder,
                &meeting_folder,
            )
        {
            warn!(
                "Failed to clean up uncommitted merge folder {}: {}",
                meeting_folder.display(),
                cleanup_error
            );
        }
    }

    merge_result
}

#[allow(clippy::too_many_arguments)]
async fn run_merge(
    pool: &sqlx::SqlitePool,
    base_folder: &Path,
    sources: &[MergeSource],
    offsets_ms: &[i64],
    total_ms: i64,
    merged_id: &str,
    merged_title: &str,
    meeting_folder: &Path,
    merged_audio_path: &Path,
    marker_template: &str,
    delete_sources: bool,
    before_files: Option<&(dyn Fn(&Path) + Send + Sync)>,
    source_claim: Option<&dyn ArchiveClaimToken>,
) -> Result<serde_json::Value, String> {
    // 3. Concatenate audio with a bounded child lifecycle and validated atomic output.
    let inputs: Vec<PathBuf> = sources.iter().map(|s| s.audio_path.clone()).collect();
    concat_audio_files(&inputs, merged_audio_path, total_ms as f64 / 1000.0)
        .await
        .map_err(|e| format!("音频拼接失败：{}", e))?;
    info!(
        "Merged {} audio files → {}",
        sources.len(),
        merged_audio_path.display()
    );

    // 4. New recording row + copied segments in one transaction.
    let first = &sources[0].recording;
    let now = chrono::Utc::now();

    let mut conn = pool
        .acquire()
        .await
        .map_err(|e| format!("DB error: {}", e))?;
    let mut tx = sqlx::Connection::begin(&mut *conn)
        .await
        .map_err(|e| format!("Failed to start transaction: {}", e))?;

    sqlx::query(
        "INSERT INTO recordings
         (id, title, created_at, updated_at, duration_ms, audio_path, folder_path, source, asr_engine, language, status)
         VALUES (?, ?, ?, ?, ?, ?, ?, 'realtime', ?, ?, 'completed')",
    )
    .bind(merged_id)
    .bind(merged_title)
    .bind(first.created_at.0)
    .bind(now)
    .bind(total_ms)
    .bind(merged_audio_path.to_string_lossy().to_string())
    .bind(meeting_folder.to_string_lossy().to_string())
    .bind(&first.asr_engine)
    .bind(&first.language)
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("Failed to create merged recording: {}", e))?;

    // 5. Copy segments with shifted timestamps. Realtime group (source !=
    //    'offline_asr') gets junction marker segments; the offline group is
    //    copied verbatim (re-transcription regenerates it anyway).
    let mut realtime_json_segments: Vec<crate::api::TranscriptSegment> = Vec::new();
    let mut offline_json_segments: Vec<crate::api::TranscriptSegment> = Vec::new();

    for (idx, source) in sources.iter().enumerate() {
        let offset = offsets_ms[idx];

        let realtime: Vec<_> = source
            .segments
            .iter()
            .filter(|s| s.source.as_deref() != Some("offline_asr"))
            .collect();
        let offline: Vec<_> = source
            .segments
            .iter()
            .filter(|s| s.source.as_deref() == Some("offline_asr"))
            .collect();

        // Junction marker in the realtime group (from the 2nd recording on).
        if idx > 0 {
            let local_time = source
                .recording
                .created_at
                .0
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string();
            let marker_text = render_marker_text(
                marker_template,
                idx + 1,
                &source.recording.title,
                &local_time,
            );
            let marker_source = realtime
                .first()
                .and_then(|s| s.source.clone())
                .unwrap_or_else(|| "realtime".to_string());
            let marker_id = format!("segment-{}", Uuid::new_v4());
            sqlx::query(
                "INSERT INTO transcript_segments (id, recording_id, text, start_ms, end_ms, speaker, source, translation, created_at)
                 VALUES (?, ?, ?, ?, ?, NULL, ?, '', ?)",
            )
            .bind(&marker_id)
            .bind(merged_id)
            .bind(&marker_text)
            .bind(offset)
            .bind(offset)
            .bind(&marker_source)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("Failed to insert marker segment: {}", e))?;

            realtime_json_segments.push(crate::api::TranscriptSegment {
                id: marker_id,
                text: marker_text,
                timestamp: Some(now.to_rfc3339()),
                display_time: None,
                audio_start_time: Some(offset as f64 / 1000.0),
                audio_end_time: Some(offset as f64 / 1000.0),
                duration: Some(0.0),
                speaker: None,
                translation: None,
            });
        }

        for seg in &realtime {
            let new_id = format!("segment-{}", Uuid::new_v4());
            let new_start = seg.start_ms + offset;
            let new_end = seg.end_ms.map(|e| e + offset);
            sqlx::query(
                "INSERT INTO transcript_segments (id, recording_id, text, start_ms, end_ms, speaker, source, translation, created_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&new_id)
            .bind(merged_id)
            .bind(&seg.text)
            .bind(new_start)
            .bind(new_end)
            .bind(&seg.speaker)
            .bind(&seg.source)
            .bind(&seg.translation)
            .bind(seg.created_at.0)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("Failed to copy transcript segment: {}", e))?;

            let start_s = new_start as f64 / 1000.0;
            let end_s = new_end.map(|e| e as f64 / 1000.0);
            realtime_json_segments.push(crate::api::TranscriptSegment {
                id: new_id,
                text: seg.text.clone(),
                timestamp: Some(seg.created_at.0.to_rfc3339()),
                display_time: None,
                audio_start_time: Some(start_s),
                audio_end_time: end_s,
                duration: end_s.map(|e| e - start_s),
                speaker: seg.speaker.clone(),
                translation: Some(seg.translation.clone()).filter(|t| !t.is_empty()),
            });
        }

        for seg in &offline {
            let new_id = format!("segment-{}", Uuid::new_v4());
            let new_start = seg.start_ms + offset;
            let new_end = seg.end_ms.map(|e| e + offset);
            sqlx::query(
                "INSERT INTO transcript_segments (id, recording_id, text, start_ms, end_ms, speaker, source, translation, created_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&new_id)
            .bind(merged_id)
            .bind(&seg.text)
            .bind(new_start)
            .bind(new_end)
            .bind(&seg.speaker)
            .bind(&seg.source)
            .bind(&seg.translation)
            .bind(seg.created_at.0)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("Failed to copy offline transcript segment: {}", e))?;

            let start_s = new_start as f64 / 1000.0;
            let end_s = new_end.map(|e| e as f64 / 1000.0);
            offline_json_segments.push(crate::api::TranscriptSegment {
                id: new_id,
                text: seg.text.clone(),
                timestamp: Some(seg.created_at.0.to_rfc3339()),
                display_time: None,
                audio_start_time: Some(start_s),
                audio_end_time: end_s,
                duration: end_s.map(|e| e - start_s),
                speaker: seg.speaker.clone(),
                translation: Some(seg.translation.clone()).filter(|t| !t.is_empty()),
            });
        }
    }

    let merged_from: Vec<String> = sources.iter().map(|s| s.recording.id.clone()).collect();

    // 6. Verify the yet-uncommitted DB transaction before trusting it.
    let stored_row: Option<(String, Option<String>, Option<String>, Option<i64>)> = sqlx::query_as(
        "SELECT title, folder_path, audio_path, duration_ms FROM recordings WHERE id = ?",
    )
    .bind(merged_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| format!("Failed to verify merged recording row: {}", e))?;
    let Some((stored_title, stored_folder, stored_audio, stored_duration)) = stored_row else {
        return Err("Merged recording row missing inside its own transaction".to_string());
    };
    if stored_title != merged_title
        || stored_folder.as_deref() != Some(meeting_folder.to_string_lossy().as_ref())
        || stored_audio.as_deref() != Some(merged_audio_path.to_string_lossy().as_ref())
        || stored_duration != Some(total_ms)
    {
        return Err("Merged recording row verification failed".to_string());
    }
    let stored_realtime_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM transcript_segments
         WHERE recording_id = ? AND COALESCE(source, '') != 'offline_asr'",
    )
    .bind(merged_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| format!("Failed to verify merged realtime segments: {}", e))?;
    let stored_offline_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM transcript_segments
         WHERE recording_id = ? AND source = 'offline_asr'",
    )
    .bind(merged_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| format!("Failed to verify merged offline segments: {}", e))?;
    if stored_realtime_count as usize != realtime_json_segments.len()
        || stored_offline_count as usize != offline_json_segments.len()
    {
        return Err(format!(
            "Merged segment verification failed: realtime {} (expected {}), offline {} (expected {})",
            stored_realtime_count,
            realtime_json_segments.len(),
            stored_offline_count,
            offline_json_segments.len()
        ));
    }

    // 7. Write transcripts.json / transcripts_offline.json / metadata.json and
    //    verify them BEFORE committing the DB row.  A partial JSON write used
    //    to be only a warning and the sources were deleted anyway (P1-2).
    if let Some(hook) = before_files {
        hook(meeting_folder);
    }
    super::common::write_transcripts_json(meeting_folder, &realtime_json_segments)
        .map_err(|e| format!("写入合并转写 transcripts.json 失败：{}", e))?;
    if !offline_json_segments.is_empty() {
        write_merged_offline_transcripts_json(meeting_folder, &offline_json_segments)
            .map_err(|e| format!("写入合并离线转写 transcripts_offline.json 失败：{}", e))?;
    }
    write_merge_metadata(
        meeting_folder,
        merged_id,
        merged_title,
        &first.created_at.0.to_rfc3339(),
        total_ms as f64 / 1000.0,
        &merged_from,
    )
    .map_err(|e| format!("写入合并 metadata.json 失败：{}", e))?;

    verify_merged_files(
        meeting_folder,
        merged_audio_path,
        merged_id,
        merged_title,
        total_ms,
        &merged_from,
        realtime_json_segments.len(),
        offline_json_segments.len(),
    )?;

    tx.commit()
        .await
        .map_err(|e| format!("Failed to commit merge transaction: {}", e))?;

    // Release the pooled connection before the source-archive phase below —
    // otherwise a pool with max_connections=1 (e.g. in tests) deadlocks.
    // (commit() consumed `tx`, ending its borrow of `conn`.)
    drop(conn);

    // 8. ONLY after merged audio + DB + files are verified and committed, move
    //    the source projects into the safe archive.  The old code called
    //    remove_dir_all on each source folder and warned-only on failures.
    let mut source_archive_warning: Option<String> = None;
    if delete_sources {
        let meeting_canon = meeting_folder
            .canonicalize()
            .unwrap_or_else(|_| meeting_folder.to_path_buf());
        let source_overlaps_merged = sources.iter().any(|source| {
            source
                .recording
                .folder_path
                .as_deref()
                .map(PathBuf::from)
                .map(|folder| {
                    let folder_canon = folder
                        .canonicalize()
                        .unwrap_or_else(|_| folder.to_path_buf());
                    folder_canon == meeting_canon || meeting_canon.starts_with(&folder_canon)
                })
                .unwrap_or(false)
        });
        if source_overlaps_merged {
            let warning = "源工程路径与合并结果重叠，已保留全部源工程，未执行归档".to_string();
            warn!("{}", warning);
            source_archive_warning = Some(warning);
        } else {
            let source_ids: Vec<String> = sources.iter().map(|s| s.recording.id.clone()).collect();
            if let Some(claim) = source_claim {
                match crate::audio::recording_archive::archive_and_delete_recordings_with_operation(
                    pool,
                    base_folder,
                    &source_ids,
                    &crate::audio::recording_archive::RealArchiveFs,
                    claim,
                    "merge_delete_sources",
                )
                .await
                {
                    Ok(outcome) => {
                        info!(
                            "Merge archived {} source recording(s): {:?}",
                            outcome.archived.len(),
                            outcome
                                .archived
                                .iter()
                                .map(|entry| entry.archived.as_str())
                                .collect::<Vec<_>>()
                        );
                    }
                    Err(e) => {
                        // The merged recording is already committed and valid.
                        // The shared helper rolled the source renames back (or
                        // kept the fsync'd crash journal for startup replay),
                        // so the source projects are preserved.  Keep the
                        // merged result and surface the structured warning
                        // instead of throwing it away.
                        warn!(
                            "Merged recording {} committed, but archiving its sources failed: {}",
                            merged_id, e
                        );
                        source_archive_warning = Some(e);
                    }
                }
            } else {
                let warning = "缺少归档占用声明，已保留全部源工程，未执行归档".to_string();
                warn!("{}", warning);
                source_archive_warning = Some(warning);
            }
        }
    }

    info!(
        "Merge complete: {} sources → {} ({}ms total)",
        sources.len(),
        merged_id,
        total_ms
    );

    // 9. Return the new recording (same shape as api_get_recording's metadata).
    let mut result = serde_json::json!({
        "id": merged_id,
        "title": merged_title,
        "created_at": first.created_at.0.to_rfc3339(),
        "updated_at": now.to_rfc3339(),
        "duration_ms": total_ms,
        "audio_path": merged_audio_path.to_string_lossy(),
        "folder_path": meeting_folder.to_string_lossy(),
        "source": "realtime",
        "asr_engine": first.asr_engine,
        "language": first.language,
        "status": "completed",
    });
    if let Some(warning) = source_archive_warning {
        // Stable structured fields for the frontend (which also consumes the
        // human-readable string).  The merge itself is committed and usable;
        // every source that could not be archived stays in place.
        let failed_ids: Vec<String> = sources.iter().map(|s| s.recording.id.clone()).collect();
        let failed_titles: Vec<String> =
            sources.iter().map(|s| s.recording.title.clone()).collect();
        let source_summary = sources
            .iter()
            .map(|s| format!("{}（{}）", s.recording.title, s.recording.id))
            .collect::<Vec<_>>()
            .join("、");
        let detailed_warning = format!(
            "合并已完成，但原工程归档失败，源工程仍保留：{}。{}",
            source_summary, warning
        );
        result["source_archive_warning"] = serde_json::Value::String(detailed_warning);
        result["source_archive_failed_ids"] = serde_json::json!(failed_ids);
        result["source_archive_failed_titles"] = serde_json::json!(failed_titles);
        result["source_archive_failed"] = serde_json::json!(sources
            .iter()
            .map(|s| serde_json::json!({
                "id": s.recording.id,
                "title": s.recording.title,
                "folder_path": s.recording.folder_path,
            }))
            .collect::<Vec<_>>());
    }
    Ok(result)
}

fn read_merged_json(path: &Path, label: &str) -> Result<serde_json::Value, String> {
    let raw =
        std::fs::read_to_string(path).map_err(|e| format!("读取合并文件 {} 失败：{}", label, e))?;
    serde_json::from_str(&raw).map_err(|e| format!("合并文件 {} 不是合法 JSON：{}", label, e))
}

/// Re-read and validate the merged files that will be the only durable copy of
/// the source content after archival.  Called before the DB transaction commit.
fn verify_merged_files(
    meeting_folder: &Path,
    merged_audio_path: &Path,
    merged_id: &str,
    merged_title: &str,
    total_ms: i64,
    merged_from: &[String],
    realtime_segment_count: usize,
    offline_segment_count: usize,
) -> Result<(), String> {
    let audio_meta =
        std::fs::metadata(merged_audio_path).map_err(|e| format!("合并音频文件不可用：{}", e))?;
    if !audio_meta.is_file() || audio_meta.len() == 0 {
        return Err(format!(
            "合并音频文件为空或不是普通文件：{}",
            merged_audio_path.display()
        ));
    }
    let expected_seconds = total_ms as f64 / 1000.0;
    let measured = probe_audio_duration(merged_audio_path)
        .map_err(|e| format!("无法再次校验合并音频时长：{}", e))?;
    let tolerance = (expected_seconds * 0.03).max(1.5);
    if !measured.is_finite() || measured <= 0.0 || (measured - expected_seconds).abs() > tolerance {
        return Err(format!(
            "合并音频时长校验失败：期望 {:.2}s，实际 {:.2}s",
            expected_seconds, measured
        ));
    }

    let transcripts =
        read_merged_json(&meeting_folder.join("transcripts.json"), "transcripts.json")?;
    if transcripts.get("total_segments").and_then(|v| v.as_u64())
        != Some(realtime_segment_count as u64)
        || transcripts
            .get("segments")
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            != Some(realtime_segment_count)
    {
        return Err("合并 transcripts.json 段落数校验失败".to_string());
    }

    if offline_segment_count > 0 {
        let offline = read_merged_json(
            &meeting_folder.join("transcripts_offline.json"),
            "transcripts_offline.json",
        )?;
        if offline.get("total_segments").and_then(|v| v.as_u64())
            != Some(offline_segment_count as u64)
            || offline
                .get("segments")
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                != Some(offline_segment_count)
        {
            return Err("合并 transcripts_offline.json 段落数校验失败".to_string());
        }
    }

    let metadata = read_merged_json(&meeting_folder.join("metadata.json"), "metadata.json")?;
    let metadata_matches = metadata.get("meeting_id").and_then(|v| v.as_str()) == Some(merged_id)
        && metadata.get("meeting_name").and_then(|v| v.as_str()) == Some(merged_title)
        && metadata.get("audio_file").and_then(|v| v.as_str()) == Some("audio.mp4")
        && metadata.get("transcript_file").and_then(|v| v.as_str()) == Some("transcripts.json")
        && metadata.get("status").and_then(|v| v.as_str()) == Some("completed")
        && metadata.get("source").and_then(|v| v.as_str()) == Some("merged");
    if !metadata_matches {
        return Err("合并 metadata.json 字段校验失败".to_string());
    }
    let duration = metadata
        .get("duration_seconds")
        .and_then(|v| v.as_f64())
        .ok_or_else(|| "合并 metadata.json 缺少时长".to_string())?;
    if !duration.is_finite() || (duration - expected_seconds).abs() > 0.001 {
        return Err(format!(
            "合并 metadata.json 时长校验失败：期望 {:.3}s，实际 {:.3}s",
            expected_seconds, duration
        ));
    }
    let stored_from: Vec<&str> = metadata
        .get("merged_from")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    let expected_from: Vec<&str> = merged_from.iter().map(|s| s.as_str()).collect();
    if stored_from != expected_from {
        return Err("合并 metadata.json 的 merged_from 校验失败".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};

    struct AllowAllClaim;

    impl ArchiveClaimToken for AllowAllClaim {
        fn covers(&self, _recording_id: &str) -> bool {
            true
        }
    }

    // ── pure helpers ────────────────────────────────────────────────────────

    #[test]
    fn compute_offsets_accumulates_durations() {
        let (offsets, total) = compute_offsets_ms(&[1000, 2000, 500]);
        assert_eq!(offsets, vec![0, 1000, 3000]);
        assert_eq!(total, 3500);
    }

    #[test]
    fn compute_offsets_empty() {
        let (offsets, total) = compute_offsets_ms(&[]);
        assert!(offsets.is_empty());
        assert_eq!(total, 0);
    }

    #[test]
    fn render_marker_replaces_all_placeholders() {
        let text = render_marker_text(
            "—— 第 {n} 段会议「{title}」，原开始时间 {time} ——",
            2,
            "晨会",
            "2026-01-01 10:00",
        );
        assert_eq!(
            text,
            "—— 第 2 段会议「晨会」，原开始时间 2026-01-01 10:00 ——"
        );
    }

    #[test]
    fn render_marker_without_placeholders_is_unchanged() {
        assert_eq!(render_marker_text("plain", 3, "t", "x"), "plain");
    }

    // ── integration helpers ─────────────────────────────────────────────────

    /// ffmpeg is required to synthesize test audio; tests skip (pass) without it.
    fn ffmpeg_or_skip() -> Option<PathBuf> {
        let path = ffmpeg_for_merge().map(|resolved| resolved.path);
        if path.is_none() {
            eprintln!("ffmpeg not found, skipping merge integration test");
        }
        path
    }

    /// Create an isolated SQLite pool (tempdir file) with migrations applied.
    async fn test_pool(dir: &Path) -> SqlitePool {
        let options = SqliteConnectOptions::new()
            .filename(dir.join("test.sqlite"))
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("connect test db");
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .expect("run migrations");
        pool
    }

    /// Create a fake meeting folder: 1s sine audio.mp4 + metadata.json +
    /// transcripts.json, mirroring what the recorder writes.
    fn make_meeting_folder(base: &Path, name: &str, freq: u32) -> PathBuf {
        let ffmpeg = ffmpeg_for_merge().expect("checked by caller");
        let folder = base.join(name);
        std::fs::create_dir_all(&folder).unwrap();

        let audio = folder.join("audio.mp4");
        let output = std::process::Command::new(ffmpeg.path())
            .args([
                "-f",
                "lavfi",
                "-i",
                &format!("sine=frequency={}:duration=1", freq),
            ])
            .args(ffmpeg.aac_codec_args())
            .args(["-ar", "48000", "-ac", "1", "-y"])
            .arg(&audio)
            .output()
            .expect("run ffmpeg sine");
        assert!(
            output.status.success(),
            "ffmpeg sine failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        std::fs::write(
            folder.join("metadata.json"),
            serde_json::to_string_pretty(&serde_json::json!({
                "version": "1.0",
                "meeting_id": null,
                "created_at": "2026-01-01T10:00:00Z",
                "duration_seconds": 1.0,
                "audio_file": "audio.mp4",
                "transcript_file": "transcripts.json",
                "status": "completed",
                "source": "realtime"
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            folder.join("transcripts.json"),
            serde_json::to_string_pretty(&serde_json::json!({
                "version": "1.0",
                "segments": [],
                "total_segments": 0
            }))
            .unwrap(),
        )
        .unwrap();
        folder
    }

    /// Insert one recording with 1 realtime + 1 offline segment.
    async fn insert_source_recording(
        pool: &SqlitePool,
        id: &str,
        title: &str,
        created_at: DateTime<Utc>,
        folder: &Path,
    ) {
        sqlx::query(
            "INSERT INTO recordings
             (id, title, created_at, updated_at, duration_ms, audio_path, folder_path, source, asr_engine, language, status)
             VALUES (?, ?, ?, ?, 1000, NULL, ?, 'realtime', 'sense-voice', 'zh', 'completed')",
        )
        .bind(id)
        .bind(title)
        .bind(created_at)
        .bind(created_at)
        .bind(folder.to_string_lossy().to_string())
        .execute(pool)
        .await
        .unwrap();

        // realtime segment: start 100ms, end 900ms
        sqlx::query(
            "INSERT INTO transcript_segments (id, recording_id, text, start_ms, end_ms, speaker, source, created_at)
             VALUES (?, ?, ?, 100, 900, NULL, 'realtime', ?)",
        )
        .bind(format!("{}-rt", id))
        .bind(id)
        .bind(format!("{} 实时段", title))
        .bind(created_at)
        .execute(pool)
        .await
        .unwrap();

        // offline segment: start 0ms, end 1000ms
        sqlx::query(
            "INSERT INTO transcript_segments (id, recording_id, text, start_ms, end_ms, speaker, source, created_at)
             VALUES (?, ?, ?, 0, 1000, NULL, 'offline_asr', ?)",
        )
        .bind(format!("{}-off", id))
        .bind(id)
        .bind(format!("{} 离线段", title))
        .bind(created_at)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn segment_count(pool: &SqlitePool, recording_id: &str, offline: bool) -> i64 {
        let op = if offline { "=" } else { "!=" };
        let sql = format!(
            "SELECT COUNT(*) FROM transcript_segments WHERE recording_id = ? AND source {} 'offline_asr'",
            op
        );
        sqlx::query_scalar::<_, i64>(&sql)
            .bind(recording_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    struct MergedIds {
        id: String,
        folder: String,
        duration_ms: i64,
    }

    fn parse_result(value: serde_json::Value) -> MergedIds {
        MergedIds {
            id: value["id"].as_str().unwrap().to_string(),
            folder: value["folder_path"].as_str().unwrap().to_string(),
            duration_ms: value["duration_ms"].as_i64().unwrap(),
        }
    }

    // ── integration tests ───────────────────────────────────────────────────

    #[tokio::test]
    async fn merge_recordings_core_merges_audio_and_segments() {
        if ffmpeg_or_skip().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("recordings");
        std::fs::create_dir_all(&base).unwrap();
        let pool = test_pool(tmp.path()).await;

        let t1 = DateTime::parse_from_rfc3339("2026-01-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t2 = DateTime::parse_from_rfc3339("2026-01-01T11:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let folder1 = make_meeting_folder(&base, "会议A_2026-01-01_10-00", 440);
        let folder2 = make_meeting_folder(&base, "会议B_2026-01-01_11-00", 550);
        std::fs::write(folder1.join("summary.md"), "source A summary").unwrap();
        std::fs::write(folder1.join("speakers.json"), r#"{"1":"Alice"}"#).unwrap();
        std::fs::write(folder2.join("speakers.json"), r#"{"2":"Bob"}"#).unwrap();
        insert_source_recording(&pool, "recording-a", "会议A", t1, &folder1).await;
        insert_source_recording(&pool, "recording-b", "会议B", t2, &folder2).await;

        // Expected offset of the 2nd recording = probed duration of the 1st.
        let dur1_ms =
            (probe_audio_duration(&folder1.join("audio.mp4")).unwrap() * 1000.0).round() as i64;

        let result = merge_recordings_core(
            &pool,
            &base,
            &["recording-b".to_string(), "recording-a".to_string()], // unordered on purpose
            None,
            false,
            Some("MARKER n={n} title={title} time={time}"),
            None,
        )
        .await
        .expect("merge should succeed");
        let merged = parse_result(result);

        // New recording row exists, duration ≈ 2 × 1s, keeps 1st created_at.
        let row = RecordingsRepository::get_recording(&pool, &merged.id)
            .await
            .unwrap()
            .expect("merged recording row");
        assert!(
            (merged.duration_ms - dur1_ms * 2).abs() <= 300,
            "duration_ms {} should be ≈ {}",
            merged.duration_ms,
            dur1_ms * 2
        );
        assert_eq!(row.recording.duration_ms, Some(merged.duration_ms));
        assert_eq!(row.recording.created_at.0, t1);
        assert_eq!(row.recording.title, "合并：会议A 等2段");
        assert_eq!(row.recording.source.as_deref(), Some("realtime"));
        assert_eq!(row.recording.status.as_deref(), Some("completed"));

        // Realtime group: 2 copied segments + 1 junction marker; offline: 2.
        assert_eq!(segment_count(&pool, &merged.id, false).await, 3);
        assert_eq!(segment_count(&pool, &merged.id, true).await, 2);

        // The 2nd recording's realtime segment is shifted by ≈ dur1.
        let rt_b = sqlx::query_as::<_, (String, i64, Option<i64>)>(
            "SELECT text, start_ms, end_ms FROM transcript_segments
             WHERE recording_id = ? AND source = 'realtime' AND text LIKE '%会议B%' AND text NOT LIKE 'MARKER%'",
        )
        .bind(&merged.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(
            (rt_b.1 - (100 + dur1_ms)).abs() <= 2,
            "shifted start_ms {} should be ≈ {}",
            rt_b.1,
            100 + dur1_ms
        );
        assert_eq!(rt_b.2, Some(rt_b.1 + 800));

        // Offline group shifted too.
        let off_b = sqlx::query_scalar::<_, i64>(
            "SELECT start_ms FROM transcript_segments
             WHERE recording_id = ? AND source = 'offline_asr' AND text LIKE '%会议B%'",
        )
        .bind(&merged.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!((off_b - dur1_ms).abs() <= 2);

        // Junction marker: rendered from template, placed at the boundary.
        let marker = sqlx::query_as::<_, (String, i64, String)>(
            "SELECT text, start_ms, source FROM transcript_segments
             WHERE recording_id = ? AND text LIKE 'MARKER%'",
        )
        .bind(&merged.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(marker.0.contains("n=2"));
        assert!(marker.0.contains("title=会议B"));
        assert!((marker.1 - dur1_ms).abs() <= 2);
        assert_eq!(marker.2, "realtime"); // 沿用实时组的 source

        // Merged audio exists and is ≈ 2s long.
        let merged_audio = PathBuf::from(&merged.folder).join("audio.mp4");
        assert!(merged_audio.exists());
        let merged_secs = probe_audio_duration(&merged_audio).unwrap();
        assert!(
            (merged_secs - 2.0).abs() <= 0.3,
            "merged audio duration {} should be ≈ 2s",
            merged_secs
        );

        // transcripts.json (realtime group) and metadata.json on disk.
        let transcripts: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(PathBuf::from(&merged.folder).join("transcripts.json"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(transcripts["total_segments"].as_u64(), Some(3));

        let metadata: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(PathBuf::from(&merged.folder).join("metadata.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(metadata["source"].as_str(), Some("merged"));
        assert_eq!(metadata["status"].as_str(), Some("completed"));
        assert_eq!(metadata["audio_file"].as_str(), Some("audio.mp4"));
        let merged_from = metadata["merged_from"].as_array().unwrap();
        assert_eq!(merged_from.len(), 2);
        // Sorted by created_at: recording-a first even though passed second.
        assert_eq!(merged_from[0].as_str(), Some("recording-a"));

        // Sources preserved (delete_sources = false).
        assert!(RecordingsRepository::get_recording(&pool, "recording-a")
            .await
            .unwrap()
            .is_some());
        assert!(folder1.exists() && folder2.exists());
    }

    #[tokio::test]
    async fn merge_recordings_core_delete_sources_removes_rows_and_folders() {
        if ffmpeg_or_skip().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("recordings");
        std::fs::create_dir_all(&base).unwrap();
        let pool = test_pool(tmp.path()).await;

        let t1 = DateTime::parse_from_rfc3339("2026-01-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t2 = DateTime::parse_from_rfc3339("2026-01-01T11:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let folder1 = make_meeting_folder(&base, "会议A_2026-01-01_10-00", 440);
        let folder2 = make_meeting_folder(&base, "会议B_2026-01-01_11-00", 550);
        insert_source_recording(&pool, "recording-a", "会议A", t1, &folder1).await;
        insert_source_recording(&pool, "recording-b", "会议B", t2, &folder2).await;
        std::fs::write(folder1.join("summary.md"), "source A summary").unwrap();
        std::fs::write(folder1.join("speakers.json"), r#"{"1":"Alice"}"#).unwrap();
        std::fs::write(folder2.join("speakers.json"), r#"{"2":"Bob"}"#).unwrap();

        let result = merge_recordings_core(
            &pool,
            &base,
            &["recording-a".to_string(), "recording-b".to_string()],
            Some("合并测试".to_string()),
            true, // delete_sources
            None, // falls back to DEFAULT_MARKER_TEMPLATE
            Some(&AllowAllClaim),
        )
        .await
        .expect("merge should succeed");
        let merged = parse_result(result);

        assert_eq!(
            sqlx::query_scalar::<_, Option<String>>("SELECT title FROM recordings WHERE id = ?")
                .bind(&merged.id)
                .fetch_one(&pool)
                .await
                .unwrap()
                .as_deref(),
            Some("合并测试")
        );

        // Source recording rows gone; segments cascaded away.
        for id in ["recording-a", "recording-b"] {
            assert!(RecordingsRepository::get_recording(&pool, id)
                .await
                .unwrap()
                .is_none());
            let remaining = sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM transcript_segments WHERE recording_id = ?",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(remaining, 0, "segments of {} should be cascade-deleted", id);
        }

        // Source folders were archived (NOT recursively removed); merged
        // folder intact.  Unique source-only artifacts must survive the move.
        assert!(!folder1.exists());
        assert!(!folder2.exists());
        let archive = base.canonicalize().unwrap().join(".archive");
        let archived_a = archive.join("会议A_2026-01-01_10-00");
        let archived_b = archive.join("会议B_2026-01-01_11-00");
        assert!(archived_a.join("audio.mp4").exists());
        assert!(archived_b.join("audio.mp4").exists());
        assert_eq!(
            std::fs::read_to_string(archived_a.join("summary.md")).unwrap(),
            "source A summary"
        );
        assert_eq!(
            std::fs::read_to_string(archived_a.join("speakers.json")).unwrap(),
            r#"{"1":"Alice"}"#
        );
        assert_eq!(
            std::fs::read_to_string(archived_b.join("speakers.json")).unwrap(),
            r#"{"2":"Bob"}"#
        );
        assert!(PathBuf::from(&merged.folder).join("audio.mp4").exists());
        assert!(PathBuf::from(&merged.folder).join("metadata.json").exists());
    }

    async fn insert_two_sources(base: &Path, pool: &SqlitePool) -> (PathBuf, PathBuf) {
        let t1 = DateTime::parse_from_rfc3339("2026-01-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t2 = DateTime::parse_from_rfc3339("2026-01-01T11:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let folder1 = make_meeting_folder(base, "会议A_2026-01-01_10-00", 440);
        let folder2 = make_meeting_folder(base, "会议B_2026-01-01_11-00", 550);
        std::fs::write(folder1.join("summary.md"), "source A summary").unwrap();
        std::fs::write(folder2.join("speakers.json"), r#"{"2":"Bob"}"#).unwrap();
        insert_source_recording(pool, "recording-a", "会议A", t1, &folder1).await;
        insert_source_recording(pool, "recording-b", "会议B", t2, &folder2).await;
        (folder1, folder2)
    }

    fn merge_folder_count(base: &Path) -> usize {
        std::fs::read_dir(base)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("Rec_"))
            .count()
    }

    #[tokio::test]
    async fn merge_merged_json_write_failure_preserves_sources_and_removes_partial_merge() {
        if ffmpeg_or_skip().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("recordings");
        std::fs::create_dir_all(&base).unwrap();
        let pool = test_pool(tmp.path()).await;
        let (folder1, folder2) = insert_two_sources(&base, &pool).await;

        // Make the real write_transcripts_json rename fail: pre-create
        // transcripts.json as a directory after the audio is verified.
        let hook = |folder: &Path| {
            std::fs::create_dir(folder.join("transcripts.json")).unwrap();
        };
        let err = merge_recordings_core_with_hook(
            &pool,
            &base,
            &["recording-a".to_string(), "recording-b".to_string()],
            None,
            true,
            None,
            Some(&AllowAllClaim),
            Some(&hook),
        )
        .await
        .expect_err("partial merged JSON write must fail the merge");
        assert!(err.contains("transcripts.json"), "unexpected error: {err}");

        // Sources untouched: DB rows, segments, folders and unique files.
        for id in ["recording-a", "recording-b"] {
            assert!(RecordingsRepository::get_recording(&pool, id)
                .await
                .unwrap()
                .is_some());
        }
        assert!(folder1.join("summary.md").exists());
        assert!(folder2.join("speakers.json").exists());
        assert_eq!(segment_count(&pool, "recording-a", false).await, 1);
        assert_eq!(segment_count(&pool, "recording-a", true).await, 1);
        // No merged row was committed and no partial merged folder remains.
        let total_recordings: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM recordings")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(total_recordings, 2);
        assert_eq!(merge_folder_count(&base), 0);
        assert!(!base.join(".archive").exists());
    }

    #[tokio::test]
    async fn merge_db_insert_failure_preserves_sources_and_cleans_partial_folder() {
        if ffmpeg_or_skip().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("recordings");
        std::fs::create_dir_all(&base).unwrap();
        let pool = test_pool(tmp.path()).await;
        let (folder1, folder2) = insert_two_sources(&base, &pool).await;
        sqlx::query(
            "CREATE TRIGGER block_merge_insert BEFORE INSERT ON recordings
             WHEN NEW.title = 'merge-db-fail'
             BEGIN SELECT RAISE(ABORT, 'injected merge db failure'); END",
        )
        .execute(&pool)
        .await
        .unwrap();

        let err = merge_recordings_core(
            &pool,
            &base,
            &["recording-a".to_string(), "recording-b".to_string()],
            Some("merge-db-fail".to_string()),
            true,
            None,
            Some(&AllowAllClaim),
        )
        .await
        .expect_err("DB insert failure must fail the merge");
        assert!(
            err.contains("Failed to create merged recording"),
            "unexpected error: {err}"
        );
        for id in ["recording-a", "recording-b"] {
            assert!(RecordingsRepository::get_recording(&pool, id)
                .await
                .unwrap()
                .is_some());
        }
        assert!(folder1.join("audio.mp4").exists());
        assert!(folder2.join("audio.mp4").exists());
        let total_recordings: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM recordings")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(total_recordings, 2);
        assert_eq!(merge_folder_count(&base), 0);
        assert!(!base.join(".archive").exists());
    }

    #[tokio::test]
    async fn merge_source_archive_db_failure_keeps_sources_and_merged_recording() {
        if ffmpeg_or_skip().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("recordings");
        std::fs::create_dir_all(&base).unwrap();
        let pool = test_pool(tmp.path()).await;
        let (folder1, folder2) = insert_two_sources(&base, &pool).await;
        sqlx::query(
            "CREATE TRIGGER block_source_delete BEFORE DELETE ON recordings
             WHEN OLD.id IN ('recording-a', 'recording-b')
             BEGIN SELECT RAISE(ABORT, 'injected source delete failure'); END",
        )
        .execute(&pool)
        .await
        .unwrap();

        let result = merge_recordings_core(
            &pool,
            &base,
            &["recording-a".to_string(), "recording-b".to_string()],
            None,
            true,
            None,
            Some(&AllowAllClaim),
        )
        .await
        .expect("merged recording stays successful when source archive rolls back");
        let merged = parse_result(result.clone());
        assert!(
            result["source_archive_warning"]
                .as_str()
                .map(|w| w.contains("回滚"))
                .unwrap_or(false),
            "expected a source archive rollback warning, got: {result}"
        );
        let warning = result["source_archive_warning"].as_str().unwrap();
        assert!(warning.contains("recording-a") && warning.contains("recording-b"));
        assert!(warning.contains("会议A") && warning.contains("会议B"));
        let failed_ids: Vec<&str> = result["source_archive_failed_ids"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|value| value.as_str())
            .collect();
        assert_eq!(failed_ids, vec!["recording-a", "recording-b"]);
        let failed_titles: Vec<&str> = result["source_archive_failed_titles"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|value| value.as_str())
            .collect();
        assert_eq!(failed_titles, vec!["会议A", "会议B"]);
        assert_eq!(result["source_archive_failed"].as_array().unwrap().len(), 2);
        // Merged result is committed and intact.
        assert!(RecordingsRepository::get_recording(&pool, &merged.id)
            .await
            .unwrap()
            .is_some());
        assert!(PathBuf::from(&merged.folder).join("audio.mp4").exists());
        assert_eq!(segment_count(&pool, &merged.id, false).await, 3);
        assert_eq!(segment_count(&pool, &merged.id, true).await, 2);
        // Both sources survived the rolled-back archive.
        for id in ["recording-a", "recording-b"] {
            assert!(RecordingsRepository::get_recording(&pool, id)
                .await
                .unwrap()
                .is_some());
        }
        assert!(folder1.join("summary.md").exists());
        assert!(folder2.join("speakers.json").exists());
        assert!(!base
            .join(".archive")
            .join("会议A_2026-01-01_10-00")
            .exists());
        assert!(!base
            .join(".archive")
            .join("会议B_2026-01-01_11-00")
            .exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn merge_partial_archive_rename_failure_rolls_back_and_warns() {
        use std::os::unix::fs::PermissionsExt;
        if ffmpeg_or_skip().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root_a = tmp.path().join("root-a");
        let root_c = tmp.path().join("root-c");
        let new_root = tmp.path().join("new-root");
        for dir in [&root_a, &root_c, &new_root] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let pool = test_pool(tmp.path()).await;
        let t1 = DateTime::parse_from_rfc3339("2026-01-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t2 = DateTime::parse_from_rfc3339("2026-01-01T11:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let folder_a = make_meeting_folder(&root_a, "会议A_2026-01-01_10-00", 440);
        let folder_b = make_meeting_folder(&root_c, "会议B_2026-01-01_11-00", 550);
        std::fs::write(folder_a.join("summary.md"), "source A summary").unwrap();
        std::fs::write(folder_b.join("summary.md"), "source C summary").unwrap();
        insert_source_recording(&pool, "recording-a", "会议A", t1, &folder_a).await;
        insert_source_recording(&pool, "recording-b", "会议B", t2, &folder_b).await;

        // root-c already has .archive, so planning succeeds; making root-c
        // read-only makes the second rename fail after the first one moved.
        std::fs::create_dir_all(root_c.join(".archive")).unwrap();
        let original_mode = std::fs::metadata(&root_c).unwrap().permissions().mode() & 0o777;
        std::fs::set_permissions(&root_c, std::fs::Permissions::from_mode(0o555)).unwrap();
        let probe = root_c.join(".archive").join(".write_probe");
        if std::fs::write(&probe, b"x").is_ok() {
            let _ = std::fs::remove_file(&probe);
            std::fs::set_permissions(&root_c, std::fs::Permissions::from_mode(original_mode))
                .unwrap();
            eprintln!("skipping partial rename test (privileged user)");
            return;
        }

        let result = merge_recordings_core(
            &pool,
            &new_root,
            &["recording-a".to_string(), "recording-b".to_string()],
            None,
            true,
            None,
            Some(&AllowAllClaim),
        )
        .await;
        std::fs::set_permissions(&root_c, std::fs::Permissions::from_mode(original_mode)).unwrap();
        let result =
            result.expect("partial rename failure should roll back and keep merged result");
        assert!(
            result["source_archive_warning"]
                .as_str()
                .map(|w| w.contains("回滚"))
                .unwrap_or(false),
            "expected rollback warning, got: {result}"
        );
        assert_eq!(
            result["source_archive_failed_ids"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let warning = result["source_archive_warning"].as_str().unwrap();
        assert!(warning.contains("recording-a") && warning.contains("recording-b"));
        let merged = parse_result(result.clone());
        assert!(RecordingsRepository::get_recording(&pool, &merged.id)
            .await
            .unwrap()
            .is_some());
        assert!(PathBuf::from(&merged.folder).join("audio.mp4").exists());
        for id in ["recording-a", "recording-b"] {
            assert!(RecordingsRepository::get_recording(&pool, id)
                .await
                .unwrap()
                .is_some());
        }
        assert!(folder_a.join("summary.md").exists());
        assert!(folder_b.join("summary.md").exists());
        assert!(!root_a
            .join(".archive")
            .join("会议A_2026-01-01_10-00")
            .exists());
        assert!(!root_c
            .join(".archive")
            .join("会议B_2026-01-01_11-00")
            .exists());
    }

    #[tokio::test]
    async fn merge_after_save_directory_change_archives_old_root_sources() {
        if ffmpeg_or_skip().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let old_root = tmp.path().join("old-recordings");
        let new_root = tmp.path().join("new-recordings");
        std::fs::create_dir_all(&old_root).unwrap();
        std::fs::create_dir_all(&new_root).unwrap();
        let pool = test_pool(tmp.path()).await;
        let (folder1, folder2) = insert_two_sources(&old_root, &pool).await;

        // Merged output goes to the new configured root; sources live in A.
        let result = merge_recordings_core(
            &pool,
            &new_root,
            &["recording-a".to_string(), "recording-b".to_string()],
            None,
            true,
            None,
            Some(&AllowAllClaim),
        )
        .await
        .expect("historical root sources should archive into A/.archive");
        let merged = parse_result(result.clone());
        assert!(result.get("source_archive_warning").is_none(), "{result}");
        assert!(PathBuf::from(&merged.folder)
            .canonicalize()
            .unwrap()
            .starts_with(new_root.canonicalize().unwrap()));
        assert!(old_root
            .join(".archive")
            .join("会议A_2026-01-01_10-00")
            .exists());
        assert!(old_root
            .join(".archive")
            .join("会议B_2026-01-01_11-00")
            .exists());
        assert!(!folder1.exists());
        assert!(!folder2.exists());
        assert!(!new_root.join(".archive").exists());
        assert!(RecordingsRepository::get_recording(&pool, &merged.id)
            .await
            .unwrap()
            .is_some());
        for id in ["recording-a", "recording-b"] {
            assert!(RecordingsRepository::get_recording(&pool, id)
                .await
                .unwrap()
                .is_none());
        }
    }

    #[tokio::test]
    async fn merge_recordings_core_rejects_single_recording() {
        let tmp = tempfile::tempdir().unwrap();
        let pool = test_pool(tmp.path()).await;
        let err = merge_recordings_core(
            &pool,
            tmp.path(),
            &["only-one".to_string()],
            None,
            false,
            None,
            None,
        )
        .await
        .unwrap_err();
        assert!(err.contains("At least two"));
    }

    #[tokio::test]
    async fn merge_recordings_core_reports_missing_recording() {
        let tmp = tempfile::tempdir().unwrap();
        let pool = test_pool(tmp.path()).await;
        let err = merge_recordings_core(
            &pool,
            tmp.path(),
            &["ghost-1".to_string(), "ghost-2".to_string()],
            None,
            false,
            None,
            None,
        )
        .await
        .unwrap_err();
        assert!(err.contains("Recording not found"));
    }

    #[tokio::test]
    async fn merge_delete_sources_without_archive_claim_is_rejected_before_work() {
        if ffmpeg_or_skip().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("recordings");
        std::fs::create_dir_all(&base).unwrap();
        let pool = test_pool(tmp.path()).await;
        let (folder1, folder2) = insert_two_sources(&base, &pool).await;

        let err = merge_recordings_core(
            &pool,
            &base,
            &["recording-a".to_string(), "recording-b".to_string()],
            None,
            true,
            None,
            None,
        )
        .await
        .expect_err("delete_sources requires an archive claim");
        assert!(err.contains("归档占用声明"), "unexpected error: {err}");
        assert!(folder1.join("summary.md").exists());
        assert!(folder2.join("audio.mp4").exists());
        assert_eq!(merge_folder_count(&base), 0);
        assert!(!base.join(".archive").exists());
        for id in ["recording-a", "recording-b"] {
            assert!(RecordingsRepository::get_recording(&pool, id)
                .await
                .unwrap()
                .is_some());
        }
    }
}
