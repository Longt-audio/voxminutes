// audio/transcription/provider.rs
//
// Defines the unified TranscriptionProvider trait and common types for all
// transcription engines (Whisper, Parakeet, future providers).

use async_trait::async_trait;

// ============================================================================
// TRANSCRIPTION PROVIDER TRAIT & ERROR TYPES
// ============================================================================

/// Granular error types for transcription operations
#[derive(Debug, Clone)]
pub enum TranscriptionError {
    ModelNotLoaded,
    AudioTooShort {
        samples: usize,
        minimum: usize,
    },
    EngineFailed(String),
    UnsupportedLanguage(String),
    /// Structured HTTP failure from the metered remote batch gateway.
    /// `code` is the gateway's stable machine error type (`error.type`), when
    /// present. HTTP status drives retry decisions: 408/425/429/5xx are safe to
    /// retry with the SAME logical request id, while 400/401/402/403/409/413
    /// are terminal for that id.
    RemoteHttp {
        status: u16,
        code: Option<String>,
        message: String,
    },
    /// Transport / response-decoding failure (timeout, reset, truncated body,
    /// malformed JSON). Safe to retry later with the same request id.
    RemoteTransport(String),
    /// The pinned account/service binding changed between validation and the
    /// actual send. The payload is the stable ResumeBlockReason code
    /// (`account_mismatch` / `service_mismatch`). Never retried.
    RemoteBindingChanged(String),
}

/// Immutable, in-memory remote call configuration validated against the live
/// environment right before a request is sent. `license` is never persisted or
/// logged. It is only handed to RemoteAsrProvider for the duration of a run so
/// the request uses the exact base/credential that was verified.
#[derive(Debug, Clone)]
pub struct PinnedRemoteConfig {
    /// e.g. `https://gateway.example/v1` (no trailing slash required).
    pub api_base: String,
    /// One-way fingerprint of `license`.
    pub account_fingerprint: String,
    /// In-memory credential snapshot for this run only.
    pub license: String,
}

impl TranscriptionError {
    /// Gateway 409 `idempotency_result_expired`: the settled replay record
    /// exceeded retention. Caller must NOT auto-retry the same request id
    /// (possible new charge); it parks for explicit confirmation instead.
    pub fn is_idempotency_result_expired(&self) -> bool {
        match self {
            Self::RemoteHttp {
                status,
                code,
                message,
            } => {
                *status == 409
                    && (code.as_deref() == Some("idempotency_result_expired")
                        || message.contains("idempotency_result_expired"))
            }
            _ => false,
        }
    }

    /// Whether automatically retrying the SAME logical request (same
    /// `x-vox-request-id`) may make sense without user action.
    pub fn retryable(&self) -> bool {
        match self {
            Self::RemoteHttp { status, .. } => {
                *status == 408 || *status == 425 || *status == 429 || (500..=599).contains(status)
            }
            Self::RemoteTransport(_) => true,
            Self::RemoteBindingChanged(_) => false,
            // Legacy/local engines: keep the previous "retry once" behaviour.
            Self::EngineFailed(_) => true,
            Self::ModelNotLoaded | Self::AudioTooShort { .. } | Self::UnsupportedLanguage(_) => {
                false
            }
        }
    }

    /// HTTP status for remote errors (used for structured logging / telemetry
    /// without ever logging transcript content).
    pub fn remote_status(&self) -> Option<u16> {
        match self {
            Self::RemoteHttp { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// Content-free error class for logs and persisted error summaries.
    pub fn error_category(&self) -> &'static str {
        match self {
            Self::ModelNotLoaded => "model_not_loaded",
            Self::AudioTooShort { .. } => "audio_too_short",
            Self::UnsupportedLanguage(_) => "unsupported_language",
            Self::EngineFailed(_) => "engine_failed",
            Self::RemoteTransport(_) => "remote_transport",
            Self::RemoteBindingChanged(code) => match code.as_str() {
                "account_mismatch" => "account_mismatch",
                "service_mismatch" => "service_mismatch",
                _ => "remote_binding_changed",
            },
            Self::RemoteHttp { status, code, .. } => {
                if let Some(code) = code {
                    match code.as_str() {
                        "quota_exceeded" | "insufficient_balance" => return "remote_balance",
                        "idempotency_conflict" => return "remote_conflict",
                        "rate_limited" | "too_many_jobs" => return "remote_rate_limited",
                        "invalid_auth" | "account_disabled" | "unauthorized" => {
                            return "remote_auth"
                        }
                        _ => {}
                    }
                }
                match status {
                    401 | 403 => "remote_auth",
                    402 => "remote_balance",
                    408 => "remote_timeout",
                    409 => "remote_conflict",
                    413 => "remote_payload_too_large",
                    429 => "remote_rate_limited",
                    500..=599 => "remote_upstream",
                    _ => "remote_rejected",
                }
            }
        }
    }
}

impl std::fmt::Display for TranscriptionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ModelNotLoaded => write!(f, "No transcription model is loaded"),
            Self::AudioTooShort { samples, minimum } => write!(
                f,
                "Audio too short: {} samples (minimum {})",
                samples, minimum
            ),
            Self::EngineFailed(msg) => write!(f, "Transcription engine failed: {}", msg),
            Self::UnsupportedLanguage(lang) => {
                write!(f, "Language '{}' is not supported by this provider", lang)
            }
            Self::RemoteHttp {
                status,
                code,
                message,
            } => match code {
                Some(code) => write!(f, "Remote ASR HTTP {} ({}): {}", status, code, message),
                None => write!(f, "Remote ASR HTTP {}: {}", status, message),
            },
            Self::RemoteTransport(message) => {
                write!(f, "Remote ASR transport failed: {}", message)
            }
            Self::RemoteBindingChanged(code) => {
                write!(f, "Remote ASR account/service binding changed ({})", code)
            }
        }
    }
}

impl std::error::Error for TranscriptionError {}

/// 分句（含说话人）：上游返回分句级结果时逐句给出（豆包录音文件识别等）。
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct TranscriptUtterance {
    pub text: String,
    /// 分句在本次上传音频内的起始/结束毫秒偏移
    pub start_ms: i64,
    pub end_ms: i64,
    /// 说话人匿名编号（"1"/"2"/…；无说话人分离能力时为空串）
    pub speaker: String,
}

/// Unified transcription result across all providers
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TranscriptResult {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub confidence: Option<f32>, // None if provider doesn't support confidence scores
    #[serde(default)]
    pub is_partial: bool,
    /// 分句级结果（含说话人）。空表示上游未返回分句信息。
    #[serde(default)]
    pub utterances: Vec<TranscriptUtterance>,
    /// 上游给出的**用户可见告警**（内容风控部分拦截、档位降级、语言提示被拒…）。
    /// 由网关随响应下发；离线识别会把它们汇总后展示给用户，避免把「结果不完整」
    /// 误当成软件故障（2026-09-22 用户要求）。
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Trait for transcription providers (Whisper, Parakeet, future providers)
#[async_trait]
pub trait TranscriptionProvider: Send + Sync {
    /// Transcribe audio samples to text
    ///
    /// # Arguments
    /// * `audio` - Audio samples (16kHz mono, f32 format)
    /// * `language` - Optional language hint (e.g., "en", "es", "fr")
    ///
    /// # Returns
    /// * `TranscriptResult` with text, optional confidence, and partial flag
    async fn transcribe(
        &self,
        audio: Vec<f32>,
        language: Option<String>,
    ) -> std::result::Result<TranscriptResult, TranscriptionError>;

    /// Transcribe one logical shard using an explicit, stable idempotency
    /// request id (sent as `x-vox-request-id` by the remote provider).
    ///
    /// Retries / recording pauses / process restarts of the same shard must
    /// pass the same id so the metered gateway can replay a settled result
    /// without charging again. Providers that are not billed per request can
    /// ignore the id (default implementation forwards to `transcribe`).
    async fn transcribe_with_request_id(
        &self,
        audio: Vec<f32>,
        language: Option<String>,
        request_id: Option<&str>,
    ) -> std::result::Result<TranscriptResult, TranscriptionError> {
        let _ = request_id;
        self.transcribe(audio, language).await
    }

    /// Remote-only: transcribe with an explicit id and pinned in-memory
    /// endpoint/license whose account/service binding was just validated. The
    /// remote provider re-checks the live fingerprint/base immediately before
    /// sending and uses this pinned config for the request. Non-remote
    /// providers ignore `pinned` and fall back to `transcribe_with_request_id`.
    async fn transcribe_pinned(
        &self,
        audio: Vec<f32>,
        language: Option<String>,
        request_id: Option<&str>,
        pinned: Option<&PinnedRemoteConfig>,
    ) -> std::result::Result<TranscriptResult, TranscriptionError> {
        let _ = pinned;
        self.transcribe_with_request_id(audio, language, request_id)
            .await
    }

    /// Check if a model is currently loaded
    async fn is_model_loaded(&self) -> bool;

    /// Get the name of the currently loaded model
    async fn get_current_model(&self) -> Option<String>;

    /// Get the provider name (for logging/debugging)
    fn provider_name(&self) -> &'static str;

    /// Set context for the next transcription call (used by streaming providers
    /// to emit partial results with correct metadata). Default no-op.
    fn set_chunk_context(
        &self,
        _sequence_id: u64,
        _chunk_start_time: f64,
        _audio_start_time: f64,
        _audio_end_time: f64,
        _duration: f64,
    ) {
    }

    /// Downcast helper for provider-specific operations (e.g. X-ASR streaming).
    /// Default panics — only override if your provider needs direct access.
    fn as_any(&self) -> &dyn std::any::Any {
        panic!("as_any not implemented for this provider")
    }
}
