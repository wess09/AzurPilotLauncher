import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "./App";
import backgroundPoster from "../../bg/loading.webp";
import { acceptSnapshot, type LauncherSettings, type Snapshot } from "./types";
import { translator, localeKeys } from "./i18n";
import dictionaries from "virtual:launcher-locales";

const bridge = vi.hoisted(() => ({
  native: false,
  command: vi.fn(),
  getContext: vi.fn(),
  receive: (_s: Snapshot) => {},
  close: () => {},
}));
const ready = (): Snapshot => ({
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
});
vi.mock("./bridge", async (importOriginal) => ({
  SETTINGS_CHANGED_EVENT: (await importOriginal<typeof import("./bridge")>()).SETTINGS_CHANGED_EVENT,
  get native() { return bridge.native; },
  command: bridge.command,
  subscribeLogArchiveProgress: async () => () => {},
  getContext: bridge.getContext,
  subscribe: async (receive: (s: Snapshot) => void, close: () => void) => {
    bridge.receive = receive;
    bridge.close = close;
    receive(ready());
    return () => {};
  },
}));
beforeEach(() => {
  bridge.native = false;
  bridge.command.mockReset().mockResolvedValue(undefined);
  bridge.getContext.mockReset().mockResolvedValue({
    locale: "en",
    version: "2.2.5",
    platform: "windows",
  });
  window.matchMedia = vi
    .fn()
    .mockReturnValue({
      matches: true,
      addEventListener() {},
      removeEventListener() {},
    });
  HTMLDialogElement.prototype.showModal = function () {
    this.setAttribute("open", "");
  };
  HTMLDialogElement.prototype.close = function () {
    this.removeAttribute("open");
  };
  HTMLMediaElement.prototype.pause = vi.fn();
  HTMLMediaElement.prototype.play = vi.fn().mockResolvedValue(undefined);
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});
const mount = async () => {
  render(<App />);
  await screen.findByRole("button", { name: /Run$/ });
};
// jsdom does not decode media or paint canvas; drive its load boundary explicitly.
function backgroundFrames() {
  const images: HTMLImageElement[] = [];
  const drawImage = vi.fn();
  vi.stubGlobal("Image", function () {
    const image = document.createElement("img");
    Object.defineProperties(image, {
      naturalWidth: { value: 240 },
      naturalHeight: { value: 120 },
    });
    images.push(image);
    return image;
  });
  vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue(
    { drawImage } as unknown as CanvasRenderingContext2D,
  );
  return { images, drawImage };
}

const send = (s: Partial<Snapshot>) =>
  act(() => bridge.receive({ ...ready(), sequence: 2, ...s }));

describe("launcher actions", () => {
  it("keeps initialization errors visible after state pushes", async () => {
    bridge.getContext.mockRejectedValueOnce("Context permission denied");
    render(<App />);
    expect(await screen.findByText("Context permission denied")).toBeTruthy();
    await send({ sequence: 3 });
    expect(screen.getByText("Context permission denied")).toBeTruthy();
  });
  it("reports a settings save failure and rolls the switch back", async () => {
    const settings = { launchOnStartup: false, autoStartService: false, keepWebviewOnTray: false, reducedMotion: false, preventSleep: false, audioEnabled: false, updateChannel: "stable", updateSource: "auto", language: null, downloadSource: "auto", pythonSource: "auto", pypiSource: "auto" };
    bridge.command.mockImplementation(async (name: string) => {
      if (name === "settings_get") return settings;
      if (name === "settings_set") throw new Error("Settings permission denied");
    });
    await mount();
    fireEvent.click(screen.getByRole("button", { name: "Settings" }));
    const toggle = await screen.findByRole("switch", { name: "Start the service on launch" });
    fireEvent.click(toggle);
    expect(await screen.findByRole("alert")).toHaveProperty("textContent", "Error: Settings permission denied");
    expect(toggle).toHaveProperty("checked", false);
  });
  it("saves named mirrors without showing URL paths", async () => {
    const settings = { launchOnStartup: false, autoStartService: false, keepWebviewOnTray: false, reducedMotion: false, preventSleep: false, audioEnabled: false, updateChannel: "stable", updateSource: "auto", language: null, downloadSource: "auto", pythonSource: "auto", pypiSource: "auto" };
    bridge.command.mockImplementation(async (name: string, args?: { settings: unknown }) => name === "settings_set" ? args?.settings : name === "settings_get" ? settings : undefined);
    await mount();
    fireEvent.click(screen.getByRole("button", { name: "Settings" }));
    const python = await screen.findByRole("combobox", { name: "Python source" });
    fireEvent.click(python);
    const options = await screen.findAllByRole("option");
    expect(options.every(option => !option.textContent?.includes("http"))).toBe(true);
    fireEvent.click(screen.getByRole("option", { name: "Taobao mirror" }));
    await waitFor(() => expect(bridge.command).toHaveBeenCalledWith("settings_set", { settings: { ...settings, pythonSource: "npmmirror" } }));
  });
  it("saves the Node.js mirror independently and restores it after restarting the launcher", async () => {
    let settings = { launchOnStartup: false, autoStartService: false, keepWebviewOnTray: false, reducedMotion: false, preventSleep: false, audioEnabled: false, updateChannel: "stable", updateSource: "auto", language: null, downloadSource: "auto", pythonSource: "npmmirror", nodejsSource: "auto", pypiSource: "auto" };
    bridge.command.mockImplementation(async (name: string, args?: { settings: typeof settings }) => {
      if (name === "settings_set" && args) settings = args.settings;
      return name === "settings_get" || name === "settings_set" ? settings : undefined;
    });
    await mount();
    fireEvent.click(screen.getByRole("button", { name: "Settings" }));
    fireEvent.click(await screen.findByRole("combobox", { name: "Node.js source" }));
    const options = await screen.findAllByRole("option");
    expect(options.map(option => option.textContent)).toEqual(["Auto", "Taobao mirror", "Nanjing University", "Official source"]);
    fireEvent.click(screen.getByRole("option", { name: "Nanjing University" }));
    await waitFor(() => expect(bridge.command).toHaveBeenCalledWith("settings_set", { settings: { ...settings, nodejsSource: "nju", pythonSource: "npmmirror" } }));
    // 重挂载验证保存值，避免依赖 Fluent UI 关闭弹窗时在 jsdom 中异步恢复焦点。
    cleanup();
    await mount();
    fireEvent.click(screen.getByRole("button", { name: "Settings" }));
    const restored = await screen.findByRole("combobox", { name: "Node.js source" });
    expect(restored.textContent).toContain("Nanjing University");
  });
  it("selects MirrorChyan for launcher updates independently of source updates", async () => {
    const settings = { updateChannel: "stable", updateSource: "auto", useMirrorChyan: false, mirrorChyanCdk: "test-cdk" };
    bridge.command.mockImplementation(async (name: string, args?: { settings: unknown }) => name === "settings_set" ? args?.settings : name === "settings_get" ? settings : undefined);
    await mount();
    fireEvent.click(screen.getByRole("button", { name: "Settings" }));
    fireEvent.click(await screen.findByRole("combobox", { name: "Update download source" }));
    fireEvent.click(await screen.findByRole("option", { name: "MirrorChyan (stable)" }));
    await waitFor(() => expect(bridge.command).toHaveBeenCalledWith("settings_set", { settings: { ...settings, updateSource: "mirrorchyan" } }));
    expect(screen.getByLabelText("MirrorChyan CDK")).toHaveProperty("type", "password");
  });
  it("opens network diagnostics in its own dialog and runs each check step by step", async () => {
    const settings = { launchOnStartup: false, autoStartService: false, keepWebviewOnTray: false, reducedMotion: false, preventSleep: false, audioEnabled: false, updateChannel: "stable", updateSource: "auto", language: null, downloadSource: "auto", pythonSource: "auto", pypiSource: "auto" };
    const steps: { kind: string; id: string }[] = [];
    let releaseSecond: (() => void) | undefined;
    bridge.command.mockImplementation(async (name: string, args?: Record<string, unknown>) => {
      if (name === "settings_get") return settings;
      if (name === "network_diagnose_plan")
        return [
          { kind: "internet", id: "internet", target: "Baidu / Google" },
          { kind: "dns", id: "github", target: "github.com" },
          { kind: "dns", id: "cnb", target: "cnb.cool" },
          { kind: "connectivity", id: "github", target: "https://github.com/" },
          { kind: "connectivity", id: "cnb", target: "https://cnb.cool/" },
        ];
      if (name === "network_diagnose_step") {
        const kind = String(args?.kind);
        const id = String(args?.id);
        steps.push({ kind, id });
        // 第二步挂起，用来验证弹窗是一步一步执行而不是一次并发。
        if (steps.length === 2)
          await new Promise<void>((resolve) => {
            releaseSecond = resolve;
          });
        if (kind === "internet")
          return { kind, id, target: "Baidu / Google", ok: true, durationMs: 240, error: null, addresses: [], status: null, probes: [
            { id: "baidu", ok: true, durationMs: 110, status: 200, error: null },
            { id: "google", ok: false, durationMs: 130, status: null, error: "connection timed out" },
          ], flag: null };
        if (kind === "dns")
          return id === "github"
            ? { kind, id, target: "github.com", ok: true, durationMs: 12, error: null, addresses: ["20.205.243.166"], status: null }
            : { kind, id, target: "cnb.cool", ok: false, durationMs: 5000, error: "DNS returned suspicious addresses (192.168.1.1)", addresses: ["192.168.1.1"], status: null, flag: "pollution" };
        return id === "github"
          ? { kind, id, target: "https://github.com/", ok: true, durationMs: 120, error: null, addresses: [], status: 200 }
          : { kind, id, target: "https://cnb.cool/", ok: false, durationMs: 8000, error: "connection refused", addresses: [], status: null };
      }
    });
    await mount();
    fireEvent.click(screen.getByRole("button", { name: "Settings" }));
    fireEvent.click(await screen.findByRole("button", { name: "Start check" }));
    // 检查在独立弹窗中展示，设置弹窗先关闭以避免两层 modal 冲突。
    const dialog = await screen.findByRole("alertdialog", { name: "Check network" });
    expect(await within(dialog).findByText("Checking 2 of 5…")).toBeTruthy();
    expect(steps).toEqual([
      { kind: "internet", id: "internet" },
      { kind: "dns", id: "github" },
    ]);
    // 第一步已完成并立即显示结果，其余步骤仍在等待。
    // Google 在部分地区不可达，单个站点失败不影响整体互联网可用性判定。
    expect(within(dialog).getByText("Online · 1/2 sites reachable")).toBeTruthy();
    // Google 不可达：互联网这一行标为黄色警告而非绿色正常。
    expect(within(dialog).getByText("Warning")).toBeTruthy();
    expect(within(dialog).getAllByText("Checking…").length).toBeGreaterThan(0);
    expect(within(dialog).getAllByText("Waiting").length).toBeGreaterThan(0);
    act(() => releaseSecond?.());
    expect(await within(dialog).findByText("2 check(s) failed")).toBeTruthy();
    // Google 单独不可达时给出明确警告，即使整体仍显示通过项。
    expect(within(dialog).getByText("Cannot reach the international internet")).toBeTruthy();
    expect(bridge.command).toHaveBeenCalledWith("network_diagnose_plan");
    expect(bridge.command).toHaveBeenCalledWith("network_diagnose_step", { kind: "internet", id: "internet" });
    expect(steps).toEqual([
      { kind: "internet", id: "internet" },
      { kind: "dns", id: "github" },
      { kind: "dns", id: "cnb" },
      { kind: "connectivity", id: "github" },
      { kind: "connectivity", id: "cnb" },
    ]);
    expect(within(dialog).getByText("3 of 5 checks passed")).toBeTruthy();
    expect(within(dialog).getByText("Internet access")).toBeTruthy();
    expect(within(dialog).getByText("Resolved · 12 ms")).toBeTruthy();
    expect(within(dialog).getByText("Domain resolution (DNS)")).toBeTruthy();
    expect(within(dialog).getByText("Service connectivity")).toBeTruthy();
    expect(within(dialog).getByText("DNS returned suspicious addresses (192.168.1.1) · 5000 ms")).toBeTruthy();
    expect(within(dialog).getByText("Connected · HTTP 200 · 120 ms")).toBeTruthy();
    expect(within(dialog).getByText("connection refused · 8000 ms")).toBeTruthy();
    // 技术信息默认折叠，普通用户只看到结论与可读说明。
    expect(within(dialog).queryByText("Host: github.com")).toBeNull();
    fireEvent.click(within(dialog).getByRole("button", { name: "Show technical details" }));
    expect(within(dialog).getByText("Host: github.com")).toBeTruthy();
    expect(within(dialog).getByText("Addresses: 20.205.243.166")).toBeTruthy();
    expect(within(dialog).getByText("Baidu · HTTP 200 · 110 ms")).toBeTruthy();
    expect(within(dialog).getByText("URL: https://github.com/")).toBeTruthy();
    expect(within(dialog).getByText("HTTP status: 200")).toBeTruthy();
    expect(within(dialog).getByText("Error: connection refused")).toBeTruthy();
  });
  it("shows the launcher update fallback reason", async () => {
    await mount();
    const detail = "The MirrorChyan CDK is invalid. Trying another download source.";
    await send({
      phase: "updating",
      operation: "update",
      progress: { title: "Launcher update", detail, subtitle: "", progress: 8, is_error: false, terminal: false, sequence: 1 },
    });
    expect(await screen.findByText(detail)).toBeTruthy();
  });
  it("pauses the background video when reduced motion is enabled", async () => {
    const settings = { launchOnStartup: false, autoStartService: false, keepWebviewOnTray: false, reducedMotion: false, preventSleep: false, audioEnabled: false, updateChannel: "stable", updateSource: "auto", language: null, downloadSource: "auto", pythonSource: "auto", pypiSource: "auto" };
    bridge.command.mockImplementation(async (name: string, args?: { settings: unknown }) => name === "settings_set" ? args?.settings : name === "settings_get" ? settings : undefined);
    // 覆写系统偏好为“未减弱动态”，验证视频暂停完全由启动器设置驱动。
    window.matchMedia = vi.fn().mockReturnValue({
      matches: false,
      addEventListener() {},
      removeEventListener() {},
    });
    const pause = vi.fn();
    HTMLMediaElement.prototype.pause = pause;
    await mount();
    expect(pause).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Settings" }));
    const toggle = await screen.findByRole("switch", { name: "Reduce motion" });
    fireEvent.click(toggle);
    await waitFor(() => expect(bridge.command).toHaveBeenCalledWith("settings_set", { settings: { ...settings, reducedMotion: true } }));
    await waitFor(() => expect(pause).toHaveBeenCalled());
    fireEvent.click(screen.getByRole("switch", { name: "Prevent automatic sleep" }));
    await waitFor(() => expect(bridge.command).toHaveBeenCalledWith("settings_set", { settings: { ...settings, reducedMotion: true, preventSleep: true } }));
  });
  it("enables, plays and reloads the selected background video when the saved path is reused", async () => {
    const path = "C:/backgrounds/background_video.mp4";
    bridge.native = true;
    vi.stubGlobal("__TAURI_INTERNALS__", {
      convertFileSrc: (filePath: string) => `http://asset.localhost/${encodeURIComponent(filePath)}`,
    });
    vi.mocked(window.matchMedia).mockReturnValue({
      matches: false,
      addEventListener() {},
      removeEventListener() {},
    } as unknown as MediaQueryList);
    let settings: Partial<LauncherSettings> = { disableBackgroundVideo: true, customBackgroundVideo: null };
    bridge.command.mockImplementation(async (name: string, args?: { settings: typeof settings }) => {
      if (name === "pick_background_file") return path;
      if (name === "settings_set" && args) settings = args.settings;
      if (name === "settings_get" || name === "settings_set") return settings;
    });
    await mount();
    expect(document.querySelector("video")).toBeNull();
    vi.mocked(HTMLMediaElement.prototype.play).mockClear();
    fireEvent.click(screen.getByRole("button", { name: "Settings" }));
    const choose = await screen.findByText("Choose file", {
      selector: 'button[aria-label="Custom background video"]',
    });
    fireEvent.click(choose);
    await waitFor(() => expect(document.querySelector("video")?.src).toContain(encodeURIComponent(path)));
    const video = document.querySelector("video")!;
    expect(settings.disableBackgroundVideo).toBe(false);
    expect(video.play).toHaveBeenCalledTimes(1);
    const firstSrc = video.src;

    fireEvent.click(choose);
    await waitFor(() => expect(video.src).not.toBe(firstSrc));
    expect(video.src).toContain(encodeURIComponent(path));
    expect(video.play).toHaveBeenCalledTimes(2);

    fireEvent.error(video);
    expect(video.src).not.toContain(encodeURIComponent(path));
    expect(screen.getByText("This video couldn’t play. Try an H.264 MP4 file.")).toBeTruthy();
  });
  it("reloads the still image when the selected image reuses its saved path", async () => {
    vi.mocked(window.matchMedia).mockReturnValue({
      matches: false,
      addEventListener() {},
      removeEventListener() {},
    } as unknown as MediaQueryList);
    const path = "C:/backgrounds/background_image.webp";
    bridge.native = true;
    vi.stubGlobal("__TAURI_INTERNALS__", {
      convertFileSrc: (filePath: string) => `http://asset.localhost/${encodeURIComponent(filePath)}`,
    });
    let settings: Partial<LauncherSettings> = { customBackgroundImage: path };
    bridge.command.mockImplementation(async (name: string, args?: { settings: typeof settings }) => {
      if (name === "pick_background_file") return path;
      if (name === "settings_set" && args) settings = args.settings;
      if (name === "settings_get" || name === "settings_set") return settings;
    });
    await mount();
    const still = document.querySelector<HTMLImageElement>('img[aria-hidden="true"]')!;
    await waitFor(() => expect(still.src).toContain(encodeURIComponent(path)));
    const firstSrc = still.src;
    fireEvent.click(screen.getByRole("button", { name: "Settings" }));
    const choose = await screen.findByText("Choose file", {
      selector: 'button[aria-label="Custom background image"]',
    });
    fireEvent.click(choose);
    await waitFor(() => expect(still.src).not.toBe(firstSrc));
    expect(still.src).toContain(encodeURIComponent(path));
    expect(document.querySelector("video")?.poster).toBe(still.src);
  });
  it.each([
    { extension: "PNG", system: true, launcher: false },
    { extension: "webp", system: false, launcher: true },
    { extension: "avif", system: true, launcher: false },
    { extension: "GIF", system: false, launcher: true },
    { extension: "GIF", system: false, launcher: false },
  ])("keeps each selected image without animating under reduced motion %o", async ({ extension, system, launcher }) => {
    const path = `C:/backgrounds/background_image.${extension}`;
    bridge.native = true;
    vi.stubGlobal("__TAURI_INTERNALS__", {
      convertFileSrc: (filePath: string) => `http://asset.localhost/${encodeURIComponent(filePath)}`,
    });
    vi.mocked(window.matchMedia).mockReturnValue({
      matches: system,
      addEventListener() {},
      removeEventListener() {},
    } as unknown as MediaQueryList);
    const { images, drawImage } = backgroundFrames();
    bridge.command.mockImplementation(async (name: string) => name === "settings_get" ? {
      customBackgroundImage: path,
      reducedMotion: launcher,
      disableBackgroundVideo: true,
    } : undefined);
    await mount();
    await waitFor(() => expect(document.querySelector("video")).toBeNull());
    if (system || launcher) {
      const frame = document.querySelector<HTMLCanvasElement>('canvas[aria-hidden="true"]')!;
      expect(frame.hidden).toBe(true);
      expect(document.querySelector('img[aria-hidden="true"]')?.getAttribute("src")).toBe(backgroundPoster);
      const image = images.find((i) => i.src.includes(encodeURIComponent(path)))!;
      expect(image).toBeTruthy();
      fireEvent.load(image);
      expect(drawImage).toHaveBeenCalledWith(image, 0, 0);
      expect(frame.width).toBe(240);
      expect(frame.height).toBe(120);
      expect(frame.hidden).toBe(false);
      // No fallback poster behind the selected image's transparent areas.
      expect(document.querySelector('img[aria-hidden="true"]')).toBeNull();
    } else {
      expect(document.querySelector("canvas")).toBeNull();
      expect(document.querySelector('img[aria-hidden="true"]')?.getAttribute("src")).toContain(encodeURIComponent(path));
      expect(drawImage).not.toHaveBeenCalled();
    }
  });
  it("captures a new still frame after replacing an image at the same path", async () => {
    const path = "C:/backgrounds/background_image.webp";
    bridge.native = true;
    vi.stubGlobal("__TAURI_INTERNALS__", {
      convertFileSrc: (filePath: string) => `http://asset.localhost/${encodeURIComponent(filePath)}`,
    });
    const { images, drawImage } = backgroundFrames();
    let settings: Partial<LauncherSettings> = { customBackgroundImage: path, disableBackgroundVideo: true };
    bridge.command.mockImplementation(async (name: string, args?: { settings: typeof settings }) => {
      if (name === "pick_background_file") return path;
      if (name === "settings_set" && args) settings = args.settings;
      if (name === "settings_get" || name === "settings_set") return settings;
    });
    await mount();
    const firstImage = images.find((i) => i.src.includes(encodeURIComponent(path)))!;
    const firstSrc = firstImage.src;
    const firstFrame = document.querySelector<HTMLCanvasElement>('canvas[aria-hidden="true"]')!;
    fireEvent.load(firstImage);
    expect(firstFrame.hidden).toBe(false);
    fireEvent.click(screen.getByRole("button", { name: "Settings" }));
    fireEvent.click(await screen.findByText("Choose file", { selector: 'button[aria-label="Custom background image"]' }));
    await waitFor(() => expect(images.some((i) => i.src.includes(encodeURIComponent(path)) && i.src !== firstSrc)).toBe(true));
    const nextImage = images.find((i) => i.src.includes(encodeURIComponent(path)) && i.src !== firstSrc)!;
    const nextFrame = document.querySelector<HTMLCanvasElement>('canvas[aria-hidden="true"]')!;
    expect(nextFrame).not.toBe(firstFrame);
    expect(nextFrame.hidden).toBe(true);
    fireEvent.load(nextImage);
    expect(drawImage).toHaveBeenCalledWith(nextImage, 0, 0);
    expect(nextFrame.hidden).toBe(false);
  });
  it("shows the selected video as a still frame under reduced motion", async () => {
    bridge.native = true;
    vi.stubGlobal("__TAURI_INTERNALS__", {
      convertFileSrc: () => "http://asset.localhost/background_video.mp4",
    });
    bridge.command.mockImplementation(async (name: string) => name === "settings_get" ? {
      customBackgroundVideo: "background_video.mp4",
      reducedMotion: true,
    } : undefined);
    await mount();
    const video = document.querySelector("video")!;
    await waitFor(() => expect(video.src).toContain("asset.localhost/background_video.mp4"));
    expect(video.hasAttribute("poster")).toBe(false);
    expect(video.pause).toHaveBeenCalled();
    expect(video.play).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Settings" }));
    expect(await screen.findByText("Reduced motion is on. The background shows a still frame.")).toBeTruthy();
  });
  it("keeps a still background mounted and pauses video under system reduced motion", async () => {
    bridge.native = true;
    vi.stubGlobal("__TAURI_INTERNALS__", {
      convertFileSrc: (filePath: string) => `http://asset.localhost/${encodeURIComponent(filePath)}`,
    });
    window.matchMedia = vi.fn().mockReturnValue({
      matches: true,
      addEventListener() {},
      removeEventListener() {},
    });
    bridge.command.mockImplementation(async (name: string) => name === "settings_get" ? {
      customBackgroundImage: "C:/backgrounds/poster.webp",
    } : undefined);
    const { images, drawImage } = backgroundFrames();
    await mount();
    const image = images.find((i) => i.src.includes(encodeURIComponent("C:/backgrounds/poster.webp")))!;
    expect(image).toBeTruthy();
    fireEvent.load(image);
    expect(drawImage).toHaveBeenCalledWith(image, 0, 0);
    expect(document.querySelector<HTMLCanvasElement>('canvas[aria-hidden="true"]')?.hidden).toBe(false);
    const video = document.querySelector("video");
    expect(video).not.toBeNull();
    expect(video?.hasAttribute("poster")).toBe(false);
    expect(video?.pause).toHaveBeenCalled();
    expect(video?.play).not.toHaveBeenCalled();
  });
  it("accepts an accent color typed one character at a time", async () => {
    const settings = { accentColor: null };
    bridge.command.mockImplementation(async (name: string, args?: { settings: unknown }) => {
      if (name === "settings_get") return settings;
      if (name === "settings_set") return args?.settings;
    });
    await mount();
    fireEvent.click(screen.getByRole("button", { name: "Settings" }));
    fireEvent.click(await screen.findByRole("button", { name: "Accent color" }));
    const input = await screen.findByRole("textbox", { name: "Accent color" });
    const apply = screen.getByRole("button", { name: "Apply" });
    fireEvent.change(input, { target: { value: "#f0" } });
    expect(input).toHaveProperty("value", "#f0");
    expect(apply).toHaveProperty("disabled", true);
    fireEvent.change(input, { target: { value: "#F00707" } });
    fireEvent.click(apply);
    await waitFor(() => expect(bridge.command).toHaveBeenCalledWith("settings_set", {
      settings: { accentColor: "#f00707" },
    }));
  });
  it("pauses hidden-window video and resumes it on restore", async () => {
    window.matchMedia = vi.fn().mockReturnValue({
      matches: false,
      addEventListener() {},
      removeEventListener() {},
    });
    const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(false);
    await mount();
    const video = document.querySelector("video")!;
    // 播放完全由可见性及偏好控制，避免隐藏启动时 autoplay 抢先播放。
    expect(video.autoplay).toBe(false);
    expect(video.play).toHaveBeenCalled();
    expect(video.pause).not.toHaveBeenCalled();

    hidden.mockReturnValue(true);
    fireEvent(document, new Event("visibilitychange"));
    expect(video.pause).toHaveBeenCalledTimes(1);
    vi.mocked(video.play).mockClear();

    hidden.mockReturnValue(false);
    fireEvent(document, new Event("visibilitychange"));
    expect(video.play).toHaveBeenCalledTimes(1);
    expect(video.muted).toBe(true);
  });
  it("keeps initially hidden video paused and honors motion preferences on restore", async () => {
    const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(true);
    let onMotionChange = () => {};
    const motion = {
      matches: false,
      addEventListener: (_name: string, listener: () => void) => { onMotionChange = listener; },
      removeEventListener() {},
    };
    window.matchMedia = vi.fn().mockReturnValue(motion);
    await mount();
    const video = document.querySelector("video")!;
    expect(video.play).not.toHaveBeenCalled();
    expect(video.pause).toHaveBeenCalled();

    motion.matches = true;
    hidden.mockReturnValue(false);
    fireEvent(document, new Event("visibilitychange"));
    expect(video.play).not.toHaveBeenCalled();

    motion.matches = false;
    act(() => onMotionChange());
    expect(video.play).toHaveBeenCalledTimes(1);
  });
  it("does not resume hidden video after changing audio or reduced motion settings", async () => {
    const settings = { launchOnStartup: false, autoStartService: false, keepWebviewOnTray: true, reducedMotion: true, preventSleep: false, audioEnabled: false, updateChannel: "stable", updateSource: "auto", language: null, downloadSource: "auto", pythonSource: "auto", pypiSource: "auto" };
    bridge.command.mockImplementation(async (name: string, args?: { settings: unknown }) => name === "settings_set" ? args?.settings : name === "settings_get" ? settings : undefined);
    window.matchMedia = vi.fn().mockReturnValue({
      matches: false,
      addEventListener() {},
      removeEventListener() {},
    });
    const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(true);
    await mount();
    const video = document.querySelector("video")!;
    fireEvent.click(screen.getByRole("button", { name: "Settings" }));
    const toggle = await screen.findByRole("switch", { name: "Reduce motion" });
    fireEvent.click(toggle);
    await waitFor(() => expect(bridge.command).toHaveBeenCalledWith("settings_set", { settings: { ...settings, reducedMotion: false } }));
    await waitFor(() => expect(document.documentElement.classList.contains("reduced-motion")).toBe(false));
    fireEvent.click(screen.getByRole("switch", { name: "Play background music" }));
    await waitFor(() => expect(video.muted).toBe(false));
    expect(video.play).not.toHaveBeenCalled();

    hidden.mockReturnValue(false);
    fireEvent(document, new Event("visibilitychange"));
    expect(video.play).toHaveBeenCalledTimes(1);
    expect(video.muted).toBe(false);
    fireEvent.click(toggle);
    await waitFor(() => expect(document.documentElement.classList.contains("reduced-motion")).toBe(true));
    vi.mocked(video.play).mockClear();
    hidden.mockReturnValue(true);
    fireEvent(document, new Event("visibilitychange"));
    hidden.mockReturnValue(false);
    fireEvent(document, new Event("visibilitychange"));
    expect(video.play).not.toHaveBeenCalled();
  });
  it("shows Deploy for missing components and Run after deployment", async () => {
    await mount();
    await send({ deployment_required: true, can_start: false, can_deploy: true });
    fireEvent.click(screen.getByRole("button", { name: /Deploy$/ }));
    expect(bridge.command).toHaveBeenCalledWith("launcher_deploy");
    expect(bridge.command).not.toHaveBeenCalledWith("launcher_start");
    expect(screen.getByRole("button", { name: /Deploy$/ }).getAttribute("title")).toBe("Download missing components. Click Run after deployment finishes.");
    await send({ sequence: 3, deployment_required: false });
    expect(screen.getByRole("button", { name: /Run$/ })).toBeTruthy();
    expect(screen.queryByRole("button", { name: /Deploy$/ })).toBeNull();
    expect(bridge.command).not.toHaveBeenCalledWith("launcher_start");
    fireEvent.click(screen.getByRole("button", { name: /Run$/ }));
    await waitFor(() => expect(bridge.command).toHaveBeenCalledWith("launcher_start"));
  });
  it("launches only when the Rust snapshot permits it", async () => {
    await mount();
    fireEvent.click(screen.getByRole("button", { name: /Run$/ }));
    expect(bridge.command).toHaveBeenCalledWith("launcher_start");
    await send({
      phase: "starting",
      can_start: false,
      can_repair: false,
      can_check: false,
      can_cancel: true,
    });
    expect(
      screen.getByRole("button", { name: /Starting/ }).hasAttribute("disabled"),
    ).toBe(false);
    expect(
      screen
        .getByRole("button", { name: /Repair environment/ })
        .hasAttribute("disabled"),
    ).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: /Starting/ }));
    expect(screen.getByText(/Click again to cancel/)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: /Click again to cancel/ }));
    expect(bridge.command).toHaveBeenCalledWith("launcher_cancel");
  });
  it("offers an explicit update and blocks launch and repair", async () => {
    await mount();
    await send({
      phase: "update_available",
      update_version: "3.0.0",
      can_update: true,
      can_start: false,
      can_repair: false,
    });
    fireEvent.click(screen.getByRole("button", { name: /Update launcher/ }));
    expect(bridge.command).toHaveBeenCalledWith("launcher_install_update");
    expect(screen.queryByRole("button", { name: /Run$/ })).toBeNull();
  });
  it.each(["launcher_start", "launcher_install_update"])(
    "shows a rejected %s command, keeps the error across snapshots and permits retry",
    async (name) => {
      await mount();
      const updating = name === "launcher_install_update";
      const state = updating
        ? { phase: "update_available" as const, update_version: "3.0.4", can_update: true, can_start: false }
        : {};
      if (updating) await send(state);
      bridge.command.mockRejectedValueOnce("This operation is only allowed from a local launcher page.");
      const label = updating ? /Update launcher/ : /Run$/;
      fireEvent.click(screen.getByRole("button", { name: label }));
      expect(await screen.findByText("This operation is only allowed from a local launcher page.")).toBeTruthy();
      await send({ ...state, sequence: 3 });
      expect(screen.getByText("This operation is only allowed from a local launcher page.")).toBeTruthy();
      const errorDialog = screen.getByRole("alertdialog");
      fireEvent.click(within(errorDialog).getByRole("button", { name: "Close" }));
      fireEvent.click(screen.getByRole("button", { name: label }));
      await waitFor(() => expect(bridge.command.mock.calls.filter(([command]) => command === name)).toHaveLength(2));
      await waitFor(() => expect(screen.queryByText("This operation is only allowed from a local launcher page.")).toBeNull());
    },
  );
  it("retries an update check rather than bypassing its failure", async () => {
    await mount();
    await send({
      phase: "error",
      operation: "check",
      update_checked: false,
      error: "Offline",
      can_start: false,
      can_repair: false,
    });
    fireEvent.click(screen.getByRole("button", { name: /Check again/ }));
    expect(bridge.command).toHaveBeenCalledWith("launcher_check_update");
  });
  it("confirms repair and never starts the service as a side effect", async () => {
    await mount();
    await send({
      phase: "error",
      operation: "repair",
      error: "venv broken",
      can_start: false,
      can_repair: true,
    });
    fireEvent.click(screen.getByRole("button", { name: /Retry repair/ }));
    expect(bridge.command).not.toHaveBeenCalledWith("launcher_repair");
    fireEvent.click(screen.getByRole("button", { name: "Start repair" }));
    await waitFor(() =>
      expect(bridge.command).toHaveBeenCalledWith("launcher_repair"),
    );
    expect(bridge.command).not.toHaveBeenCalledWith("launcher_start");
  });
  it("keeps repair disabled until the running service is stopped", async () => {
    await mount();
    await send({
      phase: "running",
      backend_running: true,
      can_start: false,
      can_repair: false,
      can_stop: true,
    });
    expect(
      screen
        .getByRole("button", { name: /Repair environment/ })
        .hasAttribute("disabled"),
    ).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: /Stop service/ }));
    expect(bridge.command).toHaveBeenCalledWith("launcher_stop");
  });
  it("cancels a running task by clicking the launch button twice", async () => {
    await mount();
    await send({
      phase: "starting",
      can_start: false,
      can_cancel: true,
      can_repair: false,
    });
    const launch = screen.getByRole("button", { name: /Starting/ });
    fireEvent.click(launch);
    expect(bridge.command).not.toHaveBeenCalledWith("launcher_cancel");
    const armed = screen.getByRole("button", {
      name: /Click again to cancel/,
    });
    fireEvent.click(armed);
    expect(bridge.command).toHaveBeenCalledWith("launcher_cancel");
  });
  it("does not cancel a task until the exit confirmation is accepted", async () => {
    await mount();
    act(() => bridge.close());
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(bridge.command).not.toHaveBeenCalledWith("launcher_cancel_and_exit");
    act(() => bridge.close());
    fireEvent.click(
      screen.getByRole("button", { name: "Cancel task and exit" }),
    );
    expect(bridge.command).toHaveBeenCalledWith("launcher_cancel_and_exit");
  });
});

describe("snapshot ordering and progress", () => {
  it("accepts the newest snapshot and rejects stale handshakes, duplicates and invalid sequence values", () => {
    const current = { ...ready(), sequence: 4 };
    for (const sequence of [0, 2, 4, NaN, Infinity, -1, 0.5])
      expect(acceptSnapshot(current, { ...ready(), sequence })).toBe(current);
    const next = { ...ready(), sequence: 5 };
    expect(acceptSnapshot(current, next)).toBe(next);
  });
  it("shows the current step on the launch button without raw output", async () => {
    await mount();
    await send({
      phase: "starting",
      can_start: false,
      can_cancel: true,
      progress: {
        title: "Preparing",
        detail: "FETCH REPOSITORY BRANCH",
        subtitle: "",
        progress: 80.5,
        uv_progress: { progress: 65, detail: "Dependencies", task_id: 1 },
        is_error: false,
        terminal: false,
        sequence: 1,
      },
    });
    const button = screen.getByRole("button", { name: "Preparing" });
    expect(button.hasAttribute("disabled")).toBe(false);
    fireEvent.click(button);
    expect(screen.getByText(/Click again to cancel/)).toBeTruthy();
    expect(screen.queryByText(/FETCH/)).toBeNull();
    expect(screen.queryByText(/Dependencies/)).toBeNull();
  });
  it("shows cancelling instead of the stale step after cancellation", async () => {
    await mount();
    await send({
      phase: "cancelling",
      can_start: false,
      can_cancel: true,
      progress: {
        title: "Preparing",
        detail: "FETCH REPOSITORY BRANCH",
        subtitle: "",
        progress: 42,
        is_error: false,
        terminal: false,
        sequence: 2,
      },
    });
    expect(screen.getByRole("button", { name: "Cancelling" })).toBeTruthy();
    expect(screen.queryByText("Preparing")).toBeNull();
  });
});

it("uses the same complete translation keys in all languages including zh-neko", () => {
  for (const locale of ["zh-CN", "zh-TW", "ja", "en", "zh-neko"]) {
    expect(Object.keys(dictionaries[locale]).sort()).toEqual(
      [...localeKeys].sort(),
    );
    for (const key of localeKeys) expect(translator(locale)(key)).not.toBe(key);
    expect(translator(locale)("update_hint", { version: "3.0.0" })).toContain(
      "3.0.0",
    );
  }
});
