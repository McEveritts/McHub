use std::sync::Arc;

use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use chrono::{DateTime, Datelike, NaiveDateTime, Utc};
use mchub_models::{SeerrAuthType, SeerrConnectRequest, WsServerEvent};
use serde::Deserialize;
use tracing::{error, warn};

use crate::{
    auth::{self, AuthUser},
    db::SessionRecord,
    error::{ApiError, ApiResult},
    state::AppState,
};

pub(crate) const SEERR_EXPIRED_MSG: &str = "Jellyseerr session expired — reconnect to resume.";

#[derive(Clone)]
pub struct SeerrAuthOutcome {
    pub cookie_header: String,
    pub username: Option<String>,
    pub email: Option<String>,
}

impl std::fmt::Debug for SeerrAuthOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SeerrAuthOutcome")
            .field("cookie_header", &"[REDACTED]")
            .field("username", &self.username)
            .field("email", &self.email)
            .finish()
    }
}

#[derive(Debug, Deserialize)]
struct StatusQuery {
    #[serde(default)]
    verify: bool,
}

/// Authenticate a user against Seerr using Jellyfin credentials.
pub async fn authenticate_with_jellyfin(
    state: &AppState,
    username: &str,
    password: &str,
) -> Result<SeerrAuthOutcome, String> {
    let trimmed_user = username.trim();
    if trimmed_user.is_empty() || password.is_empty() {
        return Err("Username and password are required.".to_string());
    }

    let Some(seerr_base) = state.config.jellyseerr_url.as_deref() else {
        if state.config.demo_mode {
            return Ok(SeerrAuthOutcome {
                cookie_header: "mchub_demo_seerr=1".to_string(),
                username: Some(trimmed_user.to_string()),
                email: Some(format!("{trimmed_user}@hub.example.com")),
            });
        }
        return Err("Jellyseerr URL is not configured.".to_string());
    };

    let endpoint = format!("{seerr_base}/api/v1/auth/jellyfin");
    let payload = serde_json::json!({
        "username": trimmed_user,
        "password": password,
    });
    authenticate_seerr_endpoint(state, &endpoint, payload, Some(trimmed_user), None).await
}

/// Authenticate a user against Seerr using local email/password credentials.
pub async fn authenticate_local(
    state: &AppState,
    email: &str,
    password: &str,
) -> Result<SeerrAuthOutcome, String> {
    let trimmed_email = email.trim();
    if trimmed_email.is_empty() || password.is_empty() {
        return Err("Email and password are required.".to_string());
    }

    let Some(seerr_base) = state.config.jellyseerr_url.as_deref() else {
        if state.config.demo_mode {
            let local_name = trimmed_email
                .split('@')
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or(trimmed_email);
            return Ok(SeerrAuthOutcome {
                cookie_header: "mchub_demo_seerr=1".to_string(),
                username: Some(local_name.to_string()),
                email: Some(trimmed_email.to_string()),
            });
        }
        return Err("Jellyseerr URL is not configured.".to_string());
    };

    let endpoint = format!("{seerr_base}/api/v1/auth/local");
    let payload = serde_json::json!({
        "email": trimmed_email,
        "password": password,
    });
    authenticate_seerr_endpoint(state, &endpoint, payload, None, Some(trimmed_email)).await
}

async fn authenticate_seerr_endpoint(
    state: &AppState,
    endpoint: &str,
    payload: serde_json::Value,
    fallback_username: Option<&str>,
    fallback_email: Option<&str>,
) -> Result<SeerrAuthOutcome, String> {
    let resp = state
        .http
        .post(endpoint)
        .json(&payload)
        .send()
        .await
        .map_err(|err| {
            let safe = err.without_url();
            warn!(error = %safe, "Unable to reach Jellyseerr during authentication");
            format!("Unable to reach Jellyseerr: {safe}")
        })?;

    let status = resp.status();
    let set_cookie_values: Vec<String> = resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok().map(str::to_string))
        .collect();
    let body_bytes = resp
        .bytes()
        .await
        .map_err(|err| format!("Failed reading Jellyseerr response: {}", err.without_url()))?;

    if !status.is_success() {
        let detail = serde_json::from_slice::<serde_json::Value>(&body_bytes)
            .ok()
            .and_then(|v| {
                v.get("message")
                    .or_else(|| v.get("error"))
                    .and_then(|m| m.as_str())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| format!("Jellyseerr returned HTTP {}", status.as_u16()));
        return Err(detail);
    }

    let set_cookie_refs: Vec<&str> = set_cookie_values.iter().map(String::as_str).collect();
    let cookie_header = merge_cookies(None, &set_cookie_refs)
        .ok_or_else(|| "Jellyseerr did not return a session cookie.".to_string())?;

    let json = serde_json::from_slice::<serde_json::Value>(&body_bytes).ok();
    let username = json
        .as_ref()
        .and_then(|v| extract_non_empty_str(v, &["jellyfinUsername", "username", "displayName"]))
        .or_else(|| fallback_username.map(str::to_string));
    let email = json
        .as_ref()
        .and_then(|v| extract_non_empty_str(v, &["email"]))
        .or_else(|| fallback_email.map(str::to_string));

    Ok(SeerrAuthOutcome {
        cookie_header,
        username,
        email,
    })
}

fn extract_non_empty_str(val: &serde_json::Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(s) = val.get(*key).and_then(|v| v.as_str()) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Merge incoming `Set-Cookie` headers into an existing `Cookie` jar string.
/// Updates rotated cookie values, drops empty or `Max-Age=0` cookies, and
/// preserves unaffected existing cookies.
pub fn merge_cookies(existing: Option<&str>, set_cookies: &[&str]) -> Option<String> {
    let mut jar: Vec<(String, String)> = Vec::new();

    if let Some(raw) = existing {
        for part in raw.split(';') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some((name, val)) = trimmed.split_once('=') {
                let name = name.trim();
                let val = val.trim();
                if !name.is_empty() && !val.is_empty() {
                    upsert_cookie(&mut jar, name, val);
                }
            }
        }
    }

    let now = Utc::now();
    for raw_set_cookie in set_cookies {
        let Some(first) = raw_set_cookie.split(';').next() else {
            continue;
        };
        let Some((raw_name, raw_val)) = first.split_once('=') else {
            continue;
        };
        let name = raw_name.trim();
        let val = raw_val.trim();
        if name.is_empty() {
            continue;
        }

        let expired = val.is_empty() || cookie_header_is_expired(raw_set_cookie, now);

        if expired {
            jar.retain(|(existing_name, _)| existing_name != name);
        } else {
            upsert_cookie(&mut jar, name, val);
        }
    }

    if jar.is_empty() {
        None
    } else {
        Some(
            jar.into_iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; "),
        )
    }
}

fn cookie_header_is_expired(set_cookie: &str, now: DateTime<Utc>) -> bool {
    let mut max_age: Option<i64> = None;
    let mut expires: Option<DateTime<Utc>> = None;

    for attr in set_cookie.split(';').skip(1) {
        let Some((k, v)) = attr.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if key.eq_ignore_ascii_case("max-age") {
            if let Some(parsed) = parse_cookie_max_age(val) {
                max_age = Some(parsed);
            }
        } else if key.eq_ignore_ascii_case("expires") {
            if let Some(parsed) = parse_http_date(val) {
                expires = Some(parsed);
            }
        }
    }

    if let Some(secs) = max_age {
        return secs <= 0;
    }
    expires.is_some_and(|exp| exp <= now)
}

fn parse_cookie_max_age(val: &str) -> Option<i64> {
    let digits = val.strip_prefix('-').unwrap_or(val);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(match val.parse::<i64>() {
        Ok(secs) => secs,
        Err(_) if val.starts_with('-') => i64::MIN,
        Err(_) => i64::MAX,
    })
}

fn is_valid_short_weekday(s: &str) -> bool {
    matches!(
        s.to_ascii_lowercase().as_str(),
        "mon" | "tue" | "wed" | "thu" | "fri" | "sat" | "sun"
    )
}

fn is_valid_long_weekday(s: &str) -> bool {
    matches!(
        s.to_ascii_lowercase().as_str(),
        "monday" | "tuesday" | "wednesday" | "thursday" | "friday" | "saturday" | "sunday"
    )
}

fn pivot_rfc6265_two_digit_year(raw_year: i32) -> i32 {
    let two_digit = raw_year.rem_euclid(100);
    if two_digit <= 69 {
        2000 + two_digit
    } else {
        1900 + two_digit
    }
}

fn parse_comma_http_date_rest(rest: &str) -> Option<DateTime<Utc>> {
    let year_len = rest
        .split([' ', '-'])
        .nth(2)
        .filter(|tok| tok.bytes().all(|b| b.is_ascii_digit()))
        .map(str::len);
    match year_len {
        Some(4) => {
            for fmt in [
                "%d %b %Y %H:%M:%S GMT",
                "%d-%b-%Y %H:%M:%S GMT",
                "%d %b %Y %H:%M:%S UTC",
                "%d-%b-%Y %H:%M:%S UTC",
            ] {
                if let Ok(dt) = NaiveDateTime::parse_from_str(rest, fmt) {
                    if dt.year() >= 1601 {
                        return Some(dt.and_utc());
                    }
                }
            }
            None
        }
        Some(2) => {
            for fmt in [
                "%d %b %y %H:%M:%S GMT",
                "%d-%b-%y %H:%M:%S GMT",
                "%d %b %y %H:%M:%S UTC",
                "%d-%b-%y %H:%M:%S UTC",
            ] {
                if let Ok(dt) = NaiveDateTime::parse_from_str(rest, fmt) {
                    let pivoted = pivot_rfc6265_two_digit_year(dt.year());
                    return dt.with_year(pivoted).map(|adjusted| adjusted.and_utc());
                }
            }
            None
        }
        _ => None,
    }
}

fn parse_http_date(raw: &str) -> Option<DateTime<Utc>> {
    let val = raw.trim();
    if let Some((weekday, rest)) = val.split_once(',') {
        let weekday = weekday.trim();
        let rest = rest.trim();
        if is_valid_short_weekday(weekday) || is_valid_long_weekday(weekday) {
            if let Some(dt) = parse_comma_http_date_rest(rest) {
                return Some(dt);
            }
        }
        return DateTime::parse_from_rfc2822(val)
            .ok()
            .filter(|dt| dt.year() >= 1601)
            .map(|dt| dt.with_timezone(&Utc));
    }

    if let Some((weekday, rest)) = val.split_once(' ') {
        if is_valid_short_weekday(weekday) {
            if let Ok(dt) = NaiveDateTime::parse_from_str(rest.trim_start(), "%b %e %H:%M:%S %Y") {
                if dt.year() >= 1601 {
                    return Some(dt.and_utc());
                }
            }
        }
    }

    None
}

pub(crate) enum CookieRotationResult {
    Updated(Option<Vec<u8>>),
    SkippedStale(Box<SessionRecord>),
    SessionMissing,
}

pub(crate) async fn rotate_session_seerr_cookies(
    state: &AppState,
    token_hash: &str,
    had_initial_cookies: bool,
    initial_generation: u64,
    set_cookie_values: Vec<String>,
) -> ApiResult<CookieRotationResult> {
    let cookie_guard = state.seerr_cookie_locks.lock_owned(token_hash).await;
    let cookie_locks = state.seerr_cookie_locks.clone();
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let token_hash = token_hash.to_string();

    tokio::task::spawn_blocking(move || -> ApiResult<CookieRotationResult> {
        let _cookie_guard = cookie_guard;
        let generation_changed = cookie_locks.generation(&token_hash) != initial_generation;
        let Some(latest_session) = db.get_session(&token_hash)? else {
            return Ok(CookieRotationResult::SessionMissing);
        };
        let latest_cookies = latest_session
            .seerr_cookies_enc
            .as_deref()
            .and_then(|enc| crypto.decrypt_str(enc).ok())
            .filter(|s| !s.trim().is_empty());

        if generation_changed || (had_initial_cookies && latest_cookies.is_none()) {
            return Ok(CookieRotationResult::SkippedStale(Box::new(latest_session)));
        }

        let refs: Vec<&str> = set_cookie_values.iter().map(String::as_str).collect();
        let merged = merge_cookies(latest_cookies.as_deref(), &refs);
        let enc_opt = match merged.as_deref() {
            Some(jar) => match crypto.encrypt_str(jar) {
                Ok(enc) => Some(enc),
                Err(e) => {
                    error!(error = %e, "Failed encrypting rotated Seerr cookies");
                    return Err(ApiError::Internal("Internal server error".to_string()));
                }
            },
            None => None,
        };
        let (next_user, next_email) = if enc_opt.is_some() {
            (
                latest_session.seerr_username.as_deref(),
                latest_session.seerr_email.as_deref(),
            )
        } else {
            (None, None)
        };
        db.update_session_seerr(&token_hash, enc_opt.as_deref(), next_user, next_email, None)?;
        Ok(CookieRotationResult::Updated(enc_opt))
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))?
}

async fn clear_expired_seerr_session_inner(
    state: &AppState,
    token_hash: &str,
    user_id: &str,
    checked_cookies: &str,
) -> ApiResult<Option<(SessionRecord, bool)>> {
    let cookie_guard = state.seerr_cookie_locks.lock_owned(token_hash).await;
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let cookie_locks = state.seerr_cookie_locks.clone();
    let token_hash_owned = token_hash.to_string();
    let checked_cookies_owned = checked_cookies.to_string();

    let result =
        tokio::task::spawn_blocking(move || -> ApiResult<Option<(SessionRecord, bool)>> {
            let _cookie_guard = cookie_guard;
            let Some(mut latest) = db.get_session(&token_hash_owned)? else {
                return Ok(None);
            };
            let current_cookies = latest
                .seerr_cookies_enc
                .as_deref()
                .and_then(|enc| crypto.decrypt_str(enc).ok())
                .filter(|s| !s.trim().is_empty());
            if current_cookies.as_deref() == Some(checked_cookies_owned.as_str()) {
                db.update_session_seerr(
                    &token_hash_owned,
                    None,
                    None,
                    None,
                    Some(SEERR_EXPIRED_MSG),
                )?;
                cookie_locks.bump_generation(&token_hash_owned);
                latest.seerr_cookies_enc = None;
                latest.seerr_username = None;
                latest.seerr_email = None;
                latest.seerr_last_error = Some(SEERR_EXPIRED_MSG.to_string());
                Ok(Some((latest, true)))
            } else {
                Ok(Some((latest, false)))
            }
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    if let Some((ref updated, true)) = result {
        state.requests.invalidate_session(token_hash);
        let status = auth::build_seerr_status(&state.config, updated);
        state.chat.send_to_session(
            user_id,
            token_hash,
            WsServerEvent::SeerrStatusUpdated { seerr: status },
        );
    }

    Ok(result)
}

/// Atomically verifies `checked_cookies` still matches the stored Seerr jar for `token_hash`
/// under `seerr_cookie_locks`, clears the stored Seerr session with `SEERR_EXPIRED_MSG`, bumps
/// the cookie generation, invalidates per-session Requests caches, and pushes
/// `WsServerEvent::SeerrStatusUpdated` to that session's open tabs.
pub(crate) async fn clear_expired_seerr_session(
    state: &AppState,
    token_hash: &str,
    user_id: &str,
    checked_cookies: &str,
) -> ApiResult<()> {
    let _ = clear_expired_seerr_session_inner(state, token_hash, user_id, checked_cookies).await?;
    Ok(())
}

fn upsert_cookie(jar: &mut Vec<(String, String)>, name: &str, val: &str) {
    if let Some(entry) = jar.iter_mut().find(|(k, _)| k == name) {
        entry.1 = val.to_string();
    } else {
        jar.push((name.to_string(), val.to_string()));
    }
}

pub fn api_router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/status", get(get_status))
        .route("/connect", post(connect_seerr))
        .route("/disconnect", post(disconnect_seerr))
}

async fn get_status(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    Query(query): Query<StatusQuery>,
) -> ApiResult<Response> {
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;
    let mut session = auth.session.clone();

    if query.verify {
        if let Some(seerr_base) = state.config.jellyseerr_url.as_deref() {
            let loaded = {
                let db = state.db.clone();
                let crypto = state.crypto.clone();
                let cookie_locks = state.seerr_cookie_locks.clone();
                let token_hash = session.token_hash.clone();
                tokio::task::spawn_blocking(move || -> ApiResult<Option<(u64, Option<String>)>> {
                    let cookie_gen = cookie_locks.generation(&token_hash);
                    let Some(latest) = db.get_session(&token_hash)? else {
                        return Ok(None);
                    };
                    let cookies = latest
                        .seerr_cookies_enc
                        .as_deref()
                        .and_then(|enc| crypto.decrypt_str(enc).ok())
                        .filter(|s| !s.is_empty());
                    Ok(Some((cookie_gen, cookies)))
                })
                .await
                .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??
            };
            let Some((initial_cookie_gen, current_cookies)) = loaded else {
                return Err(ApiError::Unauthorized("Session expired or invalid".into()));
            };
            if let Some(cookies) = current_cookies.as_deref() {
                let me_url = format!("{seerr_base}/api/v1/auth/me");
                match state
                    .http
                    .get(&me_url)
                    .header(reqwest::header::COOKIE, cookies)
                    .send()
                    .await
                {
                    Ok(resp) => {
                        let status_code = resp.status();
                        if status_code == StatusCode::UNAUTHORIZED
                            || status_code == StatusCode::FORBIDDEN
                        {
                            let Some((updated, _cleared)) = clear_expired_seerr_session_inner(
                                &state,
                                &session.token_hash,
                                &session.user.id,
                                cookies,
                            )
                            .await?
                            else {
                                return Err(ApiError::Unauthorized(
                                    "Session expired or invalid".into(),
                                ));
                            };
                            session = updated;
                        } else if status_code.is_success() {
                            let set_cookie_values: Vec<String> = resp
                                .headers()
                                .get_all(header::SET_COOKIE)
                                .iter()
                                .filter_map(|v| v.to_str().ok().map(str::to_string))
                                .collect();
                            if !set_cookie_values.is_empty() {
                                match rotate_session_seerr_cookies(
                                    &state,
                                    &session.token_hash,
                                    true,
                                    initial_cookie_gen,
                                    set_cookie_values,
                                )
                                .await?
                                {
                                    CookieRotationResult::Updated(enc_opt) => {
                                        session.seerr_cookies_enc = enc_opt;
                                        if session.seerr_cookies_enc.is_none() {
                                            session.seerr_username = None;
                                            session.seerr_email = None;
                                            state.requests.invalidate_session(&session.token_hash);
                                        }
                                        session.seerr_last_error = None;
                                    }
                                    CookieRotationResult::SkippedStale(latest) => {
                                        session = *latest;
                                    }
                                    CookieRotationResult::SessionMissing => {
                                        return Err(ApiError::Unauthorized(
                                            "Session expired or invalid".into(),
                                        ));
                                    }
                                }
                            }
                        }
                    }
                    Err(err) => {
                        warn!(error = %err.without_url(), "Failed verifying Jellyseerr session");
                    }
                }
            }
        }
    }

    let status = auth::build_seerr_status(&state.config, &session);
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(status)).into_response())
}

async fn connect_seerr(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    mut auth: AuthUser,
    Json(req): Json<SeerrConnectRequest>,
) -> ApiResult<Response> {
    let peer = remote.0;
    auth::verify_csrf_origin_for_peer(&state.config, &headers, peer)?;
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;

    let username = req.username.trim();
    if username.is_empty() || req.password.is_empty() {
        return Err(ApiError::BadRequest(
            "Username and password are required.".to_string(),
        ));
    }
    if username.chars().count() > 256 || req.password.chars().count() > 512 {
        return Err(ApiError::BadRequest(
            "Credentials exceed maximum allowed length.".to_string(),
        ));
    }

    let ip = auth::client_ip_key(&state.config, &headers, peer);
    let account_key = format!("{}:{}", auth.session.user.id, username.to_ascii_lowercase());
    if let Err(retry_after) = state
        .seerr_connect_limiter
        .check_and_record(&ip, &account_key)
    {
        return Err(ApiError::TooManyRequests(format!(
            "Too many Jellyseerr sign-in attempts. Try again in {retry_after}s."
        )));
    }

    if !state.config.demo_mode && state.config.jellyseerr_url.is_none() {
        return Err(ApiError::ServiceUnavailable(
            "Jellyseerr is not configured on this server.".to_string(),
        ));
    }

    let outcome = match req.auth_type {
        SeerrAuthType::Jellyfin => {
            authenticate_with_jellyfin(&state, username, &req.password).await
        }
        SeerrAuthType::Local => authenticate_local(&state, username, &req.password).await,
    }
    .map_err(|msg| ApiError::with_code(StatusCode::UNAUTHORIZED, "seerr_auth_failed", msg))?;

    let enc = state
        .crypto
        .encrypt_str(&outcome.cookie_header)
        .map_err(|e| {
            error!(error = %e, "Failed encrypting Jellyseerr cookies");
            ApiError::Internal("Internal server error".to_string())
        })?;

    {
        let cookie_guard = state
            .seerr_cookie_locks
            .lock_owned(&auth.session.token_hash)
            .await;
        let db = state.db.clone();
        let cookie_locks = state.seerr_cookie_locks.clone();
        let token_hash = auth.session.token_hash.clone();
        let enc_for_db = enc.clone();
        let username_for_db = outcome.username.clone();
        let email_for_db = outcome.email.clone();
        tokio::task::spawn_blocking(move || -> ApiResult<()> {
            let _cookie_guard = cookie_guard;
            db.update_session_seerr(
                &token_hash,
                Some(&enc_for_db),
                username_for_db.as_deref(),
                email_for_db.as_deref(),
                None,
            )?;
            cookie_locks.bump_generation(&token_hash);
            Ok(())
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    }

    state.requests.invalidate_session(&auth.session.token_hash);
    if state.config.jellyseerr_url.is_some() {
        crate::requests::client::sync_seerr_user_link_after_auth(
            &state,
            &auth.session.user.id,
            &outcome.cookie_header,
        )
        .await;
    }

    let mut updated_session = auth.session.clone();
    updated_session.seerr_cookies_enc = Some(enc);
    updated_session.seerr_username = outcome.username;
    updated_session.seerr_email = outcome.email;
    updated_session.seerr_last_error = None;

    let status = auth::build_seerr_status(&state.config, &updated_session);
    state.chat.send_to_session(
        &auth.session.user.id,
        &auth.session.token_hash,
        WsServerEvent::SeerrStatusUpdated {
            seerr: status.clone(),
        },
    );
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(status)).into_response())
}

async fn disconnect_seerr(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    mut auth: AuthUser,
) -> ApiResult<Response> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;

    let existing_cookies = {
        let cookie_guard = state
            .seerr_cookie_locks
            .lock_owned(&auth.session.token_hash)
            .await;
        let db = state.db.clone();
        let crypto = state.crypto.clone();
        let cookie_locks = state.seerr_cookie_locks.clone();
        let token_hash = auth.session.token_hash.clone();
        tokio::task::spawn_blocking(move || -> ApiResult<Option<String>> {
            let _cookie_guard = cookie_guard;
            let existing = db
                .get_session(&token_hash)?
                .and_then(|s| s.seerr_cookies_enc)
                .and_then(|enc| crypto.decrypt_str(&enc).ok())
                .filter(|s| !s.trim().is_empty());
            db.update_session_seerr(&token_hash, None, None, None, None)?;
            cookie_locks.bump_generation(&token_hash);
            Ok(existing)
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??
    };

    state.requests.invalidate_session(&auth.session.token_hash);
    if let Some(cookies) = existing_cookies {
        if state.config.jellyseerr_url.is_some() {
            crate::requests::client::logout_best_effort(&state, &cookies).await;
        }
    }

    let mut updated_session = auth.session.clone();
    updated_session.seerr_cookies_enc = None;
    updated_session.seerr_username = None;
    updated_session.seerr_email = None;
    updated_session.seerr_last_error = None;

    let status = auth::build_seerr_status(&state.config, &updated_session);
    state.chat.send_to_session(
        &auth.session.user.id,
        &auth.session.token_hash,
        WsServerEvent::SeerrStatusUpdated {
            seerr: status.clone(),
        },
    );
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(status)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_cookies_updates_rotates_and_expires() {
        let initial = merge_cookies(
            None,
            &["connect.sid=abc; Path=/; HttpOnly", "theme=dark; Path=/"],
        )
        .unwrap();
        assert_eq!(initial, "connect.sid=abc; theme=dark");

        let rotated = merge_cookies(
            Some(&initial),
            &["connect.sid=xyz; Path=/; HttpOnly", "theme=; Max-Age=0"],
        )
        .unwrap();
        assert_eq!(rotated, "connect.sid=xyz");
    }

    #[test]
    fn cookie_header_is_expired_handles_max_age_and_http_dates() {
        let now = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        assert!(cookie_header_is_expired("sid=abc; Max-Age=0; Path=/", now));
        assert!(cookie_header_is_expired("sid=abc; max-age=-5", now));
        // RFC 6265 §5.2.2 rejects leading '+' on Max-Age and falls back to Expires.
        assert!(cookie_header_is_expired(
            "sid=abc; Max-Age=+60; Expires=Mon, 15 Jun 2020 12:30:00 GMT",
            now,
        ));
        assert!(cookie_header_is_expired(
            "sid=abc; Expires=Thu, 01-Jan-70 00:00:01 GMT",
            now,
        ));
        assert!(!cookie_header_is_expired(
            "sid=abc; Expires=Mon, 01 Jan 60 00:00:00 GMT",
            now,
        ));
        assert!(!cookie_header_is_expired(
            "sid=abc; Expires=Mon, 15 Jun 2020 12:30:00 GMT; Max-Age=60",
            now,
        ));
        assert!(cookie_header_is_expired(
            "sid=abc; Max-Age=60; Max-Age=0",
            now,
        ));
        assert!(!cookie_header_is_expired(
            "sid=abc; Max-Age=0; Max-Age=60",
            now,
        ));

        // IMF-fixdate / RFC 2822 (including non-1970 past dates and hyphenated form)
        assert!(cookie_header_is_expired(
            "sid=abc; Expires=Mon, 15 Jun 2020 12:30:00 GMT",
            now,
        ));
        assert!(cookie_header_is_expired(
            "sid=abc; Expires=Mon, 15-Jun-2020 12:30:00 GMT",
            now,
        ));
        assert!(!cookie_header_is_expired(
            "sid=abc; Expires=Sat, 15 Jun 2030 12:30:00 GMT",
            now,
        ));

        // Obsolete RFC 850 two-digit year pivot (70..=99 -> 19xx, 00..=69 -> 20xx)
        assert!(cookie_header_is_expired(
            "sid=abc; Expires=Friday, 31-Dec-99 23:59:59 GMT",
            now,
        ));
        assert!(!cookie_header_is_expired(
            "sid=abc; Expires=Sunday, 01-Jan-40 00:00:00 GMT",
            now,
        ));

        // ANSI C asctime() format
        assert!(cookie_header_is_expired(
            "sid=abc; Expires=Sat Mar  5 08:09:10 2022",
            now,
        ));
        assert!(!cookie_header_is_expired(
            "sid=abc; Expires=Sat Nov  6 08:49:37 2032",
            now,
        ));

        // Invalid Expires attributes are ignored rather than matched by substring
        assert!(!cookie_header_is_expired(
            "sid=abc; Expires=not-a-date",
            now
        ));
        assert!(!cookie_header_is_expired("sid=abc; Expires=1970", now));
        assert!(!cookie_header_is_expired("sid=abc; Path=/; HttpOnly", now));

        let merged = merge_cookies(
            Some("connect.sid=abc; stale=1"),
            &["stale=1; Expires=Mon, 15 Jun 2020 12:30:00 GMT"],
        )
        .unwrap();
        assert_eq!(merged, "connect.sid=abc");
    }
}
