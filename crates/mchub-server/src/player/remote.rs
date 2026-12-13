//! Play on TV: server-proxied Jellyfin session remote control (`/api/hub/media/remote/...`).
//!
//! Security invariants:
//! - Upstream Jellyfin calls ALWAYS authenticate with the caller's own Jellyfin session token
//!   (`build_auth_header(&auth.session.jf_device_id, Some(&auth.jf_access_token))`), never with
//!   `JELLYFIN_API_KEY`.
//! - Sessions are strictly filtered to `SupportsRemoteControl == true`, owned by
//!   `auth.session.user.id` (even when the caller is a Jellyfin administrator), and excluding
//!   McHub's own web sessions.
//! - Every `POST .../play` and `POST .../command` re-verifies ownership of `{session_id}` against
//!   the live filtered session list before dispatching any command upstream.

use crate::auth::{self, AuthUser, OptionalConnectInfo};
use crate::error::{ApiError, ApiResult};
use crate::jellyfin::{build_auth_header, read_json_bounded};
use crate::player::jf::jellyfin_base;
use crate::player::{bad_gateway, demo, is_demo_mode, not_allowed, rate_limited};
use crate::state::{AppState, LoginRateLimiter};
use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, Extension, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use mchub_models::{
    is_safe_media_id, MediaKind, RemoteActionResponse, RemoteCommandRequest, RemoteNowPlaying,
    RemotePlayRequest, RemoteSessionTarget, RemoteSessionsResponse,
};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_REMOTE_BODY_BYTES: usize = 4 * 1024;
const MAX_REMOTE_SESSIONS_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_RETURNED_SESSIONS: usize = 64;
const REMOTE_LIST_LIMIT_PER_MIN: usize = 60;
const REMOTE_ACTION_LIMIT_PER_MIN: usize = 60;
const MAX_DEMO_REMOTE_USERS: usize = 512;

const DEMO_SESSION_ID: &str = "demo-tv-living-room";
const DEMO_DEVICE_NAME: &str = "Living Room TV (Demo)";
const DEMO_CLIENT_NAME: &str = "Jellyfin Android TV";
const DEMO_DEVICE_ID: &str = "demo-android-tv-living-room";
const DEMO_FALLBACK_RUNTIME_TICKS: i64 = 450_000_000;

struct DemoTvEntry {
    now_playing: Option<RemoteNowPlaying>,
    last_touched: Instant,
}

struct RemoteState {
    list_limiter: LoginRateLimiter,
    action_limiter: LoginRateLimiter,
    demo_sessions: Mutex<HashMap<String, DemoTvEntry>>,
}

impl RemoteState {
    fn new() -> Self {
        Self {
            list_limiter: LoginRateLimiter::new(REMOTE_LIST_LIMIT_PER_MIN, Duration::from_secs(60)),
            action_limiter: LoginRateLimiter::new(
                REMOTE_ACTION_LIMIT_PER_MIN,
                Duration::from_secs(60),
            ),
            demo_sessions: Mutex::new(HashMap::new()),
        }
    }

    fn build_demo_target(now_playing: Option<RemoteNowPlaying>) -> RemoteSessionTarget {
        RemoteSessionTarget {
            session_id: DEMO_SESSION_ID.to_string(),
            device_name: DEMO_DEVICE_NAME.to_string(),
            client_name: DEMO_CLIENT_NAME.to_string(),
            device_id: Some(DEMO_DEVICE_ID.to_string()),
            playable_media_types: vec!["Video".to_string(), "Audio".to_string()],
            now_playing,
        }
    }

    fn demo_session_for(&self, user_id: &str) -> RemoteSessionTarget {
        let mut map = self.demo_sessions.lock().unwrap_or_else(|e| e.into_inner());
        let now_playing = if let Some(entry) = map.get_mut(user_id) {
            entry.last_touched = Instant::now();
            entry.now_playing.clone()
        } else {
            None
        };
        Self::build_demo_target(now_playing)
    }

    fn update_demo_session<F>(&self, user_id: &str, update: F) -> RemoteSessionTarget
    where
        F: FnOnce(&mut Option<RemoteNowPlaying>),
    {
        let mut map = self.demo_sessions.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if !map.contains_key(user_id) && map.len() >= MAX_DEMO_REMOTE_USERS {
            if let Some(oldest_key) = map
                .iter()
                .min_by_key(|(_, entry)| entry.last_touched)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            }
        }
        let entry = map
            .entry(user_id.to_string())
            .or_insert_with(|| DemoTvEntry {
                now_playing: None,
                last_touched: now,
            });
        entry.last_touched = now;
        update(&mut entry.now_playing);
        Self::build_demo_target(entry.now_playing.clone())
    }
}

/// Sub-router merged into `crate::player::router()` under `/api/hub`.
pub fn router() -> Router<Arc<AppState>> {
    let remote_state = Arc::new(RemoteState::new());

    let post_routes = Router::new()
        .route(
            "/media/remote/sessions/{session_id}/play",
            post(play_handler),
        )
        .route(
            "/media/remote/sessions/{session_id}/command",
            post(command_handler),
        )
        .layer(DefaultBodyLimit::max(MAX_REMOTE_BODY_BYTES));

    Router::new()
        .route("/media/remote/sessions", get(list_sessions_handler))
        .merge(post_routes)
        .layer(Extension(remote_state))
}

/// Validates a Jellyfin remote session ID or remote subtitle ID path segment:
/// `^[A-Za-z0-9._-]{1,128}$`, rejecting `.` and any `..` traversal sequence.
pub(crate) fn is_safe_segment_128(seg: &str) -> bool {
    !seg.is_empty()
        && seg.len() <= 128
        && seg != "."
        && !seg.contains("..")
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn normalize_uuid_or_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let no_dashes: String = trimmed.chars().filter(|&c| c != '-').collect();
    if no_dashes.len() == 32 && no_dashes.bytes().all(|b| b.is_ascii_hexdigit()) {
        let valid_uuid_shape = trimmed.len() == 32
            || (trimmed.len() == 36
                && trimmed.as_bytes()[8] == b'-'
                && trimmed.as_bytes()[13] == b'-'
                && trimmed.as_bytes()[18] == b'-'
                && trimmed.as_bytes()[23] == b'-');
        if valid_uuid_shape {
            return Some(no_dashes.to_ascii_lowercase());
        }
    }
    Some(trimmed.to_ascii_lowercase())
}

fn user_ids_match(session_user_id: Option<&str>, caller_user_id: &str) -> bool {
    let Some(sess_uid) = session_user_id.and_then(normalize_uuid_or_id) else {
        return false;
    };
    let Some(caller_uid) = normalize_uuid_or_id(caller_user_id) else {
        return false;
    };
    sess_uid == caller_uid
}

fn is_mchub_session(
    client: Option<&str>,
    device_name: Option<&str>,
    device_id: Option<&str>,
) -> bool {
    if let Some(c) = client.map(str::trim) {
        if c.eq_ignore_ascii_case("McHub") || c.eq_ignore_ascii_case("McHub Web") {
            return true;
        }
    }
    if let Some(d) = device_name.map(str::trim) {
        if d.eq_ignore_ascii_case("McHub Web") {
            return true;
        }
    }
    if let Some(id) = device_id.map(str::trim) {
        if id
            .as_bytes()
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"mchub-"))
        {
            return true;
        }
    }
    false
}

fn non_empty_trimmed(opt: Option<&str>) -> Option<String> {
    opt.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfRemoteSessionDto {
    id: String,
    user_id: Option<String>,
    client: Option<String>,
    device_name: Option<String>,
    device_id: Option<String>,
    supports_remote_control: bool,
    playable_media_types: Vec<String>,
    capabilities: Option<JfRemoteCapabilities>,
    now_playing_item: Option<JfRemoteNowPlayingItem>,
    play_state: Option<JfRemotePlayState>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfRemoteCapabilities {
    playable_media_types: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfRemoteNowPlayingItem {
    id: Option<String>,
    name: Option<String>,
    series_name: Option<String>,
    #[serde(rename = "Type")]
    item_type: Option<String>,
    parent_index_number: Option<u32>,
    index_number: Option<u32>,
    production_year: Option<u32>,
    run_time_ticks: Option<i64>,
    channel_number: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfRemotePlayState {
    position_ticks: Option<i64>,
    is_paused: bool,
    can_seek: bool,
}

fn map_now_playing(
    item: Option<JfRemoteNowPlayingItem>,
    play_state: Option<JfRemotePlayState>,
) -> Option<RemoteNowPlaying> {
    let item = item?;
    let title = non_empty_trimmed(item.name.as_deref())?;
    let item_id = item
        .id
        .as_deref()
        .map(str::trim)
        .filter(|id| is_safe_media_id(id))
        .map(str::to_string);
    let subtitle = if item.item_type.as_deref() == Some("Episode") || item.series_name.is_some() {
        let code = match (item.parent_index_number, item.index_number) {
            (Some(s), Some(e)) => Some(format!("S{s:02}E{e:02}")),
            (None, Some(e)) => Some(format!("Ep {e}")),
            _ => None,
        };
        match (non_empty_trimmed(item.series_name.as_deref()), code) {
            (Some(series), Some(c)) => Some(format!("{series} · {c}")),
            (Some(series), None) => Some(series),
            (None, Some(c)) => Some(c),
            (None, None) => None,
        }
    } else if item.item_type.as_deref() == Some("TvChannel") {
        non_empty_trimmed(item.channel_number.as_deref()).map(|c| format!("Ch {c}"))
    } else {
        item.production_year.map(|y| y.to_string())
    };
    let ps = play_state.unwrap_or_default();
    Some(RemoteNowPlaying {
        item_id,
        title,
        subtitle,
        runtime_ticks: item.run_time_ticks.filter(|&t| t > 0),
        position_ticks: ps.position_ticks.unwrap_or(0).max(0),
        is_paused: ps.is_paused,
        can_seek: ps.can_seek,
    })
}

fn filter_owned_controllable_sessions(
    raw: Vec<JfRemoteSessionDto>,
    caller_user_id: &str,
) -> Vec<RemoteSessionTarget> {
    let mut out = Vec::new();
    for sess in raw {
        if !sess.supports_remote_control {
            continue;
        }
        if !user_ids_match(sess.user_id.as_deref(), caller_user_id) {
            continue;
        }
        if is_mchub_session(
            sess.client.as_deref(),
            sess.device_name.as_deref(),
            sess.device_id.as_deref(),
        ) {
            continue;
        }
        let sid = sess.id.trim();
        if !is_safe_segment_128(sid) {
            continue;
        }
        let client_name =
            non_empty_trimmed(sess.client.as_deref()).unwrap_or_else(|| "Jellyfin".to_string());
        let device_name =
            non_empty_trimmed(sess.device_name.as_deref()).unwrap_or_else(|| client_name.clone());
        let device_id = non_empty_trimmed(sess.device_id.as_deref());
        let playable_media_types = if !sess.playable_media_types.is_empty() {
            sess.playable_media_types
        } else {
            sess.capabilities
                .map(|c| c.playable_media_types)
                .unwrap_or_default()
        };
        let now_playing = map_now_playing(sess.now_playing_item, sess.play_state);
        out.push(RemoteSessionTarget {
            session_id: sid.to_string(),
            device_name,
            client_name,
            device_id,
            playable_media_types,
            now_playing,
        });
    }
    out.sort_by(|a, b| {
        a.device_name
            .to_ascii_lowercase()
            .cmp(&b.device_name.to_ascii_lowercase())
            .then_with(|| {
                a.client_name
                    .to_ascii_lowercase()
                    .cmp(&b.client_name.to_ascii_lowercase())
            })
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    out.truncate(MAX_RETURNED_SESSIONS);
    out
}

async fn fetch_owned_controllable_sessions(
    state: &AppState,
    auth: &AuthUser,
) -> ApiResult<Vec<RemoteSessionTarget>> {
    let base = jellyfin_base(state)?;
    let auth_header = build_auth_header(&auth.session.jf_device_id, Some(&auth.jf_access_token));
    let uid = urlencoding::encode(&auth.session.user.id);
    let url = format!("{base}/Sessions?controllableByUserId={uid}&activeWithinSeconds=960");
    let resp = state
        .http
        .get(&url)
        .header("Authorization", &auth_header)
        .send()
        .await
        .map_err(|err| {
            tracing::warn!(error = %err.without_url(), "Jellyfin remote sessions GET failed");
            bad_gateway("Could not reach Jellyfin server")
        })?;
    let status = resp.status();
    match status {
        StatusCode::OK => {
            let raw: Vec<JfRemoteSessionDto> = read_json_bounded(
                resp,
                MAX_REMOTE_SESSIONS_JSON_BYTES,
                "Jellyfin remote sessions",
            )
            .await?;
            Ok(filter_owned_controllable_sessions(
                raw,
                &auth.session.user.id,
            ))
        }
        StatusCode::UNAUTHORIZED => Err(ApiError::Unauthorized(
            "Jellyfin session expired or invalid".into(),
        )),
        StatusCode::FORBIDDEN => Err(not_allowed(
            "Not allowed to inspect remote playback sessions",
        )),
        StatusCode::TOO_MANY_REQUESTS => Err(rate_limited("Jellyfin rate limit exceeded")),
        _ => {
            tracing::warn!(
                status = status.as_u16(),
                "Unexpected Jellyfin remote sessions status"
            );
            Err(bad_gateway(format!(
                "Jellyfin remote sessions request failed (HTTP {})",
                status.as_u16()
            )))
        }
    }
}

fn extract_json_4k<T>(payload: Result<Json<T>, JsonRejection>, label: &str) -> ApiResult<T> {
    match payload {
        Ok(Json(val)) => Ok(val),
        Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => Err(
            ApiError::PayloadTooLarge(format!("{label} payload exceeds 4 KiB")),
        ),
        Err(rejection) => Err(ApiError::with_code(
            rejection.status(),
            "bad_request",
            format!("Invalid {label} JSON"),
        )),
    }
}

async fn dispatch_remote_post(state: &AppState, auth: &AuthUser, url: &str) -> ApiResult<()> {
    let auth_header = build_auth_header(&auth.session.jf_device_id, Some(&auth.jf_access_token));
    let resp = state
        .http
        .post(url)
        .header("Authorization", &auth_header)
        .send()
        .await
        .map_err(|err| {
            tracing::warn!(error = %err.without_url(), "Jellyfin remote control POST failed");
            bad_gateway("Could not reach Jellyfin server")
        })?;
    let status = resp.status();
    if status.is_success() {
        return Ok(());
    }
    match status {
        StatusCode::NOT_FOUND => Err(ApiError::NotFound(
            "Remote playback session is no longer active".into(),
        )),
        StatusCode::UNAUTHORIZED => Err(ApiError::Unauthorized(
            "Jellyfin session expired or invalid".into(),
        )),
        StatusCode::FORBIDDEN => Err(not_allowed(
            "Not allowed to control this remote playback session",
        )),
        StatusCode::TOO_MANY_REQUESTS => Err(rate_limited("Jellyfin rate limit exceeded")),
        _ => {
            tracing::warn!(
                status = status.as_u16(),
                "Unexpected Jellyfin remote control POST status"
            );
            Err(bad_gateway(format!(
                "Jellyfin remote control request failed (HTTP {})",
                status.as_u16()
            )))
        }
    }
}

async fn list_sessions_handler(
    State(state): State<Arc<AppState>>,
    Extension(remote_state): Extension<Arc<RemoteState>>,
    auth: AuthUser,
) -> ApiResult<Json<RemoteSessionsResponse>> {
    if let Err(retry_secs) = remote_state
        .list_limiter
        .check_and_record(&auth.session.user.id)
    {
        return Err(rate_limited(format!(
            "Too many remote session checks. Wait {retry_secs}s and try again."
        )));
    }
    if is_demo_mode(&state) {
        let session = remote_state.demo_session_for(&auth.session.user.id);
        return Ok(Json(RemoteSessionsResponse {
            sessions: vec![session],
        }));
    }
    let sessions = fetch_owned_controllable_sessions(&state, &auth).await?;
    Ok(Json(RemoteSessionsResponse { sessions }))
}

async fn play_handler(
    State(state): State<Arc<AppState>>,
    Extension(remote_state): Extension<Arc<RemoteState>>,
    headers: HeaderMap,
    remote: OptionalConnectInfo,
    auth: AuthUser,
    Path(session_id): Path<String>,
    payload: Result<Json<RemotePlayRequest>, JsonRejection>,
) -> ApiResult<Json<RemoteActionResponse>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    if !is_safe_segment_128(&session_id) {
        return Err(ApiError::BadRequest("Invalid remote session ID".into()));
    }
    let req = extract_json_4k(payload, "remote play")?;
    if !is_safe_media_id(&req.item_id) {
        return Err(ApiError::BadRequest("Invalid media item ID".into()));
    }
    if let Some(ticks) = req.start_position_ticks {
        if ticks < 0 {
            return Err(ApiError::BadRequest(
                "start_position_ticks must be non-negative".into(),
            ));
        }
    }
    if let Err(retry_secs) = remote_state
        .action_limiter
        .check_and_record(&auth.session.user.id)
    {
        return Err(rate_limited(format!(
            "Too many remote control requests. Wait {retry_secs}s and try again."
        )));
    }

    if is_demo_mode(&state) {
        if session_id != DEMO_SESSION_ID {
            return Err(ApiError::NotFound(
                "Remote playback session not found".into(),
            ));
        }
        let start_ticks = req.start_position_ticks.unwrap_or(0);
        let now_playing =
            match demo::player_item(&req.item_id, state.config.effective_jellyfin_public_url()) {
                Ok(resp) => {
                    let can_seek = resp.item.kind != MediaKind::LiveTv;
                    RemoteNowPlaying {
                        item_id: Some(resp.item.id),
                        title: resp.item.title,
                        subtitle: resp.item.subtitle,
                        runtime_ticks: resp.item.runtime_ticks,
                        position_ticks: if can_seek { start_ticks } else { 0 },
                        is_paused: false,
                        can_seek,
                    }
                }
                Err(_) => RemoteNowPlaying {
                    item_id: Some(req.item_id.clone()),
                    title: req.item_id.clone(),
                    subtitle: None,
                    runtime_ticks: Some(DEMO_FALLBACK_RUNTIME_TICKS),
                    position_ticks: start_ticks,
                    is_paused: false,
                    can_seek: true,
                },
            };
        let session = remote_state.update_demo_session(&auth.session.user.id, |slot| {
            *slot = Some(now_playing);
        });
        return Ok(Json(RemoteActionResponse {
            ok: true,
            session: Some(session),
        }));
    }

    let mut owned = fetch_owned_controllable_sessions(&state, &auth)
        .await?
        .into_iter()
        .find(|s| s.session_id == session_id)
        .ok_or_else(|| ApiError::NotFound("Remote playback session not found".into()))?;

    let base = jellyfin_base(&state)?;
    let encoded_sid = urlencoding::encode(&owned.session_id);
    let encoded_item = urlencoding::encode(&req.item_id);
    let mut url =
        format!("{base}/Sessions/{encoded_sid}/Playing?playCommand=PlayNow&itemIds={encoded_item}");
    if let Some(ticks) = req.start_position_ticks.filter(|&t| t > 0) {
        url.push_str(&format!("&startPositionTicks={ticks}"));
    }

    dispatch_remote_post(&state, &auth, &url).await?;
    if owned
        .now_playing
        .as_ref()
        .and_then(|np| np.item_id.as_deref())
        != Some(req.item_id.as_str())
    {
        owned.now_playing = None;
    }
    Ok(Json(RemoteActionResponse {
        ok: true,
        session: Some(owned),
    }))
}

async fn command_handler(
    State(state): State<Arc<AppState>>,
    Extension(remote_state): Extension<Arc<RemoteState>>,
    headers: HeaderMap,
    remote: OptionalConnectInfo,
    auth: AuthUser,
    Path(session_id): Path<String>,
    payload: Result<Json<RemoteCommandRequest>, JsonRejection>,
) -> ApiResult<Json<RemoteActionResponse>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    if !is_safe_segment_128(&session_id) {
        return Err(ApiError::BadRequest("Invalid remote session ID".into()));
    }
    let req = extract_json_4k(payload, "remote command")?;
    if let RemoteCommandRequest::Seek { position_ticks } = req {
        if position_ticks < 0 {
            return Err(ApiError::BadRequest(
                "position_ticks must be non-negative".into(),
            ));
        }
    }
    if let Err(retry_secs) = remote_state
        .action_limiter
        .check_and_record(&auth.session.user.id)
    {
        return Err(rate_limited(format!(
            "Too many remote control requests. Wait {retry_secs}s and try again."
        )));
    }

    if is_demo_mode(&state) {
        if session_id != DEMO_SESSION_ID {
            return Err(ApiError::NotFound(
                "Remote playback session not found".into(),
            ));
        }
        let session = remote_state.update_demo_session(&auth.session.user.id, |slot| match req {
            RemoteCommandRequest::Pause => {
                if let Some(np) = slot.as_mut() {
                    np.is_paused = true;
                }
            }
            RemoteCommandRequest::Unpause => {
                if let Some(np) = slot.as_mut() {
                    np.is_paused = false;
                }
            }
            RemoteCommandRequest::Stop => {
                *slot = None;
            }
            RemoteCommandRequest::Seek { position_ticks } => {
                if let Some(np) = slot.as_mut() {
                    if np.can_seek {
                        np.position_ticks = position_ticks;
                    }
                }
            }
        });
        return Ok(Json(RemoteActionResponse {
            ok: true,
            session: Some(session),
        }));
    }

    let mut owned = fetch_owned_controllable_sessions(&state, &auth)
        .await?
        .into_iter()
        .find(|s| s.session_id == session_id)
        .ok_or_else(|| ApiError::NotFound("Remote playback session not found".into()))?;

    let base = jellyfin_base(&state)?;
    let encoded_sid = urlencoding::encode(&owned.session_id);
    let url = match req {
        RemoteCommandRequest::Pause => format!("{base}/Sessions/{encoded_sid}/Playing/Pause"),
        RemoteCommandRequest::Unpause => format!("{base}/Sessions/{encoded_sid}/Playing/Unpause"),
        RemoteCommandRequest::Stop => format!("{base}/Sessions/{encoded_sid}/Playing/Stop"),
        RemoteCommandRequest::Seek { position_ticks } => {
            format!("{base}/Sessions/{encoded_sid}/Playing/Seek?seekPositionTicks={position_ticks}")
        }
    };

    dispatch_remote_post(&state, &auth, &url).await?;
    match req {
        RemoteCommandRequest::Pause => {
            if let Some(np) = owned.now_playing.as_mut() {
                np.is_paused = true;
            }
        }
        RemoteCommandRequest::Unpause => {
            if let Some(np) = owned.now_playing.as_mut() {
                np.is_paused = false;
            }
        }
        RemoteCommandRequest::Stop => {
            owned.now_playing = None;
        }
        RemoteCommandRequest::Seek { position_ticks } => {
            if let Some(np) = owned.now_playing.as_mut() {
                if np.can_seek {
                    np.position_ticks = position_ticks;
                }
            }
        }
    }
    Ok(Json(RemoteActionResponse {
        ok: true,
        session: Some(owned),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_validation_rejects_traversal_and_invalid_chars() {
        assert!(is_safe_segment_128("demo-tv-living-room"));
        assert!(is_safe_segment_128("a1f5beeeeb5be717cf80153a438b244d"));
        assert!(is_safe_segment_128("sub_123.en-US"));
        assert!(is_safe_segment_128(&"a".repeat(128)));

        assert!(!is_safe_segment_128(""));
        assert!(!is_safe_segment_128("."));
        assert!(!is_safe_segment_128(".."));
        assert!(!is_safe_segment_128("../other"));
        assert!(!is_safe_segment_128("a..b"));
        assert!(!is_safe_segment_128("a/b"));
        assert!(!is_safe_segment_128("a%2fb"));
        assert!(!is_safe_segment_128("has space"));
        assert!(!is_safe_segment_128(&"a".repeat(129)));
    }

    #[test]
    fn user_id_matching_handles_case_and_uuid_hyphens() {
        assert!(user_ids_match(
            Some("667D0952-F488-4105-8982-A6D122C5F108"),
            "667d0952f48841058982a6d122c5f108"
        ));
        assert!(user_ids_match(
            Some("  667d0952f48841058982a6d122c5f108  "),
            "667d0952f48841058982a6d122c5f108"
        ));
        assert!(!user_ids_match(
            Some("77777777777777777777777777777777"),
            "667d0952f48841058982a6d122c5f108"
        ));
        assert!(!user_ids_match(None, "667d0952f48841058982a6d122c5f108"));
        assert!(!user_ids_match(
            Some("   "),
            "667d0952f48841058982a6d122c5f108"
        ));
    }

    #[test]
    fn mchub_session_exclusion_matches_all_markers_case_insensitively() {
        assert!(is_mchub_session(
            Some("McHub"),
            Some("Browser"),
            Some("dev-1")
        ));
        assert!(is_mchub_session(
            Some("mchub web"),
            Some("Browser"),
            Some("dev-1")
        ));
        assert!(is_mchub_session(
            Some("Other"),
            Some("McHub Web"),
            Some("dev-1")
        ));
        assert!(is_mchub_session(
            Some("Other"),
            Some("TV"),
            Some("MCHUB-abc123")
        ));
        assert!(!is_mchub_session(
            Some("Jellyfin Android TV"),
            Some("Living Room TV"),
            Some("android-tv-1")
        ));
        // Multi-byte UTF-8 prefix does not panic
        assert!(!is_mchub_session(
            Some("TV"),
            Some("TV"),
            Some("日本語device")
        ));
    }

    #[test]
    fn filter_excludes_non_controllable_other_users_and_mchub() {
        let caller = "88888888888888888888888888888888";
        let sessions = vec![
            JfRemoteSessionDto {
                id: "valid-tv".into(),
                user_id: Some(caller.into()),
                client: Some("Jellyfin Android TV".into()),
                device_name: Some("Living Room".into()),
                device_id: Some("tv-1".into()),
                supports_remote_control: true,
                playable_media_types: vec!["Video".into()],
                ..Default::default()
            },
            JfRemoteSessionDto {
                id: "other-user-tv".into(),
                user_id: Some("667d0952f48841058982a6d122c5f108".into()),
                client: Some("Jellyfin Android TV".into()),
                device_name: Some("Alice TV".into()),
                device_id: Some("tv-2".into()),
                supports_remote_control: true,
                ..Default::default()
            },
            JfRemoteSessionDto {
                id: "no-remote".into(),
                user_id: Some(caller.into()),
                client: Some("Infuse".into()),
                device_name: Some("Apple TV".into()),
                device_id: Some("atv-1".into()),
                supports_remote_control: false,
                ..Default::default()
            },
            JfRemoteSessionDto {
                id: "mchub-self".into(),
                user_id: Some(caller.into()),
                client: Some("McHub".into()),
                device_name: Some("McHub Web".into()),
                device_id: Some("mchub-99".into()),
                supports_remote_control: true,
                ..Default::default()
            },
            JfRemoteSessionDto {
                id: "../bad".into(),
                user_id: Some(caller.into()),
                client: Some("Jellyfin TV".into()),
                device_name: Some("Bad".into()),
                device_id: Some("tv-3".into()),
                supports_remote_control: true,
                ..Default::default()
            },
        ];
        let filtered = filter_owned_controllable_sessions(sessions, caller);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].session_id, "valid-tv");
    }
}
