// audio/transcription/remote_asr_provider.rs
//
// Remote ASR provider —— 走开发者网关的 OpenAI 兼容端点：
//   POST {server_url}/v1/audio/transcriptions  (multipart: file + language)
// 客户端只带 Authorization: Bearer <license>，不接触上游 API key。
// 网关负责鉴权、路由到真实 ASR 上游、计量、扣积分。

use async_trait::async_trait;
use log::info;
use std::sync::Arc;

use super::provider::{
    PinnedRemoteConfig, TranscriptResult, TranscriptionError, TranscriptionProvider,
};

/// Context for the current chunk being transcribed (kept for API compatibility
/// with the streaming call sites in `engine.rs`).
pub struct ChunkContext {
    pub sequence_id: u64,
    pub chunk_start_time: f64,
    pub audio_start_time: f64,
    pub audio_end_time: f64,
    pub duration: f64,
}

pub struct RemoteAsrProvider {
    endpoint: String,
    model_name: String,
    chunk_context: Arc<std::sync::Mutex<Option<ChunkContext>>>,
    // Test-only: use a no_proxy HTTP client to reach an in-process localhost
    // gateway. Production behavior (Client::new) is unchanged.
    #[cfg(test)]
    bypass_proxy: bool,
}

/// Encode 16kHz mono f32 samples as a 16-bit PCM WAV (44-byte header).
fn encode_wav_16k(samples: &[f32]) -> Vec<u8> {
    let data_size = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_size as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_size).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&16000u32.to_le_bytes());
    out.extend_from_slice(&32000u32.to_le_bytes()); // byte rate
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_size.to_le_bytes());
    for &s in samples {
        let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

impl RemoteAsrProvider {
    pub fn new(endpoint: String, model_name: String) -> Self {
        Self {
            endpoint: endpoint.trim_end_matches('/').to_string(),
            model_name,
            chunk_context: Arc::new(std::sync::Mutex::new(None)),
            #[cfg(test)]
            bypass_proxy: false,
        }
    }

    #[cfg(test)]
    pub fn new_local_mock(endpoint: String, model_name: String) -> Self {
        let mut provider = Self::new(endpoint, model_name);
        provider.bypass_proxy = true;
        provider
    }

    fn http_client(&self) -> reqwest::Client {
        #[cfg(test)]
        if self.bypass_proxy {
            return reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap_or_else(|_| reqwest::Client::new());
        }
        reqwest::Client::new()
    }

    pub fn new_streaming(
        endpoint: String,
        model_name: String,
        _partial_emitter: Arc<dyn Fn(&str, bool) + Send + Sync>,
        chunk_context: Arc<std::sync::Mutex<Option<ChunkContext>>>,
    ) -> Self {
        let mut provider = Self::new(endpoint, model_name);
        provider.chunk_context = chunk_context;
        provider
    }

    /// 网关健康检查（/health 无需鉴权）。
    pub async fn check_health(&self) -> bool {
        check_remote_asr_health(&self.endpoint).await
    }

    pub async fn detect_model_name(&self) -> String {
        self.model_name.clone()
    }

    pub async fn create_with_model_detection(
        endpoint: &str,
        configured_model: &str,
        _is_streaming: bool,
    ) -> Result<Self, String> {
        Ok(Self::new(
            endpoint.to_string(),
            configured_model.to_string(),
        ))
    }
}

#[async_trait]
impl TranscriptionProvider for RemoteAsrProvider {
    async fn transcribe(
        &self,
        audio: Vec<f32>,
        language: Option<String>,
    ) -> Result<TranscriptResult, TranscriptionError> {
        self.transcribe_with_request_id(audio, language, None).await
    }

    async fn transcribe_with_request_id(
        &self,
        audio: Vec<f32>,
        language: Option<String>,
        request_id: Option<&str>,
    ) -> Result<TranscriptResult, TranscriptionError> {
        self.transcribe_pinned(audio, language, request_id, None)
            .await
    }

    async fn transcribe_pinned(
        &self,
        audio: Vec<f32>,
        language: Option<String>,
        request_id: Option<&str>,
        pinned: Option<&PinnedRemoteConfig>,
    ) -> Result<TranscriptResult, TranscriptionError> {
        // ONE config snapshot for enabled validation, pinned binding check and
        // the actual send. Config transactions block this read until commit, so
        // endpoint/model/license cannot come from different versions.
        let snapshot = crate::audio::retranscription::active_remote_snapshot();
        if !snapshot.remote_enabled || snapshot.credential_conflict {
            return Err(TranscriptionError::EngineFailed(
                crate::audio::transcription::REMOTE_SERVICE_DISABLED_ERROR.to_string(),
            ));
        }
        let request_id = resolve_request_id(request_id)?;
        let (api_base, license) = match pinned {
            Some(pinned) => {
                if let Some(code) = pinned_config_mismatch(
                    pinned,
                    &snapshot.api_base,
                    &snapshot.account_fingerprint,
                ) {
                    return Err(TranscriptionError::RemoteBindingChanged(code.to_string()));
                }
                (
                    snapshot.api_base.trim_end_matches('/').to_string(),
                    snapshot.license.clone(),
                )
            }
            None => {
                if snapshot.api_base.is_empty() {
                    return Err(TranscriptionError::EngineFailed(
                        "远程服务未配置（缺少服务器地址）".to_string(),
                    ));
                }
                (snapshot.api_base.clone(), snapshot.license.clone())
            }
        };
        if license.is_empty() {
            return Err(TranscriptionError::EngineFailed(
                "远程服务未配置（缺少授权码）".to_string(),
            ));
        }
        let input_audio_ms = audio.len() as f64 * 1000.0 / 16000.0;

        let wav = encode_wav_16k(&audio);
        let part = reqwest::multipart::Part::bytes(wav)
            .file_name("audio.wav")
            .mime_str("audio/wav")
            .map_err(|e| TranscriptionError::EngineFailed(e.to_string()))?;

        let mut form = reqwest::multipart::Form::new()
            .text("model", self.model_name.clone())
            .part("file", part);
        if let Some(lang) = language {
            if !lang.is_empty() && lang != "auto" {
                form = form.text("language", lang);
            }
        }

        let client = self.http_client();
        let resp = client
            .post(format!("{}/audio/transcriptions", api_base))
            .bearer_auth(&license)
            // 任务会话（2026-09-22）：一次离线重识别的全部 chunk 归入同一个任务，
            // 用户中心显示为「一次离线识别 · 语音识别」。见 src/task_session.rs。
            .header("x-vox-session", crate::task_session::current_session())
            // 请求 id（2026-09-22）：网关按 (用户, 请求 id) 去重，超时重发不再重复扣费。
            // 2026-12: 该 id 现在是「逻辑分片的稳定幂等键」：同一分片的重试/录音
            // 打断/进程重启必须传同一个（由 retranscription checkpoint 派生并持久化）；
            // 新任务/新分片/新输入派生新 id。无显式 id 的旧调用点仍生成一次性 id。
            .header("x-vox-request-id", request_id)
            .multipart(form)
            // 离线重识别的异步模型（豆包录音识别 / qwen filetrans）单任务可能
            // 需要 1~2 分钟（qwen filetrans 实测 63s 音频 ≈104s），而客户端会把
            // 最长 600s 的语音合成 1 个 chunk → qwen 约需 1000s。60s 超时会中途
            // 掐断（「卡在十几%不动」+ 结果丢失），10 分钟对长录音仍不够。
            // 放宽到 20 分钟，与网关侧轮询上限（qwen 20 分钟 / 豆包 5 分钟）对齐。
            .timeout(std::time::Duration::from_secs(1200))
            .send()
            .await
            .map_err(|e| {
                TranscriptionError::RemoteTransport(format!("远程 ASR 请求失败: {}", e))
            })?;

        let status = resp.status();
        if !status.is_success() {
            let detail = resp.text().await.unwrap_or_default();
            let (code, message) = parse_gateway_error(&detail);
            // 只记状态/类别/模型/时长，不记响应正文（不论成功失败）。
            log::warn!(
                "远程 ASR 请求失败: status={} code={} model={} audio_ms={:.0}",
                status.as_u16(),
                code.as_deref().unwrap_or("unknown"),
                self.model_name,
                input_audio_ms
            );
            return Err(TranscriptionError::RemoteHttp {
                status: status.as_u16(),
                code,
                message,
            });
        }

        let json: serde_json::Value = resp.json().await.map_err(|e| {
            TranscriptionError::RemoteTransport(format!("远程 ASR 响应解析失败: {}", e))
        })?;

        let text = json
            .get("text")
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .to_string();

        // 分句级结果（含说话人）：豆包录音文件识别等返回 utterances 数组
        let utterances: Vec<super::provider::TranscriptUtterance> = json
            .get("utterances")
            .and_then(|u| u.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|u| {
                        let text = u.get("text")?.as_str()?.to_string();
                        if text.trim().is_empty() {
                            return None;
                        }
                        Some(super::provider::TranscriptUtterance {
                            text,
                            start_ms: u.get("start_ms").and_then(|v| v.as_i64()).unwrap_or(0),
                            end_ms: u.get("end_ms").and_then(|v| v.as_i64()).unwrap_or(0),
                            speaker: u
                                .get("speaker")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        // 上游用户可见告警（内容风控部分拦截 / 档位降级 / 语言提示被拒）。
        // 网关随响应下发；这里原样透传给重识别流程汇总展示 —— 让用户知道「结果不完整
        // 是上游内容策略，不是软件坏了」。
        let warnings: Vec<String> = json
            .get("warnings")
            .and_then(|w| w.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|w| w.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        for w in &warnings {
            let _ = w;
        }
        if !warnings.is_empty() {
            log::warn!(
                "⚠️ 远程 ASR 上游告警: count={} model={}",
                warnings.len(),
                self.model_name
            );
        }

        // 只记长度/模型/时长，绝不记正文（包括首尾摘录）：日志可能随反馈上传。
        // 保留这条 INFO 是为了排查「结果长度异常/为空」，字数和 utterance 数足够。
        {
            info!(
                "📝 远程 ASR 响应 (model={}): chars={} utterances={} audio_ms={:.0}",
                self.model_name,
                text.chars().count(),
                utterances.len(),
                input_audio_ms
            );
        }

        Ok(TranscriptResult {
            text,
            confidence: None,
            is_partial: false,
            utterances,
            warnings,
        })
    }

    async fn is_model_loaded(&self) -> bool {
        crate::audio::transcription::is_remote_asr_configured()
    }

    async fn get_current_model(&self) -> Option<String> {
        Some(self.model_name.clone())
    }

    fn provider_name(&self) -> &'static str {
        "Remote ASR"
    }

    fn set_chunk_context(
        &self,
        sequence_id: u64,
        chunk_start_time: f64,
        audio_start_time: f64,
        audio_end_time: f64,
        duration: f64,
    ) {
        if let Ok(mut ctx) = self.chunk_context.lock() {
            *ctx = Some(ChunkContext {
                sequence_id,
                chunk_start_time,
                audio_start_time,
                audio_end_time,
                duration,
            });
        }
    }
}

/// Pick the idempotency key for this call. A supplied id (persisted by the
/// queue checkpoint for a logical shard) is sent unchanged on every retry; only
/// callers that do not supply one get a fresh one-off id. Invalid supplied
/// values are rejected rather than silently rewritten by the gateway (which
/// could collide after its 64-char truncation).
fn resolve_request_id(request_id: Option<&str>) -> Result<String, TranscriptionError> {
    match request_id {
        Some(id) if crate::task_session::is_valid_request_id(id) => Ok(id.to_string()),
        Some(id) => {
            log::warn!(
                "远程 ASR 收到非法请求编号（len={}），拒绝发起请求",
                id.len()
            );
            Err(TranscriptionError::EngineFailed(
                "Invalid idempotency request id".to_string(),
            ))
        }
        None => Ok(crate::task_session::new_request_id()),
    }
}

/// Pre-send validation of the pinned in-memory config against the CURRENT
/// gateway base and account fingerprint. Returns the ResumeBlockReason code.
fn pinned_config_mismatch(
    pinned: &PinnedRemoteConfig,
    current_api_base: &str,
    current_account_fingerprint: &str,
) -> Option<&'static str> {
    if current_api_base.trim_end_matches('/') != pinned.api_base.trim_end_matches('/') {
        return Some("service_mismatch");
    }
    if current_account_fingerprint != pinned.account_fingerprint {
        return Some("account_mismatch");
    }
    None
}

/// Parse the gateway's `{ "error": { "message": ..., "type": ..., "code": ... } }`
/// (or a string `error`). Returns `(machine code, human message)`.
/// Never logs the body: gateway error details can echo upstream content.
fn parse_gateway_error(body: &str) -> (Option<String>, String) {
    let truncated = |s: &str| -> String {
        let mut out: String = s.chars().take(300).collect();
        if s.chars().count() > 300 {
            out.push('…');
        }
        out
    };
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(body) {
        let error = json.get("error");
        let code = error
            .and_then(|e| {
                e.get("type")
                    .or_else(|| e.get("code"))
                    .and_then(|v| v.as_str())
            })
            .map(str::to_string);
        let message = error
            .and_then(|e| {
                e.get("message")
                    .and_then(|v| v.as_str())
                    .or_else(|| e.as_str())
            })
            .map(str::to_string)
            .or_else(|| {
                json.get("message")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| truncated(body));
        return (code, truncated(&message));
    }
    (None, truncated(body))
}

#[cfg(test)]
mod remote_gate_tests {
    use super::*;

    #[tokio::test]
    async fn batch_asr_refuses_before_network_when_remote_disabled() {
        let _guard = crate::audio::transcription::engine::lock_remote_enabled_for_test();
        crate::audio::transcription::set_remote_enabled(false);
        let provider =
            RemoteAsrProvider::new("http://127.0.0.1:9/v1".to_string(), "unused".to_string());
        let result = provider.transcribe(vec![0.0; 160], None).await;
        match result {
            Err(TranscriptionError::EngineFailed(message)) => {
                assert!(message.contains("远程服务已关闭"), "实际错误：{message}")
            }
            Err(other) => panic!("预期关闭错误，实际：{other:?}"),
            Ok(_) => panic!("关闭远程服务后批量 ASR 不得发起请求"),
        }
    }

    #[test]
    fn supplied_logical_shard_request_id_is_forwarded_unchanged() {
        // The provider sends this exact value in the x-vox-request-id header.
        let stable = "rq-stable-shard-2";
        assert_eq!(resolve_request_id(Some(stable)).unwrap(), stable);
        // Missing id (legacy direct call) keeps the old one-off behaviour.
        let auto = resolve_request_id(None).unwrap();
        assert!(auto.starts_with("rq-"));
        assert!(crate::task_session::is_valid_request_id(&auto));
        assert_ne!(auto, resolve_request_id(None).unwrap());
        // Invalid supplied id is rejected, never silently rewritten.
        assert!(resolve_request_id(Some("bad id")).is_err());
        assert!(resolve_request_id(Some("")).is_err());
    }

    #[test]
    fn pinned_remote_config_revalidates_current_base_and_account_before_send() {
        let pinned = PinnedRemoteConfig {
            api_base: "https://gw.example/v1".to_string(),
            account_fingerprint: "acct-A".to_string(),
            license: "synthetic-license".to_string(),
        };
        assert_eq!(
            pinned_config_mismatch(&pinned, "https://gw.example/v1/", "acct-A"),
            None
        );
        assert_eq!(
            pinned_config_mismatch(&pinned, "https://other.example/v1", "acct-A"),
            Some("service_mismatch")
        );
        assert_eq!(
            pinned_config_mismatch(&pinned, "https://gw.example/v1", "acct-B"),
            Some("account_mismatch")
        );
        let err = TranscriptionError::RemoteBindingChanged("account_mismatch".to_string());
        assert!(!err.retryable());
        assert_eq!(err.error_category(), "account_mismatch");
    }

    #[test]
    fn gateway_error_body_is_parsed_and_classified_without_content_logging() {
        let (code, message) =
            parse_gateway_error(r#"{"error":{"type":"quota_exceeded","message":"余额不足"}}"#);
        assert_eq!(code.as_deref(), Some("quota_exceeded"));
        assert_eq!(message, "余额不足");
        let err = TranscriptionError::RemoteHttp {
            status: 402,
            code,
            message,
        };
        assert!(!err.retryable(), "余额不足不得自动重试");
        assert_eq!(err.error_category(), "remote_balance");
        assert_eq!(err.remote_status(), Some(402));
    }

    #[test]
    fn retry_classification_matches_gateway_contract() {
        for status in [408u16, 425, 429, 500, 502, 503, 504] {
            let err = TranscriptionError::RemoteHttp {
                status,
                code: None,
                message: String::new(),
            };
            assert!(err.retryable(), "HTTP {status} should be retryable");
        }
        for status in [400u16, 401, 402, 403, 409, 413, 422] {
            let err = TranscriptionError::RemoteHttp {
                status,
                code: None,
                message: String::new(),
            };
            assert!(
                !err.retryable(),
                "HTTP {status} must be terminal for this id"
            );
        }
        assert!(TranscriptionError::RemoteTransport("timeout".into()).retryable());
        let conflict = TranscriptionError::RemoteHttp {
            status: 409,
            code: Some("idempotency_conflict".into()),
            message: String::new(),
        };
        assert_eq!(conflict.error_category(), "remote_conflict");
        let auth = TranscriptionError::RemoteHttp {
            status: 401,
            code: None,
            message: String::new(),
        };
        assert_eq!(auth.error_category(), "remote_auth");
    }
}

/// 健康检查：真实 HTTP 探测用户配置的网关 /health 端点，不上传任何音频。
pub async fn check_remote_asr_health(endpoint: &str) -> bool {
    let client = reqwest::Client::new();
    let url = crate::audio::transcription::remote_health_url(endpoint);
    match client
        .get(&url)
        .timeout(std::time::Duration::from_secs(5))
        .send()
        .await
    {
        Ok(resp) => resp.status().is_success(),
        Err(_) => false,
    }
}
