use ffmpeg_sidecar::{
    command::ffmpeg_is_installed,
    download::{check_latest_version, download_ffmpeg_package, ffmpeg_download_url, unpack_ffmpeg},
    paths::sidecar_dir,
    version::ffmpeg_version,
};
use log::{debug, error};
use once_cell::sync::Lazy;
use std::path::{Path, PathBuf};
use which::which;

#[cfg(not(windows))]
const EXECUTABLE_NAME: &str = "ffmpeg";

#[cfg(windows)]
const EXECUTABLE_NAME: &str = "ffmpeg.exe";

static FFMPEG_PATH: Lazy<Option<PathBuf>> = Lazy::new(|| find_ffmpeg_path_internal(true));
static EXISTING_FFMPEG_PATH: Lazy<Option<PathBuf>> = Lazy::new(resolve_existing_ffmpeg_path);

pub fn find_ffmpeg_path() -> Option<PathBuf> {
    FFMPEG_PATH
        .as_ref()
        .map(|p| crate::win_short_path::to_short_path(p))
}

/// 保存/停止链路只查找已存在的二进制，绝不在停止时联网下载或改 shell 配置。
pub fn find_existing_ffmpeg_path() -> Option<PathBuf> {
    EXISTING_FFMPEG_PATH
        .as_ref()
        .map(|p| crate::win_short_path::to_short_path(p))
}

/// Windows 上先对自带 FFmpeg 做一次短编码自检；失败则回退到 PATH 里的系统
/// FFmpeg。背景：2026-11 的 9.1 构建在客户机器上 AAC 编码跌到 0.066x，
/// 45 秒超时后只留下 44 字节 MP4。自检在首次使用时跑一次（Lazy 缓存），
/// 正常构建耗时远低于 1 秒，不会拖慢日常保存。
fn resolve_existing_ffmpeg_path() -> Option<PathBuf> {
    let bundled = find_ffmpeg_path_internal(false)?;

    #[cfg(windows)]
    {
        if ffmpeg_self_test(&bundled) {
            log::info!("FFmpeg self-test passed: {}", bundled.display());
            return Some(bundled);
        }

        log::error!(
            "Bundled FFmpeg self-test failed (slow/broken encode): {}",
            bundled.display()
        );
        if let Some(system) = system_ffmpeg_excluding(&bundled) {
            if ffmpeg_self_test(&system) {
                log::warn!(
                    "Falling back to system FFmpeg after bundled self-test failure: {}",
                    system.display()
                );
                return Some(system);
            }
            log::error!("System FFmpeg also failed self-test: {}", system.display());
        }
        // 没有可用回退时仍返回自带路径：用户至少能看到原始错误，而不是
        // “FFmpeg not found”。
        log::error!("No FFmpeg passed self-test; keeping bundled path for diagnostics");
    }

    Some(bundled)
}

#[cfg(windows)]
fn system_ffmpeg_excluding(bundled: &Path) -> Option<PathBuf> {
    let candidate = which(EXECUTABLE_NAME).ok()?;
    let same = match (candidate.canonicalize(), bundled.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => candidate == bundled,
    };
    if same {
        None
    } else {
        Some(candidate)
    }
}

/// 用 0.5 秒正弦波做一次 AAC/MP4 编码，要求 4 秒内完成且输出非空。
/// 0.066x 的故障构建需要约 7.5 秒，会被这里拦住；正常构建通常 <0.3 秒。
#[cfg(windows)]
fn ffmpeg_self_test(program: &Path) -> bool {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let dir = std::env::temp_dir().join(format!(
        "voxminutes-ffmpeg-selftest-{}",
        std::process::id()
    ));
    let _ = std::fs::create_dir_all(&dir);
    let output = dir.join("selftest.mp4");
    let _ = std::fs::remove_file(&output);

    let mut command = Command::new(program);
    command
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=1000:duration=0.5",
            "-c:a",
            "aac",
            "-b:a",
            "64k",
            "-movflags",
            "+faststart",
            "-y",
        ])
        .arg(&output)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // 与控制台程序一致：自检也不能在用户桌面闪黑窗。
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            log::error!("FFmpeg self-test spawn failed: {}", e);
            let _ = std::fs::remove_dir_all(&dir);
            return false;
        }
    };
    crate::win_job_object::assign_child_to_job(&child);

    let started = Instant::now();
    let ok = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let size = std::fs::metadata(&output).map(|m| m.len()).unwrap_or(0);
                break status.success() && size > 1024;
            }
            Ok(None) => {
                if started.elapsed() > Duration::from_secs(4) {
                    log::error!(
                        "FFmpeg self-test timed out after {:.1}s",
                        started.elapsed().as_secs_f64()
                    );
                    let _ = child.kill();
                    let _ = child.wait();
                    break false;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                log::error!("FFmpeg self-test wait failed: {}", e);
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };

    let _ = std::fs::remove_dir_all(&dir);
    ok
}

fn find_ffmpeg_path_internal(allow_install: bool) -> Option<PathBuf> {
    debug!("Starting search for ffmpeg executable");

    // ============================================================
    // PRIORITY 1: Bundled Binary (Production)
    // ============================================================
    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(exe_folder) = exe_path.parent() {
            let bundled = exe_folder.join(EXECUTABLE_NAME);
            if bundled.exists() && bundled.is_file() {
                debug!("Found bundled ffmpeg: {:?}", bundled);
                return Some(bundled);
            }
        }
    }

    // ============================================================
    // PRIORITY 2: Fallback to Existing Logic
    // ============================================================

    // Check if `ffmpeg` is in the PATH environment variable
    if let Ok(path) = which(EXECUTABLE_NAME) {
        debug!("Found ffmpeg in PATH: {:?}", path);
        return Some(path);
    }
    debug!("ffmpeg not found in PATH");

    // Check in $HOME/.local/bin on macOS
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            let local_bin = PathBuf::from(home).join(".local").join("bin");
            debug!("Checking $HOME/.local/bin: {:?}", local_bin);
            let ffmpeg_in_local_bin = local_bin.join(EXECUTABLE_NAME);
            if ffmpeg_in_local_bin.exists() {
                debug!(
                    "Found ffmpeg in $HOME/.local/bin: {:?}",
                    ffmpeg_in_local_bin
                );
                return Some(ffmpeg_in_local_bin);
            }
            debug!("ffmpeg not found in $HOME/.local/bin");
        }
    }

    // Check in current working directory
    if let Ok(cwd) = std::env::current_dir() {
        debug!("Current working directory: {:?}", cwd);
        let ffmpeg_in_cwd = cwd.join(EXECUTABLE_NAME);
        if ffmpeg_in_cwd.is_file() && ffmpeg_in_cwd.exists() {
            debug!(
                "Found ffmpeg in current working directory: {:?}",
                ffmpeg_in_cwd
            );
            return Some(ffmpeg_in_cwd);
        }
        debug!("ffmpeg not found in current working directory");
    }

    // Check in the same folder as the executable
    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(exe_folder) = exe_path.parent() {
            debug!("Executable folder: {:?}", exe_folder);

            // Platform-specific checks
            #[cfg(target_os = "macos")]
            {
                let resources_folder = exe_folder.join("../Resources");
                debug!("Resources folder: {:?}", resources_folder);
                let ffmpeg_in_resources = resources_folder.join(EXECUTABLE_NAME);
                if ffmpeg_in_resources.exists() {
                    debug!(
                        "Found ffmpeg in Resources folder: {:?}",
                        ffmpeg_in_resources
                    );
                    return Some(ffmpeg_in_resources);
                }
                debug!("ffmpeg not found in Resources folder");
            }

            #[cfg(target_os = "linux")]
            {
                let lib_folder = exe_folder.join("lib");
                debug!("Lib folder: {:?}", lib_folder);
                let ffmpeg_in_lib = lib_folder.join(EXECUTABLE_NAME);
                if ffmpeg_in_lib.exists() {
                    debug!("Found ffmpeg in lib folder: {:?}", ffmpeg_in_lib);
                    return Some(ffmpeg_in_lib);
                }
                debug!("ffmpeg not found in lib folder");
            }
        }
    }

    if !allow_install {
        if let Ok(installation_dir) = sidecar_dir() {
            let direct = installation_dir.join(EXECUTABLE_NAME);
            if direct.is_file() {
                debug!("Found existing sidecar ffmpeg: {:?}", direct);
                return Some(direct);
            }
            #[cfg(windows)]
            if let Ok(entries) = std::fs::read_dir(&installation_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        for candidate in [
                            path.join("bin").join(EXECUTABLE_NAME),
                            path.join(EXECUTABLE_NAME),
                        ] {
                            if candidate.is_file() {
                                return Some(candidate);
                            }
                        }
                    }
                }
            }
        }
        debug!("ffmpeg not found locally; save path will not attempt installation");
        return None;
    }

    debug!("ffmpeg not found. installing...");

    if let Err(error) = handle_ffmpeg_installation() {
        error!("failed to install ffmpeg: {}", error);
        return None;
    }

    if let Ok(path) = which(EXECUTABLE_NAME) {
        debug!("found ffmpeg after installation: {:?}", path);
        return Some(path);
    }

    let installation_dir = sidecar_dir().map_err(|e| e.to_string()).unwrap();
    let ffmpeg_in_installation = installation_dir.join(EXECUTABLE_NAME);
    if ffmpeg_in_installation.is_file() {
        debug!("found ffmpeg in directory: {:?}", ffmpeg_in_installation);
        return Some(ffmpeg_in_installation);
    }

    // Windows often has nested structure like ffmpeg-6.0-full_build/bin/ffmpeg.exe
    #[cfg(windows)]
    {
        debug!("Searching for nested ffmpeg in {:?}", installation_dir);
        if let Ok(entries) = std::fs::read_dir(&installation_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    // Check bin/ffmpeg.exe
                    let bin_ffmpeg = path.join("bin").join(EXECUTABLE_NAME);
                    if bin_ffmpeg.exists() {
                        debug!("found ffmpeg in nested bin: {:?}", bin_ffmpeg);
                        return Some(bin_ffmpeg);
                    }
                    // Check root of subdir
                    let root_ffmpeg = path.join(EXECUTABLE_NAME);
                    if root_ffmpeg.exists() {
                        debug!("found ffmpeg in nested root: {:?}", root_ffmpeg);
                        return Some(root_ffmpeg);
                    }
                }
            }
        }
    }

    error!("ffmpeg not found even after installation");
    None // Return None if ffmpeg is not found
}

fn handle_ffmpeg_installation() -> Result<(), anyhow::Error> {
    if ffmpeg_is_installed() {
        debug!("ffmpeg is already installed");
        return Ok(());
    }

    debug!("ffmpeg not found. installing...");
    match check_latest_version() {
        Ok(version) => debug!("latest version: {}", version),
        Err(e) => debug!("skipping version check due to error: {e}"),
    }

    let download_url = ffmpeg_download_url()?;
    let destination = get_ffmpeg_install_dir()?;

    debug!("downloading from: {:?}", download_url);
    let archive_path = download_ffmpeg_package(download_url, &destination)?;
    debug!("downloaded package: {:?}", archive_path);

    debug!("extracting...");
    unpack_ffmpeg(&archive_path, &destination)?;

    let version = ffmpeg_version()?;

    debug!("done! installed ffmpeg version {}", version);
    Ok(())
}

#[cfg(target_os = "macos")]
fn get_ffmpeg_install_dir() -> Result<PathBuf, anyhow::Error> {
    let home = dirs::home_dir().ok_or_else(|| anyhow::anyhow!("couldn't find home directory"))?;

    let local_bin = home.join(".local").join("bin");

    // Create directory if it doesn't exist
    if !local_bin.exists() {
        debug!("creating .local/bin directory");
        std::fs::create_dir_all(&local_bin)?;

        // Check both .bashrc and .zshrc
        let shell_configs = vec![
            home.join(".bashrc"),
            home.join(".bash_profile"), // macOS often uses .bash_profile instead of .bashrc
            home.join(".zshrc"),
        ];

        for config in shell_configs {
            if config.exists() {
                let content = std::fs::read_to_string(&config)?;
                if !content.contains(".local/bin") {
                    debug!("adding .local/bin to PATH in {:?}", config);
                    std::fs::write(
                        config,
                        format!("{}\nexport PATH=\"$HOME/.local/bin:$PATH\"\n", content),
                    )?;
                }
            }
        }
    }

    Ok(local_bin)
}

// For other platforms, keep your existing installation directory logic
#[cfg(not(target_os = "macos"))]
fn get_ffmpeg_install_dir() -> Result<PathBuf, anyhow::Error> {
    // Your existing logic for other platforms
    sidecar_dir().map_err(|e| anyhow::anyhow!(e))
}
