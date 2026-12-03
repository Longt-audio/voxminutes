//! Local meeting-summary generation via the `llama-helper` sidecar: a
//! stdin/stdout JSON-lines subprocess over llama-cpp-2 (no token streaming —
//! one `{"type":"response", text, error}` line per completed generation).
//!
//! The sidecar process itself is managed by the shared `llama_sidecar`
//! module (single long-lived child, respawned lazily when it died).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::{AppHandle, Runtime};

use super::client::{emit_error, emit_event, CANCEL};
use crate::llama_sidecar::{self, GenerateParams};

/// Pick the summary model directory for a request. An explicit `model_id`
/// must be one of `SUMMARY_MODEL_IDS`; without one, fall back to the first
/// installed model in priority order.
fn resolve_model_dir(model_id: Option<&str>) -> Result<&'static str, String> {
    match model_id {
        Some(id) => {
            if !crate::model_download::SUMMARY_MODEL_IDS.contains(&id) {
                return Err(format!("未知的本地总结模型: {}", id));
            }
            crate::model_download::summary_model_dir_name(id)
                .ok_or_else(|| format!("未知的本地总结模型: {}", id))
        }
        None => crate::model_download::SUMMARY_MODEL_IDS
            .iter()
            .find(|id| crate::model_download::summary_model_installed(id))
            .and_then(|id| crate::model_download::summary_model_dir_name(id))
            .ok_or_else(|| "本地总结模型未下载，请先在设置页下载".to_string()),
    }
}

/// 按模型目录名判断模型家族，用于选择聊天模板。
/// 注册表目录名约定：qwen2.5-3b-instruct / qwen3-4b-instruct-2507 / gemma-3-4b-it。
fn model_family(dir_name: &str) -> &'static str {
    if dir_name.contains("gemma") {
        "gemma"
    } else {
        // qwen 及未知家族默认走 ChatML（<|im_start|>）模板
        "qwen"
    }
}

/// 裸 prompt（模板 + 转写拼接）包装为模型对应的聊天模板，并给出停止 token。
/// 实测：不包装时 Qwen 系列会在总结完成后继续复读自身输出直到 max_tokens。
fn wrap_chat_prompt(dir_name: &str, prompt: &str) -> (String, Vec<String>) {
    match model_family(dir_name) {
        "gemma" => (
            format!("<start_of_turn>user\n{prompt}<end_of_turn>\n<start_of_turn>model\n"),
            vec!["<end_of_turn>".to_string()],
        ),
        _ => (
            format!(
                "<|im_start|>system\nYou are a helpful assistant.<|im_end|>\n<|im_start|>user\n{prompt}<|im_end|>\n<|im_start|>assistant\n"
            ),
            vec!["<|im_end|>".to_string()],
        ),
    }
}

async fn run_local_generation<R: Runtime>(
    app: &AppHandle<R>,
    request_id: &str,
    prompt: &str,
    max_tokens: Option<u32>,
    model_id: Option<&str>,
    cancel: &AtomicBool,
) {
    let started = std::time::Instant::now();
    let dir_name = match resolve_model_dir(model_id) {
        Ok(d) => d,
        Err(msg) => {
            log::warn!("⚠️ 本地总结失败 request_id={}: {}", request_id, msg);
            emit_error(app, request_id, msg, "local_model_missing");
            return;
        }
    };
    log::info!("📝 本地总结生成 request_id={} 模型目录={}", request_id, dir_name);
    let model_path = match llama_sidecar::find_gguf_model(dir_name) {
        Some(p) => p,
        None => {
            log::warn!(
                "⚠️ 本地总结失败 request_id={}: 模型文件未找到（{}）",
                request_id,
                dir_name
            );
            emit_error(
                app,
                request_id,
                "本地总结模型未下载，请先在设置页下载".to_string(),
                "local_model_missing",
            );
            return;
        }
    };
    let helper_exe = match llama_sidecar::resolve_helper_exe() {
        Some(p) => p,
        None => {
            log::warn!(
                "⚠️ 本地总结失败 request_id={}: llama-helper 未找到",
                request_id
            );
            emit_error(
                app,
                request_id,
                "本地总结引擎（llama-helper）未找到，请重新安装应用".to_string(),
                "local_engine_missing",
            );
            return;
        }
    };
    // 诊断（2026-10-18）：记录模型/引擎文件大小，便于识别下载不完整或装到旧引擎。
    if let Ok(meta) = std::fs::metadata(&model_path) {
        log::info!(
            "📝 本地总结模型文件: {}（{:.1} MB）",
            model_path.display(),
            meta.len() as f64 / 1048576.0
        );
    }
    if let Ok(meta) = std::fs::metadata(&helper_exe) {
        log::info!(
            "🦙 llama-helper 可执行文件: {}（{} 字节）",
            helper_exe.display(),
            meta.len()
        );
    }
    if cancel.load(Ordering::SeqCst) {
        log::info!("⏹️ 本地总结在生成前已取消 request_id={}", request_id);
        emit_event(app, request_id, "done", String::new());
        return;
    }

    let (wrapped_prompt, stop_tokens) = wrap_chat_prompt(dir_name, prompt);
    let params = GenerateParams {
        model_path: model_path.to_string_lossy().to_string(),
        prompt: wrapped_prompt,
        max_tokens: max_tokens.unwrap_or(2048),
        context_size: 8192,
        temperature: 0.3,
        top_k: 40,
        top_p: 0.9,
        repeat_penalty: None,
        frequency_penalty: None,
        stop_tokens,
        // 2026-10-18：本地总结改为流式输出。以前非流式，用户要等模型加载 +
        // 预填充 + 全部生成完才看到第一个字（实测 51s），体感像卡死。
        // helper 支持 stream，逐 token 发 summary-stream 的 token 事件；
        // 最终 done 仍带全文，前端只用它收尾/保存。
        stream: true,
    };
    let app_for_tokens = app.clone();
    let request_id_for_tokens = request_id.to_string();
    let handle = tokio::task::spawn_blocking(move || {
        let mut streamed_any = false;
        let mut first_token = true;
        let result = llama_sidecar::blocking_generate(
            &helper_exe,
            params,
            Some(&mut |text: &str| {
                if first_token {
                    first_token = false;
                    log::info!(
                        "⏱️ 本地总结收到首个 token request_id={} 距开始 {:.1}s",
                        request_id_for_tokens,
                        started.elapsed().as_secs_f64()
                    );
                }
                streamed_any = true;
                emit_event(
                    &app_for_tokens,
                    &request_id_for_tokens,
                    "token",
                    text.to_string(),
                );
            }),
        );
        // 兼容极旧 helper（不支持 stream）：没有 token 时至少把全文补发一次。
        if let Ok(ref text) = result {
            if !streamed_any && !text.trim().is_empty() {
                emit_event(&app_for_tokens, &request_id_for_tokens, "token", text.clone());
            }
        }
        result
    });

    // Poll for completion or cancellation. Streaming tokens arrive while the
    // blocking read runs; cancellation cannot interrupt it — kill the child
    // instead (it respawns next time).
    let mut cancelled = false;
    // 安全兜底 + 进度留痕（2026-10-18）：每 15s 落一条进度日志，超过 20 分钟
    // 强制终止，避免用户以为卡死或引擎真的挂死时无限等待。
    const LOCAL_SUMMARY_TIMEOUT_SECS: u64 = 20 * 60;
    let mut last_progress = std::time::Instant::now();
    let result = loop {
        if cancel.load(Ordering::SeqCst) {
            llama_sidecar::kill_helper();
            cancelled = true;
            break Ok(String::new());
        }
        if handle.is_finished() {
            break match handle.await {
                Ok(r) => r,
                Err(e) => Err(format!("本地总结任务失败: {}", e)),
            };
        }
        if started.elapsed().as_secs() >= LOCAL_SUMMARY_TIMEOUT_SECS {
            log::warn!(
                "⏱️ 本地总结超过 {}s 仍未完成，终止引擎 request_id={}",
                LOCAL_SUMMARY_TIMEOUT_SECS,
                request_id
            );
            llama_sidecar::kill_helper();
            break Err(format!(
                "本地总结超时（超过 {} 分钟）。长会议或低配 CPU 建议改用云端总结。",
                LOCAL_SUMMARY_TIMEOUT_SECS / 60
            ));
        }
        if last_progress.elapsed().as_secs() >= 15 {
            last_progress = std::time::Instant::now();
            log::info!(
                "⏳ 本地总结仍在生成 request_id={} 已 {:.0}s",
                request_id,
                started.elapsed().as_secs_f64()
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };

    if cancelled {
        // 流式模式下取消前可能已经显示了一部分正文；done 只做收尾，
        // 前端会保存已收到的部分（与远程总结取消时的行为一致）。
        log::info!(
            "⏹️ 本地总结已取消 request_id={}（llama-helper 子进程已终止）耗时 {:.1}s",
            request_id,
            started.elapsed().as_secs_f64()
        );
        emit_event(app, request_id, "done", String::new());
        return;
    }
    match result {
        Ok(text) => {
            log::info!(
                "✅ 本地总结完成 request_id={} 正文 {} 字 耗时 {:.1}s 空正文={}",
                request_id,
                text.chars().count(),
                started.elapsed().as_secs_f64(),
                text.trim().is_empty()
            );
            // token 已在生成过程中发出；这里只发终态，避免重复追加全文。
            emit_event(app, request_id, "done", text);
        }
        Err(e) => {
            log::warn!(
                "⚠️ 本地总结失败 request_id={} 耗时 {:.1}s: {}",
                request_id,
                started.elapsed().as_secs_f64(),
                e
            );
            emit_error(app, request_id, e, "local_engine_failed");
        }
    }
}

/// Start a local (llama-helper) summary generation in the background;
/// returns immediately. Progress is reported via `summary-stream` events
/// keyed by `request_id`, same as `summary_generate`. `model_id` selects one
/// of `model_download::SUMMARY_MODEL_IDS`; `None` picks the first installed.
#[tauri::command]
pub async fn summary_local_generate<R: Runtime>(
    app: AppHandle<R>,
    request_id: String,
    prompt: String,
    max_tokens: Option<u32>,
    model_id: Option<String>,
) -> Result<(), String> {
    // 入口日志只记模型选择与 prompt 长度，不打 prompt 正文
    log::info!(
        "📝 本地总结开始 request_id={} 模型={} prompt {} 字",
        request_id,
        model_id.as_deref().unwrap_or("自动选择"),
        prompt.chars().count()
    );
    let flag = Arc::new(AtomicBool::new(false));
    {
        let mut map = CANCEL.lock().map_err(|e| e.to_string())?;
        map.insert(request_id.clone(), flag.clone());
    }
    tauri::async_runtime::spawn(async move {
        run_local_generation(
            &app,
            &request_id,
            &prompt,
            max_tokens,
            model_id.as_deref(),
            &flag,
        )
        .await;
        if let Ok(mut map) = CANCEL.lock() {
            map.remove(&request_id);
        }
    });
    Ok(())
}
