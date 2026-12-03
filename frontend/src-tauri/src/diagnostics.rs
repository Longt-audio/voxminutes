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
            std::env::var("APP_LOG_FILE").ok()
        );
    }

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
                            path.display(),
                            text.len(),
                            if truncated { "，达上限已截断" } else { "" }
                        ));
                        if text.is_empty() {
                            out.push_str("（该文件在录音期间没有日志行）\n");
                        } else {
                            out.push_str(&redact(&text));
                            if !out.ends_with('\n') {
                                out.push('\n');
                            }
                        }
                    }
                    None => out.push_str(&format!(
                        "\n---- [{}] {} 读取失败 ----\n",
                        idx + 1,
                        path.display()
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
                            path.display(),
                            text.len()
                        ));
                        out.push_str(&redact(&text));
                        if !out.ends_with('\n') {
                            out.push('\n');
                        }
                    }
                    None => out.push_str(&format!(
                        "\n---- [{}] {} 读取失败 ----\n",
                        idx + 1,
                        path.display()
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
                    path.display(),
                    text.len()
                ));
                out.push_str(&redact(&text));
                if !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            None => out.push_str(&format!("\n---- [手动 {}] {} 读取失败 ----\n", idx + 1, path.display())),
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

/// 脱敏：授权码 / API key / Bearer token / 系统用户名。
///
/// 为什么必须做：日志里会打印「请求头/配置」这类上下文，直接把原文传上云等于
/// 把用户的授权码抄了一份走；用户名则是隐私。
pub fn redact(text: &str) -> String {
    let mut s = text.to_string();
    let patterns: &[(&str, &str)] = &[
        // 授权码（vx-xxxx）与常见 key 前缀
        (r"(?i)\bvx-[A-Za-z0-9_-]{6,}", "vx-***"),
        (r"(?i)\bsk-[A-Za-z0-9_-]{6,}", "sk-***"),
        (r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]{6,}", "Bearer ***"),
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
}
