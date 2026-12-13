//! Server-side endpoints, capability-scoped stream registry, Jellyfin 12.4 `DeviceProfile`
//! builder, HLS allowlist/rewriter, media proxies, and embedded demo playback for McHub's
//! native video player (`/api/hub/media/...`).

pub mod demo;
pub mod hls;
pub mod jf;
pub mod profile;
pub mod proxy;
pub mod registry;
pub mod remote;
pub mod subtitle_search;

use crate::auth::{self, AuthUser, MaybeCsrfVerified, OptionalConnectInfo};
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::rejection::{BytesRejection, JsonRejection};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use futures::StreamExt;
use mchub_models::{
    is_safe_media_id, PlaybackEventKind, PlaybackEventRequest, PlaybackEventResponse,
    PlaybackServerStats, PlaybackSession, PlaybackStartRequest, PlayerItemResponse,
    PLAYER_HANDLE_IDLE_TIMEOUT_SECS,
};
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;

pub use registry::{MediaConcurrencyGuard, PlayerRegistry, StreamHandle};

/// Maximum accepted request body size for `POST .../playback`.
pub const MAX_PLAYBACK_START_BODY_BYTES: usize = 32 * 1024;
/// Maximum accepted request body size for `POST .../playback/{handle}/events`.
pub const MAX_EVENT_BODY_BYTES: usize = 4 * 1024;

/// Jellyfin session credentials whose best-effort `/Sessions/Logout` notification is dispatched
/// strictly after drained player handles finish sending `/Sessions/Playing/Stopped`.
pub struct DeferredJfLogout {
    pub token: String,
    pub device_id: String,
}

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
    let playback_start_route = Router::new()
        .route("/media/{item_id}/playback", post(playback_start_handler))
        .layer(DefaultBodyLimit::max(MAX_PLAYBACK_START_BODY_BYTES));

    let events_route = Router::new()
        .route(
            "/media/{item_id}/playback/{handle}/events",
            post(playback_events_handler),
        )
        .layer(DefaultBodyLimit::max(MAX_EVENT_BODY_BYTES));

    Router::new()
        .route("/media/bitrate-test", get(bitrate_test_handler))
        .route("/media/{item_id}/player", get(player_item_handler))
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
        .merge(playback_start_route)
        .merge(events_route)
        .merge(remote::router())
        .merge(subtitle_search::router())
}

/// Synchronously drains (and cancels) handles idle longer than [`DEFAULT_HANDLE_IDLE_TIMEOUT`],
/// spawning their upstream `Stopped` notifications onto the current Tokio runtime so callers such
/// as the background pruner loop never block on Jellyfin.
pub fn spawn_reap_idle_handles(state: &AppState) -> usize {
    let expired = state.player.drain_idle(DEFAULT_HANDLE_IDLE_TIMEOUT);
    let count = expired.len();
    spawn_teardown(state, expired);
    count
}

/// Spawns best-effort upstream teardown for already-drained handles using an owned
/// [`jf::TeardownCtx`]. Safe to call from synchronous `spawn_blocking` contexts.
pub fn spawn_teardown(state: &AppState, handles: Vec<Arc<StreamHandle>>) {
    spawn_teardown_then_logout(state, handles, Vec::new());
}

/// Spawns a single background task that stops `handles` (bounded concurrency 8, 5 s timeout per
/// request) and only afterwards fires best-effort Jellyfin `/Sessions/Logout` notifications so
/// `Stopped` reaches Jellyfin before the session token is revoked, without stalling HTTP responses.
pub fn spawn_teardown_then_logout(
    state: &AppState,
    handles: Vec<Arc<StreamHandle>>,
    logouts: Vec<DeferredJfLogout>,
) {
    if handles.is_empty() && logouts.is_empty() {
        return;
    }
    let ctx = jf::TeardownCtx::from_state(state);
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        rt.spawn(async move {
            if !handles.is_empty() {
                jf::stop_handles_batch(&ctx, handles, false).await;
            }
            if !logouts.is_empty() {
                futures::stream::iter(logouts)
                    .for_each_concurrent(jf::TEARDOWN_CONCURRENCY, |entry| {
                        let ctx = ctx.clone();
                        async move {
                            crate::jellyfin::notify_logout_with_timeout(
                                &ctx.http,
                                ctx.base.as_deref(),
                                &entry.token,
                                &entry.device_id,
                                jf::TEARDOWN_REQUEST_TIMEOUT,
                            )
                            .await;
                        }
                    })
                    .await;
            }
        });
    }
}

/// Retires handles that have been idle longer than [`DEFAULT_HANDLE_IDLE_TIMEOUT`], reporting
/// `Stopped` upstream (falling back to `/LiveStreams/Close` on failure).
pub async fn reap_idle_handles(state: &AppState) -> usize {
    reap_idle_handles_with_timeout(state, DEFAULT_HANDLE_IDLE_TIMEOUT).await
}

/// Variant of [`reap_idle_handles`] accepting a custom timeout (used by integration tests).
pub async fn reap_idle_handles_with_timeout(state: &AppState, idle_timeout: Duration) -> usize {
    let expired = state.player.drain_idle(idle_timeout);
    let count = expired.len();
    let ctx = jf::TeardownCtx::from_state(state);
    jf::stop_handles_batch(&ctx, expired, false).await;
    count
}

/// Stops and drops every native-player handle bound to `session_token_hash`.
/// Call before revoking the Jellyfin session token on logout so `Stopped` is accepted upstream.
pub async fn stop_session_handles(state: &AppState, session_token_hash: &str) {
    let handles = state.player.drain_session(session_token_hash);
    let ctx = jf::TeardownCtx::from_state(state);
    jf::stop_handles_batch(&ctx, handles, false).await;
}

/// Stops and drops every native-player handle belonging to `user_id` and clears cached playback
/// snapshots (used on account suspension and deletion).
pub async fn stop_user_handles(state: &AppState, user_id: &str) {
    let handles = state.player.drain_user(user_id);
    let ctx = jf::TeardownCtx::from_state(state);
    jf::stop_handles_batch(&ctx, handles, false).await;
}

/// Admin-initiated termination of a single active native-player stream handle by its opaque
/// admin handle ID. Cancels any in-flight proxy streams immediately, reports `Stopped` upstream
/// via a detached bounded task, and returns safe metadata about the terminated handle.
pub async fn admin_stop_handle(
    state: &AppState,
    admin_handle_id: &str,
) -> Option<registry::StoppedHandleSummary> {
    let removed = state.player.remove_by_admin_id(admin_handle_id)?;
    let summary = registry::StoppedHandleSummary {
        user_id: removed.user_id.clone(),
        item_id: removed.item_id.clone(),
        media_title: removed.media_title.clone(),
        play_method: removed.play_method,
        is_live: removed.is_live,
    };
    jf::report_stopped_and_close_detached(state, removed, false).await;
    Some(summary)
}

fn record_stage_err<T>(state: &AppState, stage: &'static str, res: ApiResult<T>) -> ApiResult<T> {
    if let Err(ref err) = res {
        state.metrics.record_player_error(stage, err.code());
    }
    res
}

async fn player_item_handler(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(item_id): Path<String>,
) -> ApiResult<Json<PlayerItemResponse>> {
    validate_item_id(&item_id)?;
    if let Err(retry_secs) = state
        .player_item_limiter
        .check_and_record(&auth.session.user.id)
    {
        return Err(rate_limited(format!(
            "Too many player metadata requests. Wait {retry_secs}s and try again."
        )));
    }
    let resp = if is_demo_mode(&state) {
        demo::player_item(&item_id, state.config.effective_jellyfin_public_url())?
    } else {
        jf::fetch_player_item(&state, &auth, &item_id).await?
    };
    Ok(Json(resp))
}

#[derive(Deserialize)]
#[serde(default)]
struct RawPlaybackEvent {
    kind: PlaybackEventKind,
    position_ticks: Option<i64>,
    is_paused: Option<bool>,
    is_muted: bool,
    volume_level: u8,
    audio_stream_index: Option<i32>,
    subtitle_stream_index: Option<i32>,
    playback_rate: f32,
    failed: bool,
}

impl Default for RawPlaybackEvent {
    fn default() -> Self {
        Self {
            kind: PlaybackEventKind::Progress,
            position_ticks: None,
            is_paused: None,
            is_muted: false,
            volume_level: 100,
            audio_stream_index: None,
            subtitle_stream_index: None,
            playback_rate: 1.0,
            failed: false,
        }
    }
}

async fn playback_start_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: OptionalConnectInfo,
    csrf: MaybeCsrfVerified,
    auth: AuthUser,
    Path(item_id): Path<String>,
    payload: Result<Json<PlaybackStartRequest>, JsonRejection>,
) -> ApiResult<Json<PlaybackSession>> {
    if !csrf.0 {
        auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    }
    let res = playback_start_inner(&state, auth, item_id, payload).await;
    match &res {
        Ok(_) => state.metrics.record_player_negotiation(true),
        Err(err) => {
            state.metrics.record_player_negotiation(false);
            state.metrics.record_player_error("negotiate", err.code());
        }
    }
    res
}

async fn playback_start_inner(
    state: &Arc<AppState>,
    auth: AuthUser,
    item_id: String,
    payload: Result<Json<PlaybackStartRequest>, JsonRejection>,
) -> ApiResult<Json<PlaybackSession>> {
    validate_item_id(&item_id)?;
    let Json(req) = match payload {
        Ok(json) => json,
        Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return Err(ApiError::PayloadTooLarge(
                "Playback request payload exceeds 32 KiB".into(),
            ));
        }
        Err(rejection) => {
            return Err(ApiError::with_code(
                rejection.status(),
                "bad_request",
                "Invalid playback request JSON",
            ));
        }
    };
    if let Err(retry_secs) = state
        .player_playback_limiter
        .check_and_record(&auth.session.user.id)
    {
        return Err(rate_limited(format!(
            "Too many playback requests. Wait {retry_secs}s and try again."
        )));
    }

    let session = if is_demo_mode(state) {
        demo::start_playback(state, &auth, &item_id, &req)?
    } else {
        jf::start_playback(Arc::clone(state), auth, item_id, req).await?
    };
    Ok(Json(session))
}

async fn playback_events_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: OptionalConnectInfo,
    csrf: MaybeCsrfVerified,
    auth: AuthUser,
    Path((item_id, handle_id)): Path<(String, String)>,
    body: Result<Bytes, BytesRejection>,
) -> ApiResult<Json<PlaybackEventResponse>> {
    if !csrf.0 {
        auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    }
    let res = playback_events_inner(&state, auth, item_id, handle_id, body).await;
    record_stage_err(&state, "events", res)
}

async fn playback_events_inner(
    state: &AppState,
    auth: AuthUser,
    item_id: String,
    handle_id: String,
    body: Result<Bytes, BytesRejection>,
) -> ApiResult<Json<PlaybackEventResponse>> {
    validate_item_id(&item_id)?;
    let body = match body {
        Ok(b) => b,
        Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return Err(ApiError::PayloadTooLarge(
                "Playback event payload exceeds 4 KiB".into(),
            ));
        }
        Err(_) => {
            return Err(ApiError::BadRequest(
                "Failed to read playback event body".into(),
            ));
        }
    };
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
    // Deserialize directly into RawPlaybackEvent in a single pass so omitted position_ticks /
    // is_paused preserve stored handle telemetry without allocating a serde_json::Value tree.
    let raw: RawPlaybackEvent = serde_json::from_slice(&body)
        .map_err(|_| ApiError::BadRequest("Invalid playback event JSON".into()))?;
    let position_override = raw.position_ticks;
    let paused_override = raw.is_paused;
    let req = PlaybackEventRequest {
        kind: raw.kind,
        position_ticks: raw.position_ticks.unwrap_or(0),
        is_paused: raw.is_paused.unwrap_or(false),
        is_muted: raw.is_muted,
        volume_level: raw.volume_level,
        audio_stream_index: raw.audio_stream_index,
        subtitle_stream_index: raw.subtitle_stream_index,
        playback_rate: raw.playback_rate,
        failed: raw.failed,
    };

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

    let resp = jf::handle_event(
        state,
        &auth,
        &item_id,
        &handle_id,
        &req,
        position_override,
        paused_override,
    )
    .await?;
    Ok(Json(resp))
}

async fn playback_stats_handler(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path((item_id, handle_id)): Path<(String, String)>,
) -> ApiResult<Json<PlaybackServerStats>> {
    let res = playback_stats_inner(&state, &auth, &item_id, &handle_id).await;
    record_stage_err(&state, "stats", res)
}

async fn playback_stats_inner(
    state: &AppState,
    auth: &AuthUser,
    item_id: &str,
    handle_id: &str,
) -> ApiResult<Json<PlaybackServerStats>> {
    validate_item_id(item_id)?;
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
            handle_id,
            &auth.session.token_hash,
            &auth.session.user.id,
            item_id,
        )
        .ok_or_else(handle_expired)?;

    if handle.is_demo {
        return Ok(Json(PlaybackServerStats {
            play_method: handle.play_method,
            transcoding: None,
        }));
    }

    let stats = jf::fetch_stats(state, &handle).await?;
    Ok(Json(stats))
}

async fn stream_direct_handler(
    State(state): State<Arc<AppState>>,
    method: Method,
    headers: HeaderMap,
    auth: AuthUser,
    Path((item_id, handle_id)): Path<(String, String)>,
) -> ApiResult<Response> {
    let res = stream_direct_inner(&state, method, &headers, &auth, &item_id, &handle_id).await;
    record_stage_err(&state, "direct_stream", res)
}

async fn stream_direct_inner(
    state: &AppState,
    method: Method,
    headers: &HeaderMap,
    auth: &AuthUser,
    item_id: &str,
    handle_id: &str,
) -> ApiResult<Response> {
    validate_item_id(item_id)?;
    let handle = state
        .player
        .get_and_touch(
            handle_id,
            &auth.session.token_hash,
            &auth.session.user.id,
            item_id,
        )
        .ok_or_else(handle_expired)?;

    let head_only = method == Method::HEAD;
    if handle.is_demo {
        return demo::serve_direct(headers, head_only);
    }
    proxy::proxy_direct(state, &handle, headers, head_only).await
}

async fn stream_hls_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
    auth: AuthUser,
    Path((item_id, handle_id, path)): Path<(String, String, String)>,
) -> ApiResult<Response> {
    let res = stream_hls_inner(
        &state,
        &headers,
        uri.query(),
        &auth,
        &item_id,
        &handle_id,
        &path,
    )
    .await;
    record_stage_err(&state, "hls_stream", res)
}

async fn stream_hls_inner(
    state: &AppState,
    headers: &HeaderMap,
    raw_query: Option<&str>,
    auth: &AuthUser,
    item_id: &str,
    handle_id: &str,
    path: &str,
) -> ApiResult<Response> {
    validate_item_id(item_id)?;
    let handle = state
        .player
        .get_and_touch(
            handle_id,
            &auth.session.token_hash,
            &auth.session.user.id,
            item_id,
        )
        .ok_or_else(handle_expired)?;

    if handle.is_demo {
        return Err(ApiError::NotFound(
            "HLS stream is not used in demo mode".into(),
        ));
    }
    proxy::proxy_hls(state, &handle, path, raw_query, headers).await
}

async fn subtitle_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    auth: AuthUser,
    Path((item_id, handle_id, index, file)): Path<(String, String, i32, String)>,
) -> ApiResult<Response> {
    let res = subtitle_inner(&state, &headers, &auth, &item_id, &handle_id, index, &file).await;
    record_stage_err(&state, "subtitles", res)
}

async fn subtitle_inner(
    state: &AppState,
    headers: &HeaderMap,
    auth: &AuthUser,
    item_id: &str,
    handle_id: &str,
    index: i32,
    file: &str,
) -> ApiResult<Response> {
    let Some(ext) = file.strip_prefix("stream.") else {
        return Err(ApiError::NotFound("Subtitle resource not found".into()));
    };
    validate_item_id(item_id)?;
    let handle = state
        .player
        .get_and_touch(
            handle_id,
            &auth.session.token_hash,
            &auth.session.user.id,
            item_id,
        )
        .ok_or_else(handle_expired)?;

    if handle.is_demo {
        return demo::serve_subtitle(index, ext);
    }
    proxy::proxy_subtitle(state, &handle, index, ext, headers).await
}

async fn attachment_handler(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path((item_id, handle_id, index)): Path<(String, String, i32)>,
) -> ApiResult<Response> {
    let res = attachment_inner(&state, &auth, &item_id, &handle_id, index).await;
    record_stage_err(&state, "attachments", res)
}

async fn attachment_inner(
    state: &AppState,
    auth: &AuthUser,
    item_id: &str,
    handle_id: &str,
    index: i32,
) -> ApiResult<Response> {
    validate_item_id(item_id)?;
    let handle = state
        .player
        .get_and_touch(
            handle_id,
            &auth.session.token_hash,
            &auth.session.user.id,
            item_id,
        )
        .ok_or_else(handle_expired)?;

    if handle.is_demo {
        return Err(ApiError::NotFound(
            "Font attachment not found in demo mode".into(),
        ));
    }
    proxy::proxy_attachment(state, &handle, index).await
}

#[derive(Deserialize)]
struct TrickplayQuery {
    #[serde(default)]
    msid: Option<String>,
}

async fn trickplay_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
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
        if !msid.is_empty() && !proxy::is_safe_msid_segment(msid) {
            return Err(ApiError::BadRequest("Invalid media source ID".into()));
        }
    }
    if is_demo_mode(&state) {
        return demo::serve_trickplay(&item_id, width, index);
    }
    proxy::proxy_trickplay(
        &state,
        &auth,
        &item_id,
        width,
        index,
        query.msid.as_deref(),
        &headers,
    )
    .await
}

async fn chapter_image_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    auth: AuthUser,
    Path((item_id, index)): Path<(String, u32)>,
) -> ApiResult<Response> {
    validate_item_id(&item_id)?;
    if is_demo_mode(&state) {
        return Err(ApiError::NotFound(
            "Chapter images are not included in demo mode".into(),
        ));
    }
    proxy::proxy_chapter_image(&state, &auth, &item_id, index, &headers).await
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
