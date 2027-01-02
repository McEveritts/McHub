//! Music playback, play-event recording, queue sync, and song cache routes.

use crate::auth::{self, OptionalConnectInfo};
use crate::error::{ApiError, ApiResult};
use crate::music::catalog;
use crate::music::library::ensure_canonical_track;
use crate::music::song_cache;
use crate::music::store::{self, TrackMintInput, TrackSourceInput, TrackSourceKind};
use crate::music::{demo, social, MusicAuthUser};
use crate::state::AppState;
use crate::tube::proxy::reextract_response;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use mchub_models::{
    is_valid_music_track_ref, is_valid_yt_video_id, MusicPlayback, MusicQueueState,
    MusicRecordPlayRequest, MusicTrack, WsServerEvent, MUSIC_QUEUE_MAX_ITEMS,
};
use mchub_youtube::Lane;
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Minimum listening duration (milliseconds) for a play to count regardless of track length.
pub const PLAY_COUNT_MIN_MS: u64 = 30_000;
const MAX_CLIENT_PLAY_ID_LEN: usize = 128;
const MAX_SOURCE_KIND_LEN: usize = 64;
const MAX_SOURCE_ID_LEN: usize = 128;
const MAX_DEVICE_ID_LEN: usize = 128;
const DEFAULT_THROTTLE_RETRY_SECS: u64 = 120;
/// Upper bound on reported `ms_played` when track duration is unknown (6 hours).
const MAX_PLAY_MS_UNKNOWN: u64 = 6 * 60 * 60 * 1_000;
/// Hard ceiling on reported `ms_played` even for very long mixes (12 hours).
const MAX_PLAY_MS_ABSOLUTE: u64 = 12 * 60 * 60 * 1_000;

#[derive(Debug, Deserialize)]
struct PlayQuery {
    refresh: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CacheQuery {
    sig: Option<String>,
}

/// Response returned by `POST /api/hub/music/plays`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicRecordPlayResponse {
    pub ok: bool,
    #[serde(rename = "ref")]
    pub track_ref: String,
    pub counted: bool,
    pub duplicate: bool,
    pub play_count: u64,
}

#[derive(Clone, Debug, Serialize)]
struct PlaybackThrottledBody {
    error: String,
    code: &'static str,
    retry_after_secs: u64,
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/tracks/{track_ref}/play", get(play_handler))
        .route("/plays", post(record_play_handler))
        .route("/queue", get(get_queue_handler).put(put_queue_handler))
        .route("/queue/position", post(save_queue_position_handler))
        .route("/cache/{video_id}", get(cache_stream_handler))
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> ApiResult<T> + Send + 'static,
) -> ApiResult<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))?
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn is_truthy(raw: Option<&str>) -> bool {
    raw.map(str::trim)
        .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

/// A play counts at 30 seconds or 50% of track duration, whichever comes first.
pub fn play_qualifies(ms_played: u64, duration_ms: Option<u64>, completed: bool) -> bool {
    if ms_played >= PLAY_COUNT_MIN_MS {
        return true;
    }
    if let Some(dur) = duration_ms.filter(|d| *d > 0) {
        if ms_played.saturating_mul(2) >= dur {
            return true;
        }
    }
    completed && duration_ms.is_none() && ms_played > 0
}

fn looks_like_region_block(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    [
        "country",
        "region",
        "location",
        "territory",
        "geo",
        "not available in your",
        "blocked it in your",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Estimates when YouTube playback is next expected to accept requests based on
/// open player client circuit breakers.
fn estimate_retry_after_secs(state: &AppState) -> u64 {
    let now = Utc::now().timestamp();
    let health = state.tube.engine.health();
    let shortest = health
        .clients
        .iter()
        .filter(|c| c.role.as_deref() == Some("player") && !c.healthy)
        .filter_map(|c| c.backoff_until.as_deref())
        .filter_map(|ts| DateTime::parse_from_rfc3339(ts).ok())
        .map(|dt| dt.timestamp() - now)
        .filter(|rem| *rem > 0)
        .min();
    shortest
        .and_then(|s| u64::try_from(s).ok())
        .unwrap_or(DEFAULT_THROTTLE_RETRY_SECS)
        .clamp(5, 3_600)
}

fn format_retry_hint(secs: u64) -> String {
    if secs < 60 {
        format!("about {secs} seconds")
    } else if secs < 90 {
        "about 1 minute".to_string()
    } else if secs < 3_600 {
        format!("about {} minutes", (secs + 30) / 60)
    } else {
        "about 1 hour".to_string()
    }
}

/// Converts extraction / resolution errors into clear, honest player responses:
/// - `503 music_throttled` + `Retry-After` + `retry_after_secs` when YouTube throttles
/// - `451 music_region_blocked` when geo-restricted
/// - `410 track_unavailable` when missing, private, removed, or no playable audio exists
/// - `502 music_network_error` on upstream network / gateway errors
pub(crate) fn map_playback_error(state: &AppState, err: ApiError) -> Response {
    match &err {
        ApiError::BadRequest(_) | ApiError::Unauthorized(_) | ApiError::Forbidden(_) => {
            err.into_response()
        }
        ApiError::ServiceUnavailable(_) => {
            let secs = estimate_retry_after_secs(state);
            let hint = format_retry_hint(secs);
            let body = PlaybackThrottledBody {
                error: format!(
                    "YouTube is temporarily throttling music playback. Try again in {hint}."
                ),
                code: "music_throttled",
                retry_after_secs: secs,
            };
            let mut resp = (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response();
            if let Ok(val) = HeaderValue::from_str(&secs.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, val);
            }
            resp
        }
        ApiError::Custom {
            status,
            code,
            message,
        } if *status == StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS
            || *code == "tube_not_playable" =>
        {
            if looks_like_region_block(message) {
                ApiError::with_code(
                    StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
                    "music_region_blocked",
                    "This song is not available in this server's region.",
                )
                .into_response()
            } else {
                ApiError::with_code(
                    StatusCode::GONE,
                    "track_unavailable",
                    "This song is currently unavailable; try Find Replacement.",
                )
                .into_response()
            }
        }
        ApiError::Custom { status, .. } if *status == StatusCode::GONE => err.into_response(),
        ApiError::NotFound(_) => ApiError::with_code(
            StatusCode::GONE,
            "track_unavailable",
            "This song is currently unavailable; try Find Replacement.",
        )
        .into_response(),
        ApiError::BadGateway(msg) => {
            let lower = msg.to_ascii_lowercase();
            if lower.contains("no playable formats") {
                ApiError::with_code(
                    StatusCode::GONE,
                    "track_unavailable",
                    "This song is currently unavailable; try Find Replacement.",
                )
                .into_response()
            } else {
                ApiError::with_code(
                    StatusCode::BAD_GATEWAY,
                    "music_network_error",
                    "Could not reach YouTube to load this song. Check the server connection and try again.",
                )
                .into_response()
            }
        }
        _ => err.into_response(),
    }
}

fn load_existing_track(state: &AppState, track_ref: &str) -> ApiResult<Option<MusicTrack>> {
    let Some(track_id) = state.music.store.resolve_existing_track_id(track_ref)? else {
        return Ok(None);
    };
    state
        .music
        .store
        .load_track(store::SHARED_VIEWER, &track_id)
}

fn build_cached_playback(
    state: &AppState,
    user_id: &str,
    canonical_ref: String,
    existing: Option<&MusicTrack>,
    meta: song_cache::CachedSongMeta,
    is_video_audio: bool,
) -> MusicPlayback {
    let expires_at =
        (Utc::now() + ChronoDuration::hours(24)).to_rfc3339_opts(SecondsFormat::Secs, true);
    let duration_ms = if meta.duration_ms > 0 {
        meta.duration_ms
    } else {
        existing.and_then(|t| t.duration_ms).unwrap_or(0)
    };
    let music_video_id = existing.and_then(|t| t.music_video_id.clone());
    MusicPlayback {
        track_ref: canonical_ref,
        video_id: meta.video_id.clone(),
        music_video_id,
        url: song_cache::signed_cache_url(&state.crypto, user_id, &meta.video_id),
        mime: meta.mime,
        duration_ms,
        loudness_centi_db: meta.loudness_centi_db,
        expires_at,
        cached: true,
        is_video_audio,
    }
}

struct MintAfterPlay<'a> {
    track_ref: &'a str,
    existing: Option<&'a MusicTrack>,
    video_id: &'a str,
    kind: TrackSourceKind,
    duration_ms: Option<u64>,
    fallback_title: Option<&'a str>,
    is_video_audio: bool,
    learned: &'a [TrackSourceInput],
}

fn explicit_not_allowed() -> ApiError {
    ApiError::with_code(
        StatusCode::FORBIDDEN,
        "explicit_not_allowed",
        "Explicit songs are turned off in your Music settings.",
    )
}

/// [`mint_after_play`] for `user_id`. Whether a song is explicit is often only known once it has a
/// record, so a song nobody here has seen before is checked now.
async fn mint_for_listener(
    state: &Arc<AppState>,
    user_id: &str,
    p: MintAfterPlay<'_>,
) -> ApiResult<String> {
    let is_new = p.existing.is_none();
    let track_id = mint_after_play(state, p).await?;
    if is_new {
        let (st, uid, tid) = (Arc::clone(state), user_id.to_string(), track_id.clone());
        blocking(move || {
            let explicit = load_existing_track(&st, &tid)?.is_some_and(|t| t.explicit);
            if explicit && !catalog::load_allow_explicit(&*st.db.conn()?, &uid) {
                return Err(explicit_not_allowed());
            }
            Ok(())
        })
        .await?;
    }
    Ok(track_id)
}

/// True for an answer that means the video itself is gone or blocked for good. A limited session,
/// a busy moment or another region says nothing about the song.
fn is_song_gone(err: &ApiError) -> bool {
    match err {
        // YouTube refusing the request as a whole also says 404.
        ApiError::NotFound(message) => !message.contains("HTTP 404"),
        ApiError::Custom { code, message, .. } => {
            *code == "tube_not_playable"
                && !looks_like_region_block(message)
                && !is_plain_sign_in_request(message)
        }
        _ => false,
    }
}

/// True if YouTube only asked to sign in, as it does with a limited session whatever the video is.
/// For a private, members-only or age-restricted video it names that reason.
fn is_plain_sign_in_request(message: &str) -> bool {
    let message = message.to_lowercase();
    message.contains("(login_required)")
        && !["your age", "private", "member"]
            .iter()
            .any(|reason| message.contains(reason))
}

/// Answers a play that failed. A song that is gone is marked for everyone, which offers Find
/// Replacement and leaves it out of mixes, until [`store::MusicStore::forget_old_unavailable`].
async fn fail_play(
    state: &Arc<AppState>,
    user_id: &str,
    song: Option<&MusicTrack>,
    err: ApiError,
) -> Response {
    if let Some(song) = song.filter(|_| is_song_gone(&err)) {
        let (store, uid, tid) = (
            state.music.store.clone(),
            user_id.to_string(),
            song.track_ref.clone(),
        );
        match blocking(move || store.mark_unavailable(&uid, &tid)).await {
            Ok(revision) => state
                .chat
                .send_to_user(user_id, WsServerEvent::MusicLibraryChanged { revision }),
            Err(mark_err) => {
                tracing::warn!(error = %mark_err, "Failed to mark a song that no longer plays");
            }
        }
    }
    map_playback_error(state, err)
}

async fn mint_after_play(state: &Arc<AppState>, p: MintAfterPlay<'_>) -> ApiResult<String> {
    let mut input = match p.existing {
        // All a play can add to a known song is where it plays from.
        Some(song) if !song.artists.is_empty() => TrackMintInput::default(),
        // Without the catalogue, the title of the stream has to do until the next play.
        _ => catalog::track_info(state, p.track_ref, Lane::Foreground)
            .await
            .unwrap_or_default(),
    };
    if let Some(song) = p.existing {
        input.track_ref = Some(song.track_ref.clone());
    } else if input.track_ref.is_none() {
        input.track_ref = Some(p.track_ref.to_string());
    }
    if input.title.trim().is_empty() {
        if let Some(title) = p.fallback_title.map(str::trim).filter(|t| !t.is_empty()) {
            input.title = title.to_string();
        }
    }
    if input.duration_ms.is_none() {
        input.duration_ms = p.duration_ms.filter(|d| *d > 0);
    }
    if !input.sources.iter().any(|s| s.video_id == p.video_id) {
        input.sources.push(TrackSourceInput {
            video_id: p.video_id.to_string(),
            kind: p.kind,
            duration_ms: p.duration_ms.filter(|d| *d > 0),
            is_primary: !p.is_video_audio,
        });
    }
    for extra in p.learned {
        if !input.sources.iter().any(|s| s.video_id == extra.video_id) {
            input.sources.push(extra.clone());
        }
    }

    let store = state.music.store.clone();
    blocking(move || store.resolve_or_mint(&input)).await
}

// =============================================================================================
// GET /api/hub/music/tracks/{track_ref}/play?refresh=
// =============================================================================================

async fn play_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(track_ref): Path<String>,
    Query(q): Query<PlayQuery>,
) -> Response {
    if !is_valid_music_track_ref(&track_ref) {
        return ApiError::BadRequest("Invalid track reference".into()).into_response();
    }
    let force_refresh = is_truthy(q.refresh.as_deref());

    // 1. Load any existing canonical record without minting yet.
    let existing = {
        let st = Arc::clone(&state);
        let uid = auth.user_id.clone();
        let tref = track_ref.clone();
        let found = blocking(move || {
            let existing = load_existing_track(&st, &tref)?;
            // Pages leave explicit songs out, but a shared card or a room can still name one.
            let explicit = match &existing {
                Some(track) => track.explicit,
                None => catalog::seen_track_info(&st.tube.cache, &tref).is_some_and(|t| t.explicit),
            };
            if explicit && !catalog::load_allow_explicit(&*st.db.conn()?, &uid) {
                return Err(explicit_not_allowed());
            }
            Ok(existing)
        });
        match found.await {
            Ok(found) => found,
            Err(err) => return err.into_response(),
        }
    };
    if state.config.demo_mode {
        return match demo::play_track(&track_ref) {
            Ok(playback) => Json(playback).into_response(),
            Err(err) => map_playback_error(&state, err),
        };
    }
    if existing.as_ref().is_some_and(|t| t.state.unavailable) {
        return map_playback_error(
            &state,
            ApiError::with_code(
                StatusCode::GONE,
                "track_unavailable",
                "This song is currently unavailable; try Find Replacement.",
            ),
        );
    }

    // 2. Song-cache fast path: if the server song cache is enabled and already holds a
    //    verified copy for this track's known video_id, serve it immediately with zero
    //    upstream YouTube calls (plays even while YouTube is throttled).
    if state.music.song_cache.enabled() {
        let known_vid = existing
            .as_ref()
            .and_then(|t| t.video_id.clone())
            .or_else(|| track_ref.strip_prefix("yt:").map(str::to_string));
        if let Some(cand_vid) = known_vid {
            let cache = state.music.song_cache.clone();
            let vid_lookup = cand_vid.clone();
            let cached = blocking(move || Ok(cache.open_verified(&vid_lookup)))
                .await
                .ok()
                .flatten();
            if let Some((meta, _path)) = cached {
                let is_video = existing.as_ref().is_some_and(|t| t.is_video);
                let kind = if is_video {
                    TrackSourceKind::Omv
                } else {
                    TrackSourceKind::Atv
                };
                let canonical_ref = match existing.as_ref() {
                    Some(t) => t.track_ref.clone(),
                    None => match mint_for_listener(
                        &state,
                        &auth.user_id,
                        MintAfterPlay {
                            track_ref: &track_ref,
                            existing: None,
                            video_id: &meta.video_id,
                            kind,
                            duration_ms: (meta.duration_ms > 0).then_some(meta.duration_ms),
                            fallback_title: None,
                            is_video_audio: is_video,
                            learned: &[],
                        },
                    )
                    .await
                    {
                        Ok(id) => id,
                        Err(err) => return err.into_response(),
                    },
                };
                let playback = build_cached_playback(
                    &state,
                    &auth.user_id,
                    canonical_ref,
                    existing.as_ref(),
                    meta,
                    is_video,
                );
                return Json(playback).into_response();
            }
        }
    }

    // 3. Resolve the best playable audio video_id via the Catalogue seam.
    let resolved =
        match catalog::resolve_audio(&state, &auth.user_id, &track_ref, Lane::Foreground).await {
            Ok(res) => res,
            Err(err) => return fail_play(&state, &auth.user_id, existing.as_ref(), err).await,
        };

    // 4. Second song-cache check in case `resolve_audio` mapped an OMV id to an already-cached ATV id.
    if state.music.song_cache.enabled() {
        let cache = state.music.song_cache.clone();
        let resolved_vid = resolved.video_id.clone();
        let cached = blocking(move || Ok(cache.open_verified(&resolved_vid)))
            .await
            .ok()
            .flatten();
        if let Some((meta, _path)) = cached {
            let canonical_ref = match mint_for_listener(
                &state,
                &auth.user_id,
                MintAfterPlay {
                    track_ref: &track_ref,
                    existing: existing.as_ref(),
                    video_id: &resolved.video_id,
                    kind: resolved.kind,
                    duration_ms: resolved
                        .duration_ms
                        .or((meta.duration_ms > 0).then_some(meta.duration_ms)),
                    fallback_title: None,
                    is_video_audio: resolved.is_video_audio,
                    learned: &resolved.learned,
                },
            )
            .await
            {
                Ok(id) => id,
                Err(err) => return err.into_response(),
            };
            let playback = build_cached_playback(
                &state,
                &auth.user_id,
                canonical_ref,
                existing.as_ref(),
                meta,
                resolved.is_video_audio,
            );
            return Json(playback).into_response();
        }
    }

    // 5. Extract / reuse cached signed audio stream via `TubeService::music_stream`.
    let stream = match state
        .tube
        .music_stream(
            &auth.user_id,
            &resolved.video_id,
            force_refresh,
            Lane::Foreground,
        )
        .await
    {
        Ok(s) => s,
        Err(err) => return fail_play(&state, &auth.user_id, existing.as_ref(), err).await,
    };

    // 6. Mint / update canonical `trk_<id>` through `store::resolve_or_mint_track`.
    let duration_ms = if stream.duration_ms > 0 {
        stream.duration_ms
    } else {
        resolved
            .duration_ms
            .or_else(|| existing.as_ref().and_then(|t| t.duration_ms))
            .unwrap_or(0)
    };
    let canonical_ref = match mint_for_listener(
        &state,
        &auth.user_id,
        MintAfterPlay {
            track_ref: &track_ref,
            existing: existing.as_ref(),
            video_id: &resolved.video_id,
            kind: resolved.kind,
            duration_ms: (duration_ms > 0).then_some(duration_ms),
            fallback_title: Some(&stream.title),
            is_video_audio: resolved.is_video_audio,
            learned: &resolved.learned,
        },
    )
    .await
    {
        Ok(id) => id,
        Err(err) => return err.into_response(),
    };

    let music_video_id = existing
        .as_ref()
        .and_then(|t| t.music_video_id.clone())
        .or_else(|| {
            resolved
                .learned
                .iter()
                .find(|s| s.kind == TrackSourceKind::Omv)
                .map(|s| s.video_id.clone())
        })
        .or_else(|| {
            (resolved.is_video_audio && resolved.kind == TrackSourceKind::Omv)
                .then(|| resolved.video_id.clone())
        });

    let loudness_centi_db = stream.loudness_centi_db();
    Json(MusicPlayback {
        track_ref: canonical_ref,
        video_id: stream.video_id,
        music_video_id,
        url: stream.stream_url,
        mime: stream.mime,
        duration_ms,
        loudness_centi_db,
        expires_at: stream.expires_at,
        cached: false,
        is_video_audio: resolved.is_video_audio,
    })
    .into_response()
}

// =============================================================================================
// POST /api/hub/music/plays
// =============================================================================================

struct RecordedPlayOutcome {
    track_id: String,
    primary_video_id: Option<String>,
    counted: bool,
    duplicate: bool,
    play_count: u64,
}

fn sanitize_opt_str(raw: Option<&str>, max_len: usize) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.len() > max_len || trimmed.chars().any(char::is_control) {
        return None;
    }
    Some(trimmed.to_string())
}

/// Clamps reported `ms_played` to a plausible ceiling so corrupted client reports cannot
/// skew Replay totals while still allowing normal full plays and single rewinds.
fn bound_ms_played(ms_played: u64, duration_ms: Option<u64>) -> u64 {
    let ceiling = match duration_ms.filter(|d| *d > 0) {
        Some(dur) => dur
            .saturating_mul(2)
            .max(dur.saturating_add(60_000))
            .min(MAX_PLAY_MS_ABSOLUTE),
        None => MAX_PLAY_MS_UNKNOWN,
    };
    ms_played.min(ceiling)
}

/// Every song a page can play has a record already. For any other `yt:` id the catalogue is asked,
/// so that a report cannot create songs without a name for everyone.
async fn ensure_reported_song_exists(
    state: &Arc<AppState>,
    user_id: &str,
    track_ref: &str,
    client_play_id: Option<&str>,
) -> ApiResult<()> {
    if !track_ref.starts_with("yt:") {
        return Ok(());
    }
    let (st, uid, tref) = (
        Arc::clone(state),
        user_id.to_string(),
        track_ref.to_string(),
    );
    let cid = client_play_id.map(str::to_string);
    let known = blocking(move || {
        if st.music.store.resolve_existing_track_id(&tref)?.is_some() {
            return Ok(true);
        }
        let used: bool = st.db.conn()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM music_plays WHERE user_id = ?1 AND client_play_id = ?2)
                 OR EXISTS(SELECT 1 FROM music_skips WHERE user_id = ?1 AND client_play_id = ?2)",
            params![&uid, &cid],
            |r| r.get(0),
        )?;
        if used {
            return Err(ApiError::Conflict(
                "client_play_id is already used for a different song".into(),
            ));
        }
        Ok(false)
    })
    .await?;
    if !known {
        ensure_canonical_track(state, track_ref)
            .await
            .map_err(|_| ApiError::NotFound("Song not found".into()))?;
    }
    Ok(())
}

async fn record_play_at(
    state: &Arc<AppState>,
    user_id: &str,
    req: MusicRecordPlayRequest,
    now_dt: DateTime<Utc>,
) -> ApiResult<MusicRecordPlayResponse> {
    if !is_valid_music_track_ref(&req.track_ref) {
        return Err(ApiError::BadRequest("Invalid track reference".into()));
    }
    let client_play_id = match req.client_play_id.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(cid) => {
            if cid.len() > MAX_CLIENT_PLAY_ID_LEN || cid.chars().any(char::is_control) {
                return Err(ApiError::BadRequest("Invalid client_play_id".into()));
            }
            Some(cid.to_string())
        }
    };
    let source_kind = sanitize_opt_str(req.source_kind.as_deref(), MAX_SOURCE_KIND_LEN);
    let source_id = sanitize_opt_str(req.source_id.as_deref(), MAX_SOURCE_ID_LEN);
    ensure_reported_song_exists(state, user_id, &req.track_ref, client_play_id.as_deref()).await?;
    let forgotten = client_play_id
        .as_deref()
        .is_some_and(|cid| state.music.personal.is_forgotten_play(user_id, cid));

    let db = state.db.clone();
    let uid = user_id.to_string();
    let track_ref = req.track_ref.clone();
    let raw_ms_played = req.ms_played;
    let completed = req.completed;
    let skipped = req.skipped;
    let now_str = now_dt.to_rfc3339_opts(SecondsFormat::Millis, true);

    let outcome = blocking(move || -> ApiResult<RecordedPlayOutcome> {
        let mut conn = db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Music play transaction failed: {e}")))?;

        let track_id = match track_ref.strip_prefix("yt:") {
            Some(vid) => tx.query_row(
                "SELECT track_id FROM music_track_sources WHERE video_id = ?1",
                params![vid],
                |r| r.get::<_, String>(0),
            ),
            None => tx.query_row(
                "SELECT id FROM music_tracks WHERE id = ?1",
                params![&track_ref],
                |r| r.get::<_, String>(0),
            ),
        }
        .optional()?
        .ok_or_else(|| ApiError::NotFound("Song not found".into()))?;

        let duration_ms: Option<u64> = tx
            .query_row(
                "SELECT duration_ms FROM music_tracks WHERE id = ?1",
                params![&track_id],
                |r| r.get::<_, Option<i64>>(0),
            )?
            .and_then(|d| u64::try_from(d).ok())
            .filter(|d| *d > 0);

        let ms_played = bound_ms_played(raw_ms_played, duration_ms);
        let ms_played_i64 = i64::try_from(ms_played).unwrap_or(i64::MAX);

        let primary_video_id: Option<String> = tx
            .query_row(
                "SELECT video_id FROM music_track_sources
                 WHERE track_id = ?1
                 ORDER BY CASE WHEN kind = 'atv' THEN 0 ELSE 1 END ASC,
                          is_primary DESC, checked_at DESC
                 LIMIT 1",
                params![&track_id],
                |r| r.get(0),
            )
            .optional()?;

        let current_play_count = |tx: &rusqlite::Transaction<'_>| -> ApiResult<u64> {
            let count: i64 = tx
                .query_row(
                    "SELECT play_count FROM music_track_user WHERE user_id = ?1 AND track_id = ?2",
                    params![&uid, &track_id],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(0);
            Ok(count.max(0) as u64)
        };

        // This play was removed from the history while the song was still playing.
        if forgotten {
            let play_count = current_play_count(&tx)?;
            return Ok(RecordedPlayOutcome {
                track_id,
                primary_video_id,
                counted: false,
                duplicate: true,
                play_count,
            });
        }

        // Check client_play_id ownership across both music_plays and music_skips for this user.
        let existing_play: Option<(i64, String)> = match client_play_id.as_deref() {
            Some(cid) => tx
                .query_row(
                    "SELECT id, track_id FROM music_plays WHERE user_id = ?1 AND client_play_id = ?2",
                    params![&uid, cid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?,
            None => None,
        };
        let existing_skip: Option<(i64, String)> = match client_play_id.as_deref() {
            Some(cid) => tx
                .query_row(
                    "SELECT id, track_id FROM music_skips WHERE user_id = ?1 AND client_play_id = ?2",
                    params![&uid, cid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?,
            None => None,
        };

        // An id belongs strictly to one user and one song: refuse reuse for another song.
        if let Some((_, ref existing_tid)) = existing_play {
            if existing_tid != &track_id {
                return Err(ApiError::Conflict(
                    "client_play_id is already used for a different song".into(),
                ));
            }
        }
        if let Some((_, ref existing_tid)) = existing_skip {
            if existing_tid != &track_id {
                return Err(ApiError::Conflict(
                    "client_play_id is already used for a different song".into(),
                ));
            }
        }

        // Case 1: Same client_play_id already has a counted play row for this user + song.
        // Monotonically advance ms_played and completed; keep played_at, play_count,
        // last_played_at, friends' activity, and song cache untouched.
        if let Some((play_row_id, _)) = existing_play {
            tx.execute(
                "UPDATE music_plays
                 SET ms_played = MAX(ms_played, ?1),
                     completed = MAX(completed, ?2)
                 WHERE id = ?3",
                params![ms_played_i64, i64::from(completed), play_row_id],
            )?;
            let play_count = current_play_count(&tx)?;
            tx.commit()?;
            return Ok(RecordedPlayOutcome {
                track_id,
                primary_video_id,
                counted: false,
                duplicate: true,
                play_count,
            });
        }

        // Case 2: Below counting threshold -> record or monotonically update dated skip if skipped.
        if !play_qualifies(ms_played, duration_ms, completed) {
            if skipped {
                if let Some((skip_row_id, _)) = existing_skip {
                    tx.execute(
                        "UPDATE music_skips
                         SET ms_played = MAX(ms_played, ?1)
                         WHERE id = ?2",
                        params![ms_played_i64, skip_row_id],
                    )?;
                    let play_count = current_play_count(&tx)?;
                    tx.commit()?;
                    return Ok(RecordedPlayOutcome {
                        track_id,
                        primary_video_id,
                        counted: false,
                        duplicate: true,
                        play_count,
                    });
                }
                tx.execute(
                    "INSERT INTO music_skips (
                         user_id, track_id, skipped_at, ms_played,
                         source_kind, source_id, client_play_id
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        &uid,
                        &track_id,
                        &now_str,
                        ms_played_i64,
                        source_kind.as_deref(),
                        source_id.as_deref(),
                        client_play_id.as_deref(),
                    ],
                )?;
                tx.execute(
                    "INSERT INTO music_track_user (user_id, track_id, skip_count)
                     VALUES (?1, ?2, 1)
                     ON CONFLICT(user_id, track_id) DO UPDATE SET
                         skip_count = music_track_user.skip_count + 1",
                    params![&uid, &track_id],
                )?;
            }
            let play_count = current_play_count(&tx)?;
            tx.commit()?;
            return Ok(RecordedPlayOutcome {
                track_id,
                primary_video_id,
                counted: false,
                duplicate: existing_skip.is_some(),
                play_count,
            });
        }

        // Case 3: New counted play (threshold report, final report alone, or skip promoted to play).
        tx.execute(
            "INSERT INTO music_plays (
                 user_id, track_id, played_at, ms_played, completed,
                 source_kind, source_id, client_play_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                &uid,
                &track_id,
                &now_str,
                ms_played_i64,
                i64::from(completed),
                source_kind.as_deref(),
                source_id.as_deref(),
                client_play_id.as_deref(),
            ],
        )?;

        if let Some((skip_row_id, _)) = existing_skip {
            // A play that later qualifies under the same client_play_id replaces the earlier skip.
            tx.execute("DELETE FROM music_skips WHERE id = ?1", params![skip_row_id])?;
            tx.execute(
                "INSERT INTO music_track_user (user_id, track_id, play_count, last_played_at)
                 VALUES (?1, ?2, 1, ?3)
                 ON CONFLICT(user_id, track_id) DO UPDATE SET
                     play_count = music_track_user.play_count + 1,
                     skip_count = MAX(0, music_track_user.skip_count - 1),
                     last_played_at = CASE
                         WHEN music_track_user.last_played_at IS NULL
                              OR excluded.last_played_at > music_track_user.last_played_at
                         THEN excluded.last_played_at
                         ELSE music_track_user.last_played_at
                     END",
                params![&uid, &track_id, &now_str],
            )?;
        } else {
            tx.execute(
                "INSERT INTO music_track_user (user_id, track_id, play_count, last_played_at)
                 VALUES (?1, ?2, 1, ?3)
                 ON CONFLICT(user_id, track_id) DO UPDATE SET
                     play_count = music_track_user.play_count + 1,
                     last_played_at = CASE
                         WHEN music_track_user.last_played_at IS NULL
                              OR excluded.last_played_at > music_track_user.last_played_at
                         THEN excluded.last_played_at
                         ELSE music_track_user.last_played_at
                     END",
                params![&uid, &track_id, &now_str],
            )?;
        }

        let play_count = current_play_count(&tx)?;
        tx.commit()?;

        Ok(RecordedPlayOutcome {
            track_id,
            primary_video_id,
            counted: true,
            duplicate: false,
            play_count,
        })
    })
    .await?;

    if outcome.counted {
        let (st, uid) = (Arc::clone(state), user_id.to_string());
        blocking(move || {
            social::on_play_recorded(&st, &uid);
            Ok(())
        })
        .await?;
        if state.music.song_cache.enabled() {
            if let Some(vid) = outcome.primary_video_id {
                let _ = state.music.song_cache.schedule_fill(Arc::clone(state), vid);
            }
        }
    }

    Ok(MusicRecordPlayResponse {
        ok: true,
        track_ref: outcome.track_id,
        counted: outcome.counted,
        duplicate: outcome.duplicate,
        play_count: outcome.play_count,
    })
}

async fn record_play_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    headers: HeaderMap,
    remote: OptionalConnectInfo,
    Json(req): Json<MusicRecordPlayRequest>,
) -> ApiResult<Json<MusicRecordPlayResponse>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    let resp = record_play_at(&state, &auth.user_id, req, Utc::now()).await?;
    Ok(Json(resp))
}

// =============================================================================================
// GET & PUT /api/hub/music/queue
// =============================================================================================

async fn get_queue_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
) -> ApiResult<Json<MusicQueueState>> {
    let db = state.db.clone();
    let uid = auth.user_id.clone();
    let queue = blocking(move || -> ApiResult<MusicQueueState> {
        let conn = db.conn()?;
        let row: Option<(String, i64, String, String)> = conn
            .query_row(
                "SELECT queue_json, revision, updated_by_device_id, updated_at
                 FROM music_queue_state
                 WHERE user_id = ?1",
                params![&uid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((raw_json, revision, updated_by_device_id, updated_at)) = row else {
            return Ok(MusicQueueState {
                autoplay: true,
                ..Default::default()
            });
        };
        let mut queue: MusicQueueState = serde_json::from_str(&raw_json).unwrap_or_default();
        queue.revision = revision;
        queue.updated_by_device_id = updated_by_device_id;
        queue.updated_at = updated_at;
        queue.items.truncate(MUSIC_QUEUE_MAX_ITEMS);
        queue.current = queue.current.filter(|&i| (i as usize) < queue.items.len());
        let mut tracks: Vec<MusicTrack> = queue.items.iter().map(|e| e.track.clone()).collect();
        for track in &mut tracks {
            // Saved with the queue; favorites and the like may have changed since.
            track.state = Default::default();
        }
        store::annotate(&conn, &uid, &mut tracks)?;
        for (entry, track) in queue.items.iter_mut().zip(tracks) {
            entry.track = track;
        }
        Ok(queue)
    })
    .await?;
    Ok(Json(queue))
}

async fn put_queue_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    headers: HeaderMap,
    remote: OptionalConnectInfo,
    Json(mut payload): Json<MusicQueueState>,
) -> ApiResult<Json<MusicQueueState>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    payload.items.truncate(MUSIC_QUEUE_MAX_ITEMS);
    payload.current = payload
        .current
        .filter(|&i| (i as usize) < payload.items.len());
    payload.updated_by_device_id = payload
        .updated_by_device_id
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_DEVICE_ID_LEN)
        .collect();

    let db = state.db.clone();
    let uid = auth.user_id.clone();
    let saved = blocking(move || -> ApiResult<MusicQueueState> {
        let mut conn = db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Music queue transaction failed: {e}")))?;

        let current_rev: i64 = tx
            .query_row(
                "SELECT revision FROM music_queue_state WHERE user_id = ?1",
                params![&uid],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);

        if payload.revision != current_rev {
            return Err(ApiError::with_code(
                StatusCode::CONFLICT,
                "queue_revision_conflict",
                format!(
                    "Queue revision conflict (expected {current_rev}, got {})",
                    payload.revision
                ),
            ));
        }

        let next_rev = current_rev.saturating_add(1);
        let now = now_iso();
        payload.revision = next_rev;
        payload.updated_at = now.clone();

        let mut tracks: Vec<MusicTrack> = payload.items.iter().map(|e| e.track.clone()).collect();
        store::annotate(&tx, &uid, &mut tracks)?;
        for (entry, track) in payload.items.iter_mut().zip(tracks) {
            entry.track = track;
        }

        let queue_json = serde_json::to_string(&payload)?;
        tx.execute(
            "INSERT INTO music_queue_state (user_id, queue_json, revision, updated_by_device_id, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(user_id) DO UPDATE SET
                 queue_json = excluded.queue_json,
                 revision = excluded.revision,
                 updated_by_device_id = excluded.updated_by_device_id,
                 updated_at = excluded.updated_at",
            params![
                &uid,
                &queue_json,
                next_rev,
                &payload.updated_by_device_id,
                &now
            ],
        )?;
        tx.commit()?;
        Ok(payload)
    })
    .await?;

    state.chat.send_to_user(
        &auth.user_id,
        WsServerEvent::MusicQueueChanged {
            revision: saved.revision,
            origin_device_id: saved.updated_by_device_id.clone(),
        },
    );

    Ok(Json(saved))
}

/// Where in the current song a device stopped, sent while its page closes.
#[derive(Debug, Deserialize)]
struct QueuePositionRequest {
    revision: i64,
    position_ms: u64,
}

/// `POST /api/hub/music/queue/position`: browsers let a closing page send only a small body, which
/// a long queue does not fit in. The queue itself stays as it is, and so does its revision. A
/// position for an older queue is dropped.
async fn save_queue_position_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    headers: HeaderMap,
    remote: OptionalConnectInfo,
    Json(req): Json<QueuePositionRequest>,
) -> ApiResult<StatusCode> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    let db = state.db.clone();
    let uid = auth.user_id.clone();
    let position_ms = i64::try_from(req.position_ms).unwrap_or(0);
    blocking(move || {
        db.conn()?.execute(
            "UPDATE music_queue_state
             SET queue_json = json_set(queue_json, '$.position_ms', ?3)
             WHERE user_id = ?1 AND revision = ?2",
            params![&uid, req.revision, position_ms],
        )?;
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

// =============================================================================================
// GET /api/hub/music/cache/{video_id}?sig=
// =============================================================================================

async fn cache_stream_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    method: Method,
    headers: HeaderMap,
    Path(video_id): Path<String>,
    Query(q): Query<CacheQuery>,
) -> Response {
    if !state.music.song_cache.enabled() {
        return ApiError::NotFound("Music song cache is disabled".into()).into_response();
    }
    if !is_valid_yt_video_id(&video_id) {
        return ApiError::BadRequest("Invalid YouTube video id".into()).into_response();
    }
    let sig = q.sig.as_deref().unwrap_or_default();
    if sig.is_empty() || !song_cache::verify_cache_sig(&state.crypto, &auth.user_id, &video_id, sig)
    {
        return ApiError::Forbidden("Invalid song cache signature".into()).into_response();
    }
    let cache = state.music.song_cache.clone();
    let vid = video_id.clone();
    let verified = match blocking(move || Ok(cache.open_verified(&vid))).await {
        Ok(found) => found,
        Err(err) => return err.into_response(),
    };
    let Some((meta, path)) = verified else {
        return reextract_response("Cached audio expired; request playback again");
    };
    let Ok(file) = tokio::fs::File::open(&path).await else {
        return reextract_response("Cached audio unavailable; request playback again");
    };
    song_cache::serve_cached_file(file, &meta, &method, &headers).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use axum::body::to_bytes;
    use chrono::TimeZone;
    use mchub_models::{MusicQueueEntry, MusicRepeatMode};
    use mchub_youtube::ExtractedAudio;

    fn test_state(song_cache_enabled: bool) -> (tempfile::TempDir, Arc<AppState>, String) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default_for_tests(
            "127.0.0.1:0".parse().unwrap(),
            dir.path().to_path_buf(),
            dir.path().join("dist"),
        );
        cfg.public_origin = Some("http://127.0.0.1:8461".into());
        cfg.demo_mode = false;
        cfg.tube.enabled = true;
        cfg.tube.jsc_mode = "off".into();
        cfg.music.enabled = true;
        cfg.music.song_cache = song_cache_enabled;
        let state = AppState::new(cfg).expect("app state");
        let user_id = "u-playback-test".to_string();
        {
            let conn = state.db.conn().unwrap();
            let now = now_iso();
            conn.execute(
                "INSERT INTO users (id, username, display_name, is_admin, primary_image_tag, created_at, updated_at)
                 VALUES (?1, 'listener', 'Listener', 0, NULL, ?2, ?2)",
                params![&user_id, &now],
            )
            .unwrap();
        }
        (dir, state, user_id)
    }

    fn test_auth(user_id: &str) -> MusicAuthUser {
        MusicAuthUser {
            user_id: user_id.to_string(),
            token_hash: "tok-hash".to_string(),
            user: mchub_models::UserSummary {
                id: user_id.to_string(),
                username: "listener".into(),
                display_name: "Listener".into(),
                is_admin: false,
                has_avatar: false,
                avatar_url: None,
            },
        }
    }

    fn csrf_headers() -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:8461"),
        );
        h
    }

    fn seed_persisted_audio(video_id: &str, title: &str) -> ExtractedAudio {
        let exp = crate::tube::now_unix() + 6 * 3_600;
        let profile = mchub_youtube::ClientRegistry::builtin()
            .unwrap()
            .get("web_account")
            .unwrap()
            .clone();
        let format = mchub_youtube::innertube::player::parse_format(
            &serde_json::json!({
                "itag": 140,
                "url": format!("https://rr1---sn-test.googlevideo.com/videoplayback?itag=140&clen=3400000&expire={exp}"),
                "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                "bitrate": 128000,
                "contentLength": "3400000",
                "approxDurationMs": "214000",
                "loudnessDb": 4.96
            }),
            false,
        )
        .unwrap()
        .format;
        ExtractedAudio {
            video_id: video_id.to_string(),
            format,
            client_profile: profile,
            title: title.to_string(),
            duration_secs: 214.0,
            loudness_db: Some(4.96),
            expires_at: Utc.timestamp_opt(exp, 0).single().unwrap(),
            from_cache: false,
        }
    }

    #[test]
    fn a_request_to_sign_in_does_not_mean_that_the_song_is_gone() {
        let gone = |status: &str, reason: &str| {
            is_song_gone(&crate::tube::proxy::map_yt_error(
                mchub_youtube::YouTubeError::Playability {
                    status: status.into(),
                    reason: reason.into(),
                },
            ))
        };
        // What a limited session is told, whatever the video is.
        assert!(!gone("LOGIN_REQUIRED", "Please sign in"));
        assert!(!gone("LOGIN_REQUIRED", "unknown reason"));
        // These are about the video.
        assert!(gone("LOGIN_REQUIRED", "Sign in to confirm your age"));
        assert!(gone("LOGIN_REQUIRED", "This video is private"));
        assert!(gone("UNPLAYABLE", "Video unavailable"));
        assert!(!gone(
            "UNPLAYABLE",
            "The uploader has not made this video available in your country"
        ));
    }

    #[tokio::test]
    async fn play_resolves_mints_and_serves_stream_from_persisted_audio_cache() {
        let (_dir, state, uid) = test_state(false);
        let audio = seed_persisted_audio("phLb_SoPBlA", "Not Like Us");
        state.tube.store_persisted_audio(&audio).await;

        let resp = play_handler(
            State(Arc::clone(&state)),
            test_auth(&uid),
            Path("yt:phLb_SoPBlA".to_string()),
            Query(PlayQuery { refresh: None }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), 16 * 1024).await.unwrap();
        let pb: MusicPlayback = serde_json::from_slice(&body).unwrap();
        assert!(pb.track_ref.starts_with("trk_"), "must mint canonical ref");
        assert_eq!(pb.video_id, "phLb_SoPBlA");
        assert!(pb.url.starts_with("/api/hub/tube/s/"));
        assert!(!pb.url.contains("googlevideo.com"));
        assert_eq!(pb.mime, "audio/mp4");
        assert_eq!(pb.duration_ms, 214_000);
        assert_eq!(pb.loudness_centi_db, Some(496));
        assert!(!pb.cached);

        // Repeat play with the minted canonical ref resolves to the same track & stream.
        let resp2 = play_handler(
            State(Arc::clone(&state)),
            test_auth(&uid),
            Path(pb.track_ref.clone()),
            Query(PlayQuery { refresh: None }),
        )
        .await;
        assert_eq!(resp2.status(), StatusCode::OK);
        let body2 = to_bytes(resp2.into_body(), 16 * 1024).await.unwrap();
        let pb2: MusicPlayback = serde_json::from_slice(&body2).unwrap();
        assert_eq!(pb2.track_ref, pb.track_ref);
        assert_eq!(pb2.video_id, "phLb_SoPBlA");
    }

    #[tokio::test]
    async fn cached_song_plays_while_youtube_is_throttled_and_uncached_returns_honest_503() {
        let (_dir, state, uid) = test_state(true);
        let play_uncached = || {
            play_handler(
                State(Arc::clone(&state)),
                test_auth(&uid),
                Path("yt:Uncached001".to_string()),
                Query(PlayQuery { refresh: None }),
            )
        };

        // Without a YouTube account, waiting doesn't help: an admin has to sign McHub in.
        let refused = play_uncached().await;
        assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = to_bytes(refused.into_body(), 8192).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["code"], "tube_account_required");
        let account = state.tube.engine.account().unwrap();
        account
            .restore(&mchub_youtube::StoredAccount {
                cookies: "SAPISID=sapi/one; LOGIN_INFO=AFmmF2s:QUQ3".into(),
                added_at: Utc::now(),
                user_session_id: None,
            })
            .unwrap();

        // Simulate YouTube throttling every player client.
        for key in mchub_youtube::clients::ACCOUNT_PLAYER_CHAIN {
            state
                .tube
                .engine
                .gate()
                .record_failure(key, "rate limited", true);
        }
        assert!(state.tube.engine.player_under_pressure());

        // 1. Uncached track returns honest 503 music_throttled + Retry-After header.
        let throttled = play_uncached().await;
        assert_eq!(throttled.status(), StatusCode::SERVICE_UNAVAILABLE);
        let retry_hdr = throttled
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .expect("Retry-After header");
        assert!(retry_hdr >= 5);
        let err_json: serde_json::Value =
            serde_json::from_slice(&to_bytes(throttled.into_body(), 8192).await.unwrap()).unwrap();
        assert_eq!(err_json["code"], "music_throttled");
        assert!(err_json["retry_after_secs"].as_u64().unwrap() >= 5);

        // 2. Cached track succeeds 200 OK with zero YouTube calls, and Range serving works.
        let bytes: Vec<u8> = (0..64u8).collect();
        assert!(state
            .music
            .song_cache
            .store_bytes_sync("CachedTrk01", "audio/mp4", &bytes, 185_000, Some(-1350))
            .unwrap());
        let ok = play_handler(
            State(Arc::clone(&state)),
            test_auth(&uid),
            Path("yt:CachedTrk01".to_string()),
            Query(PlayQuery { refresh: None }),
        )
        .await;
        assert_eq!(ok.status(), StatusCode::OK);
        let pb: MusicPlayback =
            serde_json::from_slice(&to_bytes(ok.into_body(), 8192).await.unwrap()).unwrap();
        assert!(pb.cached);
        assert!(pb.track_ref.starts_with("trk_"));
        assert!(pb.url.starts_with("/api/hub/music/cache/CachedTrk01?sig="));
        assert_eq!(pb.loudness_centi_db, Some(-1350));

        // Fetch Range 206 from the cache handler using the returned signature.
        let sig = pb.url.split("sig=").nth(1).unwrap().to_string();
        let mut range_hdrs = HeaderMap::new();
        range_hdrs.insert(header::RANGE, HeaderValue::from_static("bytes=8-23"));
        let stream_resp = cache_stream_handler(
            State(Arc::clone(&state)),
            test_auth(&uid),
            Method::GET,
            range_hdrs,
            Path("CachedTrk01".to_string()),
            Query(CacheQuery {
                sig: Some(sig.clone()),
            }),
        )
        .await;
        assert_eq!(stream_resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            stream_resp.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes 8-23/64"
        );
        let slice = to_bytes(stream_resp.into_body(), 1024).await.unwrap();
        assert_eq!(slice.as_ref(), &bytes[8..=23]);

        // Another user cannot reuse this user's signature.
        let forbidden = cache_stream_handler(
            State(Arc::clone(&state)),
            test_auth("other-user"),
            Method::GET,
            HeaderMap::new(),
            Path("CachedTrk01".to_string()),
            Query(CacheQuery { sig: Some(sig) }),
        )
        .await;
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn honest_player_error_mapping_covers_throttled_region_unavailable_and_network() {
        let (_dir, state, _) = test_state(false);

        let region = map_playback_error(
            &state,
            ApiError::with_code(
                StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
                "tube_not_playable",
                "The uploader has not made this video available in your country",
            ),
        );
        assert_eq!(region.status(), StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
        let j: serde_json::Value =
            serde_json::from_slice(&to_bytes(region.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(j["code"], "music_region_blocked");

        let unavail = map_playback_error(
            &state,
            ApiError::with_code(
                StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
                "tube_not_playable",
                "Video unavailable",
            ),
        );
        assert_eq!(unavail.status(), StatusCode::GONE);
        let j: serde_json::Value =
            serde_json::from_slice(&to_bytes(unavail.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(j["code"], "track_unavailable");

        let net = map_playback_error(&state, ApiError::BadGateway("dns timeout".into()));
        assert_eq!(net.status(), StatusCode::BAD_GATEWAY);
        let j: serde_json::Value =
            serde_json::from_slice(&to_bytes(net.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(j["code"], "music_network_error");

        let throttled =
            map_playback_error(&state, ApiError::ServiceUnavailable("rate limited".into()));
        assert_eq!(throttled.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(throttled.headers().contains_key(header::RETRY_AFTER));
        let j: serde_json::Value =
            serde_json::from_slice(&to_bytes(throttled.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(j["code"], "music_throttled");
    }

    #[tokio::test]
    async fn record_play_enforces_30s_or_50pct_rule_and_client_play_id_idempotency() {
        let (_dir, state, uid) = test_state(false);
        let long_id = state
            .music
            .store
            .resolve_or_mint(&TrackMintInput {
                title: "Long Song".into(),
                duration_ms: Some(180_000),
                sources: vec![TrackSourceInput {
                    video_id: "LongSong001".into(),
                    kind: TrackSourceKind::Atv,
                    duration_ms: Some(180_000),
                    is_primary: true,
                }],
                ..Default::default()
            })
            .unwrap();
        let short_id = state
            .music
            .store
            .resolve_or_mint(&TrackMintInput {
                title: "Short Interlude".into(),
                duration_ms: Some(40_000),
                sources: vec![TrackSourceInput {
                    video_id: "ShortSng001".into(),
                    kind: TrackSourceKind::Atv,
                    duration_ms: Some(40_000),
                    is_primary: true,
                }],
                ..Default::default()
            })
            .unwrap();

        // Under 30s and under 50%: ignored (not counted).
        let r_ign = record_play_handler(
            State(Arc::clone(&state)),
            test_auth(&uid),
            csrf_headers(),
            OptionalConnectInfo(None),
            Json(MusicRecordPlayRequest {
                track_ref: long_id.clone(),
                client_play_id: Some("ign-1".into()),
                ms_played: 15_000,
                completed: false,
                skipped: true,
                source_kind: None,
                source_id: None,
            }),
        )
        .await
        .unwrap()
        .0;
        assert!(!r_ign.counted);
        assert!(!r_ign.duplicate);
        assert_eq!(r_ign.play_count, 0);

        // 20s on 40s song (50%): counts!
        let r_half = record_play_handler(
            State(Arc::clone(&state)),
            test_auth(&uid),
            csrf_headers(),
            OptionalConnectInfo(None),
            Json(MusicRecordPlayRequest {
                track_ref: short_id.clone(),
                client_play_id: Some("half-1".into()),
                ms_played: 20_000,
                completed: false,
                skipped: false,
                source_kind: Some("album".into()),
                source_id: Some("alb_1".into()),
            }),
        )
        .await
        .unwrap()
        .0;
        assert!(r_half.counted);
        assert_eq!(r_half.play_count, 1);

        // 30s on 180s song (30s rule): counts once; duplicate client_play_id is idempotent.
        let play_req = MusicRecordPlayRequest {
            track_ref: long_id.clone(),
            client_play_id: Some("play-uuid-1".into()),
            ms_played: 30_000,
            completed: false,
            skipped: false,
            source_kind: None,
            source_id: None,
        };
        let first = record_play_handler(
            State(Arc::clone(&state)),
            test_auth(&uid),
            csrf_headers(),
            OptionalConnectInfo(None),
            Json(play_req.clone()),
        )
        .await
        .unwrap()
        .0;
        assert!(first.counted);
        assert!(!first.duplicate);
        assert_eq!(first.play_count, 1);

        let retry = record_play_handler(
            State(Arc::clone(&state)),
            test_auth(&uid),
            csrf_headers(),
            OptionalConnectInfo(None),
            Json(play_req),
        )
        .await
        .unwrap()
        .0;
        assert!(!retry.counted);
        assert!(retry.duplicate);
        assert_eq!(retry.play_count, 1);

        // Check skip_count + last_played_at persisted cleanly.
        let loaded = state
            .music
            .store
            .load_track(&uid, &long_id)
            .unwrap()
            .unwrap();
        assert_eq!(loaded.play_count, 1);
        assert!(loaded.last_played_at.is_some());
    }

    #[tokio::test]
    async fn record_play_amendment_d_upsert_monotonic_conflict_isolation_and_skips() {
        use futures::StreamExt;
        use mchub_models::MusicPrefs;
        use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as WsMsg};

        // Spin up a real loopback router so we can also assert WebSocket `MusicActivityChanged`
        // fires strictly ONCE on the threshold report and ZERO times on the final report.
        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default_for_tests(
            "127.0.0.1:0".parse().unwrap(),
            dir.path().to_path_buf(),
            dir.path().join("dist"),
        );
        cfg.demo_mode = false;
        cfg.tube.enabled = true;
        cfg.tube.jsc_mode = "off".into();
        cfg.music.enabled = true;
        cfg.music.song_cache = false;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");
        cfg.public_origin = Some(origin.clone());
        let state = AppState::new(cfg).expect("app state");
        let app = crate::build_router(Arc::clone(&state));
        let server_handle = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await;
        });

        let uid_a = "u-amend-a".to_string();
        let uid_b = "u-amend-b".to_string();
        let friend_token = "tok-friend-b-amend-d";
        let now_str = now_iso();
        {
            let conn = state.db.conn().unwrap();
            for (uid, uname, dname) in [
                (&uid_a, "alice_play", "Alice Play"),
                (&uid_b, "bob_friend", "Bob Friend"),
            ] {
                conn.execute(
                    "INSERT INTO users (id, username, display_name, is_admin, primary_image_tag, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 0, NULL, ?4, ?4)",
                    params![uid, uname, dname, &now_str],
                )
                .unwrap();
            }
            // Opt Alice into sharing so friends' activity & WS broadcast fire on counted plays.
            let prefs_json = serde_json::to_string(&MusicPrefs {
                share_listening: true,
                ..MusicPrefs::default()
            })
            .unwrap();
            conn.execute(
                "INSERT INTO music_prefs (user_id, prefs_json, revision, updated_at)
                 VALUES (?1, ?2, 1, ?3)",
                params![&uid_a, &prefs_json, &now_str],
            )
            .unwrap();
            // Create a session cookie for Bob so Bob can connect to `/ws`.
            let exp = (Utc::now() + ChronoDuration::hours(2))
                .to_rfc3339_opts(SecondsFormat::Millis, true);
            let tok_hash = crate::crypto::Crypto::hash_token(friend_token);
            let enc_jf = state.crypto.encrypt_str("jf-tok-bob").unwrap();
            conn.execute(
                "INSERT INTO sessions (token_hash, user_id, jf_token_enc, jf_device_id, expires_at, created_at, last_seen_at)
                 VALUES (?1, ?2, ?3, 'dev-bob', ?4, ?5, ?5)",
                params![tok_hash, &uid_b, enc_jf, &exp, &now_str],
            )
            .unwrap();
        }

        // Connect Bob's WebSocket to observe real-time `MusicActivityChanged` events.
        let mut ws_req = format!("ws://{addr}/api/hub/ws")
            .into_client_request()
            .unwrap();
        ws_req.headers_mut().insert(
            header::COOKIE,
            HeaderValue::from_str(&format!("mchub_session={friend_token}")).unwrap(),
        );
        ws_req
            .headers_mut()
            .insert(header::ORIGIN, HeaderValue::from_str(&origin).unwrap());
        let (mut bob_ws, _) = tokio_tungstenite::connect_async(ws_req)
            .await
            .expect("connect friend ws");
        // Drain initial hello/online-count frames briefly so the connection is registered online.
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        while tokio::time::timeout(std::time::Duration::from_millis(20), bob_ws.next())
            .await
            .is_ok()
        {}

        // Mint two 240s songs.
        let song_1 = state
            .music
            .store
            .resolve_or_mint(&TrackMintInput {
                title: "Four Minute Anthem".into(),
                duration_ms: Some(240_000),
                sources: vec![TrackSourceInput {
                    video_id: "FourMin0001".into(),
                    kind: TrackSourceKind::Atv,
                    duration_ms: Some(240_000),
                    is_primary: true,
                }],
                ..Default::default()
            })
            .unwrap();
        let song_2 = state
            .music
            .store
            .resolve_or_mint(&TrackMintInput {
                title: "Second Track".into(),
                duration_ms: Some(240_000),
                sources: vec![TrackSourceInput {
                    video_id: "FourMin0002".into(),
                    kind: TrackSourceKind::Atv,
                    duration_ms: Some(240_000),
                    is_primary: true,
                }],
                ..Default::default()
            })
            .unwrap();

        // 1. 240s song: threshold report (30s) at t1, then final report (240s, completed) at t2
        //    with the same client_play_id.
        let t1 = Utc::now() - ChronoDuration::seconds(220);
        let t1_iso = t1.to_rfc3339_opts(SecondsFormat::Millis, true);
        let t2 = t1 + ChronoDuration::seconds(210);

        let r_thresh = record_play_at(
            &state,
            &uid_a,
            MusicRecordPlayRequest {
                track_ref: song_1.clone(),
                client_play_id: Some("play-240-a".into()),
                ms_played: 30_000,
                completed: false,
                skipped: false,
                source_kind: Some("album".into()),
                source_id: Some("alb_1".into()),
            },
            t1,
        )
        .await
        .unwrap();
        assert!(r_thresh.counted);
        assert!(!r_thresh.duplicate);
        assert_eq!(r_thresh.play_count, 1);

        // Friends' activity WS event arrives ONCE after the threshold report.
        let mut saw_activity = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if let Ok(Some(Ok(WsMsg::Text(txt)))) = tokio::time::timeout(rem, bob_ws.next()).await {
                if let Ok(WsServerEvent::MusicActivityChanged) = serde_json::from_str(&txt) {
                    saw_activity = true;
                    break;
                }
            } else {
                break;
            }
        }
        assert!(
            saw_activity,
            "friend must receive MusicActivityChanged on initial counted play"
        );

        let r_final = record_play_at(
            &state,
            &uid_a,
            MusicRecordPlayRequest {
                track_ref: song_1.clone(),
                client_play_id: Some("play-240-a".into()),
                ms_played: 240_000,
                completed: true,
                skipped: false,
                source_kind: Some("album".into()),
                source_id: Some("alb_1".into()),
            },
            t2,
        )
        .await
        .unwrap();
        assert!(!r_final.counted);
        assert!(r_final.duplicate);
        assert_eq!(r_final.play_count, 1);

        // No second WS `MusicActivityChanged` on the final duplicate update!
        let quiet_deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(180);
        while tokio::time::Instant::now() < quiet_deadline {
            let rem = quiet_deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(rem, bob_ws.next()).await {
                Ok(Some(Ok(WsMsg::Text(txt)))) => {
                    if let Ok(ev) = serde_json::from_str::<WsServerEvent>(&txt) {
                        assert!(
                            !matches!(ev, WsServerEvent::MusicActivityChanged),
                            "final report with same client_play_id must not re-fire friends activity"
                        );
                    }
                }
                _ => break,
            }
        }

        // Verify exact DB state: 1 row, 240_000 ms, completed=1, played_at==t1, play_count==1,
        // last_played_at==t1, and friends activity reports played_at==t1.
        {
            let conn = state.db.conn().unwrap();
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM music_plays WHERE user_id = ?1 AND client_play_id = 'play-240-a'",
                    params![&uid_a],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 1);
            let (ms, comp, played_at): (i64, i64, String) = conn
                .query_row(
                    "SELECT ms_played, completed, played_at FROM music_plays WHERE user_id = ?1 AND client_play_id = 'play-240-a'",
                    params![&uid_a],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(ms, 240_000);
            assert_eq!(comp, 1);
            assert_eq!(played_at, t1_iso);

            let (pc, last_played): (i64, Option<String>) = conn
                .query_row(
                    "SELECT play_count, last_played_at FROM music_track_user WHERE user_id = ?1 AND track_id = ?2",
                    params![&uid_a, &song_1],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(pc, 1);
            assert_eq!(last_played.as_deref(), Some(t1_iso.as_str()));

            let friends = social::load_friends_activity(&conn, &state.crypto, &uid_b).unwrap();
            assert_eq!(friends.len(), 1);
            assert_eq!(friends[0].played_at, t1_iso);
        }

        // 2. Lower ms_played / completed=false later NEVER lowers stored values, and absurd
        //    ms_played values are bounded to a plausible ceiling.
        let r_lower = record_play_at(
            &state,
            &uid_a,
            MusicRecordPlayRequest {
                track_ref: song_1.clone(),
                client_play_id: Some("play-240-a".into()),
                ms_played: 42_000,
                completed: false,
                skipped: false,
                source_kind: None,
                source_id: None,
            },
            t2 + ChronoDuration::seconds(10),
        )
        .await
        .unwrap();
        assert!(!r_lower.counted);
        assert!(r_lower.duplicate);
        assert_eq!(r_lower.play_count, 1);
        {
            let conn = state.db.conn().unwrap();
            let (ms, comp): (i64, i64) = conn
                .query_row(
                    "SELECT ms_played, completed FROM music_plays WHERE user_id = ?1 AND client_play_id = 'play-240-a'",
                    params![&uid_a],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(ms, 240_000, "ms_played must never decrease");
            assert_eq!(comp, 1, "completed must never revert to 0");
        }

        // 3. Final report alone (without a prior threshold report) inserts and counts, and bounds
        //    absurd ms_played to a plausible ceiling.
        let r_final_only = record_play_at(
            &state,
            &uid_a,
            MusicRecordPlayRequest {
                track_ref: song_2.clone(),
                client_play_id: Some("final-only-1".into()),
                ms_played: 999_999_999,
                completed: true,
                skipped: false,
                source_kind: None,
                source_id: None,
            },
            t2,
        )
        .await
        .unwrap();
        assert!(r_final_only.counted);
        assert!(!r_final_only.duplicate);
        assert_eq!(r_final_only.play_count, 1);
        {
            let conn = state.db.conn().unwrap();
            let (ms, comp): (i64, i64) = conn
                .query_row(
                    "SELECT ms_played, completed FROM music_plays WHERE user_id = ?1 AND client_play_id = 'final-only-1'",
                    params![&uid_a],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(ms, 480_000, "240s song ms_played must be clamped to 2x cap");
            assert_eq!(comp, 1);
        }

        // 4. Used client_play_id with another song is refused and changes nothing (including
        //    refusing to mint a brand-new yt: track). Same id from another user is independent.
        let conflict_existing = record_play_at(
            &state,
            &uid_a,
            MusicRecordPlayRequest {
                track_ref: song_2.clone(),
                client_play_id: Some("play-240-a".into()),
                ms_played: 60_000,
                completed: false,
                skipped: false,
                source_kind: None,
                source_id: None,
            },
            t2,
        )
        .await;
        assert!(matches!(conflict_existing, Err(ApiError::Conflict(_))));

        let conflict_unminted = record_play_at(
            &state,
            &uid_a,
            MusicRecordPlayRequest {
                track_ref: "yt:BrandNewV01".into(),
                client_play_id: Some("play-240-a".into()),
                ms_played: 60_000,
                completed: false,
                skipped: false,
                source_kind: None,
                source_id: None,
            },
            t2,
        )
        .await;
        assert!(matches!(conflict_unminted, Err(ApiError::Conflict(_))));
        {
            let conn = state.db.conn().unwrap();
            let minted: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM music_track_sources WHERE video_id = 'BrandNewV01'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(minted, 0, "rolled-back conflict must not mint track");
            let song2_pc: i64 = conn
                .query_row(
                    "SELECT play_count FROM music_track_user WHERE user_id = ?1 AND track_id = ?2",
                    params![&uid_a, &song_2],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(song2_pc, 1, "song_2 play_count must remain unchanged");
        }

        // Another user (Bob) using the exact same client_play_id succeeds independently.
        let r_other_user = record_play_at(
            &state,
            &uid_b,
            MusicRecordPlayRequest {
                track_ref: song_2.clone(),
                client_play_id: Some("play-240-a".into()),
                ms_played: 90_000,
                completed: false,
                skipped: false,
                source_kind: None,
                source_id: None,
            },
            t2,
        )
        .await
        .unwrap();
        assert!(r_other_user.counted);
        assert!(!r_other_user.duplicate);
        assert_eq!(r_other_user.play_count, 1);

        // 5. Skip at 5s records a dated row in music_skips and increments skip_count once;
        //    repeating the skip with the same id updates ms_played without double-counting skip_count;
        //    reusing that skip id for another song is refused;
        //    a later counted play with the same id removes the skip row and counts the play!
        let s_first = record_play_at(
            &state,
            &uid_a,
            MusicRecordPlayRequest {
                track_ref: song_1.clone(),
                client_play_id: Some("skip-to-play-1".into()),
                ms_played: 5_000,
                completed: false,
                skipped: true,
                source_kind: Some("mix".into()),
                source_id: Some("favorites".into()),
            },
            t2,
        )
        .await
        .unwrap();
        assert!(!s_first.counted);
        assert!(!s_first.duplicate);

        let s_repeat = record_play_at(
            &state,
            &uid_a,
            MusicRecordPlayRequest {
                track_ref: song_1.clone(),
                client_play_id: Some("skip-to-play-1".into()),
                ms_played: 6_500,
                completed: false,
                skipped: true,
                source_kind: Some("mix".into()),
                source_id: Some("favorites".into()),
            },
            t2 + ChronoDuration::seconds(2),
        )
        .await
        .unwrap();
        assert!(!s_repeat.counted);
        assert!(s_repeat.duplicate);

        let skip_conflict = record_play_at(
            &state,
            &uid_a,
            MusicRecordPlayRequest {
                track_ref: song_2.clone(),
                client_play_id: Some("skip-to-play-1".into()),
                ms_played: 5_000,
                completed: false,
                skipped: true,
                source_kind: None,
                source_id: None,
            },
            t2 + ChronoDuration::seconds(3),
        )
        .await;
        assert!(matches!(skip_conflict, Err(ApiError::Conflict(_))));

        {
            let conn = state.db.conn().unwrap();
            let (skip_rows, skip_ms): (i64, i64) = conn
                .query_row(
                    "SELECT COUNT(*), COALESCE(MAX(ms_played), 0) FROM music_skips WHERE user_id = ?1 AND client_play_id = 'skip-to-play-1'",
                    params![&uid_a],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(skip_rows, 1);
            assert_eq!(skip_ms, 6_500);
            let skip_cnt: i64 = conn
                .query_row(
                    "SELECT skip_count FROM music_track_user WHERE user_id = ?1 AND track_id = ?2",
                    params![&uid_a, &song_1],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                skip_cnt, 1,
                "repeated skip report must increment skip_count once"
            );
        }

        // Later counted play with the same client_play_id removes the skip and counts the play.
        let promoted = record_play_at(
            &state,
            &uid_a,
            MusicRecordPlayRequest {
                track_ref: song_1.clone(),
                client_play_id: Some("skip-to-play-1".into()),
                ms_played: 45_000,
                completed: false,
                skipped: false,
                source_kind: Some("mix".into()),
                source_id: Some("favorites".into()),
            },
            t2 + ChronoDuration::seconds(40),
        )
        .await
        .unwrap();
        assert!(promoted.counted);
        assert!(!promoted.duplicate);
        assert_eq!(promoted.play_count, 2);

        {
            let conn = state.db.conn().unwrap();
            let remaining_skips: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM music_skips WHERE user_id = ?1 AND client_play_id = 'skip-to-play-1'",
                    params![&uid_a],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(remaining_skips, 0, "promoted play must remove the skip row");
            let (pc, sc): (i64, i64) = conn
                .query_row(
                    "SELECT play_count, skip_count FROM music_track_user WHERE user_id = ?1 AND track_id = ?2",
                    params![&uid_a, &song_1],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(pc, 2);
            assert_eq!(sc, 0, "promoting skip to play must undo skip_count");
        }

        server_handle.abort();
    }

    #[tokio::test]
    async fn queue_get_put_enforces_revision_conflicts_and_persists_state() {
        let (_dir, state, uid) = test_state(false);

        let initial = get_queue_handler(State(Arc::clone(&state)), test_auth(&uid))
            .await
            .unwrap()
            .0;
        assert_eq!(initial.revision, 0);
        assert!(initial.items.is_empty());

        let put_v1 = put_queue_handler(
            State(Arc::clone(&state)),
            test_auth(&uid),
            csrf_headers(),
            OptionalConnectInfo(None),
            Json(MusicQueueState {
                items: vec![MusicQueueEntry {
                    entry_id: "e1".into(),
                    track: MusicTrack {
                        track_ref: "yt:phLb_SoPBlA".into(),
                        title: "Not Like Us".into(),
                        ..Default::default()
                    },
                    source: "search".into(),
                }],
                current: Some(0),
                position_ms: 12_000,
                repeat: MusicRepeatMode::All,
                shuffle: false,
                autoplay: true,
                revision: 0,
                updated_by_device_id: "dev-a".into(),
                updated_at: String::new(),
            }),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(put_v1.revision, 1);
        assert_eq!(put_v1.items.len(), 1);
        assert!(!put_v1.updated_at.is_empty());

        // Stale revision 0 must fail with 409 Conflict (`queue_revision_conflict`).
        let conflict = put_queue_handler(
            State(Arc::clone(&state)),
            test_auth(&uid),
            csrf_headers(),
            OptionalConnectInfo(None),
            Json(MusicQueueState {
                revision: 0,
                ..Default::default()
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(conflict.status_code(), StatusCode::CONFLICT);
        assert_eq!(conflict.code(), "queue_revision_conflict");

        // Matching revision 1 succeeds and bumps to 2.
        let put_v2 = put_queue_handler(
            State(Arc::clone(&state)),
            test_auth(&uid),
            csrf_headers(),
            OptionalConnectInfo(None),
            Json(MusicQueueState {
                revision: 1,
                updated_by_device_id: "dev-b".into(),
                ..put_v1.clone()
            }),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(put_v2.revision, 2);

        let reloaded = get_queue_handler(State(Arc::clone(&state)), test_auth(&uid))
            .await
            .unwrap()
            .0;
        assert_eq!(reloaded.revision, 2);
        assert_eq!(reloaded.updated_by_device_id, "dev-b");
        assert_eq!(reloaded.items.len(), 1);

        // A closing page saves only where it stopped; a position for an older queue is dropped.
        for (revision, position_ms) in [(2, 95_000), (1, 7_000)] {
            let saved = save_queue_position_handler(
                State(Arc::clone(&state)),
                test_auth(&uid),
                csrf_headers(),
                OptionalConnectInfo(None),
                Json(QueuePositionRequest {
                    revision,
                    position_ms,
                }),
            )
            .await
            .unwrap();
            assert_eq!(saved, StatusCode::NO_CONTENT);
        }
        let resumed = get_queue_handler(State(Arc::clone(&state)), test_auth(&uid))
            .await
            .unwrap()
            .0;
        assert_eq!(resumed.position_ms, 95_000);
        assert_eq!(resumed.revision, 2);
        assert_eq!(resumed.items, reloaded.items);
    }

    /// A song as the catalogue describes it, playable without a network.
    fn seen_song(video_id: &str, title: &str, explicit: bool) -> mchub_youtube::music::RawTrack {
        serde_json::from_value(serde_json::json!({
            "video_id": video_id,
            "video_type": "atv",
            "title": title,
            "artists": [{ "id": "UCsample0000000000000001", "name": "Sample Artist" }],
            "duration_ms": 214_000,
            "explicit": explicit,
            "year": 2024,
            "thumbnails": [{ "url": "https://lh3.googleusercontent.com/cover=w120-h120", "width": 120, "height": 120 }],
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn personal_edits_stay_personal_when_the_song_is_played() {
        let (_dir, state, uid) = test_state(false);
        state
            .tube
            .cache
            .note_seen_songs(&[seen_song("phLb_SoPBlA", "Shared Title", false)]);
        let track_id = ensure_canonical_track(&state, "yt:phLb_SoPBlA")
            .await
            .unwrap();
        state
            .db
            .conn()
            .unwrap()
            .execute(
                "INSERT INTO music_track_user (user_id, track_id, genre_override, composer_override, artist_override)
                 VALUES (?1, ?2, 'My Private Genre', 'My Composer', 'My Artist')",
                params![&uid, &track_id],
            )
            .unwrap();
        let audio = seed_persisted_audio("phLb_SoPBlA", "Shared Title");
        state.tube.store_persisted_audio(&audio).await;

        let resp = play_handler(
            State(Arc::clone(&state)),
            test_auth(&uid),
            Path(track_id.clone()),
            Query(PlayQuery { refresh: None }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);

        let shared = state
            .music
            .store
            .load_track(store::SHARED_VIEWER, &track_id)
            .unwrap()
            .unwrap();
        assert_eq!(shared.genre, None);
        assert_eq!(shared.composer, None);
        assert_eq!(shared.artists[0].name, "Sample Artist");
        assert_eq!(shared.year, Some(2024));
        assert_eq!(
            shared.art.unwrap().url,
            "https://lh3.googleusercontent.com/cover=w544-h544-l90-rj",
            "the original address is stored, not a signed one"
        );
    }

    #[tokio::test]
    async fn a_song_stored_without_artists_gets_them_on_the_next_play() {
        let (_dir, state, uid) = test_state(false);
        let store = state.music.store.clone();
        let track_id = store
            .resolve_or_mint(&TrackMintInput {
                track_ref: Some("yt:phLb_SoPBlA".into()),
                title: "Stream Title".into(),
                ..Default::default()
            })
            .unwrap();
        state
            .tube
            .cache
            .note_seen_songs(&[seen_song("phLb_SoPBlA", "Stream Title", false)]);
        let audio = seed_persisted_audio("phLb_SoPBlA", "Stream Title");
        state.tube.store_persisted_audio(&audio).await;
        let resp = play_handler(
            State(Arc::clone(&state)),
            test_auth(&uid),
            Path(track_id.clone()),
            Query(PlayQuery { refresh: None }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let song = store.load_track(&uid, &track_id).unwrap().unwrap();
        assert_eq!(song.artists[0].name, "Sample Artist");
        let sort_artist: String = state
            .db
            .conn()
            .unwrap()
            .query_row(
                "SELECT sort_artist FROM music_tracks WHERE id = ?1",
                params![&track_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sort_artist, "sample artist");
    }

    #[tokio::test]
    async fn explicit_songs_do_not_play_for_someone_who_turned_them_off() {
        let (_dir, state, uid) = test_state(false);
        state
            .tube
            .cache
            .note_seen_songs(&[seen_song("phLb_SoPBlA", "Loud Song", true)]);
        let audio = seed_persisted_audio("phLb_SoPBlA", "Loud Song");
        state.tube.store_persisted_audio(&audio).await;
        let play = |track_ref: &str| {
            play_handler(
                State(Arc::clone(&state)),
                test_auth(&uid),
                Path(track_ref.to_string()),
                Query(PlayQuery { refresh: None }),
            )
        };
        let set_allowed = |allowed: bool| {
            state
                .db
                .conn()
                .unwrap()
                .execute(
                    "INSERT INTO music_prefs (user_id, prefs_json, revision, updated_at)
                     VALUES (?1, ?2, 1, ?3)
                     ON CONFLICT(user_id) DO UPDATE SET prefs_json = excluded.prefs_json",
                    params![
                        &uid,
                        serde_json::json!({ "allow_explicit": allowed }).to_string(),
                        now_iso()
                    ],
                )
                .unwrap();
        };
        set_allowed(false);
        assert_eq!(play("yt:phLb_SoPBlA").await.status(), StatusCode::FORBIDDEN);
        set_allowed(true);
        assert_eq!(play("yt:phLb_SoPBlA").await.status(), StatusCode::OK);
        // Now the song has a record, which says the same.
        set_allowed(false);
        assert_eq!(play("yt:phLb_SoPBlA").await.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn play_reports_neither_invent_songs_nor_bring_deleted_plays_back() {
        let (_dir, state, uid) = test_state(false);
        let report = |track_ref: &str, ms_played: u64, completed: bool| {
            let req = MusicRecordPlayRequest {
                track_ref: track_ref.into(),
                client_play_id: Some("play-1".into()),
                ms_played,
                completed,
                skipped: false,
                source_kind: None,
                source_id: None,
            };
            let (state, uid) = (Arc::clone(&state), uid.clone());
            async move { record_play_at(&state, &uid, req, Utc::now()).await }
        };

        // YouTube is out of reach here, so nobody can say what this song is.
        for key in [
            "visionos",
            "ios_producer",
            "tv_samsung",
            "tv_downgraded",
            "web_remix",
        ] {
            state
                .tube
                .engine
                .gate()
                .record_failure(key, "rate limited", true);
        }
        let unknown = report("yt:NoSuchSong1", 60_000, false).await;
        assert!(matches!(unknown, Err(ApiError::NotFound(_))));

        state
            .tube
            .cache
            .note_seen_songs(&[seen_song("phLb_SoPBlA", "Sample Song", false)]);
        let first = report("yt:phLb_SoPBlA", 40_000, false).await.unwrap();
        assert!(first.counted);
        assert_eq!(first.play_count, 1);

        // The history is cleared while the song still plays; its last report changes nothing.
        state
            .db
            .conn()
            .unwrap()
            .execute_batch("DELETE FROM music_plays; UPDATE music_track_user SET play_count = 0;")
            .unwrap();
        state
            .music
            .personal
            .forget_plays(&uid, ["play-1".to_string()]);
        let last = report("yt:phLb_SoPBlA", 214_000, true).await.unwrap();
        assert!(!last.counted);
        assert_eq!(last.play_count, 0);
        let conn = state.db.conn().unwrap();
        let songs: i64 = conn
            .query_row("SELECT COUNT(*) FROM music_tracks", [], |r| r.get(0))
            .unwrap();
        let plays: i64 = conn
            .query_row("SELECT COUNT(*) FROM music_plays", [], |r| r.get(0))
            .unwrap();
        assert_eq!((songs, plays), (1, 0));
    }
}
