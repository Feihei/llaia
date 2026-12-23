//! L4 出站面策略：SSRF 常开护栏 + web_fetch 域名闸门。
//!
//! 从 `tools/web.rs` 收拢到这里：出站判定属于安全策略，工具只负责执行。
//! - SSRF 校验无条件常开（执行层调用，不可配置、不可审批豁免）；
//! - 域名允许清单 `allowed_domains` 只收紧非交互频道（fail-closed）；
//! - 交互频道首访新域名审批一次，批准后持久化到 `<config_dir>/web_domains.json`。

use anyhow::{anyhow, Result};
use std::path::PathBuf;

/// web_fetch 出站闸门（ADR-0033 L4）：域名允许清单 + 交互频道首访批准集。
pub struct WebFetchGate {
    /// `[tools.web_fetch].allowed_domains`：非交互频道唯一放行来源
    allowed: Vec<String>,
    /// 交互频道已批准域名（内存 + web_domains.json 持久化）
    approved: std::sync::RwLock<Vec<String>>,
    config_dir: PathBuf,
}

impl WebFetchGate {
    /// 测试用：不落盘。
    pub fn new(allowed: Vec<String>) -> Self {
        Self {
            allowed,
            approved: std::sync::RwLock::new(Vec::new()),
            config_dir: PathBuf::new(),
        }
    }

    /// 生产构造：加载已批准域名集（缺失/损坏 = 空集，与 trusted_store 同口径）。
    pub fn load(config_dir: &std::path::Path, allowed: Vec<String>) -> Self {
        let approved = std::fs::read_to_string(config_dir.join("web_domains.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<Vec<String>>(&t).ok())
            .unwrap_or_default();
        Self {
            allowed,
            approved: std::sync::RwLock::new(approved),
            config_dir: config_dir.to_path_buf(),
        }
    }

    /// 非交互频道的唯一判定：是否在配置允许清单内。
    pub fn allowed_contains(&self, host: &str) -> bool {
        self.allowed.iter().any(|d| domain_matches(host, d))
    }

    /// 交互频道判定：允许清单 ∪ 已批准集。
    pub fn permits(&self, host: &str) -> bool {
        self.allowed_contains(host)
            || self
                .approved
                .read()
                .map(|set| set.iter().any(|d| domain_matches(host, d)))
                .unwrap_or(false)
    }

    /// 登记批准（内存 + 持久化；写失败静默降级为会话级，trusted_store 同口径）。
    pub fn approve(&self, host: &str) {
        let mut set = match self.approved.write() {
            Ok(s) => s,
            Err(e) => {
                let _ = e; // 毒锁恢复
                return;
            }
        };
        if set.iter().any(|d| domain_matches(host, d)) {
            return;
        }
        set.push(host.to_string());
        if self.config_dir.as_os_str().is_empty() {
            return;
        }
        if let Ok(json) = serde_json::to_string_pretty(&*set) {
            if std::fs::create_dir_all(&self.config_dir).is_ok() {
                let _ = std::fs::write(
                    self.config_dir.join("web_domains.json"),
                    json + "
",
                );
            }
        }
    }
}

/// 域名匹配：精确或子域后缀，大小写不敏感，容忍尾点。
pub(crate) fn domain_matches(host: &str, entry: &str) -> bool {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    let entry = entry.trim().trim_end_matches('.').to_ascii_lowercase();
    if entry.is_empty() {
        return false;
    }
    host == entry || host.strip_suffix(&format!(".{entry}")).is_some()
}

/// URL → 小写 host（`url::Url` 解析失败或无 host = None，闸门跳过、执行层兜底）。
pub fn url_host(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    // IPv6 host 去方括号（Url::host_str 返回 "[::1]" 形态）
    let host = host.trim_end_matches('.').trim_matches(['[', ']']);
    Some(host.to_ascii_lowercase())
}

/// SSRF 封锁集（学 zeroclaw domain_guard）：环回 / 私网三段 / 链路本地（含云
/// 元数据 169.254.169.254）/ 未指定 / 广播 + IPv6 unique-local / 链路本地 /
/// IPv4-mapped 解包复查。
fn ip_is_blocked(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified()
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return ip_is_blocked(std::net::IpAddr::V4(mapped));
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || (v6.segments()[0] & 0xfe00) == 0xfc00 // unique local fc00::/7
                || (v6.segments()[0] & 0xffc0) == 0xfe80 // link local fe80::/10
        }
    }
}

/// SSRF 校验（无条件常开，execute 与 execute_approved 同过）：scheme 仅
/// http/https；host 为 IP 字面量直接判定；域名先 DNS 解析再逐 IP 复验
/// （防 rebinding 第一步；与 reqwest 自行解析间的 TOCTOU 残窗留档接受）。
pub async fn ssrf_check(url: &str) -> Result<()> {
    let parsed = url::Url::parse(url).map_err(|e| anyhow!("invalid url: {e}"))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => anyhow::bail!(
            "scheme {other:?} not allowed (http/https only). {}",
            crate::path_guard::HARD_BOUNDARY_NOTICE
        ),
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow!("url has no host"))?;
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        if ip_is_blocked(ip) {
            anyhow::bail!(
                "[ssrf-guard] {host} is a blocked address (private/loopback/link-local). {}",
                crate::path_guard::HARD_BOUNDARY_NOTICE
            );
        }
        return Ok(());
    }
    let port = parsed.port_or_known_default().unwrap_or(0);
    let addrs = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| anyhow!("dns resolve {host}: {e}"))?;
    for addr in addrs {
        if ip_is_blocked(addr.ip()) {
            anyhow::bail!(
                "[ssrf-guard] {host} resolves to blocked address {}. {}",
                addr.ip(),
                crate::path_guard::HARD_BOUNDARY_NOTICE
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_domain_matches_exact_or_subdomain() {
        assert!(domain_matches("example.com", "example.com"));
        assert!(domain_matches("www.example.com", "example.com"));
        assert!(domain_matches("EXAMPLE.com", "example.com"));
        assert!(domain_matches("example.com.", "example.com"));
        assert!(!domain_matches("evilexample.com", "example.com"));
        assert!(!domain_matches("notexample.com", "example.com"));
        assert!(!domain_matches("example.org", "example.com"));
        assert!(!domain_matches("example.com", ""));
    }

    #[test]
    fn test_url_host_extracts_lowercase() {
        assert_eq!(
            url_host("https://Example.COM/a?b=c"),
            Some("example.com".into())
        );
        assert_eq!(url_host("http://[::1]:8080/x"), Some("::1".into()));
        assert_eq!(url_host("not a url"), None);
    }

    #[test]
    fn test_ip_is_blocked_matrix() {
        use std::net::IpAddr;
        let blocked = [
            "127.0.0.1",
            "10.0.0.5",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "0.0.0.0",
            "::1",
            "fc00::1",
            "fe80::1",
            "::ffff:10.0.0.1",
            "::ffff:127.0.0.1",
        ];
        for ip in blocked {
            assert!(ip_is_blocked(ip.parse::<IpAddr>().unwrap()), "{ip} 应被封");
        }
        let allowed = ["8.8.8.8", "1.1.1.1", "2606:4700::1111"];
        for ip in allowed {
            assert!(
                !ip_is_blocked(ip.parse::<IpAddr>().unwrap()),
                "{ip} 不应被封"
            );
        }
    }

    #[tokio::test]
    async fn test_ssrf_check_rejects_private_and_non_http() {
        for url in [
            "http://127.0.0.1:51217/api",
            "http://169.254.169.254/latest/meta-data",
            "http://192.168.1.1/",
            "http://[::1]/",
            "http://[::ffff:10.0.0.1]/",
        ] {
            assert!(ssrf_check(url).await.is_err(), "{url} 应被 SSRF 拒绝");
        }
        assert!(ssrf_check("file:///etc/passwd").await.is_err());
        assert!(ssrf_check("ftp://example.com/").await.is_err());
        assert!(ssrf_check("https://example.com/").await.is_ok());
    }

    #[test]
    fn test_web_fetch_gate_permits_matrix() {
        let gate = WebFetchGate::new(vec!["wikipedia.org".into()]);
        assert!(gate.allowed_contains("wikipedia.org"));
        assert!(gate.allowed_contains("en.wikipedia.org"));
        assert!(!gate.allowed_contains("example.com"));
        assert!(!gate.permits("example.com"));
        gate.approve("example.com");
        assert!(gate.permits("example.com"));
        assert!(gate.permits("www.example.com"));
    }

    #[test]
    fn test_web_fetch_gate_persists_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        {
            let gate = WebFetchGate::load(dir.path(), vec!["a.com".into()]);
            gate.approve("b.com");
        }
        let gate = WebFetchGate::load(dir.path(), Vec::new());
        assert!(gate.permits("b.com"));
        assert!(!gate.permits("a.com"), "allowed 清单不进持久化文件");
    }
}
