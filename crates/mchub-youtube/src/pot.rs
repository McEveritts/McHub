//! PO-token provider client (bgutil-ytdlp-pot-provider compatible HTTP API).
//!
//! Only `content_binding` and an optional `innertube_context` are ever sent:
//! never `proxy` or `disable_tls_verification`, so the provider cannot be
//! coerced into fetching through arbitrary proxies or without TLS checks.

use crate::error::YouTubeError;
use crate::util::read_text_limited;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::Duration;
use url::{Host, Url};

/// Tokens are considered stale this long before their stated expiry.
pub const POT_EXPIRY_MARGIN_MINS: i64 = 5;
/// TTL assumed when the provider omits `expiresAt`.
pub const POT_DEFAULT_TTL_HOURS: i64 = 6;
const MAX_POT_BODY: usize = 64 * 1024;
const MAX_CACHED_TOKENS: usize = 256;

/// `GET /ping` response.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct PotPing {
    #[serde(default)]
    pub server_uptime: Option<f64>,
    #[serde(default)]
    pub version: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PotResponse {
    #[serde(default)]
    po_token: Option<String>,
    #[serde(default)]
    expires_at: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

/// A minted token and its (margin-adjusted) cache deadline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PotToken {
    pub token: String,
    pub expires_at: DateTime<Utc>,
    pub use_until: DateTime<Utc>,
}

/// Client for a PO-token provider.
#[derive(Debug)]
pub struct PotClient {
    base: Url,
    http: reqwest::Client,
    cache: Mutex<HashMap<String, PotToken>>,
}

/// Whether a provider URL points at loopback.
pub fn is_loopback_url(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain(d)) => {
            d.eq_ignore_ascii_case("localhost")
                || d.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
        }
        None => false,
    }
}

fn is_plausible_token(raw: &str) -> bool {
    (16..=4096).contains(&raw.len())
        && raw.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'=' | b'%' | b'+' | b'/')
        })
}

impl PotClient {
    /// `base_url` like `http://127.0.0.1:4416`. Non-loopback hosts require `allow_remote`.
    pub fn new(base_url: &str, allow_remote: bool) -> Result<Self, YouTubeError> {
        let mut base = Url::parse(base_url.trim())
            .map_err(|e| YouTubeError::InvalidInput(format!("pot provider url: {e}")))?;
        if !matches!(base.scheme(), "http" | "https") {
            return Err(YouTubeError::InvalidInput(
                "pot provider url must be http(s)".into(),
            ));
        }
        if !base.username().is_empty() || base.password().is_some() {
            return Err(YouTubeError::InvalidInput(
                "pot provider url must not embed credentials".into(),
            ));
        }
        if !allow_remote && !is_loopback_url(&base) {
            return Err(YouTubeError::InvalidInput(
                "pot provider must be on loopback unless TUBE_POT_ALLOW_REMOTE=1".into(),
            ));
        }
        base.set_query(None);
        base.set_fragment(None);
        if !base.path().ends_with('/') {
            let path = format!("{}/", base.path());
            base.set_path(&path);
        }
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .connect_timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|e| YouTubeError::Network(format!("build pot client: {e}")))?;
        Ok(Self {
            base,
            http,
            cache: Mutex::new(HashMap::new()),
        })
    }

    pub fn base_url(&self) -> &Url {
        &self.base
    }

    fn endpoint(&self, path: &str) -> Result<Url, YouTubeError> {
        self.base
            .join(path)
            .map_err(|e| YouTubeError::InvalidInput(format!("pot endpoint: {e}")))
    }

    /// `GET {base}/ping`.
    pub async fn ping(&self) -> Result<PotPing, YouTubeError> {
        let resp = self
            .http
            .get(self.endpoint("ping")?)
            .send()
            .await
            .map_err(|e| YouTubeError::PotUnavailable(format!("ping: {e}")))?;
        if !resp.status().is_success() {
            return Err(YouTubeError::PotUnavailable(format!(
                "ping: HTTP {}",
                resp.status()
            )));
        }
        let text = read_text_limited(resp, MAX_POT_BODY).await?;
        serde_json::from_str(&text)
            .map_err(|e| YouTubeError::PotUnavailable(format!("ping: bad json: {e}")))
    }

    /// Cached token for `content_binding`, if still fresh.
    pub fn cached(&self, content_binding: &str) -> Option<PotToken> {
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache
            .get(content_binding)
            .filter(|t| t.use_until > Utc::now())
            .cloned()
    }

    pub fn cached_count(&self) -> usize {
        let now = Utc::now();
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|t| t.use_until > now)
            .count()
    }

    /// Request (or reuse) a PO token bound to `content_binding`
    /// (visitorData for GVS tokens, the video id for player tokens).
    pub async fn get_pot(
        &self,
        content_binding: &str,
        innertube_context: Option<&Value>,
    ) -> Result<PotToken, YouTubeError> {
        if content_binding.is_empty() || content_binding.len() > 1024 {
            return Err(YouTubeError::InvalidInput(
                "pot content binding is empty or too long".into(),
            ));
        }
        if let Some(hit) = self.cached(content_binding) {
            return Ok(hit);
        }
        let mut body = json!({ "content_binding": content_binding });
        if let Some(ctx) = innertube_context {
            body["innertube_context"] = ctx.clone();
        }
        let resp = self
            .http
            .post(self.endpoint("get_pot")?)
            .json(&body)
            .send()
            .await
            .map_err(|e| YouTubeError::PotUnavailable(format!("get_pot: {e}")))?;
        let status = resp.status();
        let text = read_text_limited(resp, MAX_POT_BODY).await?;
        let parsed: PotResponse = serde_json::from_str(&text).map_err(|e| {
            YouTubeError::PotUnavailable(format!("get_pot: HTTP {status}, bad json: {e}"))
        })?;
        if !status.is_success() {
            return Err(YouTubeError::PotUnavailable(format!(
                "get_pot: HTTP {status}: {}",
                parsed.error.unwrap_or_default()
            )));
        }
        let token = parsed
            .po_token
            .filter(|t| is_plausible_token(t))
            .ok_or_else(|| {
                YouTubeError::PotUnavailable("get_pot: response has no valid poToken".into())
            })?;
        let now = Utc::now();
        let expires_at = parsed
            .expires_at
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&Utc))
            .filter(|d| *d > now)
            .unwrap_or_else(|| now + ChronoDuration::hours(POT_DEFAULT_TTL_HOURS));
        let minted = PotToken {
            token,
            expires_at,
            use_until: expires_at - ChronoDuration::minutes(POT_EXPIRY_MARGIN_MINS),
        };
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.retain(|_, t| t.use_until > now);
        if cache.len() >= MAX_CACHED_TOKENS {
            if let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, t)| t.use_until)
                .map(|(k, _)| k.clone())
            {
                cache.remove(&oldest);
            }
        }
        if minted.use_until > now {
            cache.insert(content_binding.to_string(), minted.clone());
        }
        Ok(minted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn loopback_enforcement() {
        assert!(PotClient::new("http://127.0.0.1:4416", false).is_ok());
        assert!(PotClient::new("http://[::1]:4416", false).is_ok());
        assert!(PotClient::new("http://localhost:4416", false).is_ok());
        assert!(PotClient::new("http://10.0.0.5:4416", false).is_err());
        assert!(PotClient::new("https://pot.example.com", false).is_err());
        assert!(PotClient::new("https://pot.example.com", true).is_ok());
        assert!(PotClient::new("ftp://127.0.0.1", false).is_err());
        assert!(PotClient::new("http://user:pw@127.0.0.1:4416", false).is_err());
    }

    /// Minimal one-route-per-connection HTTP stub; records request bodies.
    async fn spawn_stub(bodies: Arc<Mutex<Vec<String>>>, hits: Arc<AtomicUsize>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let bodies = bodies.clone();
                let hits = hits.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16 * 1024];
                    let mut read = 0;
                    loop {
                        let n = sock.read(&mut buf[read..]).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        read += n;
                        let text = String::from_utf8_lossy(&buf[..read]).to_string();
                        if let Some(idx) = text.find("\r\n\r\n") {
                            let len = text
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                                })
                                .unwrap_or(0);
                            if read >= idx + 4 + len {
                                break;
                            }
                        }
                    }
                    let text = String::from_utf8_lossy(&buf[..read]).to_string();
                    hits.fetch_add(1, Ordering::SeqCst);
                    let body = if text.starts_with("GET /ping") {
                        r#"{"server_uptime":12.5,"version":"1.2.2"}"#.to_string()
                    } else {
                        let req_body = text
                            .split("\r\n\r\n")
                            .nth(1)
                            .unwrap_or_default()
                            .to_string();
                        bodies.lock().unwrap().push(req_body);
                        let exp = (Utc::now() + ChronoDuration::hours(6)).to_rfc3339();
                        format!(
                            r#"{{"contentBinding":"x","poToken":"MnQ0aXNfYV9wb190b2tlbl9mb3JfdGVzdA","expiresAt":"{exp}"}}"#
                        )
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn get_pot_caches_and_never_sends_proxy() {
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let base = spawn_stub(bodies.clone(), hits.clone()).await;
        let client = PotClient::new(&base, false).unwrap();

        let ping = client.ping().await.unwrap();
        assert_eq!(ping.version.as_deref(), Some("1.2.2"));

        let ctx = json!({"client": {"clientName": "MWEB"}});
        let first = client.get_pot("CgtWaXNpdG9y", Some(&ctx)).await.unwrap();
        let second = client.get_pot("CgtWaXNpdG9y", None).await.unwrap();
        assert_eq!(first, second);
        assert_eq!(hits.load(Ordering::SeqCst), 2, "ping + one get_pot");
        assert!(first.use_until < first.expires_at);
        assert_eq!(client.cached_count(), 1);

        let sent = bodies.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        let parsed: Value = serde_json::from_str(&sent[0]).unwrap();
        assert_eq!(parsed["content_binding"], "CgtWaXNpdG9y");
        assert_eq!(parsed["innertube_context"]["client"]["clientName"], "MWEB");
        assert!(parsed.get("proxy").is_none());
        assert!(parsed.get("disable_tls_verification").is_none());
    }
}
