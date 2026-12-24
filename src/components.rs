//! 运行组件与部署引导协议。
//!
//! 部署阶段只下载两类内容：CI 打包的 `git`/`adb` 二进制组件（内容寻址
//! ZIP，经事务提交），以及后端仓库 master 分支上的 deploy 部署脚本与
//! `config/deploy.template*.yaml` 模板（清单由 CI 写入 stable.json 的
//! `runtime.deploy`，启动器从 CNB/GitHub raw 下载同一提交并校验摘要）。`config/` 下的 json 与其余文件一律不下载、不修改。
//!
//! Python、依赖、源码与前端均不在部署范围：它们由启动阶段经内嵌 uv 与
//! deploy 脚本（`deploy.git` / `deploy.app` / uv sync）自行安装拉取。
use crate::http_client::Client;
use crate::{
    launcher::ensure_not_cancelled,
    progress::SplashUpdate,
    sources::{DownloadSource, Preferences},
};
use anyhow::{bail, Context, Result};
use rust_i18n::t;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{atomic::AtomicBool, Arc},
    time::Duration,
};
use tracing::{info, warn};

const IDS: [&str; 2] = ["git", "adb"];
const RECEIPT: &str = ".azurpilot/installed.json";
const CACHED_MANIFEST: &str = ".azurpilot/runtime.json";
const TRANSACTION: &str = ".azurpilot/transaction";
pub(crate) const TOOLS_DIR: &str = ".azurpilot/tools";
const MANIFEST_URLS: [&str; 1] = [crate::updater::LAUNCHER_UPDATE_URL];
/// 引导清单必须包含的入口文件；是否齐备仍按完整文件清单判定。
const BOOTSTRAP_MARKER: &str = "deploy/installer.py";

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub(crate) struct Component {
    pub id: String,
    pub sha256: String,
    pub size: u64,
    pub urls: Vec<String>,
}

#[derive(Deserialize)]
struct StableRuntimeEnvelope {
    runtime: Manifest,
}

/// deploy 引导下载信息：固定提交的 raw 基址与文件摘要，由 CI 生成。
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub(crate) struct DeployBootstrap {
    pub bases: Vec<String>,
    pub files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<BTreeMap<String, String>>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Manifest {
    pub schema: u32,
    pub revision: String,
    pub platforms: BTreeMap<String, Vec<Component>>,
    #[serde(default)]
    pub deploy: DeployBootstrap,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
struct InstalledComponent {
    sha256: String,
    files: BTreeMap<String, u64>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Receipt {
    manifest: Manifest,
    platform: String,
    components: BTreeMap<String, InstalledComponent>,
    #[serde(default)]
    bootstrap_files: BTreeSet<String>,
    #[serde(default)]
    bootstrap_hashes: BTreeMap<String, String>,
}
#[derive(Deserialize, Serialize)]
struct Change {
    path: String,
    existed: bool,
}

fn platform() -> String {
    // Windows ARM64 可运行完整的 x64 git/ADB，统一使用 x64 二进制。
    let arch = if cfg!(windows) {
        "x86_64"
    } else {
        std::env::consts::ARCH
    };
    format!("{}-{arch}", std::env::consts::OS)
}

fn read_receipt(root: &Path) -> Result<Receipt> {
    let receipt: Receipt = serde_json::from_slice(&fs::read(root.join(RECEIPT))?)?;
    let expected = receipt.manifest.validate(&receipt.platform)?;
    if receipt.platform != platform() {
        bail!("Installed runtime belongs to another platform");
    }
    for (id, installed) in &receipt.components {
        if !IDS.contains(&id.as_str())
            || !valid_hash(&installed.sha256)
            || installed.files.is_empty()
        {
            bail!("Invalid installed component: {id}");
        }
        for name in installed.files.keys() {
            component_path(id, name)?;
        }
        validate_files(id, &installed.files)?;
        if !expected
            .iter()
            .any(|c| c.id == *id && c.sha256 == installed.sha256)
        {
            bail!("Installed component differs from manifest: {id}");
        }
    }
    for name in &receipt.bootstrap_files {
        bootstrap_path(name)?;
    }
    Ok(receipt)
}

fn intact(root: &Path, installed: &InstalledComponent) -> bool {
    !installed.files.is_empty()
        && installed.files.iter().all(|(name, size)| {
            secure_target(root, name).is_ok_and(|path| {
                fs::metadata(path).is_ok_and(|m| m.is_file() && (*size == 0 || m.len() > 0))
            })
        })
}

// 核心尚未落地时，只允许执行启动器完整下载并校验过的引导脚本。
pub(crate) fn core_checkout_present(root: &Path) -> bool {
    root.join("pyproject.toml").is_file()
        && root.join("gui.py").is_file()
        && root.join("module/api/app.py").is_file()
}

fn bootstrap_refresh_required(root: &Path, receipt: Option<&Receipt>) -> bool {
    if core_checkout_present(root) {
        return false;
    }
    let cancel = AtomicBool::new(false);
    !receipt.is_some_and(|receipt| {
        !receipt.bootstrap_files.is_empty()
            && receipt.bootstrap_files.len() == receipt.bootstrap_hashes.len()
            && receipt.bootstrap_files.iter().all(|name| {
                secure_target(root, name)
                    .and_then(|path| file_hash(&path, &cancel))
                    .is_ok_and(|(hash, size)| {
                        size > 0 && receipt.bootstrap_hashes.get(name) == Some(&hash)
                    })
            })
    })
}

/// 部署是否必需：引导物（git/adb 组件与 deploy 脚本）缺失或未完成时为真。
pub(crate) fn deployment_required(root: &Path) -> bool {
    if root.join(TRANSACTION).join("journal.json").exists() {
        return true;
    }
    let receipt = read_receipt(root).ok();
    if bootstrap_refresh_required(root, receipt.as_ref()) {
        return true;
    }
    let Some(receipt) = receipt else {
        return !existing_install_complete(root);
    };
    let bootstrap_missing = if receipt.bootstrap_files.is_empty() {
        !existing_install_complete(root)
    } else {
        receipt
            .bootstrap_files
            .iter()
            .any(|name| !bootstrap_file_ready(root, name))
    };
    bootstrap_missing
        || IDS
            .iter()
            .any(|id| !receipt.components.get(*id).is_some_and(|c| intact(root, c)))
}

pub(crate) fn remember_manifest(root: &Path, value: serde_json::Value) -> Result<()> {
    let manifest: Manifest = serde_json::from_value(value)?;
    manifest.validate(&platform())?;
    let target = secure_target(root, CACHED_MANIFEST)?;
    let parent = crate::fs_util::ensure_parent_dir(&target)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(&serde_json::to_vec(&manifest)?)?;
    temporary.as_file().sync_all()?;
    temporary.persist(target).map_err(|e| e.error)?;
    Ok(())
}

fn cached_manifest(root: &Path) -> Option<Manifest> {
    let manifest: Manifest =
        serde_json::from_slice(&fs::read(secure_target(root, CACHED_MANIFEST).ok()?).ok()?).ok()?;
    manifest.validate(&platform()).ok()?;
    Some(manifest)
}

/// Existing installations do not need a launcher-specific receipt. Check their
/// actual bootstrap files and configured tools without hashing their contents.
fn existing_install_complete(root: &Path) -> bool {
    let scripts_ready = if let Some(manifest) = cached_manifest(root) {
        manifest
            .deploy
            .files
            .iter()
            .filter(|name| name.starts_with("deploy/"))
            .all(|name| bootstrap_file_ready(root, name))
    } else {
        [
            "deploy/installer.py",
            "deploy/git.py",
            "deploy/app.py",
            "deploy/config.py",
            "deploy/atomic.py",
            "deploy/utils.py",
            "deploy/logger.py",
            "deploy/geo.py",
            "deploy/config_transaction.py",
            "deploy/frontend.py",
            "deploy/uv.py",
            "deploy/git_over_cdn/client.py",
            "deploy/git_over_cdn/endpoints.py",
        ]
        .iter()
        .all(|name| bootstrap_file_ready(root, name))
    };
    let templates = if cfg!(windows) {
        [
            "config/deploy.template.yaml",
            "config/deploy.template-cn.yaml",
        ]
    } else {
        [
            "config/deploy.template-linux.yaml",
            "config/deploy.template-linux-cn.yaml",
        ]
    };
    scripts_ready
        && (bootstrap_file_ready(root, "config/deploy.yaml")
            || templates
                .iter()
                .any(|name| bootstrap_file_ready(root, name)))
        && IDS.iter().all(|id| available_tool(root, id).is_some())
}

/// Prefer the managed tool layout, while retaining working paths from older
/// .venv installations and user configuration until an explicit repair.
pub(crate) fn available_tool(root: &Path, id: &str) -> Option<PathBuf> {
    let (managed, legacy, section, key) = match (id, cfg!(windows)) {
        ("git", true) => (
            ".azurpilot/tools/git/cmd/git.exe",
            ".venv/Scripts/git/cmd/git.exe",
            "Git",
            "GitExecutable",
        ),
        ("git", false) => (
            ".azurpilot/tools/git/bin/git",
            ".venv/bin/git",
            "Git",
            "GitExecutable",
        ),
        ("adb", true) => (
            ".azurpilot/tools/adb/adb.exe",
            ".venv/Scripts/adb.exe",
            "Adb",
            "AdbExecutable",
        ),
        ("adb", false) => (
            ".azurpilot/tools/adb/adb",
            ".venv/bin/adb",
            "Adb",
            "AdbExecutable",
        ),
        _ => return None,
    };
    let ready = |path: &Path| fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0);
    let managed_path = root.join(managed);
    if ready(&managed_path) {
        return Some(managed_path);
    }
    if let Some(config) = fs::read_to_string(root.join("config/deploy.yaml"))
        .ok()
        .and_then(|text| serde_yaml::from_str::<serde_json::Value>(&text).ok())
    {
        if let Some(value) = config
            .get("Deploy")
            .and_then(|d| d.get(section))
            .and_then(|s| s.get(key))
            .and_then(|v| v.as_str())
        {
            let path = root.join(value);
            if ready(&path) {
                return Some(path);
            }
        }
    }
    let legacy_path = root.join(legacy);
    ready(&legacy_path).then_some(legacy_path)
}

fn bootstrap_file_ready(root: &Path, name: &str) -> bool {
    secure_target(root, name).is_ok_and(|path| {
        fs::metadata(path).is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
    })
}

fn valid_hash(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

impl Manifest {
    fn validate(&self, target: &str) -> Result<&Vec<Component>> {
        if self.schema != 2
            || self.revision.len() != 40
            || !self.revision.bytes().all(|b| b.is_ascii_hexdigit())
        {
            bail!(t!("components.invalid_manifest"));
        }
        let components = self
            .platforms
            .get(target)
            .with_context(|| t!("components.unsupported", platform = target))?;
        let ids = components
            .iter()
            .map(|c| c.id.as_str())
            .collect::<BTreeSet<_>>();
        if ids != IDS.into_iter().collect() || components.len() != IDS.len() {
            bail!(t!("components.invalid_manifest"));
        }
        for component in components {
            if !valid_hash(&component.sha256)
                || component.size == 0
                || component.size > 16 * 1024 * 1024 * 1024
                || component.urls.is_empty()
                || component.urls.iter().any(|url| validate_url(url).is_err())
            {
                bail!(t!("components.invalid_manifest"));
            }
        }
        if self.deploy.bases.is_empty()
            || self
                .deploy
                .bases
                .iter()
                .any(|url| validate_url(url).is_err())
            || !self
                .deploy
                .files
                .iter()
                .any(|name| name == BOOTSTRAP_MARKER)
        {
            bail!(t!("components.invalid_manifest"));
        }
        for file in &self.deploy.files {
            bootstrap_path(file)?;
        }
        if let Some(hashes) = &self.deploy.sha256 {
            let revision_suffix = format!("/{}", self.revision);
            if hashes.len() != self.deploy.files.len()
                || self
                    .deploy
                    .files
                    .iter()
                    .any(|file| !hashes.get(file).is_some_and(|hash| valid_hash(hash)))
                || self
                    .deploy
                    .bases
                    .iter()
                    .any(|base| !base.ends_with(&revision_suffix))
            {
                bail!(t!("components.invalid_manifest"));
            }
        }
        Ok(components)
    }
}

fn validate_url(value: &str) -> Result<()> {
    let url = reqwest::Url::parse(value)?;
    let local = cfg!(any(test, debug_assertions))
        && url.scheme() == "http"
        && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
    if (url.scheme() != "https" && !local) || !url.username().is_empty() || url.password().is_some()
    {
        bail!("Component URL must use HTTPS without credentials");
    }
    Ok(())
}

fn client() -> Result<Client> {
    Ok(Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30 * 60))
        .user_agent(concat!("AzurPilotLauncher/", env!("CARGO_PKG_VERSION")))
        .redirect_limit(10)
        .build()?)
}

fn fetch_manifest(client: &Client, cancel: Arc<AtomicBool>) -> Result<Manifest> {
    #[cfg(debug_assertions)]
    let urls = std::env::var("AZURPILOT_STABLE_MANIFEST")
        .ok()
        .map(|u| vec![u])
        .unwrap_or_else(|| MANIFEST_URLS.iter().map(|u| (*u).into()).collect());
    #[cfg(not(debug_assertions))]
    let urls = MANIFEST_URLS
        .iter()
        .map(|u| (*u).to_owned())
        .collect::<Vec<_>>();
    let mut errors = Vec::new();
    for url in urls {
        ensure_not_cancelled(&cancel)?;
        let result: Result<Manifest> = (|| {
            validate_url(&url)?;
            let bytes = crate::http_client::read_limited(
                client.get(&url).timeout(Duration::from_secs(30)),
                2 * 1024 * 1024,
                cancel.clone(),
            )?;
            let envelope: StableRuntimeEnvelope = serde_json::from_slice(&bytes)
                .context("stable.json is missing valid runtime components")?;
            let manifest = envelope.runtime;
            manifest.validate(&platform())?;
            Ok(manifest)
        })();
        match result {
            Ok(manifest) => return Ok(manifest),
            Err(error) => {
                warn!("Component manifest {url}: {error:#}");
                errors.push(format!("{error:#}"));
            }
        }
    }
    bail!(t!("components.manifest_failed", error = errors.join("; ")))
}

pub(crate) fn deploy(
    root: &Path,
    progress: &mut impl FnMut(SplashUpdate),
    cancel: Arc<AtomicBool>,
    skip_update: bool,
    sources: &Preferences,
) -> Result<()> {
    install(root, progress, cancel, skip_update, false, sources)
}
pub(crate) fn repair(
    root: &Path,
    progress: &mut impl FnMut(SplashUpdate),
    cancel: Arc<AtomicBool>,
    sources: &Preferences,
) -> Result<()> {
    install(root, progress, cancel, false, true, sources)
}

fn install(
    root: &Path,
    progress: &mut impl FnMut(SplashUpdate),
    cancel: Arc<AtomicBool>,
    skip_update: bool,
    repair: bool,
    sources: &Preferences,
) -> Result<()> {
    progress(SplashUpdate::loading(
        t!("components.checking"),
        t!("components.checking_detail"),
        5,
    ));
    fs::create_dir_all(root)?;
    secure_target(root, RECEIPT)?;
    recover(root)?;
    let old = read_receipt(root).ok();
    let client = client()?;
    let manifest = if skip_update && old.is_some() {
        old.as_ref().unwrap().manifest.clone()
    } else {
        match fetch_manifest(&client, cancel.clone()) {
            Ok(manifest) => manifest,
            Err(error) => {
                ensure_not_cancelled(&cancel)?;
                if !repair && !deployment_required(root) {
                    warn!("Using complete installed runtime offline: {error:#}");
                    return Ok(());
                }
                old.as_ref()
                    .map(|r| r.manifest.clone())
                    .or_else(|| cached_manifest(root))
                    .ok_or(error)?
            }
        }
    };
    remember_manifest(root, serde_json::to_value(&manifest)?)?;
    apply_manifest(
        root, progress, cancel, manifest, old, &client, repair, sources,
    )
}

fn apply_manifest(
    root: &Path,
    progress: &mut impl FnMut(SplashUpdate),
    cancel: Arc<AtomicBool>,
    manifest: Manifest,
    old: Option<Receipt>,
    client: &Client,
    repair: bool,
    sources: &Preferences,
) -> Result<()> {
    let components = manifest.validate(&platform())?.iter().collect::<Vec<_>>();
    let transaction = secure_target(root, TRANSACTION)?;
    fs::create_dir_all(transaction.join("new"))?;
    let mut installed = BTreeMap::new();
    let mut changed = BTreeSet::new();
    for (index, component) in components.iter().enumerate() {
        ensure_not_cancelled(&cancel)?;
        let previous = old.as_ref().and_then(|r| r.components.get(&component.id));
        if !repair && previous.is_some_and(|p| p.sha256 == component.sha256 && intact(root, p)) {
            installed.insert(component.id.clone(), previous.unwrap().clone());
            continue;
        }
        let archive = download(
            root,
            component,
            client,
            cancel.clone(),
            sources.download_source,
            repair,
            |percent| {
                progress(SplashUpdate::loading(
                    t!("components.downloading"),
                    t!(
                        "components.download_detail",
                        component = component.id.as_str(),
                        percent = format!("{percent:.0}")
                    ),
                    6.0 + (index as f64 + percent / 100.0) / components.len() as f64 * 12.0,
                ));
            },
        )?;
        let record = unpack(&archive, component, &transaction.join("new"), &cancel)?;
        if let Some(previous) = previous {
            changed.extend(previous.files.keys().cloned());
        }
        changed.extend(record.files.keys().cloned());
        installed.insert(component.id.clone(), record);
    }
    // 二进制组件必须来自同一份清单，不能逐个提前提交。
    let mut owners = BTreeSet::new();
    for record in installed.values() {
        for name in record.files.keys() {
            if !owners.insert(name.to_lowercase()) {
                bail!("Overlapping component path: {name}");
            }
        }
    }
    let fresh_plan_changed = !core_checkout_present(root)
        && old.as_ref().is_some_and(|receipt| {
            receipt.manifest.revision != manifest.revision
                || receipt.manifest.deploy.files != manifest.deploy.files
                || receipt.manifest.deploy.sha256 != manifest.deploy.sha256
                || !receipt
                    .bootstrap_files
                    .contains(platform_template_file(sources))
        });
    let refresh_bootstrap =
        repair || fresh_plan_changed || bootstrap_refresh_required(root, old.as_ref());
    let bootstrap_root = if refresh_bootstrap {
        transaction.join("new")
    } else {
        root.to_path_buf()
    };
    let bootstrap_files = download_deploy_bootstrap(
        &bootstrap_root,
        &manifest,
        client,
        &cancel,
        sources,
        refresh_bootstrap,
        progress,
    )?;
    if refresh_bootstrap {
        changed.extend(bootstrap_files.iter().cloned());
    }
    let bootstrap_hashes = if refresh_bootstrap {
        bootstrap_files
            .iter()
            .map(|name| {
                let path = secure_target(&bootstrap_root, name)?;
                let (hash, _) = file_hash(&path, &cancel)?;
                Ok((name.clone(), hash))
            })
            .collect::<Result<BTreeMap<_, _>>>()?
    } else {
        old.map(|receipt| receipt.bootstrap_hashes)
            .unwrap_or_default()
    };
    let receipt = Receipt {
        manifest: manifest.clone(),
        platform: platform(),
        components: installed,
        bootstrap_files,
        bootstrap_hashes,
    };
    let target_receipt = transaction.join("new").join(RECEIPT);
    crate::fs_util::ensure_parent_dir(&target_receipt)?;
    fs::write(&target_receipt, serde_json::to_vec(&receipt)?)?;
    changed.insert(RECEIPT.into());
    ensure_not_cancelled(&cancel)?;
    progress(SplashUpdate::loading(
        t!("components.installing"),
        t!("components.installing_detail"),
        19,
    ));
    commit(root, &changed, &cancel)?;
    progress(SplashUpdate::loading(
        t!("setup.finishing"),
        t!("setup.ready_to_launch"),
        24,
    ));
    info!(
        "Deployed bootstrap components at revision {} ({} deploy files)",
        manifest.revision,
        manifest.deploy.files.len()
    );
    Ok(())
}

/// 引导文件在清单中允许的路径：deploy 部署脚本与分系统的 deploy 模板。
///
/// `config/` 下的 json 等其余文件一律拒绝，防止清单被用于写用户数据。
fn bootstrap_path(name: &str) -> Result<PathBuf> {
    let path = relative(name)?;
    let allowed = name.starts_with("deploy/")
        || matches!(
            name,
            "config/deploy.template.yaml"
                | "config/deploy.template-cn.yaml"
                | "config/deploy.template-linux.yaml"
                | "config/deploy.template-linux-cn.yaml"
        );
    if !allowed {
        bail!("Deploy bootstrap cannot own {name}");
    }
    Ok(path)
}

/// 当前系统应使用的 deploy 模板文件名；国内网络环境优先 `-cn` 变体。
pub(crate) fn platform_template_file(sources: &Preferences) -> &'static str {
    let cn = sources.download_source.prefer_cnb();
    if cfg!(windows) {
        if cn {
            "config/deploy.template-cn.yaml"
        } else {
            "config/deploy.template.yaml"
        }
    } else if cn {
        "config/deploy.template-linux-cn.yaml"
    } else {
        "config/deploy.template-linux.yaml"
    }
}

/// 逐文件从仓库 raw 端点下载 deploy 引导脚本与当前系统的模板。
///
/// 双源按序回退，所有下载使用清单对应的提交。有发布摘要时必须校验。
/// 普通部署只补齐缺失或空文件，刷新时由调用方暂存整套脚本后提交。
fn download_deploy_bootstrap(
    root: &Path,
    manifest: &Manifest,
    client: &Client,
    cancel: &Arc<AtomicBool>,
    sources: &Preferences,
    repair: bool,
    progress: &mut impl FnMut(SplashUpdate),
) -> Result<BTreeSet<String>> {
    let template = platform_template_file(sources);
    let mut files: Vec<&str> = manifest
        .deploy
        .files
        .iter()
        .map(String::as_str)
        .filter(|name| name.starts_with("deploy/"))
        .collect();
    if !manifest.deploy.files.iter().any(|name| name == template) {
        bail!("Deploy manifest has no platform template");
    }
    files.push(template);
    if manifest.deploy.bases.is_empty() || files.is_empty() {
        bail!(t!("components.invalid_manifest"));
    }
    let pinned_bases = bootstrap_download_bases(manifest)?;
    let ordered_bases = sources.download_source.order_urls(&pinned_bases);
    let total = files.len();
    for (index, &name) in files.iter().enumerate() {
        ensure_not_cancelled(cancel)?;
        // 普通部署保留 Git 接管后的文件，显式修复覆盖已有脚本与系统模板。
        if !repair && bootstrap_file_ready(root, name) {
            continue;
        }
        progress(SplashUpdate::loading(
            t!("components.downloading"),
            t!(
                "components.bootstrap_detail",
                file = name,
                current = (index + 1).to_string(),
                total = total.to_string()
            ),
            18.0 + (index as f64 + 1.0) / total as f64,
        ));
        let expected_hash = manifest
            .deploy
            .sha256
            .as_ref()
            .map(|hashes| hashes[name].as_str());
        download_raw_file(root, name, &ordered_bases, expected_hash, client, cancel)?;
    }
    Ok(files.into_iter().map(str::to_owned).collect())
}

// 兼容已发布的 schema 2 清单，但只访问它声明的提交，不直接请求 master。
fn bootstrap_download_bases(manifest: &Manifest) -> Result<Vec<String>> {
    let suffix = format!("/{}", manifest.revision);
    manifest
        .deploy
        .bases
        .iter()
        .map(|base| {
            let url = reqwest::Url::parse(base)?;
            if url.query().is_some() || url.fragment().is_some() {
                bail!("Deploy source must be a raw URL without a query or fragment");
            }
            if url.path().ends_with(&suffix) {
                return Ok(base.clone());
            }
            if let Some(prefix) = base.strip_suffix("/master") {
                return Ok(format!("{prefix}{suffix}"));
            }
            if cfg!(any(test, debug_assertions))
                && url.scheme() == "http"
                && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
            {
                return Ok(base.clone());
            }
            bail!("Deploy source does not identify the manifest revision")
        })
        .collect()
}

/// 从 raw 基址下载单个文件并原子写入目标路径。
///
/// 返回 Err 前会尝试全部基址；空响应视为失败（raw 端点不会返回空文件）。
fn download_raw_file(
    root: &Path,
    name: &str,
    bases: &[&str],
    expected_hash: Option<&str>,
    client: &Client,
    cancel: &Arc<AtomicBool>,
) -> Result<()> {
    let target = secure_target(root, name)?;
    let mut errors = Vec::new();
    for base in bases {
        ensure_not_cancelled(cancel)?;
        let url = format!("{base}/{name}");
        let result = (|| -> Result<()> {
            let response = crate::cancel::request(client.get(&url), cancel)?.error_for_status()?;
            let parent = crate::fs_util::ensure_parent_dir(&target)?;
            let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
            const MAX_BOOTSTRAP_SIZE: u64 = 16 * 1024 * 1024;
            let mut reader =
                crate::cancel::body(response, cancel.clone()).take(MAX_BOOTSTRAP_SIZE + 1);
            let copied = std::io::copy(&mut reader, &mut temporary)?;
            if copied == 0 || copied > MAX_BOOTSTRAP_SIZE {
                bail!("Invalid deploy file size: {copied} bytes");
            }
            if let Some(expected) = expected_hash {
                let (actual, _) = file_hash(temporary.path(), cancel)?;
                if !actual.eq_ignore_ascii_case(expected) {
                    bail!("Deploy file SHA-256 mismatch");
                }
            }
            temporary.as_file().sync_all()?;
            temporary.persist(&target).map_err(|error| error.error)?;
            Ok(())
        })();
        match result {
            Ok(()) => {
                info!("Deploy bootstrap file {name} downloaded");
                return Ok(());
            }
            Err(error) => errors.push(format!("{error:#}")),
        }
    }
    bail!(t!(
        "components.bootstrap_failed",
        file = name,
        error = errors.join("; ")
    ))
}

fn file_hash(path: &Path, cancel: &AtomicBool) -> Result<(String, u64)> {
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut length = 0;
    let mut buffer = vec![0; 128 * 1024];
    loop {
        ensure_not_cancelled(cancel)?;
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        length += count as u64;
        hash.update(&buffer[..count]);
    }
    Ok((format!("{:x}", hash.finalize()), length))
}

fn download(
    root: &Path,
    component: &Component,
    client: &Client,
    cancel: Arc<AtomicBool>,
    source: DownloadSource,
    force_download: bool,
    mut progress: impl FnMut(f64),
) -> Result<PathBuf> {
    let cache = secure_target(root, &format!(".azurpilot/cache/{}.zip", component.sha256))?;
    let cache_parent = crate::fs_util::ensure_parent_dir(&cache)?;
    if !force_download
        && cache.is_file()
        && file_hash(&cache, &cancel)? == (component.sha256.clone(), component.size)
    {
        return Ok(cache);
    }
    let mut errors = Vec::new();
    for url in source.order_urls(&component.urls) {
        ensure_not_cancelled(&cancel)?;
        let result = (|| -> Result<()> {
            let response = crate::cancel::request(client.get(url), &cancel)?.error_for_status()?;
            if response
                .content_length()
                .is_some_and(|size| size != component.size)
            {
                bail!("Component size differs from manifest");
            }
            let mut temporary = tempfile::NamedTempFile::new_in(cache_parent)?;
            let mut body = crate::cancel::body(response, cancel.clone());
            let mut buffer = vec![0; 128 * 1024];
            let mut hash = Sha256::new();
            let mut length = 0;
            loop {
                let count = body.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                length += count as u64;
                if length > component.size {
                    bail!("Component exceeds declared size");
                }
                hash.update(&buffer[..count]);
                temporary.write_all(&buffer[..count])?;
                progress(length as f64 / component.size as f64 * 100.0);
            }
            if length != component.size || format!("{:x}", hash.finalize()) != component.sha256 {
                bail!(t!(
                    "components.checksum_failed",
                    component = component.id.as_str()
                ));
            }
            ensure_not_cancelled(&cancel)?;
            temporary.as_file().sync_all()?;
            if cache.exists() {
                fs::remove_file(&cache)?;
            }
            temporary.persist(&cache)?;
            Ok(())
        })();
        match result {
            Ok(()) => return Ok(cache),
            Err(error) => errors.push(format!("{error:#}")),
        }
    }
    bail!(t!(
        "components.download_failed",
        component = component.id.as_str(),
        error = errors.join("; ")
    ))
}

fn relative(name: &str) -> Result<PathBuf> {
    if name.is_empty() || name.contains(['\\', ':', '\0']) {
        bail!("Unsafe component path: {name}");
    }
    for segment in name.split('/') {
        let stem = segment.split('.').next().unwrap_or("").to_ascii_uppercase();
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.ends_with(['.', ' '])
            || matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || (stem.len() == 4
                && (stem.starts_with("COM") || stem.starts_with("LPT"))
                && stem.as_bytes()[3].is_ascii_digit())
        {
            bail!("Unsafe component path: {name}");
        }
    }
    Ok(PathBuf::from(name))
}

fn component_path(id: &str, name: &str) -> Result<PathBuf> {
    let path = relative(name)?;
    let allowed = IDS.contains(&id) && name.starts_with(&format!("{TOOLS_DIR}/{id}/"));
    if !allowed {
        bail!("Component {id} cannot own {name}");
    }
    Ok(path)
}

fn validate_files(id: &str, files: &BTreeMap<String, u64>) -> Result<()> {
    let required = match id {
        "git" => vec![if cfg!(windows) {
            ".azurpilot/tools/git/cmd/git.exe"
        } else {
            ".azurpilot/tools/git/bin/git"
        }],
        "adb" => vec![if cfg!(windows) {
            ".azurpilot/tools/adb/adb.exe"
        } else {
            ".azurpilot/tools/adb/adb"
        }],
        _ => bail!("Unknown component: {id}"),
    };
    if files.is_empty() || required.iter().any(|name| !files.contains_key(*name)) {
        bail!("Component {id} is missing required files");
    }
    Ok(())
}

/// 不跟随已有符号链接、junction 或挂载点，避免写出安装目录之外的路径。
pub(crate) fn secure_target(root: &Path, name: &str) -> Result<PathBuf> {
    let relative = relative(name)?;
    let mut path = root.to_path_buf();
    for part in relative.components() {
        path.push(part);
        match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                let mut link = metadata.file_type().is_symlink();
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    link |= metadata.file_attributes() & 0x400 != 0;
                }
                if link {
                    bail!("Refusing component path through a link: {}", path.display());
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(path)
}

fn unpack(
    archive: &Path,
    component: &Component,
    destination: &Path,
    cancel: &AtomicBool,
) -> Result<InstalledComponent> {
    let mut zip = zip::ZipArchive::new(File::open(archive)?)?;
    let mut files = BTreeMap::new();
    let mut names = BTreeSet::new();
    let mut total = 0u64;
    let mut buffer = vec![0u8; 128 * 1024];
    for index in 0..zip.len() {
        ensure_not_cancelled(cancel)?;
        let mut entry = zip.by_index(index)?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().to_owned();
        let relative = component_path(&component.id, &name)?;
        if !names.insert(name.to_lowercase())
            || entry
                .unix_mode()
                .is_some_and(|mode| mode & 0o170000 == 0o120000)
        {
            bail!("Duplicate or symlink ZIP entry: {name}");
        }
        total = total
            .checked_add(entry.size())
            .context("Component size overflow")?;
        if total > 32 * 1024 * 1024 * 1024 {
            bail!("Uncompressed component too large");
        }
        let path = destination.join(relative);
        if path.exists() {
            bail!("Overlapping component file: {name}");
        }
        crate::fs_util::ensure_parent_dir(&path)?;
        let mut file = File::create(&path)?;
        let expected = entry.size();
        let mut written = 0u64;
        loop {
            ensure_not_cancelled(cancel)?;
            let count = entry.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            written += count as u64;
            if written > expected {
                bail!("ZIP entry too large");
            }
            file.write_all(&buffer[..count])?;
        }
        if written != expected {
            bail!("Truncated ZIP entry");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(
                &path,
                fs::Permissions::from_mode(entry.unix_mode().unwrap_or(0o644) & 0o777),
            )?;
        }
        files.insert(name, expected);
    }
    validate_files(&component.id, &files)?;
    Ok(InstalledComponent {
        sha256: component.sha256.clone(),
        files,
    })
}

fn commit(root: &Path, changed: &BTreeSet<String>, cancel: &AtomicBool) -> Result<()> {
    let transaction = secure_target(root, TRANSACTION)?;
    let mut changes = Vec::new();
    for name in changed {
        let target = secure_target(root, name)?;
        if target.exists() && !target.is_file() {
            bail!("Component target is not a file: {name}");
        }
        changes.push(Change {
            path: name.clone(),
            existed: target.is_file(),
        });
    }
    let journal = transaction.join("journal.json");
    let mut file = File::create(&journal)?;
    file.write_all(&serde_json::to_vec(&changes)?)?;
    file.sync_all()?;
    let result = (|| -> Result<()> {
        for change in &changes {
            ensure_not_cancelled(cancel)?;
            let target = secure_target(root, &change.path)?;
            let backup = transaction.join("backup").join(&change.path);
            let staged = transaction.join("new").join(&change.path);
            if change.existed {
                crate::fs_util::ensure_parent_dir(&backup)?;
                fs::rename(&target, backup)?;
            }
            if staged.is_file() {
                crate::fs_util::ensure_parent_dir(&target)?;
                fs::rename(staged, target)?;
            }
        }
        // 删除日志即提交点；其后中断只会留下可清理的临时目录。
        fs::remove_file(&journal)?;
        Ok(())
    })();
    if let Err(error) = result {
        recover(root).context("Component rollback failed; restart launcher to recover")?;
        return Err(error);
    }
    clean_transaction(root)?;
    Ok(())
}

fn clean_transaction(root: &Path) -> Result<()> {
    let transaction = secure_target(root, TRANSACTION)?;
    if transaction.exists() {
        crate::fs_util::remove_dir_all_with_retry(&transaction, &AtomicBool::new(false))?;
    }
    Ok(())
}

fn recover(root: &Path) -> Result<()> {
    let transaction = secure_target(root, TRANSACTION)?;
    let journal = transaction.join("journal.json");
    if journal.is_file() {
        let changes: Vec<Change> = serde_json::from_slice(&fs::read(&journal)?)?;
        for change in changes.iter().rev() {
            let target = secure_target(root, &change.path)?;
            let backup = secure_target(root, &format!("{TRANSACTION}/backup/{}", change.path))?;
            if backup.is_file() {
                if target.exists() {
                    fs::remove_file(&target)?;
                }
                crate::fs_util::ensure_parent_dir(&target)?;
                fs::rename(backup, target)?;
            } else if !change.existed && target.is_file() {
                fs::remove_file(target)?;
            }
        }
        fs::remove_file(journal)?;
        warn!("Recovered interrupted component deployment");
    }
    clean_transaction(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Cursor, net::TcpListener, sync::atomic::Ordering, thread};
    use zip::write::SimpleFileOptions;

    fn archive(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, bytes) in files {
            writer
                .start_file(*name, SimpleFileOptions::default().unix_permissions(0o755))
                .unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    fn fixture(root: &Path, version: u8) -> Manifest {
        let git = if cfg!(windows) {
            ".azurpilot/tools/git/cmd/git.exe"
        } else {
            ".azurpilot/tools/git/bin/git"
        };
        let adb = if cfg!(windows) {
            ".azurpilot/tools/adb/adb.exe"
        } else {
            ".azurpilot/tools/adb/adb"
        };
        let mut git_files = vec![(git, b"git".as_slice())];
        if !cfg!(windows) {
            git_files.push((
                ".azurpilot/tools/git/libexec/git-core/git-remote-https",
                b"helper".as_slice(),
            ));
        }
        if version == 1 {
            git_files.push((
                if cfg!(windows) {
                    ".azurpilot/tools/git/obsolete.exe"
                } else {
                    ".azurpilot/tools/git/libexec/git-core/obsolete"
                },
                b"old".as_slice(),
            ));
        }
        let groups = vec![git_files, vec![(adb, b"adb".as_slice())]];
        fs::create_dir_all(root.join(".azurpilot/cache")).unwrap();
        let components = IDS
            .iter()
            .zip(groups)
            .map(|(id, files)| {
                let bytes = archive(&files);
                let hash = format!("{:x}", Sha256::digest(&bytes));
                fs::write(root.join(format!(".azurpilot/cache/{hash}.zip")), &bytes).unwrap();
                Component {
                    id: (*id).into(),
                    sha256: hash,
                    size: bytes.len() as u64,
                    urls: vec!["http://127.0.0.1:9/unavailable.zip".into()],
                }
            })
            .collect();
        Manifest {
            schema: 2,
            revision: format!("{version:040x}"),
            platforms: BTreeMap::from([(platform(), components)]),
            deploy: DeployBootstrap {
                bases: vec!["http://127.0.0.1:9/base".into()],
                files: vec![
                    "deploy/installer.py".into(),
                    "deploy/git.py".into(),
                    "config/deploy.template.yaml".into(),
                    "config/deploy.template-cn.yaml".into(),
                    "config/deploy.template-linux.yaml".into(),
                    "config/deploy.template-linux-cn.yaml".into(),
                ],
                sha256: None,
            },
        }
    }
    fn write_core_fixture(root: &Path) -> Result<()> {
        fs::create_dir_all(root.join("module/api"))?;
        fs::write(root.join("pyproject.toml"), "[project]")?;
        fs::write(root.join("gui.py"), "# core entrypoint")?;
        fs::write(root.join("module/api/app.py"), "# core API")?;
        Ok(())
    }

    fn apply(root: &Path, manifest: Manifest) -> Result<()> {
        recover(root)?;
        // 组件事务测试模拟已有核心，首次部署由 HTTP 回归测试覆盖。
        write_core_fixture(root)?;
        for name in &manifest.deploy.files {
            let path = root.join(name);
            if !path.exists() {
                crate::fs_util::ensure_parent_dir(&path).unwrap();
                fs::write(path, "# bootstrap").unwrap();
            }
        }
        apply_manifest(
            root,
            &mut |_| {},
            Arc::new(AtomicBool::new(false)),
            manifest,
            read_receipt(root).ok(),
            &client()?,
            false,
            &Preferences::default(),
        )
    }

    #[test]
    fn empty_install_then_only_missing_component_is_redeployed() {
        let root = tempfile::tempdir().unwrap();
        assert!(deployment_required(root.path()));
        let manifest = fixture(root.path(), 1);
        apply(root.path(), manifest.clone()).unwrap();
        assert!(!deployment_required(root.path()));
        let receipt = read_receipt(root.path()).unwrap();
        let missing = receipt.components["adb"].files.keys().next().unwrap();
        fs::remove_file(root.path().join(missing)).unwrap();
        assert!(deployment_required(root.path()));
        // 只有 adb ZIP 留在缓存，其他源不可访问；成功说明没有重复请求完整组件。
        for component in &manifest.platforms[&platform()] {
            if component.id != "adb" {
                fs::remove_file(
                    root.path()
                        .join(format!(".azurpilot/cache/{}.zip", component.sha256)),
                )
                .unwrap();
            }
        }
        fs::create_dir_all(root.path().join("config")).unwrap();
        fs::write(root.path().join("config/user.json"), "keep").unwrap();
        apply(root.path(), manifest).unwrap();
        assert!(!deployment_required(root.path()));
        assert_eq!(
            fs::read_to_string(root.path().join("config/user.json")).unwrap(),
            "keep"
        );
    }

    #[test]
    fn complete_existing_files_do_not_require_an_install_receipt() {
        let root = tempfile::tempdir().unwrap();
        let manifest = fixture(root.path(), 1);
        apply(root.path(), manifest.clone()).unwrap();
        remember_manifest(root.path(), serde_json::to_value(&manifest).unwrap()).unwrap();
        // 旧版部署记录即使列出了全部脚本，也没有确认整套脚本是下载的。
        let receipt_path = root.path().join(RECEIPT);
        let mut receipt: serde_json::Value =
            serde_json::from_slice(&fs::read(&receipt_path).unwrap()).unwrap();
        receipt.as_object_mut().unwrap().remove("bootstrap_hashes");
        fs::write(&receipt_path, serde_json::to_vec(&receipt).unwrap()).unwrap();
        // 安装包修复可能留下根目录文件，但删除核心模块。
        fs::remove_file(root.path().join("module/api/app.py")).unwrap();
        assert!(deployment_required(root.path()));
        write_core_fixture(root.path()).unwrap();
        fs::remove_file(receipt_path).unwrap();
        assert!(core_checkout_present(root.path()));
        assert!(!root.path().join(".venv").exists());
        assert!(!deployment_required(root.path()));
        fs::remove_file(root.path().join("deploy/git.py")).unwrap();
        assert!(deployment_required(root.path()));
    }

    #[test]
    fn existing_legacy_tools_are_accepted_without_a_receipt() {
        let root = tempfile::tempdir().unwrap();
        let manifest = fixture(root.path(), 1);
        for name in &manifest.deploy.files {
            let path = root.path().join(name);
            crate::fs_util::ensure_parent_dir(&path).unwrap();
            fs::write(path, "bootstrap").unwrap();
        }
        let (git, adb) = if cfg!(windows) {
            (".venv/Scripts/git/cmd/git.exe", ".venv/Scripts/adb.exe")
        } else {
            (".venv/bin/git", ".venv/bin/adb")
        };
        for name in [git, adb] {
            let path = root.path().join(name);
            crate::fs_util::ensure_parent_dir(&path).unwrap();
            fs::write(path, "existing tool").unwrap();
        }
        remember_manifest(root.path(), serde_json::to_value(manifest).unwrap()).unwrap();
        write_core_fixture(root.path()).unwrap();
        assert!(!deployment_required(root.path()));
        fs::remove_file(root.path().join(adb)).unwrap();
        assert!(deployment_required(root.path()));
    }

    #[test]
    fn explicit_repair_redownloads_cached_components_and_overwrites_existing_files() {
        let root = tempfile::tempdir().unwrap();
        let mut manifest = fixture(root.path(), 1);
        manifest
            .deploy
            .files
            .push("deploy/git_over_cdn/client.py".into());
        apply(root.path(), manifest.clone()).unwrap();
        let sources = Preferences {
            download_source: DownloadSource::Github,
            ..Default::default()
        };
        let bootstrap_files: Vec<_> = manifest
            .deploy
            .files
            .iter()
            .filter(|name| name.starts_with("deploy/"))
            .map(String::as_str)
            .chain(std::iter::once(platform_template_file(&sources)))
            .map(str::to_owned)
            .collect();
        let preserved = [
            ("config/deploy.yaml", "Deploy: {}"),
            ("config/user.json", "{}"),
            ("custom.py", "# user code"),
            ("deploy/custom.py", "# unlisted user script"),
        ];
        for (name, contents) in preserved {
            fs::write(root.path().join(name), contents).unwrap();
        }
        let receipt = read_receipt(root.path()).unwrap();
        let git = receipt.components["git"].files.keys().next().unwrap();
        let original = fs::read(root.path().join(git)).unwrap();
        fs::write(
            root.path().join(git),
            "modified binary with a different length",
        )
        .unwrap();
        // Ordinary readiness checks never compare file contents or digests.
        assert!(!deployment_required(root.path()));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let mut payloads: Vec<_> = manifest.platforms[&platform()]
            .iter()
            .map(|c| {
                fs::read(
                    root.path()
                        .join(format!(".azurpilot/cache/{}.zip", c.sha256)),
                )
                .unwrap()
            })
            .collect();
        payloads.extend(
            bootstrap_files
                .iter()
                .map(|name| format!("# refreshed {name}\n").into_bytes()),
        );
        for component in manifest.platforms.get_mut(&platform()).unwrap() {
            component.urls = vec![format!("http://{address}/{}", component.id)];
        }
        manifest.deploy.bases = vec![format!("http://{address}")];
        let server = thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let mut requests = Vec::new();
            for payload in payloads {
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(
                                std::time::Instant::now() < deadline,
                                "repair did not redownload a component or bootstrap file"
                            );
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(error) => panic!("{error}"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = [0; 4096];
                let length = stream.read(&mut request).unwrap();
                requests.push(String::from_utf8_lossy(&request[..length]).into_owned());
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                )
                .unwrap();
                stream.write_all(&payload).unwrap();
            }
            requests
        });
        apply_manifest(
            root.path(),
            &mut |_| {},
            Arc::new(AtomicBool::new(false)),
            manifest,
            Some(receipt.clone()),
            &client().unwrap(),
            true,
            &sources,
        )
        .unwrap();
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2 + bootstrap_files.len());
        assert!(requests[0].starts_with("GET /git "));
        assert!(requests[1].starts_with("GET /adb "));
        for (index, name) in bootstrap_files.iter().enumerate() {
            assert!(requests[index + 2].starts_with(&format!("GET /{name} ")));
            assert_eq!(
                fs::read_to_string(root.path().join(name)).unwrap(),
                format!("# refreshed {name}\n")
            );
        }
        for (name, contents) in preserved {
            assert_eq!(
                fs::read_to_string(root.path().join(name)).unwrap(),
                contents
            );
        }
        for name in &receipt.manifest.deploy.files {
            if name.starts_with("config/") && name != platform_template_file(&sources) {
                assert_eq!(
                    fs::read_to_string(root.path().join(name)).unwrap(),
                    "# bootstrap"
                );
            }
        }
        assert_eq!(fs::read(root.path().join(git)).unwrap(), original);
        assert!(!deployment_required(root.path()));
    }

    #[test]
    fn failed_bootstrap_repair_preserves_existing_files() {
        let root = tempfile::tempdir().unwrap();
        let manifest = fixture(root.path(), 1);
        apply(root.path(), manifest.clone()).unwrap();
        let receipt = fs::read(root.path().join(RECEIPT)).unwrap();

        // 清单的 raw 源不可访问：修复必须报错，不能跳过已有文件而误报成功。
        assert!(download_deploy_bootstrap(
            root.path(),
            &manifest,
            &client().unwrap(),
            &Arc::new(AtomicBool::new(false)),
            &Preferences::default(),
            true,
            &mut |_| {},
        )
        .is_err());
        for name in &manifest.deploy.files {
            assert_eq!(
                fs::read_to_string(root.path().join(name)).unwrap(),
                "# bootstrap"
            );
        }
        assert_eq!(fs::read(root.path().join(RECEIPT)).unwrap(), receipt);
        assert!(!deployment_required(root.path()));
    }

    #[test]
    fn updates_remove_only_old_managed_files_and_keep_user_data() {
        let root = tempfile::tempdir().unwrap();
        let first = fixture(root.path(), 1);
        apply(root.path(), first).unwrap();
        fs::write(root.path().join("custom.py"), "user").unwrap();
        let next = fixture(root.path(), 2);
        apply(root.path(), next).unwrap();
        let obsolete = if cfg!(windows) {
            root.path().join(".azurpilot/tools/git/obsolete.exe")
        } else {
            root.path()
                .join(".azurpilot/tools/git/libexec/git-core/obsolete")
        };
        assert!(!obsolete.exists());
        assert!(!deployment_required(root.path()));
        assert_eq!(
            fs::read_to_string(root.path().join("custom.py")).unwrap(),
            "user"
        );
    }

    #[test]
    fn failed_download_does_not_commit_already_staged_files() {
        let root = tempfile::tempdir().unwrap();
        let first = fixture(root.path(), 1);
        apply(root.path(), first).unwrap();
        let mut next = fixture(root.path(), 2);
        let adb = next
            .platforms
            .get_mut(&platform())
            .unwrap()
            .iter_mut()
            .find(|c| c.id == "adb")
            .unwrap();
        adb.sha256 = "0".repeat(64);
        assert!(apply(root.path(), next).is_err());
        assert!(!deployment_required(root.path()));
    }

    #[test]
    fn interrupted_commit_recovers_old_and_new_files() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        fs::create_dir_all(path.join(".azurpilot/tools/adb")).unwrap();
        fs::create_dir_all(path.join(format!("{TRANSACTION}/backup/.azurpilot/tools/adb")))
            .unwrap();
        fs::write(path.join(".azurpilot/tools/adb/adb"), "new").unwrap();
        fs::write(
            path.join(format!("{TRANSACTION}/backup/.azurpilot/tools/adb/adb")),
            "old",
        )
        .unwrap();
        fs::write(
            path.join(format!("{TRANSACTION}/journal.json")),
            serde_json::to_vec(&vec![Change {
                path: ".azurpilot/tools/adb/adb".into(),
                existed: true,
            }])
            .unwrap(),
        )
        .unwrap();
        recover(path).unwrap();
        recover(path).unwrap();
        assert_eq!(
            fs::read_to_string(path.join(".azurpilot/tools/adb/adb")).unwrap(),
            "old"
        );
    }

    #[test]
    fn cancellation_before_commit_preserves_existing_environment() {
        let root = tempfile::tempdir().unwrap();
        let first = fixture(root.path(), 1);
        apply(root.path(), first).unwrap();
        let cancel = Arc::new(AtomicBool::new(true));
        let next = fixture(root.path(), 2);
        assert!(apply_manifest(
            root.path(),
            &mut |_| {},
            cancel,
            next,
            read_receipt(root.path()).ok(),
            &client().unwrap(),
            false,
            &Preferences::default()
        )
        .is_err());
        assert!(!deployment_required(root.path()));
    }

    #[test]
    fn checksum_failure_uses_next_mirror() {
        let root = tempfile::tempdir().unwrap();
        let bytes = archive(&[("demo", b"payload")]);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let size = bytes.len();
        let hash = format!("{:x}", Sha256::digest(&bytes));
        let server = thread::spawn(move || {
            for body in [vec![0; size], bytes] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0; 4096];
                stream.read(&mut request).unwrap();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                stream.write_all(&body).unwrap();
            }
        });
        let component = Component {
            id: "git".into(),
            sha256: hash.clone(),
            size: size as u64,
            urls: vec![
                format!("http://{address}/bad"),
                format!("http://{address}/good"),
            ],
        };
        let path = download(
            root.path(),
            &component,
            &client().unwrap(),
            Arc::new(AtomicBool::new(false)),
            DownloadSource::Cnb,
            false,
            |_| {},
        )
        .unwrap();
        assert_eq!(
            file_hash(&path, &AtomicBool::new(false)).unwrap(),
            (hash, size as u64)
        );
        server.join().unwrap();
    }

    #[test]
    fn raw_bootstrap_download_rejects_stale_bytes_and_uses_fallback_base() {
        let root = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for body in [b"stale script".as_slice(), b"print('installer')".as_slice()] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0; 4096];
                stream.read(&mut request).unwrap();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                stream.write_all(body).unwrap();
            }
        });
        let bases = vec![
            format!("http://{address}/stale"),
            format!("http://{address}/current"),
        ];
        download_raw_file(
            root.path(),
            "deploy/installer.py",
            &bases.iter().map(String::as_str).collect::<Vec<_>>(),
            Some(&format!("{:x}", Sha256::digest(b"print('installer')"))),
            &client().unwrap(),
            &Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        server.join().unwrap();
        assert_eq!(
            fs::read_to_string(root.path().join("deploy/installer.py")).unwrap(),
            "print('installer')"
        );
    }

    #[test]
    fn legacy_manifest_downloads_the_published_revision_instead_of_master() {
        let root = tempfile::tempdir().unwrap();
        let mut manifest = fixture(root.path(), 1);
        manifest.deploy.bases = vec!["https://example.com/raw/master".into()];
        assert_eq!(
            bootstrap_download_bases(&manifest).unwrap(),
            vec![format!("https://example.com/raw/{}", manifest.revision)]
        );
    }

    #[test]
    fn first_deployment_replaces_legacy_bootstrap_as_a_set() {
        fn server(
            responses: Vec<(u16, &'static str)>,
        ) -> (String, thread::JoinHandle<Vec<String>>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let handle = thread::spawn(move || {
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                let mut requests = Vec::new();
                for (status, body) in responses {
                    let mut stream = loop {
                        match listener.accept() {
                            Ok((stream, _)) => break stream,
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                assert!(
                                    std::time::Instant::now() < deadline,
                                    "bootstrap request missing"
                                );
                                thread::sleep(Duration::from_millis(10));
                            }
                            Err(error) => panic!("{error}"),
                        }
                    };
                    // Windows accepted sockets inherit the listener's mode.
                    // Wait for the HTTP request instead of racing its arrival.
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut bytes = [0; 4096];
                    let count = stream.read(&mut bytes).unwrap();
                    requests.push(
                        String::from_utf8_lossy(&bytes[..count])
                            .lines()
                            .next()
                            .unwrap()
                            .to_owned(),
                    );
                    write!(stream, "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                }
                requests
            });
            (format!("http://{address}"), handle)
        }

        let root = tempfile::tempdir().unwrap();
        let mut manifest = fixture(root.path(), 1);
        fs::create_dir_all(root.path().join("deploy")).unwrap();
        fs::write(root.path().join(BOOTSTRAP_MARKER), "# bundled installer").unwrap();
        fs::write(root.path().join("deploy/git.py"), "# bundled git script").unwrap();
        fs::create_dir_all(root.path().join("config")).unwrap();
        fs::write(root.path().join("config/user.json"), "keep").unwrap();
        let sources = Preferences {
            download_source: DownloadSource::Github,
            ..Default::default()
        };
        manifest.deploy.sha256 = Some(
            manifest
                .deploy
                .files
                .iter()
                .map(|name| {
                    let content: &[u8] = match name.as_str() {
                        BOOTSTRAP_MARKER => b"# new installer",
                        "deploy/git.py" => b"# new git script",
                        _ => b"Deploy: {}",
                    };
                    (name.clone(), format!("{:x}", Sha256::digest(content)))
                })
                .collect(),
        );
        let (base, first) = server(vec![(200, "# new installer"), (503, "unavailable")]);
        manifest.deploy.bases = vec![format!("{base}/{}", manifest.revision)];
        let attempt = apply_manifest(
            root.path(),
            &mut |_| {},
            Arc::new(AtomicBool::new(false)),
            manifest.clone(),
            None,
            &client().unwrap(),
            false,
            &sources,
        );
        assert!(attempt.is_err());
        assert_eq!(first.join().unwrap().len(), 2);
        assert!(deployment_required(root.path()));
        assert!(!root.path().join(RECEIPT).exists());
        assert_eq!(
            fs::read_to_string(root.path().join(BOOTSTRAP_MARKER)).unwrap(),
            "# bundled installer"
        );

        let (base, retry) = server(vec![
            (200, "# new installer"),
            (200, "# new git script"),
            (200, "Deploy: {}"),
        ]);
        manifest.deploy.bases = vec![format!("{base}/{}", manifest.revision)];
        recover(root.path()).unwrap();
        apply_manifest(
            root.path(),
            &mut |_| {},
            Arc::new(AtomicBool::new(false)),
            manifest,
            None,
            &client().unwrap(),
            false,
            &sources,
        )
        .unwrap();
        let requests = retry.join().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].contains(BOOTSTRAP_MARKER));
        assert!(requests[1].contains("deploy/git.py"));
        assert!(requests[2].contains(platform_template_file(&sources)));
        assert!(!deployment_required(root.path()));
        assert_eq!(
            fs::read_to_string(root.path().join(BOOTSTRAP_MARKER)).unwrap(),
            "# new installer"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("deploy/git.py")).unwrap(),
            "# new git script"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("config/user.json")).unwrap(),
            "keep"
        );
        fs::write(root.path().join("deploy/git.py"), "# replaced script").unwrap();
        assert!(deployment_required(root.path()));
    }

    #[test]
    fn platform_template_matches_system_and_cn_preference() {
        let mut overseas = Preferences::default();
        overseas.download_source = DownloadSource::Github;
        assert_eq!(
            platform_template_file(&overseas),
            if cfg!(windows) {
                "config/deploy.template.yaml"
            } else {
                "config/deploy.template-linux.yaml"
            }
        );
        let mut cn = Preferences::default();
        cn.download_source = DownloadSource::Cnb;
        assert!(platform_template_file(&cn).ends_with("-cn.yaml"));
    }

    #[test]
    fn unsafe_archives_and_manifests_are_rejected() {
        for name in [
            "../outside",
            "/absolute",
            "C:/outside",
            "a\\b",
            "a/../b",
            "a/CON.txt",
            "a/file.",
        ] {
            assert!(relative(name).is_err(), "{name}");
        }
        for (id, path) in [
            ("git", ".azurpilot/tools/adb/adb"),
            ("git", "deploy/git.py"),
            ("git", "gui.py"),
            ("adb", "gui.py"),
            ("adb", "deploy/installer.py"),
        ] {
            assert!(component_path(id, path).is_err(), "{id} {path}");
        }
        if !cfg!(windows) {
            assert!(component_path("git", ".azurpilot/tools/git/bin/git").is_ok());
            assert!(component_path(
                "git",
                ".azurpilot/tools/git/libexec/git-core/git-remote-https"
            )
            .is_ok());
        } else {
            assert!(component_path("git", ".azurpilot/tools/git/cmd/git.exe").is_ok());
            assert!(component_path("git", ".venv/Scripts/python.exe").is_err());
        }
        // 引导清单只允许 deploy 脚本与分系统模板，json 等一律拒绝。
        for name in [
            "config/alas.json",
            "config/template.json",
            "config/deploy.yaml",
            "module/webui/server.py",
            "gui.py",
        ] {
            assert!(bootstrap_path(name).is_err(), "{name}");
        }
        for name in [
            "deploy/installer.py",
            "config/deploy.template.yaml",
            "config/deploy.template-linux-cn.yaml",
        ] {
            assert!(bootstrap_path(name).is_ok(), "{name}");
        }
        let root = tempfile::tempdir().unwrap();
        let mut manifest = fixture(root.path(), 1);
        assert!(manifest.validate(&platform()).is_ok());
        manifest.schema = 1;
        assert!(manifest.validate(&platform()).is_err());
        manifest.schema = 2;
        manifest.deploy.files.push("config/alas.json".into());
        assert!(manifest.validate(&platform()).is_err());
        manifest.deploy.files.pop();
        manifest.platforms.get_mut(&platform()).unwrap().pop();
        assert!(manifest.validate(&platform()).is_err());
    }

    #[test]
    fn cancelled_body_and_path_links_cannot_modify_files() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let link =
            std::os::windows::fs::symlink_dir(outside.path(), root.path().join(".azurpilot"));
        #[cfg(unix)]
        let link = std::os::unix::fs::symlink(outside.path(), root.path().join(".azurpilot"));
        if link.is_ok() {
            assert!(secure_target(root.path(), ".azurpilot/tools/git/bin/git").is_err());
        }
        let cancel = AtomicBool::new(false);
        cancel.store(true, Ordering::SeqCst);
        assert!(ensure_not_cancelled(&cancel).is_err());
    }
}
