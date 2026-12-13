//! Native McHub Requests backend (`/api/hub/requests/*`).
//!
//! Proxies Seerr v3+ `/api/v1/*` APIs using each viewer's encrypted server-side cookie jar
//! (`sessions.seerr_cookies_enc`), verifies Jellyfin item access before linking `/watch/{id}`,
//! caches only strictly user-agnostic static metadata globally, and serves a stateful
//! in-memory demo store when `MCHUB_DEMO_MODE=true` without an external Seerr server.

pub mod cache;
pub mod client;
pub mod demo;
pub mod image;
pub mod map;
pub mod upstream;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures::StreamExt;
use mchub_models::{
    is_safe_media_id, CreateMediaRequestBody, DiscoverSection, RequestBootstrapResponse,
    RequestCapabilities, RequestDeleteResponse, RequestMediaKind, RequestSeasonsSelection,
    RequestServerFeatures, RequestSummary, RequestTitleDetail, RequestsDiscoverHome,
    RequestsFilter, RequestsListResponse, RequestsPagedTitles, UserSummary, WsServerEvent,
    MAX_CREATE_REQUEST_BYTES, MAX_REQUEST_SEASONS, MAX_SEARCH_QUERY_CHARS,
};
use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::auth::{self, AuthUser, OptionalConnectInfo};
use crate::config::Config;
use crate::error::{ApiError, ApiResult};
use crate::player::MediaConcurrencyGuard;
use crate::state::{AppState, LoginRateLimiter};

use self::cache::{RequestsCache, StaticTitleMeta};
use self::client::{seerr_forbidden_error, seerr_not_connected_error, SeerrClient};
use self::demo::DemoRequestsStore;
use self::map::RequestSummaryContext;
use self::upstream::{SeerrRequestPage, SeerrRequestRecord};

const REQUESTS_PAGE_SIZE: u32 = 20;
const HYDRATE_CONCURRENCY: usize = 6;
const MAX_REQUESTER_USER_LOOKUPS: usize = 64;

/// Shared state held inside `AppState` for Native Requests caches, demo store, rate limiters,
/// and artwork download concurrency control.
#[derive(Clone)]
pub struct RequestsState {
    pub cache: RequestsCache,
    pub demo: DemoRequestsStore,
    pub read_limiter: LoginRateLimiter,
    pub search_limiter: LoginRateLimiter,
    pub write_limiter: LoginRateLimiter,
    pub image_limiter: LoginRateLimiter,
    pub image_concurrency: MediaConcurrencyGuard,
}

impl Default for RequestsState {
    fn default() -> Self {
        Self::new()
    }
}

impl RequestsState {
    pub fn new() -> Self {
        Self {
            cache: RequestsCache::new(),
            demo: DemoRequestsStore::new(),
            read_limiter: LoginRateLimiter::new(120, Duration::from_secs(60)),
            search_limiter: LoginRateLimiter::new(60, Duration::from_secs(60)),
            write_limiter: LoginRateLimiter::new(30, Duration::from_secs(60)),
            image_limiter: LoginRateLimiter::new(600, Duration::from_secs(60)),
            image_concurrency: MediaConcurrencyGuard::new(24, 192),
        }
    }

    pub fn invalidate_all(&self) {
        self.cache.invalidate_all_sessions();
    }

    pub fn invalidate_session(&self, token_hash: &str) {
        self.cache.invalidate_session(token_hash);
    }

    pub fn invalidate_title(&self, media_type: RequestMediaKind, tmdb_id: u64) {
        self.cache.invalidate_static_title(media_type, tmdb_id);
    }
}

pub fn is_demo_mode(config: &Config) -> bool {
    config.demo_mode && config.jellyseerr_url.is_none()
}

/// Sub-router mounted at `/api/hub/requests` matching `mchub_models::requests_paths`.
pub fn api_router() -> Router<Arc<AppState>> {
    let create_route = Router::new()
        .route("/", post(create_request_handler))
        .layer(DefaultBodyLimit::max(MAX_CREATE_REQUEST_BYTES));

    Router::new()
        .route("/bootstrap", get(bootstrap_handler))
        .route("/discover", get(discover_home_handler))
        .route("/discover/{section}", get(discover_section_handler))
        .route("/search", get(search_handler))
        .route("/title/{media_type}/{tmdb_id}", get(title_detail_handler))
        .route("/mine", get(my_requests_handler))
        .route("/queue", get(queue_handler))
        .route("/{id}", delete(delete_request_handler))
        .route("/{id}/approve", post(approve_request_handler))
        .route("/{id}/decline", post(decline_request_handler))
        .route("/{id}/retry", post(retry_request_handler))
        .route("/image/{size}/{file}", get(image::image_handler))
        .merge(create_route)
}

#[derive(Debug, Deserialize)]
struct PageQuery {
    #[serde(default)]
    page: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct SearchQuery {
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    page: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct ListRequestsQuery {
    #[serde(default)]
    filter: Option<String>,
    #[serde(default)]
    page: Option<u32>,
}

fn no_store_json<T: Serialize>(status: StatusCode, payload: T) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, "private, no-store")],
        Json(payload),
    )
        .into_response()
}

fn check_limiter(limiter: &LoginRateLimiter, user_id: &str, label: &str) -> ApiResult<()> {
    if let Err(retry_secs) = limiter.check_and_record(user_id) {
        return Err(ApiError::TooManyRequests(format!(
            "Too many {label} requests. Try again in {retry_secs}s."
        )));
    }
    Ok(())
}

fn parse_filter(raw: Option<&str>) -> ApiResult<RequestsFilter> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(RequestsFilter::All),
        Some(val) => RequestsFilter::parse(val)
            .ok_or_else(|| ApiError::BadRequest(format!("Unknown requests filter '{val}'."))),
    }
}

fn require_requests_ready(state: &AppState, auth: &AuthUser) -> ApiResult<()> {
    if !is_demo_mode(&state.config) && state.config.jellyseerr_url.is_none() {
        return Err(ApiError::with_code(
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
            "Requests service is not configured on this server.",
        ));
    }
    if auth.seerr_cookies.is_none() {
        return Err(seerr_not_connected_error());
    }
    Ok(())
}

fn default_kind_for_section(section: DiscoverSection) -> Option<RequestMediaKind> {
    match section {
        DiscoverSection::Trending => None,
        DiscoverSection::PopularMovies | DiscoverSection::UpcomingMovies => {
            Some(RequestMediaKind::Movie)
        }
        DiscoverSection::PopularTv | DiscoverSection::UpcomingTv => Some(RequestMediaKind::Tv),
    }
}

fn notify_requests_updated(
    state: &AppState,
    actor: &UserSummary,
    media_type: Option<RequestMediaKind>,
    tmdb_id: Option<u64>,
    request_id: Option<u64>,
) {
    let event = WsServerEvent::RequestsUpdated {
        media_type,
        tmdb_id,
        request_id,
    };
    if !actor.is_admin {
        state.chat.send_to_user(&actor.id, event.clone());
    }
    state.chat.send_to_admins(event);
}

async fn fetch_global_features(state: &AppState) -> RequestServerFeatures {
    let cached = if let Some(hit) = state.requests.cache.get_global_features() {
        hit
    } else {
        let (status_res, settings_res) = tokio::join!(
            SeerrClient::get_public_status(state),
            SeerrClient::get_public_settings(state),
        );
        let status_opt = status_res.ok();
        let settings_opt = settings_res.ok();
        let mapped = map::map_global_features(status_opt.as_ref(), settings_opt.as_ref());
        if status_opt.is_some() || settings_opt.is_some() {
            state.requests.cache.put_global_features(mapped.clone());
        }
        mapped
    };
    map::features_with_public_url(&cached, state.config.jellyseerr_public_url.clone())
}

async fn get_viewer_context(
    state: &AppState,
    auth: &AuthUser,
    client: &SeerrClient<'_>,
) -> ApiResult<(u64, RequestCapabilities)> {
    require_requests_ready(state, auth)?;
    if let Some((uid, caps)) = state
        .requests
        .cache
        .get_session_bootstrap(&auth.session.token_hash)
        .filter(|c| c.status.connected)
        .and_then(|c| c.seerr_user_id.map(|uid| (uid, c.capabilities)))
    {
        return Ok((uid, caps));
    }
    let me = client.get_me().await?;
    let caps = RequestCapabilities::from_seerr_bitmask(me.permissions);
    Ok((me.id, caps))
}

async fn load_users_by_jellyfin_ids(
    state: &AppState,
    records: &[SeerrRequestRecord],
) -> HashMap<String, UserSummary> {
    let mut ids: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for rec in records {
        let Some(jf_id) = rec
            .requested_by
            .as_ref()
            .and_then(|u| u.jellyfin_user_id.as_deref())
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        if seen.insert(jf_id.to_string()) {
            ids.push(jf_id.to_string());
            if ids.len() >= MAX_REQUESTER_USER_LOOKUPS {
                break;
            }
        }
    }
    if ids.is_empty() {
        return HashMap::new();
    }

    let db = state.db.clone();
    tokio::task::spawn_blocking(move || db.get_users_by_ids(&ids).unwrap_or_default())
        .await
        .unwrap_or_default()
}

fn record_media_key(record: &SeerrRequestRecord) -> Option<(RequestMediaKind, u64)> {
    let kind = record
        .request_type
        .as_deref()
        .and_then(RequestMediaKind::parse)
        .or_else(|| {
            record
                .media
                .as_ref()
                .and_then(|m| m.media_type.as_deref())
                .and_then(RequestMediaKind::parse)
        })?;
    let tmdb_id = record
        .media
        .as_ref()
        .and_then(|m| m.tmdb_id)
        .filter(|&id| id > 0)?;
    Some((kind, tmdb_id))
}

async fn fetch_static_title_meta(
    state: &AppState,
    client: &SeerrClient<'_>,
    media_type: RequestMediaKind,
    tmdb_id: u64,
) -> Option<StaticTitleMeta> {
    if tmdb_id == 0 {
        return None;
    }
    if let Some(hit) = state.requests.cache.get_static_title(media_type, tmdb_id) {
        return Some(hit);
    }
    let meta = match media_type {
        RequestMediaKind::Movie => client
            .get_movie(tmdb_id)
            .await
            .ok()
            .map(|d| map::extract_static_title_from_movie(&d)),
        RequestMediaKind::Tv => client
            .get_tv(tmdb_id)
            .await
            .ok()
            .map(|d| map::extract_static_title_from_tv(&d)),
    }?;
    state
        .requests
        .cache
        .put_static_title(media_type, tmdb_id, meta.clone());
    Some(meta)
}

async fn hydrate_request_list(
    state: &AppState,
    client: &SeerrClient<'_>,
    raw_page: SeerrRequestPage,
    viewer_seerr_user_id: Option<u64>,
    viewer_caps: &RequestCapabilities,
    requested_page: u32,
) -> RequestsListResponse {
    let mut meta_map: HashMap<(RequestMediaKind, u64), StaticTitleMeta> = HashMap::new();
    let mut missing: Vec<(RequestMediaKind, u64)> = Vec::new();
    let mut seen_keys: HashSet<(RequestMediaKind, u64)> = HashSet::new();

    for rec in &raw_page.results {
        let Some(key) = record_media_key(rec) else {
            continue;
        };
        if !seen_keys.insert(key) {
            continue;
        }
        if let Some(cached) = state.requests.cache.get_static_title(key.0, key.1) {
            meta_map.insert(key, cached);
        } else {
            missing.push(key);
        }
    }

    let (fetched_metas, users_by_id) = tokio::join!(
        futures::stream::iter(missing)
            .map(|(kind, tmdb_id)| async move {
                let meta = fetch_static_title_meta(state, client, kind, tmdb_id).await?;
                Some(((kind, tmdb_id), meta))
            })
            .buffer_unordered(HYDRATE_CONCURRENCY)
            .collect::<Vec<_>>(),
        load_users_by_jellyfin_ids(state, &raw_page.results),
    );

    for entry in fetched_metas.into_iter().flatten() {
        meta_map.insert(entry.0, entry.1);
    }

    let results = raw_page
        .results
        .iter()
        .map(|rec| {
            let key = record_media_key(rec);
            let title_meta = key.and_then(|k| meta_map.get(&k));
            let ctx = RequestSummaryContext {
                viewer_seerr_user_id,
                viewer_caps,
                users_by_id: &users_by_id,
                fallback_media_type: key.map(|k| k.0),
                fallback_tmdb_id: key.map(|k| k.1),
                title_meta,
                verified_watch_item_id: None,
            };
            map::map_request_summary(rec, &ctx)
        })
        .collect();

    RequestsListResponse {
        page: if raw_page.page_info.page > 0 {
            raw_page.page_info.page
        } else {
            requested_page
        },
        total_pages: raw_page.page_info.pages,
        total_results: raw_page.page_info.results,
        results,
    }
}

async fn hydrate_single_request(
    state: &AppState,
    auth: &AuthUser,
    client: &SeerrClient<'_>,
    record: &SeerrRequestRecord,
    fallback_media_type: Option<RequestMediaKind>,
    fallback_tmdb_id: Option<u64>,
) -> RequestSummary {
    let key = record_media_key(record).or_else(|| Some((fallback_media_type?, fallback_tmdb_id?)));
    let viewer_future = async {
        get_viewer_context(state, auth, client)
            .await
            .map(|(uid, caps)| (Some(uid), caps))
            .unwrap_or_else(|_| (None, RequestCapabilities::default()))
    };
    let meta_future = async {
        match key {
            Some((kind, id)) => fetch_static_title_meta(state, client, kind, id).await,
            None => None,
        }
    };
    let users_future = load_users_by_jellyfin_ids(state, std::slice::from_ref(record));

    let ((viewer_seerr_user_id, viewer_caps), title_meta, users_by_id) =
        tokio::join!(viewer_future, meta_future, users_future);

    let ctx = RequestSummaryContext {
        viewer_seerr_user_id,
        viewer_caps: &viewer_caps,
        users_by_id: &users_by_id,
        fallback_media_type: key.map(|k| k.0).or(fallback_media_type),
        fallback_tmdb_id: key.map(|k| k.1).or(fallback_tmdb_id),
        title_meta: title_meta.as_ref(),
        verified_watch_item_id: None,
    };
    map::map_request_summary(record, &ctx)
}

async fn verify_watch_item_id(
    state: &AppState,
    auth: &AuthUser,
    raw_media_id: Option<&str>,
) -> Option<String> {
    let candidate = raw_media_id?.trim();
    if !is_safe_media_id(candidate) {
        return None;
    }
    if crate::jellyfin::verify_user_can_access_item(state, auth, candidate).await {
        Some(candidate.to_string())
    } else {
        None
    }
}

// ---- Handlers ----

async fn bootstrap_handler(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
) -> ApiResult<Response> {
    let boot_gen = state.requests.cache.bootstrap_generation();
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;
    check_limiter(
        &state.requests.read_limiter,
        &auth.session.user.id,
        "requests",
    )?;

    if is_demo_mode(&state.config) {
        let payload = state.requests.demo.bootstrap(&state, &auth);
        return Ok(no_store_json(StatusCode::OK, payload));
    }

    let status = auth::build_seerr_status(&state.config, &auth.session);
    if state.config.jellyseerr_url.is_none() {
        return Ok(no_store_json(
            StatusCode::OK,
            RequestBootstrapResponse {
                status,
                seerr_user_id: None,
                capabilities: RequestCapabilities::default(),
                quota: None,
                features: RequestServerFeatures {
                    open_in_seerr_url: state.config.jellyseerr_public_url.clone(),
                    ..RequestServerFeatures::default()
                },
                counts: None,
            },
        ));
    }

    if let Some(cached) = state
        .requests
        .cache
        .get_session_bootstrap(&auth.session.token_hash)
        .filter(|c| c.status.connected == status.connected)
    {
        return Ok(no_store_json(StatusCode::OK, cached));
    }

    let features = fetch_global_features(&state).await;
    if !status.connected {
        return Ok(no_store_json(
            StatusCode::OK,
            RequestBootstrapResponse {
                status,
                seerr_user_id: None,
                capabilities: RequestCapabilities::default(),
                quota: None,
                features,
                counts: None,
            },
        ));
    }

    let client = SeerrClient::new(&state, &auth);
    let me = match client.get_me().await {
        Ok(me) => me,
        Err(err)
            if err.status_code() == StatusCode::PRECONDITION_REQUIRED
                && matches!(err.code(), "seerr_session_expired" | "seerr_not_connected") =>
        {
            let db = state.db.clone();
            let token_hash = auth.session.token_hash.clone();
            let latest = tokio::task::spawn_blocking(move || db.get_session(&token_hash))
                .await
                .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
            let fresh_status = match latest {
                Some(sess) => auth::build_seerr_status(&state.config, &sess),
                None => return Err(ApiError::Unauthorized("Session expired or invalid".into())),
            };
            return Ok(no_store_json(
                StatusCode::OK,
                RequestBootstrapResponse {
                    status: fresh_status,
                    seerr_user_id: None,
                    capabilities: RequestCapabilities::default(),
                    quota: None,
                    features,
                    counts: None,
                },
            ));
        }
        Err(err) => return Err(err),
    };

    if me.id > 0 {
        let db = state.db.clone();
        let uid = auth.session.user.id.clone();
        let seerr_id = i64::try_from(me.id).ok();
        let uname = me.username_or_display();
        let email = me.email.clone();
        let jf_uid = me.jellyfin_user_id.clone();
        let _ = tokio::task::spawn_blocking(move || {
            if let Err(err) = db.upsert_seerr_user_link(
                &uid,
                seerr_id,
                uname.as_deref(),
                email.as_deref(),
                jf_uid.as_deref(),
            ) {
                debug!(error = %err, "Best-effort seerr_user_links upsert in bootstrap failed");
            }
        })
        .await;
    }

    let capabilities = RequestCapabilities::from_seerr_bitmask(me.permissions);
    let want_counts = capabilities.can_manage_requests || capabilities.can_view_all_requests;

    let (quota_res, counts_res) = tokio::join!(
        async {
            if me.id > 0 {
                client
                    .get_user_quota(me.id)
                    .await
                    .ok()
                    .map(|q| map::map_quota(&q))
            } else {
                None
            }
        },
        async {
            if want_counts {
                client
                    .get_request_counts()
                    .await
                    .ok()
                    .map(|c| map::map_counts(&c))
            } else {
                None
            }
        },
    );

    let payload = RequestBootstrapResponse {
        status,
        seerr_user_id: (me.id > 0).then_some(me.id),
        capabilities,
        quota: quota_res,
        features,
        counts: counts_res,
    };
    state.requests.cache.put_session_bootstrap_if_gen(
        &auth.session.token_hash,
        boot_gen,
        payload.clone(),
    );

    Ok(no_store_json(StatusCode::OK, payload))
}

async fn discover_home_handler(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
) -> ApiResult<Response> {
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;
    check_limiter(
        &state.requests.read_limiter,
        &auth.session.user.id,
        "requests",
    )?;

    require_requests_ready(&state, &auth)?;

    if is_demo_mode(&state.config) {
        let home = state.requests.demo.discover_home();
        return Ok(no_store_json(StatusCode::OK, home));
    }

    let client = SeerrClient::new(&state, &auth);
    let (r_trending, r_pop_mov, r_pop_tv, r_up_mov, r_up_tv) = tokio::join!(
        client.discover(DiscoverSection::Trending, 1),
        client.discover(DiscoverSection::PopularMovies, 1),
        client.discover(DiscoverSection::PopularTv, 1),
        client.discover(DiscoverSection::UpcomingMovies, 1),
        client.discover(DiscoverSection::UpcomingTv, 1),
    );

    // Always propagate auth/session expiry errors immediately; if every shelf failed, propagate
    // the first error rather than returning five silent empty rows.
    let all_failed = r_trending.is_err()
        && r_pop_mov.is_err()
        && r_pop_tv.is_err()
        && r_up_mov.is_err()
        && r_up_tv.is_err();

    let mut first_err: Option<ApiError> = None;
    let mut unwrap_shelf = |res: ApiResult<upstream::SeerrDiscoverPage>,
                            kind: Option<RequestMediaKind>|
     -> ApiResult<Vec<mchub_models::RequestableTitle>> {
        match res {
            Ok(page) => Ok(map::map_discover_page(page, kind).results),
            Err(err) => {
                if matches!(
                    err.status_code(),
                    StatusCode::PRECONDITION_REQUIRED | StatusCode::UNAUTHORIZED
                ) {
                    return Err(err);
                }
                if first_err.is_none() {
                    first_err = Some(err);
                }
                Ok(Vec::new())
            }
        }
    };

    let trending = unwrap_shelf(r_trending, None)?;
    let popular_movies = unwrap_shelf(r_pop_mov, Some(RequestMediaKind::Movie))?;
    let popular_tv = unwrap_shelf(r_pop_tv, Some(RequestMediaKind::Tv))?;
    let upcoming_movies = unwrap_shelf(r_up_mov, Some(RequestMediaKind::Movie))?;
    let upcoming_tv = unwrap_shelf(r_up_tv, Some(RequestMediaKind::Tv))?;

    if let Some(err) = first_err.filter(|_| all_failed) {
        return Err(err);
    }

    Ok(no_store_json(
        StatusCode::OK,
        RequestsDiscoverHome {
            trending,
            popular_movies,
            popular_tv,
            upcoming_movies,
            upcoming_tv,
        },
    ))
}

async fn discover_section_handler(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    Path(raw_section): Path<String>,
    Query(query): Query<PageQuery>,
) -> ApiResult<Response> {
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;
    check_limiter(
        &state.requests.read_limiter,
        &auth.session.user.id,
        "requests",
    )?;

    let section = DiscoverSection::parse(&raw_section).ok_or_else(|| {
        ApiError::BadRequest(format!("Unknown discover section '{raw_section}'."))
    })?;
    let page = query.page.unwrap_or(1).clamp(1, 500);

    require_requests_ready(&state, &auth)?;

    if is_demo_mode(&state.config) {
        let paged = state.requests.demo.discover_section(section, page);
        return Ok(no_store_json(StatusCode::OK, paged));
    }

    let client = SeerrClient::new(&state, &auth);
    let raw = client.discover(section, page).await?;
    let paged = map::map_discover_page(raw, default_kind_for_section(section));
    Ok(no_store_json(StatusCode::OK, paged))
}

async fn search_handler(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    Query(query): Query<SearchQuery>,
) -> ApiResult<Response> {
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;
    check_limiter(
        &state.requests.search_limiter,
        &auth.session.user.id,
        "search",
    )?;

    let q_raw = query.q.unwrap_or_default();
    let trimmed = q_raw.trim();
    if trimmed.chars().count() > MAX_SEARCH_QUERY_CHARS {
        return Err(ApiError::BadRequest(format!(
            "Search query exceeds {MAX_SEARCH_QUERY_CHARS} characters."
        )));
    }
    let page = query.page.unwrap_or(1).clamp(1, 500);

    require_requests_ready(&state, &auth)?;

    if trimmed.is_empty() {
        return Ok(no_store_json(
            StatusCode::OK,
            RequestsPagedTitles {
                page,
                total_pages: 0,
                total_results: 0,
                results: Vec::new(),
            },
        ));
    }

    if is_demo_mode(&state.config) {
        let paged = state.requests.demo.search(trimmed, page);
        return Ok(no_store_json(StatusCode::OK, paged));
    }

    let client = SeerrClient::new(&state, &auth);
    let raw = client.search(trimmed, page).await?;
    let paged = map::map_discover_page(raw, None);
    Ok(no_store_json(StatusCode::OK, paged))
}

async fn title_detail_handler(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    Path((raw_media_type, tmdb_id)): Path<(String, u64)>,
) -> ApiResult<Response> {
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;
    check_limiter(
        &state.requests.read_limiter,
        &auth.session.user.id,
        "requests",
    )?;

    let media_type = RequestMediaKind::parse(&raw_media_type)
        .ok_or_else(|| ApiError::BadRequest(format!("Unknown media type '{raw_media_type}'.")))?;
    if tmdb_id == 0 {
        return Err(ApiError::BadRequest(
            "TMDB title ID must be greater than zero.".to_string(),
        ));
    }

    require_requests_ready(&state, &auth)?;

    if is_demo_mode(&state.config) {
        let detail = state
            .requests
            .demo
            .title_detail(media_type, tmdb_id, &auth)?;
        return Ok(no_store_json(StatusCode::OK, detail));
    }

    let client = SeerrClient::new(&state, &auth);
    let (viewer_id, viewer_caps) = get_viewer_context(&state, &auth, &client).await?;

    let detail: RequestTitleDetail = match media_type {
        RequestMediaKind::Movie => {
            let raw = client.get_movie(tmdb_id).await?;
            let static_meta = map::extract_static_title_from_movie(&raw);
            state
                .requests
                .cache
                .put_static_title(RequestMediaKind::Movie, tmdb_id, static_meta);

            let raw_jf_id = raw
                .media_info
                .as_ref()
                .and_then(|m| m.jellyfin_media_id.as_deref());
            let empty_reqs: &[SeerrRequestRecord] = &[];
            let reqs = raw
                .media_info
                .as_ref()
                .map_or(empty_reqs, |m| m.requests.as_slice());

            let (verified_watch_id, users_by_id) = tokio::join!(
                verify_watch_item_id(&state, &auth, raw_jf_id),
                load_users_by_jellyfin_ids(&state, reqs),
            );
            map::map_movie_detail(
                &raw,
                verified_watch_id,
                Some(viewer_id),
                &viewer_caps,
                &users_by_id,
            )
        }
        RequestMediaKind::Tv => {
            let raw = client.get_tv(tmdb_id).await?;
            let static_meta = map::extract_static_title_from_tv(&raw);
            state
                .requests
                .cache
                .put_static_title(RequestMediaKind::Tv, tmdb_id, static_meta);

            let raw_jf_id = raw
                .media_info
                .as_ref()
                .and_then(|m| m.jellyfin_media_id.as_deref());
            let empty_reqs: &[SeerrRequestRecord] = &[];
            let reqs = raw
                .media_info
                .as_ref()
                .map_or(empty_reqs, |m| m.requests.as_slice());

            let (verified_watch_id, users_by_id) = tokio::join!(
                verify_watch_item_id(&state, &auth, raw_jf_id),
                load_users_by_jellyfin_ids(&state, reqs),
            );
            map::map_tv_detail(
                &raw,
                verified_watch_id,
                Some(viewer_id),
                &viewer_caps,
                &users_by_id,
            )
        }
    };

    Ok(no_store_json(StatusCode::OK, detail))
}

async fn create_request_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: OptionalConnectInfo,
    mut auth: AuthUser,
    payload: Result<Json<CreateMediaRequestBody>, JsonRejection>,
) -> ApiResult<Response> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;

    let Json(body) = match payload {
        Ok(json) => json,
        Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return Err(ApiError::PayloadTooLarge(
                "Request body exceeds maximum allowed size.".to_string(),
            ));
        }
        Err(_) => {
            return Err(ApiError::BadRequest(
                "Invalid media request JSON payload.".to_string(),
            ));
        }
    };

    check_limiter(
        &state.requests.write_limiter,
        &auth.session.user.id,
        "request submission",
    )?;

    if body.tmdb_id == 0 {
        return Err(ApiError::BadRequest(
            "TMDB title ID must be greater than zero.".to_string(),
        ));
    }

    if let Some(RequestSeasonsSelection::Numbers(ref nums)) = body.seasons {
        if nums.len() > MAX_REQUEST_SEASONS {
            return Err(ApiError::BadRequest(format!(
                "Cannot request more than {MAX_REQUEST_SEASONS} seasons at once."
            )));
        }
        if body.media_type == RequestMediaKind::Tv && nums.is_empty() {
            return Err(ApiError::BadRequest(
                "Select at least one season to request.".to_string(),
            ));
        }
    }

    require_requests_ready(&state, &auth)?;

    if is_demo_mode(&state.config) {
        let summary = state.requests.demo.create_request(&auth, &body)?;
        state
            .requests
            .invalidate_title(body.media_type, body.tmdb_id);
        state.requests.invalidate_session(&auth.session.token_hash);
        state.requests.invalidate_all();
        notify_requests_updated(
            &state,
            &auth.session.user,
            Some(summary.media_type),
            Some(summary.tmdb_id),
            Some(summary.id),
        );
        return Ok(no_store_json(StatusCode::CREATED, summary));
    }

    let upstream_payload = match body.media_type {
        RequestMediaKind::Movie => serde_json::json!({
            "mediaType": "movie",
            "mediaId": body.tmdb_id,
            "is4k": body.is_4k,
        }),
        RequestMediaKind::Tv => match body.seasons.as_ref() {
            None | Some(RequestSeasonsSelection::All) => serde_json::json!({
                "mediaType": "tv",
                "mediaId": body.tmdb_id,
                "seasons": "all",
                "is4k": body.is_4k,
            }),
            Some(RequestSeasonsSelection::Numbers(nums)) => {
                let mut deduped = nums.clone();
                deduped.sort_unstable();
                deduped.dedup();
                serde_json::json!({
                    "mediaType": "tv",
                    "mediaId": body.tmdb_id,
                    "seasons": deduped,
                    "is4k": body.is_4k,
                })
            }
        },
    };

    let client = SeerrClient::new(&state, &auth);
    let created = client.create_request(&upstream_payload).await?;

    let summary = hydrate_single_request(
        &state,
        &auth,
        &client,
        &created,
        Some(body.media_type),
        Some(body.tmdb_id),
    )
    .await;
    state.requests.cache.invalidate_all_sessions();

    notify_requests_updated(
        &state,
        &auth.session.user,
        Some(summary.media_type),
        Some(summary.tmdb_id),
        Some(summary.id),
    );

    Ok(no_store_json(StatusCode::CREATED, summary))
}

async fn my_requests_handler(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    Query(query): Query<ListRequestsQuery>,
) -> ApiResult<Response> {
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;
    check_limiter(
        &state.requests.read_limiter,
        &auth.session.user.id,
        "requests",
    )?;

    let filter = parse_filter(query.filter.as_deref())?;
    let page = query.page.unwrap_or(1).clamp(1, 500);

    require_requests_ready(&state, &auth)?;

    if is_demo_mode(&state.config) {
        let resp = state.requests.demo.my_requests(&auth, filter, page);
        return Ok(no_store_json(StatusCode::OK, resp));
    }

    let client = SeerrClient::new(&state, &auth);
    let (seerr_user_id, caps) = get_viewer_context(&state, &auth, &client).await?;
    let skip = (page - 1).saturating_mul(REQUESTS_PAGE_SIZE);
    let raw_page = client
        .list_requests(filter, REQUESTS_PAGE_SIZE, skip, Some(seerr_user_id))
        .await?;
    let hydrated =
        hydrate_request_list(&state, &client, raw_page, Some(seerr_user_id), &caps, page).await;
    Ok(no_store_json(StatusCode::OK, hydrated))
}

async fn queue_handler(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    Query(query): Query<ListRequestsQuery>,
) -> ApiResult<Response> {
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;
    check_limiter(
        &state.requests.read_limiter,
        &auth.session.user.id,
        "requests",
    )?;

    let filter = parse_filter(query.filter.as_deref())?;
    let page = query.page.unwrap_or(1).clamp(1, 500);

    require_requests_ready(&state, &auth)?;

    if is_demo_mode(&state.config) {
        let resp = state.requests.demo.queue(&auth, filter, page)?;
        return Ok(no_store_json(StatusCode::OK, resp));
    }

    let client = SeerrClient::new(&state, &auth);
    let (seerr_user_id, caps) = get_viewer_context(&state, &auth, &client).await?;
    if !caps.can_manage_requests && !caps.can_view_all_requests {
        return Err(seerr_forbidden_error());
    }

    let skip = (page - 1).saturating_mul(REQUESTS_PAGE_SIZE);
    let raw_page = client
        .list_requests(filter, REQUESTS_PAGE_SIZE, skip, None)
        .await?;
    let hydrated =
        hydrate_request_list(&state, &client, raw_page, Some(seerr_user_id), &caps, page).await;
    Ok(no_store_json(StatusCode::OK, hydrated))
}

async fn delete_request_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: OptionalConnectInfo,
    mut auth: AuthUser,
    Path(id): Path<u64>,
) -> ApiResult<Response> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;
    check_limiter(
        &state.requests.write_limiter,
        &auth.session.user.id,
        "request management",
    )?;

    if id == 0 {
        return Err(ApiError::BadRequest(
            "Request ID must be greater than zero.".to_string(),
        ));
    }
    require_requests_ready(&state, &auth)?;

    if is_demo_mode(&state.config) {
        let (media_type, tmdb_id) = state.requests.demo.delete_request(id, &auth)?;
        state.requests.invalidate_title(media_type, tmdb_id);
        state.requests.invalidate_session(&auth.session.token_hash);
        state.requests.invalidate_all();
        notify_requests_updated(
            &state,
            &auth.session.user,
            Some(media_type),
            Some(tmdb_id),
            Some(id),
        );
        return Ok(no_store_json(
            StatusCode::OK,
            RequestDeleteResponse { ok: true },
        ));
    }

    let client = SeerrClient::new(&state, &auth);
    client.delete_request(id).await?;

    state.requests.invalidate_session(&auth.session.token_hash);
    state.requests.invalidate_all();
    notify_requests_updated(&state, &auth.session.user, None, None, Some(id));

    Ok(no_store_json(
        StatusCode::OK,
        RequestDeleteResponse { ok: true },
    ))
}

enum RequestAction {
    Approve,
    Decline,
    Retry,
}

async fn approve_request_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: OptionalConnectInfo,
    auth: AuthUser,
    Path(id): Path<u64>,
) -> ApiResult<Response> {
    handle_request_action(state, headers, remote, auth, id, RequestAction::Approve).await
}

async fn decline_request_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: OptionalConnectInfo,
    auth: AuthUser,
    Path(id): Path<u64>,
) -> ApiResult<Response> {
    handle_request_action(state, headers, remote, auth, id, RequestAction::Decline).await
}

async fn retry_request_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: OptionalConnectInfo,
    auth: AuthUser,
    Path(id): Path<u64>,
) -> ApiResult<Response> {
    handle_request_action(state, headers, remote, auth, id, RequestAction::Retry).await
}

async fn handle_request_action(
    state: Arc<AppState>,
    headers: HeaderMap,
    remote: OptionalConnectInfo,
    mut auth: AuthUser,
    id: u64,
    action: RequestAction,
) -> ApiResult<Response> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;
    check_limiter(
        &state.requests.write_limiter,
        &auth.session.user.id,
        "request management",
    )?;

    if id == 0 {
        return Err(ApiError::BadRequest(
            "Request ID must be greater than zero.".to_string(),
        ));
    }
    require_requests_ready(&state, &auth)?;

    if is_demo_mode(&state.config) {
        let summary = match action {
            RequestAction::Approve => state.requests.demo.approve_request(id, &auth)?,
            RequestAction::Decline => state.requests.demo.decline_request(id, &auth)?,
            RequestAction::Retry => state.requests.demo.retry_request(id, &auth)?,
        };
        state.requests.cache.invalidate_all_sessions();
        notify_requests_updated(
            &state,
            &auth.session.user,
            Some(summary.media_type),
            Some(summary.tmdb_id),
            Some(summary.id),
        );
        if let Some(req_uid) = summary
            .requested_by_user_id
            .as_deref()
            .filter(|uid| *uid != auth.session.user.id)
        {
            let db = state.db.clone();
            let uid_owned = req_uid.to_string();
            let req_is_admin = tokio::task::spawn_blocking(move || {
                db.get_user(&uid_owned)
                    .ok()
                    .flatten()
                    .is_some_and(|u| u.is_admin)
            })
            .await
            .unwrap_or(false);
            if !req_is_admin {
                state.chat.send_to_user(
                    req_uid,
                    WsServerEvent::RequestsUpdated {
                        media_type: Some(summary.media_type),
                        tmdb_id: Some(summary.tmdb_id),
                        request_id: Some(summary.id),
                    },
                );
            }
        }
        return Ok(no_store_json(StatusCode::OK, summary));
    }

    let client = SeerrClient::new(&state, &auth);
    let updated = match action {
        RequestAction::Approve => client.approve_request(id).await?,
        RequestAction::Decline => client.decline_request(id).await?,
        RequestAction::Retry => client.retry_request(id).await?,
    };

    let summary = hydrate_single_request(&state, &auth, &client, &updated, None, None).await;
    state.requests.cache.invalidate_all_sessions();
    notify_requests_updated(
        &state,
        &auth.session.user,
        Some(summary.media_type),
        Some(summary.tmdb_id),
        Some(summary.id),
    );
    if let Some(req_uid) = summary
        .requested_by_user_id
        .as_deref()
        .filter(|uid| *uid != auth.session.user.id)
    {
        let db = state.db.clone();
        let uid_owned = req_uid.to_string();
        let req_is_admin = tokio::task::spawn_blocking(move || {
            db.get_user(&uid_owned)
                .ok()
                .flatten()
                .is_some_and(|u| u.is_admin)
        })
        .await
        .unwrap_or(false);
        if !req_is_admin {
            state.chat.send_to_user(
                req_uid,
                WsServerEvent::RequestsUpdated {
                    media_type: Some(summary.media_type),
                    tmdb_id: Some(summary.tmdb_id),
                    request_id: Some(summary.id),
                },
            );
        }
    }

    Ok(no_store_json(StatusCode::OK, summary))
}
