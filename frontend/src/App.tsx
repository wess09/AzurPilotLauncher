// Content rank: launch action > service/task status > version and logs.
// WinUI 3 / Fluent 2 look via official @fluentui/react-components; layout
// tokens (Mica backdrop, hero ramp, spacing) stay in launcher.module.css.
// One primary action per state, all state logic identical to before.
import { useEffect, useMemo, useRef, useState, type ComponentType } from "react";
import { Button, Spinner } from "@fluentui/react-components";
import { convertFileSrc } from "@tauri-apps/api/core";
import {
  ArrowClockwise16Filled,
  ArrowClockwise16Regular,
  ArrowDownload16Regular,
  ArrowLeft16Regular,
  DismissRegular,
  ErrorCircle16Regular,
  FullScreenMaximizeRegular,
  Info16Regular,
  Open16Filled,
  Play16Filled,
  Settings16Regular,
  Stop16Regular,
  SubtractRegular,
  Wrench16Filled,
  Wrench16Regular,
} from "@fluentui/react-icons";
import { command, getContext, native, SETTINGS_CHANGED_EVENT, subscribe } from "./bridge";
import { translator, type Key } from "./i18n";
import { acceptSnapshot, busy, type Context, type LauncherSettings, type Snapshot } from "./types";

// 启动阶段在取消按钮上方轮播的小贴士，第一条是双击取消说明。
const TIP_KEYS: Key[] = Array.from({ length: 2 }, (_, index) => `tip_${index}` as Key);
const TIP_INTERVAL_MS = 2000;
import { Confirm } from "./Confirm";
import { ErrorDialog } from "./ErrorDialog";
import { SettingsDialog } from "./SettingsDialog";
import { NetworkDiagnosticsDialog } from "./NetworkDiagnostics";
import background from "../../bg/bg.mp4";
import backgroundPoster from "../../bg/loading.webp";
import styles from "./launcher.module.css";

const mainIcons: Record<string, ComponentType> = {
  launcher_start: Play16Filled,
  launcher_deploy: ArrowDownload16Regular,
  launcher_open_webui: Open16Filled,
  launcher_install_update: ArrowClockwise16Filled,
  launcher_check_update: ArrowClockwise16Filled,
  launcher_repair: Wrench16Filled,
  retry_backend_connection: ArrowClockwise16Filled,
};

// Capture the browser-decoded still frame without reading or re-encoding the selected image.
function FrozenBackground({ src }: { src: string }) {
  const canvas = useRef<HTMLCanvasElement>(null);
  const [ready, setReady] = useState(false);
  useEffect(() => {
    const image = new Image();
    image.onload = () => {
      const frame = canvas.current;
      if (!frame) return;
      frame.width = image.naturalWidth;
      frame.height = image.naturalHeight;
      const ctx = frame.getContext("2d");
      if (ctx) {
        ctx.drawImage(image, 0, 0);
        setReady(true);
      }
      image.onload = null;
      image.removeAttribute("src");
    };
    image.src = src;
    return () => {
      image.onload = null;
      image.removeAttribute("src");
    };
  }, [src]);
  return <>
    {!ready && <img className={styles.backgroundStill} src={backgroundPoster} alt="" aria-hidden="true" />}
    <canvas className={styles.backgroundStill} ref={canvas} hidden={!ready} aria-hidden="true" />
  </>;
}

export function App({ defaultAccentColor = "#4cc2ff" }: { defaultAccentColor?: string } = {}) {
  const [context, setContext] = useState<Context>({
    locale: "zh-CN",
    version: "",
    platform: "windows",
  });
  const [state, setState] = useState<Snapshot | null>(null);
  const [dialog, setDialog] = useState<"repair" | "close" | null>(null);
  const [pending, setPending] = useState(false);
  const [bridgeError, setBridgeError] = useState("");
  const [actionError, setActionError] = useState("");
  const [armCancel, setArmCancel] = useState(false);
  const [tipIndex, setTipIndex] = useState(0);
  const [errorDialogOpen, setErrorDialogOpen] = useState(false);
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [networkCheckOpen, setNetworkCheckOpen] = useState(false);
  const video = useRef<HTMLVideoElement>(null);
  const [localeOverride, setLocaleOverride] = useState<string | null>(null);
  const [reducedMotion, setReducedMotion] = useState(false);
  const [audioEnabled, setAudioEnabled] = useState(false);
  const [disableBackgroundVideo, setDisableBackgroundVideo] = useState(false);
  const [customBackgroundImage, setCustomBackgroundImage] = useState(() => ({
    path: null as string | null,
    revision: Date.now(),
  }));
  const [customBackgroundVideo, setCustomBackgroundVideo] = useState(() => ({
    path: null as string | null,
    revision: Date.now(),
  }));
  const [failedVideoSrc, setFailedVideoSrc] = useState<string | null>(null);
  const [systemReducedMotion, setSystemReducedMotion] = useState(false);
  const customVideoSrc = native && customBackgroundVideo.path
    ? `${convertFileSrc(customBackgroundVideo.path)}?v=${customBackgroundVideo.revision}`
    : null;
  const videoFailed = customVideoSrc !== null && customVideoSrc === failedVideoSrc;
  const videoSrc = !videoFailed && customVideoSrc ? customVideoSrc : background;
  const imagePath = customBackgroundImage.path;
  const customImageSrc = native && imagePath
    ? `${convertFileSrc(imagePath)}?v=${customBackgroundImage.revision}`
    : null;
  const freezeBackground = customImageSrc !== null && (reducedMotion || systemReducedMotion);
  const posterSrc = customImageSrc ?? backgroundPoster;
  const t = useMemo(
    () => translator(localeOverride ?? context.locale),
    [localeOverride, context.locale],
  );
  const connection = location.hash.startsWith("#/connection-error");
  useEffect(() => {
    let disposed = false;
    let cleanup: (() => void) | undefined;
    getContext()
      .then((c) => {
        if (!disposed) {
          setContext(c);
          document.documentElement.lang = c.locale;
        }
      })
      .catch((e) => setBridgeError(String(e)));
    // 语言偏好（设置里选定的 UI 语言）覆盖系统语言；同时恢复动效与音频偏好。
    const loadSettings = () => {
      command<LauncherSettings>("settings_get")
        .then((s) => {
          if (disposed) return;
          if (s?.language) setLocaleOverride(s.language);
          setReducedMotion(!!s?.reducedMotion);
          setAudioEnabled(!!s?.audioEnabled);
          setDisableBackgroundVideo(!!s?.disableBackgroundVideo);
          setCustomBackgroundImage((current) => ({
            ...current,
            path: s?.customBackgroundImage ?? null,
          }));
          setCustomBackgroundVideo((current) => ({
            ...current,
            path: s?.customBackgroundVideo ?? null,
          }));
        })
        .catch(() => {
          /* 设置读取失败时沿用系统语言与默认偏好 */
        });
    };
    loadSettings();
    window.addEventListener(SETTINGS_CHANGED_EVENT, loadSettings);
    subscribe(
      (s) => {
        if (!disposed) {
          setState((current) => acceptSnapshot(current, s));
        }
      },
      () => {
        if (!disposed) setDialog("close");
      },
    )
      .then((fn) => {
        if (disposed) fn();
        else cleanup = fn;
      })
      .catch((e) => {
        if (!disposed) setBridgeError(String(e));
      });
    return () => {
      disposed = true;
      window.removeEventListener(SETTINGS_CHANGED_EVENT, loadSettings);
      cleanup?.();
    };
  }, []);
  // Rust 将窗口隐藏/最小化同步到 WebView，触发 visibilitychange 暂停视频；
  // 系统或设置任一开启“减弱动态效果”时，即使恢复窗口也保持暂停。
  // 视频持续可见播放会让 WebView2 持有显示器唤醒锁，导致系统无法息屏。
  // 静音状态由设置的音频开关驱动（默认静音；React 的 muted 属性对
  // video 元素不可靠，必须直接写 property）。
  useEffect(() => {
    const motion = matchMedia("(prefers-reduced-motion: reduce)");
    const sync = () => {
      setSystemReducedMotion(motion.matches);
      const element = video.current;
      if (!element) return;
      element.muted = !audioEnabled;
      if (document.hidden || motion.matches || reducedMotion) element.pause();
      else void element.play().catch(() => {});
    };
    sync();
    document.addEventListener("visibilitychange", sync);
    motion.addEventListener("change", sync);
    return () => {
      document.removeEventListener("visibilitychange", sync);
      motion.removeEventListener("change", sync);
    };
  }, [reducedMotion, audioEnabled, disableBackgroundVideo, videoSrc]);
  // CSS 动画（步骤文字淡入、进度填充过渡）随设置一并停用。
  useEffect(() => {
    document.documentElement.classList.toggle("reduced-motion", reducedMotion);
  }, [reducedMotion]);
  // 主页完全禁止右键：不弹系统默认菜单，也不弹自定义菜单。捕获阶段拦截，
  // 避免子元素 stopPropagation 让菜单漏出来。拖拽与文本选择仅在
  // data-selectable 区域放行（错误日志仍可复制）；F5 / Ctrl+R 同样屏蔽。
  useEffect(() => {
    const blockContextMenu = (event: Event) => event.preventDefault();
    const blockUnlessSelectable = (event: Event) => {
      const target = event.target;
      if (
        target instanceof Element &&
        target.closest("[data-selectable]")
      )
        return;
      event.preventDefault();
    };
    const blockReload = (event: KeyboardEvent) => {
      if (
        event.key === "F5" ||
        (event.ctrlKey && event.key.toLowerCase() === "r")
      )
        event.preventDefault();
    };
    document.addEventListener("contextmenu", blockContextMenu, true);
    document.addEventListener("selectstart", blockUnlessSelectable);
    document.addEventListener("dragstart", blockUnlessSelectable);
    document.addEventListener("keydown", blockReload);
    return () => {
      document.removeEventListener("contextmenu", blockContextMenu, true);
      document.removeEventListener("selectstart", blockUnlessSelectable);
      document.removeEventListener("dragstart", blockUnlessSelectable);
      document.removeEventListener("keydown", blockReload);
    };
  }, []);
  useEffect(() => {
    if (!connection || !state?.backend_running) return;
    let stopped = false;
    let timer: ReturnType<typeof setTimeout>;
    const retry = async () => {
      try {
        if (await command<boolean>("retry_backend_connection")) return;
      } catch {
        /* Manual retry remains available. */
      }
      if (!stopped) timer = setTimeout(() => void retry(), 1000);
    };
    timer = setTimeout(() => void retry(), 1000);
    return () => {
      stopped = true;
      clearTimeout(timer);
    };
  }, [connection, state?.backend_running, state?.task_id]);
  const act = async (name: string) => {
    if (pending) return;
    setPending(true);
    setActionError("");
    try {
      await command<string | boolean>(name);
      setDialog(null);
    } catch (error) {
      setActionError(String(error));
      setDialog(null);
    } finally {
      setPending(false);
    }
  };
  const phase = state?.phase ?? "checking";
  const active = !!state && busy(state);
  const error = state?.error;
  // 连接错误整页收敛为单个报错弹窗（ConnectionDialog），不再走通用错误弹窗。
  const shownError = connection ? null : error || actionError || bridgeError;
  const mainAction = state?.can_update
      ? "launcher_install_update"
      : phase === "error" && state?.operation === "check"
        ? "launcher_check_update"
        : state?.backend_running
          ? "launcher_open_webui"
          : phase === "error" && state?.operation === "repair"
            ? "launcher_repair"
            : state?.deployment_required
              ? "launcher_deploy"
              : "launcher_start";
  const mainLabel = state?.can_update
      ? "update"
      : phase === "error" && state?.operation === "check"
        ? "retry_check"
        : state?.backend_running
          ? "open_webui"
          : phase === "error" && state?.operation === "repair"
            ? "retry_repair"
            : state?.deployment_required
              ? "deploy"
              : phase === "error"
              ? "retry_start"
              : "start";
  const canAct =
    state?.can_update ||
    (state?.backend_running && phase === "running") ||
    state?.can_start ||
    state?.can_deploy ||
    (phase === "error" && state?.can_check) ||
    (mainAction === "launcher_repair" && state?.can_repair);
  const handleMain = () =>
    mainAction === "launcher_repair"
      ? setDialog("repair")
      : void act(mainAction);
  const MainIcon = mainIcons[mainAction];
  // 空闲态去掉面板卡片，只在右下角保留主操作按钮。
  // 后端运行中不视为空闲：面板承载停止服务与禁用态修复入口。
  const idle =
    !connection &&
    !active &&
    !shownError &&
    !state?.update_version &&
    !state?.backend_running;
  // 任务进行中同样收起面板：右下角大按钮以转圈与轮播文字表达进度。
  const launching = active && !connection && !error;
  // 两段式取消：第一次点击进入待确认态并保持，再次点击才取消；
  // 任务结束（launching 变 false）时自动复位。
  useEffect(() => {
    if (!launching) {
      setArmCancel(false);
      setTipIndex(0);
      return;
    }
    const timer = window.setInterval(
      () => setTipIndex((index) => (index + 1) % TIP_KEYS.length),
      TIP_INTERVAL_MS,
    );
    return () => window.clearInterval(timer);
  }, [launching]);
  // 出现新错误时自动弹出错误报告（PCL 风格）；关闭后可经“查看错误详情”重开。
  useEffect(() => {
    if (shownError) setErrorDialogOpen(true);
  }, [shownError]);
  // 弹窗标题优先按分类错误码（deploy ErrorCodes 10-13 / gui EXIT_* 70-76），
  // 无码时回退按操作类型，再回退通用文案。
  const errorCodeTitles: Record<number, Parameters<typeof t>[0]> = {
    10: "err_command",
    11: "err_git_fetch",
    12: "err_git_merge",
    13: "err_deps",
    70: "err_startup",
    71: "err_backend",
    72: "err_deps",
    73: "err_frontend",
    74: "err_backend",
    75: "err_backend",
    76: "err_backend",
  };
  const errorTitle =
    (state?.error_code != null && errorCodeTitles[state.error_code]) ||
    (!state || !state.operation
      ? t("error")
      : state.operation === "repair"
        ? t("repair_failed")
        : state.operation === "deploy"
          ? t("deploy_failed")
          : state.operation === "update"
            ? t("update_failed")
            : state.operation === "check"
              ? t("check_failed")
              : t("launch_failed"));
  const handleLaunchClick = () => {
    if (armCancel) {
      setArmCancel(false);
      void act("launcher_cancel");
    } else {
      setArmCancel(true);
    }
  };
  return (
    <div className={styles.shell}>
      {/* 静态背景图始终作为底层：系统开启“减弱动态效果”时 CSS 隐藏视频，仍能看到静图。 */}
      {freezeBackground
        ? <FrozenBackground key={posterSrc} src={posterSrc} />
        : <img className={styles.backgroundStill} src={posterSrc} alt="" aria-hidden="true" />}
      {!disableBackgroundVideo && (
        <video
          ref={video}
          className={styles.background}
          src={videoSrc}
          poster={videoSrc === background && !freezeBackground ? posterSrc : undefined}
          preload="auto"
          onError={videoSrc === customVideoSrc ? () => setFailedVideoSrc(videoSrc) : undefined}
          loop
          playsInline
          aria-hidden="true"
        />
      )}
      <div className={styles.shade} />
      {!connection && (
        <>
      <header
          className={styles.titlebar}
          onPointerDown={(e) => {
            if (!native || !e.isPrimary || e.button !== 0) return;
            const target = e.target;
            if (target instanceof Element && target.closest("button, a, input, [data-no-drag]")) return;
            void command("window_start_dragging").catch(() => {});
          }}
          onDoubleClick={(e) => {
            if (!native) return;
            const target = e.target;
            if (target instanceof Element && target.closest("button, a, input, [data-no-drag]")) return;
            void command("window_toggle_maximize").catch(() => {});
          }}
        >
          <div className={styles.brand}>
            <img className={styles.logo} src="/icon.png" alt="" />
            <span className={styles.wordmark}>
              Azur<span>Pilot</span>
            </span>
            <span className={styles.brandVersion}>{context.version}</span>
          </div>
          <div className={styles.windowControls}>
            <Button
              appearance="transparent"
                className={styles.captionButton}
                aria-label={t("settings")}
                title={t("settings")}
                icon={<Settings16Regular fontSize={16} />}
                onClick={() => setSettingsOpen(true)}
              />
              <Button
                appearance="transparent"
                className={styles.captionButton}
                aria-label={t("minimize")}
                title={t("minimize")}
                icon={<SubtractRegular fontSize={16} />}
                onClick={() => void act("window_minimize")}
              />
              <Button
                appearance="transparent"
                className={styles.captionButton}
                aria-label={t("maximize")}
                title={t("maximize")}
                icon={<FullScreenMaximizeRegular fontSize={16} />}
                onClick={() => void act("window_toggle_maximize")}
              />
              <Button
                appearance="transparent"
                className={`${styles.captionButton} ${styles.closeButton}`}
                aria-label={t("close")}
                title={t("close")}
                icon={<DismissRegular fontSize={16} />}
                onClick={() =>
                  active ? setDialog("close") : void act("window_close")
                }
              />
            </div>
        </header>
      <main className={styles.main}>
        <section className={styles.hero} />
        {idle || launching ? (
          <div className={styles.idleBar}>
            <div className={styles.secondaryActions}>
              <Button
                  appearance="transparent"
                  size="small"
                  icon={<Wrench16Regular />}
                  onClick={() => setDialog("repair")}
                  disabled={pending || !state?.can_repair}
                  title={
                    state?.backend_running ? t("repair_disabled") : t("repair")
                  }
                >
                  {t("repair")}
                </Button>
              <Button
                appearance="transparent"
                size="small"
                icon={<ArrowDownload16Regular />}
                onClick={() => void act("download_today_launcher_log")}
                disabled={pending}
              >
                {t("export_log")}
              </Button>
            </div>
            <div className={styles.launchStack}>
              {launching && (phase === "updating" && state?.progress?.detail ? (
                <p className={styles.updateNotes}>{state.progress.detail}</p>
              ) : (
                <span className={styles.launchHint} aria-hidden="true">
                  <Info16Regular fontSize={14} />
                  <span key={tipIndex} className={styles.launchTip}>
                    {t(TIP_KEYS[tipIndex])}
                  </span>
                </span>
              ))}
              <div className={styles.launchAnchor}>
              <Button
              appearance="primary"
              size="large"
              className={`${styles.primary} ${launching ? styles.launchingButton : ""}`}
              title={!launching && state?.deployment_required ? t("deploy_hint") : undefined}
              onClick={launching ? handleLaunchClick : handleMain}
              disabled={
                launching ? undefined : pending || !canAct || !!bridgeError
              }
              icon={
                launching ? (
                  armCancel ? (
                    <DismissRegular />
                  ) : (
                    <Spinner size="small" />
                  )
                ) : MainIcon ? (
                  <MainIcon />
                ) : undefined
              }
            >
              {launching && (
                <span
                  className={styles.launchFill}
                  style={{ width: `${state?.progress?.progress ?? 0}%` }}
                  aria-hidden="true"
                />
              )}
              {launching ? (
                armCancel ? (
                  <span className={styles.launchText} key="arm">
                    {t("press_again_cancel")}
                  </span>
                ) : (
                  <LaunchActivity t={t} state={state} />
                )
              ) : (
                t(mainLabel)
              )}
            </Button>
            </div>
            </div>
          </div>
        ) : (
          <div className={styles.bottomStack}>
          <section className={styles.panel} aria-label={t("status")}>
            {state?.update_version && (
              <>
                <p className={styles.taskDetail}>
                  {t("update_hint", { version: state.update_version })}
                </p>
                {state.update_notes && (
                  <p className={styles.updateNotes}>{state.update_notes}</p>
                )}
              </>
            )}
            {!active && !error && !state?.update_version && state?.message && (
              <p className={styles.taskDetail}>{state.message}</p>
            )}
            {!active && !error && !state?.update_version && !state?.message && !state?.backend_running && (
              <p className={styles.taskDetail}>
                {t(state?.deployment_required ? "deploy_hint" : "start_hint")}
              </p>
            )}
            {shownError && state?.message && (
              <p className={styles.taskDetail}>{state.message}</p>
            )}
          </section>
          <div className={styles.actions}>
              <div className={styles.secondaryActions}>
                <Button
                    appearance="transparent"
                    size="small"
                    icon={<Wrench16Regular />}
                    onClick={() => setDialog("repair")}
                    disabled={pending || !state?.can_repair}
                    title={
                      state?.backend_running ? t("repair_disabled") : t("repair")
                    }
                  >
                    {t("repair")}
                  </Button>
                {state?.can_stop && (
                  <Button
                    appearance="transparent"
                    size="small"
                    icon={<Stop16Regular />}
                    onClick={() => void act("launcher_stop")}
                    disabled={pending}
                  >
                    {t("stop")}
                  </Button>
                )}
                <Button
                  appearance="transparent"
                  size="small"
                  icon={<ArrowDownload16Regular />}
                  onClick={() => void act("download_today_launcher_log")}
                  disabled={pending}
                >
                  {t("export_log")}
                </Button>
                {(phase === "error" &&
                    state?.operation !== "check" &&
                    state?.operation !== "update") && (
                  <Button
                    appearance="transparent"
                    size="small"
                    icon={<ArrowLeft16Regular />}
                    onClick={() => void act("launcher_back")}
                    disabled={pending}
                  >
                    {t("back")}
                  </Button>
                )}
              </div>
              <div className={styles.launchStack}>
                {shownError && (
                  <button
                    type="button"
                    className={styles.errorSummary}
                    onClick={() => setErrorDialogOpen(true)}
                  >
                    <ErrorCircle16Regular aria-hidden="true" />
                    <span>{t("details")}</span>
                  </button>
                )}
                <div className={styles.launchAnchor}>
                <Button
                  appearance="primary"
                  size="large"
                  className={styles.primary}
                  onClick={handleMain}
                  disabled={pending || !canAct || !!bridgeError}
                  icon={
                    active ? (
                      reducedMotion ? (
                        <ArrowClockwise16Regular />
                      ) : (
                        <Spinner size="extra-small" />
                      )
                    ) : MainIcon ? (
                      <MainIcon />
                    ) : undefined
                  }
                >
                      {active ? t(phase) : t(mainLabel)}
                </Button>
                </div>
              </div>
            </div>
          </div>
        )}
      </main>
        </>
      )}
      {dialog && (
        <Confirm
          title={t(dialog === "repair" ? "repair_title" : "close_title")}
          body={t(dialog === "repair" ? "repair_body" : "close_body")}
          confirm={t(dialog === "repair" ? "repair_confirm" : "exit_confirm")}
          cancel={t("cancel")}
          pending={pending}
          onCancel={() => setDialog(null)}
          onConfirm={() =>
            void act(
              dialog === "repair"
                ? "launcher_repair"
                : "launcher_cancel_and_exit",
            )
          }
        />
      )}
      {shownError && errorDialogOpen && (
        <ErrorDialog
          title={errorTitle}
          advice={state?.error_hint && !connection ? state.error_hint : undefined}
          log={shownError}
          hint={t("need_log_help")}
          downloadLabel={t("download_error_log")}
          packingLabel={t("packing_log")}
          closeLabel={t("close")}
          onDownload={async () => {
            try {
              const target = await command<string | null>("prompt_log_archive_path");
              if (!target) return false;
              await command("download_log_archive", { target });
              return true;
            } catch {
              return false;
            }
          }}
          onClose={() => setErrorDialogOpen(false)}
        />
      )}
      {settingsOpen && (
        <SettingsDialog
          t={t}
          title={t("settings")}
          interfaceGroupLabel={t("settings_group_interface")}
          updateGroupLabel={t("settings_group_update")}
          sourcesGroupLabel={t("settings_group_sources")}
          startupGroupLabel={t("settings_group_startup")}
          sourceLabels={{ download: t("settings_download_source"), python: t("settings_python_source"), nodejs: t("settings_nodejs_source"), pypi: t("settings_pypi_source"),  auto: t("source_auto"), official: t("source_official"), cnb: t("source_cnb"), github: t("source_github"), nju: t("source_nju"), ustc: t("source_ustc"), npmmirror: t("source_npmmirror"), aliyun: t("source_aliyun"), astral: t("source_astral"), pypi_name: t("source_pypi"), tsinghua: t("source_tsinghua"), tencent: t("source_tencent"), huawei: t("source_huawei") }}
          platform={context.platform}
          languageLabel={t("settings_language")}
          autoLanguageLabel={t("lang_auto")}
          accentColorLabel={t("settings_accent_color")}
          defaultAccentColor={defaultAccentColor}
          customBackgroundImageLabel={t("settings_custom_background_image")}
          customBackgroundVideoLabel={t("settings_custom_background_video")}
          backgroundVideoStatus={videoFailed
            ? t("settings_background_video_failed")
            : customVideoSrc && !disableBackgroundVideo && (reducedMotion || systemReducedMotion)
              ? t("settings_background_video_paused")
              : undefined}
          selectFileLabel={t("settings_select_file")}
          clearLabel={t("settings_clear")}
          resetLabel={t("settings_reset")}
          applyLabel={t("settings_apply")}
          cancelLabel={t("cancel")}
          updateChannelLabel={t("settings_update_channel")}
          channelStableLabel={t("channel_stable")}
          channelCanaryLabel={t("channel_canary")}
          updateSourceLabel={t("settings_update_source")}
          updateSourceLabels={{
            auto: t("update_source_auto"),
            official: t("update_source_official"),
            github: t("update_source_github"),
            cloudflare: t("update_source_cloudflare"),
            cnb: t("update_source_cnb"),
            gitcode: t("update_source_gitcode"),
            mirrorchyan: t("update_source_mirror_chyan"),
          }}
          useMirrorChyanLabel={t("settings_use_mirror_chyan")}
          mirrorChyanCdkLabel={t("settings_mirror_chyan_cdk")}
          mirrorChyanCdkPlaceholder={t("settings_mirror_chyan_cdk_placeholder")}
          mirrorChyanWebsiteLabel={t("settings_mirror_chyan_website")}
          launchOnStartupLabel={t("settings_launch_on_startup")}
          autoStartServiceLabel={t("settings_auto_start_service")}
          keepWebviewOnTrayLabel={t("settings_keep_webview_tray")}
          reducedMotionLabel={t("settings_reduced_motion")}
          disableBackgroundVideoLabel={t("settings_disable_background_video")}
          preventSleepLabel={t("settings_prevent_sleep")}
          audioEnabledLabel={t("settings_audio")}
          skipUpdateLabel={t("settings_skip_update")}
          closeLabel={t("close")}
          unsupportedLabel={t("not_supported")}
          onLanguageChange={(locale) => {
            setLocaleOverride(locale);
            document.documentElement.lang = locale ?? context.locale;
          }}
          onReducedMotionChange={setReducedMotion}
          onAudioChange={setAudioEnabled}
          onDisableBackgroundVideoChange={setDisableBackgroundVideo}
          onCustomBackgroundImageChange={(path) => {
            // 图片也会复用保存路径；选中同格式新图片时强制刷新。
            setCustomBackgroundImage(({ revision }) => ({
              path,
              revision: Math.max(Date.now(), revision + 1),
            }));
          }}
          onCustomBackgroundVideoChange={(path) => {
            // 同格式文件共用保存路径，每次选择仍需重新加载媒体。
            setCustomBackgroundVideo(({ revision }) => ({
              path,
              revision: Math.max(Date.now(), revision + 1),
            }));
          }}
          onCheckNetwork={() => {
            setSettingsOpen(false);
            setNetworkCheckOpen(true);
          }}
          onClose={() => setSettingsOpen(false)}
        />
      )}
      {networkCheckOpen && (
        <NetworkDiagnosticsDialog t={t} onClose={() => setNetworkCheckOpen(false)} />
      )}
    </div>
  );
}

// 任务进行中：按钮内仅显示当前步骤名（progress.title），无百分比与
// uv/git 具体输出；取消阶段固定显示“正在取消”，避免残留旧步骤标题；
// 步骤切换时由 launchText 动画呈现淡入效果。
function LaunchActivity({
  t,
  state,
}: {
  t: ReturnType<typeof translator>;
  state: Snapshot | null;
}) {
  const text =
    state?.phase === "cancelling"
      ? t("cancelling")
      : state?.progress?.title ?? (state ? t(state.phase) : "");
  if (!text) return null;
  return (
    <span className={styles.launchText} key={text}>
      {text}
    </span>
  );
}
