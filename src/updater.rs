//! 启动器自更新：清单检查与显式更新分离，保留平台替换和下载校验。
use crate::{http_client::Client, progress, setup::SplashUpdate};
use anyhow::{anyhow, bail, Context, Result};
use backon::{BackoffBuilder, ExponentialBackoff, ExponentialBuilder};
use reqwest::{
    header::{
        HeaderMap, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, CONTENT_RANGE, RANGE, RETRY_AFTER,
        USER_AGENT,
    },
    StatusCode,
};
use rust_i18n::t;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};
use tauri::Url;
use tempfile::Builder as TempDirBuilder;

/// 启动器更新清单官方 URL：编译期由构建脚本经环境变量注入。
pub(crate) const LAUNCHER_UPDATE_URL: &str = env!("LAUNCHER_UPDATE_URL");
/// 国内优化的更新清单 URL：编译期由构建脚本注入，更新检查优先使用。
pub(crate) const LAUNCHER_UPDATE_CN_URL: &str = env!("LAUNCHER_UPDATE_CN_URL");
/// 构建脚本是否显式覆盖了官方入口；覆盖时保持单源，不再走国内入口优先。
const LAUNCHER_UPDATE_URL_CUSTOM: &str = env!("AZURPILOT_LAUNCHER_UPDATE_URL_CUSTOM");
const MIRROR_CHYAN_UPDATE_API: &str =
    "https://mirrorchyan.com/api/resources/AzurPilotLauncherUpdater/latest";
/// 存在该环境变量时跳过启动器更新检查（自更新重启后的新一轮启动会带上）。
const LAUNCHER_UPDATE_SKIP_ENV: &str = "AZURPILOT_SKIP_LAUNCHER_UPDATE";
/// 迷你版启动器的版本号：迷你版即使已是"最新"也必须升级到正式版。
const MINI_LAUNCHER_VERSION: &str = "0.0.1";
/// 下载更新载荷所需的 mTLS 客户端身份（PEM），构建脚本生成后内嵌；
/// 空内容表示未配置 mTLS。
const LAUNCHER_UPDATE_MTLS_IDENTITY: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/launcher_mtls_identity.pem"));
/// 更新请求使用的浏览器 User-Agent，附带 AZURPILOT_LAUNCHER_UPDATE 标识
/// 便于服务端识别流量来源。
const LAUNCHER_UPDATE_BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/125.0.0.0 Safari/537.36 AZURPILOT_LAUNCHER_UPDATE/2.0.4";
/// 并行下载更新载荷的最大连接数。
const LAUNCHER_UPDATE_MAX_CONNECTIONS: usize = 8;
/// 并行分片的最小字节数：载荷不足单片时退回单连接顺序下载。
const LAUNCHER_UPDATE_MIN_CHUNK_BYTES: u64 = 1024 * 1024;
/// 非限流的临时错误（timeout / 连接重置 / 5xx / 4xx）在同一源内只重试一次，
/// 随后立即交给下载源回退到下一个地址；429 限流仍按 Retry-After 等待。
const LAUNCHER_UPDATE_MAX_TRANSIENT_RETRIES: usize = 1;
const LAUNCHER_UPDATE_MAX_RETRY_DELAY: Duration = Duration::from_secs(60);
/// 更新下载占用 splash 进度条的起始百分比（8 之前留给更新前的检查）。
const LAUNCHER_UPDATE_DOWNLOAD_PROGRESS_START: u8 = 8;
/// 更新下载占用 splash 进度条的结束百分比（88 之后留给校验与重启）。
const LAUNCHER_UPDATE_DOWNLOAD_PROGRESS_END: u8 = 88;
/// Windows 专用：存在该环境变量表示当前进程由更新助手拉起，启动时不
/// 附着父进程控制台（读取后立即删除，避免传递给子进程）。
#[cfg(windows)]
pub(crate) const LAUNCHER_UPDATE_NO_CONSOLE_ENV: &str = "AZURPILOT_NO_ATTACH_CONSOLE";
/// Windows 专用：更新助手模式的命令行标记，后跟目标 exe 路径与载荷路径。
#[cfg(windows)]
const LAUNCHER_UPDATE_APPLY_ARG: &str = "--apply-launcher-update";
#[derive(Debug, Deserialize)]
struct LauncherUpdateManifest {
    /// 清单声明的最新启动器版本。
    version: String,
    /// 平台标识（如 windows-x86_64）到对应载荷的映射，含各下载地址与摘要。
    platforms: HashMap<String, LauncherUpdatePlatform>,
    /// 更新说明；同时兼容 `changelog` / `release_notes` / `update_notes` 写法。
    #[serde(default, alias = "changelog", alias = "release_notes", alias = "update_notes")]
    notes: Option<String>,
    /// 金丝雀通道载荷；与顶层正式版结构一致，缺失表示尚无金丝雀构建。
    #[serde(default)]
    canary: Option<LauncherUpdateChannelManifest>,
    #[serde(default)]
    runtime: Option<serde_json::Value>,
}

/// 金丝雀通道的版本、更新说明与平台载荷，结构同清单顶层的正式版字段。
#[derive(Debug, Deserialize)]
struct LauncherUpdateChannelManifest {
    /// 金丝雀版本号（提交哈希+UTC 时间戳，如 `3.0.3-canary.a5913db0.20261026100000`）。
    version: String,
    /// 平台标识到对应载荷的映射。
    platforms: HashMap<String, LauncherUpdatePlatform>,
    /// 金丝雀更新说明；字段缺失时为 None。
    #[serde(default, alias = "changelog", alias = "release_notes", alias = "update_notes")]
    notes: Option<String>,
}

/// 更新通道：正式版走清单顶层字段，金丝雀版走 `canary` 字段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) enum UpdateChannel {
    /// 正式版（默认）。
    #[default]
    Stable,
    /// 金丝雀版：获取每次 main 分支构建的产物。
    Canary,
}

/// 更新下载源：决定载荷下载地址的尝试顺序；清单始终从官方域名拉取，
/// 一份 json 包含全部源地址（EdgeOne / CNB / GitCode / Cloudflare / GitHub）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub(crate) enum UpdateSource {
    /// 自动（默认）：CNB 与 GitCode 随机选一个优先，另一个兜底；
    /// 再随机选 Cloudflare 或 EdgeOne 兜底，不可用则用另一个；最后 GitHub。
    #[default]
    Auto,
    /// EdgeOne：launcher-download.azurpilot.com。
    Official,
    /// GitHub Release（海外）。
    Github,
    /// Cloudflare CDN 国际源。
    Cloudflare,
    /// CNB Release 真实直链。
    Cnb,
    /// GitCode Release 真实直链。
    Gitcode,
    /// Mirror 酱正式版载荷，失败时按自动顺序回退。
    MirrorChyan,
}

impl UpdateSource {
    /// 按下载源返回载荷 URL 的尝试顺序。
    fn order_payload_urls<'a>(
        self,
        url: &'a str,
        github_url: Option<&'a str>,
        cloudflare_url: Option<&'a str>,
        cnb_url: Option<&'a str>,
        gitcode_url: Option<&'a str>,
    ) -> Vec<&'a str> {
        let github = github_url.filter(|candidate| *candidate != url);
        let cloudflare = cloudflare_url.filter(|candidate| *candidate != url);
        let cnb = cnb_url.filter(|candidate| *candidate != url);
        let gitcode = gitcode_url.filter(|candidate| *candidate != url);
        let mut ordered: Vec<&'a str> = Vec::new();
        let mut push = |candidate: Option<&'a str>| {
            if let Some(value) = candidate {
                if !ordered.contains(&value) {
                    ordered.push(value);
                }
            }
        };
        match self {
            UpdateSource::Official => {
                push(Some(url));
                push(github);
                push(cloudflare);
                push(cnb);
                push(gitcode);
            }
            UpdateSource::Github => {
                push(github);
                push(Some(url));
                push(cloudflare);
                push(cnb);
                push(gitcode);
            }
            UpdateSource::Cloudflare => {
                push(cloudflare);
                push(Some(url));
                push(github);
                push(cnb);
                push(gitcode);
            }
            UpdateSource::Cnb => {
                push(cnb);
                push(gitcode);
                push(Some(url));
                push(cloudflare);
                push(github);
            }
            UpdateSource::Gitcode => {
                push(gitcode);
                push(cnb);
                push(Some(url));
                push(cloudflare);
                push(github);
            }
            UpdateSource::Auto | UpdateSource::MirrorChyan => {
                // 固定优先级：Cloudflare → CNB → GitCode → EdgeOne → GitHub。
                // 4xx/5xx、timeout、连接重置等错误在单源内快速失败后即回退下一源。
                push(cloudflare);
                push(cnb);
                push(gitcode);
                push(Some(url));
                push(github);
            }
        }
        ordered
    }
}

/// 单个平台的更新载荷信息。
#[derive(Clone, Debug, Deserialize)]
struct LauncherUpdatePlatform {
    /// 载荷下载 URL（清单公开，载荷本身需 mTLS）。
    url: String,
    /// GitHub Release 的同一份载荷；兼容没有此字段的旧清单。
    #[serde(default)]
    github_url: Option<String>,
    /// Cloudflare CDN 的同一份载荷；兼容没有此字段的旧清单。
    #[serde(default)]
    cloudflare_url: Option<String>,
    /// CNB Release 真实直链；兼容没有此字段的旧清单。
    #[serde(default)]
    cnb_url: Option<String>,
    /// GitCode Release 真实直链；兼容没有此字段的旧清单。
    #[serde(default)]
    gitcode_url: Option<String>,
    /// 载荷的 SHA-256 十六进制摘要，下载后用于完整性校验。
    sha256: String,
}

/// 并行下载的一个字节区间（闭区间 [start, end]）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct LauncherUpdateByteRange {
    /// 区间起始字节偏移（含）。
    start: u64,
    /// 区间结束字节偏移（含）。
    end: u64,
}

/// 可恢复的 HTTP/断流错误；磁盘和协议校验错误不会被包装成此类型。
#[derive(Debug)]
struct LauncherUpdateDownloadRetry {
    reason: String,
    rate_limited: bool,
    retry_after: Option<Duration>,
}

impl std::fmt::Display for LauncherUpdateDownloadRetry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.reason)
    }
}

impl std::error::Error for LauncherUpdateDownloadRetry {}

struct LauncherUpdateRetryState {
    backoff: ExponentialBackoff,
    transient_retries: usize,
}

impl LauncherUpdateRetryState {
    fn new() -> Self {
        Self {
            backoff: ExponentialBuilder::default()
                .with_jitter()
                .without_max_times()
                .build(),
            transient_retries: 0,
        }
    }

    fn retry_delay(&mut self, error: &anyhow::Error) -> Option<Duration> {
        let retry = error.downcast_ref::<LauncherUpdateDownloadRetry>()?;
        if !retry.rate_limited {
            if self.transient_retries >= LAUNCHER_UPDATE_MAX_TRANSIENT_RETRIES {
                return None;
            }
            self.transient_retries += 1;
        }
        let backoff = self.backoff.next()?.min(LAUNCHER_UPDATE_MAX_RETRY_DELAY);
        Some(backoff.max(retry.retry_after.unwrap_or_default()))
    }
}

/// 支持 Retry-After 的秒数与 HTTP-date 两种格式。异常超长等待最多一天，
/// 避免不可信响应溢出 Instant；整个等待始终可以取消。
fn launcher_update_retry_after(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    let delay = if let Ok(seconds) = value.parse::<u64>() {
        Duration::from_secs(seconds)
    } else {
        httpdate::parse_http_date(value)
            .ok()?
            .duration_since(now)
            .unwrap_or_default()
    };
    Some(delay.min(Duration::from_secs(24 * 60 * 60)))
}

fn launcher_update_download_request(
    client: &Client,
    url: &str,
    range: Option<&str>,
    cancel: &AtomicBool,
) -> Result<crate::http_client::Response> {
    let mut request = client.get(url);
    if let Some(range) = range {
        request = request.header(RANGE, range);
    }
    let response = crate::cancel::request(request, cancel).map_err(|error| {
        let error = redact_reqwest_error_url(error);
        if error.downcast_ref::<reqwest::Error>().is_some_and(|error| {
            error.is_timeout() || error.is_connect() || error.is_request() || error.is_body()
        }) {
            anyhow::Error::new(LauncherUpdateDownloadRetry {
                reason: format!("{error:#}"),
                rate_limited: false,
                retry_after: None,
            })
        } else {
            error
        }
    })?;
    let status = response.status();
    if status == StatusCode::TOO_MANY_REQUESTS
        || status == StatusCode::REQUEST_TIMEOUT
        || status.is_server_error()
    {
        return Err(LauncherUpdateDownloadRetry {
            reason: format!("launcher update download returned HTTP {status}"),
            rate_limited: status == StatusCode::TOO_MANY_REQUESTS,
            retry_after: launcher_update_retry_after(response.headers(), SystemTime::now()),
        }
        .into());
    }
    Ok(response.error_for_status()?)
}

/// 探测和单连接请求也先退避重试；每 100ms 检查取消，不阻塞退出。
fn launcher_update_download_request_with_retry(
    client: &Client,
    url: &str,
    range: Option<&str>,
    cancel: &AtomicBool,
) -> Result<crate::http_client::Response> {
    let mut retry = LauncherUpdateRetryState::new();
    loop {
        match launcher_update_download_request(client, url, range, cancel) {
            Ok(response) => return Ok(response),
            Err(error) => {
                crate::launcher::ensure_not_cancelled(cancel)?;
                let Some(delay) = retry.retry_delay(&error) else {
                    return Err(error);
                };
                tracing::warn!("Retrying launcher update request in {delay:?}: {error:#}");
                let started_at = Instant::now();
                while started_at.elapsed() < delay {
                    crate::launcher::ensure_not_cancelled(cancel)?;
                    thread::sleep(
                        delay
                            .saturating_sub(started_at.elapsed())
                            .min(Duration::from_millis(100)),
                    );
                }
            }
        }
    }
}

fn launcher_update_browser_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        USER_AGENT,
        HeaderValue::from_static(LAUNCHER_UPDATE_BROWSER_UA),
    );
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("application/octet-stream,application/json,text/plain,*/*;q=0.8"),
    );
    headers.insert(
        ACCEPT_LANGUAGE,
        HeaderValue::from_static("zh-CN,zh;q=0.9,en;q=0.8"),
    );
    headers
}

/// 构造启动器更新专用的 reqwest 阻塞客户端。
///
/// # Errors
/// 客户端构建失败（如 mTLS 身份解析出错）时返回 Err。
fn launcher_update_http_client(
    timeout: Option<Duration>,
    with_mtls_identity: bool,
) -> Result<Client> {
    // 15 秒连接超时兜底；整体超时由调用方按用途传入。
    let mut builder = Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .no_proxy()
        .default_headers(launcher_update_browser_headers());
    // 仅请求更新载荷时携带 mTLS 身份；清单是公开数据，无需证书。
    if with_mtls_identity && !LAUNCHER_UPDATE_MTLS_IDENTITY.is_empty() {
        builder = builder.identity_pem(LAUNCHER_UPDATE_MTLS_IDENTITY)?;
    }
    // 载荷总时限 15 分钟；任务取消会立即停止文件写入，不等待 socket 超时。
    builder = match timeout {
        Some(timeout) => builder.timeout(timeout),
        None => builder.timeout(Duration::from_secs(15 * 60)),
    };
    Ok(builder.build()?)
}

/// 更新检查的清单地址顺序。
///
/// 默认国内优化入口优先、官方入口回退；构建时显式覆盖官方入口时保持单源语义，
/// 不再访问国内入口，避免覆盖配置被意外绕过。
fn launcher_update_manifest_urls() -> Vec<&'static str> {
    if LAUNCHER_UPDATE_URL_CUSTOM == "1" {
        return vec![LAUNCHER_UPDATE_URL];
    }
    let mut urls = vec![LAUNCHER_UPDATE_CN_URL];
    if LAUNCHER_UPDATE_URL != LAUNCHER_UPDATE_CN_URL {
        urls.push(LAUNCHER_UPDATE_URL);
    }
    urls
}

/// 按内置地址顺序获取清单；首个可用入口即返回，全部失败时汇总各入口错误。
/// 传输层在读取清单前即提供 QUIC 与重置恢复。
///
/// # Errors
/// 所有入口均请求失败、非 2xx 或 JSON 解析失败时返回 Err；任务取消时立即返回。
fn fetch_launcher_update_manifest(
    client: &Client,
    cancel: &Arc<AtomicBool>,
) -> Result<LauncherUpdateManifest> {
    fetch_launcher_update_manifest_from_urls(client, &launcher_update_manifest_urls(), cancel)
}

/// 按给定地址顺序获取清单，首个成功即返回；失败地址的错误逐条记录后回退下一地址。
///
/// # Errors
/// 每个地址都请求或解析失败时返回汇总错误；循环中检查取消标志。
fn fetch_launcher_update_manifest_from_urls(
    client: &Client,
    urls: &[&str],
    cancel: &Arc<AtomicBool>,
) -> Result<LauncherUpdateManifest> {
    if urls.is_empty() {
        bail!("no launcher update manifest entry configured");
    }
    let mut errors = Vec::new();
    for url in urls {
        crate::launcher::ensure_not_cancelled(cancel)?;
        match fetch_launcher_update_manifest_from_url(client, url, cancel) {
            Ok(manifest) => return Ok(manifest),
            Err(error) => {
                tracing::warn!("Launcher update manifest {url}: {error:#}");
                errors.push(format!("{url}: {error:#}"));
            }
        }
    }
    crate::launcher::ensure_not_cancelled(cancel)?;
    bail!("{}", errors.join("; "))
}

/// 从单个 URL 拉取并解析启动器更新清单 JSON。
///
/// # Errors
/// 请求失败、非 2xx 状态、读取响应体或 JSON 解析任一步失败时返回 Err。
fn fetch_launcher_update_manifest_from_url(
    client: &Client,
    url: &str,
    cancel: &Arc<AtomicBool>,
) -> Result<LauncherUpdateManifest> {
    let bytes = crate::http_client::read_limited(client.get(url), 1024 * 1024, cancel.clone())?;
    serde_json::from_slice(&bytes)
        .with_context(|| format!("parse launcher update manifest from {url}"))
}

/// 判断给定版本号是否为迷你版启动器（仅版本 0.0.1，忽略 v 前缀）。
fn launcher_version_is_mini(version: &str) -> bool {
    version.strip_prefix('v').unwrap_or(version) == MINI_LAUNCHER_VERSION
}

/// 仅检查清单与当前平台载荷；发现新版返回待用户确认的更新信息。
/// 检查失败阻止启动；下载、校验与替换由 install_update 单独执行。
///
/// `channel` 决定读取清单的哪一组版本与载荷：正式版走顶层字段，
/// 金丝雀版走 `canary` 字段（缺失视为暂无构建，等同“已是最新”）。
pub(crate) fn check_update(
    cancel: &Arc<AtomicBool>,
    channel: UpdateChannel,
    mirror_chyan_cdk: Option<&str>,
) -> Result<Option<AvailableUpdate>> {
    crate::launcher::ensure_not_cancelled(cancel)?;
    // 自更新重启后的新一轮启动带有跳过标记：取下标记并直接放行。
    if std::env::var_os(LAUNCHER_UPDATE_SKIP_ENV).is_some() {
        tracing::info!("Skipping launcher update check after restart");
        std::env::remove_var(LAUNCHER_UPDATE_SKIP_ENV);
        return Ok(None);
    }

    // 当前版本、迷你版标记与平台标识共同决定检查结果与下载载荷。
    let current_version = env!("CARGO_PKG_VERSION");
    let platform_key = launcher_update_platform_key();
    let manifest_client = match launcher_update_http_client(Some(Duration::from_secs(10)), false) {
        Ok(client) => client,
        Err(err) => {
            tracing::warn!("Unable to create launcher update client: {err:#}");
            return Err(anyhow!(t!(
                "launcher_update.check_failed",
                error = format!("{err:#}")
            )));
        }
    };
    let manifest_result = fetch_launcher_update_manifest(&manifest_client, cancel);
    crate::launcher::ensure_not_cancelled(cancel)?;
    if let Ok(manifest) = &manifest_result {
        if let Some(runtime) = manifest.runtime.clone() {
            if let Err(error) =
                crate::components::remember_manifest(&crate::setup::azurpilot_repo_dir(), runtime)
            {
                tracing::warn!("Unable to cache runtime file manifest: {error:#}");
            }
        }
    }
    // 正式版的版本号一律以 Mirror 酱 `/latest` 的 `version_name` 为准，与
    // 「更新下载源」选择无关：版本检查只读 version_name，不依赖 CDK；
    // 请求失败、CDK 错误、平台无包或未返回载荷时回退官方清单，不阻塞启动，
    // 下载仍按用户选择的更新源执行。
    let mirror_platform = mirror_chyan_platform(platform_key);
    let use_mirror_check = channel == UpdateChannel::Stable
        && LAUNCHER_UPDATE_URL_CUSTOM != "1"
        && mirror_platform.is_some();
    if use_mirror_check {
        if let Some(platform) = mirror_platform {
            match fetch_mirror_chyan_latest(platform, mirror_chyan_cdk, cancel) {
                Ok(mirror) => {
                    return select_update_with_mirror(
                        manifest_result.as_ref().ok(),
                        &mirror,
                        current_version,
                        channel,
                        platform_key,
                    );
                }
                Err(error) => {
                    crate::launcher::ensure_not_cancelled(cancel)?;
                    tracing::warn!("MirrorChyan launcher version check failed: {error:#}");
                }
            }
        }
    }
    let manifest = match manifest_result {
        Ok(manifest) => manifest,
        Err(err) => {
            return Err(anyhow!(t!(
                "launcher_update.check_failed",
                error = format!("{err:#}")
            )));
        }
    };
    select_launcher_update(&manifest, current_version, channel, platform_key)
}

/// 合并 Mirror 酱版本检查结果与官方清单：
/// - 清单版本不低于 Mirror 酱版本时沿用清单（保持载荷镜像地址与更新说明）；
/// - Mirror 酱版本更新时使用其 version_name 与返回的下载地址/摘要；
/// - Mirror 酱报告有新版本但未返回可用载荷（如未填 CDK）时回退到清单。
fn select_update_with_mirror(
    manifest: Option<&LauncherUpdateManifest>,
    mirror: &MirrorChyanPayload,
    current_version: &str,
    channel: UpdateChannel,
    platform_key: &str,
) -> Result<Option<AvailableUpdate>> {
    let mirror_version = mirror
        .version_name
        .strip_prefix('v')
        .unwrap_or(&mirror.version_name);
    if let Some(manifest) = manifest {
        let manifest_version = manifest
            .version
            .strip_prefix('v')
            .unwrap_or(&manifest.version);
        let manifest_wins = manifest_version == mirror_version
            || launcher_version_is_newer(mirror_version, manifest_version, UpdateChannel::Stable)
                == Some(true);
        if manifest_wins {
            return select_launcher_update(manifest, current_version, channel, platform_key);
        }
    }
    let Some(newer) =
        launcher_version_is_newer(current_version, mirror_version, UpdateChannel::Stable)
    else {
        return Err(anyhow!(t!(
            "launcher_update.invalid_manifest_version",
            version = mirror_version.to_string()
        )));
    };
    if !newer {
        tracing::info!(
            "Launcher is up to date according to MirrorChyan: current={}, latest={}",
            current_version,
            mirror_version
        );
        if launcher_version_is_mini(current_version) {
            return Err(anyhow!(t!(
                "launcher_update.mini_update_missing",
                current = current_version,
                latest = mirror_version.to_string()
            )));
        }
        return Ok(None);
    }
    match mirror_chyan_update_payload(mirror, platform_key) {
        Ok(payload) => Ok(Some(AvailableUpdate {
            version: mirror_version.to_string(),
            notes: mirror_chyan_release_note(mirror),
            payload,
            channel: UpdateChannel::Stable,
            mirror_chyan_payload: true,
        })),
        Err(error) => {
            if let Some(manifest) = manifest {
                tracing::warn!(
                    "MirrorChyan reports newer launcher version {} but payload is unusable ({error:#}); falling back to manifest",
                    mirror_version
                );
                select_launcher_update(manifest, current_version, channel, platform_key)
            } else {
                Err(error)
            }
        }
    }
}

fn mirror_chyan_update_payload(
    mirror: &MirrorChyanPayload,
    platform_key: &str,
) -> Result<LauncherUpdatePlatform> {
    if mirror_chyan_platform(platform_key).is_none() {
        bail!("MirrorChyan has no platform mapping for {platform_key}");
    }
    if mirror
        .update_type
        .as_deref()
        .is_some_and(|kind| kind != "full")
    {
        bail!("MirrorChyan returned a non-full launcher update payload");
    }
    let url = mirror
        .url
        .as_deref()
        .context("MirrorChyan returned no download URL; a valid CDK is required")?;
    let sha256 = mirror
        .sha256
        .as_deref()
        .context("MirrorChyan returned no payload checksum")?;
    validate_launcher_update_payload(url, sha256)?;
    Ok(LauncherUpdatePlatform {
        url: url.to_string(),
        github_url: None,
        cloudflare_url: None,
        cnb_url: None,
        gitcode_url: None,
        sha256: sha256.to_string(),
    })
}

fn mirror_chyan_release_note(mirror: &MirrorChyanPayload) -> Option<String> {
    mirror
        .release_note
        .as_deref()
        .map(str::trim)
        .filter(|note| !note.is_empty() && !note.eq_ignore_ascii_case("null"))
        .map(str::to_string)
}

/// 按所选通道选择版本、更新说明与同一组平台载荷；与网络和本机版本解耦以验证切换行为。
fn select_launcher_update(
    manifest: &LauncherUpdateManifest,
    current_version: &str,
    channel: UpdateChannel,
    platform_key: &str,
) -> Result<Option<AvailableUpdate>> {
    let mini_launcher = launcher_version_is_mini(current_version);
    let (latest_version, latest_platforms, latest_notes) = match channel {
        UpdateChannel::Stable => (
            manifest.version.clone(),
            &manifest.platforms,
            manifest.notes.clone(),
        ),
        UpdateChannel::Canary => {
            let Some(canary) = manifest.canary.as_ref() else {
                tracing::info!("No canary payload in update manifest; treating as up to date");
                if mini_launcher {
                    return Err(anyhow!(t!(
                        "launcher_update.mini_update_missing",
                        current = current_version,
                        latest = manifest.version.clone()
                    )));
                }
                return Ok(None);
            };
            (canary.version.clone(), &canary.platforms, canary.notes.clone())
        }
    };
    let update_available = launcher_version_is_newer(current_version, &latest_version, channel)
        .ok_or_else(|| {
            tracing::warn!(
                "Launcher update manifest contains an invalid version: {}",
                latest_version
            );
            anyhow!(t!(
                "launcher_update.invalid_manifest_version",
                version = latest_version.clone()
            ))
        })?;
    if !update_available {
        tracing::info!(
            "Launcher is up to date: current={}, latest={}",
            current_version,
            latest_version
        );
        // 迷你版不允许停留：即使无更新也报错，提示安装正式版。
        if mini_launcher {
            return Err(anyhow!(t!(
                "launcher_update.mini_update_missing",
                current = current_version,
                latest = latest_version
            )));
        }
        return Ok(None);
    }

    // 清单中没有当前平台的载荷：无法更新，报错提示。
    let Some(platform) = latest_platforms.get(platform_key) else {
        tracing::warn!("No launcher update payload for platform {platform_key}");
        return Err(anyhow!(t!(
            "launcher_update.payload_missing",
            platform = platform_key
        )));
    };

    validate_launcher_update_payload(&platform.url, &platform.sha256)?;
    for url in [
        &platform.github_url,
        &platform.cloudflare_url,
        &platform.cnb_url,
        &platform.gitcode_url,
    ]
    .into_iter()
    .flatten()
    {
        validate_launcher_update_payload(url, &platform.sha256)?;
    }
    Ok(Some(AvailableUpdate {
        version: latest_version,
        notes: latest_notes,
        payload: platform.clone(),
        channel,
        mirror_chyan_payload: false,
    }))
}

#[derive(Clone, Debug)]
pub(crate) struct AvailableUpdate {
    pub version: String,
    /// 清单中的更新说明；缺省时前端只展示版本号。
    pub notes: Option<String>,
    /// 清单中该平台的首选下载地址与镜像地址，下载时按顺序尝试。
    payload: LauncherUpdatePlatform,
    channel: UpdateChannel,
    /// 载荷来自 Mirror 酱 `/latest`（仅有其 CDN 地址与摘要），
    /// 下载必须使用单连接且不能按清单源并发分片。
    mirror_chyan_payload: bool,
}

#[cfg(test)]
mod source_tests {
    use super::*;
    #[test]
    fn github_payload_is_used_after_primary_failure_and_old_manifests_still_work() {
        let payload: LauncherUpdatePlatform = serde_json::from_value(serde_json::json!({
            "url": "https://launcher-download.azurpilot.com/a.exe",
            "github_url": "https://github.com/wess09/AzurPilotLauncher/releases/download/v3/a.exe",
            "cloudflare_url": "https://launcher-cloudflare-cdn-download.azurpilot.com/a.exe",
            "cnb_url": "https://cnb.cool/AzurPilot/AzurPilotLauncher/-/releases/download/1.0.0/a.exe",
            "gitcode_url": "https://gitcode.com/ddl2/assets/releases/download/1.0.0/a.exe",
            "sha256": "0".repeat(64)
        }))
        .unwrap();
        let mut requested = Vec::new();
        download_from_sources(
            &payload,
            &AtomicBool::new(false),
            UpdateSource::Official,
            |url| {
                requested.push(url.to_owned());
                if requested.len() == 1 {
                    bail!("primary unavailable");
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(requested.len(), 2);
        assert_eq!(Some(requested[1].as_str()), payload.github_url.as_deref());
        let old: LauncherUpdatePlatform = serde_json::from_value(
            serde_json::json!({"url": "https://example.com/a", "sha256": "0".repeat(64)}),
        )
        .unwrap();
        assert!(old.github_url.is_none());
        assert!(old.cloudflare_url.is_none());
        assert!(old.cnb_url.is_none());
        assert!(old.gitcode_url.is_none());
    }
    #[test]
    fn cancelling_primary_does_not_start_github_request() {
        let payload = LauncherUpdatePlatform {
            url: "https://example.com/a".into(),
            github_url: Some("https://github.com/a".into()),
            cloudflare_url: None,
            cnb_url: None,
            gitcode_url: None,
            sha256: "0".repeat(64),
        };
        let cancel = AtomicBool::new(false);
        let mut calls = 0;
        assert!(
            download_from_sources(&payload, &cancel, UpdateSource::Official, |_| {
                calls += 1;
                cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                bail!("cancelled")
            })
            .is_err()
        );
        assert_eq!(calls, 1);
    }

    /// 下载源排序：各显式源按各自优先级排列载荷地址。
    #[test]
    fn payload_url_order_follows_update_source() {
        let url = "https://launcher-download.azurpilot.com/a.exe";
        let github = "https://github.com/wess09/AzurPilotLauncher/releases/download/v3/a.exe";
        let cloudflare = "https://launcher-cloudflare-cdn-download.azurpilot.com/a.exe";
        let cnb = "https://cnb.cool/AzurPilot/AzurPilotLauncher/-/releases/download/1.0.0/a.exe";
        let gitcode = "https://gitcode.com/ddl2/assets/releases/download/1.0.0/a.exe";
        let order = |source: UpdateSource| {
            source.order_payload_urls(url, Some(github), Some(cloudflare), Some(cnb), Some(gitcode))
        };
        assert_eq!(order(UpdateSource::Official)[0], url);
        assert_eq!(order(UpdateSource::Github)[0], github);
        assert_eq!(order(UpdateSource::Cloudflare)[0], cloudflare);
        assert_eq!(order(UpdateSource::Cnb)[0], cnb);
        assert_eq!(order(UpdateSource::Gitcode)[0], gitcode);
        assert_eq!(order(UpdateSource::MirrorChyan), order(UpdateSource::Auto));
    }

    /// 自动模式固定优先级：Cloudflare → CNB → GitCode → EdgeOne → GitHub。
    #[test]
    fn auto_order_is_cloudflare_cnb_gitcode_edgeone_github() {
        let url = "https://launcher-download.azurpilot.com/a.exe";
        let github = "https://github.com/wess09/AzurPilotLauncher/releases/download/v3/a.exe";
        let cloudflare = "https://launcher-cloudflare-cdn-download.azurpilot.com/a.exe";
        let cnb = "https://cnb.cool/AzurPilot/AzurPilotLauncher/-/releases/download/1.0.0/a.exe";
        let gitcode = "https://gitcode.com/ddl2/assets/releases/download/1.0.0/a.exe";
        let ordered =
            UpdateSource::Auto.order_payload_urls(url, Some(github), Some(cloudflare), Some(cnb), Some(gitcode));
        assert_eq!(
            ordered,
            vec![cloudflare, cnb, gitcode, url, github],
            "fixed auto priority: Cloudflare, CNB, GitCode, EdgeOne(url), GitHub"
        );
    }
}

#[cfg(test)]
mod manifest_source_tests {
    use super::*;

    /// 本地清单服务；在 5 秒窗口内接受所有请求，避免客户端连接池复用
    /// 半关闭连接时在 Windows 上偶发 `unexpected message from connection`。
    fn manifest_test_server(response: String) -> (String, thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/stable.json", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let server = thread::spawn(move || {
            let started_at = Instant::now();
            let mut requests = 0usize;
            loop {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        requests += 1;
                        stream
                            .set_read_timeout(Some(Duration::from_secs(5)))
                            .unwrap();
                        let mut request = [0u8; 1024];
                        let _ = stream.read(&mut request);
                        stream.write_all(response.as_bytes()).unwrap();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        // 覆盖 transport 重试的退避窗口，确保重试连接也能被服务。
                        if requests > 0 && started_at.elapsed() >= Duration::from_secs(2) {
                            break;
                        }
                        assert!(
                            started_at.elapsed() < Duration::from_secs(8),
                            "missing manifest request"
                        );
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("accept manifest request: {error}"),
                }
            }
        });
        (url, server)
    }

    fn json_response(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        )
    }

    fn error_response(status: &str) -> String {
        format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n")
    }

    fn valid_manifest_body(notes: &str) -> String {
        serde_json::json!({
            "version": "9.9.9",
            "notes": notes,
            "platforms": {
                "windows-x86_64": {
                    "url": "https://updates.example/launcher.exe",
                    "sha256": "a".repeat(64)
                }
            }
        })
        .to_string()
    }

    fn test_client() -> Client {
        Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
    }

    /// 默认构建下国内入口优先，官方入口作为回退。
    #[test]
    fn manifest_urls_prefer_cn_then_official() {
        let urls = launcher_update_manifest_urls();
        if LAUNCHER_UPDATE_URL_CUSTOM == "1" {
            assert_eq!(urls, vec![LAUNCHER_UPDATE_URL]);
        } else {
            assert_eq!(urls, vec![LAUNCHER_UPDATE_CN_URL, LAUNCHER_UPDATE_URL]);
        }
    }

    /// 国内入口 5xx 时回退官方入口，并解析版本号、下载地址与更新说明。
    #[test]
    fn manifest_falls_back_when_cn_entry_fails() {
        let (primary, primary_server) =
            manifest_test_server(error_response("503 Service Unavailable"));
        let (fallback, fallback_server) =
            manifest_test_server(json_response(&valid_manifest_body("修复若干问题")));
        let manifest = fetch_launcher_update_manifest_from_urls(
            &test_client(),
            &[&primary, &fallback],
            &Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(manifest.version, "9.9.9");
        let update =
            select_launcher_update(&manifest, "9.9.8", UpdateChannel::Stable, "windows-x86_64")
                .unwrap()
                .unwrap();
        assert_eq!(update.notes.as_deref(), Some("修复若干问题"));
        assert_eq!(update.payload.url, "https://updates.example/launcher.exe");
        primary_server.join().unwrap();
        fallback_server.join().unwrap();
    }

    /// 国内入口返回损坏 JSON 时按数据格式错误回退，不把错误直接抛给启动流程。
    #[test]
    fn manifest_falls_back_on_malformed_json() {
        let (primary, primary_server) = manifest_test_server(json_response("{not json"));
        let (fallback, fallback_server) =
            manifest_test_server(json_response(&valid_manifest_body("备用说明")));
        let manifest = fetch_launcher_update_manifest_from_urls(
            &test_client(),
            &[&primary, &fallback],
            &Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(manifest.notes.as_deref(), Some("备用说明"));
        primary_server.join().unwrap();
        fallback_server.join().unwrap();
    }

    /// 所有入口都失败时汇总各入口错误，便于定位是网络还是格式问题。
    #[test]
    fn manifest_reports_all_entry_failures() {
        let (first, first_server) =
            manifest_test_server(error_response("503 Service Unavailable"));
        let (second, second_server) = manifest_test_server(json_response("broken"));
        let error = fetch_launcher_update_manifest_from_urls(
            &test_client(),
            &[&first, &second],
            &Arc::new(AtomicBool::new(false)),
        )
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains(&first), "missing first entry in {message}");
        assert!(message.contains(&second), "missing second entry in {message}");
        first_server.join().unwrap();
        second_server.join().unwrap();
    }

    /// 已取消的任务不再发起清单请求。
    #[test]
    fn manifest_check_honours_cancellation_before_requests() {
        let cancel = Arc::new(AtomicBool::new(true));
        let unreachable = "http://127.0.0.1:1/stable.json";
        assert!(fetch_launcher_update_manifest_from_urls(
            &test_client(),
            &[unreachable],
            &cancel,
        )
        .is_err());
    }

    /// 更新说明兼容别名；版本未提升时按"已是最新"处理，不因说明字段报错。
    #[test]
    fn manifest_notes_aliases_and_no_update_are_compatible() {
        let manifest: LauncherUpdateManifest = serde_json::from_value(serde_json::json!({
            "version": "9.9.9",
            "changelog": "兼容旧字段",
            "platforms": {
                "windows-x86_64": {
                    "url": "https://updates.example/launcher.exe",
                    "sha256": "a".repeat(64)
                }
            }
        }))
        .unwrap();
        assert_eq!(manifest.notes.as_deref(), Some("兼容旧字段"));
        assert!(select_launcher_update(&manifest, "9.9.9", UpdateChannel::Stable, "windows-x86_64")
            .unwrap()
            .is_none());
    }
}

#[derive(Deserialize)]
struct MirrorChyanResponse {
    code: i64,
    data: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct MirrorChyanPayload {
    version_name: String,
    #[serde(default)]
    release_note: Option<String>,
    url: Option<String>,
    sha256: Option<String>,
    filesize: Option<u64>,
    update_type: Option<String>,
}

#[derive(Debug)]
struct MirrorChyanApiError(i64);

impl std::fmt::Display for MirrorChyanApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MirrorChyan API code {}", self.0)
    }
}

impl std::error::Error for MirrorChyanApiError {}

fn mirror_chyan_platform(platform: &str) -> Option<(&'static str, &'static str)> {
    match platform {
        "windows-x86_64" => Some(("win", "x64")),
        "windows-aarch64" => Some(("win", "arm64")),
        "darwin-aarch64" => Some(("macos", "arm64")),
        "linux-x86_64" => Some(("linux", "x64")),
        _ => None,
    }
}

fn mirror_chyan_request_url((os, arch): (&str, &str), cdk: Option<&str>) -> Url {
    let mut url = Url::parse(MIRROR_CHYAN_UPDATE_API).expect("valid MirrorChyan API URL");
    let mut query = url.query_pairs_mut();
    query.extend_pairs([
        ("current_version", ""),
        ("os", os),
        ("arch", arch),
        ("channel", "stable"),
        ("user_agent", "AzurPilotLauncher"),
        ("cdk", cdk.unwrap_or("")),
    ]);
    drop(query);
    url
}

/// 调用 Mirror 酱 `/latest` 获取最新正式版信息；未填 CDK 时传 `cdk=`。
fn fetch_mirror_chyan_latest(
    platform: (&str, &str),
    cdk: Option<&str>,
    cancel: &Arc<AtomicBool>,
) -> Result<MirrorChyanPayload> {
    let cdk = cdk.map(str::trim).filter(|cdk| !cdk.is_empty());
    let api = mirror_chyan_request_url(platform, cdk);
    // 带 CDK 的 API 请求不跟随重定向。
    let api_client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .redirect_limit(0)
        .build()?;
    tracing::debug!(
        os = platform.0,
        arch = platform.1,
        "Checking the latest launcher version on MirrorChyan"
    );
    let response = crate::cancel::request(api_client.get(api), cancel)
        .map_err(redact_reqwest_error_url)?;
    let status = response.status();
    let reply: MirrorChyanResponse = read_mirror_chyan_json(response, 1024 * 1024, cancel)?;
    if reply.code != 0 {
        return Err(MirrorChyanApiError(reply.code).into());
    }
    if !status.is_success() {
        bail!("MirrorChyan API returned HTTP {status}");
    }
    let data = reply
        .data
        .context("MirrorChyan response has no update data")?;
    serde_json::from_value(data).map_err(|_| anyhow!("MirrorChyan returned invalid update data"))
}

/// 去掉 reqwest 错误中的完整请求 URL，避免带 CDK 或带时效令牌的地址进入日志。
fn redact_reqwest_error_url(error: anyhow::Error) -> anyhow::Error {
    match error.downcast::<reqwest::Error>() {
        Ok(error) => anyhow::Error::new(error.without_url()),
        Err(error) => error,
    }
}

fn read_mirror_chyan_json<T: serde::de::DeserializeOwned>(
    response: crate::http_client::Response,
    limit: u64,
    cancel: &Arc<AtomicBool>,
) -> Result<T> {
    let mut bytes = Vec::new();
    crate::cancel::body(response, cancel.clone())
        .take(limit + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        bail!("MirrorChyan response exceeded the size limit");
    }
    serde_json::from_slice(&bytes).map_err(|_| anyhow!("MirrorChyan returned invalid JSON"))
}

impl MirrorChyanPayload {
    fn url_for(&self, update: &AvailableUpdate) -> Result<Option<Url>> {
        let version = self
            .version_name
            .strip_prefix('v')
            .unwrap_or(&self.version_name);
        let expected = update.version.strip_prefix('v').unwrap_or(&update.version);
        if version != expected {
            bail!("MirrorChyan version does not match the launcher update manifest");
        }
        let Some(url) = &self.url else {
            return Ok(None);
        };
        if self
            .update_type
            .as_deref()
            .is_some_and(|kind| kind != "full")
            || !self
                .sha256
                .as_deref()
                .is_some_and(|hash| hash.eq_ignore_ascii_case(&update.payload.sha256))
        {
            bail!("MirrorChyan payload does not match the launcher update manifest");
        }
        let url =
            Url::parse(url).map_err(|_| anyhow!("MirrorChyan returned an invalid download URL"))?;
        if url.scheme() != "https"
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            bail!("MirrorChyan returned an invalid HTTPS download URL");
        }
        Ok(Some(url))
    }
}

fn mirror_chyan_fallback_detail(error: &anyhow::Error) -> String {
    match error
        .downcast_ref::<MirrorChyanApiError>()
        .map(|error| error.0)
    {
        Some(7001) => t!("launcher_update.mirror_cdk_expired"),
        Some(7002) => t!("launcher_update.mirror_cdk_invalid"),
        Some(7003) => t!("launcher_update.mirror_cdk_quota"),
        Some(7004 | 7005 | 8009) => t!("launcher_update.mirror_cdk_unavailable"),
        Some(8001) => t!("launcher_update.mirror_no_platform"),
        _ => t!("launcher_update.mirror_unavailable"),
    }
    .into_owned()
}

fn download_mirror_chyan_update(
    update: &AvailableUpdate,
    update_path: &Path,
    cdk: Option<&str>,
    cancel: &Arc<AtomicBool>,
    status_updater: &mut impl FnMut(SplashUpdate),
) -> Result<bool> {
    let Some(platform) = mirror_chyan_platform(launcher_update_platform_key()) else {
        return Err(MirrorChyanApiError(8001).into());
    };
    let cdk = cdk.map(str::trim).filter(|cdk| !cdk.is_empty());
    let client = launcher_update_http_client(None, false)?;
    tracing::debug!(
        os = platform.0,
        arch = platform.1,
        "Looking up the stable launcher payload on MirrorChyan"
    );
    status_updater(SplashUpdate::loading(
        t!("launcher_update.updating"),
        t!("launcher_update.mirror_preparing"),
        LAUNCHER_UPDATE_DOWNLOAD_PROGRESS_START,
    ));
    let mut refreshed = false;
    loop {
        let payload = fetch_mirror_chyan_latest(platform, cdk, cancel)?;
        let Some(url) = payload.url_for(update)? else {
            return Ok(false);
        };

        let response = crate::cancel::request(client.get(url), cancel)
            .map_err(redact_reqwest_error_url)?;
        let status = response.status();
        if status == StatusCode::OK {
            download_and_verify_launcher_update(
                update_path,
                &update.payload.sha256,
                cancel,
                status_updater,
                |part_path, status_updater| {
                    write_launcher_update_response(
                        response,
                        part_path,
                        payload.filesize,
                        status_updater,
                        cancel,
                    )
                },
            )?;
            return Ok(true);
        }
        #[derive(Deserialize)]
        struct ErrorCode {
            code: i64,
        }
        if let Ok(reply) = read_mirror_chyan_json::<ErrorCode>(response, 16 * 1024, cancel) {
            if matches!(reply.code, 7001..=7005 | 8001 | 8009) {
                return Err(MirrorChyanApiError(reply.code).into());
            }
        }
        crate::launcher::ensure_not_cancelled(cancel)?;
        if refreshed
            || !matches!(
                status,
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::GONE
            )
        {
            bail!("MirrorChyan download returned HTTP {status}");
        }
        tracing::info!("Refreshing the MirrorChyan download link after HTTP {status}");
        refreshed = true;
    }
}

pub(crate) fn install_update(
    update: &AvailableUpdate,
    cancel: Arc<AtomicBool>,
    mut status_updater: impl FnMut(SplashUpdate),
    before_commit: impl FnOnce() -> Result<()>,
    settings: &crate::settings::Settings,
) -> Result<()> {
    let current_exe = std::env::current_exe()?;
    let update_path = launcher_update_temp_path(&current_exe);
    let mut mirror_downloaded = false;
    let mut fallback_detail = None;
    if should_use_mirror_chyan_download(
        settings.update_source,
        update.channel,
        update.mirror_chyan_payload,
    ) && LAUNCHER_UPDATE_URL_CUSTOM != "1"
    {
        let cdk = settings.mirror_chyan_cdk.as_deref();
        match download_mirror_chyan_update(update, &update_path, cdk, &cancel, &mut status_updater)
        {
            Ok(true) => mirror_downloaded = true,
            Ok(false) => fallback_detail = Some(t!("launcher_update.mirror_no_link").to_string()),
            Err(error) => {
                crate::launcher::ensure_not_cancelled(&cancel)?;
                tracing::warn!("MirrorChyan launcher download failed: {error:#}");
                fallback_detail = Some(mirror_chyan_fallback_detail(&error));
            }
        }
    }
    if !mirror_downloaded {
        let fallback = fallback_detail
            .as_ref()
            .map(|reason| t!("launcher_update.mirror_fallback", reason = reason));
        if let Some(detail) = &fallback {
            status_updater(SplashUpdate::loading(
                t!("launcher_update.updating"),
                detail.as_ref(),
                LAUNCHER_UPDATE_DOWNLOAD_PROGRESS_START,
            ));
        }
        if update.mirror_chyan_payload {
            // Mirror 酱载荷只有 CDN 地址与摘要：下载必须保持单连接，
            // 避免多线程分片重复消耗 CDK 下载额度。
            download_launcher_update_single_connection(
                &update.payload.url,
                &update_path,
                &update.payload.sha256,
                cancel.clone(),
                |mut progress| {
                    if let Some(detail) = &fallback {
                        progress.detail = format!("{detail}\n{}", progress.detail);
                    }
                    status_updater(progress);
                },
            )?;
        } else {
            download_from_sources(&update.payload, &cancel, settings.update_source, |url| {
                download_launcher_update(
                    url,
                    &update_path,
                    &update.payload.sha256,
                    cancel.clone(),
                    |mut progress| {
                        if let Some(detail) = &fallback {
                            progress.detail = format!("{detail}\n{}", progress.detail);
                        }
                        status_updater(progress);
                    },
                )
            })?;
        }
    }
    crate::launcher::ensure_not_cancelled(&cancel)?;
    make_executable(&update_path)?;
    before_commit()?;
    status_updater(SplashUpdate::loading(
        t!("launcher_update.restart_title"),
        t!("launcher_update.restarting_detail"),
        100,
    ));
    replace_launcher_and_restart(&current_exe, &update_path)
}

/// 是否尝试从 Mirror 酱获取正式版下载链接：
/// - 更新源选 Mirror 酱时沿用原行为；
/// - 版本号由 Mirror 酱判定比清单更新时，载荷只有 Mirror 酱地址，
///   与更新源选择无关都必须走 Mirror 酱单连接下载。
fn should_use_mirror_chyan_download(
    update_source: UpdateSource,
    channel: UpdateChannel,
    mirror_chyan_payload: bool,
) -> bool {
    channel == UpdateChannel::Stable
        && (update_source == UpdateSource::MirrorChyan || mirror_chyan_payload)
}

/// 单连接下载单个 HTTPS 载荷（用于 Mirror 酱返回的 CDN 地址）。
fn download_launcher_update_single_connection(
    url: &str,
    update_path: &Path,
    expected_sha256: &str,
    cancel: Arc<AtomicBool>,
    mut status_updater: impl FnMut(SplashUpdate),
) -> Result<()> {
    validate_launcher_update_payload(url, expected_sha256)?;
    let with_mtls = Url::parse(url)?.host_str() != Some("github.com");
    let client = launcher_update_http_client(None, with_mtls)?;
    tracing::info!("Downloading launcher update over a single connection");
    download_and_verify_launcher_update(
        update_path,
        expected_sha256,
        &cancel,
        &mut status_updater,
        |part_path, status_updater| {
            download_launcher_update_sequential(
                &client,
                url,
                part_path,
                None,
                status_updater,
                &cancel,
            )
        },
    )
}

/// 按下载源顺序尝试各载荷地址，全部失败时汇总报错。
fn download_from_sources(
    payload: &LauncherUpdatePlatform,
    cancel: &AtomicBool,
    source: UpdateSource,
    mut download: impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    let mut failures = Vec::new();
    let sources = source.order_payload_urls(
        &payload.url,
        payload.github_url.as_deref(),
        payload.cloudflare_url.as_deref(),
        payload.cnb_url.as_deref(),
        payload.gitcode_url.as_deref(),
    );
    for url in sources {
        crate::launcher::ensure_not_cancelled(cancel)?;
        match download(url) {
            Ok(()) => return Ok(()),
            Err(error) => {
                tracing::warn!("Launcher payload {url}: {error:#}");
                failures.push(format!("{error:#}"));
            }
        }
    }
    crate::launcher::ensure_not_cancelled(cancel)?;
    bail!("{}", failures.join("; "))
}

/// 下载启动器更新载荷到本地临时路径，并校验 SHA-256。
///
/// 先探测服务器是否支持 HTTP Range：支持且载荷足够大时多线程并行分片
/// 下载，否则退回单连接顺序下载。下载或校验失败时清理残留文件。
///
/// # Errors
/// 载荷 URL 校验失败、下载中断、合并后字节数不符或 SHA-256 不匹配时
/// 返回 Err。
fn download_launcher_update(
    url: &str,
    update_path: &Path,
    expected_sha256: &str,
    cancel: Arc<AtomicBool>,
    mut status_updater: impl FnMut(SplashUpdate),
) -> Result<()> {
    validate_launcher_update_payload(url, expected_sha256)?;

    // 载荷 URL 来自公开清单；ESA 边缘节点要求载荷请求携带 mTLS 客户端证书。
    let with_mtls = Url::parse(url)?.host_str() != Some("github.com");
    let client = launcher_update_http_client(None, with_mtls)?;
    tracing::info!("Downloading launcher update from {url}");
    download_and_verify_launcher_update(
        update_path,
        expected_sha256,
        &cancel,
        &mut status_updater,
        |part_path, status_updater| {
            // 先用 bytes=0-0 探测 Range 支持并获取总字节数，再决定下载策略。
            let range_total = launcher_update_range_total(&client, url, &cancel)?;
            match range_total {
                Some(total_bytes) => {
                    let ranges = launcher_update_byte_ranges(total_bytes);
                    // 载荷大于一个分片才值得并行，小文件单连接更快更省事。
                    if ranges.len() > 1 {
                        status_updater(
                            SplashUpdate::loading(
                                t!("launcher_update.updating"),
                                t!(
                                    "launcher_update.parallel_downloading_detail",
                                    connections = ranges.len().to_string()
                                ),
                                LAUNCHER_UPDATE_DOWNLOAD_PROGRESS_START,
                            )
                            .with_subtitle(t!("launcher_update.status")),
                        );
                        download_launcher_update_parallel(
                            &client,
                            url,
                            total_bytes,
                            &ranges,
                            part_path,
                            status_updater,
                            &cancel,
                        )
                    } else {
                        tracing::info!(
                            "Launcher update payload is too small for parallel download"
                        );
                        download_launcher_update_sequential(
                            &client,
                            url,
                            part_path,
                            Some(total_bytes),
                            status_updater,
                            &cancel,
                        )
                    }
                }
                None => {
                    tracing::info!(
                "Launcher update server does not support HTTP byte ranges; using one connection"
            );
                    download_launcher_update_sequential(
                        &client,
                        url,
                        part_path,
                        None,
                        status_updater,
                        &cancel,
                    )
                }
            }
        },
    )
}

fn download_and_verify_launcher_update<F: FnMut(SplashUpdate)>(
    update_path: &Path,
    expected_sha256: &str,
    cancel: &AtomicBool,
    status_updater: &mut F,
    download: impl FnOnce(&Path, &mut F) -> Result<u64>,
) -> Result<()> {
    let part_path = launcher_update_part_path(update_path);
    remove_launcher_update_file_if_exists(&part_path)?;
    remove_launcher_update_file_if_exists(update_path)?;
    let result = (|| {
        download(&part_path, status_updater)?;
        status_updater(
            SplashUpdate::loading(
                t!("launcher_update.updating"),
                t!("launcher_update.verifying_detail"),
                92,
            )
            .with_subtitle(t!("launcher_update.status")),
        );
        crate::launcher::ensure_not_cancelled(cancel)?;
        verify_and_promote_launcher_update(&part_path, update_path, expected_sha256)
    })();
    let downloaded = result.inspect_err(|_| {
        cleanup_launcher_update_download_files(&part_path, update_path);
    })?;

    tracing::info!(
        "Launcher update downloaded: {} bytes -> {}",
        downloaded,
        update_path.display()
    );
    Ok(())
}

/// 校验更新载荷 URL 与摘要格式：仅接受带主机的 HTTPS URL 与 64 位十六进制
/// SHA-256 摘要，防止清单被篡改成明文 HTTP 或本地地址。
///
/// # Errors
/// URL 不是 https、缺少主机名或摘要格式非法时返回 Err。
fn validate_launcher_update_payload(url: &str, expected_sha256: &str) -> Result<()> {
    let parsed_url =
        Url::parse(url).with_context(|| format!("invalid launcher update URL: {url}"))?;
    if parsed_url.scheme() != "https" || parsed_url.host_str().is_none() {
        bail!("launcher update URL must use HTTPS and include a host: {url}");
    }
    if !launcher_update_sha256_is_valid(expected_sha256) {
        bail!("launcher update manifest contains an invalid SHA-256 digest");
    }
    Ok(())
}

/// 判断字符串是否为合法的 SHA-256 十六进制摘要（64 个十六进制字符）。
fn launcher_update_sha256_is_valid(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// 探测更新载荷服务器是否支持 HTTP Range，并取得载荷总字节数。
///
/// 发送 bytes=0-0 的探测请求；仅当响应为 206 且 Content-Range 表明总大小
/// 有效时返回 Some(total)。
///
/// # Errors
/// 探测请求本身失败（网络错误、非 2xx）时返回 Err；服务器不支持 Range
/// 时返回 Ok(None)。
fn launcher_update_range_total(
    client: &Client,
    url: &str,
    cancel: &Arc<AtomicBool>,
) -> Result<Option<u64>> {
    let response =
        launcher_update_download_request_with_retry(client, url, Some("bytes=0-0"), cancel)?;
    // 非 206 说明服务器忽略了 Range，无法并行，也拿不到可靠总大小。
    if response.status() != StatusCode::PARTIAL_CONTENT {
        return Ok(None);
    }

    let Some((start, end, total)) = response
        .headers()
        .get(CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_launcher_update_content_range)
    else {
        return Ok(None);
    };
    // 探测请求只取 1 字节：start/end 必须都是 0 才能据此信任 total。
    if start != 0 || end != 0 || total == 0 {
        return Ok(None);
    }
    Ok(Some(total))
}

/// 解析 Content-Range 头（形如 `bytes 10-19/42`）。
///
/// # Returns
/// 合法且满足 start <= end < total 时返回 Some((start, end, total))；
/// 其余情况（含通配 `*`）返回 None。
fn parse_launcher_update_content_range(value: &str) -> Option<(u64, u64, u64)> {
    let value = value.trim().strip_prefix("bytes ")?;
    let (range, total) = value.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start = start.parse().ok()?;
    let end = end.parse().ok()?;
    let total = total.parse().ok()?;
    (start <= end && end < total).then_some((start, end, total))
}

/// 把载荷总字节数均匀切分为若干连续字节区间。
///
/// 区间数量按"每片至少 LAUNCHER_UPDATE_MIN_CHUNK_BYTES"向上取整，并夹在
/// 1 与 LAUNCHER_UPDATE_MAX_CONNECTIONS 之间；整除余数逐片分摊给前面的
/// 区间，保证各区间首尾相接且恰好覆盖整个载荷。
fn launcher_update_byte_ranges(total_bytes: u64) -> Vec<LauncherUpdateByteRange> {
    if total_bytes == 0 {
        return Vec::new();
    }

    // 分片数 = 向上取整(总量/单片最小值)，并夹在 [1, MAX_CONNECTIONS] 之间。
    let range_count = total_bytes
        .saturating_add(LAUNCHER_UPDATE_MIN_CHUNK_BYTES - 1)
        .checked_div(LAUNCHER_UPDATE_MIN_CHUNK_BYTES)
        .unwrap_or(1)
        .clamp(1, LAUNCHER_UPDATE_MAX_CONNECTIONS as u64) as usize;
    let base_size = total_bytes / range_count as u64;
    let extra_bytes = total_bytes % range_count as u64;
    let mut start = 0;
    let mut ranges = Vec::with_capacity(range_count);

    for index in 0..range_count {
        let size = base_size + u64::from(index < extra_bytes as usize);
        let end = start + size - 1;
        ranges.push(LauncherUpdateByteRange { start, end });
        start = end + 1;
    }
    ranges
}

/// 多线程并行下载各字节区间到临时目录的分片文件，随后按序合并。
///
/// 429 分片重新入队并减半后续并发；已建立的下载继续，成功分片不重下。
/// 所有 worker 共享客户端连接池，空闲连接可继续领取待重试区间。
/// 主循环每 100ms 汇聚进度、调度重试和检查取消，完成后校验并合并。
///
/// # Errors
/// 任一 worker panic、分片字节数合计与总大小不符或合并失败时返回 Err。
fn download_launcher_update_parallel(
    client: &Client,
    url: &str,
    total_bytes: u64,
    ranges: &[LauncherUpdateByteRange],
    part_path: &Path,
    status_updater: &mut impl FnMut(SplashUpdate),
    cancel: &Arc<AtomicBool>,
) -> Result<u64> {
    // 分片先写入独立临时目录，全部校验通过后才合并到正式 .part 路径。
    let temp_dir = TempDirBuilder::new()
        .prefix("azurpilot-launcher-update-")
        .tempdir()
        .context("create temporary launcher update download directory")?;
    let (progress_sender, progress_receiver) = mpsc::channel();
    let mut workers = Vec::with_capacity(ranges.len());
    let chunk_paths: Vec<_> = (0..ranges.len())
        .map(|index| temp_dir.path().join(format!("chunk-{index:02}")))
        .collect();
    let mut pending: VecDeque<_> = (0..ranges.len()).collect();
    let mut retries: Vec<_> = ranges
        .iter()
        .map(|_| LauncherUpdateRetryState::new())
        .collect();
    let mut ready_at = vec![Instant::now(); ranges.len()];
    let mut connection_limit = ranges.len().clamp(1, LAUNCHER_UPDATE_MAX_CONNECTIONS);
    let mut cooldown_until = Instant::now();
    // 内部失败只停止本组 worker，不修改用户任务的取消标志；退出前全部 join，
    // 保证临时目录清理后不会仍有旧线程写入。
    let worker_cancel = Arc::new(AtomicBool::new(false));

    let started_at = Instant::now();
    let mut downloaded_so_far = 0u64;
    let mut completed_bytes = 0u64;
    let mut failure = None;
    let mut last_reported_at = Instant::now() - Duration::from_secs(1);

    loop {
        if let Err(error) = crate::launcher::ensure_not_cancelled(cancel) {
            failure = Some(error);
            break;
        }
        // 先收集这一轮所有已结束 worker，再按降低后的上限调度新请求。
        let mut index = 0;
        while index < workers.len() {
            let (chunk_index, worker): &(usize, thread::JoinHandle<Result<u64>>) = &workers[index];
            if !worker.is_finished() {
                index += 1;
                continue;
            }
            let chunk_index = *chunk_index;
            let (_, worker) = workers.swap_remove(index);
            match worker.join() {
                Ok(Ok(bytes)) => completed_bytes += bytes,
                Ok(Err(error)) => {
                    let Some(delay) = retries[chunk_index].retry_delay(&error) else {
                        failure = Some(error);
                        break;
                    };
                    let rate_limited = error
                        .downcast_ref::<LauncherUpdateDownloadRetry>()
                        .is_some_and(|retry| retry.rate_limited);
                    ready_at[chunk_index] = Instant::now() + delay;
                    if rate_limited {
                        connection_limit = (connection_limit / 2).max(1);
                        // 仅暂停新请求，绝不中断其他正在传输的响应。
                        cooldown_until = cooldown_until.max(ready_at[chunk_index]);
                    }
                    pending.push_front(chunk_index);
                    tracing::warn!(
                        "Retrying launcher update chunk {chunk_index} in {delay:?}, \
                         connection limit {connection_limit}: {error:#}"
                    );
                    let (progress, _) = launcher_download_progress_detail(
                        downloaded_so_far,
                        Some(total_bytes),
                        started_at,
                    );
                    status_updater(
                        SplashUpdate::loading(
                            t!("launcher_update.updating"),
                            t!(
                                "launcher_update.retrying_download_detail",
                                connections = connection_limit,
                                seconds = delay.as_secs_f64().ceil() as u64
                            ),
                            progress,
                        )
                        .with_subtitle(t!("launcher_update.status")),
                    );
                }
                Err(_) => {
                    failure = Some(anyhow!("launcher update download worker panicked"));
                    break;
                }
            }
        }
        if failure.is_some() || (pending.is_empty() && workers.is_empty()) {
            break;
        }

        while workers.len() < connection_limit && Instant::now() >= cooldown_until {
            let Some(position) = pending
                .iter()
                .position(|&index| Instant::now() >= ready_at[index])
            else {
                break;
            };
            let index = pending.remove(position).expect("pending chunk position");
            let range = ranges[index];
            let worker_client = client.clone();
            let worker_url = url.to_owned();
            let worker_path = chunk_paths[index].clone();
            let worker_sender = progress_sender.clone();
            let worker_cancel = worker_cancel.clone();
            workers.push((
                index,
                thread::spawn(move || {
                    download_launcher_update_range(
                        &worker_client,
                        &worker_url,
                        range,
                        total_bytes,
                        &worker_path,
                        &worker_sender,
                        &worker_cancel,
                    )
                }),
            ));
        }

        match progress_receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(downloaded) => {
                downloaded_so_far = downloaded_so_far.saturating_add(downloaded);
                report_launcher_update_download_progress(
                    status_updater,
                    downloaded_so_far,
                    total_bytes,
                    started_at,
                    &mut last_reported_at,
                );
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    worker_cancel.store(true, Ordering::SeqCst);
    for (_, worker) in workers {
        let _ = worker.join();
    }
    // worker 收尾后再清空一次通道，避免漏计尾部进度。
    while let Ok(downloaded) = progress_receiver.try_recv() {
        downloaded_so_far = downloaded_so_far.saturating_add(downloaded);
    }
    if let Some(error) = failure {
        return Err(error);
    }
    crate::launcher::ensure_not_cancelled(cancel)?;
    if completed_bytes != total_bytes {
        bail!(
            "launcher update download incomplete: expected {} bytes, got {} bytes",
            total_bytes,
            completed_bytes
        );
    }

    // 合并前把进度刷满下载区间，避免 UI 停在中间值。
    report_launcher_update_download_progress(
        status_updater,
        total_bytes,
        total_bytes,
        started_at,
        &mut last_reported_at,
    );
    let merged_bytes = merge_launcher_update_chunks(&chunk_paths, part_path)?;
    if merged_bytes != total_bytes {
        bail!(
            "launcher update merge incomplete: expected {} bytes, got {} bytes",
            total_bytes,
            merged_bytes
        );
    }
    Ok(merged_bytes)
}

/// 下载单个字节区间到指定分片文件。
///
/// 严格校验响应：必须为 206、Content-Range 与请求区间一致、Content-Length
/// （如存在）等于区间长度，防止服务器忽略 Range 导致分片错位。
///
/// # Errors
/// 校验失败、写文件失败或实际下载数与区间长度不符时返回 Err。
fn download_launcher_update_range(
    client: &Client,
    url: &str,
    range: LauncherUpdateByteRange,
    total_bytes: u64,
    chunk_path: &Path,
    progress_sender: &mpsc::Sender<u64>,
    cancel: &Arc<AtomicBool>,
) -> Result<u64> {
    let expected_bytes = range.end - range.start + 1;
    let mut downloaded = match fs::metadata(chunk_path) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => return Err(error.into()),
    };
    if downloaded > expected_bytes {
        bail!("launcher update chunk is larger than its requested range");
    }
    if downloaded == expected_bytes {
        return Ok(downloaded);
    }
    let requested_start = range.start + downloaded;
    let remaining_bytes = expected_bytes - downloaded;
    let requested_range = format!("bytes={requested_start}-{}", range.end);
    let response = launcher_update_download_request(client, url, Some(&requested_range), cancel)?;
    if response.status() != StatusCode::PARTIAL_CONTENT {
        bail!(
            "launcher update server ignored byte range {}-{}",
            range.start,
            range.end
        );
    }

    let Some((start, end, total)) = response
        .headers()
        .get(CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_launcher_update_content_range)
    else {
        bail!("launcher update range response is missing a valid Content-Range header");
    };
    if start != requested_start || end != range.end || total != total_bytes {
        bail!(
            "launcher update range response does not match requested bytes {}-{}",
            range.start,
            range.end
        );
    }

    if response
        .content_length()
        .is_some_and(|content_length| content_length != remaining_bytes)
    {
        bail!(
            "launcher update range response has wrong length for bytes {}-{}",
            range.start,
            range.end
        );
    }

    // 边读边写分片文件，并把每次写入的字节数经通道上报给进度汇总。
    let mut response = crate::cancel::body(response, cancel.clone());
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(chunk_path)?;
    let mut buffer = [0u8; 32 * 1024];
    loop {
        let size = response.read(&mut buffer).map_err(|error| {
            anyhow::Error::new(LauncherUpdateDownloadRetry {
                reason: format!("launcher update response interrupted: {error}"),
                rate_limited: false,
                retry_after: None,
            })
        })?;
        if size == 0 {
            break;
        }
        if size as u64 > expected_bytes - downloaded {
            bail!("launcher update range response exceeds requested length");
        }
        file.write_all(&buffer[..size])?;
        downloaded += size as u64;
        let _ = progress_sender.send(size as u64);
    }
    file.flush()?;

    // 最终核对：实际下载数必须与区间长度完全一致。
    if downloaded != expected_bytes {
        return Err(LauncherUpdateDownloadRetry {
            reason: format!(
                "launcher update range {}-{} incomplete: expected {expected_bytes} bytes, got {downloaded}",
                range.start, range.end
            ),
            rate_limited: false,
            retry_after: None,
        }
        .into());
    }
    Ok(downloaded)
}

/// 按顺序把各分片文件合并写入目标 .part 文件。
///
/// # Errors
/// 创建输出文件、读取分片或写盘失败时返回 Err。
fn merge_launcher_update_chunks(chunk_paths: &[PathBuf], part_path: &Path) -> Result<u64> {
    let mut output = fs::File::create(part_path).with_context(|| {
        t!(
            "errors.write_update_failed",
            error = part_path.display().to_string()
        )
    })?;
    let mut written = 0u64;
    for chunk_path in chunk_paths {
        let mut chunk = fs::File::open(chunk_path)?;
        written = written.saturating_add(std::io::copy(&mut chunk, &mut output)?);
    }
    output.flush().with_context(|| {
        t!(
            "errors.write_update_failed",
            error = part_path.display().to_string()
        )
    })?;
    Ok(written)
}

/// 汇总下载字节，以 100ms 节奏上报；保留小数且完成时立即上报。
fn report_launcher_update_download_progress(
    status_updater: &mut impl FnMut(SplashUpdate),
    downloaded: u64,
    total_bytes: u64,
    started_at: Instant,
    last_reported_at: &mut Instant,
) {
    if last_reported_at.elapsed() >= progress::UPDATE_INTERVAL || downloaded >= total_bytes {
        let (progress, detail) =
            launcher_download_progress_detail(downloaded, Some(total_bytes), started_at);
        *last_reported_at = Instant::now();
        status_updater(
            SplashUpdate::loading(t!("launcher_update.updating"), detail, progress)
                .with_subtitle(t!("launcher_update.status")),
        );
    }
}

/// 校验 .part 文件的 SHA-256，通过后重命名为正式更新文件。
///
/// # Errors
/// 摘要不匹配（同时删除 .part）、读取元数据或重命名失败时返回 Err。
fn verify_and_promote_launcher_update(
    part_path: &Path,
    update_path: &Path,
    expected_sha256: &str,
) -> Result<u64> {
    let digest_hex = sha256_file(part_path)?;
    if !digest_hex.eq_ignore_ascii_case(expected_sha256) {
        // 摘要不匹配：删除半成品，避免下次误用。
        let _ = fs::remove_file(part_path);
        bail!(
            "launcher update sha256 mismatch: expected {}, got {}",
            expected_sha256,
            digest_hex
        );
    }

    let downloaded = fs::metadata(part_path)?.len();
    remove_launcher_update_file_if_exists(update_path)?;
    // 同目录 rename 原子性较好：校验通过后"晋升"为正式更新文件。
    fs::rename(part_path, update_path).with_context(|| {
        format!(
            "promote verified launcher update from {} to {}",
            part_path.display(),
            update_path.display()
        )
    })?;
    Ok(downloaded)
}

/// 由最终更新文件路径推导下载中的临时 .part 路径（同名追加 .part 后缀）。
fn launcher_update_part_path(update_path: &Path) -> PathBuf {
    let Some(file_name) = update_path.file_name() else {
        return update_path.with_extension("part");
    };
    let mut part_name = file_name.to_os_string();
    part_name.push(".part");
    update_path.with_file_name(part_name)
}

/// 删除指定文件；文件不存在视为成功。
///
/// # Errors
/// 删除时发生非 NotFound 的 IO 错误时返回 Err。
fn remove_launcher_update_file_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// 清理下载失败后的 .part 与目标文件；清理失败仅记录告警，不中断调用方
/// 的错误处理流程。
fn cleanup_launcher_update_download_files(part_path: &Path, update_path: &Path) {
    for path in [part_path, update_path] {
        if let Err(error) = remove_launcher_update_file_if_exists(path) {
            tracing::warn!(
                "Unable to clean launcher update download {}: {error}",
                path.display()
            );
        }
    }
}

/// 单连接顺序下载更新载荷到指定路径，边下载边节流上报进度。
///
/// # Errors
/// 请求失败、写盘失败或与预期总字节数不符时返回 Err。
fn download_launcher_update_sequential(
    client: &Client,
    url: &str,
    update_path: &Path,
    expected_total_bytes: Option<u64>,
    mut status_updater: impl FnMut(SplashUpdate),
    cancel: &Arc<AtomicBool>,
) -> Result<u64> {
    let response = launcher_update_download_request_with_retry(client, url, None, cancel)?;
    write_launcher_update_response(
        response,
        update_path,
        expected_total_bytes,
        &mut status_updater,
        cancel,
    )
}

fn write_launcher_update_response(
    response: crate::http_client::Response,
    update_path: &Path,
    expected_total_bytes: Option<u64>,
    mut status_updater: impl FnMut(SplashUpdate),
    cancel: &Arc<AtomicBool>,
) -> Result<u64> {
    // 优先使用已知的载荷大小，其次取响应 Content-Length。
    let total_bytes = expected_total_bytes.or_else(|| response.content_length());
    let mut response = crate::cancel::body(response, cancel.clone());
    let mut file = fs::File::create(update_path).with_context(|| {
        t!(
            "errors.write_update_failed",
            error = update_path.display().to_string()
        )
    })?;
    let mut downloaded = 0u64;
    let mut buffer = [0u8; 128 * 1024];
    let mut last_reported_at = Instant::now() - Duration::from_secs(1);
    let download_started_at = Instant::now();

    loop {
        let size = response
            .read(&mut buffer)
            .with_context(|| t!("errors.download_update_failed").into_owned())?;
        if size == 0 {
            break;
        }
        file.write_all(&buffer[..size]).with_context(|| {
            t!(
                "errors.write_update_failed",
                error = update_path.display().to_string()
            )
        })?;
        downloaded += size as u64;

        if last_reported_at.elapsed() >= progress::UPDATE_INTERVAL {
            let (progress, detail) =
                launcher_download_progress_detail(downloaded, total_bytes, download_started_at);
            last_reported_at = Instant::now();
            status_updater(
                SplashUpdate::loading(t!("launcher_update.updating"), detail, progress)
                    .with_subtitle(t!("launcher_update.status")),
            );
        }
    }
    file.flush().with_context(|| {
        t!(
            "errors.write_update_failed",
            error = update_path.display().to_string()
        )
    })?;

    // 已知总大小时核对下载完整性。
    if let Some(total_bytes) = total_bytes {
        if downloaded != total_bytes {
            return Err(anyhow!(
                "launcher update download incomplete: expected {} bytes, got {} bytes",
                total_bytes,
                downloaded
            ));
        }
    }

    let (_, detail) =
        launcher_download_progress_detail(downloaded, total_bytes, download_started_at);
    status_updater(
        SplashUpdate::loading(
            t!("launcher_update.updating"),
            detail,
            LAUNCHER_UPDATE_DOWNLOAD_PROGRESS_END,
        )
        .with_subtitle(t!("launcher_update.status")),
    );
    Ok(downloaded)
}

/// 分块计算指定文件的 SHA-256 摘要，返回小写十六进制字符串。
///
/// # Errors
/// 文件打开或读取失败时返回 Err。
fn sha256_file(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 128 * 1024];

    loop {
        let size = file.read(&mut buffer)?;
        if size == 0 {
            break;
        }
        hasher.update(&buffer[..size]);
    }

    let digest = hasher.finalize();
    Ok(bytes_to_hex(&digest))
}

/// 根据已下载字节数生成 splash 进度值与详情文案。
///
/// 已知总大小时把下载百分比线性映射进 [START, END] 进度区间；未知时按
/// 每 MiB 一格推进并封顶在 END，文案改用"已下载/未知总量"版本。
fn launcher_download_progress_detail(
    downloaded: u64,
    total_bytes: Option<u64>,
    started_at: Instant,
) -> (f64, String) {
    let speed = format_speed(download_speed_bytes_per_second(downloaded, started_at));
    if let Some(total) = total_bytes.filter(|total| *total > 0) {
        let percentage = downloaded.min(total) as f64 / total as f64 * 100.0;
        let detail = t!(
            "launcher_update.downloading_detail",
            downloaded = format_bytes(downloaded),
            total = format_bytes(total),
            percent = (percentage.floor() as u8).to_string(),
            speed = speed
        )
        .to_string();
        let progress_span =
            LAUNCHER_UPDATE_DOWNLOAD_PROGRESS_END - LAUNCHER_UPDATE_DOWNLOAD_PROGRESS_START;
        let progress = f64::from(LAUNCHER_UPDATE_DOWNLOAD_PROGRESS_START)
            + percentage * f64::from(progress_span) / 100.0;
        return (progress, detail);
    }

    let mib_downloaded = downloaded as f64 / (1024.0 * 1024.0);
    let progress = (f64::from(LAUNCHER_UPDATE_DOWNLOAD_PROGRESS_START) + mib_downloaded)
        .min(f64::from(LAUNCHER_UPDATE_DOWNLOAD_PROGRESS_END));
    let detail = t!(
        "launcher_update.downloading_detail_unknown",
        downloaded = format_bytes(downloaded),
        speed = speed
    )
    .to_string();
    (progress, detail)
}

/// 把字节数格式化为人类可读字符串（B/KiB/MiB/GiB，保留 1 位小数）。
pub(crate) use crate::format_util::{download_speed_bytes_per_second, format_bytes, format_speed};

/// 返回当前操作系统与架构对应的更新清单平台标识（如 windows-x86_64）。
/// 未识别的组合返回 "unknown"（清单中无该载荷，更新会报缺失）。
fn launcher_update_platform_key() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "darwin-aarch64",
        ("macos", "x86_64") => "darwin-x86_64",
        ("linux", "x86_64") => "linux-x86_64",
        ("linux", "aarch64") => "linux-aarch64",
        ("windows", "x86_64") => "windows-x86_64",
        ("windows", "x86") => "windows-i686",
        ("windows", "aarch64") => "windows-aarch64",
        _ => "unknown",
    }
}

/// 按所选通道判断 latest 是否可更新：先比较 core，同号正式版选择金丝雀
/// 时允许进入预发布，金丝雀选择正式版时允许回到同号正式版。
///
/// # Returns
/// 任一版本号无法解析时返回 None（调用方按无效清单处理）。
fn launcher_version_is_newer(current: &str, latest: &str, channel: UpdateChannel) -> Option<bool> {
    let current = parse_launcher_version(current)?;
    let latest = parse_launcher_version(latest)?;
    if latest.core != current.core {
        return Some(latest.core > current.core);
    }
    Some(match (current.prerelease_rank, latest.prerelease_rank) {
        (None, Some(_)) => channel == UpdateChannel::Canary,
        (Some(_), None) => true,
        (Some(current), Some(latest)) => latest > current,
        (None, None) => false,
    })
}

struct LauncherVersion {
    core: (u64, u64, u64),
    prerelease_rank: Option<u64>,
}

/// 解析启动器版本号为 core 与可选的预发布序号。
///
/// 支持 `v` 前缀、`-` 预发布后缀与 `+` 构建元数据；后缀序号取预发布段
/// 末尾的连续数字（如 build.3 -> 3，无数字视为 0），实现 alpha/beta 之类
/// 预发布版本间的次序比较。
///
/// # Returns
/// 格式非法（缺段、段非数字、后缀非法）时返回 None。
fn parse_launcher_version(version: &str) -> Option<LauncherVersion> {
    let version = version.strip_prefix('v').unwrap_or(version);
    // 构建元数据（+ 后段）只做合法性校验，不参与比较。
    let version = match version.split_once('+') {
        Some((version, build_metadata)) if valid_launcher_version_suffix(build_metadata) => version,
        Some(_) => return None,
        None => version,
    };
    let (core, suffix) = version.split_once('-').unwrap_or((version, ""));
    if version.contains('-') && !valid_launcher_version_suffix(suffix) {
        return None;
    }
    let mut nums = core.split('.');
    let major = nums.next()?.parse::<u64>().ok()?;
    let minor = nums.next()?.parse::<u64>().ok()?;
    let patch = nums.next()?.parse::<u64>().ok()?;
    if nums.next().is_some() {
        return None;
    }
    // 后缀序号：取预发布段末尾连续数字并倒序重组（如 rc12 -> 12）。
    // 正式版显式保留为 None，同号跨通道的更新策略由调用方决定。
    let prerelease_rank = if suffix.is_empty() {
        None
    } else {
        Some(
            suffix
                .chars()
                .rev()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .chars()
                .rev()
                .collect::<String>()
                .parse::<u64>()
                .unwrap_or(0),
        )
    };
    Some(LauncherVersion {
        core: (major, minor, patch),
        prerelease_rank,
    })
}

/// 判断语义化版本后缀是否合法：非空且以 `.` 分隔的各段均由 ASCII 字母、
/// 数字或连字符组成。
fn valid_launcher_version_suffix(value: &str) -> bool {
    !value.is_empty()
        && value.split('.').all(|identifier| {
            !identifier.is_empty()
                && identifier
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || character == '-')
        })
}

/// 检查命令行参数（跳过 argv[0]）中是否出现给定标志之一（忽略大小写）。
fn restart_arguments() -> Vec<std::ffi::OsString> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    restart_arguments_from(args)
}

fn restart_arguments_from(args: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    if args
        .first()
        .is_some_and(|arg| arg == "--apply-launcher-update")
    {
        args.into_iter().skip(3).collect()
    } else {
        args
    }
}

fn launcher_update_temp_path(current_exe: &Path) -> PathBuf {
    let file_name = current_exe
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("AzurPilot");
    std::env::temp_dir().join(format!(
        "azurpilot-launcher-update-{}-{file_name}",
        std::process::id()
    ))
}

/// 把字节序列格式化为小写十六进制字符串。
fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

/// 确保更新后的可执行文件具备执行权限。
///
/// 平台差异：Unix 需显式 chmod 0o755；Windows 的可执行性由 .exe 扩展名
/// 决定，无需处理。
///
/// # Errors
/// Unix 上读取或设置权限失败时返回 Err。
fn make_executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(path)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions)?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// 非 Windows 平台的自更新落地：直接把新可执行文件重命名覆盖旧文件，
/// 随后带"跳过更新"环境变量拉起新进程。
///
/// Unix 允许覆盖正在运行的程序文件（inode 已映射），因此无需助手进程。
///
/// # Errors
/// 重命名或拉起新进程失败时返回 Err。
#[cfg(not(windows))]
fn replace_launcher_and_restart(current_exe: &Path, update_path: &Path) -> Result<()> {
    fs::rename(update_path, current_exe).with_context(|| {
        t!(
            "errors.replace_launcher_failed",
            error = current_exe.display().to_string()
        )
    })?;
    Command::new(current_exe)
        .args(restart_arguments())
        .env(LAUNCHER_UPDATE_SKIP_ENV, "1")
        .spawn()
        .with_context(|| {
            t!(
                "errors.restart_launcher_failed",
                error = current_exe.display().to_string()
            )
        })?;
    Ok(())
}

/// Windows 平台的自更新落地：运行中的 exe 无法直接覆盖自身，因此先复制
/// 自身为临时助手进程，再由助手等待本进程退出后完成替换与重启。
///
/// # Errors
/// 复制自身或启动助手失败时返回 Err。
#[cfg(windows)]
fn replace_launcher_and_restart(current_exe: &Path, update_path: &Path) -> Result<()> {
    let helper_path = std::env::temp_dir().join(format!(
        "azurpilot-launcher-update-helper-{}.exe",
        std::process::id()
    ));

    fs::copy(current_exe, &helper_path).with_context(|| {
        t!(
            "errors.copy_file_failed",
            src = current_exe.display().to_string(),
            dest = helper_path.display().to_string()
        )
    })?;

    use std::os::windows::process::CommandExt;
    use winapi::um::winbase::CREATE_NO_WINDOW;
    // CREATE_NO_WINDOW：助手是控制台程序的副本，执行时避免闪出黑窗。
    Command::new(&helper_path)
        .arg(LAUNCHER_UPDATE_APPLY_ARG)
        .arg(current_exe)
        .arg(update_path)
        .args(std::env::args_os().skip(1))
        .env(LAUNCHER_UPDATE_SKIP_ENV, "1")
        .env(LAUNCHER_UPDATE_NO_CONSOLE_ENV, "1")
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .with_context(|| {
            t!(
                "errors.start_update_script_failed",
                error = helper_path.display().to_string()
            )
        })?;
    Ok(())
}

/// Windows 更新助手模式入口：检查命令行是否携带 --apply-launcher-update。
///
/// 命中时按"目标 exe 路径 + 更新载荷路径"执行替换并重启，返回 Ok(true)
/// 表示本进程以助手身份完成使命，main 应直接返回、不再走正常启动流程。
///
/// # Errors
/// 有标记但缺少路径参数，或替换过程失败时返回 Err。
#[cfg(windows)]
pub(crate) fn try_apply_launcher_update_from_args() -> Result<bool> {
    use std::ffi::OsStr;

    // argv[1] 是模式标记，argv[2]/argv[3] 分别为目标 exe 与更新载荷路径。
    let mut args = std::env::args_os();
    let _ = args.next();
    let Some(mode) = args.next() else {
        return Ok(false);
    };
    if mode != OsStr::new(LAUNCHER_UPDATE_APPLY_ARG) {
        return Ok(false);
    }

    let target_path = args
        .next()
        .ok_or_else(|| anyhow!("missing launcher update target path"))?;
    let update_path = args
        .next()
        .ok_or_else(|| anyhow!("missing launcher update payload path"))?;
    apply_launcher_update_and_restart(PathBuf::from(target_path), PathBuf::from(update_path))?;
    Ok(true)
}

/// 助手核心逻辑：以 1 秒间隔至多重试 60 次替换目标 exe（等待旧进程退出并
/// 释放文件占用），成功后重启启动器并把助手自身的临时副本登记为重启后删除。
///
/// # Errors
/// 60 次重试后仍无法替换时返回最后一次的 Err。
#[cfg(windows)]
fn apply_launcher_update_and_restart(target_path: PathBuf, update_path: PathBuf) -> Result<()> {
    let mut last_error = None;
    // 每次失败休眠 1 秒再试：给旧进程留出退出并释放 exe 句柄的时间。
    for _ in 0..60 {
        match move_file_replace(&update_path, &target_path) {
            Ok(()) => {
                restart_launcher_after_update(&target_path)?;
                schedule_file_delete_on_reboot(&std::env::current_exe()?);
                return Ok(());
            }
            Err(err) => {
                last_error = Some(err);
                thread::sleep(Duration::from_secs(1));
            }
        }
    }

    Err(last_error.unwrap_or_else(|| anyhow!("launcher update replacement timed out")))
}

/// 调用 Win32 MoveFileExW 以"替换已存在 + 允许跨卷 + 直写磁盘"标志移动
/// 文件，实现覆盖式替换。
///
/// # Errors
/// API 返回 0（替换失败）时返回携带 last_os_error 的 Err。
#[cfg(windows)]
fn move_file_replace(from: &Path, to: &Path) -> Result<()> {
    use winapi::um::winbase::{
        MoveFileExW, MOVEFILE_COPY_ALLOWED, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };

    let from_wide = path_to_wide(from);
    let to_wide = path_to_wide(to);
    let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_COPY_ALLOWED | MOVEFILE_WRITE_THROUGH;
    let moved = unsafe { MoveFileExW(from_wide.as_ptr(), to_wide.as_ptr(), flags) };
    if moved == 0 {
        return Err(anyhow!(
            "{}: {}",
            t!(
                "errors.replace_launcher_failed",
                error = to.display().to_string()
            ),
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

/// 更新落地后重启启动器：带"跳过更新"与"无控制台"环境变量拉起新 exe。
///
/// # Errors
/// 进程创建失败时返回 Err。
#[cfg(windows)]
fn restart_launcher_after_update(target_path: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    use winapi::um::winbase::CREATE_NO_WINDOW;

    Command::new(target_path)
        .args(restart_arguments())
        .env(LAUNCHER_UPDATE_SKIP_ENV, "1")
        .env(LAUNCHER_UPDATE_NO_CONSOLE_ENV, "1")
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .with_context(|| {
            t!(
                "errors.restart_launcher_failed",
                error = target_path.display().to_string()
            )
        })?;
    Ok(())
}

/// 把指定文件登记为系统重启时删除（MOVEFILE_DELAY_UNTIL_REBOOT）。
/// 此处用于清理更新助手自身（旧启动器的临时副本）；登记失败无伤大雅，
/// 因此忽略返回值。
#[cfg(windows)]
fn schedule_file_delete_on_reboot(path: &Path) {
    use std::ptr;
    use winapi::um::winbase::{MoveFileExW, MOVEFILE_DELAY_UNTIL_REBOOT};

    let path_wide = path_to_wide(path);
    let _ = unsafe { MoveFileExW(path_wide.as_ptr(), ptr::null(), MOVEFILE_DELAY_UNTIL_REBOOT) };
}

/// 把路径编码为以空终止符结尾的 Windows 宽字符（UTF-16），供 Win32 API 使用。
#[cfg(windows)]
fn path_to_wide(path: &Path) -> Vec<u16> {
    use std::{iter, os::windows::ffi::OsStrExt};

    path.as_os_str()
        .encode_wide()
        .chain(iter::once(0))
        .collect()
}

/// updater 纯函数与下载引擎的单元测试
#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows::backend_unready_error;

    /// 有界本地服务，避免重试回归时因缺少预期请求而永久挂起测试。
    fn download_test_server(
        requests: usize,
        handle: impl Fn(usize, &mut std::net::TcpStream) + Send + Sync + 'static,
    ) -> (String, thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/launcher", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let server = thread::spawn(move || {
            let handle = Arc::new(handle);
            let started_at = Instant::now();
            let mut workers = Vec::new();
            while workers.len() < requests {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        stream
                            .set_read_timeout(Some(Duration::from_secs(10)))
                            .unwrap();
                        stream
                            .set_write_timeout(Some(Duration::from_secs(10)))
                            .unwrap();
                        let index = workers.len();
                        let handle = handle.clone();
                        workers.push(thread::spawn(move || handle(index, &mut stream)));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            started_at.elapsed() < Duration::from_secs(15),
                            "missing download request"
                        );
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("accept download request: {error}"),
                }
            }
            for worker in workers {
                worker.join().unwrap();
            }
        });
        (url, server)
    }

    fn download_test_request(stream: &mut std::net::TcpStream) -> String {
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            assert_eq!(
                stream.read(&mut byte).unwrap(),
                1,
                "incomplete HTTP request"
            );
            request.push(byte[0]);
        }
        String::from_utf8(request).unwrap()
    }

    fn download_test_range(request: &str) -> (usize, usize) {
        request
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                if !key.eq_ignore_ascii_case("range") {
                    return None;
                }
                let (start, end) = value.trim().strip_prefix("bytes=")?.split_once('-')?;
                Some((start.parse().unwrap(), end.parse().unwrap()))
            })
            .expect("Range header")
    }

    fn download_test_client() -> Client {
        Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
    }

    #[test]
    fn mirror_chyan_requests_only_the_published_full_payload_variants() {
        for (platform, (os, arch)) in [
            ("windows-x86_64", ("win", "x64")),
            ("windows-aarch64", ("win", "arm64")),
            ("darwin-aarch64", ("macos", "arm64")),
            ("linux-x86_64", ("linux", "x64")),
        ] {
            let target = mirror_chyan_platform(platform).unwrap();
            let url = mirror_chyan_request_url(target, Some("test+cdk&x=%"));
            assert_eq!(url.path(), "/api/resources/AzurPilotLauncherUpdater/latest");
            let pairs: HashMap<_, _> = url.query_pairs().collect();
            assert_eq!(pairs["os"], os);
            assert_eq!(pairs["arch"], arch);
            assert_eq!(pairs["channel"], "stable");
            assert_eq!(pairs["current_version"], "");
            assert_eq!(pairs["cdk"], "test+cdk&x=%");
            assert_eq!(mirror_chyan_request_url(target, None).query_pairs()
                .find(|(key, _)| key == "cdk")
                .map(|(_, value)| value.into_owned()),
                Some(String::new()));
        }
        assert!(mirror_chyan_platform("linux-aarch64").is_none());
        assert!(mirror_chyan_platform("darwin-x86_64").is_none());
    }

    fn test_manifest(version: &str) -> LauncherUpdateManifest {
        serde_json::from_value(serde_json::json!({
            "version": version,
            "notes": "manifest notes",
            "platforms": {
                "windows-x86_64": {
                    "url": "https://updates.example/launcher.exe",
                    "sha256": "a".repeat(64)
                }
            }
        }))
        .unwrap()
    }

    fn test_mirror_payload(
        version: &str,
        release_note: Option<&str>,
        url: Option<&str>,
        sha256: Option<&str>,
        update_type: Option<&str>,
    ) -> MirrorChyanPayload {
        let mut value = serde_json::json!({ "version_name": version });
        if let Some(note) = release_note {
            value["release_note"] = serde_json::Value::String(note.into());
        }
        if let Some(url) = url {
            value["url"] = serde_json::Value::String(url.into());
        }
        if let Some(sha256) = sha256 {
            value["sha256"] = serde_json::Value::String(sha256.into());
        }
        if let Some(kind) = update_type {
            value["update_type"] = serde_json::Value::String(kind.into());
        }
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn mirror_chyan_version_check_uses_latest_version_name() {
        let manifest = test_manifest("3.1.4");
        let mirror = test_mirror_payload(
            "v3.1.5",
            Some("修复若干问题"),
            Some("https://cdn.example.com/launcher.exe?token=example"),
            Some(&"B".repeat(64)),
            Some("full"),
        );
        let update = select_update_with_mirror(
            Some(&manifest),
            &mirror,
            "3.1.4",
            UpdateChannel::Stable,
            "windows-x86_64",
        )
        .unwrap()
        .unwrap();
        assert_eq!(update.version, "3.1.5");
        assert_eq!(update.notes.as_deref(), Some("修复若干问题"));
        assert_eq!(
            update.payload.url,
            "https://cdn.example.com/launcher.exe?token=example"
        );
        assert_eq!(update.payload.sha256, "B".repeat(64));
        assert!(update.payload.github_url.is_none());
        assert!(update.mirror_chyan_payload);
    }

    #[test]
    fn mirror_chyan_version_check_applies_to_every_download_source() {
        // 版本号检查与「更新下载源」无关：任何下载源都以 Mirror 酱返回的新版本为准。
        let manifest = test_manifest("3.1.4");
        let mirror = test_mirror_payload(
            "v3.1.5",
            Some("修复若干问题"),
            Some("https://cdn.example.com/launcher.exe?token=example"),
            Some(&"B".repeat(64)),
            Some("full"),
        );
        let update = select_update_with_mirror(
            Some(&manifest),
            &mirror,
            "3.1.4",
            UpdateChannel::Stable,
            "windows-x86_64",
        )
        .unwrap()
        .unwrap();
        for source in [
            UpdateSource::Auto,
            UpdateSource::Official,
            UpdateSource::Github,
            UpdateSource::Cloudflare,
            UpdateSource::Cnb,
            UpdateSource::Gitcode,
            UpdateSource::MirrorChyan,
        ] {
            assert!(
                should_use_mirror_chyan_download(source, UpdateChannel::Stable, true),
                "{source:?} should download the MirrorChyan payload over a single connection"
            );
        }
        assert!(!should_use_mirror_chyan_download(
            UpdateSource::Github,
            UpdateChannel::Stable,
            false
        ));
        assert!(should_use_mirror_chyan_download(
            UpdateSource::MirrorChyan,
            UpdateChannel::Stable,
            false
        ));
        assert!(!should_use_mirror_chyan_download(
            UpdateSource::MirrorChyan,
            UpdateChannel::Canary,
            true
        ));
        assert_eq!(update.version, "3.1.5");
    }

    #[test]
    fn mirror_chyan_version_check_falls_back_to_manifest_when_not_newer_or_no_payload() {
        // 清单与 Mirror 酱版本一致：沿用清单的载荷镜像与更新说明。
        let manifest = test_manifest("3.1.5");
        let same = test_mirror_payload("3.1.5", Some("null"), None, None, None);
        let update = select_update_with_mirror(
            Some(&manifest),
            &same,
            "3.1.4",
            UpdateChannel::Stable,
            "windows-x86_64",
        )
        .unwrap()
        .unwrap();
        assert_eq!(update.version, "3.1.5");
        assert_eq!(update.payload.url, "https://updates.example/launcher.exe");
        assert_eq!(update.notes.as_deref(), Some("manifest notes"));

        // Mirror 酱更新但未返回下载地址（如未填 CDK）：回退清单结果。
        let stale = test_manifest("3.1.4");
        let newer_without_url = test_mirror_payload("3.1.6", Some("新版本"), None, None, None);
        let fallback = select_update_with_mirror(
            Some(&stale),
            &newer_without_url,
            "3.1.4",
            UpdateChannel::Stable,
            "windows-x86_64",
        )
        .unwrap();
        assert!(fallback.is_none());

        // Mirror 酱版本不高于本地：视为已是最新。
        let current = test_mirror_payload("3.1.5", None, None, None, None);
        assert!(select_update_with_mirror(
            Some(&test_manifest("3.1.4")),
            &current,
            "3.1.5",
            UpdateChannel::Stable,
            "windows-x86_64",
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn mirror_chyan_version_check_rejects_incremental_payload() {
        let mirror = test_mirror_payload(
            "3.1.5",
            None,
            Some("https://cdn.example.com/launcher.exe"),
            Some(&"b".repeat(64)),
            Some("incremental"),
        );
        let error = select_update_with_mirror(
            None,
            &mirror,
            "3.1.4",
            UpdateChannel::Stable,
            "windows-x86_64",
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("non-full"));
    }

    #[test]
    fn mirror_chyan_download_must_match_the_manifest_version_and_sha256() {
        let update = AvailableUpdate {
            version: "3.2.0".into(),
            notes: None,
            payload: serde_json::from_value(serde_json::json!({
                "url": "https://example.com/launcher.exe",
                "sha256": "a".repeat(64),
            }))
            .unwrap(),
            channel: UpdateChannel::Stable,
            mirror_chyan_payload: false,
        };
        let mut payload: MirrorChyanPayload = serde_json::from_value(serde_json::json!({
            "version_name": "v3.2.0",
            "url": "https://cdn.example.com/launcher.exe?token=example",
            "sha256": "A".repeat(64),
            "filesize": 12345,
            "update_type": "full",
        }))
        .unwrap();
        assert!(payload.url_for(&update).unwrap().is_some());
        payload.update_type = Some("incremental".into());
        assert!(payload.url_for(&update).is_err());
        payload.update_type = None;
        payload.sha256 = Some("b".repeat(64));
        assert!(payload.url_for(&update).is_err());
        payload.url = None;
        payload.sha256 = None;
        assert!(payload.url_for(&update).unwrap().is_none());
        payload.version_name = "3.1.2".into();
        assert!(payload.url_for(&update).is_err());
    }

    #[test]
    fn launcher_download_retry_after_and_retry_budget() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let mut headers = HeaderMap::new();
        for (value, expected) in [
            ("12".to_string(), Some(Duration::from_secs(12))),
            (
                httpdate::fmt_http_date(now + Duration::from_secs(30)),
                Some(Duration::from_secs(30)),
            ),
            (
                httpdate::fmt_http_date(now - Duration::from_secs(30)),
                Some(Duration::ZERO),
            ),
            ("invalid".to_string(), None),
            (u64::MAX.to_string(), Some(Duration::from_secs(86_400))),
        ] {
            headers.insert(RETRY_AFTER, HeaderValue::from_str(&value).unwrap());
            assert_eq!(launcher_update_retry_after(&headers, now), expected);
        }
        let limited = anyhow::Error::new(LauncherUpdateDownloadRetry {
            reason: "429".into(),
            rate_limited: true,
            retry_after: Some(Duration::from_secs(120)),
        });
        let transient = anyhow::Error::new(LauncherUpdateDownloadRetry {
            reason: "503".into(),
            rate_limited: false,
            retry_after: None,
        });
        let mut retry = LauncherUpdateRetryState::new();
        for _ in 0..32 {
            assert!(retry.retry_delay(&limited).unwrap() >= Duration::from_secs(120));
        }
        for _ in 0..LAUNCHER_UPDATE_MAX_TRANSIENT_RETRIES {
            assert!(retry.retry_delay(&transient).is_some());
        }
        assert!(retry.retry_delay(&transient).is_none());
        assert!(retry.retry_delay(&limited).is_some());
        assert!(retry.retry_delay(&anyhow!("disk full")).is_none());
    }

    #[test]
    fn launcher_download_probe_and_sequential_retry_transient_statuses() {
        let (url, server) = download_test_server(4, |index, stream| {
            let request = download_test_request(stream);
            let response = match index {
                0 => "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                1 => {
                    assert_eq!(download_test_range(&request), (0, 0));
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/4\r\nContent-Length: 1\r\nConnection: close\r\n\r\na"
                }
                2 => "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                _ => "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nalas",
            };
            stream.write_all(response.as_bytes()).unwrap();
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let client = download_test_client();
        assert_eq!(
            launcher_update_range_total(&client, &url, &cancel).unwrap(),
            Some(4)
        );
        let temp = TempDirBuilder::new().tempdir().unwrap();
        let output = temp.path().join("update.part");
        assert_eq!(
            download_launcher_update_sequential(&client, &url, &output, Some(4), |_| {}, &cancel)
                .unwrap(),
            4
        );
        assert_eq!(fs::read(output).unwrap(), b"alas");
        server.join().unwrap();
    }

    #[test]
    fn parallel_launcher_download_keeps_successes_and_reduces_concurrency() {
        use std::sync::{atomic::AtomicUsize, Barrier, Mutex};
        let barrier = Arc::new(Barrier::new(4));
        let requested = Arc::new(Mutex::new(Vec::new()));
        let retry_active = Arc::new(AtomicUsize::new(0));
        let retry_peak = Arc::new(AtomicUsize::new(0));
        let server_requests = requested.clone();
        let peak = retry_peak.clone();
        let (url, server) = download_test_server(6, move |index, stream| {
            let (start, end) = download_test_range(&download_test_request(stream));
            server_requests.lock().unwrap().push(start);
            if index < 4 {
                barrier.wait();
                if start >= 8 {
                    stream.write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                    return;
                }
            } else {
                let active = retry_active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(active, Ordering::SeqCst);
            }
            let headers = format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/16\r\nContent-Length: 4\r\nConnection: close\r\n\r\n");
            stream.write_all(headers.as_bytes()).unwrap();
            // 成功响应在其他连接报 429 后仍处于传输中，不应被中断。
            thread::sleep(Duration::from_millis(200));
            stream.write_all(&b"abcdefghijklmnop"[start..=end]).unwrap();
            if index >= 4 {
                retry_active.fetch_sub(1, Ordering::SeqCst);
            }
        });
        let temp = TempDirBuilder::new().tempdir().unwrap();
        let output = temp.path().join("update.part");
        let ranges: Vec<_> = (0..4)
            .map(|i| LauncherUpdateByteRange {
                start: i * 4,
                end: i * 4 + 3,
            })
            .collect();
        download_launcher_update_parallel(
            &download_test_client(),
            &url,
            16,
            &ranges,
            &output,
            &mut |_| {},
            &Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        server.join().unwrap();
        assert_eq!(fs::read(output).unwrap(), b"abcdefghijklmnop");
        let mut requests = requested.lock().unwrap().clone();
        requests.sort_unstable();
        assert_eq!(requests, [0, 4, 8, 8, 12, 12]);
        assert_eq!(retry_peak.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn parallel_launcher_download_reuses_successful_connection_after_429() {
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let rate_limited_at = std::sync::Mutex::new(None);
        let (url, server) = download_test_server(2, move |_, stream| {
            let (start, _) = download_test_range(&download_test_request(stream));
            barrier.wait();
            if start == 4 {
                *rate_limited_at.lock().unwrap() = Some(Instant::now());
                stream.write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 3\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            } else {
                stream.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/8\r\nContent-Length: 4\r\n\r\n").unwrap();
                thread::sleep(Duration::from_millis(200));
                stream.write_all(b"abcd").unwrap();
                assert_eq!(download_test_range(&download_test_request(stream)), (4, 7));
                assert!(
                    rate_limited_at.lock().unwrap().unwrap().elapsed() >= Duration::from_secs(3),
                    "Retry-After was ignored"
                );
                stream.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 4-7/8\r\nContent-Length: 4\r\nConnection: close\r\n\r\nefgh").unwrap();
            }
        });
        let temp = TempDirBuilder::new().tempdir().unwrap();
        let output = temp.path().join("update.part");
        let ranges = [
            LauncherUpdateByteRange { start: 0, end: 3 },
            LauncherUpdateByteRange { start: 4, end: 7 },
        ];
        download_launcher_update_parallel(
            &download_test_client(),
            &url,
            8,
            &ranges,
            &output,
            &mut |_| {},
            &Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(fs::read(output).unwrap(), b"abcdefgh");
        server.join().unwrap();
    }

    #[test]
    fn parallel_launcher_download_resumes_interrupted_range() {
        let (url, server) = download_test_server(2, |index, stream| {
            let range = download_test_range(&download_test_request(stream));
            if index == 0 {
                assert_eq!(range, (0, 7));
                stream.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-7/8\r\nContent-Length: 8\r\nConnection: close\r\n\r\nabcd").unwrap();
                thread::sleep(Duration::from_millis(100));
            } else {
                assert_eq!(range, (4, 7));
                stream.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 4-7/8\r\nContent-Length: 4\r\nConnection: close\r\n\r\nefgh").unwrap();
            }
        });
        let temp = TempDirBuilder::new().tempdir().unwrap();
        let output = temp.path().join("update.part");
        let ranges = [LauncherUpdateByteRange { start: 0, end: 7 }];
        let mut progress = Vec::new();
        download_launcher_update_parallel(
            &download_test_client(),
            &url,
            8,
            &ranges,
            &output,
            &mut |update| progress.push(update.progress),
            &Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(fs::read(output).unwrap(), b"abcdefgh");
        assert!(progress.windows(2).all(|pair| pair[0] <= pair[1]));
        server.join().unwrap();
    }

    #[test]
    fn parallel_launcher_download_can_cancel_long_rate_limit_wait() {
        let (url, server) = download_test_server(1, |_, stream| {
            download_test_request(stream);
            stream.write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 3600\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        });
        let temp = TempDirBuilder::new().tempdir().unwrap();
        let output = temp.path().join("update.part");
        let cancel = Arc::new(AtomicBool::new(false));
        let started_at = Instant::now();
        let result = download_launcher_update_parallel(
            &download_test_client(),
            &url,
            8,
            &[LauncherUpdateByteRange { start: 0, end: 7 }],
            &output,
            &mut |_| {
                cancel.store(true, Ordering::SeqCst);
            },
            &cancel,
        );
        assert!(result.is_err());
        assert!(started_at.elapsed() < Duration::from_secs(2));
        assert!(!output.exists());
        server.join().unwrap();
    }

    #[test]
    fn parallel_launcher_download_rejects_permanent_http_and_invalid_ranges() {
        for response in [
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-7/9\r\nContent-Length: 8\r\nConnection: close\r\n\r\nabcdefgh",
        ] {
            let (url, server) = download_test_server(1, move |_, stream| {
                download_test_request(stream);
                stream.write_all(response.as_bytes()).unwrap();
            });
            let temp = TempDirBuilder::new().tempdir().unwrap();
            let output = temp.path().join("update.part");
            let cancel = Arc::new(AtomicBool::new(false));
            let error = download_launcher_update_parallel(&download_test_client(), &url, 8, &[LauncherUpdateByteRange { start: 0, end: 7 }], &output, &mut |_| {}, &cancel).unwrap_err();
            assert!(error.downcast_ref::<LauncherUpdateDownloadRetry>().is_none());
            assert!(!cancel.load(Ordering::SeqCst));
            assert!(!output.exists());
            server.join().unwrap();
        }
    }

    #[test]
    fn update_helper_preserves_minimized_argument() {
        let args = [
            "--apply-launcher-update",
            "target.exe",
            "update.exe",
            "--start-minimized",
        ]
        .into_iter()
        .map(std::ffi::OsString::from)
        .collect();
        assert_eq!(
            restart_arguments_from(args),
            ["--start-minimized"].map(std::ffi::OsString::from)
        );
    }

    /// backend_unready_error 携带日志失败原因时拼接展示，无原因时保持原样。
    #[test]
    fn backend_unready_error_carries_the_reason_from_the_log() {
        let with_reason = backend_unready_error(
            anyhow!("connect failed"),
            Some("React 前端构建失败".to_owned()),
        );
        assert!(format!("{with_reason:#}").contains("React 前端构建失败"));

        let without_reason = backend_unready_error(anyhow!("connect failed"), None);
        assert_eq!(format!("{without_reason:#}"), "connect failed");
    }

    /// 版本比较：合法版本可比较，非法版本返回 None。
    #[test]
    fn test_launcher_update_versions_must_be_valid() {
        let newer = |current: &str, latest: &str| {
            launcher_version_is_newer(current, latest, UpdateChannel::Stable)
        };
        assert_eq!(newer("2.1.6", "2.1.7"), Some(true));
        assert_eq!(newer("2.1.6", "2.1.6+build.1"), Some(false));
        assert_eq!(newer("2.1.6", "not-a-version"), None);
        assert_eq!(newer("2.1", "2.1.7"), None);
        assert_eq!(newer("2.1.6", "2.1.7-"), None);
    }

    /// 同主版本号的通道切换应选中目标通道的版本与载荷。
    #[test]
    fn launcher_update_selection_respects_selected_channel() {
        let canary_version = "3.0.3-canary.a5913db0.20261026100000";
        let platform_key = "windows-x86_64";
        let mut manifest: LauncherUpdateManifest = serde_json::from_value(serde_json::json!({
            "version": "3.0.3",
            "platforms": { platform_key: {
                "url": "https://updates.example/stable.exe", "sha256": "a".repeat(64)
            } },
            "canary": {
                "version": canary_version,
                "platforms": { platform_key: {
                    "url": "https://updates.example/canary.exe", "sha256": "b".repeat(64)
                } }
            }
        }))
        .unwrap();
        for (current, channel, expected_version) in [
            ("3.0.3", UpdateChannel::Stable, None),
            ("3.0.3", UpdateChannel::Canary, Some(canary_version)),
            (canary_version, UpdateChannel::Canary, None),
            (canary_version, UpdateChannel::Stable, Some("3.0.3")),
            (
                "3.0.3-canary.ffffffff.20261026090000",
                UpdateChannel::Canary,
                Some(canary_version),
            ),
            (
                "3.0.3-canary.00000000.20261026110000",
                UpdateChannel::Canary,
                None,
            ),
            ("3.0.4", UpdateChannel::Canary, None),
            (
                "3.0.4-canary.00000000.20261026110000",
                UpdateChannel::Stable,
                None,
            ),
            ("3.0.2", UpdateChannel::Canary, Some(canary_version)),
            (
                "3.0.2-canary.00000000.20261026110000",
                UpdateChannel::Stable,
                Some("3.0.3"),
            ),
        ] {
            let update = select_launcher_update(&manifest, current, channel, platform_key).unwrap();
            assert_eq!(
                update.as_ref().map(|update| update.version.as_str()),
                expected_version,
                "current={current}, channel={channel:?}"
            );
            if let Some(update) = update {
                let (url, digest) = match channel {
                    UpdateChannel::Stable => ("https://updates.example/stable.exe", "a".repeat(64)),
                    UpdateChannel::Canary => ("https://updates.example/canary.exe", "b".repeat(64)),
                };
                assert_eq!(update.payload.url, url);
                assert_eq!(update.payload.sha256, digest);
            }
        }
        manifest.canary = None;
        assert!(
            select_launcher_update(&manifest, "3.0.3", UpdateChannel::Canary, platform_key)
                .unwrap()
                .is_none()
        );
    }

    /// 金丝雀版本排序：时间戳后缀单调递增，正式通道优先同号正式版。
    #[test]
    fn test_launcher_update_channel_version_ordering() {
        let newer = |current: &str, latest: &str| {
            launcher_version_is_newer(current, latest, UpdateChannel::Stable)
        };
        assert_eq!(
            newer(
                "3.0.2-canary.9f3a2b1c.20261026175030",
                "3.0.2-canary.9f3a2b1c.20261026175102"
            ),
            Some(true)
        );
        assert_eq!(
            newer(
                "3.0.2-canary.9f3a2b1c.20261026175102",
                "3.0.2-canary.0a1b2c3d.20261026175030"
            ),
            Some(false)
        );
        // 正式版高于金丝雀：切回正式通道后能从金丝雀回到同号正式版。
        assert_eq!(
            newer("3.0.2-canary.9f3a2b1c.20261026175102", "3.0.2"),
            Some(true)
        );
        assert_eq!(
            newer("3.0.2", "3.0.2-canary.9f3a2b1c.20261026175102"),
            Some(false)
        );
        // core 提升时先按 core 比较，不受通道后缀影响。
        assert_eq!(
            newer("3.0.2-canary.9f3a2b1c.20261026175102", "3.0.3"),
            Some(true)
        );
    }

    /// 清单只有一个引导入口；服务器错误应返回，不访问任何备用地址。
    #[test]
    fn test_launcher_update_manifest_has_no_fallback() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let address = listener.local_addr().expect("test server address");
        let server = std::thread::spawn(move || {
            let responses = [
                (
                    "/primary",
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_owned(),
                ),
            ];

            for (expected_path, response) in responses {
                let (mut stream, _) = listener.accept().expect("accept manifest request");
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .expect("set read timeout");
                let mut request = Vec::new();
                loop {
                    let mut buffer = [0u8; 1024];
                    let read = stream.read(&mut buffer).expect("read manifest request");
                    assert!(read > 0, "manifest request ended before headers");
                    request.extend_from_slice(&buffer[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&request);
                assert!(request.starts_with(&format!("GET {expected_path} ")));
                stream
                    .write_all(response.as_bytes())
                    .expect("write manifest response");
            }
        });

        let client = Client::builder().no_proxy().build().expect("build client");
        let primary = format!("http://{address}/primary");
        let result = fetch_launcher_update_manifest_from_url(
            &client,
            &primary,
            &Arc::new(AtomicBool::new(false)),
        );

        assert!(result.is_err());
        server.join().expect("manifest server completed");
    }

    /// 载荷校验：仅接受 HTTPS URL 与合法 SHA-256 摘要。
    #[test]
    fn test_launcher_update_payload_requires_https_and_sha256() {
        let digest = "a".repeat(64);

        assert!(
            validate_launcher_update_payload("https://updates.example/launcher", &digest).is_ok()
        );
        assert!(
            validate_launcher_update_payload("http://updates.example/launcher", &digest).is_err()
        );
        assert!(validate_launcher_update_payload(
            "https://updates.example/launcher",
            "not-a-digest"
        )
        .is_err());
    }

    /// 字节区间切分：区间数量、覆盖范围与无重叠应满足约定。
    #[test]
    fn test_launcher_update_byte_ranges_cover_payload_once() {
        let total_bytes = LAUNCHER_UPDATE_MIN_CHUNK_BYTES * 8 + 17;
        let ranges = launcher_update_byte_ranges(total_bytes);

        assert_eq!(ranges.len(), LAUNCHER_UPDATE_MAX_CONNECTIONS);
        assert_eq!(ranges.first().map(|range| range.start), Some(0));
        assert_eq!(ranges.last().map(|range| range.end), Some(total_bytes - 1));
        assert_eq!(
            ranges
                .iter()
                .map(|range| range.end - range.start + 1)
                .sum::<u64>(),
            total_bytes
        );
        assert!(ranges
            .windows(2)
            .all(|pair| pair[0].end + 1 == pair[1].start));
    }

    /// Content-Range 解析：合法值与非法值（通配、倒序、无前缀）的处理。
    #[test]
    fn test_launcher_update_content_range_parser() {
        assert_eq!(
            parse_launcher_update_content_range("bytes 10-19/42"),
            Some((10, 19, 42))
        );
        assert_eq!(parse_launcher_update_content_range("bytes 0-0/*"), None);
        assert_eq!(parse_launcher_update_content_range("bytes 19-10/42"), None);
        assert_eq!(parse_launcher_update_content_range("not-a-range"), None);
    }

    /// 服务器忽略 Range 直接返回 200 时，探测应返回 None 以走顺序下载。
    #[test]
    fn test_launcher_update_range_probe_falls_back_when_ignored() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let address = listener.local_addr().expect("test server address");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept range probe");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("set read timeout");
            let mut request = Vec::new();
            loop {
                let mut buffer = [0u8; 1024];
                let read = stream.read(&mut buffer).expect("read range probe");
                assert!(read > 0, "range probe ended before headers");
                request.extend_from_slice(&buffer[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            assert!(String::from_utf8_lossy(&request)
                .lines()
                .any(|line| line.eq_ignore_ascii_case("range: bytes=0-0")));
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .expect("write range probe response");
        });

        let client = Client::builder().no_proxy().build().expect("build client");
        let url = format!("http://{address}/launcher");
        assert_eq!(
            launcher_update_range_total(&client, &url, &Arc::new(AtomicBool::new(false)))
                .expect("probe range support"),
            None
        );
        server.join().expect("range probe server completed");
    }

    /// 并行下载应按 Range 取回各分片，并合并出与原载荷一致的文件。
    #[test]
    fn test_parallel_launcher_update_download_merges_ranges() {
        let payload: Vec<u8> = (0..(LAUNCHER_UPDATE_MIN_CHUNK_BYTES * 2 + 17))
            .map(|index| (index % 251) as u8)
            .collect();
        let payload = Arc::new(payload);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let address = listener.local_addr().expect("test server address");
        let request_count = launcher_update_byte_ranges(payload.len() as u64).len() + 1;
        let server_payload = Arc::clone(&payload);
        let server = std::thread::spawn(move || {
            for _ in 0..request_count {
                let (mut stream, _) = listener.accept().expect("accept range request");
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .expect("set read timeout");
                let mut request = Vec::new();
                loop {
                    let mut buffer = [0u8; 1024];
                    let read = stream.read(&mut buffer).expect("read range request");
                    assert!(read > 0, "range request ended before headers");
                    request.extend_from_slice(&buffer[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }

                let request = String::from_utf8_lossy(&request);
                let range = request
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        if name.eq_ignore_ascii_case("range") {
                            value.trim().strip_prefix("bytes=")
                        } else {
                            None
                        }
                    })
                    .expect("range request header");
                let (start, end) = range.split_once('-').expect("range bounds");
                let start: usize = start.parse().expect("range start");
                let end: usize = end.parse().expect("range end");
                assert!(start <= end && end < server_payload.len());
                let body = &server_payload[start..=end];
                let response = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                    body.len(),
                    start,
                    end,
                    server_payload.len()
                );
                stream
                    .write_all(response.as_bytes())
                    .expect("write headers");
                stream.write_all(body).expect("write range body");
            }
        });

        let client = Client::builder().no_proxy().build().expect("build client");
        let url = format!("http://{address}/launcher");
        let temp_dir = TempDirBuilder::new()
            .prefix("launcher-range-test-")
            .tempdir()
            .unwrap();
        let part_path = temp_dir.path().join("launcher.part");
        let total_bytes =
            launcher_update_range_total(&client, &url, &Arc::new(AtomicBool::new(false)))
                .expect("probe range support")
                .expect("server supports ranges");
        let ranges = launcher_update_byte_ranges(total_bytes);
        let mut progress = Vec::new();

        let downloaded = download_launcher_update_parallel(
            &client,
            &url,
            total_bytes,
            &ranges,
            &part_path,
            &mut |update| progress.push(update.progress),
            &Arc::new(AtomicBool::new(false)),
        )
        .expect("parallel launcher download");

        assert_eq!(downloaded, payload.len() as u64);
        let merged = fs::read(&part_path).expect("read merged file");
        assert_eq!(merged.as_slice(), payload.as_slice());
        assert!(progress
            .iter()
            .any(|value| *value > f64::from(LAUNCHER_UPDATE_DOWNLOAD_PROGRESS_START)));
        server.join().expect("range server completed");
    }

    /// 校验晋升：摘要匹配才允许重命名落地，不匹配时清理半成品。
    #[test]
    fn test_launcher_update_promotion_requires_valid_digest() {
        let temp_dir = TempDirBuilder::new()
            .prefix("launcher-promotion-test-")
            .tempdir()
            .unwrap();
        let part_path = temp_dir.path().join("launcher.part");
        let update_path = temp_dir.path().join("launcher.update");
        fs::write(&part_path, b"verified update").expect("write update part");
        let digest = sha256_file(&part_path).expect("hash update part");

        assert_eq!(
            verify_and_promote_launcher_update(&part_path, &update_path, &digest)
                .expect("promote verified update"),
            b"verified update".len() as u64
        );
        assert!(!part_path.exists());
        assert_eq!(
            fs::read(&update_path).expect("read promoted update"),
            b"verified update"
        );

        let failed_part_path = temp_dir.path().join("failed.part");
        let failed_update_path = temp_dir.path().join("failed.update");
        fs::write(&failed_part_path, b"unverified update").expect("write failed update part");
        assert!(verify_and_promote_launcher_update(
            &failed_part_path,
            &failed_update_path,
            &"0".repeat(64),
        )
        .is_err());
        assert!(!failed_part_path.exists());
        assert!(!failed_update_path.exists());
    }
}
