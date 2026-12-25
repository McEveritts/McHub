//! Personalization routes and engine: For You, mixes, stations, listening history,
//! Replay (monthly & yearly across time zones), and official-artist onboarding.
//!
//! Runs real logic against `mchub.sqlite` and `tube-cache.sqlite` (`music_kv_cache`)
//! in both live and demo modes, calling catalogue functions only through the contract seams
//! on `Lane::Background` within a strict per-user daily budget and pausing whenever YouTube
//! is throttled.

use crate::crypto::Crypto;
use crate::db::Db;
use crate::error::{ApiError, ApiResult};
use crate::music::demo::demo_art;
use crate::music::store::SHARED_VIEWER;
use crate::music::{catalog, store, MusicAuthUser};
use crate::state::AppState;
use crate::tube::cache::TubeCache;
use crate::tube::channel_kinds::ChannelKindState;
use crate::tube::classify;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::Engine as _;
use chrono::{
    DateTime, Datelike, Duration as ChronoDuration, FixedOffset, NaiveDate, SecondsFormat,
    Timelike, Utc,
};
use mchub_models::{
    is_valid_music_entity_id, is_valid_music_track_ref, music_sort_key, MusicAlbumKind,
    MusicAlbumRef, MusicAlbumSummary, MusicArt, MusicArtistRef, MusicArtistSummary,
    MusicChartsPage, MusicCreateStationRequest, MusicForYouPage, MusicItem, MusicMix, MusicMood,
    MusicOnboardingArtist, MusicOnboardingArtistsResponse, MusicOnboardingSubmitRequest,
    MusicPlayHistoryEntry, MusicPlayHistoryPage, MusicPlaylistItem, MusicPlaylistKind,
    MusicPlaylistPage, MusicPlaylistSource, MusicPlaylistSummary, MusicPrefs, MusicRadioPage,
    MusicReplay, MusicReplayEntry, MusicReplayMilestone, MusicShelf, MusicShelfPage,
    MusicShelfStyle, MusicStation, MusicTrack, MusicTrackState, TubeImportKind, WsServerEvent,
};
use mchub_youtube::Lane;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;

mod for_you;
mod history;
mod loaders;
mod mixes;
mod onboarding;
mod replay;
pub(super) mod stations;
#[cfg(test)]
mod tests;

pub use mixes::run_daily_mood_prep_scheduler;

use for_you::*;
use history::*;
use loaders::*;
use mixes::*;
use onboarding::*;
use replay::*;
use stations::*;

// =============================================================================================
// Tunable policy constants
// =============================================================================================

/// Hard cap on background upstream catalogue calls triggered by personalization per user per day.
const MAX_DAILY_UPSTREAM_CALLS_PER_USER: u32 = 4;
/// How long entries stay in `music_kv_cache` (stored in `tube-cache.sqlite`).
/// First-page personal radio snapshots stay warm for 24h to match the daily budget and preserve
/// same-day determinism; continuation pages for endless stations expire after 2h.
const PERSONAL_RADIO_CACHE_TTL: Duration = Duration::from_secs(24 * 3_600);
const RADIO_CACHE_TTL: Duration = Duration::from_secs(2 * 3_600);
const ARTIST_CACHE_TTL: Duration = Duration::from_secs(24 * 3_600);
/// Retention window in `music_kv_cache` so expired entries remain readable as stale
/// while a background task refreshes them (even across 15-minute cache prune cycles).
const STALE_RETENTION_TTL: Duration = Duration::from_secs(7 * 24 * 3_600);
const REFRESH_BACKOFF_TTL: Duration = Duration::from_secs(15 * 60);
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const BUDGET_CACHE_TTL: Duration = Duration::from_secs(36 * 3_600);
/// Maximum users held in the short-lived in-memory `ForYou` fast-path memo.
const FOR_YOU_MEMO_MAX_USERS: usize = 64;
/// Daily quiet mood prep only runs when someone used Music within this many days.
const DAILY_MOOD_PREP_ACTIVE_DAYS: i64 = 7;
/// Bounds on per-request hydration so 20,000-song catalogs stay well under 300 ms.
const LIBRARY_HYDRATE_CAP: usize = 200;
const TRACK_USER_HYDRATE_CAP: usize = 400;
const SEED_TRACKS_ADJ_CAP: usize = 250;
/// Maximum picked artists pre-warmed once in the background right after onboarding finishes.
const ONBOARDING_WARMUP_MAX_ARTISTS: usize = 5;
const ONBOARDING_WARMUP_MARKER_TTL: Duration = Duration::from_secs(30 * 24 * 3_600);
const ONBOARDING_PICKS_TTL: Duration = Duration::from_secs(7 * 24 * 3_600);
/// Maximum YTM playlists fetched per mood mix when building a shared server-wide mood pool.
const MOOD_PLAYLISTS_PER_MIX: usize = 2;
/// Stop fetching extra playlists for a mood once this many tracks have been collected.
const MOOD_POOL_MIN_TRACKS: usize = 25;
/// Hard ceiling on tracks kept in a shared cached mood pool.
const MOOD_POOL_TRACK_CAP: usize = 60;

/// Tracks skipped within this window are suppressed from mixes, recommendations, and stations.
const RECENT_SKIP_WINDOW_DAYS: i64 = 7;
/// Window used to identify Heavy Rotation listens.
const HEAVY_ROTATION_WINDOW_DAYS: i64 = 30;

/// Minimum counted plays in a Replay period before full threshold milestones unlock.
const REPLAY_MIN_PLAYS: u64 = 5;

const HISTORY_DEFAULT_LIMIT: usize = 50;
const HISTORY_MAX_LIMIT: usize = 100;
const MIX_TARGET_TRACKS: usize = 25;
const STATION_PAGE_SIZE: usize = 20;
const ONBOARDING_MAX_PICKS: usize = 50;
const ONBOARDING_MAX_LOOKUPS: usize = 10;
const ONBOARDING_CANDIDATE_CAP: usize = 24;
const STATION_TITLE_MAX_LEN: usize = 120;
const STATIONS_PER_USER_MAX: i64 = 200;
const PERSONAL_STATION_ID: &str = "personal";
const CATALOG_SCAN_CAP: usize = 600;
const RECENTLY_PLAYED_CAP: usize = 12;
const TOP_PICKS_CAP: usize = 8;
const HEAVY_ROTATION_CAP: usize = 8;
const MORE_LIKE_SHELVES_CAP: usize = 3;
const MORE_LIKE_ITEMS_CAP: usize = 10;

/// Valid timezone offset bounds: UTC-12:00 (-720 min) through UTC+14:00 (+840 min).
const MIN_TZ_OFFSET_MIN: i32 = -12 * 60;
const MAX_TZ_OFFSET_MIN: i32 = 14 * 60;

// =============================================================================================
// Query structs & HTTP Router
// =============================================================================================

#[derive(Debug, Deserialize)]
struct ReplayQuery {
    period: Option<String>,
    /// Signed minutes east of UTC (e.g. `-300` for UTC-05:00, `+540` for UTC+09:00). Defaults to 0.
    tz_offset_min: Option<i32>,
}

#[derive(Debug, Deserialize)]
struct StationTracksQuery {
    cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct HistoryQuery {
    cursor: Option<String>,
    limit: Option<usize>,
    q: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OnboardingArtistsQuery {
    q: Option<String>,
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/for-you", get(for_you_handler))
        .route("/mixes/{slug}", get(mix_detail_handler))
        .route(
            "/stations",
            get(stations_handler).post(create_station_handler),
        )
        .route("/stations/{id}", delete(delete_station_handler))
        .route("/stations/{id}/tracks", get(station_tracks_handler))
        .route(
            "/history",
            get(history_handler).delete(clear_history_handler),
        )
        .route("/history/{id}", delete(delete_history_item_handler))
        .route("/replay", get(replay_handler))
        .route("/onboarding/artists", get(onboarding_artists_handler))
        .route("/onboarding", post(submit_onboarding_handler))
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> ApiResult<T> + Send + 'static,
) -> ApiResult<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))?
}

fn notify_one_user_library_changed(state: &Arc<AppState>, user_id: &str) {
    let state_bg = Arc::clone(state);
    let uid = user_id.to_string();
    tokio::spawn(async move {
        let db_bg = state_bg.db.clone();
        let uid_rev = uid.clone();
        if let Ok(Ok(rev)) = tokio::task::spawn_blocking(move || -> ApiResult<i64> {
            let mut conn = db_bg.conn()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| ApiError::Internal(format!("Refresh rev tx failed: {e}")))?;
            let rev = store::bump_library_revision(&tx, &uid_rev)?;
            tx.commit()?;
            Ok(rev)
        })
        .await
        {
            state_bg
                .chat
                .send_to_user(&uid, WsServerEvent::MusicLibraryChanged { revision: rev });
        }
    });
}

fn notify_users_library_changed(state: &Arc<AppState>, extra_user_ids: &[String]) {
    let mut targets: HashSet<String> = extra_user_ids
        .iter()
        .filter(|id| !id.trim().is_empty() && !id.starts_with("__"))
        .cloned()
        .collect();
    for u in state.chat.online_users() {
        if !u.id.trim().is_empty() {
            targets.insert(u.id);
        }
    }
    if targets.is_empty() {
        return;
    }
    let state_bg = Arc::clone(state);
    let user_ids: Vec<String> = targets.into_iter().collect();
    tokio::spawn(async move {
        let db_bg = state_bg.db.clone();
        let ids_tx = user_ids.clone();
        if let Ok(Ok(revs)) =
            tokio::task::spawn_blocking(move || -> ApiResult<Vec<(String, i64)>> {
                let mut conn = db_bg.conn()?;
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| ApiError::Internal(format!("Mood rev tx failed: {e}")))?;
                let mut out = Vec::with_capacity(ids_tx.len());
                for uid in ids_tx {
                    let exists: bool = tx
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM users WHERE id = ?1)",
                            params![&uid],
                            |r| r.get(0),
                        )
                        .unwrap_or(false);
                    if exists {
                        let rev = store::bump_library_revision(&tx, &uid)?;
                        out.push((uid, rev));
                    }
                }
                tx.commit()?;
                Ok(out)
            })
            .await
        {
            for (uid, rev) in revs {
                state_bg
                    .chat
                    .send_to_user(&uid, WsServerEvent::MusicLibraryChanged { revision: rev });
            }
        }
    });
}

async fn for_you_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
) -> ApiResult<Json<MusicForYouPage>> {
    let now = Utc::now();
    let upstream = Arc::new(LiveUpstream::new(Arc::clone(&state)));
    let st_thr = Arc::clone(&state);
    let st_mood = Arc::clone(&state);
    let st_pers = Arc::clone(&state);
    let (page, _spawned) = for_you_page_with(
        &state.db,
        &state.tube.cache,
        &state.crypto,
        &state.music.personal,
        upstream,
        &auth.user_id,
        state.config.demo_mode,
        move || classify::check_paused(&st_thr),
        state.tube.shutdown_rx(),
        move |waiters| notify_users_library_changed(&st_mood, waiters),
        move |uid| notify_one_user_library_changed(&st_pers, uid),
        now,
    )
    .await?;
    Ok(Json(page))
}

async fn mix_detail_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(slug): Path<String>,
) -> ApiResult<Json<MusicPlaylistPage>> {
    let normalized = slug.trim().to_ascii_lowercase();
    if matches!(
        normalized.as_str(),
        "friends" | "friends_mix" | "friends-mix"
    ) {
        let db = state.db.clone();
        let crypto = state.crypto.clone();
        let uid = auth.user_id.clone();
        let page = blocking(move || {
            let conn = db.conn()?;
            crate::music::social::load_friends_playlist(&conn, &crypto, &uid)
        })
        .await?;
        return Ok(Json(page));
    }
    let kind =
        MixKind::parse(&slug).ok_or_else(|| ApiError::NotFound(format!("Unknown mix '{slug}'")))?;
    let now = Utc::now();
    let upstream = Arc::new(LiveUpstream::new(Arc::clone(&state)));
    let st_thr = Arc::clone(&state);
    let st_mood = Arc::clone(&state);
    let st_pers = Arc::clone(&state);
    let (page, _spawned) = mix_detail_with(
        &state.db,
        &state.tube.cache,
        &state.crypto,
        &state.music.personal,
        upstream,
        &auth.user_id,
        kind,
        state.config.demo_mode,
        move || classify::check_paused(&st_thr),
        state.tube.shutdown_rx(),
        move |waiters| notify_users_library_changed(&st_mood, waiters),
        move |uid| notify_one_user_library_changed(&st_pers, uid),
        now,
    )
    .await?;
    Ok(Json(page))
}

async fn stations_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
) -> ApiResult<Json<Vec<MusicStation>>> {
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let demo_mode = state.config.demo_mode;
    let list = blocking(move || {
        let conn = db.conn()?;
        list_stations_sync(&conn, &crypto, &uid, demo_mode)
    })
    .await?;
    Ok(Json(list))
}

async fn create_station_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Json(req): Json<MusicCreateStationRequest>,
) -> ApiResult<(StatusCode, Json<MusicStation>)> {
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let demo_mode = state.config.demo_mode;
    let now = Utc::now();
    let (created, station) =
        blocking(move || create_station_sync(&db, &crypto, &uid, demo_mode, &req, now)).await?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(station)))
}

async fn delete_station_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let db = state.db.clone();
    let uid = auth.user_id.clone();
    let sid = id.clone();
    blocking(move || delete_station_sync(&db, &uid, &sid)).await?;
    Ok(Json(json!({ "removed": true, "id": id })))
}

async fn station_tracks_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<String>,
    Query(q): Query<StationTracksQuery>,
) -> ApiResult<Json<MusicRadioPage>> {
    let now = Utc::now();
    let upstream = LiveUpstream::new(Arc::clone(&state));
    let page = build_station_tracks(
        &state.db,
        &state.tube.cache,
        &state.crypto,
        &upstream,
        &auth.user_id,
        &id,
        q.cursor.as_deref(),
        classify::check_paused(&state),
        now,
    )
    .await?;
    Ok(Json(page))
}

async fn history_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Query(q): Query<HistoryQuery>,
) -> ApiResult<Json<MusicPlayHistoryPage>> {
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let limit = q
        .limit
        .unwrap_or(HISTORY_DEFAULT_LIMIT)
        .clamp(1, HISTORY_MAX_LIMIT);
    let page = blocking(move || {
        let conn = db.conn()?;
        get_history_sync(
            &conn,
            &crypto,
            &uid,
            q.cursor.as_deref(),
            limit,
            q.q.as_deref(),
        )
    })
    .await?;
    Ok(Json(page))
}

async fn delete_history_item_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    let db = state.db.clone();
    let uid = auth.user_id.clone();
    let play = blocking(move || delete_history_item_sync(&db, &uid, id)).await?;
    state.music.personal.forget_plays(&auth.user_id, play);
    Ok(Json(json!({ "removed": true, "id": id })))
}

async fn clear_history_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
) -> ApiResult<Json<Value>> {
    let db = state.db.clone();
    let uid = auth.user_id.clone();
    let (cleared, plays) = blocking(move || clear_history_sync(&db, &uid)).await?;
    state.music.personal.forget_plays(&auth.user_id, plays);
    Ok(Json(json!({ "cleared": cleared })))
}

async fn replay_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Query(q): Query<ReplayQuery>,
) -> ApiResult<Json<MusicReplay>> {
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let now = Utc::now();
    let replay = blocking(move || {
        let conn = db.conn()?;
        build_replay_sync(
            &conn,
            &crypto,
            &uid,
            q.period.as_deref(),
            q.tz_offset_min.unwrap_or(0),
            now,
        )
    })
    .await?;
    Ok(Json(replay))
}

async fn onboarding_artists_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Query(q): Query<OnboardingArtistsQuery>,
) -> ApiResult<Json<MusicOnboardingArtistsResponse>> {
    let now = Utc::now();
    let upstream = LiveUpstream::new(Arc::clone(&state));
    let resp = onboarding_artists_with(
        &state.db,
        &state.tube.cache,
        &state.crypto,
        &upstream,
        &auth.user_id,
        q.q.as_deref(),
        state.config.demo_mode,
        classify::check_paused(&state),
        now,
    )
    .await?;
    Ok(Json(resp))
}

async fn submit_onboarding_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Json(req): Json<MusicOnboardingSubmitRequest>,
) -> ApiResult<Json<MusicOnboardingArtistsResponse>> {
    let now = Utc::now();
    let upstream = LiveUpstream::new(Arc::clone(&state));
    let outcome = submit_onboarding_with(
        &state.db,
        &state.tube.cache,
        &state.crypto,
        &upstream,
        &auth.user_id,
        state.config.demo_mode,
        classify::check_paused(&state),
        &req,
        now,
    )
    .await?;

    state.chat.send_to_user(
        &auth.user_id,
        WsServerEvent::MusicPrefsSynced {
            revision: outcome.prefs_revision,
            prefs_json: outcome.prefs_json,
        },
    );
    if let Some(lib_rev) = outcome.library_revision {
        state.chat.send_to_user(
            &auth.user_id,
            WsServerEvent::MusicLibraryChanged { revision: lib_rev },
        );
    }

    // Warm up to 5 picked artists once in the background outside the daily
    // budget without blocking the HTTP response so Home opens immediately and Top Picks appears.
    if !req.skipped && !outcome.picked_artist_ids.is_empty() && !state.config.demo_mode {
        let state_bg = Arc::clone(&state);
        let uid_bg = auth.user_id.clone();
        let picked_bg = outcome.picked_artist_ids.clone();
        tokio::spawn(async move {
            let upstream_bg = LiveUpstream::new(Arc::clone(&state_bg));
            let warmed = warm_onboarding_artists(
                &state_bg.tube.cache,
                &upstream_bg,
                &uid_bg,
                &picked_bg,
                || classify::check_paused(&state_bg),
                Utc::now(),
            )
            .await;
            if warmed > 0 {
                state_bg.music.personal.bump_cache_generation();
                notify_one_user_library_changed(&state_bg, &uid_bg);
            }
        });
    }

    Ok(Json(outcome.response))
}

// =============================================================================================
// Deterministic Seeding & PRNG
// =============================================================================================

fn iso_utc(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn day_bucket(now: DateTime<Utc>) -> String {
    format!("{:04}-{:02}-{:02}", now.year(), now.month(), now.day())
}

fn week_bucket(now: DateTime<Utc>) -> String {
    let iso = now.iso_week();
    format!("{:04}-W{:02}", iso.year(), iso.week())
}

fn deterministic_seed(user_id: &str, scope: &str, bucket: &str) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update(b"mchub-music-personal:v1:");
    hasher.update(user_id.as_bytes());
    hasher.update(b":");
    hasher.update(scope.as_bytes());
    hasher.update(b":");
    hasher.update(bucket.as_bytes());
    let digest = hasher.finalize();
    let mut buf = [0u8; 8];
    buf.copy_from_slice(&digest[..8]);
    u64::from_le_bytes(buf)
}

#[inline]
fn deterministic_tie_break(seed: u64, key: &str) -> u64 {
    pool_sample_hash(seed, key)
}

#[derive(Clone, Debug)]
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        if items.len() < 2 {
            return;
        }
        for i in (1..items.len()).rev() {
            let j = (self.next_u64() as usize) % (i + 1);
            items.swap(i, j);
        }
    }
}

// =============================================================================================
// Budgeted Background Upstream Seam (via `catalog::*` + `music_kv_cache`)
// =============================================================================================

/// Pages for the shared `personal:*` caches are read for [`SHARED_VIEWER`]; every reader annotates
/// and filters for the person it answers.
trait PersonalUpstream: Send + Sync {
    fn radio_tracks(
        &self,
        seed_ref: &str,
        cursor: Option<&str>,
        lane: Lane,
    ) -> impl Future<Output = ApiResult<MusicRadioPage>> + Send;

    fn artist_page(
        &self,
        artist_id: &str,
        lane: Lane,
    ) -> impl Future<Output = ApiResult<mchub_models::MusicArtistPage>> + Send;

    fn charts_page(
        &self,
        user_id: &str,
        country: Option<&str>,
        lane: Lane,
    ) -> impl Future<Output = ApiResult<MusicChartsPage>> + Send;

    fn moods_page(&self, lane: Lane) -> impl Future<Output = ApiResult<MusicShelfPage>> + Send;

    fn mood_detail_page(
        &self,
        token: &str,
        lane: Lane,
    ) -> impl Future<Output = ApiResult<MusicShelfPage>> + Send;

    fn ytm_playlist_page(
        &self,
        playlist_id: &str,
        cursor: Option<&str>,
        lane: Lane,
    ) -> impl Future<Output = ApiResult<MusicPlaylistPage>> + Send;

    fn search_artists(
        &self,
        user_id: &str,
        query: &str,
        lane: Lane,
    ) -> impl Future<Output = ApiResult<Vec<MusicArtistSummary>>> + Send;
}

struct LiveUpstream {
    state: Arc<AppState>,
}

impl LiveUpstream {
    fn new(state: Arc<AppState>) -> Self {
        Self { state }
    }
}

impl PersonalUpstream for LiveUpstream {
    async fn radio_tracks(
        &self,
        seed_ref: &str,
        cursor: Option<&str>,
        lane: Lane,
    ) -> ApiResult<MusicRadioPage> {
        catalog::radio_tracks(&self.state, SHARED_VIEWER, seed_ref, cursor, lane).await
    }

    async fn artist_page(
        &self,
        artist_id: &str,
        lane: Lane,
    ) -> ApiResult<mchub_models::MusicArtistPage> {
        catalog::artist_page_for(&self.state, SHARED_VIEWER, artist_id, lane).await
    }

    async fn charts_page(
        &self,
        user_id: &str,
        country: Option<&str>,
        lane: Lane,
    ) -> ApiResult<MusicChartsPage> {
        catalog::charts_page(&self.state, user_id, country, lane).await
    }

    async fn moods_page(&self, lane: Lane) -> ApiResult<MusicShelfPage> {
        catalog::moods_page(&self.state, lane).await
    }

    async fn mood_detail_page(&self, token: &str, lane: Lane) -> ApiResult<MusicShelfPage> {
        catalog::mood_detail_page(&self.state, SHARED_VIEWER, token, lane).await
    }

    async fn ytm_playlist_page(
        &self,
        playlist_id: &str,
        cursor: Option<&str>,
        lane: Lane,
    ) -> ApiResult<MusicPlaylistPage> {
        catalog::ytm_playlist_page(&self.state, SHARED_VIEWER, playlist_id, cursor, lane).await
    }

    async fn search_artists(
        &self,
        user_id: &str,
        query: &str,
        lane: Lane,
    ) -> ApiResult<Vec<MusicArtistSummary>> {
        catalog::search_artists(&self.state, user_id, query, lane).await
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StaleEnvelope<T> {
    fresh_until: i64,
    value: T,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CacheStatus<T> {
    Fresh(T),
    Stale(T),
    Missing,
}

impl<T> CacheStatus<T> {
    fn into_value(self) -> Option<T> {
        match self {
            Self::Fresh(v) | Self::Stale(v) => Some(v),
            Self::Missing => None,
        }
    }

    fn is_fresh(&self) -> bool {
        matches!(self, Self::Fresh(_))
    }
}

fn read_stale_kv<T: DeserializeOwned>(
    cache: &TubeCache,
    key: &str,
    now_unix: i64,
) -> CacheStatus<T> {
    let Ok(Some(raw)) = cache.get_music_kv_at(key, now_unix) else {
        return CacheStatus::Missing;
    };
    if let Ok(env) = serde_json::from_str::<StaleEnvelope<T>>(&raw) {
        if now_unix < env.fresh_until {
            CacheStatus::Fresh(env.value)
        } else {
            CacheStatus::Stale(env.value)
        }
    } else if let Ok(legacy) = serde_json::from_str::<T>(&raw) {
        // Legacy entry without envelope: SQLite `expires_at > now_unix` already succeeded.
        CacheStatus::Fresh(legacy)
    } else {
        CacheStatus::Missing
    }
}

fn write_stale_kv<T: Serialize>(
    cache: &TubeCache,
    key: &str,
    kind: &str,
    value: &T,
    fresh_ttl: Duration,
    retain_ttl: Duration,
    now_unix: i64,
) {
    let env = StaleEnvelope {
        fresh_until: now_unix.saturating_add(i64::try_from(fresh_ttl.as_secs()).unwrap_or(86_400)),
        value,
    };
    if let Ok(json) = serde_json::to_string(&env) {
        let _ = cache.put_music_kv_at(key, kind, &json, retain_ttl.max(fresh_ttl), now_unix);
    }
}

fn is_backoff_active(cache: &TubeCache, key: &str, now_unix: i64) -> bool {
    cache
        .get_music_kv_at(key, now_unix)
        .ok()
        .flatten()
        .is_some()
}

fn set_backoff(cache: &TubeCache, key: &str, now_unix: i64) {
    let _ = cache.put_music_kv_at(key, "personal_backoff", "1", REFRESH_BACKOFF_TTL, now_unix);
}

fn clear_backoff(cache: &TubeCache, key: &str) {
    let _ = cache.delete_music_kv(key);
}

#[derive(Clone, Debug, Default)]
struct PersonalRefreshPlan {
    radio_seed: Option<String>,
    artist_id: Option<String>,
}

impl PersonalRefreshPlan {
    fn needs_refresh(&self) -> bool {
        self.radio_seed.is_some() || self.artist_id.is_some()
    }
}

#[derive(Clone, Debug, Default)]
struct MoodRefreshPlan {
    needs_dir: bool,
    kinds_to_refresh: Vec<MixKind>,
}

impl MoodRefreshPlan {
    fn needs_refresh(&self) -> bool {
        self.needs_dir || !self.kinds_to_refresh.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ForYouFingerprint {
    day: String,
    demo_mode: bool,
    cache_generation: u64,
    library_revision: i64,
    prefs_revision: i64,
    user_plays_count: i64,
    user_plays_max_id: i64,
    user_track_state_count: i64,
    user_track_state_sig: i64,
    user_skips_count: i64,
    user_skips_max_id: i64,
    user_stations_count: i64,
    user_stations_max_created: String,
    user_playlists_rev_sum: i64,
    global_plays_max_id: i64,
    global_prefs_max_updated: String,
    minute_bucket: i64,
}

#[derive(Clone, Debug)]
struct ForYouMemoEntry {
    fingerprint: ForYouFingerprint,
    page: MusicForYouPage,
    personal_plan: PersonalRefreshPlan,
    touched_seq: u64,
}

/// Process-wide single-flight coordinator for non-blocking `For You` and `Mix` refreshes.
/// Ensures at most one shared mood-pool refresh per server and at most one personal upstream
/// refresh per user run concurrently, plus an O(1) unchanged-request fast-path memo.
pub struct PersonalRefreshCoordinator {
    mood_refresh_active: AtomicBool,
    user_refresh_active: Mutex<HashSet<String>>,
    mood_waiters: Mutex<HashSet<String>>,
    cache_generation: AtomicU64,
    memo_seq: AtomicU64,
    for_you_memo: Mutex<HashMap<String, ForYouMemoEntry>>,
    forgotten_plays: ForgottenPlays,
}

impl Default for PersonalRefreshCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

struct MoodRefreshGuard {
    coordinator: Arc<PersonalRefreshCoordinator>,
}

impl Drop for MoodRefreshGuard {
    fn drop(&mut self) {
        self.coordinator
            .mood_refresh_active
            .store(false, Ordering::Release);
        if let Ok(mut waiters) = self.coordinator.mood_waiters.lock() {
            waiters.clear();
        }
    }
}

struct UserRefreshGuard {
    coordinator: Arc<PersonalRefreshCoordinator>,
    user_id: String,
}

impl Drop for UserRefreshGuard {
    fn drop(&mut self) {
        if let Ok(mut active) = self.coordinator.user_refresh_active.lock() {
            active.remove(&self.user_id);
        }
    }
}

impl PersonalRefreshCoordinator {
    pub fn new() -> Self {
        Self {
            mood_refresh_active: AtomicBool::new(false),
            user_refresh_active: Mutex::new(HashSet::new()),
            mood_waiters: Mutex::new(HashSet::new()),
            cache_generation: AtomicU64::new(1),
            memo_seq: AtomicU64::new(0),
            for_you_memo: Mutex::new(HashMap::new()),
            forgotten_plays: ForgottenPlays::default(),
        }
    }

    /// Remembers plays that were removed from the history of `user_id`.
    pub fn forget_plays(&self, user_id: &str, client_play_ids: impl IntoIterator<Item = String>) {
        self.forgotten_plays.add(user_id, client_play_ids);
    }

    /// Whether this play was removed from the history and must stay out of it.
    pub fn is_forgotten_play(&self, user_id: &str, client_play_id: &str) -> bool {
        self.forgotten_plays.contains(user_id, client_play_id)
    }

    pub fn is_mood_refresh_active(&self) -> bool {
        self.mood_refresh_active.load(Ordering::Acquire)
    }

    #[allow(dead_code)]
    pub fn is_user_refresh_active(&self, user_id: &str) -> bool {
        self.user_refresh_active
            .lock()
            .map(|s| s.contains(user_id))
            .unwrap_or(false)
    }

    pub fn cache_generation(&self) -> u64 {
        self.cache_generation.load(Ordering::Acquire)
    }

    pub fn bump_cache_generation(&self) -> u64 {
        self.cache_generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn get_memo(
        &self,
        user_id: &str,
        fp: &ForYouFingerprint,
    ) -> Option<(MusicForYouPage, PersonalRefreshPlan)> {
        let mut guard = self.for_you_memo.lock().ok()?;
        let entry = guard.get_mut(user_id)?;
        if &entry.fingerprint == fp {
            entry.touched_seq = self.memo_seq.fetch_add(1, Ordering::Relaxed) + 1;
            Some((entry.page.clone(), entry.personal_plan.clone()))
        } else {
            None
        }
    }

    fn put_memo(
        &self,
        user_id: &str,
        fingerprint: ForYouFingerprint,
        page: MusicForYouPage,
        personal_plan: PersonalRefreshPlan,
    ) {
        let Ok(mut guard) = self.for_you_memo.lock() else {
            return;
        };
        let seq = self.memo_seq.fetch_add(1, Ordering::Relaxed) + 1;
        guard.insert(
            user_id.to_string(),
            ForYouMemoEntry {
                fingerprint,
                page,
                personal_plan,
                touched_seq: seq,
            },
        );
        if guard.len() > FOR_YOU_MEMO_MAX_USERS {
            if let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, v)| v.touched_seq)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
    }

    fn record_mood_waiter(&self, user_id: &str) {
        if !user_id.trim().is_empty() {
            if let Ok(mut w) = self.mood_waiters.lock() {
                w.insert(user_id.to_string());
            }
        }
    }

    fn snapshot_mood_waiters(&self) -> Vec<String> {
        self.mood_waiters
            .lock()
            .map(|w| w.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Starts the single server-wide shared mood-pool background refresh task if one is not
    /// already running, YouTube is not throttled, and the server is not shutting down.
    #[allow(clippy::too_many_arguments)]
    fn try_spawn_shared_mood_refresh<U, T, N>(
        self: &Arc<Self>,
        cache: TubeCache,
        upstream: Arc<U>,
        trigger_user_id: String,
        priority_kind: Option<MixKind>,
        is_throttled: T,
        shutdown: watch::Receiver<bool>,
        on_added: N,
        now: DateTime<Utc>,
    ) -> Option<tokio::task::JoinHandle<usize>>
    where
        U: PersonalUpstream + 'static,
        T: Fn() -> bool + Send + Sync + 'static,
        N: Fn(&[String]) + Send + Sync + 'static,
    {
        if is_throttled() || *shutdown.borrow() {
            return None;
        }
        self.record_mood_waiter(&trigger_user_id);
        if self
            .mood_refresh_active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return None;
        }
        let coordinator = Arc::clone(self);
        Some(tokio::spawn(async move {
            let _guard = MoodRefreshGuard {
                coordinator: Arc::clone(&coordinator),
            };
            run_shared_mood_refresh(
                coordinator,
                cache,
                upstream,
                priority_kind,
                is_throttled,
                shutdown,
                on_added,
                now,
            )
            .await
        }))
    }

    /// Starts the single per-user personal upstream refresh task (1 radio + 1 artist max,
    /// strictly within `MAX_DAILY_UPSTREAM_CALLS_PER_USER`) if none is running for `user_id`,
    /// YouTube is not throttled, and the server is not shutting down.
    #[allow(clippy::too_many_arguments)]
    fn try_spawn_user_personal_refresh<U, T, N>(
        self: &Arc<Self>,
        cache: TubeCache,
        upstream: Arc<U>,
        user_id: String,
        plan: PersonalRefreshPlan,
        is_throttled: T,
        shutdown: watch::Receiver<bool>,
        on_added: N,
        now: DateTime<Utc>,
    ) -> Option<tokio::task::JoinHandle<usize>>
    where
        U: PersonalUpstream + 'static,
        T: Fn() -> bool + Send + Sync + 'static,
        N: Fn(&str) + Send + Sync + 'static,
    {
        if !plan.needs_refresh() || is_throttled() || *shutdown.borrow() {
            return None;
        }
        if remaining_daily_budget(&cache, &user_id, now) == 0 {
            return None;
        }
        {
            let Ok(mut active) = self.user_refresh_active.lock() else {
                return None;
            };
            if !active.insert(user_id.clone()) {
                return None;
            }
        }
        let coordinator = Arc::clone(self);
        Some(tokio::spawn(async move {
            let _guard = UserRefreshGuard {
                coordinator: Arc::clone(&coordinator),
                user_id: user_id.clone(),
            };
            run_user_personal_refresh(
                coordinator,
                cache,
                upstream,
                user_id,
                plan,
                is_throttled,
                shutdown,
                on_added,
                now,
            )
            .await
        }))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DailyBudgetEntry {
    calls: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum CachedRadioEntry {
    Hit(MusicRadioPage),
    Negative,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum CachedArtistEntry {
    Hit(CachedArtistSnippet),
    Negative,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CachedArtistSnippet {
    top_tracks: Vec<MusicTrack>,
    related_items: Vec<MusicItem>,
    #[serde(default)]
    albums: Vec<MusicAlbumSummary>,
}

fn extract_artist_snippet(page: mchub_models::MusicArtistPage) -> CachedArtistSnippet {
    let mut top_tracks = Vec::new();
    let mut related_items = Vec::new();
    let mut albums = Vec::new();
    let mut seen_album_ids: HashSet<String> = HashSet::new();
    let artist_ref = MusicArtistRef {
        id: (!page.artist.id.trim().is_empty()).then(|| page.artist.id.clone()),
        name: page.artist.name.clone(),
    };
    for shelf in page.shelves {
        let title_lc = shelf.title.to_ascii_lowercase();
        let is_similar = title_lc.contains("similar")
            || title_lc.contains("fans might")
            || title_lc.contains("related")
            || title_lc.contains("featured");
        for item in shelf.items {
            let clean = strip_item_user_state(item);
            match &clean {
                MusicItem::Track(t) if !is_similar && top_tracks.len() < 15 => {
                    top_tracks.push(t.clone());
                }
                MusicItem::Album(alb)
                    if !is_similar
                        && albums.len() < 10
                        && !alb.id.trim().is_empty()
                        && seen_album_ids.insert(alb.id.clone()) =>
                {
                    let mut owned = alb.clone();
                    if owned.artists.is_empty() && !artist_ref.name.trim().is_empty() {
                        owned.artists.push(artist_ref.clone());
                    }
                    albums.push(owned);
                }
                _ => {}
            }
            if (is_similar || matches!(clean, MusicItem::Album(_) | MusicItem::Artist(_)))
                && related_items.len() < 16
            {
                related_items.push(clean);
            }
        }
    }
    CachedArtistSnippet {
        top_tracks,
        related_items,
        albums,
    }
}

fn load_cached_artist_snippet(
    cache: &TubeCache,
    artist_id: &str,
    now: DateTime<Utc>,
) -> Option<CachedArtistSnippet> {
    let cache_key = format!("personal:artist:{artist_id}");
    match read_stale_kv::<CachedArtistEntry>(cache, &cache_key, now.timestamp()).into_value()? {
        CachedArtistEntry::Hit(snippet) => Some(snippet),
        CachedArtistEntry::Negative => None,
    }
}

fn is_throttle_api_error(err: &ApiError) -> bool {
    match err {
        ApiError::ServiceUnavailable(_) | ApiError::TooManyRequests(_) => true,
        other => matches!(
            other.status_code(),
            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
        ),
    }
}

/// First-evening background warmup after onboarding finishes:
/// loads up to 5 picked artist pages once per user on `Lane::Background`, outside the daily
/// background budget, and stops immediately if YouTube throttles.
async fn warm_onboarding_artists<U: PersonalUpstream, F: Fn() -> bool>(
    cache: &TubeCache,
    upstream: &U,
    user_id: &str,
    picked_artist_ids: &[String],
    is_throttled: F,
    now: DateTime<Utc>,
) -> usize {
    let mut targets: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for raw in picked_artist_ids {
        let id = raw.trim();
        if is_valid_music_entity_id(id) && id != "art_various" && seen.insert(id.to_string()) {
            targets.push(id.to_string());
            if targets.len() >= ONBOARDING_WARMUP_MAX_ARTISTS {
                break;
            }
        }
    }
    if targets.is_empty() {
        return 0;
    }

    let now_unix = now.timestamp();
    let marker_key = format!("personal:onboarding_warm:{user_id}");
    if cache
        .get_music_kv_at(&marker_key, now_unix)
        .ok()
        .flatten()
        .is_some()
    {
        return 0;
    }
    let _ = cache.put_music_kv_at(
        &marker_key,
        "personal_onboarding_warm",
        "1",
        ONBOARDING_WARMUP_MARKER_TTL,
        now_unix,
    );

    // Record the user's picked artists in cache so `For You` reads all 5 warmed snippets immediately.
    let picks_key = format!("personal:onboarding_picks:{user_id}");
    if let Ok(json) = serde_json::to_string(&targets) {
        let _ = cache.put_music_kv_at(
            &picks_key,
            "personal_onboarding_picks",
            &json,
            ONBOARDING_PICKS_TTL,
            now_unix,
        );
    }

    let mut warmed = 0usize;
    for arid in targets {
        if is_throttled() {
            break;
        }
        let cache_key = format!("personal:artist:{arid}");
        if matches!(
            read_stale_kv::<CachedArtistEntry>(cache, &cache_key, now_unix),
            CacheStatus::Fresh(CachedArtistEntry::Hit(_))
        ) {
            warmed += 1;
            continue;
        }
        match upstream.artist_page(&arid, Lane::Background).await {
            Ok(page) => {
                let snippet = extract_artist_snippet(page);
                write_stale_kv(
                    cache,
                    &cache_key,
                    "personal_artist",
                    &CachedArtistEntry::Hit(snippet),
                    ARTIST_CACHE_TTL,
                    STALE_RETENTION_TTL,
                    now_unix,
                );
                warmed += 1;
            }
            Err(err) => {
                if is_throttle_api_error(&err) {
                    break;
                }
                if !matches!(
                    read_stale_kv::<CachedArtistEntry>(cache, &cache_key, now_unix).into_value(),
                    Some(CachedArtistEntry::Hit(_))
                ) {
                    write_stale_kv(
                        cache,
                        &cache_key,
                        "personal_artist",
                        &CachedArtistEntry::Negative,
                        NEGATIVE_CACHE_TTL,
                        NEGATIVE_CACHE_TTL,
                        now_unix,
                    );
                }
            }
        }
    }
    warmed
}

fn load_onboarding_pick_ids(cache: &TubeCache, user_id: &str, now: DateTime<Utc>) -> Vec<String> {
    let key = format!("personal:onboarding_picks:{user_id}");
    cache
        .get_music_kv_at(&key, now.timestamp())
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .unwrap_or_default()
}

/// Strips per-user state before storing shared catalog items in `music_kv_cache`
/// so User A's personal state can never leak to User B via the shared cache.
fn strip_track_user_state(mut track: MusicTrack) -> MusicTrack {
    let unavailable = track.state.unavailable;
    track.state = MusicTrackState {
        unavailable,
        ..Default::default()
    };
    track.added_at = None;
    track.last_played_at = None;
    track.play_count = 0;
    track
}

fn strip_item_user_state(item: MusicItem) -> MusicItem {
    match item {
        MusicItem::Track(t) => MusicItem::Track(strip_track_user_state(t)),
        MusicItem::Video(t) => MusicItem::Video(strip_track_user_state(t)),
        MusicItem::Album(mut a) => {
            a.in_library = false;
            a.favorite = false;
            a.library_track_count = None;
            MusicItem::Album(a)
        }
        MusicItem::Artist(mut a) => {
            a.in_library = false;
            a.favorite = false;
            MusicItem::Artist(a)
        }
        other => other,
    }
}

fn remaining_daily_budget(cache: &TubeCache, user_id: &str, now: DateTime<Utc>) -> u32 {
    let key = format!("personal:budget:{user_id}:{}", day_bucket(now));
    let current = cache
        .get_music_kv_at(&key, now.timestamp())
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<DailyBudgetEntry>(&raw).ok())
        .map(|e| e.calls)
        .unwrap_or(0);
    MAX_DAILY_UPSTREAM_CALLS_PER_USER.saturating_sub(current)
}

fn consume_daily_budget(cache: &TubeCache, user_id: &str, now: DateTime<Utc>) -> bool {
    let key = format!("personal:budget:{user_id}:{}", day_bucket(now));
    let now_unix = now.timestamp();
    let current = cache
        .get_music_kv_at(&key, now_unix)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<DailyBudgetEntry>(&raw).ok())
        .map(|e| e.calls)
        .unwrap_or(0);
    if current >= MAX_DAILY_UPSTREAM_CALLS_PER_USER {
        return false;
    }
    let next = DailyBudgetEntry { calls: current + 1 };
    if let Ok(json) = serde_json::to_string(&next) {
        let _ = cache.put_music_kv_at(&key, "personal_budget", &json, BUDGET_CACHE_TTL, now_unix);
    }
    true
}

#[allow(clippy::too_many_arguments)]
async fn fetch_radio_with_policy<U: PersonalUpstream>(
    cache: &TubeCache,
    upstream: &U,
    user_id: &str,
    seed_ref: &str,
    cursor: Option<&str>,
    throttled: bool,
    now: DateTime<Utc>,
    consume_budget: bool,
    lane: Lane,
) -> Option<MusicRadioPage> {
    if !is_valid_music_track_ref(seed_ref) {
        return None;
    }
    let cursor_part = cursor.unwrap_or("first");
    let cache_key = format!("personal:radio:{seed_ref}:{cursor_part}");
    let now_unix = now.timestamp();

    // 1. Always check shared `music_kv_cache` first (0 upstream calls, works even when throttled).
    let stale_fallback = match read_stale_kv::<CachedRadioEntry>(cache, &cache_key, now_unix) {
        CacheStatus::Fresh(CachedRadioEntry::Hit(page)) => return Some(page),
        CacheStatus::Fresh(CachedRadioEntry::Negative) => return None,
        CacheStatus::Stale(CachedRadioEntry::Hit(page)) => Some(page),
        CacheStatus::Stale(CachedRadioEntry::Negative) | CacheStatus::Missing => None,
    };

    // 2. Never touch YouTube while throttled; enforce per-user daily budget only for background calls.
    if throttled || (consume_budget && !consume_daily_budget(cache, user_id, now)) {
        return stale_fallback;
    }

    // 3. Call through the contract seam on the requested lane.
    match upstream.radio_tracks(seed_ref, cursor, lane).await {
        Ok(mut page) => {
            page.tracks = page
                .tracks
                .into_iter()
                .map(strip_track_user_state)
                .collect();
            let ttl = if cursor.is_none() {
                PERSONAL_RADIO_CACHE_TTL
            } else {
                RADIO_CACHE_TTL
            };
            write_stale_kv(
                cache,
                &cache_key,
                "personal_radio",
                &CachedRadioEntry::Hit(page.clone()),
                ttl,
                STALE_RETENTION_TTL,
                now_unix,
            );
            Some(page)
        }
        Err(_) => {
            if stale_fallback.is_none() {
                write_stale_kv(
                    cache,
                    &cache_key,
                    "personal_radio",
                    &CachedRadioEntry::Negative,
                    NEGATIVE_CACHE_TTL,
                    NEGATIVE_CACHE_TTL,
                    now_unix,
                );
            }
            stale_fallback
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_artist_snippet_with_policy<U: PersonalUpstream>(
    cache: &TubeCache,
    upstream: &U,
    user_id: &str,
    artist_id: &str,
    throttled: bool,
    now: DateTime<Utc>,
    consume_budget: bool,
    lane: Lane,
) -> Option<CachedArtistSnippet> {
    if !is_valid_music_entity_id(artist_id) || artist_id == "art_various" {
        return None;
    }
    let cache_key = format!("personal:artist:{artist_id}");
    let now_unix = now.timestamp();

    let stale_fallback = match read_stale_kv::<CachedArtistEntry>(cache, &cache_key, now_unix) {
        CacheStatus::Fresh(CachedArtistEntry::Hit(snippet)) => return Some(snippet),
        CacheStatus::Fresh(CachedArtistEntry::Negative) => return None,
        CacheStatus::Stale(CachedArtistEntry::Hit(snippet)) => Some(snippet),
        CacheStatus::Stale(CachedArtistEntry::Negative) | CacheStatus::Missing => None,
    };

    if throttled || (consume_budget && !consume_daily_budget(cache, user_id, now)) {
        return stale_fallback;
    }

    match upstream.artist_page(artist_id, lane).await {
        Ok(page) => {
            let snippet = extract_artist_snippet(page);
            write_stale_kv(
                cache,
                &cache_key,
                "personal_artist",
                &CachedArtistEntry::Hit(snippet.clone()),
                ARTIST_CACHE_TTL,
                STALE_RETENTION_TTL,
                now_unix,
            );
            Some(snippet)
        }
        Err(_) => {
            if stale_fallback.is_none() {
                write_stale_kv(
                    cache,
                    &cache_key,
                    "personal_artist",
                    &CachedArtistEntry::Negative,
                    NEGATIVE_CACHE_TTL,
                    NEGATIVE_CACHE_TTL,
                    now_unix,
                );
            }
            stale_fallback
        }
    }
}
