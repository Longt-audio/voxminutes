// 启动时恢复 recording/recoverable/error 录音；只有音频成品、DB 与 metadata 全部验证后才 completed。
use log::{info, warn};
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Emitter, Runtime};

#[derive(Debug, Clone)]
pub struct OrphanRecoveryOutcome {
    pub folder: String,
    pub title: String,
    pub chunk_count: u32,
    pub audio_recovered: bool,
    pub status: String,
}

pub async fn recover_orphan_recordings<R: Runtime>(
    app: AppHandle<R>,
) -> Vec<OrphanRecoveryOutcome> {
    let base = crate::audio::recording_preferences::resolved_recordings_folder(&app).await;
    if !base.exists() {
        return Vec::new();
    }
    let dirs = match std::fs::read_dir(&base) {
        Ok(rd) => rd
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_dir())
            .map(|e| e.path())
            .collect::<Vec<_>>(),
        Err(e) => {
            warn!("孤儿录音恢复：无法读取录音目录 {}: {}", base.display(), e);
            return Vec::new();
        }
    };

    let mut outcomes = Vec::new();
    for folder in dirs {
        match try_recover_one(&app, &folder).await {
            Ok(Some(outcome)) => outcomes.push(outcome),
            Ok(None) => {}
            Err(e) => warn!("孤儿录音恢复失败（{}）: {}", folder.display(), e),
        }
    }
    if !outcomes.is_empty() {
        info!("🧩 孤儿录音恢复扫描：{} 条待处理记录", outcomes.len());
        let payload = serde_json::json!({
            "count": outcomes.len(),
            "recordings": outcomes
                .iter()
                .map(|o| serde_json::json!({
                    "title": o.title,
                    "folder_path": o.folder,
                    "status": o.status,
                    "audio_recovered": o.audio_recovered,
                }))
                .collect::<Vec<_>>(),
        });
        let _ = app.emit("orphan-recordings-recovered", payload);
    }
    outcomes
}

async fn try_recover_one<R: Runtime>(
    app: &AppHandle<R>,
    folder: &Path,
) -> Result<Option<OrphanRecoveryOutcome>, String> {
    let metadata_path = folder.join("metadata.json");
    if !metadata_path.exists() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(&metadata_path)
        .map_err(|e| format!("读取 metadata.json 失败: {e}"))?;
    let mut meta: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("解析 metadata.json 失败: {e}"))?;
    let previous_status = meta.get("status").and_then(|s| s.as_str());
    if !matches!(previous_status, Some("recording" | "recoverable" | "error")) {
        return Ok(None);
    }

    let checkpoints_dir = folder.join(".checkpoints");
    let chunk_count = count_checkpoint_chunks(&checkpoints_dir);
    if chunk_count == 0 {
        return Ok(None);
    }
    let title = meta
        .get("meeting_name")
        .and_then(|s| s.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            folder
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "未命名录音".to_string())
        });
    let segments = load_transcript_segments(folder);
    let mut duration_secs = meta
        .get("duration_seconds")
        .and_then(|d| d.as_f64())
        .filter(|d| d.is_finite() && *d > 0.0)
        .or_else(|| {
            segments
                .iter()
                .map(|segment| segment.audio_end_time)
                .filter(|end| end.is_finite() && *end > 0.0)
                .max_by(f64::total_cmp)
        })
        .unwrap_or(0.0);

    let audio_path = folder.join("audio.mp4");
    let mut audio_recovered = false;
    let mut recovery_error = None;
    if audio_path.exists() {
        match crate::audio::encode::validate_audio_file(
            &audio_path,
            if duration_secs > 0.0 { Some(duration_secs) } else { None },
        )
        .await
        {
            Ok(measured) => {
                audio_recovered = true;
                duration_secs = measured;
                info!("孤儿恢复：已有 audio.mp4 已通过完整验证：{}", folder.display());
            }
            Err(e) => {
                recovery_error = Some(format!("existing audio.mp4 is invalid: {e}"));
                warn!("孤儿恢复：已有成品损坏，将从分片重建：{}", e);
            }
        }
    }
    if !audio_recovered {
        match crate::audio::incremental_saver::recover_audio_from_checkpoints_expected(
            folder,
            if duration_secs > 0.0 { Some(duration_secs) } else { None },
        )
        .await
        {
            Ok(status) if status.status == "success" => {
                audio_recovered = true;
                duration_secs = status.estimated_duration_seconds;
            }
            Ok(status) => {
                recovery_error = Some(status.message);
            }
            Err(e) => recovery_error = Some(e.to_string()),
        }
    }

    let save_status = if audio_recovered { "completed" } else { "recoverable" };
    let audio_path_string = if audio_recovered {
        Some(audio_path.to_string_lossy().to_string())
    } else {
        None
    };
    let folder_str = folder.to_string_lossy().to_string();
    let duration_ms = if duration_secs > 0.0 {
        Some((duration_secs * 1000.0).round() as i64)
    } else {
        None
    };
    crate::audio::recording_commands::persist_recording_to_history_db(
        app,
        &folder_str,
        &title,
        duration_ms,
        &segments,
        save_status,
        audio_path_string.as_deref(),
    )
    .await?;

    if let Some(obj) = meta.as_object_mut() {
        obj.insert("status".to_string(), serde_json::json!(save_status));
        obj.insert("duration_seconds".to_string(), serde_json::json!(duration_secs));
        obj.insert("audio_file".to_string(), serde_json::json!(audio_path_string));
        if audio_recovered {
            obj.insert(
                "recovered_at".to_string(),
                serde_json::json!(chrono::Utc::now().to_rfc3339()),
            );
            obj.insert("completed_at".to_string(), serde_json::json!(chrono::Utc::now().to_rfc3339()));
        } else {
            obj.insert("recovery_error".to_string(), serde_json::json!(recovery_error));
        }
    }
    let tmp = folder.join(".metadata.json.tmp");
    let text = serde_json::to_string_pretty(&meta).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, text).map_err(|e| format!("写回 metadata.json 失败: {e}"))?;
    std::fs::rename(&tmp, &metadata_path).map_err(|e| format!("替换 metadata.json 失败: {e}"))?;

    if audio_recovered {
        if let Err(e) = crate::audio::incremental_saver::cleanup_checkpoints_after_validated_history(folder).await {
            warn!("恢复成品/状态已提交；checkpoint 清理留待下次（不影响恢复事实）：{}", e);
        }
        info!("🧩 孤儿录音已验证恢复并登记历史：{}（{} 段）", title, segments.len());
    } else {
        warn!(
            "🧩 孤儿录音已按 recoverable 登记文本；音频尚未恢复，所有输入保留：{} {:?}",
            title, recovery_error
        );
    }

    Ok(Some(OrphanRecoveryOutcome {
        folder: folder_str,
        title,
        chunk_count,
        audio_recovered,
        status: save_status.to_string(),
    }))
}

fn count_checkpoint_chunks(checkpoints_dir: &PathBuf) -> u32 {
    let Ok(rd) = std::fs::read_dir(checkpoints_dir) else {
        return 0;
    };
    rd.filter_map(|e| e.ok())
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.starts_with("audio_chunk_")
                && (name.ends_with(".mp4") || name.ends_with(".recovery.wav"))
                && !name.contains(".tmp.")
        })
        .count() as u32
}

fn load_transcript_segments(folder: &Path) -> Vec<crate::audio::recording_saver::TranscriptSegment> {
    let path = folder.join("transcripts.json");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
        warn!("孤儿录音：transcripts.json 解析失败（{}），按无段落处理", path.display());
        return Vec::new();
    };
    let Some(items) = v.get("segments").cloned() else {
        return Vec::new();
    };
    match serde_json::from_value::<Vec<crate::audio::recording_saver::TranscriptSegment>>(items) {
        Ok(segs) => segs,
        Err(e) => {
            warn!("孤儿录音：transcripts.json 段落反序列化失败: {}", e);
            Vec::new()
        }
    }
}
