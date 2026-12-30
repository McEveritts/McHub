//! Music catalogue browse, charts, moods, search, artist, album, lyrics, credits, and resolve routes,
//! plus the cross-module server seams (`resolve_audio`, `track_info`, `radio_tracks`,
//! `artist_page_for`, `album_page_for`, `ytm_playlist_page`, `search_songs`).
//!
//! Caching strategy over `tube-cache.sqlite` (`music_kv_cache`):
//! - Search & suggestions: 15 min
//! - Radio & related & next: 2 h
//! - Charts, New, Home, Explore: 6 h
//! - Artist, Artist section, Moods, Mood detail, YTM playlist: 24 h
//! - Album & OLAK audio playlist: 7 d
//! - Lyrics & credits: 30 d
//! - Negative cache & stale-refresh cooldown: 5 min
//!
//! All upstream lookups coalesce concurrently on the same cache key (`KeyedAsyncLocks`) and serve
//! expired cached copies flagged with `x-mchub-stale: 1` when upstream fails (stale-while-error).

use crate::crypto::Crypto;
use crate::db::Db;
use crate::error::{ApiError, ApiResult};
use crate::music::library::build_music_art;
use crate::music::resolve::{extract_resolvable_channel_url, resolve_music_url};
use crate::music::store::{self, TrackMintInput, TrackSourceInput, TrackSourceKind};
use crate::music::{demo, MusicAuthUser};
use crate::state::{AppState, KeyedAsyncLocks};
use crate::tube::cache::TubeCache;
use crate::tube::proxy::map_yt_error;
use crate::tube::{normalize_stored_img_url, now_unix, sha256_hex, signed_remote_img_url};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use futures::future::BoxFuture;
use mchub_models::{
    is_valid_music_entity_id, is_valid_music_track_ref, is_valid_yt_video_id, MusicAlbumPage,
    MusicAlbumRef, MusicAlbumSummary, MusicArt, MusicArtistPage, MusicArtistRef,
    MusicArtistSummary, MusicChartCountry, MusicChartsPage, MusicCreditSection, MusicCredits,
    MusicItem, MusicLyricLine, MusicLyrics, MusicMood, MusicPlaylistItem, MusicPlaylistKind,
    MusicPlaylistPage, MusicPlaylistSource, MusicPlaylistSummary, MusicPrefs, MusicRadioPage,
    MusicResolveResponse, MusicSearchResponse, MusicSectionToken, MusicShelf, MusicShelfPage,
    MusicShelfStyle, MusicStation, MusicSuggestions, MusicTrack, MusicTrackState,
    TubeResolveResponse,
};
use mchub_youtube::music::common::{best_square_or_largest_thumbnail_url, best_thumbnail_url};
use mchub_youtube::music::search::search_filter_params;
use mchub_youtube::music::{
    find_chart_song_playlists, match_album_audio_all, match_album_audio_track,
    match_search_audio_track, normalize_playlist_id, parse_album, parse_artist, parse_browse_page,
    parse_charts, parse_credits, parse_lyrics_timed, parse_lyrics_web, parse_moods, parse_next,
    parse_playlist, parse_search, parse_suggestions, RawAlbumPage, RawAlbumRef, RawAlbumSummary,
    RawArtistPage, RawArtistSummary, RawBrowsePage, RawChartsPage, RawCreditsPage, RawItem,
    RawLyricsPage, RawMoodCategory, RawMoodsPage, RawNextPage, RawPlaylistPage, RawPlaylistSummary,
    RawSearchPage, RawSectionEndpoint, RawShelf, RawShelfStyleHint, RawSuggestionsPage,
    RawThumbnail, RawTrack, RawVideoType, AUDIO_MATCH_DURATION_TOLERANCE_MS,
};
use mchub_youtube::{Lane, MusicClient, YouTubeEngine, YouTubeError};
use rusqlite::{params, Connection, OptionalExtension};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

// =============================================================================================
// Cache TTL constants
// =============================================================================================

const TTL_SEARCH_SECS: i64 = 15 * 60;
const TTL_RADIO_SECS: i64 = 2 * 3_600;
const TTL_CHARTS_NEW_SECS: i64 = 6 * 3_600;
const TTL_ARTIST_MOOD_SECS: i64 = 24 * 3_600;
const TTL_ALBUM_SECS: i64 = 7 * 86_400;
const TTL_LYRICS_CREDITS_SECS: i64 = 30 * 86_400;
/// Plain lyrics, while it is not known whether there are synced ones.
const TTL_LYRICS_UNSURE_SECS: i64 = 3_600;
const TTL_NEGATIVE_SECS: i64 = 5 * 60;
const TTL_NETWORK_ERROR_SECS: i64 = 30;
/// Expired positive entries remain persisted for up to 7 extra days so stale-while-error
/// can serve them during an upstream outage.
const STALE_GRACE_SECS: i64 = 7 * 86_400;

const SECTION_TOKEN_DOMAIN: &str = "mchub-music-section-v1";
const MAX_SECTION_TOKEN_LEN: usize = 4096;
const STALE_HEADER_NAME: HeaderName = HeaderName::from_static("x-mchub-stale");

const GOOGLE_IMAGE_HOSTS: [&str; 4] = [
    "lh3.googleusercontent.com",
    "yt3.googleusercontent.com",
    "yt3.ggpht.com",
    "yt4.ggpht.com",
];

// =============================================================================================
// Response wrapper with stale-while-error flagging
// =============================================================================================

struct CatalogJson<T> {
    body: T,
    stale: bool,
}

impl<T: Serialize> CatalogJson<T> {
    fn fresh(body: T) -> Self {
        Self { body, stale: false }
    }

    fn with_stale(body: T, stale: bool) -> Self {
        Self { body, stale }
    }
}

impl<T: Serialize> IntoResponse for CatalogJson<T> {
    fn into_response(self) -> Response {
        let mut resp = Json(self.body).into_response();
        if self.stale {
            resp.headers_mut()
                .insert(STALE_HEADER_NAME, HeaderValue::from_static("1"));
            resp.headers_mut().insert(
                header::WARNING,
                HeaderValue::from_static("110 - \"Response is stale\""),
            );
        }
        resp
    }
}

// =============================================================================================
// Upstream abstraction (real YouTubeEngine in prod; mockable in unit/handler tests)
// =============================================================================================

pub(crate) trait CatalogUpstream: Send + Sync {
    fn browse<'a>(
        &'a self,
        browse_id: Option<&'a str>,
        params: Option<&'a str>,
        continuation: Option<&'a str>,
        client: MusicClient,
        lane: Lane,
    ) -> BoxFuture<'a, Result<serde_json::Value, YouTubeError>>;

    fn browse_form<'a>(
        &'a self,
        browse_id: &'a str,
        params: Option<&'a str>,
        selected_values: &'a [String],
        client: MusicClient,
        lane: Lane,
    ) -> BoxFuture<'a, Result<serde_json::Value, YouTubeError>>;

    fn search<'a>(
        &'a self,
        query: Option<&'a str>,
        params: Option<&'a str>,
        continuation: Option<&'a str>,
        lane: Lane,
    ) -> BoxFuture<'a, Result<serde_json::Value, YouTubeError>>;

    fn next<'a>(
        &'a self,
        video_id: Option<&'a str>,
        playlist_id: Option<&'a str>,
        params: Option<&'a str>,
        continuation: Option<&'a str>,
        client: MusicClient,
        lane: Lane,
    ) -> BoxFuture<'a, Result<serde_json::Value, YouTubeError>>;

    fn suggestions<'a>(
        &'a self,
        query: &'a str,
        lane: Lane,
    ) -> BoxFuture<'a, Result<serde_json::Value, YouTubeError>>;

    fn resolve_url<'a>(
        &'a self,
        url: &'a str,
    ) -> BoxFuture<'a, Result<TubeResolveResponse, YouTubeError>>;
}

impl CatalogUpstream for YouTubeEngine {
    fn browse<'a>(
        &'a self,
        browse_id: Option<&'a str>,
        params: Option<&'a str>,
        continuation: Option<&'a str>,
        client: MusicClient,
        lane: Lane,
    ) -> BoxFuture<'a, Result<serde_json::Value, YouTubeError>> {
        Box::pin(self.music_browse(browse_id, params, continuation, client, lane))
    }

    fn browse_form<'a>(
        &'a self,
        browse_id: &'a str,
        params: Option<&'a str>,
        selected_values: &'a [String],
        client: MusicClient,
        lane: Lane,
    ) -> BoxFuture<'a, Result<serde_json::Value, YouTubeError>> {
        Box::pin(self.music_browse_form(browse_id, params, selected_values, client, lane))
    }

    fn search<'a>(
        &'a self,
        query: Option<&'a str>,
        params: Option<&'a str>,
        continuation: Option<&'a str>,
        lane: Lane,
    ) -> BoxFuture<'a, Result<serde_json::Value, YouTubeError>> {
        Box::pin(self.music_search(query, params, continuation, lane))
    }

    fn next<'a>(
        &'a self,
        video_id: Option<&'a str>,
        playlist_id: Option<&'a str>,
        params: Option<&'a str>,
        continuation: Option<&'a str>,
        client: MusicClient,
        lane: Lane,
    ) -> BoxFuture<'a, Result<serde_json::Value, YouTubeError>> {
        Box::pin(self.music_next(video_id, playlist_id, params, continuation, client, lane))
    }

    fn suggestions<'a>(
        &'a self,
        query: &'a str,
        lane: Lane,
    ) -> BoxFuture<'a, Result<serde_json::Value, YouTubeError>> {
        Box::pin(self.music_suggestions(query, lane))
    }

    fn resolve_url<'a>(
        &'a self,
        url: &'a str,
    ) -> BoxFuture<'a, Result<TubeResolveResponse, YouTubeError>> {
        Box::pin(self.resolve_url(url))
    }
}

// =============================================================================================
// Request-coalesced SQLite KV cache with negative caching + stale-while-error
// =============================================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
struct KvEnvelope<T> {
    fresh_until: i64,
    #[serde(default)]
    retry_after: i64,
    #[serde(default)]
    negative: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error_status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    value: Option<T>,
}

struct CachedFetch<T> {
    value: T,
    stale: bool,
}

fn coalescing_locks() -> &'static KeyedAsyncLocks {
    static LOCKS: OnceLock<KeyedAsyncLocks> = OnceLock::new();
    LOCKS.get_or_init(KeyedAsyncLocks::new)
}

fn compact_key_part(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() <= 80
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        trimmed.to_string()
    } else {
        sha256_hex(trimmed)
    }
}

fn map_catalog_yt_error(err: YouTubeError) -> ApiError {
    match err {
        YouTubeError::RateLimited(msg) => ApiError::with_code(
            StatusCode::TOO_MANY_REQUESTS,
            "music_upstream_rate_limited",
            msg,
        ),
        other => map_yt_error(other),
    }
}

/// How long a failed answer is repeated without asking again. A call that YouTube never saw says
/// nothing about the page, and a broken connection may be back in a moment.
fn negative_ttl_secs(err: &YouTubeError) -> Option<i64> {
    match err {
        YouTubeError::InvalidInput(_) => None,
        _ if err.is_local_refusal() => None,
        YouTubeError::Network(_) => Some(TTL_NETWORK_ERROR_SECS),
        _ => Some(TTL_NEGATIVE_SECS),
    }
}

fn error_parts_for_cache(err: &ApiError) -> (u16, String, String) {
    let status = err.status_code().as_u16();
    let code = match status {
        404 => "not_found",
        429 => "music_upstream_rate_limited",
        503 => "service_unavailable",
        _ => "bad_gateway",
    }
    .to_string();
    let message = err.to_string();
    (status, code, message)
}

fn reconstruct_cached_error<T>(env: &KvEnvelope<T>) -> ApiError {
    let status = env
        .error_status
        .and_then(|s| StatusCode::from_u16(s).ok())
        .unwrap_or(StatusCode::BAD_GATEWAY);
    let code: &'static str = match env.error_code.as_deref() {
        Some("not_found") => "not_found",
        Some("music_upstream_rate_limited") => "music_upstream_rate_limited",
        Some("service_unavailable") => "service_unavailable",
        Some("bad_gateway") => "bad_gateway",
        _ => "music_upstream_error",
    };
    let msg = env
        .error_message
        .clone()
        .unwrap_or_else(|| "Music upstream request recently failed".to_string());
    ApiError::with_code(status, code, msg)
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> ApiResult<T> + Send + 'static,
) -> ApiResult<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))?
}

async fn read_envelope<T: DeserializeOwned + Send + 'static>(
    cache: &TubeCache,
    cache_key: &str,
    now: i64,
) -> Option<KvEnvelope<T>> {
    let c = cache.clone();
    let key = cache_key.to_string();
    let raw = blocking(move || c.get_music_kv_at(&key, now))
        .await
        .ok()??;
    serde_json::from_str(&raw).ok()
}

async fn write_envelope<T: Serialize + Send + 'static>(
    cache: &TubeCache,
    cache_key: &str,
    kind: &str,
    env: KvEnvelope<T>,
    row_ttl_secs: i64,
    now: i64,
) {
    let Ok(payload) = serde_json::to_string(&env) else {
        return;
    };
    let c = cache.clone();
    let key = cache_key.to_string();
    let kind_s = kind.to_string();
    let ttl = Duration::from_secs(row_ttl_secs.max(1) as u64);
    let _ = blocking(move || c.put_music_kv_at(&key, &kind_s, &payload, ttl, now)).await;
}

/// Shared single-flight, persistent SQLite cache helper supporting:
/// - fresh hits
/// - negative cache hits (see [`negative_ttl_secs`])
/// - concurrent request coalescing on `cache_key`
/// - stale-while-error fallback (returning `stale: true` and recording a 5-min refresh cooldown)
async fn cached_fetch<T, F, Fut>(
    cache: &TubeCache,
    cache_key: &str,
    kind: &str,
    ttl_secs: i64,
    fetch_fn: F,
) -> ApiResult<CachedFetch<T>>
where
    T: Clone + Serialize + DeserializeOwned + Send + Sync + 'static,
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<T, YouTubeError>>,
{
    cached_fetch_with_ttl(cache, cache_key, kind, || async move {
        Ok((fetch_fn().await?, ttl_secs))
    })
    .await
}

/// [`cached_fetch`] for an answer that itself decides how many seconds it is kept.
async fn cached_fetch_with_ttl<T, F, Fut>(
    cache: &TubeCache,
    cache_key: &str,
    kind: &str,
    fetch_fn: F,
) -> ApiResult<CachedFetch<T>>
where
    T: Clone + Serialize + DeserializeOwned + Send + Sync + 'static,
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<(T, i64), YouTubeError>>,
{
    let now = now_unix();

    // 1. Unlocked fast path.
    if let Some(env) = read_envelope::<T>(cache, cache_key, now).await {
        if env.negative && now < env.fresh_until {
            return Err(reconstruct_cached_error(&env));
        }
        if let Some(val) = env.value {
            if now < env.fresh_until {
                return Ok(CachedFetch {
                    value: val,
                    stale: false,
                });
            }
            if now < env.retry_after {
                return Ok(CachedFetch {
                    value: val,
                    stale: true,
                });
            }
        }
    }

    // 2. Coalesce concurrent fetches for the same (cache_db, cache_key).
    let lock_key = format!("{}|{cache_key}", cache.path().display());
    let _guard = coalescing_locks().lock_owned(&lock_key).await;

    let now = now_unix();
    let mut stale_fallback: Option<KvEnvelope<T>> = None;
    if let Some(env) = read_envelope::<T>(cache, cache_key, now).await {
        if env.negative && now < env.fresh_until {
            return Err(reconstruct_cached_error(&env));
        }
        if env.value.is_some() {
            if now < env.fresh_until {
                if let Some(value) = env.value {
                    return Ok(CachedFetch {
                        value,
                        stale: false,
                    });
                }
            } else if now < env.retry_after {
                if let Some(value) = env.value {
                    return Ok(CachedFetch { value, stale: true });
                }
            } else {
                stale_fallback = Some(env);
            }
        }
    }

    // 3. Call upstream.
    match fetch_fn().await {
        Ok((fresh_val, ttl_secs)) => {
            let write_now = now_unix();
            let env = KvEnvelope {
                fresh_until: write_now.saturating_add(ttl_secs),
                retry_after: 0,
                negative: false,
                error_status: None,
                error_code: None,
                error_message: None,
                value: Some(fresh_val.clone()),
            };
            write_envelope(
                cache,
                cache_key,
                kind,
                env,
                ttl_secs.saturating_add(STALE_GRACE_SECS),
                write_now,
            )
            .await;
            Ok(CachedFetch {
                value: fresh_val,
                stale: false,
            })
        }
        Err(yt_err) => {
            let err_now = now_unix();
            let negative_ttl = negative_ttl_secs(&yt_err);
            let api_err = map_catalog_yt_error(yt_err);
            if let Some(mut stale_env) = stale_fallback {
                if let Some(val) = stale_env.value.clone() {
                    if let Some(ttl) = negative_ttl {
                        stale_env.retry_after = err_now.saturating_add(ttl);
                        write_envelope(
                            cache,
                            cache_key,
                            kind,
                            stale_env,
                            STALE_GRACE_SECS,
                            err_now,
                        )
                        .await;
                    }
                    return Ok(CachedFetch {
                        value: val,
                        stale: true,
                    });
                }
            }
            if let Some(ttl) = negative_ttl {
                let (status, code, msg) = error_parts_for_cache(&api_err);
                let neg_env: KvEnvelope<T> = KvEnvelope {
                    fresh_until: err_now.saturating_add(ttl),
                    retry_after: 0,
                    negative: true,
                    error_status: Some(status),
                    error_code: Some(code),
                    error_message: Some(msg),
                    value: None,
                };
                write_envelope(cache, cache_key, kind, neg_env, ttl, err_now).await;
            }
            Err(api_err)
        }
    }
}

// =============================================================================================
// Signed image URLs (sized BEFORE signing) & opaque sealed section tokens
// =============================================================================================

/// Rewrites the trailing Google image size directive (`=w...-h...`, `=s...`) BEFORE signing,
/// because the same-origin proxy cannot resize images. Leaves non-Google hosts (`i.ytimg.com`)
/// untouched.
pub(crate) fn rewrite_google_image_size(raw_url: &str, size_directive: &str) -> String {
    let trimmed = raw_url.trim();
    let candidate = if let Some(rest) = trimmed.strip_prefix("//") {
        format!("https://{rest}")
    } else {
        trimmed.to_string()
    };
    let Ok(mut parsed) = url::Url::parse(&candidate) else {
        return candidate;
    };
    let Some(host) = parsed.host_str().map(|h| h.to_ascii_lowercase()) else {
        return candidate;
    };
    if !GOOGLE_IMAGE_HOSTS.contains(&host.as_str()) {
        return candidate;
    }
    let path = parsed.path().to_string();
    let new_path = if let Some(slash_idx) = path.rfind('/') {
        let (prefix, last_seg) = path.split_at(slash_idx + 1);
        let base_seg = match last_seg.find('=') {
            Some(eq_idx) => &last_seg[..eq_idx],
            None => last_seg,
        };
        if base_seg.is_empty() {
            path
        } else {
            format!("{prefix}{base_seg}={size_directive}")
        }
    } else {
        path
    };
    parsed.set_path(&new_path);
    parsed.to_string()
}

fn sign_art_from_thumbs(
    crypto: &Crypto,
    thumbs: &[RawThumbnail],
    banner: bool,
) -> Option<MusicArt> {
    let raw = if banner {
        best_thumbnail_url(thumbs)?
    } else {
        best_square_or_largest_thumbnail_url(thumbs)?
    };
    sign_art_from_url(crypto, raw, banner)
}

fn sign_art_from_url(crypto: &Crypto, raw_url: &str, banner: bool) -> Option<MusicArt> {
    let (full_spec, thumb_spec) = if banner {
        // The whole photo, whatever its shape: a wide cut through a portrait loses the face.
        ("w1280-h1280-l90-rj", "w640-h640-l90-rj")
    } else {
        ("w544-h544-l90-rj", "w120-h120-l90-rj")
    };
    let sized_full = rewrite_google_image_size(raw_url, full_spec);
    let sized_thumb = rewrite_google_image_size(raw_url, thumb_spec);
    let url = signed_remote_img_url(crypto, &sized_full)?;
    let thumb_url = signed_remote_img_url(crypto, &sized_thumb);
    Some(MusicArt {
        url,
        thumb_url,
        tint: None,
    })
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct SealedSectionPayload {
    b: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    p: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    v: bool,
}

/// Seals `{browse_id, params}` into a deterministic, URL-safe, HMAC-authenticated opaque token
/// (`<32hex-mac><base64url-json>`, strictly `[A-Za-z0-9_-]`).
pub(crate) fn seal_section_token(
    crypto: &Crypto,
    browse_id: &str,
    params: Option<&str>,
) -> MusicSectionToken {
    seal_section_token_with_kind(crypto, browse_id, params, false)
}

/// Seals `{browse_id, params, videos}` into a deterministic, URL-safe, HMAC-authenticated
/// opaque token so video-shelf "See all" sections preserve video item classification even
/// across localized titles or continuation pages.
pub(crate) fn seal_section_token_with_kind(
    crypto: &Crypto,
    browse_id: &str,
    params: Option<&str>,
    videos: bool,
) -> MusicSectionToken {
    let payload = SealedSectionPayload {
        b: browse_id.to_string(),
        p: params.map(str::to_string),
        v: videos,
    };
    let json = serde_json::to_string(&payload).unwrap_or_default();
    let encoded = URL_SAFE_NO_PAD.encode(json.as_bytes());
    let mac = crypto.sign_deterministic_hex(SECTION_TOKEN_DOMAIN, &encoded);
    MusicSectionToken(format!("{mac}{encoded}"))
}

/// Constant-time verification and decoding of a sealed [`MusicSectionToken`].
pub(crate) fn unseal_section_token(crypto: &Crypto, token: &str) -> ApiResult<RawSectionEndpoint> {
    let trimmed = token.trim();
    if trimmed.len() <= 32 || trimmed.len() > MAX_SECTION_TOKEN_LEN {
        return Err(ApiError::BadRequest("Invalid section token".into()));
    }
    // The token comes from the address bar, so byte 32 can lie inside a character.
    let (mac, encoded) = trimmed
        .split_at_checked(32)
        .ok_or_else(|| ApiError::BadRequest("Invalid section token".into()))?;
    if !mac.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        || !crypto.verify_deterministic_hex(SECTION_TOKEN_DOMAIN, encoded, mac)
    {
        return Err(ApiError::BadRequest("Invalid section token".into()));
    }
    let raw = URL_SAFE_NO_PAD
        .decode(encoded.as_bytes())
        .map_err(|_| ApiError::BadRequest("Invalid section token".into()))?;
    let payload: SealedSectionPayload = serde_json::from_slice(&raw)
        .map_err(|_| ApiError::BadRequest("Invalid section token".into()))?;
    if payload.b.trim().is_empty() || payload.b.len() > 256 {
        return Err(ApiError::BadRequest("Invalid section token".into()));
    }
    Ok(RawSectionEndpoint {
        browse_id: payload.b,
        params: payload.p,
        videos: payload.v,
    })
}

// =============================================================================================
// Raw -> Wire Model Converters
// =============================================================================================

fn map_track(crypto: &Crypto, raw: &RawTrack) -> MusicTrack {
    let is_video = raw.video_type.is_video_source();
    MusicTrack {
        track_ref: format!("yt:{}", raw.video_id),
        video_id: Some(raw.video_id.clone()),
        music_video_id: is_video.then(|| raw.video_id.clone()),
        title: raw.title.clone(),
        artists: raw
            .artists
            .iter()
            .map(|a| MusicArtistRef {
                id: a.id.clone(),
                name: a.name.clone(),
            })
            .collect(),
        album: raw.album.as_ref().map(|a| MusicAlbumRef {
            id: a.id.clone(),
            name: a.name.clone(),
        }),
        duration_ms: raw.duration_ms,
        explicit: raw.explicit,
        disc_no: None,
        track_no: raw.track_no,
        year: raw.year,
        genre: None,
        composer: None,
        art: sign_art_from_thumbs(crypto, &raw.thumbnails, false),
        is_video,
        plays_text: raw.plays_text.clone(),
        added_at: None,
        last_played_at: None,
        play_count: 0,
        state: MusicTrackState {
            unavailable: raw.unavailable,
            ..Default::default()
        },
    }
}

fn map_album_summary(crypto: &Crypto, raw: &RawAlbumSummary) -> MusicAlbumSummary {
    MusicAlbumSummary {
        id: raw.id.clone(),
        title: raw.title.clone(),
        artists: raw
            .artists
            .iter()
            .map(|a| MusicArtistRef {
                id: a.id.clone(),
                name: a.name.clone(),
            })
            .collect(),
        kind: raw.kind,
        year: raw.year,
        art: sign_art_from_thumbs(crypto, &raw.thumbnails, false),
        explicit: raw.explicit,
        in_library: false,
        favorite: false,
        library_track_count: None,
        track_count: None,
    }
}

fn map_artist_summary(crypto: &Crypto, raw: &RawArtistSummary) -> MusicArtistSummary {
    MusicArtistSummary {
        id: raw.id.clone(),
        name: raw.name.clone(),
        art: sign_art_from_thumbs(crypto, &raw.thumbnails, false),
        subtitle: raw.subtitle.clone(),
        in_library: false,
        favorite: false,
    }
}

fn map_playlist_summary(crypto: &Crypto, raw: &RawPlaylistSummary) -> MusicPlaylistSummary {
    MusicPlaylistSummary {
        id: raw.id.clone(),
        source: MusicPlaylistSource::Ytm,
        kind: MusicPlaylistKind::User,
        title: raw.title.clone(),
        description: raw.subtitle.clone().unwrap_or_default(),
        owner: raw.owner.clone(),
        art: sign_art_from_thumbs(crypto, &raw.thumbnails, false),
        cover_arts: Vec::new(),
        track_count: raw.track_count.unwrap_or(0),
        duration_ms: None,
        folder_id: None,
        pinned: false,
        collaborative: false,
        can_edit: false,
        is_owner: false,
        revision: 0,
        updated_at: None,
    }
}

fn map_mood(crypto: &Crypto, raw: &RawMoodCategory) -> MusicMood {
    let token = seal_section_token(crypto, &raw.browse_id, raw.params.as_deref());
    MusicMood {
        id: token.0.clone(),
        title: raw.title.clone(),
        token,
        tint: raw.tint_hex.clone(),
        art: None,
    }
}

fn map_item(crypto: &Crypto, raw: &RawItem) -> MusicItem {
    match raw {
        RawItem::Track(t) => MusicItem::Track(map_track(crypto, t)),
        RawItem::Video(v) => {
            let mut trk = map_track(crypto, v);
            trk.is_video = true;
            if trk.music_video_id.is_none() {
                trk.music_video_id = trk.video_id.clone();
            }
            MusicItem::Video(trk)
        }
        RawItem::Album(a) => MusicItem::Album(map_album_summary(crypto, a)),
        RawItem::Artist(a) => MusicItem::Artist(map_artist_summary(crypto, a)),
        RawItem::Playlist(p) => MusicItem::Playlist(map_playlist_summary(crypto, p)),
        RawItem::Mood(m) => MusicItem::Mood(map_mood(crypto, m)),
    }
}

fn map_shelf_style(hint: RawShelfStyleHint) -> MusicShelfStyle {
    match hint {
        RawShelfStyleHint::Cards => MusicShelfStyle::Cards,
        RawShelfStyleHint::SquareGrid => MusicShelfStyle::SquareGrid,
        RawShelfStyleHint::SongRows => MusicShelfStyle::SongRows,
        RawShelfStyleHint::Circles => MusicShelfStyle::Circles,
        RawShelfStyleHint::Chips => MusicShelfStyle::Chips,
    }
}

fn map_shelf(crypto: &Crypto, id_prefix: &str, idx: usize, raw: &RawShelf) -> MusicShelf {
    let shelf_is_videos =
        !raw.items.is_empty() && raw.items.iter().all(|i| matches!(i, RawItem::Video(_)));
    MusicShelf {
        id: format!("{id_prefix}_{idx}"),
        title: raw.title.clone(),
        subtitle: raw.subtitle.clone(),
        style: map_shelf_style(raw.style_hint),
        items: raw.items.iter().map(|i| map_item(crypto, i)).collect(),
        see_all: raw.see_all.as_ref().map(|ep| {
            seal_section_token_with_kind(
                crypto,
                &ep.browse_id,
                ep.params.as_deref(),
                ep.videos || shelf_is_videos,
            )
        }),
    }
}

// =============================================================================================
// Per-user annotation (`store::annotate`, album/artist state) & explicit content filtering
// =============================================================================================

pub(crate) fn load_allow_explicit(conn: &Connection, user_id: &str) -> bool {
    let raw: Option<String> = conn
        .query_row(
            "SELECT prefs_json FROM music_prefs WHERE user_id = ?1",
            params![user_id],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    raw.and_then(|s| serde_json::from_str::<MusicPrefs>(&s).ok())
        .map(|p| p.allow_explicit)
        .unwrap_or(true)
}

fn annotate_album_summaries(
    conn: &Connection,
    user_id: &str,
    albums: &mut [MusicAlbumSummary],
) -> ApiResult<()> {
    if albums.is_empty() {
        return Ok(());
    }
    let ids: Vec<String> = albums
        .iter()
        .map(|a| a.id.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();

    let mut in_lib: HashSet<String> = HashSet::new();
    let mut favs: HashSet<String> = HashSet::new();
    let mut lib_counts: HashMap<String, u32> = HashMap::new();

    for chunk in ids.chunks(400) {
        let ph = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(", ");
        let mut bind: Vec<rusqlite::types::Value> = Vec::with_capacity(chunk.len() + 1);
        bind.push(rusqlite::types::Value::Text(user_id.to_string()));
        for id in chunk {
            bind.push(rusqlite::types::Value::Text(id.clone()));
        }

        // Library albums
        {
            let sql = format!(
                "SELECT album_id FROM music_library_albums WHERE user_id = ?1 AND album_id IN ({ph})"
            );
            let mut stmt = conn.prepare(&sql)?;
            for row in stmt.query_map(rusqlite::params_from_iter(bind.iter()), |r| {
                r.get::<_, String>(0)
            })? {
                in_lib.insert(row?);
            }
        }
        // Entity favorites
        {
            let sql = format!(
                "SELECT id FROM music_entity_user WHERE user_id = ?1 AND kind = 'album' AND favorite = 1 AND id IN ({ph})"
            );
            let mut stmt = conn.prepare(&sql)?;
            for row in stmt.query_map(rusqlite::params_from_iter(bind.iter()), |r| {
                r.get::<_, String>(0)
            })? {
                favs.insert(row?);
            }
        }
        // Per-album library track count (including tracks shared across releases)
        {
            let numbered_ph = (2..=(chunk.len() + 1))
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT aid, COUNT(DISTINCT track_id) FROM (
                     SELECT mat.album_id AS aid, lt.track_id
                     FROM music_library_tracks lt
                     JOIN music_album_tracks mat ON mat.track_id = lt.track_id
                     WHERE lt.user_id = ?1 AND mat.album_id IN ({numbered_ph})
                     UNION
                     SELECT t.album_id AS aid, lt.track_id
                     FROM music_library_tracks lt
                     JOIN music_tracks t ON t.id = lt.track_id
                     WHERE lt.user_id = ?1 AND t.album_id IN ({numbered_ph})
                 ) GROUP BY aid"
            );
            let mut stmt = conn.prepare(&sql)?;
            for row in stmt.query_map(rusqlite::params_from_iter(bind.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })? {
                let (aid, cnt) = row?;
                if let Ok(c) = u32::try_from(cnt.max(0)) {
                    lib_counts.insert(aid, c);
                }
            }
        }
    }

    for alb in albums.iter_mut() {
        let cnt = lib_counts.get(&alb.id).copied();
        alb.in_library = in_lib.contains(&alb.id) || cnt.is_some_and(|c| c > 0);
        alb.favorite = favs.contains(&alb.id);
        if cnt.is_some() {
            alb.library_track_count = cnt;
        }
    }
    Ok(())
}

fn annotate_artist_summaries(
    conn: &Connection,
    user_id: &str,
    artists: &mut [MusicArtistSummary],
) -> ApiResult<()> {
    if artists.is_empty() {
        return Ok(());
    }
    let ids: Vec<String> = artists
        .iter()
        .map(|a| a.id.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();

    let mut in_lib: HashSet<String> = HashSet::new();
    let mut favs: HashSet<String> = HashSet::new();

    for chunk in ids.chunks(400) {
        let ph = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(", ");
        let mut bind: Vec<rusqlite::types::Value> = Vec::with_capacity(chunk.len() + 1);
        bind.push(rusqlite::types::Value::Text(user_id.to_string()));
        for id in chunk {
            bind.push(rusqlite::types::Value::Text(id.clone()));
        }

        {
            let sql = format!(
                "SELECT artist_id FROM music_library_artists WHERE user_id = ?1 AND artist_id IN ({ph})"
            );
            let mut stmt = conn.prepare(&sql)?;
            for row in stmt.query_map(rusqlite::params_from_iter(bind.iter()), |r| {
                r.get::<_, String>(0)
            })? {
                in_lib.insert(row?);
            }
        }
        {
            let sql = format!(
                "SELECT id FROM music_entity_user WHERE user_id = ?1 AND kind = 'artist' AND favorite = 1 AND id IN ({ph})"
            );
            let mut stmt = conn.prepare(&sql)?;
            for row in stmt.query_map(rusqlite::params_from_iter(bind.iter()), |r| {
                r.get::<_, String>(0)
            })? {
                favs.insert(row?);
            }
        }
    }

    for art in artists.iter_mut() {
        art.in_library = in_lib.contains(&art.id);
        art.favorite = favs.contains(&art.id);
    }
    Ok(())
}

/// Batch-annotates all tracks, albums, and artists across `shelves` in one DB connection,
/// then applies the user's `allow_explicit` filter.
fn annotate_and_filter_shelves(
    conn: &Connection,
    user_id: &str,
    shelves: &mut Vec<MusicShelf>,
) -> ApiResult<()> {
    let allow_explicit = load_allow_explicit(conn, user_id);
    let mut tracks: Vec<MusicTrack> = Vec::new();
    let mut orig_track_nos: Vec<Option<u16>> = Vec::new();
    let mut albums: Vec<MusicAlbumSummary> = Vec::new();
    let mut artists: Vec<MusicArtistSummary> = Vec::new();

    for shelf in shelves.iter() {
        for item in &shelf.items {
            match item {
                MusicItem::Track(t) | MusicItem::Video(t) => {
                    // Chart / shelf rankings in `track_no` are display positions, not album
                    // track numbers; strip them before recording-identity annotation and
                    // restore them afterwards unless the user has a Get Info override.
                    orig_track_nos.push(t.track_no);
                    let mut clean = t.clone();
                    clean.track_no = None;
                    clean.disc_no = None;
                    tracks.push(clean);
                }
                MusicItem::Album(a) => albums.push(a.clone()),
                MusicItem::Artist(a) => artists.push(a.clone()),
                _ => {}
            }
        }
    }

    store::annotate(conn, user_id, &mut tracks)?;
    for (trk, orig_no) in tracks.iter_mut().zip(orig_track_nos) {
        if trk.track_no.is_none() {
            trk.track_no = orig_no;
        }
    }
    annotate_album_summaries(conn, user_id, &mut albums)?;
    annotate_artist_summaries(conn, user_id, &mut artists)?;

    let mut ti = 0usize;
    let mut ai = 0usize;
    let mut ri = 0usize;
    for shelf in shelves.iter_mut() {
        for item in &mut shelf.items {
            match item {
                MusicItem::Track(t) | MusicItem::Video(t) => {
                    *t = tracks[ti].clone();
                    ti += 1;
                }
                MusicItem::Album(a) => {
                    *a = albums[ai].clone();
                    ai += 1;
                }
                MusicItem::Artist(a) => {
                    *a = artists[ri].clone();
                    ri += 1;
                }
                _ => {}
            }
        }
        if !allow_explicit {
            shelf.items.retain(|item| match item {
                MusicItem::Track(t) | MusicItem::Video(t) => !t.explicit,
                MusicItem::Album(a) => !a.explicit,
                _ => true,
            });
        }
    }
    shelves.retain(|s| !s.items.is_empty());
    Ok(())
}

fn filter_explicit_tracks(tracks: &mut Vec<MusicTrack>, allow_explicit: bool) {
    if !allow_explicit {
        tracks.retain(|t| !t.explicit);
    }
}

fn filter_explicit_shelves_only(shelves: &mut Vec<MusicShelf>, allow_explicit: bool) {
    if !allow_explicit {
        for shelf in shelves.iter_mut() {
            shelf.items.retain(|item| match item {
                MusicItem::Track(t) | MusicItem::Video(t) => !t.explicit,
                MusicItem::Album(a) => !a.explicit,
                _ => true,
            });
        }
        shelves.retain(|s| !s.items.is_empty());
    }
}

// =============================================================================================
// Cached upstream fetchers (returning parsed Raw* structs + stale flag)
// =============================================================================================

/// Every song and video on `shelves`.
fn shelf_songs(shelves: &[RawShelf]) -> impl Iterator<Item = &RawTrack> {
    shelves
        .iter()
        .flat_map(|shelf| &shelf.items)
        .filter_map(|item| match item {
            RawItem::Track(song) | RawItem::Video(song) => Some(song),
            _ => None,
        })
}

/// Records non-album tracks (playlists, charts, shelves, search, radio) in the seen-song cache
/// without their row/chart index in `track_no`, so playlist/chart positions are never stored as
/// album track numbers.
fn note_seen_non_album_songs<'a>(cache: &TubeCache, songs: impl IntoIterator<Item = &'a RawTrack>) {
    let cleaned: Vec<RawTrack> = songs
        .into_iter()
        .map(|s| {
            let mut c = s.clone();
            c.track_no = None;
            c
        })
        .collect();
    cache.note_seen_songs(&cleaned);
}

#[allow(clippy::too_many_arguments)]
async fn fetch_browse_raw(
    cache: &TubeCache,
    upstream: &dyn CatalogUpstream,
    browse_id: Option<&str>,
    params: Option<&str>,
    continuation: Option<&str>,
    kind: &str,
    ttl_secs: i64,
    lane: Lane,
) -> ApiResult<CachedFetch<RawBrowsePage>> {
    let key = if let Some(c) = continuation {
        format!("v1:browse:c:{}", compact_key_part(c))
    } else {
        let bid = browse_id.unwrap_or_default();
        match params {
            Some(p) => format!(
                "v1:browse:{}:p:{}",
                compact_key_part(bid),
                compact_key_part(p)
            ),
            None => format!("v1:browse:{}", compact_key_part(bid)),
        }
    };
    let page = cached_fetch(cache, &key, kind, ttl_secs, || async {
        let json = upstream
            .browse(browse_id, params, continuation, MusicClient::WebRemix, lane)
            .await?;
        let parsed = parse_browse_page(&json);
        if parsed.shelves.is_empty() && parsed.chips.is_empty() {
            return Err(YouTubeError::Parse(
                "Upstream browse response contained no shelves".into(),
            ));
        }
        Ok(parsed)
    })
    .await?;
    note_seen_non_album_songs(cache, shelf_songs(&page.value.shelves));
    Ok(page)
}

async fn fetch_moods_raw(
    cache: &TubeCache,
    upstream: &dyn CatalogUpstream,
    lane: Lane,
) -> ApiResult<CachedFetch<RawMoodsPage>> {
    cached_fetch(cache, "v1:moods", "moods", TTL_ARTIST_MOOD_SECS, || async {
        let json = upstream
            .browse(
                Some("FEmusic_moods_and_genres"),
                None,
                None,
                MusicClient::WebRemix,
                lane,
            )
            .await?;
        let parsed = parse_moods(&json);
        if parsed.shelves.is_empty() {
            return Err(YouTubeError::Parse(
                "Upstream moods response contained no categories".into(),
            ));
        }
        Ok(parsed)
    })
    .await
}

async fn fetch_charts_raw(
    cache: &TubeCache,
    upstream: &dyn CatalogUpstream,
    country: Option<&str>,
    lane: Lane,
) -> ApiResult<CachedFetch<RawChartsPage>> {
    let requested = country
        .map(|c| c.trim().to_ascii_uppercase())
        .filter(|c| c.len() == 2 && c.bytes().all(|b| b.is_ascii_uppercase()));

    if let Some(code) = requested {
        let key = format!("v1:charts:{code}");
        let res = cached_fetch(cache, &key, "charts", TTL_CHARTS_NEW_SECS, || async {
            let vals = vec![code.clone()];
            let json = upstream
                .browse_form("FEmusic_charts", None, &vals, MusicClient::WebRemix, lane)
                .await?;
            let parsed = parse_charts(&json);
            if parsed.shelves.is_empty() {
                return Err(YouTubeError::Parse(
                    "Upstream charts country response contained no shelves".into(),
                ));
            }
            Ok(parsed)
        })
        .await;
        if res.is_ok() {
            return res;
        }
        // Refused country falls back to the default chart, reporting the country YouTube actually returned.
    }

    cached_fetch(
        cache,
        "v1:charts:default",
        "charts",
        TTL_CHARTS_NEW_SECS,
        || async {
            let json = upstream
                .browse(
                    Some("FEmusic_charts"),
                    None,
                    None,
                    MusicClient::WebRemix,
                    lane,
                )
                .await?;
            let parsed = parse_charts(&json);
            if parsed.shelves.is_empty() && parsed.countries.is_empty() {
                return Err(YouTubeError::Parse(
                    "Upstream charts response contained no shelves".into(),
                ));
            }
            Ok(parsed)
        },
    )
    .await
}

async fn fetch_artist_raw(
    cache: &TubeCache,
    upstream: &dyn CatalogUpstream,
    artist_id: &str,
    lane: Lane,
) -> ApiResult<CachedFetch<RawArtistPage>> {
    if !is_valid_music_entity_id(artist_id) {
        return Err(ApiError::BadRequest("Invalid artist ID".into()));
    }
    let key = format!("v1:artist:{}", compact_key_part(artist_id));
    let page = cached_fetch(cache, &key, "artist", TTL_ARTIST_MOOD_SECS, || async {
        let json = upstream
            .browse(Some(artist_id), None, None, MusicClient::WebRemix, lane)
            .await?;
        let parsed = parse_artist(artist_id, &json);
        if parsed.name.is_empty() && parsed.shelves.is_empty() {
            return Err(YouTubeError::NotFound(format!(
                "Artist {artist_id} not found"
            )));
        }
        Ok(parsed)
    })
    .await?;
    note_seen_non_album_songs(cache, shelf_songs(&page.value.shelves));
    Ok(page)
}

async fn fetch_album_raw(
    cache: &TubeCache,
    upstream: &dyn CatalogUpstream,
    album_id: &str,
    lane: Lane,
) -> ApiResult<CachedFetch<RawAlbumPage>> {
    if !is_valid_music_entity_id(album_id) {
        return Err(ApiError::BadRequest("Invalid album ID".into()));
    }
    let key = format!("v1:album:{}", compact_key_part(album_id));
    let page = cached_fetch(cache, &key, "album", TTL_ALBUM_SECS, || async {
        let json = upstream
            .browse(Some(album_id), None, None, MusicClient::WebRemix, lane)
            .await?;
        let parsed = parse_album(album_id, &json);
        if parsed.title.is_empty() && parsed.tracks.is_empty() {
            return Err(YouTubeError::NotFound(format!(
                "Album {album_id} not found"
            )));
        }
        Ok(parsed)
    })
    .await?;
    // The songs of an album page leave out what the album's own header says.
    let album = &page.value;
    let songs: Vec<RawTrack> = album
        .tracks
        .iter()
        .map(|song| {
            let mut song = song.clone();
            song.album.get_or_insert_with(|| RawAlbumRef {
                id: Some(album.id.clone()),
                name: album.title.clone(),
            });
            if song.artists.is_empty() {
                song.artists = album.artists.clone();
            }
            if song.thumbnails.is_empty() {
                song.thumbnails = album.thumbnails.clone();
            }
            song.year = song.year.or(album.year);
            song
        })
        .collect();
    cache.note_seen_songs(&songs);
    Ok(page)
}

async fn fetch_playlist_raw(
    cache: &TubeCache,
    upstream: &dyn CatalogUpstream,
    playlist_id: &str,
    cursor: Option<&str>,
    ttl_secs: i64,
    lane: Lane,
) -> ApiResult<CachedFetch<RawPlaylistPage>> {
    let clean_id = normalize_playlist_id(playlist_id);
    if !is_valid_music_entity_id(&clean_id) {
        return Err(ApiError::BadRequest("Invalid playlist ID".into()));
    }
    let browse_id = format!("VL{clean_id}");
    let key = match cursor {
        Some(c) => format!(
            "v1:playlist:{}:c:{}",
            compact_key_part(&clean_id),
            compact_key_part(c)
        ),
        None => format!("v1:playlist:{}", compact_key_part(&clean_id)),
    };
    let page = cached_fetch(cache, &key, "playlist", ttl_secs, || async {
        let json = if let Some(c) = cursor {
            upstream
                .browse(None, None, Some(c), MusicClient::WebRemix, lane)
                .await?
        } else {
            upstream
                .browse(Some(&browse_id), None, None, MusicClient::WebRemix, lane)
                .await?
        };
        let parsed = parse_playlist(&clean_id, &json);
        // An empty follow-up page is the end of the list, not a missing playlist.
        if cursor.is_none() && parsed.title.is_empty() && parsed.tracks.is_empty() {
            return Err(YouTubeError::NotFound(format!(
                "Playlist {clean_id} not found"
            )));
        }
        Ok(parsed)
    })
    .await?;
    note_seen_non_album_songs(cache, &page.value.tracks);
    Ok(page)
}

async fn fetch_search_raw(
    cache: &TubeCache,
    upstream: &dyn CatalogUpstream,
    query: Option<&str>,
    filter_type: Option<&str>,
    cursor: Option<&str>,
    lane: Lane,
) -> ApiResult<CachedFetch<RawSearchPage>> {
    let norm_filter = filter_type
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let params = search_filter_params(norm_filter.as_deref());
    let (key, clean_q) = if let Some(c) = cursor.map(str::trim).filter(|s| !s.is_empty()) {
        (
            format!(
                "v1:search:{}:c:{}",
                norm_filter.as_deref().unwrap_or("all"),
                compact_key_part(c)
            ),
            None,
        )
    } else {
        let q = query
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ApiError::BadRequest("Missing search query".into()))?;
        (
            format!(
                "v1:search:{}:{}",
                norm_filter.as_deref().unwrap_or("all"),
                compact_key_part(&q.to_ascii_lowercase())
            ),
            Some(q.to_string()),
        )
    };

    let page = cached_fetch(cache, &key, "search", TTL_SEARCH_SECS, || async {
        let json = if let Some(c) = cursor.map(str::trim).filter(|s| !s.is_empty()) {
            upstream.search(None, None, Some(c), lane).await?
        } else {
            upstream
                .search(clean_q.as_deref(), params, None, lane)
                .await?
        };
        Ok(parse_search(&json, norm_filter.as_deref()))
    })
    .await?;
    note_seen_non_album_songs(cache, page.value.songs.iter().chain(&page.value.videos));
    if let Some(RawItem::Track(song) | RawItem::Video(song)) = &page.value.top {
        note_seen_non_album_songs(cache, [song]);
    }
    Ok(page)
}

async fn fetch_suggestions_raw(
    cache: &TubeCache,
    upstream: &dyn CatalogUpstream,
    query: &str,
    lane: Lane,
) -> ApiResult<CachedFetch<RawSuggestionsPage>> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(CachedFetch {
            value: RawSuggestionsPage::default(),
            stale: false,
        });
    }
    let key = format!("v1:sugg:{}", compact_key_part(&q.to_ascii_lowercase()));
    cached_fetch(cache, &key, "suggestions", TTL_SEARCH_SECS, || async {
        let json = upstream.suggestions(q, lane).await?;
        Ok(parse_suggestions(&json))
    })
    .await
}

async fn fetch_next_single_raw(
    cache: &TubeCache,
    upstream: &dyn CatalogUpstream,
    video_id: &str,
    lane: Lane,
) -> ApiResult<CachedFetch<RawNextPage>> {
    let key = format!("v1:next:v:{video_id}");
    cached_fetch(cache, &key, "next", TTL_RADIO_SECS, || async {
        let json = upstream
            .next(
                Some(video_id),
                None,
                None,
                None,
                MusicClient::WebRemix,
                lane,
            )
            .await?;
        let parsed = parse_next(&json);
        if parsed.tracks.is_empty()
            && parsed.lyrics_browse_id.is_none()
            && parsed.related_browse_id.is_none()
        {
            return Err(YouTubeError::Parse(
                "Upstream next response contained no queue or tabs".into(),
            ));
        }
        Ok(parsed)
    })
    .await
}

async fn fetch_next_radio_raw(
    cache: &TubeCache,
    upstream: &dyn CatalogUpstream,
    video_id: Option<&str>,
    cursor: Option<&str>,
    lane: Lane,
) -> ApiResult<CachedFetch<RawNextPage>> {
    let key = if let Some(c) = cursor {
        format!("v1:next:rc:{}", compact_key_part(c))
    } else {
        let vid = video_id.ok_or_else(|| ApiError::BadRequest("Missing radio seed".into()))?;
        format!("v1:next:radio:{vid}")
    };
    let page = cached_fetch(cache, &key, "radio", TTL_RADIO_SECS, || async {
        let json = if let Some(c) = cursor {
            upstream
                .next(None, None, None, Some(c), MusicClient::WebRemix, lane)
                .await?
        } else {
            let vid = video_id.unwrap_or_default();
            let pl_id = format!("RDAMVM{vid}");
            upstream
                .next(
                    Some(vid),
                    Some(&pl_id),
                    Some("wAEB"),
                    None,
                    MusicClient::WebRemix,
                    lane,
                )
                .await?
        };
        let parsed = parse_next(&json);
        if parsed.tracks.is_empty() {
            return Err(YouTubeError::Parse(
                "Upstream radio response contained no tracks".into(),
            ));
        }
        Ok(parsed)
    })
    .await?;
    note_seen_non_album_songs(cache, &page.value.tracks);
    Ok(page)
}

async fn fetch_lyrics_raw(
    cache: &TubeCache,
    upstream: &dyn CatalogUpstream,
    lyrics_browse_id: &str,
    lane: Lane,
) -> ApiResult<CachedFetch<RawLyricsPage>> {
    let key = format!("v1:lyrics:{}", compact_key_part(lyrics_browse_id));
    cached_fetch_with_ttl(cache, &key, "lyrics", || async {
        // 1. Prefer line-synced lyrics via ANDROID_MUSIC.
        let plain_ttl = match upstream
            .browse(
                Some(lyrics_browse_id),
                None,
                None,
                MusicClient::AndroidMusic,
                lane,
            )
            .await
        {
            Ok(timed_json) => {
                let timed = parse_lyrics_timed(&timed_json);
                if !timed.lines.is_empty() {
                    return Ok((timed, TTL_LYRICS_CREDITS_SECS));
                }
                TTL_LYRICS_CREDITS_SECS
            }
            Err(YouTubeError::NotFound(_)) => TTL_LYRICS_CREDITS_SECS,
            Err(_) => TTL_LYRICS_UNSURE_SECS,
        };
        // 2. Fallback to plain lyrics via WEB_REMIX.
        let web_json = upstream
            .browse(
                Some(lyrics_browse_id),
                None,
                None,
                MusicClient::WebRemix,
                lane,
            )
            .await?;
        let plain = parse_lyrics_web(&web_json);
        if plain.lines.is_empty() {
            return Err(YouTubeError::NotFound("Lyrics not available".into()));
        }
        Ok((plain, plain_ttl))
    })
    .await
}

async fn fetch_credits_raw(
    cache: &TubeCache,
    upstream: &dyn CatalogUpstream,
    video_id: &str,
    lane: Lane,
) -> ApiResult<CachedFetch<RawCreditsPage>> {
    let browse_id = format!("MPTC{video_id}");
    let key = format!("v1:credits:{video_id}");
    cached_fetch(cache, &key, "credits", TTL_LYRICS_CREDITS_SECS, || async {
        let json = upstream
            .browse(Some(&browse_id), None, None, MusicClient::WebRemix, lane)
            .await?;
        let parsed = parse_credits(&json);
        if parsed.sections.is_empty() && parsed.label.is_none() && parsed.track_meta.is_none() {
            return Err(YouTubeError::NotFound("Credits not available".into()));
        }
        Ok(parsed)
    })
    .await
}

// =============================================================================================
// Track ref -> video_id + DB source metadata resolution helper
// =============================================================================================

#[derive(Clone, Debug, Default)]
struct StoredTrackLookup {
    track_id: Option<String>,
    atv_video_id: Option<String>,
    atv_duration_ms: Option<u64>,
    fallback_video_id: Option<String>,
    fallback_kind: Option<TrackSourceKind>,
    fallback_duration_ms: Option<u64>,
    title: Option<String>,
    primary_artist: Option<String>,
    album_id: Option<String>,
    audio_playlist_id: Option<String>,
    track_no: Option<u16>,
    duration_ms: Option<u64>,
}

fn load_stored_track_lookup(conn: &Connection, track_ref: &str) -> ApiResult<StoredTrackLookup> {
    let mut out = StoredTrackLookup::default();

    let canonical_id: Option<String> = if let Some(vid) = track_ref.strip_prefix("yt:") {
        out.fallback_video_id = Some(vid.to_string());
        conn.query_row(
            "SELECT track_id FROM music_track_sources WHERE video_id = ?1",
            params![vid],
            |r| r.get(0),
        )
        .optional()?
    } else {
        conn.query_row(
            "SELECT id FROM music_tracks WHERE id = ?1",
            params![track_ref],
            |r| r.get(0),
        )
        .optional()?
    };

    let Some(tid) = canonical_id else {
        return Ok(out);
    };
    out.track_id = Some(tid.clone());

    if let Some((title, album_id, track_no, duration_ms, audio_pl)) = conn
        .query_row(
            "SELECT t.title, t.album_id, t.track_no, t.duration_ms, a.audio_playlist_id
             FROM music_tracks t
             LEFT JOIN music_albums a ON a.id = t.album_id
             WHERE t.id = ?1",
            params![&tid],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<i64>>(2)?
                        .and_then(|v| u16::try_from(v).ok()),
                    r.get::<_, Option<i64>>(3)?.map(|v| v.max(0) as u64),
                    r.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()?
    {
        out.title = Some(title);
        out.album_id = album_id;
        out.track_no = track_no;
        out.duration_ms = duration_ms;
        out.audio_playlist_id = audio_pl;
    }

    out.primary_artist = conn
        .query_row(
            "SELECT name FROM music_track_artists WHERE track_id = ?1 ORDER BY position ASC LIMIT 1",
            params![&tid],
            |r| r.get::<_, String>(0),
        )
        .optional()?;

    let mut stmt = conn.prepare(
        "SELECT video_id, kind, duration_ms FROM music_track_sources
         WHERE track_id = ?1
         ORDER BY CASE WHEN kind = 'atv' THEN 0 ELSE 1 END ASC, is_primary DESC, checked_at DESC",
    )?;
    for row in stmt.query_map(params![&tid], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<i64>>(2)?.map(|v| v.max(0) as u64),
        ))
    })? {
        let (vid, kind_s, dur) = row?;
        let kind = TrackSourceKind::parse(&kind_s);
        if kind == TrackSourceKind::Atv && out.atv_video_id.is_none() {
            out.atv_video_id = Some(vid.clone());
            out.atv_duration_ms = dur;
        }
        if out.fallback_video_id.is_none() || out.fallback_kind.is_none() {
            out.fallback_video_id = Some(vid);
            out.fallback_kind = Some(kind);
            out.fallback_duration_ms = dur;
        }
    }

    Ok(out)
}

async fn resolve_track_ref_video_id(db: &Db, track_ref: &str) -> ApiResult<String> {
    if !is_valid_music_track_ref(track_ref) {
        return Err(ApiError::BadRequest("Invalid track reference".into()));
    }
    let db_c = db.clone();
    let tref = track_ref.to_string();
    let lookup = blocking(move || {
        let conn = db_c.conn()?;
        load_stored_track_lookup(&conn, &tref)
    })
    .await?;
    lookup
        .atv_video_id
        .or(lookup.fallback_video_id)
        .ok_or_else(|| ApiError::NotFound("Song not found".into()))
}

// =============================================================================================
// Apple Music-style page composers (Home, New, Radio)
// =============================================================================================

fn push_unique_shelf(shelves: &mut Vec<MusicShelf>, shelf: MusicShelf) {
    if !shelf.items.is_empty() {
        shelves.push(shelf);
    }
}

fn extract_albums_from_page(page: &RawBrowsePage) -> Vec<RawAlbumSummary> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for s in &page.shelves {
        for item in &s.items {
            if let RawItem::Album(a) = item {
                if seen.insert(a.id.clone()) {
                    out.push(a.clone());
                }
            }
        }
    }
    out
}

fn extract_tracks_from_page(page: &RawBrowsePage) -> Vec<RawTrack> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for s in &page.shelves {
        for item in &s.items {
            if let RawItem::Track(t) = item {
                if seen.insert(t.video_id.clone()) {
                    out.push(t.clone());
                }
            }
        }
    }
    out
}

fn extract_videos_from_page(page: &RawBrowsePage) -> Vec<RawTrack> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for s in &page.shelves {
        for item in &s.items {
            if let RawItem::Video(v) = item {
                if seen.insert(v.video_id.clone()) {
                    out.push(v.clone());
                }
            }
        }
    }
    out
}

async fn compose_home_page(
    db: &Db,
    cache: &TubeCache,
    crypto: &Crypto,
    upstream: &dyn CatalogUpstream,
    user_id: &str,
    lane: Lane,
) -> ApiResult<CatalogJson<MusicShelfPage>> {
    let (new_res, explore_res, charts_res, moods_res, home_res) = tokio::join!(
        fetch_browse_raw(
            cache,
            upstream,
            Some("FEmusic_new_releases"),
            None,
            None,
            "new_releases",
            TTL_CHARTS_NEW_SECS,
            lane,
        ),
        fetch_browse_raw(
            cache,
            upstream,
            Some("FEmusic_explore"),
            None,
            None,
            "explore",
            TTL_CHARTS_NEW_SECS,
            lane,
        ),
        fetch_charts_raw(cache, upstream, None, lane),
        fetch_moods_raw(cache, upstream, lane),
        fetch_browse_raw(
            cache,
            upstream,
            Some("FEmusic_home"),
            None,
            None,
            "home",
            TTL_CHARTS_NEW_SECS,
            lane,
        ),
    );

    if new_res.is_err()
        && explore_res.is_err()
        && charts_res.is_err()
        && moods_res.is_err()
        && home_res.is_err()
    {
        return Err(home_res
            .err()
            .or_else(|| explore_res.err())
            .or_else(|| new_res.err())
            .unwrap_or_else(|| ApiError::BadGateway("Music catalog unavailable".into())));
    }

    let mut any_stale = false;
    let new_page = new_res.ok().map(|c| {
        any_stale |= c.stale;
        c.value
    });
    let explore_page = explore_res.ok().map(|c| {
        any_stale |= c.stale;
        c.value
    });
    let charts_page = charts_res.ok().map(|c| {
        any_stale |= c.stale;
        c.value
    });
    let moods_page = moods_res.ok().map(|c| {
        any_stale |= c.stale;
        c.value
    });
    let home_page = home_res.ok().map(|c| {
        any_stale |= c.stale;
        c.value
    });

    let mut shelves: Vec<MusicShelf> = Vec::new();

    // 1. Hero: Featured new albums (top 6)
    let mut new_albums = new_page
        .as_ref()
        .map(extract_albums_from_page)
        .unwrap_or_default();
    if new_albums.is_empty() {
        if let Some(ref exp) = explore_page {
            new_albums = extract_albums_from_page(exp);
        }
    }
    if !new_albums.is_empty() {
        let hero_items: Vec<MusicItem> = new_albums
            .iter()
            .take(6)
            .map(|a| MusicItem::Album(map_album_summary(crypto, a)))
            .collect();
        push_unique_shelf(
            &mut shelves,
            MusicShelf {
                id: "home_hero".to_string(),
                title: "Featured Releases".to_string(),
                subtitle: Some("New albums and singles to explore".to_string()),
                style: MusicShelfStyle::Hero,
                items: hero_items,
                see_all: None,
            },
        );
    }

    // 2. Trending Now songs (SongRows)
    if let Some(ref exp) = explore_page {
        let trending = extract_tracks_from_page(exp);
        if !trending.is_empty() {
            push_unique_shelf(
                &mut shelves,
                MusicShelf {
                    id: "home_trending".to_string(),
                    title: "Trending Songs".to_string(),
                    subtitle: Some("Popular right now".to_string()),
                    style: MusicShelfStyle::SongRows,
                    items: trending
                        .iter()
                        .take(12)
                        .map(|t| MusicItem::Track(map_track(crypto, t)))
                        .collect(),
                    see_all: None,
                },
            );
        }
    }

    // 3. New Releases cards (with see_all -> FEmusic_new_releases_albums)
    if new_albums.len() > 4 {
        let cards: Vec<MusicItem> = new_albums
            .iter()
            .skip(4)
            .take(16)
            .map(|a| MusicItem::Album(map_album_summary(crypto, a)))
            .collect();
        push_unique_shelf(
            &mut shelves,
            MusicShelf {
                id: "home_new_releases".to_string(),
                title: "New Releases".to_string(),
                subtitle: Some("Fresh albums, EPs and singles".to_string()),
                style: MusicShelfStyle::Cards,
                items: cards,
                see_all: Some(seal_section_token(
                    crypto,
                    "FEmusic_new_releases_albums",
                    None,
                )),
            },
        );
    }

    // 4. Top Artists (Circles from Charts + new-release artists)
    let mut artist_items: Vec<MusicItem> = Vec::new();
    let mut seen_artists: HashSet<String> = HashSet::new();
    if let Some(ref ch) = charts_page {
        for s in &ch.shelves {
            for item in &s.items {
                if let RawItem::Artist(a) = item {
                    if seen_artists.insert(a.id.clone()) && artist_items.len() < 16 {
                        artist_items.push(MusicItem::Artist(map_artist_summary(crypto, a)));
                    }
                }
            }
        }
    }
    push_unique_shelf(
        &mut shelves,
        MusicShelf {
            id: "home_artists".to_string(),
            title: "Artists on the Rise".to_string(),
            subtitle: None,
            style: MusicShelfStyle::Circles,
            items: artist_items,
            see_all: None,
        },
    );

    // 5. Top Albums from Charts
    if let Some(ref ch) = charts_page {
        if let Some(top_alb) = ch
            .shelves
            .iter()
            .find(|s| s.title.to_ascii_lowercase().contains("top albums"))
        {
            push_unique_shelf(
                &mut shelves,
                MusicShelf {
                    id: "home_top_albums".to_string(),
                    title: "Top Albums".to_string(),
                    subtitle: Some("Charting albums".to_string()),
                    style: MusicShelfStyle::Cards,
                    items: top_alb
                        .items
                        .iter()
                        .take(16)
                        .map(|i| map_item(crypto, i))
                        .collect(),
                    see_all: None,
                },
            );
        }
    }

    // 6. Moods & Genres chips
    let mut mood_chips: Vec<MusicItem> = Vec::new();
    if let Some(ref mp) = moods_page {
        for s in &mp.shelves {
            for item in &s.items {
                if let RawItem::Mood(m) = item {
                    if mood_chips.len() < 18 {
                        mood_chips.push(MusicItem::Mood(map_mood(crypto, m)));
                    }
                }
            }
        }
    }
    push_unique_shelf(
        &mut shelves,
        MusicShelf {
            id: "home_moods".to_string(),
            title: "Moods & Genres".to_string(),
            subtitle: None,
            style: MusicShelfStyle::Chips,
            items: mood_chips,
            see_all: None,
        },
    );

    // 7. Editorial & genre playlists from FEmusic_home and Charts Genres
    if let Some(ref hp) = home_page {
        for (i, s) in hp.shelves.iter().enumerate() {
            push_unique_shelf(&mut shelves, map_shelf(crypto, "home_curated", i, s));
        }
    }
    if let Some(ref ch) = charts_page {
        if let Some(genres) = ch
            .shelves
            .iter()
            .find(|s| s.title.to_ascii_lowercase().contains("genre"))
        {
            push_unique_shelf(
                &mut shelves,
                MusicShelf {
                    id: "home_genre_playlists".to_string(),
                    title: "Genre Charts & Playlists".to_string(),
                    subtitle: None,
                    style: MusicShelfStyle::Cards,
                    items: genres.items.iter().map(|i| map_item(crypto, i)).collect(),
                    see_all: None,
                },
            );
        }
    }

    let db_c = db.clone();
    let uid = user_id.to_string();
    let annotated = blocking(move || {
        let conn = db_c.conn()?;
        annotate_and_filter_shelves(&conn, &uid, &mut shelves)?;
        Ok(shelves)
    })
    .await?;

    Ok(CatalogJson::with_stale(
        MusicShelfPage {
            title: Some("Home".to_string()),
            shelves: annotated,
            next_cursor: None,
        },
        any_stale,
    ))
}

async fn compose_new_page(
    db: &Db,
    cache: &TubeCache,
    crypto: &Crypto,
    upstream: &dyn CatalogUpstream,
    user_id: &str,
    lane: Lane,
) -> ApiResult<CatalogJson<MusicShelfPage>> {
    let (nr_res, nra_res, exp_res, ch_res, moods_res) = tokio::join!(
        fetch_browse_raw(
            cache,
            upstream,
            Some("FEmusic_new_releases"),
            None,
            None,
            "new_releases",
            TTL_CHARTS_NEW_SECS,
            lane,
        ),
        fetch_browse_raw(
            cache,
            upstream,
            Some("FEmusic_new_releases_albums"),
            None,
            None,
            "new_releases_albums",
            TTL_CHARTS_NEW_SECS,
            lane,
        ),
        fetch_browse_raw(
            cache,
            upstream,
            Some("FEmusic_explore"),
            None,
            None,
            "explore",
            TTL_CHARTS_NEW_SECS,
            lane,
        ),
        fetch_charts_raw(cache, upstream, None, lane),
        fetch_moods_raw(cache, upstream, lane),
    );

    if nr_res.is_err() && nra_res.is_err() && exp_res.is_err() && ch_res.is_err() {
        return Err(nr_res
            .err()
            .or_else(|| nra_res.err())
            .unwrap_or_else(|| ApiError::BadGateway("New releases unavailable".into())));
    }

    let mut any_stale = false;
    let nr_page = nr_res.ok().map(|c| {
        any_stale |= c.stale;
        c.value
    });
    let nra_page = nra_res.ok().map(|c| {
        any_stale |= c.stale;
        c.value
    });
    let exp_page = exp_res.ok().map(|c| {
        any_stale |= c.stale;
        c.value
    });
    let ch_page = ch_res.ok().map(|c| {
        any_stale |= c.stale;
        c.value
    });
    let moods_page = moods_res.ok().map(|c| {
        any_stale |= c.stale;
        c.value
    });

    let mut shelves = Vec::new();
    let mut all_albums = nra_page
        .as_ref()
        .map(extract_albums_from_page)
        .unwrap_or_default();
    if all_albums.is_empty() {
        if let Some(ref nr) = nr_page {
            all_albums = extract_albums_from_page(nr);
        }
    }

    // 1. Hero: Out This Week
    if !all_albums.is_empty() {
        push_unique_shelf(
            &mut shelves,
            MusicShelf {
                id: "new_hero".to_string(),
                title: "Out This Week".to_string(),
                subtitle: Some("Latest albums, singles and EPs".to_string()),
                style: MusicShelfStyle::Hero,
                items: all_albums
                    .iter()
                    .take(6)
                    .map(|a| MusicItem::Album(map_album_summary(crypto, a)))
                    .collect(),
                see_all: None,
            },
        );
    }

    // 2. Trending Tracks
    if let Some(ref exp) = exp_page {
        let tracks = extract_tracks_from_page(exp);
        if !tracks.is_empty() {
            push_unique_shelf(
                &mut shelves,
                MusicShelf {
                    id: "new_tracks".to_string(),
                    title: "Latest Songs".to_string(),
                    subtitle: None,
                    style: MusicShelfStyle::SongRows,
                    items: tracks
                        .iter()
                        .take(12)
                        .map(|t| MusicItem::Track(map_track(crypto, t)))
                        .collect(),
                    see_all: None,
                },
            );
        }
    }

    // 3. SquareGrid: Recent Albums & Singles
    if !all_albums.is_empty() {
        push_unique_shelf(
            &mut shelves,
            MusicShelf {
                id: "new_all_albums".to_string(),
                title: "New Albums & Singles".to_string(),
                subtitle: None,
                style: MusicShelfStyle::SquareGrid,
                items: all_albums
                    .iter()
                    .take(36)
                    .map(|a| MusicItem::Album(map_album_summary(crypto, a)))
                    .collect(),
                see_all: None,
            },
        );
    }

    // 4. Top Charting Albums
    if let Some(ref ch) = ch_page {
        if let Some(top_alb) = ch
            .shelves
            .iter()
            .find(|s| s.title.to_ascii_lowercase().contains("top albums"))
        {
            push_unique_shelf(
                &mut shelves,
                MusicShelf {
                    id: "new_chart_albums".to_string(),
                    title: "Top Charting Albums".to_string(),
                    subtitle: None,
                    style: MusicShelfStyle::Cards,
                    items: top_alb
                        .items
                        .iter()
                        .take(16)
                        .map(|i| map_item(crypto, i))
                        .collect(),
                    see_all: None,
                },
            );
        }
    }

    // 6. New Music Videos
    let mut videos = nr_page
        .as_ref()
        .map(extract_videos_from_page)
        .unwrap_or_default();
    if videos.is_empty() {
        if let Some(ref exp) = exp_page {
            videos = extract_videos_from_page(exp);
        }
    }
    if !videos.is_empty() {
        push_unique_shelf(
            &mut shelves,
            MusicShelf {
                id: "new_videos".to_string(),
                title: "New Music Videos".to_string(),
                subtitle: None,
                style: MusicShelfStyle::Cards,
                items: videos
                    .iter()
                    .take(12)
                    .map(|v| {
                        let mut trk = map_track(crypto, v);
                        trk.is_video = true;
                        MusicItem::Video(trk)
                    })
                    .collect(),
                see_all: None,
            },
        );
    }

    // 7. Genres & Moods
    if let Some(ref mp) = moods_page {
        let items: Vec<MusicItem> = mp
            .shelves
            .iter()
            .flat_map(|s| s.items.iter())
            .filter_map(|i| match i {
                RawItem::Mood(m) => Some(MusicItem::Mood(map_mood(crypto, m))),
                _ => None,
            })
            .take(18)
            .collect();
        push_unique_shelf(
            &mut shelves,
            MusicShelf {
                id: "new_genres".to_string(),
                title: "Browse by Genre".to_string(),
                subtitle: None,
                style: MusicShelfStyle::Chips,
                items,
                see_all: None,
            },
        );
    }

    let db_c = db.clone();
    let uid = user_id.to_string();
    let annotated = blocking(move || {
        let conn = db_c.conn()?;
        annotate_and_filter_shelves(&conn, &uid, &mut shelves)?;
        Ok(shelves)
    })
    .await?;

    Ok(CatalogJson::with_stale(
        MusicShelfPage {
            title: Some("New".to_string()),
            shelves: annotated,
            next_cursor: None,
        },
        any_stale,
    ))
}

fn load_user_stations(conn: &Connection, user_id: &str) -> ApiResult<Vec<MusicStation>> {
    let mut stmt = conn.prepare(
        "SELECT id, seed_kind, seed_id, title, created_at
         FROM music_stations
         WHERE user_id = ?1
         ORDER BY created_at DESC
         LIMIT 24",
    )?;
    let rows = stmt.query_map(params![user_id], |r| {
        Ok(MusicStation {
            id: r.get(0)?,
            seed_kind: r.get(1)?,
            seed_id: r.get(2)?,
            title: r.get(3)?,
            subtitle: Some("Personal station".to_string()),
            art: None,
            created_at: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

async fn compose_radio_hub_page(
    db: &Db,
    cache: &TubeCache,
    crypto: &Crypto,
    upstream: &dyn CatalogUpstream,
    user_id: &str,
    lane: Lane,
) -> ApiResult<CatalogJson<MusicShelfPage>> {
    let db_st = db.clone();
    let uid_st = user_id.to_string();
    let (stations_res, exp_res, ch_res, moods_res, home_res) = tokio::join!(
        blocking(move || {
            let conn = db_st.conn()?;
            load_user_stations(&conn, &uid_st)
        }),
        fetch_browse_raw(
            cache,
            upstream,
            Some("FEmusic_explore"),
            None,
            None,
            "explore",
            TTL_CHARTS_NEW_SECS,
            lane,
        ),
        fetch_charts_raw(cache, upstream, None, lane),
        fetch_moods_raw(cache, upstream, lane),
        fetch_browse_raw(
            cache,
            upstream,
            Some("FEmusic_home"),
            None,
            None,
            "home",
            TTL_CHARTS_NEW_SECS,
            lane,
        ),
    );

    let user_stations = stations_res.unwrap_or_default();
    if user_stations.is_empty()
        && exp_res.is_err()
        && ch_res.is_err()
        && moods_res.is_err()
        && home_res.is_err()
    {
        return Err(exp_res
            .err()
            .or_else(|| ch_res.err())
            .unwrap_or_else(|| ApiError::BadGateway("Music radio hub unavailable".into())));
    }

    let mut any_stale = false;
    let exp_page = exp_res.ok().map(|c| {
        any_stale |= c.stale;
        c.value
    });
    let ch_page = ch_res.ok().map(|c| {
        any_stale |= c.stale;
        c.value
    });
    let moods_page = moods_res.ok().map(|c| {
        any_stale |= c.stale;
        c.value
    });
    let home_page = home_res.ok().map(|c| {
        any_stale |= c.stale;
        c.value
    });

    let mut shelves = Vec::new();

    // 1. User's saved stations
    if !user_stations.is_empty() {
        push_unique_shelf(
            &mut shelves,
            MusicShelf {
                id: "radio_personal".to_string(),
                title: "Your Stations".to_string(),
                subtitle: Some("Endless mixes tuned to your artists and tracks".to_string()),
                style: MusicShelfStyle::Cards,
                items: user_stations.into_iter().map(MusicItem::Station).collect(),
                see_all: None,
            },
        );
    }

    // 2. Quick-start song stations (from Trending tracks)
    if let Some(ref exp) = exp_page {
        let tracks = extract_tracks_from_page(exp);
        if !tracks.is_empty() {
            push_unique_shelf(
                &mut shelves,
                MusicShelf {
                    id: "radio_seeds".to_string(),
                    title: "Start a Station From a Song".to_string(),
                    subtitle: Some("Pick any track to launch an endless mix".to_string()),
                    style: MusicShelfStyle::SongRows,
                    items: tracks
                        .iter()
                        .take(10)
                        .map(|t| MusicItem::Track(map_track(crypto, t)))
                        .collect(),
                    see_all: None,
                },
            );
        }
    }

    // 3. Artist Stations (from Charts Top Artists)
    if let Some(ref ch) = ch_page {
        let artists: Vec<MusicItem> = ch
            .shelves
            .iter()
            .flat_map(|s| s.items.iter())
            .filter_map(|i| match i {
                RawItem::Artist(a) => Some(MusicItem::Artist(map_artist_summary(crypto, a))),
                _ => None,
            })
            .take(14)
            .collect();
        push_unique_shelf(
            &mut shelves,
            MusicShelf {
                id: "radio_artists".to_string(),
                title: "Artist Stations".to_string(),
                subtitle: Some("Continuous mixes inspired by top artists".to_string()),
                style: MusicShelfStyle::Circles,
                items: artists,
                see_all: None,
            },
        );
    }

    // 4. Curated playlist stations from FEmusic_home
    if let Some(ref hp) = home_page {
        let playlists: Vec<MusicItem> = hp
            .shelves
            .iter()
            .flat_map(|s| s.items.iter())
            .filter_map(|i| match i {
                RawItem::Playlist(p) => Some(MusicItem::Playlist(map_playlist_summary(crypto, p))),
                _ => None,
            })
            .take(16)
            .collect();
        push_unique_shelf(
            &mut shelves,
            MusicShelf {
                id: "radio_curated".to_string(),
                title: "Featured Mixes & Playlists".to_string(),
                subtitle: None,
                style: MusicShelfStyle::Cards,
                items: playlists,
                see_all: None,
            },
        );
    }

    // 5. Mood & Genre Radio chips
    if let Some(ref mp) = moods_page {
        let moods: Vec<MusicItem> = mp
            .shelves
            .iter()
            .flat_map(|s| s.items.iter())
            .filter_map(|i| match i {
                RawItem::Mood(m) => Some(MusicItem::Mood(map_mood(crypto, m))),
                _ => None,
            })
            .take(20)
            .collect();
        push_unique_shelf(
            &mut shelves,
            MusicShelf {
                id: "radio_moods".to_string(),
                title: "Stations by Mood & Genre".to_string(),
                subtitle: None,
                style: MusicShelfStyle::Chips,
                items: moods,
                see_all: None,
            },
        );
    }

    let db_c = db.clone();
    let uid = user_id.to_string();
    let annotated = blocking(move || {
        let conn = db_c.conn()?;
        annotate_and_filter_shelves(&conn, &uid, &mut shelves)?;
        Ok(shelves)
    })
    .await?;

    Ok(CatalogJson::with_stale(
        MusicShelfPage {
            title: Some("Radio".to_string()),
            shelves: annotated,
            next_cursor: None,
        },
        any_stale,
    ))
}

// =============================================================================================
// Query structs & Axum router
// =============================================================================================

#[derive(Debug, Deserialize)]
struct ChartsQuery {
    country: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SearchQuery {
    q: Option<String>,
    #[serde(rename = "type")]
    filter_type: Option<String>,
    cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SuggestionsQuery {
    q: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SectionQuery {
    token: Option<String>,
    cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CursorQuery {
    cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ResolveQuery {
    url: Option<String>,
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/home", get(home_handler))
        .route("/new", get(new_handler))
        .route("/radio", get(radio_hub_handler))
        .route("/charts", get(charts_handler))
        .route("/moods", get(moods_handler))
        .route("/moods/{token}", get(mood_detail_handler))
        .route("/search", get(search_handler))
        .route("/suggestions", get(suggestions_handler))
        .route("/artists/{id}", get(artist_handler))
        .route("/artists/{id}/section", get(artist_section_handler))
        .route("/albums/{id}", get(album_handler))
        .route("/playlists/ytm/{id}", get(ytm_playlist_handler))
        .route("/tracks/{track_ref}", get(track_handler))
        .route("/tracks/{track_ref}/radio", get(track_radio_handler))
        .route("/tracks/{track_ref}/related", get(track_related_handler))
        .route("/tracks/{track_ref}/lyrics", get(track_lyrics_handler))
        .route("/tracks/{track_ref}/credits", get(track_credits_handler))
        .route("/resolve", get(resolve_handler))
}

// =============================================================================================
// HTTP Handlers
// =============================================================================================

async fn home_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
) -> ApiResult<CatalogJson<MusicShelfPage>> {
    if state.config.demo_mode {
        let (db, uid) = (state.db.clone(), auth.user_id.clone());
        let page = blocking(move || {
            let mut page = demo::home(&db, &uid)?;
            let conn = db.conn()?;
            filter_explicit_shelves_only(&mut page.shelves, load_allow_explicit(&conn, &uid));
            Ok(page)
        })
        .await?;
        return Ok(CatalogJson::fresh(page));
    }
    compose_home_page(
        &state.db,
        &state.tube.cache,
        &state.crypto,
        &state.tube.engine,
        &auth.user_id,
        Lane::Foreground,
    )
    .await
}

async fn new_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
) -> ApiResult<CatalogJson<MusicShelfPage>> {
    if state.config.demo_mode {
        let (db, uid) = (state.db.clone(), auth.user_id.clone());
        let page = blocking(move || {
            let mut page = demo::new_releases(&db, &uid)?;
            let conn = db.conn()?;
            filter_explicit_shelves_only(&mut page.shelves, load_allow_explicit(&conn, &uid));
            Ok(page)
        })
        .await?;
        return Ok(CatalogJson::fresh(page));
    }
    compose_new_page(
        &state.db,
        &state.tube.cache,
        &state.crypto,
        &state.tube.engine,
        &auth.user_id,
        Lane::Foreground,
    )
    .await
}

async fn radio_hub_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
) -> ApiResult<CatalogJson<MusicShelfPage>> {
    if state.config.demo_mode {
        let (db, uid) = (state.db.clone(), auth.user_id.clone());
        let page = blocking(move || {
            let mut page = demo::radio_hub(&db, &uid)?;
            let conn = db.conn()?;
            filter_explicit_shelves_only(&mut page.shelves, load_allow_explicit(&conn, &uid));
            Ok(page)
        })
        .await?;
        return Ok(CatalogJson::fresh(page));
    }
    compose_radio_hub_page(
        &state.db,
        &state.tube.cache,
        &state.crypto,
        &state.tube.engine,
        &auth.user_id,
        Lane::Foreground,
    )
    .await
}

const CHARTS_TRENDING_SUBTITLE: &str = "Today's daily ranking of trending songs on YouTube";
const CHARTS_TOP_100_SUBTITLE: &str = "This week's most-watched music videos on YouTube";

fn map_chart_song_items(crypto: &Crypto, raw_tracks: &[RawTrack]) -> Vec<MusicItem> {
    raw_tracks
        .iter()
        .enumerate()
        .map(|(idx, raw_t)| {
            let mut trk = map_track(crypto, raw_t);
            // Chart rank comes strictly from row order (1-based). Rows play as songs
            // through the normal playback resolve step — never resolved to ATV up front.
            trk.track_no = u16::try_from(idx + 1).ok();
            MusicItem::Track(trk)
        })
        .collect()
}

async fn charts_with(
    db: &Db,
    cache: &TubeCache,
    crypto: &Crypto,
    upstream: &dyn CatalogUpstream,
    user_id: &str,
    country: Option<&str>,
    lane: Lane,
) -> ApiResult<CatalogJson<MusicChartsPage>> {
    let cached = fetch_charts_raw(cache, upstream, country, lane).await?;
    let mut any_stale = cached.stale;
    let raw = cached.value;
    let selected = raw
        .selected_country
        .clone()
        .or_else(|| {
            raw.countries
                .iter()
                .find(|c| c.selected)
                .map(|c| c.code.clone())
        })
        .unwrap_or_else(|| "US".to_string());
    let countries: Vec<MusicChartCountry> = raw
        .countries
        .iter()
        .map(|c| MusicChartCountry {
            code: c.code.clone(),
            name: c.name.clone(),
        })
        .collect();

    // Locate Trending 20 (OLAK5uy_*) and Top 100 Music Videos by structure/title (never
    // hardcoded playlist IDs) and load at most two chart playlists in parallel, cached for
    // the same 6-hour TTL as the charts page. Either shelf degrades cleanly on error.
    let song_pls = find_chart_song_playlists(&raw);
    let (trending_res, top100_res) = tokio::join!(
        async {
            match song_pls.trending_20.as_ref() {
                Some(pl) => {
                    fetch_playlist_raw(cache, upstream, &pl.id, None, TTL_CHARTS_NEW_SECS, lane)
                        .await
                        .ok()
                }
                None => None,
            }
        },
        async {
            match song_pls.top_100_videos.as_ref() {
                Some(pl) => {
                    fetch_playlist_raw(cache, upstream, &pl.id, None, TTL_CHARTS_NEW_SECS, lane)
                        .await
                        .ok()
                }
                None => None,
            }
        },
    );

    let mut shelves: Vec<MusicShelf> = Vec::with_capacity(raw.shelves.len() + 2);
    if let Some(tr_cached) = trending_res {
        any_stale |= tr_cached.stale;
        let items = map_chart_song_items(crypto, &tr_cached.value.tracks);
        if !items.is_empty() {
            shelves.push(MusicShelf {
                id: "charts_trending".to_string(),
                title: "Trending 20".to_string(),
                subtitle: Some(CHARTS_TRENDING_SUBTITLE.to_string()),
                style: MusicShelfStyle::SongRows,
                items,
                see_all: None,
            });
        }
    }
    if let Some(t100_cached) = top100_res {
        any_stale |= t100_cached.stale;
        let items = map_chart_song_items(crypto, &t100_cached.value.tracks);
        if !items.is_empty() {
            shelves.push(MusicShelf {
                id: "charts_top_100".to_string(),
                title: "Top 100".to_string(),
                subtitle: Some(CHARTS_TOP_100_SUBTITLE.to_string()),
                style: MusicShelfStyle::SongRows,
                items,
                see_all: None,
            });
        }
    }
    for (i, s) in raw.shelves.iter().enumerate() {
        shelves.push(map_shelf(crypto, "charts", i, s));
    }

    let db_c = db.clone();
    let uid = user_id.to_string();
    let annotated = blocking(move || {
        let conn = db_c.conn()?;
        annotate_and_filter_shelves(&conn, &uid, &mut shelves)?;
        Ok(shelves)
    })
    .await?;

    Ok(CatalogJson::with_stale(
        MusicChartsPage {
            country: selected,
            countries,
            shelves: annotated,
        },
        any_stale,
    ))
}

async fn charts_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Query(q): Query<ChartsQuery>,
) -> ApiResult<CatalogJson<MusicChartsPage>> {
    if state.config.demo_mode {
        let (db, uid, country) = (state.db.clone(), auth.user_id.clone(), q.country);
        let page = blocking(move || {
            let mut page = demo::charts(&db, &uid, country.as_deref())?;
            let conn = db.conn()?;
            filter_explicit_shelves_only(&mut page.shelves, load_allow_explicit(&conn, &uid));
            Ok(page)
        })
        .await?;
        return Ok(CatalogJson::fresh(page));
    }
    charts_with(
        &state.db,
        &state.tube.cache,
        &state.crypto,
        &state.tube.engine,
        &auth.user_id,
        q.country.as_deref(),
        Lane::Foreground,
    )
    .await
}

async fn moods_with(
    cache: &TubeCache,
    crypto: &Crypto,
    upstream: &dyn CatalogUpstream,
    lane: Lane,
) -> ApiResult<CatalogJson<MusicShelfPage>> {
    let cached = fetch_moods_raw(cache, upstream, lane).await?;
    let shelves = cached
        .value
        .shelves
        .iter()
        .enumerate()
        .map(|(i, s)| map_shelf(crypto, "moods", i, s))
        .collect();
    Ok(CatalogJson::with_stale(
        MusicShelfPage {
            title: cached
                .value
                .title
                .or_else(|| Some("Moods & Genres".to_string())),
            shelves,
            next_cursor: None,
        },
        cached.stale,
    ))
}

async fn moods_handler(
    State(state): State<Arc<AppState>>,
    _auth: MusicAuthUser,
) -> ApiResult<CatalogJson<MusicShelfPage>> {
    if state.config.demo_mode {
        return Ok(CatalogJson::fresh(demo::moods()));
    }
    moods_with(
        &state.tube.cache,
        &state.crypto,
        &state.tube.engine,
        Lane::Foreground,
    )
    .await
}

async fn mood_detail_with(
    db: &Db,
    cache: &TubeCache,
    crypto: &Crypto,
    upstream: &dyn CatalogUpstream,
    user_id: &str,
    token: &str,
    lane: Lane,
) -> ApiResult<CatalogJson<MusicShelfPage>> {
    let ep = unseal_section_token(crypto, token)?;
    let cached = fetch_browse_raw(
        cache,
        upstream,
        Some(&ep.browse_id),
        ep.params.as_deref(),
        None,
        "mood",
        TTL_ARTIST_MOOD_SECS,
        lane,
    )
    .await?;
    let mut shelves: Vec<MusicShelf> = cached
        .value
        .shelves
        .iter()
        .enumerate()
        .map(|(i, s)| map_shelf(crypto, "mood", i, s))
        .collect();

    let db_c = db.clone();
    let uid = user_id.to_string();
    let annotated = blocking(move || {
        let conn = db_c.conn()?;
        annotate_and_filter_shelves(&conn, &uid, &mut shelves)?;
        Ok(shelves)
    })
    .await?;

    Ok(CatalogJson::with_stale(
        MusicShelfPage {
            title: cached.value.title,
            shelves: annotated,
            next_cursor: cached.value.next_cursor,
        },
        cached.stale,
    ))
}

async fn mood_detail_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(token): Path<String>,
) -> ApiResult<CatalogJson<MusicShelfPage>> {
    if state.config.demo_mode {
        let (db, uid) = (state.db.clone(), auth.user_id.clone());
        let page = blocking(move || {
            let mut page = demo::mood_detail(&db, &uid, &token)?;
            let conn = db.conn()?;
            filter_explicit_shelves_only(&mut page.shelves, load_allow_explicit(&conn, &uid));
            Ok(page)
        })
        .await?;
        return Ok(CatalogJson::fresh(page));
    }
    mood_detail_with(
        &state.db,
        &state.tube.cache,
        &state.crypto,
        &state.tube.engine,
        &auth.user_id,
        &token,
        Lane::Foreground,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn search_with(
    db: &Db,
    cache: &TubeCache,
    crypto: &Crypto,
    upstream: &dyn CatalogUpstream,
    user_id: &str,
    query: Option<&str>,
    filter_type: Option<&str>,
    cursor: Option<&str>,
    lane: Lane,
) -> ApiResult<CatalogJson<MusicSearchResponse>> {
    let cached = fetch_search_raw(cache, upstream, query, filter_type, cursor, lane).await?;
    let raw = cached.value;
    let mut resp = MusicSearchResponse {
        query: query.unwrap_or("").trim().to_string(),
        top: raw.top.as_ref().map(|i| map_item(crypto, i)),
        songs: raw.songs.iter().map(|t| map_track(crypto, t)).collect(),
        albums: raw
            .albums
            .iter()
            .map(|a| map_album_summary(crypto, a))
            .collect(),
        artists: raw
            .artists
            .iter()
            .map(|a| map_artist_summary(crypto, a))
            .collect(),
        playlists: raw
            .playlists
            .iter()
            .map(|p| map_playlist_summary(crypto, p))
            .collect(),
        videos: raw
            .videos
            .iter()
            .map(|v| {
                let mut trk = map_track(crypto, v);
                trk.is_video = true;
                trk
            })
            .collect(),
        next_cursor: raw.next_cursor,
    };

    let db_c = db.clone();
    let uid = user_id.to_string();
    let resp = blocking(move || {
        let conn = db_c.conn()?;
        let allow_explicit = load_allow_explicit(&conn, &uid);

        // Batch annotate songs + videos + top track in one pass.
        let mut all_tracks: Vec<MusicTrack> = Vec::with_capacity(
            resp.songs.len() + resp.videos.len() + usize::from(resp.top.is_some()),
        );
        let top_is_track = matches!(
            resp.top,
            Some(MusicItem::Track(_)) | Some(MusicItem::Video(_))
        );
        if let Some(MusicItem::Track(ref t) | MusicItem::Video(ref t)) = resp.top {
            all_tracks.push(t.clone());
        }
        all_tracks.extend(resp.songs.iter().cloned());
        all_tracks.extend(resp.videos.iter().cloned());
        store::annotate(&conn, &uid, &mut all_tracks)?;

        let mut idx = 0usize;
        if top_is_track {
            if let Some(MusicItem::Track(t) | MusicItem::Video(t)) = &mut resp.top {
                *t = all_tracks[idx].clone();
                idx += 1;
            }
        }
        for s in &mut resp.songs {
            *s = all_tracks[idx].clone();
            idx += 1;
        }
        for v in &mut resp.videos {
            *v = all_tracks[idx].clone();
            idx += 1;
        }

        // Batch annotate albums & artists (including top result if album/artist).
        if let Some(MusicItem::Album(ref mut a)) = resp.top {
            annotate_album_summaries(&conn, &uid, std::slice::from_mut(a))?;
        }
        if let Some(MusicItem::Artist(ref mut a)) = resp.top {
            annotate_artist_summaries(&conn, &uid, std::slice::from_mut(a))?;
        }
        annotate_album_summaries(&conn, &uid, &mut resp.albums)?;
        annotate_artist_summaries(&conn, &uid, &mut resp.artists)?;

        if !allow_explicit {
            if matches!(
                &resp.top,
                Some(MusicItem::Track(t) | MusicItem::Video(t)) if t.explicit
            ) || matches!(&resp.top, Some(MusicItem::Album(a)) if a.explicit)
            {
                resp.top = None;
            }
            resp.songs.retain(|t| !t.explicit);
            resp.videos.retain(|t| !t.explicit);
            resp.albums.retain(|a| !a.explicit);
        }
        Ok(resp)
    })
    .await?;

    Ok(CatalogJson::with_stale(resp, cached.stale))
}

async fn search_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Query(q): Query<SearchQuery>,
) -> ApiResult<CatalogJson<MusicSearchResponse>> {
    if state.config.demo_mode {
        let (db, uid, query, ftype) = (
            state.db.clone(),
            auth.user_id.clone(),
            q.q.unwrap_or_default(),
            q.filter_type,
        );
        let resp = blocking(move || {
            let mut resp = demo::search(&db, &uid, &query, ftype.as_deref())?;
            let conn = db.conn()?;
            if !load_allow_explicit(&conn, &uid) {
                if matches!(
                    &resp.top,
                    Some(MusicItem::Track(t) | MusicItem::Video(t)) if t.explicit
                ) || matches!(&resp.top, Some(MusicItem::Album(a)) if a.explicit)
                {
                    resp.top = None;
                }
                resp.songs.retain(|t| !t.explicit);
                resp.videos.retain(|t| !t.explicit);
                resp.albums.retain(|a| !a.explicit);
            }
            Ok(resp)
        })
        .await?;
        return Ok(CatalogJson::fresh(resp));
    }
    search_with(
        &state.db,
        &state.tube.cache,
        &state.crypto,
        &state.tube.engine,
        &auth.user_id,
        q.q.as_deref(),
        q.filter_type.as_deref(),
        q.cursor.as_deref(),
        Lane::Foreground,
    )
    .await
}

async fn suggestions_with(
    db: &Db,
    cache: &TubeCache,
    crypto: &Crypto,
    upstream: &dyn CatalogUpstream,
    user_id: &str,
    query: &str,
    lane: Lane,
) -> ApiResult<CatalogJson<MusicSuggestions>> {
    let cached = fetch_suggestions_raw(cache, upstream, query, lane).await?;
    let mut shelf = vec![MusicShelf {
        id: "sugg".to_string(),
        title: String::new(),
        subtitle: None,
        style: MusicShelfStyle::SongRows,
        items: cached
            .value
            .items
            .iter()
            .map(|i| map_item(crypto, i))
            .collect(),
        see_all: None,
    }];

    let db_c = db.clone();
    let uid = user_id.to_string();
    let items = blocking(move || {
        let conn = db_c.conn()?;
        annotate_and_filter_shelves(&conn, &uid, &mut shelf)?;
        Ok(shelf
            .into_iter()
            .next()
            .map(|s| s.items)
            .unwrap_or_default())
    })
    .await?;

    Ok(CatalogJson::with_stale(
        MusicSuggestions {
            queries: cached.value.queries,
            items,
        },
        cached.stale,
    ))
}

async fn suggestions_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Query(q): Query<SuggestionsQuery>,
) -> ApiResult<CatalogJson<MusicSuggestions>> {
    if state.config.demo_mode {
        return Ok(CatalogJson::fresh(demo::suggestions(
            q.q.as_deref().unwrap_or(""),
        )));
    }
    suggestions_with(
        &state.db,
        &state.tube.cache,
        &state.crypto,
        &state.tube.engine,
        &auth.user_id,
        q.q.as_deref().unwrap_or(""),
        Lane::Foreground,
    )
    .await
}

async fn artist_page_with(
    db: &Db,
    cache: &TubeCache,
    crypto: &Crypto,
    upstream: &dyn CatalogUpstream,
    user_id: &str,
    artist_id: &str,
    lane: Lane,
) -> ApiResult<CatalogJson<MusicArtistPage>> {
    let cached = fetch_artist_raw(cache, upstream, artist_id, lane).await?;
    let raw = cached.value;
    let mut artist = MusicArtistSummary {
        id: raw.id.clone(),
        name: raw.name.clone(),
        art: sign_art_from_thumbs(crypto, &raw.avatar_thumbnails, false),
        subtitle: raw.listeners_text.clone(),
        in_library: false,
        favorite: false,
    };
    let banner = sign_art_from_thumbs(crypto, &raw.banner_thumbnails, true);
    let mut shelves: Vec<MusicShelf> = raw
        .shelves
        .iter()
        .enumerate()
        .map(|(i, s)| map_shelf(crypto, "artist", i, s))
        .collect();
    let radio_seed = raw
        .radio_video_id
        .map(|vid| format!("yt:{vid}"))
        .or(raw.radio_playlist_id);

    let db_c = db.clone();
    let uid = user_id.to_string();
    let (artist, shelves) = blocking(move || {
        let conn = db_c.conn()?;
        annotate_artist_summaries(&conn, &uid, std::slice::from_mut(&mut artist))?;
        annotate_and_filter_shelves(&conn, &uid, &mut shelves)?;
        Ok((artist, shelves))
    })
    .await?;

    Ok(CatalogJson::with_stale(
        MusicArtistPage {
            artist,
            banner,
            listeners_text: raw.listeners_text,
            bio: raw.bio,
            shelves,
            radio_seed,
        },
        cached.stale,
    ))
}

async fn artist_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<String>,
) -> ApiResult<CatalogJson<MusicArtistPage>> {
    if state.config.demo_mode {
        let (db, uid) = (state.db.clone(), auth.user_id.clone());
        let page = blocking(move || {
            let mut page = demo::artist_page(&db, &uid, &id)?;
            let conn = db.conn()?;
            filter_explicit_shelves_only(&mut page.shelves, load_allow_explicit(&conn, &uid));
            Ok(page)
        })
        .await?;
        return Ok(CatalogJson::fresh(page));
    }
    artist_page_with(
        &state.db,
        &state.tube.cache,
        &state.crypto,
        &state.tube.engine,
        &auth.user_id,
        &id,
        Lane::Foreground,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn artist_section_with(
    db: &Db,
    cache: &TubeCache,
    crypto: &Crypto,
    upstream: &dyn CatalogUpstream,
    user_id: &str,
    token: Option<&str>,
    cursor: Option<&str>,
    lane: Lane,
) -> ApiResult<CatalogJson<MusicShelfPage>> {
    let unsealed_ep = match token.map(str::trim).filter(|s| !s.is_empty()) {
        Some(tok) => Some(unseal_section_token(crypto, tok)?),
        None => None,
    };
    let mut videos_only = unsealed_ep.as_ref().is_some_and(|ep| ep.videos);

    let cached = if let Some(raw_c) = cursor.map(str::trim).filter(|s| !s.is_empty()) {
        let actual_c = if let Some(stripped) = raw_c.strip_prefix("vid:") {
            videos_only = true;
            stripped
        } else {
            raw_c
        };
        fetch_browse_raw(
            cache,
            upstream,
            None,
            None,
            Some(actual_c),
            "artist_section",
            TTL_ARTIST_MOOD_SECS,
            lane,
        )
        .await?
    } else {
        let ep = unsealed_ep
            .as_ref()
            .ok_or_else(|| ApiError::BadRequest("Missing section token".into()))?;
        fetch_browse_raw(
            cache,
            upstream,
            Some(&ep.browse_id),
            ep.params.as_deref(),
            None,
            "artist_section",
            TTL_ARTIST_MOOD_SECS,
            lane,
        )
        .await?
    };

    let mut raw_shelves = cached.value.shelves;
    if videos_only {
        for shelf in &mut raw_shelves {
            for item in &mut shelf.items {
                if let RawItem::Track(t) = item {
                    *item = RawItem::Video(std::mem::take(t));
                }
            }
        }
    }
    let next_cursor = cached.value.next_cursor.map(|c| {
        if videos_only && !c.starts_with("vid:") {
            format!("vid:{c}")
        } else {
            c
        }
    });

    let mut shelves: Vec<MusicShelf> = raw_shelves
        .iter()
        .enumerate()
        .map(|(i, s)| map_shelf(crypto, "artist_sec", i, s))
        .collect();
    let db_c = db.clone();
    let uid = user_id.to_string();
    let shelves = blocking(move || {
        let conn = db_c.conn()?;
        annotate_and_filter_shelves(&conn, &uid, &mut shelves)?;
        Ok(shelves)
    })
    .await?;

    Ok(CatalogJson::with_stale(
        MusicShelfPage {
            title: cached.value.title,
            shelves,
            next_cursor,
        },
        cached.stale,
    ))
}

async fn artist_section_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<String>,
    Query(q): Query<SectionQuery>,
) -> ApiResult<CatalogJson<MusicShelfPage>> {
    if state.config.demo_mode {
        let (db, uid) = (state.db.clone(), auth.user_id.clone());
        let page = blocking(move || {
            let mut page = demo::artist_section(&db, &uid, &id, q.token.as_deref())?;
            let conn = db.conn()?;
            filter_explicit_shelves_only(&mut page.shelves, load_allow_explicit(&conn, &uid));
            Ok(page)
        })
        .await?;
        return Ok(CatalogJson::fresh(page));
    }
    if !is_valid_music_entity_id(&id) {
        return Err(ApiError::BadRequest("Invalid artist ID".into()));
    }
    artist_section_with(
        &state.db,
        &state.tube.cache,
        &state.crypto,
        &state.tube.engine,
        &auth.user_id,
        q.token.as_deref(),
        q.cursor.as_deref(),
        Lane::Foreground,
    )
    .await
}

async fn album_page_with(
    db: &Db,
    cache: &TubeCache,
    crypto: &Crypto,
    upstream: &dyn CatalogUpstream,
    user_id: &str,
    album_id: &str,
    lane: Lane,
) -> ApiResult<CatalogJson<MusicAlbumPage>> {
    let cached = fetch_album_raw(cache, upstream, album_id, lane).await?;
    let raw = cached.value;
    let mut stale = cached.stale;

    // Pair album rows with their clean ATV audio IDs via a single cached album-level OLAK fetch
    // (never per-row lookups). Degrades gracefully if OLAK fetch fails.
    let olak_tracks = if let Some(ref olak_id) = raw.audio_playlist_id {
        if raw.tracks.iter().any(|t| !t.video_type.is_audio_track()) {
            match fetch_playlist_raw(cache, upstream, olak_id, None, TTL_ALBUM_SECS, lane).await {
                Ok(c) => {
                    stale |= c.stale;
                    Some(c.value.tracks)
                }
                Err(_) => None,
            }
        } else {
            None
        }
    } else {
        None
    };

    let matched_atv: Vec<Option<String>> = olak_tracks
        .as_deref()
        .map(|olak| match_album_audio_all(&raw.tracks, olak))
        .unwrap_or_else(|| vec![None; raw.tracks.len()]);

    let mut tracks: Vec<MusicTrack> = raw
        .tracks
        .iter()
        .enumerate()
        .map(|(i, raw_t)| {
            let mut trk = map_track(crypto, raw_t);
            if let Some(ref atv_id) = matched_atv[i] {
                if raw_t.video_type.is_video_source() {
                    trk.music_video_id = Some(raw_t.video_id.clone());
                }
                trk.video_id = Some(atv_id.clone());
                trk.track_ref = format!("yt:{atv_id}");
                trk.is_video = false;
            }
            trk
        })
        .collect();

    let mut album = MusicAlbumSummary {
        id: raw.id.clone(),
        title: raw.title.clone(),
        artists: raw
            .artists
            .iter()
            .map(|a| MusicArtistRef {
                id: a.id.clone(),
                name: a.name.clone(),
            })
            .collect(),
        kind: raw.kind,
        year: raw.year,
        art: sign_art_from_thumbs(crypto, &raw.thumbnails, false),
        explicit: raw.explicit || tracks.iter().any(|t| t.explicit),
        in_library: false,
        favorite: false,
        library_track_count: None,
        track_count: raw.track_count.or_else(|| u32::try_from(tracks.len()).ok()),
    };
    let mut other_versions: Vec<MusicAlbumSummary> = raw
        .other_versions
        .iter()
        .map(|a| map_album_summary(crypto, a))
        .collect();
    let mut more_by_artist: Vec<MusicAlbumSummary> = raw
        .more_by_artist
        .iter()
        .map(|a| map_album_summary(crypto, a))
        .collect();

    let db_c = db.clone();
    let uid = user_id.to_string();
    let (album, tracks, other_versions, more_by_artist, complete_available) = blocking(move || {
        let conn = db_c.conn()?;
        let allow_explicit = load_allow_explicit(&conn, &uid);
        store::annotate(&conn, &uid, &mut tracks)?;
        annotate_album_summaries(&conn, &uid, std::slice::from_mut(&mut album))?;
        annotate_album_summaries(&conn, &uid, &mut other_versions)?;
        annotate_album_summaries(&conn, &uid, &mut more_by_artist)?;

        let in_lib_count = tracks.iter().filter(|t| t.state.in_library).count();
        let complete_available = in_lib_count > 0 && in_lib_count < tracks.len();
        if in_lib_count > 0 {
            album.in_library = true;
            album.library_track_count = u32::try_from(in_lib_count).ok();
        }
        filter_explicit_tracks(&mut tracks, allow_explicit);
        if !allow_explicit {
            other_versions.retain(|a| !a.explicit);
            more_by_artist.retain(|a| !a.explicit);
        }
        Ok((
            album,
            tracks,
            other_versions,
            more_by_artist,
            complete_available,
        ))
    })
    .await?;

    Ok(CatalogJson::with_stale(
        MusicAlbumPage {
            album,
            tracks,
            description: raw.description,
            duration_ms: raw.duration_ms,
            audio_playlist_id: raw.audio_playlist_id,
            other_versions,
            more_by_artist,
            complete_available,
        },
        stale,
    ))
}

async fn album_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<String>,
) -> ApiResult<CatalogJson<MusicAlbumPage>> {
    if state.config.demo_mode {
        let (db, uid) = (state.db.clone(), auth.user_id.clone());
        let page = blocking(move || {
            let mut page = demo::album_page(&db, &uid, &id)?;
            let conn = db.conn()?;
            filter_explicit_tracks(&mut page.tracks, load_allow_explicit(&conn, &uid));
            Ok(page)
        })
        .await?;
        return Ok(CatalogJson::fresh(page));
    }
    album_page_with(
        &state.db,
        &state.tube.cache,
        &state.crypto,
        &state.tube.engine,
        &auth.user_id,
        &id,
        Lane::Foreground,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn ytm_playlist_with(
    db: &Db,
    cache: &TubeCache,
    crypto: &Crypto,
    upstream: &dyn CatalogUpstream,
    user_id: &str,
    playlist_id: &str,
    cursor: Option<&str>,
    lane: Lane,
) -> ApiResult<CatalogJson<MusicPlaylistPage>> {
    let cached = fetch_playlist_raw(
        cache,
        upstream,
        playlist_id,
        cursor,
        TTL_ARTIST_MOOD_SECS,
        lane,
    )
    .await?;
    let raw = cached.value;
    // Playlist row numbers are playlist positions, not album track numbers.
    let mut tracks: Vec<MusicTrack> = raw
        .tracks
        .iter()
        .map(|t| {
            let mut trk = map_track(crypto, t);
            trk.track_no = None;
            trk.disc_no = None;
            trk
        })
        .collect();

    let db_c = db.clone();
    let uid = user_id.to_string();
    let tracks = blocking(move || {
        let conn = db_c.conn()?;
        let allow_explicit = load_allow_explicit(&conn, &uid);
        store::annotate(&conn, &uid, &mut tracks)?;
        filter_explicit_tracks(&mut tracks, allow_explicit);
        Ok(tracks)
    })
    .await?;

    // The page joins follow-up pages by row id, so ids must differ between pages.
    let page_key = cursor
        .map(|c| format!("{}_", &sha256_hex(c)[..12]))
        .unwrap_or_default();
    let items: Vec<MusicPlaylistItem> = tracks
        .into_iter()
        .enumerate()
        .map(|(i, track)| MusicPlaylistItem {
            item_id: format!("ytm_{}_{page_key}{i}", raw.id),
            track,
            added_by: None,
            added_at: None,
        })
        .collect();
    let track_count = raw
        .track_count
        .unwrap_or_else(|| u32::try_from(items.len()).unwrap_or(0));

    Ok(CatalogJson::with_stale(
        MusicPlaylistPage {
            playlist: MusicPlaylistSummary {
                id: raw.id,
                source: MusicPlaylistSource::Ytm,
                kind: MusicPlaylistKind::User,
                title: raw.title,
                description: raw.description,
                owner: raw.owner,
                art: sign_art_from_thumbs(crypto, &raw.thumbnails, false),
                cover_arts: Vec::new(),
                track_count,
                duration_ms: raw.duration_ms,
                folder_id: None,
                pinned: false,
                collaborative: false,
                can_edit: false,
                is_owner: false,
                revision: 0,
                updated_at: None,
            },
            items,
            next_cursor: raw.next_cursor,
            rules: None,
        },
        cached.stale,
    ))
}

async fn ytm_playlist_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<String>,
    Query(q): Query<CursorQuery>,
) -> ApiResult<CatalogJson<MusicPlaylistPage>> {
    if state.config.demo_mode {
        let (db, uid) = (state.db.clone(), auth.user_id.clone());
        let page = blocking(move || {
            let mut page = demo::ytm_playlist(&db, &uid, &id)?;
            let conn = db.conn()?;
            if !load_allow_explicit(&conn, &uid) {
                page.items.retain(|it| !it.track.explicit);
            }
            Ok(page)
        })
        .await?;
        return Ok(CatalogJson::fresh(page));
    }
    ytm_playlist_with(
        &state.db,
        &state.tube.cache,
        &state.crypto,
        &state.tube.engine,
        &auth.user_id,
        &id,
        q.cursor.as_deref(),
        Lane::Foreground,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn radio_tracks_with(
    db: &Db,
    cache: &TubeCache,
    crypto: &Crypto,
    upstream: &dyn CatalogUpstream,
    user_id: &str,
    seed_ref: &str,
    cursor: Option<&str>,
    lane: Lane,
) -> ApiResult<CatalogJson<MusicRadioPage>> {
    let clean_cursor = cursor.map(str::trim).filter(|s| !s.is_empty());
    let video_id = if clean_cursor.is_none() {
        Some(resolve_track_ref_video_id(db, seed_ref).await?)
    } else {
        None
    };

    let cached =
        fetch_next_radio_raw(cache, upstream, video_id.as_deref(), clean_cursor, lane).await?;
    let mut tracks: Vec<MusicTrack> = cached
        .value
        .tracks
        .iter()
        .map(|t| map_track(crypto, t))
        .collect();

    let db_c = db.clone();
    let uid = user_id.to_string();
    let tracks = blocking(move || {
        let conn = db_c.conn()?;
        let allow_explicit = load_allow_explicit(&conn, &uid);
        store::annotate(&conn, &uid, &mut tracks)?;
        filter_explicit_tracks(&mut tracks, allow_explicit);
        Ok(tracks)
    })
    .await?;

    Ok(CatalogJson::with_stale(
        MusicRadioPage {
            tracks,
            next_cursor: cached.value.next_cursor,
        },
        cached.stale,
    ))
}

async fn track_radio_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(track_ref): Path<String>,
    Query(q): Query<CursorQuery>,
) -> ApiResult<CatalogJson<MusicRadioPage>> {
    if state.config.demo_mode {
        let (db, uid, cur) = (state.db.clone(), auth.user_id.clone(), q.cursor);
        let page = blocking(move || {
            let mut page = demo::track_radio(&db, &uid, &track_ref, cur.as_deref())?;
            let conn = db.conn()?;
            filter_explicit_tracks(&mut page.tracks, load_allow_explicit(&conn, &uid));
            Ok(page)
        })
        .await?;
        return Ok(CatalogJson::fresh(page));
    }
    radio_tracks_with(
        &state.db,
        &state.tube.cache,
        &state.crypto,
        &state.tube.engine,
        &auth.user_id,
        &track_ref,
        q.cursor.as_deref(),
        Lane::Foreground,
    )
    .await
}

/// Title, artists, album and cover of one song. A page opened from a link knows only the
/// reference, and the song may be in nobody's queue or library.
async fn track_with(
    db: &Db,
    cache: &TubeCache,
    crypto: &Crypto,
    upstream: &dyn CatalogUpstream,
    user_id: &str,
    track_ref: &str,
    lane: Lane,
) -> ApiResult<MusicTrack> {
    let info = track_info_with(db, cache, upstream, track_ref, lane).await?;
    let source = info.sources.first();
    let is_video = source.is_some_and(|s| s.kind != TrackSourceKind::Atv);
    let video_id = source.map(|s| s.video_id.clone());
    let mut track = MusicTrack {
        track_ref: info.track_ref.unwrap_or_else(|| track_ref.to_string()),
        music_video_id: video_id.clone().filter(|_| is_video),
        video_id,
        title: info.title,
        artists: info.artists,
        album: info.album,
        duration_ms: info.duration_ms,
        explicit: info.explicit,
        disc_no: info.disc_no,
        track_no: info.track_no,
        year: info.year,
        genre: info.genre,
        composer: info.composer,
        art: build_music_art(crypto, info.art_url.as_deref()),
        is_video,
        ..Default::default()
    };
    let db_c = db.clone();
    let uid = user_id.to_string();
    blocking(move || {
        let conn = db_c.conn()?;
        store::annotate(&conn, &uid, std::slice::from_mut(&mut track))?;
        Ok(track)
    })
    .await
}

async fn track_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(track_ref): Path<String>,
) -> ApiResult<Json<MusicTrack>> {
    if state.config.demo_mode {
        let (db, uid) = (state.db.clone(), auth.user_id.clone());
        return Ok(Json(
            blocking(move || demo::track(&db, &uid, &track_ref)).await?,
        ));
    }
    let track = track_with(
        &state.db,
        &state.tube.cache,
        &state.crypto,
        &state.tube.engine,
        &auth.user_id,
        &track_ref,
        Lane::Foreground,
    )
    .await?;
    Ok(Json(track))
}

async fn track_related_with(
    db: &Db,
    cache: &TubeCache,
    crypto: &Crypto,
    upstream: &dyn CatalogUpstream,
    user_id: &str,
    track_ref: &str,
    lane: Lane,
) -> ApiResult<CatalogJson<MusicShelfPage>> {
    let vid = resolve_track_ref_video_id(db, track_ref).await?;
    let next = fetch_next_single_raw(cache, upstream, &vid, lane).await?;
    let Some(related_id) = next.value.related_browse_id else {
        return Ok(CatalogJson::with_stale(
            MusicShelfPage {
                title: Some("Related".to_string()),
                shelves: Vec::new(),
                next_cursor: None,
            },
            next.stale,
        ));
    };
    let rel = fetch_browse_raw(
        cache,
        upstream,
        Some(&related_id),
        None,
        None,
        "related",
        TTL_RADIO_SECS,
        lane,
    )
    .await?;
    let mut shelves: Vec<MusicShelf> = rel
        .value
        .shelves
        .iter()
        .enumerate()
        .map(|(i, s)| map_shelf(crypto, "related", i, s))
        .collect();

    let db_c = db.clone();
    let uid = user_id.to_string();
    let shelves = blocking(move || {
        let conn = db_c.conn()?;
        annotate_and_filter_shelves(&conn, &uid, &mut shelves)?;
        Ok(shelves)
    })
    .await?;

    Ok(CatalogJson::with_stale(
        MusicShelfPage {
            title: Some("Related".to_string()),
            shelves,
            next_cursor: rel.value.next_cursor,
        },
        next.stale || rel.stale,
    ))
}

async fn track_related_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(track_ref): Path<String>,
) -> ApiResult<CatalogJson<MusicShelfPage>> {
    if state.config.demo_mode {
        let (db, uid) = (state.db.clone(), auth.user_id.clone());
        let page = blocking(move || {
            let mut page = demo::track_related(&db, &uid, &track_ref)?;
            let conn = db.conn()?;
            filter_explicit_shelves_only(&mut page.shelves, load_allow_explicit(&conn, &uid));
            Ok(page)
        })
        .await?;
        return Ok(CatalogJson::fresh(page));
    }
    track_related_with(
        &state.db,
        &state.tube.cache,
        &state.crypto,
        &state.tube.engine,
        &auth.user_id,
        &track_ref,
        Lane::Foreground,
    )
    .await
}

async fn track_lyrics_with(
    db: &Db,
    cache: &TubeCache,
    upstream: &dyn CatalogUpstream,
    track_ref: &str,
    lane: Lane,
) -> ApiResult<CatalogJson<MusicLyrics>> {
    let vid = resolve_track_ref_video_id(db, track_ref).await?;
    let next = fetch_next_single_raw(cache, upstream, &vid, lane).await?;
    let Some(lyrics_id) = next.value.lyrics_browse_id else {
        return Ok(CatalogJson::with_stale(MusicLyrics::default(), next.stale));
    };
    match fetch_lyrics_raw(cache, upstream, &lyrics_id, lane).await {
        Ok(cached) => Ok(CatalogJson::with_stale(
            MusicLyrics {
                synced: cached.value.synced,
                lines: cached
                    .value
                    .lines
                    .into_iter()
                    .map(|l| MusicLyricLine {
                        start_ms: l.start_ms,
                        end_ms: l.end_ms,
                        text: l.text,
                    })
                    .collect(),
                source: cached.value.source,
            },
            next.stale || cached.stale,
        )),
        Err(err) if err.status_code() == StatusCode::NOT_FOUND => {
            Ok(CatalogJson::with_stale(MusicLyrics::default(), next.stale))
        }
        Err(err) => Err(err),
    }
}

async fn track_lyrics_handler(
    State(state): State<Arc<AppState>>,
    _auth: MusicAuthUser,
    Path(track_ref): Path<String>,
) -> ApiResult<CatalogJson<MusicLyrics>> {
    if state.config.demo_mode {
        return Ok(CatalogJson::fresh(demo::track_lyrics(&track_ref)?));
    }
    track_lyrics_with(
        &state.db,
        &state.tube.cache,
        &state.tube.engine,
        &track_ref,
        Lane::Foreground,
    )
    .await
}

async fn track_credits_with(
    db: &Db,
    cache: &TubeCache,
    upstream: &dyn CatalogUpstream,
    track_ref: &str,
    lane: Lane,
) -> ApiResult<CatalogJson<MusicCredits>> {
    let vid = resolve_track_ref_video_id(db, track_ref).await?;
    match fetch_credits_raw(cache, upstream, &vid, lane).await {
        Ok(cached) => Ok(CatalogJson::with_stale(
            MusicCredits {
                sections: cached
                    .value
                    .sections
                    .into_iter()
                    .map(|s| MusicCreditSection {
                        role: s.role,
                        names: s.names,
                    })
                    .collect(),
                label: cached.value.label,
            },
            cached.stale,
        )),
        Err(err) if err.status_code() == StatusCode::NOT_FOUND => {
            Ok(CatalogJson::fresh(MusicCredits::default()))
        }
        Err(err) => Err(err),
    }
}

async fn track_credits_handler(
    State(state): State<Arc<AppState>>,
    _auth: MusicAuthUser,
    Path(track_ref): Path<String>,
) -> ApiResult<CatalogJson<MusicCredits>> {
    if state.config.demo_mode {
        return Ok(CatalogJson::fresh(demo::track_credits(&track_ref)?));
    }
    track_credits_with(
        &state.db,
        &state.tube.cache,
        &state.tube.engine,
        &track_ref,
        Lane::Foreground,
    )
    .await
}

async fn resolve_with(
    upstream: &dyn CatalogUpstream,
    raw_url: &str,
) -> ApiResult<MusicResolveResponse> {
    if let Some(resolved) = resolve_music_url(raw_url) {
        return Ok(resolved);
    }
    if let Some(channel_url) = extract_resolvable_channel_url(raw_url) {
        let resolved = upstream
            .resolve_url(&channel_url)
            .await
            .map_err(map_catalog_yt_error)?;
        if resolved.kind == "channel" && !resolved.id.is_empty() {
            return Ok(MusicResolveResponse {
                path: format!("/music/artist/{}", resolved.id),
                kind: "artist".to_string(),
                id: resolved.id,
            });
        }
    }
    Err(ApiError::BadRequest(
        "Unsupported or invalid YouTube / YouTube Music link".into(),
    ))
}

async fn resolve_handler(
    State(state): State<Arc<AppState>>,
    _auth: MusicAuthUser,
    Query(q): Query<ResolveQuery>,
) -> ApiResult<Json<MusicResolveResponse>> {
    let raw = q.url.as_deref().unwrap_or("").trim();
    if raw.is_empty() {
        return Err(ApiError::BadRequest("Missing url parameter".into()));
    }
    if state.config.demo_mode {
        if let Some(resolved) = resolve_music_url(raw) {
            return Ok(Json(resolved));
        }
        return Ok(Json(demo::resolve_url(raw)?));
    }
    Ok(Json(resolve_with(&state.tube.engine, raw).await?))
}

// =============================================================================================
// Cross-module seams. Signatures are fixed by the build contract: Playback, Library, Personal
// and Social call these. The Catalogue thread owns the bodies.
// =============================================================================================

/// The upstream id that should actually be streamed for a track.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedAudio {
    pub video_id: String,
    pub kind: TrackSourceKind,
    pub duration_ms: Option<u64>,
    /// True when only a music video or user upload could be found.
    pub is_video_audio: bool,
    /// Ids learned on the way, for `store::resolve_or_mint_track` to attach.
    pub learned: Vec<TrackSourceInput>,
}

fn raw_video_type_to_source_kind(vt: RawVideoType) -> TrackSourceKind {
    match vt {
        RawVideoType::Atv => TrackSourceKind::Atv,
        RawVideoType::Ugc => TrackSourceKind::Ugc,
        RawVideoType::Omv | RawVideoType::OfficialSourceMusic | RawVideoType::Unknown => {
            TrackSourceKind::Omv
        }
    }
}

/// The row about `video_id` in its own queue: its own, or that of the song it is the other version
/// of. Any other row is another song.
fn row_of_video<'a>(next: &'a RawNextPage, video_id: &str) -> Option<&'a RawTrack> {
    let row = |id: &str| next.tracks.iter().find(|t| t.video_id == id);
    row(video_id).or_else(|| {
        next.counterparts
            .iter()
            .filter(|(_, other)| other.video_id == video_id)
            .find_map(|(primary, _)| row(primary))
    })
}

/// Pure, testable order in which the playable audio id of a song is found:
/// 1. Known `atv` source in `music_track_sources` (or `next` confirms ATV / ATV counterpart).
/// 2. Album's `OLAK5uy_` audio playlist matched by position AND duration within 7 s, else by
///    normalized title (refusing mismatched durations).
/// 3. One songs-filter search matched on normalized title + primary artist + duration within 7 s.
/// 4. Fallback to the music video with `is_video_audio = true`.
pub(crate) async fn resolve_audio_with(
    db: &Db,
    cache: &TubeCache,
    upstream: &dyn CatalogUpstream,
    track_ref: &str,
    lane: Lane,
) -> ApiResult<ResolvedAudio> {
    if !is_valid_music_track_ref(track_ref) {
        return Err(ApiError::BadRequest("Invalid track reference".into()));
    }

    // 1. Check local DB for a known `atv` source or existing metadata.
    let db_c = db.clone();
    let tref = track_ref.to_string();
    let stored = blocking(move || {
        let conn = db_c.conn()?;
        load_stored_track_lookup(&conn, &tref)
    })
    .await?;

    if let Some(atv_vid) = stored.atv_video_id {
        return Ok(ResolvedAudio {
            video_id: atv_vid,
            kind: TrackSourceKind::Atv,
            duration_ms: stored.atv_duration_ms.or(stored.duration_ms),
            is_video_audio: false,
            learned: Vec::new(),
        });
    }

    let orig_vid = stored
        .fallback_video_id
        .clone()
        .ok_or_else(|| ApiError::NotFound("Song not found".into()))?;
    let mut orig_kind = stored.fallback_kind.unwrap_or(TrackSourceKind::Omv);
    let mut title = stored.title.clone();
    let mut primary_artist = stored.primary_artist.clone();
    let mut album_id = stored.album_id.clone();
    let mut audio_playlist_id = stored.audio_playlist_id.clone();
    let track_pos = stored
        .track_no
        .and_then(|n| n.checked_sub(1))
        .map(usize::from);
    let mut duration_ms = stored.duration_ms.or(stored.fallback_duration_ms);

    // If metadata is incomplete (e.g. cold `yt:<vid>`), fetch `/next` once (2 h cached).
    if title.is_none()
        || primary_artist.is_none()
        || (album_id.is_none() && audio_playlist_id.is_none())
    {
        if let Ok(next_cached) = fetch_next_single_raw(cache, upstream, &orig_vid, lane).await {
            let next = next_cached.value;
            // Check counterpart wrapper first (`playlistPanelVideoWrapperRenderer`).
            if let Some((_, cp)) = next.counterparts.iter().find(|(p, c)| {
                p == &orig_vid
                    && c.video_type.is_audio_track()
                    && match (duration_ms, c.duration_ms) {
                        (Some(a), Some(b)) => a.abs_diff(b) <= AUDIO_MATCH_DURATION_TOLERANCE_MS,
                        _ => true,
                    }
            }) {
                let learned = vec![
                    TrackSourceInput {
                        video_id: cp.video_id.clone(),
                        kind: TrackSourceKind::Atv,
                        duration_ms: cp.duration_ms,
                        is_primary: true,
                    },
                    TrackSourceInput {
                        video_id: orig_vid.clone(),
                        kind: orig_kind,
                        duration_ms,
                        is_primary: false,
                    },
                ];
                return Ok(ResolvedAudio {
                    video_id: cp.video_id.clone(),
                    kind: TrackSourceKind::Atv,
                    duration_ms: cp.duration_ms.or(duration_ms),
                    is_video_audio: false,
                    learned,
                });
            }

            if let Some(first) = row_of_video(&next, &orig_vid) {
                if first.video_id == orig_vid && first.video_type.is_audio_track() {
                    let dur = first.duration_ms.or(duration_ms);
                    return Ok(ResolvedAudio {
                        video_id: orig_vid.clone(),
                        kind: TrackSourceKind::Atv,
                        duration_ms: dur,
                        is_video_audio: false,
                        learned: vec![TrackSourceInput {
                            video_id: orig_vid,
                            kind: TrackSourceKind::Atv,
                            duration_ms: dur,
                            is_primary: true,
                        }],
                    });
                }
                if first.video_id == orig_vid && first.video_type != RawVideoType::Unknown {
                    orig_kind = raw_video_type_to_source_kind(first.video_type);
                }
                if title.is_none() && !first.title.is_empty() {
                    title = Some(first.title.clone());
                }
                if primary_artist.is_none() {
                    primary_artist = first.artists.first().map(|a| a.name.clone());
                }
                if album_id.is_none() {
                    album_id = first.album.as_ref().and_then(|a| a.id.clone());
                }
                if duration_ms.is_none() {
                    duration_ms = first.duration_ms;
                }
            }
        }
    }

    // 2. Try the album's `OLAK5uy_` audio playlist.
    let mut album_pos = track_pos;
    if audio_playlist_id.is_none() {
        if let Some(ref aid) = album_id {
            if let Ok(alb_cached) = fetch_album_raw(cache, upstream, aid, lane).await {
                let alb = alb_cached.value;
                audio_playlist_id = alb.audio_playlist_id;
                if let Some((idx, alb_row)) = alb
                    .tracks
                    .iter()
                    .enumerate()
                    .find(|(_, t)| t.video_id == orig_vid)
                {
                    if album_pos.is_none() {
                        album_pos = alb_row
                            .track_no
                            .and_then(|n| n.checked_sub(1))
                            .map(usize::from)
                            .or(Some(idx));
                    }
                    // Prefer the album page's clean track duration over an OMV skit duration!
                    if alb_row.duration_ms.is_some() {
                        duration_ms = alb_row.duration_ms;
                    }
                    if title.is_none() {
                        title = Some(alb_row.title.clone());
                    }
                    if primary_artist.is_none() {
                        primary_artist = alb_row
                            .artists
                            .first()
                            .or_else(|| alb.artists.first())
                            .map(|a| a.name.clone());
                    }
                }
            }
        }
    }

    if let Some(ref olak_id) = audio_playlist_id {
        if let Ok(olak_cached) =
            fetch_playlist_raw(cache, upstream, olak_id, None, TTL_ALBUM_SECS, lane).await
        {
            if let Some(matched) = match_album_audio_track(
                album_pos,
                title.as_deref().unwrap_or(""),
                duration_ms,
                &olak_cached.value.tracks,
            ) {
                let learned = vec![
                    TrackSourceInput {
                        video_id: matched.video_id.clone(),
                        kind: TrackSourceKind::Atv,
                        duration_ms: matched.duration_ms,
                        is_primary: true,
                    },
                    TrackSourceInput {
                        video_id: orig_vid.clone(),
                        kind: orig_kind,
                        duration_ms,
                        is_primary: false,
                    },
                ];
                return Ok(ResolvedAudio {
                    video_id: matched.video_id.clone(),
                    kind: TrackSourceKind::Atv,
                    duration_ms: matched.duration_ms.or(duration_ms),
                    is_video_audio: false,
                    learned,
                });
            }
        }
    }

    // 3. One songs-filter search matched on normalized title + primary artist + duration within 7 s.
    if let (Some(ref t), Some(ref a)) = (&title, &primary_artist) {
        let query = format!("{t} {a}");
        if let Ok(search_cached) =
            fetch_search_raw(cache, upstream, Some(&query), Some("songs"), None, lane).await
        {
            if let Some(matched) =
                match_search_audio_track(t, a, duration_ms, &search_cached.value.songs)
            {
                let learned = vec![
                    TrackSourceInput {
                        video_id: matched.video_id.clone(),
                        kind: TrackSourceKind::Atv,
                        duration_ms: matched.duration_ms,
                        is_primary: true,
                    },
                    TrackSourceInput {
                        video_id: orig_vid.clone(),
                        kind: orig_kind,
                        duration_ms,
                        is_primary: false,
                    },
                ];
                return Ok(ResolvedAudio {
                    video_id: matched.video_id.clone(),
                    kind: TrackSourceKind::Atv,
                    duration_ms: matched.duration_ms.or(duration_ms),
                    is_video_audio: false,
                    learned,
                });
            }
        }
    }

    // 4. Fallback: play the music video itself and mark `is_video_audio = true`.
    Ok(ResolvedAudio {
        video_id: orig_vid.clone(),
        kind: orig_kind,
        duration_ms,
        is_video_audio: true,
        learned: vec![TrackSourceInput {
            video_id: orig_vid,
            kind: orig_kind,
            duration_ms,
            is_primary: true,
        }],
    })
}

/// Finds the playable audio id for `track_ref`.
pub async fn resolve_audio(
    state: &Arc<AppState>,
    user_id: &str,
    track_ref: &str,
    lane: Lane,
) -> ApiResult<ResolvedAudio> {
    if !is_valid_music_track_ref(track_ref) {
        return Err(ApiError::BadRequest("Invalid track reference".into()));
    }
    if state.config.demo_mode {
        let db = state.db.clone();
        let tref = track_ref.to_string();
        let stored = blocking(move || {
            let conn = db.conn()?;
            load_stored_track_lookup(&conn, &tref)
        })
        .await?;
        if let Some(atv) = stored.atv_video_id {
            return Ok(ResolvedAudio {
                video_id: atv,
                kind: TrackSourceKind::Atv,
                duration_ms: stored.atv_duration_ms.or(stored.duration_ms),
                is_video_audio: false,
                learned: Vec::new(),
            });
        }
        let tref_demo = track_ref.to_string();
        let play = blocking(move || demo::play_track(&tref_demo)).await?;
        return Ok(ResolvedAudio {
            video_id: play.video_id,
            kind: if play.is_video_audio {
                TrackSourceKind::Omv
            } else {
                TrackSourceKind::Atv
            },
            duration_ms: Some(play.duration_ms),
            is_video_audio: play.is_video_audio,
            learned: Vec::new(),
        });
    }
    let _ = user_id;
    resolve_audio_with(
        &state.db,
        &state.tube.cache,
        &state.tube.engine,
        track_ref,
        lane,
    )
    .await
}

/// True if YouTube could not be asked, which says nothing about what was asked for.
fn is_unanswered(err: &ApiError) -> bool {
    match err.status_code() {
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => true,
        StatusCode::BAD_GATEWAY => err.to_string().contains("network error"),
        _ => false,
    }
}

pub(crate) async fn track_info_with(
    db: &Db,
    cache: &TubeCache,
    upstream: &dyn CatalogUpstream,
    track_ref: &str,
    lane: Lane,
) -> ApiResult<TrackMintInput> {
    if !is_valid_music_track_ref(track_ref) {
        return Err(ApiError::BadRequest("Invalid track reference".into()));
    }

    // 1. Check local DB first (works for both `trk_...` and already-known `yt:<vid>`).
    let known = stored_track_info(db, track_ref).await?;
    if known.as_ref().is_some_and(|k| !k.artists.is_empty()) {
        return known.ok_or_else(|| ApiError::NotFound("Song not found".into()));
    }

    // A record without artists was stored while YouTube did not give the details of the song.
    let vid = track_ref
        .strip_prefix("yt:")
        .or_else(|| known.as_ref()?.sources.first().map(|s| s.video_id.as_str()))
        .filter(|v| is_valid_yt_video_id(v))
        .map(str::to_string);
    let Some(vid) = vid.as_deref() else {
        return known.ok_or_else(|| ApiError::NotFound("Song not found".into()));
    };

    // 2. A page loaded a moment ago may have shown everything there is to know.
    let seen = cache.seen_song(vid);
    if let Some(song) = seen
        .clone()
        .filter(|s| s.year.is_some() && s.duration_ms.is_some())
    {
        return Ok(mint_input_from_raw(vid, song));
    }

    // 3. Fetch `/next` for the video to collect title, artists, album, duration, year, thumbnails.
    let mut raw_track: Option<RawTrack> = None;
    let mut unanswered: Option<ApiError> = None;
    match fetch_next_single_raw(cache, upstream, vid, lane).await {
        Ok(next_cached) => {
            raw_track = next_cached
                .value
                .tracks
                .into_iter()
                .find(|t| t.video_id == vid);
        }
        Err(err) => unanswered = Some(err).filter(is_unanswered),
    }

    // 4. The page is still better than nothing, then the credits dialog (`MPTC<vid>`).
    raw_track = raw_track.or(seen);
    if raw_track.is_none() {
        match fetch_credits_raw(cache, upstream, vid, lane).await {
            Ok(cred_cached) => raw_track = cred_cached.value.track_meta,
            Err(err) => unanswered = unanswered.or(Some(err).filter(is_unanswered)),
        }
    }

    match (raw_track, known) {
        (Some(raw), _) => Ok(mint_input_from_raw(vid, raw)),
        (None, Some(known)) => Ok(known),
        (None, None) => {
            Err(unanswered.unwrap_or_else(|| ApiError::NotFound(format!("Track {vid} not found"))))
        }
    }
}

/// The shared record of `track_ref`, if there is one.
async fn stored_track_info(db: &Db, track_ref: &str) -> ApiResult<Option<TrackMintInput>> {
    let store = store::MusicStore::new(db.clone());
    let tref = track_ref.to_string();
    blocking(move || {
        let Some(tid) = store.resolve_existing_track_id(&tref)? else {
            return Ok(None);
        };
        Ok(store
            .load_track(store::SHARED_VIEWER, &tid)?
            .map(|t| TrackMintInput::from_track(&t)))
    })
    .await
}

/// What a page loaded earlier said about `track_ref` (`yt:<videoId>`), without asking YouTube.
pub(crate) fn seen_track_info(cache: &TubeCache, track_ref: &str) -> Option<TrackMintInput> {
    let vid = track_ref.strip_prefix("yt:")?;
    cache
        .seen_song(vid)
        .map(|song| mint_input_from_raw(vid, song))
}

fn mint_input_from_raw(vid: &str, raw: RawTrack) -> TrackMintInput {
    let kind = raw_video_type_to_source_kind(raw.video_type);
    let art_url = best_square_or_largest_thumbnail_url(&raw.thumbnails)
        .map(|u| rewrite_google_image_size(u, "w544-h544-l90-rj"))
        .and_then(|u| normalize_stored_img_url(&u));

    TrackMintInput {
        track_ref: Some(format!("yt:{vid}")),
        preferred_id: None,
        title: raw.title,
        artists: raw
            .artists
            .into_iter()
            .map(|a| MusicArtistRef {
                id: a.id,
                name: a.name,
            })
            .collect(),
        album: raw.album.map(|a| MusicAlbumRef {
            id: a.id,
            name: a.name,
        }),
        album_kind: None,
        is_compilation: false,
        disc_no: None,
        track_no: raw.track_no,
        duration_ms: raw.duration_ms,
        explicit: raw.explicit,
        year: raw.year,
        genre: None,
        composer: None,
        art_url,
        sources: vec![TrackSourceInput {
            video_id: vid.to_string(),
            kind,
            duration_ms: raw.duration_ms,
            is_primary: true,
        }],
    }
}

/// Metadata needed to mint a record for a catalogue track we hold nothing about.
pub async fn track_info(
    state: &Arc<AppState>,
    track_ref: &str,
    lane: Lane,
) -> ApiResult<TrackMintInput> {
    if !is_valid_music_track_ref(track_ref) {
        return Err(ApiError::BadRequest("Invalid track reference".into()));
    }
    if state.config.demo_mode {
        if let Some(existing) = stored_track_info(&state.db, track_ref).await? {
            return Ok(existing);
        }
        let tref_demo = track_ref.to_string();
        let play = blocking(move || demo::play_track(&tref_demo)).await?;
        return Ok(TrackMintInput {
            track_ref: Some(play.track_ref),
            title: "Demo Track".to_string(),
            duration_ms: Some(play.duration_ms),
            sources: vec![TrackSourceInput {
                video_id: play.video_id,
                kind: if play.is_video_audio {
                    TrackSourceKind::Omv
                } else {
                    TrackSourceKind::Atv
                },
                duration_ms: Some(play.duration_ms),
                is_primary: true,
            }],
            ..Default::default()
        });
    }
    track_info_with(
        &state.db,
        &state.tube.cache,
        &state.tube.engine,
        track_ref,
        lane,
    )
    .await
}

/// One page of endless radio seeded by a track.
pub async fn radio_tracks(
    state: &Arc<AppState>,
    user_id: &str,
    seed_ref: &str,
    cursor: Option<&str>,
    lane: Lane,
) -> ApiResult<MusicRadioPage> {
    if state.config.demo_mode {
        let (db, uid, seed, cur) = (
            state.db.clone(),
            user_id.to_string(),
            seed_ref.to_string(),
            cursor.map(str::to_string),
        );
        return blocking(move || {
            let mut page = demo::track_radio(&db, &uid, &seed, cur.as_deref())?;
            let conn = db.conn()?;
            filter_explicit_tracks(&mut page.tracks, load_allow_explicit(&conn, &uid));
            Ok(page)
        })
        .await;
    }
    Ok(radio_tracks_with(
        &state.db,
        &state.tube.cache,
        &state.crypto,
        &state.tube.engine,
        user_id,
        seed_ref,
        cursor,
        lane,
    )
    .await?
    .body)
}

/// Full artist page.
pub async fn artist_page_for(
    state: &Arc<AppState>,
    user_id: &str,
    artist_id: &str,
    lane: Lane,
) -> ApiResult<MusicArtistPage> {
    if state.config.demo_mode {
        let (db, uid, id) = (state.db.clone(), user_id.to_string(), artist_id.to_string());
        return blocking(move || {
            let mut page = demo::artist_page(&db, &uid, &id)?;
            let conn = db.conn()?;
            filter_explicit_shelves_only(&mut page.shelves, load_allow_explicit(&conn, &uid));
            Ok(page)
        })
        .await;
    }
    Ok(artist_page_with(
        &state.db,
        &state.tube.cache,
        &state.crypto,
        &state.tube.engine,
        user_id,
        artist_id,
        lane,
    )
    .await?
    .body)
}

/// Full album page with audio-track ids where they are known.
pub async fn album_page_for(
    state: &Arc<AppState>,
    user_id: &str,
    album_id: &str,
    lane: Lane,
) -> ApiResult<MusicAlbumPage> {
    if state.config.demo_mode {
        let (db, uid, id) = (state.db.clone(), user_id.to_string(), album_id.to_string());
        return blocking(move || {
            let mut page = demo::album_page(&db, &uid, &id)?;
            let conn = db.conn()?;
            filter_explicit_tracks(&mut page.tracks, load_allow_explicit(&conn, &uid));
            Ok(page)
        })
        .await;
    }
    Ok(album_page_with(
        &state.db,
        &state.tube.cache,
        &state.crypto,
        &state.tube.engine,
        user_id,
        album_id,
        lane,
    )
    .await?
    .body)
}

/// One page of a public YouTube or YouTube Music playlist.
pub async fn ytm_playlist_page(
    state: &Arc<AppState>,
    user_id: &str,
    playlist_id: &str,
    cursor: Option<&str>,
    lane: Lane,
) -> ApiResult<MusicPlaylistPage> {
    if state.config.demo_mode {
        let (db, uid, id) = (
            state.db.clone(),
            user_id.to_string(),
            playlist_id.to_string(),
        );
        return blocking(move || {
            let mut page = demo::ytm_playlist(&db, &uid, &id)?;
            let conn = db.conn()?;
            if !load_allow_explicit(&conn, &uid) {
                page.items.retain(|it| !it.track.explicit);
            }
            Ok(page)
        })
        .await;
    }
    Ok(ytm_playlist_with(
        &state.db,
        &state.tube.cache,
        &state.crypto,
        &state.tube.engine,
        user_id,
        playlist_id,
        cursor,
        lane,
    )
    .await?
    .body)
}

/// Songs-only search, best match first.
pub async fn search_songs(
    state: &Arc<AppState>,
    user_id: &str,
    query: &str,
    lane: Lane,
) -> ApiResult<Vec<MusicTrack>> {
    if state.config.demo_mode {
        let (db, uid, q) = (state.db.clone(), user_id.to_string(), query.to_string());
        return blocking(move || {
            let mut songs = demo::search(&db, &uid, &q, Some("songs"))?.songs;
            let conn = db.conn()?;
            filter_explicit_tracks(&mut songs, load_allow_explicit(&conn, &uid));
            Ok(songs)
        })
        .await;
    }
    let resp = search_with(
        &state.db,
        &state.tube.cache,
        &state.crypto,
        &state.tube.engine,
        user_id,
        Some(query),
        Some("songs"),
        None,
        lane,
    )
    .await?;
    Ok(resp.body.songs)
}

/// Artists-only search, best match first (shared `v1:search:artists:*` cache and coalescing).
pub async fn search_artists(
    state: &Arc<AppState>,
    user_id: &str,
    query: &str,
    lane: Lane,
) -> ApiResult<Vec<MusicArtistSummary>> {
    if state.config.demo_mode {
        let (db, uid, q) = (state.db.clone(), user_id.to_string(), query.to_string());
        return blocking(move || Ok(demo::search(&db, &uid, &q, Some("artists"))?.artists)).await;
    }
    let resp = search_with(
        &state.db,
        &state.tube.cache,
        &state.crypto,
        &state.tube.engine,
        user_id,
        Some(query),
        Some("artists"),
        None,
        lane,
    )
    .await?;
    Ok(resp.body.artists)
}

/// Cached charts page (shared `v1:charts:*` cache and coalescing).
pub async fn charts_page(
    state: &Arc<AppState>,
    user_id: &str,
    country: Option<&str>,
    lane: Lane,
) -> ApiResult<MusicChartsPage> {
    if state.config.demo_mode {
        let (db, uid, c) = (
            state.db.clone(),
            user_id.to_string(),
            country.map(str::to_string),
        );
        return blocking(move || {
            let mut page = demo::charts(&db, &uid, c.as_deref())?;
            let conn = db.conn()?;
            filter_explicit_shelves_only(&mut page.shelves, load_allow_explicit(&conn, &uid));
            Ok(page)
        })
        .await;
    }
    Ok(charts_with(
        &state.db,
        &state.tube.cache,
        &state.crypto,
        &state.tube.engine,
        user_id,
        country,
        lane,
    )
    .await?
    .body)
}

/// Cached moods & genres directory (shared `v1:moods` cache and coalescing).
pub async fn moods_page(state: &Arc<AppState>, lane: Lane) -> ApiResult<MusicShelfPage> {
    if state.config.demo_mode {
        return Ok(demo::moods());
    }
    Ok(
        moods_with(&state.tube.cache, &state.crypto, &state.tube.engine, lane)
            .await?
            .body,
    )
}

/// Cached mood detail shelves for an opaque sealed mood token (shared `v1:browse:*` cache and coalescing).
pub async fn mood_detail_page(
    state: &Arc<AppState>,
    user_id: &str,
    token: &str,
    lane: Lane,
) -> ApiResult<MusicShelfPage> {
    if state.config.demo_mode {
        let (db, uid, tok) = (state.db.clone(), user_id.to_string(), token.to_string());
        return blocking(move || {
            let mut page = demo::mood_detail(&db, &uid, &tok)?;
            let conn = db.conn()?;
            filter_explicit_shelves_only(&mut page.shelves, load_allow_explicit(&conn, &uid));
            Ok(page)
        })
        .await;
    }
    Ok(mood_detail_with(
        &state.db,
        &state.tube.cache,
        &state.crypto,
        &state.tube.engine,
        user_id,
        token,
        lane,
    )
    .await?
    .body)
}

// =============================================================================================
// Unit & mock-upstream tests
// =============================================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use axum::body::Body;
    use axum::http::Request;
    use mchub_youtube::music::SEARCH_FILTER_SONGS;
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::tempdir;
    use tower::ServiceExt;

    fn fixture(name: &str) -> Value {
        let raw = match name {
            "home" => include_str!("../../../mchub-youtube/src/music/fixtures/home.json"),
            "explore" => include_str!("../../../mchub-youtube/src/music/fixtures/explore.json"),
            "new_releases" => {
                include_str!("../../../mchub-youtube/src/music/fixtures/new_releases.json")
            }
            "new_releases_albums" => {
                include_str!("../../../mchub-youtube/src/music/fixtures/new_releases_albums.json")
            }
            "charts" => include_str!("../../../mchub-youtube/src/music/fixtures/charts.json"),
            "charts_jp" => {
                include_str!("../../../mchub-youtube/src/music/fixtures/charts_jp.json")
            }
            "charts_zz" => {
                include_str!("../../../mchub-youtube/src/music/fixtures/charts_zz.json")
            }
            "trending20_us" => {
                include_str!("../../../mchub-youtube/src/music/fixtures/trending20_us.json")
            }
            "trending20_jp" => {
                include_str!("../../../mchub-youtube/src/music/fixtures/trending20_jp.json")
            }
            "top100_videos_us" => {
                include_str!("../../../mchub-youtube/src/music/fixtures/top100_videos_us.json")
            }
            "top100_videos_jp" => {
                include_str!("../../../mchub-youtube/src/music/fixtures/top100_videos_jp.json")
            }
            "moods" => include_str!("../../../mchub-youtube/src/music/fixtures/moods.json"),
            "artist" => include_str!("../../../mchub-youtube/src/music/fixtures/artist.json"),
            "artist_section_top_songs" => include_str!(
                "../../../mchub-youtube/src/music/fixtures/artist_section_top_songs.json"
            ),
            "artist_section_singles" => include_str!(
                "../../../mchub-youtube/src/music/fixtures/artist_section_singles.json"
            ),
            "artist_section_videos" => {
                include_str!("../../../mchub-youtube/src/music/fixtures/artist_section_videos.json")
            }
            "artist_section_live" => {
                include_str!("../../../mchub-youtube/src/music/fixtures/artist_section_live.json")
            }
            "album" => include_str!("../../../mchub-youtube/src/music/fixtures/album.json"),
            "olak" => include_str!("../../../mchub-youtube/src/music/fixtures/olak.json"),
            "playlist" => include_str!("../../../mchub-youtube/src/music/fixtures/playlist.json"),
            "search_all" => {
                include_str!("../../../mchub-youtube/src/music/fixtures/search_all.json")
            }
            "search_songs" => {
                include_str!("../../../mchub-youtube/src/music/fixtures/search_songs.json")
            }
            "suggestions" => {
                include_str!("../../../mchub-youtube/src/music/fixtures/suggestions.json")
            }
            "next_radio" => {
                include_str!("../../../mchub-youtube/src/music/fixtures/next_radio.json")
            }
            "next_omv" => include_str!("../../../mchub-youtube/src/music/fixtures/next_omv.json"),
            "related" => include_str!("../../../mchub-youtube/src/music/fixtures/related.json"),
            "lyrics_web" => {
                include_str!("../../../mchub-youtube/src/music/fixtures/lyrics_web.json")
            }
            "lyrics_timed" => {
                include_str!("../../../mchub-youtube/src/music/fixtures/lyrics_timed.json")
            }
            "credits" => include_str!("../../../mchub-youtube/src/music/fixtures/credits.json"),
            other => panic!("unknown fixture {other}"),
        };
        serde_json::from_str(raw).expect("valid fixture json")
    }

    type MockFn = Box<dyn Fn(&str) -> Result<Value, YouTubeError> + Send + Sync>;

    struct MockUpstream {
        calls: AtomicUsize,
        delay: Duration,
        handler: MockFn,
    }

    impl MockUpstream {
        fn new(f: impl Fn(&str) -> Result<Value, YouTubeError> + Send + Sync + 'static) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                delay: Duration::ZERO,
                handler: Box::new(f),
            }
        }

        fn with_delay(mut self, delay: Duration) -> Self {
            self.delay = delay;
            self
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        async fn dispatch(&self, key: String) -> Result<Value, YouTubeError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            (self.handler)(&key)
        }
    }

    async fn roundtrip_catalog<T: Serialize + DeserializeOwned>(res: CatalogJson<T>) -> T {
        let resp = res.into_response();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).expect("roundtrip catalog response")
    }

    impl CatalogUpstream for MockUpstream {
        fn browse<'a>(
            &'a self,
            browse_id: Option<&'a str>,
            params: Option<&'a str>,
            continuation: Option<&'a str>,
            client: MusicClient,
            _lane: Lane,
        ) -> BoxFuture<'a, Result<Value, YouTubeError>> {
            let cli = match client {
                MusicClient::WebRemix => "web",
                MusicClient::AndroidMusic => "android",
            };
            let key = format!(
                "browse:{cli}:{}:{}:{}",
                browse_id.unwrap_or(""),
                params.unwrap_or(""),
                continuation.unwrap_or("")
            );
            Box::pin(self.dispatch(key))
        }

        fn browse_form<'a>(
            &'a self,
            browse_id: &'a str,
            _params: Option<&'a str>,
            selected_values: &'a [String],
            _client: MusicClient,
            _lane: Lane,
        ) -> BoxFuture<'a, Result<Value, YouTubeError>> {
            let key = format!("browse_form:{browse_id}:{}", selected_values.join(","));
            Box::pin(self.dispatch(key))
        }

        fn search<'a>(
            &'a self,
            query: Option<&'a str>,
            params: Option<&'a str>,
            continuation: Option<&'a str>,
            _lane: Lane,
        ) -> BoxFuture<'a, Result<Value, YouTubeError>> {
            let key = format!(
                "search:{}:{}:{}",
                query.unwrap_or(""),
                params.unwrap_or(""),
                continuation.unwrap_or("")
            );
            Box::pin(self.dispatch(key))
        }

        fn next<'a>(
            &'a self,
            video_id: Option<&'a str>,
            playlist_id: Option<&'a str>,
            _params: Option<&'a str>,
            continuation: Option<&'a str>,
            _client: MusicClient,
            _lane: Lane,
        ) -> BoxFuture<'a, Result<Value, YouTubeError>> {
            let key = format!(
                "next:{}:{}:{}",
                video_id.unwrap_or(""),
                playlist_id.unwrap_or(""),
                continuation.unwrap_or("")
            );
            Box::pin(self.dispatch(key))
        }

        fn suggestions<'a>(
            &'a self,
            query: &'a str,
            _lane: Lane,
        ) -> BoxFuture<'a, Result<Value, YouTubeError>> {
            let key = format!("sugg:{query}");
            Box::pin(self.dispatch(key))
        }

        fn resolve_url<'a>(
            &'a self,
            url: &'a str,
        ) -> BoxFuture<'a, Result<TubeResolveResponse, YouTubeError>> {
            let u = url.to_string();
            Box::pin(async move {
                if u.contains("@kendricklamar") {
                    Ok(TubeResolveResponse {
                        kind: "channel".to_string(),
                        id: "UCprAFmT0C6O4X0ToEXpeFTQ".to_string(),
                        target_path: "/tube/channel/UCprAFmT0C6O4X0ToEXpeFTQ".to_string(),
                    })
                } else {
                    Err(YouTubeError::NotFound("not found".into()))
                }
            })
        }
    }

    fn setup_env() -> (tempfile::TempDir, Db, TubeCache, Crypto) {
        let dir = tempdir().expect("tempdir");
        let db = Db::open(&dir.path().join("mchub.sqlite")).expect("open db");
        let cache = TubeCache::open(dir.path()).expect("open cache");
        let crypto = Crypto::from_key_bytes([7u8; 32]);
        let conn = db.conn().unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO users (id, username, display_name, is_admin, created_at, updated_at)
             VALUES ('u1', 'alex', 'Alex', 0, ?1, ?1)",
            params![now],
        )
        .unwrap();
        (dir, db, cache, crypto)
    }

    #[test]
    fn google_image_sizing_rewrites_before_signing_and_leaves_ytimg_alone() {
        let resized = rewrite_google_image_size(
            "https://yt3.googleusercontent.com/abc123=w60-h60-l90-rj",
            "w544-h544-l90-rj",
        );
        assert_eq!(
            resized,
            "https://yt3.googleusercontent.com/abc123=w544-h544-l90-rj"
        );

        let lh3 = rewrite_google_image_size(
            "https://lh3.googleusercontent.com/xyz789",
            "w120-h120-l90-rj",
        );
        assert_eq!(
            lh3,
            "https://lh3.googleusercontent.com/xyz789=w120-h120-l90-rj"
        );

        let ytimg = rewrite_google_image_size(
            "https://i.ytimg.com/vi/phLb_SoPBlA/hqdefault.jpg",
            "w544-h544-l90-rj",
        );
        assert_eq!(ytimg, "https://i.ytimg.com/vi/phLb_SoPBlA/hqdefault.jpg");

        let crypto = Crypto::from_key_bytes([9u8; 32]);
        let art = sign_art_from_url(
            &crypto,
            "https://yt3.googleusercontent.com/abc123=w60-h60-l90-rj",
            false,
        )
        .expect("signed art");
        assert!(art.url.starts_with("/api/hub/tube/img/r/"));
        assert!(art.url.contains("?sig="));
        assert!(art
            .thumb_url
            .as_deref()
            .unwrap()
            .starts_with("/api/hub/tube/img/r/"));
        assert_ne!(art.url, art.thumb_url.unwrap());

        // Disallowed host rejected cleanly.
        assert!(sign_art_from_url(&crypto, "https://evil.example/art.jpg", false).is_none());
    }

    #[test]
    fn section_token_seals_verifies_and_rejects_tampering() {
        let crypto = Crypto::from_key_bytes([3u8; 32]);
        let tok = seal_section_token(
            &crypto,
            "MPADUCprAFmT0C6O4X0ToEXpeFTQ",
            Some("ggMIegYIAhoCAQI%3D"),
        );
        assert!(tok
            .0
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'));
        let decoded = unseal_section_token(&crypto, &tok.0).expect("valid token");
        assert_eq!(decoded.browse_id, "MPADUCprAFmT0C6O4X0ToEXpeFTQ");
        assert_eq!(decoded.params.as_deref(), Some("ggMIegYIAhoCAQI%3D"));

        // Tampering with payload or MAC must fail.
        let mut tampered = tok.0.clone();
        tampered.replace_range(0..1, if tampered.starts_with('0') { "1" } else { "0" });
        assert!(unseal_section_token(&crypto, &tampered).is_err());
        assert!(unseal_section_token(&crypto, "short").is_err());
        let split_character = format!("{}é{}", "a".repeat(31), &tok.0[32..]);
        assert!(unseal_section_token(&crypto, &split_character).is_err());
    }

    #[tokio::test]
    async fn resolve_audio_covers_all_four_steps_and_refuses_duration_mismatch() {
        let (_dir, db, cache, _crypto) = setup_env();
        let store = store::MusicStore::new(db.clone());

        // Step 1: Known ATV source in DB resolves with zero upstream calls.
        let known_tid = store
            .resolve_or_mint(&TrackMintInput {
                title: "Known ATV Song".to_string(),
                sources: vec![TrackSourceInput {
                    video_id: "AtvKnown001".to_string(),
                    kind: TrackSourceKind::Atv,
                    duration_ms: Some(190_000),
                    is_primary: true,
                }],
                ..Default::default()
            })
            .unwrap();
        let mock_zero = MockUpstream::new(|_| panic!("upstream should not be called"));
        let r1 = resolve_audio_with(&db, &cache, &mock_zero, &known_tid, Lane::Foreground)
            .await
            .unwrap();
        assert_eq!(r1.video_id, "AtvKnown001");
        assert_eq!(r1.kind, TrackSourceKind::Atv);
        assert!(!r1.is_video_audio);
        assert_eq!(mock_zero.call_count(), 0);

        // Step 2: Album OMV track resolves via album's OLAK5uy_ playlist (luther: sNY_2TEmzho -> zlYSOF5-QJY).
        let omv_tid = store
            .resolve_or_mint(&TrackMintInput {
                title: "luther".to_string(),
                artists: vec![MusicArtistRef {
                    id: Some("UCprAFmT0C6O4X0ToEXpeFTQ".to_string()),
                    name: "Kendrick Lamar".to_string(),
                }],
                album: Some(MusicAlbumRef {
                    id: Some("MPREb_wCND3crJyDP".to_string()),
                    name: "GNX".to_string(),
                }),
                track_no: Some(3),
                duration_ms: Some(178_000), // 2:58
                sources: vec![TrackSourceInput {
                    video_id: "sNY_2TEmzho".to_string(),
                    kind: TrackSourceKind::Omv,
                    duration_ms: Some(178_000),
                    is_primary: true,
                }],
                ..Default::default()
            })
            .unwrap();

        let mock_album = MockUpstream::new(|key| {
            if key.starts_with("browse:web:MPREb_wCND3crJyDP:") {
                Ok(fixture("album"))
            } else if key.starts_with("browse:web:VLOLAK5uy_lONzr2WDx7bOXJWJNC1YloDy76sCBUHyw:") {
                Ok(fixture("olak"))
            } else {
                Err(YouTubeError::NotFound(key.to_string()))
            }
        });
        let r2 = resolve_audio_with(&db, &cache, &mock_album, &omv_tid, Lane::Foreground)
            .await
            .unwrap();
        assert_eq!(r2.video_id, "zlYSOF5-QJY");
        assert_eq!(r2.kind, TrackSourceKind::Atv);
        assert!(!r2.is_video_audio);
        assert!(r2
            .learned
            .iter()
            .any(|s| s.video_id == "zlYSOF5-QJY" && s.kind == TrackSourceKind::Atv));

        // Step 3: Track without OLAK resolves via songs-filter search (duration within 7 s).
        let search_tid = store
            .resolve_or_mint(&TrackMintInput {
                title: "Not Like Us".to_string(),
                artists: vec![MusicArtistRef {
                    id: None,
                    name: "Kendrick Lamar".to_string(),
                }],
                duration_ms: Some(274_000), // 4:34 vs 4:35 (1 s diff)
                sources: vec![TrackSourceInput {
                    video_id: "OmvNotLike1".to_string(),
                    kind: TrackSourceKind::Omv,
                    duration_ms: Some(274_000),
                    is_primary: true,
                }],
                ..Default::default()
            })
            .unwrap();
        let mock_search = MockUpstream::new(|key| {
            if key.starts_with("search:") {
                Ok(fixture("search_songs"))
            } else {
                Err(YouTubeError::NotFound(key.to_string()))
            }
        });
        let r3 = resolve_audio_with(&db, &cache, &mock_search, &search_tid, Lane::Foreground)
            .await
            .unwrap();
        assert_eq!(r3.video_id, "phLb_SoPBlA");
        assert_eq!(r3.kind, TrackSourceKind::Atv);
        assert!(!r3.is_video_audio);

        // Step 4: When search candidate duration differs by > 7 s, refuse it and fall back to OMV with is_video_audio = true!
        let bad_dur_tid = store
            .resolve_or_mint(&TrackMintInput {
                title: "Not Like Us".to_string(),
                artists: vec![MusicArtistRef {
                    id: None,
                    name: "Kendrick Lamar".to_string(),
                }],
                duration_ms: Some(360_000), // 6:00 vs 4:35 -> 85 s diff!
                sources: vec![TrackSourceInput {
                    video_id: "OmvLongMix1".to_string(),
                    kind: TrackSourceKind::Omv,
                    duration_ms: Some(360_000),
                    is_primary: true,
                }],
                ..Default::default()
            })
            .unwrap();
        let r4 = resolve_audio_with(&db, &cache, &mock_search, &bad_dur_tid, Lane::Foreground)
            .await
            .unwrap();
        assert_eq!(r4.video_id, "OmvLongMix1");
        assert!(
            r4.is_video_audio,
            "must refuse > 7s mismatch and fall back to video audio"
        );
    }

    #[tokio::test]
    async fn a_video_missing_from_its_own_queue_is_not_taken_for_another_song() {
        let (_dir, db, cache, _crypto) = setup_env();
        // The queue starts with "Not Like Us", and the search would find that song.
        let mock = MockUpstream::new(|key| {
            if key.starts_with("next:") {
                Ok(fixture("next_radio"))
            } else if key.starts_with("search:") {
                Ok(fixture("search_songs"))
            } else {
                Err(YouTubeError::NotFound(key.to_string()))
            }
        });
        let found = resolve_audio_with(&db, &cache, &mock, "yt:OtherVideo1", Lane::Foreground)
            .await
            .unwrap();
        assert_eq!(found.video_id, "OtherVideo1");
        assert!(found.is_video_audio);
        assert!(found.learned.iter().all(|s| s.video_id == "OtherVideo1"));
    }

    #[tokio::test]
    async fn a_video_listed_as_the_other_version_of_a_song_is_that_song() {
        let (_dir, db, cache, _crypto) = setup_env();
        let row = |vid: &str| {
            json!({ "playlistPanelVideoRenderer": {
                "videoId": vid,
                "title": { "runs": [{ "text": "Not Like Us" }] },
                "longBylineText": { "runs": [{ "text": "Kendrick Lamar" }] },
                "lengthText": { "runs": [{ "text": "4:35" }] },
            } })
        };
        let wrapper = json!({ "playlistPanelVideoWrapperRenderer": {
            "primaryRenderer": row("MainVersion"),
            "counterpart": [{ "counterpartRenderer": row("OtherVideo1") }],
        } });
        let mock = MockUpstream::new(move |key| {
            if key.starts_with("next:") {
                let mut page = fixture("next_radio");
                let rows = page
                    .pointer_mut("/contents/singleColumnMusicWatchNextResultsRenderer/tabbedRenderer/watchNextTabbedResultsRenderer/tabs/0/tabRenderer/content/musicQueueRenderer/content/playlistPanelRenderer/contents")
                    .and_then(Value::as_array_mut)
                    .unwrap();
                *rows = vec![wrapper.clone()];
                Ok(page)
            } else if key.starts_with("search:") {
                Ok(fixture("search_songs"))
            } else {
                Err(YouTubeError::NotFound(key.to_string()))
            }
        });
        let found = resolve_audio_with(&db, &cache, &mock, "yt:OtherVideo1", Lane::Foreground)
            .await
            .unwrap();
        assert_eq!(found.video_id, "phLb_SoPBlA");
        assert!(!found.is_video_audio);
    }

    #[tokio::test]
    async fn a_song_is_only_missing_when_youtube_says_so() {
        async fn status_when(next: YouTubeError, credits: YouTubeError) -> StatusCode {
            let (_dir, db, cache, _crypto) = setup_env();
            let mock = MockUpstream::new(move |key| {
                Err(if key.starts_with("next:") {
                    next.clone()
                } else {
                    credits.clone()
                })
            });
            // The second answer comes from the cache and must be the same.
            let mut seen = Vec::new();
            for _ in 0..2 {
                let err = track_info_with(&db, &cache, &mock, "yt:OtherVideo1", Lane::Foreground)
                    .await
                    .expect_err("no details, no song");
                seen.push(err.status_code());
            }
            assert_eq!(seen[0], seen[1]);
            seen[0]
        }
        let limited = || YouTubeError::RateLimited("HTTP 429".into());
        let offline = || YouTubeError::Network("timeout".into());
        let nothing = || YouTubeError::NotFound("Credits not available".into());
        let empty = || YouTubeError::Parse("no queue or tabs".into());

        assert_eq!(
            status_when(limited(), limited()).await,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            status_when(offline(), nothing()).await,
            StatusCode::BAD_GATEWAY
        );
        assert_eq!(
            status_when(empty(), limited()).await,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(status_when(empty(), nothing()).await, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn plain_lyrics_are_kept_for_long_only_when_there_are_no_synced_ones() {
        async fn kept_for(android: Result<Value, YouTubeError>) -> i64 {
            let (_dir, _db, cache, _crypto) = setup_env();
            let mock = MockUpstream::new(move |key| {
                if key.starts_with("browse:android:") {
                    android.clone()
                } else {
                    Ok(fixture("lyrics_web"))
                }
            });
            let page = fetch_lyrics_raw(&cache, &mock, "MPLYt_test", Lane::Foreground)
                .await
                .unwrap();
            assert!(!page.value.synced);
            let now = now_unix();
            let key = format!("v1:lyrics:{}", compact_key_part("MPLYt_test"));
            let kept = read_envelope::<RawLyricsPage>(&cache, &key, now)
                .await
                .expect("stored answer");
            kept.fresh_until - now
        }
        assert!(kept_for(Err(YouTubeError::Network("timeout".into()))).await <= 3_600);
        assert!(kept_for(Err(YouTubeError::RateLimited("HTTP 429".into()))).await <= 3_600);
        let month = TTL_LYRICS_CREDITS_SECS - 60;
        assert!(kept_for(Ok(json!({}))).await > month);
        assert!(kept_for(Err(YouTubeError::NotFound("none".into()))).await > month);
    }

    #[test]
    fn only_answers_from_youtube_are_repeated_for_long() {
        let paused = YouTubeError::RateLimited(
            "background polling paused while player clients cool down".into(),
        );
        assert_eq!(negative_ttl_secs(&paused), None);
        let missing = YouTubeError::NotFound("Artist not found".into());
        assert_eq!(negative_ttl_secs(&missing), Some(TTL_NEGATIVE_SECS));
        let refused = YouTubeError::RateLimited("HTTP 429".into());
        assert_eq!(negative_ttl_secs(&refused), Some(TTL_NEGATIVE_SECS));
        let broken = YouTubeError::Network("timeout".into());
        assert_eq!(negative_ttl_secs(&broken), Some(TTL_NETWORK_ERROR_SECS));
    }

    #[tokio::test]
    async fn coalescing_negative_cache_and_stale_while_error_work() {
        let (_dir, db, cache, crypto) = setup_env();

        // 1. Concurrent request coalescing: 6 simultaneous requests -> 1 upstream call.
        let slow_mock = Arc::new(
            MockUpstream::new(|_| Ok(fixture("artist"))).with_delay(Duration::from_millis(60)),
        );
        let mut joins = Vec::new();
        for _ in 0..6 {
            let (db_c, cache_c, crypto_c, up) = (
                db.clone(),
                cache.clone(),
                crypto.clone(),
                Arc::clone(&slow_mock),
            );
            joins.push(tokio::spawn(async move {
                artist_page_with(
                    &db_c,
                    &cache_c,
                    &crypto_c,
                    up.as_ref(),
                    "u1",
                    "UCprAFmT0C6O4X0ToEXpeFTQ",
                    Lane::Foreground,
                )
                .await
                .unwrap()
            }));
        }
        for h in joins {
            let res = h.await.unwrap();
            assert_eq!(res.body.artist.name, "Kendrick Lamar");
            assert!(!res.stale);
        }
        assert_eq!(
            slow_mock.call_count(),
            1,
            "6 concurrent requests must coalesce to 1 upstream call"
        );

        // 2. Stale-while-error: backdate `fresh_until` in SQLite, make upstream return 429/5xx,
        //    and verify the expired copy is served with `stale == true` and `x-mchub-stale: 1`!
        let key = "v1:artist:UCprAFmT0C6O4X0ToEXpeFTQ";
        let now = now_unix();
        let mut env: KvEnvelope<RawArtistPage> =
            serde_json::from_str(&cache.get_music_kv_at(key, now).unwrap().unwrap()).unwrap();
        env.fresh_until = now - 60;
        cache
            .put_music_kv_at(
                key,
                "artist",
                &serde_json::to_string(&env).unwrap(),
                Duration::from_secs(3600),
                now,
            )
            .unwrap();

        let failing_mock = MockUpstream::new(|_| Err(YouTubeError::RateLimited("HTTP 429".into())));
        let stale_resp = artist_page_with(
            &db,
            &cache,
            &crypto,
            &failing_mock,
            "u1",
            "UCprAFmT0C6O4X0ToEXpeFTQ",
            Lane::Foreground,
        )
        .await
        .unwrap();
        assert!(stale_resp.stale);
        assert_eq!(stale_resp.body.artist.name, "Kendrick Lamar");
        let http_resp = stale_resp.into_response();
        assert_eq!(
            http_resp
                .headers()
                .get("x-mchub-stale")
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );
        assert_eq!(failing_mock.call_count(), 1);

        // Second call within 5 min cooldown serves stale immediately with ZERO extra upstream call.
        let stale_again = artist_page_with(
            &db,
            &cache,
            &crypto,
            &failing_mock,
            "u1",
            "UCprAFmT0C6O4X0ToEXpeFTQ",
            Lane::Foreground,
        )
        .await
        .unwrap();
        assert!(stale_again.stale);
        assert_eq!(failing_mock.call_count(), 1);

        // 3. Negative caching on uncached 5xx / malformed / empty upstream failure:
        let err_mock = MockUpstream::new(|_| Err(YouTubeError::Network("HTTP 502".into())));
        let e1 = album_page_with(
            &db,
            &cache,
            &crypto,
            &err_mock,
            "u1",
            "MPREb_missing0001",
            Lane::Foreground,
        )
        .await;
        assert!(e1.is_err());
        assert_eq!(err_mock.call_count(), 1);

        let e2 = album_page_with(
            &db,
            &cache,
            &crypto,
            &err_mock,
            "u1",
            "MPREb_missing0001",
            Lane::Foreground,
        )
        .await;
        assert!(e2.is_err());
        assert_eq!(
            err_mock.call_count(),
            1,
            "negative cache suppresses repeat upstream call within 5 min"
        );

        // 4. Malformed / empty upstream JSON returns clean error without panicking.
        let malformed_mock = MockUpstream::new(|_| Ok(json!({ "unexpected": 123 })));
        let e_mal = album_page_with(
            &db,
            &cache,
            &crypto,
            &malformed_mock,
            "u1",
            "MPREb_malformed01",
            Lane::Foreground,
        )
        .await;
        assert!(e_mal.is_err());
    }

    #[tokio::test]
    async fn full_catalogue_flows_compose_annotate_filter_explicit_and_fallback_charts() {
        let (_dir, db, cache, crypto) = setup_env();
        let store = store::MusicStore::new(db.clone());
        // Put luther ATV in user's library & favorite to verify `store::annotate` on album & search!
        let tid = store
            .resolve_or_mint(&TrackMintInput {
                title: "luther".to_string(),
                sources: vec![TrackSourceInput {
                    video_id: "zlYSOF5-QJY".to_string(),
                    kind: TrackSourceKind::Atv,
                    duration_ms: Some(178_000),
                    is_primary: true,
                }],
                ..Default::default()
            })
            .unwrap();
        {
            let conn = db.conn().unwrap();
            let now = chrono::Utc::now().to_rfc3339();
            conn.execute(
                "INSERT INTO music_library_tracks (user_id, track_id, added_at) VALUES ('u1', ?1, ?2)",
                params![&tid, &now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO music_track_user (user_id, track_id, favorite) VALUES ('u1', ?1, 1)",
                params![&tid],
            )
            .unwrap();
        }

        let mock = MockUpstream::new(|key| match key {
            k if k.starts_with("browse:web:FEmusic_home:") => Ok(fixture("home")),
            k if k.starts_with("browse:web:FEmusic_explore:") => Ok(fixture("explore")),
            k if k.starts_with("browse:web:FEmusic_new_releases:") => Ok(fixture("new_releases")),
            k if k.starts_with("browse:web:FEmusic_new_releases_albums:") => {
                Ok(fixture("new_releases_albums"))
            }
            k if k.starts_with("browse:web:FEmusic_charts:") => Ok(fixture("charts")),
            k if k.starts_with("browse_form:FEmusic_charts:GB") => {
                // Simulate upstream refusing country formData -> must fall back to default US charts!
                Err(YouTubeError::Network("HTTP 400 refused form".into()))
            }
            k if k.starts_with("browse:web:FEmusic_moods_and_genres:") => Ok(fixture("moods")),
            k if k.starts_with("browse:web:FEmusic_moods_and_genres_category:") => {
                Ok(fixture("home"))
            }
            k if k.starts_with("browse:web:UCprAFmT0C6O4X0ToEXpeFTQ:") => Ok(fixture("artist")),
            k if k.starts_with("browse:web:MPADUCprAFmT0C6O4X0ToEXpeFTQ:") => {
                Ok(fixture("new_releases_albums"))
            }
            k if k.starts_with("browse:web:MPREb_wCND3crJyDP:") => Ok(fixture("album")),
            k if k.starts_with("browse:web:VLOLAK5uy_lONzr2WDx7bOXJWJNC1YloDy76sCBUHyw:") => {
                Ok(fixture("olak"))
            }
            k if k.starts_with("browse:web:VLRDCLAK5uy_llO_Q2poD5rxl31e6b5DClFPaM53sm8fI:")
                || k.starts_with("browse:web:::PAGE_") =>
            {
                Ok(fixture("playlist"))
            }
            k if k.starts_with("browse:web:MPTRt_KTxpHsPdd8z-1:") => Ok(fixture("related")),
            k if k.starts_with("browse:android:MPLYt_KTxpHsPdd8z-1:") => {
                Ok(fixture("lyrics_timed"))
            }
            k if k.starts_with("browse:web:MPLYt_KTxpHsPdd8z-1:") => Ok(fixture("lyrics_web")),
            k if k.starts_with("browse:web:MPTCphLb_SoPBlA:") => Ok(fixture("credits")),
            k if k.starts_with("next:phLb_SoPBlA:") => Ok(fixture("next_radio")),
            k if k.starts_with("search:") && k.contains(SEARCH_FILTER_SONGS) => {
                Ok(fixture("search_songs"))
            }
            k if k.starts_with("search:") => Ok(fixture("search_all")),
            k if k.starts_with("sugg:") => Ok(fixture("suggestions")),
            other => Err(YouTubeError::NotFound(other.to_string())),
        });

        // 1. Composed Home, New, Radio Hub (all rich multi-shelf Apple Music layouts).
        let home = compose_home_page(&db, &cache, &crypto, &mock, "u1", Lane::Foreground)
            .await
            .unwrap();
        assert!(
            home.body.shelves.len() >= 5,
            "composed home has >= 5 shelves"
        );
        assert_eq!(home.body.shelves[0].style, MusicShelfStyle::Hero);

        let new_page = compose_new_page(&db, &cache, &crypto, &mock, "u1", Lane::Foreground)
            .await
            .unwrap();
        assert!(new_page.body.shelves.len() >= 5);

        let radio_hub = compose_radio_hub_page(&db, &cache, &crypto, &mock, "u1", Lane::Foreground)
            .await
            .unwrap();
        assert!(radio_hub.body.shelves.len() >= 3);

        // 2. Charts refused country fallback returns default chart with actual country "US" & 69 countries.
        let charts = charts_with(
            &db,
            &cache,
            &crypto,
            &mock,
            "u1",
            Some("GB"),
            Lane::Foreground,
        )
        .await
        .unwrap();
        assert_eq!(charts.body.country, "US");
        assert_eq!(charts.body.countries.len(), 69);

        // 3. Album page pairs 12 of 12 ATV IDs + annotates luther as in_library & favorite + complete_available = true!
        let alb = album_page_with(
            &db,
            &cache,
            &crypto,
            &mock,
            "u1",
            "MPREb_wCND3crJyDP",
            Lane::Foreground,
        )
        .await
        .unwrap();
        assert_eq!(alb.body.tracks.len(), 12);
        assert_eq!(alb.body.tracks[2].track_ref, tid);
        assert_eq!(alb.body.tracks[2].video_id.as_deref(), Some("zlYSOF5-QJY"));
        assert_eq!(
            alb.body.tracks[2].music_video_id.as_deref(),
            Some("sNY_2TEmzho")
        );
        assert!(alb.body.tracks[2].state.in_library);
        assert!(alb.body.tracks[2].state.favorite);
        assert!(alb.body.complete_available);
        assert!(alb
            .body
            .album
            .art
            .as_ref()
            .unwrap()
            .url
            .starts_with("/api/hub/tube/img/r/"));

        // 4. Explicit filter: disable allow_explicit in music_prefs -> explicit tracks filtered out (only clean luther remains on GNX!).
        {
            let conn = db.conn().unwrap();
            let prefs = MusicPrefs {
                allow_explicit: false,
                ..Default::default()
            };
            conn.execute(
                "INSERT OR REPLACE INTO music_prefs (user_id, prefs_json, revision, updated_at)
                 VALUES ('u1', ?1, 1, '2026-12-22T00:00:00Z')",
                params![serde_json::to_string(&prefs).unwrap()],
            )
            .unwrap();
        }
        let clean_alb = album_page_with(
            &db,
            &cache,
            &crypto,
            &mock,
            "u1",
            "MPREb_wCND3crJyDP",
            Lane::Foreground,
        )
        .await
        .unwrap();
        assert_eq!(clean_alb.body.tracks.len(), 1);
        assert_eq!(clean_alb.body.tracks[0].title, "luther");

        // Re-enable explicit for remaining checks.
        {
            let conn = db.conn().unwrap();
            conn.execute("DELETE FROM music_prefs WHERE user_id = 'u1'", [])
                .unwrap();
        }

        // 5. track_info, radio_tracks, related, timed lyrics, credits, search, suggestions, playlist, resolve!
        let info = track_info_with(&db, &cache, &mock, "yt:phLb_SoPBlA", Lane::Foreground)
            .await
            .unwrap();
        assert_eq!(info.title, "Not Like Us");
        assert_eq!(info.year, Some(2024));
        assert_eq!(info.sources[0].kind, TrackSourceKind::Atv);

        let radio = radio_tracks_with(
            &db,
            &cache,
            &crypto,
            &mock,
            "u1",
            "yt:phLb_SoPBlA",
            None,
            Lane::Foreground,
        )
        .await
        .unwrap();
        assert_eq!(radio.body.tracks.len(), 6);
        assert!(radio.body.next_cursor.is_some());

        let rel = track_related_with(
            &db,
            &cache,
            &crypto,
            &mock,
            "u1",
            "yt:phLb_SoPBlA",
            Lane::Foreground,
        )
        .await
        .unwrap();
        assert!(!rel.body.shelves.is_empty());

        // A shared link carries only the reference; the page still needs title and cover.
        let song = track_with(
            &db,
            &cache,
            &crypto,
            &mock,
            "u1",
            "yt:phLb_SoPBlA",
            Lane::Foreground,
        )
        .await
        .unwrap();
        assert_eq!(song.track_ref, "yt:phLb_SoPBlA");
        assert_eq!(song.title, radio.body.tracks[0].title);
        assert_eq!(song.artists, radio.body.tracks[0].artists);
        assert!(song
            .art
            .is_some_and(|a| a.url.starts_with("/api/hub/tube/img/") && a.thumb_url.is_some()));

        let lyrics = track_lyrics_with(&db, &cache, &mock, "yt:phLb_SoPBlA", Lane::Foreground)
            .await
            .unwrap();
        assert!(lyrics.body.synced);
        assert_eq!(lyrics.body.lines.len(), 12);

        let credits = track_credits_with(&db, &cache, &mock, "yt:phLb_SoPBlA", Lane::Foreground)
            .await
            .unwrap();
        assert_eq!(credits.body.sections.len(), 3);
        assert!(credits.body.label.is_some());

        let search = search_with(
            &db,
            &cache,
            &crypto,
            &mock,
            "u1",
            Some("kendrick lamar gnx"),
            None,
            None,
            Lane::Foreground,
        )
        .await
        .unwrap();
        assert!(search.body.top.is_some());
        assert!(!search.body.songs.is_empty());

        let sugg = suggestions_with(
            &db,
            &cache,
            &crypto,
            &mock,
            "u1",
            "kendrick la",
            Lane::Foreground,
        )
        .await
        .unwrap();
        assert_eq!(sugg.body.queries.len(), 6);
        assert_eq!(sugg.body.items.len(), 5);

        let pl = ytm_playlist_with(
            &db,
            &cache,
            &crypto,
            &mock,
            "u1",
            "RDCLAK5uy_llO_Q2poD5rxl31e6b5DClFPaM53sm8fI",
            None,
            Lane::Foreground,
        )
        .await
        .unwrap();
        assert_eq!(pl.body.playlist.title, "Presenting Kendrick Lamar");
        assert_eq!(pl.body.items.len(), 6);
        assert_eq!(pl.body.next_cursor, None);
        // Playlist row numbers must never be treated as album track numbers on the playlist page
        // or in the seen-song cache.
        assert!(pl.body.items.iter().all(|it| it.track.track_no.is_none()));
        if let Some(seen_info) = pl
            .body
            .items
            .first()
            .and_then(|item| seen_track_info(&cache, &item.track.track_ref))
        {
            assert_eq!(seen_info.track_no, None);
        }

        // Rows of different pages never share an id, or the second page would be
        // dropped as a repeat of the first.
        let mut row_ids: Vec<String> = Vec::new();
        for cursor in [None, Some("PAGE_2"), Some("PAGE_3")] {
            let page = ytm_playlist_with(
                &db,
                &cache,
                &crypto,
                &mock,
                "u1",
                "RDCLAK5uy_llO_Q2poD5rxl31e6b5DClFPaM53sm8fI",
                cursor,
                Lane::Foreground,
            )
            .await
            .unwrap();
            row_ids.extend(page.body.items.into_iter().map(|i| i.item_id));
        }
        assert_eq!(row_ids.len(), 18);
        row_ids.sort();
        row_ids.dedup();
        assert_eq!(row_ids.len(), 18);

        // An empty follow-up page ends the list; only an empty first page means "not found".
        let empty = MockUpstream::new(|_| Ok(json!({ "responseContext": {} })));
        for (cursor, found) in [(Some("LAST_PAGE"), true), (None, false)] {
            let res = ytm_playlist_with(
                &db,
                &cache,
                &crypto,
                &empty,
                "u1",
                "PLemptyfollowup",
                cursor,
                Lane::Foreground,
            )
            .await;
            assert_eq!(res.is_ok_and(|page| page.body.items.is_empty()), found);
        }

        let handle_res = resolve_with(&mock, "https://www.youtube.com/@kendricklamar")
            .await
            .unwrap();
        assert_eq!(handle_res.path, "/music/artist/UCprAFmT0C6O4X0ToEXpeFTQ");

        // Verify IntoResponse JSON round-trips cleanly into the real frontend DTO types.
        async fn roundtrip<T: DeserializeOwned + Serialize>(resp: CatalogJson<T>) -> T {
            let http_resp = resp.into_response();
            assert_eq!(http_resp.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(http_resp.into_body(), 4 * 1024 * 1024)
                .await
                .expect("read body");
            serde_json::from_slice(&bytes).expect("deserialize real DTO")
        }
        let home_rt: MusicShelfPage = roundtrip(home).await;
        assert!(home_rt.shelves.len() >= 5);
        let charts_rt: MusicChartsPage = roundtrip(charts).await;
        assert_eq!(charts_rt.country, "US");
        let search_rt: MusicSearchResponse = roundtrip(search).await;
        assert!(search_rt.top.is_some());
        let sugg_rt: MusicSuggestions = roundtrip(sugg).await;
        assert_eq!(sugg_rt.items.len(), 5);
        let pl_rt: MusicPlaylistPage = roundtrip(pl).await;
        assert_eq!(pl_rt.items.len(), 6);
        let alb_rt: MusicAlbumPage = roundtrip(alb).await;
        assert_eq!(alb_rt.tracks.len(), 12);

        // 6. Sealed token roundtrips for Moods -> Mood detail and Artist -> Artist section (+ tamper rejection).
        let moods = moods_with(&cache, &crypto, &mock, Lane::Foreground)
            .await
            .unwrap();
        let mood_tok = match &moods.body.shelves[0].items[0] {
            MusicItem::Mood(m) => m.token.0.clone(),
            other => panic!("expected Mood, got {other:?}"),
        };
        let mood_page = mood_detail_with(
            &db,
            &cache,
            &crypto,
            &mock,
            "u1",
            &mood_tok,
            Lane::Foreground,
        )
        .await
        .unwrap();
        assert!(!mood_page.body.shelves.is_empty());
        assert!(mood_detail_with(
            &db,
            &cache,
            &crypto,
            &mock,
            "u1",
            "bad_tampered_tok",
            Lane::Foreground
        )
        .await
        .is_err());

        let artist_page = artist_page_with(
            &db,
            &cache,
            &crypto,
            &mock,
            "u1",
            "UCprAFmT0C6O4X0ToEXpeFTQ",
            Lane::Foreground,
        )
        .await
        .unwrap();
        let singles_tok = artist_page
            .body
            .shelves
            .iter()
            .find(|s| s.title == "Singles & EPs")
            .and_then(|s| s.see_all.as_ref())
            .expect("sealed see_all token")
            .0
            .clone();
        let sec_page = artist_section_with(
            &db,
            &cache,
            &crypto,
            &mock,
            "u1",
            Some(&singles_tok),
            None,
            Lane::Foreground,
        )
        .await
        .unwrap();
        assert!(!sec_page.body.shelves.is_empty());
        let artist_rt: MusicArtistPage = roundtrip(artist_page).await;
        assert_eq!(artist_rt.artist.name, "Kendrick Lamar");

        // 7. Plain-lyrics fallback when ANDROID_MUSIC returns an error.
        let plain_only_mock = MockUpstream::new(|key| {
            if key.starts_with("next:") {
                Ok(fixture("next_radio"))
            } else if key.starts_with("browse:android:") {
                Err(YouTubeError::Network("android unavailable".into()))
            } else if key.starts_with("browse:web:MPLYt_") {
                Ok(fixture("lyrics_web"))
            } else {
                Err(YouTubeError::NotFound(key.to_string()))
            }
        });
        let dir2 = tempdir().unwrap();
        let cache2 = TubeCache::open(dir2.path()).unwrap();
        let plain_ly = track_lyrics_with(
            &db,
            &cache2,
            &plain_only_mock,
            "yt:phLb_SoPBlA",
            Lane::Foreground,
        )
        .await
        .unwrap();
        assert!(!plain_ly.body.synced);
        assert_eq!(plain_ly.body.lines.len(), 8);
    }

    #[tokio::test]
    async fn mock_upstream_error_modes_throttled_5xx_malformed_and_empty() {
        let (_dir, db, cache, crypto) = setup_env();

        // 1. Throttled (429 RateLimited) -> 429 music_upstream_rate_limited.
        let throttled = MockUpstream::new(|_| Err(YouTubeError::RateLimited("HTTP 429".into())));
        let err = artist_page_with(
            &db,
            &cache,
            &crypto,
            &throttled,
            "u1",
            "UCrateLimit0001",
            Lane::Foreground,
        )
        .await
        .err()
        .expect("throttled must error");
        assert_eq!(err.status_code(), StatusCode::TOO_MANY_REQUESTS);

        // 2. Upstream 5xx -> 502 Bad Gateway.
        let five_xx = MockUpstream::new(|_| Err(YouTubeError::Network("browse: HTTP 503".into())));
        let err = artist_page_with(
            &db,
            &cache,
            &crypto,
            &five_xx,
            "u1",
            "UCserverErr0001",
            Lane::Foreground,
        )
        .await
        .err()
        .expect("5xx must error");
        assert_eq!(err.status_code(), StatusCode::BAD_GATEWAY);

        // 3. Malformed payload -> clean error, no panic.
        let malformed = MockUpstream::new(|_| Ok(json!({ "garbage": [1, 2, 3] })));
        let err = charts_with(
            &db,
            &cache,
            &crypto,
            &malformed,
            "u1",
            None,
            Lane::Foreground,
        )
        .await
        .err()
        .expect("malformed charts must error");
        assert_eq!(err.status_code(), StatusCode::BAD_GATEWAY);

        // 4. Empty search payload -> valid empty MusicSearchResponse (200 OK, zero results).
        let empty = MockUpstream::new(|_| Ok(json!({})));
        let empty_search = search_with(
            &db,
            &cache,
            &crypto,
            &empty,
            "u1",
            Some("zzz_no_results"),
            None,
            None,
            Lane::Foreground,
        )
        .await
        .expect("empty search succeeds cleanly");
        assert!(empty_search.body.songs.is_empty());
        assert!(empty_search.body.albums.is_empty());
        assert!(empty_search.body.top.is_none());

        // 5. Empty lyrics payload -> degrades cleanly to empty MusicLyrics.
        let no_lyrics = MockUpstream::new(|key| {
            if key.starts_with("next:") {
                Ok(fixture("next_radio"))
            } else {
                Ok(
                    json!({ "contents": { "sectionListRenderer": { "contents": [{ "messageRenderer": {} }] } } }),
                )
            }
        });
        let ly = track_lyrics_with(&db, &cache, &no_lyrics, "yt:phLb_SoPBlA", Lane::Foreground)
            .await
            .expect("missing lyrics returns empty struct");
        assert!(ly.body.lines.is_empty());
        assert!(!ly.body.synced);
    }

    #[tokio::test]
    async fn demo_mode_http_handlers_serve_and_deserialize_all_catalogue_routes() {
        let dir = tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");
        let dist_dir = dir.path().join("dist");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&dist_dir).unwrap();
        let bind_addr: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
        let mut cfg = Config::default_for_tests(bind_addr, data_dir, dist_dir);
        cfg.demo_mode = true;
        cfg.tube.enabled = true;
        cfg.music.enabled = true;
        let state = AppState::new(cfg).expect("demo state");

        // Create a real session cookie for demo user `alex`.
        let token = "demo-catalog-test-token-0001";
        let token_hash = Crypto::hash_token(token);
        let user_id: String = {
            let conn = state.db.conn().unwrap();
            let uid: String = conn
                .query_row("SELECT id FROM users WHERE username = 'alex'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            let expires = (chrono::Utc::now() + chrono::Duration::hours(2)).to_rfc3339();
            let now = chrono::Utc::now().to_rfc3339();
            let jf_enc = state.crypto.encrypt_str("demo-jf-token").unwrap();
            conn.execute(
                "INSERT INTO sessions (token_hash, user_id, jf_token_enc, jf_device_id, expires_at, created_at, last_seen_at)
                 VALUES (?1, ?2, ?3, 'dev1', ?4, ?5, ?5)",
                params![token_hash, &uid, jf_enc, expires, now],
            )
            .unwrap();
            uid
        };

        let app = router().with_state(Arc::clone(&state));
        let cookie = format!("mchub_session={token}");

        async fn get_typed<T: DeserializeOwned>(app: &Router, cookie: &str, uri: &str) -> T {
            let req = Request::builder()
                .uri(uri)
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::OK,
                "demo GET {uri} failed with {}",
                resp.status()
            );
            let bytes = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024)
                .await
                .unwrap();
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|e| panic!("failed to deserialize {uri}: {e}"))
        }

        let home: MusicShelfPage = get_typed(&app, &cookie, "/home").await;
        assert!(!home.shelves.is_empty());

        let new_page: MusicShelfPage = get_typed(&app, &cookie, "/new").await;
        assert!(!new_page.shelves.is_empty());

        let radio_hub: MusicShelfPage = get_typed(&app, &cookie, "/radio").await;
        assert!(!radio_hub.shelves.is_empty());

        let charts_us: MusicChartsPage = get_typed(&app, &cookie, "/charts?country=US").await;
        assert_eq!(charts_us.country, "US");
        assert_eq!(charts_us.shelves[0].title, "Trending 20");
        assert_eq!(charts_us.shelves[1].title, "Top 100");
        assert!(charts_us.shelves[1]
            .subtitle
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase()
            .contains("music videos"));
        assert!(!charts_us.shelves.iter().any(|s| s.title == "Top Songs"));
        assert!(charts_us.shelves.iter().any(|s| s.title == "Genres"));
        assert!(charts_us.shelves.iter().any(|s| s.title == "Top albums"));

        let charts_jp: MusicChartsPage = get_typed(&app, &cookie, "/charts?country=JP").await;
        assert_eq!(charts_jp.country, "JP");
        assert_eq!(charts_jp.shelves[0].title, "Trending 20");
        assert_eq!(charts_jp.shelves[1].title, "Top 100");
        assert!(!charts_jp.shelves.iter().any(|s| s.title == "Genres"));
        assert!(!charts_jp.shelves.iter().any(|s| s.title == "Top albums"));

        let charts_zz: MusicChartsPage = get_typed(&app, &cookie, "/charts?country=ZZ").await;
        assert_eq!(charts_zz.country, "ZZ");
        assert_eq!(charts_zz.shelves[0].title, "Top 100");
        assert!(!charts_zz.shelves.iter().any(|s| s.title == "Trending 20"));
        assert!(charts_zz.shelves.len() < charts_us.shelves.len());

        let moods: MusicShelfPage = get_typed(&app, &cookie, "/moods").await;
        assert!(!moods.shelves.is_empty());

        let mood_detail: MusicShelfPage = get_typed(&app, &cookie, "/moods/mood_focus").await;
        assert!(!mood_detail.shelves.is_empty());

        let search: MusicSearchResponse = get_typed(&app, &cookie, "/search?q=midnight").await;
        assert!(
            !search.songs.is_empty() || !search.albums.is_empty() || !search.artists.is_empty()
        );

        let sugg: MusicSuggestions = get_typed(&app, &cookie, "/suggestions?q=mid").await;
        assert!(!sugg.queries.is_empty() || !sugg.items.is_empty());

        let artist: MusicArtistPage =
            get_typed(&app, &cookie, "/artists/art_midnight_signal").await;
        assert_eq!(artist.artist.id, "art_midnight_signal");

        let see_all_tok = artist
            .shelves
            .iter()
            .find_map(|s| s.see_all.as_ref())
            .map(|t| t.as_str().to_string());
        let sec_uri = match see_all_tok {
            Some(tok) => format!("/artists/art_midnight_signal/section?token={tok}"),
            None => "/artists/art_midnight_signal/section".to_string(),
        };
        let artist_sec: MusicShelfPage = get_typed(&app, &cookie, &sec_uri).await;
        assert!(!artist_sec.shelves.is_empty());

        let album: MusicAlbumPage = get_typed(&app, &cookie, "/albums/alb_01").await;
        assert_eq!(album.album.id, "alb_01");
        assert!(!album.tracks.is_empty());

        let ytm_pl: MusicPlaylistPage =
            get_typed(&app, &cookie, "/playlists/ytm/ytm_demo_01").await;
        assert!(!ytm_pl.items.is_empty());

        let radio: MusicRadioPage = get_typed(&app, &cookie, "/tracks/trk_demo_001/radio").await;
        assert!(!radio.tracks.is_empty());

        let song: MusicTrack = get_typed(&app, &cookie, "/tracks/trk_demo_001").await;
        assert_eq!(song.track_ref, "trk_demo_001");
        assert!(song.art.is_some() && !song.artists.is_empty());

        let related: MusicShelfPage =
            get_typed(&app, &cookie, "/tracks/trk_demo_001/related").await;
        assert!(!related.shelves.is_empty());

        let lyrics: MusicLyrics = get_typed(&app, &cookie, "/tracks/trk_demo_001/lyrics").await;
        assert!(!lyrics.lines.is_empty());

        let credits: MusicCredits = get_typed(&app, &cookie, "/tracks/trk_demo_001/credits").await;
        assert!(!credits.sections.is_empty());

        let resolved: MusicResolveResponse = get_typed(
            &app,
            &cookie,
            "/resolve?url=https%3A%2F%2Fmusic.youtube.com%2Fwatch%3Fv%3DphLb_SoPBlA",
        )
        .await;
        assert_eq!(resolved.path, "/music/track/yt:phLb_SoPBlA");

        // Also verify public seams work in demo mode.
        let resolved_audio = resolve_audio(&state, &user_id, "trk_demo_001", Lane::Foreground)
            .await
            .unwrap();
        assert!(!resolved_audio.video_id.is_empty());
        let info = track_info(&state, "trk_demo_001", Lane::Foreground)
            .await
            .unwrap();
        assert!(!info.title.is_empty());
        let seam_radio = radio_tracks(&state, &user_id, "trk_demo_001", None, Lane::Foreground)
            .await
            .unwrap();
        assert!(!seam_radio.tracks.is_empty());
    }

    #[tokio::test]
    async fn charts_builds_trending_20_and_top_100_song_shelves_with_caching_and_degradation() {
        let (_dir, db, cache, crypto) = setup_env();
        let mock = MockUpstream::new(|key| match key {
            k if k.starts_with("browse:web:FEmusic_charts:") => Ok(fixture("charts")),
            k if k.starts_with("browse_form:FEmusic_charts:JP") => Ok(fixture("charts_jp")),
            k if k.starts_with("browse_form:FEmusic_charts:ZZ") => Ok(fixture("charts_zz")),
            k if k.starts_with("browse:web:VLOLAK5uy_kNWGJvgWVqlt5LsFDL9Sdluly4M8TvGkM:") => {
                Ok(fixture("trending20_us"))
            }
            k if k.starts_with("browse:web:VLPL4fGSI1pDJn69On1f-8NAvX_CYlx7QyZc:") => {
                Ok(fixture("top100_videos_us"))
            }
            k if k.starts_with("browse:web:VLOLAK5uy_nMa6r07BbcC_Q8PrrS1CVHH2aGJRIkWu0:") => {
                Ok(fixture("trending20_jp"))
            }
            k if k.starts_with("browse:web:VLPL4fGSI1pDJn5FhDrWnRp2NLzJCoPliNgT:") => {
                Ok(fixture("top100_videos_jp"))
            }
            k if k.starts_with("browse:web:VLPL4fGSI1pDJn5kI81J1fYWK5eZRl1zJ5kM:") => {
                Ok(fixture("top100_videos_us"))
            }
            other => Err(YouTubeError::NotFound(other.to_string())),
        });

        // 1. US charts: Trending 20 first, Top 100 second, at most 2 extra calls, zero up-front ATV resolve.
        let us = charts_with(&db, &cache, &crypto, &mock, "u1", None, Lane::Foreground)
            .await
            .unwrap();
        assert_eq!(mock.call_count(), 3, "1 FEmusic_charts + 2 chart playlists");
        assert_eq!(us.body.country, "US");
        assert_eq!(us.body.shelves[0].title, "Trending 20");
        assert_eq!(us.body.shelves[0].style, MusicShelfStyle::SongRows);
        assert!(us.body.shelves[0]
            .subtitle
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase()
            .contains("daily"));
        assert!(us.body.shelves[0]
            .items
            .iter()
            .enumerate()
            .all(|(i, item)| matches!(
                item,
                MusicItem::Track(t) if t.track_no == Some((i + 1) as u16)
            )));
        // Chart row numbers are display ranks only and must NOT leak into the seen-song cache
        // (where they would be stored as album track numbers on favorite/add).
        if let Some(MusicItem::Track(first_chart_track)) = us.body.shelves[0].items.first() {
            let seen_info = seen_track_info(&cache, &first_chart_track.track_ref)
                .expect("chart track cached in seen_songs");
            assert_eq!(seen_info.track_no, None);
        }

        assert_eq!(us.body.shelves[1].title, "Top 100");
        assert_eq!(us.body.shelves[1].style, MusicShelfStyle::SongRows);
        assert!(us.body.shelves[1]
            .subtitle
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase()
            .contains("most-watched music videos"));
        assert!(us.body.shelves[1]
            .items
            .iter()
            .enumerate()
            .all(|(i, item)| matches!(
                item,
                MusicItem::Track(t) if t.track_no == Some((i + 1) as u16)
            )));

        // ATV rows get resized square art; OMV rows fall back to 16:9 i.ytimg.com still.
        let has_square_atv = us.body.shelves[0].items.iter().any(|item| match item {
            MusicItem::Track(t) => !t.is_video && t.art.is_some(),
            _ => false,
        });
        let has_omv_song_row = us.body.shelves[0].items.iter().any(|item| match item {
            MusicItem::Track(t) => t.is_video && t.art.is_some(),
            _ => false,
        });
        assert!(has_square_atv && has_omv_song_row);

        // Second call hits cache with zero extra upstream requests.
        let us_again = charts_with(&db, &cache, &crypto, &mock, "u1", None, Lane::Foreground)
            .await
            .unwrap();
        assert_eq!(mock.call_count(), 3, "cached US charts + playlists");
        let us_rt: MusicChartsPage = roundtrip_catalog(us_again).await;
        assert_eq!(us_rt.shelves[0].title, "Trending 20");
        assert_eq!(us_rt.shelves[1].title, "Top 100");

        // 2. Japan charts: mixed OMV/UGC/ATV/unavailable rows all become MusicItem::Track.
        let before_jp = mock.call_count();
        let jp = charts_with(
            &db,
            &cache,
            &crypto,
            &mock,
            "u1",
            Some("JP"),
            Lane::Foreground,
        )
        .await
        .unwrap();
        assert_eq!(
            mock.call_count() - before_jp,
            3,
            "1 JP charts + 2 JP playlists"
        );
        assert_eq!(jp.body.country, "JP");
        assert_eq!(jp.body.shelves[0].title, "Trending 20");
        assert_eq!(jp.body.shelves[1].title, "Top 100");
        assert!(!jp.body.shelves.iter().any(|s| s.title == "Genres"));
        assert!(!jp.body.shelves.iter().any(|s| s.title == "Top albums"));
        assert!(jp.body.shelves[0]
            .items
            .iter()
            .all(|i| matches!(i, MusicItem::Track(_))));
        assert!(jp.body.shelves[1]
            .items
            .iter()
            .all(|i| matches!(i, MusicItem::Track(_))));

        // 3. Global (ZZ) charts: no Trending 20 -> only 1 extra playlist call, Top 100 first.
        let before_zz = mock.call_count();
        let zz = charts_with(
            &db,
            &cache,
            &crypto,
            &mock,
            "u1",
            Some("ZZ"),
            Lane::Foreground,
        )
        .await
        .unwrap();
        assert_eq!(
            mock.call_count() - before_zz,
            2,
            "1 ZZ charts + 1 Top 100 only"
        );
        assert_eq!(zz.body.country, "ZZ");
        assert_eq!(zz.body.shelves[0].title, "Top 100");
        assert!(!zz.body.shelves.iter().any(|s| s.title == "Trending 20"));

        // 4. Playlist fetch failure omits only that shelf without failing the charts page.
        let dir2 = tempdir().unwrap();
        let cache2 = TubeCache::open(dir2.path()).unwrap();
        let partial_mock = MockUpstream::new(|key| match key {
            k if k.starts_with("browse:web:FEmusic_charts:") => Ok(fixture("charts")),
            k if k.starts_with("browse:web:VLOLAK5uy_kNWGJvgWVqlt5LsFDL9Sdluly4M8TvGkM:") => {
                Ok(fixture("trending20_us"))
            }
            _ => Err(YouTubeError::Network("playlist failed".into())),
        });
        let degraded = charts_with(
            &db,
            &cache2,
            &crypto,
            &partial_mock,
            "u1",
            None,
            Lane::Foreground,
        )
        .await
        .unwrap();
        assert_eq!(degraded.body.shelves[0].title, "Trending 20");
        assert!(!degraded.body.shelves.iter().any(|s| s.title == "Top 100"));
        assert!(degraded
            .body
            .shelves
            .iter()
            .any(|s| s.title == "Top artists"));
    }

    #[tokio::test]
    async fn artist_see_all_preserves_video_classification_across_sections_and_continuations() {
        let (_dir, db, cache, crypto) = setup_env();
        let mock = MockUpstream::new(|key| match key {
            "browse:web:UCprAFmT0C6O4X0ToEXpeFTQ::" => Ok(fixture("artist")),
            k if k.starts_with("browse:web:VLOLAK5uy_lcvoZKgUhdnEreHlWY_RaEwR47D-vwdTI:") => {
                Ok(fixture("artist_section_top_songs"))
            }
            k if k.starts_with("browse:web:MPADUCprAFmT0C6O4X0ToEXpeFTQ:") => {
                Ok(fixture("artist_section_singles"))
            }
            k if k.starts_with("browse:web:VLOLAK5uy_n-OZhAsGzmosx6huLQkQTNOuPe396Y9zM:") => {
                // Deliberately localize the title to prove the sealed endpoint carries video kind
                // even when the section header is non-English!
                let mut v = fixture("artist_section_videos");
                v["header"]["musicHeaderRenderer"]["title"]["runs"][0]["text"] = json!("動画");
                v["contents"]["singleColumnBrowseResultsRenderer"]["tabs"][0]["tabRenderer"]
                    ["content"]["sectionListRenderer"]["continuations"] =
                    json!([{ "nextContinuationData": { "continuation": "VID_NEXT_1" } }]);
                Ok(v)
            }
            k if k.starts_with("browse:web:UCprAFmT0C6O4X0ToEXpeFTQ:") => {
                Ok(fixture("artist_section_live"))
            }
            k if k.contains(":VID_NEXT_1") => Ok(json!({
                "continuationContents": {
                    "musicPlaylistShelfContinuation": {
                        "contents": [{
                            "musicResponsiveListItemRenderer": {
                                "playlistItemData": { "videoId": "JQbjS0_ZfJ0" },
                                "flexColumns": [{
                                    "musicResponsiveListItemFlexColumnRenderer": {
                                        "text": { "runs": [{ "text": "Continued Music Video" }] }
                                    }
                                }]
                            }
                        }]
                    }
                }
            })),
            other => Err(YouTubeError::NotFound(other.to_string())),
        });

        let artist = artist_page_with(
            &db,
            &cache,
            &crypto,
            &mock,
            "u1",
            "UCprAFmT0C6O4X0ToEXpeFTQ",
            Lane::Foreground,
        )
        .await
        .unwrap();

        let tok_for = |title: &str| {
            artist
                .body
                .shelves
                .iter()
                .find(|s| s.title == title)
                .and_then(|s| s.see_all.as_ref())
                .unwrap_or_else(|| panic!("missing see_all token for {title}"))
                .0
                .clone()
        };

        // Top songs -> Track
        let top_songs = artist_section_with(
            &db,
            &cache,
            &crypto,
            &mock,
            "u1",
            Some(&tok_for("Top songs")),
            None,
            Lane::Foreground,
        )
        .await
        .unwrap();
        assert!(top_songs.body.shelves[0]
            .items
            .iter()
            .all(|i| matches!(i, MusicItem::Track(_))));

        // Singles & EPs -> Album
        let singles = artist_section_with(
            &db,
            &cache,
            &crypto,
            &mock,
            "u1",
            Some(&tok_for("Singles & EPs")),
            None,
            Lane::Foreground,
        )
        .await
        .unwrap();
        assert!(singles.body.shelves[0]
            .items
            .iter()
            .all(|i| matches!(i, MusicItem::Album(_))));

        // Videos (even with localized header) -> Video, plus continuation preserves Video!
        let videos = artist_section_with(
            &db,
            &cache,
            &crypto,
            &mock,
            "u1",
            Some(&tok_for("Videos")),
            None,
            Lane::Foreground,
        )
        .await
        .unwrap();
        assert!(videos.body.shelves[0]
            .items
            .iter()
            .all(|i| matches!(i, MusicItem::Video(t) if t.is_video)));
        let next_c = videos
            .body
            .next_cursor
            .clone()
            .expect("video continuation cursor");
        let videos_rt: MusicShelfPage = roundtrip_catalog(videos).await;
        assert!(matches!(videos_rt.shelves[0].items[0], MusicItem::Video(_)));

        let videos_page2 = artist_section_with(
            &db,
            &cache,
            &crypto,
            &mock,
            "u1",
            None,
            Some(&next_c),
            Lane::Foreground,
        )
        .await
        .unwrap();
        assert!(matches!(
            videos_page2.body.shelves[0].items[0],
            MusicItem::Video(ref t) if t.is_video
        ));

        // Live performances -> Video
        let live = artist_section_with(
            &db,
            &cache,
            &crypto,
            &mock,
            "u1",
            Some(&tok_for("Live performances")),
            None,
            Lane::Foreground,
        )
        .await
        .unwrap();
        assert!(live.body.shelves[0]
            .items
            .iter()
            .all(|i| matches!(i, MusicItem::Video(t) if t.is_video)));
    }
}
