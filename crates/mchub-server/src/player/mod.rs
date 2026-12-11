//! Server-side endpoints, capability-scoped stream registry, Jellyfin 12.4 `DeviceProfile`
//! builder, HLS allowlist/rewriter, media proxies, and embedded demo playback for McHub's
//! native video player (`/api/hub/media/...`).

pub mod demo;
pub mod hls;
pub mod jf;
pub mod profile;
pub mod proxy;
pub mod registry;

use crate::auth::{self, AuthUser, OptionalConnectInfo};
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use mchub_models::{
    is_safe_media_id, PlaybackEventKind, PlaybackEventRequest, PlaybackEventResponse,
    PlaybackServerStats, PlaybackSession, PlaybackStartRequest, PlayerItemResponse,
    PLAYER_HANDLE_IDLE_TIMEOUT_SECS,
};
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;

pub use registry::{MediaConcurrencyGuard, PlayerRegistry};

/// Maximum accepted request body size for `POST .../playback/{handle}/events`.
pub const MAX_EVENT_BODY_BYTES: usize = 4 * 1024;

/// Maximum per-user idle lifetime before the background reaper retires a stream handle.
pub const DEFAULT_HANDLE_IDLE_TIMEOUT: Duration =
    Duration::from_secs(PLAYER_HANDLE_IDLE_TIMEOUT_SECS);

pub fn is_demo_mode(state: &AppState) -> bool {
    state.config.demo_mode && state.config.jellyfin_url.is_none()
}

pub fn not_playable(msg: impl Into<String>) -> ApiError {
    ApiError::with_code(StatusCode::NOT_FOUND, "not_playable", msg)
}

pub fn not_allowed(msg: impl Into<String>) -> ApiError {
    ApiError::with_code(StatusCode::FORBIDDEN, "not_allowed", msg)
}

pub fn no_compatible_stream(msg: impl Into<String>) -> ApiError {
    ApiError::with_code(
        StatusCode::UNPROCESSABLE_ENTITY,
        "no_compatible_stream",
        msg,
    )
}

pub fn rate_limited(msg: impl Into<String>) -> ApiError {
    ApiError::with_code(StatusCode::TOO_MANY_REQUESTS, "rate_limited", msg)
}

pub fn too_many_requests(msg: impl Into<String>) -> ApiError {
    ApiError::with_code(StatusCode::TOO_MANY_REQUESTS, "too_many_requests", msg)
}

pub fn handle_expired() -> ApiError {
    ApiError::with_code(
        StatusCode::NOT_FOUND,
        "handle_expired",
        "Playback handle is expired or unavailable",
    )
}

pub fn bad_gateway(msg: impl Into<String>) -> ApiError {
    ApiError::with_code(StatusCode::BAD_GATEWAY, "bad_gateway", msg)
}

pub fn service_unavailable(msg: impl Into<String>) -> ApiError {
    ApiError::with_code(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable", msg)
}

fn validate_item_id(item_id: &str) -> ApiResult<()> {
    if !is_safe_media_id(item_id) {
        return Err(ApiError::BadRequest("Invalid media item ID".into()));
    }
    Ok(())
}

/// Native-player sub-router merged into `crate::media::router()` under `/api/hub`.
/// Every path matches `mchub_models::player_paths`.
pub fn router() -> Router<Arc<AppState>> {
    let events_route = Router::new()
        .route(
            "/media/{item_id}/playback/{handle}/events",
            post(playback_events_handler),
        )
        .layer(DefaultBodyLimit::max(MAX_EVENT_BODY_BYTES));

    Router::new()
        .route("/media/bitrate-test", get(bitrate_test_handler))
        .route("/media/{item_id}/player", get(player_item_handler))
        .route("/media/{item_id}/playback", post(playback_start_handler))
        .route(
            "/media/{item_id}/playback/{handle}/stats",
            get(playback_stats_handler),
        )
        .route(
            "/media/{item_id}/stream/{handle}/direct",
            get(stream_direct_handler).head(stream_direct_handler),
        )
        .route(
            "/media/{item_id}/stream/{handle}/hls/{*path}",
            get(stream_hls_handler),
        )
        .route(
            "/media/{item_id}/subtitles/{handle}/{index}/{file}",
            get(subtitle_handler),
        )
        .route(
            "/media/{item_id}/attachments/{handle}/{index}",
            get(attachment_handler),
        )
        .route(
            "/media/{item_id}/trickplay/{width}/{file}",
            get(trickplay_handler),
        )
        .route(
            "/media/{item_id}/chapters/{index}/image",
            get(chapter_image_handler),
        )
        .merge(events_route)
}

/// Retires handles that have been idle longer than [`DEFAULT_HANDLE_IDLE_TIMEOUT`], reporting
/// `Stopped` and closing any open live streams on Jellyfin.
pub async fn reap_idle_handles(state: &AppState) -> usize {
    reap_idle_handles_with_timeout(state, DEFAULT_HANDLE_IDLE_TIMEOUT).await
}

/// Variant of [`reap_idle_handles`] accepting a custom timeout (used by integration tests).
pub async fn reap_idle_handles_with_timeout(state: &AppState, idle_timeout: Duration) -> usize {
    let expired = state.player.drain_idle(idle_timeout);
    let count = expired.len();
    for handle in expired {
        jf::report_stopped_and_close(state, &handle, false).await;
    }
    count
}

/// Stops and drops every native-player handle bound to `session_token_hash`.
/// Call before revoking the Jellyfin session token on logout so `Stopped` is accepted upstream.
pub async fn stop_session_handles(state: &AppState, session_token_hash: &str) {
    let handles = state.player.drain_session(session_token_hash);
    for handle in handles {
        jf::report_stopped_and_close(state, &handle, false).await;
    }
}

/// Stops and drops every native-player handle belonging to `user_id` and clears cached playback
/// snapshots (used on account suspension and deletion).
pub async fn stop_user_handles(state: &AppState, user_id: &str) {
    let handles = state.player.drain_user(user_id);
    for handle in handles {
        jf::report_stopped_and_close(state, &handle, false).await;
    }
}

async fn player_item_handler(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(item_id): Path<String>,
) -> ApiResult<Json<PlayerItemResponse>> {
    validate_item_id(&item_id)?;
    let resp = if is_demo_mode(&state) {
        demo::player_item(&item_id, state.config.effective_jellyfin_public_url())?
    } else {
        jf::fetch_player_item(&state, &auth, &item_id).await?
    };
    Ok(Json(resp))
}

async fn playback_start_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: OptionalConnectInfo,
    auth: AuthUser,
    Path(item_id): Path<String>,
    Json(req): Json<PlaybackStartRequest>,
) -> ApiResult<Json<PlaybackSession>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    validate_item_id(&item_id)?;
    if let Err(retry_secs) = state
        .player_playback_limiter
        .check_and_record(&auth.session.user.id)
    {
        return Err(rate_limited(format!(
            "Too many playback requests. Wait {retry_secs}s and try again."
        )));
    }

    let session = if is_demo_mode(&state) {
        demo::start_playback(&state, &auth, &item_id, &req)?
    } else {
        jf::start_playback(&state, &auth, &item_id, &req).await?
    };
    Ok(Json(session))
}

async fn playback_events_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: OptionalConnectInfo,
    auth: AuthUser,
    Path((item_id, handle_id)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult<Json<PlaybackEventResponse>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    validate_item_id(&item_id)?;
    if body.len() > MAX_EVENT_BODY_BYTES {
        return Err(ApiError::PayloadTooLarge(
            "Playback event payload exceeds 4 KiB".into(),
        ));
    }
    if let Err(retry_secs) = state
        .player_events_limiter
        .check_and_record(&auth.session.user.id)
    {
        return Err(rate_limited(format!(
            "Too many playback events. Wait {retry_secs}s and try again."
        )));
    }

    // Accept any Content-Type (navigator.sendBeacon commonly transmits text/plain).
    let req: PlaybackEventRequest = serde_json::from_slice(&body)
        .map_err(|_| ApiError::BadRequest("Invalid playback event JSON".into()))?;

    if !registry::is_valid_handle(&handle_id) {
        return if req.kind == PlaybackEventKind::Stop {
            Ok(Json(PlaybackEventResponse {
                ok: true,
                handle_alive: false,
            }))
        } else {
            Err(handle_expired())
        };
    }

    let resp = jf::handle_event(&state, &auth, &item_id, &handle_id, &req).await?;
    Ok(Json(resp))
}

async fn playback_stats_handler(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path((item_id, handle_id)): Path<(String, String)>,
) -> ApiResult<Json<PlaybackServerStats>> {
    validate_item_id(&item_id)?;
    if let Err(retry_secs) = state
        .player_stats_limiter
        .check_and_record(&auth.session.user.id)
    {
        return Err(rate_limited(format!(
            "Too many playback stats requests. Wait {retry_secs}s and try again."
        )));
    }

    let handle = state
        .player
        .get_and_touch(
            &handle_id,
            &auth.session.token_hash,
            &auth.session.user.id,
            &item_id,
        )
        .ok_or_else(handle_expired)?;

    if handle.is_demo {
        return Ok(Json(PlaybackServerStats {
            play_method: handle.play_method,
            transcoding: None,
        }));
    }

    let stats = jf::fetch_stats(&state, &handle).await?;
    Ok(Json(stats))
}

async fn stream_direct_handler(
    State(state): State<Arc<AppState>>,
    method: Method,
    headers: HeaderMap,
    auth: AuthUser,
    Path((item_id, handle_id)): Path<(String, String)>,
) -> ApiResult<Response> {
    validate_item_id(&item_id)?;
    let handle = state
        .player
        .get_and_touch(
            &handle_id,
            &auth.session.token_hash,
            &auth.session.user.id,
            &item_id,
        )
        .ok_or_else(handle_expired)?;

    let head_only = method == Method::HEAD;
    if handle.is_demo {
        return demo::serve_direct(&headers, head_only);
    }
    proxy::proxy_direct(&state, &handle, &headers, head_only).await
}

async fn stream_hls_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
    auth: AuthUser,
    Path((item_id, handle_id, path)): Path<(String, String, String)>,
) -> ApiResult<Response> {
    validate_item_id(&item_id)?;
    let handle = state
        .player
        .get_and_touch(
            &handle_id,
            &auth.session.token_hash,
            &auth.session.user.id,
            &item_id,
        )
        .ok_or_else(handle_expired)?;

    if handle.is_demo {
        return Err(ApiError::NotFound(
            "HLS stream is not used in demo mode".into(),
        ));
    }
    proxy::proxy_hls(&state, &handle, &path, uri.query(), &headers).await
}

async fn subtitle_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    auth: AuthUser,
    Path((item_id, handle_id, index, file)): Path<(String, String, i32, String)>,
) -> ApiResult<Response> {
    let Some(ext) = file.strip_prefix("stream.") else {
        return Err(ApiError::NotFound("Subtitle resource not found".into()));
    };
    validate_item_id(&item_id)?;
    let handle = state
        .player
        .get_and_touch(
            &handle_id,
            &auth.session.token_hash,
            &auth.session.user.id,
            &item_id,
        )
        .ok_or_else(handle_expired)?;

    if handle.is_demo {
        return demo::serve_subtitle(index, ext);
    }
    proxy::proxy_subtitle(&state, &handle, index, ext, &headers).await
}

async fn attachment_handler(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path((item_id, handle_id, index)): Path<(String, String, i32)>,
) -> ApiResult<Response> {
    validate_item_id(&item_id)?;
    let handle = state
        .player
        .get_and_touch(
            &handle_id,
            &auth.session.token_hash,
            &auth.session.user.id,
            &item_id,
        )
        .ok_or_else(handle_expired)?;

    if handle.is_demo {
        return Err(ApiError::NotFound(
            "Font attachment not found in demo mode".into(),
        ));
    }
    proxy::proxy_attachment(&state, &handle, index).await
}

#[derive(Deserialize)]
struct TrickplayQuery {
    #[serde(default)]
    msid: Option<String>,
}

async fn trickplay_handler(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path((item_id, width, file)): Path<(String, u32, String)>,
    Query(query): Query<TrickplayQuery>,
) -> ApiResult<Response> {
    let Some(index_str) = file.strip_suffix(".jpg") else {
        return Err(ApiError::NotFound("Trickplay sheet not found".into()));
    };
    if index_str.is_empty() || !index_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ApiError::NotFound("Trickplay sheet not found".into()));
    }
    let index: u32 = index_str
        .parse()
        .map_err(|_| ApiError::BadRequest("Trickplay tile index out of allowed range".into()))?;
    validate_item_id(&item_id)?;
    if let Some(ref msid) = query.msid {
        if !msid.is_empty() && !is_safe_media_id(msid) {
            return Err(ApiError::BadRequest("Invalid media source ID".into()));
        }
    }
    if is_demo_mode(&state) {
        return demo::serve_trickplay(&item_id, width, index);
    }
    proxy::proxy_trickplay(&state, &auth, &item_id, width, index, query.msid.as_deref()).await
}

async fn chapter_image_handler(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path((item_id, index)): Path<(String, u32)>,
) -> ApiResult<Response> {
    validate_item_id(&item_id)?;
    if is_demo_mode(&state) {
        return Err(ApiError::NotFound(
            "Chapter images are not included in demo mode".into(),
        ));
    }
    proxy::proxy_chapter_image(&state, &auth, &item_id, index).await
}

#[derive(Deserialize)]
struct BitrateTestQuery {
    #[serde(default)]
    size: Option<u64>,
}

async fn bitrate_test_handler(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Query(query): Query<BitrateTestQuery>,
) -> ApiResult<Response> {
    if let Err(retry_secs) = state
        .player_bitrate_limiter
        .check_and_record(&auth.session.user.id)
    {
        return Err(rate_limited(format!(
            "Too many bitrate test requests. Wait {retry_secs}s and try again."
        )));
    }
    proxy::bitrate_test_response(query.size)
}
