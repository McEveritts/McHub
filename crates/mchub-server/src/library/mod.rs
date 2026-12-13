//! Server-side Native Library browse, Title Detail, Season/Episode, and Favorite/Played endpoints
//! (`/api/hub/library/...`).

pub mod demo;
pub mod jf;

use crate::auth::{self, AuthUser, OptionalConnectInfo};
use crate::error::{ApiError, ApiResult};
use crate::state::{AppState, LoginRateLimiter};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::HeaderMap;
use axum::routing::{get, put};
use axum::{Json, Router};
use mchub_models::{
    is_safe_media_id, LibraryChildrenResponse, LibraryFilter, LibraryGenre, LibraryGenresResponse,
    LibraryItemsResponse, LibraryKind, LibraryOrder, LibrarySimilarResponse, LibrarySort,
    LibraryView, LibraryViewsResponse, SeriesEpisodesResponse, TitleDetailResponse, UserDataStatus,
    DEFAULT_LIBRARY_PAGE_LIMIT, MAX_LIBRARY_PAGE_LIMIT,
};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const LIBRARY_READ_RATE_LIMIT_MAX: usize = 120;
const LIBRARY_MUTATION_RATE_LIMIT_MAX: usize = 60;
const LIBRARY_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);

const VIEWS_CACHE_TTL: Duration = Duration::from_secs(60);
const GENRES_CACHE_TTL: Duration = Duration::from_secs(60);
const MAX_VIEWS_CACHE_ENTRIES: usize = 256;
const MAX_GENRES_CACHE_ENTRIES: usize = 512;

const MAX_DEMO_OVERLAY_USERS: usize = 128;
const MAX_DEMO_OVERLAY_ITEMS_PER_USER: usize = 256;

const MAX_MUTATION_BODY_BYTES: usize = 4 * 1024;

#[derive(Clone, Debug)]
struct CachedEntry<T> {
    fetched_at: Instant,
    value: T,
}

#[derive(Clone, Debug)]
pub(crate) struct DemoItemOverride {
    pub is_favorite: Option<bool>,
    pub played: Option<bool>,
    pub resume_position_ticks: Option<i64>,
    pub played_percentage: Option<Option<f32>>,
    pub touched_at: Instant,
}

impl DemoItemOverride {
    fn new(now: Instant) -> Self {
        Self {
            is_favorite: None,
            played: None,
            resume_position_ticks: None,
            played_percentage: None,
            touched_at: now,
        }
    }
}

#[derive(Clone, Debug)]
struct DemoUserOverlay {
    last_touched: Instant,
    items: HashMap<String, DemoItemOverride>,
}

/// Per-server state for Native Library rate limiters, Demo Mode user-data overlay,
/// and short-TTL views/genres caches.
pub struct LibraryState {
    read_limiter: LoginRateLimiter,
    mutation_limiter: LoginRateLimiter,
    views_cache: Mutex<HashMap<String, CachedEntry<Vec<LibraryView>>>>,
    genres_cache: Mutex<HashMap<String, CachedEntry<Vec<LibraryGenre>>>>,
    demo_overlays: Mutex<HashMap<String, DemoUserOverlay>>,
}

impl Default for LibraryState {
    fn default() -> Self {
        Self::new()
    }
}

impl LibraryState {
    pub fn new() -> Self {
        Self {
            read_limiter: LoginRateLimiter::new(
                LIBRARY_READ_RATE_LIMIT_MAX,
                LIBRARY_RATE_LIMIT_WINDOW,
            ),
            mutation_limiter: LoginRateLimiter::new(
                LIBRARY_MUTATION_RATE_LIMIT_MAX,
                LIBRARY_RATE_LIMIT_WINDOW,
            ),
            views_cache: Mutex::new(HashMap::new()),
            genres_cache: Mutex::new(HashMap::new()),
            demo_overlays: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn check_read_limit(&self, user_id: &str) -> ApiResult<()> {
        if let Err(retry_secs) = self.read_limiter.check_and_record(user_id) {
            return Err(ApiError::TooManyRequests(format!(
                "Too many library requests. Wait {retry_secs}s and try again."
            )));
        }
        Ok(())
    }

    pub(crate) fn check_mutation_limit(&self, user_id: &str) -> ApiResult<()> {
        if let Err(retry_secs) = self.mutation_limiter.check_and_record(user_id) {
            return Err(ApiError::TooManyRequests(format!(
                "Too many library updates. Wait {retry_secs}s and try again."
            )));
        }
        Ok(())
    }

    pub(crate) fn get_cached_views(&self, user_id: &str) -> Option<Vec<LibraryView>> {
        let now = Instant::now();
        let guard = self.views_cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(user_id).and_then(|entry| {
            (now.duration_since(entry.fetched_at) < VIEWS_CACHE_TTL).then(|| entry.value.clone())
        })
    }

    pub(crate) fn set_cached_views(&self, user_id: &str, views: Vec<LibraryView>) {
        let now = Instant::now();
        let mut guard = self.views_cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, entry| now.duration_since(entry.fetched_at) < VIEWS_CACHE_TTL);
        if guard.len() >= MAX_VIEWS_CACHE_ENTRIES && !guard.contains_key(user_id) {
            if let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, entry)| entry.fetched_at)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        guard.insert(
            user_id.to_string(),
            CachedEntry {
                fetched_at: now,
                value: views,
            },
        );
    }

    pub(crate) fn get_cached_genres(&self, cache_key: &str) -> Option<Vec<LibraryGenre>> {
        let now = Instant::now();
        let guard = self.genres_cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(cache_key).and_then(|entry| {
            (now.duration_since(entry.fetched_at) < GENRES_CACHE_TTL).then(|| entry.value.clone())
        })
    }

    pub(crate) fn set_cached_genres(&self, cache_key: &str, genres: Vec<LibraryGenre>) {
        let now = Instant::now();
        let mut guard = self.genres_cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, entry| now.duration_since(entry.fetched_at) < GENRES_CACHE_TTL);
        if guard.len() >= MAX_GENRES_CACHE_ENTRIES && !guard.contains_key(cache_key) {
            if let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, entry)| entry.fetched_at)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        guard.insert(
            cache_key.to_string(),
            CachedEntry {
                fetched_at: now,
                value: genres,
            },
        );
    }

    pub(crate) fn demo_user_overrides(&self, user_id: &str) -> HashMap<String, DemoItemOverride> {
        let guard = self.demo_overlays.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(user_id)
            .map(|u| u.items.clone())
            .unwrap_or_default()
    }

    pub(crate) fn demo_set_favorite(&self, user_id: &str, item_id: &str, is_favorite: bool) {
        self.update_demo_override(user_id, item_id, |ov| {
            ov.is_favorite = Some(is_favorite);
        });
    }

    pub(crate) fn demo_set_played(&self, user_id: &str, item_ids: &[String], played: bool) {
        let now = Instant::now();
        let mut guard = self.demo_overlays.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_DEMO_OVERLAY_USERS && !guard.contains_key(user_id) {
            if let Some(oldest_user) = guard
                .iter()
                .min_by_key(|(_, overlay)| overlay.last_touched)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_user);
            }
        }
        let user_overlay = guard
            .entry(user_id.to_string())
            .or_insert_with(|| DemoUserOverlay {
                last_touched: now,
                items: HashMap::new(),
            });
        user_overlay.last_touched = now;

        for item_id in item_ids {
            if user_overlay.items.len() >= MAX_DEMO_OVERLAY_ITEMS_PER_USER
                && !user_overlay.items.contains_key(item_id)
            {
                if let Some(oldest_item) = user_overlay
                    .items
                    .iter()
                    .min_by_key(|(_, ov)| ov.touched_at)
                    .map(|(k, _)| k.clone())
                {
                    user_overlay.items.remove(&oldest_item);
                }
            }
            let entry = user_overlay
                .items
                .entry(item_id.clone())
                .or_insert_with(|| DemoItemOverride::new(now));
            entry.played = Some(played);
            entry.resume_position_ticks = Some(0);
            entry.played_percentage = Some(None);
            entry.touched_at = now;
        }
    }

    fn update_demo_override(
        &self,
        user_id: &str,
        item_id: &str,
        mutate: impl FnOnce(&mut DemoItemOverride),
    ) {
        let now = Instant::now();
        let mut guard = self.demo_overlays.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_DEMO_OVERLAY_USERS && !guard.contains_key(user_id) {
            if let Some(oldest_user) = guard
                .iter()
                .min_by_key(|(_, overlay)| overlay.last_touched)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_user);
            }
        }
        let user_overlay = guard
            .entry(user_id.to_string())
            .or_insert_with(|| DemoUserOverlay {
                last_touched: now,
                items: HashMap::new(),
            });
        user_overlay.last_touched = now;

        if user_overlay.items.len() >= MAX_DEMO_OVERLAY_ITEMS_PER_USER
            && !user_overlay.items.contains_key(item_id)
        {
            if let Some(oldest_item) = user_overlay
                .items
                .iter()
                .min_by_key(|(_, ov)| ov.touched_at)
                .map(|(k, _)| k.clone())
            {
                user_overlay.items.remove(&oldest_item);
            }
        }
        let entry = user_overlay
            .items
            .entry(item_id.to_string())
            .or_insert_with(|| DemoItemOverride::new(now));
        mutate(entry);
        entry.touched_at = now;
    }
}

/// Validated query parameters for `GET /api/hub/library/items`.
#[derive(Clone, Debug)]
pub struct LibraryItemsParams {
    pub kind: LibraryKind,
    pub view: Option<String>,
    pub genre: Option<String>,
    pub sort: LibrarySort,
    pub order: LibraryOrder,
    pub filter: LibraryFilter,
    pub start_index: usize,
    pub limit: usize,
}

#[derive(Deserialize)]
struct RawItemsQuery {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    view: Option<String>,
    #[serde(default)]
    genre: Option<String>,
    #[serde(default)]
    sort: Option<String>,
    #[serde(default)]
    order: Option<String>,
    #[serde(default)]
    filter: Option<String>,
    #[serde(default)]
    start_index: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct RawGenresQuery {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    view: Option<String>,
}

#[derive(Deserialize)]
struct RawEpisodesQuery {
    #[serde(default)]
    season: Option<String>,
}

fn validate_required_id(id: &str, label: &str) -> ApiResult<()> {
    if !is_safe_media_id(id) {
        return Err(ApiError::BadRequest(format!("Invalid {label}")));
    }
    Ok(())
}

fn validate_optional_id(raw: Option<String>, label: &str) -> ApiResult<Option<String>> {
    match raw.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => {
            validate_required_id(id, label)?;
            Ok(Some(id.to_string()))
        }
        None => Ok(None),
    }
}

fn parse_kind(raw: Option<&str>) -> ApiResult<LibraryKind> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(val) => LibraryKind::parse(val)
            .ok_or_else(|| ApiError::BadRequest(format!("Unknown library kind: {val}"))),
        None => Ok(LibraryKind::Movies),
    }
}

fn parse_sort(raw: Option<&str>) -> ApiResult<LibrarySort> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(val) => LibrarySort::parse(val)
            .ok_or_else(|| ApiError::BadRequest(format!("Unknown library sort: {val}"))),
        None => Ok(LibrarySort::Name),
    }
}

fn parse_order(raw: Option<&str>, sort: LibrarySort) -> ApiResult<LibraryOrder> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(val) => LibraryOrder::parse(val)
            .ok_or_else(|| ApiError::BadRequest(format!("Unknown library sort order: {val}"))),
        None => Ok(sort.default_order()),
    }
}

fn parse_filter(raw: Option<&str>) -> ApiResult<LibraryFilter> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(val) => LibraryFilter::parse(val)
            .ok_or_else(|| ApiError::BadRequest(format!("Unknown library filter: {val}"))),
        None => Ok(LibraryFilter::All),
    }
}

/// Native Library sub-router merged into `crate::media::router()` under `/api/hub`.
pub fn router() -> Router<Arc<AppState>> {
    let mutation_routes = Router::new()
        .route(
            "/library/items/{id}/favorite",
            put(set_favorite_handler).delete(clear_favorite_handler),
        )
        .route(
            "/library/items/{id}/played",
            put(set_played_handler).delete(clear_played_handler),
        )
        .layer(DefaultBodyLimit::max(MAX_MUTATION_BODY_BYTES));

    Router::new()
        .route("/library/views", get(views_handler))
        .route("/library/items", get(items_handler))
        .route("/library/genres", get(genres_handler))
        .route("/library/items/{id}", get(item_detail_handler))
        .route("/library/items/{id}/episodes", get(item_episodes_handler))
        .route("/library/items/{id}/children", get(item_children_handler))
        .route("/library/items/{id}/similar", get(item_similar_handler))
        .merge(mutation_routes)
}

async fn views_handler(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
) -> ApiResult<Json<LibraryViewsResponse>> {
    state.library.check_read_limit(&auth.session.user.id)?;
    let resp = if crate::player::is_demo_mode(&state) {
        demo::views()
    } else {
        jf::fetch_views(&state, &auth).await?
    };
    Ok(Json(resp))
}

async fn items_handler(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Query(raw): Query<RawItemsQuery>,
) -> ApiResult<Json<LibraryItemsResponse>> {
    state.library.check_read_limit(&auth.session.user.id)?;
    let kind = parse_kind(raw.kind.as_deref())?;
    let view = validate_optional_id(raw.view, "library view ID")?;
    let genre = validate_optional_id(raw.genre, "genre ID")?;
    let sort = parse_sort(raw.sort.as_deref())?;
    let order = parse_order(raw.order.as_deref(), sort)?;
    let filter = parse_filter(raw.filter.as_deref())?;
    let start_index = raw.start_index.unwrap_or(0);
    let limit = raw
        .limit
        .unwrap_or(DEFAULT_LIBRARY_PAGE_LIMIT)
        .clamp(1, MAX_LIBRARY_PAGE_LIMIT);

    let params = LibraryItemsParams {
        kind,
        view,
        genre,
        sort,
        order,
        filter,
        start_index,
        limit,
    };

    let resp = if crate::player::is_demo_mode(&state) {
        demo::items(&state, &auth, &params)
    } else {
        jf::fetch_items(&state, &auth, &params).await?
    };
    Ok(Json(resp))
}

async fn genres_handler(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Query(raw): Query<RawGenresQuery>,
) -> ApiResult<Json<LibraryGenresResponse>> {
    state.library.check_read_limit(&auth.session.user.id)?;
    let kind = parse_kind(raw.kind.as_deref())?;
    let view = validate_optional_id(raw.view, "library view ID")?;

    let resp = if crate::player::is_demo_mode(&state) {
        demo::genres(&state, &auth, kind, view.as_deref())
    } else {
        jf::fetch_genres(&state, &auth, kind, view.as_deref()).await?
    };
    Ok(Json(resp))
}

async fn item_detail_handler(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<TitleDetailResponse>> {
    validate_required_id(&id, "media item ID")?;
    state.library.check_read_limit(&auth.session.user.id)?;

    let resp = if crate::player::is_demo_mode(&state) {
        demo::item_detail(&state, &auth, &id)?
    } else {
        jf::fetch_item_detail(&state, &auth, &id).await?
    };
    Ok(Json(resp))
}

async fn item_episodes_handler(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(id): Path<String>,
    Query(raw): Query<RawEpisodesQuery>,
) -> ApiResult<Json<SeriesEpisodesResponse>> {
    validate_required_id(&id, "series ID")?;
    let season = validate_optional_id(raw.season, "season ID")?;
    state.library.check_read_limit(&auth.session.user.id)?;

    let resp = if crate::player::is_demo_mode(&state) {
        demo::series_episodes(&state, &auth, &id, season.as_deref())?
    } else {
        jf::fetch_series_episodes(&state, &auth, &id, season.as_deref()).await?
    };
    Ok(Json(resp))
}

async fn item_children_handler(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<LibraryChildrenResponse>> {
    validate_required_id(&id, "collection ID")?;
    state.library.check_read_limit(&auth.session.user.id)?;

    let resp = if crate::player::is_demo_mode(&state) {
        demo::item_children(&state, &auth, &id)?
    } else {
        jf::fetch_item_children(&state, &auth, &id).await?
    };
    Ok(Json(resp))
}

async fn item_similar_handler(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<LibrarySimilarResponse>> {
    validate_required_id(&id, "media item ID")?;
    state.library.check_read_limit(&auth.session.user.id)?;

    let resp = if crate::player::is_demo_mode(&state) {
        demo::item_similar(&state, &auth, &id)?
    } else {
        jf::fetch_item_similar(&state, &auth, &id).await?
    };
    Ok(Json(resp))
}

async fn set_favorite_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: OptionalConnectInfo,
    auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<UserDataStatus>> {
    mutate_user_data(
        &state,
        &headers,
        remote,
        &auth,
        &id,
        MutationKind::Favorite,
        true,
    )
    .await
}

async fn clear_favorite_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: OptionalConnectInfo,
    auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<UserDataStatus>> {
    mutate_user_data(
        &state,
        &headers,
        remote,
        &auth,
        &id,
        MutationKind::Favorite,
        false,
    )
    .await
}

async fn set_played_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: OptionalConnectInfo,
    auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<UserDataStatus>> {
    mutate_user_data(
        &state,
        &headers,
        remote,
        &auth,
        &id,
        MutationKind::Played,
        true,
    )
    .await
}

async fn clear_played_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: OptionalConnectInfo,
    auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<UserDataStatus>> {
    mutate_user_data(
        &state,
        &headers,
        remote,
        &auth,
        &id,
        MutationKind::Played,
        false,
    )
    .await
}

#[derive(Clone, Copy)]
enum MutationKind {
    Favorite,
    Played,
}

async fn mutate_user_data(
    state: &AppState,
    headers: &HeaderMap,
    remote: OptionalConnectInfo,
    auth: &AuthUser,
    id: &str,
    kind: MutationKind,
    value: bool,
) -> ApiResult<Json<UserDataStatus>> {
    auth::verify_csrf_origin_for_peer(&state.config, headers, remote.0)?;
    validate_required_id(id, "media item ID")?;
    state.library.check_mutation_limit(&auth.session.user.id)?;

    let status = if crate::player::is_demo_mode(state) {
        match kind {
            MutationKind::Favorite => demo::set_favorite(state, auth, id, value)?,
            MutationKind::Played => demo::set_played(state, auth, id, value)?,
        }
    } else {
        match kind {
            MutationKind::Favorite => jf::set_favorite(state, auth, id, value).await?,
            MutationKind::Played => jf::set_played(state, auth, id, value).await?,
        }
    };

    state
        .media_home_cache
        .invalidate_user(&auth.session.user.id);
    Ok(Json(status))
}
