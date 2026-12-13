//! Env-configured container update hook dispatcher (Watchtower, Portainer, or Generic HMAC).
//!
//! Security invariants:
//! - URL and token come strictly from environment variables (never UI-editable) and are
//!   always redacted in `Debug` output, logs, receipts, and error messages.
//! - Only `http` and `https` schemes are allowed; redirects are disabled (`Policy::none()`).
//! - Private Docker/LAN and loopback IPs are allowed, while cloud IMDS (`169.254.0.0/16`,
//!   `fd00:ec2::254`), IPv6 link-local (`fe80::/10`), unspecified (`0.0.0.0/8`, `::`),
//!   multicast, and broadcast addresses are strictly blocked on BOTH literal IPs and DNS
//!   resolution results (with resolved `SocketAddr`s pinned into the HTTP client to defeat
//!   DNS rebinding).
//! - Upstream response bodies are read & discarded up to 4 KiB and NEVER surfaced to the UI.

use std::fmt;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use mchub_models::{UpdateChannel, UpdateContainerHookKind, UpdateContainerHookSummary};
use reqwest::header::{HeaderName, HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use url::{Host, Url};

pub const HOOK_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
pub const HOOK_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const MAX_HOOK_RESPONSE_BYTES: usize = 4 * 1024;

#[derive(Clone, PartialEq, Eq)]
pub struct ContainerHookConfig {
    url: String,
    token: Option<String>,
    kind: UpdateContainerHookKind,
    target_host: String,
}

impl fmt::Debug for ContainerHookConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContainerHookConfig")
            .field("url", &"[REDACTED]")
            .field("token", &self.token.as_ref().map(|_| "[REDACTED]"))
            .field("kind", &self.kind)
            .field("target_host", &self.target_host)
            .field("token_configured", &self.token.is_some())
            .finish()
    }
}

impl ContainerHookConfig {
    pub fn parse_and_validate(
        raw_url: &str,
        token: Option<String>,
        kind: UpdateContainerHookKind,
    ) -> Result<Self, String> {
        let trimmed_url = raw_url.trim();
        if trimmed_url.is_empty() {
            return Err("MCHUB_UPDATE_CONTAINER_HOOK_URL must not be empty".to_string());
        }
        let parsed = Url::parse(trimmed_url)
            .map_err(|_| "MCHUB_UPDATE_CONTAINER_HOOK_URL is not a valid URL".to_string())?;
        match parsed.scheme() {
            "http" | "https" => {}
            other => {
                return Err(format!(
                    "MCHUB_UPDATE_CONTAINER_HOOK_URL must use http or https scheme (got '{other}')"
                ));
            }
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(
                "MCHUB_UPDATE_CONTAINER_HOOK_URL must not contain embedded credentials".to_string(),
            );
        }
        if parsed.fragment().is_some() {
            return Err(
                "MCHUB_UPDATE_CONTAINER_HOOK_URL must not contain a URL fragment".to_string(),
            );
        }
        let Some(host) = parsed.host() else {
            return Err("MCHUB_UPDATE_CONTAINER_HOOK_URL must include a host".to_string());
        };
        let target_host = match host {
            Host::Ipv4(v4) => {
                validate_hook_ip(IpAddr::V4(v4))?;
                match parsed.port() {
                    Some(port) => format!("{v4}:{port}"),
                    None => v4.to_string(),
                }
            }
            Host::Ipv6(v6) => {
                validate_hook_ip(IpAddr::V6(v6))?;
                match parsed.port() {
                    Some(port) => format!("[{v6}]:{port}"),
                    None => format!("[{v6}]"),
                }
            }
            Host::Domain(domain) => {
                let lower = domain.to_ascii_lowercase();
                if lower.is_empty() {
                    return Err("MCHUB_UPDATE_CONTAINER_HOOK_URL must include a host".to_string());
                }
                match parsed.port() {
                    Some(port) => format!("{lower}:{port}"),
                    None => lower,
                }
            }
        };

        let clean_token = token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        if let Some(ref tok) = clean_token {
            if tok.bytes().any(|b| b.is_ascii_control()) {
                return Err(
                    "MCHUB_UPDATE_CONTAINER_HOOK_TOKEN contains forbidden control characters"
                        .to_string(),
                );
            }
        }

        Ok(Self {
            url: parsed.as_str().to_string(),
            token: clean_token,
            kind,
            target_host,
        })
    }

    pub fn kind(&self) -> UpdateContainerHookKind {
        self.kind
    }

    pub fn target_host(&self) -> &str {
        &self.target_host
    }

    pub fn token_configured(&self) -> bool {
        self.token.is_some()
    }

    pub fn summary(&self) -> UpdateContainerHookSummary {
        UpdateContainerHookSummary {
            kind: self.kind,
            target_host: self.target_host.clone(),
            token_configured: self.token.is_some(),
        }
    }
}

/// Extract an IPv4 address embedded inside special IPv6 transition prefixes
/// (NAT64 `64:ff9b::/96`, local NAT64 `64:ff9b:1::/48`, 6to4 `2002::/16`, and
/// deprecated IPv4-compatible `::/96` excluding `::` and `::1`).
fn extract_embedded_ipv4(v6: Ipv6Addr) -> Option<std::net::Ipv4Addr> {
    let segs = v6.segments();
    let v4_from_pair = |hi: u16, lo: u16| {
        std::net::Ipv4Addr::new(
            (hi >> 8) as u8,
            (hi & 0xff) as u8,
            (lo >> 8) as u8,
            (lo & 0xff) as u8,
        )
    };
    // Well-known NAT64 prefix: 64:ff9b::/96
    if segs[0] == 0x0064
        && segs[1] == 0xff9b
        && segs[2] == 0
        && segs[3] == 0
        && segs[4] == 0
        && segs[5] == 0
    {
        return Some(v4_from_pair(segs[6], segs[7]));
    }
    // Local-use NAT64 prefix: 64:ff9b:1::/48
    if segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2] == 0x0001 {
        return Some(v4_from_pair(segs[6], segs[7]));
    }
    // 6to4 prefix: 2002::/16 (embedded IPv4 in bits 16..48)
    if segs[0] == 0x2002 {
        return Some(v4_from_pair(segs[1], segs[2]));
    }
    // IPv4-compatible IPv6: ::/96 (excluding :: and ::1)
    if segs[0..6] == [0, 0, 0, 0, 0, 0] && !v6.is_unspecified() && !v6.is_loopback() {
        return Some(v4_from_pair(segs[6], segs[7]));
    }
    None
}

/// Validates that a container hook IP address is safe to connect to.
///
/// Allows loopback (`127.0.0.1`, `::1`), private Docker/LAN ranges (`10.0.0.0/8`,
/// `172.16.0.0/12`, `192.168.0.0/16`), and routable addresses, while strictly blocking:
/// - Cloud IMDS / link-local IPv4: `169.254.0.0/16` (including `169.254.169.254`) and `100.100.100.200`
/// - IPv6 link-local: `fe80::/10`
/// - AWS IPv6 IMDS: `fd00:ec2::254` (`fd00:ec2::/32`)
/// - Unspecified (`0.0.0.0/8`, `::`), multicast (`224.0.0.0/4`, `ff00::/8`), broadcast (`255.255.255.255`)
/// - IPv4-mapped (`::ffff:`), NAT64 (`64:ff9b::/96`, `64:ff9b:1::/48`), 6to4 (`2002::/16`), and
///   IPv4-compatible (`::/96`) IPv6 equivalents of all blocked IPv4 ranges
pub fn validate_hook_ip(ip: IpAddr) -> Result<(), String> {
    let canonical = ip.to_canonical();
    match canonical {
        IpAddr::V4(v4) => {
            if v4.is_unspecified() || v4.octets()[0] == 0 {
                return Err(
                    "Container hook target IP is in blocked unspecified range (0.0.0.0/8)"
                        .to_string(),
                );
            }
            if v4.is_link_local() {
                return Err(
                    "Container hook target IP is in blocked link-local/IMDS range (169.254.0.0/16)"
                        .to_string(),
                );
            }
            if v4 == std::net::Ipv4Addr::new(100, 100, 100, 200) {
                return Err(
                    "Container hook target IP is a blocked cloud metadata address (100.100.100.200)"
                        .to_string(),
                );
            }
            if v4.is_multicast() {
                return Err("Container hook target IP is in blocked multicast range".to_string());
            }
            if v4.is_broadcast() {
                return Err("Container hook target IP is a blocked broadcast address".to_string());
            }
            Ok(())
        }
        IpAddr::V6(v6) => {
            if v6.is_unspecified() {
                return Err(
                    "Container hook target IP is a blocked unspecified IPv6 address (::)"
                        .to_string(),
                );
            }
            if v6.is_multicast() {
                return Err(
                    "Container hook target IP is in blocked IPv6 multicast range".to_string(),
                );
            }
            let segs = v6.segments();
            if (segs[0] & 0xffc0) == 0xfe80 {
                return Err(
                    "Container hook target IP is in blocked IPv6 link-local range (fe80::/10)"
                        .to_string(),
                );
            }
            let aws_imds_v6 = Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254);
            if v6 == aws_imds_v6 || (segs[0] == 0xfd00 && segs[1] == 0x0ec2) {
                return Err(
                    "Container hook target IP is in blocked AWS IPv6 IMDS range (fd00:ec2::/32)"
                        .to_string(),
                );
            }
            if let Some(embedded_v4) = extract_embedded_ipv4(v6) {
                validate_hook_ip(IpAddr::V4(embedded_v4))?;
            }
            Ok(())
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct GenericHookPayload {
    pub event: String,
    pub target_tag: String,
    pub target_version: String,
    pub current_version: String,
    pub channel: UpdateChannel,
    pub timestamp: String,
}

#[derive(Clone, Debug)]
pub struct ContainerHookDispatchRequest {
    pub target_tag: String,
    pub target_version: String,
    pub current_version: String,
    pub channel: UpdateChannel,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerHookDispatchOutcome {
    pub status_code: u16,
    pub bytes_discarded: usize,
}

#[derive(Debug)]
pub enum ContainerHookError {
    BlockedAddress(String),
    InvalidConfig(String),
    UpstreamRejected { status: u16, message: String },
    Transport(String),
}

impl fmt::Display for ContainerHookError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BlockedAddress(msg)
            | Self::InvalidConfig(msg)
            | Self::UpstreamRejected { message: msg, .. }
            | Self::Transport(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ContainerHookError {}

/// Computes `sha256=<hex>` RFC 2104 HMAC-SHA256 over `"{timestamp}.{body}"`.
pub fn compute_generic_hook_signature(token: &str, timestamp: &str, body: &[u8]) -> String {
    let mut msg = Vec::with_capacity(timestamp.len() + 1 + body.len());
    msg.extend_from_slice(timestamp.as_bytes());
    msg.push(b'.');
    msg.extend_from_slice(body);
    let mac = crate::crypto::hmac_sha256(token.as_bytes(), &msg);
    format!("sha256={}", hex::encode(mac))
}

async fn resolve_and_validate_addrs(
    url: &Url,
) -> Result<(Option<String>, Vec<SocketAddr>), ContainerHookError> {
    let port = url.port_or_known_default().ok_or_else(|| {
        ContainerHookError::InvalidConfig("Container hook URL has no port".into())
    })?;
    let Some(host) = url.host() else {
        return Err(ContainerHookError::InvalidConfig(
            "Container hook URL has no host".into(),
        ));
    };

    match host {
        Host::Ipv4(v4) => {
            validate_hook_ip(IpAddr::V4(v4)).map_err(ContainerHookError::BlockedAddress)?;
            Ok((None, vec![SocketAddr::new(IpAddr::V4(v4), port)]))
        }
        Host::Ipv6(v6) => {
            validate_hook_ip(IpAddr::V6(v6)).map_err(ContainerHookError::BlockedAddress)?;
            Ok((None, vec![SocketAddr::new(IpAddr::V6(v6), port)]))
        }
        Host::Domain(domain) => {
            let resolved: Vec<SocketAddr> = tokio::net::lookup_host((domain, port))
                .await
                .map_err(|_| {
                    ContainerHookError::Transport(format!(
                        "Failed to resolve container hook host '{domain}'"
                    ))
                })?
                .collect();
            if resolved.is_empty() {
                return Err(ContainerHookError::Transport(format!(
                    "Container hook host '{domain}' did not resolve to any IP address"
                )));
            }
            for addr in &resolved {
                validate_hook_ip(addr.ip()).map_err(ContainerHookError::BlockedAddress)?;
            }
            Ok((Some(domain.to_string()), resolved))
        }
    }
}

fn sanitize_hook_transport_error(err: reqwest::Error, cfg: &ContainerHookConfig) -> String {
    let mut msg = err.without_url().to_string();
    if !cfg.url.is_empty() {
        msg = msg.replace(&cfg.url, "[REDACTED]");
    }
    if let Some(ref token) = cfg.token {
        if !token.is_empty() {
            msg = msg.replace(token, "[REDACTED]");
        }
    }
    format!(
        "Container update hook request to {} failed: {msg}",
        cfg.target_host
    )
}

/// Dispatches the configured container update hook with SSRF/IMDS checks, DNS pinning,
/// no redirects, a 10s timeout, and a strict 4 KiB response discard cap.
pub async fn dispatch_container_hook(
    cfg: &ContainerHookConfig,
    req: &ContainerHookDispatchRequest,
) -> Result<ContainerHookDispatchOutcome, ContainerHookError> {
    let parsed = Url::parse(&cfg.url)
        .map_err(|_| ContainerHookError::InvalidConfig("Invalid container hook URL".into()))?;
    let (domain_opt, pinned_addrs) = resolve_and_validate_addrs(&parsed).await?;

    let mut client_builder = reqwest::Client::builder()
        .connect_timeout(HOOK_CONNECT_TIMEOUT)
        .timeout(HOOK_REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .user_agent(format!("McHub/{}", env!("MCHUB_EFFECTIVE_VERSION")));

    if let Some(ref domain) = domain_opt {
        client_builder = client_builder.resolve_to_addrs(domain, &pinned_addrs);
    }

    let client = client_builder
        .build()
        .map_err(|err| ContainerHookError::Transport(sanitize_hook_transport_error(err, cfg)))?;

    let mut request_builder = client.post(parsed);
    match cfg.kind {
        UpdateContainerHookKind::Watchtower => {
            if let Some(ref token) = cfg.token {
                let mut val = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| {
                    ContainerHookError::InvalidConfig(
                        "Container hook token contains invalid header characters".into(),
                    )
                })?;
                val.set_sensitive(true);
                request_builder = request_builder.header(AUTHORIZATION, val);
            }
        }
        UpdateContainerHookKind::Portainer => {
            if let Some(ref token) = cfg.token {
                let mut val = HeaderValue::from_str(token).map_err(|_| {
                    ContainerHookError::InvalidConfig(
                        "Container hook token contains invalid header characters".into(),
                    )
                })?;
                val.set_sensitive(true);
                request_builder = request_builder.header(HeaderName::from_static("x-api-key"), val);
            }
        }
        UpdateContainerHookKind::Generic => {
            let timestamp = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
            let payload = GenericHookPayload {
                event: "update_requested".to_string(),
                target_tag: req.target_tag.clone(),
                target_version: req.target_version.clone(),
                current_version: req.current_version.clone(),
                channel: req.channel,
                timestamp: timestamp.clone(),
            };
            let body = serde_json::to_vec(&payload).map_err(|err| {
                ContainerHookError::InvalidConfig(format!(
                    "Failed to serialize generic hook payload: {err}"
                ))
            })?;
            let ts_header = HeaderValue::from_str(&timestamp).map_err(|_| {
                ContainerHookError::InvalidConfig("Invalid timestamp header value".into())
            })?;
            request_builder = request_builder
                .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
                .header(HeaderName::from_static("x-mchub-timestamp"), ts_header);
            if let Some(ref token) = cfg.token {
                let sig = compute_generic_hook_signature(token, &timestamp, &body);
                let mut sig_val = HeaderValue::from_str(&sig).map_err(|_| {
                    ContainerHookError::InvalidConfig("Invalid signature header value".into())
                })?;
                sig_val.set_sensitive(true);
                request_builder = request_builder
                    .header(HeaderName::from_static("x-mchub-signature-256"), sig_val);
            }
            request_builder = request_builder.body(body);
        }
    }

    let mut resp = request_builder
        .send()
        .await
        .map_err(|err| ContainerHookError::Transport(sanitize_hook_transport_error(err, cfg)))?;

    let status = resp.status();
    let status_code = status.as_u16();

    // Read & discard at most MAX_HOOK_RESPONSE_BYTES (4 KiB); NEVER surface body to UI/logs.
    let mut bytes_discarded: usize = 0;
    while bytes_discarded < MAX_HOOK_RESPONSE_BYTES {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                let remaining = MAX_HOOK_RESPONSE_BYTES - bytes_discarded;
                bytes_discarded += chunk.len().min(remaining);
                if chunk.len() >= remaining {
                    break;
                }
            }
            Ok(None) | Err(_) => break,
        }
    }
    drop(resp);

    if status.is_redirection() {
        return Err(ContainerHookError::UpstreamRejected {
            status: status_code,
            message: format!(
                "Container update hook at {} returned HTTP {status_code} redirect (redirects are disabled).",
                cfg.target_host
            ),
        });
    }
    if !status.is_success() {
        return Err(ContainerHookError::UpstreamRejected {
            status: status_code,
            message: format!(
                "Container update hook at {} rejected request with HTTP {status_code}.",
                cfg.target_host
            ),
        });
    }

    Ok(ContainerHookDispatchOutcome {
        status_code,
        bytes_discarded,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn ip_policy_blocks_imds_link_local_multicast_unspecified_and_allows_lan_docker() {
        // Allowed: loopback, Docker bridge, RFC 1918 LAN, public
        for allowed in [
            "127.0.0.1",
            "::1",
            "10.0.0.5",
            "172.17.0.2",
            "172.31.255.254",
            "192.168.1.50",
            "fd12:3456:789a::1",
            "1.1.1.1",
        ] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(
                validate_hook_ip(ip).is_ok(),
                "expected {allowed} to be allowed"
            );
        }

        // Blocked: IMDS v4/v6, link-local v4/v6, IPv4-mapped IMDS, unspecified, multicast, broadcast
        for blocked in [
            "169.254.169.254",
            "169.254.0.1",
            "169.254.255.254",
            "::ffff:169.254.169.254",
            "fe80::1",
            "febf::1234",
            "fd00:ec2::254",
            "100.100.100.200",
            "64:ff9b::a9fe:a9fe",
            "64:ff9b:1::a9fe:a9fe",
            "2002:a9fe:a9fe::1",
            "::a9fe:a9fe",
            "64:ff9b::6464:64c8",
            "0.0.0.0",
            "0.1.2.3",
            "::",
            "224.0.0.1",
            "ff02::1",
            "255.255.255.255",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(
                validate_hook_ip(ip).is_err(),
                "expected {blocked} to be blocked"
            );
        }

        assert!(validate_hook_ip(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))).is_err());
    }

    #[test]
    fn config_parse_rejects_bad_schemes_imds_and_redacts_debug() {
        assert!(ContainerHookConfig::parse_and_validate(
            "http://169.254.169.254/latest/meta-data/",
            None,
            UpdateContainerHookKind::Generic,
        )
        .is_err());
        assert!(ContainerHookConfig::parse_and_validate(
            "http://[fe80::1]:8080/update",
            None,
            UpdateContainerHookKind::Watchtower,
        )
        .is_err());
        assert!(ContainerHookConfig::parse_and_validate(
            "file:///etc/passwd",
            None,
            UpdateContainerHookKind::Generic,
        )
        .is_err());
        assert!(ContainerHookConfig::parse_and_validate(
            "http://user:pass@watchtower:8080/v1/update",
            None,
            UpdateContainerHookKind::Watchtower,
        )
        .is_err());

        let cfg = ContainerHookConfig::parse_and_validate(
            "http://watchtower:8080/v1/update?secret-path=xyz",
            Some("super-secret-hook-token-999".to_string()),
            UpdateContainerHookKind::Watchtower,
        )
        .expect("valid docker service hook");

        assert_eq!(cfg.target_host(), "watchtower:8080");
        assert!(cfg.token_configured());
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("secret-path"));
        assert!(!dbg.contains("super-secret-hook-token-999"));
        assert!(!dbg.contains("/v1/update"));
        assert!(dbg.contains("watchtower:8080"));
        assert!(dbg.contains("[REDACTED]"));

        let summary = cfg.summary();
        assert_eq!(summary.target_host, "watchtower:8080");
        assert_eq!(summary.kind, UpdateContainerHookKind::Watchtower);
        assert!(summary.token_configured);
    }

    #[test]
    fn generic_hook_hmac_signature_matches_rfc2104_format() {
        let sig = compute_generic_hook_signature(
            "hook-secret-token",
            "2026-12-13T01:32:03Z",
            br#"{"event":"update_requested"}"#,
        );
        assert!(sig.starts_with("sha256="));
        assert_eq!(sig.len(), 7 + 64);
        let sig_same = compute_generic_hook_signature(
            "hook-secret-token",
            "2026-12-13T01:32:03Z",
            br#"{"event":"update_requested"}"#,
        );
        let sig_diff = compute_generic_hook_signature(
            "wrong-token",
            "2026-12-13T01:32:03Z",
            br#"{"event":"update_requested"}"#,
        );
        assert_eq!(sig, sig_same);
        assert_ne!(sig, sig_diff);
    }
}
