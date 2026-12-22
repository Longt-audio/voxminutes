-- P1-4: authoritative offline-result partial state so history can distinguish
-- an old complete draft from a newly stored partial/preserved result.
-- Existing rows keep NULL = legacy old-complete baseline.
ALTER TABLE recordings ADD COLUMN offline_result_status TEXT;
ALTER TABLE recordings ADD COLUMN offline_missing_ranges TEXT;
ALTER TABLE recordings ADD COLUMN offline_partial_path TEXT;
