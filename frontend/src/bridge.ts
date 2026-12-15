import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import {
  acceptSnapshot,
  type Context,
  type Snapshot,
  type Phase,
} from "./types";

export const native = "__TAURI_INTERNALS__" in window;
/** 设置保存成功后在页面内广播，供主题与背景等全局偏好即时刷新。 */
export const SETTINGS_CHANGED_EVENT = "launcher-settings-changed";
const preview = import.meta.env.DEV && !native;
let simulated: Snapshot = {
  sequence: 1,
  task_id: 1,
  phase: "idle",
  operation: null,
  update_version: null,
  update_notes: null,
  update_checked: true,
  backend_running: false,
  deployment_required: false,
  progress: null,
  error: null,
  error_code: null,
  error_hint: null,
  crash: null,
  connection_error: null,
  message: null,
  can_start: true,
  can_deploy: false,
  can_repair: true,
  can_stop: false,
  can_check: true,
  can_update: false,
  can_cancel: false,
};
const scenario = new URLSearchParams(location.search).get("preview");
if (preview && scenario === "deploy") {
  simulated.deployment_required = true;
  simulated.can_start = false;
  simulated.can_deploy = true;
}
if (preview && scenario) {
  const phase = (
    {
      progress: "starting",
      repair: "repairing",
      error: "error",
      running: "running",
      update: "update_available",
    } as Record<string, Phase>
  )[scenario];
  if (phase)
    simulated = {
      ...simulated,
      phase,
      operation: phase === "repairing" ? "repair" : "start",
      backend_running: phase === "running",
      can_start: phase === "error",
      can_repair: phase === "error",
      can_stop: phase === "running",
      can_check: false,
      can_update: phase === "update_available",
      can_cancel: phase === "starting" || phase === "repairing",
      update_version: phase === "update_available" ? "3.0.0" : null,
      update_notes: phase === "update_available" ? "示例：修复若干问题并提升稳定性。" : null,
      error:
        phase === "error"
          ? "Failed to connect to the local service.\nConnection refused: 127.0.0.1:22267"
          : null,
      progress: ["starting", "repairing"].includes(phase)
        ? {
            title: "",
            detail: "Downloading Python 3.14 components",
            subtitle: "",
            progress: 64.5,
            uv_progress: {
              progress: 38.5,
              detail: "Downloading dependencies · 4.2 MB/s",
              task_id: 1,
            },
            is_error: false,
            terminal: false,
            sequence: 1,
          }
        : null,
    };
}
let previewListener: ((state: Snapshot) => void) | undefined;
export async function command<T = void>(
  name: string,
  args?: Record<string, unknown>,
): Promise<T> {
  if (!preview) return invoke<T>(name, args);
  if (name === "launcher_context")
    return {
      locale: new URLSearchParams(location.search).get("lang") ?? "zh-CN",
      version: "3.0.2",
      platform: "windows",
    } as T;
  if (name === "launcher_snapshot") return simulated as T;
  if (name === "network_diagnose_plan") {
    const dnsTargets: [string, string][] = [
      ["official_update", "launcher-api.azurpilot.com"],
      ["cn_update", "launcher-api.cn.azurpilot.com"],
      ["mirror_chyan", "mirrorchyan.com"],
      ["github", "github.com"],
      ["cnb", "cnb.cool"],
      ["gitcode", "gitcode.com"],
    ];
    const connectivityTargets: [string, string][] = [
      ["official_update", "https://launcher-api.azurpilot.com/updata/stable.json"],
      ["cn_update", "https://launcher-api.cn.azurpilot.com/updata/stable.json"],
      ["mirror_chyan", "https://mirrorchyan.com/"],
      ["github", "https://github.com/"],
      ["cnb", "https://cnb.cool/"],
      ["gitcode", "https://gitcode.com/"],
    ];
    return [
      { kind: "internet", id: "internet", target: "Baidu / Google" },
      ...dnsTargets.map(([id, target]) => ({ kind: "dns", id, target })),
      ...connectivityTargets.map(([id, target]) => ({ kind: "connectivity", id, target })),
    ] as T;
  }
  if (name === "network_diagnose_step") {
    const kind = String(args?.kind ?? "");
    const id = String(args?.id ?? "");
    const fail = new URLSearchParams(location.search).get("network") === "fail";
    // 模拟真实检查耗时，便于在预览中观察逐步推进的界面。
    await new Promise((resolve) => setTimeout(resolve, 320));
    if (kind === "internet") {
      return {
        kind,
        id,
        target: "Baidu / Google",
        ok: !fail,
        durationMs: fail ? 9000 : 240,
        error: fail ? "Baidu and Google are both unreachable" : null,
        addresses: [],
        status: null,
        probes: [
          {
            id: "baidu",
            ok: !fail,
            durationMs: fail ? 4500 : 110,
            status: fail ? null : 200,
            error: fail ? "connection timed out" : null,
          },
          {
            id: "google",
            ok: false,
            durationMs: 4500,
            status: null,
            error: "connection timed out",
          },
        ],
        flag: null,
      } as T;
    }
    if (kind === "dns") {
      const hosts: Record<string, string> = {
        official_update: "launcher-api.azurpilot.com",
        cn_update: "launcher-api.cn.azurpilot.com",
        mirror_chyan: "mirrorchyan.com",
        github: "github.com",
        cnb: "cnb.cool",
        gitcode: "gitcode.com",
      };
      const failed = fail && id === "github";
      return {
        kind,
        id,
        target: hosts[id] ?? id,
        ok: !failed,
        durationMs: failed ? 3000 : 12 + id.length,
        error: failed ? "DNS lookup timed out" : null,
        addresses: failed ? [] : ["104.21.0.1", "172.67.0.1"],
        status: null,
      } as T;
    }
    const urls: Record<string, string> = {
      official_update: "https://launcher-api.azurpilot.com/updata/stable.json",
      cn_update: "https://launcher-api.cn.azurpilot.com/updata/stable.json",
      mirror_chyan: "https://mirrorchyan.com/",
      github: "https://github.com/",
      cnb: "https://cnb.cool/",
      gitcode: "https://gitcode.com/",
    };
    const failed = fail && id === "github";
    return {
      kind,
      id,
      target: urls[id] ?? id,
      ok: !failed,
      durationMs: failed ? 5000 : 96 + id.length * 9,
      error: failed ? "error sending request: connection timed out" : null,
      addresses: [],
      status: failed ? null : 200,
    } as T;
  }
  if (name === "launcher_start")
    simulated = {
      ...simulated,
      phase: "starting",
      operation: "start",
      can_start: false,
      can_deploy: false,
      can_repair: false,
      can_cancel: true,
    };
  if (name === "launcher_deploy") {
    simulated = {
      ...simulated, task_id: simulated.task_id + 1,
      phase: "deploying", operation: "deploy",
      can_start: false, can_deploy: false, can_repair: false, can_check: false, can_cancel: true,
    };
    setTimeout(() => {
      simulated = {
        ...simulated, phase: "idle", operation: "deploy", deployment_required: false,
        can_start: true, can_deploy: false, can_repair: true, can_check: true, can_cancel: false, progress: null,
      };
      previewListener?.({ ...simulated, sequence: ++simulated.sequence });
    }, 500);
  }
  if (name === "launcher_stop" || name === "launcher_back")
    simulated = {
      ...simulated,
      phase: "idle",
      backend_running: false,
      deployment_required: false,
      can_deploy: false,
      can_start: true,
      can_repair: true,
      can_stop: false,
      error: null,
      progress: null,
    };
  previewListener?.({ ...simulated, sequence: ++simulated.sequence });
  return undefined as T;
}
export async function subscribe(
  callback: (s: Snapshot) => void,
  closeRequested: () => void,
) {
  let current: Snapshot | null = null;
  let disposed = false;
  const receive = (next: Snapshot) => {
    const accepted = acceptSnapshot(current, next);
    if (!disposed && accepted && accepted !== current) {
      current = accepted;
      callback(accepted);
    }
  };
  const unlisten = preview
    ? () => {
        previewListener = undefined;
      }
    : await listen<Snapshot>("launcher://state", (e) => receive(e.payload));
  if (preview) previewListener = receive;
  let closeUnlisten: (() => void) | undefined;
  try {
    if (!preview)
      closeUnlisten = await listen(
        "launcher://close-requested",
        closeRequested,
      );
    receive(await command<Snapshot>("launcher_snapshot"));
  } catch (error) {
    unlisten();
    closeUnlisten?.();
    throw error;
  }
  return () => {
    disposed = true;
    unlisten();
    closeUnlisten?.();
  };
}
export const getContext = () => command<Context>("launcher_context");
// 日志归档打包进度（done/total 字节）；preview 模拟无此事件。
export async function subscribeLogArchiveProgress(
  callback: (progress: { done: number; total: number }) => void,
): Promise<() => void> {
  if (preview) return () => {};
  const unlisten = await listen<{ done: number; total: number }>(
    "launcher://log-archive-progress",
    (e) => callback(e.payload),
  );
  return () => unlisten();
}
