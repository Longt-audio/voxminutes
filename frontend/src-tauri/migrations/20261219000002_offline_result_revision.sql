-- Fourth-round: official offline-result revision for optimistic concurrency and
-- result-version validation. Legacy rows start at 0 (NULL baseline behaviour).
ALTER TABLE recordings ADD COLUMN offline_result_revision INTEGER NOT NULL DEFAULT 0;

-- Manual text edits (history inline edit) bump the official offline revision so
-- a recovery sidecar validated against an older baseline cannot overwrite them.
-- Translation-only edits through raw UPDATE are covered too; replace_segments
-- bumps the revision explicitly in its own transaction.
CREATE TRIGGER IF NOT EXISTS trg_offline_segment_edit_revision
AFTER UPDATE OF text, translation ON transcript_segments
WHEN OLD.source = 'offline_asr'
BEGIN
  UPDATE recordings
     SET offline_result_revision = COALESCE(offline_result_revision, 0) + 1
   WHERE id = OLD.recording_id;
END;
