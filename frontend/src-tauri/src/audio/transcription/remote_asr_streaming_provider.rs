// audio/transcription/remote_asr_streaming_provider.rs
//
// 远程「流式」ASR provider：客户端通过 WebSocket 连网关 /v1/audio/realtime-asr，
// 持续喂 PCM16 音频，逐段收 partial / final 文本（真·实时，非 VAD 分段上传）。
// 网关负责桥接到上游（百炼 realtime WebSocket / MiMo SSE）。
//
// 文本处理统一走 flow.rs 流式管线（停顿分段 + 翻译窗口 + 草稿翻译）；
// 本文件只负责传输与重连，不再做任何句界/分段决策。

use super::provider::{TranscriptResult, TranscriptionError, TranscriptionProvider};
use crate::audio::AudioChunk;
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use log::{info, warn};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tauri::{AppHandle, Emitter, Runtime};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

static REMOTE_STREAM_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// 音频测试模式：测试会话免计费（网关 free=1，仍记用量流水、消耗显示 0）。
/// audio_test.rs 在测试开始前置位、停止/退出时复位；录音路径不受影响。
static ASR_FREE_BILLING: AtomicBool = AtomicBool::new(false);

pub fn set_asr_free_billing(v: bool) {
    ASR_FREE_BILLING.store(v, Ordering::Relaxed);
}

pub fn reset_remote_stream_sequence() {
    REMOTE_STREAM_SEQUENCE.store(0, Ordering::SeqCst);
}

/// 热切换对齐用：读/写当前序列号（与其它流式计数器统一到较大值，避免换引擎后撞 sequence_id）。
pub fn current_remote_stream_sequence() -> u64 {
    REMOTE_STREAM_SEQUENCE.load(Ordering::SeqCst)
}

pub fn set_remote_stream_sequence(v: u64) {
    REMOTE_STREAM_SEQUENCE.store(v, Ordering::SeqCst);
}

// ── 断线重连 / 读看门狗参数（2026-09-24）────────────────────────────────────
//
// 背景（2026-09-23 生产事故）：跨境下行链路 stall 18~30s，字幕冻结到用户停止录音。
// 原实现的两个问题：
//   ① 「连续 3 次重连失败就放弃整场」——18~30s 的抖动里，重连很可能连试 3 次都失败
//      （每次 connect 还可能挂在半死链路上），于是把「冻结后自愈」变成「整场不再出字」；
//   ② connect / close 都没有超时 —— 半死链路里重连本身就能挂到 OS TCP 超时（几十秒）。
/// 单次连接建立的上限（预检 `probe_streaming_channel` 早就用了 10s，运行时路径一直漏了）
const CONNECT_TIMEOUT_SECS: u64 = 10;
/// 关闭连接的上限（半死链路上 close 也可能挂在发送缓冲上）
const CLOSE_TIMEOUT_SECS: u64 = 3;
/// 读看门狗：超过这么久没有任何下行帧 → 判连接假死。网关每 5s 发一次应用层心跳
/// + 每 10s 一个 WS 原生 ping，15s ≈ 连丢 3 次心跳。
const IDLE_TIMEOUT_SECS: u64 = 15;
/// 退避档位（毫秒），超界后封顶 10s
const BACKOFFS_MS: [u64; 5] = [1_000, 2_000, 4_000, 8_000, 10_000];
/// 录音起步就连不上时的尝试次数（之后上报错误）：配置错时不能无限重连刷屏
const STARTUP_ATTEMPTS: u32 = 2;
/// 录音已停止（收尾阶段）后的尝试次数上限：用户已经停止录音，等不到字幕了
const TAIL_ATTEMPTS: u32 = 3;
/// 断线期间给用户可见提示的间隔（秒），避免每次退避都弹一次
const OUTAGE_WARN_EVERY_SECS: u64 = 30;

/// 断线后是否继续重试（纯函数，便于单测）：
///   · 录音还在继续 + 曾经连上过 → 一直重试（跨境链路抖动是分钟级的，放弃=整场没字幕）
///   · 录音还在继续 + 从未连上过 → 只试 STARTUP_ATTEMPTS 次（配置错了别刷屏）
///   · 录音已停止 → 只试 TAIL_ATTEMPTS 次把尾巴送出去
fn should_keep_retrying(channel_closed: bool, ever_connected: bool, failed: u32) -> bool {
    if channel_closed {
        failed < TAIL_ATTEMPTS
    } else if ever_connected {
        true
    } else {
        failed < STARTUP_ATTEMPTS
    }
}

/// 远程连接循环的暂停/停止闸门。音频测试不走录音 manager，因此必须用
/// pause_aware 显式区分；不能把「没有活动录音」一律当成停止。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordingGate {
    Running,
    Paused,
    /// 运行中停止：保留正常停止的尾帧重连。
    Stopping,
    /// 暂停中停止：WS 已断时不得为尾巴重新建连。
    PausedStopping,
    /// 输入 channel 已关闭（含热切换的旧 provider）：只能收尾，不能恢复重连。
    InputClosed,
}

fn gate_from_snapshot(
    pause_aware: bool,
    stop_in_progress: bool,
    stop_was_paused: bool,
    recording_active: bool,
    lifecycle_state: Option<(bool, bool)>,
) -> RecordingGate {
    if !pause_aware {
        return RecordingGate::Running;
    }
    if stop_in_progress || !recording_active || lifecycle_state.is_none() {
        return if stop_was_paused {
            RecordingGate::PausedStopping
        } else {
            RecordingGate::Stopping
        };
    }
    match lifecycle_state {
        Some((manager_active, paused)) if manager_active => {
            if paused {
                RecordingGate::Paused
            } else {
                RecordingGate::Running
            }
        }
        // report_error 可直接停掉 manager，而命令层 IS_RECORDING 尚未清理；
        // 这种非用户停止快照的 inactive 必须终止，不能走允许重连的 Stopping。
        _ => RecordingGate::InputClosed,
    }
}

fn continue_after_pause_wait(gate: RecordingGate) -> bool {
    matches!(gate, RecordingGate::Running | RecordingGate::Stopping)
}

/// 输入已关闭（热切换旧 receiver / feed close）时，旧 provider 只能收尾：
/// 不得再发起 connect、补发 pending 或消耗失败次数。运行中停止仍允许 TAIL_ATTEMPTS。
/// 用 `is_closed()` 而不是 `try_recv()` 探测，避免为了看状态而取走音频块。
fn input_closed_terminates_provider(
    pause_aware: bool,
    gate: RecordingGate,
    receiver_closed: bool,
) -> bool {
    pause_aware && receiver_closed && gate != RecordingGate::Stopping
}

async fn recording_gate(pause_aware: bool) -> RecordingGate {
    if !pause_aware {
        return RecordingGate::Running;
    }
    let (stop_in_progress, stop_was_paused) =
        crate::audio::recording_commands::stop_state_snapshot();
    let recording_active = crate::audio::recording_commands::is_recording().await;
    let lifecycle_state = crate::audio::recording_commands::recording_lifecycle_state();
    gate_from_snapshot(
        pause_aware,
        stop_in_progress,
        stop_was_paused,
        recording_active,
        lifecycle_state,
    )
}

/// 第 N 次重试的退避时长（纯函数，便于单测）：超界封顶。
fn backoff_ms(attempt: u32) -> u64 {
    BACKOFFS_MS[(attempt as usize).min(BACKOFFS_MS.len() - 1)]
}

/// 读看门狗判定（纯函数，便于单测）：true = 判假死、主动断开走重连。
/// 两个触发条件：太久没收到任何帧（含网关心跳），或网关心跳连续报上游假死。
fn watchdog_trip(idle: std::time::Duration) -> bool {
    idle.as_secs() >= IDLE_TIMEOUT_SECS
}

// ⚠️ 曾经还有一条「网关心跳连续报 up_ok=false → 断开重建上游会话」的规则，2026-09-24 晚删除：
//    网关的 up_ok=false 来自「有音频能量但上游长时间无帧」，而国歌/音乐/掌声这类**响但不是语音**
//    的片段上游本来就不会产帧 —— 那条规则会把正常会话判死（实测奏国歌期间每 ~35s 重连一次，
//    之后再也没出过字）。现在 up_ok=false 只记日志；真要重建上游会话，交给 socket 级硬故障
//    （网关关连接 → 本客户端的重连逻辑）。

/// 网关 error 帧的终结性判定（纯函数，便于单测；2026-10-16，C1 终结判定收敛 ②③）。
///
/// 语义：返回 (fatal_billing, fatal_config, fatal_param)，true = 该会话不再重连。
///   · **优先结构化 code**（网关 2026-10-16 起在 error 帧带 code）：
///     billing=积分不足 | config=鉴权/模型/配置类 | param=参数类（如 language 被拒）；
///     其它非空 code（upstream/unknown/…）= 瞬时错误，明确**不**终结
///     —— 这正是本次收敛要修掉的「上游瞬时错误文案恰好命中中文子串 → 永久不重连」。
///   · **无 code（旧网关）**：回退旧的文案匹配，保证客户端新版 + 网关旧版行为不劣化；
///     其中 `-realtime` 模型不再无条件终结（旧行为），只在文案明确指向参数问题时终结。
fn classify_gateway_error(model_name: &str, code: &str, message: &str) -> (bool, bool, bool) {
    match code {
        "billing" => (true, false, false),
        "config" => (false, true, false),
        "param" => (false, false, true),
        c if !c.is_empty() => {
            log::debug!("网关错误 code={} 非终结类，保持重连", c);
            (false, false, false)
        }
        _ => {
            let legacy_billing = message.contains("积分不足");
            const FATAL_MARKERS: [&str; 6] = [
                "授权码无效",
                "账号已停用",
                "未知 ASR 模型",
                "已下架",
                "暂不可用",
                "不是流式",
            ];
            let legacy_config = FATAL_MARKERS.iter().any(|k| message.contains(k));
            // 百炼 realtime 上游的参数类错误（如 language='auto' 被拒）：同参数重连必然再失败。
            // 收窄为「模型名 + 文案明确指向参数问题」两个条件同时满足。
            let lower = message.to_ascii_lowercase();
            let legacy_param = model_name.ends_with("-realtime")
                && (lower.contains("language") || message.contains("参数"));
            (legacy_billing, legacy_config, legacy_param)
        }
    }
}

/// http(s)://host[:port] → ws(s)://host[:port]（纯函数，便于单测）。
/// https 必须映射成 wss —— 客户端 tokio-tungstenite 因此必须编入 TLS feature，
/// 否则连 wss 会报 "TLS support not compiled in"（2026-09-22 事故）。
fn ws_base_from(base: &str) -> String {
    if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{}", rest)
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{}", rest)
    } else {
        base.to_string()
    }
}

/// 流式 ASR 的 WS URL（纯函数，便于单测）。
/// language 为空 = 不传该参数，交给上游按发音自动检测（百炼不接受字面 'auto'，见 HANDOVER 坑 #34）。
/// free = 音频测试免计费（网关 free=1）。
fn build_streaming_ws_url(base: &str, model: &str, language: &str, free: bool) -> String {
    format!(
        "{}/audio/realtime-asr?model={}{}{}",
        ws_base_from(base),
        urlencoding(model),
        if language.is_empty() {
            String::new()
        } else {
            format!("&language={}", urlencoding(language))
        },
        if free { "&free=1" } else { "" }
    )
}

/// 建带 Authorization 的握手请求并连接。`connect()`（真实转写）与
/// `probe_streaming_channel()`（预检）共用这一条路径。
/// `session` 由调用方给：真实转写传 `task_session::current_session()`（归到当前任务），
/// 预检传 `task_session::probe_session()`（一次性 id——预检不属于任何任务，
/// 用 current_session() 会把预检计入上一次录音，见 task_session.rs 顶部注释）。
async fn open_streaming_ws(
    base: &str,
    model: &str,
    license: &str,
    language: &str,
    free: bool,
    session: &str,
) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>, String> {
    crate::audio::transcription::ensure_remote_enabled()?;
    let url = build_streaming_ws_url(base, model, language, free);
    let req = url
        .parse::<tokio_tungstenite::tungstenite::http::Uri>()
        .map_err(|e| format!("无效的 WS 地址: {}", e))?;
    // 自定义 header 带 Authorization（connect_async 的 request 支持）
    let mut request =
        tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(req)
            .map_err(|e| e.to_string())?;
    let auth_value: tokio_tungstenite::tungstenite::http::HeaderValue =
        format!("Bearer {}", license).parse().map_err(
            |e: tokio_tungstenite::tungstenite::http::header::InvalidHeaderValue| e.to_string(),
        )?;
    request.headers_mut().insert("Authorization", auth_value);
    // 任务会话（2026-09-22）：一次流式录音 = 网关侧一个任务。
    // 与本次录音期间逐块翻译带的 id 相同，网关才能把「识别 + 翻译」算进同一次录音。
    // 见 src/task_session.rs。头值只含 [A-Za-z0-9._-]，parse 不会失败；失败也不阻断连接。
    if let Ok(session) = session.parse() {
        request.headers_mut().insert("x-vox-session", session);
    }

    let (ws, _resp) = connect_async(request)
        .await
        .map_err(|e| format!("WebSocket 连接失败: {}", e))?;
    Ok(ws)
}

pub struct RemoteAsrStreamingProvider {
    endpoint: String,
    model_name: String,
    language: String,
}

impl RemoteAsrStreamingProvider {
    pub fn new(endpoint: String, model_name: String, language: String) -> Self {
        Self {
            endpoint: endpoint.trim_end_matches('/').to_string(),
            model_name,
            language,
        }
    }

    pub fn provider_name(&self) -> &'static str {
        "Remote ASR Streaming"
    }

    /// 把 f32 采样重采样到 16k 并编码为 PCM16 字节。
    fn to_pcm16_16k(data: &[f32], sample_rate: u32) -> Vec<u8> {
        let samples = if sample_rate != 16000 {
            crate::audio::audio_processing::resample_audio(data, sample_rate, 16000)
        } else {
            data.to_vec()
        };
        let mut out = Vec::with_capacity(samples.len() * 2);
        for &s in &samples {
            let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }

    /// 连网关 WebSocket，返回连接；endpoint 形如 http://host:port 或 https://。
    /// 与 `probe_streaming_channel()` 共用 `open_streaming_ws`，避免两条路径漂移。
    async fn connect(&self) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>, String> {
        let config = super::engine::enabled_request_config()?;
        if config.endpoint.trim_end_matches('/') != self.endpoint || config.model != self.model_name
        {
            return Err("remote_config_changed".to_string());
        }
        let (base, license) = (config.api_base, config.license);
        // ⚠️ 必须有超时：半死链路上 connect_async 会一直挂在 OS TCP 超时（几十秒），
        // 看门狗此时并不在跑（读循环还没进去），用户看到的就是「一直在重连」。
        let ws = tokio::time::timeout(
            std::time::Duration::from_secs(CONNECT_TIMEOUT_SECS),
            open_streaming_ws(
                &base,
                &self.model_name,
                &license,
                &self.language,
                ASR_FREE_BILLING.load(Ordering::Relaxed),
                &crate::task_session::current_session(),
            ),
        )
        .await
        .map_err(|_| format!("连接超时（{}s 未建立）", CONNECT_TIMEOUT_SECS))??;
        info!("🌐 远程流式 ASR WebSocket 已连接: {}", base);
        Ok(ws)
    }

    /// 关闭 WS：带上限。半死链路上 close().await 会挂在发送缓冲上，把重连卡住。
    async fn close_ws(ws: &mut WebSocketStream<MaybeTlsStream<TcpStream>>) {
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(CLOSE_TIMEOUT_SECS),
            ws.close(None),
        )
        .await;
    }

    /// 断线期间给用户可见提示：首次立即提示，之后每 OUTAGE_WARN_EVERY_SECS 一次（不刷屏）。
    /// 提示只带 code，文案交给前端 i18n（中/英/日/韩）。
    fn warn_outage<R: Runtime>(
        app: &AppHandle<R>,
        down_since: &mut Option<std::time::Instant>,
        last_warn: &mut Option<std::time::Instant>,
        err: &str,
    ) {
        let now = std::time::Instant::now();
        let started = *down_since.get_or_insert(now);
        let due = last_warn.map_or(true, |t| {
            now.duration_since(t).as_secs() >= OUTAGE_WARN_EVERY_SECS
        });
        if !due {
            return;
        }
        *last_warn = Some(now);
        let secs = now.duration_since(started).as_secs();
        warn!(
            "远程流式 ASR 断线 {}s，仍在自动重连（录音未中断）：{}",
            secs, err
        );
        if secs == 0 {
            // 2026-10-16（P1-① 第 5 项）：断线开始即把常驻状态改成「重连中」——
            // 旧实现只在重连成功时 emit(true)，断线期界面一直显示「实时转写中」，
            // 0 字节风暴里用户完全无感。恢复由首条文本/音频恢复上行时收回。
            Self::emit_status(app, false, "reconnecting");
        }
        // 首次用 recAsrReconnecting，之后用 recAsrReconnectingLong（前端 i18n）
        let code = if secs == 0 {
            "reconnecting"
        } else {
            "reconnecting_long"
        };
        let _ = app.emit(
            "transcription-warning",
            serde_json::json!({ "code": code, "message": "" }).to_string(),
        );
    }

    /// 上报「识别链路是否还在跑」（2026-09-29）。
    ///
    /// 为什么需要：识别因**积分不足**（或鉴权/配置类错误）终止后，界面此前毫无持久痕迹——
    /// 底部常驻胶囊仍显示「实时转写中…」，用户以为还在识别，直到发现整场没有字幕。
    /// 事件只描述状态，不含文案（文案跟界面语言走，前端按 reason 取 i18n）。
    /// reason: ""（运行中）| "credits" | "config" | "unavailable" | "ended"
    fn emit_status<R: Runtime>(app: &AppHandle<R>, running: bool, reason: &str) {
        let _ = app.emit(
            "transcription-status",
            serde_json::json!({ "running": running, "reason": reason }),
        );
    }

    /// 放弃重连：上报可见错误（录音不受影响，用户可切模型/重试）。
    fn emit_giveup<R: Runtime>(
        app: &AppHandle<R>,
        failed: u32,
        ever_connected: bool,
        channel_closed: bool,
    ) {
        warn!(
            "远程流式 ASR 放弃重连（已失败 {} 次，ever_connected={} channel_closed={}）",
            failed, ever_connected, channel_closed
        );
        let _ = app.emit(
            "transcription-error",
            serde_json::json!({
                "error": "remote_asr_reconnect_failed",
                "userMessage": "远程识别连接中断且重连失败，转写已停止（录音仍在继续）。请检查网络或切换模型。",
                "actionable": true
            }),
        );
    }

    /// 本地音频采集断流（连续零字节会话）时上报：停止重连 + 明确指引。
    /// 与 emit_giveup（网络重连失败）区分：这里的问题在本地链路，重新开始录音即可恢复。
    fn emit_audio_feed_dead<R: Runtime>(app: &AppHandle<R>) {
        let _ = app.emit(
            "transcription-error",
            serde_json::json!({
                "error": "remote_asr_audio_feed_dead",
                "userMessage": "音频采集异常：识别已停止（录音文件仍在保存）。请停止录音后重新开始。",
                "actionable": true
            }),
        );
    }

    /// 暂停且 WS 已断开时等待恢复/停止。暂停期间不新建连接、不累计失败；
    /// receiver 中若还有暂停前已排队的块则放入有界 pending，恢复后只补发一次。
    /// 返回 (下一状态, input_closed)，不通过 try_recv 窥探而意外取丢音频。
    async fn wait_for_resume(
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<AudioChunk>,
        pending: &mut std::collections::VecDeque<AudioChunk>,
        pause_aware: bool,
        max_chunks: usize,
    ) -> (RecordingGate, bool) {
        loop {
            match recording_gate(pause_aware).await {
                RecordingGate::Paused => {
                    tokio::select! {
                        _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {}
                        chunk = receiver.recv() => {
                            match chunk {
                                Some(chunk) => {
                                    pending.push_back(chunk);
                                    while pending.len() > max_chunks {
                                        pending.pop_front();
                                    }
                                }
                                // None 可能来自热切换，也可能来自快速 resume→stop 的 feed close。
                                // 必须复核当前 gate：运行中停止保留 TAIL，暂停中停止直接收尾；
                                // 热切换后即使已恢复 Running，旧 provider 也只能 InputClosed 退出。
                                None => {
                                    let gate = recording_gate(pause_aware).await;
                                    return match gate {
                                        RecordingGate::Stopping | RecordingGate::PausedStopping => {
                                            (gate, true)
                                        }
                                        _ => (RecordingGate::InputClosed, true),
                                    };
                                }
                            }
                        }
                    }
                }
                other => return (other, false),
            }
        }
    }

    /// 持续喂音频 + 收 partial，直到音频流结束。返回完整文本。
    /// 远端会话在录音中途被关闭（上游抖动/网关重启/跨境链路假死）时自动重连：
    /// 退避期间继续接收音频并缓冲（上限约 15 秒），重连成功后先补发缓冲再继续实时喂。
    /// 终结性错误（积分不足 / 配置类错误）不重连；其余情况**录音还在继续就一直重试**
    /// （退避封顶 10s）——旧实现「连续 3 次失败就放弃整场」，会把一次十几秒的链路
    /// 抖动变成整场没有字幕（2026-09-23 跨境 stall 事故的复盘结论）。
    pub async fn run_streaming<R: Runtime>(
        &self,
        mut receiver: tokio::sync::mpsc::UnboundedReceiver<AudioChunk>,
        app: AppHandle<R>,
    ) {
        // 流式文本管线（停顿分段 + 翻译窗口 + 草稿翻译）。跨重连保持：
        // 网关新会话的累计文本变短时，管线按最长公共前缀自动对齐。
        let mut flow = super::flow::FlowPipeline::new();
        // ⚠️ 只为**豆包流式**开启「标点错位纠正」（2026-10-02 真机实测）。
        //
        // 豆包的 `definite` 分句把标点划到**下一句开头**，按它的边界直接闭合会让
        // 段落长成这样（用户实测）：
        //   00:18 …现场的气氛怎么样      ← 段尾没「？」
        //   00:45 ？好的主持人…           ← 段首是「？」
        // 而 qwen / deepgram 的 final 本身是完整句子（标点在段尾），**不需要**这个处理，
        // 且用户明确反馈「其他 asr 状态还可以」——所以严格按模型名收窄，不动其他上游。
        let cur_model = &self.model_name;
        let doubao_stream = cur_model.contains("doubao");
        flow.set_upstream_final_punct_shifted(doubao_stream);
        if doubao_stream {
            log::info!("豆包流式：已启用「句末标点优先」切分（修正标点错位）");
        }
        let mut channel_closed = false;
        // 退避期缓冲上限：16kHz f32 每 chunk ≈0.6s，25 chunk ≈ 15 秒
        const MAX_PENDING_CHUNKS: usize = 25;
        // 本轮断线已失败次数（同时用作退避档位；健康会话后归零）
        let mut failed_attempts: u32 = 0;
        // 连续「零字节会话」计数（本地采集断流守卫，2026-10-16，见重连路径注释）
        let mut zero_byte_sessions: u32 = 0;
        // 本次录音是否成功连上过：区分「配置错了一直连不上」（有限重试后报错）
        // 与「用着用着断了」（一直重试到录音结束）
        let mut ever_connected = false;
        // 断线起点 / 上次断线提示时间（提示节流用）
        let mut down_since: Option<std::time::Instant> = None;
        let mut last_outage_warn: Option<std::time::Instant> = None;
        let mut pending: std::collections::VecDeque<AudioChunk> = std::collections::VecDeque::new();
        // 识别链路终止原因（发给界面做常驻状态提示）：
        // "credits" 积分不足 | "config" 鉴权/配置/参数类终结错误
        // | "unavailable" 重连耗尽放弃 | "ended" 正常结束（录音停止）
        let mut stop_reason: &'static str = "ended";
        // 音频测试也复用本 provider，但不经过录音 manager；只有真实录音才启用暂停/停止闸门。
        let pause_aware = crate::audio::recording_commands::is_recording().await
            || crate::audio::recording_commands::recording_pause_state().is_some();

        'session: loop {
            // 暂停时禁止进入 connect；暂停等待期间不计失败、不发重连提示。
            // 输入已关闭（热切换旧 receiver / feed close）时同样不得再 connect。
            let gate = recording_gate(pause_aware).await;
            if input_closed_terminates_provider(pause_aware, gate, receiver.is_closed()) {
                break 'session;
            }
            match gate {
                RecordingGate::Paused => {
                    let (next, input_closed) = Self::wait_for_resume(
                        &mut receiver,
                        &mut pending,
                        pause_aware,
                        MAX_PENDING_CHUNKS,
                    )
                    .await;
                    channel_closed |= input_closed;
                    if continue_after_pause_wait(next) {
                        if next == RecordingGate::Running {
                            Self::emit_status(&app, false, "reconnecting");
                        }
                        down_since = Some(std::time::Instant::now());
                        continue 'session;
                    }
                    break 'session;
                }
                RecordingGate::PausedStopping | RecordingGate::InputClosed => break 'session,
                // 运行中停止仍走现有 TAIL_ATTEMPTS 收尾，不一刀切禁连。
                RecordingGate::Stopping | RecordingGate::Running => {}
            }

            let mut ws = match self.connect().await {
                Ok(w) => {
                    ever_connected = true;
                    w
                }
                Err(e) => {
                    warn!("远程流式 ASR 连接失败: {}", e);
                    if !crate::audio::transcription::remote_enabled() {
                        stop_reason = "disabled";
                        break 'session;
                    }
                    // connect 期间用户可能已暂停/停止；先处理状态，再计失败和提示。
                    let gate = recording_gate(pause_aware).await;
                    if input_closed_terminates_provider(pause_aware, gate, receiver.is_closed()) {
                        break 'session;
                    }
                    match gate {
                        RecordingGate::Paused => {
                            let (next, input_closed) = Self::wait_for_resume(
                                &mut receiver,
                                &mut pending,
                                pause_aware,
                                MAX_PENDING_CHUNKS,
                            )
                            .await;
                            channel_closed |= input_closed;
                            if continue_after_pause_wait(next) {
                                if next == RecordingGate::Running {
                                    Self::emit_status(&app, false, "reconnecting");
                                }
                                down_since = Some(std::time::Instant::now());
                                continue 'session;
                            }
                            break 'session;
                        }
                        RecordingGate::PausedStopping | RecordingGate::InputClosed => {
                            break 'session
                        }
                        RecordingGate::Stopping | RecordingGate::Running => {}
                    }
                    let failed_next = failed_attempts + 1;
                    if !should_keep_retrying(channel_closed, ever_connected, failed_next) {
                        Self::emit_giveup(&app, failed_next, ever_connected, channel_closed);
                        stop_reason = "unavailable";
                        break 'session;
                    }
                    failed_attempts = failed_next;
                    Self::warn_outage(&app, &mut down_since, &mut last_outage_warn, &e);
                    let backoff = backoff_ms(failed_attempts - 1);
                    if !Self::drain_during_backoff(
                        &mut receiver,
                        &mut pending,
                        backoff,
                        MAX_PENDING_CHUNKS,
                    )
                    .await
                    {
                        channel_closed = true;
                    }
                    continue 'session;
                }
            };

            // connect 期间若在暂停中停止、manager 已 inactive，或输入已被热切换关闭，
            // 立即关闭新 WS，不得进入 pending flush；运行中停止仍允许尾帧重连。
            let gate = recording_gate(pause_aware).await;
            if matches!(
                gate,
                RecordingGate::PausedStopping | RecordingGate::InputClosed
            ) || input_closed_terminates_provider(pause_aware, gate, receiver.is_closed())
            {
                Self::close_ws(&mut ws).await;
                break 'session;
            }

            // 重连成功：先补发退避期缓冲的音频
            let mut flush_failed = false;
            while let Some(chunk) = pending.pop_front() {
                let pcm = Self::to_pcm16_16k(&chunk.data, chunk.sample_rate);
                if ws.send(WsMessage::Binary(pcm.into())).await.is_err() {
                    // 发送失败的块必须放回队首，否则下一次重连会永久丢这一块。
                    pending.push_front(chunk);
                    flush_failed = true;
                    break;
                }
            }
            if flush_failed {
                // 刚连上就发不出去：跟连接失败同等对待（否则会在
                // connect→flush 失败之间无退避地打转），同样受重试策略约束
                warn!("远程流式 ASR 补发缓冲音频失败，连接已断");
                let gate = recording_gate(pause_aware).await;
                if input_closed_terminates_provider(pause_aware, gate, receiver.is_closed()) {
                    Self::close_ws(&mut ws).await;
                    break 'session;
                }
                match gate {
                    RecordingGate::Paused => {
                        Self::close_ws(&mut ws).await;
                        let (next, input_closed) = Self::wait_for_resume(
                            &mut receiver,
                            &mut pending,
                            pause_aware,
                            MAX_PENDING_CHUNKS,
                        )
                        .await;
                        channel_closed |= input_closed;
                        if continue_after_pause_wait(next) {
                            down_since = Some(std::time::Instant::now());
                            continue 'session;
                        }
                        break 'session;
                    }
                    RecordingGate::PausedStopping | RecordingGate::InputClosed => {
                        Self::close_ws(&mut ws).await;
                        break 'session;
                    }
                    RecordingGate::Stopping | RecordingGate::Running => {}
                }
                let failed_next = failed_attempts + 1;
                if !should_keep_retrying(channel_closed, ever_connected, failed_next) {
                    Self::emit_giveup(&app, failed_next, ever_connected, channel_closed);
                    stop_reason = "unavailable";
                    Self::close_ws(&mut ws).await;
                    break 'session;
                }
                failed_attempts = failed_next;
                Self::warn_outage(
                    &app,
                    &mut down_since,
                    &mut last_outage_warn,
                    "补发缓冲音频失败",
                );
                let backoff = backoff_ms(failed_attempts - 1);
                Self::close_ws(&mut ws).await;
                if !Self::drain_during_backoff(
                    &mut receiver,
                    &mut pending,
                    backoff,
                    MAX_PENDING_CHUNKS,
                )
                .await
                {
                    channel_closed = true;
                }
                continue 'session;
            }
            // 会话真的起来了：清空断线状态（退避档位 + 提示节流）
            let was_down = down_since.is_some();
            failed_attempts = 0;
            down_since = None;
            last_outage_warn = None;
            // 识别链路回到运行态：**全新会话**（本次录音第一次连上）直接收回；
            // 断线后的重连则等「首条文本到达」或「音频恢复上行 ~2s」才收回
            // （2026-10-16 P1-① 第 5 项：0 字节风暴里不许一直显示「实时转写中」）。
            if !was_down {
                Self::emit_status(&app, true, "");
            }

            let mut end_sent = false;
            let mut final_wait = 0u32;
            let session_start = std::time::Instant::now();
            // 零字节守卫要看整个会话的历史暂停状态，不能只看处理 close 当下是否已恢复。
            let mut pause_seen = recording_gate(pause_aware).await == RecordingGate::Paused;
            let mut got_text = false;
            // ── 诊断埋点（2026-09-30 加）──────────────────────────────────────
            // 这条链路此前**收到文本时一行日志都不打**：用户报「卡顿」「没有译文」，
            // 拿着 4 份日志也完全无法定位（音频测试那两次连一条文本记录都没有）。
            // 现在记录 首字延迟 / 每条 partial·final 的到达时刻 / 已发音频块数，
            // 并每 10s 打一条心跳 —— 「在发音频但收不到文本」从此一眼可见。
            let mut chunks_sent: u64 = 0;
            let mut texts_received: u64 = 0;
            let mut first_text_at: Option<std::time::Instant> = None;
            let mut last_text_at: Option<std::time::Instant> = None;
            let mut last_heartbeat = std::time::Instant::now();
            // 「≥15s 无文本」的 WARN 每会话只打一次（收到文本后重新武装）
            let mut no_text_warned = false;
            // 断线恢复中：等首条文本到达或音频恢复上行（≈2s）才把常驻状态收回「运行中」。
            let mut recovery_pending = was_down;
            // 读看门狗（2026-09-23 首版，2026-09-24 接入应用层心跳）：
            // 跨境链路曾出现「能发不能收」的下行假死 —— 网关照常收到音频、照常下发文本，
            // 客户端 30+ 秒收不到任何帧，字幕一路冻结到停止录音才爆发式出现。
            // 现在网关每 5s 发一帧应用层心跳（JSON {type:hb,up_ok,up_idle_ms}）+ 每 10s
            // 一个 WS 原生 ping，所以安静时段也必然有帧；>15s 无任何帧 = 连丢 3 次心跳，
            // 判假死 → 主动断开走外层重连。
            let mut last_msg_at = std::time::Instant::now();
            // 本会话是否因远端主动关闭/读错误而结束（且输入未结束）→ 需要重连
            let mut ws_died = false;
            let mut fatal_billing = false;
            // 百炼 realtime（-realtime 后缀）：上游参数类错误（网关下发 error 消息）后
            // 网关会主动关闭连接；同参数重连必然再失败，标记会话终结不再重试。
            // mimo 桥接（-streaming 后缀）的段级 error 不关闭会话，不在此列。
            let mut fatal_param = false;
            // 配置类终结性错误（授权码无效 / 模型不可用…）：重连必然再失败。
            // 没有这一条，新策略（录音期间一直重试）会变成无限重连风暴。
            let mut fatal_config = false;

            loop {
                tokio::select! {
                    biased;
                    chunk = receiver.recv(), if !channel_closed => {
                        match chunk {
                            Some(chunk) => {
                                // 音频时钟 + RMS 有声检测（停顿分段/冲刷用）
                                if !chunk.data.is_empty() {
                                    let rms = (chunk.data.iter().map(|x| x * x).sum::<f32>()
                                        / chunk.data.len() as f32).sqrt();
                                    flow.note_audio(chunk.timestamp, rms);
                                }
                                let pcm = Self::to_pcm16_16k(&chunk.data, chunk.sample_rate);
                                let pcm_len = pcm.len();
                                if ws.send(WsMessage::Binary(pcm.into())).await.is_err() {
                                    // 2026-10-16（C1 终结判定收敛 ①）：发送失败 = 链路断了，
                                    // 不是「客户端输入流已结束」。旧代码置 channel_closed
                                    // （语义 = 输入已结束、不必重连）→ 会话伪装正常结束退出、
                                    // receiver 掉落 → consumer_gone 闩锁，本场剩余音频静默丢弃
                                    // （10-13 那 43 秒转写丢失即此路径）。现在置 ws_died 走重连，
                                    // 并把这块未发出的音频放进补发缓冲。
                                    warn!("远程流式 ASR 发送音频失败，连接已断（将走重连）");
                                    ws_died = true;
                                    pending.push_back(chunk);
                                    while pending.len() > MAX_PENDING_CHUNKS {
                                        pending.pop_front();
                                    }
                                    break;
                                } else {
                                    chunks_sent += 1;
                                    if recovery_pending && chunks_sent >= 3 {
                                        // 重连后音频已恢复上行（≈2s）：收回「重连中」常驻状态。
                                        recovery_pending = false;
                                        Self::emit_status(&app, true, "");
                                    }
                                    if chunks_sent == 1 {
                                        info!("🎙️ 远程流式 ASR 开始上行音频（首块 {} 字节）", pcm_len);
                                    }
                                    // 心跳挂在发送侧：音频块持续到达，所以无需往 select 里加定时分支
                                    // （不动 select 结构 = 不去碰那条已经调好的重连/看门狗逻辑）。
                                    // 2026-10-16（C6）：异常方向取消节流 —— 健康时 10s 一条省日志；
                                    // 「≥15s 收不到文本」时降到 2s 一条，并跨门槛打一条 WARN。
                                    // 旧规则 10s 固定节流让「链路什么时候开始坏的」不可判（10-13 排查教训）。
                                    let since_text = last_text_at
                                        .map(|t| t.elapsed())
                                        .unwrap_or_else(|| session_start.elapsed());
                                    if since_text >= std::time::Duration::from_secs(15) {
                                        if !no_text_warned {
                                            no_text_warned = true;
                                            warn!(
                                                "⚠️ 远程流式 ASR 上游已 {:.0}s 未返回文本（已发音频 {} 块，连接仍存活）",
                                                since_text.as_secs_f32(),
                                                chunks_sent
                                            );
                                        }
                                        if last_heartbeat.elapsed()
                                            >= std::time::Duration::from_secs(2)
                                        {
                                            last_heartbeat = std::time::Instant::now();
                                            info!(
                                                "💓 远程流式 ASR 心跳（无文本 {:.0}s）：已发音频 {} 块 / 已收文本 {} 条",
                                                since_text.as_secs_f32(),
                                                chunks_sent,
                                                texts_received
                                            );
                                        }
                                    } else if last_heartbeat.elapsed()
                                        >= std::time::Duration::from_secs(10)
                                    {
                                        last_heartbeat = std::time::Instant::now();
                                        info!(
                                            "💓 远程流式 ASR 心跳：已发音频 {} 块 / 已收文本 {} 条 / 距上次文本 {}",
                                            chunks_sent,
                                            texts_received,
                                            match last_text_at {
                                                Some(t) => format!("{:.1}s", t.elapsed().as_secs_f32()),
                                                None => "从未收到".to_string(),
                                            }
                                        );
                                    }
                                }
                            }
                            None => {
                                channel_closed = true;
                            }
                        }
                    }
                    msg = ws.next() => {
                        // 任何帧（文本/二进制/ping/pong/close）都算存活证据，重置看门狗
                        if matches!(msg, Some(Ok(_))) {
                            last_msg_at = std::time::Instant::now();
                        }
                        match msg {
                            Some(Ok(WsMessage::Text(t))) => {
                                let raw = t.to_string();
                                match serde_json::from_str::<serde_json::Value>(&raw) {
                                    Ok(v) => {
                                        let kind = v.get("type").and_then(|k| k.as_str()).unwrap_or("");
                                        let payload = v.get("text").and_then(|t| t.as_str()).unwrap_or("");
                                        match kind {
                                            "partial" | "final" => {
                                                got_text = true;
                                                texts_received += 1;
                                                let now = std::time::Instant::now();
                                                let text_len = payload.chars().count();
                                                if first_text_at.is_none() {
                                                    first_text_at = Some(now);
                                                    info!(
                                                        "🎯 远程流式 ASR 首字延迟 {:.2}s（WS 连上→首条文本，{} 字）",
                                                        session_start.elapsed().as_secs_f32(),
                                                        text_len
                                                    );
                                                }
                                                last_text_at = Some(now);
                                                no_text_warned = false;
                                                if recovery_pending {
                                                    // 首条文本到达：重连恢复确认，收回常驻状态。
                                                    recovery_pending = false;
                                                    Self::emit_status(&app, true, "");
                                                }
                                                // 只记长度不记正文（日志可能被用户上传，避免带出会议内容）
                                                info!(
                                                    "📝 远程流式 ASR 收到 {}（t+{:.2}s，{} 字，本会话第 {} 条）",
                                                    kind,
                                                    session_start.elapsed().as_secs_f32(),
                                                    text_len,
                                                    texts_received
                                                );
                                                // final = 上游定稿；是否同时是语义边界必须按 provider 区分。
                                                // Deepgram endpointing、FunASR sentence_end、Qwen completed/final
                                                // 继续作为语义边界；Doubao definite 只推进 stable_len。
                                                flow.push_text(
                                                    &app,
                                                    payload,
                                                    kind == "final",
                                                    kind == "final" && !doubao_stream,
                                                );
                                            }
                                            "error" => {
                                                let code = v.get("code").and_then(|c| c.as_str()).unwrap_or("");
                                                let m = v.get("message").and_then(|m| m.as_str()).unwrap_or("");
                                                // 网关 message 可回显上游/用户内容；日志只记 code 与长度，
                                                // 完整 message 仍用于重试分类与前端用户提示。
                                                warn!(
                                                    "远程流式 ASR 网关错误: code={} message_chars={}",
                                                    code,
                                                    m.chars().count()
                                                );
                                                let _ = app.emit("transcription-warning", m.to_string());
                                                // 终结判定收敛（2026-10-16，C1）：优先结构化 code，
                                                // 无 code 回退旧文案匹配（客户端新版 + 网关旧版不劣化）。
                                                // 旧实现在这里用 6 个中文子串 + `-realtime` 无条件终结，
                                                // 上游瞬时错误的文案一旦命中子串就会「永久不重连」。
                                                let (bill, cfg, param) =
                                                    classify_gateway_error(&self.model_name, code, m);
                                                if bill && !fatal_billing {
                                                    warn!("远程流式 ASR 终结判定：积分不足（code=billing）");
                                                }
                                                if cfg && !fatal_config {
                                                    warn!("远程流式 ASR 终结判定：配置/鉴权类错误（code=config），不再重连");
                                                }
                                                if param && !fatal_param {
                                                    warn!("远程流式 ASR 终结判定：参数类错误（code=param），不再重连");
                                                }
                                                fatal_billing |= bill;
                                                fatal_config |= cfg;
                                                fatal_param |= param;
                                                // 终结错误不等待对端 close；否则暂停无音频时可能永久卡住。
                                                // 标记 ws_died 以沿用现有终止原因与 close 路径。
                                                if bill || cfg || param {
                                                    ws_died = true;
                                                    break;
                                                }
                                            }
                                            "warning" => {
                                                // 网关主动提示（如 code=upstream_stalled：网关↔上游
                                                // 那段假死，网关会先提示再断开）。转成客户端可见 toast：
                                                // 带 code 的 JSON 由前端 useTranscriptionErrorToasts 解析。
                                                let code = v.get("code").and_then(|c| c.as_str()).unwrap_or("");
                                                let msg = v.get("message").and_then(|m| m.as_str()).unwrap_or("");
                                                warn!(
                                                    "远程流式 ASR 网关提示 code={} message_chars={}",
                                                    code,
                                                    msg.chars().count()
                                                );
                                                // 用户主动暂停时不推音频是预期行为，audio_stall 不应报成采集故障。
                                                if code == "audio_stall"
                                                    && crate::audio::recording_commands::is_recording_paused().await
                                                {
                                                    info!("暂停期间的预期 audio_stall，已抑制用户告警");
                                                } else {
                                                    let _ = app.emit(
                                                        "transcription-warning",
                                                        serde_json::json!({ "code": code, "message": msg }).to_string(),
                                                    );
                                                }
                                            }
                                            "hb" => {
                                                // 应用层心跳：任何帧都已重置 last_msg_at；这里只看上游活性
                                                let up_ok = v.get("up_ok").and_then(|b| b.as_bool()).unwrap_or(true);
                                                if !up_ok {
                                                    // 只记日志（原因见 watchdog_trip 上方注释）：上游长时间没帧
                                                    // 也可能是音乐/掌声，不适合据此断会话
                                                    let idle = v.get("up_idle_ms").and_then(|n| n.as_i64()).unwrap_or(-1);
                                                    warn!("网关心跳报告上游长时间无帧（up_idle={}ms）—— 仅记录", idle);
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                    Err(_) => {}
                                }
                            }
                            Some(Ok(WsMessage::Binary(_))) => {}
                            Some(Ok(WsMessage::Ping(p))) => {
                                // 自动回 Pong
                                let _ = ws.send(WsMessage::Pong(p)).await;
                            }
                            Some(Ok(WsMessage::Pong(_))) | Some(Ok(WsMessage::Frame(_))) => {}
                            Some(Ok(WsMessage::Close(_))) | None => {
                                // 远端关闭：若输入未结束则视为异常中断（外层决定是否重连）
                                ws_died = !channel_closed;
                                break;
                            }
                            Some(Err(e)) => {
                                warn!("远程流式 ASR 读失败: {}", e);
                                ws_died = !channel_closed;
                                break;
                            }
                        }
                    }
                    // 收尾阶段倒计时：即使上游不发送/不关闭，也能在 ~10s 内退出，避免永久卡死
                    _ = tokio::time::sleep(std::time::Duration::from_millis(100)), if end_sent => {
                        if final_wait == 0 {
                            break;
                        }
                        final_wait -= 1;
                    }
                    // 管线周期检查：停顿冲刷翻译、停顿分段、停滞兜底（录音进行中每 500ms）
                    _ = tokio::time::sleep(std::time::Duration::from_millis(500)), if !channel_closed && !end_sent => {
                        if crate::audio::recording_commands::is_recording_paused().await {
                            pause_seen = true;
                        }
                        flow.tick(&app);
                        // 读看门狗：>15s 无任何下行帧（网关 5s 应用层心跳 + 10s WS ping 都缺席，
                        // = 连丢 3 次心跳）或网关心跳连续报上游假死 → 判假死，断开走重连，
                        // 而不是无限期冻结
                        let idle = last_msg_at.elapsed();
                        if watchdog_trip(idle) {
                            warn!(
                                "远程流式 ASR 超过 {:?} 未收到任何下行帧（含网关心跳），判定连接假死，主动断开重连",
                                idle
                            );
                            ws_died = true;
                            break;
                        }
                    }
                }

                // 输入已结束：发 end 后等待最后的 final
                if channel_closed && !end_sent {
                    end_sent = true;
                    let _ = ws.send(WsMessage::Text("{\"type\":\"end\"}".into())).await;
                    final_wait = 100; // 最多等 ~10s 收尾
                }
            }

            // 健康会话（出过字，或发过音频且存活超过 10s）→ 退避档位归零：新一轮断线从小退避重来。
            // 2026-10-16（P1-① 放大器 1）：旧条件只看存活时长 —— 0 字节的「饿死会话」
            // 活过 10s 也会把退避归零，退避永远停在 1s → ~25s 一次的重连风暴（10-12 实例）。
            if got_text || (session_start.elapsed().as_secs() >= 10 && chunks_sent > 0) {
                failed_attempts = 0;
            }

            // 终结原因与 ws_died 解耦：fatal 帧主动 break 时也必须保留 credits/config。
            if fatal_billing {
                stop_reason = "credits";
            } else if fatal_config || fatal_param {
                stop_reason = "config";
            }

            // 正常结束（录音停止、输入流关闭）或终结性错误：退出大循环
            if !ws_died || fatal_billing || fatal_param || fatal_config {
                if fatal_billing {
                    warn!("远程流式 ASR 因积分不足终止，不重连");
                }
                if fatal_param {
                    warn!("远程流式 ASR 因上游参数错误终止，不重连（重连必然再失败）");
                }
                if fatal_config {
                    warn!("远程流式 ASR 因配置/鉴权类错误终止，不重连（重连必然再失败）");
                }
                Self::close_ws(&mut ws).await;
                break 'session;
            }

            // 网关静音收尾/网络断开后若正在暂停：不计零字节、不提示重连、不消耗失败次数，
            // 等恢复或停止；暂停中停止绝不为尾巴重新建连，运行中停止仍保留尾帧重连。
            let gate = recording_gate(pause_aware).await;
            if input_closed_terminates_provider(pause_aware, gate, receiver.is_closed()) {
                Self::close_ws(&mut ws).await;
                break 'session;
            }
            match gate {
                RecordingGate::Paused => {
                    Self::close_ws(&mut ws).await;
                    let (next, input_closed) = Self::wait_for_resume(
                        &mut receiver,
                        &mut pending,
                        pause_aware,
                        MAX_PENDING_CHUNKS,
                    )
                    .await;
                    channel_closed |= input_closed;
                    if continue_after_pause_wait(next) {
                        if next == RecordingGate::Running {
                            Self::emit_status(&app, false, "reconnecting");
                        }
                        down_since = Some(std::time::Instant::now());
                        continue 'session;
                    }
                    break 'session;
                }
                RecordingGate::PausedStopping | RecordingGate::InputClosed => {
                    Self::close_ws(&mut ws).await;
                    break 'session;
                }
                RecordingGate::Stopping | RecordingGate::Running => {}
            }

            // ── 零字节会话守卫（2026-10-16，P1-① 第 1 项的保守版）─────────────────
            // 连续多个会话「一个音频块都没发出去、也没收到文本」且都活过 8 秒
            // ⇒ 本地采集 → 转写 feed 断流（10-12 的形态：本地没帧、上游每 23s 收割一次、
            // 无限重连且一字不出）。暂停期间本来就不产帧（recording_state 丢弃 chunk），
            // 不计入；连接建立失败（没进会话）也不在此路径。
            // 连续 3 次 → 停止重连 + 用户可见提示；录音文件本就照常落盘，不受影响。
            const ZERO_BYTE_SESSION_SECS: u64 = 8;
            const ZERO_BYTE_SESSION_LIMIT: u32 = 3;
            if chunks_sent == 0
                && !got_text
                && session_start.elapsed().as_secs() >= ZERO_BYTE_SESSION_SECS
                && !pause_seen
                && !crate::audio::recording_commands::is_recording_paused().await
            {
                zero_byte_sessions += 1;
                warn!(
                    "远程流式 ASR 零字节会话（连续第 {} 个：本会话存活 {:.0}s 未发出任何音频块）——本地采集疑似断流",
                    zero_byte_sessions,
                    session_start.elapsed().as_secs_f32()
                );
            } else if chunks_sent > 0 || got_text {
                zero_byte_sessions = 0;
            }
            if zero_byte_sessions >= ZERO_BYTE_SESSION_LIMIT {
                warn!(
                    "连续 {} 个零字节会话，判定本地音频采集断流：停止重连并提示用户（录音文件仍在保存）",
                    zero_byte_sessions
                );
                Self::emit_audio_feed_dead(&app);
                stop_reason = "audio_stalled";
                Self::close_ws(&mut ws).await;
                break 'session;
            }

            // 异常中断：退避后重连。录音还在继续 → 一直重试（退避封顶 10s）；
            // 录音已停止 → 只再试有限次把尾巴送出去，然后放弃。
            let failed_next = failed_attempts + 1;
            if !should_keep_retrying(channel_closed, ever_connected, failed_next) {
                Self::emit_giveup(&app, failed_next, ever_connected, channel_closed);
                stop_reason = "unavailable";
                Self::close_ws(&mut ws).await;
                break 'session;
            }
            failed_attempts = failed_next;
            let backoff = backoff_ms(failed_attempts - 1);
            warn!(
                "远程流式 ASR 会话中断，{}ms 后重连（本轮第 {} 次，录音未中断）…",
                backoff, failed_attempts
            );
            Self::warn_outage(&app, &mut down_since, &mut last_outage_warn, "会话中断");
            Self::close_ws(&mut ws).await;
            if !Self::drain_during_backoff(&mut receiver, &mut pending, backoff, MAX_PENDING_CHUNKS)
                .await
            {
                channel_closed = true;
            }
        }

        // 收尾：闭合活跃单元尾巴，避免丢字
        flow.finish(&app);
        info!("🌐 远程流式 ASR 会话结束");
        // 常驻状态：识别链路终止（"ended" 表示只是录音正常停止，界面无需额外提示）。
        Self::emit_status(&app, false, stop_reason);
    }

    /// 退避期内继续接收音频 chunk 并缓冲（掉线不丢音）。返回 false 表示输入流已结束。
    async fn drain_during_backoff(
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<AudioChunk>,
        pending: &mut std::collections::VecDeque<AudioChunk>,
        backoff_ms: u64,
        max_chunks: usize,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_millis(backoff_ms);
        loop {
            match tokio::time::timeout_at(deadline, receiver.recv()).await {
                Ok(Some(chunk)) => {
                    pending.push_back(chunk);
                    while pending.len() > max_chunks {
                        pending.pop_front();
                    }
                }
                Ok(None) => return false,
                Err(_) => return true,
            }
        }
    }
}

fn urlencoding(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' || b == b'~' {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

// 让 provider 也能走统一 trait（虽非流式路径会用它，但保留兼容）
#[async_trait]
impl TranscriptionProvider for RemoteAsrStreamingProvider {
    async fn transcribe(
        &self,
        _audio: Vec<f32>,
        _language: Option<String>,
    ) -> Result<TranscriptResult, TranscriptionError> {
        Err(TranscriptionError::EngineFailed(
            "流式 ASR 应走 run_streaming，不走 transcribe".to_string(),
        ))
    }

    async fn is_model_loaded(&self) -> bool {
        crate::audio::transcription::is_remote_asr_configured()
    }

    async fn get_current_model(&self) -> Option<String> {
        Some(self.model_name.clone())
    }

    fn provider_name(&self) -> &'static str {
        "Remote ASR Streaming"
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// 流式识别通道预检：按当前配置（地址/授权码/模型/语言）**真实握手一次**，随即关闭。
///
/// 为什么不复用 HTTP `/health`：`/health` 走 reqwest（自带 TLS），只能证明「服务器在线」，
/// 证明不了流式 WS 通道可用（TLS feature、鉴权、路由、上游模型）。2026-09-22 事故正是
/// 客户端 tokio-tungstenite 未编入 TLS：`/health` 全绿、模型校验打「✅ Remote ASR ready」，
/// 但一开录就 0 字符。修法就是让预检真的握一次 wss。
///
/// 费用与延迟：连上即关、不发送任何音频；网关按实收 PCM 字节计费 → 0 音频 0 扣费。
/// 成功结果缓存 5 分钟（2026-09-28 从 20s 拉长：20s 连「开完一场会再开下一场」都覆盖不到，
/// 每次录音起步都白付一次 ~3.5s 跨境握手；拉长后配合「启动/打开录音弹窗/切换模型」三处
/// 提前预热（lib.rs warm_remote_streaming），点击开始时基本稳命中缓存）。
/// cache key 含地址/模型/授权码/语言，改配置自动失效；
/// **失败不缓存** —— 用户改完配置（换地址/补授权码）重试必须立刻重新探测。
pub async fn probe_streaming_channel() -> Result<(), String> {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    static OK_CACHE: Mutex<Option<(String, Instant)>> = Mutex::new(None);
    const CACHE_TTL: Duration = Duration::from_secs(300);
    const TIMEOUT: Duration = Duration::from_secs(10);

    // 必须先于缓存命中：关闭开关后，旧预检成功缓存不能放行新会话。
    let config = super::engine::enabled_request_config()?;
    let (base, model, license) = (config.api_base, config.model, config.license);
    if model.is_empty() {
        return Err("未选择远程流式识别模型".to_string());
    }
    // 与 engine.rs 建 provider 时同一套语言语义：'auto'/空 → 不传 language
    let pref = crate::get_language_preference_internal().unwrap_or_else(|| "auto".to_string());
    let language = if pref.trim().is_empty() || pref == "auto" {
        String::new()
    } else {
        pref
    };

    let cache_key = format!(
        "{}|{}|{}|{}",
        base, model, config.account_fingerprint, language
    );
    if let Ok(guard) = OK_CACHE.lock() {
        if let Some((key, at)) = guard.as_ref() {
            if key == &cache_key && at.elapsed() < CACHE_TTL {
                return Ok(());
            }
        }
    }

    let mut ws = tokio::time::timeout(
        TIMEOUT,
        // 预检不属于任何任务：用一次性 probe id（不看不写 CURRENT），
        // 否则会把这次秒关的预检计入上一次录音的任务（见 task_session.rs 顶部注释）。
        open_streaming_ws(
            &base,
            &model,
            &license,
            &language,
            false,
            &crate::task_session::probe_session(),
        ),
    )
    .await
    .map_err(|_| format!("流式识别连接超时（{}s）", TIMEOUT.as_secs()))??;
    // 立即关闭：不发音频 → 不产生费用
    let _ = ws.close(None).await;

    if let Ok(mut guard) = OK_CACHE.lock() {
        *guard = Some((cache_key, Instant::now()));
    }
    info!("✅ 远程流式识别通道预检通过: {} model={}", base, model);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn streaming_connect_and_probe_refuse_before_network_when_disabled() {
        let _guard = crate::audio::transcription::engine::lock_remote_enabled_for_test();
        crate::audio::transcription::set_remote_enabled(false);

        let connect_result = tokio::time::timeout(
            std::time::Duration::from_millis(250),
            open_streaming_ws(
                "http://127.0.0.1:9/v1",
                "unused",
                "unused",
                "",
                false,
                "test",
            ),
        )
        .await
        .expect("关闭闸门必须立即返回，不得等待建连");
        let connect_error = match connect_result {
            Err(error) => error,
            Ok(_) => panic!("关闭后不得建立 WebSocket"),
        };
        assert!(connect_error.contains("远程服务已关闭"));

        let probe_result = tokio::time::timeout(
            std::time::Duration::from_millis(250),
            probe_streaming_channel(),
        )
        .await
        .expect("关闭后的预检不得等待网络或旧缓存");
        assert!(probe_result
            .expect_err("关闭后预检必须拒绝")
            .contains("远程服务已关闭"));
    }

    #[test]
    fn ws_scheme_follows_http_scheme() {
        // https → wss（生产路径；TLS feature 缺失时就在这里暴露）
        assert_eq!(
            ws_base_from("https://api.voxmin.top"),
            "wss://api.voxmin.top"
        );
        // 本地隧道/自建 http → ws 明文
        assert_eq!(ws_base_from("http://127.0.0.1:8788"), "ws://127.0.0.1:8788");
        // remote_api_base() 会带 /v1，必须原样保留
        assert_eq!(
            ws_base_from("https://api.voxmin.top/v1"),
            "wss://api.voxmin.top/v1"
        );
    }

    #[test]
    fn ws_url_includes_model_language_free() {
        assert_eq!(
            build_streaming_ws_url(
                "https://api.voxmin.top/v1",
                "deepgram-nova-3-streaming",
                "zh",
                true
            ),
            "wss://api.voxmin.top/v1/audio/realtime-asr?model=deepgram-nova-3-streaming&language=zh&free=1"
        );
        // language 为空（auto）→ 不拼 language 参数（百炼不接受字面 'auto'）
        assert_eq!(
            build_streaming_ws_url(
                "http://127.0.0.1:8788/v1",
                "qwen-audio-3.0-asr-flash-streaming",
                "",
                false
            ),
            "ws://127.0.0.1:8788/v1/audio/realtime-asr?model=qwen-audio-3.0-asr-flash-streaming"
        );
    }

    #[test]
    fn ws_url_encodes_model_and_language() {
        let url = build_streaming_ws_url("https://h/v1", "a/b c", "zh-Hans", false);
        assert!(url.contains("model=a%2Fb%20c"), "model 未编码: {}", url);
        assert!(
            url.contains("language=zh-Hans"),
            "language 被误编码: {}",
            url
        );
    }

    // ── 断线重连策略（2026-09-24）────────────────────────────────────────
    // 事故复盘：跨境 stall 18~30s，旧策略「连续 3 次失败放弃整场」会把
    // 「冻结后自愈」变成「整场没有字幕」，所以改成「录音期间一直重试」。

    #[test]
    fn retry_keeps_going_while_recording_continues() {
        // 曾经连上过 + 录音还在继续 → 无论失败多少次都继续（退避封顶 10s）
        for failed in 1..50 {
            assert!(
                should_keep_retrying(false, true, failed),
                "录音中第 {} 次失败后不应放弃",
                failed
            );
        }
    }

    #[test]
    fn retry_startup_is_bounded() {
        // 从未连上过（配置错/服务不可达）→ 只试 STARTUP_ATTEMPTS 次，避免无限重连刷屏
        assert!(should_keep_retrying(false, false, 1));
        assert!(!should_keep_retrying(false, false, STARTUP_ATTEMPTS));
        assert!(!should_keep_retrying(false, false, STARTUP_ATTEMPTS + 1));
    }

    #[test]
    fn retry_tail_is_bounded_after_recording_stops() {
        // 录音已停止：只再试 TAIL_ATTEMPTS 次把尾巴送出去，然后放弃
        assert!(should_keep_retrying(true, true, 1));
        assert!(should_keep_retrying(true, true, TAIL_ATTEMPTS - 1));
        assert!(!should_keep_retrying(true, true, TAIL_ATTEMPTS));
    }

    #[test]
    fn backoff_grows_then_caps() {
        assert_eq!(backoff_ms(0), 1_000);
        assert_eq!(backoff_ms(1), 2_000);
        assert_eq!(backoff_ms(2), 4_000);
        assert_eq!(backoff_ms(3), 8_000);
        assert_eq!(backoff_ms(4), 10_000);
        // 超出档位封顶，不会 panic（旧实现 BACKOFFS_MS[attempt] 越界会 panic）
        assert_eq!(backoff_ms(5), 10_000);
        assert_eq!(backoff_ms(99), 10_000);
    }

    #[test]
    fn watchdog_trips_on_idle_frames() {
        use std::time::Duration;
        // 边界：刚好到阈值即判（15s = 连丢 3 次 5s 心跳）
        assert!(!watchdog_trip(Duration::from_millis(14_900)));
        assert!(watchdog_trip(Duration::from_secs(IDLE_TIMEOUT_SECS)));
        // 注意：up_ok=false **不再**参与判定（音乐/掌声会让上游长时间无帧，据此断会话会误杀）
        // —— 回归见 2026-09-24 晚「奏国歌后再无字幕」事故。
    }

    #[test]
    fn recording_gate_distinguishes_pause_stop_and_audio_test() {
        // 音频测试没有录音 manager，不得被误判为停止。
        assert_eq!(
            gate_from_snapshot(false, false, false, false, None),
            RecordingGate::Running
        );
        assert_eq!(
            gate_from_snapshot(true, false, false, true, Some((true, false))),
            RecordingGate::Running
        );
        assert_eq!(
            gate_from_snapshot(true, false, false, true, Some((true, true))),
            RecordingGate::Paused
        );
        // 运行中停止保留尾帧重连；暂停中停止不新建连接。
        assert_eq!(
            gate_from_snapshot(true, true, false, true, Some((true, false))),
            RecordingGate::Stopping
        );
        assert_eq!(
            gate_from_snapshot(true, true, true, true, Some((true, true))),
            RecordingGate::PausedStopping
        );
        // manager 已被 take、停止已完成的竞态仍由终态快照区分。
        assert_eq!(
            gate_from_snapshot(true, false, false, true, None),
            RecordingGate::Stopping
        );
        assert_eq!(
            gate_from_snapshot(true, false, true, true, None),
            RecordingGate::PausedStopping
        );
        // report_error 直接停掉 manager 时，命令层仍 active 也只能终止，不能重连。
        assert_eq!(
            gate_from_snapshot(true, false, false, true, Some((false, false))),
            RecordingGate::InputClosed
        );
        // 热切换旧 receiver 已关闭时只能收尾，绝不能回到暂停等待/恢复重连。
        assert!(!continue_after_pause_wait(RecordingGate::InputClosed));
        assert!(!continue_after_pause_wait(RecordingGate::PausedStopping));
        assert!(continue_after_pause_wait(RecordingGate::Running));
        assert!(continue_after_pause_wait(RecordingGate::Stopping));
    }

    #[test]
    fn input_closed_stops_old_provider_but_keeps_running_stop_tail() {
        // 热切换旧 receiver / feed close：running 或 paused 都只能收尾。
        assert!(input_closed_terminates_provider(
            true,
            RecordingGate::Running,
            true
        ));
        assert!(input_closed_terminates_provider(
            true,
            RecordingGate::Paused,
            true
        ));
        // 运行中停止仍保留 TAIL_ATTEMPTS。
        assert!(!input_closed_terminates_provider(
            true,
            RecordingGate::Stopping,
            true
        ));
        // 输入没关闭时不得误终止。
        assert!(!input_closed_terminates_provider(
            true,
            RecordingGate::Running,
            false
        ));
        // 音频测试没有录音 manager，不套录音闸门。
        assert!(!input_closed_terminates_provider(
            false,
            RecordingGate::Running,
            true
        ));
    }

    // ── 终结判定收敛（2026-10-16，C1）──────────────────────────────────────
    #[test]
    fn classify_error_prefers_structured_code() {
        // 有新网关的 code：code 说了算，message 里有什么都不影响
        assert_eq!(
            classify_gateway_error("qwen-x-realtime", "billing", "暂不可用"),
            (true, false, false)
        );
        assert_eq!(
            classify_gateway_error("qwen-x-realtime", "config", "任意文案"),
            (false, true, false)
        );
        assert_eq!(
            classify_gateway_error("qwen-x-realtime", "param", "任意文案"),
            (false, false, true)
        );
        // 非终结类 code（瞬时错误）：即使文案命中旧子串也必须保持重连
        assert_eq!(
            classify_gateway_error("qwen-x-realtime", "upstream", "该模型暂不可用（瞬时）"),
            (false, false, false)
        );
        assert_eq!(
            classify_gateway_error("doubao-streaming", "unknown", "已下架"),
            (false, false, false)
        );
    }

    #[test]
    fn classify_error_falls_back_to_legacy_markers() {
        // 旧网关（无 code）：保持旧行为，子串匹配仍然有效
        assert_eq!(
            classify_gateway_error("qwen3-asr-flash-realtime", "", "积分不足，请充值"),
            (true, false, false)
        );
        assert_eq!(
            classify_gateway_error("qwen3-asr-flash-realtime", "", "未知 ASR 模型"),
            (false, true, false)
        );
        // -realtime 不再无条件终结：普通错误文案不触发 param
        assert_eq!(
            classify_gateway_error("qwen3-asr-flash-realtime", "", "上游识别任务失败"),
            (false, false, false)
        );
        // -realtime + 参数类文案（language 被拒）才终结
        assert_eq!(
            classify_gateway_error(
                "qwen3-asr-flash-realtime",
                "",
                "Language code 'auto' is not recognized"
            ),
            (false, false, true)
        );
        // 非 -realtime 模型：同样的文案不触发 param（维持旧行为）
        assert_eq!(
            classify_gateway_error("doubao-asr-streaming-2.0", "", "Language code 错误"),
            (false, false, false)
        );
    }
}
