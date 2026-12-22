-- P1-4 third-round rework: owner job id of the current official offline
-- result state. Recovery sidecars validate this owner/fingerprint before any
-- file or DB write so an older recovery copy can never overwrite a newer draft.
ALTER TABLE recordings ADD COLUMN offline_result_job_id TEXT;
