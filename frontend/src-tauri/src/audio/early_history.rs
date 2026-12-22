//! Publish a complete text snapshot before waiting for AAC. Only the audio
//! columns may change at completion, even if the reader edited the transcript.
use chrono::Utc;
use sqlx::SqlitePool;

use crate::audio::recording_saver::TranscriptSegment;

// SQL may commit before checkpoint cleanup releases the queue claim.
// Only advertise playback/offline after that release. If even the failure
// UPDATE could not land, never leave a stale spinner across WebView reloads.
static PUBLISHING: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

pub(crate) struct Publication(String);

impl Publication {
    pub(crate) fn start(id: &str) -> Self {
        *PUBLISHING.lock().unwrap_or_else(|e| e.into_inner()) = Some(id.to_owned());
        Self(id.to_owned())
    }
}

impl Drop for Publication {
    fn drop(&mut self) {
        let mut current = PUBLISHING.lock().unwrap_or_else(|e| e.into_inner());
        if current.as_deref() == Some(&self.0) {
            *current = None;
        }
    }
}

pub(crate) fn visible_status(id: &str, status: Option<String>) -> Option<String> {
    if PUBLISHING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_deref()
        == Some(id)
    {
        Some("saving_audio".into())
    } else if status.as_deref() == Some("saving_audio") {
        Some("error".into())
    } else {
        status
    }
}

fn stable_id(id: &str, segment: &TranscriptSegment) -> String {
    if segment.id.is_empty() {
        format!("{id}::seg_{}", segment.sequence_id)
    } else {
        format!("{id}::{}", segment.id)
    }
}

pub(crate) async fn stage(
    pool: &SqlitePool,
    id: &str,
    folder: &str,
    title: &str,
    duration_ms: Option<i64>,
    segments: &[TranscriptSegment],
) -> Result<(), String> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|_| "stage: begin failed".to_string())?;
    let now = Utc::now();
    let inserted = sqlx::query(
        "INSERT INTO recordings
         (id, title, created_at, updated_at, duration_ms, audio_path, folder_path,
          source, asr_engine, language, status)
         SELECT ?, ?, ?, ?, ?, NULL, ?, 'realtime', NULL, NULL, 'saving_audio'
         WHERE NOT EXISTS (SELECT 1 FROM recordings WHERE folder_path = ?)",
    )
    .bind(id)
    .bind(title)
    .bind(now)
    .bind(now)
    .bind(duration_ms)
    .bind(folder)
    .bind(folder)
    .execute(&mut *tx)
    .await
    .map_err(|_| "stage: recording insert failed".to_string())?;
    if inserted.rows_affected() != 1 {
        tx.rollback()
            .await
            .map_err(|_| "stage: rollback failed".to_string())?;
        return Err("stage: folder path already exists".to_string());
    }

    for segment in segments {
        let stored_id = stable_id(id, segment);
        let start_ms = (segment.audio_start_time * 1000.0).round() as i64;
        let end_ms = if segment.audio_end_time > 0.0 {
            Some((segment.audio_end_time * 1000.0).round() as i64)
        } else {
            None
        };
        let inserted = sqlx::query(
            "INSERT INTO transcript_segments
             (id, recording_id, text, start_ms, end_ms, speaker, source,
              translation, created_at)
             VALUES (?, ?, ?, ?, ?, NULL, 'realtime', ?, ?)",
        )
        .bind(&stored_id)
        .bind(id)
        .bind(&segment.text)
        .bind(start_ms)
        .bind(end_ms)
        .bind(&segment.translation)
        .bind(Utc::now())
        .execute(&mut *tx)
        .await;
        if !matches!(inserted, Ok(done) if done.rows_affected() == 1) {
            let _ = tx.rollback().await;
            return Err("stage: transcript insert failed".to_string());
        }
    }
    tx.commit()
        .await
        .map_err(|_| "stage: commit failed".to_string())
}

/// Late translations may only fill empty cells for unchanged text. Existing
/// translations, including edits, belong to the user.
pub(crate) async fn fill_translations(
    pool: &SqlitePool,
    id: &str,
    segments: &[TranscriptSegment],
) -> Result<(), sqlx::Error> {
    if !segments.iter().any(|s| !s.translation.is_empty()) {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    fill_empty_translations(&mut tx, id, segments).await?;
    tx.commit().await
}

pub(crate) async fn fill_empty_translations(
    conn: &mut sqlx::SqliteConnection,
    id: &str,
    segments: &[TranscriptSegment],
) -> Result<(), sqlx::Error> {
    for segment in segments.iter().filter(|s| !s.translation.is_empty()) {
        sqlx::query(
            "UPDATE transcript_segments SET translation = ?
            WHERE recording_id = ? AND id = ? AND text = ? AND source = 'realtime' AND COALESCE(translation,'') = ''",
        )
        .bind(&segment.translation)
        .bind(id)
        .bind(stable_id(id, segment))
        .bind(&segment.text)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

pub(crate) async fn finish(
    pool: &SqlitePool,
    id: &str,
    folder: &str,
    status: &str,
    audio_path: Option<&str>,
    duration_ms: Option<i64>,
) -> Result<(), String> {
    match status {
        "completed" if !matches!(audio_path, Some(path) if !path.is_empty()) => {
            return Err("finish: completed requires non-empty audio".to_string());
        }
        "recoverable" | "error" if audio_path.is_some() => {
            return Err("finish: failed status must not include audio".to_string());
        }
        "completed" | "recoverable" | "error" => {}
        _ => return Err("finish: unsupported status".to_string()),
    }

    let updated = sqlx::query(
        "UPDATE recordings
         SET status = ?, audio_path = ?, duration_ms = COALESCE(?, duration_ms), updated_at = ?
         WHERE id = ? AND folder_path = ? AND status = 'saving_audio'",
    )
    .bind(status)
    .bind(audio_path)
    .bind(duration_ms)
    .bind(Utc::now())
    .bind(id)
    .bind(folder)
    .execute(pool)
    .await
    .map_err(|_| "finish: update failed".to_string())?;
    if updated.rows_affected() != 1 {
        return Err("finish: recording not found or not saving_audio".to_string());
    }
    Ok(())
}

/// Retry short SQLite stalls. If the ready state cannot be committed, keep
/// artifacts for startup reconciliation and report what actually landed.
pub(crate) async fn commit_audio(
    pool: &SqlitePool,
    id: &str,
    folder: &str,
    status: &str,
    path: Option<&str>,
    duration: Option<i64>,
    translations: &[TranscriptSegment],
) -> Result<bool, String> {
    for delay in [0, 75, 250] {
        if delay > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        }
        // A failed backfill must keep the pending metadata and recovery
        // files. This write is idempotent even if the audio CAS later fails.
        if fill_translations(pool, id, translations).await.is_err() {
            continue;
        }
        if finish(pool, id, folder, status, path, duration)
            .await
            .is_ok()
        {
            return Ok(true);
        }
    }
    finish(pool, id, folder, "recoverable", None, duration).await?;
    Ok(false)
}

// Only at cold startup, before any recorder can own a row. Recovery will
// reconcile validated files, including when an external drive returns later.
pub(crate) async fn reset_interrupted(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE recordings SET status='recoverable' WHERE status='saving_audio' AND audio_path IS NULL")
        .execute(pool).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    macro_rules! scalar {
        ($pool:expr, $sql:expr) => {
            sqlx::query_scalar($sql).fetch_one($pool).await.unwrap()
        };
    }

    async fn db() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool
    }

    fn seg(id: &str, seq: u64) -> TranscriptSegment {
        TranscriptSegment {
            id: id.into(),
            text: format!("原文{seq}"),
            audio_start_time: 1.25,
            audio_end_time: 2.5,
            duration: 1.25,
            display_time: "[00:01]".into(),
            confidence: 0.9,
            sequence_id: seq,
            translation: format!("译文{seq}"),
        }
    }

    #[tokio::test]
    async fn publication_hides_unreleased_audio_and_failed_commit_is_truthful() {
        let pool = db().await;
        let id = "commit-test";
        let guard = Publication::start(id);
        stage(&pool, id, "/dir", "t", None, &[seg("s", 1)])
            .await
            .unwrap();
        assert_eq!(
            visible_status(id, Some("completed".into())).as_deref(),
            Some("saving_audio")
        );
        sqlx::query("CREATE TRIGGER fail_ready BEFORE UPDATE OF status ON recordings WHEN NEW.status = 'completed' BEGIN SELECT RAISE(ABORT,'test'); END;").execute(&pool).await.unwrap();
        assert!(
            !commit_audio(&pool, id, "/dir", "completed", Some("/ready"), None, &[])
                .await
                .unwrap()
        );
        drop(guard);
        let value: String = scalar!(
            &pool,
            "SELECT status FROM recordings WHERE audio_path IS NULL"
        );
        assert_eq!(value, "recoverable");
        assert_eq!(
            visible_status(id, Some(value)).as_deref(),
            Some("recoverable")
        );
        assert_eq!(
            visible_status(id, Some("saving_audio".into())).as_deref(),
            Some("error")
        );
    }

    #[tokio::test]
    async fn real_repository_can_read_text_before_audio() {
        use crate::database::repositories::recording::RecordingsRepository;
        let pool = db().await;
        let start = std::time::Instant::now();
        let segments: Vec<_> = (0..1200).map(|n| seg("", n)).collect();
        stage(&pool, "long", "/long", "title", Some(3600000), &segments)
            .await
            .unwrap();
        let row = RecordingsRepository::get_recording(&pool, "long")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.recording.status.as_deref(), Some("saving_audio"));
        assert!(row.recording.audio_path.is_none());
        assert_eq!(row.segments.len(), 1200);
        eprintln!(
            "1200 segments stage and read, in-memory SQLite: {:?}",
            start.elapsed()
        );
    }

    #[tokio::test]
    async fn late_translation_respects_edits() {
        let pool = db().await;
        let data = [seg("", 1), seg("two", 2), seg("three", 3)];
        let mut early = data.clone();
        for s in &mut early {
            s.translation.clear();
        }
        stage(&pool, "r", "/d", "t", None, &early).await.unwrap();
        sqlx::query("UPDATE transcript_segments SET text='edited' WHERE id='r::two'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE transcript_segments SET translation='manual' WHERE id='r::three'")
            .execute(&pool)
            .await
            .unwrap();
        fill_translations(&pool, "r", &data).await.unwrap();
        let values: Vec<String> =
            sqlx::query_scalar("SELECT translation FROM transcript_segments ORDER BY rowid")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(values, vec!["译文1", "", "manual"]);
    }

    #[tokio::test]
    async fn interrupted_save_keeps_text_and_ignores_late_completion() {
        let pool = db().await;
        stage(&pool, "r", "/dir", "title", Some(100), &[seg("x", 1)])
            .await
            .unwrap();
        reset_interrupted(&pool).await.unwrap();
        reset_interrupted(&pool).await.unwrap();
        assert!(finish(&pool, "r", "/dir", "completed", Some("/old"), None)
            .await
            .is_err());
        let text: String = scalar!(&pool,"SELECT status||'|'||text FROM recordings JOIN transcript_segments ON recording_id=recordings.id WHERE audio_path IS NULL");
        assert_eq!(text, "recoverable|原文1");
    }

    #[tokio::test]
    async fn stage_rejects_duplicate_folder_and_rolls_back() {
        let pool = db().await;
        stage(&pool, "r1", "/same", "one", None, &[seg("", 1)])
            .await
            .unwrap();
        assert!(stage(&pool, "r2", "/same", "two", None, &[]).await.is_err());
        let one: i64 = scalar!(&pool, "SELECT count(*) FROM recordings");
        assert_eq!(one, 1);
        let bad = [seg("dup", 2), seg("dup", 3)];
        let err = stage(&pool, "r3", "/bad", "bad", None, &bad)
            .await
            .unwrap_err();
        assert!(!err.contains("原文") && !err.contains("译文"));
        let recs: i64 = scalar!(&pool, "SELECT count(*) FROM recordings");
        let segs: i64 = scalar!(&pool, "SELECT count(*) FROM transcript_segments");
        assert_eq!((recs, segs), (1, 1));
    }

    #[tokio::test]
    async fn finish_preserves_edits_and_rejects_bad_transitions() {
        let pool = db().await;
        stage(&pool, "r1", "/f", "title", Some(5), &[seg("", 7)])
            .await
            .unwrap();
        let staged: i64 = scalar!(
            &pool,
            "SELECT count(*) FROM recordings WHERE id='r1' AND status='saving_audio' AND source='realtime' AND audio_path IS NULL"
        );
        assert_eq!(staged, 1);
        let stored: String = scalar!(
            &pool,
            "SELECT id||'|'||source||'|'||translation FROM transcript_segments WHERE recording_id='r1'"
        );
        assert_eq!(stored, "r1::seg_7|realtime|译文7");
        sqlx::query("UPDATE recordings SET title='编辑标题' WHERE id='r1'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE transcript_segments SET text='编辑文字', translation='编辑译文' WHERE id='r1::seg_7'")
            .execute(&pool).await.unwrap();
        assert!(
            finish(&pool, "wrong", "/f", "completed", Some("/a.wav"), Some(9))
                .await
                .is_err()
        );
        finish(&pool, "r1", "/f", "completed", Some("/a.wav"), Some(9))
            .await
            .unwrap();
        let done: String = scalar!(
            &pool,
            "SELECT title||'|'||status||'|'||audio_path||'|'||duration_ms FROM recordings WHERE id='r1'"
        );
        assert_eq!(done, "编辑标题|completed|/a.wav|9");
        let edited: String = scalar!(
            &pool,
            "SELECT text||'|'||translation FROM transcript_segments WHERE id='r1::seg_7'"
        );
        assert_eq!(edited, "编辑文字|编辑译文");
        assert!(
            finish(&pool, "r1", "/f", "completed", Some("/b.wav"), Some(1))
                .await
                .is_err()
        );
        let audio: String = scalar!(&pool, "SELECT audio_path FROM recordings WHERE id='r1'");
        assert_eq!(audio, "/a.wav");
        stage(&pool, "r2", "/r", "keep", Some(1), &[])
            .await
            .unwrap();
        assert!(finish(&pool, "r2", "/r", "completed", None, None)
            .await
            .is_err());
        assert!(finish(&pool, "r2", "/r", "completed", Some(""), None)
            .await
            .is_err());
        assert!(
            finish(&pool, "r2", "/r", "recoverable", Some("/x.wav"), None)
                .await
                .is_err()
        );
        finish(&pool, "r2", "/r", "recoverable", None, Some(42))
            .await
            .unwrap();
        let failed: String = scalar!(
            &pool,
            "SELECT status||'|'||coalesce(audio_path,'null')||'|'||title FROM recordings WHERE id='r2'"
        );
        assert_eq!(failed, "recoverable|null|keep");
        assert!(finish(&pool, "r2", "/r", "error", None, None)
            .await
            .is_err());
        stage(&pool, "r3", "/e", "err", None, &[]).await.unwrap();
        finish(&pool, "r3", "/e", "error", None, Some(3))
            .await
            .unwrap();
        let errored: String = scalar!(
            &pool,
            "SELECT status||'|'||coalesce(audio_path,'null') FROM recordings WHERE id='r3'"
        );
        assert_eq!(errored, "error|null");
    }
}
