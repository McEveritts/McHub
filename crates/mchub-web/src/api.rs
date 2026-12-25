//! HTTP fetch client, URL routing helpers, WebSocket URL builder, and date/text formatting.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use mchub_models::ApiErrorResponse;
use serde::de::DeserializeOwned;
use serde::Serialize;
use wasm_bindgen::JsCast;
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    AbortController, AbortSignal, Headers, Request, RequestCache, RequestCredentials, RequestInit,
    Response, UrlSearchParams,
};

#[derive(Clone, Debug)]
pub struct ApiErr {
    pub status: u16,
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for ApiErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ApiErr {}

impl ApiErr {
    fn network(msg: impl Into<String>) -> Self {
        Self {
            status: 0,
            code: "network_error".to_string(),
            message: msg.into(),
        }
    }
}

thread_local! {
    static UNAUTHORIZED_HOOK: RefCell<Option<Rc<dyn Fn()>>> = RefCell::new(None);
}

/// Register a centralized callback invoked whenever an authenticated API request returns HTTP 401.
pub fn set_unauthorized_handler(handler: impl Fn() + 'static) {
    UNAUTHORIZED_HOOK.with(|slot| {
        *slot.borrow_mut() = Some(Rc::new(handler));
    });
}

/// Clear the centralized HTTP 401 handler (called on root unmount).
pub fn clear_unauthorized_handler() {
    UNAUTHORIZED_HOOK.with(|slot| {
        *slot.borrow_mut() = None;
    });
}

#[cfg(test)]
pub(crate) fn should_notify_unauthorized(path: &str, status: u16, message: &str) -> bool {
    should_notify_unauthorized_with_code(path, status, "", message)
}

pub(crate) fn should_notify_unauthorized_with_code(
    path: &str,
    status: u16,
    code: &str,
    message: &str,
) -> bool {
    if status != 401 {
        return false;
    }
    let path_only = path.split('?').next().unwrap_or(path);
    if matches!(
        path_only,
        "/api/hub/auth/login"
            | "/api/hub/auth/logout"
            | "/api/hub/config"
            | "/api/hub/health"
            | "/api/hub/ready"
    ) {
        return false;
    }
    // Updater step-up password failures emit an explicit machine-readable `step_up_failed`
    // code so genuine session expiry / Jellyfin revocations still trigger logout immediately.
    if matches!(
        path_only,
        "/api/hub/admin/updates/apply" | "/api/hub/admin/updates/rollback"
    ) {
        return code != "step_up_failed";
    }
    // Wrong Seerr or account-delete passwords also return 401; only expire the McHub
    // session when the error comes from McHub's session extractor or Jellyfin revocation.
    if matches!(
        path_only,
        "/api/hub/seerr/connect" | "/api/hub/account/delete"
    ) {
        if matches!(
            code,
            "seerr_auth_failed"
                | "seerr_invalid_credentials"
                | "seerr_not_connected"
                | "seerr_session_expired"
                | "invalid_credentials"
        ) {
            return false;
        }
        return matches!(
            message,
            "Authentication required"
                | "Session expired or invalid"
                | "Session invalid"
                | "Session expired or revoked in Jellyfin"
                | "Jellyfin account is disabled"
        );
    }
    true
}

fn notify_if_unauthorized(path: &str, status: u16, code: &str, message: &str) {
    if !should_notify_unauthorized_with_code(path, status, code, message) {
        return;
    }
    let hook = UNAUTHORIZED_HOOK.with(|slot| slot.borrow().clone());
    if let Some(cb) = hook {
        cb();
    }
}

/// Coordinates aborting superseded or unmounted in-flight HTTP requests.
#[derive(Clone, Default)]
pub struct RequestCanceler {
    current: Rc<RefCell<Option<AbortController>>>,
    seq: Rc<Cell<u64>>,
}

impl RequestCanceler {
    pub fn new() -> Self {
        Self::default()
    }

    fn next_signal(&self) -> (u64, Option<AbortSignal>) {
        let next = self.seq.get().wrapping_add(1);
        self.seq.set(next);
        let prev = self.current.borrow_mut().take();
        if let Some(prev) = prev {
            prev.abort();
        }
        let controller = AbortController::new().ok();
        let signal = controller.as_ref().map(AbortController::signal);
        *self.current.borrow_mut() = controller;
        (next, signal)
    }

    fn is_current(&self, seq: u64) -> bool {
        self.seq.get() == seq
    }

    fn clear_if_current(&self, seq: u64) {
        if self.seq.get() == seq {
            *self.current.borrow_mut() = None;
        }
    }

    pub fn abort(&self) {
        self.seq.set(self.seq.get().wrapping_add(1));
        let prev = self.current.borrow_mut().take();
        if let Some(prev) = prev {
            prev.abort();
        }
    }
}

fn is_abort_error(err: &JsValue) -> bool {
    err.is_object()
        && js_sys::Reflect::get(err, &JsValue::from_str("name"))
            .ok()
            .and_then(|v| v.as_string())
            .is_some_and(|name| name == "AbortError")
}

async fn request_json_with_signal<T: DeserializeOwned>(
    method: &str,
    path: &str,
    body_json: Option<String>,
    signal: Option<&AbortSignal>,
    canceler: Option<(&RequestCanceler, u64)>,
) -> Option<Result<T, ApiErr>> {
    let answer = request_text_with_signal(method, path, body_json, signal, canceler).await?;
    Some(answer.and_then(|(status, text)| {
        serde_json::from_str::<T>(&text).map_err(|err| ApiErr {
            status,
            code: "decode_error".to_string(),
            message: format!("Failed to parse server response: {err}"),
        })
    }))
}

/// HTTP status and body of a successful answer.
async fn request_text_with_signal(
    method: &str,
    path: &str,
    body_json: Option<String>,
    signal: Option<&AbortSignal>,
    canceler: Option<(&RequestCanceler, u64)>,
) -> Option<Result<(u16, String), ApiErr>> {
    let is_stale = move || canceler.is_some_and(|(c, seq)| !c.is_current(seq));
    let Some(window) = web_sys::window() else {
        return Some(Err(ApiErr::network("Browser window unavailable")));
    };

    let init = RequestInit::new();
    init.set_method(method);
    init.set_credentials(RequestCredentials::Include);
    if method == "GET" {
        init.set_cache(RequestCache::NoStore);
    }
    if let Some(sig) = signal {
        init.set_signal(Some(sig));
    }

    let headers = match Headers::new() {
        Ok(h) => h,
        Err(_) => return Some(Err(ApiErr::network("Failed to create request headers"))),
    };
    let _ = headers.set("Accept", "application/json");
    if let Some(json) = body_json {
        let _ = headers.set("Content-Type", "application/json");
        init.set_body(&JsValue::from_str(&json));
    }
    init.set_headers(&headers);

    let request = match Request::new_with_str_and_init(path, &init) {
        Ok(req) => req,
        Err(_) => return Some(Err(ApiErr::network("Failed to build HTTP request"))),
    };

    let resp_val = match JsFuture::from(window.fetch_with_request(&request)).await {
        Ok(val) => val,
        Err(err) => {
            if is_stale() || (signal.is_some() && is_abort_error(&err)) {
                return None;
            }
            return Some(Err(ApiErr::network(
                "Network request failed. Check your connection.",
            )));
        }
    };
    if is_stale() {
        return None;
    }

    let resp: Response = match resp_val.dyn_into() {
        Ok(r) => r,
        Err(_) => return Some(Err(ApiErr::network("Invalid HTTP response object"))),
    };

    let status = resp.status();
    let text_promise = match resp.text() {
        Ok(p) => p,
        Err(_) => return Some(Err(ApiErr::network("Failed to read response body"))),
    };
    let text_val = match JsFuture::from(text_promise).await {
        Ok(val) => val,
        Err(err) => {
            if is_stale() || (signal.is_some() && is_abort_error(&err)) {
                return None;
            }
            return Some(Err(ApiErr::network("Failed to decode response body")));
        }
    };
    if is_stale() {
        return None;
    }
    let text = text_val.as_string().unwrap_or_default();

    if !resp.ok() {
        let err = if let Ok(parsed) = serde_json::from_str::<ApiErrorResponse>(&text) {
            ApiErr {
                status,
                code: parsed.code,
                message: parsed.error,
            }
        } else {
            let trimmed = text.trim();
            let fallback = if !trimmed.is_empty()
                && !trimmed.starts_with('<')
                && !trimmed.starts_with('{')
                && !trimmed.starts_with('[')
                && trimmed.len() <= 240
            {
                trimmed.to_string()
            } else {
                format!("Something went wrong ({status}). Try again.")
            };
            ApiErr {
                status,
                code: format!("http_{status}"),
                message: fallback,
            }
        };
        notify_if_unauthorized(path, status, &err.code, &err.message);
        return Some(Err(err));
    }

    Some(Ok((status, text)))
}

async fn request_json<T: DeserializeOwned>(
    method: &str,
    path: &str,
    body_json: Option<String>,
) -> Result<T, ApiErr> {
    request_json_with_signal(method, path, body_json, None, None)
        .await
        .unwrap_or_else(|| Err(ApiErr::network("Request aborted.")))
}

pub async fn api_get<T: DeserializeOwned>(path: &str) -> Result<T, ApiErr> {
    request_json("GET", path, None).await
}

/// `GET` for a body that need not be JSON. Given up after `timeout_ms`, because a connection that
/// went away silently may otherwise never answer.
pub async fn api_get_text(path: &str, timeout_ms: u32) -> Result<String, ApiErr> {
    let controller = AbortController::new().ok();
    let signal = controller.as_ref().map(AbortController::signal);
    let _timeout =
        controller.map(|c| gloo_timers::callback::Timeout::new(timeout_ms, move || c.abort()));
    request_text_with_signal("GET", path, None, signal.as_ref(), None)
        .await
        .unwrap_or_else(|| Err(ApiErr::network("The request took too long.")))
        .map(|(_, text)| text)
}

/// Perform a `GET` request linked to `canceler`, aborting any prior in-flight
/// request on the same canceler. Returns `None` when aborted or superseded.
pub async fn get_json_cancellable<T: DeserializeOwned>(
    path: &str,
    canceler: &RequestCanceler,
) -> Option<Result<T, ApiErr>> {
    let (seq, signal) = canceler.next_signal();
    let outcome =
        request_json_with_signal("GET", path, None, signal.as_ref(), Some((canceler, seq))).await;
    canceler.clear_if_current(seq);
    outcome.filter(|_| canceler.is_current(seq))
}

/// Response payload returned by `GET /api/hub/chat/search`.
#[derive(Clone, Debug, Default, serde::Deserialize, PartialEq, Eq)]
pub struct ChatSearchResponse {
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub messages: Vec<mchub_models::ChatMessage>,
    #[serde(default)]
    pub has_more: bool,
}

/// Maximum pagination offset accepted by `GET /api/hub/chat/search`.
pub const CHAT_SEARCH_MAX_OFFSET: usize = 10_000;

/// Build a validated `GET /api/hub/chat/search` request URL.
/// Returns `None` when the trimmed query is empty, exceeds `MAX_SEARCH_QUERY_CHARS`,
/// or when `channel` is non-empty and fails slug validation.
pub fn build_chat_search_url(
    query: &str,
    channel: Option<&str>,
    limit: usize,
    offset: usize,
) -> Option<String> {
    let trimmed = query.trim();
    if trimmed.is_empty() || trimmed.chars().count() > mchub_models::MAX_SEARCH_QUERY_CHARS {
        return None;
    }
    let validated_channel = match channel.map(str::trim).filter(|s| !s.is_empty()) {
        Some(slug) => {
            if !mchub_models::is_valid_channel_slug(slug) {
                return None;
            }
            Some(slug)
        }
        None => None,
    };
    let max_limit = usize::try_from(mchub_models::MAX_CHAT_PAGE_LIMIT).unwrap_or(150);
    let eff_limit = limit.clamp(1, max_limit);
    let eff_offset = offset.min(CHAT_SEARCH_MAX_OFFSET);
    let mut url = format!(
        "/api/hub/chat/search?q={}&limit={eff_limit}&offset={eff_offset}",
        encode_uri_component(trimmed)
    );
    if let Some(slug) = validated_channel {
        url.push_str("&channel=");
        url.push_str(&encode_uri_component(slug));
    }
    Some(url)
}

/// Search chat messages across all active channels & threads (or a single channel when
/// `channel` is `Some`), cancelling any superseded in-flight search on `canceler`.
pub async fn search_chat_messages(
    query: &str,
    channel: Option<&str>,
    limit: usize,
    offset: usize,
    canceler: &RequestCanceler,
) -> Option<Result<ChatSearchResponse, ApiErr>> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Some(Err(ApiErr {
            status: 400,
            code: "bad_request".to_string(),
            message: "Search query must not be empty.".to_string(),
        }));
    }
    if trimmed.chars().count() > mchub_models::MAX_SEARCH_QUERY_CHARS {
        return Some(Err(ApiErr {
            status: 400,
            code: "bad_request".to_string(),
            message: format!(
                "Search query exceeds {} characters.",
                mchub_models::MAX_SEARCH_QUERY_CHARS
            ),
        }));
    }
    let Some(url) = build_chat_search_url(trimmed, channel, limit, offset) else {
        return Some(Err(ApiErr {
            status: 400,
            code: "bad_request".to_string(),
            message: "Invalid channel filter.".to_string(),
        }));
    };
    get_json_cancellable::<ChatSearchResponse>(&url, canceler).await
}

pub async fn api_post<B: Serialize, T: DeserializeOwned>(
    path: &str,
    body: &B,
) -> Result<T, ApiErr> {
    let json = serde_json::to_string(body).map_err(|err| ApiErr {
        status: 0,
        code: "encode_error".to_string(),
        message: format!("Failed to serialize request: {err}"),
    })?;
    request_json("POST", path, Some(json)).await
}

pub async fn api_post_empty<T: DeserializeOwned>(path: &str) -> Result<T, ApiErr> {
    request_json("POST", path, None).await
}

/// Send a Web Push self-test notification to the signed-in user's registered devices.
pub async fn send_test_push() -> Result<mchub_models::WebPushTestResponse, ApiErr> {
    api_post_empty("/api/hub/notifications/push/test").await
}

pub async fn api_patch<B: Serialize, T: DeserializeOwned>(
    path: &str,
    body: &B,
) -> Result<T, ApiErr> {
    let json = serde_json::to_string(body).map_err(|err| ApiErr {
        status: 0,
        code: "encode_error".to_string(),
        message: format!("Failed to serialize request: {err}"),
    })?;
    request_json("PATCH", path, Some(json)).await
}

pub async fn api_put<B: Serialize, T: DeserializeOwned>(path: &str, body: &B) -> Result<T, ApiErr> {
    let json = serde_json::to_string(body).map_err(|err| ApiErr {
        status: 0,
        code: "encode_error".to_string(),
        message: format!("Failed to serialize request: {err}"),
    })?;
    request_json("PUT", path, Some(json)).await
}

pub async fn api_delete<T: DeserializeOwned>(path: &str) -> Result<T, ApiErr> {
    request_json("DELETE", path, None).await
}

pub async fn api_post_binary<T: DeserializeOwned>(
    path: &str,
    blob: &web_sys::Blob,
    content_type: &str,
) -> Result<T, ApiErr> {
    let window = web_sys::window().ok_or_else(|| ApiErr::network("Browser window unavailable"))?;

    let init = RequestInit::new();
    init.set_method("POST");
    init.set_credentials(RequestCredentials::Include);
    init.set_body(blob.as_ref());

    let headers =
        Headers::new().map_err(|_| ApiErr::network("Failed to create request headers"))?;
    let _ = headers.set("Accept", "application/json");
    let _ = headers.set("Content-Type", content_type);
    init.set_headers(&headers);

    let request = Request::new_with_str_and_init(path, &init)
        .map_err(|_| ApiErr::network("Failed to build upload request"))?;

    let resp_val = JsFuture::from(window.fetch_with_request(&request))
        .await
        .map_err(|_| ApiErr::network("Network upload failed. Check your connection."))?;

    let resp: Response = resp_val
        .dyn_into()
        .map_err(|_| ApiErr::network("Invalid HTTP response object"))?;

    let status = resp.status();
    let text_promise = resp
        .text()
        .map_err(|_| ApiErr::network("Failed to read response body"))?;
    let text_val = JsFuture::from(text_promise)
        .await
        .map_err(|_| ApiErr::network("Failed to decode response body"))?;
    let text = text_val.as_string().unwrap_or_default();

    if !resp.ok() {
        let err = if let Ok(parsed) = serde_json::from_str::<ApiErrorResponse>(&text) {
            ApiErr {
                status,
                code: parsed.code,
                message: parsed.error,
            }
        } else {
            ApiErr {
                status,
                code: format!("http_{status}"),
                message: format!("Upload failed ({status})"),
            }
        };
        notify_if_unauthorized(path, status, &err.code, &err.message);
        return Err(err);
    }

    serde_json::from_str::<T>(&text).map_err(|err| ApiErr {
        status,
        code: "decode_error".to_string(),
        message: format!("Failed to parse upload response: {err}"),
    })
}

pub fn current_pathname() -> String {
    web_sys::window()
        .and_then(|w| w.location().pathname().ok())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "/".to_string())
}

pub fn current_search() -> String {
    web_sys::window()
        .and_then(|w| w.location().search().ok())
        .unwrap_or_default()
}

pub fn query_param(name: &str) -> Option<String> {
    let search = current_search();
    if search.is_empty() {
        return None;
    }
    UrlSearchParams::new_with_str(&search).ok()?.get(name)
}

pub fn push_url(path: &str) {
    if let Some(window) = web_sys::window() {
        if let Ok(history) = window.history() {
            let _ = history.push_state_with_url(&JsValue::NULL, "", Some(path));
        }
    }
}

pub fn replace_url(path: &str) {
    if let Some(window) = web_sys::window() {
        if let Ok(history) = window.history() {
            let _ = history.replace_state_with_url(&JsValue::NULL, "", Some(path));
        }
    }
}

/// Sanitize a post-login redirect target so open redirects and login loops are impossible.
pub fn safe_return_to(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || !trimmed.starts_with('/')
        || trimmed.starts_with("//")
        || trimmed.starts_with("/\\")
        || trimmed.contains('\r')
        || trimmed.contains('\n')
        || trimmed.contains('\0')
    {
        return "/".to_string();
    }
    let path_only = trimmed.split('?').next().unwrap_or("/");
    if path_only == "/login" || path_only.starts_with("/login/") {
        return "/".to_string();
    }
    trimmed.to_string()
}

/// RFC 3986 percent-encoding for URL query parameter values.
pub fn encode_uri_component(raw: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(*byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

/// Build an absolute `ws://` or `wss://` endpoint matching the current browser origin.
pub fn ws_endpoint(path: &str) -> Option<String> {
    let window = web_sys::window()?;
    let loc = window.location();
    let protocol = loc.protocol().ok()?;
    let host = loc.host().ok()?;
    if host.is_empty() {
        return None;
    }
    let ws_scheme = if protocol == "https:" { "wss:" } else { "ws:" };
    let normalized = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    Some(format!("{ws_scheme}//{host}{normalized}"))
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn parse_iso_ms(iso: &str) -> Option<f64> {
    let trimmed = iso.trim();
    if trimmed.is_empty() {
        return None;
    }
    let ms = js_sys::Date::parse(trimmed);
    if ms.is_nan() {
        None
    } else {
        Some(ms)
    }
}

pub fn fmt_relative_time(iso: &str) -> String {
    let Some(ms) = parse_iso_ms(iso) else {
        return "—".to_string();
    };
    let now = js_sys::Date::now();
    let diff_secs = ((now - ms) / 1000.0).floor() as i64;
    if diff_secs < 45 {
        return "just now".to_string();
    }
    if diff_secs < 3_600 {
        return format!("{}m ago", (diff_secs / 60).max(1));
    }
    if diff_secs < 86_400 {
        return format!("{}h ago", diff_secs / 3_600);
    }
    if diff_secs < 86_400 * 7 {
        return format!("{}d ago", diff_secs / 86_400);
    }
    let d = js_sys::Date::new(&JsValue::from_f64(ms));
    let now_d = js_sys::Date::new_0();
    let month = MONTHS.get(d.get_month() as usize).copied().unwrap_or("Jan");
    let day = d.get_date();
    if d.get_full_year() == now_d.get_full_year() {
        format!("{month} {day}")
    } else {
        format!("{month} {day}, {}", d.get_full_year())
    }
}

pub fn fmt_short_time(iso: &str) -> String {
    let Some(ms) = parse_iso_ms(iso) else {
        return "—".to_string();
    };
    let d = js_sys::Date::new(&JsValue::from_f64(ms));
    format!("{:02}:{:02}", d.get_hours(), d.get_minutes())
}

pub fn fmt_date_time(iso: &str) -> String {
    let Some(ms) = parse_iso_ms(iso) else {
        return "—".to_string();
    };
    let d = js_sys::Date::new(&JsValue::from_f64(ms));
    let month = MONTHS.get(d.get_month() as usize).copied().unwrap_or("Jan");
    format!(
        "{month} {}, {} · {:02}:{:02}",
        d.get_date(),
        d.get_full_year(),
        d.get_hours(),
        d.get_minutes()
    )
}

/// Epoch milliseconds for an ISO-8601 timestamp (`None` when unparseable).
pub fn iso_to_ms(iso: &str) -> Option<f64> {
    parse_iso_ms(iso)
}

fn day_key_of(d: &js_sys::Date) -> i64 {
    i64::from(d.get_full_year()) * 10_000 + i64::from(d.get_month()) * 100 + i64::from(d.get_date())
}

/// Local calendar-day key (`yyyy*10000 + month*100 + day`) for an ISO timestamp.
pub fn local_day_key(iso: &str) -> Option<i64> {
    let ms = parse_iso_ms(iso)?;
    Some(day_key_of(&js_sys::Date::new(&JsValue::from_f64(ms))))
}

/// Quiet stream date-separator label: `Today`, `Yesterday`, `Dec 8`, or `Dec 8, 2025`.
pub fn fmt_day_separator(iso: &str) -> String {
    let Some(ms) = parse_iso_ms(iso) else {
        return String::new();
    };
    let d = js_sys::Date::new(&JsValue::from_f64(ms));
    let now = js_sys::Date::new_0();
    let today_key = day_key_of(&now);
    let yesterday = js_sys::Date::new_with_year_month_day(
        now.get_full_year(),
        now.get_month() as i32,
        now.get_date() as i32 - 1,
    );
    let key = day_key_of(&d);
    if key == today_key {
        return "Today".to_string();
    }
    if key == day_key_of(&yesterday) {
        return "Yesterday".to_string();
    }
    let month = MONTHS.get(d.get_month() as usize).copied().unwrap_or("Jan");
    if d.get_full_year() == now.get_full_year() {
        format!("{month} {}", d.get_date())
    } else {
        format!("{month} {}, {}", d.get_date(), d.get_full_year())
    }
}

/// Move keyboard focus to the element with `id`, if it exists and is focusable.
pub fn focus_by_id(id: &str) {
    if let Some(el) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id(id))
    {
        if let Ok(html) = el.dyn_into::<web_sys::HtmlElement>() {
            let _ = html.focus();
        }
    }
}

/// Whether a DOM event originated inside an element matching `selector`
/// (used for outside-click dismissal of popovers and menus).
pub fn event_within(ev: &web_sys::Event, selector: &str) -> bool {
    ev.target()
        .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
        .and_then(|el| el.closest(selector).ok().flatten())
        .is_some()
}

/// Extract 1–2 uppercase initials from a display name or username, ignoring
/// trailing or standalone parenthesized/bracketed qualifiers such as `(Admin)`.
pub fn initials(name: &str) -> String {
    let words: Vec<&str> = name
        .split_whitespace()
        .filter(|w| !w.is_empty() && !w.starts_with('(') && !w.starts_with('['))
        .collect();

    let mut out = String::new();
    for word in words.iter().take(2) {
        if let Some(ch) = word.chars().find(|c| c.is_alphanumeric()) {
            for uc in ch.to_uppercase() {
                out.push(uc);
            }
        }
    }

    if out.is_empty() {
        if let Some(ch) = name.chars().find(|c| c.is_alphanumeric()) {
            for uc in ch.to_uppercase() {
                out.push(uc);
            }
        }
    }

    if out.is_empty() {
        "?".to_string()
    } else {
        out
    }
}

/// Remove redundant admin role suffixes like ` (Admin)` or ` [Admin]` from a display name.
pub fn clean_display_name(raw: &str) -> String {
    let mut s = raw.trim();
    loop {
        let next = s
            .strip_suffix(" (Admin)")
            .or_else(|| s.strip_suffix(" (admin)"))
            .or_else(|| s.strip_suffix(" [Admin]"))
            .or_else(|| s.strip_suffix(" [admin]"));
        match next {
            Some(stripped) => s = stripped.trim_end(),
            None => break,
        }
    }
    if s.is_empty() {
        raw.trim().to_string()
    } else {
        s.to_string()
    }
}

/// Format a runtime in minutes (`45m`, `2h`, `1h 42m`, or empty string for `0`).
pub fn format_runtime(minutes: u32) -> String {
    match minutes {
        0 => String::new(),
        m if m < 60 => format!("{m}m"),
        m if m.is_multiple_of(60) => format!("{}h", m / 60),
        m => format!("{}h {}m", m / 60, m % 60),
    }
}

/// Translate raw Jellyfin PascalCase transcode reasons into plain English.
pub fn humanize_transcode_reason(raw: &str) -> String {
    let trimmed = raw.trim();
    match trimmed {
        "AudioCodecNotSupported" => "Audio converted for this device".to_string(),
        "SubtitleCodecNotSupported" => "Subtitles burned in for this device".to_string(),
        "VideoCodecNotSupported" => "Video converted for this device".to_string(),
        "ContainerNotSupported" => "Stream format adapted for device".to_string(),
        "ContainerBitrateExceedsLimit" => "Quality adjusted to match connection speed".to_string(),
        "VideoResolutionNotSupported" => "Resolution scaled for screen".to_string(),
        "VideoBitDepthNotSupported" | "VideoRangeNotSupported" => {
            "HDR tone-mapped for display".to_string()
        }
        other => {
            if other.is_empty() {
                return String::new();
            }
            let mut words: Vec<String> = Vec::new();
            let mut current = String::new();
            let chars: Vec<char> = other.chars().collect();
            for (i, &ch) in chars.iter().enumerate() {
                if ch == '_' || ch == '-' || ch.is_whitespace() {
                    if !current.is_empty() {
                        words.push(std::mem::take(&mut current));
                    }
                    continue;
                }
                let prev = i.checked_sub(1).and_then(|idx| chars.get(idx)).copied();
                let next = chars.get(i + 1).copied();
                let boundary = ch.is_uppercase()
                    && !current.is_empty()
                    && (prev
                        .map(|p| p.is_lowercase() || p.is_ascii_digit())
                        .unwrap_or(false)
                        || next.map(|n| n.is_lowercase()).unwrap_or(false));
                if boundary {
                    words.push(std::mem::take(&mut current));
                }
                current.push(ch);
            }
            if !current.is_empty() {
                words.push(current);
            }
            if words.is_empty() {
                return other.to_string();
            }
            let mut sentence = String::new();
            for (idx, word) in words.iter().enumerate() {
                if idx > 0 {
                    sentence.push(' ');
                }
                let lower = word.to_lowercase();
                if idx == 0 {
                    let mut c = lower.chars();
                    if let Some(first) = c.next() {
                        for uc in first.to_uppercase() {
                            sentence.push(uc);
                        }
                        sentence.push_str(c.as_str());
                    }
                } else {
                    sentence.push_str(&lower);
                }
            }
            sentence
        }
    }
}

/// Detect the current device's form factor and a human-readable label.
pub fn detect_device_profile() -> (mchub_models::DeviceFormFactor, String) {
    use mchub_models::DeviceFormFactor;

    let Some(window) = web_sys::window() else {
        return (DeviceFormFactor::Desktop, "Web Browser".to_string());
    };

    let ua = window.navigator().user_agent().unwrap_or_default();
    let ua_lower = ua.to_ascii_lowercase();
    let width = window
        .inner_width()
        .ok()
        .and_then(|v| v.as_f64())
        .unwrap_or(1280.0);

    let is_dual_segment = window
        .match_media("(horizontal-viewport-segments: 2)")
        .ok()
        .flatten()
        .map(|m| m.matches())
        .unwrap_or(false)
        || window
            .match_media("(vertical-viewport-segments: 2)")
            .ok()
            .flatten()
            .map(|m| m.matches())
            .unwrap_or(false);

    if is_dual_segment
        || ua_lower.contains("sm-f9")
        || ua_lower.contains("sm-f7")
        || ua_lower.contains("pixel fold")
        || ua_lower.contains("surface duo")
        || ua_lower.contains("fold")
    {
        return (DeviceFormFactor::Foldable, "Foldable Display".to_string());
    }

    if ua_lower.contains("appletv")
        || ua_lower.contains("roku")
        || ua_lower.contains("android tv")
        || ua_lower.contains("googletv")
        || ua_lower.contains("smart-tv")
        || ua_lower.contains("tizen")
        || ua_lower.contains("webos")
        || ua_lower.contains("aft")
    {
        return (DeviceFormFactor::Tv, "TV Browser".to_string());
    }

    if ua_lower.contains("iphone") || ua_lower.contains("ipod") {
        return (DeviceFormFactor::Phone, "iPhone".to_string());
    }

    if ua_lower.contains("ipad") {
        return (DeviceFormFactor::Tablet, "iPad".to_string());
    }

    let max_touch_points = js_sys::Reflect::get(
        window.navigator().as_ref(),
        &JsValue::from_str("maxTouchPoints"),
    )
    .ok()
    .and_then(|v| v.as_f64())
    .unwrap_or(0.0);

    if ua_lower.contains("macintosh") && max_touch_points > 1.0 {
        return (DeviceFormFactor::Tablet, "iPad".to_string());
    }

    if ua_lower.contains("android") {
        if ua_lower.contains("mobile") || width < 700.0 {
            return (DeviceFormFactor::Phone, "Android Phone".to_string());
        }
        return (DeviceFormFactor::Tablet, "Android Tablet".to_string());
    }

    if ua_lower.contains("macintosh") || ua_lower.contains("mac os") {
        return (DeviceFormFactor::Desktop, "Mac".to_string());
    }
    if ua_lower.contains("windows") {
        return (DeviceFormFactor::Desktop, "Windows PC".to_string());
    }
    if ua_lower.contains("cros") {
        return (DeviceFormFactor::Desktop, "Chromebook".to_string());
    }
    if ua_lower.contains("linux") {
        return (DeviceFormFactor::Desktop, "Linux PC".to_string());
    }

    if width < 640.0 {
        (DeviceFormFactor::Phone, "Phone".to_string())
    } else if width < 1024.0 {
        (DeviceFormFactor::Tablet, "Tablet".to_string())
    } else {
        (DeviceFormFactor::Desktop, "Web Browser".to_string())
    }
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Format an upcoming release date concisely (`Today`, `Tomorrow`, `In 3d`, or `Dec 14`).
pub fn fmt_upcoming_date(iso: &str) -> String {
    let trimmed = iso.trim();
    let normalized = if trimmed.len() == 10 && trimmed.as_bytes().get(4) == Some(&b'-') {
        format!("{trimmed}T12:00:00Z")
    } else {
        trimmed.to_string()
    };
    let Some(ms) = parse_iso_ms(&normalized) else {
        return trimmed.to_string();
    };
    let d = js_sys::Date::new(&JsValue::from_f64(ms));
    let now = js_sys::Date::new_0();

    let target_day = days_from_civil(
        i64::from(d.get_full_year()),
        i64::from(d.get_month()) + 1,
        i64::from(d.get_date()),
    );
    let today_day = days_from_civil(
        i64::from(now.get_full_year()),
        i64::from(now.get_month()) + 1,
        i64::from(now.get_date()),
    );
    let diff_days = target_day - today_day;

    if diff_days <= 0 {
        return "Today".to_string();
    }
    if diff_days == 1 {
        return "Tomorrow".to_string();
    }
    if diff_days <= 6 {
        return format!("In {diff_days}d");
    }
    let month = MONTHS.get(d.get_month() as usize).copied().unwrap_or("Jan");
    if d.get_full_year() == now.get_full_year() {
        format!("{month} {}", d.get_date())
    } else {
        format!("{month} {}, {}", d.get_date(), d.get_full_year())
    }
}

/// Format remaining live-broadcast time (`42m left`, `1h 10m left`, or `Ending soon`).
pub fn fmt_remaining_time(end_iso: &str) -> Option<String> {
    let end_ms = parse_iso_ms(end_iso)?;
    let diff_secs = ((end_ms - js_sys::Date::now()) / 1000.0).ceil() as i64;
    if diff_secs <= 0 {
        return Some("Ending soon".to_string());
    }
    let mins = (diff_secs / 60).max(1);
    if mins < 60 {
        Some(format!("{mins}m left"))
    } else {
        let hrs = mins / 60;
        let rem = mins % 60;
        if rem == 0 {
            Some(format!("{hrs}h left"))
        } else {
            Some(format!("{hrs}h {rem}m left"))
        }
    }
}

/// Copy text to the clipboard using `navigator.clipboard` with an `execCommand` fallback
/// so plain-HTTP LAN origins also copy cleanly.
pub async fn copy_to_clipboard(text: &str) -> bool {
    let Some(window) = web_sys::window() else {
        return false;
    };
    let nav = window.navigator();
    if let Ok(raw_cb) = js_sys::Reflect::get(&nav, &JsValue::from_str("clipboard")) {
        if !raw_cb.is_undefined() && !raw_cb.is_null() {
            if let Ok(cb) = raw_cb.dyn_into::<web_sys::Clipboard>() {
                if JsFuture::from(cb.write_text(text)).await.is_ok() {
                    return true;
                }
            }
        }
    }

    let Some(doc) = window.document() else {
        return false;
    };
    let Some(body) = doc.body() else {
        return false;
    };
    let Ok(el) = doc.create_element("textarea") else {
        return false;
    };
    let Ok(ta) = el.dyn_into::<web_sys::HtmlTextAreaElement>() else {
        return false;
    };
    let _ = ta.set_attribute("class", "af-sr-only");
    let _ = ta.set_attribute("readonly", "");
    ta.set_value(text);
    if body.append_child(&ta).is_err() {
        return false;
    }
    ta.select();
    let copied = doc
        .dyn_into::<web_sys::HtmlDocument>()
        .ok()
        .and_then(|hd| hd.exec_command("copy").ok())
        .unwrap_or(false);
    ta.remove();
    copied
}

#[cfg(test)]
mod tests {
    use super::{should_notify_unauthorized, should_notify_unauthorized_with_code};

    #[test]
    fn unauthorized_filter_exempts_public_and_login_endpoints() {
        assert!(!should_notify_unauthorized(
            "/api/hub/auth/login",
            401,
            "Incorrect username or password."
        ));
        assert!(!should_notify_unauthorized(
            "/api/hub/auth/logout",
            401,
            "Session expired or invalid"
        ));
        assert!(!should_notify_unauthorized("/api/hub/config", 401, "nope"));
        assert!(!should_notify_unauthorized("/api/hub/health", 401, "nope"));
        assert!(!should_notify_unauthorized("/api/hub/ready", 401, "nope"));
        assert!(!should_notify_unauthorized(
            "/api/hub/seerr/connect",
            401,
            "Invalid Jellyseerr password"
        ));
        assert!(should_notify_unauthorized(
            "/api/hub/seerr/connect",
            401,
            "Session expired or invalid"
        ));
        assert!(!should_notify_unauthorized(
            "/api/hub/account/delete",
            401,
            "Incorrect password. Check your media account password and try again."
        ));
        assert!(should_notify_unauthorized(
            "/api/hub/account/delete",
            401,
            "Session expired or invalid"
        ));
        assert!(!should_notify_unauthorized_with_code(
            "/api/hub/admin/updates/apply",
            401,
            "step_up_failed",
            "Incorrect password. Check your media account password and try again."
        ));
        assert!(should_notify_unauthorized_with_code(
            "/api/hub/admin/updates/apply",
            401,
            "unauthorized",
            "Session expired or revoked in Jellyfin"
        ));
        assert!(!should_notify_unauthorized_with_code(
            "/api/hub/admin/updates/rollback",
            401,
            "step_up_failed",
            "Incorrect password. Check your media account password and try again."
        ));
        assert!(should_notify_unauthorized_with_code(
            "/api/hub/admin/updates/rollback",
            401,
            "unauthorized",
            "Jellyfin account is disabled"
        ));
    }

    #[test]
    fn unauthorized_filter_catches_protected_endpoints_with_401_only() {
        assert!(should_notify_unauthorized(
            "/api/hub/auth/me",
            401,
            "Session expired or invalid"
        ));
        assert!(should_notify_unauthorized(
            "/api/hub/chat/channels/tv/messages?limit=60",
            401,
            "Authentication required"
        ));
        assert!(!should_notify_unauthorized(
            "/api/hub/chat/channels/tv/messages?limit=60",
            403,
            "Forbidden"
        ));
        assert!(!should_notify_unauthorized(
            "/api/hub/issues",
            500,
            "Internal error"
        ));
        assert!(!should_notify_unauthorized_with_code(
            "/api/hub/requests/bootstrap",
            428,
            "seerr_not_connected",
            "Connect your Requests account to browse and request titles."
        ));
        assert!(!should_notify_unauthorized_with_code(
            "/api/hub/requests/discover",
            428,
            "seerr_session_expired",
            "Your Requests session expired. Please sign in again."
        ));
        assert!(!should_notify_unauthorized_with_code(
            "/api/hub/seerr/connect",
            401,
            "seerr_invalid_credentials",
            "Invalid credentials"
        ));
        assert!(should_notify_unauthorized_with_code(
            "/api/hub/requests/bootstrap",
            401,
            "unauthorized",
            "Session expired or invalid"
        ));
    }
}
