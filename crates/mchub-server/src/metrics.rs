//! Request-ID correlation middleware, low-cardinality Prometheus metrics
//! collection and rendering (`/metrics`), and a runtime-free loopback HTTP
//! healthcheck probe (`mchub-server healthcheck`).

use crate::auth::OptionalConnectInfo;
use crate::config::Config;
use crate::state::AppState;
use axum::extract::{ConnectInfo, OriginalUri, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use mchub_models::AlertOutboxHealth;
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use tracing::Instrument;
use url::{Host, Url};
use uuid::Uuid;

pub const REQUEST_ID_HEADER: &str = "x-request-id";

const MAX_REQUEST_ID_LEN: usize = 64;
const DEFAULT_HEALTHCHECK_URL: &str = "http://127.0.0.1:8080/api/hub/ready";
const DEFAULT_HEALTHCHECK_TIMEOUT_SECS: u64 = 4;
const MIN_HEALTHCHECK_TIMEOUT_SECS: u64 = 1;
const MAX_HEALTHCHECK_TIMEOUT_SECS: u64 = 30;
const MAX_STATUS_LINE_BYTES: usize = 1024;
const MAX_DIAGNOSTIC_LINE_CHARS: usize = 120;

const DURATION_BUCKET_BOUNDS: [(u128, &str); 11] = [
    (5_000_000, "0.005"),
    (10_000_000, "0.01"),
    (25_000_000, "0.025"),
    (50_000_000, "0.05"),
    (100_000_000, "0.1"),
    (250_000_000, "0.25"),
    (500_000_000, "0.5"),
    (1_000_000_000, "1"),
    (2_500_000_000, "2.5"),
    (5_000_000_000, "5"),
    (10_000_000_000, "10"),
];

const ROUTE_PREFIXES: [&str; 16] = [
    "/api/hub/health",
    "/api/hub/ready",
    "/api/hub/config",
    "/api/hub/auth",
    "/api/hub/media",
    "/api/hub/seerr",
    "/api/hub/chat",
    "/api/hub/ws",
    "/api/hub/sync",
    "/api/hub/issues",
    "/api/hub/announcements",
    "/api/hub/notifications",
    "/api/hub/account",
    "/api/hub/admin",
    "/api/hub/webhooks",
    "/metrics",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestId(pub String);

const METRIC_METHODS: [&str; 8] = [
    "DELETE", "GET", "HEAD", "OPTIONS", "OTHER", "PATCH", "POST", "PUT",
];

const METRIC_ROUTES: [&str; 18] = [
    "/api/hub/account",
    "/api/hub/admin",
    "/api/hub/announcements",
    "/api/hub/auth",
    "/api/hub/chat",
    "/api/hub/config",
    "/api/hub/health",
    "/api/hub/issues",
    "/api/hub/media",
    "/api/hub/notifications",
    "/api/hub/ready",
    "/api/hub/seerr",
    "/api/hub/sync",
    "/api/hub/webhooks",
    "/api/hub/ws",
    "/metrics",
    "/seerr-proxy",
    "static",
];

const METRIC_STATUS_CLASSES: [&str; 5] = ["2xx", "3xx", "4xx", "5xx", "other"];
const REQUEST_COUNTER_SLOTS: usize =
    METRIC_METHODS.len() * METRIC_ROUTES.len() * METRIC_STATUS_CLASSES.len();

fn method_to_idx(method: &Method) -> usize {
    match *method {
        Method::DELETE => 0,
        Method::GET => 1,
        Method::HEAD => 2,
        Method::OPTIONS => 3,
        Method::PATCH => 5,
        Method::POST => 6,
        Method::PUT => 7,
        _ => 4, // OTHER
    }
}

fn route_to_idx(route: &str) -> usize {
    match route {
        "/api/hub/account" => 0,
        "/api/hub/admin" => 1,
        "/api/hub/announcements" => 2,
        "/api/hub/auth" => 3,
        "/api/hub/chat" => 4,
        "/api/hub/config" => 5,
        "/api/hub/health" => 6,
        "/api/hub/issues" => 7,
        "/api/hub/media" => 8,
        "/api/hub/notifications" => 9,
        "/api/hub/ready" => 10,
        "/api/hub/seerr" => 11,
        "/api/hub/sync" => 12,
        "/api/hub/webhooks" => 13,
        "/api/hub/ws" => 14,
        "/metrics" => 15,
        "/seerr-proxy" => 16,
        _ => 17, // static
    }
}

fn status_class_to_idx(status: StatusCode) -> usize {
    match status.as_u16() {
        200..=299 => 0,
        300..=399 => 1,
        400..=499 => 2,
        500..=599 => 3,
        _ => 4,
    }
}

#[inline]
fn request_counter_slot(method_idx: usize, route_idx: usize, status_idx: usize) -> usize {
    (method_idx * METRIC_ROUTES.len() + route_idx) * METRIC_STATUS_CLASSES.len() + status_idx
}

/// Validates an incoming `x-request-id` header value without allocating.
fn sanitize_request_id_ref(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_REQUEST_ID_LEN {
        return None;
    }
    if trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        Some(trimmed)
    } else {
        None
    }
}

/// Validates an incoming `x-request-id` header value. Accepts trimmed strings
/// of 1..=64 ASCII bytes restricted to alphanumerics, `.`, `_`, and `-`.
pub fn sanitize_request_id(raw: &str) -> Option<String> {
    sanitize_request_id_ref(raw).map(str::to_string)
}

fn matches_route_prefix(path: &str, prefix: &str) -> bool {
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Maps a raw HTTP URI path onto a fixed, low-cardinality route label.
pub fn classify_http_route(path: &str) -> &'static str {
    for prefix in ROUTE_PREFIXES {
        if matches_route_prefix(path, prefix) {
            return prefix;
        }
    }
    if matches_route_prefix(path, "/seerr-proxy")
        || path.starts_with("/_next/")
        || path.starts_with("/api/v1/")
        || path.starts_with("/imageproxy/")
        || path.starts_with("/avatarproxy/")
        || path.starts_with("/images/")
    {
        return "/seerr-proxy";
    }
    "static"
}

/// Maps an HTTP method onto a bounded Prometheus label string.
pub fn classify_http_method(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::PATCH => "PATCH",
        Method::DELETE => "DELETE",
        Method::HEAD => "HEAD",
        Method::OPTIONS => "OPTIONS",
        _ => "OTHER",
    }
}

/// Maps an HTTP status code onto a coarse Prometheus status class label.
pub fn classify_status_class(status: StatusCode) -> &'static str {
    match status.as_u16() {
        200..=299 => "2xx",
        300..=399 => "3xx",
        400..=499 => "4xx",
        500..=599 => "5xx",
        _ => "other",
    }
}

/// Escapes `\`, `"`, and `\n` for Prometheus text exposition label values.
pub fn escape_label_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            other => out.push(other),
        }
    }
    out
}

#[derive(Debug)]
pub struct Metrics {
    in_flight: AtomicU64,
    requests: Box<[AtomicU64]>,
    duration_buckets: [AtomicU64; 11],
    duration_count: AtomicU64,
    duration_sum_micros: AtomicU64,
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug)]
pub struct InFlightGuard {
    metrics: Arc<Metrics>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut cur = self.metrics.in_flight.load(Ordering::Relaxed);
        while cur > 0 {
            match self.metrics.in_flight.compare_exchange_weak(
                cur,
                cur - 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(next) => cur = next,
            }
        }
    }
}

impl Metrics {
    pub fn new() -> Self {
        let requests: Vec<AtomicU64> = (0..REQUEST_COUNTER_SLOTS)
            .map(|_| AtomicU64::new(0))
            .collect();
        Self {
            in_flight: AtomicU64::new(0),
            requests: requests.into_boxed_slice(),
            duration_buckets: std::array::from_fn(|_| AtomicU64::new(0)),
            duration_count: AtomicU64::new(0),
            duration_sum_micros: AtomicU64::new(0),
        }
    }

    pub fn track_in_flight(self: &Arc<Self>) -> InFlightGuard {
        self.in_flight.fetch_add(1, Ordering::Relaxed);
        InFlightGuard {
            metrics: Arc::clone(self),
        }
    }

    pub fn record_request(
        &self,
        method: &Method,
        route: &'static str,
        status: StatusCode,
        duration: Duration,
    ) {
        let slot = request_counter_slot(
            method_to_idx(method),
            route_to_idx(route),
            status_class_to_idx(status),
        );
        self.requests[slot].fetch_add(1, Ordering::Relaxed);

        let nanos = duration.as_nanos();
        for (idx, &(upper_nanos, _)) in DURATION_BUCKET_BOUNDS.iter().enumerate() {
            if nanos <= upper_nanos {
                self.duration_buckets[idx].fetch_add(1, Ordering::Relaxed);
                break;
            }
        }
        let micros = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);
        self.duration_sum_micros
            .fetch_add(micros, Ordering::Relaxed);
        self.duration_count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn render_prometheus(
        &self,
        ws_active: usize,
        outbox: Option<&AlertOutboxHealth>,
    ) -> String {
        let mut out = String::with_capacity(1024);

        let build = crate::updater::version::current_build_info(None);
        let _ = writeln!(
            out,
            "# HELP mchub_build_info Build metadata for the running McHub server."
        );
        let _ = writeln!(out, "# TYPE mchub_build_info gauge");
        let _ = writeln!(
            out,
            "mchub_build_info{{version=\"{}\",channel=\"{}\",arch=\"{}\"}} 1",
            escape_label_value(&build.version),
            escape_label_value(&build.build_channel),
            escape_label_value(&build.arch),
        );

        let in_flight = self.in_flight.load(Ordering::Relaxed);
        let _ = writeln!(
            out,
            "# HELP mchub_http_requests_in_flight Number of HTTP requests currently being served."
        );
        let _ = writeln!(out, "# TYPE mchub_http_requests_in_flight gauge");
        let _ = writeln!(out, "mchub_http_requests_in_flight {in_flight}");

        let _ = writeln!(
            out,
            "# HELP mchub_http_requests_total Total HTTP requests handled, labeled by method, route, and status class."
        );
        let _ = writeln!(out, "# TYPE mchub_http_requests_total counter");
        for (m_idx, &method) in METRIC_METHODS.iter().enumerate() {
            for (r_idx, &route) in METRIC_ROUTES.iter().enumerate() {
                for (s_idx, &status_class) in METRIC_STATUS_CLASSES.iter().enumerate() {
                    let count = self.requests[request_counter_slot(m_idx, r_idx, s_idx)]
                        .load(Ordering::Relaxed);
                    if count > 0 {
                        let _ = writeln!(
                            out,
                            "mchub_http_requests_total{{method=\"{method}\",route=\"{route}\",status_class=\"{status_class}\"}} {count}"
                        );
                    }
                }
            }
        }

        let _ = writeln!(
            out,
            "# HELP mchub_http_request_duration_seconds HTTP request duration histogram in seconds."
        );
        let _ = writeln!(out, "# TYPE mchub_http_request_duration_seconds histogram");
        // Buckets hold disjoint counts and are summed monotonically here so
        // concurrent increments mid-scrape can never produce decreasing buckets.
        let mut cumulative: u64 = 0;
        for (idx, &(_, label)) in DURATION_BUCKET_BOUNDS.iter().enumerate() {
            cumulative =
                cumulative.saturating_add(self.duration_buckets[idx].load(Ordering::Relaxed));
            let _ = writeln!(
                out,
                "mchub_http_request_duration_seconds_bucket{{le=\"{label}\"}} {cumulative}"
            );
        }
        let total_count = self.duration_count.load(Ordering::Relaxed);
        let inf_count = cumulative.max(total_count);
        let sum_micros = self.duration_sum_micros.load(Ordering::Relaxed);
        let _ = writeln!(
            out,
            "mchub_http_request_duration_seconds_bucket{{le=\"+Inf\"}} {inf_count}"
        );
        let _ = writeln!(
            out,
            "mchub_http_request_duration_seconds_sum {:.6}",
            sum_micros as f64 / 1_000_000.0
        );
        let _ = writeln!(out, "mchub_http_request_duration_seconds_count {inf_count}");

        let _ = writeln!(
            out,
            "# HELP mchub_ws_connections_active Number of active WebSocket connections."
        );
        let _ = writeln!(out, "# TYPE mchub_ws_connections_active gauge");
        let _ = writeln!(out, "mchub_ws_connections_active {ws_active}");

        if let Some(health) = outbox {
            let _ = writeln!(
                out,
                "# HELP mchub_alert_outbox_rows Alert outbox row counts by state."
            );
            let _ = writeln!(out, "# TYPE mchub_alert_outbox_rows gauge");
            let _ = writeln!(
                out,
                "mchub_alert_outbox_rows{{state=\"pending\"}} {}",
                health.pending_count.max(0)
            );
            let _ = writeln!(
                out,
                "mchub_alert_outbox_rows{{state=\"failed_last_24h\"}} {}",
                health.failed_last_24h.max(0)
            );
        }

        out
    }
}

#[derive(Clone, Copy, Debug)]
struct HadForwardingHeaders(bool);

fn has_forwarding_headers(headers: &HeaderMap) -> bool {
    headers.keys().any(|name| {
        let lower = name.as_str();
        lower == "forwarded"
            || lower == "x-real-ip"
            || lower == "via"
            || lower.starts_with("x-forwarded-")
    })
}

pub async fn request_id_and_metrics_middleware(
    State(state): State<Arc<AppState>>,
    mut req: Request,
    next: Next,
) -> Response {
    let had_forwarding = has_forwarding_headers(req.headers());
    req.extensions_mut()
        .insert(HadForwardingHeaders(had_forwarding));

    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0);
    let header_name = HeaderName::from_static(REQUEST_ID_HEADER);
    let mut uuid_buf = [0u8; uuid::fmt::Hyphenated::LENGTH];
    let trusted_id = if state.config.is_trusted_proxy(peer) {
        req.headers()
            .get(&header_name)
            .and_then(|v| v.to_str().ok())
            .and_then(sanitize_request_id_ref)
            .map(str::to_string)
    } else {
        None
    };
    let uuid_str: &str = if trusted_id.is_none() {
        Uuid::new_v4().hyphenated().encode_lower(&mut uuid_buf)
    } else {
        ""
    };
    let req_id_str: &str = trusted_id.as_deref().unwrap_or(uuid_str);

    let header_val = HeaderValue::from_bytes(req_id_str.as_bytes()).ok();
    let method = req.method().clone();
    let path = req
        .extensions()
        .get::<OriginalUri>()
        .map(|u| u.0.path())
        .unwrap_or_else(|| req.uri().path());
    let route = classify_http_route(path);
    let span = tracing::info_span!(
        "http_request",
        request_id = req_id_str,
        method = %method,
        route = route,
    );
    let req_id_owned = trusted_id.unwrap_or_else(|| uuid_str.to_string());
    req.extensions_mut().insert(RequestId(req_id_owned));
    if let Some(ref val) = header_val {
        req.headers_mut().insert(header_name.clone(), val.clone());
    }

    let started = Instant::now();
    let _in_flight = state.metrics.track_in_flight();
    let mut resp = next.run(req).instrument(span).await;

    state
        .metrics
        .record_request(&method, route, resp.status(), started.elapsed());
    if let Some(val) = header_val {
        resp.headers_mut().insert(header_name, val);
    }
    resp
}

/// Verifies a single `Authorization: Bearer <token>` header against `expected`
/// by comparing SHA-256 digests in constant time so neither bytes nor length leak.
pub fn constant_time_bearer_matches(headers: &HeaderMap, expected: &str) -> bool {
    if expected.is_empty() {
        return false;
    }
    let mut auth_headers = headers.get_all(header::AUTHORIZATION).iter();
    let Some(first) = auth_headers.next() else {
        return false;
    };
    if auth_headers.next().is_some() {
        return false;
    }
    let Ok(raw) = first.to_str() else {
        return false;
    };
    let Some(presented) = raw.strip_prefix("Bearer ") else {
        return false;
    };
    if presented.is_empty() {
        return false;
    }
    let presented_digest = Sha256::digest(presented.as_bytes());
    let expected_digest = Sha256::digest(expected.as_bytes());
    bool::from(
        presented_digest
            .as_slice()
            .ct_eq(expected_digest.as_slice()),
    )
}

fn is_loopback_ip(ip: IpAddr) -> bool {
    ip.to_canonical().is_loopback()
}

fn is_loopback_scrape_allowed(
    _config: &Config,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    had_forwarding_headers: bool,
) -> bool {
    if had_forwarding_headers || has_forwarding_headers(headers) {
        return false;
    }
    let Some(peer_addr) = peer else {
        return false;
    };
    is_loopback_ip(peer_addr.ip())
}

pub async fn metrics_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    peer: OptionalConnectInfo,
    extensions: axum::http::Extensions,
) -> Response {
    if !state.config.metrics_enabled {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    }

    if let Some(ref expected) = state.config.metrics_token {
        if !constant_time_bearer_matches(&headers, expected) {
            return (
                StatusCode::UNAUTHORIZED,
                [
                    (header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer")),
                    (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
                ],
                "Unauthorized",
            )
                .into_response();
        }
    } else {
        let had_forwarding = extensions
            .get::<HadForwardingHeaders>()
            .is_some_and(|flag| flag.0);
        if !is_loopback_scrape_allowed(&state.config, &headers, peer.0, had_forwarding) {
            return (
                StatusCode::FORBIDDEN,
                [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
                "Forbidden",
            )
                .into_response();
        }
    }

    let ws_active = state.chat.active_connection_count();
    let db = state.db.clone();
    let outbox = tokio::task::spawn_blocking(move || db.alert_outbox_health())
        .await
        .ok()
        .and_then(Result::ok);

    let body = state.metrics.render_prometheus(ws_active, outbox.as_ref());
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        body,
    )
        .into_response()
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum HealthcheckHost {
    Localhost,
    Ipv4(Ipv4Addr),
    Ipv6(Ipv6Addr),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HealthcheckTarget {
    host: HealthcheckHost,
    port: u16,
    host_header: String,
    path_and_query: String,
    display_url: String,
}

impl HealthcheckTarget {
    fn resolve_loopback_addrs(&self) -> Result<Vec<SocketAddr>, String> {
        match self.host {
            HealthcheckHost::Ipv4(v4) => Ok(vec![SocketAddr::new(IpAddr::V4(v4), self.port)]),
            HealthcheckHost::Ipv6(v6) => Ok(vec![SocketAddr::new(IpAddr::V6(v6), self.port)]),
            HealthcheckHost::Localhost => {
                let addrs: Vec<SocketAddr> = ("localhost", self.port)
                    .to_socket_addrs()
                    .map_err(|e| format!("Failed to resolve localhost: {e}"))?
                    .filter(|addr| addr.ip().is_loopback())
                    .collect();
                if addrs.is_empty() {
                    Err("localhost did not resolve to a loopback address".to_string())
                } else {
                    Ok(addrs)
                }
            }
        }
    }
}

fn default_healthcheck_url_from_bind(bind_raw: Option<&str>) -> String {
    let Some(raw) = bind_raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return DEFAULT_HEALTHCHECK_URL.to_string();
    };
    let Ok(addr) = raw.parse::<SocketAddr>() else {
        return DEFAULT_HEALTHCHECK_URL.to_string();
    };
    let port = addr.port();
    match addr.ip() {
        IpAddr::V4(v4) => {
            let host = if v4.is_unspecified() {
                Ipv4Addr::LOCALHOST
            } else {
                v4
            };
            format!("http://{host}:{port}/api/hub/ready")
        }
        IpAddr::V6(v6) => {
            let host = if v6.is_unspecified() {
                Ipv6Addr::LOCALHOST
            } else {
                v6
            };
            format!("http://[{host}]:{port}/api/hub/ready")
        }
    }
}

/// Parses and restricts a healthcheck target URL to plain `http://`, with no
/// embedded credentials and a strictly loopback host (`localhost`, `127.0.0.0/8`,
/// or `::1`).
pub fn parse_healthcheck_url(raw: &str) -> Result<HealthcheckTarget, String> {
    let trimmed = raw.trim();
    let parsed =
        Url::parse(trimmed).map_err(|e| format!("Invalid healthcheck URL '{trimmed}': {e}"))?;

    if parsed.scheme() != "http" {
        return Err(format!(
            "Healthcheck URL must use the http scheme (got '{}')",
            parsed.scheme()
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Healthcheck URL must not contain credentials".to_string());
    }

    let parsed_host = parsed
        .host()
        .ok_or_else(|| "Healthcheck URL must include a host".to_string())?;
    let (host, host_header_base) = match parsed_host {
        Host::Domain(domain) if domain.eq_ignore_ascii_case("localhost") => {
            (HealthcheckHost::Localhost, "localhost".to_string())
        }
        Host::Ipv4(v4) if v4.is_loopback() => (HealthcheckHost::Ipv4(v4), v4.to_string()),
        Host::Ipv6(v6) if v6.is_loopback() => (HealthcheckHost::Ipv6(v6), format!("[{v6}]")),
        _ => {
            return Err("Healthcheck URL host must be a loopback address".to_string());
        }
    };

    let port = parsed.port_or_known_default().unwrap_or(80);
    if port == 0 {
        return Err("Healthcheck URL port must be non-zero".to_string());
    }
    let host_header = match parsed.port() {
        Some(explicit) => format!("{host_header_base}:{explicit}"),
        None => host_header_base,
    };

    let path = if parsed.path().is_empty() {
        "/"
    } else {
        parsed.path()
    };
    let path_and_query = match parsed.query() {
        Some(query) => format!("{path}?{query}"),
        None => path.to_string(),
    };
    if path_and_query
        .bytes()
        .any(|b| b == b'\r' || b == b'\n' || b == b' ' || b == 0)
    {
        return Err("Healthcheck URL path contains forbidden characters".to_string());
    }

    Ok(HealthcheckTarget {
        host,
        port,
        host_header,
        path_and_query,
        display_url: parsed.to_string(),
    })
}

enum CliAction {
    Help,
    Run {
        url: Option<String>,
        timeout_secs: u64,
    },
}

fn parse_timeout_secs(raw: &str) -> Result<u64, String> {
    let secs = raw.trim().parse::<u64>().map_err(|_| {
        format!(
            "Invalid --timeout value '{raw}': expected integer {MIN_HEALTHCHECK_TIMEOUT_SECS}..={MAX_HEALTHCHECK_TIMEOUT_SECS}"
        )
    })?;
    if !(MIN_HEALTHCHECK_TIMEOUT_SECS..=MAX_HEALTHCHECK_TIMEOUT_SECS).contains(&secs) {
        return Err(format!(
            "--timeout must be between {MIN_HEALTHCHECK_TIMEOUT_SECS} and {MAX_HEALTHCHECK_TIMEOUT_SECS} seconds (got {secs})"
        ));
    }
    Ok(secs)
}

fn parse_healthcheck_args(args: &[String]) -> Result<CliAction, String> {
    let mut url: Option<String> = None;
    let mut timeout_secs = DEFAULT_HEALTHCHECK_TIMEOUT_SECS;
    let mut idx = 0;
    while idx < args.len() {
        let arg = args[idx].as_str();
        match arg {
            "-h" | "--help" => return Ok(CliAction::Help),
            "--url" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "Missing value for --url".to_string())?;
                if val.trim().is_empty() {
                    return Err("--url must not be empty".to_string());
                }
                url = Some(val.clone());
            }
            "--timeout" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "Missing value for --timeout".to_string())?;
                timeout_secs = parse_timeout_secs(val)?;
            }
            other => {
                if let Some(val) = other.strip_prefix("--url=") {
                    if val.trim().is_empty() {
                        return Err("--url must not be empty".to_string());
                    }
                    url = Some(val.to_string());
                } else if let Some(val) = other.strip_prefix("--timeout=") {
                    timeout_secs = parse_timeout_secs(val)?;
                } else {
                    return Err(format!("Unknown argument: {other}"));
                }
            }
        }
        idx += 1;
    }
    Ok(CliAction::Run { url, timeout_secs })
}

fn sanitize_diagnostic(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .take(MAX_DIAGNOSTIC_LINE_CHARS)
        .collect()
}

fn parse_http_status_code(status_line: &str) -> Result<u16, String> {
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/1.") {
        return Err(format!(
            "Unexpected HTTP response line: '{}'",
            sanitize_diagnostic(status_line)
        ));
    }
    let code_str = parts.next().ok_or_else(|| {
        format!(
            "Malformed HTTP status line: '{}'",
            sanitize_diagnostic(status_line)
        )
    })?;
    if code_str.len() != 3 || !code_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "Malformed HTTP status code in line: '{}'",
            sanitize_diagnostic(status_line)
        ));
    }
    code_str.parse::<u16>().map_err(|_| {
        format!(
            "Malformed HTTP status code in line: '{}'",
            sanitize_diagnostic(status_line)
        )
    })
}

fn connect_with_deadline(addrs: &[SocketAddr], deadline: Instant) -> Result<TcpStream, String> {
    let mut last_err: Option<String> = None;
    for &addr in addrs {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("Timed out connecting to healthcheck endpoint".to_string());
        }
        match TcpStream::connect_timeout(&addr, remaining) {
            Ok(stream) => return Ok(stream),
            Err(err) => last_err = Some(format!("{addr}: {err}")),
        }
    }
    Err(format!(
        "Failed to connect to healthcheck endpoint ({})",
        last_err.unwrap_or_else(|| "no loopback addresses available".to_string())
    ))
}

fn probe_healthcheck(target: &HealthcheckTarget, timeout: Duration) -> Result<u16, String> {
    let deadline = Instant::now() + timeout;
    let addrs = target.resolve_loopback_addrs()?;
    let mut stream = connect_with_deadline(&addrs, deadline)?;

    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err("Timed out waiting for healthcheck connection".to_string());
    }
    stream
        .set_write_timeout(Some(remaining))
        .map_err(|e| format!("Failed to set write timeout: {e}"))?;
    stream
        .set_read_timeout(Some(remaining))
        .map_err(|e| format!("Failed to set read timeout: {e}"))?;

    let request = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: mchub-healthcheck\r\nConnection: close\r\n\r\n",
        target.path_and_query, target.host_header
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("Failed sending healthcheck request: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("Failed flushing healthcheck request: {e}"))?;

    let mut reader = BufReader::new(stream.take(MAX_STATUS_LINE_BYTES as u64));
    let mut line_buf = Vec::new();
    let bytes_read = reader
        .read_until(b'\n', &mut line_buf)
        .map_err(|e| format!("Failed reading healthcheck response: {e}"))?;
    if bytes_read == 0 {
        return Err("Healthcheck endpoint closed the connection without a response".to_string());
    }
    if !line_buf.ends_with(b"\n") && line_buf.len() >= MAX_STATUS_LINE_BYTES {
        return Err(format!(
            "Healthcheck HTTP status line exceeded {MAX_STATUS_LINE_BYTES} bytes"
        ));
    }

    let status_line = std::str::from_utf8(&line_buf)
        .map_err(|_| "Healthcheck HTTP status line was not valid UTF-8".to_string())?
        .trim_end_matches(['\r', '\n']);
    parse_http_status_code(status_line)
}

fn print_healthcheck_usage() {
    println!(
        "Usage: mchub-server healthcheck [--url <http://loopback/...>] [--timeout <1..=30>]\n\
         \n\
         Probes the local McHub readiness endpoint without starting the async runtime.\n\
         Defaults to MCHUB_BIND (mapping 0.0.0.0 -> 127.0.0.1 and :: -> ::1) with path\n\
         /api/hub/ready, falling back to {DEFAULT_HEALTHCHECK_URL}."
    );
}

/// Runs the lightweight loopback HTTP healthcheck CLI subcommand.
/// Returns `0` on HTTP 200, `1` on probe failure or non-200 response, and `2` on invalid arguments.
pub fn run_healthcheck_cli(args: &[String]) -> i32 {
    let (explicit_url, timeout_secs) = match parse_healthcheck_args(args) {
        Ok(CliAction::Help) => {
            print_healthcheck_usage();
            return 0;
        }
        Ok(CliAction::Run { url, timeout_secs }) => (url, timeout_secs),
        Err(err) => {
            eprintln!("healthcheck: {err}");
            return 2;
        }
    };

    let is_explicit_url = explicit_url.is_some();
    let raw_url = explicit_url.unwrap_or_else(|| {
        let bind_env = std::env::var("MCHUB_BIND").ok();
        default_healthcheck_url_from_bind(bind_env.as_deref())
    });
    let target = match parse_healthcheck_url(&raw_url) {
        Ok(target) => target,
        Err(err) => {
            eprintln!("healthcheck: {err}");
            return if is_explicit_url { 2 } else { 1 };
        }
    };

    match probe_healthcheck(&target, Duration::from_secs(timeout_secs)) {
        Ok(200) => 0,
        Ok(status) => {
            eprintln!(
                "healthcheck failed: {} returned HTTP {status}",
                target.display_url
            );
            1
        }
        Err(err) => {
            eprintln!("healthcheck failed: {err}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::path::PathBuf;

    fn spawn_stub_http_server(response: &'static str) -> (SocketAddr, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral loopback listener");
        let addr = listener.local_addr().expect("read local listener address");
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut req_buf = [0u8; 512];
                let _ = stream.read(&mut req_buf);
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        (addr, handle)
    }

    #[test]
    fn sanitize_request_id_accepts_valid_and_rejects_invalid() {
        assert_eq!(
            sanitize_request_id("  req-123_abc.XYZ  "),
            Some("req-123_abc.XYZ".to_string())
        );
        let max_len = "a".repeat(64);
        assert_eq!(sanitize_request_id(&max_len), Some(max_len));

        let too_long = "a".repeat(65);
        for invalid in [
            "",
            "   ",
            too_long.as_str(),
            "req with space",
            "req\r\ninjected",
            "req/slash",
            "req:colon",
            "req\"quote",
            "café",
        ] {
            assert!(
                sanitize_request_id(invalid).is_none(),
                "expected '{invalid}' to be rejected"
            );
        }
    }

    #[test]
    fn classify_http_route_respects_segment_boundaries() {
        assert_eq!(classify_http_route("/api/hub/health"), "/api/hub/health");
        assert_eq!(classify_http_route("/api/hub/ready"), "/api/hub/ready");
        assert_eq!(classify_http_route("/api/hub/config"), "/api/hub/config");
        assert_eq!(classify_http_route("/api/hub/auth/login"), "/api/hub/auth");
        assert_eq!(classify_http_route("/api/hub/media/home"), "/api/hub/media");
        assert_eq!(
            classify_http_route("/api/hub/seerr/status"),
            "/api/hub/seerr"
        );
        assert_eq!(classify_http_route("/api/hub/chat"), "/api/hub/chat");
        assert_eq!(
            classify_http_route("/api/hub/chat/messages/123"),
            "/api/hub/chat"
        );
        assert_eq!(classify_http_route("/api/hub/chatsomething"), "static");
        assert_eq!(classify_http_route("/api/hub/ws"), "/api/hub/ws");
        assert_eq!(classify_http_route("/api/hub/sync/state"), "/api/hub/sync");
        assert_eq!(
            classify_http_route("/api/hub/issues/42/screenshot"),
            "/api/hub/issues"
        );
        assert_eq!(
            classify_http_route("/api/hub/announcements"),
            "/api/hub/announcements"
        );
        assert_eq!(
            classify_http_route("/api/hub/notifications/read"),
            "/api/hub/notifications"
        );
        assert_eq!(
            classify_http_route("/api/hub/account/export"),
            "/api/hub/account"
        );
        assert_eq!(classify_http_route("/api/hub/admin/ops"), "/api/hub/admin");
        assert_eq!(
            classify_http_route("/api/hub/webhooks/seerr"),
            "/api/hub/webhooks"
        );
        assert_eq!(classify_http_route("/seerr-proxy"), "/seerr-proxy");
        assert_eq!(classify_http_route("/seerr-proxy/discover"), "/seerr-proxy");
        assert_eq!(classify_http_route("/seerr-proxy-other"), "static");
        assert_eq!(classify_http_route("/_next/static/app.js"), "/seerr-proxy");
        assert_eq!(classify_http_route("/api/v1/status"), "/seerr-proxy");
        assert_eq!(classify_http_route("/imageproxy/poster"), "/seerr-proxy");
        assert_eq!(classify_http_route("/avatarproxy/u1"), "/seerr-proxy");
        assert_eq!(classify_http_route("/images/logo.png"), "/seerr-proxy");
        assert_eq!(classify_http_route("/metrics"), "/metrics");
        assert_eq!(classify_http_route("/metrics-public"), "static");
        assert_eq!(classify_http_route("/assets/app.wasm"), "static");
        assert_eq!(classify_http_route("/"), "static");
    }

    #[test]
    fn escape_label_value_escapes_prometheus_special_chars() {
        assert_eq!(
            escape_label_value("v1.0\\test\"line1\nline2"),
            "v1.0\\\\test\\\"line1\\nline2"
        );
    }

    #[test]
    fn render_prometheus_formats_cumulative_monotonic_histogram_and_metrics() {
        let metrics = Arc::new(Metrics::new());
        let guard = metrics.track_in_flight();

        metrics.record_request(
            &Method::GET,
            "/api/hub/health",
            StatusCode::OK,
            Duration::from_millis(4),
        );
        metrics.record_request(
            &Method::GET,
            "/api/hub/health",
            StatusCode::OK,
            Duration::from_millis(80),
        );
        metrics.record_request(
            &Method::POST,
            "/api/hub/issues",
            StatusCode::INTERNAL_SERVER_ERROR,
            Duration::from_secs(12),
        );

        let outbox = AlertOutboxHealth {
            pending_count: 3,
            failed_last_24h: 1,
            last_error: None,
            last_error_at: None,
        };
        let text = metrics.render_prometheus(7, Some(&outbox));

        assert!(text.contains("# TYPE mchub_build_info gauge\nmchub_build_info{version=\""));
        assert!(text.contains("mchub_http_requests_in_flight 1\n"));
        assert!(text.contains(
            "mchub_http_requests_total{method=\"GET\",route=\"/api/hub/health\",status_class=\"2xx\"} 2\n"
        ));
        assert!(text.contains(
            "mchub_http_requests_total{method=\"POST\",route=\"/api/hub/issues\",status_class=\"5xx\"} 1\n"
        ));
        assert!(text.contains("mchub_http_request_duration_seconds_bucket{le=\"0.005\"} 1\n"));
        assert!(text.contains("mchub_http_request_duration_seconds_bucket{le=\"0.05\"} 1\n"));
        assert!(text.contains("mchub_http_request_duration_seconds_bucket{le=\"0.1\"} 2\n"));
        assert!(text.contains("mchub_http_request_duration_seconds_bucket{le=\"10\"} 2\n"));
        assert!(text.contains("mchub_http_request_duration_seconds_bucket{le=\"+Inf\"} 3\n"));
        assert!(text.contains("mchub_http_request_duration_seconds_sum 12.084000\n"));
        assert!(text.contains("mchub_http_request_duration_seconds_count 3\n"));
        assert!(text.contains("mchub_ws_connections_active 7\n"));
        assert!(text.contains("mchub_alert_outbox_rows{state=\"pending\"} 3\n"));
        assert!(text.contains("mchub_alert_outbox_rows{state=\"failed_last_24h\"} 1\n"));

        drop(guard);
        // Simulate a concurrent finite-bucket increment observed before duration_count updates.
        metrics.duration_buckets[0].fetch_add(5, Ordering::Relaxed);
        let skewed = metrics.render_prometheus(0, None);
        assert!(skewed.contains("mchub_http_requests_in_flight 0\n"));
        assert!(!skewed.contains("mchub_alert_outbox_rows"));
        let bucket_values: Vec<u64> = skewed
            .lines()
            .filter(|line| line.starts_with("mchub_http_request_duration_seconds_bucket{"))
            .map(|line| {
                line.rsplit_once(' ')
                    .expect("bucket line contains count")
                    .1
                    .parse::<u64>()
                    .expect("bucket count parses as u64")
            })
            .collect();
        assert_eq!(bucket_values.len(), DURATION_BUCKET_BOUNDS.len() + 1);
        assert!(bucket_values.windows(2).all(|pair| pair[0] <= pair[1]));
        assert_eq!(bucket_values.last().copied(), Some(7));
        assert!(skewed.contains("mchub_http_request_duration_seconds_count 7\n"));
    }

    #[test]
    fn constant_time_bearer_matches_validates_strictly() {
        let mut headers = HeaderMap::new();
        assert!(!constant_time_bearer_matches(&headers, "secret-token"));

        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer secret-token"),
        );
        assert!(constant_time_bearer_matches(&headers, "secret-token"));
        assert!(!constant_time_bearer_matches(&headers, "secret-toke"));
        assert!(!constant_time_bearer_matches(&headers, "secret-token-2"));
        assert!(!constant_time_bearer_matches(&headers, ""));

        headers.append(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer secret-token"),
        );
        assert!(!constant_time_bearer_matches(&headers, "secret-token"));

        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Basic secret-token"),
        );
        assert!(!constant_time_bearer_matches(&headers, "secret-token"));
    }

    #[test]
    fn loopback_scrape_guard_honors_peer_and_trusted_proxy_headers() {
        let mut cfg = Config::default_for_tests(
            "127.0.0.1:8080".parse().unwrap(),
            PathBuf::from("/tmp/mchub-metrics-data"),
            PathBuf::from("/tmp/mchub-metrics-dist"),
        );
        let loopback_peer: SocketAddr = "127.0.0.1:43210".parse().unwrap();
        let remote_peer: SocketAddr = "203.0.113.5:43210".parse().unwrap();
        let headers = HeaderMap::new();

        assert!(!is_loopback_scrape_allowed(&cfg, &headers, None, false));
        assert!(!is_loopback_scrape_allowed(
            &cfg,
            &headers,
            Some(remote_peer),
            false,
        ));
        assert!(is_loopback_scrape_allowed(
            &cfg,
            &headers,
            Some(loopback_peer),
            false,
        ));
        assert!(!is_loopback_scrape_allowed(
            &cfg,
            &headers,
            Some(loopback_peer),
            true,
        ));

        let mut proxied_remote = HeaderMap::new();
        proxied_remote.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.9"));
        assert!(!is_loopback_scrape_allowed(
            &cfg,
            &proxied_remote,
            Some(loopback_peer),
            false,
        ));

        cfg.trust_proxy = true;
        let mut via_header = HeaderMap::new();
        via_header.insert(header::VIA, HeaderValue::from_static("1.1 caddy"));
        assert!(!is_loopback_scrape_allowed(
            &cfg,
            &via_header,
            Some(loopback_peer),
            false,
        ));

        let mut proxied_local = HeaderMap::new();
        proxied_local.insert("x-forwarded-for", HeaderValue::from_static("127.0.0.1"));
        assert!(!is_loopback_scrape_allowed(
            &cfg,
            &proxied_local,
            Some(loopback_peer),
            false,
        ));
    }

    #[test]
    fn parse_healthcheck_url_allows_only_plain_http_loopback_without_credentials() {
        assert!(parse_healthcheck_url("http://127.0.0.1:8080/api/hub/ready").is_ok());
        assert!(parse_healthcheck_url("http://127.0.0.42:9000/api/hub/ready?x=1").is_ok());
        assert!(parse_healthcheck_url("http://[::1]:8080/api/hub/ready").is_ok());
        assert!(parse_healthcheck_url("http://localhost:8080/api/hub/ready").is_ok());

        for rejected in [
            "https://127.0.0.1:8080/api/hub/ready",
            "http://example.com/api/hub/ready",
            "http://localhost.example.com:8080/api/hub/ready",
            "http://192.168.1.20:8080/api/hub/ready",
            "http://[::2]:8080/api/hub/ready",
            "http://user:pass@127.0.0.1:8080/api/hub/ready",
            "http://user@127.0.0.1:8080/api/hub/ready",
            "http://:pass@127.0.0.1:8080/api/hub/ready",
            "file:///etc/passwd",
        ] {
            assert!(
                parse_healthcheck_url(rejected).is_err(),
                "expected '{rejected}' to be rejected"
            );
        }

        assert_eq!(
            default_healthcheck_url_from_bind(None),
            "http://127.0.0.1:8080/api/hub/ready"
        );
        assert_eq!(
            default_healthcheck_url_from_bind(Some("0.0.0.0:9090")),
            "http://127.0.0.1:9090/api/hub/ready"
        );
        assert_eq!(
            default_healthcheck_url_from_bind(Some("[::]:9090")),
            "http://[::1]:9090/api/hub/ready"
        );
    }

    #[test]
    fn run_healthcheck_cli_handles_200_and_503_responses() {
        let (ok_addr, ok_handle) =
            spawn_stub_http_server("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        let ok_args = vec![
            "--url".to_string(),
            format!("http://{ok_addr}/api/hub/ready"),
            "--timeout".to_string(),
            "3".to_string(),
        ];
        assert_eq!(run_healthcheck_cli(&ok_args), 0);
        ok_handle.join().expect("join 200 stub server");

        let (err_addr, err_handle) = spawn_stub_http_server(
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\n\r\nfail",
        );
        let err_args = vec![
            "--url".to_string(),
            format!("http://{err_addr}/api/hub/ready"),
            "--timeout".to_string(),
            "3".to_string(),
        ];
        assert_eq!(run_healthcheck_cli(&err_args), 1);
        err_handle.join().expect("join 503 stub server");

        assert_eq!(
            run_healthcheck_cli(&["--timeout".to_string(), "0".to_string()]),
            2
        );
        assert_eq!(
            run_healthcheck_cli(&["--url".to_string(), "https://127.0.0.1:8080/".to_string()]),
            2
        );
    }
}
