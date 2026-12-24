//! AzurPilot 桌面启动器入口与通用辅助功能。
//! React 页面通过 launcher 状态控制器驱动启动、停止、修复和显式自更新；
//! windows 保留 WebUI 标题栏与文件保存注入，updater 负责校验和平台替换。

// 在 Windows 上不创建默认控制台窗口
#![windows_subsystem = "windows"]

/// 开机自启动管理。
mod autostart;
/// gui.py 后端子进程的托管（启动、就绪探测、终止等）。
mod backend;
/// 后端环境协议的新旧名称与进程归属判断。
mod backend_env;
/// Windows 后端 Job：回收工作进程，同时允许模拟器显式脱离。
#[cfg(windows)]
mod backend_process;
mod cancel;
/// 后端 WebUI v1 本机控制通道：托盘查询实例与启停调度器。
mod control_api;
mod format_util;
mod fs_util;
/// Rust 自身的 HTTP/3 优先联网与安全回退。
mod http_client;
/// 多语言（i18n）初始化与本地化支持。
mod i18n;
mod launcher;
/// 本机启动器 WS：控制、通知、心跳与免密票据。
mod launcher_control;
mod launcher_protocol;
/// 连接错误的 zsui 原生弹窗（Windows；非 Windows 由 React 弹窗负责）。
mod native_dialog;
/// 后端前端构建所需的 Node.js 检测与便携运行时自动下载。
mod nodejs;
/// 设置页的「检查网络」：DNS 解析与 HTTPS 连通性诊断。
mod network_diagnose;
/// 平台原生通知与点击回调。
mod notify;
/// “阻止计算机自动睡眠”设置对应的三平台电源锁。
mod power;
/// 统一的启动进度状态、快照与推送节奏。
mod progress;
/// 启动器行为设置：SQLite 存储、Tauri 命令与开机自启副作用。
mod settings;
mod sources;
mod task_process;
/// Windows 托盘右键自绘弹窗菜单（原生 HMENU 不可定制样式）。
mod tray_menu;
mod updater;
mod windows;
use windows::*;
mod components;
/// 后端崩溃报告：退出码人话映射与日志详情提取。
mod crash_report;
/// 首次部署、组件更新与后端配置。
mod setup;
/// 窗口工具（控制台附着状态等平台辅助）。
mod window_util;
/// WebView2 在管理员运行时 `<input type="file">` 的宿主侧桥接。
mod webui_file_bridge;

#[macro_use]
extern crate rust_i18n;
i18n!("locales", fallback = "en");

use anyhow::{anyhow, Context, Result};
use base64::{prelude::BASE64_STANDARD, Engine};
use chrono::{DateTime, FixedOffset, Local, Utc};
use reqwest::header::DATE;
use rust_i18n::t;
use std::{
    fs,
    path::Path,
    sync::{Arc, OnceLock},
    time::Duration,
};
#[cfg(any(windows, target_os = "macos"))]
use tauri::image::Image;
use tauri::{
    webview::{PageLoadEvent, PageLoadPayload},
    Emitter, Manager, State, Url, WebviewWindow,
};
use tauri_plugin_dialog::{DialogExt, FilePath};
use tracing::{error, info, warn};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, Layer};

/// macOS 托盘图标（2x 分辨率 PNG）：Retina 屏幕菜单栏使用的高清版本。
#[cfg(target_os = "macos")]
const MENUBAR_ICON_2X: &[u8] = include_bytes!("../icons/menubar@2x.png");
/// macOS 托盘图标（1x 分辨率 PNG）：2x 图标解码失败时的降级备选。
#[cfg(target_os = "macos")]
const MENUBAR_ICON_1X: &[u8] = include_bytes!("../icons/menubar.png");
/// Windows 系统托盘图标（PNG）。使用内嵌字节而非文件路径，保证打包后
/// 即使资源缺失托盘图标也能正常加载。
#[cfg(windows)]
const WINDOWS_TRAY_ICON: &[u8] = include_bytes!("../icons/icon.png");
const BACKEND_CONNECT_TIMEOUT: Duration = Duration::from_millis(500);
const BACKEND_NAVIGATION_TIMEOUT: Duration = Duration::from_secs(10);
/// 所有 WebView 窗口统一使用的 User-Agent（伪装为 Electron 40）。
/// 由 build.rs 从 tauri.conf.json 的 UA 模板注入版本后写入，单一来源。
const WEBVIEW_USER_AGENT: &str = env!("AZURPILOT_WEBVIEW_UA");
const TIME_BOMB_CONFIG_SOURCE: &str = include_str!("../Cargo.toml");
/// 请求"启动后最小化到托盘"的命令行参数。
const START_MINIMIZED_ARGS: &[&str] = &["--start-minimized", "/start-minimized"];

// ---------------------------------------------------------------------------
// 启动器信任免密登录
//
// 启动器为每次会话生成一个随机信任密钥，经 backend_env 的双名称环境变量注入到
// gui.py 子进程。WebUI 启动后会据当前 --key / deploy.yaml Password 登记该
// 密钥；窗口导航前通过 WS 换发一次性票据，再由后端认证浏览器会话。
// 票据不包含 WebUI 密码，其他浏览器仍走原密码门禁。
// 手动 gui.py 启动时密钥未注入，WebUI 端整体关闭该通道。
// ---------------------------------------------------------------------------
/// 信任密钥的原始随机字节数（base64 编码后约 32 字符）。
const TRUST_SECRET_LENGTH: usize = 24;
/// 本次会话的信任密钥缓存：首次调用时生成并全程复用，进程结束即失效。
static LAUNCHER_TRUST_SECRET: OnceLock<String> = OnceLock::new();

/// 生成（首次）并返回本次会话的启动器信任密钥。
pub(crate) fn launcher_trust_secret() -> &'static str {
    LAUNCHER_TRUST_SECRET.get_or_init(|| {
        use rand::RngCore;
        let mut bytes = [0u8; TRUST_SECRET_LENGTH];
        rand::rngs::OsRng.fill_bytes(&mut bytes);
        BASE64_STANDARD.encode(bytes)
    })
}

/// 通过本次后端会话的 WS 换取一次性票据，失败时进入正常首页。
fn webui_navigate_url(
    port: u16,
    channel: Option<Arc<launcher_control::LauncherChannel>>,
) -> String {
    match channel.and_then(|channel| channel.login_ticket().ok()) {
        Some(ticket) => format!("http://127.0.0.1:{port}/?launcherTicket={ticket}"),
        None => backend_url(port),
    }
}

/// URL 的日志安全形式：只保留 scheme/host/port/path，剔除 query，避免
/// 启动器的一次性登录票据经日志落盘。
fn redacted_url_log(url: &Url) -> String {
    let Some(host) = url.host_str() else {
        return url.to_string();
    };
    let mut out = format!("{}://{}", url.scheme(), host);
    if let Some(port) = url.port() {
        out.push(':');
        out.push_str(&port.to_string());
    }
    out.push_str(url.path());
    out
}

/// 时间炸弹配置：到期时间、网络时间来源 URL 与过期提示文案。
///
/// 由 Cargo.toml 的 package.metadata.azurpilot.time-bomb 段解析而来；
/// 未启用时间炸弹时整体缺省（None）。
#[derive(Clone, Debug)]
struct TimeBombConfig {
    /// 到期时间：RFC 3339 解析为带固定时区的时间，网络时间不早于该值即过期。
    expires_at: DateTime<FixedOffset>,
    /// 用于获取"可信当前时间"的 URL，取其 HTTP Date 响应头判断。
    network_time_url: String,
    /// 过期后弹窗展示的提示文案。
    message: String,
}

#[cfg(target_os = "macos")]
fn tray_icon_for_platform() -> Image<'static> {
    info!("Loading macOS tray icon from embedded bytes...");
    let result = Image::from_bytes(MENUBAR_ICON_2X)
        .or_else(|_| {
            info!("2x icon failed, trying 1x...");
            Image::from_bytes(MENUBAR_ICON_1X)
        })
        .unwrap_or_else(|err| {
            error!(
                ?err,
                "Failed to load tray icon from embedded menubar icon bytes (2x and 1x)."
            );
            panic!("Failed to load tray icon from embedded menubar icon bytes: {err}");
        });
    info!("Tray icon loaded successfully");
    result
}

/// 加载 Windows 托盘图标（从内嵌 PNG 字节解码）。
///
/// # Panics
/// 图标字节解码失败时 panic——没有图标时托盘无法创建。
#[cfg(windows)]
fn tray_icon_for_platform() -> Image<'static> {
    Image::from_bytes(WINDOWS_TRAY_ICON).unwrap_or_else(|err| {
        error!(?err, "Failed to load tray icon from embedded icon bytes.");
        panic!("Failed to load tray icon from embedded icon bytes: {err}");
    })
}

fn time_bomb_config() -> Result<Option<TimeBombConfig>> {
    let Some(section) = cargo_toml_section("package.metadata.azurpilot.time-bomb") else {
        return Ok(None);
    };
    // enabled 字段缺省按 false 处理：解析不到就当作未启用时间炸弹。
    let enabled = cargo_toml_value(section, "enabled")
        .and_then(|value| value.parse::<bool>().ok())
        .unwrap_or(false);
    if !enabled {
        return Ok(None);
    }

    let expires_at = cargo_toml_value(section, "expires-at")
        .ok_or_else(|| anyhow!(t!("errors.time_bomb_not_configured")))?;
    let expires_at = DateTime::parse_from_rfc3339(&expires_at)
        .map_err(|err| anyhow!(t!("errors.time_bomb_format_error", error = err.to_string())))?;
    // network-time-url 与 message 均有内置默认值，缺省也能工作。
    let network_time_url = cargo_toml_value(section, "network-time-url")
        .unwrap_or_else(|| "https://www.gstatic.com/generate_204".to_owned());
    let message = cargo_toml_value(section, "message")
        .unwrap_or_else(|| t!("errors.time_bomb_expired").to_string());

    Ok(Some(TimeBombConfig {
        expires_at,
        network_time_url,
        message,
    }))
}

/// 在内嵌 Cargo.toml 文本中定位 `[section_name]` 段，返回段体文本
/// （到下一个段头或文件末尾为止）。找不到段时返回 None。
///
/// 采用手写查找而非完整 TOML 库：仅需读取一个已知段，避免额外依赖。
fn cargo_toml_section(section_name: &str) -> Option<&'static str> {
    let header = format!("[{section_name}]");
    let start = TIME_BOMB_CONFIG_SOURCE.find(&header)? + header.len();
    let rest = &TIME_BOMB_CONFIG_SOURCE[start..];
    let end = rest.find("\n[").unwrap_or(rest.len());
    Some(&rest[..end])
}

/// 在 TOML 段文本中按行查找 `key = value`，返回去掉两侧引号后的字符串值。
///
/// 只处理单行简单键值：`#` 之后视为注释；找不到 key 时返回 None。
fn cargo_toml_value(section: &str, key: &str) -> Option<String> {
    for line in section.lines() {
        let line = line
            .split_once('#')
            .map(|(left, _)| left)
            .unwrap_or(line)
            .trim();
        let Some((left, right)) = line.split_once('=') else {
            continue;
        };
        if left.trim() != key {
            continue;
        }
        let value = right.trim();
        return Some(
            value
                .strip_prefix('"')
                .and_then(|value| value.strip_suffix('"'))
                .unwrap_or(value)
                .to_owned(),
        );
    }
    None
}

/// 判断时间炸弹是否已过期。
///
/// # Returns
/// 已过期返回 Some(配置的提示文案)；未配置或未过期返回 Ok(None)。
///
/// # Errors
/// 配置解析或网络时间获取失败时返回 Err（调用方会告警并放行启动）。
fn time_bomb_expiration_message() -> Result<Option<String>> {
    let Some(config) = time_bomb_config()? else {
        return Ok(None);
    };
    let network_time = fetch_network_time(&config.network_time_url)?;
    if network_time >= config.expires_at.with_timezone(&Utc) {
        Ok(Some(config.message))
    } else {
        Ok(None)
    }
}

/// 从指定 URL 的 HTTP Date 响应头获取"可信"网络时间。
///
/// 直接读取响应头而非解析响应体，可复用任意轻量端点（如 gstatic 的
/// generate_204），无需依赖专门的授时服务。
///
/// # Errors
/// 请求失败、响应缺少 Date 头或 Date 头不是合法 RFC 2822 时间时返回 Err。
fn fetch_network_time(url: &str) -> Result<DateTime<Utc>> {
    // 5 秒超时并禁用系统代理：取的是响应头时间，必须直连目标服务器，
    // 避免代理故障拖慢启动或干扰结果。
    let client = http_client::Client::builder()
        .timeout(Duration::from_secs(5))
        .no_proxy()
        .build()?;
    let response = client.get(url).send()?.error_for_status()?;
    let date_header = response
        .headers()
        .get(DATE)
        .ok_or_else(|| anyhow!(t!("errors.network_time_missing")))?
        .to_str()?;
    Ok(DateTime::parse_from_rfc2822(date_header)?.with_timezone(&Utc))
}

/// 构造更新请求的公共 HTTP 头：伪装成 Chrome 浏览器并附带语言偏好，
/// 以通过 CDN/网关的默认访问规则。
fn launcher_arg_present(flags: &[&str]) -> bool {
    std::env::args().skip(1).any(|arg| {
        let arg = arg.to_ascii_lowercase();
        flags.iter().any(|flag| arg == *flag)
    })
}

/// 是否以"启动后最小化到托盘"模式启动。
fn start_minimized_arg_present() -> bool {
    launcher_arg_present(START_MINIMIZED_ARGS)
}

fn main() -> Result<()> {
    launcher::run()
}

fn initialize_logging() -> Result<WorkerGuard> {
    let log_dir = Path::new("log");
    let log_filename = today_launcher_log_filename();
    truncate_log_file(log_dir, &log_filename)?;
    // rolling::never 不做按时间/大小轮转，固定写当日文件（启动时已先截断）。
    let file_appender = tracing_appender::rolling::never(log_dir, log_filename);
    let (non_blocking_file, guard) = tracing_appender::non_blocking(file_appender);

    let file_layer = tracing_subscriber::fmt::layer()
        .with_writer(non_blocking_file)
        .with_ansi(false)
        .with_target(false)
        .with_filter(tracing::level_filters::LevelFilter::DEBUG);
    let stderr_layer = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_filter(tracing::level_filters::LevelFilter::DEBUG);

    tracing_subscriber::registry()
        .with(file_layer)
        .with(stderr_layer)
        .init();

    Ok(guard)
}

/// 确保日志目录存在并把日志文件截断为空（File::create 语义）。
/// 每次启动重新记录，避免单文件无限增长。
///
/// # Errors
/// 目录创建或文件创建失败时返回 Err。
fn truncate_log_file(log_dir: &Path, filename: &str) -> Result<()> {
    fs::create_dir_all(log_dir)?;
    let path = log_dir.join(filename);
    fs::File::create(&path)
        .with_context(|| format!("truncate launcher log file {}", path.display()))?;
    Ok(())
}

/// Tauri 命令：由注入的 window.saveAs 调用（见 page_load_injector）。
///
/// 前端传入文件名与 base64 编码的文件内容，此处解码后弹出系统"另存为"
/// 对话框并写盘。无返回值，失败仅记录日志。
#[tauri::command]
fn save_as(app_handle: tauri::AppHandle, filename: &str, data: &str) {
    match BASE64_STANDARD.decode(data) {
        // 解码成功：弹出系统"另存为"对话框；写盘在回调中完成，失败只记日志。
        Ok(decoded_data) => app_handle
            .dialog()
            .file()
            .set_file_name(filename)
            .save_file(move |path| {
                let result: Result<()> = (move || {
                    let file_path = path.as_ref().and_then(FilePath::as_path).ok_or_else(|| {
                        anyhow!(t!(
                            "errors.invalid_file_path",
                            path = format!("{:?}", &path)
                        ))
                    })?;
                    fs::write(file_path, &decoded_data)?;
                    info!("Saved file to {:?}", file_path);
                    Ok(())
                })();
                if let Err(e) = result {
                    error!("Failed to save file: {:?}", e);
                }
            }),
        Err(e) => {
            error!("Failed to decode file content: {:?}", e);
        }
    }
}

/// Tauri 命令：把今天的 GUI 日志（log/{日期}_gui.txt）另存到用户选择的位置。
/// 返回被保存的文件名；读取失败时返回错误字符串。
#[tauri::command]
fn download_today_gui_log(app_handle: tauri::AppHandle) -> std::result::Result<String, String> {
    download_log_file(app_handle, today_gui_log_filename(), "GUI")
}

/// Tauri 命令：把今天的启动器日志（log/{日期}_launcher.txt）另存到用户
/// 选择的位置。返回被保存的文件名；读取失败时返回错误字符串。
#[tauri::command]
fn download_today_launcher_log(
    app_handle: tauri::AppHandle,
) -> std::result::Result<String, String> {
    download_log_file(app_handle, today_launcher_log_filename(), "launcher")
}

/// 读取指定日志文件并弹出另存为对话框。
///
/// # Errors
/// 以 Err(String) 返回（前端直接展示）：获取工作目录或读取日志文件失败时
/// 携带本地化错误文案；保存对话框是异步的，写盘失败只记日志。
fn download_log_file(
    app_handle: tauri::AppHandle,
    filename: String,
    log_name: &str,
) -> std::result::Result<String, String> {
    let log_name = log_name.to_owned();
    let source_path = std::env::current_dir()
        .map_err(|e| e.to_string())?
        .join("log")
        .join(&filename);
    if !source_path.is_file() {
        return Err(t!(
            "errors.read_log_file",
            path = source_path.to_string_lossy().to_string(),
            error = "file not found".to_string()
        )
        .to_string());
    }

    app_handle
        .dialog()
        .file()
        .set_file_name(&filename)
        .save_file(move |path| {
            let log_name_for_save = log_name.clone();
            let source_path_for_save = source_path.clone();
            let result: Result<()> = (move || {
                let file_path = path.as_ref().and_then(FilePath::as_path).ok_or_else(|| {
                    anyhow!(t!(
                        "errors.invalid_file_path",
                        path = format!("{:?}", &path)
                    ))
                })?;
                let source = fs::File::open(&source_path_for_save)?;
                if file_path.canonicalize().is_ok_and(|target| {
                    source_path_for_save
                        .canonicalize()
                        .is_ok_and(|source| source == target)
                }) {
                    return Err(anyhow!("Log export must use a different destination"));
                }
                let parent = file_path.parent().context("Missing log export directory")?;
                let mut destination = tempfile::NamedTempFile::new_in(parent)?;
                write_redacted_log(std::io::BufReader::new(source), destination.as_file_mut())?;
                destination.persist(file_path)?;
                info!("Saved {} log to {:?}", log_name_for_save, file_path);
                Ok(())
            })();
            if let Err(e) = result {
                error!("Failed to save {} log: {:?}", log_name, e);
            }
        });

    Ok(filename)
}

/// Exports leave the source log intact, including older logs written before redaction.
fn write_redacted_log(
    source: impl std::io::BufRead,
    mut destination: impl std::io::Write,
) -> std::io::Result<()> {
    static CREDENTIAL_FIELD: std::sync::LazyLock<regex::bytes::Regex> = std::sync::LazyLock::new(
        || {
            regex::bytes::Regex::new(
            r#"(?i-u)\b(?:MirrorChyanCdk|mirror_chyan_cdk|cdk|Password|SSHUser|Authorization|(?:AP|ALAS)_WEBUI_TRUST_SECRET|access_token|refresh_token)["']?[ \t]*[:=][ \t]*"#,
        )
        .expect("valid credential field pattern")
        },
    );

    let mut source = source;
    let mut line = Vec::new();
    while source.read_until(b'\n', &mut line)? != 0 {
        if let Some(field) = CREDENTIAL_FIELD.find(&line) {
            destination.write_all(&line[..field.end()])?;
            destination.write_all(b"[REDACTED]")?;
            if line.ends_with(b"\r\n") {
                destination.write_all(b"\r\n")?;
            } else if line.ends_with(b"\n") {
                destination.write_all(b"\n")?;
            }
        } else {
            destination.write_all(&line)?;
        }
        line.clear();
    }
    Ok(())
}

/// 生成今天的 GUI 日志文件名（{日期}_gui.txt，日期取本地时区）。
fn today_gui_log_filename() -> String {
    format!("{}_gui.txt", Local::now().format("%Y-%m-%d"))
}

/// log 归档进度事件载荷：done/total 为已写入与总计字节数。
#[derive(Clone, serde::Serialize)]
struct LogArchiveProgress {
    done: u64,
    total: u64,
}

/// Tauri 命令：弹出 zip 另存为对话框（带过滤器与预填文件名），
/// 返回用户选择的目标路径；取消时返回 None。
///
/// # Errors
/// 对话框通道关闭时返回错误字符串。
#[tauri::command]
async fn prompt_log_archive_path(
    app_handle: tauri::AppHandle,
) -> std::result::Result<Option<String>, String> {
    let archive_name = format!("AzurPilot-log-{}.zip", Local::now().format("%Y-%m-%d"));
    let mut builder = app_handle.dialog().file();
    builder = builder.add_filter("ZIP", &["zip"]);
    builder = builder.set_file_name(&archive_name);
    // 默认定位到系统"下载"文件夹；获取失败时交给系统记忆的位置。
    if let Some(downloads) = dirs::download_dir() {
        builder = builder.set_directory(downloads);
    }
    let (sender, receiver) = std::sync::mpsc::channel();
    builder.save_file(move |path| {
        let _ = sender.send(path.map(|p| p.to_string()));
    });
    tauri::async_runtime::spawn_blocking(move || receiver.recv())
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

/// Tauri 命令：把 log 目录顶层文件打包为 zip 写入 target 路径。
/// 打包在后台线程执行，逐文件向 launcher 窗口发进度事件
/// （launcher://log-archive-progress，done/total 字节）。返回文件数。
///
/// # Errors
/// 日志目录缺失、目录扫描或 zip 写入失败时返回本地化错误字符串。
#[tauri::command]
async fn download_log_archive(
    app_handle: tauri::AppHandle,
    target: String,
) -> std::result::Result<usize, String> {
    let log_dir = std::env::current_dir()
        .map_err(|e| e.to_string())?
        .join("log");
    if !log_dir.is_dir() {
        return Err(t!(
            "errors.log_dir_missing",
            path = log_dir.to_string_lossy().to_string()
        )
        .to_string());
    }
    let mut files: Vec<(std::path::PathBuf, String, u64)> = Vec::new();
    for entry in std::fs::read_dir(&log_dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let size = entry.metadata().map_err(|e| e.to_string())?.len();
        files.push((path, entry.file_name().to_string_lossy().to_string(), size));
    }
    if files.is_empty() {
        return Err(t!(
            "errors.log_dir_missing",
            path = log_dir.to_string_lossy().to_string()
        )
        .to_string());
    }
    let total: u64 = files.iter().map(|(_, _, size)| *size).sum();
    let emitter = app_handle;
    tauri::async_runtime::spawn_blocking(move || {
        let target = std::path::Path::new(&target);
        let parent = target
            .parent()
            .ok_or_else(|| "Missing log export directory".to_owned())?;
        let mut output = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
        let mut zip = zip::ZipWriter::new(output.as_file_mut());
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        let mut done: u64 = 0;
        for (path, name, size) in &files {
            zip.start_file(name.clone(), options.clone())
                .map_err(|e| e.to_string())?;
            let source = fs::File::open(path).map_err(|e| e.to_string())?;
            write_redacted_log(std::io::BufReader::new(source), &mut zip)
                .map_err(|e| e.to_string())?;
            done += size;
            let _ = emitter.emit_to(
                "launcher",
                "launcher://log-archive-progress",
                LogArchiveProgress { done, total },
            );
        }
        zip.finish().map_err(|e| e.to_string())?;
        output.persist(target).map_err(|e| e.to_string())?;
        if let Err(e) = reveal_in_file_manager(target) {
            warn!("Failed to reveal log archive: {:?}", e);
        }
        Ok(files.len())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 在系统文件管理器中定位指定文件（Windows 资源管理器选中、macOS 访达
/// 显示、Linux 打开所在目录）。失败仅由调用方记录，不影响保存结果。
fn reveal_in_file_manager(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(target_os = "windows")]
    {
        use std::process::Command;
        // explorer /select 需要反斜杠路径；"/select," 与路径作为一个参数传入。
        Command::new("explorer")
            .arg(format!(
                "/select,{}",
                path.to_string_lossy().replace('/', "\\")
            ))
            .spawn()?;
    }
    #[cfg(target_os = "macos")]
    {
        use std::process::Command;
        Command::new("open")
            .args(["-R", &path.to_string_lossy()])
            .spawn()?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        use std::process::Command;
        if let Some(parent) = path.parent() {
            Command::new("xdg-open").arg(parent).spawn()?;
        }
    }
    Ok(())
}

/// 生成今天的启动器日志文件名（{日期}_launcher.txt，日期取本地时区）。
fn today_launcher_log_filename() -> String {
    format!("{}_launcher.txt", Local::now().format("%Y-%m-%d"))
}

/// Tauri 命令：隐藏主窗口并最小化到托盘（自定义标题栏的"托盘化"按钮与
/// 关闭选择菜单的"最小化到托盘"选项均调用此命令）。
#[tauri::command]
fn window_hide(app_handle: tauri::AppHandle) -> tauri::Result<()> {
    minimize_main_window_to_tray(&app_handle);
    Ok(())
}

/// Tauri 命令：最小化窗口到任务栏（splash 与标题栏的最小化按钮调用）。
#[tauri::command]
fn window_minimize(window: WebviewWindow) -> tauri::Result<()> {
    minimize_window(&window)
}

/// Tauri 命令：切换窗口最大化/还原状态。
/// 返回切换后是否处于最大化，供标题栏按钮同步图标。
#[tauri::command]
fn window_toggle_maximize(window: WebviewWindow) -> tauri::Result<bool> {
    if window.is_maximized()? {
        window.unmaximize()?;
        Ok(false)
    } else {
        window.maximize()?;
        Ok(true)
    }
}

/// Tauri 命令：关闭窗口（splash 的关闭按钮调用；主窗口的关闭行为由
/// RunEvent::WindowEvent 的 CloseRequested 分支按平台处理）。
#[tauri::command]
fn window_close(window: WebviewWindow) -> tauri::Result<()> {
    window.close()
}

/// Tauri 命令：用户在关闭选择菜单确认退出时调用——置位放行标志并以
/// 退出码 0 结束应用，使 ExitRequested 分支放行真正的关停（含终止后端）。
#[tauri::command]
fn window_exit_application(app_handle: tauri::AppHandle) -> Result<(), String> {
    app_handle
        .state::<Arc<launcher::Launcher>>()
        .exit()
        .map_err(|e| e.to_string())
}

/// Tauri 命令：按 CSS 像素内容尺寸调整当前窗口大小（崩溃报告窗自适应高度）。
///
/// 前端测量内容区实际高度后传入逻辑像素尺寸，这里按窗口 DPI 换算为物理像素，
/// 使无边框弹窗高度精确贴合内容，而不是固定一个大尺寸留下空白。
#[tauri::command]
fn window_fit_content(window: WebviewWindow, width: u32, height: u32) -> tauri::Result<()> {
    use tauri::LogicalSize;
    // LogicalSize 由 Tauri 按窗口当前 DPI 自动换算为物理像素。
    window.set_size(LogicalSize::new(width, height))
}

/// Tauri 命令：开始拖动窗口（标题栏拖拽区与 splash 拖拽区调用）。
#[tauri::command]
fn window_start_dragging(window: WebviewWindow) -> tauri::Result<()> {
    window.start_dragging()
}

/// Tauri 命令：查询窗口当前是否处于最大化（标题栏按钮同步图标用）。
#[tauri::command]
fn window_is_maximized(window: WebviewWindow) -> tauri::Result<bool> {
    window.is_maximized()
}

/// Tauri 命令：错误页面的"重试连接"按钮（含每秒自动重试）调用。
///
/// 在阻塞线程中等待后端端口恢复可达，随后换发免密令牌并导航过去；
/// 超时未恢复返回 Ok(false)（前端提示"仍然失败"），恢复并成功导航返回
/// Ok(true)。
///
/// # Errors
/// 以 Err(String) 返回：阻塞任务失败、URL 解析或导航失败时携带错误信息。
#[tauri::command]
async fn retry_backend_connection(
    window: WebviewWindow,
    controller: State<'_, Arc<launcher::Launcher>>,
) -> std::result::Result<bool, String> {
    // main 与独立连接弹窗窗口均可发起重试；capabilities 已限定本地窗口。
    if window.label() != "main" && window.label() != "connection" {
        warn!("Rejected backend retry from window '{}'", window.label());
        return Err(t!("launcher.forbidden").to_string());
    }
    let port = controller.port();
    let task = controller.snapshot().task_id;
    // 等待与换发免密令牌均含阻塞调用，统一放在阻塞线程中执行。
    let navigation_controller = controller.inner().clone();
    let target_url = tauri::async_runtime::spawn_blocking(move || {
        if wait_for_backend_connection(port, BACKEND_NAVIGATION_TIMEOUT).is_err() {
            return None;
        }
        Some(navigation_controller.webui_url())
    })
    .await
    .map_err(|e| {
        error!("Backend retry task failed: {e:?}");
        e.to_string()
    })?;

    let Some(target_url) = target_url else {
        return Ok(false);
    };

    if controller.snapshot().task_id != task || !controller.snapshot().backend_running {
        return Ok(false);
    }
    let url = Url::parse(&target_url).map_err(|e| e.to_string())?;
    // 无论由哪个窗口发起，导航回 WebUI 的都是 main 窗口。
    let target = if window.label() == "main" {
        Some(window.clone())
    } else {
        window.app_handle().get_webview_window("main")
    };
    let Some(target) = target else {
        return Ok(false);
    };
    target.navigate(url).map_err(|e| {
        error!("Failed to navigate to reconnected backend: {e:?}");
        e.to_string()
    })?;
    // 后端已恢复：连接错误独立弹窗随之关闭（弹窗窗口自身调用时亦然）。
    crate::native_dialog::close_connection_dialog(window.app_handle());
    Ok(true)
}

/// 页面加载完成回调：向主窗口页面注入启动器辅助 JS。
///
/// 注入内容（一个幂等的 IIFE）：阻止浏览器历史后退；把 window.saveAs
/// 覆盖为"经 FileReader 转 base64 后调用 Tauri save_as 命令"的版本；并
/// 拼入自定义标题栏脚本（macOS 除外，见 main_window_titlebar_injection_script）。
fn page_load_injector(webview: WebviewWindow, payload: PageLoadPayload<'_>) {
    // 只在加载完成（Finished）时注入：开始加载阶段文档尚未就绪，注入无效。
    if payload.event() == PageLoadEvent::Finished {
        info!(
            "Injecting saveFile function to loaded page: {}",
            redacted_url_log(payload.url())
        );
        let injected_js = r#"
if (!window.azurpilot_launcher_injected) {
    window.azurpilot_launcher_injected = true;
    (function () {
        // Prevent going back
        history.pushState(null, document.title, location.href);
        window.addEventListener('popstate', event => {
            history.pushState(null, document.title, location.href);
        });
        // Overwrite original saveAs function
        window.saveAs = function (blob, filename) {
            const reader = new FileReader();
            reader.onload = async () => {
                const data = reader.result.split(',')[1];
                console.log(data);
                const tauriInvoke =
                    (window.__TAURI__ && window.__TAURI__.core && window.__TAURI__.core.invoke)
                    || (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke);
                if (typeof tauriInvoke === 'function') {
                    tauriInvoke('save_as', { filename, data });
                }
            };
            reader.readAsDataURL(blob);
        };
__AZURPILOT_TITLEBAR_SCRIPT__
__AZURPILOT_FILE_BRIDGE_SCRIPT__
    })();
}
"#
        .replace(
            "__AZURPILOT_TITLEBAR_SCRIPT__",
            &main_window_titlebar_injection_script(),
        )
        .replace(
            "__AZURPILOT_FILE_BRIDGE_SCRIPT__",
            &webui_file_bridge::webui_file_bridge_script(),
        );
        // 注入失败不影响页面本身功能，仅记录日志。
        if let Err(e) = webview.eval(&injected_js) {
            error!("Failed to inject JS to webview: {:?}", e);
        }
    }
}

fn backend_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/")
}

#[cfg(test)]
mod tests {
    #[test]
    fn log_export_removes_legacy_credentials_and_preserves_other_lines() {
        let input = b"INFO MirrorChyanCdk: fixture-key\r\nINFO useMirrorChyan: true\r\nWARN request?cdk=fixture-query\nWARN Authorization: Bearer fixture-token";
        let mut output = Vec::new();
        super::write_redacted_log(&input[..], &mut output).unwrap();
        assert_eq!(
            output,
            b"INFO MirrorChyanCdk: [REDACTED]\r\nINFO useMirrorChyan: true\r\nWARN request?cdk=[REDACTED]\nWARN Authorization: [REDACTED]"
        );
    }

    use super::*;
    use tempfile::Builder as TempDirBuilder;

    /// 时间炸弹段 enabled 时应能解析出配置（且与 enabled 值一致）。
    #[test]
    fn test_time_bomb_config_parses_when_enabled() {
        let section =
            cargo_toml_section("package.metadata.azurpilot.time-bomb").expect("section exists");
        let enabled = cargo_toml_value(section, "enabled").as_deref() == Some("true");
        let config = time_bomb_config().expect("time bomb config parses");
        assert_eq!(config.is_some(), enabled);
    }

    /// cargo_toml_value 应能读到 expires-at 与中文 message 字段。
    #[test]
    fn test_cargo_toml_value_reads_time_bomb_fields() {
        let section =
            cargo_toml_section("package.metadata.azurpilot.time-bomb").expect("section exists");
        assert!(cargo_toml_value(section, "expires-at").is_some());
        assert_eq!(
            Some("测试已结束，请安装正式版".to_owned()),
            cargo_toml_value(section, "message")
        );
    }

    /// 截断日志文件应把已存在的旧内容清空。
    #[test]
    fn test_truncate_log_file_replaces_existing_contents() {
        let temp_dir = TempDirBuilder::new()
            .prefix("launcher-log-truncate-test-")
            .tempdir()
            .expect("create temporary log directory");
        let filename = "launcher.txt";
        let path = temp_dir.path().join(filename);
        fs::write(&path, "old launcher log").expect("write old log");

        truncate_log_file(temp_dir.path(), filename).expect("truncate launcher log");

        assert_eq!(fs::read(&path).expect("read truncated log"), b"");
    }
}
