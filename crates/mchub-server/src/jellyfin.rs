use crate::auth::AuthUser;
use crate::config::Config;
use crate::error::{ApiError, ApiResult};
use crate::state::{AppState, CacheLookup, SingleflightValueCache};
use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use futures::StreamExt;
use mchub_models::{
    is_safe_media_id, ActiveStreamSummary, AdminLivePulseResponse, HubCounts, LibrarySummary,
    MediaHomeResponse, MediaItem, MediaKind, MediaSearchResponse, Platform, PlayMethodKind,
    PlaybackSnapshot, QuickConnectAuthorizeResponse, QuickConnectStatus, RefreshMetadataResponse,
    UpcomingDrop,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use subtle::ConstantTimeEq;

const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
const MAX_JF_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_JF_LIST_JSON_BYTES: usize = 8 * 1024 * 1024;
const MAX_LOGOUT_CONCURRENCY: usize = 8;
const JF_PUBLIC_INFO_CACHE_TTL: Duration = Duration::from_secs(60);
const JF_METADATA_NEGATIVE_TTL: Duration = Duration::from_secs(5);
/// Home "Up next" shelf size.
const HOME_UP_NEXT_LIMIT: usize = 12;
/// A series drops out of Up next once its last watched episode is older than this
/// (Jellyfin web's default "Max days in Next Up").
const HOME_UP_NEXT_MAX_DAYS: i64 = 365;

pub(crate) async fn read_json_bounded<T: serde::de::DeserializeOwned>(
    mut resp: reqwest::Response,
    max_bytes: usize,
    context: &str,
) -> ApiResult<T> {
    if resp
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(ApiError::BadGateway(format!(
            "{context} response exceeded size limit"
        )));
    }
    let initial_cap = resp
        .content_length()
        .and_then(|len| usize::try_from(len).ok())
        .map_or(0, |len| len.min(max_bytes).min(64 * 1024));
    let mut buf = Vec::with_capacity(initial_cap);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| ApiError::BadGateway(format!("{context} read failed: {}", e.without_url())))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(ApiError::BadGateway(format!(
                "{context} response exceeded size limit"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&buf)
        .map_err(|e| ApiError::BadGateway(format!("{context} decode failed: {e}")))
}

#[derive(Clone)]
pub struct JellyfinAuthResult {
    pub user_id: String,
    pub username: String,
    pub display_name: String,
    pub is_admin: bool,
    pub primary_image_tag: Option<String>,
    pub access_token: String,
    pub device_id: String,
}

impl std::fmt::Debug for JellyfinAuthResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JellyfinAuthResult")
            .field("user_id", &self.user_id)
            .field("username", &self.username)
            .field("display_name", &self.display_name)
            .field("is_admin", &self.is_admin)
            .field("primary_image_tag", &self.primary_image_tag)
            .field("access_token", &"[REDACTED]")
            .field("device_id", &self.device_id)
            .finish()
    }
}

pub const SESSION_REVALIDATE_TTL: std::time::Duration = std::time::Duration::from_secs(15 * 60);

fn sanitize_header_part(raw: &str) -> String {
    raw.chars()
        .filter(|&c| c != '"' && c != '\r' && c != '\n' && !c.is_control())
        .collect()
}

pub fn build_auth_header(device_id: &str, token: Option<&str>) -> String {
    let dev = sanitize_header_part(device_id);
    let ver = env!("CARGO_PKG_VERSION");
    match token {
        Some(tok) if !tok.is_empty() => {
            let safe_tok = sanitize_header_part(tok);
            format!(
                r#"MediaBrowser Client="McHub", Device="McHub Web", DeviceId="{dev}", Version="{ver}", Token="{safe_tok}""#
            )
        }
        _ => format!(
            r#"MediaBrowser Client="McHub", Device="McHub Web", DeviceId="{dev}", Version="{ver}""#
        ),
    }
}

fn constant_time_str_eq(a: &str, b: &str) -> bool {
    let ha = Sha256::digest(a.as_bytes());
    let hb = Sha256::digest(b.as_bytes());
    bool::from(ha.as_slice().ct_eq(hb.as_slice()))
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct JfAuthResponse {
    access_token: String,
    user: JfUserDto,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct JfUserDto {
    id: String,
    name: String,
    #[serde(default)]
    primary_image_tag: Option<String>,
    #[serde(default)]
    policy: Option<JfUserPolicy>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct JfUserPolicy {
    #[serde(default)]
    is_administrator: bool,
    #[serde(default)]
    is_disabled: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct JfSystemInfoPublic {
    #[serde(default)]
    server_name: Option<String>,
    #[serde(default)]
    version: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct JfItemCounts {
    #[serde(default)]
    movie_count: u64,
    #[serde(default)]
    series_count: u64,
    #[serde(default)]
    episode_count: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct JfItemsResult {
    #[serde(default)]
    items: Vec<JfBaseItem>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct JfBaseItem {
    id: String,
    name: String,
    #[serde(default, rename = "Type")]
    item_type: Option<String>,
    #[serde(default)]
    production_year: Option<u32>,
    #[serde(default)]
    series_name: Option<String>,
    #[serde(default)]
    parent_index_number: Option<u32>,
    #[serde(default)]
    index_number: Option<u32>,
    #[serde(default)]
    channel_number: Option<String>,
    #[serde(default)]
    current_program: Option<JfProgram>,
    #[serde(default)]
    run_time_ticks: Option<u64>,
    #[serde(default)]
    community_rating: Option<f32>,
    #[serde(default)]
    overview: Option<String>,
    #[serde(default)]
    user_data: Option<JfUserItemData>,
    #[serde(default)]
    series_id: Option<String>,
    #[serde(default)]
    series_primary_image_tag: Option<String>,
    /// Absent when Jellyfin omitted images; present but without `Primary` when the item has no
    /// still of its own.
    #[serde(default)]
    image_tags: Option<HashMap<String, String>>,
    #[serde(default)]
    parent_thumb_item_id: Option<String>,
    #[serde(default)]
    parent_backdrop_item_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct JfProgram {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    start_date: Option<String>,
    #[serde(default)]
    end_date: Option<String>,
    #[serde(default)]
    channel_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct JfProgramsResult {
    #[serde(default)]
    items: Vec<JfProgram>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct JfUserItemData {
    #[serde(default)]
    played_percentage: Option<f32>,
}

pub async fn authenticate(
    state: &AppState,
    username: &str,
    password: &str,
) -> ApiResult<JellyfinAuthResult> {
    if state.config.demo_mode && state.config.jellyfin_url.is_none() {
        let lower = username.trim().to_ascii_lowercase();
        let matched = match lower.as_str() {
            "alex" if constant_time_str_eq(password, "demo") => {
                Some(("demo-alex", "alex", "Alex Rivera", false))
            }
            "admin" if constant_time_str_eq(password, "admin") => {
                Some(("demo-admin", "admin", "Taylor (Admin)", true))
            }
            "sam" if constant_time_str_eq(password, "demo") => {
                Some(("demo-sam", "sam", "Sam Chen", false))
            }
            _ => {
                // Run constant-time dummy check to avoid timing side-channel on unknown user
                let _ = constant_time_str_eq(password, "dummy-placeholder-secret");
                None
            }
        };

        let Some((id, uname, display, is_admin)) = matched else {
            return Err(ApiError::Unauthorized(
                "Incorrect username or password. Check your media account and try again.".into(),
            ));
        };

        let device_id = format!("mchub-demo-{}", uuid::Uuid::new_v4().simple());
        return Ok(JellyfinAuthResult {
            user_id: id.to_string(),
            username: uname.to_string(),
            display_name: display.to_string(),
            is_admin,
            primary_image_tag: None,
            access_token: format!("demo-token-{uname}"),
            device_id,
        });
    }

    let base = state.config.jellyfin_url.as_deref().ok_or_else(|| {
        ApiError::ServiceUnavailable("Jellyfin server URL is not configured".into())
    })?;

    let device_id = format!("mchub-{}", uuid::Uuid::new_v4().simple());
    let auth_header = build_auth_header(&device_id, None);
    let url = format!("{base}/Users/AuthenticateByName");

    let resp = state
        .http
        .post(&url)
        .header("X-Emby-Authorization", &auth_header)
        .header("Authorization", &auth_header)
        .json(&serde_json::json!({
            "Username": username,
            "Pw": password,
        }))
        .send()
        .await
        .map_err(|err| {
            tracing::warn!(error = %err.without_url(), "Failed to reach Jellyfin during authentication");
            ApiError::BadGateway("Could not reach Jellyfin server".into())
        })?;

    let status = resp.status();
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return Err(ApiError::Unauthorized(
            "Incorrect username or password. Check your media account and try again.".into(),
        ));
    }
    if !status.is_success() {
        tracing::warn!(status = %status, "Jellyfin returned unexpected auth status");
        return Err(ApiError::BadGateway(format!(
            "Jellyfin authentication failed (HTTP {})",
            status.as_u16()
        )));
    }

    let body: JfAuthResponse = read_json_bounded(resp, MAX_JF_JSON_BYTES, "Jellyfin auth")
        .await
        .map_err(|err| {
            tracing::warn!(error = %err, "Failed to decode Jellyfin auth payload");
            ApiError::BadGateway("Invalid response from Jellyfin server".into())
        })?;

    let is_admin = body
        .user
        .policy
        .as_ref()
        .map(|p| p.is_administrator)
        .unwrap_or(false);

    let display_name = body.user.name.clone();
    Ok(JellyfinAuthResult {
        user_id: body.user.id,
        username: body.user.name,
        display_name,
        is_admin,
        primary_image_tag: body.user.primary_image_tag,
        access_token: body.access_token,
        device_id,
    })
}

pub async fn notify_logout(state: &AppState, token: &str, device_id: &str) {
    notify_logout_with_timeout(
        &state.http,
        state.config.jellyfin_url.as_deref(),
        token,
        device_id,
        crate::player::jf::TEARDOWN_REQUEST_TIMEOUT,
    )
    .await;
}

pub async fn notify_logout_with_timeout(
    http: &reqwest::Client,
    base: Option<&str>,
    token: &str,
    device_id: &str,
    timeout: std::time::Duration,
) {
    let Some(base) = base.map(|s| s.trim_end_matches('/')) else {
        return;
    };
    if token.is_empty() || token.starts_with("demo-token-") {
        return;
    }

    let auth_header = build_auth_header(device_id, Some(token));
    let url = format!("{base}/Sessions/Logout");
    let res = http
        .post(&url)
        .timeout(timeout)
        .header("X-Emby-Authorization", &auth_header)
        .header("Authorization", &auth_header)
        .send()
        .await;

    if let Err(err) = res {
        tracing::debug!(error = %err.without_url(), "Best-effort Jellyfin logout notification failed");
    }
}

pub async fn notify_logout_sessions(
    state: &Arc<AppState>,
    sessions: Vec<crate::db::UserSessionRow>,
) {
    if sessions.is_empty() {
        return;
    }
    futures::stream::iter(sessions)
        .for_each_concurrent(MAX_LOGOUT_CONCURRENCY, |row| {
            let state = Arc::clone(state);
            async move {
                if let Ok(jf_token) = state.crypto.decrypt_str(&row.jf_token_enc) {
                    notify_logout(&state, &jf_token, &row.jf_device_id).await;
                }
            }
        })
        .await;
}

/// Periodically revalidates the caller's cached Jellyfin access token and `IsAdministrator`
/// policy against Jellyfin `/Users/Me` (strictly using the user's own token, never
/// `JELLYFIN_API_KEY`). Revokes the local McHub session immediately if Jellyfin returns
/// 401/403 or marks the account disabled.
pub async fn revalidate_session(
    state: &AppState,
    auth: &mut AuthUser,
    force: bool,
) -> ApiResult<()> {
    let Some(base) = state.config.jellyfin_url.as_deref() else {
        return Ok(());
    };
    if auth.jf_access_token.is_empty() || auth.jf_access_token.starts_with("demo-token-") {
        return Ok(());
    }
    if !force
        && !state
            .session_validation_cache
            .needs_revalidation(&auth.session.token_hash, SESSION_REVALIDATE_TTL)
    {
        return Ok(());
    }

    let auth_header = build_auth_header(&auth.session.jf_device_id, Some(&auth.jf_access_token));
    let url = format!("{}/Users/Me", base.trim_end_matches('/'));
    let resp = match state
        .http
        .get(&url)
        .header("X-Emby-Authorization", &auth_header)
        .header("Authorization", &auth_header)
        .send()
        .await
    {
        Ok(r) => r,
        Err(err) => {
            tracing::warn!(
                error = %err.without_url(),
                user_id = %auth.session.user.id,
                "Jellyfin session revalidation failed due to upstream error"
            );
            if force {
                return Err(ApiError::BadGateway(
                    "Unable to verify session with Jellyfin server".into(),
                ));
            }
            return Ok(());
        }
    };

    let status = resp.status();
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        tracing::info!(
            user_id = %auth.session.user.id,
            status = status.as_u16(),
            "Jellyfin rejected cached user token; revoking McHub session"
        );
        let db = state.db.clone();
        let token_hash = auth.session.token_hash.clone();
        let _ = tokio::task::spawn_blocking(move || db.delete_session(&token_hash)).await;
        state
            .session_validation_cache
            .invalidate(&auth.session.token_hash);
        state
            .session_last_seen_throttle
            .invalidate(&auth.session.token_hash);
        state.requests.invalidate_session(&auth.session.token_hash);
        if state.config.jellyseerr_url.is_some() {
            if let Some(cookies) = auth
                .seerr_cookies
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                crate::requests::client::logout_best_effort(state, cookies).await;
            }
        }
        state
            .chat
            .disconnect_session(&auth.session.user.id, &auth.session.token_hash);
        state
            .syncplay
            .disconnect_session(&auth.session.user.id, &auth.session.token_hash);
        let drained = state.player.drain_session(&auth.session.token_hash);
        crate::player::spawn_teardown(state, drained);
        return Err(ApiError::Unauthorized(
            "Session expired or revoked in Jellyfin".into(),
        ));
    }

    if !status.is_success() {
        tracing::warn!(
            status = status.as_u16(),
            user_id = %auth.session.user.id,
            "Jellyfin /Users/Me returned non-success status during revalidation"
        );
        if force {
            return Err(ApiError::BadGateway(
                "Unable to verify session with Jellyfin server".into(),
            ));
        }
        return Ok(());
    }

    let user_dto: JfUserDto =
        match read_json_bounded(resp, MAX_JF_JSON_BYTES, "Jellyfin /Users/Me").await {
            Ok(u) => u,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "Failed decoding Jellyfin /Users/Me payload during revalidation"
                );
                if force {
                    return Err(ApiError::BadGateway(
                        "Invalid response from Jellyfin server".into(),
                    ));
                }
                return Ok(());
            }
        };

    let is_disabled = user_dto.policy.as_ref().is_some_and(|p| p.is_disabled);
    if is_disabled {
        tracing::info!(
            user_id = %auth.session.user.id,
            "Jellyfin account is disabled; revoking all McHub sessions"
        );
        let db = state.db.clone();
        let user_id = auth.session.user.id.clone();
        let removed_sessions = tokio::task::spawn_blocking(move || {
            let removed = db.delete_all_user_sessions(&user_id);
            let _ = db.delete_all_web_push_subscriptions_for_user(&user_id);
            let _ = db.delete_seerr_user_link(&user_id);
            removed
        })
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
        let mut seerr_logouts: Vec<String> = Vec::new();
        for row in &removed_sessions {
            state.session_validation_cache.invalidate(&row.token_hash);
            state.session_last_seen_throttle.invalidate(&row.token_hash);
            state.requests.invalidate_session(&row.token_hash);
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
        }
        state
            .session_validation_cache
            .invalidate(&auth.session.token_hash);
        state
            .session_last_seen_throttle
            .invalidate(&auth.session.token_hash);
        state.requests.invalidate_session(&auth.session.token_hash);
        if state.config.jellyseerr_url.is_some() && seerr_logouts.is_empty() {
            if let Some(cookies) = auth
                .seerr_cookies
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                seerr_logouts.push(cookies.to_string());
            }
        }
        if !seerr_logouts.is_empty() {
            futures::future::join_all(
                seerr_logouts
                    .iter()
                    .map(|c| crate::requests::client::logout_best_effort(state, c)),
            )
            .await;
        }
        state.tube.auth_cache.evict_user(&auth.session.user.id);
        state.chat.disconnect_user_sessions(&auth.session.user.id);
        state.syncplay.disconnect_user(&auth.session.user.id);
        state
            .tube
            .leave_all_parties_and_broadcast(&state.chat, &auth.session.user.id);
        let mut drained = state.player.drain_user(&auth.session.user.id);
        for row in &removed_sessions {
            drained.extend(state.player.drain_session(&row.token_hash));
        }
        drained.extend(state.player.drain_session(&auth.session.token_hash));
        crate::player::spawn_teardown(state, drained);
        return Err(ApiError::Unauthorized(
            "Jellyfin account is disabled".into(),
        ));
    }

    let prev_is_admin = auth.session.user.is_admin;
    let is_admin = user_dto.policy.as_ref().is_some_and(|p| p.is_administrator);
    if is_admin != prev_is_admin || user_dto.name != auth.session.user.username {
        let db = state.db.clone();
        let user_id = auth.session.user.id.clone();
        let user_name = user_dto.name.clone();
        let image_tag = user_dto.primary_image_tag.clone();
        let upsert_res = tokio::task::spawn_blocking(move || {
            db.upsert_user(
                &user_id,
                &user_name,
                &user_name,
                is_admin,
                image_tag.as_deref(),
            )
        })
        .await;
        match upsert_res {
            Ok(Ok(updated)) => auth.session.user = updated,
            Ok(Err(err)) => {
                tracing::warn!(
                    error = %err,
                    user_id = %auth.session.user.id,
                    "Failed to persist revalidated Jellyfin user metadata"
                );
                auth.session.user.is_admin = is_admin;
                auth.session.user.username = user_dto.name;
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    user_id = %auth.session.user.id,
                    "Blocking task failed while persisting revalidated Jellyfin user metadata"
                );
                auth.session.user.is_admin = is_admin;
                auth.session.user.username = user_dto.name;
            }
        }
        if is_admin != prev_is_admin {
            state
                .chat
                .sync_user_admin_flag(&auth.session.user.id, is_admin);
        }
    }

    state
        .session_validation_cache
        .mark_validated(&auth.session.token_hash);
    Ok(())
}

/// Ensures `JELLYFIN_API_KEY` never masks a revoked user token or demoted administrator
/// by freshly validating the caller's own Jellyfin token before escalating to the service key.
async fn verify_caller_before_service_key(
    state: &AppState,
    auth: &AuthUser,
    require_admin: bool,
) -> ApiResult<()> {
    if state.config.jellyfin_api_key.is_none() || state.config.jellyfin_url.is_none() {
        return Ok(());
    }
    let mut checked = auth.clone();
    revalidate_session(state, &mut checked, true).await?;
    if require_admin && !checked.session.user.is_admin {
        return Err(ApiError::Forbidden("Admin privileges required".into()));
    }
    Ok(())
}

/// Verifies that the authenticated viewer can access Jellyfin item `item_id`.
/// Used by Native Requests to confirm `jellyfinMediaId` before surfacing a direct
/// `/watch/{item_id}` link.
pub async fn verify_user_can_access_item(state: &AppState, auth: &AuthUser, item_id: &str) -> bool {
    if !is_safe_media_id(item_id) {
        return false;
    }
    if state.config.demo_mode && state.config.jellyfin_url.is_none() {
        return demo_catalog(None).find(item_id).is_some();
    }
    let Some(base) = state.config.jellyfin_url.as_deref() else {
        return false;
    };
    if auth.jf_access_token.is_empty() {
        return false;
    }
    let auth_header = build_auth_header(&auth.session.jf_device_id, Some(&auth.jf_access_token));
    let url = format!(
        "{}/Items/{item_id}?userId={}",
        base.trim_end_matches('/'),
        urlencoding::encode(&auth.session.user.id)
    );
    match state
        .http
        .get(&url)
        .timeout(Duration::from_secs(3))
        .header("X-Emby-Authorization", &auth_header)
        .header("Authorization", &auth_header)
        .send()
        .await
    {
        Ok(resp) => resp.status().is_success(),
        Err(err) => {
            tracing::debug!(
                error = %err.without_url(),
                item_id = %item_id,
                "Jellyfin item access verification failed"
            );
            false
        }
    }
}

pub async fn quick_connect_status(state: &AppState) -> ApiResult<QuickConnectStatus> {
    if state.config.demo_mode && state.config.jellyfin_url.is_none() {
        return Ok(QuickConnectStatus {
            enabled: true,
            demo_mode: true,
            message: None,
        });
    }

    let Some(base) = state.config.jellyfin_url.as_deref() else {
        return Ok(QuickConnectStatus {
            enabled: false,
            demo_mode: false,
            message: Some("Jellyfin server URL is not configured.".to_string()),
        });
    };

    let url = format!("{base}/QuickConnect/Enabled");
    match state.http.get(&url).send().await {
        Ok(resp) if resp.status().is_success() => {
            let enabled =
                read_json_bounded::<bool>(resp, MAX_JF_JSON_BYTES, "Jellyfin Quick Connect")
                    .await
                    .unwrap_or(false);
            Ok(QuickConnectStatus {
                enabled,
                demo_mode: false,
                message: if enabled {
                    None
                } else {
                    Some("Quick Connect is currently disabled in Jellyfin Dashboard → Networking / General.".to_string())
                },
            })
        }
        Ok(resp) => Ok(QuickConnectStatus {
            enabled: false,
            demo_mode: false,
            message: Some(format!(
                "Could not check Quick Connect status (Jellyfin HTTP {}).",
                resp.status().as_u16()
            )),
        }),
        Err(_) => Ok(QuickConnectStatus {
            enabled: false,
            demo_mode: false,
            message: Some("Could not reach Jellyfin server.".to_string()),
        }),
    }
}

pub async fn authorize_quick_connect(
    state: &AppState,
    auth: &AuthUser,
    raw_code: &str,
) -> ApiResult<QuickConnectAuthorizeResponse> {
    let code: String = raw_code
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ApiError::BadRequest(
            "Enter the 6-digit Quick Connect code shown on your TV.".to_string(),
        ));
    }

    if state.config.demo_mode && state.config.jellyfin_url.is_none() {
        if code == "000000" {
            return Err(ApiError::NotFound(
                "Invalid or expired Quick Connect code. Check the code on your TV and try again."
                    .to_string(),
            ));
        }
        return Ok(QuickConnectAuthorizeResponse {
            authorized: true,
            message: format!(
                "Demo TV authorized for {}! Check your TV — it will sign in automatically.",
                auth.session.user.display_name
            ),
        });
    }

    let base = state.config.jellyfin_url.as_deref().ok_or_else(|| {
        ApiError::ServiceUnavailable("Jellyfin server URL is not configured".to_string())
    })?;

    let auth_header = build_auth_header(&auth.session.jf_device_id, Some(&auth.jf_access_token));
    let url = format!("{base}/QuickConnect/Authorize?code={code}");
    let resp = state
        .http
        .post(&url)
        .header("X-Emby-Authorization", &auth_header)
        .header("Authorization", &auth_header)
        .send()
        .await
        .map_err(|err| {
            tracing::warn!(error = %err.without_url(), "Failed to reach Jellyfin during Quick Connect");
            ApiError::BadGateway("Could not reach Jellyfin server.".to_string())
        })?;

    let status = resp.status();
    if status == StatusCode::NOT_FOUND || status == StatusCode::BAD_REQUEST {
        return Err(ApiError::NotFound(
            "Invalid or expired Quick Connect code. Check the code on your TV and try again."
                .to_string(),
        ));
    }
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return Err(ApiError::Unauthorized(
            "Jellyfin rejected Quick Connect — ensure Quick Connect is enabled and your session is active."
                .to_string(),
        ));
    }
    if !status.is_success() {
        tracing::warn!(status = %status, "Jellyfin Quick Connect returned unexpected status");
        return Err(ApiError::BadGateway(format!(
            "Jellyfin Quick Connect failed (HTTP {}).",
            status.as_u16()
        )));
    }

    Ok(QuickConnectAuthorizeResponse {
        authorized: true,
        message: "TV authorized! Check your screen — it will sign in automatically.".to_string(),
    })
}

fn unavailable_media_home(
    counts: HubCounts,
    upcoming_drops: Vec<UpcomingDrop>,
) -> MediaHomeResponse {
    MediaHomeResponse {
        jellyfin_online: false,
        jellyfin_server_name: None,
        jellyfin_version: None,
        jellyfin_error: Some("Media server temporarily unavailable; retrying shortly.".to_string()),
        counts,
        library: LibrarySummary::default(),
        continue_watching: Vec::new(),
        up_next: Vec::new(),
        recent_movies: Vec::new(),
        recent_shows: Vec::new(),
        live_channels: Vec::new(),
        upcoming_drops,
    }
}

/// Jellyfin Next Up for the Home shelf: the next episode of each series the viewer has watched
/// within [`HOME_UP_NEXT_MAX_DAYS`], most recently watched series first.
///
/// `EnableResumable=false` leaves episodes already in progress to Continue watching.
/// `DisableFirstEpisode=true` stops 10.9/10.10 servers from padding the list with first episodes
/// of shows the viewer never started; 12.x only considers watched series and ignores it.
fn home_next_up_url(base: &str, encoded_user_id: &str, now: DateTime<Utc>) -> String {
    let cutoff = (now - ChronoDuration::days(HOME_UP_NEXT_MAX_DAYS))
        .to_rfc3339_opts(SecondsFormat::Secs, true);
    format!(
        "{base}/Shows/NextUp?UserId={encoded_user_id}&Limit={HOME_UP_NEXT_LIMIT}&Fields=Overview&EnableUserData=true&EnableTotalRecordCount=false&EnableResumable=false&DisableFirstEpisode=true&NextUpDateCutoff={}",
        urlencoding::encode(&cutoff),
    )
}

/// Maps Next Up episodes for the Home shelf. Episodes the viewer has started are dropped even if
/// the server returned them (servers without `EnableResumable` do): they belong to Continue
/// watching.
fn build_up_next(
    items: Vec<JfBaseItem>,
    continue_watching: &[MediaItem],
    public_jf: Option<&str>,
) -> Vec<MediaItem> {
    items
        .into_iter()
        .map(|item| map_jf_item(item, public_jf, Some(MediaKind::Episode)))
        .filter(|ep| ep.played_percentage.is_none_or(|p| p <= 0.0))
        .filter(|ep| !continue_watching.iter().any(|cw| cw.id == ep.id))
        .take(HOME_UP_NEXT_LIMIT)
        .collect()
}

pub async fn fetch_home(state: &AppState, auth: &AuthUser) -> ApiResult<MediaHomeResponse> {
    let db = state.db.clone();
    let online = state.chat.online_count();
    let counts = tokio::task::spawn_blocking(move || db.hub_counts(online))
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    if state.config.demo_mode && state.config.jellyfin_url.is_none() {
        let catalog = demo_catalog(state.config.effective_jellyfin_public_url());
        let upcoming_drops = crate::upcoming::fetch_upcoming_drops(state, auth).await;
        return Ok(MediaHomeResponse {
            jellyfin_online: true,
            jellyfin_server_name: Some("McHub Demo Media".to_string()),
            jellyfin_version: Some("10.10.6-demo".to_string()),
            jellyfin_error: None,
            counts,
            library: LibrarySummary {
                movies_count: 142,
                series_count: 48,
                episodes_count: 1_840,
                live_channels_count: catalog.live_channels.len() as u64,
            },
            continue_watching: catalog.continue_watching,
            up_next: catalog.up_next,
            recent_movies: catalog.recent_movies,
            recent_shows: catalog.recent_shows,
            live_channels: catalog.live_channels,
            upcoming_drops,
        });
    }

    let Some(base) = state.config.jellyfin_url.as_deref() else {
        let upcoming_drops = crate::upcoming::fetch_upcoming_drops(state, auth).await;
        return Ok(MediaHomeResponse {
            jellyfin_online: false,
            jellyfin_server_name: None,
            jellyfin_version: None,
            jellyfin_error: Some("Jellyfin server URL is not configured".to_string()),
            counts,
            library: LibrarySummary::default(),
            continue_watching: Vec::new(),
            up_next: Vec::new(),
            recent_movies: Vec::new(),
            recent_shows: Vec::new(),
            live_channels: Vec::new(),
            upcoming_drops,
        });
    };

    let user_id = &auth.session.user.id;
    match state.media_home_cache.get_fresh_state(user_id) {
        CacheLookup::Hit(mut cached) => {
            cached.counts = counts;
            return Ok(cached);
        }
        CacheLookup::NegativeHit => {
            let upcoming_drops = crate::upcoming::fetch_upcoming_drops(state, auth).await;
            return Ok(unavailable_media_home(counts, upcoming_drops));
        }
        CacheLookup::Miss => {}
    }

    let _fetch_guard = state.media_home_cache.lock_user_fetch(user_id).await;
    match state.media_home_cache.get_fresh_state(user_id) {
        CacheLookup::Hit(mut cached) => {
            cached.counts = counts;
            return Ok(cached);
        }
        CacheLookup::NegativeHit => {
            drop(_fetch_guard);
            let upcoming_drops = crate::upcoming::fetch_upcoming_drops(state, auth).await;
            return Ok(unavailable_media_home(counts, upcoming_drops));
        }
        CacheLookup::Miss => {}
    }

    let home_cache_gen = state.media_home_cache.generation();
    let auth_header = build_auth_header(&auth.session.jf_device_id, Some(&auth.jf_access_token));
    let uid = urlencoding::encode(user_id);
    let public_jf = state.config.effective_jellyfin_public_url();

    let info_url = format!("{base}/System/Info/Public");
    let counts_url = format!("{base}/Items/Counts");
    let resume_url = format!(
        "{base}/Users/{uid}/Items/Resume?Limit=8&Recursive=true&Fields=Overview&MediaTypes=Video"
    );
    let movies_url = format!(
        "{base}/Users/{uid}/Items?IncludeItemTypes=Movie&Recursive=true&SortBy=DateCreated&SortOrder=Descending&Limit=12&Fields=Overview"
    );
    let shows_url = format!(
        "{base}/Users/{uid}/Items?IncludeItemTypes=Series&Recursive=true&SortBy=DateCreated&SortOrder=Descending&Limit=12&Fields=Overview"
    );
    let live_url = format!(
        "{base}/LiveTv/Channels?UserId={uid}&Limit=12&AddCurrentProgram=true&EnableUserData=true"
    );
    let now = Utc::now();
    let next_up_url = home_next_up_url(base, &uid, now);
    let min_start = now.to_rfc3339_opts(SecondsFormat::Secs, true);
    let max_start = (now + ChronoDuration::hours(8)).to_rfc3339_opts(SecondsFormat::Secs, true);
    let programs_url = format!(
        "{base}/LiveTv/Programs?UserId={uid}&MinStartDate={}&MaxStartDate={}&SortBy=StartDate&SortOrder=Ascending&Limit=80",
        urlencoding::encode(&min_start),
        urlencoding::encode(&max_start),
    );

    let (
        info_res,
        counts_res,
        resume_res,
        next_up_res,
        movies_res,
        shows_res,
        live_res,
        programs_res,
        upcoming_drops,
    ) = tokio::join!(
        jf_get_cached_json::<JfSystemInfoPublic>(
            state,
            &state.jf_public_info_cache,
            JF_PUBLIC_INFO_CACHE_TTL,
            &info_url,
            &auth_header,
            MAX_JF_JSON_BYTES,
        ),
        jf_get_json::<JfItemCounts>(state, &counts_url, &auth_header, MAX_JF_JSON_BYTES),
        jf_get_json::<JfItemsResult>(state, &resume_url, &auth_header, MAX_JF_LIST_JSON_BYTES),
        jf_get_json::<JfItemsResult>(state, &next_up_url, &auth_header, MAX_JF_LIST_JSON_BYTES),
        jf_get_json::<JfItemsResult>(state, &movies_url, &auth_header, MAX_JF_LIST_JSON_BYTES),
        jf_get_json::<JfItemsResult>(state, &shows_url, &auth_header, MAX_JF_LIST_JSON_BYTES),
        jf_get_json::<JfItemsResult>(state, &live_url, &auth_header, MAX_JF_LIST_JSON_BYTES),
        jf_get_json::<JfProgramsResult>(state, &programs_url, &auth_header, MAX_JF_LIST_JSON_BYTES),
        crate::upcoming::fetch_upcoming_drops(state, auth),
    );

    let all_jellyfin_failed = info_res.is_err()
        && counts_res.is_err()
        && resume_res.is_err()
        && next_up_res.is_err()
        && movies_res.is_err()
        && shows_res.is_err()
        && live_res.is_err()
        && programs_res.is_err();

    let (jellyfin_online, jellyfin_server_name, jellyfin_version, mut jellyfin_error) =
        match info_res {
            Ok(info) => (true, info.server_name, info.version, None),
            Err(err) => (false, None, None, Some(err)),
        };

    if jellyfin_error.is_none() {
        let core_errors: [Option<&str>; 4] = [
            counts_res.as_ref().err().map(String::as_str),
            resume_res.as_ref().err().map(String::as_str),
            movies_res.as_ref().err().map(String::as_str),
            shows_res.as_ref().err().map(String::as_str),
        ];
        if let Some(auth_err) = core_errors
            .iter()
            .flatten()
            .find(|e| e.contains("HTTP 401") || e.contains("HTTP 403"))
        {
            jellyfin_error = Some(format!(
                "Jellyfin session expired or unauthorized ({auth_err}). Sign out and sign in again."
            ));
        } else if core_errors.iter().all(Option::is_some) {
            if let Some(first_err) = core_errors[0] {
                jellyfin_error = Some(first_err.to_string());
            }
        }
    }

    let mut live_channels: Vec<MediaItem> = live_res
        .map(|r| {
            r.items
                .into_iter()
                .map(|item| map_jf_item(item, public_jf, Some(MediaKind::LiveTv)))
                .collect()
        })
        .unwrap_or_default();
    if !live_channels.is_empty() {
        match programs_res {
            Ok(res) => {
                let saturated = res.items.len() >= 80;
                apply_live_programs(&mut live_channels, &res.items, &min_start);
                if saturated && live_channels.iter().any(|c| c.next_program.is_none()) {
                    enrich_live_channels_with_next(
                        state,
                        base,
                        &uid,
                        &auth_header,
                        &mut live_channels,
                    )
                    .await;
                }
            }
            Err(err) => {
                tracing::debug!(error = %err, "Best-effort concurrent LiveTv/Programs lookup failed");
            }
        }
    }

    let library = match counts_res {
        Ok(c) => LibrarySummary {
            movies_count: c.movie_count,
            series_count: c.series_count,
            episodes_count: c.episode_count,
            live_channels_count: live_channels.len() as u64,
        },
        Err(_) => LibrarySummary {
            live_channels_count: live_channels.len() as u64,
            ..LibrarySummary::default()
        },
    };

    let continue_watching: Vec<MediaItem> = resume_res
        .map(|r| {
            r.items
                .into_iter()
                .map(|item| map_jf_item(item, public_jf, None))
                .collect()
        })
        .unwrap_or_default();

    // Best-effort: a failed Next Up lookup hides the shelf rather than flagging the library.
    let up_next = match next_up_res {
        Ok(r) => build_up_next(r.items, &continue_watching, public_jf),
        Err(err) => {
            tracing::debug!(error = %err, "Best-effort Jellyfin Shows/NextUp lookup failed");
            Vec::new()
        }
    };

    let recent_movies = movies_res
        .map(|r| {
            r.items
                .into_iter()
                .map(|item| map_jf_item(item, public_jf, Some(MediaKind::Movie)))
                .collect()
        })
        .unwrap_or_default();

    let recent_shows = shows_res
        .map(|r| {
            r.items
                .into_iter()
                .map(|item| map_jf_item(item, public_jf, Some(MediaKind::Series)))
                .collect()
        })
        .unwrap_or_default();

    let response = MediaHomeResponse {
        jellyfin_online,
        jellyfin_server_name,
        jellyfin_version,
        jellyfin_error,
        counts,
        library,
        continue_watching,
        up_next,
        recent_movies,
        recent_shows,
        live_channels,
        upcoming_drops,
    };

    if response.jellyfin_online && response.jellyfin_error.is_none() {
        state
            .media_home_cache
            .set_if_generation(user_id, home_cache_gen, response.clone());
    } else if all_jellyfin_failed {
        state
            .media_home_cache
            .set_negative_if_generation(user_id, home_cache_gen);
    }

    Ok(response)
}

pub async fn search_items(
    state: &AppState,
    auth: &AuthUser,
    query: &str,
    kind: Option<MediaKind>,
    limit: usize,
) -> ApiResult<MediaSearchResponse> {
    let trimmed = query.trim();
    let eff_limit = limit.clamp(1, 30);

    if state.config.demo_mode && state.config.jellyfin_url.is_none() {
        let catalog = demo_catalog(state.config.effective_jellyfin_public_url());
        let needle = trimmed.to_ascii_lowercase();

        let mut all_items = Vec::new();
        all_items.extend(catalog.recent_shows);
        all_items.extend(catalog.recent_movies);
        all_items.extend(catalog.continue_watching);
        all_items.extend(catalog.up_next);
        all_items.extend(catalog.live_channels);

        let items: Vec<MediaItem> = all_items
            .into_iter()
            .filter(|item| {
                if let Some(k) = kind {
                    if k == MediaKind::Series {
                        if item.kind != MediaKind::Series && item.kind != MediaKind::Episode {
                            return false;
                        }
                    } else if item.kind != k {
                        return false;
                    }
                }
                if needle.is_empty() {
                    return true;
                }
                item.title.to_ascii_lowercase().contains(&needle)
                    || item
                        .subtitle
                        .as_deref()
                        .is_some_and(|s| s.to_ascii_lowercase().contains(&needle))
                    || item
                        .series_name
                        .as_deref()
                        .is_some_and(|s| s.to_ascii_lowercase().contains(&needle))
                    || item
                        .current_program
                        .as_deref()
                        .is_some_and(|s| s.to_ascii_lowercase().contains(&needle))
                    || item
                        .overview
                        .as_deref()
                        .is_some_and(|s| s.to_ascii_lowercase().contains(&needle))
            })
            .take(eff_limit)
            .collect();

        return Ok(MediaSearchResponse {
            query: trimmed.to_string(),
            items,
            jellyfin_error: None,
        });
    }

    let Some(base) = state.config.jellyfin_url.as_deref() else {
        return Ok(MediaSearchResponse {
            query: trimmed.to_string(),
            items: Vec::new(),
            jellyfin_error: Some("Jellyfin server URL is not configured".to_string()),
        });
    };

    let auth_header = build_auth_header(&auth.session.jf_device_id, Some(&auth.jf_access_token));
    let uid = urlencoding::encode(&auth.session.user.id);
    let public_jf = state.config.effective_jellyfin_public_url();

    if kind == Some(MediaKind::LiveTv) {
        let live_url = format!(
            "{base}/LiveTv/Channels?UserId={uid}&Limit=50&AddCurrentProgram=true&EnableUserData=true"
        );
        return match jf_get_json::<JfItemsResult>(
            state,
            &live_url,
            &auth_header,
            MAX_JF_LIST_JSON_BYTES,
        )
        .await
        {
            Ok(res) => {
                let needle = trimmed.to_ascii_lowercase();
                let items = res
                    .items
                    .into_iter()
                    .map(|item| map_jf_item(item, public_jf, Some(MediaKind::LiveTv)))
                    .filter(|item| {
                        needle.is_empty()
                            || item.title.to_ascii_lowercase().contains(&needle)
                            || item
                                .current_program
                                .as_deref()
                                .is_some_and(|p| p.to_ascii_lowercase().contains(&needle))
                            || item
                                .channel_number
                                .as_deref()
                                .is_some_and(|c| c.to_ascii_lowercase().contains(&needle))
                    })
                    .take(eff_limit)
                    .collect();
                Ok(MediaSearchResponse {
                    query: trimmed.to_string(),
                    items,
                    jellyfin_error: None,
                })
            }
            Err(err) => Ok(MediaSearchResponse {
                query: trimmed.to_string(),
                items: Vec::new(),
                jellyfin_error: Some(err),
            }),
        };
    }

    let include_types = match kind {
        Some(MediaKind::Movie) => "Movie",
        Some(MediaKind::Series) => "Series",
        Some(MediaKind::Episode) => "Episode",
        _ => "Movie,Series,Episode,TvChannel",
    };

    let encoded_q = urlencoding::encode(trimmed);
    let url = format!(
        "{base}/Users/{uid}/Items?SearchTerm={encoded_q}&Recursive=true&IncludeItemTypes={include_types}&Limit={eff_limit}&Fields=Overview"
    );

    match jf_get_json::<JfItemsResult>(state, &url, &auth_header, MAX_JF_LIST_JSON_BYTES).await {
        Ok(res) => {
            let items = res
                .items
                .into_iter()
                .map(|item| map_jf_item(item, public_jf, None))
                .collect();
            Ok(MediaSearchResponse {
                query: trimmed.to_string(),
                items,
                jellyfin_error: None,
            })
        }
        Err(err) => Ok(MediaSearchResponse {
            query: trimmed.to_string(),
            items: Vec::new(),
            jellyfin_error: Some(err),
        }),
    }
}

pub async fn fetch_live_channels(state: &AppState, auth: &AuthUser) -> ApiResult<Vec<MediaItem>> {
    if state.config.demo_mode && state.config.jellyfin_url.is_none() {
        return Ok(demo_catalog(state.config.effective_jellyfin_public_url()).live_channels);
    }

    let Some(base) = state.config.jellyfin_url.as_deref() else {
        return Ok(Vec::new());
    };

    let auth_header = build_auth_header(&auth.session.jf_device_id, Some(&auth.jf_access_token));
    let uid = urlencoding::encode(&auth.session.user.id);
    let public_jf = state.config.effective_jellyfin_public_url();
    let url = format!(
        "{base}/LiveTv/Channels?UserId={uid}&Limit=40&AddCurrentProgram=true&EnableUserData=true"
    );

    match jf_get_json::<JfItemsResult>(state, &url, &auth_header, MAX_JF_LIST_JSON_BYTES).await {
        Ok(res) => {
            let mut channels: Vec<MediaItem> = res
                .items
                .into_iter()
                .map(|item| map_jf_item(item, public_jf, Some(MediaKind::LiveTv)))
                .collect();
            if !channels.is_empty() {
                enrich_live_channels_with_next(state, base, &uid, &auth_header, &mut channels)
                    .await;
            }
            Ok(channels)
        }
        Err(err) => Err(ApiError::BadGateway(err)),
    }
}

async fn enrich_live_channels_with_next(
    state: &AppState,
    base: &str,
    uid: &str,
    auth_header: &str,
    channels: &mut [MediaItem],
) {
    let channel_ids: Vec<&str> = channels
        .iter()
        .map(|c| c.id.as_str())
        .filter(|id| is_safe_media_id(id))
        .collect();
    if channel_ids.is_empty() {
        return;
    }

    let now = Utc::now();
    let min_start = now.to_rfc3339_opts(SecondsFormat::Secs, true);
    let max_start = (now + ChronoDuration::hours(8)).to_rfc3339_opts(SecondsFormat::Secs, true);
    let url = format!(
        "{base}/LiveTv/Programs?UserId={uid}&ChannelIds={}&MinStartDate={}&MaxStartDate={}&SortBy=StartDate&SortOrder=Ascending&Limit=80",
        urlencoding::encode(&channel_ids.join(",")),
        urlencoding::encode(&min_start),
        urlencoding::encode(&max_start),
    );

    let programs =
        match jf_get_json::<JfProgramsResult>(state, &url, auth_header, MAX_JF_LIST_JSON_BYTES)
            .await
        {
            Ok(res) => res.items,
            Err(err) => {
                tracing::debug!(error = %err, "Best-effort LiveTv/Programs up-next lookup failed");
                return;
            }
        };

    apply_live_programs(channels, &programs, &min_start);
}

fn apply_live_programs(channels: &mut [MediaItem], programs: &[JfProgram], min_start: &str) {
    for ch in channels.iter_mut() {
        if ch.next_program.is_some() {
            continue;
        }
        for prog in programs {
            if prog.channel_id.as_deref() != Some(ch.id.as_str()) {
                continue;
            }
            let Some(ref pname) = prog.name else {
                continue;
            };
            if pname.trim().is_empty() {
                continue;
            }
            let same_as_current = ch
                .current_program
                .as_deref()
                .is_some_and(|cur| cur == pname.as_str());
            let is_after_current = match (
                prog.start_date.as_deref(),
                ch.current_program_end.as_deref(),
            ) {
                (Some(ps), Some(ce)) => ps >= ce,
                (Some(ps), None) => !same_as_current && ps > min_start,
                _ => !same_as_current,
            };
            if is_after_current && !same_as_current {
                ch.next_program = Some(pname.clone());
                ch.next_program_start = prog.start_date.clone();
                break;
            }
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct ConditionalImageHeaders {
    pub if_none_match: Option<HeaderValue>,
    pub if_modified_since: Option<HeaderValue>,
    pub accept: Option<HeaderValue>,
}

impl ConditionalImageHeaders {
    pub(crate) fn from_headers(headers: &HeaderMap) -> Self {
        Self {
            if_none_match: headers.get(header::IF_NONE_MATCH).cloned(),
            if_modified_since: headers.get(header::IF_MODIFIED_SINCE).cloned(),
            accept: headers.get(header::ACCEPT).cloned(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.if_none_match.is_none() && self.if_modified_since.is_none() && self.accept.is_none()
    }
}

tokio::task_local! {
    pub(crate) static IMAGE_CONDITIONAL_HEADERS: ConditionalImageHeaders;
}

pub async fn proxy_item_image(
    state: &AppState,
    auth: &AuthUser,
    item_id: &str,
    max_width: Option<u32>,
    kind: Option<&str>,
) -> ApiResult<Response> {
    let cond = IMAGE_CONDITIONAL_HEADERS.try_with(Clone::clone).ok();
    proxy_item_image_inner(state, auth, item_id, max_width, kind, cond.as_ref()).await
}

pub async fn proxy_item_image_with_headers(
    state: &AppState,
    auth: &AuthUser,
    item_id: &str,
    max_width: Option<u32>,
    kind: Option<&str>,
    incoming_headers: &HeaderMap,
) -> ApiResult<Response> {
    let cond = ConditionalImageHeaders::from_headers(incoming_headers);
    proxy_item_image_inner(state, auth, item_id, max_width, kind, Some(&cond)).await
}

async fn proxy_item_image_inner(
    state: &AppState,
    auth: &AuthUser,
    item_id: &str,
    max_width: Option<u32>,
    kind: Option<&str>,
    cond: Option<&ConditionalImageHeaders>,
) -> ApiResult<Response> {
    if !is_safe_media_id(item_id) {
        return Err(ApiError::BadRequest("Invalid media item ID".into()));
    }
    let normalized_kind = match kind.map(str::trim).filter(|s| !s.is_empty()) {
        None => "primary",
        Some(k) if k.eq_ignore_ascii_case("primary") => "primary",
        Some(k) if k.eq_ignore_ascii_case("backdrop") => "backdrop",
        Some(k) if k.eq_ignore_ascii_case("thumb") => "thumb",
        Some(k) if k.eq_ignore_ascii_case("logo") => "logo",
        Some(_) => {
            return Err(ApiError::BadRequest(
                "Invalid image kind; expected primary, backdrop, thumb, or logo".into(),
            ))
        }
    };

    if state.config.demo_mode && state.config.jellyfin_url.is_none() {
        let catalog = demo_catalog(state.config.effective_jellyfin_public_url());
        let item = catalog
            .find(item_id)
            .or_else(|| crate::player::demo::find_demo_episode_media_item(item_id))
            .ok_or_else(|| ApiError::NotFound("Demo media artwork not found".into()))?;
        let svg = match normalized_kind {
            "logo" => render_demo_logo_svg(&item),
            "backdrop" => render_demo_backdrop_svg(&item),
            _ => render_demo_poster_svg(&item),
        };
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "image/svg+xml; charset=utf-8")
            .header(header::CACHE_CONTROL, "private, max-age=300")
            .header("cross-origin-resource-policy", "same-origin")
            .body(Body::from(svg))
            .map_err(|e| ApiError::Internal(format!("Failed to build SVG response: {e}")));
    }

    let base = state.config.jellyfin_url.as_deref().ok_or_else(|| {
        ApiError::ServiceUnavailable("Jellyfin server URL is not configured".into())
    })?;
    let width = max_width.unwrap_or(480).clamp(64, 1920);
    let auth_header = build_auth_header(&auth.session.jf_device_id, Some(&auth.jf_access_token));

    let url = match normalized_kind {
        "backdrop" => {
            format!("{base}/Items/{item_id}/Images/Backdrop/0?maxWidth={width}&quality=88")
        }
        "thumb" => format!("{base}/Items/{item_id}/Images/Thumb?maxWidth={width}&quality=88"),
        "logo" => format!("{base}/Items/{item_id}/Images/Logo?maxWidth={width}&quality=88"),
        _ => format!("{base}/Items/{item_id}/Images/Primary?maxWidth={width}&quality=88"),
    };
    let resp = fetch_upstream_image(state, &url, &auth_header, cond).await?;
    if normalized_kind == "primary" && resp.status() == StatusCode::NOT_FOUND {
        let backdrop_url =
            format!("{base}/Items/{item_id}/Images/Backdrop/0?maxWidth={width}&quality=88");
        let fallback = fetch_upstream_image(state, &backdrop_url, &auth_header, cond).await?;
        return build_image_proxy_response(fallback).await;
    }

    build_image_proxy_response(resp).await
}

pub async fn proxy_user_avatar(
    state: &AppState,
    auth: &AuthUser,
    user_id: &str,
) -> ApiResult<Response> {
    if !is_safe_media_id(user_id) {
        return Err(ApiError::BadRequest("Invalid user ID".into()));
    }

    if state.config.demo_mode && state.config.jellyfin_url.is_none() {
        return Err(ApiError::NotFound(
            "Avatar not available in demo mode".into(),
        ));
    }

    let base = state.config.jellyfin_url.as_deref().ok_or_else(|| {
        ApiError::ServiceUnavailable("Jellyfin server URL is not configured".into())
    })?;
    let auth_header = build_auth_header(&auth.session.jf_device_id, Some(&auth.jf_access_token));
    let url = format!("{base}/Users/{user_id}/Images/Primary?maxWidth=128&quality=90");
    let resp = fetch_upstream_image(state, &url, &auth_header, None).await?;
    build_image_proxy_response(resp).await
}

async fn jf_get_json<T: serde::de::DeserializeOwned>(
    state: &AppState,
    url: &str,
    auth_header: &str,
    max_bytes: usize,
) -> Result<T, String> {
    let resp = state
        .http
        .get(url)
        .header("X-Emby-Authorization", auth_header)
        .header("Authorization", auth_header)
        .send()
        .await
        .map_err(|e| {
            let safe = e.without_url();
            tracing::warn!(error = %safe, "Jellyfin JSON request failed");
            format!("Jellyfin request failed: {safe}")
        })?;

    if !resp.status().is_success() {
        return Err(format!("Jellyfin returned HTTP {}", resp.status().as_u16()));
    }

    read_json_bounded(resp, max_bytes, "Jellyfin JSON")
        .await
        .map_err(|e| e.to_string())
}

async fn jf_get_cached_json<T: serde::de::DeserializeOwned>(
    state: &AppState,
    cache: &SingleflightValueCache,
    positive_ttl: Duration,
    url: &str,
    auth_header: &str,
    max_bytes: usize,
) -> Result<T, String> {
    const NEGATIVE_ERR: &str = "Jellyfin metadata temporarily unavailable; retrying shortly.";
    let decode_cached = |value: serde_json::Value| {
        serde_json::from_value::<T>(value)
            .map_err(|e| format!("Jellyfin cached JSON decode failed: {e}"))
    };

    match cache.get_fresh() {
        CacheLookup::Hit(value) => return decode_cached(value),
        CacheLookup::NegativeHit => return Err(NEGATIVE_ERR.to_string()),
        CacheLookup::Miss => {}
    }

    let _fetch_guard = cache.lock_fetch().await;
    match cache.get_fresh() {
        CacheLookup::Hit(value) => return decode_cached(value),
        CacheLookup::NegativeHit => return Err(NEGATIVE_ERR.to_string()),
        CacheLookup::Miss => {}
    }
    let fetch_gen = cache.generation();

    match jf_get_json::<serde_json::Value>(state, url, auth_header, max_bytes).await {
        Ok(raw) => match serde_json::from_value::<T>(raw.clone()) {
            Ok(parsed) => {
                cache.set_if_generation(fetch_gen, raw, positive_ttl);
                Ok(parsed)
            }
            Err(err) => {
                cache.set_negative_if_generation(fetch_gen, JF_METADATA_NEGATIVE_TTL);
                Err(format!("Jellyfin JSON decode failed: {err}"))
            }
        },
        Err(err) => {
            if !err.contains("HTTP 401") && !err.contains("HTTP 403") {
                cache.set_negative_if_generation(fetch_gen, JF_METADATA_NEGATIVE_TTL);
            }
            Err(err)
        }
    }
}

async fn fetch_upstream_image(
    state: &AppState,
    url: &str,
    auth_header: &str,
    cond: Option<&ConditionalImageHeaders>,
) -> ApiResult<reqwest::Response> {
    let mut req = state
        .http
        .get(url)
        .header("X-Emby-Authorization", auth_header)
        .header("Authorization", auth_header);
    if let Some(c) = cond {
        if let Some(ref val) = c.if_none_match {
            req = req.header(header::IF_NONE_MATCH, val);
        }
        if let Some(ref val) = c.if_modified_since {
            req = req.header(header::IF_MODIFIED_SINCE, val);
        }
        if let Some(ref val) = c.accept {
            req = req.header(header::ACCEPT, val);
        }
    }
    req.send().await.map_err(|err| {
        tracing::warn!(error = %err.without_url(), "Failed to proxy image from Jellyfin");
        ApiError::BadGateway("Failed to load artwork from Jellyfin".into())
    })
}

async fn build_image_proxy_response(resp: reqwest::Response) -> ApiResult<Response> {
    let status = resp.status();
    if status == StatusCode::NOT_FOUND {
        return Err(ApiError::NotFound("Artwork not found".into()));
    }
    if status == StatusCode::NOT_MODIFIED {
        let mut builder = Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=300"),
            )
            .header(
                "cross-origin-resource-policy",
                HeaderValue::from_static("same-origin"),
            )
            .header(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
        if let Some(val) = resp.headers().get(header::ETAG) {
            builder = builder.header(header::ETAG, val);
        }
        if let Some(val) = resp.headers().get(header::LAST_MODIFIED) {
            builder = builder.header(header::LAST_MODIFIED, val);
        }
        return builder
            .body(Body::empty())
            .map_err(|e| ApiError::Internal(format!("Failed to build 304 image response: {e}")));
    }
    if !status.is_success() {
        return Err(ApiError::BadGateway(format!(
            "Jellyfin artwork request failed (HTTP {})",
            status.as_u16()
        )));
    }

    let content_length = resp.content_length();
    if content_length.is_some_and(|len| len > MAX_IMAGE_BYTES as u64) {
        return Err(ApiError::PayloadTooLarge("Upstream image too large".into()));
    }

    let safe_mime = {
        let essence = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|ct| ct.split(';').next().unwrap_or("").trim())
            .unwrap_or("");
        if essence.eq_ignore_ascii_case("image/jpeg") || essence.eq_ignore_ascii_case("image/jpg") {
            "image/jpeg"
        } else if essence.eq_ignore_ascii_case("image/png") {
            "image/png"
        } else if essence.eq_ignore_ascii_case("image/webp") {
            "image/webp"
        } else if essence.eq_ignore_ascii_case("image/gif") {
            "image/gif"
        } else if essence.eq_ignore_ascii_case("image/avif") {
            "image/avif"
        } else {
            return Err(ApiError::BadGateway(
                "Unsupported upstream image type".into(),
            ));
        }
    };

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, HeaderValue::from_static(safe_mime))
        .header(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, max-age=300"),
        )
        .header(
            "cross-origin-resource-policy",
            HeaderValue::from_static("same-origin"),
        );
    if let Some(val) = resp.headers().get(header::ETAG) {
        builder = builder.header(header::ETAG, val);
    }
    if let Some(val) = resp.headers().get(header::LAST_MODIFIED) {
        builder = builder.header(header::LAST_MODIFIED, val);
    }
    if let Some(len) = content_length {
        builder = builder.header(header::CONTENT_LENGTH, len);
    }

    let mut seen: usize = 0;
    let capped = resp.bytes_stream().map(move |chunk| match chunk {
        Ok(bytes) => {
            seen = seen.saturating_add(bytes.len());
            if seen > MAX_IMAGE_BYTES {
                Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "Upstream image exceeded maximum allowed size",
                ))
            } else {
                Ok(bytes)
            }
        }
        Err(err) => {
            tracing::warn!(error = %err.without_url(), "Failed streaming upstream image body");
            Err(std::io::Error::other(
                "Failed to stream artwork from Jellyfin",
            ))
        }
    });

    builder
        .body(Body::from_stream(capped))
        .map_err(|e| ApiError::Internal(format!("Failed to build image stream response: {e}")))
}

/// Same-origin artwork for a Home card. An episode with no still of its own borrows the series'
/// landscape thumb, then its backdrop, then its poster (as the player does), so wide Continue
/// watching and Up next cards show series art instead of an empty frame. Without `ImageTags`
/// the image proxy's own Primary -> Backdrop fallback applies.
fn home_item_image_url(item: &JfBaseItem, kind: MediaKind) -> Option<String> {
    if !is_safe_media_id(&item.id) {
        return None;
    }
    let own = || Some(format!("/api/hub/media/image/{}", item.id));
    let Some(tags) = item.image_tags.as_ref() else {
        return own();
    };
    if kind != MediaKind::Episode || tags.contains_key("Primary") {
        return own();
    }
    if tags.contains_key("Thumb") {
        return Some(mchub_models::player_paths::image(&item.id, "thumb"));
    }
    fn safe_id(id: &Option<String>) -> Option<&str> {
        id.as_deref().filter(|id| is_safe_media_id(id))
    }
    if let Some(parent) = safe_id(&item.parent_thumb_item_id) {
        return Some(mchub_models::player_paths::image(parent, "thumb"));
    }
    if let Some(parent) = safe_id(&item.parent_backdrop_item_id) {
        return Some(mchub_models::player_paths::image(parent, "backdrop"));
    }
    match safe_id(&item.series_id) {
        Some(series) if item.series_primary_image_tag.is_some() => {
            Some(format!("/api/hub/media/image/{series}"))
        }
        _ => own(),
    }
}

fn map_jf_item(
    item: JfBaseItem,
    jellyfin_public_url: Option<&str>,
    kind_override: Option<MediaKind>,
) -> MediaItem {
    let kind = kind_override.unwrap_or(match item.item_type.as_deref() {
        Some("Movie") => MediaKind::Movie,
        Some("Series") => MediaKind::Series,
        Some("Episode") => MediaKind::Episode,
        Some("TvChannel") | Some("LiveTvChannel") => MediaKind::LiveTv,
        _ => MediaKind::General,
    });
    let image_url = home_item_image_url(&item, kind);

    let subtitle = match kind {
        MediaKind::Episode => {
            let ep_code = match (item.parent_index_number, item.index_number) {
                (Some(s), Some(e)) => Some(format!("S{s:02}E{e:02}")),
                (None, Some(e)) => Some(format!("Ep {e}")),
                _ => None,
            };
            match (item.series_name.as_deref(), ep_code) {
                (Some(series), Some(code)) => Some(format!("{series} · {code}")),
                (Some(series), None) => Some(series.to_string()),
                (None, Some(code)) => Some(code),
                (None, None) => None,
            }
        }
        MediaKind::LiveTv => item
            .current_program
            .as_ref()
            .and_then(|p| p.name.clone())
            .or_else(|| item.channel_number.as_ref().map(|c| format!("Ch {c}"))),
        _ => item.production_year.map(|y| y.to_string()),
    };

    let runtime_minutes = item
        .run_time_ticks
        .map(|ticks| (ticks / 600_000_000) as u32)
        .filter(|&m| m > 0);

    let played_percentage = item
        .user_data
        .as_ref()
        .and_then(|u| u.played_percentage)
        .map(|p| p.clamp(0.0, 100.0));

    let (current_program, current_program_start, current_program_end, current_program_progress) =
        match item.current_program {
            Some(p) => {
                let prog = compute_program_progress(p.start_date.as_deref(), p.end_date.as_deref());
                (p.name, p.start_date, p.end_date, prog)
            }
            None => (None, None, None, None),
        };

    let jellyfin_url = jellyfin_public_url
        .filter(|_| is_safe_media_id(&item.id))
        .map(|base| format!("{base}/web/index.html#!/details?id={}", item.id));

    MediaItem {
        id: item.id,
        title: item.name,
        subtitle,
        kind,
        year: item.production_year,
        series_name: item.series_name,
        season_number: item.parent_index_number,
        episode_number: item.index_number,
        channel_number: item.channel_number,
        current_program,
        current_program_start,
        current_program_end,
        current_program_progress,
        next_program: None,
        next_program_start: None,
        runtime_minutes,
        played_percentage,
        community_rating: item.community_rating,
        overview: item.overview,
        image_url,
        jellyfin_url,
    }
}

fn compute_program_progress(start_iso: Option<&str>, end_iso: Option<&str>) -> Option<f32> {
    let start = DateTime::parse_from_rfc3339(start_iso?.trim()).ok()?;
    let end = DateTime::parse_from_rfc3339(end_iso?.trim()).ok()?;
    let total_ms = (end - start).num_milliseconds();
    if total_ms <= 0 {
        return None;
    }
    let elapsed_ms = (Utc::now() - start.with_timezone(&Utc)).num_milliseconds();
    let pct = (elapsed_ms as f64 / total_ms as f64) * 100.0;
    Some((pct as f32).clamp(0.0, 100.0))
}

pub(crate) struct DemoCatalog {
    pub(crate) continue_watching: Vec<MediaItem>,
    pub(crate) up_next: Vec<MediaItem>,
    pub(crate) recent_movies: Vec<MediaItem>,
    pub(crate) recent_shows: Vec<MediaItem>,
    pub(crate) live_channels: Vec<MediaItem>,
}

impl DemoCatalog {
    pub(crate) fn find(&self, item_id: &str) -> Option<MediaItem> {
        self.continue_watching
            .iter()
            .chain(self.up_next.iter())
            .chain(self.recent_movies.iter())
            .chain(self.recent_shows.iter())
            .chain(self.live_channels.iter())
            .find(|item| item.id == item_id)
            .cloned()
    }
}

pub(crate) fn demo_catalog(public_jf: Option<&str>) -> DemoCatalog {
    let jf_link =
        |id: &str| public_jf.map(|base| format!("{base}/web/index.html#!/details?id={id}"));

    let continue_watching = vec![
        MediaItem {
            id: "demo-ep-severance-s2e4".to_string(),
            title: "Woe's Hollow".to_string(),
            subtitle: Some("Severance · S02E04".to_string()),
            kind: MediaKind::Episode,
            year: Some(2025),
            series_name: Some("Severance".to_string()),
            season_number: Some(2),
            episode_number: Some(4),
            channel_number: None,
            current_program: None,
            current_program_start: None,
            current_program_end: None,
            current_program_progress: None,
            next_program: None,
            next_program_start: None,
            runtime_minutes: Some(54),
            played_percentage: Some(68.0),
            community_rating: Some(9.2),
            overview: Some(
                "The Macrodata Refinement team embarks on an outdoor team-building retreat that exposes deeper fractures inside Lumon."
                    .to_string(),
            ),
            image_url: Some("/api/hub/media/image/demo-ep-severance-s2e4".to_string()),
            jellyfin_url: jf_link("demo-ep-severance-s2e4"),
        },
        MediaItem {
            id: "demo-ep-silo-s2e6".to_string(),
            title: "Barricades".to_string(),
            subtitle: Some("Silo · S02E06".to_string()),
            kind: MediaKind::Episode,
            year: Some(2024),
            series_name: Some("Silo".to_string()),
            season_number: Some(2),
            episode_number: Some(6),
            channel_number: None,
            current_program: None,
            current_program_start: None,
            current_program_end: None,
            current_program_progress: None,
            next_program: None,
            next_program_start: None,
            runtime_minutes: Some(49),
            played_percentage: Some(41.0),
            community_rating: Some(8.4),
            overview: Some(
                "Tensions escalate between Mechanical and Judicial while Juliette navigates an unfamiliar neighboring silo."
                    .to_string(),
            ),
            image_url: Some("/api/hub/media/image/demo-ep-silo-s2e6".to_string()),
            jellyfin_url: jf_link("demo-ep-silo-s2e6"),
        },
        MediaItem {
            id: "demo-ep-shogun-s1e8".to_string(),
            title: "The Abyss of Life".to_string(),
            subtitle: Some("Shogun · S01E08".to_string()),
            kind: MediaKind::Episode,
            year: Some(2024),
            series_name: Some("Shogun".to_string()),
            season_number: Some(1),
            episode_number: Some(8),
            channel_number: None,
            current_program: None,
            current_program_start: None,
            current_program_end: None,
            current_program_progress: None,
            next_program: None,
            next_program_start: None,
            runtime_minutes: Some(61),
            played_percentage: Some(82.0),
            community_rating: Some(9.0),
            overview: Some(
                "Toranaga withdraws to Edo as political alliances shift across Osaka and Anjin faces a test of loyalty."
                    .to_string(),
            ),
            image_url: Some("/api/hub/media/image/demo-ep-shogun-s1e8".to_string()),
            jellyfin_url: jf_link("demo-ep-shogun-s1e8"),
        },
    ];

    // The episode before each of these is watched in the demo player and library fixtures.
    let up_next = vec![
        MediaItem {
            id: "demo-ep-slowhorses-s4e2".to_string(),
            title: "A Stranger Comes to Town".to_string(),
            subtitle: Some("Slow Horses · S04E02".to_string()),
            kind: MediaKind::Episode,
            year: Some(2024),
            series_name: Some("Slow Horses".to_string()),
            season_number: Some(4),
            episode_number: Some(2),
            channel_number: None,
            current_program: None,
            current_program_start: None,
            current_program_end: None,
            current_program_progress: None,
            next_program: None,
            next_program_start: None,
            runtime_minutes: Some(44),
            played_percentage: None,
            community_rating: Some(8.5),
            overview: Some(
                "River chases a quiet lead abroad while Lamb delivers uncomfortable truths to Diana Taverner."
                    .to_string(),
            ),
            image_url: Some("/api/hub/media/image/demo-ep-slowhorses-s4e2".to_string()),
            jellyfin_url: jf_link("demo-ep-slowhorses-s4e2"),
        },
        MediaItem {
            id: "demo-ep-fallout-s1e2".to_string(),
            title: "The Target".to_string(),
            subtitle: Some("Fallout · S01E02".to_string()),
            kind: MediaKind::Episode,
            year: Some(2024),
            series_name: Some("Fallout".to_string()),
            season_number: Some(1),
            episode_number: Some(2),
            channel_number: None,
            current_program: None,
            current_program_start: None,
            current_program_end: None,
            current_program_progress: None,
            next_program: None,
            next_program_start: None,
            runtime_minutes: Some(65),
            played_percentage: None,
            community_rating: Some(8.5),
            overview: Some(
                "A lone researcher flees into the wasteland, intersecting the paths of Lucy, Maximus, and the Ghoul."
                    .to_string(),
            ),
            image_url: Some("/api/hub/media/image/demo-ep-fallout-s1e2".to_string()),
            jellyfin_url: jf_link("demo-ep-fallout-s1e2"),
        },
    ];

    let recent_movies = vec![
        MediaItem {
            id: "demo-movie-dune2".to_string(),
            title: "Dune: Part Two".to_string(),
            subtitle: Some("2024 · 2h 46m".to_string()),
            kind: MediaKind::Movie,
            year: Some(2024),
            series_name: None,
            season_number: None,
            episode_number: None,
            channel_number: None,
            current_program: None,
            current_program_start: None,
            current_program_end: None,
            current_program_progress: None,
            next_program: None,
            next_program_start: None,
            runtime_minutes: Some(166),
            played_percentage: None,
            community_rating: Some(8.6),
            overview: Some(
                "Paul Atreides unites with Chani and the Fremen while seeking revenge against the conspirators who destroyed his family."
                    .to_string(),
            ),
            image_url: Some("/api/hub/media/image/demo-movie-dune2".to_string()),
            jellyfin_url: jf_link("demo-movie-dune2"),
        },
        MediaItem {
            id: "demo-movie-arrival".to_string(),
            title: "Arrival".to_string(),
            subtitle: Some("2016 · 1h 56m".to_string()),
            kind: MediaKind::Movie,
            year: Some(2016),
            series_name: None,
            season_number: None,
            episode_number: None,
            channel_number: None,
            current_program: None,
            current_program_start: None,
            current_program_end: None,
            current_program_progress: None,
            next_program: None,
            next_program_start: None,
            runtime_minutes: Some(116),
            played_percentage: None,
            community_rating: Some(7.9),
            overview: Some(
                "A linguist works with the military to communicate with extraterrestrial lifeforms after twelve mysterious spacecraft appear around the world."
                    .to_string(),
            ),
            image_url: Some("/api/hub/media/image/demo-movie-arrival".to_string()),
            jellyfin_url: jf_link("demo-movie-arrival"),
        },
        MediaItem {
            id: "demo-movie-wildrobot".to_string(),
            title: "The Wild Robot".to_string(),
            subtitle: Some("2024 · 1h 42m".to_string()),
            kind: MediaKind::Movie,
            year: Some(2024),
            series_name: None,
            season_number: None,
            episode_number: None,
            channel_number: None,
            current_program: None,
            current_program_start: None,
            current_program_end: None,
            current_program_progress: None,
            next_program: None,
            next_program_start: None,
            runtime_minutes: Some(102),
            played_percentage: None,
            community_rating: Some(8.4),
            overview: Some(
                "Shipwrecked on an uninhabited island, an intelligent robot adapts to the harsh surroundings and raises an orphaned gosling."
                    .to_string(),
            ),
            image_url: Some("/api/hub/media/image/demo-movie-wildrobot".to_string()),
            jellyfin_url: jf_link("demo-movie-wildrobot"),
        },
        MediaItem {
            id: "demo-movie-interstellar".to_string(),
            title: "Interstellar".to_string(),
            subtitle: Some("2014 · 2h 49m".to_string()),
            kind: MediaKind::Movie,
            year: Some(2014),
            series_name: None,
            season_number: None,
            episode_number: None,
            channel_number: None,
            current_program: None,
            current_program_start: None,
            current_program_end: None,
            current_program_progress: None,
            next_program: None,
            next_program_start: None,
            runtime_minutes: Some(169),
            played_percentage: None,
            community_rating: Some(8.7),
            overview: Some(
                "A team of explorers travels through a wormhole in space in an attempt to ensure humanity's survival."
                    .to_string(),
            ),
            image_url: Some("/api/hub/media/image/demo-movie-interstellar".to_string()),
            jellyfin_url: jf_link("demo-movie-interstellar"),
        },
        MediaItem {
            id: "demo-movie-conclave".to_string(),
            title: "Conclave".to_string(),
            subtitle: Some("2024 · 2h".to_string()),
            kind: MediaKind::Movie,
            year: Some(2024),
            series_name: None,
            season_number: None,
            episode_number: None,
            channel_number: None,
            current_program: None,
            current_program_start: None,
            current_program_end: None,
            current_program_progress: None,
            next_program: None,
            next_program_start: None,
            runtime_minutes: Some(120),
            played_percentage: None,
            community_rating: Some(7.7),
            overview: Some(
                "Cardinal Lawrence is tasked with running one of the world's most secretive and ancient events following the unexpected death of the Pope."
                    .to_string(),
            ),
            image_url: Some("/api/hub/media/image/demo-movie-conclave".to_string()),
            jellyfin_url: jf_link("demo-movie-conclave"),
        },
        MediaItem {
            id: "demo-movie-blade2049".to_string(),
            title: "Blade Runner 2049".to_string(),
            subtitle: Some("2017 · 2h 44m".to_string()),
            kind: MediaKind::Movie,
            year: Some(2017),
            series_name: None,
            season_number: None,
            episode_number: None,
            channel_number: None,
            current_program: None,
            current_program_start: None,
            current_program_end: None,
            current_program_progress: None,
            next_program: None,
            next_program_start: None,
            runtime_minutes: Some(164),
            played_percentage: None,
            community_rating: Some(8.0),
            overview: Some(
                "Young Blade Runner K's discovery of a long-buried secret leads him to track down former Blade Runner Rick Deckard."
                    .to_string(),
            ),
            image_url: Some("/api/hub/media/image/demo-movie-blade2049".to_string()),
            jellyfin_url: jf_link("demo-movie-blade2049"),
        },
    ];

    let recent_shows = vec![
        MediaItem {
            id: "demo-show-severance".to_string(),
            title: "Severance".to_string(),
            subtitle: Some("2022 · 2 Seasons".to_string()),
            kind: MediaKind::Series,
            year: Some(2022),
            series_name: Some("Severance".to_string()),
            season_number: Some(2),
            episode_number: None,
            channel_number: None,
            current_program: None,
            current_program_start: None,
            current_program_end: None,
            current_program_progress: None,
            next_program: None,
            next_program_start: None,
            runtime_minutes: Some(50),
            played_percentage: None,
            community_rating: Some(8.7),
            overview: Some(
                "Mark leads a team of office workers whose memories have been surgically divided between their work and personal lives."
                    .to_string(),
            ),
            image_url: Some("/api/hub/media/image/demo-show-severance".to_string()),
            jellyfin_url: jf_link("demo-show-severance"),
        },
        MediaItem {
            id: "demo-show-silo".to_string(),
            title: "Silo".to_string(),
            subtitle: Some("2023 · 2 Seasons".to_string()),
            kind: MediaKind::Series,
            year: Some(2023),
            series_name: Some("Silo".to_string()),
            season_number: Some(2),
            episode_number: None,
            channel_number: None,
            current_program: None,
            current_program_start: None,
            current_program_end: None,
            current_program_progress: None,
            next_program: None,
            next_program_start: None,
            runtime_minutes: Some(48),
            played_percentage: None,
            community_rating: Some(8.1),
            overview: Some(
                "In a ruined and toxic future, thousands live in a giant silo deep underground with strict rules they believe protect them."
                    .to_string(),
            ),
            image_url: Some("/api/hub/media/image/demo-show-silo".to_string()),
            jellyfin_url: jf_link("demo-show-silo"),
        },
        MediaItem {
            id: "demo-show-andor".to_string(),
            title: "Andor".to_string(),
            subtitle: Some("2022 · 2 Seasons".to_string()),
            kind: MediaKind::Series,
            year: Some(2022),
            series_name: Some("Andor".to_string()),
            season_number: Some(2),
            episode_number: None,
            channel_number: None,
            current_program: None,
            current_program_start: None,
            current_program_end: None,
            current_program_progress: None,
            next_program: None,
            next_program_start: None,
            runtime_minutes: Some(46),
            played_percentage: None,
            community_rating: Some(8.5),
            overview: Some(
                "In an era filled with danger, deception, and intrigue, Cassian Andor embarks on a path that is destined to turn him into a rebel hero."
                    .to_string(),
            ),
            image_url: Some("/api/hub/media/image/demo-show-andor".to_string()),
            jellyfin_url: jf_link("demo-show-andor"),
        },
        MediaItem {
            id: "demo-show-shogun".to_string(),
            title: "Shogun".to_string(),
            subtitle: Some("2024 · 1 Season".to_string()),
            kind: MediaKind::Series,
            year: Some(2024),
            series_name: Some("Shogun".to_string()),
            season_number: Some(1),
            episode_number: None,
            channel_number: None,
            current_program: None,
            current_program_start: None,
            current_program_end: None,
            current_program_progress: None,
            next_program: None,
            next_program_start: None,
            runtime_minutes: Some(58),
            played_percentage: None,
            community_rating: Some(8.7),
            overview: Some(
                "Set in Japan in the year 1600, Lord Yoshii Toranaga fights for his life as his enemies on the Council of Regents unite against him."
                    .to_string(),
            ),
            image_url: Some("/api/hub/media/image/demo-show-shogun".to_string()),
            jellyfin_url: jf_link("demo-show-shogun"),
        },
        MediaItem {
            id: "demo-show-slowhorses".to_string(),
            title: "Slow Horses".to_string(),
            subtitle: Some("2022 · 4 Seasons".to_string()),
            kind: MediaKind::Series,
            year: Some(2022),
            series_name: Some("Slow Horses".to_string()),
            season_number: Some(4),
            episode_number: None,
            channel_number: None,
            current_program: None,
            current_program_start: None,
            current_program_end: None,
            current_program_progress: None,
            next_program: None,
            next_program_start: None,
            runtime_minutes: Some(45),
            played_percentage: None,
            community_rating: Some(8.3),
            overview: Some(
                "A dysfunctional team of British intelligence agents serves in a dumping ground department of MI5 led by the brilliant but irascible Jackson Lamb."
                    .to_string(),
            ),
            image_url: Some("/api/hub/media/image/demo-show-slowhorses".to_string()),
            jellyfin_url: jf_link("demo-show-slowhorses"),
        },
        MediaItem {
            id: "demo-show-fallout".to_string(),
            title: "Fallout".to_string(),
            subtitle: Some("2024 · 1 Season".to_string()),
            kind: MediaKind::Series,
            year: Some(2024),
            series_name: Some("Fallout".to_string()),
            season_number: Some(1),
            episode_number: None,
            channel_number: None,
            current_program: None,
            current_program_start: None,
            current_program_end: None,
            current_program_progress: None,
            next_program: None,
            next_program_start: None,
            runtime_minutes: Some(55),
            played_percentage: None,
            community_rating: Some(8.4),
            overview: Some(
                "In a future post-apocalyptic Los Angeles, citizens must live in underground bunkers to protect themselves from radiation, mutants, and bandits."
                    .to_string(),
            ),
            image_url: Some("/api/hub/media/image/demo-show-fallout".to_string()),
            jellyfin_url: jf_link("demo-show-fallout"),
        },
    ];

    let now = Utc::now();
    let rel_iso = |mins: i64| -> String {
        (now + ChronoDuration::minutes(mins)).to_rfc3339_opts(SecondsFormat::Secs, true)
    };

    let live_channels = vec![
        MediaItem {
            id: "demo-live-espn".to_string(),
            title: "ESPN HD".to_string(),
            subtitle: Some("SportsCenter Live · 60fps".to_string()),
            kind: MediaKind::LiveTv,
            year: None,
            series_name: None,
            season_number: None,
            episode_number: None,
            channel_number: Some("206".to_string()),
            current_program: Some("NBA Wednesday Doubleheader".to_string()),
            current_program_start: Some(rel_iso(-72)),
            current_program_end: Some(rel_iso(48)),
            current_program_progress: Some(60.0),
            next_program: Some("SportsCenter with Scott Van Pelt".to_string()),
            next_program_start: Some(rel_iso(48)),
            runtime_minutes: None,
            played_percentage: None,
            community_rating: None,
            overview: Some("Live national sports broadcast in 1080p60.".to_string()),
            image_url: Some("/api/hub/media/image/demo-live-espn".to_string()),
            jellyfin_url: jf_link("demo-live-espn"),
        },
        MediaItem {
            id: "demo-live-cbs".to_string(),
            title: "CBS Local HD".to_string(),
            subtitle: Some("Evening News & Primetime".to_string()),
            kind: MediaKind::LiveTv,
            year: None,
            series_name: None,
            season_number: None,
            episode_number: None,
            channel_number: Some("4.1".to_string()),
            current_program: Some("CBS Evening News".to_string()),
            current_program_start: Some(rel_iso(-18)),
            current_program_end: Some(rel_iso(12)),
            current_program_progress: Some(60.0),
            next_program: Some("60 Minutes Special".to_string()),
            next_program_start: Some(rel_iso(12)),
            runtime_minutes: None,
            played_percentage: None,
            community_rating: None,
            overview: Some("Local OTA HD affiliate feed.".to_string()),
            image_url: Some("/api/hub/media/image/demo-live-cbs".to_string()),
            jellyfin_url: jf_link("demo-live-cbs"),
        },
        MediaItem {
            id: "demo-live-nbcsn".to_string(),
            title: "NBC Sports".to_string(),
            subtitle: Some("Premier League Matchday".to_string()),
            kind: MediaKind::LiveTv,
            year: None,
            series_name: None,
            season_number: None,
            episode_number: None,
            channel_number: Some("220".to_string()),
            current_program: Some("Premier League Live Studio".to_string()),
            current_program_start: Some(rel_iso(-25)),
            current_program_end: Some(rel_iso(35)),
            current_program_progress: Some(41.7),
            next_program: Some("Matchweek Highlights".to_string()),
            next_program_start: Some(rel_iso(35)),
            runtime_minutes: None,
            played_percentage: None,
            community_rating: None,
            overview: Some("Live football coverage and match analysis.".to_string()),
            image_url: Some("/api/hub/media/image/demo-live-nbcsn".to_string()),
            jellyfin_url: jf_link("demo-live-nbcsn"),
        },
        MediaItem {
            id: "demo-live-bbc".to_string(),
            title: "BBC World News".to_string(),
            subtitle: Some("24/7 International Desk".to_string()),
            kind: MediaKind::LiveTv,
            year: None,
            series_name: None,
            season_number: None,
            episode_number: None,
            channel_number: Some("312".to_string()),
            current_program: Some("Global News Briefing".to_string()),
            current_program_start: Some(rel_iso(-10)),
            current_program_end: Some(rel_iso(20)),
            current_program_progress: Some(33.3),
            next_program: Some("World Business Report".to_string()),
            next_program_start: Some(rel_iso(20)),
            runtime_minutes: None,
            played_percentage: None,
            community_rating: None,
            overview: Some("Continuous international news and analysis.".to_string()),
            image_url: Some("/api/hub/media/image/demo-live-bbc".to_string()),
            jellyfin_url: jf_link("demo-live-bbc"),
        },
    ];

    DemoCatalog {
        continue_watching,
        up_next,
        recent_movies,
        recent_shows,
        live_channels,
    }
}

fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

/// Muted flat palette for demo artwork: (accent, deep tone, mid tone).
const DEMO_PALETTES: [(&str, &str, &str); 7] = [
    ("#818cf8", "#161936", "#25295c"), // indigo
    ("#2dd4bf", "#0d2427", "#143c40"), // teal
    ("#fbbf24", "#241d0e", "#3d3013"), // amber
    ("#fb7185", "#26121a", "#3f1c28"), // rose
    ("#38bdf8", "#0c1f2e", "#12344c"), // sky
    ("#c084fc", "#1e1433", "#332253"), // violet
    ("#34d399", "#0d241d", "#134232"), // emerald
];

const DEMO_SVG_BASE: &str = "#0a0d14";
const DEMO_SVG_FONT: &str = "Inter, system-ui, -apple-system, Segoe UI, sans-serif";

/// Stable FNV-1a hash so every demo item keeps the same palette and motif.
fn demo_art_seed(id: &str) -> u64 {
    id.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |acc, b| {
        (acc ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Deterministic collision-free (palette, motif) pairing for demo catalog shelves,
/// falling back to stable FNV-1a hashes for any other ID.
fn demo_art_pair(id: &str) -> (usize, u64) {
    match id {
        "demo-ep-severance-s2e4" => (0, 0),
        "demo-ep-silo-s2e6" => (1, 3),
        "demo-ep-shogun-s1e8" => (2, 4),
        "demo-ep-slowhorses-s4e2" => (4, 5),
        "demo-ep-fallout-s1e2" => (6, 2),
        "demo-movie-dune2" => (2, 0),
        "demo-movie-arrival" => (4, 2),
        "demo-movie-wildrobot" => (6, 3),
        "demo-movie-interstellar" => (0, 5),
        "demo-movie-conclave" => (3, 1),
        "demo-movie-blade2049" => (5, 4),
        "demo-show-severance" => (0, 1),
        "demo-show-silo" => (1, 5),
        "demo-show-andor" => (3, 4),
        "demo-show-shogun" => (2, 3),
        "demo-show-slowhorses" => (4, 2),
        "demo-show-fallout" => (6, 0),
        "demo-live-espn" => (3, 4),
        "demo-live-cbs" => (4, 2),
        "demo-live-nbcsn" => (6, 5),
        "demo-live-bbc" => (0, 1),
        _ => {
            let seed = demo_art_seed(id);
            let p = usize::try_from(seed % DEMO_PALETTES.len() as u64).unwrap_or(0);
            (p, (seed >> 8) % 6)
        }
    }
}

fn demo_monogram(title: &str) -> String {
    let words: Vec<&str> = title
        .split_whitespace()
        .filter(|w| !matches!(w.to_ascii_lowercase().as_str(), "the" | "a" | "an" | "of"))
        .collect();
    let mut out = String::new();
    for w in words.iter().take(2) {
        if let Some(ch) = w.chars().find(|c| c.is_alphanumeric()) {
            for uc in ch.to_uppercase() {
                out.push(uc);
            }
        }
    }
    if out.is_empty() {
        for ch in title.chars().filter(|c| c.is_alphanumeric()).take(2) {
            for uc in ch.to_uppercase() {
                out.push(uc);
            }
        }
    }
    if out.is_empty() {
        "MH".to_string()
    } else {
        out
    }
}

/// Flat geometric motif drawn inside a 300×300 local box (6 distinct motifs).
fn demo_motif_svg(variant: u64, accent: &str, deep: &str, mid: &str) -> String {
    let base = DEMO_SVG_BASE;
    match variant % 6 {
        // 0. Horizon: banded setting sun over layered ground planes.
        0 => format!(
            r##"<rect width="300" height="300" fill="{base}"/>
    <circle cx="176" cy="156" r="84" fill="{accent}" fill-opacity="0.9"/>
    <rect x="80" y="170" width="200" height="3" fill="{base}"/>
    <rect x="80" y="184" width="200" height="4" fill="{base}"/>
    <rect x="80" y="199" width="200" height="5" fill="{base}"/>
    <rect x="80" y="215" width="200" height="7" fill="{base}"/>
    <rect y="232" width="300" height="68" fill="{deep}"/>
    <rect y="232" width="300" height="1" fill="{accent}" fill-opacity="0.55"/>
    <rect y="258" width="300" height="42" fill="{mid}" fill-opacity="0.7"/>"##
        ),
        // 1. Monolith: architectural slabs on a reflective floor line.
        1 => format!(
            r##"<rect width="300" height="300" fill="{base}"/>
    <rect x="14" y="104" width="42" height="136" fill="{mid}"/>
    <rect x="64" y="58" width="30" height="182" fill="{deep}"/>
    <rect x="102" y="132" width="34" height="108" fill="{mid}" fill-opacity="0.7"/>
    <rect x="146" y="22" width="38" height="218" fill="{accent}" fill-opacity="0.88"/>
    <rect x="194" y="92" width="56" height="148" fill="{deep}"/>
    <rect x="258" y="150" width="28" height="90" fill="{mid}"/>
    <rect y="240" width="300" height="1" fill="{accent}" fill-opacity="0.6"/>
    <rect x="146" y="246" width="38" height="44" fill="{accent}" fill-opacity="0.16"/>
    <rect y="252" width="300" height="48" fill="{deep}" fill-opacity="0.45"/>"##
        ),
        // 2. Aperture: concentric lens rings with a crosshair register.
        2 => format!(
            r##"<rect width="300" height="300" fill="{base}"/>
    <rect y="149.5" width="300" height="1" fill="{accent}" fill-opacity="0.18"/>
    <rect x="149.5" width="1" height="300" fill="{accent}" fill-opacity="0.18"/>
    <circle cx="150" cy="150" r="136" fill="none" stroke="{accent}" stroke-opacity="0.16" stroke-width="1"/>
    <circle cx="150" cy="150" r="106" fill="{deep}" stroke="{accent}" stroke-opacity="0.3" stroke-width="1.5"/>
    <circle cx="150" cy="150" r="74" fill="{mid}" stroke="{accent}" stroke-opacity="0.5" stroke-width="2"/>
    <circle cx="150" cy="150" r="42" fill="{deep}"/>
    <circle cx="150" cy="150" r="18" fill="{accent}" fill-opacity="0.92"/>"##
        ),
        // 3. Archway: nested flat architectural portals.
        3 => format!(
            r##"<rect width="300" height="300" fill="{base}"/>
    <path d="M 30 300 V 140 A 120 120 0 0 1 270 140 V 300 Z" fill="{deep}"/>
    <path d="M 66 300 V 146 A 84 84 0 0 1 234 146 V 300 Z" fill="{mid}"/>
    <path d="M 104 300 V 156 A 46 46 0 0 1 196 156 V 300 Z" fill="{base}"/>
    <circle cx="150" cy="154" r="24" fill="{accent}" fill-opacity="0.9"/>
    <rect x="30" y="256" width="240" height="1" fill="{accent}" fill-opacity="0.45"/>"##
        ),
        // 4. Diagonal Slats: kinetic architectural louvers.
        4 => format!(
            r##"<rect width="300" height="300" fill="{base}"/>
    <polygon points="0,240 160,0 208,0 48,240" fill="{deep}"/>
    <polygon points="56,300 228,42 268,42 96,300" fill="{mid}"/>
    <polygon points="132,300 282,76 300,76 300,118 178,300" fill="{accent}" fill-opacity="0.88"/>
    <polygon points="212,300 300,168 300,214 242,300" fill="{deep}"/>
    <rect x="24" y="264" width="112" height="2" fill="{accent}" fill-opacity="0.45"/>"##
        ),
        // 5. Concentric Grid: precision orbital square lattice.
        _ => format!(
            r##"<rect width="300" height="300" fill="{base}"/>
    <rect x="24" y="24" width="252" height="252" fill="{deep}" stroke="{accent}" stroke-opacity="0.22" stroke-width="1"/>
    <rect x="60" y="60" width="180" height="180" fill="{mid}" stroke="{accent}" stroke-opacity="0.38" stroke-width="1.5"/>
    <rect x="96" y="96" width="108" height="108" fill="{base}" stroke="{accent}" stroke-opacity="0.55" stroke-width="1.5"/>
    <rect x="126" y="126" width="48" height="48" fill="{accent}" fill-opacity="0.9"/>
    <rect x="24" y="149.5" width="72" height="1" fill="{accent}" fill-opacity="0.35"/>
    <rect x="204" y="149.5" width="72" height="1" fill="{accent}" fill-opacity="0.35"/>"##
        ),
    }
}

/// Renders strictly flat (zero gradients, zero filters) AetherFlow editorial demo
/// artwork: a full-bleed per-item geometric motif, clean typographic monogram + year,
/// and a single crisp corner badge without wireframe bars or duplicated episode text.
fn render_demo_poster_svg(item: &MediaItem) -> String {
    let (palette_idx, motif_variant) = demo_art_pair(&item.id);
    let (accent, deep, mid) = DEMO_PALETTES[palette_idx];
    let motif = demo_motif_svg(motif_variant, accent, deep, mid);
    let base = DEMO_SVG_BASE;
    let font = DEMO_SVG_FONT;
    let accessible_title = xml_escape(&item.title);

    let monogram_src = item.series_name.as_deref().unwrap_or(&item.title);
    let monogram = xml_escape(&demo_monogram(monogram_src));

    // Placeholder art stays pure artwork: no baked-in "4K"/"HDR"/"SERIES" chips,
    // year stamps, or inset frames that would read as UI and collide with the
    // real overlay badges (favorite, watched, rating, progress, play).
    let is_wide = matches!(item.kind, MediaKind::Episode | MediaKind::LiveTv);
    if is_wide {
        let (w, h) = (640, 360);
        format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {w} {h}" width="{w}" height="{h}">
  <title>{accessible_title}</title>
  <rect width="{w}" height="{h}" fill="{base}"/>
  <rect x="0" y="0" width="224" height="{h}" fill="{deep}" fill-opacity="0.5"/>
  <rect x="224" y="24" width="1" height="312" fill="{accent}" fill-opacity="0.2"/>
  <text x="36" y="196" fill="{accent}" fill-opacity="0.92" font-family="{font}" font-size="68" font-weight="600" letter-spacing="-0.03em">{monogram}</text>
  <rect x="36" y="220" width="44" height="2" fill="{accent}" fill-opacity="0.55"/>
  <g transform="translate(274 20) scale(1.0667)">
    {motif}
  </g>
</svg>"##
        )
    } else {
        let (w, h) = (360, 540);
        format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {w} {h}" width="{w}" height="{h}">
  <title>{accessible_title}</title>
  <rect width="{w}" height="{h}" fill="{base}"/>
  <rect x="0" y="376" width="{w}" height="164" fill="{deep}" fill-opacity="0.55"/>
  <rect x="24" y="376" width="312" height="1" fill="{accent}" fill-opacity="0.24"/>
  <g transform="translate(24 38) scale(1.04)">
    {motif}
  </g>
  <text x="180" y="466" text-anchor="middle" fill="{accent}" fill-opacity="0.92" font-family="{font}" font-size="58" font-weight="600" letter-spacing="-0.02em">{monogram}</text>
  <rect x="152" y="488" width="56" height="2" fill="{accent}" fill-opacity="0.55"/>
</svg>"##
        )
    }
}

/// Wide demo backdrop for title-page heroes: the request pages' banner composition,
/// so a 21:9 frame shows the whole motif instead of a cropped band of the 2:3
/// poster. Episodes and live channels already draw 16:9 art and keep it.
fn render_demo_backdrop_svg(item: &MediaItem) -> String {
    if matches!(item.kind, MediaKind::Episode | MediaKind::LiveTv) {
        return render_demo_poster_svg(item);
    }
    let (palette_idx, motif_variant) = demo_art_pair(&item.id);
    let (accent, deep, mid) = DEMO_PALETTES[palette_idx];
    let banner = crate::requests::image::demo_banner_motif_svg(motif_variant, accent, deep, mid);
    let accessible_title = xml_escape(&item.title);
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 960 220" width="960" height="220">
  <title>{accessible_title}</title>
  {banner}
</svg>"##
    )
}

/// Square demo logo (channel icons): the motif alone on the palette base, so a
/// 1:1 icon frame never crops a poster's monogram band.
fn render_demo_logo_svg(item: &MediaItem) -> String {
    let (palette_idx, motif_variant) = demo_art_pair(&item.id);
    let (accent, deep, mid) = DEMO_PALETTES[palette_idx];
    let motif = demo_motif_svg(motif_variant, accent, deep, mid);
    let base = DEMO_SVG_BASE;
    let accessible_title = xml_escape(&item.title);
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 360 360" width="360" height="360">
  <title>{accessible_title}</title>
  <rect width="360" height="360" fill="{base}"/>
  <g transform="translate(24 24) scale(1.04)">
    {motif}
  </g>
</svg>"##
    )
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct JfSessionDto {
    id: String,
    user_id: Option<String>,
    user_name: Option<String>,
    client: Option<String>,
    device_name: Option<String>,
    application_version: Option<String>,
    last_activity_date: Option<String>,
    now_playing_item: Option<JfSessionItem>,
    play_state: Option<JfSessionPlayState>,
    transcoding_info: Option<JfTranscodingInfo>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct JfSessionItem {
    id: Option<String>,
    name: Option<String>,
    series_name: Option<String>,
    #[serde(rename = "Type")]
    item_type: Option<String>,
    index_number: Option<u32>,
    parent_index_number: Option<u32>,
    channel_number: Option<String>,
    container: Option<String>,
    media_streams: Vec<JfSessionMediaStream>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct JfSessionMediaStream {
    #[serde(rename = "Type")]
    stream_type: Option<String>,
    codec: Option<String>,
    is_default: bool,
    delivery_method: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct JfSessionPlayState {
    position_ticks: Option<i64>,
    is_paused: bool,
    play_method: Option<String>,
    subtitle_stream_index: Option<i32>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct JfTranscodingInfo {
    transcode_reasons: Vec<String>,
    video_codec: Option<String>,
    audio_codec: Option<String>,
    container: Option<String>,
    bitrate: Option<u64>,
    is_video_direct: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct JfLiveTvInfo {
    is_enabled: bool,
    services: Vec<serde_json::Value>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct JfTunerHost {
    tuner_count: Option<usize>,
}

pub fn infer_platform(client: &str, device: &str) -> Platform {
    let combined = format!("{client} {device}").to_ascii_lowercase();
    if combined.contains("apple tv") || combined.contains("tvos") {
        Platform::AppleTv
    } else if combined.contains("swiftfin") {
        if combined.contains("iphone") || combined.contains("ipad") {
            Platform::Ios
        } else {
            Platform::AppleTv
        }
    } else if combined.contains("kodi") || combined.contains("infuse") {
        Platform::Kodi
    } else if combined.contains("iphone") || combined.contains("ipad") || combined.contains("ios") {
        Platform::Ios
    } else if combined.contains("roku") {
        Platform::Roku
    } else if combined.contains("fire tv")
        || combined.contains("firetv")
        || combined.contains("aft")
    {
        Platform::FireTv
    } else if combined.contains("android tv")
        || combined.contains("shield")
        || combined.contains("bravia")
        || combined.contains("chromecast")
        || combined.contains("googletv")
    {
        Platform::AndroidTv
    } else if combined.contains("android") {
        Platform::Android
    } else if combined.contains("tizen")
        || combined.contains("webos")
        || combined.contains("samsung")
        || combined.contains("smart tv")
    {
        Platform::SmartTv
    } else if combined.contains("media player")
        || combined.contains("desktop")
        || combined.contains("electron")
        || combined.contains("mpv shim")
    {
        Platform::Desktop
    } else if combined.contains("web")
        || combined.contains("chrome")
        || combined.contains("firefox")
        || combined.contains("safari")
        || combined.contains("edge")
    {
        Platform::Web
    } else {
        Platform::Other
    }
}

pub fn format_ticks_hms(ticks: i64) -> String {
    let total_secs = (ticks / 10_000_000).max(0);
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        format!("{mins}:{secs:02}")
    }
}

fn service_auth_header(config: &Config, auth: &AuthUser) -> String {
    let token = config
        .jellyfin_api_key
        .as_deref()
        .unwrap_or(&auth.jf_access_token);
    build_auth_header(&auth.session.jf_device_id, Some(token))
}

fn map_jf_session_to_snapshot(sess: &JfSessionDto, item: &JfSessionItem) -> PlaybackSnapshot {
    let client_name = sess
        .client
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let device_name = sess
        .device_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let suggested_platform = infer_platform(
        client_name.as_deref().unwrap_or(""),
        device_name.as_deref().unwrap_or(""),
    );

    let item_type = item.item_type.as_deref().unwrap_or("");
    let is_live = item_type.eq_ignore_ascii_case("TvChannel");
    let media_kind = if is_live {
        MediaKind::LiveTv
    } else if item_type.eq_ignore_ascii_case("Episode") || item.series_name.is_some() {
        MediaKind::Series
    } else if item_type.eq_ignore_ascii_case("Movie") {
        MediaKind::Movie
    } else {
        MediaKind::General
    };

    let (media_title, media_detail) = if is_live {
        let title = item.name.clone().unwrap_or_else(|| "Live TV".to_string());
        let detail = item
            .channel_number
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|ch| format!("Ch {ch} · Live Guide"));
        (title, detail)
    } else if let Some(ref series) = item.series_name {
        let ep_code = match (item.parent_index_number, item.index_number) {
            (Some(s), Some(e)) => Some(format!("S{s:02}E{e:02}")),
            _ => None,
        };
        let detail = match (ep_code, item.name.as_deref().filter(|s| !s.is_empty())) {
            (Some(code), Some(ep_name)) => Some(format!("{code} · {ep_name}")),
            (Some(code), None) => Some(code),
            (None, Some(ep_name)) => Some(ep_name.to_string()),
            _ => None,
        };
        (series.clone(), detail)
    } else {
        (
            item.name
                .clone()
                .unwrap_or_else(|| "Unknown title".to_string()),
            None,
        )
    };

    let ps = sess.play_state.as_ref();
    let trans = sess.transcoding_info.as_ref();
    let play_method = match ps.and_then(|p| p.play_method.as_deref()) {
        Some(m) if m.eq_ignore_ascii_case("DirectPlay") => PlayMethodKind::DirectPlay,
        Some(m) if m.eq_ignore_ascii_case("DirectStream") => PlayMethodKind::DirectStream,
        Some(m) if m.eq_ignore_ascii_case("Transcode") => PlayMethodKind::Transcode,
        _ if trans.is_some() => PlayMethodKind::Transcode,
        _ => PlayMethodKind::DirectPlay,
    };

    let video_stream = item.media_streams.iter().find(|s| {
        s.stream_type
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("Video"))
    });
    let audio_stream = item.media_streams.iter().find(|s| {
        s.stream_type
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("Audio"))
    });
    let sub_stream = item.media_streams.iter().find(|s| {
        s.stream_type
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("Subtitle"))
            && (s.is_default || ps.and_then(|p| p.subtitle_stream_index).is_some())
    });

    let transcode_reasons = trans
        .map(|t| t.transcode_reasons.clone())
        .unwrap_or_default();
    let subtitle_burn_in = transcode_reasons
        .iter()
        .any(|r| r.to_ascii_lowercase().contains("subtitle"))
        || sub_stream.is_some_and(|s| {
            s.delivery_method
                .as_deref()
                .is_some_and(|d| d.eq_ignore_ascii_case("Encode"))
        });

    let position_label = if is_live {
        None
    } else {
        ps.and_then(|p| p.position_ticks)
            .filter(|t| *t > 0)
            .map(format_ticks_hms)
    };

    PlaybackSnapshot {
        session_id: sess.id.clone(),
        captured_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        client_name,
        device_name,
        app_version: sess
            .application_version
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        suggested_platform,
        media_kind,
        media_item_id: item.id.clone().filter(|id| is_safe_media_id(id)),
        media_title,
        media_detail,
        play_method,
        transcode_reasons,
        video_codec: trans
            .and_then(|t| t.video_codec.clone())
            .or_else(|| video_stream.and_then(|v| v.codec.clone())),
        audio_codec: trans
            .and_then(|t| t.audio_codec.clone())
            .or_else(|| audio_stream.and_then(|a| a.codec.clone())),
        container: trans
            .and_then(|t| t.container.clone())
            .or_else(|| item.container.clone()),
        bitrate_kbps: trans.and_then(|t| t.bitrate).map(|b| b / 1000),
        subtitle_codec: sub_stream.and_then(|s| s.codec.clone()),
        subtitle_burn_in,
        position_label,
        is_paused: ps.is_some_and(|p| p.is_paused),
        is_live,
    }
}

fn session_matches_user(session: &JfSessionDto, user_id: &str, username: &str) -> bool {
    match session
        .user_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        Some(uid) => uid.eq_ignore_ascii_case(user_id),
        None => session
            .user_name
            .as_deref()
            .is_some_and(|u| u.eq_ignore_ascii_case(username)),
    }
}

pub async fn fetch_user_playback_snapshot(
    state: &AppState,
    auth: &AuthUser,
) -> Option<PlaybackSnapshot> {
    if state.config.demo_mode && state.config.jellyfin_url.is_none() {
        return Some(PlaybackSnapshot {
            session_id: "demo-session-active".to_string(),
            captured_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            client_name: Some("Swiftfin".to_string()),
            device_name: Some("Apple TV 4K (Living Room)".to_string()),
            app_version: Some("1.2.1".to_string()),
            suggested_platform: Platform::AppleTv,
            media_kind: MediaKind::Series,
            media_item_id: Some("demo-show-severance".to_string()),
            media_title: "Severance".to_string(),
            media_detail: Some("S02E03 · 4K Dolby Vision".to_string()),
            play_method: PlayMethodKind::Transcode,
            transcode_reasons: vec![
                "AudioCodecNotSupported".to_string(),
                "SubtitleCodecNotSupported".to_string(),
            ],
            video_codec: Some("hevc".to_string()),
            audio_codec: Some("truehd".to_string()),
            container: Some("mkv".to_string()),
            bitrate_kbps: Some(24800),
            subtitle_codec: Some("pgssub".to_string()),
            subtitle_burn_in: true,
            position_label: Some("24:12".to_string()),
            is_paused: false,
            is_live: false,
        });
    }

    let jf_url = state.config.jellyfin_url.as_deref()?;
    if verify_caller_before_service_key(state, auth, false)
        .await
        .is_err()
    {
        return None;
    }
    let url = format!("{}/Sessions", jf_url.trim_end_matches('/'));
    let auth_header = service_auth_header(&state.config, auth);
    let sessions =
        jf_get_json::<Vec<JfSessionDto>>(state, &url, &auth_header, MAX_JF_LIST_JSON_BYTES)
            .await
            .ok()?;

    let mut candidates: Vec<&JfSessionDto> = sessions
        .iter()
        .filter(|s| session_matches_user(s, &auth.session.user.id, &auth.session.user.username))
        .collect();

    candidates.sort_by(|a, b| {
        b.now_playing_item
            .is_some()
            .cmp(&a.now_playing_item.is_some())
            .then_with(|| b.last_activity_date.cmp(&a.last_activity_date))
    });

    for sess in candidates {
        if let Some(ref item) = sess.now_playing_item {
            return Some(map_jf_session_to_snapshot(sess, item));
        }
    }

    None
}

pub async fn fetch_admin_pulse(
    state: &AppState,
    auth: &AuthUser,
) -> ApiResult<AdminLivePulseResponse> {
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    if state.config.demo_mode && state.config.jellyfin_url.is_none() {
        let streams = vec![
            ActiveStreamSummary {
                session_id: "demo-stream-1".to_string(),
                username: "Alex Rivera".to_string(),
                client_name: "Swiftfin 1.2".to_string(),
                device_name: "Apple TV 4K".to_string(),
                platform: Platform::AppleTv,
                media_title: "Severance".to_string(),
                media_detail: Some("S02E03 · 4K HDR".to_string()),
                media_kind: MediaKind::Series,
                play_method: PlayMethodKind::Transcode,
                transcode_reasons: vec![
                    "AudioCodecNotSupported".to_string(),
                    "SubtitleCodecNotSupported".to_string(),
                ],
                video_codec: Some("hevc".to_string()),
                audio_codec: Some("truehd".to_string()),
                bitrate_kbps: Some(24800),
                subtitle_burn_in: true,
                position_label: Some("24:12".to_string()),
                is_paused: false,
                is_live: false,
            },
            ActiveStreamSummary {
                session_id: "demo-stream-2".to_string(),
                username: "Sam Chen".to_string(),
                client_name: "Jellyfin Web".to_string(),
                device_name: "MacBook Pro (Safari)".to_string(),
                platform: Platform::Web,
                media_title: "Dune: Part Two".to_string(),
                media_detail: Some("4K · 2024".to_string()),
                media_kind: MediaKind::Movie,
                play_method: PlayMethodKind::DirectPlay,
                transcode_reasons: Vec::new(),
                video_codec: Some("hevc".to_string()),
                audio_codec: Some("aac".to_string()),
                bitrate_kbps: Some(18200),
                subtitle_burn_in: false,
                position_label: Some("1:14:05".to_string()),
                is_paused: false,
                is_live: false,
            },
            ActiveStreamSummary {
                session_id: "demo-stream-3".to_string(),
                username: "Jordan".to_string(),
                client_name: "Jellyfin Android TV".to_string(),
                device_name: "Fire TV Stick 4K Max".to_string(),
                platform: Platform::FireTv,
                media_title: "NBC Sports".to_string(),
                media_detail: Some("Ch 220 · Live Guide".to_string()),
                media_kind: MediaKind::LiveTv,
                play_method: PlayMethodKind::DirectStream,
                transcode_reasons: vec!["ContainerBitrateExceedsLimit".to_string()],
                video_codec: Some("h264".to_string()),
                audio_codec: Some("ac3".to_string()),
                bitrate_kbps: Some(11800),
                subtitle_burn_in: false,
                position_label: None,
                is_paused: true,
                is_live: true,
            },
        ];
        return Ok(AdminLivePulseResponse {
            active_streams: 3,
            paused_streams: 1,
            direct_play_count: 1,
            direct_stream_count: 1,
            transcode_count: 1,
            active_tuners: Some(1),
            total_tuners: Some(4),
            streams,
            fetched_at: now,
            demo_mode: true,
            jellyfin_reachable: true,
            native_player: Default::default(),
        });
    }

    let Some(jf_url) = state.config.jellyfin_url.as_deref() else {
        return Ok(AdminLivePulseResponse {
            active_streams: 0,
            paused_streams: 0,
            direct_play_count: 0,
            direct_stream_count: 0,
            transcode_count: 0,
            active_tuners: None,
            total_tuners: None,
            streams: Vec::new(),
            fetched_at: now,
            demo_mode: false,
            jellyfin_reachable: false,
            native_player: Default::default(),
        });
    };

    verify_caller_before_service_key(state, auth, true).await?;

    let base = jf_url.trim_end_matches('/');
    let auth_header = service_auth_header(&state.config, auth);
    let sessions_url = format!("{base}/Sessions");
    let live_info_url = format!("{base}/LiveTv/Info");
    let tuner_hosts_url = format!("{base}/LiveTv/TunerHosts");
    let (sessions_res, live_info_res, tuner_hosts_res) = tokio::join!(
        jf_get_json::<Vec<JfSessionDto>>(
            state,
            &sessions_url,
            &auth_header,
            MAX_JF_LIST_JSON_BYTES,
        ),
        jf_get_json::<JfLiveTvInfo>(state, &live_info_url, &auth_header, MAX_JF_JSON_BYTES),
        jf_get_json::<Vec<JfTunerHost>>(state, &tuner_hosts_url, &auth_header, MAX_JF_JSON_BYTES),
    );

    let Ok(sessions) = sessions_res else {
        return Ok(AdminLivePulseResponse {
            active_streams: 0,
            paused_streams: 0,
            direct_play_count: 0,
            direct_stream_count: 0,
            transcode_count: 0,
            active_tuners: None,
            total_tuners: None,
            streams: Vec::new(),
            fetched_at: now,
            demo_mode: false,
            jellyfin_reachable: false,
            native_player: Default::default(),
        });
    };

    let mut streams = Vec::new();
    let mut paused_streams = 0usize;
    let mut direct_play_count = 0usize;
    let mut direct_stream_count = 0usize;
    let mut transcode_count = 0usize;
    let mut active_live_count = 0usize;

    for sess in sessions {
        let Some(ref item) = sess.now_playing_item else {
            continue;
        };
        let snap = map_jf_session_to_snapshot(&sess, item);
        if snap.is_paused {
            paused_streams += 1;
        }
        if snap.is_live {
            active_live_count += 1;
        }
        match snap.play_method {
            PlayMethodKind::DirectPlay => direct_play_count += 1,
            PlayMethodKind::DirectStream => direct_stream_count += 1,
            PlayMethodKind::Transcode => transcode_count += 1,
            PlayMethodKind::Unknown => {}
        }
        streams.push(ActiveStreamSummary {
            session_id: snap.session_id,
            username: sess.user_name.unwrap_or_else(|| "Viewer".to_string()),
            client_name: snap
                .client_name
                .unwrap_or_else(|| "Jellyfin client".to_string()),
            device_name: snap.device_name.unwrap_or_else(|| "Device".to_string()),
            platform: snap.suggested_platform,
            media_title: snap.media_title,
            media_detail: snap.media_detail,
            media_kind: snap.media_kind,
            play_method: snap.play_method,
            transcode_reasons: snap.transcode_reasons,
            video_codec: snap.video_codec,
            audio_codec: snap.audio_codec,
            bitrate_kbps: snap.bitrate_kbps,
            subtitle_burn_in: snap.subtitle_burn_in,
            position_label: snap.position_label,
            is_paused: snap.is_paused,
            is_live: snap.is_live,
        });
    }

    let live_info = live_info_res.ok();
    let tuner_hosts = tuner_hosts_res.ok();

    let total_tuners = tuner_hosts.and_then(|hosts| {
        let sum: usize = hosts.iter().filter_map(|h| h.tuner_count).sum();
        if sum > 0 {
            Some(sum)
        } else {
            None
        }
    });
    let active_tuners = if total_tuners.is_some()
        || active_live_count > 0
        || live_info
            .as_ref()
            .is_some_and(|i| i.is_enabled && !i.services.is_empty())
    {
        Some(active_live_count)
    } else {
        None
    };

    Ok(AdminLivePulseResponse {
        active_streams: streams.len(),
        paused_streams,
        direct_play_count,
        direct_stream_count,
        transcode_count,
        active_tuners,
        total_tuners,
        streams,
        fetched_at: now,
        demo_mode: false,
        jellyfin_reachable: true,
        native_player: Default::default(),
    })
}

pub async fn refresh_item_metadata(
    state: &AppState,
    auth: &AuthUser,
    item_id: &str,
) -> ApiResult<RefreshMetadataResponse> {
    if !is_safe_media_id(item_id) {
        return Err(ApiError::BadRequest(
            "Invalid Jellyfin media item ID".into(),
        ));
    }
    if state.config.demo_mode && state.config.jellyfin_url.is_none() {
        return Ok(RefreshMetadataResponse {
            ok: true,
            message: format!("Demo metadata refresh queued for item {item_id}."),
        });
    }
    let jf_url = state
        .config
        .jellyfin_url
        .as_deref()
        .ok_or_else(|| ApiError::ServiceUnavailable("Jellyfin is not configured".into()))?;
    verify_caller_before_service_key(state, auth, true).await?;
    let url = format!(
        "{}/Items/{item_id}/Refresh?Recursive=true&MetadataRefreshMode=FullRefresh&ImageRefreshMode=Default&ReplaceAllMetadata=false",
        jf_url.trim_end_matches('/')
    );
    let auth_header = service_auth_header(&state.config, auth);
    let resp = state
        .http
        .post(&url)
        .header("X-Emby-Authorization", &auth_header)
        .header("Authorization", &auth_header)
        .send()
        .await
        .map_err(|e| {
            let safe = e.without_url();
            tracing::warn!(error = %safe, "Jellyfin metadata refresh request failed");
            ApiError::BadGateway(format!("Jellyfin refresh request failed: {safe}"))
        })?;

    if !resp.status().is_success() {
        return Err(ApiError::BadGateway(format!(
            "Jellyfin metadata refresh returned HTTP {}",
            resp.status().as_u16()
        )));
    }

    Ok(RefreshMetadataResponse {
        ok: true,
        message: "Queued full metadata refresh in Jellyfin.".to_string(),
    })
}

#[cfg(test)]
mod demo_svg_tests {
    use super::*;

    #[test]
    fn demo_artwork_is_strictly_flat_and_escaped() {
        let catalog = demo_catalog(None);
        for shelf in [
            &catalog.continue_watching,
            &catalog.up_next,
            &catalog.recent_movies,
            &catalog.recent_shows,
            &catalog.live_channels,
        ] {
            for pair in shelf.windows(2) {
                assert_ne!(
                    demo_art_pair(&pair[0].id),
                    demo_art_pair(&pair[1].id),
                    "adjacent duplicate demo artwork between {} and {}",
                    pair[0].id,
                    pair[1].id
                );
            }
        }
        let mut items = Vec::new();
        items.extend(catalog.continue_watching);
        items.extend(catalog.up_next);
        items.extend(catalog.recent_movies);
        items.extend(catalog.recent_shows);
        items.extend(catalog.live_channels);
        assert!(!items.is_empty());
        for item in &items {
            let svg = render_demo_poster_svg(item);
            assert!(svg.starts_with("<svg"), "{}", item.id);
            assert!(svg.trim_end().ends_with("</svg>"), "{}", item.id);
            for forbidden in [
                "Gradient", "<filter", "filter=", "<script", "<image", "MCHUB",
            ] {
                assert!(!svg.contains(forbidden), "{} contains {forbidden}", item.id);
            }
            // Only the monogram renders as <text>; no baked-in badges, year stamps, or inset
            // frames that would read as UI chrome. The full title never appears outside <title>.
            assert_eq!(
                svg.matches("<text ").count(),
                1,
                "unexpected <text> count for {}",
                item.id
            );
            for chrome in [
                ">4K<",
                ">HDR<",
                ">SERIES<",
                ">LIVE<",
                "rx=\"6\" fill=\"none\"",
            ] {
                assert!(
                    !svg.contains(chrome),
                    "{} bakes in UI-like chrome {chrome}",
                    item.id
                );
            }
            let after_title = svg.split("</title>").nth(1).unwrap_or("");
            assert!(
                !after_title.contains(&item.title),
                "title duplicated in SVG body for {}",
                item.id
            );
            // Backdrops: posters' wide banner (no text); 16:9 items keep their own art.
            let backdrop = render_demo_backdrop_svg(item);
            if matches!(item.kind, MediaKind::Episode | MediaKind::LiveTv) {
                assert_eq!(backdrop, svg, "{}", item.id);
            } else {
                assert!(
                    backdrop.contains("viewBox=\"0 0 960 220\""),
                    "{} backdrop frame",
                    item.id
                );
                assert_eq!(backdrop.matches("<text ").count(), 0, "{}", item.id);
                for forbidden in ["Gradient", "<filter", "filter=", "<script", "<image"] {
                    assert!(
                        !backdrop.contains(forbidden),
                        "{} backdrop contains {forbidden}",
                        item.id
                    );
                }
            }
            // Square logo variant (channel icons): motif only, no monogram text.
            let logo = render_demo_logo_svg(item);
            assert!(
                logo.starts_with("<svg") && logo.contains("viewBox=\"0 0 360 360\""),
                "{}",
                item.id
            );
            assert_eq!(
                logo.matches("<text ").count(),
                0,
                "logo text for {}",
                item.id
            );
            for forbidden in ["Gradient", "<filter", "filter=", "<script", "<image"] {
                assert!(
                    !logo.contains(forbidden),
                    "{} logo contains {forbidden}",
                    item.id
                );
            }
        }
        let mut hostile = items[0].clone();
        hostile.title = "<b>\"Rock & Roll\"</b>".to_string();
        let svg = render_demo_poster_svg(&hostile);
        assert!(!svg.contains("<b>"));
        assert!(svg.contains("&amp;"));
    }

    #[test]
    fn session_matching_only_falls_back_to_username_without_user_id() {
        let with_matching_id = JfSessionDto {
            user_id: Some("  User-ABC ".to_string()),
            user_name: Some("different-name".to_string()),
            ..JfSessionDto::default()
        };
        assert!(session_matches_user(&with_matching_id, "user-abc", "alex"));

        let with_mismatched_id_same_name = JfSessionDto {
            user_id: Some("user-other".to_string()),
            user_name: Some("alex".to_string()),
            ..JfSessionDto::default()
        };
        assert!(!session_matches_user(
            &with_mismatched_id_same_name,
            "user-abc",
            "alex"
        ));

        let without_id = JfSessionDto {
            user_id: None,
            user_name: Some("Alex".to_string()),
            ..JfSessionDto::default()
        };
        assert!(session_matches_user(&without_id, "user-abc", "alex"));
        assert!(!session_matches_user(&without_id, "user-abc", "sam"));

        let with_blank_id = JfSessionDto {
            user_id: Some("   \t ".to_string()),
            user_name: Some("ALEX".to_string()),
            ..JfSessionDto::default()
        };
        assert!(session_matches_user(&with_blank_id, "user-abc", "alex"));
        assert!(!session_matches_user(&with_blank_id, "user-abc", "sam"));
    }
}

#[cfg(test)]
mod up_next_tests {
    use super::*;

    fn jf_item(value: serde_json::Value) -> JfBaseItem {
        serde_json::from_value(value).expect("Jellyfin item JSON")
    }

    fn episode(id: &str, played_percentage: Option<f32>) -> JfBaseItem {
        jf_item(serde_json::json!({
            "Id": id,
            "Name": format!("Episode {id}"),
            "Type": "Episode",
            "SeriesName": "Test Show",
            "SeriesId": "series1",
            "ParentIndexNumber": 1,
            "IndexNumber": 2,
            "ImageTags": { "Primary": "tag" },
            "UserData": { "PlayedPercentage": played_percentage }
        }))
    }

    #[test]
    fn next_up_url_leaves_started_episodes_to_continue_watching() {
        let now = DateTime::parse_from_rfc3339("2026-12-14T12:00:00Z")
            .expect("timestamp")
            .with_timezone(&Utc);
        let url = home_next_up_url("http://jf:8096", "user%201", now);
        assert!(
            url.starts_with("http://jf:8096/Shows/NextUp?UserId=user%201&"),
            "{url}"
        );
        for param in [
            "Limit=12",
            "EnableUserData=true",
            "EnableResumable=false",
            "DisableFirstEpisode=true",
            "NextUpDateCutoff=2025-12-14T12%3A00%3A00Z",
        ] {
            assert!(url.contains(param), "{param} missing from {url}");
        }
    }

    #[test]
    fn up_next_drops_started_and_continue_watching_episodes() {
        let cw = vec![map_jf_item(episode("ep-cw", Some(40.0)), None, None)];
        let items = vec![
            episode("ep-next-a", None),
            episode("ep-cw", None),
            episode("ep-started", Some(12.5)),
            episode("ep-next-b", Some(0.0)),
        ];
        let up_next = build_up_next(items, &cw, Some("https://jf.example"));
        let ids: Vec<&str> = up_next.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["ep-next-a", "ep-next-b"]);
        let first = &up_next[0];
        assert_eq!(first.kind, MediaKind::Episode);
        assert_eq!(first.subtitle.as_deref(), Some("Test Show · S01E02"));
        assert_eq!(
            first.jellyfin_url.as_deref(),
            Some("https://jf.example/web/index.html#!/details?id=ep-next-a")
        );

        let many: Vec<JfBaseItem> = (0..20).map(|n| episode(&format!("ep{n}"), None)).collect();
        assert_eq!(build_up_next(many, &[], None).len(), HOME_UP_NEXT_LIMIT);
    }

    #[test]
    fn episode_without_a_still_borrows_series_art() {
        let image = |value: serde_json::Value| {
            let item = jf_item(value);
            let kind = if item.item_type.as_deref() == Some("Episode") {
                MediaKind::Episode
            } else {
                MediaKind::Movie
            };
            home_item_image_url(&item, kind)
        };
        let base = serde_json::json!({ "Id": "ep1", "Name": "Pilot", "Type": "Episode" });
        let with = |extra: serde_json::Value| {
            let mut value = base.clone();
            for (k, v) in extra.as_object().expect("object") {
                value[k] = v.clone();
            }
            value
        };
        let own = Some("/api/hub/media/image/ep1".to_string());

        // Jellyfin did not report images: keep the proxy's own Primary -> Backdrop fallback.
        assert_eq!(image(base.clone()), own);
        assert_eq!(
            image(with(
                serde_json::json!({ "ImageTags": { "Primary": "t" }, "ParentThumbItemId": "s1" })
            )),
            own
        );
        assert_eq!(
            image(with(serde_json::json!({ "ImageTags": { "Thumb": "t" } }))),
            Some("/api/hub/media/image/ep1?kind=thumb".to_string())
        );
        assert_eq!(
            image(with(serde_json::json!({
                "ImageTags": {},
                "ParentThumbItemId": "s1",
                "ParentBackdropItemId": "s1"
            }))),
            Some("/api/hub/media/image/s1?kind=thumb".to_string())
        );
        assert_eq!(
            image(with(
                serde_json::json!({ "ImageTags": {}, "ParentBackdropItemId": "s1" })
            )),
            Some("/api/hub/media/image/s1?kind=backdrop".to_string())
        );
        assert_eq!(
            image(with(serde_json::json!({
                "ImageTags": {},
                "SeriesId": "s1",
                "SeriesPrimaryImageTag": "p"
            }))),
            Some("/api/hub/media/image/s1".to_string())
        );
        // A series without a poster, or an unsafe parent id, leaves the episode's own URL.
        assert_eq!(
            image(with(
                serde_json::json!({ "ImageTags": {}, "SeriesId": "s1" })
            )),
            own
        );
        assert_eq!(
            image(with(
                serde_json::json!({ "ImageTags": {}, "ParentThumbItemId": "../x" })
            )),
            own
        );
        // Only episodes borrow parent art.
        assert_eq!(
            image(serde_json::json!({
                "Id": "mv1",
                "Name": "Film",
                "Type": "Movie",
                "ImageTags": {},
                "ParentBackdropItemId": "lib1"
            })),
            Some("/api/hub/media/image/mv1".to_string())
        );
        assert_eq!(
            image(serde_json::json!({ "Id": "a/b", "Name": "Bad" })),
            None
        );
    }
}
