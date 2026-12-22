// Durable resume state for offline retranscription.
//
// One JSON file per explicitly initiated queue job lives in
// `<app_data>/retranscription_checkpoints/<job-id>.json`. It records the
// logical shard plan (stable request ids + input fingerprints), completed shard
// results and failures. No license / bearer credential is ever written: only a
// one-way account fingerprint (see `account_fingerprint`).
//
// Writes are atomic (temp file + fsync + rename) and the number of retained
// job files is bounded. A corrupt checkpoint is reported as `Corrupt` and the
// caller must NOT reuse any of its shards (the job is parked for explicit user
// confirmation instead).

use super::super::transcription::provider::TranscriptResult;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub(crate) const CHECKPOINT_SCHEMA_VERSION: u32 = 1;
/// Keep at most this many job checkpoints. Finished jobs remove theirs; the
/// rest are bounded so a long-lived install cannot grow without limit.
pub(crate) const MAX_CHECKPOINT_JOBS: usize = 64;

// ============================================================================
// Small SHA-256 implementation (no new crate dependency: Cargo.lock is locked)
// ============================================================================

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

pub(crate) struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_len: u64,
}

impl Sha256 {
    pub(crate) fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buffer: [0u8; 64],
            buffer_len: 0,
            total_len: 0,
        }
    }

    pub(crate) fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buffer_len > 0 {
            let need = 64 - self.buffer_len;
            let take = need.min(data.len());
            self.buffer[self.buffer_len..self.buffer_len + take].copy_from_slice(&data[..take]);
            self.buffer_len += take;
            data = &data[take..];
            if self.buffer_len == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buffer_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buffer[..data.len()].copy_from_slice(data);
            self.buffer_len = data.len();
        }
    }

    pub(crate) fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.update(&[0x80]);
        while self.buffer_len != 56 {
            self.update(&[0]);
        }
        self.update(&bit_len.to_be_bytes());
        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let mut a = self.state[0];
        let mut b = self.state[1];
        let mut c = self.state[2];
        let mut d = self.state[3];
        let mut e = self.state[4];
        let mut f = self.state[5];
        let mut g = self.state[6];
        let mut h = self.state[7];
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{:02x}", b);
    }
    out
}

pub(crate) fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex_encode(&hasher.finalize())
}

// ============================================================================
// Identity fingerprints / stable shard request ids
// ============================================================================

/// Non-secret stable account identity. Never returns or stores the license.
/// The raw bearer credential must never be persisted in a checkpoint/job.
pub(crate) fn account_fingerprint(license: &str) -> String {
    format!(
        "acct-{}",
        &sha256_hex(format!("vox-account-v1\u{0}{license}").as_bytes())[..32]
    )
}

/// SHA-256 of the complete original audio file bytes (identity of the input).
pub(crate) fn audio_file_fingerprint(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| format!("open audio for fingerprint: {e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("read audio for fingerprint: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("audio-{}", hex_encode(&hasher.finalize())))
}

/// Fingerprint of the exact PCM input of one logical shard, bound to the
/// effective model/language/slicing version. A different slice (or different
/// input/model/language/version) always gets a different id.
pub(crate) fn shard_input_fingerprint(
    audio_fingerprint: &str,
    model: &str,
    provider: &str,
    language: Option<&str>,
    slicing_version: u32,
    index: usize,
    samples: &[f32],
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"vox-shard-input-v1\0");
    hasher.update(audio_fingerprint.as_bytes());
    hasher.update(b"\0");
    hasher.update(model.as_bytes());
    hasher.update(b"\0");
    hasher.update(provider.as_bytes());
    hasher.update(b"\0");
    hasher.update(language.unwrap_or("").as_bytes());
    hasher.update(b"\0");
    hasher.update(&slicing_version.to_le_bytes());
    hasher.update(&(index as u64).to_le_bytes());
    hasher.update(b"\0");
    for sample in samples {
        hasher.update(&sample.to_le_bytes());
    }
    hex_encode(&hasher.finalize())
}

/// Stable idempotency key for one logical shard of one explicit job attempt.
/// `resume_epoch` is bumped only after an explicit user confirmation that must
/// not reuse incompatible checkpoint ids. Result: `rq-<40 hex>-<index>`,
/// always `[A-Za-z0-9._-]` and <= 64 chars (gateway cleaning contract).
pub(crate) fn shard_request_id(
    job_id: &str,
    resume_epoch: u32,
    index: usize,
    input_fingerprint: &str,
) -> String {
    let material = format!(
        "vox-request-v1\u{0}{job_id}\u{0}{resume_epoch}\u{0}{index}\u{0}{input_fingerprint}"
    );
    let hash = sha256_hex(material.as_bytes());
    format!("rq-{}-{}", &hash[..40], index)
}

// ============================================================================
// Checkpoint document
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub(crate) struct JobFingerprint {
    /// `Some` only for cloud jobs: one-way fingerprint, never the credential.
    pub account: Option<String>,
    pub audio: String,
    pub model: String,
    pub language: Option<String>,
    pub slicing_version: u32,
    #[serde(default)]
    pub provider: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ShardState {
    Pending,
    Completed,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ShardCheckpoint {
    pub index: usize,
    pub request_id: String,
    pub input_fingerprint: String,
    pub state: ShardState,
    #[serde(default)]
    pub result: Option<TranscriptResult>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct JobCheckpoint {
    pub schema_version: u32,
    pub job_id: String,
    pub recording_id: String,
    pub resume_epoch: u32,
    pub fingerprint: JobFingerprint,
    pub chunks_total: usize,
    pub shards: Vec<ShardCheckpoint>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    /// Set when an explicit confirmation safely preserved completed shard
    /// results from this older epoch (result_expired selective reuse). Completed
    /// shards then legitimately keep their original sent request ids.
    #[serde(default)]
    pub reused_from_epoch: Option<u32>,
}

impl JobCheckpoint {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        job_id: &str,
        recording_id: &str,
        resume_epoch: u32,
        fingerprint: JobFingerprint,
        input_fingerprints: &[String],
        request_ids: &[String],
        now: &str,
    ) -> Self {
        let shards = input_fingerprints
            .iter()
            .zip(request_ids.iter())
            .enumerate()
            .map(|(index, (input_fp, request_id))| ShardCheckpoint {
                index,
                request_id: request_id.clone(),
                input_fingerprint: input_fp.clone(),
                state: ShardState::Pending,
                result: None,
                error: None,
                updated_at: now.to_string(),
            })
            .collect();
        Self {
            schema_version: CHECKPOINT_SCHEMA_VERSION,
            job_id: job_id.to_string(),
            recording_id: recording_id.to_string(),
            resume_epoch,
            fingerprint,
            chunks_total: input_fingerprints.len(),
            shards,
            created_at: now.to_string(),
            updated_at: now.to_string(),
            reused_from_epoch: None,
        }
    }

    pub(crate) fn failed_chunk_indexes(&self) -> Vec<usize> {
        self.shards
            .iter()
            .filter(|s| s.state == ShardState::Failed)
            .map(|s| s.index)
            .collect()
    }
}

/// Reason a checkpoint can not be reused. Serialized into the queue job's
/// `pause_reason` only as a stable machine code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResumeBlockReason {
    AccountMismatch,
    AudioMismatch,
    ModelMismatch,
    LanguageMismatch,
    SlicingVersionMismatch,
    CheckpointVersionMismatch,
    CheckpointCorrupt,
    /// Validated checkpoint is older than the safe auto-resume window (or its
    /// created_at is unparsable / implausibly in the future). It is NOT reused
    /// or resent automatically; the job waits for explicit user confirmation.
    CheckpointStale,
    /// The job had a persisted dispatch/attempt marker but its checkpoint is
    /// gone. We cannot prove which shards were already attempted/charged, so
    /// it waits for explicit confirmation (never auto-creates fresh ids).
    CheckpointMissing,
    /// The pinned endpoint / provider / effective model changed after enqueue.
    ServiceMismatch,
    /// Gateway reports 409 idempotency_result_expired: the settled replay
    /// record is gone. Do NOT auto-retry the same id; explicit confirmation
    /// starts a fresh epoch/new id (possible new charge).
    ResultExpired,
}

impl ResumeBlockReason {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::AccountMismatch => "account_mismatch",
            Self::AudioMismatch => "audio_mismatch",
            Self::ModelMismatch => "model_mismatch",
            Self::LanguageMismatch => "language_mismatch",
            Self::SlicingVersionMismatch => "slicing_version_mismatch",
            Self::CheckpointVersionMismatch => "checkpoint_version_mismatch",
            Self::CheckpointCorrupt => "checkpoint_corrupt",
            Self::CheckpointStale => "checkpoint_stale",
            Self::CheckpointMissing => "checkpoint_missing",
            Self::ServiceMismatch => "service_mismatch",
            Self::ResultExpired => "result_expired",
        }
    }

    /// Inverse of `code` for errors reported by the provider at send time.
    pub(crate) fn from_code(code: &str) -> Option<Self> {
        match code {
            "account_mismatch" => Some(Self::AccountMismatch),
            "audio_mismatch" => Some(Self::AudioMismatch),
            "model_mismatch" => Some(Self::ModelMismatch),
            "language_mismatch" => Some(Self::LanguageMismatch),
            "slicing_version_mismatch" => Some(Self::SlicingVersionMismatch),
            "checkpoint_version_mismatch" => Some(Self::CheckpointVersionMismatch),
            "checkpoint_corrupt" => Some(Self::CheckpointCorrupt),
            "checkpoint_stale" => Some(Self::CheckpointStale),
            "checkpoint_missing" => Some(Self::CheckpointMissing),
            "service_mismatch" => Some(Self::ServiceMismatch),
            "result_expired" => Some(Self::ResultExpired),
            _ => None,
        }
    }
}

/// Desktop-side safety window for automatic cloud resume. The gateway retains
/// idempotency records longer (30 days), but the desktop refuses to auto-send
/// a checkpoint it cannot confidently replay for free. Older checkpoints are
/// parked for explicit confirmation instead.
pub(crate) const MAX_AUTO_RESUME_AGE_DAYS: i64 = 7;
/// Clock skew tolerance: a created_at slightly ahead of `now` is still fresh.
/// Anything further in the future is treated as untrustworthy (stale).
pub(crate) const MAX_AUTO_RESUME_FUTURE_SKEW_SECS: i64 = 5 * 60;

/// Pure age policy for a validated cloud checkpoint. `now` is injected so tests
/// are deterministic. Invalid / unparsable timestamps and implausibly-future
/// timestamps are conservatively rejected with `CheckpointStale`; an age over
/// the 7-day window is stale as well. A missing checkpoint is handled by the
/// caller (no old ids/results to expire, so a fresh attempt is safe).
pub(crate) fn checkpoint_age_ok(
    created_at: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(), ResumeBlockReason> {
    let created = match chrono::DateTime::parse_from_rfc3339(created_at.trim()) {
        Ok(value) => value.with_timezone(&chrono::Utc),
        Err(_) => return Err(ResumeBlockReason::CheckpointStale),
    };
    let age_secs = now.signed_duration_since(created).num_seconds();
    if age_secs > MAX_AUTO_RESUME_AGE_DAYS * 24 * 60 * 60 {
        return Err(ResumeBlockReason::CheckpointStale);
    }
    if age_secs < -MAX_AUTO_RESUME_FUTURE_SKEW_SECS {
        return Err(ResumeBlockReason::CheckpointStale);
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) struct CheckpointExpectation<'a> {
    pub job_id: &'a str,
    pub recording_id: &'a str,
    pub fingerprint: &'a JobFingerprint,
    pub input_fingerprints: &'a [String],
    pub request_ids: &'a [String],
}

/// Check that a loaded checkpoint belongs to this exact job/input and that its
/// shard plan still matches the freshly computed plan. Never returns Ok for
/// another account/audio/model/language/slicing version.
pub(crate) fn validate_checkpoint(
    checkpoint: &JobCheckpoint,
    expected: &CheckpointExpectation<'_>,
) -> Result<(), ResumeBlockReason> {
    if checkpoint.schema_version != CHECKPOINT_SCHEMA_VERSION {
        return Err(ResumeBlockReason::CheckpointVersionMismatch);
    }
    if checkpoint.job_id != expected.job_id
        || checkpoint.recording_id != expected.recording_id
        || checkpoint.chunks_total != expected.input_fingerprints.len()
        || checkpoint.shards.len() != expected.input_fingerprints.len()
        || checkpoint.shards.len() != expected.request_ids.len()
    {
        return Err(ResumeBlockReason::CheckpointCorrupt);
    }
    let actual = &checkpoint.fingerprint;
    let wanted = expected.fingerprint;
    if actual.account != wanted.account {
        return Err(ResumeBlockReason::AccountMismatch);
    }
    if actual.audio != wanted.audio {
        return Err(ResumeBlockReason::AudioMismatch);
    }
    if actual.model != wanted.model || actual.provider != wanted.provider {
        return Err(ResumeBlockReason::ModelMismatch);
    }
    if actual.language != wanted.language {
        return Err(ResumeBlockReason::LanguageMismatch);
    }
    if actual.slicing_version != wanted.slicing_version {
        return Err(ResumeBlockReason::SlicingVersionMismatch);
    }
    for (index, shard) in checkpoint.shards.iter().enumerate() {
        if shard.index != index || shard.input_fingerprint != expected.input_fingerprints[index] {
            return Err(ResumeBlockReason::CheckpointCorrupt);
        }
        let id_matches_current = shard.request_id == expected.request_ids[index];
        let preserved_old_id = checkpoint.reused_from_epoch.is_some_and(|old_epoch| {
            shard.state == ShardState::Completed
                && shard.request_id
                    == shard_request_id(
                        expected.job_id,
                        old_epoch,
                        index,
                        &expected.input_fingerprints[index],
                    )
        });
        if !id_matches_current && !preserved_old_id {
            return Err(ResumeBlockReason::CheckpointCorrupt);
        }
        if shard.state == ShardState::Completed && shard.result.is_none() {
            return Err(ResumeBlockReason::CheckpointCorrupt);
        }
    }
    Ok(())
}

// ============================================================================
// Persistence
// ============================================================================

pub(crate) enum CheckpointLoad {
    Missing,
    Valid(JobCheckpoint),
    Corrupt(String),
}

#[derive(Debug, Clone)]
pub(crate) struct CheckpointStore {
    root: PathBuf,
}

fn tmp_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".tmp");
    path.with_file_name(name)
}

/// Atomic JSON write: temp file + fsync + rename (+ best-effort directory
/// fsync). On failure before the rename the previous file is untouched.
pub(crate) fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("path has no parent: {}", path.display()))?;
    fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| format!("serialize: {e}"))?;
    let tmp = tmp_path(path);
    {
        let mut file = File::create(&tmp).map_err(|e| format!("create {}: {e}", tmp.display()))?;
        file.write_all(&bytes)
            .map_err(|e| format!("write {}: {e}", tmp.display()))?;
        file.sync_all()
            .map_err(|e| format!("sync {}: {e}", tmp.display()))?;
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("replace {}: {e}", path.display())
    })?;
    // Directory fsync makes the rename durable on Unix; best effort elsewhere.
    #[cfg(unix)]
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

impl CheckpointStore {
    pub(crate) fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// A job id is normally a UUID. Sanitize anyway so a crafted id can never
    /// escape the checkpoint directory.
    pub(crate) fn path_for(&self, job_id: &str) -> PathBuf {
        let clean: String = job_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            .take(100)
            .collect();
        let name = if clean.is_empty() {
            format!("job-{}", &sha256_hex(job_id.as_bytes())[..16])
        } else {
            clean
        };
        self.root.join(format!("{name}.json"))
    }

    pub(crate) fn load(&self, job_id: &str) -> CheckpointLoad {
        let path = self.path_for(job_id);
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return CheckpointLoad::Missing,
            Err(e) => return CheckpointLoad::Corrupt(format!("read checkpoint: {e}")),
        };
        match serde_json::from_str::<JobCheckpoint>(&raw) {
            Ok(checkpoint) => CheckpointLoad::Valid(checkpoint),
            Err(e) => CheckpointLoad::Corrupt(format!("parse checkpoint: {e}")),
        }
    }

    pub(crate) fn save(&self, checkpoint: &JobCheckpoint) -> Result<(), String> {
        let path = self.path_for(&checkpoint.job_id);
        write_json_atomic(&path, checkpoint)?;
        // NEVER prune by count here: unfinished/unresolved jobs' checkpoints
        // must all be retained (the queue owns terminal/orphan cleanup, after
        // it has durably persisted the terminal job state).
        Ok(())
    }

    /// Job ids whose checkpoint files exist in this store (used by queue-owned
    /// orphan cleanup). Corrupt files still yield their filename stem.
    pub(crate) fn list_job_ids(&self) -> Vec<String> {
        let Ok(read) = fs::read_dir(&self.root) else {
            return Vec::new();
        };
        read.flatten()
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.ends_with(".json") || name.contains(".tmp") || name.contains(".bak") {
                    return None;
                }
                Some(name.trim_end_matches(".json").to_string())
            })
            .collect()
    }

    pub(crate) fn remove(&self, job_id: &str) -> Result<(), String> {
        let path = self.path_for(job_id);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("remove checkpoint: {e}")),
        }
        let _ = fs::remove_file(tmp_path(&path));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fingerprint() -> JobFingerprint {
        JobFingerprint {
            account: Some(account_fingerprint("synthetic-license-value")),
            audio: "audio-deadbeef".to_string(),
            model: "doubao-asr".to_string(),
            language: Some("zh".to_string()),
            slicing_version: 2,
            provider: "remote".to_string(),
        }
    }

    fn plan(n: usize) -> (Vec<String>, Vec<String>) {
        let inputs: Vec<String> = (0..n).map(|i| format!("input-{i}")).collect();
        let ids: Vec<String> = (0..n)
            .map(|i| shard_request_id("job-1", 0, i, &inputs[i]))
            .collect();
        (inputs, ids)
    }

    fn checkpoint() -> JobCheckpoint {
        let (inputs, ids) = plan(3);
        JobCheckpoint::new(
            "job-1",
            "rec-1",
            0,
            fingerprint(),
            &inputs,
            &ids,
            "2026-01-01T00:00:00Z",
        )
    }

    #[test]
    fn sha256_matches_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // Exercises block padding / multi-block update via chunked calls.
        let mut h = Sha256::new();
        h.update(b"abcdbcdecdefdefgefghfghighij");
        h.update(b"hijkijkljklmklmnlmnomnopnopq");
        assert_eq!(
            hex_encode(&h.finalize()),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn shard_request_id_is_stable_and_depends_on_job_epoch_shard_and_input() {
        let a = shard_request_id("job-1", 0, 0, "input-a");
        assert_eq!(a, shard_request_id("job-1", 0, 0, "input-a"));
        assert_ne!(a, shard_request_id("job-1", 0, 1, "input-a"));
        assert_ne!(a, shard_request_id("job-1", 0, 0, "input-b"));
        assert_ne!(a, shard_request_id("job-2", 0, 0, "input-a"));
        assert_ne!(a, shard_request_id("job-1", 1, 0, "input-a"));
        for id in [a.clone(), shard_request_id("job-1", 0, 99999, "input-a")] {
            assert!(id.starts_with("rq-"));
            assert!(id.len() <= 64, "{id}");
            assert!(id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')));
        }
    }

    #[test]
    fn account_fingerprint_is_stable_non_secret_and_distinct_per_account() {
        let fp = account_fingerprint("synthetic-license-A");
        assert_eq!(fp, account_fingerprint("synthetic-license-A"));
        assert_ne!(fp, account_fingerprint("synthetic-license-B"));
        assert!(!fp.contains("synthetic-license-A"));
        assert!(fp.starts_with("acct-"));
    }

    #[test]
    fn shard_input_fingerprint_changes_with_input_model_language_or_version() {
        let base =
            shard_input_fingerprint("audio-1", "m1", "remote", Some("zh"), 2, 0, &[0.1, 0.2]);
        assert_eq!(
            base,
            shard_input_fingerprint("audio-1", "m1", "remote", Some("zh"), 2, 0, &[0.1, 0.2])
        );
        assert_ne!(
            base,
            shard_input_fingerprint("audio-1", "m1", "remote", Some("zh"), 2, 0, &[0.1, 0.3])
        );
        assert_ne!(
            base,
            shard_input_fingerprint("audio-1", "m2", "remote", Some("zh"), 2, 0, &[0.1, 0.2])
        );
        assert_ne!(
            base,
            shard_input_fingerprint("audio-1", "m1", "remote", Some("en"), 2, 0, &[0.1, 0.2])
        );
        assert_ne!(
            base,
            shard_input_fingerprint("audio-1", "m1", "remote", Some("zh"), 3, 0, &[0.1, 0.2])
        );
        assert_ne!(
            base,
            shard_input_fingerprint("audio-1", "m1", "remote", Some("zh"), 2, 1, &[0.1, 0.2])
        );
    }

    #[test]
    fn completed_shards_roundtrip_and_corrupt_file_is_not_reused() {
        let dir = tempfile::tempdir().unwrap();
        let store = CheckpointStore::new(dir.path());
        let mut cp = checkpoint();
        cp.shards[0].state = ShardState::Completed;
        cp.shards[0].result = Some(TranscriptResult {
            text: "第一条".to_string(),
            confidence: None,
            is_partial: false,
            utterances: vec![],
            warnings: vec![],
        });
        cp.shards[2].state = ShardState::Failed;
        cp.shards[2].error = Some("remote_transport".to_string());
        store.save(&cp).unwrap();

        let CheckpointLoad::Valid(loaded) = store.load("job-1") else {
            panic!("checkpoint should load");
        };
        assert_eq!(loaded.shards[0].state, ShardState::Completed);
        assert_eq!(loaded.shards[0].result.as_ref().unwrap().text, "第一条");
        assert_eq!(loaded.shards[1].state, ShardState::Pending);
        assert_eq!(loaded.failed_chunk_indexes(), vec![2]);
        assert!(!dir.path().join("job-1.json.tmp").exists());

        // Corruption must never silently hand back completed shards.
        std::fs::write(store.path_for("job-1"), b"{not json").unwrap();
        assert!(matches!(store.load("job-1"), CheckpointLoad::Corrupt(_)));
    }

    #[test]
    fn every_fingerprint_and_plan_mismatch_is_rejected() {
        let cp = checkpoint();
        let (inputs, ids) = plan(3);
        let fb = fingerprint();
        let ok = CheckpointExpectation {
            job_id: "job-1",
            recording_id: "rec-1",
            fingerprint: &fb,
            input_fingerprints: &inputs,
            request_ids: &ids,
        };
        assert_eq!(validate_checkpoint(&cp, &ok), Ok(()));

        let cases: Vec<(JobFingerprint, ResumeBlockReason)> = vec![
            (
                JobFingerprint {
                    account: Some(account_fingerprint("other-account")),
                    ..fb.clone()
                },
                ResumeBlockReason::AccountMismatch,
            ),
            (
                JobFingerprint {
                    audio: "audio-other".to_string(),
                    ..fb.clone()
                },
                ResumeBlockReason::AudioMismatch,
            ),
            (
                JobFingerprint {
                    model: "other-model".to_string(),
                    ..fb.clone()
                },
                ResumeBlockReason::ModelMismatch,
            ),
            (
                JobFingerprint {
                    language: Some("en".to_string()),
                    ..fb.clone()
                },
                ResumeBlockReason::LanguageMismatch,
            ),
            (
                JobFingerprint {
                    slicing_version: 3,
                    ..fb.clone()
                },
                ResumeBlockReason::SlicingVersionMismatch,
            ),
            (
                JobFingerprint {
                    provider: "local".to_string(),
                    ..fb.clone()
                },
                ResumeBlockReason::ModelMismatch,
            ),
        ];
        for (other, expected) in cases {
            let exp = CheckpointExpectation {
                fingerprint: &other,
                ..ok
            };
            assert_eq!(validate_checkpoint(&cp, &exp), Err(expected));
        }

        let other_inputs = vec!["x".to_string(), inputs[1].clone(), inputs[2].clone()];
        assert_eq!(
            validate_checkpoint(
                &cp,
                &CheckpointExpectation {
                    input_fingerprints: &other_inputs,
                    ..ok
                }
            ),
            Err(ResumeBlockReason::CheckpointCorrupt)
        );
        let other_ids = vec!["rq-x".to_string(), ids[1].clone(), ids[2].clone()];
        assert_eq!(
            validate_checkpoint(
                &cp,
                &CheckpointExpectation {
                    request_ids: &other_ids,
                    ..ok
                }
            ),
            Err(ResumeBlockReason::CheckpointCorrupt)
        );
        let mut old_schema = checkpoint();
        old_schema.schema_version = CHECKPOINT_SCHEMA_VERSION + 1;
        assert_eq!(
            validate_checkpoint(&old_schema, &ok),
            Err(ResumeBlockReason::CheckpointVersionMismatch)
        );
    }

    #[test]
    fn atomic_write_keeps_previous_checkpoint_when_serialization_fails() {
        let dir = tempfile::tempdir().unwrap();
        let store = CheckpointStore::new(dir.path());
        let mut cp = checkpoint();
        cp.shards[0].state = ShardState::Completed;
        cp.shards[0].result = Some(TranscriptResult {
            text: "old".to_string(),
            confidence: None,
            is_partial: false,
            utterances: vec![],
            warnings: vec![],
        });
        store.save(&cp).unwrap();

        // Force the rename target to be a non-empty directory so rename fails.
        let path = store.path_for("job-1");
        let blocker = dir.path().join("blocker_dir");
        std::fs::create_dir(&blocker).unwrap();
        std::fs::write(blocker.join("keep"), b"x").unwrap();
        assert!(write_json_atomic(&blocker, &cp).is_err());
        assert!(blocker.join("keep").is_file(), "target directory untouched");

        // The valid checkpoint still loads after the failed write.
        match store.load("job-1") {
            CheckpointLoad::Valid(loaded) => {
                assert_eq!(loaded.shards[0].state, ShardState::Completed)
            }
            _ => panic!("previous valid checkpoint must stay readable"),
        }
        assert_eq!(path, dir.path().join("job-1.json"));
    }

    #[test]
    fn checkpoint_files_are_bounded_by_count() {
        let dir = tempfile::tempdir().unwrap();
        let store = CheckpointStore::new(dir.path());
        for i in 0..(MAX_CHECKPOINT_JOBS + 8) {
            let cp = JobCheckpoint::new(
                &format!("job-{i}"),
                "rec",
                0,
                fingerprint(),
                &["in".to_string()],
                &[format!("rq-{i}")],
                "2026-01-01T00:00:00Z",
            );
            store.save(&cp).unwrap();
        }
        let count = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(
            count,
            MAX_CHECKPOINT_JOBS + 8,
            "unfinished checkpoints must never be evicted by count (got {count} files)"
        );
        // Only explicit (queue terminal/orphan) cleanup removes them.
        store.remove("job-0").unwrap();
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            MAX_CHECKPOINT_JOBS + 7
        );
    }

    #[test]
    fn cloud_checkpoint_age_policy_is_seven_days_and_conservative_on_bad_timestamps() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-19T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let stamp = |secs_ago: i64| (now - chrono::Duration::seconds(secs_ago)).to_rfc3339();

        // Fresh (including exactly at the 7-day boundary).
        assert_eq!(checkpoint_age_ok(&stamp(0), now), Ok(()));
        assert_eq!(checkpoint_age_ok(&stamp(24 * 60 * 60), now), Ok(()));
        assert_eq!(
            checkpoint_age_ok(&stamp(MAX_AUTO_RESUME_AGE_DAYS * 24 * 60 * 60), now),
            Ok(())
        );
        // One second past the window -> stale.
        assert_eq!(
            checkpoint_age_ok(&stamp(MAX_AUTO_RESUME_AGE_DAYS * 24 * 60 * 60 + 1), now),
            Err(ResumeBlockReason::CheckpointStale)
        );
        assert_eq!(
            checkpoint_age_ok(&stamp(30 * 24 * 60 * 60), now),
            Err(ResumeBlockReason::CheckpointStale)
        );
        // Slight clock skew (within tolerance) is still fresh; far future is not.
        assert_eq!(
            checkpoint_age_ok(&(now + chrono::Duration::seconds(60)).to_rfc3339(), now),
            Ok(())
        );
        assert_eq!(
            checkpoint_age_ok(&(now + chrono::Duration::hours(1)).to_rfc3339(), now),
            Err(ResumeBlockReason::CheckpointStale)
        );
        // Unparsable / empty timestamps are conservatively stale (never fresh).
        for bad in ["", "not-a-date", "2026-99-99T99:99:99Z"] {
            assert_eq!(
                checkpoint_age_ok(bad, now),
                Err(ResumeBlockReason::CheckpointStale),
                "bad timestamp {bad:?} must be stale"
            );
        }
    }
}
