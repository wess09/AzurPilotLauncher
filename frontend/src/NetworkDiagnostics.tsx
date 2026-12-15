import { useEffect, useRef, useState, type ReactNode } from "react";
import {
  CheckmarkCircle16Filled,
  ChevronDown16Regular,
  ChevronUp16Regular,
  Circle16Regular,
  ErrorCircle16Filled,
  PlugConnected16Regular,
  Warning16Filled,
} from "@fluentui/react-icons";
import {
  Button,
  Dialog,
  DialogActions,
  DialogBody,
  DialogContent,
  DialogSurface,
  DialogTitle,
  Spinner,
} from "@fluentui/react-components";
import { command } from "./bridge";
import type { Translator } from "./i18n";
import type { DiagnosticStep, DiagnosticStepResult } from "./types";
import { useInstantDialog } from "./useInstantDialog";
import styles from "./launcher.module.css";

const targetLabelKeys = {
  internet: "settings_network_target_internet",
  official_update: "settings_network_target_official_update",
  cn_update: "settings_network_target_cn_update",
  mirror_chyan: "settings_network_target_mirror_chyan",
  github: "settings_network_target_github",
  cnb: "settings_network_target_cnb",
  gitcode: "settings_network_target_gitcode",
} as const;

function targetLabel(t: Translator, id: string) {
  const key = targetLabelKeys[id as keyof typeof targetLabelKeys];
  return key ? t(key) : id;
}

const probeLabelKeys = {
  baidu: "settings_network_probe_baidu",
  google: "settings_network_probe_google",
} as const;

function probeLabel(t: Translator, id: string) {
  const key = probeLabelKeys[id as keyof typeof probeLabelKeys];
  return key ? t(key) : id;
}

const stepKey = (step: DiagnosticStep) => `${step.kind}:${step.id}`;

type RunPhase = "preparing" | "running" | "done" | "failed";
type StepState = "pending" | "running" | "ok" | "warning" | "fail";

// 设置页「检查网络」入口：设置里只放一行入口按钮。
// 检查弹窗由 App 顶层挂载，打开前先卸载设置弹窗，避免两层 modal 的焦点/无障碍冲突。
export function NetworkDiagnostics({
  t,
  onOpen,
}: {
  t: Translator;
  onOpen: () => void;
}) {
  return (
    <div className={styles.settingCard}>
      <span className={styles.settingCardIcon}>
        <PlugConnected16Regular />
      </span>
      <div className={styles.settingCardTitle}>
        {t("settings_network_check")}
        <div className={styles.settingCardStatus}>{t("settings_network_check_hint")}</div>
      </div>
      <div className={styles.settingCardControl}>
        <Button size="small" className={styles.settingActionMain} onClick={onOpen}>
          {t("settings_network_check_button")}
        </Button>
      </div>
    </div>
  );
}

// 独立检查弹窗：打开后先取检查计划，再逐项请求结果，每完成一步即时更新该行状态。
// 关闭弹窗会中止后续步骤（进行中的单步由后端超时兜底）。
export function NetworkDiagnosticsDialog({
  t,
  onClose,
}: {
  t: Translator;
  onClose: () => void;
}) {
  const [plan, setPlan] = useState<DiagnosticStep[]>([]);
  const [results, setResults] = useState<Record<string, DiagnosticStepResult>>({});
  const [activeKey, setActiveKey] = useState<string | null>(null);
  const [phase, setPhase] = useState<RunPhase>("preparing");
  const [error, setError] = useState("");
  const [showTech, setShowTech] = useState(false);
  // 每次开始/关闭自增，旧一轮循环在 await 返回后发现编号变化就停止更新状态。
  const runId = useRef(0);
  useInstantDialog();

  const start = async () => {
    const id = ++runId.current;
    setPhase("preparing");
    setError("");
    setResults({});
    setActiveKey(null);
    setPlan([]);
    let steps: DiagnosticStep[];
    try {
      steps = await command<DiagnosticStep[]>("network_diagnose_plan");
    } catch (cause) {
      if (runId.current !== id) return;
      setError(String(cause));
      setPhase("failed");
      return;
    }
    if (runId.current !== id) return;
    if (!Array.isArray(steps) || steps.length === 0) {
      setError(t("settings_network_plan_empty"));
      setPhase("failed");
      return;
    }
    setPlan(steps);
    setPhase("running");
    for (const step of steps) {
      if (runId.current !== id) return;
      setActiveKey(stepKey(step));
      let result: DiagnosticStepResult;
      try {
        result = await command<DiagnosticStepResult>("network_diagnose_step", {
          kind: step.kind,
          id: step.id,
        });
      } catch (cause) {
        // 单步调用失败也按“检查异常”展示，后续步骤继续执行。
        result = {
          kind: step.kind,
          id: step.id,
          target: step.target,
          ok: false,
          durationMs: 0,
          error: String(cause),
          addresses: [],
          status: null,
        };
      }
      if (runId.current !== id) return;
      setResults((previous) => ({ ...previous, [stepKey(step)]: result }));
    }
    if (runId.current !== id) return;
    setActiveKey(null);
    setPhase("done");
  };

  useEffect(() => {
    void start();
    return () => {
      runId.current += 1;
    };
    // 只在弹窗挂载时启动一轮；「重新检查」由按钮显式触发。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const total = plan.length;
  const done = plan.filter((step) => results[stepKey(step)]).length;
  const passed = Object.values(results).filter((result) => result.ok).length;
  const internetSteps = plan.filter((step) => step.kind === "internet");
  const dnsSteps = plan.filter((step) => step.kind === "dns");
  const connectivitySteps = plan.filter((step) => step.kind === "connectivity");
  const sectionPassed = (steps: DiagnosticStep[]) =>
    steps.filter((step) => results[stepKey(step)]?.ok).length;
  // Google 单独探测失败即视为国际互联网不可用，即使百度可达、整体检查通过也要警告。
  const googleUnreachable = internetSteps.some((step) =>
    results[stepKey(step)]?.probes?.some(
      (probe) => probe.id === "google" && !probe.ok,
    ),
  );

  return (
    <Dialog
      open
      modalType="alert"
      aria-labelledby="network-diagnostics-title"
      onOpenChange={(_event, data) => {
        if (!data.open) onClose();
      }}
    >
      <DialogSurface
        className={`${styles.dialog} ${styles.networkDialog}`}
        aria-labelledby="network-diagnostics-title"
      >
        <DialogBody>
          <DialogTitle id="network-diagnostics-title" className={styles.networkDialogTitle}>
            <span className={styles.networkDialogTitleIcon} aria-hidden="true">
              <PlugConnected16Regular />
            </span>
            {t("settings_network_check")}
          </DialogTitle>
          <DialogContent className={styles.networkDialogContent}>
            {phase === "preparing" && (
              <div className={styles.networkProgressRow} role="status" aria-live="polite">
                <Spinner size="extra-tiny" />
                <span>{t("settings_network_preparing")}</span>
              </div>
            )}
            {phase === "failed" && (
              <p role="alert" className={styles.networkErrorBox}>
                {error}
              </p>
            )}
            {(phase === "running" || phase === "done") && total > 0 && (
              <>
                {phase === "running" ? (
                  <div className={styles.networkProgress}>
                    <div className={styles.networkProgressRow} role="status" aria-live="polite">
                      <Spinner size="extra-tiny" />
                      <span>
                        {t("settings_network_progress", {
                          current: Math.min(done + 1, total),
                          total,
                        })}
                      </span>
                    </div>
                    <div className={styles.networkProgressTrack} aria-hidden="true">
                      <div
                        className={styles.networkProgressBar}
                        style={{ width: `${total ? (done / total) * 100 : 0}%` }}
                      />
                    </div>
                  </div>
                ) : (
                  <NetworkSummary
                    passed={passed}
                    total={total}
                    googleUnreachable={googleUnreachable}
                    t={t}
                  />
                )}
                <div className={styles.networkSections}>
                  {internetSteps.map((step) => (
                    <NetworkSection
                      key={stepKey(step)}
                      title={t("settings_network_internet_title")}
                      passed={sectionPassed([step])}
                      total={1}
                    >
                      <DiagnosticRow
                        step={step}
                        result={results[stepKey(step)]}
                        active={activeKey === stepKey(step)}
                        warning={googleUnreachable}
                        t={t}
                        showTech={showTech}
                      />
                    </NetworkSection>
                  ))}
                  <NetworkSection
                    title={t("settings_network_dns_title")}
                    passed={sectionPassed(dnsSteps)}
                    total={dnsSteps.length}
                  >
                    {dnsSteps.map((step) => (
                      <DiagnosticRow
                        key={stepKey(step)}
                        step={step}
                        result={results[stepKey(step)]}
                        active={activeKey === stepKey(step)}
                        t={t}
                        showTech={showTech}
                      />
                    ))}
                  </NetworkSection>
                  <NetworkSection
                    title={t("settings_network_connectivity_title")}
                    passed={sectionPassed(connectivitySteps)}
                    total={connectivitySteps.length}
                  >
                    {connectivitySteps.map((step) => (
                      <DiagnosticRow
                        key={stepKey(step)}
                        step={step}
                        result={results[stepKey(step)]}
                        active={activeKey === stepKey(step)}
                        t={t}
                        showTech={showTech}
                      />
                    ))}
                  </NetworkSection>
                </div>
                <div className={styles.networkFooter}>
                  <span className={styles.networkFooterCount}>
                    {t("settings_network_summary_detail", { ok: passed, total })}
                  </span>
                  {phase === "done" && (
                    <Button
                      size="small"
                      appearance="subtle"
                      icon={showTech ? <ChevronUp16Regular /> : <ChevronDown16Regular />}
                      onClick={() => setShowTech((value) => !value)}
                    >
                      {showTech
                        ? t("settings_network_details_hide")
                        : t("settings_network_details_show")}
                    </Button>
                  )}
                </div>
              </>
            )}
          </DialogContent>
          <DialogActions>
            {phase === "done" && (
              <Button onClick={() => void start()}>{t("settings_network_recheck")}</Button>
            )}
            <Button appearance="primary" onClick={onClose}>
              {t("settings_network_close")}
            </Button>
          </DialogActions>
        </DialogBody>
      </DialogSurface>
    </Dialog>
  );
}

function NetworkSummary({
  passed,
  total,
  googleUnreachable,
  t,
}: {
  passed: number;
  total: number;
  googleUnreachable: boolean;
  t: Translator;
}) {
  const failed = total - passed;
  const status = failed === 0 ? "ok" : passed === 0 ? "failed" : "partial";
  const summary =
    status === "ok"
      ? t("settings_network_summary_ok")
      : t("settings_network_summary_partial", { failed });
  const SummaryIcon =
    status === "ok"
      ? CheckmarkCircle16Filled
      : status === "partial"
        ? Warning16Filled
        : ErrorCircle16Filled;
  return (
    <div className={styles.networkResult} aria-live="polite">
      <div className={styles.networkSummary} data-status={status}>
        <span className={styles.networkSummaryIcon}>
          <SummaryIcon />
        </span>
        <div className={styles.networkSummaryBody}>
          <div className={styles.networkSummaryTitle}>{summary}</div>
        </div>
      </div>
      {googleUnreachable && (
        <div className={styles.networkIntlWarning} role="alert">
          <span className={styles.networkIntlWarningIcon} aria-hidden="true">
            <Warning16Filled />
          </span>
          <span className={styles.networkIntlWarningTitle}>
            {t("settings_network_international_warning")}
          </span>
        </div>
      )}
    </div>
  );
}

function NetworkSection({
  title,
  passed,
  total,
  children,
}: {
  title: string;
  passed: number;
  total: number;
  children: ReactNode;
}) {
  return (
    <div className={styles.networkSection}>
      <div className={styles.networkSectionHead}>
        <span>{title}</span>
        <span className={styles.networkSectionCount}>
          {passed}/{total}
        </span>
      </div>
      <ul className={styles.networkList}>{children}</ul>
    </div>
  );
}

function stepState(
  result: DiagnosticStepResult | undefined,
  active: boolean,
  warning: boolean,
): StepState {
  if (result) {
    if (!result.ok) return "fail";
    return warning ? "warning" : "ok";
  }
  return active ? "running" : "pending";
}

function DiagnosticRow({
  step,
  result,
  active,
  warning = false,
  t,
  showTech,
}: {
  step: DiagnosticStep;
  result: DiagnosticStepResult | undefined;
  active: boolean;
  warning?: boolean;
  t: Translator;
  showTech: boolean;
}) {
  const state = stepState(result, active, warning);
  const description = result
    ? step.kind === "internet"
      ? result.ok
        ? t("settings_network_internet_ok", {
            ok: result.probes?.filter((probe) => probe.ok).length ?? 0,
            total: result.probes?.length ?? 0,
          })
        : t("settings_network_internet_error", {
            error: result.error ?? "",
            ms: result.durationMs,
          })
      : step.kind === "dns"
        ? result.ok
          ? t("settings_network_dns_ok", { ms: result.durationMs })
          : result.error
            ? t("settings_network_dns_error", {
                error: result.error,
                ms: result.durationMs,
              })
            : t("settings_network_dns_failed", { ms: result.durationMs })
        : result.ok
          ? t("settings_network_connectivity_ok", {
              status: result.status ?? "",
              ms: result.durationMs,
            })
          : result.status != null
            ? t("settings_network_connectivity_status_failed", {
                status: result.status,
                ms: result.durationMs,
              })
            : result.error
              ? t("settings_network_connectivity_error", {
                  error: result.error,
                  ms: result.durationMs,
                })
              : t("settings_network_connectivity_failed", { ms: result.durationMs })
    : null;
  const statusText =
    state === "ok"
      ? t("settings_network_ok")
      : state === "warning"
        ? t("settings_network_warning")
        : state === "fail"
          ? t("settings_network_failed")
          : state === "running"
            ? t("settings_network_step_running")
            : t("settings_network_step_pending");
  return (
    <li className={styles.networkItem} data-state={state} aria-current={active ? "step" : undefined}>
      <span className={styles.networkItemIcon} data-state={state} aria-hidden="true">
        {state === "ok" ? (
          <CheckmarkCircle16Filled />
        ) : state === "warning" ? (
          <Warning16Filled />
        ) : state === "fail" ? (
          <ErrorCircle16Filled />
        ) : state === "running" ? (
          <Spinner size="extra-tiny" />
        ) : (
          <Circle16Regular />
        )}
      </span>
      <div className={styles.networkItemBody}>
        <div className={styles.networkItemMain}>
          <span className={styles.networkItemLabel}>{targetLabel(t, step.id)}</span>
          <span className={styles.networkItemStatus} data-state={state}>
            {statusText}
          </span>
        </div>
        {description && (
          <div className={styles.networkItemDesc} data-state={state}>
            {description}
          </div>
        )}
        {showTech && result && (
          <div className={styles.networkItemTech}>
            {step.kind === "internet" ? (
              <>
                {result.probes?.map((probe) => (
                  <div key={probe.id}>
                    <div>
                      {t("settings_network_probe_label", {
                        label: probeLabel(t, probe.id),
                        status: probe.status ?? "—",
                        ms: probe.durationMs,
                      })}
                    </div>
                    {probe.error && (
                      <div className={styles.networkTechError}>
                        {t("settings_network_tech_error", { error: probe.error })}
                      </div>
                    )}
                  </div>
                ))}
                {!result.ok && result.error && (
                  <div className={styles.networkTechError}>
                    {t("settings_network_tech_error", { error: result.error })}
                  </div>
                )}
              </>
            ) : step.kind === "dns" ? (
              <>
                <div>{t("settings_network_tech_host", { host: result.target })}</div>
                {result.addresses.length > 0 ? (
                  <div>
                    {t("settings_network_tech_addresses", {
                      addresses: result.addresses.join(" · "),
                    })}
                  </div>
                ) : null}
                {result.error && (
                  <div className={styles.networkTechError}>
                    {t("settings_network_tech_error", { error: result.error })}
                  </div>
                )}
              </>
            ) : (
              <>
                <div>{t("settings_network_tech_url", { url: result.target })}</div>
                {result.status != null && (
                  <div>
                    {t("settings_network_tech_status", { status: result.status })}
                  </div>
                )}
                {result.error && (
                  <div className={styles.networkTechError}>
                    {t("settings_network_tech_error", { error: result.error })}
                  </div>
                )}
              </>
            )}
          </div>
        )}
      </div>
    </li>
  );
}
