use super::provider::TranscriptionProvider;
use super::remote_asr_provider::RemoteAsrProvider;
use super::worker::TranscriptUpdate;
use super::x_asr_provider::XAsrProvider;
use log::{debug, info, warn};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, Runtime};

pub enum TranscriptionEngine {
    Provider(Arc<dyn TranscriptionProvider>),
}

impl TranscriptionEngine {
    pub async fn is_model_loaded(&self) -> bool {
        match self {
            Self::Provider(provider) => provider.is_model_loaded().await,
        }
    }

    pub async fn get_current_model(&self) -> Option<String> {
        match self {
            Self::Provider(provider) => provider.get_current_model().await,
        }
    }

    pub fn provider_name(&self) -> &str {
        match self {
            Self::Provider(provider) => provider.provider_name(),
        }
    }

    /// Set chunk context for the next transcription call.
    /// Used by streaming providers to emit partial results with correct metadata.
    pub fn set_chunk_context(
        &self,
        sequence_id: u64,
        chunk_start_time: f64,
        audio_start_time: f64,
        audio_end_time: f64,
        duration: f64,
    ) {
        match self {
            Self::Provider(provider) => provider.set_chunk_context(
                sequence_id,
                chunk_start_time,
                audio_start_time,
                audio_end_time,
                duration,
            ),
        }
    }
}

/// 内置默认远程网关地址（生产网关，已上线）。
/// remote_asr_config.json 的 endpoint 字段只存「用户自定义值」：空串 = 未自定义 = 用本默认。
pub const DEFAULT_REMOTE_ENDPOINT: &str = "https://api.voxmin.top";

static REMOTE_ASR_ENDPOINT: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
static REMOTE_ASR_MODEL: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
/// 远程 ASR 模型的 mode（来自网关模型目录：streaming / batch）。空串表示未设置，需回退到模型名后缀判断。
static REMOTE_ASR_MODE: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
/// 远程「离线识别」模型（历史记录重识别/导入转写用，非流式）。
/// 与实时转录的 REMOTE_ASR_MODEL 分开：实时只放流式模型，离线只放非流式模型（2026-09-17 起的产品约定）。
static REMOTE_ASR_OFFLINE_MODEL: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
static REMOTE_TRANSLATE_MODEL: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
/// 远程「实时翻译」模型（2026-10-20 / 0.2.2 拆出，与 REMOTE_TRANSLATE_MODEL 分开）。
///
/// 为什么拆：实时翻译是录音中**逐句高频**调用（每用户 15~20 次/分钟），对上游并发/QPM
/// 敏感 —— doubao-mt 上游试用版 QPM≈40，两个并发用户就打爆（2026-10-19 生产事故，
/// 网关 HANDOVER §58）；普通翻译（翻译页手动）是低频操作，专用 MT 很合适。
/// 网关 2026-10-20 起把 LLM 用途拆成 rt_translate / translate_manual / summary 三勾选，
/// 实时请求带 feature=translate_rt、普通请求带 translate，网关按用途强制校验。
/// 空串 = 未设置；不得回退普通翻译模型（doubao-mt / qwen-mt-flash 可能只允许普通翻译）。
/// 请求侧会发送 remote 哨兵，由网关按 rt_translate 用途选择合法的实时模型。
static REMOTE_TRANSLATE_RT_MODEL: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
/// 远程「会议总结」模型。
///
/// 为什么与 REMOTE_TRANSLATE_MODEL 分开（2026-09-23，与 REMOTE_ASR_OFFLINE_MODEL 同一先例）：
/// 逐句翻译与会议总结对 LLM 的要求相反 —— 翻译要**高频、低温、输出便宜**（qwen-flash），
/// 总结要**低频、可推理、质量好**（deepseek-flash）。网关后台已能给每个模型标用途
/// （both / translate / summary），于是两边的**合法模型集不再相交**：豆包机器翻译只翻译、
/// deepseek-flash 只总结。共用一个持久化字段时，在总结里选一个就会把翻译的选择改掉，
/// 反之亦然（两侧的「失配自动纠正」还会互相打架）。故分开存。
/// 空串 = 未设置 → 总结侧回退到 translate 选择（兼容旧配置，与 offline 的回退同思路）。
static REMOTE_SUMMARY_MODEL: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
static REMOTE_TTS_MODEL: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
static REMOTE_LICENSE: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
static REMOTE_ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 远程配置（endpoint/model/授权码/配置磁盘）所有写入与读取快照共享的唯一事务锁。
/// 顺序固定：持有此锁 → 操作内部字段锁 → 提交或回滚。公开 getter 也取得同一把锁，
/// 事务期间其他线程的读取会阻塞到提交后，不会读到半个新配置。
static REMOTE_CONFIG_TX_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
thread_local! {
    static REMOTE_CONFIG_TX_HELD: std::cell::Cell<bool> = std::cell::Cell::new(false);
}

struct RemoteConfigTxGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl Drop for RemoteConfigTxGuard {
    fn drop(&mut self) {
        REMOTE_CONFIG_TX_HELD.with(|held| held.set(false));
    }
}

fn lock_remote_config_tx() -> RemoteConfigTxGuard {
    let lock = REMOTE_CONFIG_TX_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    REMOTE_CONFIG_TX_HELD.with(|held| held.set(true));
    RemoteConfigTxGuard { _lock: lock }
}

fn remote_config_tx_held() -> bool {
    REMOTE_CONFIG_TX_HELD.with(|held| held.get())
}

/// 进入共享配置事务。若本线程已经持有事务锁（事务内部调用公开 getter/嵌套写），
/// 直接复用同一把锁，避免 std::sync::Mutex 自锁死。
fn with_remote_config_tx<T>(f: impl FnOnce() -> T) -> T {
    if remote_config_tx_held() {
        f()
    } else {
        let _guard = lock_remote_config_tx();
        f()
    }
}

// Read and increment only inside with_remote_config_tx. A new registration
// supersedes older in-flight registrations, including for the same endpoint.
// Every identity change invalidates them, including an A -> B -> A change.
static REGISTRATION_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn invalidate_registrations() -> u64 {
    debug_assert!(remote_config_tx_held());
    REGISTRATION_GENERATION
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        .wrapping_add(1)
}

pub(crate) struct Registration {
    pub(crate) api_base: String,
    generation: u64,
}

impl Registration {
    pub(crate) fn begin() -> Result<Self, String> {
        with_remote_config_tx(|| {
            if license_storage_conflict_known() {
                return Err("license_conflict".to_string());
            }
            Ok(Self {
                api_base: remote_api_base().ok_or_else(|| "远程服务未配置".to_string())?,
                generation: invalidate_registrations(),
            })
        })
    }

    pub(crate) fn commit(self, key: &str) -> Result<(), String> {
        self.commit_with(key, set_remote_license)
    }

    fn commit_with(
        self,
        key: &str,
        save: impl FnOnce(&str) -> Result<(), String>,
    ) -> Result<(), String> {
        with_remote_config_tx(|| {
            if self.generation != REGISTRATION_GENERATION.load(std::sync::atomic::Ordering::Relaxed)
                || remote_api_base().as_deref() != Some(self.api_base.as_str())
            {
                return Err("registration_superseded".to_string());
            }
            if license_storage_conflict_known() {
                return Err("license_conflict".to_string());
            }
            if key.trim().is_empty() {
                return Err("registration_license_save_failed".to_string());
            }
            save(key).map_err(|code| format!("registration_license_save_failed: {code}"))
        })
    }
}

pub const REMOTE_SERVICE_DISABLED_ERROR: &str =
    "远程服务已关闭，请在用户中心 → 远程服务中开启。";

/// 设置远程服务总开关（开启 + 已配置 endpoint 才真正生效）。
pub fn set_remote_enabled(v: bool) {
    with_remote_config_tx(|| {
        if REMOTE_ENABLED.swap(v, std::sync::atomic::Ordering::SeqCst) != v {
            invalidate_registrations();
        }
    });
}

/// 在真正发起网络请求的 choke point 复核总开关，覆盖排队、重试和预热期间被关闭的竞态。
pub fn ensure_remote_enabled() -> Result<(), String> {
    with_remote_config_tx(|| {
        if !remote_enabled() {
            return Err(REMOTE_SERVICE_DISABLED_ERROR.to_string());
        }
        if license_storage_conflict_known() {
            // 已知授权码存储冲突：在重新确认/保存授权码前不发起任何云端调用。
            return Err("license_conflict".to_string());
        }
        Ok(())
    })
}

/// 远程服务是否可用（开关开启 && 已配置服务器地址——有内置默认地址兜底，
/// 「已配置」实际恒成立，可用性只看总开关）。
/// ASR / 翻译端据此切换到远程路径。
pub fn remote_enabled() -> bool {
    with_remote_config_tx(|| {
        REMOTE_ENABLED.load(std::sync::atomic::Ordering::SeqCst) && is_remote_asr_configured()
    })
}

/// 远程开关的原始状态（不含「是否已配置 endpoint」判断，供设置页回显）。
pub fn remote_enabled_raw() -> bool {
    REMOTE_ENABLED.load(std::sync::atomic::Ordering::SeqCst)
}

/// 所有会修改 REMOTE_ENABLED 的测试共用一把锁，并在 Drop 时恢复原值。
#[cfg(test)]
pub(crate) struct RemoteEnabledTestGuard {
    previous: bool,
    _lock: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl Drop for RemoteEnabledTestGuard {
    fn drop(&mut self) {
        set_remote_enabled(self.previous);
    }
}

#[cfg(test)]
pub(crate) fn lock_remote_enabled_for_test() -> RemoteEnabledTestGuard {
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let lock = TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let previous = remote_enabled_raw();
    RemoteEnabledTestGuard {
        previous,
        _lock: lock,
    }
}

pub fn set_remote_asr_config(endpoint: &str, model_name: &str) -> Result<(), String> {
    with_remote_config_tx(|| {
        let config = RemoteAsrPersistedConfig {
            endpoint: endpoint.to_string(),
            model: model_name.to_string(),
            asr_mode: get_remote_asr_mode(),
            asr_offline_model: REMOTE_ASR_OFFLINE_MODEL
                .lock()
                .map(|m| m.clone())
                .unwrap_or_default(),
            translate_model: get_remote_translate_model(),
            translate_rt_model: REMOTE_TRANSLATE_RT_MODEL
                .lock()
                .map(|m| m.clone())
                .unwrap_or_default(),
            summary_model: get_remote_summary_model(),
            tts_model: get_remote_tts_model(),
        };
        if let Err(e) = save_remote_asr_config_to_disk(&config) {
            warn!("Failed to persist remote ASR config: {}", e);
            return Err("remote_config_save_failed".to_string());
        }
        invalidate_registrations();
        // 配置磁盘写成功后才提交内存；失败时旧 endpoint/model 保持不变。
        if let Ok(mut e) = REMOTE_ASR_ENDPOINT.lock() {
            *e = endpoint.to_string();
        }
        if let Ok(mut m) = REMOTE_ASR_MODEL.lock() {
            *m = model_name.to_string();
        }
        Ok(())
    })
}

/// 设置远程服务（server_url + license + model）；license 存 OS keychain，不落明文 JSON。
/// model_name 为空或占位名 "remote" 时不清空/覆盖现有模型选择：用户中心、欢迎弹窗
/// 等只存「地址 + 授权码」的入口不得把已选模型重置成占位名（2026-09-20 日志：
/// set_remote_config 把 mimo 选择覆盖成 "remote"，若非随后重新选择，
/// 录制会拿着占位名走非流式路径打网关必然失败）。
/// endpoint 传空串时不覆盖已存地址（UI 只传授权码、不传地址；地址改动走 set_remote_endpoint）。
pub fn set_remote_config(
    endpoint: &str,
    license: &str,
    model_name: &str,
) -> Result<(), String> {
    let fallback = license_fallback_path();
    set_remote_config_transactional(
        endpoint,
        license,
        model_name,
        &OsKeyringLicenseStore,
        fallback.as_deref(),
        license_storage_policy(),
        save_remote_asr_config_to_disk,
    )
}

/// 只更新远程服务器地址（设置页「高级」入口；空串 = 清除自定义值、恢复内置默认）。
/// 不动 license / 模型选择；持久化到 remote_asr_config.json（endpoint 字段只存自定义值）。
pub fn set_remote_endpoint(endpoint: &str) -> Result<(), String> {
    set_remote_endpoint_with_writer(endpoint, save_remote_asr_config_to_disk)
}

/// 可注入配置写入器的单改地址核心（测试用模拟失败/路径，不触碰真实配置目录）。
fn set_remote_endpoint_with_writer<F>(endpoint: &str, persist_config: F) -> Result<(), String>
where
    F: FnOnce(&RemoteAsrPersistedConfig) -> Result<(), String>,
{
    with_remote_config_tx(|| {
        let config = RemoteAsrPersistedConfig {
            endpoint: endpoint.to_string(),
            model: get_remote_asr_model(),
            asr_mode: get_remote_asr_mode(),
            asr_offline_model: REMOTE_ASR_OFFLINE_MODEL
                .lock()
                .map(|m| m.clone())
                .unwrap_or_default(),
            translate_model: get_remote_translate_model(),
            translate_rt_model: REMOTE_TRANSLATE_RT_MODEL
                .lock()
                .map(|m| m.clone())
                .unwrap_or_default(),
            summary_model: get_remote_summary_model(),
            tts_model: get_remote_tts_model(),
        };
        if let Err(e) = persist_config(&config) {
            warn!("Failed to persist remote endpoint: {}", e);
            return Err("remote_config_save_failed".to_string());
        }
        invalidate_registrations();
        // 单改地址同样先写盘成功，再提交内存 endpoint。
        if let Ok(mut e) = REMOTE_ASR_ENDPOINT.lock() {
            *e = endpoint.to_string();
        }
        Ok(())
    })
}

pub fn get_remote_asr_endpoint() -> String {
    with_remote_config_tx(|| {
        REMOTE_ASR_ENDPOINT
            .lock()
            .map(|e| e.clone())
            .unwrap_or_default()
    })
}

/// 生效的远程服务器地址：用户自定义值，未自定义（空）时回落内置默认地址。
/// 所有实际发起请求/健康检查的消费点一律用这个，不要用 get_remote_asr_endpoint()。
pub fn effective_remote_endpoint() -> String {
    with_remote_config_tx(|| {
        let stored = get_remote_asr_endpoint();
        if stored.is_empty() {
            DEFAULT_REMOTE_ENDPOINT.to_string()
        } else {
            stored
        }
    })
}

pub fn get_remote_asr_model() -> String {
    with_remote_config_tx(|| {
        REMOTE_ASR_MODEL
            .lock()
            .map(|m| m.clone())
            .unwrap_or_default()
    })
}

/// 远程实时 ASR 模型的「显式指定」入口（2026-09-28 竞态修复）。
///
/// 背景：前端模型选择走全局 store，持久化到 remote_asr_config.json 是异步 fire-and-forget；
/// 用户「刚切完模型就点开始录音」时，持久化尚未落盘/未同步到 REMOTE_ASR_MODEL，
/// 引擎解析配置占位名（qwen3-asr-remote）时拿到的还是**上一次**持久化的旧模型 ——
/// 整场录音跑在旧模型上，UI 显示新模型（生产实测：UI 显示 qwen、实际跑了 4.8 分钟 doubao）。
///
/// 修法：开始录音 / 音频测试 / 热切换时，前端把**当前真实选择**（useRemoteModelChoice('asr').value）
/// 一并传给后端，后端调本函数以此为权威：
///   · 空串 / 占位名（"remote"、"qwen3-asr-remote*"）→ 忽略，保留现有选择（坑 #40 同款保护）；
///   · 与当前生效模型不一致 → WARN（这就是「配置滞后」的实锤日志）并以显式指定为准，
///     同步写内存 + 落盘（不再依赖先前的异步持久化）。
/// 返回值：true = 采用了显式指定（含本来就一致的情况）；false = 入参是占位名/空，未动。
/// `apply_explicit_remote_asr_model` 的纯判定部分（便于单测、不触磁盘/全局态）：
/// 入参是真实模型 id 时返回 Some(应采用的模型)；占位名/空串返回 None（不动现有选择）。
pub(crate) fn resolve_explicit_remote_asr_model(explicit: &str) -> Option<String> {
    let explicit = explicit.trim();
    if explicit.is_empty() || explicit == "remote" || explicit.starts_with("qwen3-asr-remote") {
        return None;
    }
    Some(explicit.to_string())
}

pub fn apply_explicit_remote_asr_model(explicit: &str) -> bool {
    with_remote_config_tx(|| {
        let Some(explicit) = resolve_explicit_remote_asr_model(explicit) else {
            return false;
        };
        let current = get_remote_asr_model();
        if current == explicit && get_remote_asr_mode() == "streaming" {
            return true;
        }
        warn!(
            "远程 ASR 模型配置滞后：配置里是 '{}'，调用方显式指定 '{}' —— 以显式指定为准并同步持久化",
            current, explicit
        );
        if let Err(e) = set_remote_models(
            Some(explicit.clone()), Some("streaming".to_string()), None, None, None, None, None,
        ) {
            warn!("同步显式远程 ASR 模型失败: {}", e);
            return false;
        }
        true
    })
}

pub fn get_remote_asr_mode() -> String {
    with_remote_config_tx(|| {
        REMOTE_ASR_MODE
            .lock()
            .map(|m| m.clone())
            .unwrap_or_default()
    })
}

/// 远程离线识别模型（历史记录重识别/导入转写）。未单独设置时回退到实时选择（兼容旧配置）；
/// 但实时选择若是流式模型（-realtime/-streaming）则返回空——离线重识别必须走非流式模型
/// （网关批量端点拒绝流式模型；流式按流式价计费且整段上传会产生重复文本）。
pub fn get_remote_asr_offline_model() -> String {
    with_remote_config_tx(|| {
        let offline = REMOTE_ASR_OFFLINE_MODEL
            .lock()
            .map(|m| m.clone())
            .unwrap_or_default();
        if !offline.is_empty() {
            return offline;
        }
        let realtime = get_remote_asr_model();
        if is_remote_asr_streaming() {
            return String::new();
        }
        realtime
    })
}

/// 判断远程 ASR 模型是否为「流式」：模型 id 带 -realtime / -streaming 后缀。
/// 仅作为「未设置 mode 时」的兜底判断，与网关模型目录的 mode=streaming 约定一致。
/// 注意豆包等新供应商的命名带版本号后缀（如 doubao-asr-streaming-2.0），
/// 因此 -streaming 用「包含」匹配（2026-09-20：设置页漏传 asr_mode 时豆包被
/// 误判成非流式，音频测试走批量端点 400）。
pub fn is_remote_asr_streaming_model(model_name: &str) -> bool {
    model_name.ends_with("-realtime") || model_name.contains("-streaming")
}

/// 远程 ASR 是否走流式：优先用前端传来的 mode（网关模型目录下发），
/// 未设置时回退到模型名后缀（兼容旧配置 / 旧调用路径）。
pub fn is_remote_asr_streaming() -> bool {
    with_remote_config_tx(|| {
        let mode = get_remote_asr_mode();
        if !mode.is_empty() {
            return mode == "streaming";
        }
        is_remote_asr_streaming_model(&get_remote_asr_model())
    })
}

pub fn get_remote_translate_model() -> String {
    with_remote_config_tx(|| {
        REMOTE_TRANSLATE_MODEL
            .lock()
            .map(|m| m.clone())
            .unwrap_or_default()
    })
}

/// 实时翻译（录音中逐句）用的远程模型。未单独设置时返回空串，绝不回退普通翻译模型；
/// 请求侧会把空串转成 remote 哨兵，由网关按 rt_translate 用途选择合法模型。
pub fn get_remote_translate_rt_model() -> String {
    with_remote_config_tx(|| {
        REMOTE_TRANSLATE_RT_MODEL
            .lock()
            .map(|m| m.clone())
            .unwrap_or_default()
    })
}

/// 会议总结用的远程模型。未单独设置时回退到 translate 选择（兼容旧配置 ——
/// 该字段是 2026-09-23 才拆出来的，此前总结与翻译共用 translate）。
pub fn get_remote_summary_model() -> String {
    with_remote_config_tx(|| {
        let m = REMOTE_SUMMARY_MODEL
            .lock()
            .map(|m| m.clone())
            .unwrap_or_default();
        if !m.is_empty() {
            return m;
        }
        get_remote_translate_model()
    })
}

pub fn get_remote_tts_model() -> String {
    with_remote_config_tx(|| {
        REMOTE_TTS_MODEL
            .lock()
            .map(|m| m.clone())
            .unwrap_or_default()
    })
}

/// 同一版本（共享事务锁内）读取的远程请求配置快照。调用方构造一次需要计费/
/// 绑定身份的请求时应只使用这一份 snapshot，不要再分开调 get_remote_license /
/// remote_api_base / get_remote_asr_model，否则仍可能与并发保存交错。
/// 不含 Debug/Serialize 实现，避免误把 license 打进日志。
#[derive(Clone)]
pub struct RemoteRequestConfigSnapshot {
    /// effective endpoint（默认网关已兜底，无尾部 /v1）。
    pub endpoint: String,
    /// endpoint + "/v1"（可直接拼 /audio/transcriptions 等）。
    pub api_base: String,
    /// 远程 ASR 实时模型选择。
    pub model: String,
    /// 远程离线 ASR 有效模型（流式实时模型会回落为空）。
    pub offline_model: String,
    pub asr_mode: String,
    pub translate_model: String,
    pub translate_rt_model: String,
    pub summary_model: String,
    pub tts_model: String,
    /// 当前有效授权码；冲突/读失败尚未恢复时为空（调用方必须暂停云请求）。
    pub license: String,
    /// 与 retranscription 账号绑定相同的单向指纹；license 为空时为空串。
    pub account_fingerprint: String,
    pub remote_enabled: bool,
    pub credential_conflict: bool,
}

/// 在共享事务锁内原子读取 address/model/license/account fingerprint 等。
/// 写入事务进行中时调用方会阻塞到该事务提交或回滚完成，从而拿到同一版本。
pub fn snapshot_remote_request_config() -> RemoteRequestConfigSnapshot {
    with_remote_config_tx(|| {
        let stored_endpoint = REMOTE_ASR_ENDPOINT
            .lock()
            .map(|endpoint| endpoint.clone())
            .unwrap_or_default();
        let endpoint = if stored_endpoint.is_empty() {
            DEFAULT_REMOTE_ENDPOINT.to_string()
        } else {
            stored_endpoint
        };
        let api_base = if endpoint.is_empty() {
            String::new()
        } else {
            format!("{}/v1", endpoint.trim_end_matches('/'))
        };
        let license = get_remote_license_unlocked();
        let account_fingerprint = if license.is_empty() {
            String::new()
        } else {
            crate::audio::retranscription::remote_account_fingerprint(&license)
        };
        let remote_enabled = REMOTE_ENABLED.load(std::sync::atomic::Ordering::SeqCst)
            && !endpoint.is_empty();
        RemoteRequestConfigSnapshot {
            endpoint,
            api_base,
            model: get_remote_asr_model(),
            offline_model: get_remote_asr_offline_model(),
            asr_mode: get_remote_asr_mode(),
            translate_model: get_remote_translate_model(),
            translate_rt_model: get_remote_translate_rt_model(),
            summary_model: get_remote_summary_model(),
            tts_model: get_remote_tts_model(),
            license,
            account_fingerprint,
            remote_enabled,
            credential_conflict: license_storage_conflict_known(),
        }
    })
}

/// Account management remains available when paid remote features are off.
/// Anonymous feedback uses snapshot_remote_request_config directly.
pub(crate) fn account_request_config() -> Result<RemoteRequestConfigSnapshot, String> {
    let config = snapshot_remote_request_config();
    if config.credential_conflict {
        return Err("license_conflict".to_string());
    }
    if config.license.is_empty() {
        return Err("远程服务未配置（缺少授权码）".to_string());
    }
    Ok(config)
}

/// Check the switch before any credential lookup. All fields used for the
/// request are captured together, without holding a lock during network I/O.
pub(crate) fn enabled_request_config() -> Result<RemoteRequestConfigSnapshot, String> {
    with_remote_config_tx(|| {
        ensure_remote_enabled()?;
        account_request_config()
    })
}

pub(crate) fn remote_settings_snapshot() -> (String, RemoteRequestConfigSnapshot) {
    with_remote_config_tx(|| (get_remote_asr_endpoint(), snapshot_remote_request_config()))
}

fn remote_asr_selection() -> (String, String, bool) {
    with_remote_config_tx(|| {
        (
            effective_remote_endpoint(),
            get_remote_asr_model(),
            is_remote_asr_streaming(),
        )
    })
}

/// 上次尝试惰性重读 keychain 的时刻（节流用，避免热路径狂读凭据管理器）
static LAST_LICENSE_RELOAD: std::sync::LazyLock<std::sync::Mutex<Option<std::time::Instant>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

/// 取授权码。
///
/// 缓存为空时**惰性重读一次 keychain**（≥3 秒节流）：启动早期凭据管理器偶发不可用时，
/// 以前会把「空」缓存一整个会话，用户必须去设置页手动重填或重开欢迎弹窗才能恢复
/// （2026-09-30 实测：用户中心积分一直出不来，开一次欢迎页就好了）。
/// 现在只要后续任意一次调用时能读到，就自动恢复，无需用户操作。
pub fn get_remote_license() -> String {
    with_remote_config_tx(get_remote_license_unlocked)
}

fn get_remote_license_unlocked() -> String {
    if license_storage_conflict_known() {
        // 已知冲突后即使旧缓存/明文可读，也不能把它当作当前账号继续使用。
        return String::new();
    }
    let cached = REMOTE_LICENSE.lock().map(|l| l.clone()).unwrap_or_default();
    if !cached.is_empty() {
        return cached;
    }

    // 缓存为空 → 考虑重读
    let should_try = {
        match LAST_LICENSE_RELOAD.lock() {
            Ok(mut last) => match *last {
                Some(t) if t.elapsed() < std::time::Duration::from_secs(3) => false,
                _ => {
                    *last = Some(std::time::Instant::now());
                    true
                }
            },
            Err(_) => false,
        }
    };
    if !should_try {
        return String::new();
    }

    let fresh = load_license_from_keyring();
    if fresh.is_empty() {
        return String::new();
    }
    invalidate_registrations();
    log::info!("授权码已从 keychain 惰性恢复（{} 字符）", fresh.chars().count());
    if let Ok(mut l) = REMOTE_LICENSE.lock() {
        *l = fresh.clone();
    }
    fresh
}

/// 只设置授权码（供自动注册后写入），并持久化到 keychain。
/// 返回非敏感错误码；写入/回读验证失败时不会把新授权码设为内存中的当前账号。
pub fn set_remote_license(license: &str) -> Result<(), String> {
    let fallback = license_fallback_path();
    set_remote_license_with_store(
        &OsKeyringLicenseStore,
        fallback.as_deref(),
        license_storage_policy(),
        license,
    )
}

/// 设置各能力的远程模型（模型选择器），并持久化到磁盘。
/// `asr_mode` 由前端从网关 /v1/models 的 mode 字段透传，用于决定远程 ASR 走流式还是非流式。
/// `asr_offline` 是历史记录离线重识别专用的远程模型（非流式），与实时选择分开存。
/// `translate_rt` 是录音中逐句实时翻译专用（0.2.2 拆出；翻译页手动翻译用 translate）。
pub fn set_remote_models(
    asr: Option<String>,
    asr_mode: Option<String>,
    translate: Option<String>,
    tts: Option<String>,
    asr_offline: Option<String>,
    summary: Option<String>,
    translate_rt: Option<String>,
) -> Result<(), String> {
    set_remote_models_with_writer(
        asr,
        asr_mode,
        translate,
        tts,
        asr_offline,
        summary,
        translate_rt,
        save_remote_asr_config_to_disk,
    )
}

/// 可注入配置写入器的模型保存核心（测试失败路径；不触碰真实配置目录）。
fn set_remote_models_with_writer<F>(
    asr: Option<String>,
    asr_mode: Option<String>,
    translate: Option<String>,
    tts: Option<String>,
    asr_offline: Option<String>,
    summary: Option<String>,
    translate_rt: Option<String>,
    persist_config: F,
) -> Result<(), String>
where
    F: FnOnce(&RemoteAsrPersistedConfig) -> Result<(), String>,
{
    with_remote_config_tx(|| {
        let new_asr = asr.unwrap_or_else(get_remote_asr_model);
        let new_asr_mode = asr_mode.unwrap_or_else(get_remote_asr_mode);
        let new_translate = translate.unwrap_or_else(get_remote_translate_model);
        let new_translate_rt = translate_rt.unwrap_or_else(get_remote_translate_rt_model);
        let new_tts = tts.unwrap_or_else(get_remote_tts_model);
        let new_asr_offline = asr_offline.unwrap_or_else(|| {
            REMOTE_ASR_OFFLINE_MODEL
                .lock()
                .map(|m| m.clone())
                .unwrap_or_default()
        });
        let new_summary_value = summary.unwrap_or_else(|| {
            REMOTE_SUMMARY_MODEL
                .lock()
                .map(|m| m.clone())
                .unwrap_or_default()
        });
        // 旧实现先改内存再调用 get_remote_summary_model()，空 summary 会回退到
        // translate 选择；写盘字段保持同样的有效值，内存原始 summary 则按输入保留。
        let effective_summary = if new_summary_value.is_empty() {
            new_translate.clone()
        } else {
            new_summary_value.clone()
        };
        let config = RemoteAsrPersistedConfig {
            endpoint: get_remote_asr_endpoint(),
            model: new_asr.clone(),
            asr_mode: new_asr_mode.clone(),
            asr_offline_model: new_asr_offline.clone(),
            translate_model: new_translate.clone(),
            translate_rt_model: new_translate_rt.clone(),
            summary_model: effective_summary,
            tts_model: new_tts.clone(),
        };
        if let Err(e) = persist_config(&config) {
            warn!("Failed to persist remote model config: {}", e);
            return Err("remote_config_save_failed".to_string());
        }
        // 所有选项只在磁盘写成功后一起提交，失败不留半套内存模型。
        if let Ok(mut g) = REMOTE_ASR_MODEL.lock() {
            *g = new_asr;
        }
        if let Ok(mut g) = REMOTE_ASR_MODE.lock() {
            *g = new_asr_mode;
        }
        if let Ok(mut g) = REMOTE_TRANSLATE_MODEL.lock() {
            *g = new_translate;
        }
        if let Ok(mut g) = REMOTE_TRANSLATE_RT_MODEL.lock() {
            *g = new_translate_rt;
        }
        if let Ok(mut g) = REMOTE_TTS_MODEL.lock() {
            *g = new_tts;
        }
        if let Ok(mut g) = REMOTE_ASR_OFFLINE_MODEL.lock() {
            *g = new_asr_offline;
        }
        if let Ok(mut g) = REMOTE_SUMMARY_MODEL.lock() {
            *g = new_summary_value;
        }
        Ok(())
    })
}

/// 远程 ASR 是否已配置：基于 effective 地址（内置默认兜底，实际恒为 true；
/// 远程可用性只看 remote.enabled 总开关）。
pub fn is_remote_asr_configured() -> bool {
    with_remote_config_tx(|| !effective_remote_endpoint().is_empty())
}

/// 网关 /v1 根地址（基于 effective 地址；有内置默认兜底，实际永不返回 None）。
/// ASR / 翻译 / TTS / 总结都拼在其后。
pub fn remote_api_base() -> Option<String> {
    with_remote_config_tx(|| {
        let endpoint = effective_remote_endpoint();
        if endpoint.is_empty() {
            return None;
        }
        Some(format!("{}/v1", endpoint.trim_end_matches('/')))
    })
}

/// 健康检查地址（网关 /health，无需鉴权）。
pub fn remote_health_url(endpoint: &str) -> String {
    format!("{}/health", endpoint.trim_end_matches('/'))
}

// ── Persistence ──────────────────────────────────────────────────────
// Saves remote ASR endpoint+model to a JSON file in the OS config directory,
// and restores it on the next app launch.

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RemoteAsrPersistedConfig {
    endpoint: String,
    model: String,
    #[serde(default)]
    asr_mode: String,
    #[serde(default)]
    asr_offline_model: String,
    #[serde(default)]
    translate_model: String,
    /// 实时翻译专用模型（0.2.2 新增；旧配置文件无此字段 → 空串 → 回退 translate_model）
    #[serde(default)]
    translate_rt_model: String,
    #[serde(default)]
    summary_model: String,
    #[serde(default)]
    tts_model: String,
}

fn get_remote_asr_config_path() -> Option<PathBuf> {
    let mut path = dirs::config_dir()?;
    path.push("voxminutes");
    path.push("remote_asr_config.json");
    Some(path)
}

fn save_remote_asr_config_to_disk(config: &RemoteAsrPersistedConfig) -> Result<(), String> {
    let path = get_remote_asr_config_path()
        .ok_or_else(|| "Could not determine config directory".to_string())?;
    save_remote_asr_config_to_path(config, &path)
}

/// 写配置到显式路径（测试用 CLI 以外的路径也可通过 `set_remote_config_transactional`
/// 的注入闭包模拟）。先写同目录临时文件再替换，写入失败时不会把新 endpoint
/// 留在正式配置文件里；Windows `rename` 不能覆盖已有文件，失败时再走删旧重命名。
fn save_remote_asr_config_to_path(
    config: &RemoteAsrPersistedConfig,
    path: &std::path::Path,
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create config directory: {}", e))?;
    }
    let json = serde_json::to_string_pretty(config)
        .map_err(|e| format!("Failed to serialize remote ASR config: {}", e))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("remote_asr_config.json");
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let temp_path = path.with_file_name(format!(
        ".{}.tmp-{}-{}",
        file_name,
        std::process::id(),
        nonce
    ));
    let previous = std::fs::read(path).ok();
    if let Err(e) = std::fs::write(&temp_path, &json) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(format!("Failed to write remote ASR config: {}", e));
    }
    if let Err(first_err) = std::fs::rename(&temp_path, path) {
        // std::fs::rename 在 Windows 上不覆盖已存在文件：删旧后重命名是最后的
        // 原子替换路径；若仍失败则正式文件不会包含本次新 endpoint。
        let replaced = if path.exists() {
            std::fs::remove_file(path)
                .and_then(|_| std::fs::rename(&temp_path, path))
                .is_ok()
        } else {
            false
        };
        if !replaced {
            if let Some(previous) = previous {
                let _ = std::fs::write(path, previous);
            }
            let _ = std::fs::remove_file(&temp_path);
            return Err(format!("Failed to replace remote ASR config: {}", first_err));
        }
    }
    info!("Persisted remote ASR config to {}", path.display());
    Ok(())
}

// ── License 存 OS keychain ────────────────────────────────────────────
// Windows 走凭据管理器，macOS 走钥匙串，Linux 走 Secret Service（libsecret）。
// 读取在启动时做一次并缓存到 REMOTE_LICENSE，热路径不再访问 keychain。

const KEYRING_SERVICE: &str = "voxminutes";
const KEYRING_USER: &str = "remote-license";

/// 授权码的文件兜底路径（`<app_data>/remote_license`）。
///
/// 历史：Windows 凭据管理器曾出现读不回来的问题，于是旧版在用户数据目录另存了一份
/// 明文副本。Windows 现在以凭据管理器为唯一权威存储：启动时只把这份明文当迁移源，
/// 写入并回读一致后才删除；回读失败/凭据管理器不可用则保留明文供下次启动恢复。
/// 非 Windows 保持原来的「keychain 优先 + 明文兜底（并自愈写回）」行为。
fn license_fallback_path() -> Option<std::path::PathBuf> {
    get_remote_asr_config_path().map(|p| p.with_file_name("remote_license"))
}

/// Windows 是否以原生凭据管理器为唯一权威（旧版明文文件只作为迁移源/恢复源）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LicenseStoragePolicy {
    /// 非 Windows 的原有行为：keychain 优先，明文文件兜底并自愈写回。
    PortableFallback,
    /// Windows：凭据管理器权威；明文副本在「写入 + 回读一致」后才删除。
    WindowsKeyringAuthoritative,
}

fn license_storage_policy() -> LicenseStoragePolicy {
    if cfg!(target_os = "windows") {
        LicenseStoragePolicy::WindowsKeyringAuthoritative
    } else {
        LicenseStoragePolicy::PortableFallback
    }
}

/// 空授权码在 Windows 上连内存缓存也不能清：空设置保存/启动竞态不得让当前会话
/// 突然变成无授权码。非 Windows 保持旧行为。
fn empty_license_input_is_ignored(license: &str, policy: LicenseStoragePolicy) -> bool {
    policy == LicenseStoragePolicy::WindowsKeyringAuthoritative && license.trim().is_empty()
}

/// 最近一次授权码存储操作的非敏感状态（绝不包含授权码、明文或内容摘要）。
#[derive(Debug, Clone)]
struct LicenseStorageStatus {
    state: &'static str,
    conflict: bool,
    code: Option<String>,
}

impl LicenseStorageStatus {
    fn unavailable() -> Self {
        Self {
            state: "unavailable",
            conflict: false,
            code: Some("not_loaded".to_string()),
        }
    }
    fn ok() -> Self {
        Self {
            state: "ok",
            conflict: false,
            code: None,
        }
    }
    fn conflict() -> Self {
        Self {
            state: "conflict",
            conflict: true,
            code: Some("license_conflict".to_string()),
        }
    }
    fn read_failed(code: &str) -> Self {
        Self {
            state: "read_failed",
            conflict: false,
            code: Some(code.to_string()),
        }
    }
    fn save_failed(code: &str, conflict: bool) -> Self {
        Self {
            state: "save_failed",
            conflict,
            code: Some(code.to_string()),
        }
    }
    /// 回滚/清理无法验证：当作需要人工确认的冲突状态，云端必须暂停。
    fn attention_required(code: &str) -> Self {
        Self {
            state: "conflict",
            conflict: true,
            code: Some(code.to_string()),
        }
    }
}

static REMOTE_LICENSE_STORAGE_STATUS: std::sync::LazyLock<
    std::sync::Mutex<LicenseStorageStatus>,
> = std::sync::LazyLock::new(|| {
    std::sync::Mutex::new(LicenseStorageStatus::unavailable())
});

fn set_license_storage_status(status: LicenseStorageStatus) {
    if let Ok(mut slot) = REMOTE_LICENSE_STORAGE_STATUS.lock() {
        *slot = status;
    }
}

fn license_storage_conflict_known() -> bool {
    REMOTE_LICENSE_STORAGE_STATUS
        .lock()
        .map(|status| status.conflict)
        .unwrap_or(false)
}

fn current_license_storage_code() -> Option<String> {
    REMOTE_LICENSE_STORAGE_STATUS
        .lock()
        .ok()
        .and_then(|status| status.code.clone())
}

/// 给前端/调用方读取的非敏感存储状态：
/// `{ state: ok|conflict|read_failed|save_failed|unavailable, conflict: bool, code: string|null, active: bool }`。
/// `code` 是稳定的、无敏感信息的机器可读值（如 `license_conflict` /
/// `credential_write_failed` / `credential_readback_failed` / `*_cleanup_pending`）。
/// `active` 仅表示当前内存是否有授权码，不是授权码本身。
pub fn remote_license_storage_status() -> serde_json::Value {
    with_remote_config_tx(|| {
        let (state, conflict, code) = match REMOTE_LICENSE_STORAGE_STATUS.lock() {
            Ok(status) => (status.state, status.conflict, status.code.clone()),
            Err(_) => ("unavailable", false, Some("status_unavailable".to_string())),
        };
        let active = REMOTE_LICENSE
            .lock()
            .map(|license| !license.is_empty())
            .unwrap_or(false);
        serde_json::json!({
            "state": state,
            "conflict": conflict,
            "code": code,
            "active": active,
        })
    })
}

/// 冲突标记放在旧明文文件旁边：生产路径 `remote_license` →
/// `remote_license.conflict.json`。只存单向指纹与时间，绝不存授权码/明文。
fn license_conflict_marker_path(
    fallback_path: Option<&std::path::Path>,
) -> Option<std::path::PathBuf> {
    let path = fallback_path?;
    let name = path.file_name()?.to_string_lossy();
    if name.is_empty() {
        return None;
    }
    Some(path.with_file_name(format!("{name}.conflict.json")))
}

/// 非加密用途的稳定单向指纹（两路 FNV-1a + 长度混合），够用于比较两个
/// 凭据是否相同；不会写出授权码/明文本身。不是用于口令存储的哈希。
fn license_fingerprint(license: &str) -> String {
    let bytes = license.as_bytes();
    let mut h1: u64 = 0xcbf29ce484222325;
    let mut h2: u64 = 0x9e3779b97f4a7c15;
    for (i, b) in bytes.iter().enumerate() {
        h1 ^= *b as u64;
        h1 = h1.wrapping_mul(0x100000001b3);
        h2 ^= (*b as u64).wrapping_add((i as u64).wrapping_mul(0x9e3779b1));
        h2 = h2.rotate_left(7).wrapping_mul(0x100000001b3);
    }
    h1 ^= bytes.len() as u64;
    h2 ^= (bytes.len() as u64).rotate_left(17);
    format!("{:016x}{:016x}", h1, h2)
}

fn license_conflict_marker_present(fallback_path: Option<&std::path::Path>) -> bool {
    license_conflict_marker_path(fallback_path)
        .map(|path| path.exists())
        .unwrap_or(false)
}

fn write_license_conflict_marker(
    fallback_path: Option<&std::path::Path>,
    keychain_license: &str,
    plaintext_license: &str,
) -> Result<(), String> {
    let Some(path) = license_conflict_marker_path(fallback_path) else {
        return Err("conflict_marker_path_unavailable".to_string());
    };
    let marker = serde_json::json!({
        "version": 1,
        "conflict": true,
        "kind": "conflict",
        "keychain_fingerprint": license_fingerprint(keychain_license),
        "plaintext_fingerprint": license_fingerprint(plaintext_license),
        "detected_at_unix_secs": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    });
    let body = serde_json::to_string_pretty(&marker)
        .map_err(|e| format!("serialize conflict marker: {e}"))?;
    std::fs::write(&path, body).map_err(|e| format!("write conflict marker: {e}"))
}

/// 回滚无法验证时写 "需要人工处理" 标记：重启后也不能静默启用未经确认的
/// 授权码。与普通冲突一样只含指纹/原因，不含明文；只有显式经验证的新保存
/// 才会清除它。旧版普通冲突 marker（无 kind 字段）不按 attention 处理。
fn write_license_attention_marker(
    fallback_path: Option<&std::path::Path>,
    attempted_license: &str,
) -> Result<(), String> {
    let Some(path) = license_conflict_marker_path(fallback_path) else {
        return Err("conflict_marker_path_unavailable".to_string());
    };
    let marker = serde_json::json!({
        "version": 1,
        "conflict": true,
        "kind": "attention",
        "reason": "credential_rollback_failed",
        "attempted_fingerprint": license_fingerprint(attempted_license),
        "detected_at_unix_secs": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    });
    let body = serde_json::to_string_pretty(&marker)
        .map_err(|e| format!("serialize attention marker: {e}"))?;
    std::fs::write(&path, body).map_err(|e| format!("write attention marker: {e}"))
}

fn license_conflict_marker_requires_attention(fallback_path: Option<&std::path::Path>) -> bool {
    let Some(path) = license_conflict_marker_path(fallback_path) else {
        return false;
    };
    let Ok(body) = std::fs::read_to_string(&path) else {
        // 标记存在但读不了：不能证明只是普通冲突，保守地按需要处理。
        return true;
    };
    match serde_json::from_str::<serde_json::Value>(&body) {
        Ok(value) => value.get("kind").and_then(|kind| kind.as_str()) == Some("attention"),
        Err(_) => true,
    }
}

fn clear_license_conflict_marker(
    fallback_path: Option<&std::path::Path>,
) -> Result<(), String> {
    let Some(path) = license_conflict_marker_path(fallback_path) else {
        return Ok(());
    };
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// 可注入的系统凭据存储接口。生产实现是原生 `keyring`（Windows 走凭据管理器）；
/// 测试注入内存实现，绝不读写真实系统凭据。
trait LicenseCredentialStore {
    /// `Ok(None)` = 确实没有条目；`Err` = 凭据管理器不可用 / 读取失败。
    fn read_license(&self) -> Result<Option<String>, String>;
    fn write_license(&self, license: &str) -> Result<(), String>;
    /// 回滚到「原本没有凭据」时需要真正删除条目；否则重启可能静默启用未验证值。
    fn delete_license(&self) -> Result<(), String>;
}

struct OsKeyringLicenseStore;

impl LicenseCredentialStore for OsKeyringLicenseStore {
    fn read_license(&self) -> Result<Option<String>, String> {
        let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER)
            .map_err(|e| e.to_string())?;
        match entry.get_password() {
            Ok(password) => Ok(Some(password)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    fn write_license(&self, license: &str) -> Result<(), String> {
        let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER)
            .map_err(|e| e.to_string())?;
        entry.set_password(license).map_err(|e| e.to_string())
    }

    fn delete_license(&self) -> Result<(), String> {
        let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER)
            .map_err(|e| e.to_string())?;
        match entry.delete_credential() {
            Ok(()) => Ok(()),
            Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
}

fn read_license_file(path: Option<&std::path::Path>) -> String {
    let Some(path) = path else { return String::new() };
    match std::fs::read_to_string(path) {
        Ok(s) => s.trim().to_string(),
        Err(_) => String::new(),
    }
}

/// 写（空串 = 删除）明文兜底文件，沿用旧日志措辞（只记字符数，不记内容）。
fn write_license_file(path: Option<&std::path::Path>, license: &str) -> Result<(), String> {
    let Some(path) = path else { return Ok(()) };
    let r = if license.is_empty() {
        std::fs::remove_file(path).or_else(|e| {
            // 文件本来就不存在不算错
            if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) }
        })
    } else {
        std::fs::write(path, license)
    };
    match r {
        Ok(()) => {
            log::info!(
                "License fallback file {} ({} 字符)",
                if license.is_empty() { "removed" } else { "written" },
                license.chars().count()
            );
            Ok(())
        }
        Err(e) => {
            warn!("Failed to write license fallback file: {}", e);
            Err(e.to_string())
        }
    }
}

/// 仅删除迁移完成的明文副本；文件不存在视为成功。
fn remove_license_file(path: Option<&std::path::Path>) -> Result<(), String> {
    let Some(path) = path else { return Ok(()) };
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// 非 Windows：保留旧行为 —— keychain 有值就同步文件兜底；没有就从文件恢复并自愈写回。
fn load_license_portable<S: LicenseCredentialStore + ?Sized>(
    store: &S,
    fallback_path: Option<&std::path::Path>,
) -> (String, LicenseStorageStatus) {
    let mut read_failed = false;
    match store.read_license() {
        Ok(Some(from_keychain)) if !from_keychain.is_empty() => {
            if read_license_file(fallback_path) != from_keychain {
                let _ = write_license_file(fallback_path, &from_keychain);
            }
            return (from_keychain, LicenseStorageStatus::ok());
        }
        Ok(None) => log::info!("Keychain: 尚未保存授权码（首次运行属正常）"),
        Ok(Some(_)) => {}
        Err(e) => {
            log::warn!("Keychain: 读取授权码失败（本次会话将无授权码）: {}", e);
            read_failed = true;
        }
    }
    let from_file = read_license_file(fallback_path);
    if !from_file.is_empty() {
        log::info!(
            "Keychain 无授权码，已从文件兜底恢复（{} 字符）—— 本次会尝试写回 keychain",
            from_file.chars().count()
        );
        match store.write_license(&from_file) {
            Ok(()) => {
                log::info!("Keychain: 已自愈写回授权码");
                return (from_file, LicenseStorageStatus::ok());
            }
            Err(e) => {
                warn!("Keychain: 自愈写回失败（不影响本次会话）: {}", e);
                let status = if read_failed {
                    LicenseStorageStatus::read_failed("credential_read_failed")
                } else {
                    LicenseStorageStatus::save_failed("credential_write_failed", false)
                };
                return (from_file, status);
            }
        }
    }
    if read_failed {
        (
            String::new(),
            LicenseStorageStatus::read_failed("credential_read_failed"),
        )
    } else {
        (String::new(), LicenseStorageStatus::ok())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LicenseSaveOutcome {
    /// keychain（Windows 还要求独立回读）写入验证成功，旧材料清理完成。
    Saved,
    /// keychain 已写入且回读验证成功，但旧明文/冲突标记未能删除，需要调用方提示。
    VerifiedCleanupPending,
}

/// 非 Windows：保留旧行为 —— 非空授权码写 keychain 并始终维护明文兜底；
/// 空值不动 keychain、只删除明文文件（显式登出语义）。
fn save_license_portable<S: LicenseCredentialStore + ?Sized>(
    store: &S,
    fallback_path: Option<&std::path::Path>,
    license: &str,
) -> Result<LicenseSaveOutcome, String> {
    let mut failure: Option<&'static str> = None;
    if license.is_empty() {
        log::info!("Keychain: 收到空授权码，保留已有条目（不再删除）");
    } else {
        match store.write_license(license) {
            Ok(()) => log::info!("Keychain: 授权码已保存（{} 字符）", license.chars().count()),
            Err(e) => {
                warn!("Failed to save license to keychain: {}", e);
                failure = Some("credential_write_failed");
            }
        }
    }
    if let Err(e) = write_license_file(fallback_path, license) {
        warn!("Failed to write license fallback file: {}", e);
        failure = Some("credential_fallback_write_failed");
    }
    match failure {
        Some(code) => {
            set_license_storage_status(LicenseStorageStatus::save_failed(code, false));
            Err(code.to_string())
        }
        None => {
            set_license_storage_status(LicenseStorageStatus::ok());
            Ok(LicenseSaveOutcome::Saved)
        }
    }
}

/// Windows：把旧明文授权码迁移到凭据管理器。只有写入成功且**独立回读**一致后
/// 才删除明文副本；任何一步失败都保留明文，供本次会话和下次启动恢复/重试。
fn migrate_license_plaintext_to_keychain<S: LicenseCredentialStore + ?Sized>(
    store: &S,
    fallback_path: Option<&std::path::Path>,
    plaintext: &str,
) -> bool {
    if let Err(e) = store.write_license(plaintext) {
        warn!(
            "Keychain: legacy plaintext license migration write failed; plaintext retained for recovery: {}",
            e
        );
        return false;
    }
    match store.read_license() {
        Ok(Some(readback)) if readback == plaintext => {
            match remove_license_file(fallback_path) {
                Ok(()) => info!(
                    "Keychain: migrated legacy plaintext license after verified readback ({} chars); removed plaintext copy",
                    plaintext.chars().count()
                ),
                Err(e) => warn!(
                    "Keychain: migration verified but removing legacy plaintext failed (will retry next start): {}",
                    e
                ),
            }
            true
        }
        Ok(Some(_)) => {
            warn!("Keychain: migration readback did not match; legacy plaintext retained for recovery");
            false
        }
        Ok(None) => {
            warn!("Keychain: migration readback found no credential; legacy plaintext retained for recovery");
            false
        }
        Err(e) => {
            warn!(
                "Keychain: migration readback failed; legacy plaintext retained for recovery: {}",
                e
            );
            false
        }
    }
}

/// Windows：凭据管理器权威。与明文冲突时两边都保留并持久化冲突、暂停云端；
/// 只有相等验证、只剩一方材料或经验证的新保存才解除。keychain 为空/读不到
/// 且无已知冲突时才用明文恢复。
fn load_license_windows<S: LicenseCredentialStore + ?Sized>(
    store: &S,
    fallback_path: Option<&std::path::Path>,
) -> (String, LicenseStorageStatus) {
    let plaintext = read_license_file(fallback_path);
    let marker_present = license_conflict_marker_present(fallback_path);

    // 已持久化的冲突优先于本次读取结果：就算凭据管理器现在读到值/读失败/
    // 明文仍在，也不能静默选 A 或 B。只有可验证的相等或只剩一方材料才解除。
    if marker_present {
        if license_conflict_marker_requires_attention(fallback_path) {
            warn!(
                "Keychain: persisted attention marker requires explicit verified save; cloud stays paused"
            );
            return (
                String::new(),
                LicenseStorageStatus::attention_required("credential_rollback_failed"),
            );
        }
        match store.read_license() {
            Ok(Some(keychain_license)) if !keychain_license.is_empty() => {
                if plaintext.is_empty() {
                    let _ = clear_license_conflict_marker(fallback_path);
                    info!(
                        "Keychain: persisted license conflict marker cleared because no legacy plaintext copy remains ({} chars)",
                        keychain_license.chars().count()
                    );
                    return (keychain_license, LicenseStorageStatus::ok());
                }
                if keychain_license == plaintext {
                    match clear_license_conflict_marker(fallback_path) {
                        Ok(()) => info!(
                            "Keychain: persisted license conflict resolved — keychain and plaintext now match ({} chars)",
                            keychain_license.chars().count()
                        ),
                        Err(e) => warn!(
                            "Keychain: license conflict resolved but marker removal failed (will retry): {}",
                            e
                        ),
                    }
                    return (keychain_license, LicenseStorageStatus::ok());
                }
                warn!(
                    "Keychain: persisted license conflict still active — keychain={} chars, plaintext={} chars; keeping both and pausing cloud until verified resolution",
                    keychain_license.chars().count(),
                    plaintext.chars().count()
                );
                return (String::new(), LicenseStorageStatus::conflict());
            }
            Ok(None) | Ok(Some(_)) => {
                if plaintext.is_empty() {
                    let _ = clear_license_conflict_marker(fallback_path);
                    return (String::new(), LicenseStorageStatus::ok());
                }
                warn!(
                    "Keychain: persisted license conflict still active — no usable keychain value; plaintext retained and cloud paused"
                );
                return (String::new(), LicenseStorageStatus::conflict());
            }
            Err(e) => {
                warn!(
                    "Keychain: credential read failed while a persisted license conflict is active; cloud stays paused: {}",
                    e
                );
                return (String::new(), LicenseStorageStatus::conflict());
            }
        }
    }

    match store.read_license() {
        Ok(Some(keychain_license)) if !keychain_license.is_empty() => {
            if plaintext == keychain_license {
                match remove_license_file(fallback_path) {
                    Ok(()) => info!(
                        "Keychain: legacy plaintext license matches the keychain value; removed duplicate plaintext copy ({} chars)",
                        keychain_license.chars().count()
                    ),
                    Err(e) => warn!(
                        "Keychain: could not remove duplicate legacy plaintext license copy: {}",
                        e
                    ),
                }
            } else if !plaintext.is_empty() {
                // 两份材料都能读到且不同：不能选任何一个当作当前账号。先持久化
                // 非敏感冲突状态，再让本次与后续（即使读失败）都暂停云端。
                match write_license_conflict_marker(fallback_path, &keychain_license, &plaintext) {
                    Ok(()) => info!(
                        "Keychain: license conflict recorded in non-secret marker (keychain={} chars, plaintext={} chars)",
                        keychain_license.chars().count(),
                        plaintext.chars().count()
                    ),
                    Err(e) => warn!(
                        "Keychain: license conflict could not be persisted; keeping both and pausing cloud for this session: {}",
                        e
                    ),
                }
                warn!(
                    "Keychain: license credential conflict — keychain and legacy plaintext differ; keeping both, pausing cloud until verified resolution (keychain={} chars, plaintext={} chars)",
                    keychain_license.chars().count(),
                    plaintext.chars().count()
                );
                return (String::new(), LicenseStorageStatus::conflict());
            }
            info!(
                "授权码已从 keychain 载入（{} 字符）",
                keychain_license.chars().count()
            );
            (keychain_license, LicenseStorageStatus::ok())
        }
        Ok(_) => {
            if plaintext.is_empty() {
                log::info!("Keychain: 尚未保存授权码（首次运行属正常）");
                return (String::new(), LicenseStorageStatus::ok());
            }
            log::info!(
                "Keychain: found legacy plaintext license ({} chars); attempting migration to Windows Credential Manager",
                plaintext.chars().count()
            );
            migrate_license_plaintext_to_keychain(store, fallback_path, &plaintext);
            if license_conflict_marker_present(fallback_path) {
                // 迁移前不应有冲突标记；若遗留了标记则保持暂停，不再猜账号。
                (String::new(), LicenseStorageStatus::conflict())
            } else if read_license_file(fallback_path).is_empty() {
                // 迁移流程只有在验证通过后才删除明文。
                (plaintext, LicenseStorageStatus::ok())
            } else {
                (
                    plaintext,
                    LicenseStorageStatus::save_failed("credential_migration_failed", false),
                )
            }
        }
        Err(e) => {
            // 凭据管理器暂时不可用：保留并使用明文副本，下次启动再重试迁移。
            warn!(
                "Keychain: unable to read Windows credential (temporarily unavailable?); retaining and using legacy plaintext copy if present: {}",
                e
            );
            (
                plaintext,
                LicenseStorageStatus::read_failed("credential_read_failed"),
            )
        }
    }
}

/// Windows：保存后必须独立回读验证；验证成功才删除旧明文副本。
/// 空输入不写入/不删除（避免启动竞态或空设置误清已有授权码）；
/// 写入/回读失败时保留旧凭据与旧明文，不静默覆盖当前账号。
fn save_license_windows<S: LicenseCredentialStore + ?Sized>(
    store: &S,
    fallback_path: Option<&std::path::Path>,
    license: &str,
) -> Result<LicenseSaveOutcome, String> {
    if license.trim().is_empty() {
        log::info!(
            "Keychain: empty license ignored; existing credential and legacy plaintext left unchanged"
        );
        return Ok(LicenseSaveOutcome::Saved);
    }
    let marker_present = license_conflict_marker_present(fallback_path);
    // 读旧值：既用来在回读失败时回滚，也避免在无法确认旧账号时盲目覆盖。
    // 读不到时不写入，直接报错；旧 keychain/明文均保持不变。
    let prior = match store.read_license() {
        Ok(value) => value.unwrap_or_default(),
        Err(e) => {
            warn!(
                "Keychain: cannot read current license before save; nothing changed: {}",
                e
            );
            set_license_storage_status(LicenseStorageStatus::save_failed(
                "credential_read_failed",
                marker_present,
            ));
            return Err("credential_read_failed".to_string());
        }
    };
    if let Err(e) = store.write_license(license) {
        warn!(
            "Keychain: failed to save license; existing credential left unchanged: {}",
            e
        );
        set_license_storage_status(LicenseStorageStatus::save_failed(
            "credential_write_failed",
            marker_present,
        ));
        return Err("credential_write_failed".to_string());
    }
    let readback = store.read_license();
    if !matches!(&readback, Ok(Some(value)) if value == license) {
        let code = match &readback {
            Ok(_) => "credential_readback_mismatch",
            Err(_) => "credential_readback_failed",
        };
        match &readback {
            Ok(_) => warn!(
                "Keychain: license readback mismatch after save; legacy plaintext copy retained (not deleting)"
            ),
            Err(e) => warn!(
                "Keychain: license readback failed after save; legacy plaintext copy retained (not deleting): {}",
                e
            ),
        }
        // 回读未确认的新值不应成为已确认账号：尝试恢复旧值（或原本为空时
        // 真正删除刚写入的条目），保证重启仍是旧账号/没有未验证账号。
        let mut rollback_failed = false;
        if prior.is_empty() {
            match store.delete_license() {
                Ok(()) => info!(
                    "Keychain: removed unverified newly written license during rollback"
                ),
                Err(e) => {
                    warn!(
                        "Keychain: could not remove unverified newly written license during rollback: {}",
                        e
                    );
                    rollback_failed = true;
                }
            }
        } else {
            match store.write_license(&prior) {
                Ok(()) => info!("Keychain: restored previous license after unverified save"),
                Err(e) => {
                    warn!(
                        "Keychain: could not restore previous license after unverified save: {}",
                        e
                    );
                    rollback_failed = true;
                }
            }
        }
        if !rollback_failed {
            let rollback_verified = match store.read_license() {
                Ok(None) => prior.is_empty(),
                Ok(Some(value)) => {
                    if prior.is_empty() {
                        value.is_empty()
                    } else {
                        value == prior
                    }
                }
                Err(_) => false,
            };
            if !rollback_verified {
                rollback_failed = true;
                warn!("Keychain: rollback after unverified save could not be verified");
            }
        }
        if rollback_failed {
            // 回滚本身不可验证：持久化 attention 标记，重启也不能静默启用未确认值。
            match write_license_attention_marker(fallback_path, license) {
                Ok(()) => warn!(
                    "Keychain: credential rollback could not be verified; attention marker persisted"
                ),
                Err(e) => warn!(
                    "Keychain: credential rollback failed and attention marker could not be written: {}",
                    e
                ),
            }
            set_license_storage_status(LicenseStorageStatus::attention_required(
                "credential_rollback_failed",
            ));
            return Err("credential_rollback_failed".to_string());
        }
        set_license_storage_status(LicenseStorageStatus::save_failed(
            code,
            license_conflict_marker_present(fallback_path),
        ));
        return Err(code.to_string());
    }
    info!(
        "Keychain: license saved and readback verified ({} chars)",
        license.chars().count()
    );
    let mut cleanup_code: Option<&'static str> = None;
    if fallback_path.map(|p| p.exists()).unwrap_or(false) {
        match remove_license_file(fallback_path) {
            Ok(()) => info!("Keychain: verified save removed legacy plaintext license copy"),
            Err(e) => {
                warn!(
                    "Keychain: verified save could not remove legacy plaintext copy: {}",
                    e
                );
                cleanup_code = Some("plaintext_cleanup_pending");
            }
        }
    }
    if cleanup_code.is_none() && license_conflict_marker_present(fallback_path) {
        match clear_license_conflict_marker(fallback_path) {
            Ok(()) => info!("Keychain: verified save cleared persisted license conflict marker"),
            Err(e) => {
                warn!(
                    "Keychain: verified save could not clear persisted conflict marker: {}",
                    e
                );
                cleanup_code = Some("conflict_marker_cleanup_pending");
            }
        }
    }
    match cleanup_code {
        Some(code) => {
            set_license_storage_status(LicenseStorageStatus::save_failed(code, false));
            Ok(LicenseSaveOutcome::VerifiedCleanupPending)
        }
        None => {
            set_license_storage_status(LicenseStorageStatus::ok());
            Ok(LicenseSaveOutcome::Saved)
        }
    }
}

fn load_license_with_store<S: LicenseCredentialStore + ?Sized>(
    store: &S,
    fallback_path: Option<&std::path::Path>,
    policy: LicenseStoragePolicy,
) -> String {
    with_remote_config_tx(|| load_license_with_store_unlocked(store, fallback_path, policy))
}

fn load_license_with_store_unlocked<S: LicenseCredentialStore + ?Sized>(
    store: &S,
    fallback_path: Option<&std::path::Path>,
    policy: LicenseStoragePolicy,
) -> String {
    let (license, status) = match policy {
        LicenseStoragePolicy::WindowsKeyringAuthoritative => {
            load_license_windows(store, fallback_path)
        }
        LicenseStoragePolicy::PortableFallback => load_license_portable(store, fallback_path),
    };
    set_license_storage_status(status);
    license
}

fn save_license_with_store<S: LicenseCredentialStore + ?Sized>(
    store: &S,
    fallback_path: Option<&std::path::Path>,
    policy: LicenseStoragePolicy,
    license: &str,
) -> Result<LicenseSaveOutcome, String> {
    with_remote_config_tx(|| {
        save_license_with_store_unlocked(store, fallback_path, policy, license)
    })
}

fn save_license_with_store_unlocked<S: LicenseCredentialStore + ?Sized>(
    store: &S,
    fallback_path: Option<&std::path::Path>,
    policy: LicenseStoragePolicy,
    license: &str,
) -> Result<LicenseSaveOutcome, String> {
    match policy {
        LicenseStoragePolicy::WindowsKeyringAuthoritative => {
            save_license_windows(store, fallback_path, license)
        }
        LicenseStoragePolicy::PortableFallback => {
            save_license_portable(store, fallback_path, license)
        }
    }
}

/// 授权码 + 配置磁盘事务前的只读快照（仅用于失败回滚，不写日志/不落盘）。
#[derive(Debug, Clone)]
struct LicenseStorageSnapshot {
    keychain: Option<String>,
    plaintext: Option<Vec<u8>>,
    marker: Option<Vec<u8>>,
    cache_license: String,
    conflict: bool,
}

fn read_license_snapshot_file(path: Option<&std::path::Path>) -> Result<Option<Vec<u8>>, String> {
    let Some(path) = path else { return Ok(None) };
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("credential snapshot read failed: {e}")),
    }
}

fn snapshot_license_storage<S: LicenseCredentialStore + ?Sized>(
    store: &S,
    fallback_path: Option<&std::path::Path>,
) -> Result<LicenseStorageSnapshot, String> {
    let keychain = match store.read_license() {
        Ok(Some(value)) if !value.is_empty() => Some(value),
        Ok(_) => None,
        Err(e) => {
            warn!(
                "Keychain: cannot snapshot current license before config transaction: {}",
                e
            );
            return Err("credential_read_failed".to_string());
        }
    };
    let plaintext = read_license_snapshot_file(fallback_path)
        .map_err(|_| "credential_snapshot_failed".to_string())?;
    let marker_path = license_conflict_marker_path(fallback_path);
    let marker = read_license_snapshot_file(marker_path.as_deref())
        .map_err(|_| "credential_snapshot_failed".to_string())?;
    let cache_license = REMOTE_LICENSE
        .lock()
        .map(|license| license.clone())
        .unwrap_or_default();
    let conflict = license_storage_conflict_known() || marker.is_some();
    Ok(LicenseStorageSnapshot {
        keychain,
        plaintext,
        marker,
        cache_license,
        conflict,
    })
}

fn restore_license_snapshot_file(
    path: Option<&std::path::Path>,
    bytes: Option<&[u8]>,
) -> Result<(), String> {
    let Some(path) = path else { return Ok(()) };
    match bytes {
        Some(data) => {
            std::fs::write(path, data).map_err(|e| e.to_string())?;
            let readback = std::fs::read(path).map_err(|e| e.to_string())?;
            if readback != data {
                return Err("credential snapshot file verify failed".to_string());
            }
        }
        None => {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.to_string()),
            }
            if path.exists() {
                return Err("credential snapshot file still exists".to_string());
            }
        }
    }
    Ok(())
}

/// 回滚事务中的 keychain/明文/冲突标记到快照，并独立回读验证 keychain。
fn rollback_license_storage<S: LicenseCredentialStore + ?Sized>(
    store: &S,
    fallback_path: Option<&std::path::Path>,
    snapshot: &LicenseStorageSnapshot,
) -> Result<(), String> {
    match &snapshot.keychain {
        Some(prior) => {
            store
                .write_license(prior)
                .map_err(|_| "credential_rollback_failed".to_string())?;
            match store.read_license() {
                Ok(Some(value)) if value == *prior => {}
                _ => return Err("credential_rollback_failed".to_string()),
            }
        }
        None => {
            store
                .delete_license()
                .map_err(|_| "credential_rollback_failed".to_string())?;
            match store.read_license() {
                Ok(None) => {}
                Ok(Some(value)) if value.is_empty() => {}
                _ => return Err("credential_rollback_failed".to_string()),
            }
        }
    }
    restore_license_snapshot_file(fallback_path, snapshot.plaintext.as_deref())
        .map_err(|_| "credential_rollback_failed".to_string())?;
    let marker_path = license_conflict_marker_path(fallback_path);
    restore_license_snapshot_file(marker_path.as_deref(), snapshot.marker.as_deref())
        .map_err(|_| "credential_rollback_failed".to_string())?;
    Ok(())
}

/// 回滚无法验证：清空内存授权码并持久化 attention 标记，重启后也不能静默启用
/// 未确认值；没有旧授权码会被送往任何新地址（endpoint/config 本事务尚未提交）。
fn mark_license_rollback_failure(
    fallback_path: Option<&std::path::Path>,
    attempted_license: &str,
) {
    if let Ok(mut cached) = REMOTE_LICENSE.lock() {
        cached.clear();
    }
    match write_license_attention_marker(fallback_path, attempted_license) {
        Ok(()) => warn!(
            "Keychain: credential rollback could not be verified; attention marker persisted"
        ),
        Err(e) => warn!(
            "Keychain: credential rollback failed and attention marker could not be written: {}",
            e
        ),
    }
    set_license_storage_status(LicenseStorageStatus::attention_required(
        "credential_rollback_failed",
    ));
}

/// `set_remote_config` 的事务核心：先验证授权码持久化，再写配置，最后才提交
/// endpoint/model/cache 内存。任何阶段失败都不让旧授权码配对到新地址。
/// `persist_config` 可注入失败/成功存储（测试不触碰真实配置目录或系统 keychain）。
fn set_remote_config_transactional<S, F>(
    endpoint: &str,
    license: &str,
    model_name: &str,
    store: &S,
    fallback_path: Option<&std::path::Path>,
    policy: LicenseStoragePolicy,
    persist_config: F,
) -> Result<(), String>
where
    S: LicenseCredentialStore + ?Sized,
    F: FnOnce(&RemoteAsrPersistedConfig) -> Result<(), String>,
{
    // 整个 snapshot → 授权码验证 → 配置文件写入 → 回滚/提交内存 都在同一把
    // 事务锁里；并发保存按顺序各自完整生效，失败回滚只能看到自己的前态。
    with_remote_config_tx(move || {
        invalidate_registrations();
        set_remote_config_transactional_unlocked(
            endpoint,
            license,
            model_name,
            store,
            fallback_path,
            policy,
            persist_config,
        )
    })
}

fn set_remote_config_transactional_unlocked<S, F>(
    endpoint: &str,
    license: &str,
    model_name: &str,
    store: &S,
    fallback_path: Option<&std::path::Path>,
    policy: LicenseStoragePolicy,
    persist_config: F,
) -> Result<(), String>
where
    S: LicenseCredentialStore + ?Sized,
    F: FnOnce(&RemoteAsrPersistedConfig) -> Result<(), String>,
{
    let new_endpoint = if endpoint.is_empty() {
        get_remote_asr_endpoint()
    } else {
        endpoint.to_string()
    };
    let effective_model = if model_name.is_empty() || model_name == "remote" {
        get_remote_asr_model()
    } else {
        model_name.to_string()
    };

    let snapshot = snapshot_license_storage(store, fallback_path)?;

    // 阶段 1：验证授权码持久化。此时 endpoint/model/cache 全局与配置磁盘未动。
    let save_outcome = match save_license_with_store(store, fallback_path, policy, license) {
        Ok(outcome) => outcome,
        Err(code) => return Err(code),
    };
    if save_outcome != LicenseSaveOutcome::Saved {
        let code = current_license_storage_code()
            .unwrap_or_else(|| "plaintext_cleanup_pending".to_string());
        return match rollback_license_storage(store, fallback_path, &snapshot) {
            Ok(()) => {
                if let Ok(mut cached) = REMOTE_LICENSE.lock() {
                    *cached = snapshot.cache_license.clone();
                }
                set_license_storage_status(LicenseStorageStatus::save_failed(
                    &code,
                    snapshot.conflict,
                ));
                Err(code)
            }
            Err(_) => {
                mark_license_rollback_failure(fallback_path, license);
                Err("credential_rollback_failed".to_string())
            }
        };
    }

    // 阶段 2：授权码已验证；构建新配置并用注入的存储写盘。此时仍不提交 globals。
    let config = RemoteAsrPersistedConfig {
        endpoint: new_endpoint.clone(),
        model: effective_model.clone(),
        asr_mode: get_remote_asr_mode(),
        asr_offline_model: REMOTE_ASR_OFFLINE_MODEL
            .lock()
            .map(|m| m.clone())
            .unwrap_or_default(),
        translate_model: get_remote_translate_model(),
        translate_rt_model: REMOTE_TRANSLATE_RT_MODEL
            .lock()
            .map(|m| m.clone())
            .unwrap_or_default(),
        summary_model: get_remote_summary_model(),
        tts_model: get_remote_tts_model(),
    };
    if let Err(e) = persist_config(&config) {
        warn!("Failed to persist remote config: {}", e);
        return match rollback_license_storage(store, fallback_path, &snapshot) {
            Ok(()) => {
                if let Ok(mut cached) = REMOTE_LICENSE.lock() {
                    *cached = snapshot.cache_license.clone();
                }
                set_license_storage_status(LicenseStorageStatus {
                    state: "save_failed",
                    conflict: snapshot.conflict,
                    code: Some("remote_config_save_failed".to_string()),
                });
                Err("remote_config_save_failed".to_string())
            }
            Err(_) => {
                mark_license_rollback_failure(fallback_path, license);
                Err("credential_rollback_failed".to_string())
            }
        };
    }

    // 阶段 3：两个持久写入都成功后才提交内存，确保旧授权码永不配新地址。
    if let Ok(mut endpoint_guard) = REMOTE_ASR_ENDPOINT.lock() {
        *endpoint_guard = new_endpoint;
    }
    if let Ok(mut model_guard) = REMOTE_ASR_MODEL.lock() {
        *model_guard = effective_model;
    }
    if !empty_license_input_is_ignored(license, policy) {
        if let Ok(mut cached) = REMOTE_LICENSE.lock() {
            *cached = license.to_string();
        }
        set_license_storage_status(LicenseStorageStatus::ok());
    }
    Ok(())
}

/// 保存并仅在写入验证成功后提交内存中的当前授权码（Windows 回读必须一致；
/// 回读成功但旧明文清理失败时仍提交已验证的新授权码，但向调用方返回清理 pending）。
fn set_remote_license_with_store<S: LicenseCredentialStore + ?Sized>(
    store: &S,
    fallback_path: Option<&std::path::Path>,
    policy: LicenseStoragePolicy,
    license: &str,
) -> Result<(), String> {
    with_remote_config_tx(|| {
        invalidate_registrations();
        set_remote_license_with_store_unlocked(store, fallback_path, policy, license)
    })
}

fn set_remote_license_with_store_unlocked<S: LicenseCredentialStore + ?Sized>(
    store: &S,
    fallback_path: Option<&std::path::Path>,
    policy: LicenseStoragePolicy,
    license: &str,
) -> Result<(), String> {
    if empty_license_input_is_ignored(license, policy) {
        log::info!(
            "Keychain: empty license ignored; existing cached credential left unchanged"
        );
        return Ok(());
    }
    let outcome = save_license_with_store(store, fallback_path, policy, license)?;
    // 只有保存已成功（Windows = 写入 + 独立回读验证）才能把内存里的当前授权码
    // 换成新值；失败时保留旧值，避免把未验证新账号当作已可靠切换。
    if let Ok(mut cached) = REMOTE_LICENSE.lock() {
        *cached = license.to_string();
    }
    match outcome {
        LicenseSaveOutcome::Saved => Ok(()),
        LicenseSaveOutcome::VerifiedCleanupPending => {
            let code = current_license_storage_code()
                .unwrap_or_else(|| "plaintext_cleanup_pending".to_string());
            Err(code)
        }
    }
}

fn load_license_from_keyring() -> String {
    with_remote_config_tx(load_license_from_keyring_unlocked)
}

fn load_license_from_keyring_unlocked() -> String {
    let fallback = license_fallback_path();
    let license = load_license_with_store(
        &OsKeyringLicenseStore,
        fallback.as_deref(),
        license_storage_policy(),
    );
    if license_storage_conflict_known() {
        if let Ok(mut cached) = REMOTE_LICENSE.lock() {
            cached.clear();
        }
    }
    license
}

/// 远程配置（remote_asr_config.json + keychain 授权码）是否已在启动时加载完成。
/// 流式通道预检 warm-up 必须等这个信号：2026-09-28 实测启动后 0.9s 触发的 warm-up
/// 跑在配置加载之前，报「远程服务未配置（缺少授权码）」空打三炮后放弃，
/// 真正的预检直到用户进设置页才发生。用 watch channel：晚到的等待者借 borrow()
/// 也能看到已置位的值，不存在「查标志与注册之间错过通知」的竞态。
static REMOTE_CONFIG_LOADED_TX: std::sync::LazyLock<tokio::sync::watch::Sender<bool>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::channel(false).0);

/// 标记远程配置加载完成并唤醒等待中的 warm-up（幂等）。
pub fn mark_remote_config_loaded() {
    let _ = REMOTE_CONFIG_LOADED_TX.send(true);
}

/// 等待远程配置加载完成（已加载则立即返回）。带上限的等待由调用方包 timeout。
pub async fn wait_remote_config_loaded() {
    let mut rx = REMOTE_CONFIG_LOADED_TX.subscribe();
    if *rx.borrow() {
        return;
    }
    let _ = rx.wait_for(|loaded| *loaded).await;
}

/// Load the remote config from disk and populate the in-memory statics.
/// Called once during app startup.
pub fn load_remote_asr_config_from_disk() {
    with_remote_config_tx(load_remote_asr_config_from_disk_unlocked);
}

fn load_remote_asr_config_from_disk_unlocked() {
    invalidate_registrations();
    let path = match get_remote_asr_config_path() {
        Some(p) => p,
        None => return,
    };
    if path.exists() {
        match std::fs::read_to_string(&path) {
            Ok(content) => match serde_json::from_str::<RemoteAsrPersistedConfig>(&content) {
                Ok(config) => {
                    if let Ok(mut e) = REMOTE_ASR_ENDPOINT.lock() {
                        *e = config.endpoint.clone();
                    }
                    if let Ok(mut m) = REMOTE_ASR_MODEL.lock() {
                        *m = config.model.clone();
                    }
                    if let Ok(mut m) = REMOTE_ASR_MODE.lock() {
                        *m = config.asr_mode.clone();
                    }
                    if let Ok(mut m) = REMOTE_ASR_OFFLINE_MODEL.lock() {
                        *m = config.asr_offline_model.clone();
                    }
                    if let Ok(mut m) = REMOTE_TRANSLATE_MODEL.lock() {
                        *m = config.translate_model.clone();
                    }
                    if let Ok(mut m) = REMOTE_TRANSLATE_RT_MODEL.lock() {
                        *m = config.translate_rt_model.clone();
                    }
                    if let Ok(mut m) = REMOTE_SUMMARY_MODEL.lock() {
                        *m = config.summary_model.clone();
                    }
                    if let Ok(mut m) = REMOTE_TTS_MODEL.lock() {
                        *m = config.tts_model.clone();
                    }
                    info!(
                        "Loaded remote config from {}: {} (model: {})",
                        path.display(),
                        config.endpoint,
                        config.model
                    );
                }
                Err(e) => {
                    warn!(
                        "Failed to parse remote config from {}: {}",
                        path.display(),
                        e
                    );
                }
            },
            Err(e) => {
                warn!(
                    "Failed to read remote config from {}: {}",
                    path.display(),
                    e
                );
            }
        }
    }

    // license 从 OS keychain 读回（与 JSON 解耦）
    let license = load_license_from_keyring();
    if license.is_empty() {
        log::warn!(
            "启动时未取到授权码 —— 远程识别/翻译/积分都会失败。\
             若用户确认已填过授权码，说明是 keychain 读取失败（见上一条 Keychain 日志）。"
        );
    } else {
        if let Ok(mut l) = REMOTE_LICENSE.lock() {
            *l = license;
        }
        log::info!("授权码已从 keychain 载入（{} 字符）", get_remote_license().chars().count());
    }
}

pub async fn validate_transcription_model_ready<R: Runtime>(
    app: &AppHandle<R>,
) -> Result<(), String> {
    let mut config =
        match crate::api::api::api_get_transcript_config(app.clone(), app.clone().state(), None)
            .await
        {
            Ok(Some(config)) => {
                info!(
                    "📝 Found transcript config - provider: {}, model: {}",
                    config.provider, config.model
                );
                config
            }
            Ok(None) | Err(_) => {
                info!("📝 No transcript config found, defaulting to sherpaonnx");
                crate::api::api::TranscriptConfig {
                    provider: "sherpaonnx".to_string(),
                    model: "sense-voice".to_string(),
                    api_key: None,
                }
            }
        };

    let is_xasr = config.model.starts_with("x-asr-");
    // 显式选择优先（与翻译引擎口径一致，见 HANDOVER 坑 #8）：只有配置里明确选了远程才走远程；
    // 远程总开关只决定「远程是否可选」。存了远程选择但总开关已关 → 回落本地 SenseVoice。
    let is_remote_selected = config.model == "qwen3-asr-remote"
        || config.model.starts_with("qwen3-asr-remote")
        || config.provider == "remote-qwen3-asr";
    if is_remote_selected && !remote_enabled() {
        warn!("远程 ASR 已选择但总开关已关，回落本地 SenseVoice");
        config.provider = "sherpaonnx".to_string();
        config.model = "sense-voice".to_string();
    }
    let is_remote = config.model == "qwen3-asr-remote"
        || config.model.starts_with("qwen3-asr-remote")
        || config.provider == "remote-qwen3-asr";

    if is_xasr {
        info!("🔍 Validating X-ASR model: {}", config.model);
        if !crate::sherpa_onnx_engine::commands::is_xasr_engine_loaded() {
            crate::sherpa_onnx_engine::commands::sherpa_onnx_load_model(config.model.clone())
                .await
                .map_err(|e| format!("X-ASR model loading failed: {}", e))?;
        }
        info!("✅ X-ASR ready (Rust-native)");
        return Ok(());
    }

    if is_remote {
        let (endpoint, model_name, is_streaming) = remote_asr_selection();
        if endpoint.is_empty() {
            // 内置默认兜底下实际不可达，保留作防御
            return Err(
                "Remote ASR endpoint not configured. Please set the remote ASR URL in Settings."
                    .to_string(),
            );
        }
        // 配置占位名解析兜底：远程已选但真实模型为空（配置损坏/被占位名覆盖）时
        // 明确报错，而不是拿空模型名去打网关（必然 400，且排查困难）。
        if model_name.is_empty() {
            return Err(
                "未选择远程识别模型。请在录音弹窗或「设置 → 远程服务」里选择识别模型。".to_string(),
            );
        }
        if is_streaming {
            info!(
                "🔍 Validating remote STREAMING ASR at: {} model={}",
                endpoint, model_name
            );
        } else {
            info!(
                "🔍 Validating remote ASR at: {} model={}",
                endpoint, model_name
            );
        }
        // 流式：先打 /health（HTTP），再**真实握手一次 WS**。只查 /health 发现不了 WS 通道问题
        // （TLS feature 缺失 / 鉴权 / 路由）—— 2026-09-22 事故就是「测试连接 OK、这里打 ✅，
        // 一开录却 0 字符」。非流式本身就是 HTTP，校验完整健康即可。
        if is_streaming {
            if !super::remote_asr_provider::check_remote_asr_health(&endpoint).await {
                return Err(format!(
                    "Cannot connect to remote ASR at {}. Please check the server is running.",
                    endpoint
                ));
            }
            super::remote_asr_streaming_provider::probe_streaming_channel()
                .await
                .map_err(|e| format!("远程流式识别通道不可用：{}", e))?;
        } else {
            let provider = RemoteAsrProvider::new(endpoint.clone(), model_name);
            if !provider.check_health().await {
                return Err(format!(
                    "Cannot connect to remote ASR at {}. Please check the server is running.",
                    endpoint
                ));
            }
        }
        info!("✅ Remote ASR ready");
        return Ok(());
    }

    if config.provider != "sherpaonnx" {
        return Err(format!(
            "Provider '{}' is not supported. Use 'sherpaonnx', 'x-asr', or 'remote-qwen3-asr'.",
            config.provider
        ));
    }

    info!("🔍 Validating Sherpa-ONNX model...");
    if let Err(e) = crate::sherpa_onnx_engine::commands::sherpa_onnx_init().await {
        return Err(format!("Failed to init Sherpa-ONNX: {}", e));
    }
    if !crate::sherpa_onnx_engine::commands::sherpa_onnx_is_model_loaded()
        .await
        .unwrap_or(false)
    {
        info!("🔧 Auto-loading Sherpa-ONNX model: {}", config.model);
        crate::sherpa_onnx_engine::commands::sherpa_onnx_load_model(config.model.clone())
            .await
            .map_err(|e| format!("Failed to load Sherpa-ONNX model '{}': {}", config.model, e))?;
    }
    info!("✅ Sherpa-ONNX model ready");
    Ok(())
}

pub async fn get_or_init_transcription_engine<R: Runtime>(
    app: &AppHandle<R>,
) -> Result<TranscriptionEngine, String> {
    let mut config =
        match crate::api::api::api_get_transcript_config(app.clone(), app.clone().state(), None)
            .await
        {
            Ok(Some(config)) => {
                // provider/model 对远程是**前端占位名**（remote-qwen3-asr / qwen3-asr-remote），
                // 真正生效的模型在 remote 配置里。不打印真实模型会把排查带偏：
                // 2026-09-22 用户反馈「选了豆包、日志却显示 qwen3-asr-remote」正是这条日志。
                if config.provider == "remote-qwen3-asr"
                    || config.model.starts_with("qwen3-asr-remote")
                {
                    info!(
                        "📝 Transcript config - provider: {}, model: {}（远程实时模型: {}）",
                        config.provider,
                        config.model,
                        get_remote_asr_model()
                    );
                } else {
                    info!(
                        "📝 Transcript config - provider: {}, model: {}",
                        config.provider, config.model
                    );
                }
                config
            }
            Ok(None) | Err(_) => {
                info!("📝 No transcript config found, defaulting to sherpaonnx");
                crate::api::api::TranscriptConfig {
                    provider: "sherpaonnx".to_string(),
                    model: "sense-voice".to_string(),
                    api_key: None,
                }
            }
        };

    let is_xasr = config.model.starts_with("x-asr-");
    // 显式选择优先（与翻译引擎口径一致，见 HANDOVER 坑 #8）：只有配置里明确选了远程才走远程；
    // 远程总开关只决定「远程是否可选」。存了远程选择但总开关已关 → 回落本地 SenseVoice。
    let is_remote_selected = config.model == "qwen3-asr-remote"
        || config.model.starts_with("qwen3-asr-remote")
        || config.provider == "remote-qwen3-asr";
    if is_remote_selected && !remote_enabled() {
        warn!("远程 ASR 已选择但总开关已关，回落本地 SenseVoice");
        config.provider = "sherpaonnx".to_string();
        config.model = "sense-voice".to_string();
    }
    let is_remote = config.model == "qwen3-asr-remote"
        || config.model.starts_with("qwen3-asr-remote")
        || config.provider == "remote-qwen3-asr";

    if is_xasr {
        info!(
            "🦊 Initializing X-ASR streaming transcription engine (Rust-native): {}",
            config.model
        );
        // Load the X-ASR OnlineRecognizer engine if not already loaded
        if !crate::sherpa_onnx_engine::commands::is_xasr_engine_loaded() {
            crate::sherpa_onnx_engine::commands::sherpa_onnx_load_model(config.model.clone())
                .await
                .map_err(|e| format!("Failed to load X-ASR model: {}", e))?;
        }
        let engine = crate::sherpa_onnx_engine::commands::get_or_init_xasr_engine()
            .map_err(|e| format!("X-ASR engine not ready: {}", e))?;
        let provider = XAsrProvider::new_with_engine(config.model.clone(), engine);
        info!("✅ X-ASR provider ready (Rust-native OnlineRecognizer)");
        return Ok(TranscriptionEngine::Provider(Arc::new(provider)));
    }

    if is_remote {
        let (endpoint, model_name, is_streaming) = remote_asr_selection();
        if model_name.is_empty() {
            return Err(
                "未选择远程识别模型。请在录音弹窗或「设置 → 远程服务」里选择识别模型。".to_string(),
            );
        }

        if is_streaming {
            info!(
                "🦊 Initializing remote STREAMING ASR engine at: {} model={}",
                endpoint, model_name
            );
            // 语言语义：'auto' = 交给上游自动检测语言，而不是强制中文。
            // 百炼 realtime 不接受字面 'auto'（400 InvalidParameter，整场 0 字符）；
            // 实测省略 language 字段时上游按发音自动检测（中英混说各识别各的），
            // 因此 'auto'/空 → 不传 language；zh/en 等具体语言才透传。
            let language =
                crate::get_language_preference_internal().unwrap_or_else(|| "auto".to_string());
            let language = if language.trim().is_empty() || language == "auto" {
                String::new()
            } else {
                language
            };
            let provider = super::remote_asr_streaming_provider::RemoteAsrStreamingProvider::new(
                endpoint.clone(),
                model_name.clone(),
                language,
            );
            // 连通性预检在 validate_transcription_model_ready（会真握一次 WS）；
            // is_model_loaded 这里只确认「远程已配置」，不是健康探测。
            let _ = provider.is_model_loaded().await;
            info!("✅ Remote streaming ASR provider ready");
            return Ok(TranscriptionEngine::Provider(Arc::new(provider)));
        }

        let provider = RemoteAsrProvider::new(endpoint.clone(), model_name.clone());
        provider.check_health().await;
        let detected_model = provider.detect_model_name().await;

        let provider = if !detected_model.is_empty() && detected_model != model_name {
            info!("🔄 Using detected model: {}", detected_model);
            RemoteAsrProvider::new(endpoint, detected_model)
        } else {
            provider
        };

        // The final provider instance (especially after model-name detection) must
        // have a cached successful health check, otherwise the worker will see
        // `is_model_loaded() == false` and skip every audio chunk.
        provider.check_health().await;

        info!("✅ Remote ASR provider ready");
        return Ok(TranscriptionEngine::Provider(Arc::new(provider)));
    }

    if config.provider != "sherpaonnx" {
        return Err(format!(
            "Provider '{}' is not supported. Use 'sherpaonnx', 'x-asr', or 'remote-qwen3-asr'.",
            config.provider
        ));
    }

    info!("🦊 Initializing Sherpa-ONNX native transcription engine");
    if !crate::sherpa_onnx_engine::commands::sherpa_onnx_is_model_loaded()
        .await
        .unwrap_or(false)
    {
        info!("🔧 Auto-loading Sherpa-ONNX model: {}", config.model);
        crate::sherpa_onnx_engine::commands::sherpa_onnx_load_model(config.model.clone())
            .await
            .map_err(|e| format!("Failed to load Sherpa-ONNX model: {}", e))?;
    }
    let engine = crate::sherpa_onnx_engine::commands::get_or_init_engine()
        .map_err(|e| format!("Sherpa-ONNX engine not ready: {}", e))?;
    let provider =
        crate::audio::transcription::sherpa_onnx_provider::SherpaOnnxProvider::new(engine);
    info!("✅ Sherpa-ONNX provider ready");
    Ok(TranscriptionEngine::Provider(Arc::new(provider)))
}

/// Build the SSE partial-result emitter callback used by streaming remote ASR providers.
/// Centralized here to avoid duplicating the same ~35 lines in model-selection branches.
fn build_sse_emitter<R: Runtime>(
    app: AppHandle<R>,
    chunk_context: Arc<std::sync::Mutex<Option<super::remote_asr_provider::ChunkContext>>>,
) -> Arc<dyn Fn(&str, bool) + Send + Sync> {
    Arc::new(move |text: &str, is_partial: bool| {
        let ctx = match chunk_context.lock().ok() {
            Some(guard) => guard,
            None => {
                warn!("SSE partial callback: chunk_context lock failed");
                return;
            }
        };
        let ctx = match &*ctx {
            Some(c) => c,
            None => {
                warn!("SSE partial callback: chunk_context is None");
                return;
            }
        };
        let update = TranscriptUpdate {
            text: text.to_string(),
            timestamp: format_timestamp_simple(),
            source: "Audio".to_string(),
            sequence_id: ctx.sequence_id,
            chunk_start_time: ctx.chunk_start_time,
            is_partial,
            confidence: 0.9,
            audio_start_time: ctx.audio_start_time,
            audio_end_time: ctx.audio_end_time,
            duration: ctx.duration,
            paragraph_id: None,
        };
        match app.emit("transcript-update", &update) {
            Ok(_) => {
                if is_partial {
                    debug!(
                        "🔵 Emitted partial transcript seq={} text_len={}",
                        ctx.sequence_id,
                        text.len()
                    );
                } else {
                    info!(
                        "🔵 Emitted final transcript seq={} text_len={}",
                        ctx.sequence_id,
                        text.len()
                    );
                }
            }
            Err(e) => warn!("SSE partial callback: emit failed: {}", e),
        }
    })
}

/// Simple timestamp formatter for use in callback closures
/// (cannot call worker::format_current_timestamp because it's in a different module)
fn format_timestamp_simple() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let hours = (now.as_secs() / 3600) % 24;
    let minutes = (now.as_secs() / 60) % 60;
    let seconds = now.as_secs() % 60;
    format!("{:02}:{:02}:{:02}", hours, minutes, seconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    // 本文件唯一会修改远程翻译模型静态配置的测试；串行并在断言前恢复现场。
    static TRANSLATE_MODEL_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn explicit_model_real_ids_are_authoritative() {
        // 真实模型 id（用户当前选择）→ 采用
        assert_eq!(
            resolve_explicit_remote_asr_model("doubao-asr-streaming-2.0"),
            Some("doubao-asr-streaming-2.0".to_string())
        );
        assert_eq!(
            resolve_explicit_remote_asr_model("qwen-audio-3.0-asr-flash-realtime"),
            Some("qwen-audio-3.0-asr-flash-realtime".to_string())
        );
        // 前后空白不影响判定
        assert_eq!(
            resolve_explicit_remote_asr_model("  deepgram-nova-3-streaming  "),
            Some("deepgram-nova-3-streaming".to_string())
        );
    }

    #[test]
    fn explicit_model_placeholders_are_ignored() {
        // 占位名/空串 → None：不得覆盖现有选择（坑 #40 同款保护；
        // 2026-09-28 竞态修复后，占位名绝不能再写回 REMOTE_ASR_MODEL）
        assert_eq!(resolve_explicit_remote_asr_model(""), None);
        assert_eq!(resolve_explicit_remote_asr_model("   "), None);
        assert_eq!(resolve_explicit_remote_asr_model("remote"), None);
        assert_eq!(resolve_explicit_remote_asr_model("qwen3-asr-remote"), None);
        assert_eq!(
            resolve_explicit_remote_asr_model("qwen3-asr-remote-streaming"),
            None
        );
    }

    #[test]
    fn remote_translate_rt_model_never_falls_back_to_manual_model() {
        let _guard = TRANSLATE_MODEL_TEST_LOCK.lock().unwrap();
        let saved_manual = get_remote_translate_model();
        let saved_rt = get_remote_translate_rt_model();

        *REMOTE_TRANSLATE_MODEL.lock().unwrap() = "doubao-mt".to_string();
        *REMOTE_TRANSLATE_RT_MODEL.lock().unwrap() = String::new();
        let empty_rt = get_remote_translate_rt_model();
        let manual_with_empty_rt = get_remote_translate_model();

        *REMOTE_TRANSLATE_RT_MODEL.lock().unwrap() = "qwen-flash".to_string();
        let explicit_rt = get_remote_translate_rt_model();
        let manual_with_explicit_rt = get_remote_translate_model();

        *REMOTE_TRANSLATE_MODEL.lock().unwrap() = saved_manual;
        *REMOTE_TRANSLATE_RT_MODEL.lock().unwrap() = saved_rt;

        assert_eq!(empty_rt, "");
        assert_eq!(explicit_rt, "qwen-flash");
        assert_eq!(manual_with_empty_rt, "doubao-mt");
        assert_eq!(manual_with_explicit_rt, "doubao-mt");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_native_keychain_round_trip_across_entries() {
        // 不使用真实 KEYRING_SERVICE / 授权码；只验证 Windows 原生后端及 target 映射。
        // mock 后端在第二次 Entry::new 时会返回 NoEntry，因此本测试能覆盖本次事故。
        let service = format!("voxminutes-keyring-test-{}", uuid::Uuid::new_v4());
        let entry =
            keyring::Entry::new(&service, KEYRING_USER).expect("创建 Windows 测试凭据入口失败");
        let native = entry
            .get_credential()
            .downcast_ref::<keyring::windows::WinCredential>()
            .expect("Windows 必须使用原生 Credential Manager，而非 mock");
        assert_eq!(native.target_name, format!("{}.{}", KEYRING_USER, service));

        let result = (|| -> Result<(), String> {
            entry
                .set_password("voxminutes-keyring-roundtrip-test")
                .map_err(|e| format!("写入 Windows 测试凭据失败: {e}"))?;
            let reread = keyring::Entry::new(&service, KEYRING_USER)
                .map_err(|e| format!("重建 Windows 测试凭据入口失败: {e}"))?;
            let password = reread
                .get_password()
                .map_err(|e| format!("跨 Entry 读取 Windows 测试凭据失败: {e}"))?;
            assert_eq!(password, "voxminutes-keyring-roundtrip-test");
            Ok(())
        })();
        let cleanup = entry.delete_credential();
        result.unwrap();
        cleanup.expect("清理 Windows 测试凭据失败");
    }

    // ── License credential store / Windows migration tests ──
    // 全部通过可注入的内存凭据存储与临时明文文件运行，不接触真实系统 keychain。

    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

    type MockRead = Result<Option<String>, String>;

    #[derive(Default)]
    struct MockLicenseStore {
        inner: std::sync::Mutex<MockLicenseState>,
    }

    #[derive(Default)]
    struct MockLicenseState {
        value: Option<String>,
        read_plan: VecDeque<MockRead>,
        read_error: Option<String>,
        write_error: Option<String>,
        delete_error: Option<String>,
        writes: Vec<String>,
    }

    impl MockLicenseStore {
        fn empty() -> Self {
            Self::default()
        }

        fn with_keychain(value: &str) -> Self {
            let store = Self::default();
            store.inner.lock().unwrap().value = Some(value.to_string());
            store
        }

        fn fail_read_with(&self, message: &str) {
            self.inner.lock().unwrap().read_error = Some(message.to_string());
        }

        fn fail_writes_with(&self, message: &str) {
            self.inner.lock().unwrap().write_error = Some(message.to_string());
        }

        fn fail_deletes_with(&self, message: &str) {
            self.inner.lock().unwrap().delete_error = Some(message.to_string());
        }

        fn plan_reads(&self, reads: Vec<MockRead>) {
            self.inner.lock().unwrap().read_plan = reads.into();
        }

        fn keychain(&self) -> Option<String> {
            self.inner.lock().unwrap().value.clone()
        }

        fn write_count(&self) -> usize {
            self.inner.lock().unwrap().writes.len()
        }
    }

    impl LicenseCredentialStore for MockLicenseStore {
        fn read_license(&self) -> Result<Option<String>, String> {
            let mut state = self.inner.lock().unwrap();
            if let Some(planned) = state.read_plan.pop_front() {
                return planned;
            }
            if let Some(error) = &state.read_error {
                return Err(error.clone());
            }
            Ok(state.value.clone())
        }

        fn write_license(&self, license: &str) -> Result<(), String> {
            let mut state = self.inner.lock().unwrap();
            if let Some(error) = &state.write_error {
                return Err(error.clone());
            }
            state.value = Some(license.to_string());
            state.writes.push(license.to_string());
            Ok(())
        }

        fn delete_license(&self) -> Result<(), String> {
            let mut state = self.inner.lock().unwrap();
            if let Some(error) = &state.delete_error {
                return Err(error.clone());
            }
            state.value = None;
            Ok(())
        }
    }

    fn temp_license_file(tag: &str) -> std::path::PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let mut path = std::env::temp_dir();
        path.push(format!(
            "voxminutes_license_test_{}_{}_{}.txt",
            tag,
            std::process::id(),
            NEXT.fetch_add(1, AtomicOrdering::SeqCst)
        ));
        path
    }

    fn remove_temp_license(path: &std::path::Path) {
        let _ = std::fs::remove_file(path);
        if let Some(marker) = license_conflict_marker_path(Some(path)) {
            let _ = std::fs::remove_file(marker);
        }
    }

    const WIN: LicenseStoragePolicy = LicenseStoragePolicy::WindowsKeyringAuthoritative;
    const PORTABLE: LicenseStoragePolicy = LicenseStoragePolicy::PortableFallback;

    static LICENSE_STORAGE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 测试串行化 + 每个测试前后重置非敏感存储状态/内存授权码，避免并行测试或
    /// 全量套件的后续用例看到上一用例的 conflict 状态。
    struct LicenseStorageTestGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        // 同时与所有会改远程开关的测试互斥，避免并行全量套件里别的模块在
        // 本临时测试冲突状态下调用 ensure_remote_enabled 被误拦。
        _remote: RemoteEnabledTestGuard,
    }

    impl Drop for LicenseStorageTestGuard {
        fn drop(&mut self) {
            set_license_storage_status(LicenseStorageStatus::unavailable());
            if let Ok(mut cached) = REMOTE_LICENSE.lock() {
                cached.clear();
            }
        }
    }

    fn license_storage_test_guard() -> LicenseStorageTestGuard {
        let lock = LICENSE_STORAGE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        set_license_storage_status(LicenseStorageStatus::unavailable());
        if let Ok(mut cached) = REMOTE_LICENSE.lock() {
            cached.clear();
        }
        let remote = lock_remote_enabled_for_test();
        LicenseStorageTestGuard {
            _lock: lock,
            _remote: remote,
        }
    }

    #[test]
    fn windows_empty_license_input_is_ignored_but_portable_keeps_legacy_behavior() {
        let _guard = license_storage_test_guard();
        assert!(empty_license_input_is_ignored("", WIN));
        assert!(empty_license_input_is_ignored("   ", WIN));
        assert!(!empty_license_input_is_ignored("vx-SYNTHETIC-QQQQ", WIN));
        assert!(!empty_license_input_is_ignored("", PORTABLE));
    }

    #[test]
    fn windows_plaintext_license_migrates_after_verified_readback_and_restart_reads_keychain() {
        let _guard = license_storage_test_guard();
        let path = temp_license_file("migrate_ok");
        let license = "vx-SYNTHETIC-legacy-license-aaaa1111";
        std::fs::write(&path, license).unwrap();
        let store = MockLicenseStore::empty();

        let loaded = load_license_with_store(&store, Some(&path), WIN);
        assert_eq!(loaded, license);
        assert_eq!(store.keychain().as_deref(), Some(license));
        assert_eq!(store.write_count(), 1, "migration must write the native store");
        assert!(
            !path.exists(),
            "plaintext must be removed only after the write was read back"
        );

        // 重启模拟：没有明文文件，凭据管理器里有值 → 直接读回，不重写。
        let restarted = MockLicenseStore::with_keychain(license);
        assert_eq!(load_license_with_store(&restarted, Some(&path), WIN), license);
        assert_eq!(
            load_license_with_store(&restarted, None, WIN),
            license,
            "restart must read the keychain even without a plaintext file"
        );
        assert_eq!(restarted.write_count(), 0);
        remove_temp_license(&path);
    }

    #[test]
    fn windows_migration_keeps_plaintext_when_keychain_readback_fails_then_recovers() {
        let _guard = license_storage_test_guard();
        let path = temp_license_file("migrate_readback_fail");
        let license = "vx-SYNTHETIC-legacy-license-bbbb2222";
        std::fs::write(&path, license).unwrap();
        let store = MockLicenseStore::empty();
        // 第一次读 = 空；写入后的回读 = 临时失败。
        store.plan_reads(vec![
            Ok(None),
            Err("credential manager temporarily unavailable".into()),
        ]);

        let loaded = load_license_with_store(&store, Some(&path), WIN);
        assert_eq!(loaded, license, "this session must still use the plaintext copy");
        assert!(path.exists(), "plaintext retained after unverified readback");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), license);

        // 下次启动凭据管理器恢复：keychain 已有值且与明文一致 → 读回成功并清理明文。
        let restarted = MockLicenseStore::with_keychain(license);
        assert_eq!(load_license_with_store(&restarted, Some(&path), WIN), license);
        assert!(!path.exists());
        remove_temp_license(&path);
    }

    #[test]
    fn windows_migration_keeps_plaintext_when_credential_store_unavailable() {
        let _guard = license_storage_test_guard();
        let path = temp_license_file("migrate_unavailable");
        let license = "vx-SYNTHETIC-legacy-license-cccc3333";
        std::fs::write(&path, license).unwrap();
        let store = MockLicenseStore::empty();
        store.fail_read_with("credential manager access denied");

        let loaded = load_license_with_store(&store, Some(&path), WIN);
        assert_eq!(loaded, license, "must recover from retained plaintext when store is down");
        assert!(path.exists(), "unavailable credential manager must not delete plaintext");
        assert_eq!(store.write_count(), 0, "must not attempt writes while store is unreadable");

        // 凭据管理器恢复后，下次启动继续迁移。
        let restarted = MockLicenseStore::empty();
        assert_eq!(load_license_with_store(&restarted, Some(&path), WIN), license);
        assert_eq!(restarted.keychain().as_deref(), Some(license));
        assert!(!path.exists());
        remove_temp_license(&path);
    }

    #[test]
    fn windows_conflicting_keychain_and_plaintext_keep_both_persist_conflict_and_pause() {
        let _guard = license_storage_test_guard();
        let path = temp_license_file("conflict");
        let keychain_license = "vx-SYNTHETIC-keychain-active-AAAA";
        let stale_plaintext = "vx-SYNTHETIC-plaintext-old-BBBB";
        std::fs::write(&path, stale_plaintext).unwrap();
        let store = MockLicenseStore::with_keychain(keychain_license);

        let loaded = load_license_with_store(&store, Some(&path), WIN);
        assert_eq!(
            loaded, "",
            "conflict must pause cloud instead of silently choosing A or B"
        );
        let marker = license_conflict_marker_path(Some(&path)).unwrap();
        assert!(marker.exists(), "conflict state must be persisted");
        let marker_body = std::fs::read_to_string(&marker).unwrap();
        let marker_json: serde_json::Value = serde_json::from_str(&marker_body).unwrap();
        assert_eq!(marker_json["conflict"], true);
        assert!(!marker_body.contains(keychain_license));
        assert!(!marker_body.contains(stale_plaintext));

        let status = remote_license_storage_status();
        assert_eq!(status["state"], "conflict");
        assert_eq!(status["conflict"], true);
        assert_eq!(status["code"], "license_conflict");
        assert_eq!(status["active"], false);
        assert_eq!(store.keychain().as_deref(), Some(keychain_license));
        assert!(path.exists(), "conflicting plaintext must not be deleted");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), stale_plaintext);
        assert_eq!(store.write_count(), 0, "no silent overwrite of either credential");

        // 新 store 实例/重启：持久化冲突继续阻止回退到旧明文 B。
        let restarted = MockLicenseStore::with_keychain(keychain_license);
        assert_eq!(load_license_with_store(&restarted, Some(&path), WIN), "");
        assert!(marker.exists());
        // 已知冲突后即使凭据管理器读失败，也必须继续暂停，绝不能返回 B。
        let failing = MockLicenseStore::with_keychain(keychain_license);
        failing.fail_read_with("temporary error");
        assert_eq!(
            load_license_with_store(&failing, Some(&path), WIN),
            "",
            "persisted conflict must survive a credential read failure"
        );
        assert!(marker.exists());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), stale_plaintext);
        remove_temp_license(&path);
    }

    #[test]
    fn independent_review_conflict_then_credential_error_never_switches() {
        let _guard = license_storage_test_guard();
        let path = temp_license_file("independent_review_conflict");
        let old_account = "vx-SYNTHETIC-OLD-ACCOUNT";
        let active_account = "vx-SYNTHETIC-ACTIVE-ACCOUNT";
        std::fs::write(&path, old_account).unwrap();
        let store = MockLicenseStore::with_keychain(active_account);
        assert_eq!(
            load_license_with_store(&store, Some(&path), WIN),
            "",
            "first conflict load must not activate either credential"
        );
        store.fail_read_with("temporary error");
        let switched = load_license_with_store(&store, Some(&path), WIN) == old_account;
        assert!(
            !switched,
            "known conflict then read failure must not switch account"
        );
        assert_eq!(load_license_with_store(&store, Some(&path), WIN), "");
        assert!(path.exists());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), old_account);
        assert_eq!(store.keychain().as_deref(), Some(active_account));
        let status = remote_license_storage_status();
        assert_eq!(status["state"], "conflict");
        assert_eq!(status["conflict"], true);
        assert!(!status.to_string().contains("SYNTHETIC"));
        remove_temp_license(&path);
    }

    #[test]
    fn windows_empty_license_save_does_not_write_or_delete() {
        let _guard = license_storage_test_guard();
        let path = temp_license_file("empty_save");
        let license = "vx-SYNTHETIC-existing-license-DDDD";
        std::fs::write(&path, license).unwrap();
        let store = MockLicenseStore::with_keychain(license);

        for empty in ["", "   "] {
            save_license_with_store(&store, Some(&path), WIN, empty).unwrap();
            assert_eq!(store.keychain().as_deref(), Some(license));
            assert_eq!(store.write_count(), 0, "empty save must not write");
            assert!(path.exists(), "empty save must not delete legacy plaintext");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), license);
        }

        let no_credential = MockLicenseStore::empty();
        save_license_with_store(&no_credential, Some(&path), WIN, "").unwrap();
        assert_eq!(no_credential.write_count(), 0);
        remove_temp_license(&path);
    }

    #[test]
    fn windows_verified_subsequent_save_removes_old_plaintext_only_after_verification() {
        let _guard = license_storage_test_guard();
        let path = temp_license_file("verified_save");
        let old_plaintext = "vx-SYNTHETIC-old-plaintext-EEEE";
        let new_license = "vx-SYNTHETIC-new-license-FFFF";
        std::fs::write(&path, old_plaintext).unwrap();
        let store = MockLicenseStore::empty();

        let outcome = save_license_with_store(&store, Some(&path), WIN, new_license).unwrap();
        assert_eq!(outcome, LicenseSaveOutcome::Saved);
        assert_eq!(store.keychain().as_deref(), Some(new_license));
        assert_eq!(store.write_count(), 1);
        assert!(!path.exists(), "verified save must remove the old plaintext copy");
        remove_temp_license(&path);
    }

    #[test]
    fn windows_save_with_unverified_readback_retains_plaintext_and_does_not_claim_success() {
        let _guard = license_storage_test_guard();
        let path = temp_license_file("save_readback_fail");
        let old_plaintext = "vx-SYNTHETIC-old-plaintext-GGGG";
        std::fs::write(&path, old_plaintext).unwrap();
        let store = MockLicenseStore::empty();
        // 先读旧值（空），写入后再回读失败。
        store.plan_reads(vec![
            Ok(None),
            Err("credential manager readback failed".into()),
        ]);

        assert!(
            save_license_with_store(&store, Some(&path), WIN, "vx-SYNTHETIC-new-HHHH").is_err()
        );
        assert!(path.exists(), "unverified save must not delete old plaintext");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), old_plaintext);

        let mismatch_path = temp_license_file("save_readback_mismatch");
        std::fs::write(&mismatch_path, old_plaintext).unwrap();
        let mismatch_store = MockLicenseStore::empty();
        mismatch_store.plan_reads(vec![
            Ok(None),
            Ok(Some("vx-SYNTHETIC-other-value".into())),
        ]);
        assert!(save_license_with_store(
            &mismatch_store,
            Some(&mismatch_path),
            WIN,
            "vx-SYNTHETIC-new-IIII",
        )
        .is_err());
        assert!(mismatch_path.exists(), "mismatched readback must retain plaintext");
        assert_eq!(std::fs::read_to_string(&mismatch_path).unwrap(), old_plaintext);
        remove_temp_license(&path);
        remove_temp_license(&mismatch_path);
    }

    #[test]
    fn windows_save_write_failure_retains_plaintext_and_existing_keychain() {
        let _guard = license_storage_test_guard();
        let path = temp_license_file("save_write_fail");
        let active = "vx-SYNTHETIC-active-JJJJ";
        let plaintext = "vx-SYNTHETIC-plaintext-KKKK";
        std::fs::write(&path, plaintext).unwrap();
        let store = MockLicenseStore::with_keychain(active);
        store.fail_writes_with("credential manager temporarily unavailable");

        assert!(
            save_license_with_store(&store, Some(&path), WIN, "vx-SYNTHETIC-new-LLLL").is_err()
        );
        assert_eq!(store.keychain().as_deref(), Some(active));
        assert_eq!(store.write_count(), 0);
        assert!(path.exists());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), plaintext);
        remove_temp_license(&path);
    }

    #[test]
    fn non_windows_portable_load_recovers_plaintext_and_self_heals_keychain() {
        let _guard = license_storage_test_guard();
        let path = temp_license_file("portable_load");
        let license = "vx-SYNTHETIC-portable-MMMM";
        std::fs::write(&path, license).unwrap();
        let store = MockLicenseStore::empty();

        assert_eq!(load_license_with_store(&store, Some(&path), PORTABLE), license);
        assert_eq!(store.keychain().as_deref(), Some(license));
        assert_eq!(store.write_count(), 1, "portable fallback still self-heals keychain");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            license,
            "portable fallback still keeps the plaintext fallback file"
        );
        remove_temp_license(&path);
    }

    #[test]
    fn non_windows_portable_save_unchanged_and_empty_save_removes_only_plaintext() {
        let _guard = license_storage_test_guard();
        let path = temp_license_file("portable_save");
        let store = MockLicenseStore::with_keychain("vx-SYNTHETIC-portable-active-NNNN");

        save_license_with_store(&store, Some(&path), PORTABLE, "vx-SYNTHETIC-portable-new-OOOO")
            .unwrap();
        assert_eq!(store.keychain().as_deref(), Some("vx-SYNTHETIC-portable-new-OOOO"));
        assert_eq!(store.write_count(), 1);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "vx-SYNTHETIC-portable-new-OOOO"
        );

        save_license_with_store(&store, Some(&path), PORTABLE, "").unwrap();
        assert_eq!(
            store.keychain().as_deref(),
            Some("vx-SYNTHETIC-portable-new-OOOO"),
            "empty save on portable platforms still leaves keychain untouched"
        );
        assert_eq!(store.write_count(), 1);
        assert!(!path.exists(), "empty save on portable platforms still clears plaintext");
        remove_temp_license(&path);
    }

    #[test]
    fn non_windows_portable_keychain_value_still_syncs_plaintext_fallback() {
        let _guard = license_storage_test_guard();
        let path = temp_license_file("portable_sync");
        std::fs::write(&path, "vx-SYNTHETIC-stale-plaintext-PPPP").unwrap();
        let store = MockLicenseStore::with_keychain("vx-SYNTHETIC-keychain-valid-QQQQ");

        assert_eq!(
            load_license_with_store(&store, Some(&path), PORTABLE),
            "vx-SYNTHETIC-keychain-valid-QQQQ"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "vx-SYNTHETIC-keychain-valid-QQQQ"
        );
        remove_temp_license(&path);
    }

    #[test]
    fn windows_equal_credentials_clear_persisted_conflict_marker() {
        let _guard = license_storage_test_guard();
        let path = temp_license_file("equal_clears_conflict");
        let license = "vx-SYNTHETIC-equal-account-RRRR";
        std::fs::write(&path, "vx-SYNTHETIC-stale-other-SSSS").unwrap();
        let store = MockLicenseStore::with_keychain(license);

        assert_eq!(load_license_with_store(&store, Some(&path), WIN), "");
        let marker = license_conflict_marker_path(Some(&path)).unwrap();
        assert!(marker.exists(), "conflict marker must exist before equality check");

        // 两边现在都可验证为同一个值：解除冲突，恢复该授权码。
        std::fs::write(&path, license).unwrap();
        let restarted = MockLicenseStore::with_keychain(license);
        assert_eq!(load_license_with_store(&restarted, Some(&path), WIN), license);
        assert!(!marker.exists(), "verified equal materials must clear the conflict marker");
        let status = remote_license_storage_status();
        assert_eq!(status["state"], "ok");
        assert_eq!(status["conflict"], false);
        remove_temp_license(&path);
    }

    #[test]
    fn windows_explicit_verified_save_resolves_conflict_and_clears_marker() {
        let _guard = license_storage_test_guard();
        let path = temp_license_file("explicit_save_resolves");
        let new_license = "vx-SYNTHETIC-new-chosen-TTTT";
        std::fs::write(&path, "vx-SYNTHETIC-old-account-UUUU").unwrap();
        let store = MockLicenseStore::with_keychain("vx-SYNTHETIC-active-account-VVVV");

        assert_eq!(load_license_with_store(&store, Some(&path), WIN), "");
        let marker = license_conflict_marker_path(Some(&path)).unwrap();
        assert!(marker.exists());

        set_remote_license_with_store(&store, Some(&path), WIN, new_license).unwrap();
        assert_eq!(store.keychain().as_deref(), Some(new_license));
        assert!(!path.exists(), "verified explicit save must remove old plaintext");
        assert!(!marker.exists(), "verified explicit save must clear conflict marker");
        let status = remote_license_storage_status();
        assert_eq!(status["state"], "ok");
        assert_eq!(status["conflict"], false);
        assert_eq!(status["active"], true);
        assert_eq!(REMOTE_LICENSE.lock().unwrap().as_str(), new_license);

        let restarted = MockLicenseStore::with_keychain(new_license);
        assert_eq!(load_license_with_store(&restarted, Some(&path), WIN), new_license);
        remove_temp_license(&path);
    }

    #[test]
    fn windows_first_save_write_failure_returns_err_and_does_not_update_cache() {
        let _guard = license_storage_test_guard();
        let path = temp_license_file("first_save_write_fail_cache");
        let old_license = "vx-SYNTHETIC-old-cache-WWWW";
        let new_license = "vx-SYNTHETIC-unverified-new-XXXX";
        let store = MockLicenseStore::with_keychain(old_license);
        *REMOTE_LICENSE.lock().unwrap() = old_license.to_string();
        store.fail_writes_with("credential manager temporarily unavailable");

        let result = set_remote_license_with_store(&store, Some(&path), WIN, new_license);
        assert!(result.is_err(), "write failure must be reported");
        assert_eq!(
            REMOTE_LICENSE.lock().unwrap().as_str(),
            old_license,
            "unverified new license must not replace active cache"
        );
        assert_eq!(store.keychain().as_deref(), Some(old_license));
        assert_eq!(store.write_count(), 0);
        let status = remote_license_storage_status();
        assert_eq!(status["state"], "save_failed");
        assert_eq!(status["code"], "credential_write_failed");

        // 重启后仍是旧账号，不是未验证的新值。
        let restarted = MockLicenseStore::with_keychain(old_license);
        assert_eq!(load_license_with_store(&restarted, Some(&path), WIN), old_license);
        remove_temp_license(&path);
    }

    #[test]
    fn windows_first_save_readback_failure_returns_err_cache_old_and_restart_old() {
        let _guard = license_storage_test_guard();
        let path = temp_license_file("first_save_readback_fail_cache");
        let old_license = "vx-SYNTHETIC-old-cache-YYYY";
        let new_license = "vx-SYNTHETIC-unverified-new-ZZZZ";
        let store = MockLicenseStore::with_keychain(old_license);
        *REMOTE_LICENSE.lock().unwrap() = old_license.to_string();
        store.plan_reads(vec![
            Ok(Some(old_license.to_string())),
            Err("credential manager readback failed".into()),
        ]);

        let result = set_remote_license_with_store(&store, Some(&path), WIN, new_license);
        assert!(result.is_err(), "readback failure must be reported");
        assert_eq!(
            REMOTE_LICENSE.lock().unwrap().as_str(),
            old_license,
            "readback failure must not commit unverified new license"
        );
        assert_eq!(
            store.keychain().as_deref(),
            Some(old_license),
            "failed readback must restore the previous account"
        );
        let status = remote_license_storage_status();
        assert_eq!(status["state"], "save_failed");
        assert_eq!(status["code"], "credential_readback_failed");

        let restarted = MockLicenseStore::with_keychain(old_license);
        assert_eq!(load_license_with_store(&restarted, Some(&path), WIN), old_license);
        remove_temp_license(&path);
    }

    #[test]
    fn windows_failed_explicit_save_preserves_conflict_and_pause() {
        let _guard = license_storage_test_guard();
        let path = temp_license_file("failed_save_keeps_conflict");
        let old_plaintext = "vx-SYNTHETIC-old-plaintext-1111";
        let new_license = "vx-SYNTHETIC-new-attempt-2222";
        std::fs::write(&path, old_plaintext).unwrap();
        let store = MockLicenseStore::with_keychain("vx-SYNTHETIC-active-3333");

        assert_eq!(load_license_with_store(&store, Some(&path), WIN), "");
        let marker = license_conflict_marker_path(Some(&path)).unwrap();
        assert!(marker.exists());
        store.fail_writes_with("credential manager unavailable");

        assert!(
            set_remote_license_with_store(&store, Some(&path), WIN, new_license).is_err()
        );
        assert!(marker.exists(), "failed explicit save must not clear conflict state");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), old_plaintext);
        assert_eq!(store.keychain().as_deref(), Some("vx-SYNTHETIC-active-3333"));
        assert!(!remote_license_storage_status()["conflict"].is_null());
        assert_eq!(remote_license_storage_status()["conflict"], true);
        assert_eq!(REMOTE_LICENSE.lock().unwrap().as_str(), "");

        let failing = MockLicenseStore::with_keychain("vx-SYNTHETIC-active-3333");
        failing.fail_read_with("temporary error");
        assert_eq!(load_license_with_store(&failing, Some(&path), WIN), "");
        remove_temp_license(&path);
    }

    #[test]
    fn windows_known_conflict_blocks_cloud_gate_and_returns_no_active_license() {
        let _guard = license_storage_test_guard();
        set_remote_enabled(true);
        *REMOTE_LICENSE.lock().unwrap() = "vx-SYNTHETIC-cached-before-conflict".to_string();
        set_license_storage_status(LicenseStorageStatus::conflict());

        assert_eq!(
            get_remote_license(),
            "",
            "known conflict must return no active license even if a cache existed"
        );
        assert_eq!(
            ensure_remote_enabled(),
            Err("license_conflict".to_string()),
            "known conflict must block cloud operations"
        );

        // 冲突解除后，同一缓存/网关恢复可用。
        set_license_storage_status(LicenseStorageStatus::ok());
        assert_eq!(
            get_remote_license(),
            "vx-SYNTHETIC-cached-before-conflict"
        );
        assert!(ensure_remote_enabled().is_ok());
    }

    // ── Remote config transaction tests (injected license store + config writer) ──

    struct RemoteConfigGlobalsGuard {
        endpoint: String,
        model: String,
        asr_mode: String,
        asr_offline_model: String,
        translate_model: String,
        translate_rt_model: String,
        summary_model: String,
        tts_model: String,
        cache: String,
    }

    impl Drop for RemoteConfigGlobalsGuard {
        fn drop(&mut self) {
            if let Ok(mut guard) = REMOTE_ASR_ENDPOINT.lock() {
                *guard = self.endpoint.clone();
            }
            if let Ok(mut guard) = REMOTE_ASR_MODEL.lock() {
                *guard = self.model.clone();
            }
            if let Ok(mut guard) = REMOTE_ASR_MODE.lock() {
                *guard = self.asr_mode.clone();
            }
            if let Ok(mut guard) = REMOTE_ASR_OFFLINE_MODEL.lock() {
                *guard = self.asr_offline_model.clone();
            }
            if let Ok(mut guard) = REMOTE_TRANSLATE_MODEL.lock() {
                *guard = self.translate_model.clone();
            }
            if let Ok(mut guard) = REMOTE_TRANSLATE_RT_MODEL.lock() {
                *guard = self.translate_rt_model.clone();
            }
            if let Ok(mut guard) = REMOTE_SUMMARY_MODEL.lock() {
                *guard = self.summary_model.clone();
            }
            if let Ok(mut guard) = REMOTE_TTS_MODEL.lock() {
                *guard = self.tts_model.clone();
            }
            if let Ok(mut guard) = REMOTE_LICENSE.lock() {
                *guard = self.cache.clone();
            }
        }
    }

    fn remote_config_globals_guard() -> RemoteConfigGlobalsGuard {
        RemoteConfigGlobalsGuard {
            endpoint: get_remote_asr_endpoint(),
            model: get_remote_asr_model(),
            asr_mode: REMOTE_ASR_MODE
                .lock()
                .map(|value| value.clone())
                .unwrap_or_default(),
            asr_offline_model: REMOTE_ASR_OFFLINE_MODEL
                .lock()
                .map(|value| value.clone())
                .unwrap_or_default(),
            translate_model: REMOTE_TRANSLATE_MODEL
                .lock()
                .map(|value| value.clone())
                .unwrap_or_default(),
            translate_rt_model: REMOTE_TRANSLATE_RT_MODEL
                .lock()
                .map(|value| value.clone())
                .unwrap_or_default(),
            summary_model: REMOTE_SUMMARY_MODEL
                .lock()
                .map(|value| value.clone())
                .unwrap_or_default(),
            tts_model: REMOTE_TTS_MODEL
                .lock()
                .map(|value| value.clone())
                .unwrap_or_default(),
            cache: REMOTE_LICENSE
                .lock()
                .map(|license| license.clone())
                .unwrap_or_default(),
        }
    }

    fn set_remote_config_test_globals(endpoint: &str, model: &str, license: &str) {
        *REMOTE_ASR_ENDPOINT.lock().unwrap() = endpoint.to_string();
        *REMOTE_ASR_MODEL.lock().unwrap() = model.to_string();
        *REMOTE_LICENSE.lock().unwrap() = license.to_string();
    }

    #[test]
    fn remote_config_transaction_success_commits_new_endpoint_license_and_config() {
        let _guard = license_storage_test_guard();
        let _globals = remote_config_globals_guard();
        let path = temp_license_file("tx_success");
        let old_license = "vx-SYNTHETIC-tx-old-aaaa";
        let new_license = "vx-SYNTHETIC-tx-new-bbbb";
        set_remote_config_test_globals("https://old.example", "old-model", old_license);
        let store = MockLicenseStore::with_keychain(old_license);
        let persisted = std::cell::RefCell::new((
            "https://old.example".to_string(),
            "old-model".to_string(),
        ));

        let result = set_remote_config_transactional(
            "https://new.example",
            new_license,
            "new-model",
            &store,
            Some(&path),
            WIN,
            |config| {
                *persisted.borrow_mut() = (config.endpoint.clone(), config.model.clone());
                Ok(())
            },
        );
        assert_eq!(result, Ok(()));
        assert_eq!(get_remote_asr_endpoint(), "https://new.example");
        assert_eq!(get_remote_asr_model(), "new-model");
        assert_eq!(get_remote_license(), new_license);
        assert_eq!(store.keychain().as_deref(), Some(new_license));
        assert!(!path.exists());
        assert_eq!(
            *persisted.borrow(),
            ("https://new.example".to_string(), "new-model".to_string())
        );
        let status = remote_license_storage_status();
        assert_eq!(status["state"], "ok");
        assert_eq!(status["conflict"], false);
        assert_eq!(status["active"], true);

        let restarted = MockLicenseStore::with_keychain(new_license);
        assert_eq!(
            load_license_with_store(&restarted, Some(&path), WIN),
            new_license
        );
        remove_temp_license(&path);
    }

    #[test]
    fn remote_config_license_write_failure_leaves_all_old_state_and_no_new_endpoint() {
        let _guard = license_storage_test_guard();
        let _globals = remote_config_globals_guard();
        let path = temp_license_file("tx_license_write_fail");
        let old_license = "vx-SYNTHETIC-tx-old-cccc";
        let new_license = "vx-SYNTHETIC-tx-new-dddd";
        set_remote_config_test_globals("https://old.example", "old-model", old_license);
        let store = MockLicenseStore::with_keychain(old_license);
        store.fail_writes_with("credential manager unavailable");
        let config_called = std::cell::Cell::new(false);
        let persisted = std::cell::RefCell::new((
            "https://old.example".to_string(),
            "old-model".to_string(),
        ));

        let result = set_remote_config_transactional(
            "https://new.example",
            new_license,
            "new-model",
            &store,
            Some(&path),
            WIN,
            |config| {
                config_called.set(true);
                *persisted.borrow_mut() = (config.endpoint.clone(), config.model.clone());
                Ok(())
            },
        );
        assert_eq!(result, Err("credential_write_failed".to_string()));
        assert!(!config_called.get(), "config must not be written after license failure");
        assert_eq!(
            *persisted.borrow(),
            ("https://old.example".to_string(), "old-model".to_string())
        );
        assert_eq!(get_remote_asr_endpoint(), "https://old.example");
        assert_eq!(get_remote_asr_model(), "old-model");
        assert_eq!(get_remote_license(), old_license);
        assert_eq!(store.keychain().as_deref(), Some(old_license));
        let status = remote_license_storage_status();
        assert_eq!(status["state"], "save_failed");
        assert_eq!(status["code"], "credential_write_failed");
        remove_temp_license(&path);
    }

    #[test]
    fn remote_config_license_readback_failure_leaves_all_old_state_and_no_new_endpoint() {
        let _guard = license_storage_test_guard();
        let _globals = remote_config_globals_guard();
        let path = temp_license_file("tx_license_readback_fail");
        let old_license = "vx-SYNTHETIC-tx-old-eeee";
        let new_license = "vx-SYNTHETIC-tx-new-ffff";
        set_remote_config_test_globals("https://old.example", "old-model", old_license);
        let store = MockLicenseStore::with_keychain(old_license);
        // snapshot read, save prior read, then the independent readback failure.
        store.plan_reads(vec![
            Ok(Some(old_license.to_string())),
            Ok(Some(old_license.to_string())),
            Err("credential manager readback failed".into()),
        ]);
        let config_called = std::cell::Cell::new(false);

        let result = set_remote_config_transactional(
            "https://new.example",
            new_license,
            "new-model",
            &store,
            Some(&path),
            WIN,
            |_config| {
                config_called.set(true);
                Ok(())
            },
        );
        assert_eq!(result, Err("credential_readback_failed".to_string()));
        assert!(!config_called.get());
        assert_eq!(get_remote_asr_endpoint(), "https://old.example");
        assert_eq!(get_remote_asr_model(), "old-model");
        assert_eq!(get_remote_license(), old_license);
        assert_eq!(store.keychain().as_deref(), Some(old_license));
        let restarted = MockLicenseStore::with_keychain(old_license);
        assert_eq!(
            load_license_with_store(&restarted, Some(&path), WIN),
            old_license
        );
        remove_temp_license(&path);
    }

    #[test]
    fn remote_config_config_write_failure_restores_old_license_and_keeps_old_endpoint() {
        let _guard = license_storage_test_guard();
        let _globals = remote_config_globals_guard();
        let path = temp_license_file("tx_config_write_fail");
        let old_license = "vx-SYNTHETIC-tx-old-gggg";
        let new_license = "vx-SYNTHETIC-tx-new-hhhh";
        set_remote_config_test_globals("https://old.example", "old-model", old_license);
        let store = MockLicenseStore::with_keychain(old_license);
        let attempted = std::cell::RefCell::new(None);
        let persisted = std::cell::RefCell::new((
            "https://old.example".to_string(),
            "old-model".to_string(),
        ));

        let result = set_remote_config_transactional(
            "https://new.example",
            new_license,
            "new-model",
            &store,
            Some(&path),
            WIN,
            |config| {
                *attempted.borrow_mut() = Some((config.endpoint.clone(), config.model.clone()));
                // Failure leaves previously persisted config (old endpoint) untouched.
                Err("injected config write failure".to_string())
            },
        );
        assert_eq!(result, Err("remote_config_save_failed".to_string()));
        assert_eq!(
            attempted.borrow().as_ref().map(|(endpoint, _)| endpoint.as_str()),
            Some("https://new.example")
        );
        assert_eq!(
            *persisted.borrow(),
            ("https://old.example".to_string(), "old-model".to_string())
        );
        assert_eq!(get_remote_asr_endpoint(), "https://old.example");
        assert_eq!(get_remote_asr_model(), "old-model");
        assert_eq!(get_remote_license(), old_license);
        assert_eq!(store.keychain().as_deref(), Some(old_license));
        let status = remote_license_storage_status();
        assert_eq!(status["state"], "save_failed");
        assert_eq!(status["code"], "remote_config_save_failed");
        assert_eq!(status["conflict"], false);
        assert_eq!(status["active"], true);
        let restarted = MockLicenseStore::with_keychain(old_license);
        assert_eq!(
            load_license_with_store(&restarted, Some(&path), WIN),
            old_license
        );
        remove_temp_license(&path);
    }

    #[test]
    fn remote_config_config_failure_rollback_failure_marks_attention_and_blocks_restart() {
        let _guard = license_storage_test_guard();
        let _globals = remote_config_globals_guard();
        let path = temp_license_file("tx_config_rollback_fail");
        let old_license = "vx-SYNTHETIC-tx-old-iiii";
        let new_license = "vx-SYNTHETIC-tx-new-jjjj";
        set_remote_config_test_globals("https://old.example", "old-model", old_license);
        let store = MockLicenseStore::with_keychain(old_license);

        let result = set_remote_config_transactional(
            "https://new.example",
            new_license,
            "new-model",
            &store,
            Some(&path),
            WIN,
            |_config| {
                // License verified and written new; make the transaction rollback fail.
                store.fail_writes_with("credential manager unavailable during rollback");
                Err("injected config write failure".to_string())
            },
        );
        assert_eq!(result, Err("credential_rollback_failed".to_string()));
        assert_eq!(get_remote_asr_endpoint(), "https://old.example");
        assert_eq!(get_remote_asr_model(), "old-model");
        assert_eq!(REMOTE_LICENSE.lock().unwrap().as_str(), "");
        let status = remote_license_storage_status();
        assert_eq!(status["state"], "conflict");
        assert_eq!(status["conflict"], true);
        assert_eq!(status["code"], "credential_rollback_failed");
        assert_eq!(store.keychain().as_deref(), Some(new_license));
        let marker = license_conflict_marker_path(Some(&path)).unwrap();
        assert!(marker.exists());
        let marker_body = std::fs::read_to_string(&marker).unwrap();
        let marker_json: serde_json::Value = serde_json::from_str(&marker_body).unwrap();
        assert_eq!(marker_json["kind"], "attention");
        assert!(!marker_body.contains(new_license));

        let restarted = MockLicenseStore::with_keychain(new_license);
        assert_eq!(load_license_with_store(&restarted, Some(&path), WIN), "");
        assert_eq!(remote_license_storage_status()["conflict"], true);
        remove_temp_license(&path);
    }

    #[test]
    fn windows_first_ever_save_readback_failure_removes_attempted_credential_and_restart_empty() {
        let _guard = license_storage_test_guard();
        let path = temp_license_file("first_ever_readback_fail");
        let new_license = "vx-SYNTHETIC-first-ever-kkkk";
        let store = MockLicenseStore::empty();
        // 真正为空：没有旧 keychain、没有旧明文。先读旧值（空），再写，再回读失败。
        store.plan_reads(vec![Ok(None), Err("readback failed".into())]);

        let result = set_remote_license_with_store(&store, Some(&path), WIN, new_license);
        assert_eq!(result, Err("credential_readback_failed".to_string()));
        assert_eq!(store.keychain(), None, "attempted credential must be removed");
        assert_eq!(REMOTE_LICENSE.lock().unwrap().as_str(), "");
        let status = remote_license_storage_status();
        assert_eq!(status["state"], "save_failed");
        assert_eq!(status["active"], false);

        // 重启：没有旧凭据，也没有未验证的新凭据可以静默启用。
        let restarted = MockLicenseStore::empty();
        assert_eq!(load_license_with_store(&restarted, Some(&path), WIN), "");
        remove_temp_license(&path);
    }

    #[test]
    fn windows_first_ever_remote_config_readback_failure_leaves_empty_cache_and_old_endpoint() {
        let _guard = license_storage_test_guard();
        let _globals = remote_config_globals_guard();
        let path = temp_license_file("first_ever_tx_readback_fail");
        let new_license = "vx-SYNTHETIC-first-ever-llll";
        set_remote_config_test_globals("https://old.example", "old-model", "");
        let store = MockLicenseStore::empty();
        // snapshot read, save prior read, independent readback failure.
        store.plan_reads(vec![
            Ok(None),
            Ok(None),
            Err("readback failed".into()),
        ]);
        let config_called = std::cell::Cell::new(false);

        let result = set_remote_config_transactional(
            "https://new.example",
            new_license,
            "new-model",
            &store,
            Some(&path),
            WIN,
            |_config| {
                config_called.set(true);
                Ok(())
            },
        );
        assert_eq!(result, Err("credential_readback_failed".to_string()));
        assert!(!config_called.get());
        assert_eq!(get_remote_asr_endpoint(), "https://old.example");
        assert_eq!(get_remote_asr_model(), "old-model");
        // cache must stay empty; do not call get_remote_license here because empty
        // cache would trigger the lazy production keyring reload in tests.
        assert_eq!(REMOTE_LICENSE.lock().unwrap().as_str(), "");
        assert_eq!(store.keychain(), None);
        let status = remote_license_storage_status();
        assert_eq!(status["state"], "save_failed");
        assert_eq!(status["active"], false);
        let restarted = MockLicenseStore::empty();
        assert_eq!(load_license_with_store(&restarted, Some(&path), WIN), "");
        remove_temp_license(&path);
    }

    #[test]
    fn windows_first_ever_save_rollback_failure_marks_attention_and_blocks_restart() {
        let _guard = license_storage_test_guard();
        let path = temp_license_file("first_ever_rollback_fail");
        let new_license = "vx-SYNTHETIC-first-ever-mmmm";
        let store = MockLicenseStore::empty();
        store.plan_reads(vec![Ok(None), Err("readback failed".into())]);
        store.fail_deletes_with("credential manager unavailable during delete rollback");

        let result = set_remote_license_with_store(&store, Some(&path), WIN, new_license);
        assert_eq!(result, Err("credential_rollback_failed".to_string()));
        assert_eq!(store.keychain().as_deref(), Some(new_license));
        assert_eq!(REMOTE_LICENSE.lock().unwrap().as_str(), "");
        let status = remote_license_storage_status();
        assert_eq!(status["state"], "conflict");
        assert_eq!(status["conflict"], true);
        assert_eq!(status["code"], "credential_rollback_failed");
        let marker = license_conflict_marker_path(Some(&path)).unwrap();
        let marker_body = std::fs::read_to_string(&marker).unwrap();
        let marker_json: serde_json::Value = serde_json::from_str(&marker_body).unwrap();
        assert_eq!(marker_json["kind"], "attention");

        let restarted = MockLicenseStore::with_keychain(new_license);
        assert_eq!(load_license_with_store(&restarted, Some(&path), WIN), "");
        remove_temp_license(&path);
    }

    #[test]
    fn remote_config_config_failure_restores_conflict_marker_and_plaintext_pause() {
        let _guard = license_storage_test_guard();
        let _globals = remote_config_globals_guard();
        let path = temp_license_file("tx_config_fail_prior_conflict");
        let old_keychain = "vx-SYNTHETIC-prior-keychain-nnnn";
        let old_plaintext = "vx-SYNTHETIC-prior-plaintext-oooo";
        let new_license = "vx-SYNTHETIC-new-attempt-pppp";
        std::fs::write(&path, old_plaintext).unwrap();
        let store = MockLicenseStore::with_keychain(old_keychain);
        assert_eq!(load_license_with_store(&store, Some(&path), WIN), "");
        let marker = license_conflict_marker_path(Some(&path)).unwrap();
        let marker_before = std::fs::read(&marker).unwrap();
        set_remote_config_test_globals("https://old.example", "old-model", "");

        let result = set_remote_config_transactional(
            "https://new.example",
            new_license,
            "new-model",
            &store,
            Some(&path),
            WIN,
            |_config| Err("injected config write failure".to_string()),
        );
        assert_eq!(result, Err("remote_config_save_failed".to_string()));
        assert_eq!(get_remote_asr_endpoint(), "https://old.example");
        assert_eq!(get_remote_asr_model(), "old-model");
        assert_eq!(get_remote_license(), "");
        assert_eq!(store.keychain().as_deref(), Some(old_keychain));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), old_plaintext);
        assert_eq!(std::fs::read(&marker).unwrap(), marker_before);
        let status = remote_license_storage_status();
        assert_eq!(status["state"], "save_failed");
        assert_eq!(status["conflict"], true);
        assert_eq!(status["code"], "remote_config_save_failed");
        set_remote_enabled(true);
        assert_eq!(ensure_remote_enabled(), Err("license_conflict".to_string()));
        remove_temp_license(&path);
    }

    // ── Third-review concurrency tests (shared transaction lock) ──

    #[test]
    fn audit3_concurrent_remote_config_serializes_real_file_disk_memory_and_restart() {
        let _guard = license_storage_test_guard();
        let _globals = remote_config_globals_guard();
        let path = temp_license_file("audit3_concurrent");
        let config_path = temp_license_file("audit3_concurrent_config");
        let old = "vx-SYNTHETIC-tx-old-aaaa";
        let a = "vx-SYNTHETIC-tx-a-aaaa";
        let b = "vx-SYNTHETIC-tx-b-bbbb";
        set_remote_config_test_globals("https://old.example", "old-model", old);
        let store = MockLicenseStore::with_keychain(old);
        let (start, wait) = std::sync::mpsc::channel::<()>();
        let (done, receive) = std::sync::mpsc::channel::<()>();
        let (ra, rb) = std::thread::scope(|scope| {
            let bstore = &store;
            let bpath = &path;
            let bconfig = &config_path;
            let other = scope.spawn(move || {
                wait.recv_timeout(std::time::Duration::from_secs(3))
                    .unwrap();
                let result = set_remote_config_transactional(
                    "https://b.example",
                    b,
                    "b-model",
                    bstore,
                    Some(bpath),
                    WIN,
                    |config| save_remote_asr_config_to_path(config, bconfig),
                );
                let _ = done.send(());
                result
            });
            let result = set_remote_config_transactional(
                "https://a.example",
                a,
                "a-model",
                &store,
                Some(&path),
                WIN,
                |config| {
                    start.send(()).unwrap();
                    let _ = receive.recv_timeout(std::time::Duration::from_secs(2));
                    save_remote_asr_config_to_path(config, &config_path)
                },
            );
            (result, other.join().unwrap())
        });
        assert_eq!(ra, Ok(()));
        assert_eq!(rb, Ok(()));
        // A waits on a bounded channel; B blocks on the shared tx lock until A
        // commits, so both succeed in order and the final state is entirely B.
        assert_eq!(get_remote_license(), b);
        assert_eq!(get_remote_asr_endpoint(), "https://b.example");
        assert_eq!(get_remote_asr_model(), "b-model");
        let disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
        assert_eq!(disk["endpoint"], "https://b.example");
        assert_eq!(disk["model"], "b-model");
        let restarted = MockLicenseStore::with_keychain(b);
        assert_eq!(
            load_license_with_store(&restarted, Some(&path), WIN),
            b,
            "restart must read the same winning credential as memory/disk"
        );
        let _ = std::fs::remove_file(&config_path);
        remove_temp_license(&path);
    }

    #[test]
    fn audit3_serialized_success_then_config_failure_keeps_first_success() {
        let _guard = license_storage_test_guard();
        let _globals = remote_config_globals_guard();
        let path = temp_license_file("audit3_success_then_fail");
        let config_path = temp_license_file("audit3_success_then_fail_config");
        let old = "vx-SYNTHETIC-sf-old-aaaa";
        let a = "vx-SYNTHETIC-sf-a-bbbb";
        let b = "vx-SYNTHETIC-sf-b-cccc";
        set_remote_config_test_globals("https://old.example", "old-model", old);
        let store = MockLicenseStore::with_keychain(old);
        assert_eq!(
            set_remote_config_transactional(
                "https://a.example",
                a,
                "a-model",
                &store,
                Some(&path),
                WIN,
                |config| save_remote_asr_config_to_path(config, &config_path),
            ),
            Ok(())
        );
        // B fails after A committed: B's rollback returns its own snapshot (A).
        assert_eq!(
            set_remote_config_transactional(
                "https://b.example",
                b,
                "b-model",
                &store,
                Some(&path),
                WIN,
                |_config| Err("injected config write failure".to_string()),
            ),
            Err("remote_config_save_failed".to_string())
        );
        assert_eq!(get_remote_license(), a);
        assert_eq!(get_remote_asr_endpoint(), "https://a.example");
        assert_eq!(get_remote_asr_model(), "a-model");
        let disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
        assert_eq!(disk["endpoint"], "https://a.example");
        assert_eq!(disk["model"], "a-model");
        assert_eq!(store.keychain().as_deref(), Some(a));
        let restarted = MockLicenseStore::with_keychain(a);
        assert_eq!(load_license_with_store(&restarted, Some(&path), WIN), a);
        let _ = std::fs::remove_file(&config_path);
        remove_temp_license(&path);
    }

    #[test]
    fn audit3_serialized_config_failure_then_success_keeps_second_success() {
        let _guard = license_storage_test_guard();
        let _globals = remote_config_globals_guard();
        let path = temp_license_file("audit3_fail_then_success");
        let config_path = temp_license_file("audit3_fail_then_success_config");
        let old = "vx-SYNTHETIC-fs-old-dddd";
        let a = "vx-SYNTHETIC-fs-a-eeee";
        let b = "vx-SYNTHETIC-fs-b-ffff";
        set_remote_config_test_globals("https://old.example", "old-model", old);
        let store = MockLicenseStore::with_keychain(old);
        assert_eq!(
            set_remote_config_transactional(
                "https://a.example",
                a,
                "a-model",
                &store,
                Some(&path),
                WIN,
                |_config| Err("injected config write failure".to_string()),
            ),
            Err("remote_config_save_failed".to_string())
        );
        assert!(!config_path.exists(), "failed config write must not create a new config");
        assert_eq!(get_remote_asr_endpoint(), "https://old.example");
        assert_eq!(get_remote_license(), old);
        assert_eq!(
            set_remote_config_transactional(
                "https://b.example",
                b,
                "b-model",
                &store,
                Some(&path),
                WIN,
                |config| save_remote_asr_config_to_path(config, &config_path),
            ),
            Ok(())
        );
        assert_eq!(get_remote_license(), b);
        assert_eq!(get_remote_asr_endpoint(), "https://b.example");
        assert_eq!(get_remote_asr_model(), "b-model");
        let disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
        assert_eq!(disk["endpoint"], "https://b.example");
        let restarted = MockLicenseStore::with_keychain(b);
        assert_eq!(load_license_with_store(&restarted, Some(&path), WIN), b);
        let _ = std::fs::remove_file(&config_path);
        remove_temp_license(&path);
    }

    #[test]
    fn audit3_failed_rollback_blocks_cloud_but_keeps_previous_success_config() {
        let _guard = license_storage_test_guard();
        let _globals = remote_config_globals_guard();
        let path = temp_license_file("audit3_failed_rollback_after_success");
        let config_path = temp_license_file("audit3_failed_rollback_after_success_config");
        let old = "vx-SYNTHETIC-rb-old-gggg";
        let a = "vx-SYNTHETIC-rb-a-hhhh";
        let b = "vx-SYNTHETIC-rb-b-iiii";
        set_remote_config_test_globals("https://old.example", "old-model", old);
        let store = MockLicenseStore::with_keychain(old);
        assert_eq!(
            set_remote_config_transactional(
                "https://a.example",
                a,
                "a-model",
                &store,
                Some(&path),
                WIN,
                |config| save_remote_asr_config_to_path(config, &config_path),
            ),
            Ok(())
        );
        let result = set_remote_config_transactional(
            "https://b.example",
            b,
            "b-model",
            &store,
            Some(&path),
            WIN,
            |_config| {
                store.fail_writes_with("credential manager unavailable during rollback");
                Err("injected config write failure".to_string())
            },
        );
        assert_eq!(result, Err("credential_rollback_failed".to_string()));
        // The previously committed endpoint/config stay A; B's failed attempt did
        // not write its config and its rollback failure clears only the active credential.
        assert_eq!(get_remote_asr_endpoint(), "https://a.example");
        assert_eq!(get_remote_asr_model(), "a-model");
        let disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
        assert_eq!(disk["endpoint"], "https://a.example");
        let status = remote_license_storage_status();
        assert_eq!(status["state"], "conflict");
        assert_eq!(status["conflict"], true);
        assert_eq!(status["code"], "credential_rollback_failed");
        assert_eq!(get_remote_license(), "");
        set_remote_enabled(true);
        assert_eq!(ensure_remote_enabled(), Err("license_conflict".to_string()));
        let restarted = MockLicenseStore::with_keychain(b);
        assert_eq!(load_license_with_store(&restarted, Some(&path), WIN), "");
        let _ = std::fs::remove_file(&config_path);
        remove_temp_license(&path);
    }

    #[test]
    fn remote_endpoint_writer_failure_keeps_old_memory_and_disk_and_returns_err() {
        let _guard = license_storage_test_guard();
        let _globals = remote_config_globals_guard();
        let config_path = temp_license_file("endpoint_writer_failure_config");
        let old_license = "vx-SYNTHETIC-ep-old-jjjj";
        set_remote_config_test_globals("https://old.example", "old-model", old_license);
        assert_eq!(
            set_remote_endpoint_with_writer("https://old.example", |config| {
                save_remote_asr_config_to_path(config, &config_path)
            }),
            Ok(())
        );
        let attempted = std::cell::RefCell::new(None);
        let result = set_remote_endpoint_with_writer("https://new.example", |config| {
            *attempted.borrow_mut() = Some(config.endpoint.clone());
            Err("injected endpoint write failure".to_string())
        });
        assert_eq!(result, Err("remote_config_save_failed".to_string()));
        assert_eq!(attempted.borrow().as_deref(), Some("https://new.example"));
        assert_eq!(get_remote_asr_endpoint(), "https://old.example");
        assert_eq!(get_remote_asr_model(), "old-model");
        assert_eq!(get_remote_license(), old_license);
        let disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
        assert_eq!(disk["endpoint"], "https://old.example");
        let _ = std::fs::remove_file(&config_path);
    }

    #[test]
    fn remote_endpoint_writer_success_updates_memory_and_disk() {
        let _guard = license_storage_test_guard();
        let _globals = remote_config_globals_guard();
        let config_path = temp_license_file("endpoint_writer_success_config");
        let old_license = "vx-SYNTHETIC-ep-old-kkkk";
        set_remote_config_test_globals("https://old.example", "old-model", old_license);
        assert_eq!(
            set_remote_endpoint_with_writer("https://new.example", |config| {
                save_remote_asr_config_to_path(config, &config_path)
            }),
            Ok(())
        );
        assert_eq!(get_remote_asr_endpoint(), "https://new.example");
        assert_eq!(get_remote_asr_model(), "old-model");
        assert_eq!(get_remote_license(), old_license);
        let disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
        assert_eq!(disk["endpoint"], "https://new.example");
        let _ = std::fs::remove_file(&config_path);
    }

    #[test]
    fn snapshot_reads_are_atomic_and_block_until_transaction_commit() {
        let _guard = license_storage_test_guard();
        let _globals = remote_config_globals_guard();
        let path = temp_license_file("snapshot_atomic");
        let config_path = temp_license_file("snapshot_atomic_config");
        let old = "vx-SYNTHETIC-snap-old-llll";
        let new = "vx-SYNTHETIC-snap-new-mmmm";
        set_remote_config_test_globals("https://old.example", "old-model", old);
        let store = MockLicenseStore::with_keychain(old);
        let before = snapshot_remote_request_config();
        assert_eq!(before.endpoint, "https://old.example");
        assert_eq!(before.license, old);
        assert!(!before.account_fingerprint.is_empty());

        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (snap_tx, snap_rx) =
            std::sync::mpsc::channel::<(String, String, String, String)>();
        let endpoint = "https://new.example";
        let store_ref = &store;
        let path_ref = &path;
        let config_path_ref = &config_path;
        std::thread::scope(|scope| {
            let worker = scope.spawn(move || {
                set_remote_config_transactional(
                    endpoint,
                    new,
                    "new-model",
                    store_ref,
                    Some(path_ref),
                    WIN,
                    |config| {
                        started_tx.send(()).unwrap();
                        let _ = release_rx.recv_timeout(std::time::Duration::from_secs(2));
                        save_remote_asr_config_to_path(config, config_path_ref)
                    },
                )
            });
            started_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap();
            let reader = scope.spawn(move || {
                let snapshot = snapshot_remote_request_config();
                let _ = snap_tx.send((
                    snapshot.endpoint,
                    snapshot.model,
                    snapshot.license,
                    snapshot.account_fingerprint,
                ));
            });
            // While the writer holds the transaction (blocked in persist_config),
            // a reader must not observe the half-committed new endpoint.
            assert!(
                snap_rx
                    .recv_timeout(std::time::Duration::from_millis(150))
                    .is_err(),
                "snapshot reader returned while config transaction was still open"
            );
            let _ = release_tx.send(());
            assert_eq!(worker.join().unwrap(), Ok(()));
            let captured = snap_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("snapshot reader should return after transaction commit");
            assert_eq!(captured.0, "https://new.example");
            assert_eq!(captured.1, "new-model");
            assert_eq!(captured.2, new);
            assert!(!captured.3.is_empty());
            reader.join().unwrap();
        });
        let after = snapshot_remote_request_config();
        assert_eq!(after.endpoint, "https://new.example");
        assert_eq!(after.license, new);
        assert_ne!(before.account_fingerprint, after.account_fingerprint);
        let _ = std::fs::remove_file(&config_path);
        remove_temp_license(&path);
    }

    #[test]
    fn registration_license_write_serializes_with_remote_config_transaction() {
        let _guard = license_storage_test_guard();
        let _globals = remote_config_globals_guard();
        let path = temp_license_file("registration_interleave");
        let config_path = temp_license_file("registration_interleave_config");
        let old = "vx-SYNTHETIC-reg-old-nnnn";
        let config_license = "vx-SYNTHETIC-reg-config-oooo";
        let registered_license = "vx-SYNTHETIC-reg-new-pppp";
        set_remote_config_test_globals("https://old.example", "old-model", old);
        let store = MockLicenseStore::with_keychain(old);
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let store_ref = &store;
        let path_ref = &path;
        let config_path_ref = &config_path;
        std::thread::scope(|scope| {
            let config_worker = scope.spawn(move || {
                set_remote_config_transactional(
                    "https://a.example",
                    config_license,
                    "a-model",
                    store_ref,
                    Some(path_ref),
                    WIN,
                    |config| {
                        started_tx.send(()).unwrap();
                        let _ = release_rx.recv_timeout(std::time::Duration::from_secs(2));
                        save_remote_asr_config_to_path(config, config_path_ref)
                    },
                )
            });
            started_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap();
            let registration = scope.spawn(move || {
                let _ = ready_tx.send(());
                let result = set_remote_license_with_store(
                    store_ref,
                    Some(path_ref),
                    WIN,
                    registered_license,
                );
                let _ = done_tx.send(result.clone());
                result
            });
            ready_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap();
            assert!(
                done_rx
                    .recv_timeout(std::time::Duration::from_millis(100))
                    .is_err(),
                "registration persistence must wait for the open config transaction"
            );
            let _ = release_tx.send(());
            assert_eq!(config_worker.join().unwrap(), Ok(()));
            assert_eq!(registration.join().unwrap(), Ok(()));
        });
        // Serialized order: endpoint+license transaction first, then registration
        // updates the license for that same persisted endpoint.
        assert_eq!(get_remote_asr_endpoint(), "https://a.example");
        assert_eq!(get_remote_asr_model(), "a-model");
        assert_eq!(get_remote_license(), registered_license);
        assert_eq!(store.keychain().as_deref(), Some(registered_license));
        let disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
        assert_eq!(disk["endpoint"], "https://a.example");
        let restarted = MockLicenseStore::with_keychain(registered_license);
        assert_eq!(
            load_license_with_store(&restarted, Some(&path), WIN),
            registered_license
        );
        let _ = std::fs::remove_file(&config_path);
        remove_temp_license(&path);
    }

    #[test]
    fn catalog_mode_precedes_asr_id_for_legacy_offline_fallback() {
        let _guard = license_storage_test_guard();
        let _globals = remote_config_globals_guard();
        set_remote_config_test_globals("https://example.invalid", "opaque-id", "synthetic");
        REMOTE_ASR_OFFLINE_MODEL.lock().unwrap().clear();
        *REMOTE_ASR_MODE.lock().unwrap() = "streaming".into();
        assert!(is_remote_asr_streaming());
        assert!(get_remote_asr_offline_model().is_empty());
        *REMOTE_ASR_OFFLINE_MODEL.lock().unwrap() = "archive-streaming-import".into();
        assert_eq!(get_remote_asr_offline_model(), "archive-streaming-import");
    }

    #[test]
    fn remote_models_writer_failure_leaves_old_models_and_success_commits() {
        let _guard = license_storage_test_guard();
        let _globals = remote_config_globals_guard();
        let old_license = "vx-SYNTHETIC-models-old-qqqq";
        set_remote_config_test_globals("https://old.example", "old-model", old_license);
        *REMOTE_ASR_MODE.lock().unwrap() = "batch".to_string();
        let attempted = std::cell::RefCell::new(None);
        let result = set_remote_models_with_writer(
            Some("new-model".to_string()),
            Some("streaming".to_string()),
            None,
            None,
            None,
            None,
            None,
            |config| {
                *attempted.borrow_mut() = Some((config.model.clone(), config.asr_mode.clone()));
                Err("injected model config write failure".to_string())
            },
        );
        assert_eq!(result, Err("remote_config_save_failed".to_string()));
        assert_eq!(
            attempted.borrow().as_ref(),
            Some(&("new-model".to_string(), "streaming".to_string()))
        );
        assert_eq!(get_remote_asr_model(), "old-model");
        assert_eq!(get_remote_asr_mode(), "batch");
        assert_eq!(get_remote_license(), old_license);

        let captured = std::cell::RefCell::new(None);
        let result = set_remote_models_with_writer(
            Some("new-model".to_string()),
            Some("streaming".to_string()),
            None,
            None,
            None,
            None,
            None,
            |config| {
                *captured.borrow_mut() = Some((config.model.clone(), config.asr_mode.clone()));
                Ok(())
            },
        );
        assert_eq!(result, Ok(()));
        assert_eq!(
            captured.borrow().as_ref(),
            Some(&("new-model".to_string(), "streaming".to_string()))
        );
        assert_eq!(get_remote_asr_model(), "new-model");
        assert_eq!(get_remote_asr_mode(), "streaming");
        assert_eq!(get_remote_license(), old_license);
    }

    #[tokio::test]
    async fn review4_delayed_registration_http_cannot_overwrite_new_account() {
        use std::io::{Read, Write};
        let _guard = license_storage_test_guard();
        let _globals = remote_config_globals_guard();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mock.txt");
        let cfg = dir.path().join("config.json");
        let old = "vx-SYNTHETIC-account-a";
        let b = "vx-SYNTHETIC-account-b";
        let store = MockLicenseStore::with_keychain(old);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let a = format!("http://{}", listener.local_addr().unwrap());
        set_remote_config_test_globals(&a, "a-model", old);
        let reg = Registration::begin().unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        // Switch accounts only after the actual POST is received, before its response.
        let other = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let start = std::time::Instant::now();
            let mut stream = loop {
                if let Ok((c, _)) = listener.accept() {
                    break c;
                }
                assert!(start.elapsed().as_secs() < 6);
                std::thread::sleep(std::time::Duration::from_millis(5));
            };
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(4)))
                .unwrap();
            let mut reader = std::io::BufReader::new(&mut stream);
            use std::io::BufRead;
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(line.starts_with("POST /v1/register "));
            let mut len = 0;
            loop {
                line.clear();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line.trim().is_empty() {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse::<usize>().unwrap();
                }
            }
            reader.read_exact(&mut vec![0; len]).unwrap();
            set_remote_config_transactional(
                "https://b.example",
                b,
                "b-model",
                &store,
                Some(&path),
                WIN,
                |c| save_remote_asr_config_to_path(c, &cfg),
            )
            .unwrap();
            let body = r#"{"api_key":"vx-SYNTHETIC-delayed-a"}"#;
            write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();
            store
        });
        let response = crate::register_device_request(&client, "synthetic", reg, |ticket, key| {
            ticket.commit_with(key, |_| panic!("stale response reached credential store"))
        })
        .await;
        let saved = other.join().unwrap();
        assert_eq!(response.unwrap_err(), "registration_superseded");
        let snap = snapshot_remote_request_config();
        assert_eq!(snap.endpoint, "https://b.example");
        assert!(snap.license == b && saved.keychain().as_deref() == Some(b));
        assert!(load_license_with_store(&saved, Some(&dir.path().join("mock.txt")), WIN) == b);
    }

    #[test]
    fn review4_registration_checks_aba_account_only_and_out_of_order_completion() {
        let _guard = license_storage_test_guard();
        let _globals = remote_config_globals_guard();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mock.txt");
        let old = "vx-SYNTHETIC-old";
        let next = "vx-SYNTHETIC-new";
        let store = MockLicenseStore::with_keychain(old);
        let save = |key: &str| set_remote_license_with_store(&store, Some(&path), WIN, key);
        set_remote_config_test_globals("https://a.example", "a-model", old);
        let aba = Registration::begin().unwrap();
        for endpoint in ["https://b.example", "https://a.example"] {
            set_remote_endpoint_with_writer(endpoint, |_| Ok(())).unwrap();
        }
        assert_eq!(
            aba.commit_with(next, save).unwrap_err(),
            "registration_superseded"
        );
        let before_manual = Registration::begin().unwrap();
        save(next).unwrap();
        assert_eq!(
            before_manual.commit_with(old, save).unwrap_err(),
            "registration_superseded"
        );
        let earlier = Registration::begin().unwrap();
        let latest = Registration::begin().unwrap();
        latest.commit_with("vx-SYNTHETIC-valid", save).unwrap();
        assert_eq!(
            earlier.commit_with(old, save).unwrap_err(),
            "registration_superseded"
        );
        assert!(get_remote_license() == "vx-SYNTHETIC-valid");
        assert!(load_license_with_store(&store, Some(&path), WIN) == "vx-SYNTHETIC-valid");
    }

    #[test]
    fn review4_tts_request_uses_one_snapshot_across_concurrent_switch() {
        let _guard = license_storage_test_guard();
        let _globals = remote_config_globals_guard();
        let dir = tempfile::tempdir().unwrap();
        let old = "vx-SYNTHETIC-account-a";
        let b = "vx-SYNTHETIC-account-b";
        let store = MockLicenseStore::with_keychain(old);
        set_remote_config_test_globals("https://a.example", "a-model", old);
        set_remote_enabled(true);
        let frozen = enabled_request_config().unwrap();
        std::thread::scope(|s| {
            s.spawn(|| {
                set_remote_config_transactional(
                    "https://b.example",
                    b,
                    "b-model",
                    &store,
                    Some(&dir.path().join("key.txt")),
                    WIN,
                    |c| save_remote_asr_config_to_path(c, &dir.path().join("config.json")),
                )
                .unwrap()
            })
            .join()
            .unwrap();
        });
        let client = reqwest::Client::new();
        for (config, host, license) in [
            (frozen, "a.example", old),
            (enabled_request_config().unwrap(), "b.example", b),
        ] {
            let req = crate::tts::gateway_speech_request(
                &client,
                &config,
                &serde_json::json!({"input":"test"}),
            )
            .build()
            .unwrap();
            assert_eq!(req.url().host_str(), Some(host));
            assert!(req.headers()["authorization"] == format!("Bearer {license}"));
        }
    }
}
