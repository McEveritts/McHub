//! The `/api/hub/tube/*` Axum router.
//!
//! Every handler authenticates through [`TubeAuthUser`] (except the cookie-free signed image
//! route), every account / cache SQLite call runs on the blocking pool, and every URL returned
//! to the browser is same-origin (`/api/hub/tube/...`): sealed media streams, the DASH
//! manifest route, caption / HLS proxies and signed image URLs.

use super::archive::{spawn_archive_job, ArchiveRunOptions};
use super::dearrow::{
    apply_branding_to_videos, BrandingGaps, DeArrowBranding, DEARROW_MAX_LOOKUPS,
};
use super::extras::{self, Extras, EXTRAS_BUDGET};
use super::filters::{annotate_watched, filter_search_items, filter_videos, CompiledTubeFilters};
use super::pages::{self, page_key};
use super::party::{normalize_party_code, TubePartyHub};
use super::prefetch::prefetch_handler;
use super::proxy::{
    self, caption_proxy_url, format_stream_url, load_prefs_or_default, map_yt_error,
};
use super::service::{blocking, TubeAuthUser};
use super::signals::is_learning;
use super::sponsorblock::{filter_segments, validate_submission};
use super::warm::warm_start;
use super::{demo, feed, for_you, images, import_review};
use super::{now_unix, proxied_img_url, unix_to_iso, video_thumbnail_url};
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use mchub_models::{
    is_valid_yt_channel_id, is_valid_yt_handle, is_valid_yt_playlist_id, is_valid_yt_video_id,
    SponsorSubmitRequest, SponsorVoteRequest, TubeArchiveJob, TubeArchiveRequest, TubeBranding,
    TubeBrandingResponse, TubeChannelDetail, TubeChannelGroup, TubeChannelGroupRequest,
    TubeChannelSummary, TubeCommentsResponse, TubeCreatePlaylistRequest,
    TubeDeleteAllSubscriptionsResult, TubeExportPayload, TubeFeedHealth, TubeFeedResponse,
    TubeHistoryResponse, TubeImportHistoryRequest, TubeImportResult,
    TubeImportSubscriptionsRequest, TubePartyControlRequest, TubePartyCreateRequest,
    TubePartyRoomState, TubePlaylistDetail, TubePlaylistItemAddRequest,
    TubePlaylistItemReorderRequest, TubePlaylistKind, TubePlaylistSummary, TubePrefs,
    TubePrefsEnvelope, TubeProgressRequest, TubeRemotePlaylistDetail, TubeRemotePlaylistSummary,
    TubeResolveResponse, TubeSearchItem, TubeSearchResponse, TubeSegmentsResponse,
    TubeSubscribeRequest, TubeSubscriptionBulkRequest, TubeSubscriptionBulkResult,
    TubeSubscriptionItem, TubeSubscriptionRestoreRequest, TubeSubscriptionRestoreResult,
    TubeSubscriptionSnapshot, TubeSuggestionsResponse, TubeUpdatePlaylistRequest, TubeVideoKind,
    TubeVideoSummary, TubeWatchHistoryItem, TubeWatchResponse, WsServerEvent, TUBE_MAX_PREFS_BYTES,
    TUBE_MAX_SUBSCRIPTIONS,
};
use mchub_youtube::innertube::browse::{resolve_url_locally, LocalResolve};
use mchub_youtube::{ExtractedWatch, Lane, MpdTextTrack, YouTubeError};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tower_http::compression::predicate::SizeAbove;
use tower_http::compression::CompressionLayer;
use tower_http::CompressionLevel;

type AppStateRef = State<Arc<AppState>>;

/// Feed page size.
pub const FEED_PAGE_SIZE: usize = 30;
/// Search backfills filtered pages (up to [`SEARCH_MAX_CONTINUATIONS`]) below this many items.
pub const SEARCH_MIN_ITEMS: usize = 12;
pub const SEARCH_MAX_CONTINUATIONS: usize = 2;
/// Largest accepted `POST /progress` body (beacons are tiny).
pub const MAX_PROGRESS_BODY_BYTES: usize = 16 * 1024;
const MAX_QUERY_CHARS: usize = 200;
const MAX_CURSOR_CHARS: usize = 8 * 1024;
const MAX_URL_CHARS: usize = 2_048;
const COMPRESS_FROM_BYTES: u64 = 1_024;
/// How long `GET /branding` waits for lookups that are still running.
const BRANDING_WAIT: Duration = Duration::from_secs(8);

/// Builds the `/api/hub/tube` router (nested under `/api/hub`).
pub fn api_router() -> Router<Arc<AppState>> {
    Router::new()
        .merge(super::live::router())
        .merge(super::hls::router())
        .route("/watch/{video_id}", get(watch_handler))
        .route("/play/{video_id}", get(play_handler))
        .route("/prefetch/{video_id}", post(prefetch_handler))
        .route("/watch/{video_id}/manifest.mpd", get(manifest_handler))
        .route("/s/{sealed}", get(proxy::stream_format_handler))
        .route("/captions/{video_id}/{lang}", get(proxy::captions_handler))
        .route("/img/{kind}/{id}", get(images::image_handler))
        .route("/demo-media/{video_id}", get(proxy::demo_media_handler))
        .route(
            "/demo-media/{video_id}/{asset}",
            get(proxy::demo_media_asset_handler),
        )
        .merge(page_router())
}

/// What the pages around the video are made of. All of it is JSON, and lists shrink to a fifth.
fn page_router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/branding", get(branding_handler))
        .route("/comments/{video_id}", get(comments_handler))
        .route("/search", get(search_handler))
        .route("/suggestions", get(suggestions_handler))
        .route("/channel/{id_or_handle}", get(channel_handler))
        .route("/playlist/{playlist_id}", get(remote_playlist_handler))
        .route("/resolve", get(resolve_handler))
        .route("/feed", get(feed_handler))
        .route("/feed/refresh", post(feed_refresh_handler))
        .route("/for-you", get(for_you::for_you_handler))
        .route("/for-you/popular", get(for_you::popular_handler))
        .route("/for-you/signals", post(for_you::signals_handler))
        .route(
            "/for-you/taste",
            get(for_you::taste_handler).delete(for_you::reset_taste_handler),
        )
        .route(
            "/subscriptions",
            get(list_subscriptions_handler).delete(delete_all_subscriptions_handler),
        )
        .route(
            "/subscriptions/snapshot",
            get(subscriptions_snapshot_handler),
        )
        .route("/subscriptions/bulk", post(bulk_subscriptions_handler))
        .route(
            "/subscriptions/restore",
            post(restore_subscriptions_handler),
        )
        .route(
            "/subscriptions/{channel_id}",
            put(subscribe_handler).delete(unsubscribe_handler),
        )
        .route(
            "/groups",
            get(list_groups_handler).post(create_group_handler),
        )
        .route(
            "/groups/{group_id}",
            put(update_group_handler).delete(delete_group_handler),
        )
        .route(
            "/history",
            get(list_history_handler).delete(clear_history_handler),
        )
        .route("/history/pause", post(pause_history_handler))
        .route("/history/{video_id}", delete(delete_history_item_handler))
        .route("/progress", post(progress_handler))
        .route(
            "/playlists",
            get(list_playlists_handler).post(create_playlist_handler),
        )
        .route(
            "/playlists/builtin/{kind}/toggle",
            post(toggle_builtin_playlist_handler),
        )
        .route(
            "/playlists/{playlist_id}",
            get(get_playlist_handler)
                .patch(update_playlist_handler)
                .delete(delete_playlist_handler),
        )
        .route(
            "/playlists/{playlist_id}/items",
            post(add_playlist_item_handler),
        )
        .route(
            "/playlists/{playlist_id}/items/{video_id}",
            delete(remove_playlist_item_handler),
        )
        .route(
            "/playlists/{playlist_id}/reorder",
            post(reorder_playlist_handler),
        )
        .route(
            "/remote-playlists",
            get(list_remote_playlists_handler).post(save_remote_playlist_handler),
        )
        .route(
            "/remote-playlists/{playlist_id}",
            delete(remove_remote_playlist_handler),
        )
        .route("/prefs", get(get_prefs_handler).put(put_prefs_handler))
        .route("/import/subscriptions", post(import_subscriptions_handler))
        .route("/import/history", post(import_history_handler))
        .route(
            "/import/review",
            get(import_review::get_handler)
                .put(import_review::create_handler)
                .delete(import_review::discard_handler),
        )
        .route("/import/review/status", get(import_review::status_handler))
        .route(
            "/import/review/selection",
            post(import_review::selection_handler),
        )
        .route("/import/review/commit", post(import_review::commit_handler))
        .route("/export", get(export_handler))
        .route("/segments/{video_id}", get(segments_handler))
        .route("/sponsorblock/vote", post(sponsorblock_vote_handler))
        .route("/sponsorblock/submit", post(sponsorblock_submit_handler))
        .route(
            "/parties",
            get(list_parties_handler).post(create_party_handler),
        )
        .route("/parties/{code}", get(get_party_handler))
        .route("/parties/{code}/join", post(join_party_handler))
        .route("/parties/{code}/leave", post(leave_party_handler))
        .route("/parties/{code}/control", post(control_party_handler))
        .route(
            "/archive",
            get(list_archive_handler).post(create_archive_handler),
        )
        .route("/archive/{job_id}", get(get_archive_handler))
        .layer(
            CompressionLayer::new()
                .quality(CompressionLevel::Fastest)
                .compress_when(SizeAbove::new(COMPRESS_FROM_BYTES)),
        )
}

// =============================================================================================
// Shared helpers
// =============================================================================================

pub(super) fn require_video_id(video_id: &str) -> ApiResult<()> {
    if is_valid_yt_video_id(video_id) {
        Ok(())
    } else {
        Err(ApiError::BadRequest("Invalid YouTube video id".into()))
    }
}

fn require_channel_id(channel_id: &str) -> ApiResult<()> {
    if is_valid_yt_channel_id(channel_id) {
        Ok(())
    } else {
        Err(ApiError::BadRequest("Invalid YouTube channel id".into()))
    }
}

fn require_playlist_id(playlist_id: &str) -> ApiResult<()> {
    if is_valid_yt_playlist_id(playlist_id) {
        Ok(())
    } else {
        Err(ApiError::BadRequest("Invalid YouTube playlist id".into()))
    }
}

fn clean_cursor(cursor: Option<String>) -> ApiResult<Option<String>> {
    match cursor
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty())
    {
        Some(c) if c.len() > MAX_CURSOR_CHARS => Err(ApiError::BadRequest("Invalid cursor".into())),
        other => Ok(other),
    }
}

fn is_truthy(raw: Option<&str>) -> bool {
    raw.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn private_prefs(mut env: TubePrefsEnvelope) -> TubePrefsEnvelope {
    env.prefs.sponsorblock.user_id = None;
    env
}

fn compiled_filters(prefs: &TubePrefs) -> CompiledTubeFilters {
    CompiledTubeFilters::compile(&prefs.filters).unwrap_or_default()
}

fn sign_video(crypto: &crate::crypto::Crypto, video: &mut TubeVideoSummary) {
    if is_valid_yt_video_id(&video.video_id) {
        video.thumbnail_url = video_thumbnail_url(crypto, &video.video_id);
    } else {
        video.thumbnail_url = proxied_img_url(crypto, &video.thumbnail_url).unwrap_or_default();
    }
    video.channel_avatar_url = video
        .channel_avatar_url
        .as_deref()
        .and_then(|u| proxied_img_url(crypto, u));
    video.dearrow_thumbnail_url = video
        .dearrow_thumbnail_url
        .as_deref()
        .and_then(|u| proxied_img_url(crypto, u));
}

fn sign_channel(crypto: &crate::crypto::Crypto, channel: &mut TubeChannelSummary) {
    channel.avatar_url = channel
        .avatar_url
        .as_deref()
        .and_then(|u| proxied_img_url(crypto, u));
}

fn sign_subscription(crypto: &crate::crypto::Crypto, item: &mut TubeSubscriptionItem) {
    item.avatar_url = item
        .avatar_url
        .as_deref()
        .and_then(|u| proxied_img_url(crypto, u));
}

pub(super) fn broadcast_subscriptions_changed(state: &AppState, user_id: &str) {
    state
        .chat
        .send_to_user(user_id, WsServerEvent::TubeSubscriptionsChanged);
}

fn sign_remote_playlist(crypto: &crate::crypto::Crypto, playlist: &mut TubeRemotePlaylistSummary) {
    playlist.thumbnail_url = playlist
        .thumbnail_url
        .as_deref()
        .and_then(|u| proxied_img_url(crypto, u));
}

fn sign_search_item(crypto: &crate::crypto::Crypto, item: &mut TubeSearchItem) {
    match item {
        TubeSearchItem::Video(v) => sign_video(crypto, v),
        TubeSearchItem::Channel(c) => sign_channel(crypto, c),
        TubeSearchItem::Playlist(p) => sign_remote_playlist(crypto, p),
    }
}

fn sign_local_playlist(crypto: &crate::crypto::Crypto, playlist: &mut TubePlaylistSummary) {
    playlist.cover_thumbnail_url = match playlist.cover_video_id.as_deref() {
        Some(vid) if is_valid_yt_video_id(vid) => Some(video_thumbnail_url(crypto, vid)),
        _ => playlist
            .cover_thumbnail_url
            .as_deref()
            .and_then(|u| proxied_img_url(crypto, u)),
    };
}

fn sign_local_playlist_detail(crypto: &crate::crypto::Crypto, detail: &mut TubePlaylistDetail) {
    sign_local_playlist(crypto, &mut detail.playlist);
    for item in &mut detail.items {
        if is_valid_yt_video_id(&item.video_id) {
            item.thumbnail_url = video_thumbnail_url(crypto, &item.video_id);
        }
    }
}

/// Has the community titles a list lacks looked up in the background. Returns the videos the page
/// may ask `GET /branding` for in a moment.
fn look_up_branding(state: &AppState, gaps: BrandingGaps) -> HashSet<String> {
    if state.config.demo_mode || gaps.is_empty() {
        return HashSet::new();
    }
    let mut ids = gaps.missing;
    ids.truncate(DEARROW_MAX_LOOKUPS);
    let pending = ids.iter().cloned().collect();
    ids.extend(gaps.stale);
    match state.tube.branding.look_up(ids, &state.tube.cache) {
        Some(_running) => pending,
        None => HashSet::new(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ListMode {
    /// Watched annotation + DeArrow + the viewer's content filters.
    Filter,
    /// Watched annotation + DeArrow only (pages the user navigated to explicitly).
    AnnotateOnly,
}

/// Branding, watched marks and filters for a video list. Returns `(kept, filtered_out)`.
pub(super) async fn postprocess_videos(
    state: &Arc<AppState>,
    user_id: &str,
    prefs: &TubePrefs,
    videos: Vec<TubeVideoSummary>,
    mode: ListMode,
) -> ApiResult<(Vec<TubeVideoSummary>, usize)> {
    if videos.is_empty() {
        return Ok((videos, 0));
    }
    let ids: Vec<String> = videos.iter().map(|v| v.video_id.clone()).collect();
    let st = Arc::clone(state);
    let uid = user_id.to_string();
    let prefs = prefs.clone();
    let ((mut videos, removed), gaps) = blocking(move || {
        let mut videos = videos;
        let watched = st.tube.account.get_watched_map(&uid, &ids)?;
        let gaps = apply_branding_to_videos(&mut videos, &prefs.dearrow, &st.tube.cache)?;
        for v in &mut videos {
            v.dearrow_thumbnail_url = v
                .dearrow_thumbnail_url
                .as_deref()
                .and_then(|u| proxied_img_url(&st.crypto, u));
        }
        let list = match mode {
            ListMode::Filter => filter_videos(videos, &watched, &compiled_filters(&prefs)),
            ListMode::AnnotateOnly => {
                for v in &mut videos {
                    annotate_watched(v, watched.get(&v.video_id));
                }
                (videos, 0)
            }
        };
        Ok((list, gaps))
    })
    .await?;
    let pending = look_up_branding(state, gaps);
    for v in &mut videos {
        v.branding_pending = pending.contains(&v.video_id);
    }
    Ok((videos, removed))
}

/// Branding, watched marks and filters for search results.
async fn postprocess_search_items(
    state: &Arc<AppState>,
    user_id: &str,
    prefs: &TubePrefs,
    items: Vec<TubeSearchItem>,
) -> ApiResult<(Vec<TubeSearchItem>, usize)> {
    if items.is_empty() {
        return Ok((items, 0));
    }
    let ids: Vec<String> = items
        .iter()
        .filter_map(|item| match item {
            TubeSearchItem::Video(v) => Some(v.video_id.clone()),
            _ => None,
        })
        .collect();
    let st = Arc::clone(state);
    let uid = user_id.to_string();
    let prefs = prefs.clone();
    let ((mut items, removed), gaps) = blocking(move || {
        let mut items = items;
        let watched = st.tube.account.get_watched_map(&uid, &ids)?;
        if items
            .iter()
            .any(|item| matches!(item, TubeSearchItem::Channel(_)))
        {
            let sub_ids: std::collections::HashSet<String> = st
                .tube
                .account
                .list_subscribed_channel_ids(&uid)?
                .into_iter()
                .collect();
            for item in &mut items {
                if let TubeSearchItem::Channel(ch) = item {
                    ch.subscribed = sub_ids.contains(&ch.channel_id);
                }
            }
        }
        let mut videos: Vec<TubeVideoSummary> = items
            .iter()
            .filter_map(|item| match item {
                TubeSearchItem::Video(v) => Some(v.clone()),
                _ => None,
            })
            .collect();
        let gaps = apply_branding_to_videos(&mut videos, &prefs.dearrow, &st.tube.cache)?;
        let mut branded = videos.into_iter();
        for item in &mut items {
            if let TubeSearchItem::Video(v) = item {
                if let Some(b) = branded.next() {
                    v.dearrow_title = b.dearrow_title;
                    v.dearrow_thumbnail_url = b
                        .dearrow_thumbnail_url
                        .as_deref()
                        .and_then(|u| proxied_img_url(&st.crypto, u));
                }
            }
        }
        let list = filter_search_items(items, &watched, &compiled_filters(&prefs));
        Ok((list, gaps))
    })
    .await?;
    let pending = look_up_branding(state, gaps);
    for item in &mut items {
        if let TubeSearchItem::Video(v) = item {
            v.branding_pending = pending.contains(&v.video_id);
        }
    }
    Ok((items, removed))
}

#[derive(Debug, Default, Deserialize)]
struct BrandingQuery {
    #[serde(default)]
    ids: Option<String>,
}

/// `GET /branding?ids=a,b,c`: community titles and thumbnails of videos a list called pending.
/// Answers once their lookups are through, or with what is there after [`BRANDING_WAIT`].
async fn branding_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Query(query): Query<BrandingQuery>,
) -> ApiResult<Json<TubeBrandingResponse>> {
    let mut videos = Vec::new();
    for id in query.ids.as_deref().unwrap_or_default().split(',') {
        require_video_id(id)?;
        if videos.len() == DEARROW_MAX_LOOKUPS {
            return Err(ApiError::BadRequest("Too many videos".into()));
        }
        videos.push(TubeVideoSummary {
            video_id: id.to_string(),
            ..Default::default()
        });
    }
    if let Err(retry) = state.tube.branding_limiter.check_and_record(&auth.user_id) {
        return Err(ApiError::TooManyRequests(format!(
            "Too many lookups; try again in {retry}s"
        )));
    }
    let prefs = load_prefs_or_default(&state, &auth.user_id).await;
    let known = |mut videos: Vec<TubeVideoSummary>| {
        let st = Arc::clone(&state);
        let wanted = prefs.dearrow.clone();
        blocking(move || {
            let gaps = apply_branding_to_videos(&mut videos, &wanted, &st.tube.cache)?;
            Ok((videos, gaps.missing))
        })
    };
    let (mut videos, missing) = known(videos).await?;
    if !missing.is_empty() && !state.config.demo_mode {
        if let Some(lookup) = state.tube.branding.look_up(missing, &state.tube.cache) {
            // Too late or not, whatever has been stored by then is worth showing.
            let _ = tokio::time::timeout(BRANDING_WAIT, lookup).await;
            videos = known(videos).await?.0;
        }
    }
    let filters = compiled_filters(&prefs);
    let items = videos
        .into_iter()
        .filter(|v| v.dearrow_title.is_some() || v.dearrow_thumbnail_url.is_some())
        .map(|v| TubeBranding {
            filtered: v
                .dearrow_title
                .as_deref()
                .is_some_and(|title| filters.hides_title(title)),
            thumbnail_url: v
                .dearrow_thumbnail_url
                .as_deref()
                .and_then(|u| proxied_img_url(&state.crypto, u)),
            title: v.dearrow_title,
            video_id: v.video_id,
        })
        .collect();
    Ok(Json(TubeBrandingResponse { items }))
}

// =============================================================================================
// Watch
// =============================================================================================

#[derive(Debug, Default, Deserialize)]
struct WatchQuery {
    #[serde(default)]
    refresh: Option<String>,
    /// Opened by autoplay or a party, not picked by this person.
    #[serde(default)]
    auto: Option<String>,
}

/// `/api/hub/tube/watch/{video_id}/manifest.mpd`.
pub fn manifest_url(video_id: &str) -> String {
    format!("/api/hub/tube/watch/{video_id}/manifest.mpd")
}

/// Counts a video that has to be extracted against what one person may have extracted. Without
/// it somebody could queue up so many that everybody else waits behind them.
pub(super) fn admit_extraction(
    state: &AppState,
    user_id: &str,
    video_id: &str,
    refresh: bool,
) -> ApiResult<()> {
    let tube = &state.tube;
    if !refresh && !tube.engine.needs_extraction(video_id) {
        return Ok(());
    }
    let counted = tube.extraction_limiter.check_and_record(user_id);
    counted.map_err(|secs| ApiError::RetryAfter {
        secs,
        message: format!("Too many videos; try again in {secs}s"),
    })
}

async fn watch_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Path(video_id): Path<String>,
    Query(query): Query<WatchQuery>,
) -> ApiResult<Json<TubeWatchResponse>> {
    require_video_id(&video_id)?;
    let prefs = load_prefs_or_default(&state, &auth.user_id).await;
    let refresh = is_truthy(query.refresh.as_deref());
    let opened = for_you::Opened {
        chosen: !is_truthy(query.auto.as_deref()),
        forgets: state.tube.for_you.forgets(&auth.user_id),
    };
    let (mut resp, tags, lookups) = if state.config.demo_mode {
        (
            demo_watch_response(&state, &prefs, &video_id)?,
            Vec::new(),
            None,
        )
    } else {
        admit_extraction(&state, &auth.user_id, &video_id, refresh)?;
        // Begun together with the extraction, so usually through by the time it is.
        let lookups = extras::look_up(&state, &video_id, &prefs);
        let engine = &state.tube.engine;
        let watch = engine
            .extract_watch(&video_id, refresh)
            .await
            .map_err(map_yt_error)?;
        (
            same_origin_response(&state, &auth.user_id, &watch),
            watch.player.keywords.clone(),
            Some((lookups, watch.player.duration_secs())),
        )
    };
    // A refresh renews expired stream links for a video that is already open.
    if is_learning(&prefs) && !refresh {
        for_you::remember_opened(&state, &auth.user_id, opened, &resp, tags);
    }

    let related = std::mem::take(&mut resp.related);
    let extras = async {
        match lookups {
            Some((lookups, duration)) => Some((lookups.within(EXTRAS_BUDGET).await, duration)),
            None => None,
        }
    };
    let (related, page, extras) = tokio::join!(
        related_for(&state, &auth.user_id, &prefs, related),
        page_state(&state, &auth.user_id, &video_id, &resp.video.channel_id),
        extras,
    );
    (resp.related, resp.up_next_id) = related?;
    let page = page?;
    resp.resume_secs = resume_secs(&prefs, page.watch_state.as_ref());
    resp.subscribed = page.subscribed;
    (resp.in_watch_later, resp.liked, resp.playlist_ids) = page.membership;
    if let Some((extras, duration)) = extras {
        let sponsor = extras.sponsor_lookup(&prefs, duration);
        resp.sponsor_segments = sponsor.segments;
        resp.ssai_suspected = sponsor.ssai_suspected;
        resp.dislike_count = extras.dislikes;
        resp.extras_pending = extras.pending;
        if let Some(branding) = extras.branding {
            extras::brand(&mut resp.video, branding, &prefs, &state.crypto);
        }
    }
    Ok(Json(resp))
}

/// Related videos with same-origin images, DeArrow, watched marks, filters and this viewer's
/// order, and the one to autoplay next.
async fn related_for(
    state: &Arc<AppState>,
    user_id: &str,
    prefs: &TubePrefs,
    related: Vec<TubeVideoSummary>,
) -> ApiResult<(Vec<TubeVideoSummary>, Option<String>)> {
    let (related, _) = postprocess_videos(state, user_id, prefs, related, ListMode::Filter).await?;
    Ok(if prefs.personalize {
        for_you::personalize_related(state, user_id, related).await
    } else {
        (related, None)
    })
}

/// What a viewer has to do with a video.
struct PageState {
    watch_state: Option<TubeWatchHistoryItem>,
    subscribed: bool,
    /// In "Watch later", liked, and the playlists it is in.
    membership: (bool, bool, Vec<String>),
}

async fn page_state(
    state: &Arc<AppState>,
    user_id: &str,
    video_id: &str,
    channel_id: &str,
) -> ApiResult<PageState> {
    let st = Arc::clone(state);
    let [uid, vid, channel_id] = [user_id, video_id, channel_id].map(str::to_string);
    blocking(move || {
        let account = &st.tube.account;
        Ok(PageState {
            watch_state: account.get_watch_state(&uid, &vid)?,
            subscribed: is_valid_yt_channel_id(&channel_id)
                && account.is_subscribed(&uid, &channel_id)?,
            membership: account.video_membership(&uid, &vid)?,
        })
    })
    .await
}

fn resume_secs(prefs: &TubePrefs, watch_state: Option<&TubeWatchHistoryItem>) -> Option<f64> {
    watch_state
        .filter(|w| prefs.resume_enabled && !w.completed && w.position_secs >= 5.0)
        .map(|w| w.position_secs)
}

fn demo_watch_response(
    state: &AppState,
    prefs: &TubePrefs,
    video_id: &str,
) -> ApiResult<TubeWatchResponse> {
    let mut resp = demo::demo_watch(&state.crypto, video_id)
        .ok_or_else(|| ApiError::NotFound("Video not found".into()))?;
    let sb = if prefs.sponsorblock.enabled {
        filter_segments(
            &resp.sponsor_segments,
            &prefs.sponsorblock,
            demo::DEMO_MEDIA_DURATION_SECS,
        )
    } else {
        Default::default()
    };
    resp.sponsor_segments = sb.segments;
    resp.ssai_suspected = sb.ssai_suspected;
    if prefs.dearrow.titles {
        resp.video.dearrow_title = demo::demo_dearrow_title(video_id).map(str::to_string);
    }
    if !prefs.dearrow.return_dislikes {
        resp.dislike_count = None;
    }
    Ok(resp)
}

/// The extraction as a response whose every URL (media, captions, images) is ours.
fn same_origin_response(
    state: &AppState,
    user_id: &str,
    watch: &ExtractedWatch,
) -> TubeWatchResponse {
    let crypto = &state.crypto;
    let video_id = watch.video_id();
    let client = watch.client_profile.key.as_str();
    let mut resp = watch.to_watch_response();

    resp.mpd_url = if watch.selection.supports_dash() && !watch.player.is_live {
        Some(manifest_url(video_id))
    } else {
        super::live::manifest_url(state, user_id, watch)
    };
    resp.live = super::live::live_info(state, watch);
    if let Some(hls) = watch.player.hls_manifest_url.as_deref() {
        resp.hls_url = super::hls::master_url(crypto, user_id, video_id, hls);
    }
    let sealed = |f: &Option<mchub_youtube::MediaFormat>| {
        f.as_ref()
            .and_then(|f| format_stream_url(crypto, user_id, video_id, client, f))
    };
    resp.progressive_url = sealed(&watch.selection.progressive);
    resp.audio_only_url = sealed(&watch.selection.audio_only_m4a);

    for track in &mut resp.captions {
        track.vtt_url = caption_proxy_url(video_id, &track.lang, track.is_auto);
    }
    if let Some(sb) = resp.storyboard.as_mut() {
        sb.sheet_urls = sb
            .sheet_urls
            .iter()
            .filter_map(|u| proxied_img_url(crypto, u))
            .collect();
    }
    for chapter in &mut resp.chapters {
        chapter.thumbnail_url = chapter
            .thumbnail_url
            .as_deref()
            .and_then(|u| proxied_img_url(crypto, u));
    }
    sign_video(crypto, &mut resp.video);
    for v in &mut resp.related {
        sign_video(crypto, v);
    }
    resp
}

/// Where playback will begin, if the client knows better than the viewer's history.
#[derive(Debug, Default, Deserialize)]
pub(super) struct StartQuery {
    /// Seconds; `0` is the beginning.
    #[serde(default)]
    t: Option<String>,
}

/// What starting a video takes to know about a viewer.
#[derive(Default)]
pub(super) struct Viewer {
    pub prefs: TubePrefs,
    resume_secs: Option<f64>,
    branding: Option<DeArrowBranding>,
}

/// Reads it in one go. Playback does not depend on it, so failures mean defaults.
pub(super) async fn viewer_for(state: &Arc<AppState>, user_id: &str, video_id: &str) -> Viewer {
    let st = Arc::clone(state);
    let [uid, vid] = [user_id, video_id].map(str::to_string);
    blocking(move || {
        let tube = &st.tube;
        let prefs = tube.account.get_prefs(&uid)?.prefs;
        let watch_state = tube.account.get_watch_state(&uid, &vid)?;
        let branding = tube.cache.get_branding(&vid)?;
        Ok(Viewer {
            resume_secs: resume_secs(&prefs, watch_state.as_ref()),
            branding: branding.map(|row| DeArrowBranding {
                title: row.dearrow_title,
                thumbnail_url: row.dearrow_thumbnail_url,
            }),
            prefs,
        })
    })
    .await
    .unwrap_or_default()
}

/// Points this close to either end are not worth resuming at. The web client agrees.
const RESUME_EDGE_SECS: f64 = 10.0;

/// Where the player will start.
pub(super) fn start_position(query: &StartQuery, viewer: &Viewer, duration_secs: f64) -> f64 {
    let known = duration_secs.is_finite() && duration_secs > 0.0;
    let asked = query
        .t
        .as_deref()
        .and_then(|t| t.trim().parse::<f64>().ok());
    if let Some(t) = asked.filter(|t| t.is_finite() && *t >= 0.0) {
        return if known && t >= duration_secs { 0.0 } else { t };
    }
    viewer
        .resume_secs
        .filter(|r| *r > RESUME_EDGE_SECS && !(known && *r >= duration_secs - RESUME_EDGE_SECS))
        .unwrap_or(0.0)
}

/// `GET /play/{video_id}`: what the player needs to start, without the rest of the page. Leaves
/// no trace in the viewer's history: opening a video is recorded by `/watch`.
async fn play_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Path(video_id): Path<String>,
    Query(query): Query<StartQuery>,
) -> ApiResult<Json<TubeWatchResponse>> {
    require_video_id(&video_id)?;
    let viewer = async {
        let viewer = viewer_for(&state, &auth.user_id, &video_id).await;
        let demo = state.config.demo_mode;
        let lookups = (!demo).then(|| extras::look_up(&state, &video_id, &viewer.prefs));
        (viewer, lookups)
    };
    let mut resp;
    let viewer = if state.config.demo_mode {
        let (viewer, _) = viewer.await;
        resp = demo_watch_response(&state, &viewer.prefs, &video_id)?;
        viewer
    } else {
        admit_extraction(&state, &auth.user_id, &video_id, false)?;
        let extraction = state.tube.engine.extract_play(&video_id, Lane::Playback);
        let ((viewer, lookups), watch) = tokio::join!(viewer, extraction);
        let watch = watch.map_err(map_yt_error)?;
        let duration = watch.player.duration_secs();
        let start = start_position(&query, &viewer, duration);
        warm_start(&state, &watch, &viewer.prefs, start);
        resp = same_origin_response(&state, &auth.user_id, &watch);
        if let Some(lookups) = lookups {
            let extras = lookups.within(Duration::ZERO).await;
            let sponsor = extras.sponsor_lookup(&viewer.prefs, duration);
            resp.sponsor_segments = sponsor.segments;
            resp.ssai_suspected = sponsor.ssai_suspected;
            resp.extras_pending = extras.pending;
        }
        if let Some(branding) = viewer.branding.clone() {
            extras::brand(&mut resp.video, branding, &viewer.prefs, &state.crypto);
        }
        viewer
    };
    resp.resume_secs = viewer.resume_secs;
    resp.related = Vec::new();
    resp.partial = true;
    Ok(Json(resp))
}

async fn manifest_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Path(video_id): Path<String>,
) -> ApiResult<Response> {
    require_video_id(&video_id)?;
    if state.config.demo_mode {
        return Err(ApiError::NotFound(
            "Demo videos play progressively; no DASH manifest".into(),
        ));
    }
    admit_extraction(&state, &auth.user_id, &video_id, false)?;
    let mut watch = state
        .tube
        .engine
        .extract_play(&video_id, Lane::Playback)
        .await
        .map_err(map_yt_error)?;
    let crypto = &state.crypto;
    let client = watch.client_profile.key.clone();
    let mut sealed: HashMap<(u32, String), String> = HashMap::new();
    for format in watch
        .selection
        .video
        .iter()
        .chain(watch.selection.audio.iter())
    {
        if let Some(url) = format_stream_url(crypto, &auth.user_id, &video_id, &client, format) {
            sealed.insert((format.itag, format.xtags_hash()), url);
        }
    }
    let sealable = |f: &mchub_youtube::MediaFormat| sealed.contains_key(&(f.itag, f.xtags_hash()));
    let selection = &watch.selection;
    if !selection.video.iter().chain(&selection.audio).all(sealable) {
        // Copies the shared watch, which is why it is not done for the usual case.
        let selection = &mut Arc::make_mut(&mut watch).selection;
        selection.video.retain(sealable);
        selection.audio.retain(sealable);
    }
    let prefs = load_prefs_or_default(&state, &auth.user_id).await;
    let filtered_captions: Vec<_> = watch
        .player
        .captions
        .iter()
        .filter(|c| prefs.captions_allow_auto || !c.is_auto)
        .cloned()
        .collect();
    let tracks = MpdTextTrack::from_captions(&filtered_captions, |c| {
        caption_proxy_url(&video_id, &c.lang, c.is_auto)
    });
    let mpd = watch
        .dash_mpd(&tracks, |f| {
            sealed
                .get(&(f.itag, f.xtags_hash()))
                .cloned()
                .unwrap_or_default()
        })
        .ok_or_else(|| ApiError::NotFound("No DASH manifest is available for this video".into()))?;
    let mut resp = (StatusCode::OK, mpd).into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/dash+xml"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    Ok(resp)
}

// =============================================================================================
// Comments / search / suggestions / channel / playlist / resolve
// =============================================================================================

#[derive(Debug, Default, Deserialize)]
struct CursorQuery {
    #[serde(default)]
    cursor: Option<String>,
}

async fn comments_handler(
    State(state): AppStateRef,
    _auth: TubeAuthUser,
    Path(video_id): Path<String>,
    Query(query): Query<CursorQuery>,
) -> ApiResult<Json<TubeCommentsResponse>> {
    require_video_id(&video_id)?;
    let cursor = clean_cursor(query.cursor)?;
    if state.config.demo_mode {
        let mut page = demo::demo_comments(&video_id)
            .ok_or_else(|| ApiError::NotFound("Comments are unavailable".into()))?;
        if cursor.is_some() {
            page.comments.clear();
            page.next_cursor = None;
        }
        return Ok(Json(page));
    }
    let key = page_key(&[&video_id, cursor.as_deref().unwrap_or_default()]);
    let engine = state.tube.engine.clone();
    let load = async move { engine.comments(&video_id, cursor.as_deref()).await };
    let comments = &state.tube.pages.comments;
    let mut page = (*comments
        .get(&key, pages::COMMENTS_FRESH, load)
        .await
        .map_err(map_yt_error)?)
    .clone();
    for c in &mut page.comments {
        c.author_avatar_url = c
            .author_avatar_url
            .as_deref()
            .and_then(|u| proxied_img_url(&state.crypto, u));
    }
    Ok(Json(page))
}

#[derive(Debug, Default, Deserialize)]
struct SearchQuery {
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    filter: Option<String>,
    #[serde(default)]
    cursor: Option<String>,
}

async fn search_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Query(query): Query<SearchQuery>,
) -> ApiResult<Json<TubeSearchResponse>> {
    let q = query.q.as_deref().unwrap_or_default().trim().to_string();
    if q.is_empty() || q.chars().count() > MAX_QUERY_CHARS {
        return Err(ApiError::BadRequest(
            "Search query must be 1-200 characters".into(),
        ));
    }
    let filter = query
        .filter
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_string();
    let cursor = clean_cursor(query.cursor)?;
    let key =
        |cursor: Option<&str>| page_key(&[&auth.user_id, &filter, cursor.unwrap_or_default(), &q]);
    // Going back to a search asks YouTube nothing, so it does not count.
    let search = &state.tube.pages.search;
    if !search.has(&key(cursor.as_deref()), pages::SEARCH_FRESH) {
        if let Err(retry) = state.tube.search_limiter.check_and_record(&auth.user_id) {
            return Err(ApiError::TooManyRequests(format!(
                "Too many searches; try again in {retry}s"
            )));
        }
    }
    let prefs = load_prefs_or_default(&state, &auth.user_id).await;
    if state.config.demo_mode {
        let mut resp = demo::demo_search(&state.crypto, &q, &filter);
        if cursor.is_some() {
            resp.items.clear();
            resp.next_cursor = None;
        }
        let (items, removed) =
            postprocess_search_items(&state, &auth.user_id, &prefs, resp.items).await?;
        resp.items = items;
        resp.filtered_out = removed;
        return Ok(Json(resp));
    }

    let page = |cursor: Option<String>| {
        let engine = state.tube.engine.clone();
        let (q, filter) = (q.clone(), filter.clone());
        let key = key(cursor.as_deref());
        async move {
            let load = async move { engine.search(&q, &filter, cursor.as_deref()).await };
            let found = search.get(&key, pages::SEARCH_FRESH, load).await?;
            Ok::<TubeSearchResponse, YouTubeError>((*found).clone())
        }
    };
    let mut resp = page(cursor).await.map_err(map_yt_error)?;
    for item in &mut resp.items {
        sign_search_item(&state.crypto, item);
    }
    let (mut items, mut removed) = postprocess_search_items(
        &state,
        &auth.user_id,
        &prefs,
        std::mem::take(&mut resp.items),
    )
    .await?;
    let mut continuations = 0;
    while items.len() < SEARCH_MIN_ITEMS && removed > 0 && continuations < SEARCH_MAX_CONTINUATIONS
    {
        let Some(next) = resp.next_cursor.clone() else {
            break;
        };
        continuations += 1;
        let Ok(mut more) = page(Some(next)).await else {
            break;
        };
        for item in &mut more.items {
            sign_search_item(&state.crypto, item);
        }
        let (kept, more_removed) =
            postprocess_search_items(&state, &auth.user_id, &prefs, more.items).await?;
        let seen: HashSet<String> = items.iter().map(search_item_key).collect();
        items.extend(
            kept.into_iter()
                .filter(|item| !seen.contains(&search_item_key(item))),
        );
        removed += more_removed;
        resp.next_cursor = more.next_cursor;
    }
    resp.items = items;
    resp.filtered_out = removed;
    Ok(Json(resp))
}

fn search_item_key(item: &TubeSearchItem) -> String {
    match item {
        TubeSearchItem::Video(v) => format!("v:{}", v.video_id),
        TubeSearchItem::Channel(c) => format!("c:{}", c.channel_id),
        TubeSearchItem::Playlist(p) => format!("p:{}", p.playlist_id),
    }
}

#[derive(Debug, Default, Deserialize)]
struct SuggestionsQuery {
    #[serde(default)]
    q: Option<String>,
}

async fn suggestions_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Query(query): Query<SuggestionsQuery>,
) -> ApiResult<Json<TubeSuggestionsResponse>> {
    let q = query.q.as_deref().unwrap_or_default().trim().to_string();
    if q.is_empty() || q.chars().count() > MAX_QUERY_CHARS {
        return Ok(Json(TubeSuggestionsResponse {
            query: q,
            suggestions: Vec::new(),
        }));
    }
    if state.config.demo_mode {
        return Ok(Json(demo::demo_suggestions(&q)));
    }
    let key = page_key(&[&auth.user_id, &q]);
    let engine = state.tube.engine.clone();
    let text = q.clone();
    let load = async move {
        let found = engine.suggestions(&text).await?;
        // The engine also answers with nothing when it is busy: not worth remembering.
        if found.is_empty() {
            return Err(YouTubeError::NotFound("no suggestions".into()));
        }
        Ok(found)
    };
    let suggestions = &state.tube.pages.suggestions;
    let suggestions = match suggestions.get(&key, pages::SUGGESTIONS_FRESH, load).await {
        Ok(found) => (*found).clone(),
        Err(YouTubeError::NotFound(_)) => Vec::new(),
        Err(err) => return Err(map_yt_error(err)),
    };
    Ok(Json(TubeSuggestionsResponse {
        query: q,
        suggestions,
    }))
}

#[derive(Debug, Default, Deserialize)]
struct ChannelQuery {
    #[serde(default)]
    tab: Option<String>,
    #[serde(default)]
    cursor: Option<String>,
}

async fn channel_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Path(id_or_handle): Path<String>,
    Query(query): Query<ChannelQuery>,
) -> ApiResult<Json<TubeChannelDetail>> {
    let raw = id_or_handle.trim().to_string();
    let handle = if raw.starts_with('@') {
        raw.clone()
    } else {
        format!("@{raw}")
    };
    if !is_valid_yt_channel_id(&raw) && !is_valid_yt_handle(&handle) {
        return Err(ApiError::BadRequest("Invalid channel id or handle".into()));
    }
    let tab = query
        .tab
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or("videos")
        .to_ascii_lowercase();
    let cursor = clean_cursor(query.cursor)?;
    let prefs = load_prefs_or_default(&state, &auth.user_id).await;

    let mut detail = if state.config.demo_mode {
        let channel_id = if is_valid_yt_channel_id(&raw) {
            raw.clone()
        } else {
            demo::demo_channel_by_handle(&state.crypto, &handle)
                .map(|c| c.channel_id)
                .ok_or_else(|| ApiError::NotFound("Channel not found".into()))?
        };
        let mut detail = demo::demo_channel_detail(&state.crypto, &channel_id, &tab)
            .ok_or_else(|| ApiError::NotFound("Channel not found".into()))?;
        if cursor.is_some() {
            detail.videos.clear();
            detail.playlists.clear();
            detail.next_cursor = None;
        }
        detail
    } else {
        let lookup = if is_valid_yt_channel_id(&raw) {
            raw.clone()
        } else {
            handle.clone()
        };
        let key = page_key(&[&lookup, &tab, cursor.as_deref().unwrap_or_default()]);
        let fresh = match tab.as_str() {
            "streams" => pages::CHANNEL_LIVE_FRESH,
            _ => pages::CHANNEL_FRESH,
        };
        let st = Arc::clone(&state);
        let load = async move {
            let engine = &st.tube.engine;
            let detail = engine.channel(&lookup, &tab, cursor.as_deref()).await?;
            if cursor.is_none() {
                keep_channel_meta(&st, &detail.channel);
            }
            Ok(detail)
        };
        let channels = &state.tube.pages.channels;
        let found = channels.get(&key, fresh, load).await;
        let mut detail = (*found.map_err(map_yt_error)?).clone();
        let crypto = &state.crypto;
        sign_channel(crypto, &mut detail.channel);
        detail.banner_url = detail
            .banner_url
            .as_deref()
            .and_then(|u| proxied_img_url(crypto, u));
        for v in &mut detail.videos {
            sign_video(crypto, v);
        }
        for p in &mut detail.playlists {
            sign_remote_playlist(crypto, p);
        }
        detail
    };

    let videos = std::mem::take(&mut detail.videos);
    let (videos, _) = postprocess_videos(
        &state,
        &auth.user_id,
        &prefs,
        videos,
        ListMode::AnnotateOnly,
    )
    .await?;
    detail.videos = videos;
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let channel_id = detail.channel.channel_id.clone();
    detail.channel.subscribed = blocking(move || {
        if is_valid_yt_channel_id(&channel_id) {
            st.tube.account.is_subscribed(&uid, &channel_id)
        } else {
            Ok(false)
        }
    })
    .await?;
    Ok(Json(detail))
}

/// Keeps the feed cache's channel metadata fresh, without anybody waiting for it.
fn keep_channel_meta(state: &Arc<AppState>, channel: &TubeChannelSummary) {
    if !is_valid_yt_channel_id(&channel.channel_id) {
        return;
    }
    let meta = super::cache::ChannelMetaUpdate {
        channel_id: channel.channel_id.clone(),
        name: Some(channel.name.clone()).filter(|n| !n.trim().is_empty()),
        handle: channel.handle.clone(),
        avatar_url: channel
            .avatar_url
            .as_deref()
            .and_then(super::normalize_stored_img_url),
        verified: Some(channel.verified),
        subscriber_count_text: channel.subscriber_count_text.clone(),
        enriched: true,
    };
    let st = Arc::clone(state);
    tokio::task::spawn_blocking(move || {
        if let Err(err) = st.tube.cache.upsert_channel(&meta, now_unix()) {
            tracing::debug!(error = %err, "Failed to cache channel metadata");
        }
    });
}

async fn remote_playlist_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Path(playlist_id): Path<String>,
    Query(query): Query<CursorQuery>,
) -> ApiResult<Json<TubeRemotePlaylistDetail>> {
    require_playlist_id(&playlist_id)?;
    let cursor = clean_cursor(query.cursor)?;
    let prefs = load_prefs_or_default(&state, &auth.user_id).await;
    let mut detail = if state.config.demo_mode {
        let mut detail = demo::demo_remote_playlist(&state.crypto, &playlist_id)
            .ok_or_else(|| ApiError::NotFound("Playlist not found".into()))?;
        if cursor.is_some() {
            detail.items.clear();
            detail.next_cursor = None;
        }
        detail
    } else {
        let key = page_key(&[&playlist_id, cursor.as_deref().unwrap_or_default()]);
        let engine = state.tube.engine.clone();
        let id = playlist_id.clone();
        let load = async move { engine.playlist(&id, cursor.as_deref()).await };
        let playlists = &state.tube.pages.playlists;
        let found = playlists.get(&key, pages::PLAYLIST_FRESH, load).await;
        let mut detail = (*found.map_err(map_yt_error)?).clone();
        sign_remote_playlist(&state.crypto, &mut detail.playlist);
        for v in &mut detail.items {
            sign_video(&state.crypto, v);
        }
        detail
    };
    let items = std::mem::take(&mut detail.items);
    let (items, _) =
        postprocess_videos(&state, &auth.user_id, &prefs, items, ListMode::AnnotateOnly).await?;
    detail.items = items;
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let pid = playlist_id.clone();
    detail.playlist.saved =
        blocking(move || st.tube.account.is_remote_playlist_saved(&uid, &pid)).await?;
    Ok(Json(detail))
}

#[derive(Debug, Default, Deserialize)]
struct ResolveQuery {
    #[serde(default)]
    url: Option<String>,
}

/// Rewrites engine target paths (`/tube/watch/{id}?t=`) to the web app's canonical routes.
fn canonical_resolve(mut resolved: TubeResolveResponse) -> TubeResolveResponse {
    let start = resolved
        .target_path
        .split_once("?t=")
        .and_then(|(_, t)| t.split('&').next())
        .and_then(|t| t.parse::<u64>().ok())
        .filter(|t| *t > 0);
    let id = urlencoding::encode(&resolved.id).into_owned();
    resolved.target_path = match resolved.kind.as_str() {
        "short" => format!("/shorts/{id}"),
        "channel" => format!("/youtube/channel/{id}"),
        "playlist" => format!("/youtube/playlist?list={id}"),
        _ => match start {
            Some(t) => format!("/youtube/watch?v={id}&t={t}"),
            None => format!("/youtube/watch?v={id}"),
        },
    };
    resolved
}

fn demo_handle_from_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let first = parsed.path_segments()?.next()?.to_string();
    first.starts_with('@').then_some(first)
}

async fn resolve_handler(
    State(state): AppStateRef,
    _auth: TubeAuthUser,
    Query(query): Query<ResolveQuery>,
) -> ApiResult<Json<TubeResolveResponse>> {
    let raw = query.url.as_deref().unwrap_or_default().trim().to_string();
    if raw.is_empty() || raw.len() > MAX_URL_CHARS {
        return Err(ApiError::BadRequest("Provide a YouTube URL".into()));
    }
    let resolved = if state.config.demo_mode {
        match resolve_url_locally(&raw).map_err(map_yt_error)? {
            LocalResolve::Done(r) => r,
            LocalResolve::NeedsNetwork(url) => {
                let channel = demo_handle_from_url(&url)
                    .and_then(|h| demo::demo_channel_by_handle(&state.crypto, &h))
                    .ok_or_else(|| ApiError::NotFound("Could not resolve that URL".into()))?;
                TubeResolveResponse {
                    target_path: String::new(),
                    kind: "channel".into(),
                    id: channel.channel_id,
                }
            }
        }
    } else {
        state
            .tube
            .engine
            .resolve_url(&raw)
            .await
            .map_err(map_yt_error)?
    };
    Ok(Json(canonical_resolve(resolved)))
}

// =============================================================================================
// Feed
// =============================================================================================

#[derive(Debug, Default, Deserialize)]
struct FeedQuery {
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    group: Option<String>,
    #[serde(default)]
    kinds: Option<String>,
}

fn parse_kinds(raw: Option<&str>) -> Option<HashSet<TubeVideoKind>> {
    let kinds: HashSet<TubeVideoKind> = raw?
        .split(',')
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(TubeVideoKind::parse)
        .collect();
    (!kinds.is_empty()).then_some(kinds)
}

async fn feed_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Query(query): Query<FeedQuery>,
) -> ApiResult<Json<TubeFeedResponse>> {
    let cursor = clean_cursor(query.cursor)?;
    let group = query
        .group
        .map(|g| g.trim().to_string())
        .filter(|g| !g.is_empty());
    let kinds = parse_kinds(query.kinds.as_deref());
    let prefs = load_prefs_or_default(&state, &auth.user_id).await;
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let channel_ids = blocking(move || match group.as_deref() {
        Some(gid) => st.tube.account.group_channel_ids(&uid, gid),
        None => st.tube.account.list_subscribed_channel_ids(&uid),
    })
    .await?;

    let breaker_open = state.tube.rss_breaker_open();
    let (videos, next_cursor, health) = if state.config.demo_mode {
        let ids = (!channel_ids.is_empty()).then_some(channel_ids.as_slice());
        let videos = if cursor.is_some() {
            Vec::new()
        } else {
            demo::demo_feed(&state.crypto, ids)
        };
        let health = TubeFeedHealth {
            source: "demo".into(),
            rss_breaker_open: false,
            stale_channels: 0,
            total_channels: channel_ids.len(),
            last_poll_at: unix_to_iso(now_unix()),
        };
        (videos, None, health)
    } else {
        let parsed_cursor = match cursor.as_deref() {
            Some(raw) => Some(
                super::cache::FeedCursor::parse(raw)
                    .ok_or_else(|| ApiError::BadRequest("Invalid feed cursor".into()))?,
            ),
            None => None,
        };
        let st = Arc::clone(&state);
        let ids = channel_ids.clone();
        let kinds_filter: Option<Vec<TubeVideoKind>> = kinds
            .as_ref()
            .map(|set| set.iter().copied().collect::<Vec<_>>());
        let (page, cache_health) = blocking(move || {
            let now = now_unix();
            let cache = &st.tube.cache;
            if ids.is_empty() {
                return Ok((Default::default(), Default::default()));
            }
            if parsed_cursor.is_none() {
                cache.ensure_channels(&ids, now)?;
            }
            let page = cache.feed_page_filtered(
                &ids,
                kinds_filter.as_deref(),
                parsed_cursor.as_ref(),
                FEED_PAGE_SIZE,
            )?;
            let health = cache.feed_health_for(&ids, now)?;
            Ok((page, health))
        })
        .await?;
        let page: super::cache::FeedPage = page;
        let cache_health: super::cache::FeedCacheHealth = cache_health;
        let now = now_unix();
        let videos: Vec<TubeVideoSummary> = page
            .rows
            .iter()
            .map(|row| row.to_summary(&state.crypto, now))
            .collect();
        let health = TubeFeedHealth {
            source: if breaker_open { "innertube" } else { "rss" }.into(),
            rss_breaker_open: breaker_open,
            stale_channels: cache_health.stale_channels,
            total_channels: cache_health.total_channels,
            last_poll_at: cache_health.last_poll_at.and_then(unix_to_iso),
        };
        (videos, page.next_cursor.map(|c| c.encode()), health)
    };

    let videos: Vec<TubeVideoSummary> = match &kinds {
        Some(kinds) => videos
            .into_iter()
            .filter(|v| kinds.contains(&v.kind))
            .collect(),
        None => videos,
    };
    let (items, filtered_out) =
        postprocess_videos(&state, &auth.user_id, &prefs, videos, ListMode::Filter).await?;
    Ok(Json(TubeFeedResponse {
        items,
        next_cursor,
        health,
        filtered_out,
    }))
}

async fn feed_refresh_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
) -> ApiResult<Json<Value>> {
    let refreshed = feed::refresh_user_feed(&state, &auth.user_id).await?;
    Ok(Json(json!({ "refreshed": refreshed })))
}

// =============================================================================================
// Subscriptions & groups
// =============================================================================================

/// Enriches authoritative subscription items with best-effort metadata from `tube-cache.sqlite`
/// (and built-in demo fixtures in demo mode), signs `avatar_url` once, and re-sorts
/// deterministically by `(display_name().to_lowercase(), channel_id)`.
///
/// Cache failures never fail the caller; instead `enrichment_degraded` is returned as `true`.
fn enrich_and_sign_subscriptions(
    crypto: &crate::crypto::Crypto,
    demo_mode: bool,
    mut items: Vec<TubeSubscriptionItem>,
    cached_result: ApiResult<HashMap<String, super::cache::CachedChannel>>,
) -> (Vec<TubeSubscriptionItem>, bool) {
    let (cached, degraded) = match cached_result {
        Ok(map) => (map, false),
        Err(err) => {
            tracing::warn!(
                error = %err,
                "Tube channel cache unavailable while listing subscriptions"
            );
            (HashMap::new(), true)
        }
    };
    let demo_map: HashMap<String, TubeChannelSummary> = if demo_mode && !items.is_empty() {
        demo::demo_channels(crypto)
            .into_iter()
            .map(|ch| (ch.channel_id.clone(), ch))
            .collect()
    } else {
        HashMap::new()
    };
    for item in &mut items {
        if let Some(ch) = cached.get(&item.channel_id) {
            if item.name.trim().is_empty() && !ch.name.trim().is_empty() {
                item.name = ch.name.clone();
            }
            if item.handle.as_deref().is_none_or(|h| h.trim().is_empty()) {
                item.handle = ch
                    .handle
                    .as_deref()
                    .map(str::trim)
                    .filter(|h| !h.is_empty())
                    .map(str::to_string);
            }
            item.verified |= ch.verified;
            if item
                .avatar_url
                .as_deref()
                .is_none_or(|u| u.trim().is_empty())
                && ch.avatar_url.is_some()
            {
                item.avatar_url = ch.avatar_url.clone();
            }
            if item.last_upload_at.is_none() {
                item.last_upload_at = ch.last_upload_at.and_then(unix_to_iso);
            }
        }
        if let Some(d) = demo_map.get(&item.channel_id) {
            if item.name.trim().is_empty() && !d.name.trim().is_empty() {
                item.name = d.name.clone();
            }
            if item.handle.as_deref().is_none_or(|h| h.trim().is_empty()) {
                item.handle = d.handle.clone();
            }
            if item
                .avatar_url
                .as_deref()
                .is_none_or(|u| u.trim().is_empty())
            {
                item.avatar_url = d.avatar_url.clone();
            }
            item.verified |= d.verified;
        }
        sign_subscription(crypto, item);
    }
    items.sort_by_cached_key(|item| (item.display_name().to_lowercase(), item.channel_id.clone()));
    (items, degraded)
}

async fn list_subscriptions_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
) -> ApiResult<Json<Vec<TubeSubscriptionItem>>> {
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let items = blocking(move || {
        let items = st.tube.account.list_subscriptions(&uid)?;
        let ids: Vec<String> = items.iter().map(|s| s.channel_id.clone()).collect();
        let cached = if ids.is_empty() {
            Ok(HashMap::new())
        } else {
            st.tube.cache.get_channels(&ids)
        };
        let (items, _degraded) =
            enrich_and_sign_subscriptions(&st.crypto, st.config.demo_mode, items, cached);
        Ok(items)
    })
    .await?;
    Ok(Json(items))
}

async fn subscriptions_snapshot_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
) -> ApiResult<Json<TubeSubscriptionSnapshot>> {
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let snapshot = blocking(move || {
        let (items, groups) = st.tube.account.get_subscriptions_snapshot(&uid)?;
        let ids: Vec<String> = items.iter().map(|s| s.channel_id.clone()).collect();
        let cached = if ids.is_empty() {
            Ok(HashMap::new())
        } else {
            st.tube.cache.get_channels(&ids)
        };
        let (items, enrichment_degraded) =
            enrich_and_sign_subscriptions(&st.crypto, st.config.demo_mode, items, cached);
        let total = items.len();
        Ok(TubeSubscriptionSnapshot {
            items,
            groups,
            total,
            limit: TUBE_MAX_SUBSCRIPTIONS,
            enrichment_degraded,
            generated_at: super::now_iso(),
        })
    })
    .await?;
    Ok(Json(snapshot))
}

#[derive(Debug, Default, Deserialize)]
struct DeleteAllSubscriptionsQuery {
    #[serde(default)]
    confirm: Option<usize>,
    #[serde(default)]
    delete_groups: Option<String>,
}

async fn delete_all_subscriptions_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Query(query): Query<DeleteAllSubscriptionsQuery>,
) -> ApiResult<Json<TubeDeleteAllSubscriptionsResult>> {
    let expected_count = query
        .confirm
        .ok_or_else(|| ApiError::BadRequest("confirm query parameter is required".into()))?;
    let delete_groups = is_truthy(query.delete_groups.as_deref());
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let mut result = blocking(move || {
        st.tube
            .account
            .delete_all_subscriptions(&uid, expected_count, delete_groups)
    })
    .await?;
    for item in &mut result.removed {
        sign_subscription(&state.crypto, item);
    }
    if !result.removed.is_empty() || result.groups_deleted > 0 {
        broadcast_subscriptions_changed(&state, &auth.user_id);
    }
    Ok(Json(result))
}

async fn bulk_subscriptions_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Json(req): Json<TubeSubscriptionBulkRequest>,
) -> ApiResult<Json<TubeSubscriptionBulkResult>> {
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let mut result = blocking(move || st.tube.account.bulk_subscriptions(&uid, &req)).await?;
    for item in &mut result.removed {
        sign_subscription(&state.crypto, item);
    }
    if result.affected > 0 {
        broadcast_subscriptions_changed(&state, &auth.user_id);
    }
    Ok(Json(result))
}

async fn restore_subscriptions_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Json(req): Json<TubeSubscriptionRestoreRequest>,
) -> ApiResult<Json<TubeSubscriptionRestoreResult>> {
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let (result, restored_ids) = blocking(move || {
        let (result, restored_ids) = st.tube.account.restore_subscriptions(&uid, &req)?;
        if !restored_ids.is_empty() {
            if let Err(err) = st.tube.cache.ensure_channels(&restored_ids, now_unix()) {
                tracing::warn!(
                    error = %err,
                    "Failed to register restored Tube channels in cache"
                );
            }
        }
        Ok((result, restored_ids))
    })
    .await?;
    if result.imported > 0 || !restored_ids.is_empty() {
        broadcast_subscriptions_changed(&state, &auth.user_id);
    }
    Ok(Json(result))
}

#[derive(Debug, Default, Deserialize)]
struct SubscribeBody {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    handle: Option<String>,
    #[serde(default)]
    avatar_url: Option<String>,
    #[serde(default)]
    verified: Option<bool>,
    #[serde(default)]
    notify: Option<bool>,
}

async fn subscribe_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Path(channel_id): Path<String>,
    body: Bytes,
) -> ApiResult<Json<TubeSubscriptionItem>> {
    require_channel_id(&channel_id)?;
    let body: SubscribeBody = if body.iter().all(u8::is_ascii_whitespace) {
        SubscribeBody::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ApiError::BadRequest(format!("Invalid subscription body: {e}")))?
    };
    let mut req = TubeSubscribeRequest {
        channel_id: channel_id.clone(),
        name: body.name,
        handle: body.handle,
        avatar_url: body.avatar_url,
        verified: body.verified,
        notify: body.notify,
    };
    if state.config.demo_mode {
        if let Some(ch) = demo::demo_channels(&state.crypto)
            .into_iter()
            .find(|c| c.channel_id == channel_id)
        {
            req.name = req.name.or(Some(ch.name));
            req.handle = req.handle.or(ch.handle);
            req.avatar_url = req.avatar_url.or(ch.avatar_url);
            req.verified = req.verified.or(Some(ch.verified));
        }
    }
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let mut item = blocking(move || {
        let now = now_unix();
        let cache = &st.tube.cache;
        if req.name.as_deref().is_none_or(|n| n.trim().is_empty()) {
            if let Some(ch) = cache.get_channel(&req.channel_id)? {
                if !ch.name.trim().is_empty() {
                    req.name = Some(ch.name);
                }
                req.avatar_url = req.avatar_url.or(ch.avatar_url);
                req.handle = req.handle.or(ch.handle);
            }
        }
        let item = st.tube.account.subscribe(&uid, &req)?;
        // Schedule the channel in the shared feed cache without letting client-supplied
        // fields overwrite other subscribers' cached channel metadata (only RSS / InnerTube
        // enrichment writes shared `tube_channels` metadata).
        cache.ensure_channels(std::slice::from_ref(&req.channel_id), now)?;
        Ok(item)
    })
    .await?;
    sign_subscription(&state.crypto, &mut item);
    feed::spawn_channel_poll(&state, &channel_id);
    broadcast_subscriptions_changed(&state, &auth.user_id);
    Ok(Json(item))
}

async fn unsubscribe_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Path(channel_id): Path<String>,
) -> ApiResult<Json<Value>> {
    require_channel_id(&channel_id)?;
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let removed = blocking(move || st.tube.account.unsubscribe(&uid, &channel_id)).await?;
    if removed {
        broadcast_subscriptions_changed(&state, &auth.user_id);
    }
    Ok(Json(json!({ "removed": removed })))
}

async fn list_groups_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
) -> ApiResult<Json<Vec<TubeChannelGroup>>> {
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    Ok(Json(
        blocking(move || st.tube.account.list_groups(&uid)).await?,
    ))
}

async fn create_group_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Json(req): Json<TubeChannelGroupRequest>,
) -> ApiResult<(StatusCode, Json<TubeChannelGroup>)> {
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let group = blocking(move || st.tube.account.create_group(&uid, &req)).await?;
    broadcast_subscriptions_changed(&state, &auth.user_id);
    Ok((StatusCode::CREATED, Json(group)))
}

async fn update_group_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Path(group_id): Path<String>,
    Json(req): Json<TubeChannelGroupRequest>,
) -> ApiResult<Json<TubeChannelGroup>> {
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let group = blocking(move || st.tube.account.update_group(&uid, &group_id, &req)).await?;
    broadcast_subscriptions_changed(&state, &auth.user_id);
    Ok(Json(group))
}

async fn delete_group_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Path(group_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let removed = blocking(move || st.tube.account.delete_group(&uid, &group_id)).await?;
    if removed {
        broadcast_subscriptions_changed(&state, &auth.user_id);
    }
    Ok(Json(json!({ "removed": removed })))
}

// =============================================================================================
// History & progress
// =============================================================================================

#[derive(Debug, Default, Deserialize)]
struct HistoryQuery {
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

async fn list_history_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Query(query): Query<HistoryQuery>,
) -> ApiResult<Json<TubeHistoryResponse>> {
    let cursor = clean_cursor(query.cursor)?;
    let q = query
        .q
        .map(|q| q.trim().to_string())
        .filter(|q| !q.is_empty());
    if q.as_deref()
        .is_some_and(|q| q.chars().count() > MAX_QUERY_CHARS)
    {
        return Err(ApiError::BadRequest("Search query is too long".into()));
    }
    let limit = query
        .limit
        .unwrap_or(50)
        .clamp(1, super::account::TUBE_HISTORY_PAGE_MAX);
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let mut resp = blocking(move || {
        st.tube
            .account
            .list_history(&uid, q.as_deref(), cursor.as_deref(), limit)
    })
    .await?;
    for item in &mut resp.items {
        if is_valid_yt_video_id(&item.video_id) {
            item.thumbnail_url = video_thumbnail_url(&state.crypto, &item.video_id);
        }
    }
    Ok(Json(resp))
}

async fn clear_history_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
) -> ApiResult<Json<Value>> {
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let cleared = blocking(move || {
        st.tube
            .for_you
            .forget_with(&uid, || st.tube.account.clear_history(&uid))
    })
    .await?;
    Ok(Json(json!({ "cleared": cleared })))
}

async fn delete_history_item_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Path(video_id): Path<String>,
) -> ApiResult<Json<Value>> {
    require_video_id(&video_id)?;
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let removed = blocking(move || {
        st.tube.for_you.forget_with(&uid, || {
            st.tube.account.delete_history_item(&uid, &video_id)
        })
    })
    .await?;
    Ok(Json(json!({ "removed": removed })))
}

#[derive(Debug, Deserialize)]
struct PauseHistoryBody {
    paused: bool,
}

fn broadcast_prefs(state: &AppState, user_id: &str, env: &TubePrefsEnvelope) {
    match serde_json::to_string(&env.prefs) {
        Ok(prefs_json) => state.chat.send_to_user(
            user_id,
            WsServerEvent::TubePrefsSynced {
                revision: env.revision,
                prefs_json,
            },
        ),
        Err(err) => tracing::warn!(error = %err, "Failed to serialize Tube prefs"),
    }
}

async fn pause_history_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Json(body): Json<PauseHistoryBody>,
) -> ApiResult<Json<TubePrefsEnvelope>> {
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let env = private_prefs(
        blocking(move || {
            st.tube.for_you.forget_with(&uid, || {
                st.tube.account.set_history_paused(&uid, body.paused)
            })
        })
        .await?,
    );
    broadcast_prefs(&state, &auth.user_id, &env);
    Ok(Json(env))
}

/// `POST /progress`: JSON body, also accepted as `text/plain` from `navigator.sendBeacon`.
async fn progress_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    if body.len() > MAX_PROGRESS_BODY_BYTES {
        return Err(ApiError::PayloadTooLarge(
            "Progress body is too large".into(),
        ));
    }
    let req: TubeProgressRequest = serde_json::from_slice(&body)
        .map_err(|e| ApiError::BadRequest(format!("Invalid progress body: {e}")))?;
    require_video_id(&req.video_id)?;
    if !req.position_secs.is_finite() || !req.duration_secs.is_finite() {
        return Err(ApiError::BadRequest("Invalid playback position".into()));
    }
    let origin_device_id = req
        .device_id
        .as_deref()
        .map(|d| super::clean_text(d, 128))
        .unwrap_or_default();
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let recorded = blocking(move || st.tube.account.record_progress(&uid, &req)).await?;
    if let Some(item) = recorded.as_ref() {
        state.chat.send_to_user(
            &auth.user_id,
            WsServerEvent::TubeProgressUpdated {
                video_id: item.video_id.clone(),
                position_secs: item.position_secs.round() as i64,
                duration_secs: item.duration_secs.round() as i64,
                completed: item.completed,
                origin_device_id,
            },
        );
    }
    Ok(Json(json!({ "recorded": recorded.is_some() })))
}

// =============================================================================================
// Local playlists
// =============================================================================================

async fn list_playlists_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
) -> ApiResult<Json<Vec<TubePlaylistSummary>>> {
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let mut playlists = blocking(move || st.tube.account.list_playlists(&uid)).await?;
    for p in &mut playlists {
        sign_local_playlist(&state.crypto, p);
    }
    Ok(Json(playlists))
}

async fn create_playlist_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Json(req): Json<TubeCreatePlaylistRequest>,
) -> ApiResult<(StatusCode, Json<TubePlaylistSummary>)> {
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let mut playlist = blocking(move || st.tube.account.create_playlist(&uid, &req)).await?;
    sign_local_playlist(&state.crypto, &mut playlist);
    Ok((StatusCode::CREATED, Json(playlist)))
}

async fn get_playlist_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Path(playlist_id): Path<String>,
) -> ApiResult<Json<TubePlaylistDetail>> {
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let mut detail = blocking(move || st.tube.account.get_playlist(&uid, &playlist_id)).await?;
    sign_local_playlist_detail(&state.crypto, &mut detail);
    Ok(Json(detail))
}

async fn update_playlist_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Path(playlist_id): Path<String>,
    Json(req): Json<TubeUpdatePlaylistRequest>,
) -> ApiResult<Json<TubePlaylistSummary>> {
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let mut playlist =
        blocking(move || st.tube.account.update_playlist(&uid, &playlist_id, &req)).await?;
    sign_local_playlist(&state.crypto, &mut playlist);
    Ok(Json(playlist))
}

async fn delete_playlist_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Path(playlist_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let removed = blocking(move || st.tube.account.delete_playlist(&uid, &playlist_id)).await?;
    Ok(Json(json!({ "removed": removed })))
}

async fn add_playlist_item_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Path(playlist_id): Path<String>,
    Json(req): Json<TubePlaylistItemAddRequest>,
) -> ApiResult<Json<TubePlaylistSummary>> {
    require_video_id(&req.video_id)?;
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let mut playlist =
        blocking(move || st.tube.account.add_playlist_item(&uid, &playlist_id, &req)).await?;
    sign_local_playlist(&state.crypto, &mut playlist);
    Ok(Json(playlist))
}

async fn remove_playlist_item_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Path((playlist_id, video_id)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    require_video_id(&video_id)?;
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let removed = blocking(move || {
        st.tube
            .account
            .remove_playlist_item(&uid, &playlist_id, &video_id)
    })
    .await?;
    Ok(Json(json!({ "removed": removed })))
}

async fn reorder_playlist_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Path(playlist_id): Path<String>,
    Json(req): Json<TubePlaylistItemReorderRequest>,
) -> ApiResult<Json<TubePlaylistDetail>> {
    require_video_id(&req.video_id)?;
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let mut detail = blocking(move || {
        st.tube
            .account
            .reorder_playlist_item(&uid, &playlist_id, &req)
    })
    .await?;
    sign_local_playlist_detail(&state.crypto, &mut detail);
    Ok(Json(detail))
}

async fn toggle_builtin_playlist_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Path(kind): Path<String>,
    Json(req): Json<TubePlaylistItemAddRequest>,
) -> ApiResult<Json<Value>> {
    let kind = match TubePlaylistKind::parse(&kind) {
        k @ (TubePlaylistKind::WatchLater | TubePlaylistKind::Liked) => k,
        _ => {
            return Err(ApiError::BadRequest(
                "Built-in playlist must be watch_later or liked".into(),
            ))
        }
    };
    require_video_id(&req.video_id)?;
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let added = blocking(move || {
        st.tube
            .account
            .toggle_builtin_playlist_item(&uid, kind, &req)
    })
    .await?;
    Ok(Json(json!({ "kind": kind.as_str(), "added": added })))
}

// =============================================================================================
// Saved remote playlists
// =============================================================================================

async fn list_remote_playlists_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
) -> ApiResult<Json<Vec<TubeRemotePlaylistSummary>>> {
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let mut playlists = blocking(move || st.tube.account.list_saved_remote_playlists(&uid)).await?;
    for p in &mut playlists {
        sign_remote_playlist(&state.crypto, p);
        p.saved = true;
    }
    Ok(Json(playlists))
}

async fn save_remote_playlist_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Json(mut req): Json<TubeRemotePlaylistSummary>,
) -> ApiResult<Json<TubeRemotePlaylistSummary>> {
    require_playlist_id(&req.playlist_id)?;
    req.thumbnail_url = req
        .thumbnail_url
        .as_deref()
        .and_then(super::normalize_stored_img_url);
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let mut saved = blocking(move || st.tube.account.save_remote_playlist(&uid, &req)).await?;
    sign_remote_playlist(&state.crypto, &mut saved);
    saved.saved = true;
    Ok(Json(saved))
}

async fn remove_remote_playlist_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Path(playlist_id): Path<String>,
) -> ApiResult<Json<Value>> {
    require_playlist_id(&playlist_id)?;
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let removed =
        blocking(move || st.tube.account.remove_remote_playlist(&uid, &playlist_id)).await?;
    Ok(Json(json!({ "removed": removed })))
}

// =============================================================================================
// Prefs, import, export
// =============================================================================================

async fn get_prefs_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
) -> ApiResult<Json<TubePrefsEnvelope>> {
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    Ok(Json(private_prefs(
        blocking(move || st.tube.account.get_prefs(&uid)).await?,
    )))
}

/// `PUT /prefs` accepts a bare `TubePrefs` object or a `{ "prefs": {...} }` envelope.
async fn put_prefs_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    body: Bytes,
) -> ApiResult<Json<TubePrefsEnvelope>> {
    if body.len() > TUBE_MAX_PREFS_BYTES {
        return Err(ApiError::PayloadTooLarge(
            "Preferences are too large".into(),
        ));
    }
    let value: Value = serde_json::from_slice(&body)
        .map_err(|e| ApiError::BadRequest(format!("Invalid preferences: {e}")))?;
    let inner = match value {
        Value::Object(mut map) if map.get("prefs").is_some_and(Value::is_object) => {
            map.remove("prefs").unwrap_or_default()
        }
        other => other,
    };
    // A client from before this setting existed must not switch learning back on.
    let keeps_personalize = inner.get("personalize").is_none();
    let mut prefs: TubePrefs = serde_json::from_value(inner)
        .map_err(|e| ApiError::BadRequest(format!("Invalid preferences: {e}")))?;
    // The SponsorBlock submitter id is server-managed: never accept one from the client.
    prefs.sponsorblock.user_id = None;
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let env = private_prefs(
        blocking(move || {
            let before = st.tube.account.get_prefs(&uid)?.prefs;
            if keeps_personalize {
                prefs.personalize = before.personalize;
            }
            let learning = |p: &TubePrefs| (p.personalize, p.history_paused);
            let same = learning(&before) == learning(&prefs);
            let put = || st.tube.account.put_prefs(&uid, prefs);
            if !same {
                return st.tube.for_you.forget_with(&uid, put);
            }
            let env = put()?;
            st.tube.for_you.page_outdated(&uid);
            Ok(env)
        })
        .await?,
    );
    broadcast_prefs(&state, &auth.user_id, &env);
    Ok(Json(env))
}

async fn import_subscriptions_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Json(req): Json<TubeImportSubscriptionsRequest>,
) -> ApiResult<Json<TubeImportResult>> {
    let done = req.batch_index.saturating_add(1);
    let total = req.total_batches.max(done);
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let result = blocking(move || {
        let (result, valid_ids) = st
            .tube
            .account
            .import_subscriptions_batch_with_ids(&uid, &req)?;
        if !valid_ids.is_empty() {
            if let Err(err) = st.tube.cache.ensure_channels(&valid_ids, now_unix()) {
                tracing::warn!(
                    error = %err,
                    "Failed to register imported Tube channels in cache"
                );
            }
        }
        Ok(result)
    })
    .await?;
    state.chat.send_to_user(
        &auth.user_id,
        WsServerEvent::TubeImportProgress {
            kind: "subscriptions".into(),
            done,
            total,
        },
    );
    if done >= total {
        broadcast_subscriptions_changed(&state, &auth.user_id);
    }
    Ok(Json(result))
}

async fn import_history_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Json(req): Json<TubeImportHistoryRequest>,
) -> ApiResult<Json<TubeImportResult>> {
    let done = req.batch_index.saturating_add(1);
    let total = req.total_batches.max(done);
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let result = blocking(move || st.tube.account.import_history_batch(&uid, &req)).await?;
    state.chat.send_to_user(
        &auth.user_id,
        WsServerEvent::TubeImportProgress {
            kind: "history".into(),
            done,
            total,
        },
    );
    Ok(Json(result))
}

async fn export_handler(State(state): AppStateRef, auth: TubeAuthUser) -> ApiResult<Response> {
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let mut payload: TubeExportPayload =
        blocking(move || st.tube.account.export_user_data(&uid)).await?;
    payload.prefs.sponsorblock.user_id = None;
    let mut resp = Json(payload).into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=\"mchub-youtube-export.json\""),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

// =============================================================================================
// SponsorBlock
// =============================================================================================

#[derive(Debug, Default, Deserialize)]
struct SegmentsQuery {
    #[serde(default)]
    duration: Option<f64>,
}

/// Community data about a video. Joins the lookups `/watch` did not wait for.
async fn segments_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Path(video_id): Path<String>,
    Query(query): Query<SegmentsQuery>,
) -> ApiResult<Json<TubeSegmentsResponse>> {
    require_video_id(&video_id)?;
    let prefs = load_prefs_or_default(&state, &auth.user_id).await;
    let (extras, duration) = if state.config.demo_mode {
        let segments = demo::demo_sponsor_segments(&video_id);
        let extras = Extras {
            segments: Some(Ok(segments)),
            ..Default::default()
        };
        (extras, demo::DEMO_MEDIA_DURATION_SECS)
    } else {
        let duration = query.duration.filter(|d| d.is_finite() && *d > 0.0);
        let lookups = extras::look_up(&state, &video_id, &prefs);
        (lookups.finish().await, duration.unwrap_or(0.0))
    };
    let segments_missing = matches!(extras.segments, Some(Err(_)));
    if let Extras {
        segments: Some(Err(message)),
        branding: None,
        dislikes: None,
        ..
    } = &extras
    {
        return Err(ApiError::BadGateway(message.clone()));
    }
    let sponsor = extras.sponsor_lookup(&prefs, duration);
    let mut video = TubeVideoSummary::default();
    if let Some(branding) = extras.branding {
        extras::brand(&mut video, branding, &prefs, &state.crypto);
    }
    Ok(Json(TubeSegmentsResponse {
        video_id,
        segments: sponsor.segments,
        segments_missing,
        ssai_suspected: sponsor.ssai_suspected,
        dislike_count: extras.dislikes,
        dearrow_title: video.dearrow_title,
        dearrow_thumbnail_url: video.dearrow_thumbnail_url,
    }))
}

async fn sponsorblock_vote_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Json(req): Json<SponsorVoteRequest>,
) -> ApiResult<Json<Value>> {
    if let Err(retry) = state
        .tube
        .sponsorblock_write_limiter
        .check_and_record(&auth.user_id)
    {
        return Err(ApiError::TooManyRequests(format!(
            "Too many SponsorBlock requests; try again in {retry}s"
        )));
    }
    if !matches!(req.vote_type, 0 | 1 | 20) {
        return Err(ApiError::BadRequest("vote_type must be 0, 1 or 20".into()));
    }
    let uuid = req.uuid.trim().to_string();
    let valid_uuid = !uuid.is_empty()
        && uuid.len() <= 128
        && !uuid.starts_with('-')
        && !uuid.ends_with('-')
        && !uuid.contains("--")
        && uuid.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    if !valid_uuid {
        return Err(ApiError::BadRequest("Invalid segment id".into()));
    }
    if state.config.demo_mode {
        return Ok(Json(json!({ "ok": true, "demo": true })));
    }
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let sb_user = blocking(move || st.tube.account.ensure_sponsorblock_user_id(&uid)).await?;
    state
        .tube
        .sponsorblock
        .vote_segment(&uuid, req.vote_type, &sb_user)
        .await?;
    Ok(Json(json!({ "ok": true })))
}

async fn sponsorblock_submit_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Json(req): Json<SponsorSubmitRequest>,
) -> ApiResult<Json<Value>> {
    if let Err(retry) = state
        .tube
        .sponsorblock_write_limiter
        .check_and_record(&auth.user_id)
    {
        return Err(ApiError::TooManyRequests(format!(
            "Too many SponsorBlock requests; try again in {retry}s"
        )));
    }
    validate_submission(&req)?;
    if state.config.demo_mode {
        return Ok(Json(json!({ "ok": true, "demo": true, "uuids": [] })));
    }
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let sb_user = blocking(move || st.tube.account.ensure_sponsorblock_user_id(&uid)).await?;
    let uuids = state
        .tube
        .sponsorblock
        .submit_segment(&req, &sb_user)
        .await?;
    state.tube.sponsorblock.invalidate_video(&req.video_id);
    Ok(Json(json!({ "ok": true, "uuids": uuids })))
}

// =============================================================================================
// Watch parties
// =============================================================================================

fn party_code(raw: &str) -> ApiResult<String> {
    normalize_party_code(raw).ok_or_else(|| ApiError::NotFound("Watch party not found".into()))
}

async fn list_parties_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
) -> Json<Vec<TubePartyRoomState>> {
    Json(state.tube.party.list_rooms_for_user(&auth.user_id))
}

async fn create_party_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Json(req): Json<TubePartyCreateRequest>,
) -> ApiResult<(StatusCode, Json<TubePartyRoomState>)> {
    require_video_id(&req.video_id)?;
    let room = state.tube.party.create_room(&auth.user, &req)?;
    TubePartyHub::broadcast_room_state(&state.chat, &room);
    Ok((StatusCode::CREATED, Json(room)))
}

async fn get_party_handler(
    State(state): AppStateRef,
    _auth: TubeAuthUser,
    Path(code): Path<String>,
) -> ApiResult<Json<TubePartyRoomState>> {
    let code = party_code(&code)?;
    state
        .tube
        .party
        .get_room(&code)
        .map(Json)
        .ok_or_else(|| ApiError::NotFound("Watch party not found".into()))
}

async fn join_party_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Path(code): Path<String>,
) -> ApiResult<Json<TubePartyRoomState>> {
    let code = party_code(&code)?;
    let room = state.tube.party.join_room(&code, &auth.user)?;
    TubePartyHub::broadcast_room_state(&state.chat, &room);
    Ok(Json(room))
}

async fn leave_party_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Path(code): Path<String>,
) -> ApiResult<Json<Value>> {
    let code = party_code(&code)?;
    let room = state.tube.party.leave_room(&code, &auth.user_id);
    if let Some(room) = room.as_ref() {
        TubePartyHub::broadcast_room_state_to(&state.chat, room, &[auth.user_id.as_str()]);
    }
    Ok(Json(json!({ "left": true, "room": room })))
}

async fn control_party_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Path(code): Path<String>,
    Json(req): Json<TubePartyControlRequest>,
) -> ApiResult<Json<TubePartyRoomState>> {
    let code = party_code(&code)?;
    if let Some(vid) = req.video_id.as_deref() {
        require_video_id(vid)?;
    }
    let room = state.tube.party.apply_control(&code, &auth.user_id, &req)?;
    TubePartyHub::broadcast_room_state(&state.chat, &room);
    Ok(Json(room))
}

// =============================================================================================
// Archive ("Save to Jellyfin")
// =============================================================================================

async fn list_archive_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
) -> ApiResult<Json<Vec<TubeArchiveJob>>> {
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    Ok(Json(
        blocking(move || st.tube.archive.list_jobs(&uid)).await?,
    ))
}

async fn create_archive_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Json(req): Json<TubeArchiveRequest>,
) -> ApiResult<(StatusCode, Json<TubeArchiveJob>)> {
    if !auth.user.is_admin {
        return Err(ApiError::Forbidden(
            "Administrator privileges required to archive videos to Jellyfin".into(),
        ));
    }
    require_video_id(&req.video_id)?;
    let audio_only = req.audio_only.unwrap_or(false);
    let chunk = state.config.tube.range_chunk_bytes.max(64 * 1024);
    let opts =
        ArchiveRunOptions::from_config(&state.config.tube, state.config.demo_mode, audio_only)
            .with_downloader(state.tube.archive_downloader(chunk))
            .with_concurrency_limit(Arc::clone(&state.tube.archive_slots));
    if !opts.is_configured() {
        return Err(ApiError::with_code(
            StatusCode::SERVICE_UNAVAILABLE,
            "tube_archive_not_configured",
            "Archiving is not configured (set TUBE_ARCHIVE_DIR)",
        ));
    }
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let job = blocking(move || st.tube.archive.create_job(&uid, &req)).await?;
    spawn_archive_job(state.tube.archive.clone(), job.clone(), opts);
    Ok((StatusCode::ACCEPTED, Json(job)))
}

async fn get_archive_handler(
    State(state): AppStateRef,
    auth: TubeAuthUser,
    Path(job_id): Path<String>,
) -> ApiResult<Json<TubeArchiveJob>> {
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    blocking(move || st.tube.archive.get_job(&uid, &job_id))
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::NotFound("Archive job not found".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_starts_where_the_client_says_or_where_the_viewer_left_off() {
        let start = |t: Option<&str>, resume_secs: Option<f64>| {
            let query = StartQuery {
                t: t.map(str::to_string),
            };
            let viewer = Viewer {
                resume_secs,
                ..Default::default()
            };
            start_position(&query, &viewer, 213.0)
        };
        assert_eq!(start(None, None), 0.0);
        assert_eq!(start(None, Some(61.5)), 61.5);
        assert_eq!(start(None, Some(8.0)), 0.0, "barely begun");
        assert_eq!(start(None, Some(205.0)), 0.0, "all but over");
        assert_eq!(start(Some("90"), Some(61.5)), 90.0);
        assert_eq!(start(Some("0"), Some(61.5)), 0.0, "from the beginning");
        assert_eq!(start(Some("900"), Some(61.5)), 0.0, "past the end");
        for nonsense in ["", "abc", "-5", "NaN", "inf"] {
            assert_eq!(start(Some(nonsense), Some(61.5)), 61.5, "{nonsense}");
        }
        // Broadcasts have no known length.
        let viewer = Viewer {
            resume_secs: Some(9_000.0),
            ..Default::default()
        };
        assert_eq!(
            start_position(&StartQuery::default(), &viewer, 0.0),
            9_000.0
        );
    }

    #[test]
    fn canonicalizes_resolve_targets() {
        let r = canonical_resolve(TubeResolveResponse {
            target_path: "/tube/watch/dQw4w9WgXcQ?t=42".into(),
            kind: "video".into(),
            id: "dQw4w9WgXcQ".into(),
        });
        assert_eq!(r.target_path, "/youtube/watch?v=dQw4w9WgXcQ&t=42");
        let r = canonical_resolve(TubeResolveResponse {
            target_path: "/tube/channel/UC_x5XG1OV2P6uZZ5FSM9Ttw".into(),
            kind: "channel".into(),
            id: "UC_x5XG1OV2P6uZZ5FSM9Ttw".into(),
        });
        assert_eq!(r.target_path, "/youtube/channel/UC_x5XG1OV2P6uZZ5FSM9Ttw");
        let r = canonical_resolve(TubeResolveResponse {
            target_path: "/tube/playlist/PL590L5WQmH8dsxxjXuVgJ6".into(),
            kind: "playlist".into(),
            id: "PL590L5WQmH8dsxxjXuVgJ6".into(),
        });
        assert_eq!(
            r.target_path,
            "/youtube/playlist?list=PL590L5WQmH8dsxxjXuVgJ6"
        );
        let r = canonical_resolve(TubeResolveResponse {
            target_path: "/tube/watch/dQw4w9WgXcQ".into(),
            kind: "short".into(),
            id: "dQw4w9WgXcQ".into(),
        });
        assert_eq!(r.target_path, "/shorts/dQw4w9WgXcQ");
    }

    #[test]
    fn parses_feed_kinds() {
        let kinds = parse_kinds(Some("video, short")).expect("kinds");
        assert!(kinds.contains(&TubeVideoKind::Video) && kinds.contains(&TubeVideoKind::Short));
        assert!(parse_kinds(Some(" , ")).is_none());
        assert!(parse_kinds(None).is_none());
    }

    #[test]
    fn enrich_and_sign_subscriptions_tolerates_cache_failure() {
        let crypto = crate::tube::test_crypto();
        let items = vec![
            TubeSubscriptionItem {
                channel_id: "UCbbbbbbbbbbbbbbbbbbbbbb".into(),
                name: "".into(),
                handle: Some("@beta".into()),
                avatar_url: Some("https://yt3.ggpht.com/beta=s88".into()),
                verified: false,
                notify: false,
                group_ids: vec!["g1".into()],
                last_upload_at: None,
                subscribed_at: "2026-01-01T00:00:00.000Z".into(),
            },
            TubeSubscriptionItem {
                channel_id: "UCaaaaaaaaaaaaaaaaaaaaaa".into(),
                name: "Alpha".into(),
                handle: None,
                avatar_url: Some("https://yt3.ggpht.com/alpha=s88".into()),
                verified: true,
                notify: true,
                group_ids: vec![],
                last_upload_at: None,
                subscribed_at: "2026-01-02T00:00:00.000Z".into(),
            },
        ];

        let (out, degraded) = enrich_and_sign_subscriptions(
            &crypto,
            false,
            items,
            Err(ApiError::Internal("tube cache sqlite busy".into())),
        );
        assert!(degraded, "cache error must mark enrichment_degraded = true");
        assert_eq!(out.len(), 2);
        // '@beta' (64) sorts before 'alpha' (97)
        assert_eq!(out[0].channel_id, "UCbbbbbbbbbbbbbbbbbbbbbb");
        assert_eq!(out[1].channel_id, "UCaaaaaaaaaaaaaaaaaaaaaa");
        for item in &out {
            assert!(
                item.avatar_url
                    .as_deref()
                    .unwrap()
                    .starts_with("/api/hub/tube/img/r/"),
                "avatar_url must be signed once even when cache is degraded"
            );
        }
    }

    #[test]
    fn enrich_and_sign_subscriptions_merges_cache_and_demo_and_resorts() {
        let crypto = crate::tube::test_crypto();
        let mut cache_map = HashMap::new();
        cache_map.insert(
            "UCzzzzzzzzzzzzzzzzzzzzzz".to_string(),
            super::super::cache::CachedChannel {
                channel_id: "UCzzzzzzzzzzzzzzzzzzzzzz".into(),
                name: "AAA Cached".into(),
                handle: Some("@aaacached".into()),
                avatar_url: Some("https://yt3.ggpht.com/cached=s88".into()),
                verified: true,
                last_upload_at: Some(1_700_000_000),
                ..Default::default()
            },
        );
        let items = vec![
            TubeSubscriptionItem {
                channel_id: "UCzzzzzzzzzzzzzzzzzzzzzz".into(),
                name: "  ".into(),
                handle: None,
                avatar_url: None,
                verified: false,
                notify: false,
                group_ids: vec![],
                last_upload_at: None,
                subscribed_at: "2026-01-01T00:00:00.000Z".into(),
            },
            TubeSubscriptionItem {
                channel_id: "UCmcDemoAuroraLabs000001".into(),
                name: "".into(),
                handle: None,
                avatar_url: None,
                verified: false,
                notify: false,
                group_ids: vec![],
                last_upload_at: None,
                subscribed_at: "2026-01-01T00:00:00.000Z".into(),
            },
        ];

        let (out, degraded) = enrich_and_sign_subscriptions(&crypto, true, items, Ok(cache_map));
        assert!(!degraded);
        assert_eq!(out.len(), 2);
        // After enrichment: "AAA Cached" < "Aurora Labs"
        assert_eq!(out[0].channel_id, "UCzzzzzzzzzzzzzzzzzzzzzz");
        assert_eq!(out[0].name, "AAA Cached");
        assert_eq!(out[0].handle.as_deref(), Some("@aaacached"));
        assert!(out[0].verified);
        assert!(out[0]
            .avatar_url
            .as_deref()
            .unwrap()
            .starts_with("/api/hub/tube/img/r/"));
        assert_eq!(out[0].last_upload_at, unix_to_iso(1_700_000_000));

        assert_eq!(out[1].channel_id, "UCmcDemoAuroraLabs000001");
        assert_eq!(out[1].name, "Aurora Labs");
        assert_eq!(out[1].handle.as_deref(), Some("@auroralabs"));
        assert!(out[1].verified);
        assert!(out[1]
            .avatar_url
            .as_deref()
            .unwrap()
            .starts_with("/api/hub/tube/img/dav/"));
    }
}
