use crate::auth::{self, AuthUser};
use crate::error::{ApiError, ApiResult};
use crate::jellyfin;
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use mchub_models::{
    MediaHomeResponse, MediaItem, MediaKind, MediaSearchResponse, QuickConnectAuthorizeRequest,
    QuickConnectAuthorizeResponse, QuickConnectStatus, UpcomingDrop, MAX_SEARCH_QUERY_CHARS,
};
use serde::Deserialize;
use std::sync::Arc;

#[derive(Deserialize)]
struct SearchParams {
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct ImageParams {
    #[serde(default)]
    max_width: Option<u32>,
    #[serde(default)]
    kind: Option<String>,
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/media/home", get(home_handler))
        .route("/media/search", get(search_handler))
        .route("/media/live", get(live_handler))
        .route("/media/upcoming", get(upcoming_handler))
        .route("/media/image/{item_id}", get(item_image_handler))
        .route("/users/{user_id}/avatar", get(user_avatar_handler))
        .route("/jellyfin/quick-connect/status", get(qc_status_handler))
        .route(
            "/jellyfin/quick-connect/authorize",
            post(qc_authorize_handler),
        )
        .merge(crate::library::router())
        .merge(crate::player::router())
}

async fn home_handler(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
) -> ApiResult<Json<MediaHomeResponse>> {
    let data = jellyfin::fetch_home(&state, &auth).await?;
    Ok(Json(data))
}

async fn search_handler(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Query(params): Query<SearchParams>,
) -> ApiResult<Json<MediaSearchResponse>> {
    let query = params.q.unwrap_or_default();
    if query.chars().count() > MAX_SEARCH_QUERY_CHARS {
        return Err(ApiError::BadRequest(format!(
            "Search query exceeds {MAX_SEARCH_QUERY_CHARS} characters"
        )));
    }
    let kind = match params
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|s| !MediaKind::is_all_filter(s))
    {
        Some(raw) => Some(
            MediaKind::parse(raw)
                .ok_or_else(|| ApiError::BadRequest(format!("Unknown media kind: {raw}")))?,
        ),
        None => None,
    };
    let limit = params.limit.unwrap_or(15).clamp(1, 30);
    let data = jellyfin::search_items(&state, &auth, &query, kind, limit).await?;
    Ok(Json(data))
}

async fn live_handler(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
) -> ApiResult<Json<Vec<MediaItem>>> {
    let channels = jellyfin::fetch_live_channels(&state, &auth).await?;
    Ok(Json(channels))
}

async fn item_image_handler(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(item_id): Path<String>,
    Query(params): Query<ImageParams>,
) -> ApiResult<Response> {
    jellyfin::proxy_item_image(
        &state,
        &auth,
        &item_id,
        params.max_width,
        params.kind.as_deref(),
    )
    .await
}

async fn user_avatar_handler(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(user_id): Path<String>,
) -> ApiResult<Response> {
    jellyfin::proxy_user_avatar(&state, &auth, &user_id).await
}

async fn upcoming_handler(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
) -> ApiResult<Json<Vec<UpcomingDrop>>> {
    let items = crate::upcoming::fetch_upcoming_drops(&state, &auth).await;
    Ok(Json(items))
}

async fn qc_status_handler(
    State(state): State<Arc<AppState>>,
    _auth: AuthUser,
) -> ApiResult<Json<QuickConnectStatus>> {
    let status = jellyfin::quick_connect_status(&state).await?;
    Ok(Json(status))
}

async fn qc_authorize_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    auth: AuthUser,
    Json(req): Json<QuickConnectAuthorizeRequest>,
) -> ApiResult<Json<QuickConnectAuthorizeResponse>> {
    let peer = remote.0;
    auth::verify_csrf_origin_for_peer(&state.config, &headers, peer)?;

    let ip = auth::client_ip_key(&state.config, &headers, peer);
    if let Err(retry_secs) = state
        .quick_connect_limiter
        .check_and_record(&ip, &auth.session.user.id)
    {
        return Err(ApiError::TooManyRequests(format!(
            "Too many Quick Connect attempts. Wait {retry_secs}s and try again."
        )));
    }

    let res = jellyfin::authorize_quick_connect(&state, &auth, &req.code).await?;
    Ok(Json(res))
}
