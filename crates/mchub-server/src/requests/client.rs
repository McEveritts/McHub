//! Single Seerr v3+ HTTP client choke point (`/api/v1/*`).
//!
//! Responsibilities:
//! - Loads per-user encrypted Seerr cookies and coordinates cookie rotation via
//!   `state.seerr_cookie_locks` and `crate::seerr::rotate_session_seerr_cookies`.
//! - Double-submits `XSRF-TOKEN` as `X-XSRF-TOKEN` on mutating requests, priming once via
//!   `GET /api/v1/auth/me` if absent or rejected with a CSRF 403.
//! - Translates upstream `401` (and `403` confirmed expired by a single `/api/v1/auth/me` probe)
//!   into HTTP `428 Precondition Required` (`seerr_session_expired`) — never HTTP `401` — after
//!   clearing the expired Seerr cookie jar.
//! - Streams upstream JSON responses with a strict 4 MiB cap (`413 Payload Too Large` on excess).
//! - Never forwards `JELLYSEERR_URL` or raw upstream error text to clients.

use std::time::Duration;

use axum::http::{header, Method, StatusCode};
use chrono::{Duration as ChronoDuration, NaiveDate, Utc};
use mchub_models::{DiscoverSection, MediaKind, RequestsFilter, UpcomingDrop};
use serde::de::DeserializeOwned;
use tracing::{debug, warn};

use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use crate::seerr::{
    clear_expired_seerr_session, rotate_session_seerr_cookies, CookieRotationResult,
    SEERR_EXPIRED_MSG,
};
use crate::state::AppState;

use super::upstream::{
    SeerrDiscoverItem, SeerrDiscoverPage, SeerrMeResponse, SeerrMovieDetail, SeerrPublicSettings,
    SeerrQuotaResponse, SeerrRequestCountResponse, SeerrRequestPage, SeerrRequestRecord,
    SeerrServerStatus, SeerrTvDetail,
};

pub const MAX_SEERR_JSON_BYTES: usize = 4 * 1024 * 1024;
const MAX_ERROR_SNIPPET_BYTES: usize = 64 * 1024;
const BEST_EFFORT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_UPCOMING_DROPS: usize = 12;

pub fn seerr_not_connected_error() -> ApiError {
    ApiError::with_code(
        StatusCode::PRECONDITION_REQUIRED,
        "seerr_not_connected",
        "Sign in to Requests to continue.",
    )
}

pub fn seerr_session_expired_error() -> ApiError {
    ApiError::with_code(
        StatusCode::PRECONDITION_REQUIRED,
        "seerr_session_expired",
        SEERR_EXPIRED_MSG,
    )
}

pub fn seerr_forbidden_error() -> ApiError {
    ApiError::with_code(
        StatusCode::FORBIDDEN,
        "seerr_forbidden",
        "You do not have permission for this action.",
    )
}

pub fn seerr_quota_exceeded_error() -> ApiError {
    ApiError::with_code(
        StatusCode::FORBIDDEN,
        "seerr_quota_exceeded",
        "You have reached your request limit.",
    )
}

pub fn seerr_already_requested_error() -> ApiError {
    ApiError::with_code(
        StatusCode::CONFLICT,
        "seerr_already_requested",
        "This title or season has already been requested.",
    )
}

fn seerr_base(state: &AppState) -> ApiResult<&str> {
    state
        .config
        .jellyseerr_url
        .as_deref()
        .map(|s| s.trim_end_matches('/'))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ApiError::with_code(
                StatusCode::SERVICE_UNAVAILABLE,
                "service_unavailable",
                "Requests service is not configured on this server.",
            )
        })
}

/// Extracts and percent-decodes `XSRF-TOKEN` from a `Cookie` header string.
pub fn extract_xsrf_token(cookie_header: &str) -> Option<String> {
    for part in cookie_header.split(';') {
        let Some((name, val)) = part.trim().split_once('=') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case("XSRF-TOKEN") {
            continue;
        }
        let raw = val.trim();
        if raw.is_empty() {
            continue;
        }
        let decoded = urlencoding::decode(raw)
            .map(std::borrow::Cow::into_owned)
            .unwrap_or_else(|_| raw.to_string());
        if !decoded.is_empty() && !decoded.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
            return Some(decoded);
        }
    }
    None
}

fn collect_set_cookies(resp: &reqwest::Response) -> Vec<String> {
    resp.headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok().map(str::to_string))
        .collect()
}

async fn read_body_capped(mut resp: reqwest::Response, max_bytes: usize) -> ApiResult<Vec<u8>> {
    if resp
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(ApiError::PayloadTooLarge(
            "Requests server response exceeded size limit.".to_string(),
        ));
    }
    let initial_cap = resp
        .content_length()
        .and_then(|len| usize::try_from(len).ok())
        .map_or(0, |len| len.min(max_bytes).min(64 * 1024));
    let mut buf = Vec::with_capacity(initial_cap);
    while let Some(chunk) = resp.chunk().await.map_err(|err| {
        warn!(error = %err.without_url(), "Failed reading Seerr response body");
        ApiError::BadGateway("Failed reading response from Requests server.".to_string())
    })? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(ApiError::PayloadTooLarge(
                "Requests server response exceeded size limit.".to_string(),
            ));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn read_error_hint_lowercase(mut resp: reqwest::Response) -> String {
    let mut buf = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        let remaining = MAX_ERROR_SNIPPET_BYTES.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        buf.extend_from_slice(&chunk[..take]);
        if buf.len() >= MAX_ERROR_SNIPPET_BYTES {
            break;
        }
    }
    if buf.is_empty() {
        return String::new();
    }
    if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&buf) {
        let mut combined = String::new();
        for key in ["message", "error", "code"] {
            if let Some(s) = json.get(key).and_then(|v| v.as_str()) {
                if !combined.is_empty() {
                    combined.push(' ');
                }
                combined.push_str(s);
            }
        }
        if !combined.is_empty() {
            return combined.to_ascii_lowercase();
        }
    }
    String::from_utf8_lossy(&buf).to_ascii_lowercase()
}

fn is_csrf_error_hint(lower: &str) -> bool {
    lower.contains("invalid csrf token")
        || lower.contains("ebadcsrf")
        || lower.contains("csrf token")
}

fn is_quota_error_hint(lower: &str) -> bool {
    lower.contains("quota")
        || lower.contains("request limit")
        || lower.contains("limit exceeded")
        || (lower.contains("limit") && lower.contains("exceeded"))
}

fn is_already_requested_hint(lower: &str) -> bool {
    lower.contains("already requested")
        || lower.contains("already available")
        || lower.contains("duplicate request")
}

async fn load_session_cookies(
    state: &AppState,
    token_hash: &str,
) -> ApiResult<(u64, Option<String>)> {
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let cookie_locks = state.seerr_cookie_locks.clone();
    let token_hash = token_hash.to_string();

    tokio::task::spawn_blocking(move || -> ApiResult<(u64, Option<String>)> {
        let cookie_gen = cookie_locks.generation(&token_hash);
        let Some(latest) = db.get_session(&token_hash)? else {
            return Err(ApiError::Unauthorized("Session expired or invalid".into()));
        };
        let cookies = latest
            .seerr_cookies_enc
            .as_deref()
            .and_then(|enc| crypto.decrypt_str(enc).ok())
            .filter(|s| !s.trim().is_empty());
        Ok((cookie_gen, cookies))
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))?
}

/// Authenticated Seerr v3+ API client bound to a single viewer's McHub session.
pub struct SeerrClient<'a> {
    state: &'a AppState,
    auth: &'a AuthUser,
}

impl<'a> SeerrClient<'a> {
    pub fn new(state: &'a AppState, auth: &'a AuthUser) -> Self {
        Self { state, auth }
    }

    /// Public unauthenticated `GET /api/v1/status`.
    pub async fn get_public_status(state: &AppState) -> ApiResult<SeerrServerStatus> {
        Self::get_public_json(state, "/api/v1/status").await
    }

    /// Public unauthenticated `GET /api/v1/settings/public`.
    pub async fn get_public_settings(state: &AppState) -> ApiResult<SeerrPublicSettings> {
        Self::get_public_json(state, "/api/v1/settings/public").await
    }

    async fn get_public_json<T: DeserializeOwned>(state: &AppState, path: &str) -> ApiResult<T> {
        let base = seerr_base(state)?;
        let url = format!("{base}{path}");
        let resp = state.http.get(&url).send().await.map_err(|err| {
            warn!(error = %err.without_url(), path, "Seerr public request failed");
            ApiError::BadGateway("Requests server is temporarily unavailable.".to_string())
        })?;
        let status = resp.status();
        if !status.is_success() {
            debug!(
                status = status.as_u16(),
                path, "Seerr public request returned non-2xx"
            );
            return Err(ApiError::BadGateway(
                "Requests server returned an unexpected response.".to_string(),
            ));
        }
        let body = read_body_capped(resp, MAX_SEERR_JSON_BYTES).await?;
        serde_json::from_slice(&body).map_err(|err| {
            warn!(error = %err, path, "Failed decoding Seerr public JSON response");
            ApiError::BadGateway("Invalid response from Requests server.".to_string())
        })
    }

    pub async fn get_me(&self) -> ApiResult<SeerrMeResponse> {
        self.request_json(Method::GET, "/api/v1/auth/me", None)
            .await
    }

    pub async fn get_user_quota(&self, seerr_user_id: u64) -> ApiResult<SeerrQuotaResponse> {
        let path = format!("/api/v1/user/{seerr_user_id}/quota");
        self.request_json(Method::GET, &path, None).await
    }

    pub async fn get_request_counts(&self) -> ApiResult<SeerrRequestCountResponse> {
        self.request_json(Method::GET, "/api/v1/request/count", None)
            .await
    }

    pub async fn discover(
        &self,
        section: DiscoverSection,
        page: u32,
    ) -> ApiResult<SeerrDiscoverPage> {
        let page = page.clamp(1, 500);
        let segment = match section {
            DiscoverSection::Trending => "trending",
            DiscoverSection::PopularMovies => "movies",
            DiscoverSection::PopularTv => "tv",
            DiscoverSection::UpcomingMovies => "movies/upcoming",
            DiscoverSection::UpcomingTv => "tv/upcoming",
        };
        let path = format!("/api/v1/discover/{segment}?page={page}");
        self.request_json(Method::GET, &path, None).await
    }

    /// Searches Seerr using percent-encoded `%20` spaces (never `+` form-encoding).
    pub async fn search(&self, query: &str, page: u32) -> ApiResult<SeerrDiscoverPage> {
        let encoded = urlencoding::encode(query.trim());
        let page = page.clamp(1, 500);
        let path = format!("/api/v1/search?query={encoded}&page={page}");
        self.request_json(Method::GET, &path, None).await
    }

    pub async fn get_movie(&self, tmdb_id: u64) -> ApiResult<SeerrMovieDetail> {
        let path = format!("/api/v1/movie/{tmdb_id}");
        self.request_json(Method::GET, &path, None).await
    }

    pub async fn get_tv(&self, tmdb_id: u64) -> ApiResult<SeerrTvDetail> {
        let path = format!("/api/v1/tv/{tmdb_id}");
        self.request_json(Method::GET, &path, None).await
    }

    pub async fn create_request(
        &self,
        payload: &serde_json::Value,
    ) -> ApiResult<SeerrRequestRecord> {
        self.request_json(Method::POST, "/api/v1/request", Some(payload))
            .await
    }

    pub async fn list_requests(
        &self,
        filter: RequestsFilter,
        take: u32,
        skip: u32,
        requested_by: Option<u64>,
    ) -> ApiResult<SeerrRequestPage> {
        let mut path = format!(
            "/api/v1/request?take={}&skip={skip}&sort=added&filter={}",
            take.clamp(1, 100),
            filter.as_str(),
        );
        if let Some(uid) = requested_by {
            path.push_str(&format!("&requestedBy={uid}"));
        }
        self.request_json(Method::GET, &path, None).await
    }

    pub async fn delete_request(&self, request_id: u64) -> ApiResult<()> {
        let path = format!("/api/v1/request/{request_id}");
        let _ = self.send_authenticated(Method::DELETE, &path, None).await?;
        Ok(())
    }

    pub async fn approve_request(&self, request_id: u64) -> ApiResult<SeerrRequestRecord> {
        let path = format!("/api/v1/request/{request_id}/approve");
        self.request_json(Method::POST, &path, None).await
    }

    pub async fn decline_request(&self, request_id: u64) -> ApiResult<SeerrRequestRecord> {
        let path = format!("/api/v1/request/{request_id}/decline");
        self.request_json(Method::POST, &path, None).await
    }

    pub async fn retry_request(&self, request_id: u64) -> ApiResult<SeerrRequestRecord> {
        let path = format!("/api/v1/request/{request_id}/retry");
        self.request_json(Method::POST, &path, None).await
    }

    async fn request_json<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        json_body: Option<&serde_json::Value>,
    ) -> ApiResult<T> {
        let bytes = self.send_authenticated(method, path, json_body).await?;
        serde_json::from_slice(&bytes).map_err(|err| {
            warn!(error = %err, path, "Failed decoding Seerr JSON response");
            ApiError::BadGateway("Invalid response from Requests server.".to_string())
        })
    }

    async fn persist_rotated_cookies(
        &self,
        initial_gen: u64,
        set_cookies: Vec<String>,
    ) -> ApiResult<()> {
        if set_cookies.is_empty() {
            return Ok(());
        }
        match rotate_session_seerr_cookies(
            self.state,
            &self.auth.session.token_hash,
            true,
            initial_gen,
            set_cookies,
        )
        .await?
        {
            CookieRotationResult::Updated(None) => {
                self.state
                    .requests
                    .invalidate_session(&self.auth.session.token_hash);
                Ok(())
            }
            CookieRotationResult::Updated(Some(_)) | CookieRotationResult::SkippedStale(_) => {
                Ok(())
            }
            CookieRotationResult::SessionMissing => {
                Err(ApiError::Unauthorized("Session expired or invalid".into()))
            }
        }
    }

    async fn expire_session(&self, checked_cookies: &str) -> ApiError {
        if let Err(err) = clear_expired_seerr_session(
            self.state,
            &self.auth.session.token_hash,
            &self.auth.session.user.id,
            checked_cookies,
        )
        .await
        {
            return err;
        }
        seerr_session_expired_error()
    }

    async fn expire_or_reload_rotated(
        &self,
        checked_cookies: &str,
        retried_rotation: &mut bool,
    ) -> ApiResult<Option<(u64, String)>> {
        clear_expired_seerr_session(
            self.state,
            &self.auth.session.token_hash,
            &self.auth.session.user.id,
            checked_cookies,
        )
        .await?;
        if !*retried_rotation {
            let (next_gen, next_cookies) =
                load_session_cookies(self.state, &self.auth.session.token_hash).await?;
            if let Some(newer) = next_cookies.filter(|c| c != checked_cookies) {
                *retried_rotation = true;
                return Ok(Some((next_gen, newer)));
            }
        }
        Ok(None)
    }

    /// Probes `GET /api/v1/auth/me` once to distinguish an expired Seerr session from a
    /// valid session lacking permission, or to prime a fresh `XSRF-TOKEN` cookie.
    ///
    /// Returns `Ok(true)` if `/auth/me` succeeded (`2xx`), `Ok(false)` if `/auth/me` rejected
    /// authentication (`401`/`403`), or `Err` on transport/5xx failure.
    async fn probe_auth_me(&self, base: &str, cookie_gen: u64, cookies: &str) -> ApiResult<bool> {
        let url = format!("{base}/api/v1/auth/me");
        let resp = self
            .state
            .http
            .get(&url)
            .header(header::COOKIE, cookies)
            .send()
            .await
            .map_err(|err| {
                warn!(error = %err.without_url(), "Seerr /auth/me probe failed");
                ApiError::BadGateway("Requests server is temporarily unavailable.".to_string())
            })?;

        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Ok(false);
        }
        if status.is_success() {
            let set_cookies = collect_set_cookies(&resp);
            self.persist_rotated_cookies(cookie_gen, set_cookies)
                .await?;
            return Ok(true);
        }
        warn!(
            status = status.as_u16(),
            "Seerr /auth/me probe returned unexpected non-2xx status"
        );
        Err(ApiError::BadGateway(
            "Requests server is temporarily unavailable.".to_string(),
        ))
    }

    async fn send_authenticated(
        &self,
        method: Method,
        path: &str,
        json_body: Option<&serde_json::Value>,
    ) -> ApiResult<Vec<u8>> {
        let base = seerr_base(self.state)?;
        let is_mutation = matches!(method, Method::POST | Method::PUT | Method::DELETE);
        let url = format!("{base}{path}");

        let (mut cookie_gen, cookies_opt) =
            load_session_cookies(self.state, &self.auth.session.token_hash).await?;
        let mut cookies = cookies_opt.ok_or_else(seerr_not_connected_error)?;

        // Prime XSRF-TOKEN once before a mutating request if absent from the cookie jar.
        if is_mutation && extract_xsrf_token(&cookies).is_none() {
            match self.probe_auth_me(base, cookie_gen, &cookies).await {
                Ok(true) => {
                    let (next_gen, next_cookies) =
                        load_session_cookies(self.state, &self.auth.session.token_hash).await?;
                    cookie_gen = next_gen;
                    cookies = next_cookies.ok_or_else(seerr_not_connected_error)?;
                }
                Ok(false) => {
                    return Err(self.expire_session(&cookies).await);
                }
                Err(_) => {
                    // Best-effort priming failure: attempt the mutation directly rather than
                    // hiding a possible upstream error.
                }
            }
        }

        let mut retried_csrf = false;
        let mut retried_rotation = false;
        loop {
            let mut req = self
                .state
                .http
                .request(method.clone(), &url)
                .header(header::COOKIE, &cookies)
                .header(header::ACCEPT, "application/json");

            if let Some(xsrf) = is_mutation.then(|| extract_xsrf_token(&cookies)).flatten() {
                req = req.header("X-XSRF-TOKEN", xsrf);
            }
            if let Some(body) = json_body {
                req = req.json(body);
            }

            let resp = req.send().await.map_err(|err| {
                warn!(error = %err.without_url(), path, "Seerr API request failed");
                ApiError::BadGateway("Requests server is temporarily unavailable.".to_string())
            })?;

            let status = resp.status();
            let set_cookies = collect_set_cookies(&resp);

            if status.is_success() {
                self.persist_rotated_cookies(cookie_gen, set_cookies)
                    .await?;
                if status == StatusCode::NO_CONTENT {
                    return Ok(Vec::new());
                }
                return read_body_capped(resp, MAX_SEERR_JSON_BYTES).await;
            }

            if status == StatusCode::UNAUTHORIZED {
                if let Some((next_gen, newer)) = self
                    .expire_or_reload_rotated(&cookies, &mut retried_rotation)
                    .await?
                {
                    cookie_gen = next_gen;
                    cookies = newer;
                    continue;
                }
                return Err(seerr_session_expired_error());
            }

            if status == StatusCode::FORBIDDEN {
                let err_hint = read_error_hint_lowercase(resp).await;

                if is_mutation && !retried_csrf && is_csrf_error_hint(&err_hint) {
                    retried_csrf = true;
                    if !set_cookies.is_empty() {
                        let _ = self.persist_rotated_cookies(cookie_gen, set_cookies).await;
                        let (next_gen, next_cookies) =
                            load_session_cookies(self.state, &self.auth.session.token_hash).await?;
                        if let Some(reloaded) = next_cookies {
                            let new_xsrf = extract_xsrf_token(&reloaded);
                            let had_new_xsrf =
                                new_xsrf.is_some() && new_xsrf != extract_xsrf_token(&cookies);
                            cookie_gen = next_gen;
                            cookies = reloaded;
                            if had_new_xsrf {
                                continue;
                            }
                        }
                    }
                    match self.probe_auth_me(base, cookie_gen, &cookies).await {
                        Ok(true) => {
                            let (next_gen, next_cookies) =
                                load_session_cookies(self.state, &self.auth.session.token_hash)
                                    .await?;
                            cookie_gen = next_gen;
                            cookies = next_cookies.ok_or_else(seerr_not_connected_error)?;
                            continue;
                        }
                        Ok(false) => {
                            if let Some((next_gen, newer)) = self
                                .expire_or_reload_rotated(&cookies, &mut retried_rotation)
                                .await?
                            {
                                cookie_gen = next_gen;
                                cookies = newer;
                                continue;
                            }
                            return Err(seerr_session_expired_error());
                        }
                        Err(e) => return Err(e),
                    }
                }

                if is_quota_error_hint(&err_hint) {
                    return Err(seerr_quota_exceeded_error());
                }

                // If `/auth/me` itself returned 403, treat as expired session without probing again.
                if path == "/api/v1/auth/me" {
                    if let Some((next_gen, newer)) = self
                        .expire_or_reload_rotated(&cookies, &mut retried_rotation)
                        .await?
                    {
                        cookie_gen = next_gen;
                        cookies = newer;
                        continue;
                    }
                    return Err(seerr_session_expired_error());
                }

                // Single probe to `/api/v1/auth/me` to distinguish expired session vs RBAC 403.
                match self.probe_auth_me(base, cookie_gen, &cookies).await? {
                    true => return Err(seerr_forbidden_error()),
                    false => {
                        if let Some((next_gen, newer)) = self
                            .expire_or_reload_rotated(&cookies, &mut retried_rotation)
                            .await?
                        {
                            cookie_gen = next_gen;
                            cookies = newer;
                            continue;
                        }
                        return Err(seerr_session_expired_error());
                    }
                }
            }

            // Persist any rotated cookies on non-auth 4xx responses (e.g. 404/409).
            if status.is_client_error() {
                let _ = self.persist_rotated_cookies(cookie_gen, set_cookies).await;
            }

            if status == StatusCode::CONFLICT {
                return Err(seerr_already_requested_error());
            }

            if status == StatusCode::NOT_FOUND {
                return Err(ApiError::NotFound(
                    "Requested title or entry was not found.".to_string(),
                ));
            }

            if status == StatusCode::TOO_MANY_REQUESTS {
                return Err(ApiError::TooManyRequests(
                    "Requests server is busy. Please try again shortly.".to_string(),
                ));
            }

            if status == StatusCode::BAD_REQUEST || status == StatusCode::UNPROCESSABLE_ENTITY {
                let err_hint = read_error_hint_lowercase(resp).await;
                if is_already_requested_hint(&err_hint) {
                    return Err(seerr_already_requested_error());
                }
                if is_quota_error_hint(&err_hint) {
                    return Err(seerr_quota_exceeded_error());
                }
                debug!(
                    status = status.as_u16(),
                    path, "Seerr rejected request parameters"
                );
                return Err(ApiError::BadRequest(
                    "Invalid request parameters.".to_string(),
                ));
            }

            warn!(
                status = status.as_u16(),
                path, "Seerr returned unexpected upstream status"
            );
            return Err(ApiError::BadGateway(
                "Requests server is temporarily unavailable.".to_string(),
            ));
        }
    }
}

/// Best-effort upstream `POST /api/v1/auth/logout` with a 5-second timeout.
pub async fn logout_best_effort(state: &AppState, cookies: &str) {
    let Some(base) = state
        .config
        .jellyseerr_url
        .as_deref()
        .map(|s| s.trim_end_matches('/'))
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    if cookies.trim().is_empty() {
        return;
    }

    let url = format!("{base}/api/v1/auth/logout");
    let mut req = state
        .http
        .post(&url)
        .timeout(BEST_EFFORT_TIMEOUT)
        .header(header::COOKIE, cookies);
    if let Some(xsrf) = extract_xsrf_token(cookies) {
        req = req.header("X-XSRF-TOKEN", xsrf);
    }

    if let Err(err) = req.send().await {
        debug!(error = %err.without_url(), "Best-effort Seerr logout failed");
    }
}

/// Best-effort `GET /api/v1/auth/me` immediately after Jellyfin SSO or manual Seerr connect
/// to persist the user's Seerr ID in `seerr_user_links` for accurate webhook routing.
pub async fn sync_seerr_user_link_after_auth(state: &AppState, mchub_user_id: &str, cookies: &str) {
    let Some(base) = state
        .config
        .jellyseerr_url
        .as_deref()
        .map(|s| s.trim_end_matches('/'))
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    if cookies.trim().is_empty() || mchub_user_id.trim().is_empty() {
        return;
    }

    let url = format!("{base}/api/v1/auth/me");
    let resp = match state
        .http
        .get(&url)
        .timeout(BEST_EFFORT_TIMEOUT)
        .header(header::COOKIE, cookies)
        .header(header::ACCEPT, "application/json")
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            debug!(
                status = r.status().as_u16(),
                "Best-effort Seerr /auth/me user link sync returned non-2xx"
            );
            return;
        }
        Err(err) => {
            debug!(
                error = %err.without_url(),
                "Best-effort Seerr /auth/me user link sync failed"
            );
            return;
        }
    };

    let Ok(bytes) = read_body_capped(resp, MAX_SEERR_JSON_BYTES).await else {
        return;
    };
    let Ok(me) = serde_json::from_slice::<SeerrMeResponse>(&bytes) else {
        return;
    };
    if me.id == 0 {
        return;
    }

    let db = state.db.clone();
    let uid = mchub_user_id.to_string();
    let username = me.username_or_display();
    let email = me.email.clone();
    let jf_uid = me.jellyfin_user_id.clone();
    let seerr_id = i64::try_from(me.id).ok();
    let _ = tokio::task::spawn_blocking(move || {
        if let Err(err) = db.upsert_seerr_user_link(
            &uid,
            seerr_id,
            username.as_deref(),
            email.as_deref(),
            jf_uid.as_deref(),
        ) {
            debug!(error = %err, "Best-effort seerr_user_links upsert failed");
        }
    })
    .await;
}

/// Fetches upcoming movie and TV drops via `SeerrClient` (persisting rotated cookies) and
/// populates `tmdb_id` so Home Coming Soon cards can deep-link into `/requests/{movie|tv}/{id}`.
pub async fn fetch_seerr_upcoming(state: &AppState, auth: &AuthUser) -> Vec<UpcomingDrop> {
    if state.config.jellyseerr_url.is_none() {
        return Vec::new();
    }

    let client = SeerrClient::new(state, auth);
    let (movies_res, tv_res) = tokio::join!(
        client.discover(DiscoverSection::UpcomingMovies, 1),
        client.discover(DiscoverSection::UpcomingTv, 1),
    );

    let today = Utc::now().date_naive();
    let cutoff = today + ChronoDuration::days(30);
    let mut drops = Vec::new();

    if let Ok(page) = movies_res {
        for item in page.results {
            if let Some(drop_item) = map_upcoming_drop(item, MediaKind::Movie, today, cutoff) {
                drops.push(drop_item);
            }
        }
    }
    if let Ok(page) = tv_res {
        for item in page.results {
            if let Some(drop_item) = map_upcoming_drop(item, MediaKind::Series, today, cutoff) {
                drops.push(drop_item);
            }
        }
    }

    drops.sort_by(|a, b| a.release_date.cmp(&b.release_date));
    drops.truncate(MAX_UPCOMING_DROPS);
    drops
}

fn map_upcoming_drop(
    item: SeerrDiscoverItem,
    kind: MediaKind,
    today: NaiveDate,
    cutoff: NaiveDate,
) -> Option<UpcomingDrop> {
    if item.id == 0 {
        return None;
    }
    let status = item.media_info.as_ref().and_then(|m| m.status);
    if status == Some(5) {
        return None;
    }
    let raw_date = match kind {
        MediaKind::Movie => item.release_date,
        _ => item.first_air_date,
    }?;
    let trimmed_date = raw_date.trim();
    let parsed_date = NaiveDate::parse_from_str(trimmed_date, "%Y-%m-%d").ok()?;
    if parsed_date < today || parsed_date > cutoff {
        return None;
    }
    let title = match kind {
        MediaKind::Movie => item.title.or(item.name),
        _ => item.name.or(item.title),
    }?;
    let trimmed_title = title.trim();
    if trimmed_title.is_empty() {
        return None;
    }

    Some(UpcomingDrop {
        id: format!("seerr-{}-{}", kind.as_str(), item.id),
        title: trimmed_title.to_string(),
        kind,
        detail: Some(kind.label().to_string()),
        release_date: format!("{trimmed_date}T00:00:00Z"),
        source: "Seerr".to_string(),
        monitored: matches!(status, Some(2..=4)),
        available: false,
        tmdb_id: Some(item.id),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_and_decodes_xsrf_token_from_cookie_jar() {
        let jar = "connect.sid=s%3Aabc; XSRF-TOKEN=tok%2F123%3D; other=1";
        assert_eq!(extract_xsrf_token(jar).as_deref(), Some("tok/123="));
        assert_eq!(extract_xsrf_token("connect.sid=only"), None);
        assert_eq!(extract_xsrf_token("XSRF-TOKEN=bad%0D%0Aheader"), None);
    }

    #[test]
    fn classifies_csrf_quota_and_duplicate_hints() {
        assert!(is_csrf_error_hint("invalid csrf token"));
        assert!(is_csrf_error_hint("ebadcsrf"));
        assert!(is_csrf_error_hint("csrf token mismatch"));
        assert!(is_quota_error_hint("movie quota exceeded"));
        assert!(is_quota_error_hint("you have reached your request limit"));
        assert!(is_already_requested_hint("media has already requested"));
        assert!(!is_csrf_error_hint("forbidden"));
        assert!(!is_quota_error_hint("forbidden"));
    }

    #[test]
    fn map_upcoming_drop_filters_dates_available_and_tracks_monitored_range() {
        use super::super::upstream::SeerrMediaInfo;

        let today = NaiveDate::from_ymd_opt(2026, 6, 1).unwrap();
        let cutoff = today + ChronoDuration::days(30);

        let make_item = |id: u64, date: &str, status: Option<i64>| SeerrDiscoverItem {
            id,
            title: Some("Upcoming Film".to_string()),
            release_date: Some(date.to_string()),
            media_info: status.map(|s| SeerrMediaInfo {
                status: Some(s),
                ..Default::default()
            }),
            ..Default::default()
        };

        // Available (5) and out-of-window dates are filtered out.
        assert!(map_upcoming_drop(
            make_item(1, "2026-06-10", Some(5)),
            MediaKind::Movie,
            today,
            cutoff
        )
        .is_none());
        assert!(map_upcoming_drop(
            make_item(2, "2026-05-31", Some(2)),
            MediaKind::Movie,
            today,
            cutoff
        )
        .is_none());
        assert!(map_upcoming_drop(
            make_item(3, "2026-07-05", Some(2)),
            MediaKind::Movie,
            today,
            cutoff
        )
        .is_none());

        // Pending (2) is monitored and preserves tmdb_id.
        let pending = map_upcoming_drop(
            make_item(42, "2026-06-15", Some(2)),
            MediaKind::Movie,
            today,
            cutoff,
        )
        .expect("pending drop");
        assert!(pending.monitored);
        assert_eq!(pending.tmdb_id, Some(42));

        // Blocklisted (6) and Deleted (7) must not be marked monitored.
        let blocklisted = map_upcoming_drop(
            make_item(43, "2026-06-15", Some(6)),
            MediaKind::Movie,
            today,
            cutoff,
        )
        .expect("blocklisted drop");
        assert!(!blocklisted.monitored);
        let deleted = map_upcoming_drop(
            make_item(44, "2026-06-15", Some(7)),
            MediaKind::Movie,
            today,
            cutoff,
        )
        .expect("deleted drop");
        assert!(!deleted.monitored);
    }
}
