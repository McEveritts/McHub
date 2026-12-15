use crate::config::{extract_origin, Config};
use crate::crypto::Crypto;
use crate::db::SessionRecord;
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use axum::extract::{ConnectInfo, FromRequestParts, Path, Request, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use mchub_models::{
    AuthSessionInfo, AuthSessionsResponse, LoginRequest, RevokeOtherSessionsResponse,
    RevokeSessionResponse, SeerrStatus, SessionResponse,
};
use std::fmt;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration as StdDuration;

pub const SESSION_COOKIE_NAME: &str = "mchub_session";
const SESSION_LAST_SEEN_INTERVAL: StdDuration = StdDuration::from_secs(60);
const MAX_STORED_USER_AGENT_CHARS: usize = 256;

#[derive(Clone)]
pub struct AuthUser {
    pub session: SessionRecord,
    pub jf_access_token: String,
    pub seerr_cookies: Option<String>,
}

impl fmt::Debug for AuthUser {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthUser")
            .field("session", &self.session)
            .field("jf_access_token", &"[REDACTED]")
            .field(
                "seerr_cookies",
                &self.seerr_cookies.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

impl FromRequestParts<Arc<AppState>> for AuthUser {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        let raw_token = extract_session_token_ref(&parts.headers)
            .ok_or_else(|| ApiError::Unauthorized("Authentication required".into()))?;
        let token_hash = Crypto::hash_token(raw_token);

        if let Some(cached) = state.auth_session_cache.get(&token_hash) {
            if state
                .session_last_seen_throttle
                .should_touch(&token_hash, SESSION_LAST_SEEN_INTERVAL)
            {
                let db = state.db.clone();
                let hash = token_hash;
                tokio::task::spawn_blocking(move || {
                    let _ = db.touch_session_last_seen(&hash);
                });
            }
            return Ok(cached);
        }

        let state = Arc::clone(state);
        tokio::task::spawn_blocking(move || load_auth_user_by_hash(&state, &token_hash))
            .await
            .map_err(|e| ApiError::Internal(format!("Auth lookup task failed: {e}")))?
    }
}

/// Marker extension inserted by [`csrf_origin_middleware`] once a mutating request passes
/// same-origin CSRF validation so downstream handlers can skip redundant origin parsing while
/// keeping defense-in-depth when invoked outside the middleware.
#[derive(Clone, Copy, Debug)]
pub struct CsrfVerified;

#[derive(Clone, Copy, Debug)]
pub struct MaybeCsrfVerified(pub bool);

impl<S> FromRequestParts<S> for MaybeCsrfVerified
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(parts.extensions.get::<CsrfVerified>().is_some()))
    }
}

/// Optional peer socket address from `ConnectInfo<SocketAddr>` (present under
/// `into_make_service_with_connect_info`, absent in direct `oneshot` tests).
#[derive(Clone, Copy, Debug)]
pub struct OptionalConnectInfo(pub Option<SocketAddr>);

impl<S> FromRequestParts<S> for OptionalConnectInfo
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let addr = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|c| c.0);
        Ok(Self(addr))
    }
}

pub fn extract_session_token_ref(headers: &HeaderMap) -> Option<&str> {
    for val in headers.get_all(header::COOKIE) {
        let Ok(raw) = val.to_str() else {
            continue;
        };
        for pair in raw.split(';') {
            let trimmed = pair.trim();
            if let Some((name, value)) = trimmed.split_once('=') {
                if name.trim() == SESSION_COOKIE_NAME {
                    let tok = value.trim();
                    if !tok.is_empty() {
                        return Some(tok);
                    }
                }
            }
        }
    }
    None
}

pub fn extract_session_token(headers: &HeaderMap) -> Option<String> {
    extract_session_token_ref(headers).map(str::to_string)
}

pub fn load_auth_user(state: &AppState, headers: &HeaderMap) -> ApiResult<AuthUser> {
    let raw_token = extract_session_token_ref(headers)
        .ok_or_else(|| ApiError::Unauthorized("Authentication required".into()))?;
    let token_hash = Crypto::hash_token(raw_token);

    if let Some(cached) = state.auth_session_cache.get(&token_hash) {
        if state
            .session_last_seen_throttle
            .should_touch(&token_hash, SESSION_LAST_SEEN_INTERVAL)
        {
            let _ = state.db.touch_session_last_seen(&token_hash);
        }
        return Ok(cached);
    }

    load_auth_user_by_hash(state, &token_hash)
}

fn load_auth_user_by_hash(state: &AppState, token_hash: &str) -> ApiResult<AuthUser> {
    let cache_gen = state.auth_session_cache.generation();

    let (session, active_ban) = state
        .db
        .get_session_with_ban(token_hash)?
        .ok_or_else(|| ApiError::Unauthorized("Session expired or invalid".into()))?;

    if let Some(ban) = active_ban {
        let _ = state.db.delete_session(token_hash);
        state.session_validation_cache.invalidate(token_hash);
        state.session_last_seen_throttle.invalidate(token_hash);
        state.requests.invalidate_session(token_hash);
        state.tube.auth_cache.evict_session(token_hash);
        state.tube.auth_cache.evict_user(&session.user.id);
        state.chat.disconnect_user_sessions(&session.user.id);
        state.syncplay.disconnect_user(&session.user.id);
        state
            .tube
            .leave_all_parties_and_broadcast(&state.chat, &session.user.id);
        let mut drained = state.player.drain_user(&session.user.id);
        drained.extend(state.player.drain_session(token_hash));
        crate::player::spawn_teardown(state, drained);
        return Err(ApiError::Forbidden(crate::moderation::format_ban_message(
            &ban,
        )));
    }

    let mut migrated = false;
    let jf_access_token = match state.crypto.decrypt_str_checked(&session.jf_token_enc) {
        Ok((tok, used_legacy)) => {
            if used_legacy {
                migrated = true;
                if let Ok(reencrypted) = state.crypto.encrypt_str(&tok) {
                    let _ = state.db.update_session_jf_token(token_hash, &reencrypted);
                }
            }
            tok
        }
        Err(err) => {
            tracing::warn!(error = %err, "Failed to decrypt Jellyfin session token; revoking session");
            let _ = state.db.delete_session(token_hash);
            state.requests.invalidate_session(token_hash);
            let drained = state.player.drain_session(token_hash);
            crate::player::spawn_teardown(state, drained);
            return Err(ApiError::Unauthorized("Session invalid".into()));
        }
    };

    let seerr_cookies = match session.seerr_cookies_enc.as_deref() {
        Some(enc) => match state.crypto.decrypt_str_checked(enc) {
            Ok((cookies, used_legacy)) if !cookies.trim().is_empty() => {
                if used_legacy {
                    migrated = true;
                    if let Ok(reencrypted) = state.crypto.encrypt_str(&cookies) {
                        let _ = state.db.compare_and_swap_session_seerr_cookies(
                            token_hash,
                            enc,
                            &reencrypted,
                        );
                    }
                }
                Some(cookies)
            }
            Ok(_) => None,
            Err(err) => {
                tracing::warn!(error = %err, "Failed to decrypt Seerr session cookies");
                None
            }
        },
        None => None,
    };

    if state
        .session_last_seen_throttle
        .should_touch(token_hash, SESSION_LAST_SEEN_INTERVAL)
    {
        let _ = state.db.touch_session_last_seen(token_hash);
    }

    let auth_user = AuthUser {
        session,
        jf_access_token,
        seerr_cookies,
    };

    if !migrated {
        if let Ok(expires_at_utc) = DateTime::parse_from_rfc3339(&auth_user.session.expires_at) {
            state.auth_session_cache.insert_if_generation(
                token_hash.to_string(),
                auth_user.clone(),
                expires_at_utc.with_timezone(&Utc),
                cache_gen,
            );
        }
    }

    Ok(auth_user)
}

pub fn request_is_secure(config: &Config, headers: &HeaderMap) -> bool {
    request_is_secure_for_peer(config, headers, None)
}

pub fn request_is_secure_for_peer(
    config: &Config,
    headers: &HeaderMap,
    remote: Option<SocketAddr>,
) -> bool {
    if config.is_trusted_proxy(remote) {
        if let Some(proto) = headers
            .get_all("x-forwarded-proto")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|s| s.split(','))
            .map(str::trim)
            .rfind(|s| !s.is_empty())
        {
            return proto.eq_ignore_ascii_case("https");
        }

        if let Some(proto) = headers
            .get_all("forwarded")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|s| s.split(','))
            .rev()
            .find_map(|elem| {
                elem.split(';').find_map(|part| {
                    let (k, v) = part.trim().split_once('=')?;
                    if k.trim().eq_ignore_ascii_case("proto") {
                        let clean = v.trim().trim_matches('"');
                        if !clean.is_empty() {
                            return Some(clean);
                        }
                    }
                    None
                })
            })
        {
            return proto.eq_ignore_ascii_case("https");
        }
    }

    if let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) {
        let host_only = strip_host_port(host.trim());
        if is_loopback_host(host_only) {
            if let Some(ref origin) = config.public_origin {
                if let Ok(parsed) = url::Url::parse(origin) {
                    if parsed.scheme() == "https" {
                        let clean_host = host_only.trim_matches(|c| c == '[' || c == ']');
                        if parsed.host_str().is_some_and(|h| {
                            h.trim_matches(|c| c == '[' || c == ']')
                                .eq_ignore_ascii_case(clean_host)
                        }) {
                            return true;
                        }
                    }
                }
            }
            return false;
        }
    }

    config.cookie_secure_default()
}

/// Reject state-changing API requests without a matching same-origin `Origin` or `Referer`,
/// using peer `ConnectInfo<SocketAddr>` so proxy headers are honored only from trusted proxies.
/// Inbound header-authenticated webhooks bypass Origin enforcement; `GET /api/hub/ws` retains
/// its explicit upgrade check in `chat::ws_handler`.
pub async fn csrf_origin_middleware(
    State(state): State<Arc<AppState>>,
    mut req: Request,
    next: Next,
) -> Response {
    if matches!(
        *req.method(),
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    ) {
        let path = req
            .extensions()
            .get::<axum::extract::OriginalUri>()
            .map(|u| u.0.path())
            .unwrap_or_else(|| req.uri().path());
        let is_webhook = matches!(
            path,
            "/api/hub/webhooks/seerr"
                | "/api/hub/webhooks/just-added"
                | "/api/hub/webhooks/github-release"
        );
        if !is_webhook {
            let peer = req
                .extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .map(|c| c.0);
            if let Err(err) = verify_csrf_origin_for_peer(&state.config, req.headers(), peer) {
                return err.into_response();
            }
            req.extensions_mut().insert(CsrfVerified);
        }
    }
    next.run(req).await
}

pub fn verify_csrf_origin_for_peer(
    config: &Config,
    headers: &HeaderMap,
    remote: Option<SocketAddr>,
) -> ApiResult<()> {
    let mut origin_iter = headers.get_all(header::ORIGIN).iter();
    let candidate_raw = if let Some(first_origin) = origin_iter.next() {
        if origin_iter.next().is_some() {
            return Err(ApiError::Forbidden("Cross-origin request rejected".into()));
        }
        first_origin
            .to_str()
            .ok()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ApiError::Forbidden("Cross-origin request rejected".into()))?
    } else if let Some(first_referer) = headers.get(header::REFERER) {
        first_referer
            .to_str()
            .ok()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ApiError::Forbidden("Cross-origin request rejected".into()))?
    } else {
        return Err(ApiError::Forbidden(
            "Missing Origin or Referer header".into(),
        ));
    };

    if candidate_raw.eq_ignore_ascii_case("null") {
        return Err(ApiError::Forbidden("Cross-origin request rejected".into()));
    }

    // Zero-alloc exact-match fast path against canonicalized `public_origin`.
    if let Some(ref pub_origin) = config.public_origin {
        if candidate_raw == pub_origin {
            return Ok(());
        }
    }

    let Some(candidate_origin) = extract_origin(candidate_raw) else {
        return Err(ApiError::Forbidden("Cross-origin request rejected".into()));
    };

    if let Some(ref pub_origin) = config.public_origin {
        if candidate_origin == *pub_origin {
            return Ok(());
        }
    }

    let secure = request_is_secure_for_peer(config, headers, remote);
    let scheme = if secure { "https" } else { "http" };

    if let Some(host) = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(host_origin) = extract_origin(&format!("{scheme}://{host}")) {
            if candidate_origin == host_origin {
                return Ok(());
            }
        }
    }

    if config.is_trusted_proxy(remote) {
        if let Some(xfh) = headers
            .get_all("x-forwarded-host")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|s| s.split(','))
            .map(str::trim)
            .rfind(|s| !s.is_empty())
        {
            if let Some(xfh_origin) = extract_origin(&format!("{scheme}://{xfh}")) {
                if candidate_origin == xfh_origin {
                    return Ok(());
                }
            }
        }
    }

    Err(ApiError::Forbidden("Cross-origin request rejected".into()))
}

pub fn client_ip_key(config: &Config, headers: &HeaderMap, remote: Option<SocketAddr>) -> String {
    if config.is_trusted_proxy(remote) {
        // Walk X-Forwarded-For right-to-left and pick the right-most untrusted hop.
        let xff_ips: Vec<IpAddr> = headers
            .get_all("x-forwarded-for")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|s| s.split(','))
            .filter_map(|part| part.trim().parse::<IpAddr>().ok())
            .collect();

        if let Some(untrusted) = xff_ips
            .iter()
            .rev()
            .find(|ip| !config.is_trusted_proxy_ip(**ip))
        {
            return untrusted.to_string();
        }

        // Fall back to a syntactically valid X-Real-IP only if X-Forwarded-For had no untrusted hop.
        if let Some(real_ip) = headers
            .get("x-real-ip")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<IpAddr>().ok())
        {
            return real_ip.to_string();
        }

        if let Some(first_xff) = xff_ips.first() {
            return first_xff.to_string();
        }
    }

    remote
        .map(|addr| addr.ip().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

pub fn build_seerr_status(config: &Config, session: &SessionRecord) -> SeerrStatus {
    let demo_seerr = config.demo_mode && config.jellyseerr_url.is_none();
    SeerrStatus {
        configured: config.jellyseerr_url.is_some() || demo_seerr,
        connected: session.seerr_cookies_enc.is_some(),
        username: session.seerr_username.clone(),
        email: session.seerr_email.clone(),
        demo_mode: demo_seerr,
        proxy_url: "/requests".to_string(),
        public_url: config.jellyseerr_public_url.clone(),
        last_error: session.seerr_last_error.clone(),
    }
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/auth/login", post(login_handler))
        .route("/auth/logout", post(logout_handler))
        .route("/auth/me", get(me_handler))
        .route("/auth/sessions", get(list_sessions_handler))
        .route(
            "/auth/sessions/revoke-others",
            post(revoke_other_sessions_handler),
        )
        .route("/auth/sessions/{id}", delete(revoke_session_handler))
}

async fn login_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: OptionalConnectInfo,
    csrf: MaybeCsrfVerified,
    Json(req): Json<LoginRequest>,
) -> ApiResult<Response> {
    let peer = remote.0;
    if !csrf.0 {
        verify_csrf_origin_for_peer(&state.config, &headers, peer)?;
    }

    let username = req.username.trim();
    if username.is_empty() || username.chars().count() > 128 {
        return Err(ApiError::BadRequest("Username is required".into()));
    }
    if req.password.is_empty() || req.password.len() > 512 {
        return Err(ApiError::BadRequest("Password is required".into()));
    }

    let ip = client_ip_key(&state.config, &headers, peer);
    if let Err(retry_secs) = state.login_limiter.check_and_record(&ip, username) {
        return Err(ApiError::TooManyRequests(format!(
            "Too many login attempts. Please wait {retry_secs}s and try again."
        )));
    }

    let jf = crate::jellyfin::authenticate(&state, username, &req.password).await?;

    let db_for_user = state.db.clone();
    let jf_user_id = jf.user_id.clone();
    let jf_username = jf.username.clone();
    let jf_display_name = jf.display_name.clone();
    let jf_is_admin = jf.is_admin;
    let jf_primary_image_tag = jf.primary_image_tag.clone();
    let (user, active_ban) = tokio::task::spawn_blocking(move || -> ApiResult<_> {
        let user = db_for_user.upsert_user(
            &jf_user_id,
            &jf_username,
            &jf_display_name,
            jf_is_admin,
            jf_primary_image_tag.as_deref(),
        )?;
        let ban = db_for_user.get_active_ban(&user.id)?;
        Ok((user, ban))
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    if let Some(ban) = active_ban {
        return Err(ApiError::Forbidden(crate::moderation::format_ban_message(
            &ban,
        )));
    }

    let (seerr_cookies_enc, seerr_username, seerr_email, seerr_last_error, seerr_sso_cookies) =
        if state.config.jellyseerr_url.is_some() {
            match crate::seerr::authenticate_with_jellyfin(&state, username, &req.password).await {
                Ok(outcome) => {
                    let enc = state
                        .crypto
                        .encrypt_str(&outcome.cookie_header)
                        .map_err(|e| ApiError::Internal(format!("Encrypt seerr cookie: {e}")))?;
                    (
                        Some(enc),
                        outcome.username,
                        outcome.email,
                        None,
                        Some(outcome.cookie_header),
                    )
                }
                Err(err_msg) => (None, None, None, Some(err_msg), None),
            }
        } else if state.config.demo_mode {
            let demo_cookie = format!(
                "mchub_demo_seerr=1; mchub_demo_user={}",
                urlencoding::encode(&jf.username)
            );
            let enc = state
                .crypto
                .encrypt_str(&demo_cookie)
                .map_err(|e| ApiError::Internal(format!("Encrypt demo seerr cookie: {e}")))?;
            (
                Some(enc),
                Some(jf.display_name.clone()),
                Some(format!(
                    "{}@demo.example.com",
                    jf.username.to_ascii_lowercase()
                )),
                None,
                None,
            )
        } else {
            (None, None, None, None, None)
        };

    let jf_token_enc = state
        .crypto
        .encrypt_str(&jf.access_token)
        .map_err(|e| ApiError::Internal(format!("Encrypt Jellyfin token: {e}")))?;

    let raw_session_token = Crypto::generate_session_token();
    let token_hash = Crypto::hash_token(&raw_session_token);
    let ttl_secs = state.config.session_ttl_hours * 3600;
    let expires_at = (Utc::now() + Duration::hours(state.config.session_ttl_hours))
        .to_rfc3339_opts(SecondsFormat::Millis, true);

    let user_agent = sanitize_user_agent(&headers);
    let ip_prefix = truncate_ip_prefix(&ip);

    let session_record = SessionRecord {
        token_hash,
        user: user.clone(),
        jf_token_enc,
        jf_device_id: jf.device_id,
        seerr_cookies_enc,
        seerr_username,
        seerr_email,
        seerr_last_error,
        expires_at: expires_at.clone(),
    };

    let db_for_session = state.db.clone();
    let session_record = tokio::task::spawn_blocking(move || -> ApiResult<SessionRecord> {
        db_for_session.create_session(
            &session_record.token_hash,
            &session_record.user.id,
            &session_record.jf_token_enc,
            &session_record.jf_device_id,
            session_record.seerr_cookies_enc.as_deref(),
            session_record.seerr_username.as_deref(),
            session_record.seerr_email.as_deref(),
            session_record.seerr_last_error.as_deref(),
            &session_record.expires_at,
            user_agent.as_deref(),
            ip_prefix.as_deref(),
        )?;
        Ok(session_record)
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    state
        .session_validation_cache
        .mark_validated(&session_record.token_hash);
    state
        .session_last_seen_throttle
        .mark_touched(&session_record.token_hash);

    if let Some(cookies) = seerr_sso_cookies {
        let state_clone = Arc::clone(&state);
        let uid = session_record.user.id.clone();
        tokio::spawn(async move {
            crate::requests::client::sync_seerr_user_link_after_auth(&state_clone, &uid, &cookies)
                .await;
        });
    }

    let seerr = build_seerr_status(&state.config, &session_record);
    let tube_allowed = {
        let db = state.db.clone();
        let uid = user.id.clone();
        tokio::task::spawn_blocking(move || db.is_user_tube_enabled(&uid))
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or(true)
    };
    let tube = mchub_models::TubeStatus {
        enabled: state.config.tube.enabled,
        allowed: state.config.tube.enabled && tube_allowed,
        demo_mode: state.config.demo_mode,
        max_height: state.config.tube.max_height,
    };
    let payload = SessionResponse {
        user,
        seerr,
        tube,
        demo_mode: state.config.demo_mode && state.config.jellyfin_url.is_none(),
        jellyfin_public_url: state
            .config
            .effective_jellyfin_public_url()
            .map(str::to_string),
        expires_at,
    };

    let secure_attr = if request_is_secure_for_peer(&state.config, &headers, peer) {
        "; Secure"
    } else {
        ""
    };
    let cookie_val = format!(
        "{SESSION_COOKIE_NAME}={raw_session_token}; HttpOnly; SameSite=Lax; Path=/; Max-Age={ttl_secs}{secure_attr}"
    );

    let mut resp = (StatusCode::OK, Json(payload)).into_response();
    resp.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie_val)
            .map_err(|e| ApiError::Internal(format!("Invalid Set-Cookie header: {e}")))?,
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

async fn logout_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: OptionalConnectInfo,
    csrf: MaybeCsrfVerified,
) -> ApiResult<Response> {
    let peer = remote.0;
    if !csrf.0 {
        verify_csrf_origin_for_peer(&state.config, &headers, peer)?;
    }

    if let Some(raw_token) = extract_session_token_ref(&headers) {
        let token_hash = Crypto::hash_token(raw_token);
        state.session_validation_cache.invalidate(&token_hash);
        state.session_last_seen_throttle.invalidate(&token_hash);
        state.requests.invalidate_session(&token_hash);
        state.tube.auth_cache.evict_session(&token_hash);
        let db = state.db.clone();
        let hash_for_db = token_hash.clone();
        let session = tokio::task::spawn_blocking(move || {
            let session = db.get_session(&hash_for_db).ok().flatten();
            let _ = db.delete_session(&hash_for_db);
            session
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))?;
        // Evict again after the delete so a concurrent fill cannot outlive the session.
        state.tube.auth_cache.evict_session(&token_hash);
        if let Some(session) = session {
            if state.config.jellyseerr_url.is_some() {
                if let Some(cookies) = session
                    .seerr_cookies_enc
                    .as_deref()
                    .and_then(|enc| state.crypto.decrypt_str(enc).ok())
                    .filter(|s| !s.trim().is_empty())
                {
                    let state_clone = Arc::clone(&state);
                    tokio::spawn(async move {
                        crate::requests::client::logout_best_effort(&state_clone, &cookies).await;
                    });
                }
            }
            state.chat.disconnect_session(&session.user.id, &token_hash);
            state
                .syncplay
                .disconnect_session(&session.user.id, &token_hash);
            if !state
                .chat
                .has_other_session_connections(&session.user.id, &token_hash)
            {
                state
                    .tube
                    .leave_all_parties_and_broadcast(&state.chat, &session.user.id);
            }
            state.player.invalidate_user_caches(&session.user.id);
            let handles = state.player.drain_session(&token_hash);
            let logouts = match state.crypto.decrypt_str(&session.jf_token_enc) {
                Ok(jf_token) => vec![crate::player::DeferredJfLogout {
                    token: jf_token,
                    device_id: session.jf_device_id,
                }],
                Err(_) => Vec::new(),
            };
            crate::player::spawn_teardown_then_logout(&state, handles, logouts);
        } else {
            let handles = state.player.drain_session(&token_hash);
            crate::player::spawn_teardown(&state, handles);
        }
    }

    let secure_attr = if request_is_secure_for_peer(&state.config, &headers, peer) {
        "; Secure"
    } else {
        ""
    };
    let clear_cookie =
        format!("{SESSION_COOKIE_NAME}=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0{secure_attr}");

    let mut resp = (StatusCode::OK, Json(serde_json::json!({ "ok": true }))).into_response();
    resp.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&clear_cookie)
            .map_err(|e| ApiError::Internal(format!("Invalid clear cookie header: {e}")))?,
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

async fn me_handler(State(state): State<Arc<AppState>>, mut auth: AuthUser) -> ApiResult<Response> {
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;

    let seerr = build_seerr_status(&state.config, &auth.session);
    let tube_allowed = {
        let db = state.db.clone();
        let uid = auth.session.user.id.clone();
        tokio::task::spawn_blocking(move || db.is_user_tube_enabled(&uid))
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or(true)
    };
    let tube = mchub_models::TubeStatus {
        enabled: state.config.tube.enabled,
        allowed: state.config.tube.enabled && tube_allowed,
        demo_mode: state.config.demo_mode,
        max_height: state.config.tube.max_height,
    };
    let payload = SessionResponse {
        user: auth.session.user,
        seerr,
        tube,
        demo_mode: state.config.demo_mode && state.config.jellyfin_url.is_none(),
        jellyfin_public_url: state
            .config
            .effective_jellyfin_public_url()
            .map(str::to_string),
        expires_at: auth.session.expires_at,
    };

    let mut resp = (StatusCode::OK, Json(payload)).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

async fn list_sessions_handler(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
) -> ApiResult<Response> {
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;

    let db = state.db.clone();
    let user_id = auth.session.user.id.clone();
    let current_hash = auth.session.token_hash.clone();
    let rows = tokio::task::spawn_blocking(move || db.list_user_sessions(&user_id))
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    let mut sessions: Vec<AuthSessionInfo> = rows
        .into_iter()
        .map(|row| {
            let is_current = row.token_hash == current_hash;
            AuthSessionInfo {
                id: Crypto::session_public_id(&row.token_hash),
                created_at: row.created_at,
                last_seen_at: row.last_seen_at,
                expires_at: row.expires_at,
                device_label: derive_device_label(row.user_agent.as_deref()),
                ip_prefix: row.ip_prefix,
                is_current,
            }
        })
        .collect();

    sessions.sort_by(|a, b| {
        b.is_current
            .cmp(&a.is_current)
            .then_with(|| b.last_seen_at.cmp(&a.last_seen_at))
            .then_with(|| b.created_at.cmp(&a.created_at))
    });

    let mut resp = (StatusCode::OK, Json(AuthSessionsResponse { sessions })).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

async fn revoke_session_handler(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: OptionalConnectInfo,
    csrf: MaybeCsrfVerified,
    Path(session_id): Path<String>,
) -> ApiResult<Response> {
    let peer = remote.0;
    if !csrf.0 {
        verify_csrf_origin_for_peer(&state.config, &headers, peer)?;
    }
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;

    let target_id = session_id.trim().to_string();
    if target_id.is_empty() || target_id.len() > 64 {
        return Err(ApiError::NotFound("Session not found".into()));
    }

    let db = state.db.clone();
    let user_id = auth.session.user.id.clone();
    let target_id_lookup = target_id.clone();
    let target = tokio::task::spawn_blocking(move || -> ApiResult<_> {
        let rows = db.list_user_sessions(&user_id)?;
        let found = rows
            .into_iter()
            .find(|r| Crypto::session_public_id(&r.token_hash) == target_id_lookup);
        if let Some(ref row) = found {
            db.delete_session(&row.token_hash)?;
        }
        Ok(found)
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??
    .ok_or_else(|| ApiError::NotFound("Session not found".into()))?;

    state
        .session_validation_cache
        .invalidate(&target.token_hash);
    state
        .session_last_seen_throttle
        .invalidate(&target.token_hash);
    state.requests.invalidate_session(&target.token_hash);
    state.tube.auth_cache.evict_session(&target.token_hash);
    if state.config.jellyseerr_url.is_some() {
        if let Some(cookies) = target
            .seerr_cookies_enc
            .as_deref()
            .and_then(|enc| state.crypto.decrypt_str(enc).ok())
            .filter(|s| !s.trim().is_empty())
        {
            let state_clone = Arc::clone(&state);
            tokio::spawn(async move {
                crate::requests::client::logout_best_effort(&state_clone, &cookies).await;
            });
        }
    }
    state
        .chat
        .disconnect_session(&auth.session.user.id, &target.token_hash);
    state
        .syncplay
        .disconnect_session(&auth.session.user.id, &target.token_hash);
    if !state
        .chat
        .has_other_session_connections(&auth.session.user.id, &target.token_hash)
    {
        state
            .tube
            .leave_all_parties_and_broadcast(&state.chat, &auth.session.user.id);
    }
    let handles = state.player.drain_session(&target.token_hash);
    let logouts = match state.crypto.decrypt_str(&target.jf_token_enc) {
        Ok(jf_token) => vec![crate::player::DeferredJfLogout {
            token: jf_token,
            device_id: target.jf_device_id,
        }],
        Err(_) => Vec::new(),
    };
    crate::player::spawn_teardown_then_logout(&state, handles, logouts);

    let payload = RevokeSessionResponse {
        ok: true,
        revoked_id: target_id,
    };
    let mut resp = (StatusCode::OK, Json(payload)).into_response();
    if target.token_hash == auth.session.token_hash {
        let secure_attr = if request_is_secure_for_peer(&state.config, &headers, peer) {
            "; Secure"
        } else {
            ""
        };
        let clear_cookie = format!(
            "{SESSION_COOKIE_NAME}=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0{secure_attr}"
        );
        resp.headers_mut().insert(
            header::SET_COOKIE,
            HeaderValue::from_str(&clear_cookie)
                .map_err(|e| ApiError::Internal(format!("Invalid clear cookie header: {e}")))?,
        );
    }
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

async fn revoke_other_sessions_handler(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: OptionalConnectInfo,
    csrf: MaybeCsrfVerified,
) -> ApiResult<Response> {
    let peer = remote.0;
    if !csrf.0 {
        verify_csrf_origin_for_peer(&state.config, &headers, peer)?;
    }
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;

    let db = state.db.clone();
    let user_id = auth.session.user.id.clone();
    let keep_hash = auth.session.token_hash.clone();
    let removed = tokio::task::spawn_blocking(move || -> ApiResult<_> {
        let removed = db.delete_other_user_sessions(&user_id, &keep_hash)?;
        // Web Push subscriptions are not bound to sessions, so a revoked device would keep
        // receiving notification titles/bodies. Drop every subscription for this account; the
        // current browser re-binds on its next push re-sync (Account page load).
        db.delete_all_web_push_subscriptions_for_user(&user_id)?;
        Ok(removed)
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    let revoked_count = removed.len();
    let mut handles = Vec::new();
    let mut logouts = Vec::new();
    let mut seerr_logouts = Vec::new();
    for row in removed {
        state.session_validation_cache.invalidate(&row.token_hash);
        state.session_last_seen_throttle.invalidate(&row.token_hash);
        state.requests.invalidate_session(&row.token_hash);
        state.tube.auth_cache.evict_session(&row.token_hash);
        if state.config.jellyseerr_url.is_some() {
            if let Some(cookies) = row
                .seerr_cookies_enc
                .as_deref()
                .and_then(|enc| state.crypto.decrypt_str(enc).ok())
                .filter(|s| !s.trim().is_empty())
            {
                seerr_logouts.push(cookies);
            }
        }
        state
            .chat
            .disconnect_session(&auth.session.user.id, &row.token_hash);
        handles.extend(state.player.drain_session(&row.token_hash));
        if let Ok(jf_token) = state.crypto.decrypt_str(&row.jf_token_enc) {
            logouts.push(crate::player::DeferredJfLogout {
                token: jf_token,
                device_id: row.jf_device_id,
            });
        }
    }
    if !seerr_logouts.is_empty() {
        let state_clone = Arc::clone(&state);
        tokio::spawn(async move {
            for cookies in seerr_logouts {
                crate::requests::client::logout_best_effort(&state_clone, &cookies).await;
            }
        });
    }
    state
        .chat
        .disconnect_other_sessions(&auth.session.user.id, &auth.session.token_hash);
    state
        .syncplay
        .disconnect_other_sessions(&auth.session.user.id, &auth.session.token_hash);
    crate::player::spawn_teardown_then_logout(&state, handles, logouts);

    let payload = RevokeOtherSessionsResponse {
        ok: true,
        revoked_count,
    };
    let mut resp = (StatusCode::OK, Json(payload)).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

pub fn sanitize_user_agent(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::USER_AGENT)?.to_str().ok()?;
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_STORED_USER_AGENT_CHARS)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub fn truncate_ip_prefix(raw_ip: &str) -> Option<String> {
    let parsed = raw_ip.trim().parse::<IpAddr>().ok()?;
    let normalized = match parsed {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 => v4,
    };
    match normalized {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            Some(format!("{a}.{b}.{c}.0/24"))
        }
        IpAddr::V6(v6) => {
            let [s0, s1, s2, _, _, _, _, _] = v6.segments();
            let masked = Ipv6Addr::new(s0, s1, s2, 0, 0, 0, 0, 0);
            Some(format!("{masked}/48"))
        }
    }
}

pub fn derive_device_label(user_agent: Option<&str>) -> String {
    let Some(ua) = user_agent.map(str::trim).filter(|s| !s.is_empty()) else {
        return "Web browser".to_string();
    };
    let lower = ua.to_ascii_lowercase();

    let browser = if lower.contains("edg/") || lower.contains("edga/") || lower.contains("edgios/")
    {
        Some("Edge")
    } else if lower.contains("opr/") || lower.contains("opera") {
        Some("Opera")
    } else if lower.contains("vivaldi/") {
        Some("Vivaldi")
    } else if lower.contains("brave") {
        Some("Brave")
    } else if lower.contains("firefox/") || lower.contains("fxios/") {
        Some("Firefox")
    } else if lower.contains("crios/") || lower.contains("chrome/") {
        Some("Chrome")
    } else if lower.contains("chromium/") {
        Some("Chromium")
    } else if lower.contains("safari/") {
        Some("Safari")
    } else if lower.starts_with("curl/") || lower.contains(" curl/") {
        Some("curl")
    } else {
        None
    };

    let os = if lower.contains("iphone") {
        Some("iPhone")
    } else if lower.contains("ipad") {
        Some("iPad")
    } else if lower.contains("android") {
        Some("Android")
    } else if lower.contains("cros") {
        Some("ChromeOS")
    } else if lower.contains("windows") {
        Some("Windows")
    } else if lower.contains("macintosh") || lower.contains("mac os x") {
        Some("macOS")
    } else if lower.contains("linux") {
        Some("Linux")
    } else {
        None
    };

    match (browser, os) {
        (Some(b), Some(o)) => format!("{b} on {o}"),
        (Some(b), None) => b.to_string(),
        (None, Some(o)) => format!("Browser on {o}"),
        (None, None) => "Web browser".to_string(),
    }
}

fn strip_host_port(host: &str) -> &str {
    if host.starts_with('[') {
        if let Some(end) = host.find(']') {
            return &host[..=end];
        }
        return host;
    }
    host.split(':').next().unwrap_or(host)
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host == "127.0.0.1"
        || host == "[::1]"
        || host == "::1"
}
