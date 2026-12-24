//! WebView2 在管理员运行时 `<input type="file">` 的宿主侧桥接。
//!
//! WebView2 官方不支持以管理员身份运行，提权宿主内页面点击文件输入时
//! 系统文件选择框会被静默忽略（MicrosoftEdge/WebView2Feedback#734、#802）。
//! 启动器 Windows 清单为 `asInvoker` 默认不提权，但用户仍可能手动以管理员
//! 身份启动；保留此桥接以确保「选择本机配置文件」在该场景下也可用。
//!
//! 注入脚本拦截文件输入的点击，经 [`pick_webui_files`] 在 Rust 侧弹出原生
//! 文件对话框，读取所选文件后以 `DataTransfer` 回填到 input 并派发
//! `input`/`change` 事件，使页面代码无需修改即可拿到 `FileList`。仅 Windows
//! 启用；其它平台的原生 WebView 文件选择正常，保留原行为。

use base64::{prelude::BASE64_STANDARD, Engine};
use std::path::{Path, PathBuf};
use tauri_plugin_dialog::DialogExt;

/// 单个文件上限，避免一次选择把大文件整块读入内存并经 IPC 传输。
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// 单次多选的总大小上限。
const MAX_TOTAL_BYTES: u64 = 128 * 1024 * 1024;

/// 回传给页面的文件：base64 内容与 MIME 类型，供前端构造 `File`。
#[derive(Debug, serde::Serialize)]
pub(crate) struct PickedWebFile {
    name: String,
    #[serde(rename = "type")]
    mime: String,
    data: String,
}

/// 从 `accept` 属性提取扩展名过滤器：仅识别 `.ext` 形式，忽略 MIME 通配项。
fn parse_accept_extensions(accept: &str) -> Vec<String> {
    let mut extensions = Vec::new();
    for token in accept.split(',') {
        let Some(extension) = token.trim().strip_prefix('.') else {
            continue;
        };
        let extension: String = extension
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_lowercase())
            .collect();
        if !extension.is_empty() && !extensions.contains(&extension) {
            extensions.push(extension);
        }
    }
    extensions
}

/// 按文件扩展名推断 MIME；未知类型回退为二进制流。
fn mime_for_name(name: &str) -> &'static str {
    let extension = Path::new(name)
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| value.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "json" => "application/json",
        "txt" | "log" => "text/plain",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" => "text/javascript",
        "csv" => "text/csv",
        "xml" => "application/xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

/// 读取所选文件并编码为 base64；超过大小上限时返回错误。
fn read_picked_files(paths: &[PathBuf]) -> Result<Vec<PickedWebFile>, String> {
    let mut total = 0u64;
    let mut picked = Vec::with_capacity(paths.len());
    for path in paths {
        let metadata = std::fs::metadata(path)
            .map_err(|error| format!("Failed to read {}: {error}", path.display()))?;
        if !metadata.is_file() {
            continue;
        }
        let size = metadata.len();
        if size > MAX_FILE_BYTES || total.saturating_add(size) > MAX_TOTAL_BYTES {
            return Err(format!("Selected file is too large: {}", path.display()));
        }
        total += size;
        let bytes = std::fs::read(path)
            .map_err(|error| format!("Failed to read {}: {error}", path.display()))?;
        let name = path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("file")
            .to_string();
        let mime = mime_for_name(&name).to_string();
        picked.push(PickedWebFile {
            name,
            mime,
            data: BASE64_STANDARD.encode(bytes),
        });
    }
    Ok(picked)
}

fn into_path_buffers(paths: Option<Vec<tauri_plugin_dialog::FilePath>>) -> Vec<PathBuf> {
    paths
        .unwrap_or_default()
        .into_iter()
        .filter_map(|path| path.as_path().map(Path::to_path_buf))
        .collect()
}

/// Tauri 命令：为内嵌 WebUI 弹出原生文件选择框并返回所选文件内容。
///
/// 取消选择返回空列表；超过大小上限或读取失败返回错误字符串。
#[tauri::command]
pub(crate) async fn pick_webui_files(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    multiple: Option<bool>,
    accept: Option<String>,
) -> Result<Vec<PickedWebFile>, String> {
    crate::launcher::authorize(&window, false)?;
    let extensions = parse_accept_extensions(accept.as_deref().unwrap_or(""));
    let mut builder = app.dialog().file().set_parent(&window);
    if !extensions.is_empty() {
        let refs: Vec<&str> = extensions.iter().map(String::as_str).collect();
        builder = builder.add_filter("Files", &refs);
    }
    let picked = if multiple.unwrap_or(false) {
        let (sender, receiver) = std::sync::mpsc::channel();
        builder.pick_files(move |paths| {
            let _ = sender.send(paths);
        });
        let paths = tauri::async_runtime::spawn_blocking(move || receiver.recv())
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        into_path_buffers(paths)
    } else {
        let (sender, receiver) = std::sync::mpsc::channel();
        builder.pick_file(move |path| {
            let _ = sender.send(path);
        });
        let path = tauri::async_runtime::spawn_blocking(move || receiver.recv())
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        into_path_buffers(path.map(|path| vec![path]))
    };
    if picked.is_empty() {
        return Ok(Vec::new());
    }
    tauri::async_runtime::spawn_blocking(move || read_picked_files(&picked))
        .await
        .map_err(|error| error.to_string())?
}

/// 主窗口注入用的文件选择桥接脚本；非 Windows 返回空串保留原生选择。
pub(crate) fn webui_file_bridge_script() -> String {
    file_bridge_script(cfg!(windows))
}

/// 按启用开关生成桥接脚本，便于在任意平台测试脚本内容。
pub(crate) fn file_bridge_script(enabled: bool) -> String {
    if !enabled {
        return String::new();
    }
    r#";(function () {
        if (window.__azurpilotFileBridgeInstalled) return;
        const bridgeInvoke =
            (window.__TAURI__ && window.__TAURI__.core && window.__TAURI__.core.invoke)
            || (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke);
        if (typeof bridgeInvoke !== 'function') return;
        window.__azurpilotFileBridgeInstalled = true;
        const decodeBase64 = value => {
            const binary = atob(value);
            const bytes = new Uint8Array(binary.length);
            for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
            return bytes;
        };
        document.addEventListener('click', event => {
            const target = event.target;
            if (!(target instanceof Element)) return;
            const input = target.closest('input[type="file"]');
            if (!input || input.disabled) return;
            event.preventDefault();
            if (input.dataset.azurpilotPicking === 'true') return;
            input.dataset.azurpilotPicking = 'true';
            bridgeInvoke('pick_webui_files', {
                multiple: input.multiple === true,
                accept: input.getAttribute('accept') || '',
            }).then(files => {
                if (!Array.isArray(files) || files.length === 0) return;
                const transfer = new DataTransfer();
                for (const file of files) {
                    transfer.items.add(new File([decodeBase64(file.data)], file.name, { type: file.type || '' }));
                }
                input.files = transfer.files;
                input.dispatchEvent(new Event('input', { bubbles: true }));
                input.dispatchEvent(new Event('change', { bubbles: true }));
            }).catch(error => {
                console.error('AzurPilot file picker failed', error);
            }).finally(() => {
                delete input.dataset.azurpilotPicking;
            });
        }, true);
    })();"#
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_accept_extensions_keeps_dot_extensions_only() {
        assert_eq!(
            parse_accept_extensions("application/json,.JSON, .txt,*.png,.json"),
            vec!["json", "txt"]
        );
        assert!(parse_accept_extensions("").is_empty());
        assert!(parse_accept_extensions("image/*").is_empty());
    }

    #[test]
    fn mime_for_name_maps_common_extensions() {
        assert_eq!(mime_for_name("config.json"), "application/json");
        assert_eq!(mime_for_name("PIC.JPG"), "image/jpeg");
        assert_eq!(mime_for_name("archive.bin"), "application/octet-stream");
        assert_eq!(mime_for_name("noext"), "application/octet-stream");
    }

    #[test]
    fn read_picked_files_returns_base64_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("demo.json");
        std::fs::write(&path, br#"{"a":1}"#).unwrap();
        let picked = read_picked_files(&[path]).unwrap();
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].name, "demo.json");
        assert_eq!(picked[0].mime, "application/json");
        assert_eq!(
            BASE64_STANDARD.decode(&picked[0].data).unwrap(),
            br#"{"a":1}"#
        );
    }

    #[test]
    fn file_bridge_script_intercepts_file_inputs() {
        let script = file_bridge_script(true);
        assert!(script.contains("pick_webui_files"));
        assert!(script.contains("input[type=\"file\"]"));
        assert!(script.contains("DataTransfer"));
        assert!(script.contains("new Event('change'"));
        assert!(file_bridge_script(false).is_empty());
    }
}
