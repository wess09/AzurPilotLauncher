# AGENTS.md

本文件为 ZCode 在本仓库中工作时提供指引。**必须使用中文与用户交流。**

详细架构文档见 `CLAUDE.md`（运行时流程、自定义协议、标题栏注入、平台差异的完整说明），本文件只列要点与最新差异。

## 项目概述

AzurPilot Launcher：[AzurLaneAutoScript](https://github.com/LmeSzinc/AzurLaneAutoScript) 的跨平台（Windows/macOS/Linux）桌面启动器，**Tauri 2 + Rust**，`frontend/` 使用 React + TypeScript + Vite，生产静态资源由 Tauri 内嵌。启动器 exe 内嵌 uv；**部署**只下载 CI 打包的 git/adb 二进制组件与后端 master 上的 deploy 脚本/模板（raw 直连 CNB/GitHub，见 `docs/runtime-components.md`）；**启动**由内嵌 uv 安装最新稳定 Python 3.14.x、运行 `deploy.git` 拉取仓库源码与资源、uv sync 同步依赖，自动补齐 Node.js 后由 `deploy.app` 构建前端，再启动 `gui.py`。源码、资源、Python、依赖与前端一律不经 CI 构建。

## 常用命令

```bash
npm --prefix frontend ci         # Node.js 24，首次安装前端依赖
npm --prefix frontend test       # React 状态与交互测试
npm --prefix frontend run build  # 前端类型检查与生产构建
cargo build            # debug 构建，运行时需启动 Vite
cargo build --release --features custom-protocol  # 先构建前端，嵌入生产资源
cargo tauri dev        # 开发运行
cargo test             # 全部测试；cargo test <name> 单测
cargo check            # 仅检查编译
```

### 构建脚本环境变量（build.rs）

- `AZURPILOT_LAUNCHER_MTLS_IDENTITY_PEM_B64`：launcher 自更新的 mTLS 客户端证书（base64 PEM）。未设置时回退读取仓库根目录的 `证书.txt`（不入库）。
- `LAUNCHER_UPDATE_URL`：覆盖自更新官方源，默认 `https://launcher-api.azurpilot.com/updata/stable.json`；显式覆盖时自更新保持单源语义。
- `LAUNCHER_UPDATE_CN_URL`：覆盖国内优化自更新入口，默认 `https://launcher-api.cn.azurpilot.com/updata/stable.json`；仅覆盖官方源时不访问该入口。

注意：Windows 构建的 manifest 是 `requireAdministrator`（build.rs 内嵌），本地运行会弹 UAC。

## 模块职责

- `frontend/`：React 首页、进度、错误页、确认弹窗；构建时读取四份语言 YAML。
- `src/launcher.rs`：唯一状态控制器、任务互斥、启动/停止/修复/退出、WS 会话和托盘。
- `src/updater.rs`：检查更新、用户显式更新、mTLS/摘要校验、平台替换与参数恢复；所有更新源的正式版版本检查统一以 Mirror 酱 `/latest` 的 `version_name` 为准，失败/CDK 错误回退 `stable.json`。
- `src/http_client.rs`：Rust 联网统一传输；HTTP/3 优先，回退 TCP 时使用 TLS 记录分片规避 SNI 识别，不兼容则回退普通 TLS；清单也可回退 TCP，见 `docs/network-transport.md`。禁止恢复旧清单域名回退。
- `src/windows.rs`：窗口恢复、React 连接错误路由、保留的 WebUI 标题栏注入。
- `src/main.rs`：模块入口、日志、信任登录、时间炸弹及通用窗口/文件命令。
- `src/tray_menu.rs`：Windows 托盘右键自绘弹窗菜单（原生 Win32 HMENU 无法定制样式）：预建无边框透明窗口加载 `?view=tray`、DPI 定位、失焦/短时再点收起；菜单动作与 macOS 原生菜单共用 `handle_tray_menu_action`；ACL 见 `capabilities/tray-menu.json`。
- `src/components.rs`：`.azurpilot/tools/` 下 git/adb 二进制组件的按需下载、ZIP 校验、事务提交/恢复，以及 deploy 引导脚本/模板的仓库 raw 直连下载（跟随 master，按系统选模板，`config/` 下 json 一律不碰）。
- `src/setup.rs`：内嵌 uv 引导、Python 3.14.x 安装与可重定位 `.venv`、deploy 脚本驱动的 git 拉取/前端构建/uv sync（多镜像回退）、配置迁移与用户主动环境修复。
- `src/nodejs.rs`：构建后端前端前检测 Node.js/npm；缺失或版本不足时自动下载带固定 SHA-256 的 Node.js 24 便携包，放入 `.azurpilot/tools/nodejs/`，仅设置构建子进程 PATH。下载源可在设置中独立选择自动/淘宝镜像/南京大学/官方源，失败时回退，所有来源使用同一官方摘要。三平台均支持 x64/ARM64，解压复用 `.venv` Python，不修改系统 Node.js。
- `src/sources.rs`：自动下载平台选择、Python/PyPI 镜像预设；系统简体中文且北京时间才优先 CNB，否则 GitHub。
- `src/backend.rs` / `backend_process.rs`：后端进程组与 Windows Job，退出不连带关闭独立模拟器。
- `src/backend_env.rs`：同时注入 `AP_` / `ALAS_` 后端环境协议，双归属标记均匹配时才兜底清理子进程。
- `src/task_process.rs` / `cancel.rs`：安装任务进程组与可取消 HTTP，不在取消时删除环境。
- `src/notify.rs` / `launcher_control.rs`：每次后端会话独立的单条 WS 通道、原生通知与停止标志。
- `src/settings.rs`、`autostart.rs`、`power.rs`、`i18n.rs`、`window_util.rs`：设置/下载源、自启、阻止睡眠电源锁、多语言和子进程窗口控制。
- `src/network_diagnose.rs`：设置页「检查网络」独立弹窗的后端命令：`network_diagnose_plan` 返回「互联网可用性（百度/Google HTTPS 探测）→ DNS 解析 → 关键 HTTPS 服务连通性」的步骤清单，`network_diagnose_step` 按步骤逐项执行，每步独立超时（DNS 3s / HTTPS 5s）并返回耗时与脱敏错误；DNS 会识别私有/保留地址并标记 `flag=pollution`，避免 DNS 污染被误判为解析正常；两个互联网站点任一可达即判定可上网（Google 在部分地区不可达属正常）。

详细开发流程及 IPC 见 [启动器界面与生命周期](docs/launcher-ui.md)。

## 必须遵守的约定

- **i18n**：4 个语言文件 `locales/{zh-CN,zh-TW,ja,en}.yml`，`zh-CN.yml` 为基准。新增字符串要同时加 4 个文件，Rust 中用 `t!("module.key")`，React 中通过类型化 `translator()` 读取同一 YAML（Rust 常需 `.to_string()`），带参数用 `t!("k", p = v)` + YAML `%{p}`。
- **平台兼容**：改动涉及进程/窗口/通知/路径时必须考虑三平台，用 `#[cfg(target_os = "...")]` 分支；平台依赖在 `Cargo.toml` 的 `[target.'cfg(...)'.dependencies]`。子进程命令一律套 `CreateNoWindow`（Windows）避免黑窗。
- **日志**：用 `tracing`（info!/warn! 等），初始化后写入 `log/{date}_launcher.txt`，不要用 `println!`。
- **CI 日志脱敏**：CI 日志不得出现任何 URL 与仓库地址。每个 job 首步 `Register log masks` 读取 `AZURPILOT_LOG_MASK_B64`（明文基准 `tools/ci/log-mask.txt`）逐行注册 `::add-mask::`；npm/apt/choco/wrangler 等易打印 URL 的输出统一经 `tools/ci/redact-urls.sh` 过滤为 `<URL>`。修改掩码清单后必须重新 `base64 -w0` 并同步两个 workflow 全部 job 的该变量。
- **版本号**：发布需同步 `Cargo.toml`、`tauri.conf.json`、`CHANGELOG.md` 三处。
- **CI 打包**：仅 `.github/workflows/package.yml`。tag/手动打包轻量启动器（构建时经 `AZURPILOT_BOOTSTRAP_UV` 内嵌 uv）；push main 额外产金丝雀启动器（基于 Cargo 版本将 patch 加 1，版本=`{major}.{minor}.{patch+1}-canary.{sha8}.{UTC 时间戳}`，滚动上传 GitHub `canary` Release 与 R2，stable.json 仅增写顶层 `canary` 字段；canary 发布只清理历史 `-canary.` R2 目录，CNB 仅正式版）；三平台运行组件（git/adb ZIP + deploy 引导清单）支持 main 相关变更、后端 dispatch、手动和六小时定时构建，**不运行 npm、uv 或 Python 安装**。所有线上元数据只写启动器既有 `stable.json` 的 `runtime`/`canary` 字段（schema 2）；GitHub/CNB 仅存下载包。启动器载荷字段同时写 `url`、`github_url` 与 `cloudflare_url`（Cloudflare CDN 域名映射同一 R2 路径，掩码清单已含该域）。两类清单发布共用并发锁，合并时必须保留另一部分；`deploy-launcher-update` 只依赖 `package`，与 `publish-runtime-components` 靠并发锁串行，避免某个平台运行组件任务波动阻塞启动器发布；GitHub/R2/CNB 上传并行执行，全部成功后才发布 `stable.json`。沿用纯静态 `cf-worker/` 和现有发布凭据，详见组件协议文档。
- **CI 测试**：`.github/workflows/test.yml` 在推送 `main`、PR 和手动触发时运行，覆盖 Linux、macOS、Windows x64/ARM64，执行 `cargo check --locked --all-targets` 和 `cargo test --locked --all-targets`，无需发布密钥。Windows manifest 要求提权，测试通常在管理员终端运行；纯组件测试也可对当前测试命令设置 `__COMPAT_LAYER=RunAsInvoker`。

- **Windows 签名**：发布包通过 `tools/ci/sign-windows.ps1` 签署启动器、Inno 安装包与卸载程序。私钥仅从 GitHub Secrets 在内存中加载，禁止打印或入库，不修改 Windows 信任存储；自签名需要显式启用且不代表公开信任，详见 `docs/windows-signing.md`。

## 关键常量

WebUI 端口 `22267`；Python `3.14.x`（启动时由内嵌 uv 解析最新稳定补丁版，不写死补丁号）；后端端口等待 60s；WS 心跳 15s、重连 1/2/5/10/30s。时间炸弹配置在 `Cargo.toml` 的 `[package.metadata.azurpilot.time-bomb]`（运行时由 `main.rs` 解析，当前 `enabled = false`）。

- **环境修复**：关闭/取消/后端超时均不得自动删除 `.venv` 或缓存。仅首页确认后的修复强制重新部署运行组件，运行中必须先停止服务。
- **部署与启动**：`launcher_deploy` 只下载引导物，完成后回到首页等待点击“启动”；已有完整文件不因缺少安装记录而强制部署。普通启动不逐文件校验内容；显式修复须绕过 ZIP 缓存重新下载并覆盖 Git/ADB，下载 ZIP 继续校验 SHA-256。
- **前端通信**：新管理命令验证本地 `launcher` 窗口；页面先订阅 `launcher://state` 再取快照，按 `sequence` 去重，按 `task_id` 隔离任务。不要重新引入 Rust HTML 拼接或全局 JS 回调。
