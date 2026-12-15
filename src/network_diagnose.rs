//! 启动器设置页的「检查网络」诊断：先确认互联网可用性，再检查 DNS 解析与关键 HTTPS 服务。
//!
//! 前端按步骤顺序逐项调用：先取检查计划，再逐条执行，每步独立超时，
//! 便于弹窗逐步展示进度。DNS 结果会识别私有/保留地址（常见于 DNS 污染或劫持），
//! 不会被误判为「解析正常」。结果只返回脱敏后的主机、地址、HTTP 状态、耗时
//! 与错误原因，不包含任何凭据或带令牌的下载地址。

use serde::Serialize;
use std::{
    net::{IpAddr, Ipv4Addr, ToSocketAddrs},
    sync::mpsc,
    time::{Duration, Instant},
};
use tracing::warn;

/// 单个 DNS 解析检查的最长等待时间。
const DNS_TIMEOUT: Duration = Duration::from_secs(3);
/// 单个 HTTPS 探测/连通性检查的总时限。
const CONNECTIVITY_TIMEOUT: Duration = Duration::from_secs(5);

/// 互联网可用性参考站点：先于业务服务检查，判断设备是否真的能上网。
/// 使用 HTTPS 而非 ICMP：ICMP 常被防火墙丢弃，且 Windows 下需要额外权限。
struct InternetProbe {
    id: &'static str,
    url: &'static str,
}

const INTERNET_PROBES: &[InternetProbe] = &[
    InternetProbe {
        id: "baidu",
        url: "https://www.baidu.com/",
    },
    InternetProbe {
        id: "google",
        url: "https://www.google.com/",
    },
];

#[derive(Clone, Copy)]
struct DnsTarget {
    id: &'static str,
    host: &'static str,
}

const DNS_TARGETS: &[DnsTarget] = &[
    DnsTarget {
        id: "official_update",
        host: "launcher-api.azurpilot.com",
    },
    DnsTarget {
        id: "cn_update",
        host: "launcher-api.cn.azurpilot.com",
    },
    DnsTarget {
        id: "mirror_chyan",
        host: "mirrorchyan.com",
    },
    DnsTarget {
        id: "github",
        host: "github.com",
    },
    DnsTarget {
        id: "cnb",
        host: "cnb.cool",
    },
    DnsTarget {
        id: "gitcode",
        host: "gitcode.com",
    },
];

#[derive(Clone, Copy)]
struct ConnectivityTarget {
    id: &'static str,
    url: &'static str,
}

const CONNECTIVITY_TARGETS: &[ConnectivityTarget] = &[
    ConnectivityTarget {
        id: "official_update",
        url: "https://launcher-api.azurpilot.com/updata/stable.json",
    },
    ConnectivityTarget {
        id: "cn_update",
        url: "https://launcher-api.cn.azurpilot.com/updata/stable.json",
    },
    ConnectivityTarget {
        id: "mirror_chyan",
        url: "https://mirrorchyan.com/",
    },
    ConnectivityTarget {
        id: "github",
        url: "https://github.com/",
    },
    ConnectivityTarget {
        id: "cnb",
        url: "https://cnb.cool/",
    },
    ConnectivityTarget {
        id: "gitcode",
        url: "https://gitcode.com/",
    },
];

/// 互联网可用性步骤中单个站点的探测结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InternetProbeResult {
    pub id: &'static str,
    pub ok: bool,
    pub duration_ms: u64,
    pub status: Option<u16>,
    pub error: Option<String>,
}

/// 检查计划中的单个步骤：前端按顺序逐项请求结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DiagnosticStep {
    /// `internet`、`dns` 或 `connectivity`。
    pub kind: &'static str,
    pub id: &'static str,
    /// 互联网步骤为说明文字，DNS 步骤为主机名，连通性步骤为完整 HTTPS 地址。
    pub target: &'static str,
}

/// 单个步骤的执行结果，字段与前端 camelCase 对齐。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DiagnosticStepResult {
    pub kind: &'static str,
    pub id: &'static str,
    pub target: &'static str,
    pub ok: bool,
    pub duration_ms: u64,
    pub error: Option<String>,
    /// DNS 步骤解析到的地址列表。
    pub addresses: Vec<String>,
    /// 连通性步骤收到的 HTTP 状态码。
    pub status: Option<u16>,
    /// 仅互联网步骤：百度、Google 各自的探测结果。
    #[serde(default)]
    pub probes: Vec<InternetProbeResult>,
    /// 异常标记：目前用于 DNS 返回私有/保留地址（疑似污染），供前端给出针对性建议。
    #[serde(default)]
    pub flag: Option<&'static str>,
}

/// 生成检查计划：先测互联网可用性，再 DNS 解析，最后服务连通性。
fn diagnostic_plan() -> Vec<DiagnosticStep> {
    let internet = std::iter::once(DiagnosticStep {
        kind: "internet",
        id: "internet",
        target: "Baidu / Google",
    });
    let dns = DNS_TARGETS.iter().map(|target| DiagnosticStep {
        kind: "dns",
        id: target.id,
        target: target.host,
    });
    let connectivity = CONNECTIVITY_TARGETS.iter().map(|target| DiagnosticStep {
        kind: "connectivity",
        id: target.id,
        target: target.url,
    });
    internet.chain(dns).chain(connectivity).collect()
}

/// Tauri 命令：返回检查步骤列表，供弹窗按顺序渲染与执行。
#[tauri::command]
pub(crate) fn network_diagnose_plan(
    window: tauri::WebviewWindow,
) -> std::result::Result<Vec<DiagnosticStep>, String> {
    crate::launcher::authorize(&window, true)?;
    Ok(diagnostic_plan())
}

/// 校验步骤类型与目标，未知值直接拒绝。
fn validate_step(kind: &str, id: &str) -> std::result::Result<(), String> {
    match kind {
        "internet" if id == "internet" => Ok(()),
        "dns" if DNS_TARGETS.iter().any(|target| target.id == id) => Ok(()),
        "connectivity" if CONNECTIVITY_TARGETS.iter().any(|target| target.id == id) => Ok(()),
        "internet" | "dns" | "connectivity" => Err(format!("Unknown {kind} diagnostic target: {id}")),
        other => Err(format!("Unknown diagnostic step kind: {other}")),
    }
}

/// Tauri 命令：执行单个检查步骤；未知类型或目标返回错误。
#[tauri::command]
pub(crate) async fn network_diagnose_step(
    window: tauri::WebviewWindow,
    kind: String,
    id: String,
) -> std::result::Result<DiagnosticStepResult, String> {
    crate::launcher::authorize(&window, true)?;
    validate_step(&kind, &id)?;
    // DNS 解析使用阻塞式系统解析器，留在阻塞线程池；HTTPS 探测用异步 reqwest。
    match kind.as_str() {
        "dns" => {
            let target = DNS_TARGETS
                .iter()
                .find(|target| target.id == id)
                .ok_or_else(|| format!("Unknown DNS diagnostic target: {id}"))?
                .clone();
            Ok(tauri::async_runtime::spawn_blocking(move || check_dns(&target))
                .await
                .map_err(|error| error.to_string())?)
        }
        "internet" => {
            if id != "internet" {
                return Err(format!("Unknown internet diagnostic target: {id}"));
            }
            Ok(check_internet().await)
        }
        "connectivity" => {
            let target = CONNECTIVITY_TARGETS
                .iter()
                .find(|target| target.id == id)
                .ok_or_else(|| format!("Unknown connectivity diagnostic target: {id}"))?
                .clone();
            Ok(check_connectivity(&target).await)
        }
        other => Err(format!("Unknown diagnostic step kind: {other}")),
    }
}

/// 诊断必须使用朴素的标准 TLS 客户端，不能复用 `http_client::Client`。
/// 后者为更新下载设计：QUIC 优先、TCP 上先做分片 TLS 规避 SNI，握手被拒后
/// 要等约 3 秒才回退标准 TLS；诊断的 5 秒预算会被这次回退吃光，导致百度等
/// 正常可达的站点也被误判为超时。诊断用 reqwest 原生客户端走系统 TLS 与
/// 系统代理，才能反映浏览器的真实连通性。
fn build_client(timeout: Duration) -> std::result::Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(timeout)
        .connect_timeout(CONNECTIVITY_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| {
            warn!("Unable to create network diagnostic client: {error:#}");
            "Unable to initialize the HTTPS client".to_string()
        })
}

/// 网络诊断的「通过」只代表链路可达并完成一次 HTTP 交互，不代表业务状态正常。
/// 收到任何合法 HTTP 状态码（含 3xx 重定向、4xx、5xx）都说明 TLS 握手与
/// 数据传输成功；只有连接失败、超时、读取响应失败才算网络异常。
/// 例如 `https://mirrorchyan.com/` 返回 307 重定向是正常应答，不能标红。
fn http_status_is_reachable(status: u16) -> bool {
    (100..600).contains(&status)
}

/// 实际发送 HTTPS GET 并读取少量响应体，确认不只是建连成功，数据也能传输。
async fn http_probe(
    client: &reqwest::Client,
    url: &str,
    timeout: Duration,
) -> (bool, Option<u16>, Option<String>) {
    match client.get(url).timeout(timeout).send().await {
        Ok(mut response) => {
            let status = response.status();
            if let Err(error) = response.chunk().await {
                return (false, Some(status.as_u16()), Some(error.to_string()));
            }
            let code = status.as_u16();
            if http_status_is_reachable(code) {
                (true, Some(code), None)
            } else {
                (
                    false,
                    Some(code),
                    Some(
                        t!(
                            "launcher.settings_network_http_status",
                            status = code.to_string()
                        )
                        .to_string(),
                    ),
                )
            }
        }
        Err(error) => (false, None, Some(format!("{error:#}"))),
    }
}

/// 第一步：百度与 Google 任一可达即认为设备能上网。
/// Google 在部分地区长期不可达，因此两个站点分别展示，单站点失败不算整体失败。
async fn check_internet() -> DiagnosticStepResult {
    let started = Instant::now();
    let client = match build_client(CONNECTIVITY_TIMEOUT) {
        Ok(client) => client,
        Err(error) => {
            return DiagnosticStepResult {
                kind: "internet",
                id: "internet",
                target: "Baidu / Google",
                ok: false,
                duration_ms: elapsed_ms(started),
                error: Some(error),
                addresses: Vec::new(),
                status: None,
                probes: Vec::new(),
                flag: None,
            };
        }
    };
    let mut probes = Vec::with_capacity(INTERNET_PROBES.len());
    for target in INTERNET_PROBES {
        let probe_started = Instant::now();
        let (ok, status, error) = http_probe(&client, target.url, CONNECTIVITY_TIMEOUT).await;
        probes.push(InternetProbeResult {
            id: target.id,
            ok,
            duration_ms: elapsed_ms(probe_started),
            status,
            error,
        });
    }
    let ok = probes.iter().any(|probe| probe.ok);
    DiagnosticStepResult {
        kind: "internet",
        id: "internet",
        target: "Baidu / Google",
        ok,
        duration_ms: elapsed_ms(started),
        error: if ok {
            None
        } else {
            Some(t!("launcher.settings_network_internet_all_failed").to_string())
        },
        addresses: Vec::new(),
        status: None,
        probes,
        flag: None,
    }
}

fn check_dns(target: &DnsTarget) -> DiagnosticStepResult {
    let started = Instant::now();
    // 系统解析器可能阻塞较久：放到独立线程并设置等待上限。
    let (sender, receiver) = mpsc::channel();
    let host = target.host;
    std::thread::spawn(move || {
        let result = (host, 443u16)
            .to_socket_addrs()
            .map(|addresses| {
                let mut unique = Vec::new();
                for address in addresses {
                    let ip = address.ip().to_string();
                    if !unique.contains(&ip) {
                        unique.push(ip);
                    }
                }
                unique
            })
            .map_err(|error| error.to_string());
        let _ = sender.send(result);
    });
    let (mut ok, addresses, error, mut flag) = match receiver.recv_timeout(DNS_TIMEOUT) {
        Ok(Ok(addresses)) if !addresses.is_empty() => (true, addresses, None, None),
        Ok(Ok(_)) => (
            false,
            Vec::new(),
            Some(t!("launcher.settings_network_dns_empty").to_string()),
            None,
        ),
        Ok(Err(error)) => (false, Vec::new(), Some(error), None),
        Err(_) => (
            false,
            Vec::new(),
            Some(t!("launcher.settings_network_dns_timeout").to_string()),
            None,
        ),
    };
    // 公共域名不应解析到私有/保留地址；出现即视为异常，避免污染被当作「解析正常」。
    let suspicious: Vec<_> = addresses
        .iter()
        .filter(|address| is_suspicious_dns_address(address))
        .cloned()
        .collect();
    let error = if suspicious.is_empty() {
        error
    } else {
        ok = false;
        flag = Some("pollution");
        Some(
            t!(
                "launcher.settings_network_dns_pollution",
                addresses = suspicious.join(" · ")
            )
            .to_string(),
        )
    };
    DiagnosticStepResult {
        kind: "dns",
        id: target.id,
        target: target.host,
        ok,
        duration_ms: elapsed_ms(started),
        error,
        addresses,
        status: None,
        probes: Vec::new(),
        flag,
    }
}

/// 判断 DNS 返回的地址是否属于私有/保留段（正常公共域名不应解析到这些地址）。
fn is_suspicious_dns_address(address: &str) -> bool {
    match address.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => is_suspicious_ipv4(ip),
        Ok(IpAddr::V6(ip)) => {
            let segments = ip.segments();
            ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_multicast()
                // fc00::/7 唯一本地地址
                || segments[0] & 0xfe00 == 0xfc00
                // fe80::/10 链路本地地址
                || segments[0] & 0xffc0 == 0xfe80
                // 2001:db8::/32 文档地址
                || (segments[0] == 0x2001 && segments[1] == 0x0db8)
                || ip.to_ipv4_mapped().is_some_and(is_suspicious_ipv4)
        }
        // 非 IP 字符串不是有效解析结果。
        Err(_) => true,
    }
}

fn is_suspicious_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        // 100.64.0.0/10 运营商级 NAT
        || (a == 100 && (64..=127).contains(&b))
        // 0.0.0.0/8、240.0.0.0/4（含 255.255.255.255）
        || a == 0
        || a >= 240
        // 192.0.0.0/24、192.0.2.0/24 保留/文档地址
        || (a == 192 && b == 0 && (c == 0 || c == 2))
        // 198.18.0.0/15 基准测试、198.51.100.0/24 文档地址
        || (a == 198 && ((b == 18 || b == 19) || (b == 51 && c == 100)))
        // 203.0.113.0/24 文档地址
        || (a == 203 && b == 0 && c == 113)
}

async fn check_connectivity(target: &ConnectivityTarget) -> DiagnosticStepResult {
    let started = Instant::now();
    let client = match build_client(CONNECTIVITY_TIMEOUT) {
        Ok(client) => client,
        Err(error) => {
            return DiagnosticStepResult {
                kind: "connectivity",
                id: target.id,
                target: target.url,
                ok: false,
                duration_ms: elapsed_ms(started),
                error: Some(error),
                addresses: Vec::new(),
                status: None,
                probes: Vec::new(),
                flag: None,
            };
        }
    };
    let (ok, status, error) = http_probe(&client, target.url, CONNECTIVITY_TIMEOUT).await;
    DiagnosticStepResult {
        kind: "connectivity",
        id: target.id,
        target: target.url,
        ok,
        duration_ms: elapsed_ms(started),
        error,
        addresses: Vec::new(),
        status,
        probes: Vec::new(),
        flag: None,
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_checks_internet_then_dns_then_connectivity() {
        let plan = diagnostic_plan();
        assert_eq!(plan[0].kind, "internet");
        assert_eq!(plan[0].id, "internet");
        let dns: Vec<_> = plan.iter().filter(|step| step.kind == "dns").collect();
        let connectivity: Vec<_> = plan
            .iter()
            .filter(|step| step.kind == "connectivity")
            .collect();
        assert_eq!(dns.len(), DNS_TARGETS.len());
        assert_eq!(connectivity.len(), CONNECTIVITY_TARGETS.len());
        assert_eq!(plan.len(), 1 + dns.len() + connectivity.len());
        assert!(plan[1..=dns.len()]
            .iter()
            .all(|step| step.kind == "dns"));
        assert!(plan[1 + dns.len()..]
            .iter()
            .all(|step| step.kind == "connectivity"));
        let dns_ids: Vec<_> = dns.iter().map(|step| step.id).collect();
        let connectivity_ids: Vec<_> = connectivity.iter().map(|step| step.id).collect();
        assert_eq!(dns_ids, connectivity_ids);
        for step in connectivity {
            assert!(step.target.starts_with("https://"));
        }
        assert_eq!(INTERNET_PROBES.len(), 2);
        assert_eq!(INTERNET_PROBES[0].id, "baidu");
        assert_eq!(INTERNET_PROBES[1].id, "google");
    }

    #[test]
    fn step_result_serializes_camel_case_fields() {
        let result = DiagnosticStepResult {
            kind: "dns",
            id: "github",
            target: "github.com",
            ok: true,
            duration_ms: 12,
            error: None,
            addresses: vec!["20.205.243.166".to_string()],
            status: None,
            probes: Vec::new(),
            flag: None,
        };
        let value = serde_json::to_value(&result).unwrap();
        assert_eq!(value["kind"], "dns");
        assert_eq!(value["durationMs"], 12);
        assert_eq!(value["addresses"][0], "20.205.243.166");
        assert!(value.get("duration_ms").is_none());
        let plan = serde_json::to_value(diagnostic_plan()).unwrap();
        assert_eq!(plan[0]["kind"], "internet");
        assert_eq!(plan[1]["kind"], "dns");
        assert_eq!(plan[1]["target"], "launcher-api.azurpilot.com");
    }

    #[test]
    fn dns_pollution_detects_private_and_reserved_addresses() {
        for address in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "0.0.0.0",
            "169.254.1.1",
            "100.64.0.1",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "::1",
            "fd00::1",
            "fe80::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
            "not-an-ip",
        ] {
            assert!(
                is_suspicious_dns_address(address),
                "{address} should be treated as suspicious"
            );
        }
        for address in ["20.205.243.166", "1.1.1.1", "2606:4700:4700::1111"] {
            assert!(
                !is_suspicious_dns_address(address),
                "{address} should be treated as a normal public address"
            );
        }
    }

    #[test]
    fn http_redirects_and_client_errors_are_reachable_responses() {
        // 收到 HTTP 应答就说明链路通畅，3xx/4xx/5xx 是服务端状态而非网络故障。
        for status in [200, 301, 302, 307, 308, 400, 403, 404, 429, 500, 503] {
            assert!(
                http_status_is_reachable(status),
                "HTTP {status} is a reachable response"
            );
        }
        // 非 HTTP 状态码不会由 reqwest 返回，仅作边界保护。
        assert!(!http_status_is_reachable(99));
        assert!(!http_status_is_reachable(600));
    }

    #[test]
    fn unknown_step_kind_and_target_are_rejected() {
        assert!(validate_step("ping", "github").is_err());
        assert!(validate_step("internet", "unknown").is_err());
        assert!(validate_step("dns", "unknown").is_err());
        assert!(validate_step("connectivity", "unknown").is_err());
        assert!(validate_step("internet", "internet").is_ok());
        assert!(validate_step("dns", "github").is_ok());
        assert!(validate_step("connectivity", "github").is_ok());
    }
}
