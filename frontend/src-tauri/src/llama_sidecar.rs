//! Shared `llama-helper` sidecar management: a stdin/stdout JSON-lines
//! subprocess over llama-cpp-2. Non-streaming requests answer with one
//! `{"type":"response", text, error}` line; streaming requests additionally
//! emit `{"type":"token","text":...}` lines as tokens are generated.
//!
//! The helper keeps the GGUF model loaded between requests and exits on its
//! own after an idle timeout, so we keep a single long-lived child process in
//! `HELPER` and respawn it lazily when it died. Meeting summaries and LLM
//! translation share the same process (the helper reloads internally when the
//! model path or context size changes).

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use tauri::{AppHandle, Emitter};

/// Long-lived sidecar process; `None` means "not spawned yet / dead".
static HELPER: LazyLock<Mutex<Option<HelperProcess>>> = LazyLock::new(|| Mutex::new(None));

/// 当前驻留在 sidecar 中的模型（GGUF 文件 stem）。sidecar 内部换载、被 kill、
/// 闲置超时自退出时据此向前端发 model-loading unloaded 事件。
static LAST_HELPER_MODEL: LazyLock<Mutex<Option<String>>> = LazyLock::new(|| Mutex::new(None));

/// Global app handle for emitting `model-loading` events from model load
/// paths that do not have an AppHandle of their own (OPUS-MT lazy load,
/// llama-helper sidecar stdout forwarding). Registered in lib.rs setup.
static APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();

/// Register the global app handle (called once from lib.rs setup).
pub(crate) fn set_app_handle(app: &AppHandle) {
    let _ = APP_HANDLE.set(app.clone());
}

/// Emit a `model-loading` event for the frontend toast.
/// payload: `{model, phase: "start"|"done"|"error", elapsed_ms? (done only), message?}`.
/// No-op before the app handle is registered (e.g. in tests).
pub(crate) fn emit_model_loading(
    model: &str,
    phase: &str,
    elapsed_ms: Option<u64>,
    message: Option<String>,
) {
    let Some(app) = APP_HANDLE.get() else {
        return;
    };
    let mut payload = serde_json::json!({ "model": model, "phase": phase });
    if let Some(ms) = elapsed_ms {
        payload["elapsed_ms"] = serde_json::json!(ms);
    }
    if let Some(m) = message {
        payload["message"] = serde_json::json!(m);
    }
    if let Err(e) = app.emit("model-loading", &payload) {
        log::warn!("model-loading emit failed: {}", e);
    }
}

/// Emit a `model-loading` event with phase "unloaded"（前端据此 toast 提示模型已卸载）。
/// `reason` 为机器可读的卸载原因：
/// - "manual"：用户点「清空模型后台」/ 切换翻译引擎主动卸载
/// - "swap"：llama-helper sidecar 换载（新模型顶替旧模型）
/// - "idle"：sidecar 闲置超时自动退出
pub(crate) fn emit_model_unloaded(model: &str, reason: &str) {
    emit_model_loading(model, "unloaded", None, Some(reason.to_string()));
}

struct HelperProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    /// Rolling tail of the helper's stderr (drained on a background thread),
    /// appended to error messages for post-mortem context.
    stderr_tail: Arc<Mutex<String>>,
    /// stderr 抽干线程是否已结束。进程刚退出时管道里可能还有没搬进 tail 的日志，
    /// 取快照前最多等一小段时间，避免「崩溃原因恰好丢在最后几行」的竞态
    /// （2026-10-17 用户本地总结崩溃排查：9 次失败只留下启动横幅）。
    stderr_done: Arc<AtomicBool>,
}

impl HelperProcess {
    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn stderr_tail(&self) -> String {
        // 只在错误路径调用：等 stderr 抽干线程读完管道（最多 250ms）。
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
        while !self.stderr_done.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        self.stderr_tail
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    /// 子进程退出状态（供错误文案与日志）：同时给出十进制与十六进制 ——
    /// Windows 异常终止（如 0xC0000005 访问冲突、0xC000001D 非法指令）一眼可辨。
    fn exit_status_desc(&mut self) -> String {
        // 2026-10-17：stdout EOF 与进程真正退出之间可能有毫秒级延迟，旧实现立即
        // try_wait 常拿到 "still-running"，把「空闲超时/崩溃退出」显示成一个看不懂的
        // 状态。这里最多等 1.5s 再判定（正常退出几乎立即返回）。
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    return match status.code() {
                        Some(code) => format!("exit={} (0x{:08X})", code, code as u32),
                        None => format!("exit={:?}", status),
                    };
                }
                Ok(None) => {
                    if std::time::Instant::now() >= deadline {
                        return "exit=still-running".to_string();
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(e) => return format!("exit=unknown({})", e),
            }
        }
    }
}

impl Drop for HelperProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

// ── Path resolution ───────────────────────────────────────────────────────────

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
const TARGET_TRIPLE: &str = "x86_64-pc-windows-msvc";
#[cfg(all(target_os = "windows", target_arch = "aarch64"))]
const TARGET_TRIPLE: &str = "aarch64-pc-windows-msvc";
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const TARGET_TRIPLE: &str = "aarch64-apple-darwin";
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
const TARGET_TRIPLE: &str = "x86_64-apple-darwin";
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const TARGET_TRIPLE: &str = "x86_64-unknown-linux-gnu";
#[cfg(not(any(
    all(target_os = "windows", target_arch = "x86_64"),
    all(target_os = "windows", target_arch = "aarch64"),
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "macos", target_arch = "x86_64"),
    all(target_os = "linux", target_arch = "x86_64")
)))]
const TARGET_TRIPLE: &str = "unknown";

#[cfg(windows)]
const EXE_SUFFIX: &str = ".exe";
#[cfg(not(windows))]
const EXE_SUFFIX: &str = "";

/// Resolve the llama-helper executable, in order:
/// 1. Bundled layouts: `<exe_dir>/llama-helper-<triple>.exe`,
///    `<exe_dir>/binaries/llama-helper-<triple>.exe`, and
///    `<exe_dir>/llama-helper.exe` (Tauri externalBin strips the triple).
/// 2. Dev: `<manifest_dir>/binaries/llama-helper-x86_64-pc-windows-msvc.exe`.
/// 3. Dev: workspace `target/{debug,release}/llama-helper.exe` (the app exe
///    lives in the same profile dir under the workspace `target/`).
pub(crate) fn resolve_helper_exe() -> Option<PathBuf> {
    let sidecar_name = format!("llama-helper-{}{}", TARGET_TRIPLE, EXE_SUFFIX);
    let plain_name = format!("llama-helper{}", EXE_SUFFIX);
    let mut candidates: Vec<PathBuf> = Vec::new();

    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            // 1. Bundled layouts. Tauri externalBin strips the target triple
            //    when bundling, so the sidecar lands next to the app exe as
            //    plain `llama-helper.exe`.
            candidates.push(exe_dir.join(&sidecar_name));
            candidates.push(exe_dir.join("binaries").join(&sidecar_name));
            candidates.push(exe_dir.join(&plain_name));
        }
    }

    // 2. Dev: prebuilt sidecar checked into / copied to src-tauri/binaries/.
    candidates.push(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("binaries")
            .join(format!("llama-helper-{}{}", TARGET_TRIPLE, EXE_SUFFIX)),
    );

    // 3. Dev: workspace target dir (exe is target/{profile}/voxminutes.exe).
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            if let Some(target_dir) = exe_dir
                .parent()
                .filter(|p| p.file_name() == Some(std::ffi::OsStr::new("target")))
            {
                candidates.push(exe_dir.join(&plain_name));
                for profile in ["debug", "release"] {
                    candidates.push(target_dir.join(profile).join(&plain_name));
                }
            }
        }
    }

    candidates.into_iter().find(|p| p.is_file())
}

/// Find the downloaded GGUF for a model directory: the single `*.gguf` file
/// inside `<models>/<dir_name>/`.
pub(crate) fn find_gguf_model(dir_name: &str) -> Option<PathBuf> {
    let dir = crate::sherpa_onnx_engine::commands::resolved_models_dir().join(dir_name);
    let entries = std::fs::read_dir(&dir).ok()?;
    entries
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().map(|e| e == "gguf").unwrap_or(false))
}

// ── Sidecar process management ────────────────────────────────────────────────

fn spawn_helper(exe: &Path) -> Result<HelperProcess, String> {
    let mut cmd = Command::new(exe);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动本地推理引擎失败 ({}): {}", exe.display(), e))?;

    let stdin = child.stdin.take().ok_or("无法打开本地推理引擎的 stdin")?;
    let stdout = child.stdout.take().ok_or("无法打开本地推理引擎的 stdout")?;
    let stderr = child.stderr.take();

    // Drain stderr on a background thread so a chatty helper can never
    // deadlock on a full pipe; keep a bounded tail for error messages.
    let stderr_tail: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let stderr_done = Arc::new(AtomicBool::new(false));
    if let Some(stderr) = stderr {
        let tail = stderr_tail.clone();
        let done = stderr_done.clone();
        std::thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                // 关键引擎事件转写进应用日志（2026-10-18）：只保留少量标记行，
                // 避免 llama.cpp 的几百行加载日志淹没用户日志。这样下次总结
                // 失败时能直接看到 helper 版本、模型加载完成、token 数和上下文裁剪。
                let key_event = line.contains("llama-helper starting")
                    || line.contains("Model loaded successfully")
                    || line.contains("Tokenized prompt")
                    || line.contains("输出预算受限")
                    || line.to_ascii_lowercase().contains("error");
                if key_event {
                    log::info!("🦙 helper: {}", line);
                }
                if let Ok(mut buf) = tail.lock() {
                    const MAX_TAIL: usize = 4000;
                    buf.push_str(&line);
                    buf.push('\n');
                    while buf.len() > MAX_TAIL {
                        let mut idx = buf.len() - MAX_TAIL;
                        while !buf.is_char_boundary(idx) {
                            idx += 1;
                        }
                        buf.drain(..idx);
                    }
                }
            }
            done.store(true, Ordering::SeqCst);
        });
    } else {
        stderr_done.store(true, Ordering::SeqCst);
    }
    log::info!(
        "🦙 llama-helper 已启动 pid={} exe={}",
        child.id(),
        exe.display()
    );

    Ok(HelperProcess {
        child,
        stdin,
        stdout: BufReader::new(stdout),
        stderr_tail,
        stderr_done,
    })
}

pub(crate) fn kill_helper() {
    let killed = if let Ok(mut guard) = HELPER.lock() {
        // Dropping the process kills the child (see Drop impl).
        guard.take().is_some()
    } else {
        false
    };
    if killed {
        if let Ok(mut last) = LAST_HELPER_MODEL.lock() {
            if let Some(model) = last.take() {
                emit_model_unloaded(&model, "manual");
            }
        }
    }
}

/// 后台监视 sidecar 进程：sidecar 闲置超时（LLAMA_IDLE_TIMEOUT，默认 180s）会
/// 自行退出释放模型，此时向前端发 model-loading unloaded 事件（reason="idle"）。
/// 槽位被清空（kill_helper / 生成错误重置）时静默退出——那两条路径各自已发事件。
fn spawn_exit_watcher() {
    std::thread::spawn(|| loop {
        std::thread::sleep(std::time::Duration::from_secs(2));
        let mut guard = match HELPER.try_lock() {
            Ok(g) => g,
            // 生成请求持有锁期间跳过本轮；锁被污染则放弃监视。
            Err(std::sync::TryLockError::WouldBlock) => continue,
            Err(std::sync::TryLockError::Poisoned(_)) => break,
        };
        let Some(helper) = guard.as_mut() else {
            break; // 被 kill_helper 主动清理，事件已发
        };
        if helper.is_alive() {
            continue;
        }
        // sidecar 自行退出（闲置超时 / 崩溃）：回收并通知前端
        let status = helper.exit_status_desc();
        let _ = guard.take();
        if let Ok(mut last) = LAST_HELPER_MODEL.lock() {
            if let Some(model) = last.take() {
                log::info!(
                    "llama-helper 已退出 status={}，模型 {} 随进程卸载",
                    status,
                    model
                );
                emit_model_unloaded(&model, "idle");
            } else {
                log::info!("llama-helper 已退出 status={}（无驻留模型）", status);
            }
        }
        break;
    });
}

/// Best-effort sidecar shutdown on app exit (called from lib.rs RunEvent::Exit).
/// Uses try_lock so a mid-generation helper cannot stall application shutdown;
/// a busy helper keeps running but exits on its own idle timeout.
pub fn shutdown_helper() {
    if let Ok(mut guard) = HELPER.try_lock() {
        if let Some(mut helper) = guard.take() {
            let _ = writeln!(helper.stdin, "{}", r#"{"type":"shutdown"}"#);
            let _ = helper.stdin.flush();
            let _ = helper.child.kill();
        }
    }
}

fn parse_helper_response(line: &str) -> Result<HelperLine, String> {
    let json: serde_json::Value = serde_json::from_str(line.trim())
        .map_err(|e| format!("本地推理引擎返回了无效数据: {}", e))?;
    match json.get("type").and_then(|t| t.as_str()) {
        Some("token") => Ok(HelperLine::Token(
            json.get("text")
                .and_then(|t| t.as_str())
                .unwrap_or_default()
                .to_string(),
        )),
        Some("response") => {
            if let Some(err) = json.get("error").and_then(|e| e.as_str()) {
                if !err.is_empty() {
                    return Ok(HelperLine::Done(Err(format!("本地推理生成失败: {}", err))));
                }
            }
            Ok(HelperLine::Done(Ok(json
                .get("text")
                .and_then(|t| t.as_str())
                .unwrap_or_default()
                .to_string())))
        }
        Some("error") => Ok(HelperLine::Done(Err(format!(
            "本地推理引擎错误: {}",
            json.get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("未知错误")
        )))),
        // Model load progress line (may precede any response for a request);
        // forwarded to the frontend as a `model-loading` event.
        Some("model-loading") => {
            let model_path = json
                .get("model_path")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let model = Path::new(model_path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(model_path)
                .to_string();
            Ok(HelperLine::ModelLoading {
                model,
                phase: json
                    .get("phase")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                elapsed_ms: json.get("elapsed_ms").and_then(|v| v.as_u64()),
                message: json
                    .get("message")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
            })
        }
        other => Err(format!("本地推理引擎返回了未知消息: {:?}", other)),
    }
}

/// One parsed stdout line from the helper: an incremental token (streaming
/// requests only), a model load progress notification, or the terminal
/// response/error for the request.
enum HelperLine {
    Token(String),
    ModelLoading {
        model: String,
        phase: String,
        elapsed_ms: Option<u64>,
        message: Option<String>,
    },
    Done(Result<String, String>),
}

/// One generation request to the sidecar (model + prompt + full sampling
/// parameters). Penalties are optional and omitted from the request when
/// `None`, keeping backward compatibility with older helper binaries.
/// `stream` asks the helper to emit `{"type":"token"}` lines as it generates.
pub(crate) struct GenerateParams {
    pub model_path: String,
    pub prompt: String,
    pub max_tokens: u32,
    pub context_size: u32,
    pub temperature: f32,
    pub top_k: i32,
    pub top_p: f32,
    pub repeat_penalty: Option<f32>,
    pub frequency_penalty: Option<f32>,
    pub stop_tokens: Vec<String>,
    pub stream: bool,
}

/// Blocking request/response exchange with the sidecar. Runs on
/// `spawn_blocking`; holds the HELPER lock for the whole exchange so
/// concurrent generations are serialized through the single child process.
/// When `params.stream` is set, each `{"type":"token"}` line is forwarded to
/// `on_token` as it arrives; the final response text is returned either way.
pub(crate) fn blocking_generate(
    helper_exe: &Path,
    params: GenerateParams,
    on_token: Option<&mut dyn FnMut(&str)>,
) -> Result<String, String> {
    let mut guard = HELPER
        .lock()
        .map_err(|e| format!("本地推理引擎状态锁失败: {}", e))?;

    let alive = guard.as_mut().map(|h| h.is_alive()).unwrap_or(false);
    if !alive {
        *guard = Some(spawn_helper(helper_exe)?);
        spawn_exit_watcher();
    }

    let result = {
        let helper = guard.as_mut().expect("helper just spawned");
        let mut request = serde_json::json!({
            "type": "generate",
            "prompt": params.prompt,
            "max_tokens": params.max_tokens,
            "context_size": params.context_size,
            "model_path": params.model_path,
            "temperature": params.temperature,
            "top_k": params.top_k,
            "top_p": params.top_p,
            "stop_tokens": params.stop_tokens,
        });
        if let Some(p) = params.repeat_penalty {
            request["repeat_penalty"] = serde_json::json!(p);
        }
        if let Some(p) = params.frequency_penalty {
            request["frequency_penalty"] = serde_json::json!(p);
        }
        if params.stream {
            request["stream"] = serde_json::json!(true);
        }

        let exchange = |helper: &mut HelperProcess,
                        on_token: Option<&mut dyn FnMut(&str)>|
         -> Result<String, String> {
            writeln!(helper.stdin, "{}", request)
                .and_then(|_| helper.stdin.flush())
                .map_err(|e| format!("写入本地推理引擎失败: {}", e))?;
            let mut on_token = on_token;
            let mut line = String::new();
            // 跟踪未配对的 model-loading start：helper 加载失败时不会发 done/error
            // 行（错误走 response error 通道），由这里补发 error 关闭前端的加载提示。
            let mut pending_load: Option<String> = None;
            loop {
                line.clear();
                let n = helper
                    .stdout
                    .read_line(&mut line)
                    .map_err(|e| format!("读取本地推理引擎输出失败: {}", e))?;
                if n == 0 {
                    let status = helper.exit_status_desc();
                    let tail = helper.stderr_tail();
                    log::warn!(
                        "🦙 llama-helper 生成中退出 status={} stderr_tail={}",
                        status,
                        tail.trim().replace('\n', " | ")
                    );
                    return Err(format!("本地推理引擎意外退出（{}）。{}", status, tail));
                }
                match parse_helper_response(&line)? {
                    HelperLine::Token(text) => {
                        if let Some(cb) = on_token.as_deref_mut() {
                            cb(&text);
                        }
                    }
                    HelperLine::ModelLoading {
                        model,
                        phase,
                        elapsed_ms,
                        message,
                    } => {
                        if phase == "start" {
                            pending_load = Some(model.clone());
                            // sidecar 内部换载：新模型开始加载意味着旧模型刚被卸载
                            if let Ok(mut last) = LAST_HELPER_MODEL.lock() {
                                if let Some(prev) = last.as_ref() {
                                    if *prev != model {
                                        emit_model_unloaded(prev, "swap");
                                        *last = None; // 等 done 再写入新模型
                                    }
                                }
                            }
                        } else {
                            pending_load = None;
                            if phase == "done" {
                                if let Ok(mut last) = LAST_HELPER_MODEL.lock() {
                                    *last = Some(model.clone());
                                }
                            }
                        }
                        emit_model_loading(&model, &phase, elapsed_ms, message);
                    }
                    HelperLine::Done(result) => {
                        if result.is_err() {
                            if let Some(model) = pending_load.take() {
                                emit_model_loading(&model, "error", None, None);
                            }
                        }
                        return result;
                    }
                }
            }
        };
        exchange(helper, on_token)
    };

    if result.is_err() {
        // The process is likely wedged; drop it so the next call respawns.
        *guard = None;
        // 进程已丢弃，驻留模型随之卸载（错误本身已提示用户，这里只清状态）
        if let Ok(mut last) = LAST_HELPER_MODEL.lock() {
            last.take();
        }
    }
    result
}
