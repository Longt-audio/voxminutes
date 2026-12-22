//! 诊断日志收集（2026-09-25）
//!
//! 解决什么：用户报障时我们拿不到他们机器上的 `logs/app_*.log`（软件已发布，
//! 不可能让每个用户去找目录、发文件），而他们口述的现象往往缺关键信息
//! （WebSocket 关闭码、重连次数、看门狗判定、上游返回的错误码）。
//!
//! 做法：用户勾选「附加诊断日志」时，取**最近日志文件的尾部**（报障要看的是
//! 最后发生了什么，不是启动信息），做脱敏后随反馈一起上传到网关。
//!
//! 三条设计约束：
//!   ① **脱敏**：授权码、API key、Bearer token、系统用户名一律抹掉；
//!   ② **有界**：按文件数模式每文件 ≤320KB，按时间窗（最近一天）模式每文件 ≤320KB
//!      （文件多，总量要收住），不因为用户日志写了几个月就传一个 G；
//!   ③ **不失败**：日志收集失败绝不能挡住反馈提交（返回说明文本，调用方照发文字）。

use std::fs;
use std::path::{Path, PathBuf};

/// 按文件数模式：每个文件最多取尾部多少字节
const MAX_TAIL_BYTES: usize = 320 * 1024;
/// 按时间窗模式（最近一天）：单文件上限与尾部模式一致（2026-10-18 用户反馈 160KB 太少）
const MAX_TAIL_BYTES_TIME_WINDOW: usize = 320 * 1024;
/// 按「录音期间」抽取（2026-10-16，C3）：单文件上限放宽到 512KB，
/// 并给总输出设 1.5MB 预算（网关侧反馈上限 2MB，留出正文余量）。
/// 10-13 事故包的缺失形态正是「40 分钟录音的前 32.4 分钟整段被裁」。
const MAX_TAIL_BYTES_TIME_RANGE: usize = 512 * 1024;
const MAX_TOTAL_TIME_RANGE: usize = 1_500_000;
/// 按文件数/时间窗的总预算（2026-10-18）：网关 diag_log 上限约 2MB 字符，
/// 超限时服务端会保留**末尾**、丢掉开头 —— 启动/总结失败段反而没了。
/// 客户端主动在 1.5MB 收口，保证上传的是「最近的、完整的」那一段。
const MAX_TOTAL_WINDOW: usize = 1_500_000;
/// 默认回溯几个日志文件（跨重启的上下文：上一个文件尾部 + 当前文件）
const DEFAULT_MAX_FILES: usize = 2;
/// 按时间窗模式下的文件数硬上限（日志目录最多保留 30 个文件，见 main.rs cleanup_old_logs）
const MAX_FILES_TIME_WINDOW: usize = 20;

/// 用户选择的附加范围（反馈表单下拉框）。按文件数（最近 N 次运行）、
/// 按时间窗（最近 N 小时）或按具体时间段（最近一次录音起止，2026-10-16 新增）。
#[derive(Debug, Clone, Copy)]
pub enum DiagRange {
    /// 最近 N 个日志文件（≈ 最近 N 次运行）；每文件 ≤320KB
    LastFiles(usize),
    /// 最近 N 小时内修改过的日志文件；每文件 ≤320KB，总数 ≤20
    LastHours(u32),
    /// 指定时间区间（毫秒时间戳，含边界）；按行抽取、跨行续行跟随，
    /// 单文件 ≤512KB、总量 ≤1.5MB（C3：录音类反馈默认带「本次录音期间」）
    TimeRange { since_ms: i64, until_ms: i64 },
}

impl DiagRange {
    /// 头部「范围」行的中文描述（网关后台同学直接读这段判断上下文跨度）
    fn describe(&self) -> String {
        match self {
            DiagRange::LastFiles(n) => format!("最近 {} 次运行（按文件数，每文件 ≤320KB）", n),
            DiagRange::LastHours(h) => format!("最近 {} 小时（按时间窗，每文件 ≤320KB）", h),
            DiagRange::TimeRange { since_ms, until_ms } => format!(
                "录音期间 {} ~ {}（按行抽取，每文件 ≤512KB）",
                fmt_local(*since_ms),
                fmt_local(*until_ms)
            ),
        }
    }
}

/// 毫秒时间戳 → 本地时间文字（仅用于头部描述）。
fn fmt_local(ms: i64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|d| d.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| ms.to_string())
}

/// 收集诊断日志文本。永不返回 Err —— 拿不到日志时返回一段说明，反馈照常能发。
///
/// 范围三选一（优先级：时间区间 > 最近 N 小时 > 最近 N 个文件）：
/// * `since_ms` / `until_ms`（2026-10-16，C3）：按具体时间段抽取（通常 = 最近一次录音
///   的起止），按行过滤、跨行续行跟随 —— 长录音的**完整**日志不再被尾部模式裁掉；
/// * `since_hours`：最近 N 小时内修改过的文件；
/// * `max_files`：最近 N 个日志文件（默认 2，保持 2026-09-25 以来的旧行为）。
pub fn collect_diag_log(
    max_files: Option<usize>,
    since_hours: Option<u32>,
    since_ms: Option<i64>,
    until_ms: Option<i64>,
) -> String {
    let range = match (since_ms, until_ms) {
        (Some(since), until) => DiagRange::TimeRange {
            since_ms: since,
            until_ms: until.unwrap_or_else(|| chrono::Local::now().timestamp_millis()),
        },
        _ => match since_hours {
            Some(h) => DiagRange::LastHours(h),
            None => DiagRange::LastFiles(
                max_files
                    .unwrap_or(DEFAULT_MAX_FILES)
                    .clamp(1, MAX_FILES_TIME_WINDOW),
            ),
        },
    };
    let files = recent_log_files(range);
    if files.is_empty() {
        return format!(
            "[diag] 未找到客户端日志文件（范围：{}；APP_LOG_FILE={:?}）\n",
            range.describe(),
            std::env::var("APP_LOG_FILE").ok().map(|p| redact(&p))
        );
    }

    collect_diag_from_files(&files, range)
}

/// 把已选定的文件按范围收集为诊断文本。与 `collect_diag_log` 完全同一路径（包括
/// 时间窗/尾部两种抽取），单独抽出以便测试不依赖环境变量或真实用户日志目录。
/// 每个文件的正文都会经过 `redact()`（内容 + 凭据）后才拼入结果。
fn collect_diag_from_files(files: &[PathBuf], range: DiagRange) -> String {
    let per_file_cap = match range {
        DiagRange::LastFiles(_) => MAX_TAIL_BYTES,
        DiagRange::LastHours(_) => MAX_TAIL_BYTES_TIME_WINDOW,
        DiagRange::TimeRange { .. } => MAX_TAIL_BYTES_TIME_RANGE,
    };

    let mut out = String::new();
    out.push_str(&format!(
        "==== VoxMinutes 诊断日志 ====\n版本: {}\n系统: {} {}\n时间: {}\n范围: {}\n文件数: {}\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
        range.describe(),
        files.len(),
    ));

    for (idx, path) in files.iter().enumerate() {
        // 总量预算：时间区间 1.5MB；按文件数/时间窗也收在 1.5MB，
        // 避免网关侧 2MB 上限截掉**开头**（2026-10-18）。
        let total_cap = if matches!(range, DiagRange::TimeRange { .. }) {
            MAX_TOTAL_TIME_RANGE
        } else {
            MAX_TOTAL_WINDOW
        };
        if out.len() >= total_cap {
            out.push_str(&format!(
                "\n---- 已达诊断日志总量上限（{} 字节），其余文件未附加 ----\n",
                total_cap
            ));
            break;
        }
        match range {
            DiagRange::TimeRange { since_ms, until_ms } => {
                match extract_time_range(path, since_ms, until_ms, per_file_cap) {
                    Some((text, truncated)) => {
                        out.push_str(&format!(
                            "\n---- [{}] {} （录音期间 {} 字节{}）----\n",
                            idx + 1,
                            redacted_display_path(path),
                            text.len(),
                            if truncated { "，达上限已截断" } else { "" }
                        ));
                        if text.is_empty() {
                            out.push_str("（该文件在录音期间没有日志行）\n");
                        } else {
                            out.push_str(&sanitize_diag_text(&text));
                            if !out.ends_with('\n') {
                                out.push('\n');
                            }
                        }
                    }
                    None => out.push_str(&format!(
                        "\n---- [{}] {} 读取失败 ----\n",
                        idx + 1,
                        redacted_display_path(path)
                    )),
                }
            }
            _ => {
                let tail = read_tail(path, per_file_cap);
                match tail {
                    Some(text) => {
                        out.push_str(&format!(
                            "\n---- [{}] {} （尾部 {} 字节）----\n",
                            idx + 1,
                            redacted_display_path(path),
                            text.len()
                        ));
                        out.push_str(&sanitize_diag_text(&text));
                        if !out.ends_with('\n') {
                            out.push('\n');
                        }
                    }
                    None => out.push_str(&format!(
                        "\n---- [{}] {} 读取失败 ----\n",
                        idx + 1,
                        redacted_display_path(path)
                    )),
                }
            }
        }
    }
    out
}

/// 从日志行首解析本地时间戳（`[YYYY-MM-DD HH:MM:SS.mmm]`）；失败返回 None。
fn parse_line_ts(line: &str) -> Option<i64> {
    use chrono::TimeZone;
    let b = line.as_bytes();
    if b.len() < 25 || b[0] != b'[' || b[24] != b']' {
        return None;
    }
    let s = std::str::from_utf8(&b[1..24]).ok()?;
    let naive = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.3f").ok()?;
    chrono::Local
        .from_local_datetime(&naive)
        .single()
        .map(|dt| dt.timestamp_millis())
}

/// 按时间戳区间抽取日志行（2026-10-16，C3）。
/// 跨行续行（无时间戳的行，如 System info 的 JSON 块）跟随上一行的取舍。
/// 返回 (文本, 是否因单文件上限截断)；文件打不开返回 None。
fn extract_time_range(
    path: &Path,
    since_ms: i64,
    until_ms: i64,
    cap: usize,
) -> Option<(String, bool)> {
    use std::io::BufRead;
    let file = fs::File::open(path).ok()?;
    let reader = std::io::BufReader::new(file);
    let mut out = String::new();
    let mut last_ts: Option<i64> = None;
    let mut truncated = false;
    for line in reader.lines().map_while(Result::ok) {
        if let Some(ts) = parse_line_ts(&line) {
            last_ts = Some(ts);
        }
        let in_window = last_ts
            .map(|t| t >= since_ms && t <= until_ms)
            .unwrap_or(false);
        if !in_window {
            continue;
        }
        if out.len() + line.len() + 1 > cap {
            truncated = true;
            break;
        }
        out.push_str(&line);
        out.push('\n');
    }
    Some((out, truncated))
}

/// 用户在反馈表单里手动挑选的日志文件（「附加日志文件…」按钮，对话框默认定位到 log_dir()）。
/// 与自动收集同一套脱敏与单文件上限，头部标明「用户手动附加」，便于网关侧区分来源。
/// 同样永不 panic/失败外传：读不了的文件记一行「读取失败」就跳过。
pub fn collect_manual_logs(paths: &[PathBuf]) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "==== 用户手动附加的日志文件 ====\n时间: {}\n文件数: {}\n",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
        paths.len(),
    ));
    for (idx, path) in paths.iter().enumerate() {
        match read_tail(path, MAX_TAIL_BYTES) {
            Some(text) => {
                out.push_str(&format!(
                    "\n---- [手动 {}] {} （尾部 {} 字节）----\n",
                    idx + 1,
                    redacted_display_path(path),
                    text.len()
                ));
                out.push_str(&sanitize_diag_text(&text));
                if !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            None => out.push_str(&format!(
                "\n---- [手动 {}] {} 读取失败 ----\n",
                idx + 1,
                redacted_display_path(path)
            )),
        }
    }
    out
}

/// 最近的日志文件（新的在前）：优先 `APP_LOG_FILE`（main.rs 启动时写入的环境变量，
/// 指向正在写的那个文件），否则退回「可执行文件同级 / 当前目录」的 logs/。
/// `range` 决定取多少个：按文件数取最近 N 个；按时间窗取最近 N 小时内修改过的（上限 20 个）。
fn recent_log_files(range: DiagRange) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    if let Ok(p) = std::env::var("APP_LOG_FILE") {
        let path = PathBuf::from(p);
        if path.is_file() {
            out.push(path);
        }
    }

    let dir = log_dir();
    if let Some(dir) = dir {
        if let Ok(entries) = fs::read_dir(&dir) {
            let cutoff = match range {
                DiagRange::LastHours(h) => Some(
                    std::time::SystemTime::now()
                        - std::time::Duration::from_secs(h as u64 * 3600),
                ),
                // 时间区间模式：只要「区间开始之后还被写过」的文件——它的后半段
                // 可能包含窗口内的行；具体按行过滤见 extract_time_range。
                DiagRange::TimeRange { since_ms, .. } => Some(
                    std::time::UNIX_EPOCH
                        + std::time::Duration::from_millis(since_ms.max(0) as u64),
                ),
                DiagRange::LastFiles(_) => None,
            };
            let mut logs: Vec<(std::time::SystemTime, PathBuf)> = entries
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.extension().map(|x| x == "log").unwrap_or(false))
                .filter_map(|p| {
                    let m = fs::metadata(&p).ok()?.modified().ok()?;
                    Some((m, p))
                })
                // 时间窗模式：只要窗口内修改过的文件
                .filter(|(m, _)| cutoff.map(|c| m >= &c).unwrap_or(true))
                .collect();
            // 新的在前
            logs.sort_by(|a, b| b.0.cmp(&a.0));
            for (_, p) in logs {
                if !out.contains(&p) {
                    out.push(p);
                }
            }
        }
    }

    let cap = match range {
        DiagRange::LastFiles(n) => n,
        DiagRange::LastHours(_) => MAX_FILES_TIME_WINDOW,
        DiagRange::TimeRange { .. } => MAX_FILES_TIME_WINDOW,
    };
    out.truncate(cap);
    out
}

/// 应用日志目录（反馈里「附加日志文件…」对话框的默认定位路径用，与 recent_log_files 同一套定位逻辑）。
/// macOS / Windows 都走 `APP_LOG_FILE` 的父目录（main.rs 启动时指向真实日志目录）；
/// dev 模式下退回可执行文件旁（target 附近）或当前目录的 logs/。
pub fn log_dir() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("APP_LOG_FILE") {
        if let Some(parent) = Path::new(&p).parent() {
            return Some(parent.to_path_buf());
        }
    }
    // 生产：日志放在可执行文件同级的 logs/（与 main.rs 的约定一致，用户能找到）
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let logs = dir.join("logs");
            if logs.is_dir() {
                return Some(logs);
            }
        }
    }
    let cwd_logs = PathBuf::from("logs");
    if cwd_logs.is_dir() {
        return Some(cwd_logs);
    }
    None
}

/// 读文件尾部；不足则整读。按 UTF-8 边界对齐，避免把多字节字符切一半。
fn read_tail(path: &Path, max_bytes: usize) -> Option<String> {
    let data = fs::read(path).ok()?;
    if data.len() <= max_bytes {
        return Some(String::from_utf8_lossy(&data).into_owned());
    }
    let mut start = data.len() - max_bytes;
    // 往后找到第一个 UTF-8 起始字节（0b10xxxxxx 是续字节，跳过）
    while start < data.len() && (data[start] & 0xC0) == 0x80 {
        start += 1;
    }
    Some(String::from_utf8_lossy(&data[start..]).into_owned())
}

// ── 正文 / 转写内容脱敏（2026-12-19）──────────────────────────────────
// 旧版日志里出现过的正文形态：worker 的 `transcribed: <全文>`、
// `... transcription complete for chunk N: '<全文>'`、远程 ASR 的
// `首: ... | 尾: ...`、翻译跳过时的原文前 30 字、TTS 文本前 20 字、
// 翻译/摘要的上游响应 body、pretty JSON 调试对象里的 text/content 等。
// 新版日志已不再写正文，但用户可能上传旧日志，且旧日志可能被截断、跨多行、
// 无时间戳。这里按「字段名 + 值」做保守的状态机脱敏，保留模型、耗时、长度、
// 状态等诊断元数据；宁可误抹，也不能留下会议正文。

/// 会承载人类文本的字段名（ASCII 大小写不敏感）。模型/耗时/长度/状态码等
/// 元数据字段不在表中。中文字段覆盖旧日志里的 `首`/`尾`/`原文`/`译文` 等。
const SENSITIVE_CONTENT_KEYS: &[&str] = &[
    "transcript", "transcript_text", "transcription", "transcribed",
    "text", "text_content", "content", "contents", "prompt", "prompts",
    "original", "original_text", "source_text", "target_text",
    "translated", "translated_text", "translation", "translations",
    "summary", "summaries", "summary_text", "result", "result_text",
    "query", "search_query", "keyword", "keywords",
    "message", "messages", "detail", "details", "body", "payload",
    "warnings", "warning", "error_message", "error_detail", "error_details",
    "input", "input_text", "output", "output_text", "completion", "answer",
    "instruction", "instructions", "raw_text", "recognized_text", "tts_text",
    "首", "尾", "首部", "尾部", "原文", "译文", "转写", "转写文本", "正文",
    "文本", "内容", "摘要", "总结", "翻译", "提示词", "查询", "消息", "告警",
];

fn is_sensitive_content_key(key: &str) -> bool {
    SENSITIVE_CONTENT_KEYS.iter().any(|candidate| {
        if candidate.is_ascii() {
            key.eq_ignore_ascii_case(candidate)
        } else {
            key == *candidate
        }
    })
}

fn starts_with_ascii_ci(haystack: &str, prefix: &str) -> bool {
    haystack.len() >= prefix.len()
        && haystack.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

fn hws_end(text: &str, from: usize) -> usize {
    let mut i = from;
    while i < text.len() {
        let b = text.as_bytes()[i];
        if b == b' ' || b == b'\t' {
            i += 1;
        } else {
            break;
        }
    }
    i
}

/// 双引号/单引号正文结束后的尾巴是否像元数据（而非仍属于正文的续写）。
/// 只有明确的元数据形态才保留；其余保守地连同整条记录一起替换。
fn remainder_looks_like_metadata(remainder: &str) -> bool {
    if remainder.is_empty()
        || remainder.starts_with(',')
        || remainder.starts_with('|')
        || remainder.starts_with(')')
        || remainder.starts_with(']')
        || remainder.starts_with('}')
        || remainder.starts_with("(confidence")
        || remainder.starts_with("(partial")
        || remainder.starts_with("code=")
        || remainder.starts_with("start_ms=")
    {
        return true;
    }
    if let Some(first) = remainder.split_whitespace().next() {
        if let Some((key, _)) = first.split_once('=') {
            return !key.is_empty()
                && key.len() <= 32
                && key
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.');
        }
    }
    false
}

/// 新版 worker/provider 日志的转写摘要：`N chars, M lines (metadata...)`。
/// 这种已经是脱敏后的元数据，不能再按旧版「transcribed: <全文>」二次脱敏。
fn looks_like_sanitized_transcript_summary(value: &str) -> bool {
    let Some((chars, rest)) = value.trim_start().split_once(" chars, ") else {
        return false;
    };
    if chars.is_empty() || !chars.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    let Some((lines, tail)) = rest.split_once(" lines") else {
        return false;
    };
    if lines.is_empty() || !lines.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    let tail = tail.trim_start();
    tail.is_empty() || tail.starts_with('(')
}

/// 头部展示的日志文件路径也可能含系统用户名：复用同一套凭据规则。
fn redacted_display_path(path: &Path) -> String {
    redact(&path.to_string_lossy())
}

fn redact_log_content(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < text.len() {
        // 先匹配旧日志里的无字段名（或带固定措辞）的正文形态。
        if let Some((next, replacement)) = special_content_redaction(text, i) {
            out.push_str(&replacement);
            i = next;
            continue;
        }
        // JSON / 字符串键：`"text": "..."`（值可以是字符串、数组或对象）。
        if text.as_bytes()[i] == b'"' {
            if let Some(value_start) = json_content_value_start(text, i) {
                if let Some((next, replacement)) = handle_json_content_value(text, value_start) {
                    out.push_str(&text[i..value_start]);
                    out.push_str(&replacement);
                    i = next;
                    continue;
                }
            }
        }
        // 日志里的 `text=...` / `text: ...` / `首: ...` 等键值。
        if let Some(value_start) = bare_content_value_start(text, i) {
            if let Some((next, replacement)) = handle_log_content_value(text, value_start) {
                out.push_str(&text[i..value_start]);
                out.push_str(&replacement);
                i = next;
                continue;
            }
        }
        let ch = text[i..].chars().next().expect("i is a char boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// 旧日志里没有统一键名的正文形态（返回替换字符串，其中已包含未改动的原文前缀）。
fn special_content_redaction(text: &str, i: usize) -> Option<(usize, String)> {
    let rest = &text[i..];

    // `... transcribed: <转写全文> (confidence: ..., partial: ...)`。
    // 转写可能含换行；保留行尾的 confidence/partial 元数据，其余跨行正文都替换。
    if starts_with_ascii_ci(rest, "transcribed") {
        let after = &rest["transcribed".len()..];
        let trimmed = after.trim_start_matches(|c| c == ' ' || c == '\t');
        if trimmed.starts_with(':') || trimmed.starts_with('：') {
            let sep_len = trimmed.chars().next()?.len_utf8();
            let value_start = hws_end(text, i + (rest.len() - trimmed.len()) + sep_len);
            let stop = record_stop(text, value_start);
            if looks_like_sanitized_transcript_summary(&text[value_start..stop]) {
                return None;
            }
            let record = &text[value_start..stop];
            if let Some(rel) = record.rfind("(confidence:") {
                let mut replacement = text[i..value_start].to_string();
                replacement.push_str("[redacted] ");
                return Some((value_start + rel, replacement));
            }
            if let Some(rel) = record.rfind("(partial:") {
                let mut replacement = text[i..value_start].to_string();
                replacement.push_str("[redacted] ");
                return Some((value_start + rel, replacement));
            }
            let mut replacement = text[i..value_start].to_string();
            replacement.push_str("[redacted]");
            return Some((stop, replacement));
        }
    }

    // `... transcription complete for chunk N: '<全文>'`（旧 worker/provider 日志）。
    if starts_with_ascii_ci(rest, "transcription complete for chunk") {
        let line_end_rel = rest.find('\n').unwrap_or(rest.len());
        if let Some(colon_rel) = rest[..line_end_rel].find(':') {
            let value_start = hws_end(text, i + colon_rel + 1);
            if looks_like_sanitized_transcript_summary(&text[value_start..i + line_end_rel]) {
                return None;
            }
            let stop = record_stop(text, value_start);
            let mut replacement = text[i..value_start].to_string();
            replacement.push_str("[redacted]");
            return Some((stop, replacement));
        }
    }

    // 旧 quick transcribe：`Quick transcribe result: '<全文>'`
    // （也可能是 `X-ASR quick transcribe result: ...`，从 quick 开始匹配）。
    if starts_with_ascii_ci(rest, "quick transcribe result")
        || starts_with_ascii_ci(rest, "transcribe result")
    {
        let line_end_rel = rest.find('\n').unwrap_or(rest.len());
        if let Some(colon_rel) = rest[..line_end_rel].find(':') {
            let value_start = hws_end(text, i + colon_rel + 1);
            let tail = text[value_start..i + line_end_rel].trim_start();
            if tail.starts_with("model=") && tail.contains("chars=") && tail.contains("lines=") {
                return None;
            }
            let stop = record_stop(text, value_start);
            let mut replacement = text[i..value_start].to_string();
            replacement.push_str("[redacted]");
            return Some((stop, replacement));
        }
    }

    // 旧 TTS 日志：`🔊 TTS 合成请求: ... 文本 N 字: <前 20 字>`。
    if rest.starts_with("TTS 合成请求") {
        let line_end_rel = rest.find('\n').unwrap_or(rest.len());
        if let Some(rel) = rest[..line_end_rel].find("字:") {
            let value_start = hws_end(text, i + rel + "字:".len());
            let stop = record_stop(text, value_start);
            let mut replacement = text[i..value_start].to_string();
            replacement.push_str("[redacted]");
            return Some((stop, replacement));
        }
    }

    // 旧翻译跳过日志：`翻译跳过 seq=...（...）: <原文前 30 字>`。
    if rest.starts_with("翻译跳过") {
        let line_end_rel = rest.find('\n').unwrap_or(rest.len());
        let line = &rest[..line_end_rel];
        let marker = line
            .find("）:")
            .map(|rel| (rel, "）:".len()))
            .or_else(|| line.find("):").map(|rel| (rel, "):".len())));
        if let Some((rel, len)) = marker {
            let value_start = hws_end(text, i + rel + len);
            let stop = record_stop(text, value_start);
            let mut replacement = text[i..value_start].to_string();
            replacement.push_str("[redacted]");
            return Some((stop, replacement));
        }
    }

    // 旧远程翻译失败日志：`... 响应前 200 字: <上游 response body>`。
    if rest.starts_with("响应前") {
        let line_end_rel = rest.find('\n').unwrap_or(rest.len());
        if let Some(rel) = rest[..line_end_rel].find("字:") {
            let value_start = hws_end(text, i + rel + "字:".len());
            let stop = record_stop(text, value_start);
            let mut replacement = text[i..value_start].to_string();
            replacement.push_str("[redacted]");
            return Some((stop, replacement));
        }
    }

    // 旧远程翻译错误字符串：`远程翻译错误 (HTTP 400 Bad Request): <body>`。
    // 保留 HTTP 状态（重试分类/诊断需要），去掉后面的响应正文。
    if rest.starts_with("远程翻译错误 (") {
        let line_end_rel = rest.find('\n').unwrap_or(rest.len());
        if let Some(rel) = rest[..line_end_rel].find(')') {
            let close_end = i + rel + 1;
            let after_line = &text[close_end..i + line_end_rel];
            let trimmed = after_line.trim_start_matches(|c| c == ' ' || c == '\t');
            if trimmed.is_empty() {
                return None;
            }
            let skip = after_line.len() - trimmed.len();
            let mut value_start = close_end + skip;
            if trimmed.starts_with(':') || trimmed.starts_with('：') {
                value_start += trimmed.chars().next()?.len_utf8();
                value_start = hws_end(text, value_start);
            }
            // 新版错误消息已经是脱敏后的 `code=..., body_chars=... (body omitted)`：
            // 这是可诊断元数据，不再二次抹掉（JSON 旧 body 才会走到下面的 redact）。
            if text[value_start..i + line_end_rel].contains("(body omitted)") {
                return None;
            }
            let stop = record_stop(text, value_start);
            let mut replacement = text[i..value_start].to_string();
            replacement.push_str("[redacted]");
            return Some((stop, replacement));
        }
    }

    // 旧总结错误日志：`⚠️ 总结生成失败 ...: HTTP 400: <上游 body>`（旧 snippet 会把
    // response body 的前 300 字拼进错误消息，再被这条 WARN 写进日志）。
    // 新版错误不再带 response body，也不会在 HTTP 状态后使用 `:`。
    if rest.starts_with("总结生成失败") {
        let line_end_rel = rest.find('\n').unwrap_or(rest.len());
        let line = &rest[..line_end_rel];
        if let Some(http_rel) = line.find("HTTP ") {
            let after_http = &line[http_rel + "HTTP ".len()..];
            if let Some(colon_rel) = after_http.find(':') {
                let value_start = hws_end(
                    text,
                    i + http_rel + "HTTP ".len() + colon_rel + 1,
                );
                let stop = record_stop(text, value_start);
                let mut replacement = text[i..value_start].to_string();
                replacement.push_str("[redacted]");
                return Some((stop, replacement));
            }
        }
    }

    // 旧远程 ASR 上游告警：`⚠️ 远程 ASR 上游告警: <message>`。
    if rest.starts_with("上游告警") {
        let line_end_rel = rest.find('\n').unwrap_or(rest.len());
        let line = &rest[..line_end_rel];
        if let Some(rel) = line.find(|c| c == ':' || c == '：') {
            let sep_len = line[rel..].chars().next()?.len_utf8();
            let value_start = hws_end(text, i + rel + sep_len);
            // 新版上游告警日志只记 `count=..., model=...`（没有正文）。
            if text[value_start..i + line_end_rel].trim_start().starts_with("count=") {
                return None;
            }
            let stop = record_stop(text, value_start);
            let mut replacement = text[i..value_start].to_string();
            replacement.push_str("[redacted]");
            return Some((stop, replacement));
        }
    }

    None
}

/// JSON 里敏感键的值的起始位置（`"text"` 后跳过冒号和空白）。
fn json_content_value_start(text: &str, quote_index: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut j = quote_index + 1;
    let mut escaped = false;
    let mut closing = None;
    while j < text.len() {
        let b = bytes[j];
        if escaped {
            escaped = false;
            j += 1;
            continue;
        }
        if b == b'\\' {
            escaped = true;
            j += 1;
            continue;
        }
        if b == b'"' {
            closing = Some(j);
            break;
        }
        if b == b'\n' {
            return None;
        }
        j += 1;
    }
    let closing = closing?;
    if !is_sensitive_content_key(&text[quote_index + 1..closing]) {
        return None;
    }
    let mut k = hws_end(text, closing + 1);
    if k < text.len() && bytes[k] == b':' {
        k += 1;
        while k < text.len() && matches!(bytes[k], b' ' | b'\t' | b'\n' | b'\r') {
            k += 1;
        }
        Some(k)
    } else {
        None
    }
}

/// 日志里的裸键（`text=` / `text: ` / `首:` ...）返回值起始位置。
fn bare_content_value_start(text: &str, i: usize) -> Option<usize> {
    if let Some(prev) = text[..i].chars().next_back() {
        if prev.is_alphanumeric() || prev == '_' {
            return None;
        }
    }
    for key in SENSITIVE_CONTENT_KEYS {
        let matched = if key.is_ascii() {
            starts_with_ascii_ci(&text[i..], key)
        } else {
            text[i..].starts_with(key)
        };
        if !matched {
            continue;
        }
        // `quick transcribe result: ...` 的 `result` 是句子的一部分而非字段名；
        // 旧格式由 special_content_redaction 处理，新版脱敏摘要由上面的豁免保留。
        if *key == "result" && text[..i].trim_end().ends_with("transcribe") {
            continue;
        }
        let mut j = i + key.len();
        if key.is_ascii() {
            if let Some(next) = text[j..].chars().next() {
                if next.is_alphanumeric() || next == '_' {
                    continue;
                }
            }
        }
        j = hws_end(text, j);
        let Some(sep) = text[j..].chars().next() else {
            continue;
        };
        if sep == ':' || sep == '=' || sep == '：' {
            let after_sep = j + sep.len_utf8();
            // `transcription::worker` 是模块路径（Rust 日志前缀），不是键值。
            if sep == ':' && text[after_sep..].starts_with(':') {
                continue;
            }
            return Some(hws_end(text, after_sep));
        }
    }
    None
}

fn handle_json_content_value(text: &str, value_start: usize) -> Option<(usize, String)> {
    let first = text[value_start..].chars().next()?;
    let redacted = "\"[redacted]\"".to_string();
    if first == '"' {
        let stop = record_stop(text, value_start);
        let (end, _closed) = scan_quoted_value(text, value_start, first, stop);
        return Some((end, redacted));
    }
    if first == '{' || first == '[' {
        let stop = record_stop(text, value_start);
        let end = consume_json_container(text, value_start, stop);
        return Some((end, redacted));
    }
    // JSON 数字/布尔/null 不是人类文本，保留（例如 text=长度、计数）。
    if first.is_ascii_digit() || first == '-' {
        return None;
    }
    if starts_with_ascii_ci(&text[value_start..], "true")
        || starts_with_ascii_ci(&text[value_start..], "false")
        || starts_with_ascii_ci(&text[value_start..], "null")
    {
        return None;
    }
    let stop = record_stop(text, value_start);
    Some((stop, redacted))
}

fn handle_log_content_value(text: &str, value_start: usize) -> Option<(usize, String)> {
    let first = text[value_start..].chars().next()?;
    if first == '"' || first == '\'' || first == '`' {
        let stop = record_stop(text, value_start);
        let (end_after, closed) = scan_quoted_value(text, value_start, first, stop);
        if !closed {
            // 截断行：从引号开始到当前日志记录结尾全部替换（可能跨行）。
            return Some((end_after, quoted_placeholder(first)));
        }
        let line_end = text[end_after..]
            .find('\n')
            .map(|n| end_after + n)
            .unwrap_or(text.len());
        let remainder = text[end_after..line_end].trim_start_matches(|c| c == ' ' || c == '\t');
        if remainder_looks_like_metadata(remainder) {
            return Some((end_after, quoted_placeholder(first)));
        }
        // 引号后仍有正文（例如搜索词 `query: "a" and more`）：整条记录都替换。
        let stop_after = record_stop(text, end_after);
        return Some((stop_after, quoted_placeholder(first)));
    }
    if first == '{' || first == '[' {
        let stop = record_stop(text, value_start);
        let end = consume_json_container(text, value_start, stop);
        return Some((end, "[redacted]".to_string()));
    }
    // `text=123 字` / `text=123 chars` 是长度元数据，不是正文；保留。
    let numeric_end = numeric_prefix_len(text, value_start);
    if numeric_end > value_start {
        let after = text[numeric_end..].trim_start_matches(|c| c == ' ' || c == '\t');
        let unit = after.starts_with('字')
            || starts_with_ascii_ci(after, "chars")
            || starts_with_ascii_ci(after, "char")
            || starts_with_ascii_ci(after, "bytes")
            || starts_with_ascii_ci(after, "lines");
        let delimiter = after.is_empty()
            || after.starts_with(',')
            || after.starts_with('|')
            || after.starts_with(')')
            || after.starts_with(';')
            || after.starts_with('\n')
            || after.starts_with('\r');
        if unit || delimiter {
            return None;
        }
    }
    let stop = record_stop(text, value_start);
    Some((stop, "[redacted]".to_string()))
}

fn numeric_prefix_len(text: &str, from: usize) -> usize {
    let bytes = text.as_bytes();
    let mut i = from;
    let mut seen_digit = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_digit() {
            seen_digit = true;
            i += 1;
        } else if b == b'.' || b == b',' {
            i += 1;
        } else {
            break;
        }
    }
    if seen_digit {
        i
    } else {
        from
    }
}

fn quoted_placeholder(quote: char) -> String {
    match quote {
        '"' => "\"[redacted]\"".to_string(),
        '\'' => "'[redacted]'".to_string(),
        _ => "`[redacted]`".to_string(),
    }
}

/// 从 `quote_start` 的引号开始扫描到闭合引号；`stop_limit` 是当前日志记录的结尾
/// （下一个带时间戳的日志行之前），截断/未闭合时最多消费到该边界。
fn scan_quoted_value(
    text: &str,
    quote_start: usize,
    quote: char,
    stop_limit: usize,
) -> (usize, bool) {
    let limit = stop_limit.min(text.len());
    let mut i = quote_start + quote.len_utf8();
    let mut escaped = false;
    while i < limit {
        let c = text[i..].chars().next().expect("char boundary");
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == quote {
            return (i + c.len_utf8(), true);
        }
        i += c.len_utf8();
    }
    (limit, false)
}

/// 消费一个 JSON 对象/数组（处理嵌套和字符串内的括号）。截断时返回 limit。
fn consume_json_container(text: &str, start: usize, limit: usize) -> usize {
    let limit = limit.min(text.len());
    let mut i = start;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut quote = '"';
    let mut escaped = false;
    while i < limit {
        let c = text[i..].chars().next().expect("char boundary");
        let len = c.len_utf8();
        if in_string {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == quote {
                in_string = false;
            }
        } else {
            match c {
                '"' | '\'' => {
                    in_string = true;
                    quote = c;
                }
                '{' | '[' => depth += 1,
                '}' | ']' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return i + len;
                    }
                }
                _ => {}
            }
        }
        i += len;
    }
    limit
}

/// 当前日志记录（一条带时间戳的日志，可含多行续行）的结尾：下一个日志行之前。
/// 旧日志的多行正文（无时间戳的续行）因此会被一起消费掉，而不会吃掉下一条日志。
fn record_stop(text: &str, from: usize) -> usize {
    match next_record_line_after(text, from) {
        Some(boundary) if boundary > 0 && text.as_bytes()[boundary - 1] == b'\n' => boundary - 1,
        Some(boundary) => boundary,
        None => text.len(),
    }
}

fn next_record_line_after(text: &str, from: usize) -> Option<usize> {
    let mut offset = from + text[from..].find('\n')? + 1;
    while offset < text.len() {
        let line_end = text[offset..]
            .find('\n')
            .map(|n| offset + n)
            .unwrap_or(text.len());
        if looks_like_new_log_record(&text[offset..line_end]) {
            return Some(offset);
        }
        if line_end >= text.len() {
            break;
        }
        offset = line_end + 1;
    }
    None
}

fn looks_like_new_log_record(line: &str) -> bool {
    let l = line.trim_start_matches(|c| c == ' ' || c == '\t');
    if l.starts_with("---- [") || l.starts_with("====") || l.starts_with("PANIC at ") {
        return true;
    }
    let after = l.strip_prefix('[').unwrap_or(l);
    let b = after.as_bytes();
    if b.len() >= 19
        && b[4] == b'-'
        && b[7] == b'-'
        && (b[10] == b' ' || b[10] == b'T')
        && b[13] == b':'
        && b[16] == b':'
    {
        return true;
    }
    for level in ["TRACE", "DEBUG", "INFO", "WARN", "ERROR"] {
        if l.starts_with(level) {
            return true;
        }
        if let Some(rest) = l.strip_prefix('[') {
            if rest.starts_with(level) {
                return true;
            }
        }
    }
    false
}

/// 脱敏：正文 / 转写 / 翻译文本 + 授权码 / API key / Bearer token / 系统用户名。
///
/// 为什么必须做：日志里会打印「请求头/配置」这类上下文，直接把原文传上云等于
/// 把用户的授权码抄了一份走；用户名则是隐私。旧日志里的会议正文、首尾摘录、
/// 译文和上游响应体也必须去掉，只保留模型、耗时、长度、状态码等诊断元数据。
pub fn redact(text: &str) -> String {
    let mut s = redact_log_content(text);
    let patterns: &[(&str, &str)] = &[
        // 授权码（vx-xxxx）与常见 key 前缀
        (r"(?i)\bvx-[A-Za-z0-9_-]{6,}", "vx-***"),
        (r"(?i)\bsk-[A-Za-z0-9_-]{6,}", "sk-***"),
        (r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]{6,}", "Bearer ***"),
        // 其他常见的凭据字段（Authorization / api_key / token / license ...）。
        (
            r#"(?i)((?:api[_-]?key|access[_-]?token|refresh[_-]?token|license|token)["']?\s*[:=]\s*["']?)[A-Za-z0-9._~+/=-]{6,}"#,
            "${1}***",
        ),
        // Authorization: Basic ...（Bearer 由上面的 Bearer 规则处理）。
        (r"(?i)\bBasic\s+[A-Za-z0-9+/=]{6,}", "Basic ***"),
        // 家目录里的用户名（Windows 与 macOS/Linux 两种写法）
        (r"(?i)([A-Za-z]:\\Users\\)[^\\/\s]+", "${1}<user>"),
        (r"(/Users/)[^/\s]+", "${1}<user>"),
        (r"(/home/)[^/\s]+", "${1}<user>"),
    ];
    for (pat, rep) in patterns {
        if let Ok(re) = regex::Regex::new(pat) {
            s = re.replace_all(&s, *rep).into_owned();
        }
    }
    // 超长连续串（base64 音频/截图）压成占位符：日志里偶尔会带整段 base64，
    // 传上去既没用又占满上传体积。
    if let Ok(re) = regex::Regex::new(r"[A-Za-z0-9+/=]{200,}") {
        s = re.replace_all(&s, |caps: &regex::Captures| format!("[base64 {} chars]", caps[0].len())).into_owned();
    }
    s
}

// ── 上传前的严格 digest 过滤（2026-12-19 独立复审返工）──────────────────
// `redact()` 只能清除「能识别」的正文；未知日志行、无标签行、截断/跨行
// 内容仍可能带着原文。上传用的 collector 在 redact 之后还要过这一层：
// 只保留应用自身 logger 生成且消息形态在允许列表内的行；其他行/续行只
// 留字符数占位符。网关已有独立兜底，但客户端必须先过滤。

/// 严格解析主 logger 的固定前缀并返回可验证字段：
/// `[YYYY-MM-DD HH:MM:SS.mmm] [LEVEL] [module file:line] message`。
/// module 必须是本应用 crate（app_lib / voxminutes）的模块路径；message 原样返回，
/// 但后续必须先经 anchored 规则完整解析并重新构造，绝不直接回写原 message。
struct TrustedLogFields<'a> {
    timestamp: &'a str,
    level: &'a str,
    module: &'a str,
    file: &'a str,
    line_no: &'a str,
    message: &'a str,
}

fn parse_trusted_log_line(line: &str) -> Option<TrustedLogFields<'_>> {
    let bytes = line.as_bytes();
    if bytes.len() < 32 || bytes[0] != b'[' {
        return None;
    }
    let ts_end = line.find(']')?;
    let timestamp = &line[1..ts_end];
    let tb = timestamp.as_bytes();
    if tb.len() != 23 {
        return None;
    }
    let digit = |i: usize| tb[i].is_ascii_digit();
    for i in [0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18, 20, 21, 22] {
        if !digit(i) {
            return None;
        }
    }
    if tb[4] != b'-'
        || tb[7] != b'-'
        || tb[10] != b' '
        || tb[13] != b':'
        || tb[16] != b':'
        || tb[19] != b'.'
    {
        return None;
    }

    let rest = line[ts_end + 1..].strip_prefix(" [")?;
    let level_end = rest.find(']')?;
    let level = &rest[..level_end];
    if !matches!(level, "TRACE" | "DEBUG" | "INFO" | "WARN" | "ERROR") {
        return None;
    }
    let rest = rest[level_end + 1..].strip_prefix(" [")?;
    let loc_end = rest.find(']')?;
    let loc = &rest[..loc_end];
    // module_path 不含空格；file 是 record.file()（可能是带空格的绝对构建路径），
    // 因此在第一个空格处切分模块名与文件:行号。
    let split = loc.find(' ')?;
    let module = &loc[..split];
    let file_line = &loc[split + 1..];
    let root = module.split("::").next().unwrap_or("");
    if root != "app_lib" && root != "voxminutes" {
        return None;
    }
    if !module
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '<' | '>'))
    {
        return None;
    }
    let colon = file_line.rfind(':')?;
    let line_no = &file_line[colon + 1..];
    if line_no.is_empty() || !line_no.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let file = &file_line[..colon];
    if file.is_empty()
        || !file.contains('.')
        || !file
            .chars()
            .all(|c| c.is_ascii() && !c.is_ascii_control() && c != '[' && c != ']')
    {
        return None;
    }
    let message = rest[loc_end + 1..].strip_prefix(' ')?;
    Some(TrustedLogFields {
        timestamp,
        level,
        module,
        file,
        line_no,
        message,
    })
}

const KNOWN_PROVIDER_NAMES: &[&str] = &[
    "Remote ASR",
    "Remote ASR Streaming",
    "Sherpa-ONNX (Native Rust)",
    "x-asr",
];

fn is_known_provider_name(provider: &str) -> bool {
    KNOWN_PROVIDER_NAMES.contains(&provider)
}

struct DigestPatterns {
    worker_new: regex::Regex,
    worker_legacy_conf: regex::Regex,
    worker_legacy_partial: regex::Regex,
    worker_legacy_simple: regex::Regex,
    provider_new: regex::Regex,
    provider_legacy: regex::Regex,
    quick_new: regex::Regex,
    quick_legacy: regex::Regex,
    remote_response_new: regex::Regex,
    remote_response_legacy: regex::Regex,
    warning_new: regex::Regex,
    warning_legacy: regex::Regex,
    gateway_error_new: regex::Regex,
    gateway_error_legacy: regex::Regex,
    gateway_warning_new: regex::Regex,
    gateway_warning_legacy: regex::Regex,
    translation_skip_new: regex::Regex,
    translation_skip_legacy: regex::Regex,
    tts_new: regex::Regex,
    tts_legacy: regex::Regex,
    translation_failure_new: regex::Regex,
    translation_failure_legacy: regex::Regex,
    translation_error_new: regex::Regex,
    translation_error_new_prefixed: regex::Regex,
    translation_error_legacy: regex::Regex,
    translation_error_legacy_prefixed: regex::Regex,
    summary_failure_new: regex::Regex,
    summary_failure_legacy: regex::Regex,
    worker_error: regex::Regex,
    chunk_error: regex::Regex,
    api_parsed_segment_legacy: regex::Regex,
    retrans_xasr_legacy: regex::Regex,
    retrans_chunk_legacy: regex::Regex,
}

static DIGEST_PATTERNS: std::sync::LazyLock<DigestPatterns> =
    std::sync::LazyLock::new(|| DigestPatterns {
        worker_new: regex::Regex::new(r"^✅ Worker ([0-9]+) transcribed: ([0-9]+) chars, ([0-9]+) lines \(model=([-A-Za-z0-9_.:/+@]+), confidence=(None|Some\([0-9]+(?:\.[0-9]+)?\)), partial=(true|false), elapsed_ms=([0-9]+)\)$").expect("digest regex"),
        worker_legacy_conf: regex::Regex::new(r"^✅ Worker ([0-9]+) transcribed: \[redacted\] \(confidence: (None|Some\([0-9]+(?:\.[0-9]+)?\)), partial: (true|false)\)$").expect("digest regex"),
        worker_legacy_partial: regex::Regex::new(r"^✅ Worker ([0-9]+) transcribed: \[redacted\] \(partial: (true|false)\)$").expect("digest regex"),
        worker_legacy_simple: regex::Regex::new(r"^✅ Worker ([0-9]+) transcribed: \[redacted\]$").expect("digest regex"),
        provider_new: regex::Regex::new(r"^(.+) transcription complete for chunk ([0-9]+): ([0-9]+) chars, ([0-9]+) lines \(elapsed_ms=([0-9]+)\)$").expect("digest regex"),
        provider_legacy: regex::Regex::new(r"^(.+) transcription complete for chunk ([0-9]+): \[redacted\]$").expect("digest regex"),
        quick_new: regex::Regex::new(r"^((?:X-ASR )?[Qq]uick transcribe result): model=(\S+) chars=([0-9]+) lines=([0-9]+)$").expect("digest regex"),
        quick_legacy: regex::Regex::new(r"^((?:X-ASR )?[Qq]uick transcribe result): \[redacted\]$").expect("digest regex"),
        remote_response_new: regex::Regex::new(r"^📝 远程 ASR 响应 \(model=(\S+)\): chars=([0-9]+) utterances=([0-9]+) audio_ms=([0-9]+)$").expect("digest regex"),
        remote_response_legacy: regex::Regex::new(r"^📝 远程 ASR 响应 \(model=(\S+)\): text=([0-9]+) 字 utterances=([0-9]+) 段 \| 首: \[redacted\]$").expect("digest regex"),
        warning_new: regex::Regex::new(r"^⚠️ 远程 ASR 上游告警: count=([0-9]+) model=(\S+)$").expect("digest regex"),
        warning_legacy: regex::Regex::new(r"^⚠️ 远程 ASR 上游告警: \[redacted\]$").expect("digest regex"),
        gateway_error_new: regex::Regex::new(r"^远程流式 ASR 网关错误: code=(\S*) message_chars=([0-9]+)$").expect("digest regex"),
        gateway_error_legacy: regex::Regex::new(r"^远程流式 ASR 网关错误: code=(\S*) message=\[redacted\]$").expect("digest regex"),
        gateway_warning_new: regex::Regex::new(r"^远程流式 ASR 网关提示 code=(\S*) message_chars=([0-9]+)$").expect("digest regex"),
        gateway_warning_legacy: regex::Regex::new(r"^远程流式 ASR 网关提示 code=(\S*) message=\[redacted\]$").expect("digest regex"),
        translation_skip_new: regex::Regex::new(r"^翻译跳过 seq=([0-9]+)（目标 ([-A-Za-z0-9_]+) / 引擎 ([-A-Za-z0-9_]+) 判定无需翻译或目标语言不支持，输入 ([0-9]+) 字）$").expect("digest regex"),
        translation_skip_legacy: regex::Regex::new(r"^翻译跳过 seq=([0-9]+)（目标 ([-A-Za-z0-9_]+) / 引擎 ([-A-Za-z0-9_]+) 判定无需翻译或目标语言不支持）: \[redacted\]$").expect("digest regex"),
        tts_new: regex::Regex::new(r"^🔊 TTS 合成请求: model=(\S+) voice=(\S+) lang=(\S+) 文本 ([0-9]+) 字（([0-9]+) 行）$").expect("digest regex"),
        tts_legacy: regex::Regex::new(r"^🔊 TTS 合成请求: model=(\S+) voice=(\S+) lang=(\S+) 文本 ([0-9]+) 字: \[redacted\]$").expect("digest regex"),
        translation_failure_new: regex::Regex::new(r"^⚠️ 远程翻译失败：HTTP ([0-9]{3}(?: [A-Za-z][A-Za-z .'()-]*)?)，耗时 ([0-9]+(?:\.[0-9]+)?)s（响应正文已省略；code=(\S*), body_chars=([0-9]+) \(body omitted\)）$").expect("digest regex"),
        translation_failure_legacy: regex::Regex::new(r"^⚠️ 远程翻译失败：HTTP ([0-9]{3}(?: [A-Za-z][A-Za-z .'()-]*)?)，耗时 ([0-9]+(?:\.[0-9]+)?)s，响应前 200 字: \[redacted\]$").expect("digest regex"),
        translation_error_new: regex::Regex::new(r"^远程翻译错误 \(HTTP ([0-9]{3}(?: [A-Za-z][A-Za-z .'()-]*)?)\): code=(\S*), body_chars=([0-9]+) \(body omitted\)$").expect("digest regex"),
        translation_error_new_prefixed: regex::Regex::new(r"^Translation failed for seq=([0-9]+): 远程翻译错误 \(HTTP ([0-9]{3}(?: [A-Za-z][A-Za-z .'()-]*)?)\): code=(\S*), body_chars=([0-9]+) \(body omitted\)$").expect("digest regex"),
        translation_error_legacy: regex::Regex::new(r"^远程翻译错误 \(HTTP ([0-9]{3}(?: [A-Za-z][A-Za-z .'()-]*)?)\): \[redacted\]$").expect("digest regex"),
        translation_error_legacy_prefixed: regex::Regex::new(r"^Translation failed for seq=([0-9]+): 远程翻译错误 \(HTTP ([0-9]{3}(?: [A-Za-z][A-Za-z .'()-]*)?)\): \[redacted\]$").expect("digest regex"),
        summary_failure_new: regex::Regex::new(r"^⚠️ 总结生成失败 request_id=(\S+) 耗时 ([0-9]+(?:\.[0-9]+)?)s: HTTP ([0-9]{3}(?: [A-Za-z][A-Za-z .'()-]*)?) upstream error code=(\S+), response body ([0-9]+) chars \(omitted\)$").expect("digest regex"),
        summary_failure_legacy: regex::Regex::new(r"^⚠️ 总结生成失败 request_id=(\S+) 耗时 ([0-9]+(?:\.[0-9]+)?)s: HTTP ([0-9]{3}(?: [A-Za-z][A-Za-z .'()-]*)?): \[redacted\]$").expect("digest regex"),
        worker_error: regex::Regex::new(r"^Worker ([0-9]+): Transcription failed: category=([a-z_]+) remote_status=(None|Some\([0-9]+\))$").expect("digest regex"),
        chunk_error: regex::Regex::new(r"^Transcription failed for chunk ([0-9]+): category=([a-z_]+) remote_status=(None|Some\([0-9]+\))$").expect("digest regex"),
        api_parsed_segment_legacy: regex::Regex::new(r"^First parsed segment: text='\[redacted\]', start_ms=(None|Some\([0-9]+\)|[0-9]+), end_ms=(None|Some\([0-9]+\)|[0-9]+)$").expect("digest regex"),
        retrans_xasr_legacy: regex::Regex::new(r"^X-ASR chunk ([0-9]+)/([0-9]+) \(([0-9]+)s\): text='\[redacted\]'$").expect("digest regex"),
        retrans_chunk_legacy: regex::Regex::new(r"^Chunk ([0-9]+)/([0-9]+) \(([0-9]+)s\): text='\[redacted\]'$").expect("digest regex"),
    });

/// 仅允许完整 anchored 格式匹配，并用捕获到的已验证字段重新构造一行消息。
/// 永远不会把原 message 原样返回给上传内容；任何未匹配的额外后缀/尾随文本/
/// 截断/续行都返回 None，由调用方转成字符数占位符。
fn canonical_digest_message(message: &str) -> Option<String> {
    let m = message.trim();
    if m.is_empty() {
        return Some(String::new());
    }
    let p = &*DIGEST_PATTERNS;

    if let Some(c) = p.worker_new.captures(m) {
        return Some(format!(
            "✅ Worker {} transcribed: {} chars, {} lines (model={}, confidence={}, partial={}, elapsed_ms={})",
            &c[1], &c[2], &c[3], &c[4], &c[5], &c[6], &c[7]
        ));
    }
    if let Some(c) = p.worker_legacy_conf.captures(m) {
        return Some(format!(
            "✅ Worker {} transcribed: [redacted] (confidence: {}, partial: {})",
            &c[1], &c[2], &c[3]
        ));
    }
    if let Some(c) = p.worker_legacy_partial.captures(m) {
        return Some(format!(
            "✅ Worker {} transcribed: [redacted] (partial: {})",
            &c[1], &c[2]
        ));
    }
    if let Some(c) = p.worker_legacy_simple.captures(m) {
        return Some(format!("✅ Worker {} transcribed: [redacted]", &c[1]));
    }
    if let Some(c) = p.provider_new.captures(m) {
        if is_known_provider_name(&c[1]) {
            return Some(format!(
                "{} transcription complete for chunk {}: {} chars, {} lines (elapsed_ms={})",
                &c[1], &c[2], &c[3], &c[4], &c[5]
            ));
        }
        return None;
    }
    if let Some(c) = p.provider_legacy.captures(m) {
        if is_known_provider_name(&c[1]) {
            return Some(format!(
                "{} transcription complete for chunk {}: [redacted]",
                &c[1], &c[2]
            ));
        }
        return None;
    }
    if let Some(c) = p.quick_new.captures(m) {
        return Some(format!(
            "{}: model={} chars={} lines={}",
            &c[1], &c[2], &c[3], &c[4]
        ));
    }
    if let Some(c) = p.quick_legacy.captures(m) {
        return Some(format!("{}: [redacted]", &c[1]));
    }
    if let Some(c) = p.remote_response_new.captures(m) {
        return Some(format!(
            "📝 远程 ASR 响应 (model={}): chars={} utterances={} audio_ms={}",
            &c[1], &c[2], &c[3], &c[4]
        ));
    }
    if let Some(c) = p.remote_response_legacy.captures(m) {
        return Some(format!(
            "📝 远程 ASR 响应 (model={}): text={} 字 utterances={} 段 | 首: [redacted]",
            &c[1], &c[2], &c[3]
        ));
    }
    if let Some(c) = p.warning_new.captures(m) {
        return Some(format!(
            "⚠️ 远程 ASR 上游告警: count={} model={}",
            &c[1], &c[2]
        ));
    }
    if p.warning_legacy.is_match(m) {
        return Some("⚠️ 远程 ASR 上游告警: [redacted]".to_string());
    }
    if let Some(c) = p.gateway_error_new.captures(m) {
        return Some(format!(
            "远程流式 ASR 网关错误: code={} message_chars={}",
            &c[1], &c[2]
        ));
    }
    if let Some(c) = p.gateway_error_legacy.captures(m) {
        return Some(format!(
            "远程流式 ASR 网关错误: code={} message=[redacted]",
            &c[1]
        ));
    }
    if let Some(c) = p.gateway_warning_new.captures(m) {
        return Some(format!(
            "远程流式 ASR 网关提示 code={} message_chars={}",
            &c[1], &c[2]
        ));
    }
    if let Some(c) = p.gateway_warning_legacy.captures(m) {
        return Some(format!(
            "远程流式 ASR 网关提示 code={} message=[redacted]",
            &c[1]
        ));
    }
    if let Some(c) = p.translation_skip_new.captures(m) {
        return Some(format!(
            "翻译跳过 seq={}（目标 {} / 引擎 {} 判定无需翻译或目标语言不支持，输入 {} 字）",
            &c[1], &c[2], &c[3], &c[4]
        ));
    }
    if let Some(c) = p.translation_skip_legacy.captures(m) {
        return Some(format!(
            "翻译跳过 seq={}（目标 {} / 引擎 {} 判定无需翻译或目标语言不支持）: [redacted]",
            &c[1], &c[2], &c[3]
        ));
    }
    if let Some(c) = p.tts_new.captures(m) {
        return Some(format!(
            "🔊 TTS 合成请求: model={} voice={} lang={} 文本 {} 字（{} 行）",
            &c[1], &c[2], &c[3], &c[4], &c[5]
        ));
    }
    if let Some(c) = p.tts_legacy.captures(m) {
        return Some(format!(
            "🔊 TTS 合成请求: model={} voice={} lang={} 文本 {} 字: [redacted]",
            &c[1], &c[2], &c[3], &c[4]
        ));
    }
    if let Some(c) = p.translation_failure_new.captures(m) {
        return Some(format!(
            "⚠️ 远程翻译失败：HTTP {}，耗时 {}s（响应正文已省略；code={}, body_chars={} (body omitted)）",
            &c[1], &c[2], &c[3], &c[4]
        ));
    }
    if let Some(c) = p.translation_failure_legacy.captures(m) {
        return Some(format!(
            "⚠️ 远程翻译失败：HTTP {}，耗时 {}s，响应前 200 字: [redacted]",
            &c[1], &c[2]
        ));
    }
    if let Some(c) = p.translation_error_new.captures(m) {
        return Some(format!(
            "远程翻译错误 (HTTP {}): code={}, body_chars={} (body omitted)",
            &c[1], &c[2], &c[3]
        ));
    }
    if let Some(c) = p.translation_error_new_prefixed.captures(m) {
        return Some(format!(
            "Translation failed for seq={}: 远程翻译错误 (HTTP {}): code={}, body_chars={} (body omitted)",
            &c[1], &c[2], &c[3], &c[4]
        ));
    }
    if let Some(c) = p.translation_error_legacy.captures(m) {
        return Some(format!(
            "远程翻译错误 (HTTP {}): [redacted]",
            &c[1]
        ));
    }
    if let Some(c) = p.translation_error_legacy_prefixed.captures(m) {
        return Some(format!(
            "Translation failed for seq={}: 远程翻译错误 (HTTP {}): [redacted]",
            &c[1], &c[2]
        ));
    }
    if let Some(c) = p.summary_failure_new.captures(m) {
        return Some(format!(
            "⚠️ 总结生成失败 request_id={} 耗时 {}s: HTTP {} upstream error code={}, response body {} chars (omitted)",
            &c[1], &c[2], &c[3], &c[4], &c[5]
        ));
    }
    if let Some(c) = p.summary_failure_legacy.captures(m) {
        return Some(format!(
            "⚠️ 总结生成失败 request_id={} 耗时 {}s: HTTP {}: [redacted]",
            &c[1], &c[2], &c[3]
        ));
    }
    if let Some(c) = p.worker_error.captures(m) {
        return Some(format!(
            "Worker {}: Transcription failed: category={} remote_status={}",
            &c[1], &c[2], &c[3]
        ));
    }
    if let Some(c) = p.chunk_error.captures(m) {
        return Some(format!(
            "Transcription failed for chunk {}: category={} remote_status={}",
            &c[1], &c[2], &c[3]
        ));
    }
    if let Some(c) = p.api_parsed_segment_legacy.captures(m) {
        return Some(format!(
            "First parsed segment: text='[redacted]', start_ms={}, end_ms={}",
            &c[1], &c[2]
        ));
    }
    if let Some(c) = p.retrans_xasr_legacy.captures(m) {
        return Some(format!(
            "X-ASR chunk {}/{} ({}s): text='[redacted]'",
            &c[1], &c[2], &c[3]
        ));
    }
    if let Some(c) = p.retrans_chunk_legacy.captures(m) {
        return Some(format!(
            "Chunk {}/{} ({}s): text='[redacted]'",
            &c[1], &c[2], &c[3]
        ));
    }
    None
}

/// 对 `redact()` 后的日志文本做严格 anchored allowlist 摘要。可信前缀和允许的
/// 消息字段都重新构造；任何没有可信主 logger 前缀的行（无标签、未知时间格式、
/// 跨行续行、截断行）不保留正文；可信前缀但消息不在允许列表中的，保留时间/
/// 级别/模块/文件:行号，消息替换成字符数占位符。
fn digest_sanitized_log_text(redacted: &str) -> String {
    let mut out = String::with_capacity(redacted.len());
    for raw_line in redacted.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.trim().is_empty() {
            continue;
        }
        match parse_trusted_log_line(line) {
            Some(fields) => {
                let message = fields.message;
                match canonical_digest_message(message) {
                    Some(canonical) => {
                        out.push_str(&format!(
                            "[{}] [{}] [{} {}:{}] {}\n",
                            fields.timestamp,
                            fields.level,
                            fields.module,
                            fields.file,
                            fields.line_no,
                            canonical
                        ));
                    }
                    None => {
                        out.push_str(&format!(
                            "[{}] [{}] [{} {}:{}] [omitted unrecognized log message {} chars]\n",
                            fields.timestamp,
                            fields.level,
                            fields.module,
                            fields.file,
                            fields.line_no,
                            message.chars().count()
                        ));
                    }
                }
            }
            None => {
                out.push_str(&format!(
                    "[omitted unknown log line {} chars]\n",
                    line.chars().count()
                ));
            }
        }
    }
    out
}

/// 自动/手动诊断附件正文的唯一入口：先做已知内容脱敏，再 strict allowlist。
fn sanitize_diag_text(raw: &str) -> String {
    digest_sanitized_log_text(&redact(raw))
}

/// 打开应用日志目录（反馈卡「打开日志文件夹」按钮用）。
///
/// 为什么需要：用户报障时我们总要问「日志在哪」，而 Windows 上日志在
/// `%LOCALAPPDATA%\VoxMinutes\logs`（或安装目录的 logs\），让普通用户自己找很痛苦。
/// 返回打开的绝对路径，前端可以顺手显示出来。
#[tauri::command]
pub async fn open_log_folder() -> Result<String, String> {
    let dir = log_dir().ok_or_else(|| "未找到应用日志目录".to_string())?;
    if !dir.exists() {
        return Err(format!("日志目录不存在：{}", dir.display()));
    }
    let path = dir.to_string_lossy().to_string();

    #[cfg(target_os = "windows")]
    let spawned = std::process::Command::new("explorer").arg(&path).spawn();

    #[cfg(target_os = "macos")]
    let spawned = std::process::Command::new("open").arg(&path).spawn();

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    let spawned = std::process::Command::new("xdg-open").arg(&path).spawn();

    spawned.map_err(|e| format!("打开日志目录失败：{e}"))?;
    log::info!("Opened log folder: {}", path);
    Ok(path)
}

/// 构建 / 安装信息：版本号 + 可执行文件的修改时间。
///
/// 为什么需要（2026-10-01 用户要求）：
///   在此之前我连打了 6 个构建、**版本号全是 0.2.0**，用户无法分辨自己装的是哪一版，
///   我也只能靠翻日志里的指纹去猜 —— 直接导致一场「是不是旧版本没改好」的误会。
///   用户决定不递增版本号（避免版本号乱跳），所以这里提供一个**构建/安装时间**
///   作为区分依据，显示在「设置 → 关于我们」。
///
/// 用可执行文件自身的 mtime，而不是 build.rs 注入的时间戳：
///   · 不必改 build.rs —— 也就没有「构建脚本不重跑导致时间戳过期」的坑；
///   · 它反映的正是「这台机器上这份文件什么时候落地的」，排查时更直观。
#[tauri::command]
pub async fn get_build_info() -> Result<serde_json::Value, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let modified_unix = std::fs::metadata(&exe)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    Ok(serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "exeModifiedUnix": modified_unix,
    }))
}

/// 多个模块的测试会改 APP_LOG_FILE；共享一把锁避免并行套件互相干扰。
#[cfg(test)]
pub(crate) static DIAG_ENV_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_credentials() {
        let raw = "Authorization: Bearer vx-abcdef123456\napi_key=sk-1234567890abcdef\n";
        let out = redact(raw);
        assert!(!out.contains("abcdef123456"), "授权码没被抹掉: {out}");
        assert!(!out.contains("sk-1234567890abcdef"), "key 没被抹掉: {out}");
        // 顺序上 vx- 规则先命中，所以这里留下的是 "Bearer vx-***"（凭据已抹掉即可）
        assert!(out.contains("***"), "{out}");
    }

    #[test]
    fn redacts_bearer_when_no_prefix_rule_matches() {
        let out = redact("Authorization: Bearer abcdef1234567890");
        assert!(out.contains("Bearer ***"), "{out}");
        assert!(!out.contains("abcdef1234567890"), "{out}");
    }

    #[test]
    fn redacts_usernames_in_paths() {
        let out = redact(r"C:\Users\alice\AppData\logs\app.log and /Users/bob/logs/app.log and /home/carol/x.log");
        assert!(!out.contains("alice") && !out.contains("bob") && !out.contains("carol"), "{out}");
        assert!(out.contains("<user>"));
    }

    #[test]
    fn collapses_long_base64() {
        let blob = "A".repeat(500);
        let out = redact(&format!("audio={blob}"));
        // 具体长度会因贪婪匹配把前面的 '=' 也吃进去，所以只断言「被折叠」这个事实
        assert!(out.contains("[base64 "), "{out}");
        assert!(out.len() < 100, "没折叠：len={}", out.len());
    }

    #[test]
    fn tail_respects_utf8_boundary() {
        // 中文日志 + 很小的上限：不能切出乱码（from_utf8_lossy 会把半个字符变 �）
        let mut p = std::env::temp_dir();
        p.push(format!("vox_diag_test_{}.log", std::process::id()));
        fs::write(&p, "中文日志行一\n中文日志行二\n中文日志行三\n").unwrap();
        let tail = read_tail(&p, 20).unwrap();
        assert!(!tail.contains('\u{FFFD}'), "切出了半个字符: {tail:?}");
        let _ = fs::remove_file(&p);
    }

    static NEXT_TEMP_LOG: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn temp_log_file(tag: &str, content: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "voxminutes_diag_test_{}_{}_{}.log",
            tag,
            std::process::id(),
            NEXT_TEMP_LOG.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        fs::write(&p, content).unwrap();
        p
    }

    #[test]
    fn redacts_legacy_worker_transcript_multiline_truncated_and_keeps_metadata() {
        let marker = "SYNTHETIC_MEETING_MARKER_worker_9f3a";
        let raw = format!(
            "[2026-12-18 10:00:00.000] [INFO] [voxminutes::audio::transcription::worker worker.rs:272] ✅ Worker 0 transcribed: {marker} first line\n{marker} second line (confidence: Some(0.91), partial: false)\n[2026-12-18 10:00:01.000] [INFO] [voxminutes::foo foo.rs:1] Worker progress 1/2 chunks\n[2026-12-18 10:00:02.000] [INFO] [voxminutes::foo foo.rs:2] Worker 0 transcribed: {marker} truncated without metadata"
        );
        let out = redact(&raw);
        assert!(!out.contains(marker), "worker transcript leaked: {out}");
        assert!(out.contains("confidence: Some(0.91)"), "{out}");
        assert!(out.contains("partial: false"), "{out}");
        assert!(out.contains("Worker progress 1/2 chunks"), "{out}");
        assert!(out.contains("[2026-12-18 10:00:01.000]"), "{out}");
        assert!(out.contains("[2026-12-18 10:00:02.000]"), "{out}");
    }

    #[test]
    fn redacts_legacy_provider_completion_quick_transcribe_and_unterminated_quote() {
        let provider_marker = "SYNTHETIC_PROVIDER_MARKER_77cd";
        let quick_marker = "SYNTHETIC_QUICK_MARKER_88ef";
        let truncated_marker = "SYNTHETIC_TRUNCATED_QUOTE_99aa";
        let raw = format!(
            "[2026-12-18 10:00:00.000] [INFO] [voxminutes::audio::transcription::sherpa_onnx_provider sherpa.rs:570] Sherpa-ONNX (Native Rust) transcription complete for chunk 3: '{provider_marker}'\n[2026-12-18 10:00:01.000] [INFO] [voxminutes::audio::quick_transcribe quick.rs:97] X-ASR quick transcribe result: '{quick_marker}'\n[2026-12-18 10:00:02.000] [DEBUG] [voxminutes::api api.rs:693] First parsed segment: text='{truncated_marker}\n[2026-12-18 10:00:03.000] [INFO] [voxminutes::foo foo.rs:1] after\n"
        );
        let out = redact(&raw);
        assert!(!out.contains(provider_marker), "{out}");
        assert!(!out.contains(quick_marker), "{out}");
        assert!(!out.contains(truncated_marker), "{out}");
        assert!(out.contains("chunk 3"), "{out}");
        assert!(out.contains("after"), "{out}");
        assert!(out.contains("[2026-12-18 10:00:03.000]"), "{out}");
    }

    #[test]
    fn redacts_legacy_remote_asr_head_tail_and_preserves_counts() {
        let head = "SYNTHETIC_HEAD_MARKER_45ac";
        let tail = "SYNTHETIC_TAIL_MARKER_67bd";
        let raw = format!(
            "[2026-12-18 10:00:00.000] [INFO] [voxminutes::audio::transcription::remote_asr_provider remote.rs:221] 📝 远程 ASR 响应 (model=doubao-asr): text=123 字 utterances=4 段 | 首: {head} | 尾: {tail}\n[2026-12-18 10:00:01.000] [INFO] [voxminutes::foo foo.rs:1] after\n[2026-12-18 10:00:02.000] [INFO] [voxminutes::foo foo.rs:2] 📝 远程 ASR 响应 (model=x): text=7 字 | 首: {head}\n"
        );
        let out = redact(&raw);
        assert!(!out.contains(head) && !out.contains(tail), "{out}");
        assert!(out.contains("model=doubao-asr"), "{out}");
        assert!(out.contains("text=123 字"), "{out}");
        assert!(out.contains("utterances=4 段"), "{out}");
        assert!(out.contains("after"), "{out}");
        assert!(out.contains("2026-12-18 10:00:01.000"), "{out}");
    }

    #[test]
    fn redacts_pretty_json_content_fields_and_truncated_json_strings() {
        let markers = [
            "SYNTHETIC_JSON_TEXT_a1",
            "SYNTHETIC_JSON_TRANSLATED_b2",
            "SYNTHETIC_JSON_CONTENT_c3",
            "SYNTHETIC_JSON_SOURCE_d4",
            "SYNTHETIC_JSON_TARGET_e5",
            "SYNTHETIC_PARSED_SEGMENT_f6",
            "SYNTHETIC_JSON_TRUNCATED_g7",
        ];
        let raw = format!(
            "[2026-12-18 10:00:00.000] [DEBUG] [voxminutes::api api.rs:680] First segment data: {{\n  \"text\": \"{}\",\n  \"translated_text\": \"{}\",\n  \"content\": \"{}\",\n  \"translations\": [{{\"source_text\": \"{}\", \"translated_text\": \"{}\"}}],\n  \"start_ms\": 100,\n  \"model\": \"sense-voice\"\n}}\n[2026-12-18 10:00:01.000] [DEBUG] [voxminutes::api api.rs:693] First parsed segment: text='{}', start_ms=10, end_ms=20\n[2026-12-18 10:00:02.000] [DEBUG] [voxminutes::api api.rs:700] truncated json: {{\"text\": \"{}",
            markers[0], markers[1], markers[2], markers[3], markers[4], markers[5], markers[6]
        );
        let out = redact(&raw);
        for marker in markers {
            assert!(!out.contains(marker), "JSON content leaked ({marker}): {out}");
        }
        assert!(out.contains("\"start_ms\": 100"), "{out}");
        assert!(out.contains("\"model\": \"sense-voice\""), "{out}");
        assert!(out.contains("start_ms=10"), "{out}");
        assert!(out.contains("end_ms=20"), "{out}");
        assert!(out.contains("2026-12-18 10:00:01.000"), "{out}");
    }

    #[test]
    fn redacts_translation_summary_and_tts_legacy_excerpts() {
        let markers = [
            "SYNTHETIC_SKIP_EXCERPT_h1",
            "SYNTHETIC_ORIGINAL_i2",
            "SYNTHETIC_TRANSLATED_j3",
            "SYNTHETIC_SOURCE_TEXT_k4",
            "SYNTHETIC_TRANSLATED_TEXT_l5",
            "SYNTHETIC_SUMMARY_OUTPUT_m6",
            "SYNTHETIC_TTS_TEXT_n7",
            "SYNTHETIC_UPSTREAM_ECHO_o8",
            "SYNTHETIC_TRANSLATION_BODY_p9",
            "SYNTHETIC_SUMMARY_ERROR_BODY_r0",
        ];
        let raw = format!(
            "[2026-12-18 10:00:00.000] [INFO] [voxminutes::translation mod.rs:846] 翻译跳过 seq=5（目标 en / 引擎 remote 判定无需翻译或目标语言不支持）: {}\n[2026-12-18 10:00:01.000] [INFO] [voxminutes::foo foo.rs:1] 原文: {}\n译文: {}\n[2026-12-18 10:00:02.000] [INFO] [voxminutes::foo foo.rs:2] {{\"translations\": [{{\"source_text\": \"{}\", \"translated_text\": \"{}\"}}], \"summary\": \"{}\", \"model\": \"qwen\"}}\n[2026-12-18 10:00:03.000] [INFO] [voxminutes::tts tts.rs:74] 🔊 TTS 合成请求: model=tts-1 voice=alloy lang=zh 文本 42 字: {}\n[2026-12-18 10:00:04.000] [WARN] [voxminutes::foo foo.rs:3] 远程翻译错误 (HTTP 429 Too Many Requests): {{\"error\":\"too_many_jobs\",\"text\":\"{}\"}}\n[2026-12-18 10:00:05.000] [WARN] [voxminutes::foo foo.rs:4] 远程翻译失败：HTTP 400 Bad Request，耗时 0.12s，响应前 200 字: {}\n[2026-12-18 10:00:06.000] [INFO] [voxminutes::foo foo.rs:5] after metadata model=qwen elapsed_ms=12\n[2026-12-18 10:00:07.000] [WARN] [voxminutes::summary::client client.rs:605] ⚠️ 总结生成失败 request_id=r1 耗时 1.2s: HTTP 400 Bad Request: {{\"error\":{{\"message\":\"{}\"}}}}\n",
            markers[0], markers[1], markers[2], markers[3], markers[4], markers[5], markers[6], markers[7], markers[8], markers[9]
        );
        let out = redact(&raw);
        for marker in markers {
            assert!(!out.contains(marker), "translation/summary/tts content leaked ({marker}): {out}");
        }
        assert!(out.contains("seq=5"), "{out}");
        assert!(out.contains("HTTP 429"), "{out}");
        assert!(out.contains("HTTP 400"), "{out}");
        assert!(out.contains("model=tts-1"), "{out}");
        assert!(out.contains("文本 42 字"), "{out}");
        assert!(out.contains("after metadata model=qwen elapsed_ms=12"), "{out}");

        // 新版已脱敏的翻译错误字符串是紧凑元数据，应保留 HTTP 状态与机器 code。
        let safe = redact("[ts] [WARN] [x y.rs:1] Translation failed for seq=1: 远程翻译错误 (HTTP 429 Too Many Requests): code=too_many_jobs, body_chars=42 (body omitted)");
        assert!(safe.contains("too_many_jobs"), "{safe}");
        assert!(safe.contains("body_chars=42"), "{safe}");
    }

    #[test]
    fn redacts_unknown_legacy_format_truncated_quotes_and_pretty_continuations() {
        let markers = [
            "SYNTHETIC_UNKNOWN_FORMAT_q1",
            "SYNTHETIC_UNKNOWN_TRAILING_r2",
            "SYNTHETIC_UNKNOWN_QUOTE_s3",
            "SYNTHETIC_UNKNOWN_CONTINUATION_t4",
            "SYNTHETIC_UNKNOWN_HEAD_u5",
            "SYNTHETIC_UNKNOWN_TAIL_v6",
        ];
        let raw = format!(
            "some old format: text=\"{}\" trailing human text {}\nnot a timestamped log line text='{}\ncontinuation {}\n[2026-12-18 10:00:00.000] [INFO] [x y.rs:1] kept metadata model=abc elapsed_ms=7\nplain unknown line 首: {} | 尾: {}\n",
            markers[0], markers[1], markers[2], markers[3], markers[4], markers[5]
        );
        let out = redact(&raw);
        for marker in markers {
            assert!(!out.contains(marker), "unknown-format content leaked ({marker}): {out}");
        }
        assert!(out.contains("kept metadata model=abc elapsed_ms=7"), "{out}");

        let out = redact("legacy: text='SYNTHETIC_QUOTED_METADATA' model=abc elapsed_ms=7");
        assert!(!out.contains("SYNTHETIC_QUOTED_METADATA"), "{out}");
        assert!(out.contains("model=abc") && out.contains("elapsed_ms=7"), "{out}");
    }

    #[test]
    fn redaction_preserves_new_content_free_log_format() {
        let raw = concat!(
            "[2026-12-18 10:00:00.000] [INFO] [voxminutes::audio::transcription::worker worker.rs:272] ✅ Worker 0 transcribed: 3 chars, 1 lines (model=sense-voice, confidence=Some(0.9), partial=false, elapsed_ms=12)\n",
            "[2026-12-18 10:00:01.000] [INFO] [voxminutes::audio::transcription::sherpa_onnx_provider sherpa.rs:603] Sherpa-ONNX (Native Rust) transcription complete for chunk 3: 3 chars, 1 lines (elapsed_ms=12)\n",
            "[2026-12-18 10:00:02.000] [INFO] [voxminutes::audio::quick_transcribe quick.rs:98] X-ASR quick transcribe result: model=x-asr chars=3 lines=1\n",
            "[2026-12-18 10:00:03.000] [INFO] [voxminutes::audio::transcription::remote_asr_provider remote.rs:253] ⚠️ 远程 ASR 上游告警: count=1 model=doubao\n",
            "[2026-12-18 10:00:04.000] [INFO] [voxminutes::audio::transcription::remote_asr_provider remote.rs:261] 📝 远程 ASR 响应 (model=doubao): chars=123 utterances=4 audio_ms=3000\n",
            "[2026-12-18 10:00:05.000] [WARN] [voxminutes::audio::transcription::remote_asr_streaming_provider streaming.rs:903] 远程流式 ASR 网关错误: code=billing message_chars=12\n",
            "[2026-12-18 10:00:06.000] [INFO] [voxminutes::translation mod.rs:842] 翻译跳过 seq=5（目标 en / 引擎 remote 判定无需翻译或目标语言不支持，输入 12 字）\n",
            "[2026-12-18 10:00:07.000] [INFO] [voxminutes::tts tts.rs:63] 🔊 TTS 合成请求: model=tts-1 voice=alloy lang=zh 文本 42 字（2 行）\n",
            "[2026-12-18 10:00:08.000] [INFO] [voxminutes::foo foo.rs:1] after\n",
        );
        let out = redact(raw);
        for needle in [
            "3 chars, 1 lines (model=sense-voice, confidence=Some(0.9), partial=false, elapsed_ms=12)",
            "transcription complete for chunk 3: 3 chars, 1 lines (elapsed_ms=12)",
            "model=x-asr chars=3 lines=1",
            "count=1 model=doubao",
            "chars=123 utterances=4 audio_ms=3000",
            "code=billing message_chars=12",
            "输入 12 字",
            "model=tts-1 voice=alloy lang=zh 文本 42 字（2 行）",
            "after",
        ] {
            assert!(out.contains(needle), "new metadata lost ({needle}): {out}");
        }
    }

    #[test]
    fn digest_keeps_recognized_new_safe_formats_but_omits_other_messages() {
        let raw = concat!(
            "[2026-12-18 10:00:00.000] [INFO] [voxminutes::audio::transcription::worker worker.rs:272] ✅ Worker 0 transcribed: 3 chars, 1 lines (model=sense-voice, confidence=Some(0.9), partial=false, elapsed_ms=12)\n",
            "[2026-12-18 10:00:01.000] [INFO] [voxminutes::audio::transcription::sherpa_onnx_provider sherpa.rs:603] Sherpa-ONNX (Native Rust) transcription complete for chunk 3: 3 chars, 1 lines (elapsed_ms=12)\n",
            "[2026-12-18 10:00:02.000] [INFO] [voxminutes::audio::quick_transcribe quick.rs:98] X-ASR quick transcribe result: model=x-asr chars=3 lines=1\n",
            "[2026-12-18 10:00:03.000] [INFO] [voxminutes::audio::transcription::remote_asr_provider remote.rs:253] ⚠️ 远程 ASR 上游告警: count=1 model=doubao\n",
            "[2026-12-18 10:00:04.000] [INFO] [voxminutes::audio::transcription::remote_asr_provider remote.rs:261] 📝 远程 ASR 响应 (model=doubao): chars=123 utterances=4 audio_ms=3000\n",
            "[2026-12-18 10:00:05.000] [WARN] [voxminutes::audio::transcription::remote_asr_streaming_provider streaming.rs:903] 远程流式 ASR 网关错误: code=billing message_chars=12\n",
            "[2026-12-18 10:00:06.000] [INFO] [voxminutes::translation mod.rs:842] 翻译跳过 seq=5（目标 en / 引擎 remote 判定无需翻译或目标语言不支持，输入 12 字）\n",
            "[2026-12-18 10:00:07.000] [INFO] [voxminutes::tts tts.rs:63] 🔊 TTS 合成请求: model=tts-1 voice=alloy lang=zh 文本 42 字（2 行）\n",
            "[2026-12-18 10:00:08.000] [INFO] [voxminutes::foo foo.rs:1] after\n",
        );
        let out = sanitize_diag_text(raw);
        for needle in [
            "3 chars, 1 lines (model=sense-voice, confidence=Some(0.9), partial=false, elapsed_ms=12)",
            "transcription complete for chunk 3: 3 chars, 1 lines (elapsed_ms=12)",
            "model=x-asr chars=3 lines=1",
            "count=1 model=doubao",
            "chars=123 utterances=4 audio_ms=3000",
            "code=billing message_chars=12",
            "输入 12 字",
            "model=tts-1 voice=alloy lang=zh 文本 42 字（2 行）",
        ] {
            assert!(out.contains(needle), "recognized safe log omitted ({needle}): {out}");
        }
        assert!(!out.contains("] after\n"), "unknown message must be omitted: {out}");
        assert!(out.contains("omitted unrecognized log message 5 chars"), "{out}");
    }

    #[test]
    fn auto_collect_tail_and_time_range_redact_old_log_content() {
        let marker = "SYNTHETIC_AUTO_COLLECT_MARKER_ab12";
        let content = format!(
            "[2026-12-18 10:00:00.000] [INFO] [voxminutes::audio::transcription::worker worker.rs:272] ✅ Worker 0 transcribed: {marker}\n[2026-12-18 10:00:01.000] [INFO] [voxminutes::x x.rs:1] progress 1/2\n"
        );
        let path = temp_log_file("auto_collect", &content);
        let tail = collect_diag_from_files(&[path.clone()], DiagRange::LastFiles(1));
        let range = collect_diag_from_files(
            &[path.clone()],
            DiagRange::TimeRange {
                since_ms: 0,
                until_ms: i64::MAX,
            },
        );
        for out in [tail, range] {
            assert!(!out.contains(marker), "auto diag leaked content: {out}");
            // 已知旧格式经脱敏后保留（transcribed: [redacted]）；未知消息只留
            // 可信前缀和字符数占位符，不再原样上传。
            assert!(out.contains("transcribed: [redacted]"), "{out}");
            assert!(!out.contains("progress 1/2"), "{out}");
            assert!(out.contains("omitted unrecognized log message"), "{out}");
            assert!(out.contains("2026-12-18 10:00:00.000"), "{out}");
            assert!(out.contains("==== VoxMinutes 诊断日志 ===="), "{out}");
        }
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn manual_collect_redacts_old_content_and_credentials() {
        let marker = "SYNTHETIC_MANUAL_CONTENT_MARKER_wx34";
        let license = "vx-SYNTHETICMANUAL1234567890";
        let api_key = "sk-SYNTHETICMANUAL1234567890";
        let content = format!(
            "[2026-12-18 10:00:00.000] [INFO] [x y.rs:1] Authorization: Bearer {license}\n[2026-12-18 10:00:01.000] [INFO] [x y.rs:2] api_key={api_key}\n[2026-12-18 10:00:02.000] [INFO] [voxminutes::worker worker.rs:570] Sherpa-ONNX (Native Rust) transcription complete for chunk 1: '{marker}'\n[2026-12-18 10:00:03.000] [INFO] [x y.rs:3] progress 1/2\n"
        );
        let path = temp_log_file("manual_collect", &content);
        let out = collect_manual_logs(&[path.clone()]);
        assert!(!out.contains(marker), "manual diag leaked content: {out}");
        assert!(!out.contains(license), "manual diag leaked license: {out}");
        assert!(!out.contains(api_key), "manual diag leaked api key: {out}");
        assert!(!out.contains("progress 1/2"), "{out}");
        assert!(out.contains("transcription complete for chunk 1: [redacted]"), "{out}");
        assert!(out.contains("omitted unknown log line"), "{out}");
        assert!(out.contains("用户手动附加"), "{out}");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn independent_review_redaction_manual_unknown_content_never_survives() {
        // 独立复审核反例的原文（无标签正文 + 未知时间格式）。
        let path = temp_log_file(
            "independent_review_redaction_manual",
            "UNLABELLED_PRIVATE_MEETING_CANARY\n[2026-12-19 11:22:33] [INFO] other format PRIVATE_MEETING_CANARY",
        );
        let out = collect_manual_logs(&[path.clone()]);
        assert!(
            !out.contains("PRIVATE_MEETING_CANARY"),
            "unknown manual content leaked: {out}"
        );
        assert!(out.contains("用户手动附加"), "{out}");
        assert!(out.contains("omitted unknown log line"), "{out}");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn independent_review_redaction_auto_and_time_range_drop_unknown_content() {
        let marker = "PRIVATE_MEETING_CANARY_UNLABELLED_MESSAGE";
        let content = format!(
            "[2026-12-19 11:22:33.000] [INFO] [voxminutes::foo foo.rs:1] {marker}\n"
        );
        let path = temp_log_file("independent_review_redaction_auto", &content);
        let tail = collect_diag_from_files(&[path.clone()], DiagRange::LastFiles(1));
        let range = collect_diag_from_files(
            &[path.clone()],
            DiagRange::TimeRange {
                since_ms: 0,
                until_ms: i64::MAX,
            },
        );
        for out in [tail, range] {
            assert!(!out.contains(marker), "unknown auto content leaked: {out}");
            assert!(out.contains("omitted unrecognized log message"), "{out}");
            assert!(out.contains("2026-12-19 11:22:33.000"), "{out}");
        }
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn public_collect_diag_log_auto_path_filters_unknown_content() {
        let _lock = DIAG_ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let marker = "PRIVATE_MEETING_CANARY_PUBLIC_AUTO";
        let content = format!(
            "[2026-12-18 10:00:00.000] [INFO] [voxminutes::foo foo.rs:1] {marker}\n"
        );
        let path = temp_log_file("public_auto_collect", &content);
        let previous = std::env::var_os("APP_LOG_FILE");
        std::env::set_var("APP_LOG_FILE", &path);
        let out = collect_diag_log(Some(1), None, None, None);
        match previous {
            Some(value) => std::env::set_var("APP_LOG_FILE", value),
            None => std::env::remove_var("APP_LOG_FILE"),
        }
        assert!(!out.contains(marker), "public auto collector leaked unknown content: {out}");
        assert!(out.contains("omitted unrecognized log message"), "{out}");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn review2_unknown_suffix_manual_auto_time_range_and_continuation() {
        // 第二轮独立复审的反例：known prefix + 合法 quick transcribe 计数 + 额外后缀。
        let canary = "PRIVATE_MEETING_CANARY";
        let prefix = "[2026-12-18 10:00:02.000] [INFO] [voxminutes::audio::quick_transcribe quick.rs:98] ";
        let good = "X-ASR quick transcribe result: model=x-asr chars=3 lines=1";
        let content = format!(
            "{prefix}{good}\n{prefix}{good} | {canary}\n{canary}_CONTINUATION\n{prefix}{good}{canary}\n"
        );
        let path = temp_log_file("review2_unknown_suffix", &content);
        let manual = collect_manual_logs(&[path.clone()]);
        let tail = collect_diag_from_files(&[path.clone()], DiagRange::LastFiles(1));
        let range = collect_diag_from_files(
            &[path.clone()],
            DiagRange::TimeRange {
                since_ms: 0,
                until_ms: i64::MAX,
            },
        );
        for out in [manual, tail, range] {
            assert!(
                !out.contains(canary),
                "review2 unknown suffix/truncated suffix/continuation leaked: {out}"
            );
            assert!(out.contains(good), "valid canonical quick-transcribe message must stay: {out}");
            assert!(out.contains("omitted unrecognized log message"), "{out}");
            assert!(out.contains("omitted unknown log line"), "{out}");
        }
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn digest_canonicalizes_all_known_legacy_redacted_formats() {
        let lines = [
            "[2026-12-18 10:00:00.000] [INFO] [voxminutes::audio::transcription::worker worker.rs:272] ✅ Worker 0 transcribed: HEAD (confidence: Some(0.91), partial: false)",
            "[2026-12-18 10:00:01.000] [INFO] [voxminutes::audio::transcription::sherpa_onnx_provider sherpa.rs:570] Sherpa-ONNX (Native Rust) transcription complete for chunk 3: 'HEAD'",
            "[2026-12-18 10:00:02.000] [INFO] [voxminutes::audio::quick_transcribe quick.rs:97] X-ASR quick transcribe result: 'HEAD'",
            "[2026-12-18 10:00:03.000] [INFO] [voxminutes::audio::quick_transcribe quick.rs:106] Quick transcribe result: 'HEAD'",
            "[2026-12-18 10:00:04.000] [INFO] [voxminutes::audio::transcription::remote_asr_provider remote.rs:221] 📝 远程 ASR 响应 (model=doubao-asr): text=123 字 utterances=4 段 | 首: HEAD | 尾: TAIL",
            "[2026-12-18 10:00:05.000] [WARN] [voxminutes::audio::transcription::remote_asr_provider remote.rs:208] ⚠️ 远程 ASR 上游告警: HEAD",
            "[2026-12-18 10:00:06.000] [WARN] [voxminutes::audio::transcription::remote_asr_streaming_provider streaming.rs:903] 远程流式 ASR 网关错误: code=billing message=HEAD",
            "[2026-12-18 10:00:07.000] [WARN] [voxminutes::audio::transcription::remote_asr_streaming_provider streaming.rs:936] 远程流式 ASR 网关提示 code=config message=HEAD",
            "[2026-12-18 10:00:08.000] [INFO] [voxminutes::translation mod.rs:846] 翻译跳过 seq=5（目标 en / 引擎 remote 判定无需翻译或目标语言不支持）: HEAD",
            "[2026-12-18 10:00:09.000] [INFO] [voxminutes::tts tts.rs:74] 🔊 TTS 合成请求: model=tts-1 voice=alloy lang=zh 文本 42 字: HEAD",
            "[2026-12-18 10:00:10.000] [WARN] [voxminutes::foo foo.rs:3] 远程翻译错误 (HTTP 429 Too Many Requests): {\"error\":\"too_many_jobs\",\"text\":\"HEAD\"}",
            "[2026-12-18 10:00:11.000] [WARN] [voxminutes::foo foo.rs:4] Translation failed for seq=1: 远程翻译错误 (HTTP 400 Bad Request): HEAD",
            "[2026-12-18 10:00:12.000] [WARN] [voxminutes::foo foo.rs:5] ⚠️ 远程翻译失败：HTTP 400 Bad Request，耗时 0.12s，响应前 200 字: HEAD",
            "[2026-12-18 10:00:13.000] [WARN] [voxminutes::summary::client client.rs:605] ⚠️ 总结生成失败 request_id=r1 耗时 1.2s: HTTP 400 Bad Request: {\"error\":{\"message\":\"HEAD\"}}",
            "[2026-12-18 10:00:14.000] [DEBUG] [voxminutes::api api.rs:693] First parsed segment: text='HEAD', start_ms=10, end_ms=20",
            "[2026-12-18 10:00:15.000] [DEBUG] [voxminutes::audio::retranscription retranscription.rs:1122] X-ASR chunk 1/2 (3s): text='HEAD'",
            "[2026-12-18 10:00:16.000] [DEBUG] [voxminutes::audio::retranscription retranscription.rs:1293] Chunk 1/2 (3s): text='HEAD'",
        ];
        for line in lines {
            let out = sanitize_diag_text(line);
            assert!(
                !out.contains("[omitted unrecognized log message"),
                "known legacy format was not recognized: {line}\n=> {out}"
            );
            assert!(
                out.contains("[redacted]"),
                "legacy content placeholder missing: {line}\n=> {out}"
            );
            assert!(!out.contains("HEAD"), "legacy content survived: {line}\n=> {out}");
            assert!(!out.contains("TAIL"), "legacy tail survived: {line}\n=> {out}");
        }
    }
}
