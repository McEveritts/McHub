//! Jellyfin 12.4 metadata, playback negotiation (`POST /Items/{id}/PlaybackInfo`), session
//! event reporting (`/Sessions/Playing*`, `/LiveStreams/Close`, `DELETE /Videos/ActiveEncodings`),
//! and live stats mapping (`/Sessions?deviceId=`).
//!
//! All upstream requests authenticate solely with `Authorization: MediaBrowser ...` via
//! `crate::jellyfin::build_auth_header`; access tokens are never sent in URL queries.

use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use crate::jellyfin::{build_auth_header, read_json_bounded};
use crate::player::hls::{
    extract_transcode_reasons, is_safe_msid_segment, split_hls_transcoding_url,
    validate_attachment_delivery_url, validate_subtitle_delivery_url,
};
use crate::player::profile::{
    build_device_profile, clamp_jellyfin_bitrate, effective_max_audio_channels, DeviceProfile,
};
use crate::player::registry::{
    generate_handle, new_cancel_signal, now_epoch_ms, HandleTelemetry, InsertOutcome,
    ItemSummaryMeta, PlaybackStartStamp, PlayerRegistry, StoredSubtitleTrack, StreamHandle,
    UpstreamStream,
};
use crate::player::{
    bad_gateway, handle_expired, no_compatible_stream, not_allowed, not_playable, rate_limited,
    service_unavailable,
};
use crate::state::AppState;
use axum::http::{header, HeaderValue, StatusCode};
use chrono::{DateTime, SecondsFormat, Utc};
use futures::StreamExt;
use mchub_models::{
    is_safe_media_id, player_paths, MediaKind, MediaSegmentKind, PlayMethodKind, PlaybackEventKind,
    PlaybackEventRequest, PlaybackEventResponse, PlaybackServerStats, PlaybackSession,
    PlaybackStartRequest, PlaybackStream, PlayerAudioTrack, PlayerChapter, PlayerItem,
    PlayerItemResponse, PlayerLiveInfo, PlayerMediaSegment, PlayerQueueEntry, PlayerServerPrefs,
    PlayerSubtitleTrack, PlayerTranscodingInfo, PlayerVersion, PlayerVideoStream, SubtitleDelivery,
    SubtitlePlaybackMode, SubtitleRenderer, TrickplayManifest, MAX_PLAYER_CHAPTERS,
    MAX_PLAYER_EPISODES,
};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

const PLAYER_ITEM_FIELDS: &str =
    "Chapters,Trickplay,MediaSources,MediaStreams,Overview,ParentId,Path";
const SERIES_FALLBACK_EPISODES_LIMIT: usize = 500;
const SEASON_EPISODES_LIMIT: usize = 500;
const MAX_EPISODE_SCAN: usize = 5000;
const LIVE_GUIDE_PAGE_SIZE: usize = 500;
const MAX_LIVE_CHANNELS_SCAN: usize = 5000;
const MULTI_PAGE_FETCH_CONCURRENCY: usize = 4;
const MAX_PLAYBACK_INFO_BYTES: usize = 8 * 1024 * 1024;

/// Per-request upper bound for best-effort upstream teardown calls (`Stopped`,
/// `/LiveStreams/Close`, `DELETE /Videos/ActiveEncodings`, `/Sessions/Logout`).
pub const TEARDOWN_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Pause before the single retry of a `Stopped` report that Jellyfin answered with a 5xx.
const STOPPED_RETRY_DELAY: Duration = Duration::from_millis(250);
/// Longest a session report waits for the per-device report lock
/// ([`PlayerRegistry::device_report_lock`]) before going ahead unordered. A stop normally lands
/// well within it; one whose `Stopped` and retry together take longer (Jellyfin answering slowly
/// twice) can still clear the next item's Now Playing until that item's next progress report.
const REPORT_ORDER_WAIT: Duration = Duration::from_secs(6);
/// Maximum concurrent best-effort teardown requests per batch.
pub const TEARDOWN_CONCURRENCY: usize = 8;

/// Owned HTTP context for spawned best-effort teardown tasks (including calls dispatched from
/// synchronous `spawn_blocking` auth code without retaining the full `AppState`).
#[derive(Clone)]
pub struct TeardownCtx {
    pub http: reqwest::Client,
    pub base: Option<String>,
    pub player: Arc<PlayerRegistry>,
}

impl TeardownCtx {
    pub fn from_state(state: &AppState) -> Self {
        Self {
            http: state.http.clone(),
            player: state.player.clone(),
            base: state
                .config
                .jellyfin_url
                .as_deref()
                .map(|s| s.trim_end_matches('/').to_string()),
        }
    }
}

pub(crate) fn jellyfin_base(state: &AppState) -> ApiResult<&str> {
    state
        .config
        .jellyfin_url
        .as_deref()
        .map(|s| s.trim_end_matches('/'))
        .ok_or_else(|| service_unavailable("Jellyfin server URL is not configured"))
}

pub(crate) async fn jf_get_required<T: serde::de::DeserializeOwned>(
    state: &AppState,
    url: &str,
    auth_header: &str,
    not_found_msg: &str,
) -> ApiResult<T> {
    let resp = state
        .http
        .get(url)
        .header("Authorization", auth_header)
        .send()
        .await
        .map_err(|err| {
            tracing::warn!(error = %err.without_url(), "Jellyfin player GET failed");
            bad_gateway("Could not reach Jellyfin server")
        })?;
    let status = resp.status();
    match status {
        StatusCode::OK => resp.json::<T>().await.map_err(|err| {
            tracing::warn!(error = %err.without_url(), "Failed decoding Jellyfin player JSON");
            bad_gateway("Invalid response from Jellyfin server")
        }),
        StatusCode::NOT_FOUND | StatusCode::BAD_REQUEST => Err(not_playable(not_found_msg)),
        StatusCode::UNAUTHORIZED => Err(ApiError::Unauthorized(
            "Jellyfin session expired or invalid".into(),
        )),
        StatusCode::FORBIDDEN => Err(not_allowed("Access to this media item is not allowed")),
        StatusCode::TOO_MANY_REQUESTS => Err(rate_limited("Jellyfin rate limit exceeded")),
        _ => {
            tracing::warn!(
                status = status.as_u16(),
                "Unexpected Jellyfin player status"
            );
            Err(bad_gateway(format!(
                "Jellyfin request failed (HTTP {})",
                status.as_u16()
            )))
        }
    }
}

pub(crate) async fn jf_get_optional<T: serde::de::DeserializeOwned>(
    state: &AppState,
    url: &str,
    auth_header: &str,
) -> Option<T> {
    let resp = state
        .http
        .get(url)
        .header("Authorization", auth_header)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<T>().await.ok()
}

// ---------------------------------------------------------------------------------------------
// Jellyfin 12.4 wire DTOs
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfUserMe {
    configuration: Option<JfUserConfiguration>,
    policy: Option<JfUserPolicy>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfUserPolicy {
    is_administrator: bool,
    enable_subtitle_management: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfUserConfiguration {
    audio_language_preference: Option<String>,
    subtitle_language_preference: Option<String>,
    subtitle_mode: Option<String>,
    play_default_audio_track: bool,
    remember_audio_selections: bool,
    remember_subtitle_selections: bool,
    enable_next_episode_auto_play: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfUserData {
    playback_position_ticks: i64,
    played: bool,
    played_percentage: Option<f32>,
    is_favorite: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfChapterInfo {
    start_position_ticks: i64,
    name: Option<String>,
    image_tag: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfTrickplayInfo {
    width: u32,
    height: u32,
    tile_width: u32,
    tile_height: u32,
    thumbnail_count: u32,
    interval: u32,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfProgramInfo {
    id: Option<String>,
    name: Option<String>,
    start_date: Option<String>,
    end_date: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfProgramsResponse {
    items: Vec<JfProgramInfo>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfItemDto {
    id: String,
    name: String,
    #[serde(rename = "Type")]
    item_type: Option<String>,
    overview: Option<String>,
    official_rating: Option<String>,
    community_rating: Option<f32>,
    production_year: Option<u32>,
    run_time_ticks: Option<i64>,
    parent_id: Option<String>,
    series_id: Option<String>,
    series_name: Option<String>,
    season_id: Option<String>,
    parent_index_number: Option<u32>,
    index_number: Option<u32>,
    channel_number: Option<String>,
    number: Option<String>,
    image_tags: HashMap<String, String>,
    backdrop_image_tags: Vec<String>,
    parent_backdrop_item_id: Option<String>,
    user_data: Option<JfUserData>,
    chapters: Vec<JfChapterInfo>,
    trickplay: HashMap<String, HashMap<String, JfTrickplayInfo>>,
    media_sources: Vec<JfMediaSource>,
    current_program: Option<JfProgramInfo>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfItemsEnvelope {
    items: Vec<JfItemDto>,
    total_record_count: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfMediaSegmentsEnvelope {
    items: Vec<JfMediaSegmentDto>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfMediaSegmentDto {
    #[serde(rename = "Type")]
    segment_type: Option<String>,
    start_ticks: i64,
    end_ticks: i64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfPlaybackInfoResponse {
    media_sources: Vec<JfMediaSource>,
    play_session_id: Option<String>,
    error_code: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfMediaSource {
    id: String,
    name: Option<String>,
    container: Option<String>,
    #[serde(rename = "ETag")]
    etag: Option<String>,
    run_time_ticks: Option<i64>,
    bitrate: Option<u64>,
    is_infinite_stream: bool,
    supports_direct_play: bool,
    supports_direct_stream: bool,
    supports_transcoding: bool,
    transcoding_url: Option<String>,
    transcoding_sub_protocol: Option<String>,
    live_stream_id: Option<String>,
    default_audio_stream_index: Option<i32>,
    default_subtitle_stream_index: Option<i32>,
    media_streams: Vec<JfMediaStream>,
    media_attachments: Vec<JfMediaAttachment>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfMediaStream {
    #[serde(rename = "Type")]
    stream_type: Option<String>,
    index: i32,
    codec: Option<String>,
    profile: Option<String>,
    level: Option<f64>,
    width: Option<u32>,
    height: Option<u32>,
    bit_depth: Option<u32>,
    average_frame_rate: Option<f32>,
    real_frame_rate: Option<f32>,
    bit_rate: Option<u64>,
    video_range: Option<String>,
    video_range_type: Option<String>,
    display_title: Option<String>,
    title: Option<String>,
    language: Option<String>,
    channels: Option<u32>,
    channel_layout: Option<String>,
    is_default: bool,
    is_forced: bool,
    is_hearing_impaired: bool,
    is_external: bool,
    is_text_subtitle_stream: bool,
    supports_external_stream: bool,
    delivery_method: Option<String>,
    delivery_url: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfMediaAttachment {
    index: i32,
    file_name: Option<String>,
    mime_type: Option<String>,
    delivery_url: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfSessionDto {
    now_playing_item: Option<JfSessionNowPlaying>,
    play_state: Option<JfSessionPlayState>,
    transcoding_info: Option<JfSessionTranscodingInfo>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfSessionNowPlaying {
    id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfSessionPlayState {
    play_session_id: Option<String>,
    media_source_id: Option<String>,
    live_stream_id: Option<String>,
    play_method: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfSessionTranscodingInfo {
    video_codec: Option<String>,
    audio_codec: Option<String>,
    container: Option<String>,
    is_video_direct: bool,
    is_audio_direct: bool,
    bitrate: Option<u64>,
    framerate: Option<f32>,
    completion_percentage: Option<f32>,
    width: Option<u32>,
    height: Option<u32>,
    audio_channels: Option<u32>,
    hardware_acceleration_type: Option<String>,
    transcode_reasons: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct JfPlaybackInfoDto<'a> {
    user_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_time_ticks: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    media_source_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    audio_stream_index: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subtitle_stream_index: Option<i32>,
    max_streaming_bitrate: i32,
    max_audio_channels: i32,
    device_profile: &'a DeviceProfile,
    enable_direct_play: bool,
    enable_direct_stream: bool,
    enable_transcoding: bool,
    allow_video_stream_copy: bool,
    allow_audio_stream_copy: bool,
    auto_open_live_stream: bool,
    always_burn_in_subtitle_when_transcoding: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct JfSessionReportBody<'a> {
    item_id: &'a str,
    media_source_id: &'a str,
    play_session_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    live_stream_id: Option<&'a str>,
    play_method: &'static str,
    position_ticks: i64,
    is_paused: bool,
    is_muted: bool,
    volume_level: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    audio_stream_index: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subtitle_stream_index: Option<i32>,
    can_seek: bool,
    repeat_mode: &'static str,
    playback_order: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct JfStoppedReportBody<'a> {
    item_id: &'a str,
    media_source_id: &'a str,
    play_session_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    live_stream_id: Option<&'a str>,
    position_ticks: i64,
    failed: bool,
}

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

fn non_empty_trimmed(opt: Option<String>) -> Option<String> {
    opt.and_then(|s| {
        let t = s.trim();
        if t.is_empty() {
            None
        } else {
            Some(t.to_string())
        }
    })
}

fn is_playable_type(item_type: Option<&str>) -> bool {
    matches!(
        item_type,
        Some("Movie" | "Episode" | "Video" | "MusicVideo" | "TvChannel")
    )
}

fn map_media_kind(item_type: Option<&str>) -> MediaKind {
    match item_type {
        Some("Movie") => MediaKind::Movie,
        Some("Episode") => MediaKind::Episode,
        Some("TvChannel") => MediaKind::LiveTv,
        Some("Series") => MediaKind::Series,
        _ => MediaKind::General,
    }
}

fn summarize_item_meta(item: &JfItemDto) -> ItemSummaryMeta {
    let is_live = item.item_type.as_deref() == Some("TvChannel");
    let ch_num = item.channel_number.as_deref().or(item.number.as_deref());
    let (media_kind, media_title, media_detail) = if is_live {
        let detail = ch_num
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|c| format!("Ch {c} · Live Guide"));
        (MediaKind::LiveTv, item.name.clone(), detail)
    } else if item.item_type.as_deref() == Some("Episode") || item.series_name.is_some() {
        let ep_code = match (item.parent_index_number, item.index_number) {
            (Some(s), Some(e)) => Some(format!("S{s:02}E{e:02}")),
            (None, Some(e)) => Some(format!("Ep {e}")),
            _ => None,
        };
        let detail = match (ep_code, non_empty_trimmed(Some(item.name.clone()))) {
            (Some(code), Some(name)) => Some(format!("{code} · {name}")),
            (Some(code), None) => Some(code),
            (None, Some(name)) => Some(name),
            (None, None) => None,
        };
        let title = item
            .series_name
            .clone()
            .unwrap_or_else(|| item.name.clone());
        (MediaKind::Series, title, detail)
    } else if item.item_type.as_deref() == Some("Movie") {
        (MediaKind::Movie, item.name.clone(), None)
    } else {
        (MediaKind::General, item.name.clone(), None)
    };
    let default_media_source_id = if is_live {
        None
    } else {
        item.media_sources
            .first()
            .map(|s| s.id.clone())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| Some(item.id.clone()))
    };
    ItemSummaryMeta::new(
        is_live,
        default_media_source_id,
        media_kind,
        media_title,
        media_detail,
        item.run_time_ticks,
    )
}

fn map_user_prefs(me: Option<JfUserMe>) -> PlayerServerPrefs {
    let can_manage_subtitles = me
        .as_ref()
        .and_then(|u| u.policy.as_ref())
        .is_some_and(|p| p.enable_subtitle_management || p.is_administrator);
    let Some(cfg) = me.and_then(|u| u.configuration) else {
        return PlayerServerPrefs {
            play_default_audio_track: true,
            can_manage_subtitles,
            ..Default::default()
        };
    };
    let subtitle_mode = match cfg.subtitle_mode.as_deref() {
        Some(m) if m.eq_ignore_ascii_case("Always") => SubtitlePlaybackMode::Always,
        Some(m) if m.eq_ignore_ascii_case("OnlyForced") => SubtitlePlaybackMode::OnlyForced,
        Some(m) if m.eq_ignore_ascii_case("None") => SubtitlePlaybackMode::None,
        Some(m) if m.eq_ignore_ascii_case("Smart") => SubtitlePlaybackMode::Smart,
        _ => SubtitlePlaybackMode::Default,
    };
    PlayerServerPrefs {
        audio_language: non_empty_trimmed(cfg.audio_language_preference),
        subtitle_language: non_empty_trimmed(cfg.subtitle_language_preference),
        subtitle_mode,
        play_default_audio_track: cfg.play_default_audio_track,
        remember_audio_selections: cfg.remember_audio_selections,
        remember_subtitle_selections: cfg.remember_subtitle_selections,
        enable_next_episode_auto_play: cfg.enable_next_episode_auto_play,
        can_manage_subtitles,
    }
}

/// Checks Jellyfin `GET /Users/Me` with the caller's own token to determine whether this user is
/// allowed to search/download remote subtitles (`EnableSubtitleManagement || IsAdministrator`).
/// Returns `true` in Demo Mode.
pub(crate) async fn user_can_manage_subtitles(
    state: &AppState,
    auth: &AuthUser,
) -> ApiResult<bool> {
    if crate::player::is_demo_mode(state) {
        return Ok(true);
    }
    let base = jellyfin_base(state)?;
    let auth_header = build_auth_header(&auth.session.jf_device_id, Some(&auth.jf_access_token));
    let url = format!("{base}/Users/Me");
    let me: JfUserMe =
        jf_get_required(state, &url, &auth_header, "Jellyfin user profile not found").await?;
    Ok(me
        .policy
        .as_ref()
        .is_some_and(|p| p.enable_subtitle_management || p.is_administrator))
}

fn format_episode_subtitle(
    series_name: Option<&str>,
    season: Option<u32>,
    episode: Option<u32>,
) -> Option<String> {
    let code = match (season, episode) {
        (Some(s), Some(e)) => Some(format!("S{s:02}E{e:02}")),
        (None, Some(e)) => Some(format!("Ep {e}")),
        _ => None,
    };
    match (series_name.filter(|s| !s.trim().is_empty()), code) {
        (Some(series), Some(c)) => Some(format!("{series} · {c}")),
        (Some(series), None) => Some(series.to_string()),
        (None, Some(c)) => Some(c),
        (None, None) => None,
    }
}

fn select_trickplay(item: &JfItemDto) -> Option<TrickplayManifest> {
    if item.trickplay.is_empty() || !is_safe_media_id(&item.id) {
        return None;
    }
    let (chosen_key, by_width) = item
        .trickplay
        .get_key_value(&item.id)
        .or_else(|| {
            item.media_sources
                .first()
                .filter(|s| is_safe_msid_segment(&s.id))
                .and_then(|s| item.trickplay.get_key_value(&s.id))
        })
        .or_else(|| {
            item.trickplay
                .iter()
                .filter(|(k, _)| is_safe_msid_segment(k))
                .min_by(|(a, _), (b, _)| a.cmp(b))
        })?;

    let mut entries: Vec<(u32, &JfTrickplayInfo)> = by_width
        .iter()
        .filter_map(|(k, v)| {
            let w = k
                .parse::<u32>()
                .ok()
                .filter(|&w| w > 0)
                .or((v.width > 0).then_some(v.width))?;
            Some((w, v))
        })
        .collect();
    entries.sort_by_key(|(w, _)| *w);
    let (width, info) = entries
        .iter()
        .copied()
        .find(|(w, _)| *w == 320)
        .or_else(|| entries.first().copied())?;

    let mut sheet_url_template = player_paths::trickplay_template(&item.id, width);
    if chosen_key != &item.id {
        sheet_url_template.push_str("?msid=");
        sheet_url_template.push_str(&urlencoding::encode(chosen_key));
    }

    Some(TrickplayManifest {
        width: if info.width > 0 { info.width } else { width },
        height: info.height,
        tile_width: info.tile_width,
        tile_height: info.tile_height,
        thumbnail_count: info.thumbnail_count,
        interval_ms: info.interval,
        sheet_url_template,
    })
}

fn window_around_id<T>(
    mut items: Vec<T>,
    current_id: &str,
    max_len: usize,
    id_fn: impl Fn(&T) -> &str,
) -> Vec<T> {
    if items.len() <= max_len {
        return items;
    }
    let Some(pos) = items.iter().position(|item| id_fn(item) == current_id) else {
        items.truncate(max_len);
        return items;
    };
    let half = max_len / 2;
    let max_start = items.len() - max_len;
    let start = pos.saturating_sub(half).min(max_start);
    items.drain(start..start + max_len).collect()
}

fn window_slice_around_id<T: Clone>(
    items: &[T],
    current_id: &str,
    max_len: usize,
    id_fn: impl Fn(&T) -> &str,
) -> Vec<T> {
    if items.len() <= max_len {
        return items.to_vec();
    }
    let Some(pos) = items.iter().position(|item| id_fn(item) == current_id) else {
        return items[..max_len].to_vec();
    };
    let half = max_len / 2;
    let max_start = items.len() - max_len;
    let start = pos.saturating_sub(half).min(max_start);
    items[start..start + max_len].to_vec()
}

fn rfc3339_gte(a: &str, b: &str) -> bool {
    match (
        DateTime::parse_from_rfc3339(a.trim()),
        DateTime::parse_from_rfc3339(b.trim()),
    ) {
        (Ok(da), Ok(db)) => da >= db,
        _ => a >= b,
    }
}

fn rfc3339_eq(a: &str, b: &str) -> bool {
    match (
        DateTime::parse_from_rfc3339(a.trim()),
        DateTime::parse_from_rfc3339(b.trim()),
    ) {
        (Ok(da), Ok(db)) => da == db,
        _ => a == b,
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_series_episodes_window(
    state: &AppState,
    base: &str,
    uid: &str,
    series_id: &str,
    current_id: &str,
    current_season: Option<u32>,
    auth_header: &str,
    prefetched_first: Option<(JfItemsEnvelope, usize)>,
) -> Vec<JfItemDto> {
    let (first, first_limit) = match prefetched_first {
        Some((env, limit)) => (env, limit),
        None => {
            let first_url = format!(
                "{base}/Shows/{series_id}/Episodes?userId={uid}&fields=Overview&enableUserData=true&startIndex=0&limit={MAX_PLAYER_EPISODES}"
            );
            let Some(env) =
                jf_get_optional::<JfItemsEnvelope>(state, &first_url, auth_header).await
            else {
                return Vec::new();
            };
            (env, MAX_PLAYER_EPISODES)
        }
    };
    let mut total_hint = first.total_record_count;
    let mut raw_fetched = first.items.len();
    let mut all = Vec::with_capacity(raw_fetched);
    let mut seen = HashSet::with_capacity(raw_fetched);
    for ep in first.items {
        if seen.insert(ep.id.clone()) {
            all.push(ep);
        }
    }

    let target_after = MAX_PLAYER_EPISODES / 2;
    let has_full_window = |items: &[JfItemDto]| {
        items
            .iter()
            .position(|ep| ep.id == current_id)
            .is_some_and(|pos| {
                let has_next_neighbor = items
                    .iter()
                    .skip(pos + 1)
                    .any(|ep| current_season == Some(0) || ep.parent_index_number != Some(0));
                has_next_neighbor
                    && (pos + 1 < MAX_PLAYER_EPISODES
                        || items.len().saturating_sub(pos) > target_after)
            })
    };

    if raw_fetched >= first_limit && !has_full_window(&all) {
        if let Some(total) = total_hint {
            let capped_total = total.min(MAX_EPISODE_SCAN);
            let starts: Vec<usize> = (raw_fetched..capped_total)
                .step_by(MAX_PLAYER_EPISODES)
                .collect();
            'batches: for batch in starts.chunks(MULTI_PAGE_FETCH_CONCURRENCY) {
                let pages: Vec<Option<JfItemsEnvelope>> = futures::stream::iter(batch.iter().copied())
                    .map(|start| {
                        let page_url = format!(
                            "{base}/Shows/{series_id}/Episodes?userId={uid}&fields=Overview&enableUserData=true&startIndex={start}&limit={MAX_PLAYER_EPISODES}"
                        );
                        async move {
                            jf_get_optional::<JfItemsEnvelope>(state, &page_url, auth_header).await
                        }
                    })
                    .buffered(MULTI_PAGE_FETCH_CONCURRENCY)
                    .collect()
                    .await;
                for page_opt in pages {
                    let Some(page) = page_opt else {
                        break 'batches;
                    };
                    let page_len = page.items.len();
                    if page_len == 0 {
                        break 'batches;
                    }
                    let mut added = 0usize;
                    for ep in page.items {
                        if seen.insert(ep.id.clone()) {
                            all.push(ep);
                            added += 1;
                        }
                    }
                    if added == 0 || page_len < MAX_PLAYER_EPISODES || has_full_window(&all) {
                        break 'batches;
                    }
                }
            }
        } else {
            while raw_fetched < MAX_EPISODE_SCAN && total_hint.is_none_or(|t| raw_fetched < t) {
                let page_url = format!(
                    "{base}/Shows/{series_id}/Episodes?userId={uid}&fields=Overview&enableUserData=true&startIndex={raw_fetched}&limit={MAX_PLAYER_EPISODES}"
                );
                let Some(page) =
                    jf_get_optional::<JfItemsEnvelope>(state, &page_url, auth_header).await
                else {
                    break;
                };
                if page.total_record_count.is_some() {
                    total_hint = page.total_record_count;
                }
                let page_len = page.items.len();
                if page_len == 0 {
                    break;
                }
                raw_fetched = raw_fetched.saturating_add(page_len);
                let mut added = 0usize;
                for ep in page.items {
                    if seen.insert(ep.id.clone()) {
                        all.push(ep);
                        added += 1;
                    }
                }
                if added == 0 || page_len < MAX_PLAYER_EPISODES || has_full_window(&all) {
                    break;
                }
            }
        }
    }

    all.retain(|ep| is_safe_media_id(&ep.id));
    window_around_id(all, current_id, MAX_PLAYER_EPISODES, |ep| &ep.id)
}

async fn fetch_all_live_channels(
    state: &AppState,
    base: &str,
    uid: &str,
    auth_header: &str,
) -> Vec<JfItemDto> {
    let first_url = format!(
        "{base}/LiveTv/Channels?userId={uid}&startIndex=0&limit={LIVE_GUIDE_PAGE_SIZE}&sortBy=SortName&addCurrentProgram=true"
    );
    let Some(first) = jf_get_optional::<JfItemsEnvelope>(state, &first_url, auth_header).await
    else {
        return Vec::new();
    };
    let mut total_hint = first.total_record_count;
    let first_len = first.items.len();
    let expected_cap = total_hint
        .map(|t| t.min(MAX_LIVE_CHANNELS_SCAN))
        .unwrap_or(first_len);
    let mut all = Vec::with_capacity(expected_cap);
    let mut seen = HashSet::with_capacity(expected_cap);
    for ch in first.items {
        if seen.insert(ch.id.clone()) {
            all.push(ch);
        }
    }
    if first_len == 0 || first_len < LIVE_GUIDE_PAGE_SIZE {
        return all;
    }

    if let Some(total) = total_hint {
        let capped_total = total.min(MAX_LIVE_CHANNELS_SCAN);
        let starts: Vec<usize> = (first_len..capped_total)
            .step_by(LIVE_GUIDE_PAGE_SIZE)
            .collect();
        if !starts.is_empty() {
            let pages: Vec<Option<JfItemsEnvelope>> = futures::stream::iter(starts)
                .map(|start| {
                    let url = format!(
                        "{base}/LiveTv/Channels?userId={uid}&startIndex={start}&limit={LIVE_GUIDE_PAGE_SIZE}&sortBy=SortName&addCurrentProgram=true"
                    );
                    async move { jf_get_optional::<JfItemsEnvelope>(state, &url, auth_header).await }
                })
                .buffered(MULTI_PAGE_FETCH_CONCURRENCY)
                .collect()
                .await;
            for page_opt in pages {
                let Some(page) = page_opt else {
                    break;
                };
                let page_len = page.items.len();
                if page_len == 0 {
                    break;
                }
                let mut added = 0usize;
                for ch in page.items {
                    if seen.insert(ch.id.clone()) {
                        all.push(ch);
                        added += 1;
                    }
                }
                if added == 0 || page_len < LIVE_GUIDE_PAGE_SIZE {
                    break;
                }
            }
        }
        return all;
    }

    let mut start_index = first_len;
    while start_index < MAX_LIVE_CHANNELS_SCAN && total_hint.is_none_or(|t| start_index < t) {
        let url = format!(
            "{base}/LiveTv/Channels?userId={uid}&startIndex={start_index}&limit={LIVE_GUIDE_PAGE_SIZE}&sortBy=SortName&addCurrentProgram=true"
        );
        let Some(page) = jf_get_optional::<JfItemsEnvelope>(state, &url, auth_header).await else {
            break;
        };
        if page.total_record_count.is_some() {
            total_hint = page.total_record_count;
        }
        let page_len = page.items.len();
        if page_len == 0 {
            break;
        }
        start_index = start_index.saturating_add(page_len);
        let mut added = 0usize;
        for ch in page.items {
            if seen.insert(ch.id.clone()) {
                all.push(ch);
                added += 1;
            }
        }
        if added == 0 || page_len < LIVE_GUIDE_PAGE_SIZE {
            break;
        }
    }
    all
}

/// Maps chapter names (case-insensitive, whole-name match) into skip segments when Jellyfin's
/// `/MediaSegments/{id}` endpoint yields no entries.
pub fn synthesize_segments_from_chapters(
    chapters: &[PlayerChapter],
    runtime_ticks: Option<i64>,
) -> Vec<PlayerMediaSegment> {
    let mut out = Vec::new();
    for (idx, chapter) in chapters.iter().enumerate() {
        let norm = chapter.name.trim().to_ascii_lowercase();
        let kind = match norm.as_str() {
            "intro" | "opening" | "op" => MediaSegmentKind::Intro,
            "recap" | "previously" => MediaSegmentKind::Recap,
            "credits" | "end credits" | "outro" | "ed" => MediaSegmentKind::Outro,
            "preview" | "next time" => MediaSegmentKind::Preview,
            _ => continue,
        };
        let end_ticks = chapters
            .get(idx + 1)
            .map(|next| next.start_ticks)
            .or(runtime_ticks);
        if let Some(end) = end_ticks {
            if end > chapter.start_ticks {
                out.push(PlayerMediaSegment {
                    kind,
                    start_ticks: chapter.start_ticks,
                    end_ticks: end,
                });
            }
        }
    }
    out
}

fn map_segment_kind(raw: Option<&str>) -> MediaSegmentKind {
    match raw.map(str::trim) {
        Some(s) if s.eq_ignore_ascii_case("Commercial") => MediaSegmentKind::Commercial,
        Some(s) if s.eq_ignore_ascii_case("Preview") => MediaSegmentKind::Preview,
        Some(s) if s.eq_ignore_ascii_case("Recap") => MediaSegmentKind::Recap,
        Some(s) if s.eq_ignore_ascii_case("Outro") => MediaSegmentKind::Outro,
        Some(s) if s.eq_ignore_ascii_case("Intro") => MediaSegmentKind::Intro,
        _ => MediaSegmentKind::Unknown,
    }
}

/// Computes `(previous, next)` episode entries without crossing into or out of specials
/// (season 0) unless the current episode is itself a special.
pub fn episode_neighbors(
    episodes: &[PlayerQueueEntry],
    current_id: &str,
    current_season: Option<u32>,
) -> (Option<PlayerQueueEntry>, Option<PlayerQueueEntry>) {
    if current_season == Some(0) {
        let Some(pos) = episodes.iter().position(|e| e.id == current_id) else {
            return (None, None);
        };
        let prev = pos.checked_sub(1).and_then(|i| episodes.get(i)).cloned();
        let next = episodes.get(pos + 1).cloned();
        return (prev, next);
    }

    let mut prev: Option<&PlayerQueueEntry> = None;
    let mut found = false;
    for ep in episodes {
        if ep.season_number == Some(0) {
            continue;
        }
        if found {
            return (prev.cloned(), Some(ep.clone()));
        }
        if ep.id == current_id {
            found = true;
        } else {
            prev = Some(ep);
        }
    }
    if found {
        (prev.cloned(), None)
    } else {
        (None, None)
    }
}

fn cmp_ascii_case_insensitive(a: &str, b: &str) -> Ordering {
    a.bytes()
        .map(|c| c.to_ascii_lowercase())
        .cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
}

fn valid_numeric_channel_str(raw: Option<&str>) -> Option<&str> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    for seg in s.split('.') {
        seg.parse::<u64>().ok()?;
    }
    Some(s)
}

/// Compares broadcast channel numbers numerically (e.g. `"4.1"` < `"101"` < `"206"`), falling
/// back to ASCII case-insensitive lexical ordering without heap allocations.
pub fn compare_channel_numbers(a: Option<&str>, b: Option<&str>) -> Ordering {
    match (valid_numeric_channel_str(a), valid_numeric_channel_str(b)) {
        (Some(sa), Some(sb)) => {
            let mut ia = sa.split('.');
            let mut ib = sb.split('.');
            loop {
                match (ia.next(), ib.next()) {
                    (Some(pa), Some(pb)) => {
                        let na = pa.parse::<u64>().unwrap_or(0);
                        let nb = pb.parse::<u64>().unwrap_or(0);
                        match na.cmp(&nb) {
                            Ordering::Equal => continue,
                            ord => return ord,
                        }
                    }
                    (Some(_), None) => return Ordering::Greater,
                    (None, Some(_)) => return Ordering::Less,
                    (None, None) => return Ordering::Equal,
                }
            }
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => cmp_ascii_case_insensitive(a.unwrap_or(""), b.unwrap_or("")),
    }
}

pub fn container_mime_type(container: Option<&str>) -> &'static str {
    let primary = primary_container_token(container);
    match primary.as_deref() {
        Some("mp4" | "m4v") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mkv" | "matroska") => "video/x-matroska",
        Some("mov") => "video/quicktime",
        Some("ts" | "m2ts" | "mpegts") => "video/mp2t",
        _ => "application/octet-stream",
    }
}

fn primary_container_token(container: Option<&str>) -> Option<String> {
    let raw = container?;
    for part in raw.split(',') {
        let cleaned: String = part
            .trim()
            .to_ascii_lowercase()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        if cleaned == "mp4" {
            return Some(cleaned);
        }
    }
    let first: String = raw
        .split(',')
        .next()?
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    if first.is_empty() {
        None
    } else {
        Some(first)
    }
}

fn is_font_attachment(att: &JfMediaAttachment) -> bool {
    if let Some(ref raw_mime) = att.mime_type {
        let mime = raw_mime
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if mime.starts_with("font/")
            || mime.starts_with("application/font-")
            || mime == "application/x-truetype-font"
            || mime == "application/vnd.ms-opentype"
        {
            return true;
        }
    }
    if let Some(ref name) = att.file_name {
        let lower = name.trim().to_ascii_lowercase();
        if lower.ends_with(".ttf")
            || lower.ends_with(".otf")
            || lower.ends_with(".woff")
            || lower.ends_with(".woff2")
        {
            return true;
        }
    }
    false
}

fn is_text_subtitle_codec(codec: &str, jf_is_text: bool) -> bool {
    jf_is_text
        || matches!(
            codec,
            "subrip"
                | "srt"
                | "webvtt"
                | "vtt"
                | "mov_text"
                | "ttml"
                | "text"
                | "sami"
                | "smi"
                | "subviewer"
                | "microdvd"
                | "mpl2"
                | "jacosub"
                | "vplayer"
                | "pjs"
                | "realtext"
                | "stl"
                | "scc"
                | "ass"
                | "ssa"
        )
}

fn bitmap_route_extension(codec: &str, delivery_url: Option<&str>) -> &'static str {
    if let Some(url) = delivery_url {
        let path = url.split_once('?').map_or(url, |(p, _)| p);
        if let Some((_, ext)) = path.rsplit_once('.') {
            match ext.to_ascii_lowercase().as_str() {
                "sup" => return "sup",
                "sub" | "mks" | "dvbsub" => return "sub",
                _ => {}
            }
        }
    }
    if matches!(codec, "pgssub" | "pgs") {
        "sup"
    } else {
        "sub"
    }
}

fn map_subtitle_delivery(stream: &JfMediaStream) -> SubtitleDelivery {
    match stream.delivery_method.as_deref().map(str::trim) {
        Some(s) if s.eq_ignore_ascii_case("External") => SubtitleDelivery::External,
        Some(s) if s.eq_ignore_ascii_case("Embed") => SubtitleDelivery::Embed,
        Some(s) if s.eq_ignore_ascii_case("Hls") => SubtitleDelivery::Hls,
        Some(s) if s.eq_ignore_ascii_case("Encode") => SubtitleDelivery::Encode,
        Some(s) if s.eq_ignore_ascii_case("Drop") => SubtitleDelivery::Drop,
        _ if stream.is_external || stream.supports_external_stream => SubtitleDelivery::External,
        _ => SubtitleDelivery::Embed,
    }
}

fn map_play_method_str(raw: Option<&str>) -> Option<PlayMethodKind> {
    match raw.map(str::trim) {
        Some(s) if s.eq_ignore_ascii_case("DirectPlay") => Some(PlayMethodKind::DirectPlay),
        Some(s) if s.eq_ignore_ascii_case("DirectStream") => Some(PlayMethodKind::DirectStream),
        Some(s) if s.eq_ignore_ascii_case("Transcode") => Some(PlayMethodKind::Transcode),
        _ => None,
    }
}

fn play_method_to_jf(method: PlayMethodKind) -> &'static str {
    match method {
        PlayMethodKind::DirectPlay => "DirectPlay",
        PlayMethodKind::DirectStream => "DirectStream",
        PlayMethodKind::Transcode | PlayMethodKind::Unknown => "Transcode",
    }
}

// ---------------------------------------------------------------------------------------------
// Public endpoint drivers
// ---------------------------------------------------------------------------------------------

pub async fn fetch_player_item(
    state: &AppState,
    auth: &AuthUser,
    requested_id: &str,
) -> ApiResult<PlayerItemResponse> {
    let base = jellyfin_base(state)?;
    let auth_header = build_auth_header(&auth.session.jf_device_id, Some(&auth.jf_access_token));
    let uid = urlencoding::encode(&auth.session.user.id);

    let initial_url =
        format!("{base}/Items/{requested_id}?userId={uid}&fields={PLAYER_ITEM_FIELDS}");
    let me_url = format!("{base}/Users/Me");
    let speculative_segs_url = format!("{base}/MediaSegments/{requested_id}");
    let cached_prefs = state.player.get_user_prefs(&auth.session.user.id);

    // Wave 1: fetch the target item, user prefs (on cache miss), and speculative MediaSegments
    // concurrently in a single RTT. Speculative segments are discarded for Series/Season/TvChannel.
    let (initial_res, me_res, speculative_segs) = tokio::join!(
        jf_get_required::<JfItemDto>(state, &initial_url, &auth_header, "Media item not found"),
        async {
            if cached_prefs.is_some() {
                None
            } else {
                jf_get_optional::<JfUserMe>(state, &me_url, &auth_header).await
            }
        },
        jf_get_optional::<JfMediaSegmentsEnvelope>(state, &speculative_segs_url, &auth_header),
    );

    let prefs = match cached_prefs {
        Some(p) => p,
        None => {
            let has_me = me_res.is_some();
            let mapped = map_user_prefs(me_res);
            if has_me {
                state
                    .player
                    .cache_user_prefs(&auth.session.user.id, mapped.clone());
            }
            mapped
        }
    };

    let initial = initial_res?;
    let mut prefetched_series_episodes: Option<(String, JfItemsEnvelope, usize)> = None;

    let (item, resolved_from, segs_res) = match initial.item_type.as_deref() {
        Some("Series") => {
            let next_up_url =
                format!("{base}/Shows/NextUp?seriesId={requested_id}&userId={uid}&limit=1");
            let next_up_id = jf_get_optional::<JfItemsEnvelope>(state, &next_up_url, &auth_header)
                .await
                .and_then(|env| env.items.into_iter().next())
                .map(|ep| ep.id)
                .filter(|id| is_safe_media_id(id));

            let chosen_id = match next_up_id {
                Some(id) => id,
                None => {
                    let eps_url = format!(
                        "{base}/Shows/{requested_id}/Episodes?userId={uid}&fields=Overview&enableUserData=true&startIndex=0&limit={SERIES_FALLBACK_EPISODES_LIMIT}"
                    );
                    let eps_env = jf_get_required::<JfItemsEnvelope>(
                        state,
                        &eps_url,
                        &auth_header,
                        "This series has no playable episodes",
                    )
                    .await?;
                    let chosen = eps_env
                        .items
                        .iter()
                        .find(|e| e.parent_index_number != Some(0) && is_safe_media_id(&e.id))
                        .or_else(|| eps_env.items.iter().find(|e| is_safe_media_id(&e.id)))
                        .map(|e| e.id.clone())
                        .ok_or_else(|| not_playable("This series has no playable episodes"))?;
                    prefetched_series_episodes = Some((
                        requested_id.to_string(),
                        eps_env,
                        SERIES_FALLBACK_EPISODES_LIMIT,
                    ));
                    chosen
                }
            };

            let resolved_url =
                format!("{base}/Items/{chosen_id}?userId={uid}&fields={PLAYER_ITEM_FIELDS}");
            let resolved_segs_url = format!("{base}/MediaSegments/{chosen_id}");
            let (resolved_res, resolved_segs) = tokio::join!(
                jf_get_required::<JfItemDto>(
                    state,
                    &resolved_url,
                    &auth_header,
                    "Resolved episode not found",
                ),
                jf_get_optional::<JfMediaSegmentsEnvelope>(state, &resolved_segs_url, &auth_header),
            );
            (resolved_res?, Some(requested_id.to_string()), resolved_segs)
        }
        Some("Season") => {
            let series_id = initial
                .series_id
                .as_deref()
                .or(initial.parent_id.as_deref())
                .filter(|id| is_safe_media_id(id))
                .ok_or_else(|| not_playable("Season is missing its parent series"))?;
            let eps_url = format!(
                "{base}/Shows/{series_id}/Episodes?seasonId={requested_id}&userId={uid}&enableUserData=true&limit={SEASON_EPISODES_LIMIT}"
            );
            let eps = jf_get_required::<JfItemsEnvelope>(
                state,
                &eps_url,
                &auth_header,
                "This season has no playable episodes",
            )
            .await?
            .items;
            let chosen_id = eps
                .iter()
                .find(|e| {
                    is_safe_media_id(&e.id) && !e.user_data.as_ref().is_some_and(|u| u.played)
                })
                .or_else(|| eps.iter().find(|e| is_safe_media_id(&e.id)))
                .map(|e| e.id.clone())
                .ok_or_else(|| not_playable("This season has no playable episodes"))?;

            let resolved_url =
                format!("{base}/Items/{chosen_id}?userId={uid}&fields={PLAYER_ITEM_FIELDS}");
            let resolved_segs_url = format!("{base}/MediaSegments/{chosen_id}");
            let (resolved_res, resolved_segs) = tokio::join!(
                jf_get_required::<JfItemDto>(
                    state,
                    &resolved_url,
                    &auth_header,
                    "Resolved episode not found",
                ),
                jf_get_optional::<JfMediaSegmentsEnvelope>(state, &resolved_segs_url, &auth_header),
            );
            (resolved_res?, Some(requested_id.to_string()), resolved_segs)
        }
        _ => (initial, None, speculative_segs),
    };

    if !is_playable_type(item.item_type.as_deref()) || !is_safe_media_id(&item.id) {
        return Err(not_playable(
            "This item cannot be played in the video player",
        ));
    }

    let is_live = item.item_type.as_deref() == Some("TvChannel");
    let is_episode = item.item_type.as_deref() == Some("Episode");
    let item_id = item.id.clone();
    let segs_res = if is_live { None } else { segs_res };

    state
        .player
        .cache_item_meta(&auth.session.user.id, &item_id, summarize_item_meta(&item));

    let episode_series_id = if is_episode {
        item.series_id
            .as_deref()
            .filter(|sid| is_safe_media_id(sid))
    } else {
        None
    };
    let matching_prefetched = match (prefetched_series_episodes, episode_series_id) {
        (Some((sid, env, limit)), Some(target_sid)) if sid == target_sid => Some((env, limit)),
        _ => None,
    };

    let cached_live_guide = if is_live {
        state.player.get_live_guide(&auth.session.user.id)
    } else {
        None
    };

    let now_iso = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    let live_channel_url =
        is_live.then(|| format!("{base}/LiveTv/Channels/{item_id}?userId={uid}"));
    let live_programs_url = is_live.then(|| {
        format!(
            "{base}/LiveTv/Programs?channelIds={item_id}&userId={uid}&limit=4&sortBy=StartDate&sortOrder=Ascending&minEndDate={}",
            urlencoding::encode(&now_iso)
        )
    });

    let (eps_items, live_ch_res, live_progs_res, live_guide_items) = tokio::join!(
        async {
            match episode_series_id {
                Some(sid) => {
                    fetch_series_episodes_window(
                        state,
                        base,
                        &uid,
                        sid,
                        &item_id,
                        item.parent_index_number,
                        &auth_header,
                        matching_prefetched,
                    )
                    .await
                }
                None => Vec::new(),
            }
        },
        async {
            match live_channel_url.as_deref() {
                Some(url) => jf_get_optional::<JfItemDto>(state, url, &auth_header).await,
                None => None,
            }
        },
        async {
            match live_programs_url.as_deref() {
                Some(url) => jf_get_optional::<JfProgramsResponse>(state, url, &auth_header).await,
                None => None,
            }
        },
        async {
            if is_live && cached_live_guide.is_none() {
                fetch_all_live_channels(state, base, &uid, &auth_header).await
            } else {
                Vec::new()
            }
        },
    );

    let chapters: Vec<PlayerChapter> = item
        .chapters
        .iter()
        .take(MAX_PLAYER_CHAPTERS)
        .enumerate()
        .map(|(idx, ch)| PlayerChapter {
            start_ticks: ch.start_position_ticks.max(0),
            name: ch
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Chapter")
                .to_string(),
            image_url: ch
                .image_tag
                .as_deref()
                .filter(|t| !t.trim().is_empty())
                .map(|_| player_paths::chapter_image(&item_id, idx)),
        })
        .collect();

    let mut segments: Vec<PlayerMediaSegment> = segs_res
        .map(|env| {
            env.items
                .into_iter()
                .filter(|s| s.end_ticks > s.start_ticks)
                .map(|s| PlayerMediaSegment {
                    kind: map_segment_kind(s.segment_type.as_deref()),
                    start_ticks: s.start_ticks.max(0),
                    end_ticks: s.end_ticks,
                })
                .collect()
        })
        .unwrap_or_default();
    if segments.is_empty() && !is_live {
        segments = synthesize_segments_from_chapters(&chapters, item.run_time_ticks);
    }

    let trickplay = if is_live {
        None
    } else {
        select_trickplay(&item)
    };

    let versions = if item.media_sources.len() >= 2 {
        item.media_sources
            .iter()
            .map(|src| PlayerVersion {
                media_source_id: src.id.clone(),
                name: non_empty_trimmed(src.name.clone()).unwrap_or_else(|| src.id.clone()),
            })
            .collect()
    } else {
        Vec::new()
    };

    let mut live_info = None;
    let (episodes, previous, next) = if is_live {
        let channel_dto = live_ch_res.as_ref().unwrap_or(&item);
        let channel_number = non_empty_trimmed(
            channel_dto
                .channel_number
                .clone()
                .or_else(|| channel_dto.number.clone()),
        );
        let current_prog = channel_dto
            .current_program
            .as_ref()
            .or(item.current_program.as_ref());
        let next_prog = live_progs_res.as_ref().and_then(|res| {
            res.items.iter().find(|p| {
                let Some(ref pname) = p.name else {
                    return false;
                };
                if pname.trim().is_empty() {
                    return false;
                }
                if let Some(cur) = current_prog {
                    if cur.id.is_some() && p.id == cur.id {
                        return false;
                    }
                    if let (Some(ps), Some(ce)) = (p.start_date.as_deref(), cur.end_date.as_deref())
                    {
                        return rfc3339_gte(ps, ce);
                    }
                    if let (Some(ps), Some(cs)) =
                        (p.start_date.as_deref(), cur.start_date.as_deref())
                    {
                        if rfc3339_eq(ps, cs) {
                            return false;
                        }
                    }
                    return cur.name.as_deref() != Some(pname.as_str());
                }
                true
            })
        });
        live_info = Some(PlayerLiveInfo {
            channel_id: item_id.clone(),
            channel_name: channel_dto.name.clone(),
            channel_number: channel_number.clone(),
            program_title: current_prog.and_then(|p| non_empty_trimmed(p.name.clone())),
            program_start: current_prog.and_then(|p| p.start_date.clone()),
            program_end: current_prog.and_then(|p| p.end_date.clone()),
            next_program_title: next_prog.and_then(|p| non_empty_trimmed(p.name.clone())),
            next_program_start: next_prog.and_then(|p| p.start_date.clone()),
        });

        let all_guide: Arc<Vec<PlayerQueueEntry>> = match cached_live_guide {
            Some(cached) => cached,
            None => {
                let mut raw_channels = live_guide_items;
                raw_channels.retain(|ch| is_safe_media_id(&ch.id));
                raw_channels.sort_by(|a, b| {
                    let na = a.channel_number.as_deref().or(a.number.as_deref());
                    let nb = b.channel_number.as_deref().or(b.number.as_deref());
                    compare_channel_numbers(na, nb)
                        .then_with(|| cmp_ascii_case_insensitive(&a.name, &b.name))
                });
                let built: Arc<Vec<PlayerQueueEntry>> = Arc::new(
                    raw_channels
                        .into_iter()
                        .map(|ch| {
                            let num = non_empty_trimmed(ch.channel_number.or(ch.number));
                            let title = match num {
                                Some(n) => format!("{n} · {}", ch.name),
                                None => ch.name,
                            };
                            PlayerQueueEntry {
                                image_url: ch
                                    .image_tags
                                    .contains_key("Primary")
                                    .then(|| player_paths::image(&ch.id, "primary")),
                                id: ch.id,
                                title,
                                subtitle: ch
                                    .current_program
                                    .and_then(|p| non_empty_trimmed(p.name)),
                                kind: MediaKind::LiveTv,
                                season_number: None,
                                episode_number: None,
                                runtime_ticks: None,
                                resume_position_ticks: 0,
                                played: false,
                                played_percentage: None,
                            }
                        })
                        .collect(),
                );
                if !built.is_empty() {
                    state
                        .player
                        .cache_live_guide(&auth.session.user.id, Arc::clone(&built));
                }
                built
            }
        };
        let (prev, next) = if all_guide.len() > 1 {
            if let Some(pos) = all_guide.iter().position(|c| c.id == item_id) {
                let prev_idx = (pos + all_guide.len() - 1) % all_guide.len();
                let next_idx = (pos + 1) % all_guide.len();
                (
                    Some(all_guide[prev_idx].clone()),
                    Some(all_guide[next_idx].clone()),
                )
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };
        let guide = window_slice_around_id(&all_guide, &item_id, MAX_PLAYER_EPISODES, |c| &c.id);
        (guide, prev, next)
    } else if is_episode {
        let series_id_fallback = item.series_id.as_deref().filter(|s| is_safe_media_id(s));
        let queue: Vec<PlayerQueueEntry> = eps_items
            .into_iter()
            .filter(|ep| is_safe_media_id(&ep.id))
            .take(MAX_PLAYER_EPISODES)
            .map(|ep| {
                let ud = ep.user_data.as_ref();
                let img = if ep.image_tags.contains_key("Primary") {
                    Some(player_paths::image(&ep.id, "primary"))
                } else {
                    series_id_fallback.map(|sid| player_paths::image(sid, "primary"))
                };
                PlayerQueueEntry {
                    subtitle: format_episode_subtitle(
                        ep.series_name.as_deref(),
                        ep.parent_index_number,
                        ep.index_number,
                    ),
                    id: ep.id,
                    title: ep.name,
                    kind: MediaKind::Episode,
                    season_number: ep.parent_index_number,
                    episode_number: ep.index_number,
                    image_url: img,
                    runtime_ticks: ep.run_time_ticks,
                    resume_position_ticks: ud.map_or(0, |u| u.playback_position_ticks.max(0)),
                    played: ud.is_some_and(|u| u.played),
                    played_percentage: ud
                        .and_then(|u| u.played_percentage)
                        .map(|p| p.clamp(0.0, 100.0)),
                }
            })
            .collect();
        let (prev, next) = episode_neighbors(&queue, &item_id, item.parent_index_number);
        (queue, prev, next)
    } else {
        (Vec::new(), None, None)
    };

    let channel_number =
        non_empty_trimmed(item.channel_number.clone().or_else(|| item.number.clone()));
    let kind = map_media_kind(item.item_type.as_deref());
    let subtitle = match kind {
        MediaKind::Episode => format_episode_subtitle(
            item.series_name.as_deref(),
            item.parent_index_number,
            item.index_number,
        ),
        MediaKind::LiveTv => live_info
            .as_ref()
            .and_then(|l| l.program_title.clone())
            .or_else(|| channel_number.as_ref().map(|c| format!("Ch {c}"))),
        _ => item.production_year.map(|y| y.to_string()),
    };

    let series_id_safe = item
        .series_id
        .as_deref()
        .filter(|s| is_safe_media_id(s))
        .map(str::to_string);
    let image_url = if item.image_tags.contains_key("Primary") {
        Some(player_paths::image(&item_id, "primary"))
    } else if is_episode {
        series_id_safe
            .as_deref()
            .map(|sid| player_paths::image(sid, "primary"))
    } else {
        None
    };
    let backdrop_url = if !item.backdrop_image_tags.is_empty() {
        Some(player_paths::image(&item_id, "backdrop"))
    } else if let Some(pid) = item
        .parent_backdrop_item_id
        .as_deref()
        .filter(|s| is_safe_media_id(s))
    {
        Some(player_paths::image(pid, "backdrop"))
    } else if is_episode {
        series_id_safe
            .as_deref()
            .map(|sid| player_paths::image(sid, "backdrop"))
    } else {
        None
    };

    let ud = item.user_data.as_ref();
    let player_item = PlayerItem {
        id: item_id,
        title: item.name,
        kind,
        subtitle,
        series_id: series_id_safe,
        series_name: item.series_name,
        season_id: item.season_id.filter(|s| is_safe_media_id(s)),
        season_number: item.parent_index_number,
        episode_number: item.index_number,
        year: item.production_year,
        overview: non_empty_trimmed(item.overview),
        official_rating: non_empty_trimmed(item.official_rating),
        community_rating: item.community_rating,
        runtime_ticks: if is_live { None } else { item.run_time_ticks },
        resume_position_ticks: if is_live {
            0
        } else {
            ud.map_or(0, |u| u.playback_position_ticks.max(0))
        },
        played: ud.is_some_and(|u| u.played),
        played_percentage: ud
            .and_then(|u| u.played_percentage)
            .map(|p| p.clamp(0.0, 100.0)),
        is_favorite: ud.is_some_and(|u| u.is_favorite),
        image_url,
        backdrop_url,
        channel_number,
    };

    Ok(PlayerItemResponse {
        item: player_item,
        resolved_from,
        prefs,
        chapters,
        trickplay,
        segments,
        versions,
        previous,
        next,
        episodes,
        live: live_info,
    })
}

async fn resolve_item_summary(
    state: &AppState,
    auth: &AuthUser,
    base: &str,
    auth_header: &str,
    item_id: &str,
) -> ApiResult<ItemSummaryMeta> {
    if let Some(cached) = state.player.get_item_meta(&auth.session.user.id, item_id) {
        return Ok(cached);
    }
    let uid = urlencoding::encode(&auth.session.user.id);
    let url = format!("{base}/Items/{item_id}?userId={uid}&fields=MediaSources");
    let item: JfItemDto = jf_get_required(state, &url, auth_header, "Media item not found").await?;
    if !is_playable_type(item.item_type.as_deref()) {
        return Err(not_playable("This item cannot be played directly"));
    }
    let meta = summarize_item_meta(&item);
    state
        .player
        .cache_item_meta(&auth.session.user.id, item_id, meta.clone());
    Ok(meta)
}

fn collect_live_stream_ids(pb: &JfPlaybackInfoResponse) -> Vec<String> {
    let mut ids = Vec::new();
    for src in &pb.media_sources {
        if let Some(lsid) = src
            .live_stream_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !ids.iter().any(|existing| existing == lsid) {
                ids.push(lsid.to_string());
            }
        }
    }
    ids
}

/// Runs playback negotiation, registry insertion, and replaced/evicted/failed stream cleanup
/// inside a spawned task so client disconnects cannot cancel cleanup mid-flight.
pub async fn start_playback(
    state: Arc<AppState>,
    auth: AuthUser,
    item_id: String,
    req: PlaybackStartRequest,
) -> ApiResult<PlaybackSession> {
    let stamp = state.player.begin_start();
    tokio::spawn(async move { start_playback_inner(&state, &auth, &item_id, &req, stamp).await })
        .await
        .map_err(|e| ApiError::Internal(format!("Playback negotiation task failed: {e}")))?
}

async fn start_playback_inner(
    state: &AppState,
    auth: &AuthUser,
    item_id: &str,
    req: &PlaybackStartRequest,
    stamp: PlaybackStartStamp,
) -> ApiResult<PlaybackSession> {
    let base = jellyfin_base(state)?;
    let auth_header = build_auth_header(&auth.session.jf_device_id, Some(&auth.jf_access_token));
    let item_meta = resolve_item_summary(state, auth, base, &auth_header, item_id).await?;

    let burn_in = req.burn_in_subtitles && req.subtitle_stream_index != Some(-1);
    let device_profile =
        build_device_profile(&req.capabilities, req.max_streaming_bitrate, burn_in);
    let enable_direct_play = req.enable_direct_play.unwrap_or(true);
    let enable_direct_stream = req.enable_direct_stream.unwrap_or(true);
    let allow_video_stream_copy = req.allow_video_stream_copy.unwrap_or(true);
    let allow_audio_stream_copy = req.allow_audio_stream_copy.unwrap_or(true);
    let start_position_ticks = req.start_position_ticks.unwrap_or(0).max(0);

    // Jellyfin 12.4 ignores AudioStreamIndex and SubtitleStreamIndex in PlaybackInfoDto unless
    // MediaSourceId is also populated. Default to the item's primary non-live media source when
    // the caller specifies explicit track indices without specifying a version id.
    let explicit_tracks = req.audio_stream_index.is_some() || req.subtitle_stream_index.is_some();
    let effective_msid = req
        .media_source_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(if explicit_tracks {
            item_meta.default_media_source_id.as_deref()
        } else {
            None
        });

    let dto = JfPlaybackInfoDto {
        user_id: &auth.session.user.id,
        start_time_ticks: req.start_position_ticks.map(|_| start_position_ticks),
        media_source_id: effective_msid,
        audio_stream_index: req.audio_stream_index,
        subtitle_stream_index: req.subtitle_stream_index,
        max_streaming_bitrate: clamp_jellyfin_bitrate(req.max_streaming_bitrate),
        max_audio_channels: i32::from(effective_max_audio_channels(&req.capabilities)),
        device_profile: &device_profile,
        enable_direct_play,
        enable_direct_stream,
        enable_transcoding: true,
        allow_video_stream_copy,
        allow_audio_stream_copy,
        auto_open_live_stream: item_meta.is_live,
        always_burn_in_subtitle_when_transcoding: burn_in,
    };

    let url = format!("{base}/Items/{item_id}/PlaybackInfo");
    let resp = state
        .http
        .post(&url)
        .header("Authorization", &auth_header)
        .json(&dto)
        .send()
        .await
        .map_err(|err| {
            tracing::warn!(error = %err.without_url(), "Jellyfin PlaybackInfo POST failed");
            bad_gateway("Could not negotiate playback with Jellyfin")
        })?;

    let status = resp.status();
    if status == StatusCode::NOT_FOUND {
        return Err(not_playable("Media item not found"));
    }
    if status == StatusCode::BAD_REQUEST {
        tracing::warn!(status = 400, "Jellyfin PlaybackInfo returned HTTP 400");
        return Err(bad_gateway(
            "Jellyfin playback negotiation failed (HTTP 400)",
        ));
    }
    if status == StatusCode::UNAUTHORIZED {
        return Err(ApiError::Unauthorized(
            "Jellyfin session expired or invalid".into(),
        ));
    }
    if status == StatusCode::FORBIDDEN {
        return Err(not_allowed("Playback of this item is not allowed"));
    }
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Err(rate_limited("Jellyfin rate limit exceeded"));
    }
    if !status.is_success() {
        tracing::warn!(
            status = status.as_u16(),
            "Jellyfin PlaybackInfo returned error"
        );
        return Err(bad_gateway(format!(
            "Jellyfin playback negotiation failed (HTTP {})",
            status.as_u16()
        )));
    }

    let pb: JfPlaybackInfoResponse =
        read_json_bounded(resp, MAX_PLAYBACK_INFO_BYTES, "Jellyfin PlaybackInfo")
            .await
            .map_err(|err| {
                tracing::warn!(error = %err, "Failed decoding Jellyfin PlaybackInfo JSON");
                bad_gateway("Invalid playback negotiation response from Jellyfin")
            })?;
    let opened_live_stream_ids = collect_live_stream_ids(&pb);
    let ctx = TeardownCtx::from_state(state);

    let (session, outcome) = match finalize_playback_info(
        state,
        auth,
        item_id,
        req,
        item_meta,
        burn_in,
        enable_direct_play,
        enable_direct_stream,
        start_position_ticks,
        stamp,
        pb,
    ) {
        Ok(ok) => ok,
        Err(err) => {
            if !opened_live_stream_ids.is_empty() {
                close_live_streams_batch(
                    &ctx,
                    &auth.session.jf_device_id,
                    &auth.jf_access_token,
                    opened_live_stream_ids,
                )
                .await;
            }
            return Err(err);
        }
    };

    let replaced_fut = async {
        if let Some(old) = outcome.replaced {
            if !old.is_demo {
                if old.item_id != item_id {
                    // Switching to a different item (e.g. next episode): treat as a normal stop so
                    // Jellyfin records resume/played state and releases the live stream reference.
                    old.cancel();
                    report_stopped_and_close_ctx(&ctx, &old, false).await;
                } else {
                    // Same-item stream renegotiation: tear down the old transcode and ALWAYS release
                    // the old handle's live-stream reference (even when Jellyfin returns the same
                    // shared LiveStreamId, because AutoOpenLiveStream increments the consumer count).
                    let enc_fut = stop_active_encodings_ctx(&ctx, &old);
                    let close_fut = async {
                        if let Some(ref old_live) = old.live_stream_id {
                            close_live_stream_with_auth(&ctx, &old.jf_auth_header, old_live).await;
                        }
                    };
                    tokio::join!(enc_fut, close_fut);
                }
            }
        }
    };
    let evicted_fut = async {
        if !outcome.evicted.is_empty() {
            stop_handles_batch(&ctx, outcome.evicted, false).await;
        }
    };
    tokio::join!(replaced_fut, evicted_fut);

    Ok(session)
}

#[allow(clippy::too_many_arguments)]
fn finalize_playback_info(
    state: &AppState,
    auth: &AuthUser,
    item_id: &str,
    req: &PlaybackStartRequest,
    item_meta: ItemSummaryMeta,
    burn_in: bool,
    enable_direct_play: bool,
    enable_direct_stream: bool,
    start_position_ticks: i64,
    stamp: PlaybackStartStamp,
    pb: JfPlaybackInfoResponse,
) -> ApiResult<(PlaybackSession, InsertOutcome)> {
    if let Some(ref code) = pb.error_code {
        return match code.as_str() {
            "NotAllowed" => Err(not_allowed("Playback of this item is not allowed")),
            "NoCompatibleStream" => Err(no_compatible_stream(
                "No compatible stream is available for this browser",
            )),
            "RateLimitExceeded" => Err(rate_limited("Jellyfin playback rate limit exceeded")),
            other => {
                tracing::warn!(error_code = %other, "Unknown Jellyfin PlaybackErrorCode");
                Err(no_compatible_stream("Playback cannot start for this item"))
            }
        };
    }

    let chosen = match req
        .media_source_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(wanted) => pb
            .media_sources
            .into_iter()
            .find(|s| s.id == wanted)
            .ok_or_else(|| no_compatible_stream("Requested media version is unavailable"))?,
        None => pb
            .media_sources
            .into_iter()
            .next()
            .ok_or_else(|| no_compatible_stream("No playable media source was returned"))?,
    };

    if chosen.id.trim().is_empty() {
        return Err(bad_gateway(
            "Jellyfin returned a media source without an id",
        ));
    }

    let handle_id = generate_handle()?;
    let play_session_id = non_empty_trimmed(pb.play_session_id)
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
    let live_stream_id = non_empty_trimmed(chosen.live_stream_id.clone());
    let is_live = item_meta.is_live || chosen.is_infinite_stream;
    let can_seek = !is_live;

    let (play_method, stream, upstream, transcode_reasons) =
        if chosen.supports_direct_play && enable_direct_play {
            let mime = container_mime_type(chosen.container.as_deref()).to_string();
            let path_and_query = build_direct_upstream_path(
                item_id,
                chosen.container.as_deref(),
                &chosen.id,
                &auth.session.jf_device_id,
                chosen.etag.as_deref(),
                live_stream_id.as_deref(),
            );
            (
                PlayMethodKind::DirectPlay,
                PlaybackStream::Progressive {
                    url: player_paths::stream_direct(item_id, &handle_id),
                    mime_type: mime.clone(),
                },
                UpstreamStream::Direct {
                    path_and_query,
                    mime_type: mime,
                },
                Vec::new(),
            )
        } else if chosen.supports_direct_stream && enable_direct_stream {
            let mime = container_mime_type(chosen.container.as_deref()).to_string();
            let path_and_query = build_direct_upstream_path(
                item_id,
                chosen.container.as_deref(),
                &chosen.id,
                &auth.session.jf_device_id,
                chosen.etag.as_deref(),
                live_stream_id.as_deref(),
            );
            (
                PlayMethodKind::DirectStream,
                PlaybackStream::Progressive {
                    url: player_paths::stream_direct(item_id, &handle_id),
                    mime_type: mime.clone(),
                },
                UpstreamStream::Direct {
                    path_and_query,
                    mime_type: mime,
                },
                Vec::new(),
            )
        } else if chosen.supports_transcoding
            && chosen
                .transcoding_sub_protocol
                .as_deref()
                .is_some_and(|p| p.eq_ignore_ascii_case("hls"))
        {
            let raw_url = chosen
                .transcoding_url
                .as_deref()
                .ok_or_else(|| bad_gateway("Jellyfin omitted TranscodingUrl for HLS stream"))?;
            let (base_path, master_path, master_query) = split_hls_transcoding_url(raw_url)
                .ok_or_else(|| bad_gateway("Jellyfin returned an invalid HLS TranscodingUrl"))?;
            let reasons = extract_transcode_reasons(&master_query);
            (
                PlayMethodKind::Transcode,
                PlaybackStream::Hls {
                    url: player_paths::stream_hls_master(item_id, &handle_id),
                },
                UpstreamStream::Hls {
                    base_path,
                    master_path,
                    master_query,
                },
                reasons,
            )
        } else {
            return Err(no_compatible_stream(
                "No compatible direct or HLS stream is available for this item",
            ));
        };

    let selected_audio_index = req.audio_stream_index.or(chosen.default_audio_stream_index);
    let selected_subtitle_index = match req.subtitle_stream_index {
        Some(idx) if idx < 0 => None,
        Some(idx) => Some(idx),
        None => chosen.default_subtitle_stream_index.filter(|&i| i >= 0),
    };

    let mut video: Option<PlayerVideoStream> = None;
    let mut audio_tracks = Vec::new();
    let mut audio_track_codecs = HashMap::new();
    let mut subtitle_tracks = Vec::new();
    let mut stored_subtitles = HashMap::new();

    for ms in &chosen.media_streams {
        match ms.stream_type.as_deref() {
            Some("Video") if video.is_none() => {
                video = Some(PlayerVideoStream {
                    codec: ms.codec.as_deref().map(str::to_ascii_lowercase),
                    profile: ms.profile.clone(),
                    level: ms.level,
                    width: ms.width,
                    height: ms.height,
                    bit_depth: ms.bit_depth,
                    frame_rate: ms.average_frame_rate.or(ms.real_frame_rate),
                    bitrate: ms.bit_rate,
                    video_range: ms.video_range.clone(),
                    video_range_type: ms.video_range_type.clone(),
                    display_title: ms.display_title.clone(),
                });
            }
            Some("Audio") => {
                let codec = ms.codec.as_deref().map(str::to_ascii_lowercase);
                audio_track_codecs.insert(ms.index, codec.clone());
                let display_title = non_empty_trimmed(ms.display_title.clone())
                    .or_else(|| non_empty_trimmed(ms.title.clone()))
                    .or_else(|| ms.language.clone())
                    .unwrap_or_else(|| format!("Track {}", ms.index));
                audio_tracks.push(PlayerAudioTrack {
                    index: ms.index,
                    display_title,
                    title: non_empty_trimmed(ms.title.clone()),
                    language: non_empty_trimmed(ms.language.clone()),
                    codec,
                    channels: ms.channels,
                    channel_layout: non_empty_trimmed(ms.channel_layout.clone()),
                    bitrate: ms.bit_rate,
                    is_default: ms.is_default,
                });
            }
            Some("Subtitle") => {
                let codec_lower = ms
                    .codec
                    .as_deref()
                    .map(|c| c.trim().to_ascii_lowercase())
                    .unwrap_or_default();
                let delivery = map_subtitle_delivery(ms);
                let delivery_url = ms
                    .delivery_url
                    .as_deref()
                    .and_then(|u| validate_subtitle_delivery_url(u, item_id, &chosen.id, ms.index));
                let is_text = is_text_subtitle_codec(&codec_lower, ms.is_text_subtitle_stream);
                let is_bitmap_codec = matches!(
                    codec_lower.as_str(),
                    "pgssub" | "pgs" | "dvdsub" | "vobsub" | "dvbsub"
                );
                let bitmap_supported = match codec_lower.as_str() {
                    "pgssub" | "pgs" => req.capabilities.subtitles.pgs,
                    "dvdsub" | "vobsub" => req.capabilities.subtitles.vobsub,
                    "dvbsub" => req.capabilities.subtitles.dvb,
                    _ => false,
                };

                let renderer = if delivery == SubtitleDelivery::Encode {
                    SubtitleRenderer::BurnIn
                } else if matches!(codec_lower.as_str(), "ass" | "ssa") {
                    if req.capabilities.subtitles.ass {
                        SubtitleRenderer::Ass
                    } else {
                        SubtitleRenderer::Text
                    }
                } else if is_text {
                    SubtitleRenderer::Text
                } else if is_bitmap_codec
                    && bitmap_supported
                    && delivery == SubtitleDelivery::External
                    && delivery_url.is_some()
                {
                    SubtitleRenderer::Bitmap
                } else {
                    SubtitleRenderer::BurnIn
                };

                let events_url = matches!(renderer, SubtitleRenderer::Text | SubtitleRenderer::Ass)
                    .then(|| player_paths::subtitle(item_id, &handle_id, ms.index, "js"));
                let vtt_url = (is_text
                    && matches!(renderer, SubtitleRenderer::Text | SubtitleRenderer::Ass))
                .then(|| player_paths::subtitle(item_id, &handle_id, ms.index, "vtt"));
                let source_url = match renderer {
                    SubtitleRenderer::Ass => {
                        let ext = if codec_lower == "ssa" { "ssa" } else { "ass" };
                        Some(player_paths::subtitle(item_id, &handle_id, ms.index, ext))
                    }
                    SubtitleRenderer::Bitmap => {
                        let ext = bitmap_route_extension(&codec_lower, delivery_url.as_deref());
                        Some(player_paths::subtitle(item_id, &handle_id, ms.index, ext))
                    }
                    _ => None,
                };

                let codec_opt = (!codec_lower.is_empty()).then_some(codec_lower);
                stored_subtitles.insert(
                    ms.index,
                    StoredSubtitleTrack {
                        index: ms.index,
                        codec: codec_opt.clone(),
                        is_text,
                        is_bitmap: is_bitmap_codec,
                        is_burn_in: renderer == SubtitleRenderer::BurnIn
                            || delivery == SubtitleDelivery::Encode,
                        delivery_url,
                    },
                );
                let display_title = non_empty_trimmed(ms.display_title.clone())
                    .or_else(|| non_empty_trimmed(ms.title.clone()))
                    .or_else(|| ms.language.clone())
                    .unwrap_or_else(|| format!("Subtitle {}", ms.index));
                subtitle_tracks.push(PlayerSubtitleTrack {
                    index: ms.index,
                    display_title,
                    title: non_empty_trimmed(ms.title.clone()),
                    language: non_empty_trimmed(ms.language.clone()),
                    codec: codec_opt,
                    is_default: ms.is_default,
                    is_forced: ms.is_forced,
                    is_hearing_impaired: ms.is_hearing_impaired,
                    is_external: ms.is_external,
                    is_text,
                    delivery,
                    renderer,
                    events_url,
                    source_url,
                    vtt_url,
                });
            }
            _ => {}
        }
    }

    let mut fonts = Vec::new();
    let mut font_attachments = HashMap::new();
    for att in &chosen.media_attachments {
        if is_font_attachment(att) {
            let clean_url = att
                .delivery_url
                .as_deref()
                .and_then(|u| validate_attachment_delivery_url(u, item_id, &chosen.id, att.index));
            font_attachments.insert(att.index, clean_url);
            fonts.push(player_paths::attachment(item_id, &handle_id, att.index));
        }
    }

    let default_audio_codec = selected_audio_index
        .and_then(|idx| audio_track_codecs.get(&idx))
        .and_then(|c| c.clone())
        .or_else(|| audio_tracks.first().and_then(|t| t.codec.clone()));
    let now = Instant::now();
    let jf_auth_header =
        StreamHandle::build_jf_auth_header(&auth.session.jf_device_id, &auth.jf_access_token);
    let pinned_hls_query_suffix = StreamHandle::build_pinned_suffix(
        &auth.session.jf_device_id,
        &play_session_id,
        &chosen.id,
        live_stream_id.as_deref(),
    );
    let record = StreamHandle {
        handle: handle_id.clone(),
        session_token_hash: auth.session.token_hash.clone(),
        user_id: auth.session.user.id.clone(),
        item_id: item_id.to_string(),
        is_demo: false,
        jf_access_token: auth.jf_access_token.clone(),
        jf_device_id: auth.session.jf_device_id.clone(),
        jf_auth_header,
        pinned_hls_query_suffix,
        play_session_id,
        media_source_id: chosen.id.clone(),
        live_stream_id,
        upstream,
        allowed_hls_variants: RwLock::new(None),
        subtitles: stored_subtitles,
        font_attachments,
        play_method,
        is_live,
        can_seek,
        browser: req.capabilities.browser,
        media_kind: item_meta.media_kind,
        media_title: item_meta.media_title,
        media_detail: item_meta.media_detail,
        video_codec: video.as_ref().and_then(|v| v.codec.clone()),
        audio_codec: default_audio_codec,
        container: chosen.container.as_deref().map(str::to_ascii_lowercase),
        bitrate: chosen.bitrate,
        transcode_reasons: transcode_reasons.clone(),
        audio_track_codecs,
        burn_in_subtitles: burn_in,
        telemetry: Mutex::new(HandleTelemetry {
            selected_audio_index,
            selected_subtitle_index,
            position_ticks: start_position_ticks,
            is_paused: false,
        }),
        created_at: now,
        last_activity_ms: AtomicU64::new(now_epoch_ms()),
        cancel_tx: new_cancel_signal(),
    };

    let outcome = state
        .player
        .insert_if_active(record, stamp, req.replaces_handle.as_deref())
        .map_err(|_| ApiError::Unauthorized("Session expired or revoked".into()))?;

    let session = PlaybackSession {
        handle: handle_id,
        item_id: item_id.to_string(),
        media_source_id: chosen.id,
        play_method,
        stream,
        is_live,
        can_seek,
        runtime_ticks: if is_live {
            None
        } else {
            chosen.run_time_ticks.or(item_meta.runtime_ticks)
        },
        start_position_ticks,
        transcoding_offset_ticks: 0,
        transcode_reasons,
        container: chosen.container.as_deref().map(str::to_ascii_lowercase),
        bitrate: chosen.bitrate,
        video,
        audio_tracks,
        subtitle_tracks,
        selected_audio_index,
        selected_subtitle_index,
        fonts,
        max_streaming_bitrate: req.max_streaming_bitrate,
    };
    Ok((session, outcome))
}

fn build_direct_upstream_path(
    item_id: &str,
    container: Option<&str>,
    media_source_id: &str,
    device_id: &str,
    etag: Option<&str>,
    live_stream_id: Option<&str>,
) -> String {
    let base_path = match primary_container_token(container) {
        Some(ext) => format!("/Videos/{item_id}/stream.{ext}"),
        None => format!("/Videos/{item_id}/stream"),
    };
    let mut query = format!(
        "Static=true&mediaSourceId={}&deviceId={}",
        urlencoding::encode(media_source_id),
        urlencoding::encode(device_id),
    );
    if let Some(tag) = etag.map(str::trim).filter(|s| !s.is_empty()) {
        query.push_str("&Tag=");
        query.push_str(&urlencoding::encode(tag));
    }
    if let Some(lsid) = live_stream_id.map(str::trim).filter(|s| !s.is_empty()) {
        query.push_str("&LiveStreamId=");
        query.push_str(&urlencoding::encode(lsid));
    }
    format!("{base_path}?{query}")
}

fn build_session_report_body<'a>(
    handle: &'a StreamHandle,
    telem: HandleTelemetry,
    req: &PlaybackEventRequest,
) -> JfSessionReportBody<'a> {
    JfSessionReportBody {
        item_id: &handle.item_id,
        media_source_id: &handle.media_source_id,
        play_session_id: &handle.play_session_id,
        live_stream_id: handle.live_stream_id.as_deref(),
        play_method: play_method_to_jf(handle.play_method),
        position_ticks: telem.position_ticks.max(0),
        is_paused: telem.is_paused,
        is_muted: req.is_muted,
        volume_level: req.volume_level.min(100),
        audio_stream_index: req.audio_stream_index.or(telem.selected_audio_index),
        subtitle_stream_index: req.subtitle_stream_index.or(telem.selected_subtitle_index),
        can_seek: handle.can_seek,
        repeat_mode: "RepeatNone",
        playback_order: "Default",
    }
}

pub async fn handle_event(
    state: &AppState,
    auth: &AuthUser,
    item_id: &str,
    handle_id: &str,
    req: &PlaybackEventRequest,
    position_ticks: Option<i64>,
    is_paused: Option<bool>,
) -> ApiResult<PlaybackEventResponse> {
    if req.kind == PlaybackEventKind::Stop {
        let removed = state.player.remove_stopped(
            handle_id,
            &auth.session.token_hash,
            &auth.session.user.id,
            item_id,
            position_ticks,
        );
        if let Some(handle) = removed {
            report_stopped_and_close_detached(state, handle, req.failed).await;
            // Jellyfin has now recorded the resume point or watched state, so Home's
            // Continue watching and Up next must not be served from the 20 s cache.
            state
                .media_home_cache
                .invalidate_user(&auth.session.user.id);
        }
        return Ok(PlaybackEventResponse {
            ok: true,
            handle_alive: false,
        });
    }

    let handle = if req.kind == PlaybackEventKind::Ping {
        state
            .player
            .get_and_touch(
                handle_id,
                &auth.session.token_hash,
                &auth.session.user.id,
                item_id,
            )
            .ok_or_else(handle_expired)?
    } else {
        state
            .player
            .update_state(
                handle_id,
                &auth.session.token_hash,
                &auth.session.user.id,
                item_id,
                position_ticks,
                is_paused,
                req.audio_stream_index,
                req.subtitle_stream_index,
            )
            .ok_or_else(handle_expired)?
    };

    if handle.is_demo {
        return Ok(PlaybackEventResponse {
            ok: true,
            handle_alive: true,
        });
    }

    let base = jellyfin_base(state)?;

    // `Start` and progress-type reports set the device session's Now Playing, so they wait for a
    // stop still in flight on the same device (see `PlayerRegistry::device_report_lock`). Pings
    // don't touch Now Playing.
    let _report_guard = if req.kind == PlaybackEventKind::Ping {
        None
    } else {
        let report_lock = state.player.device_report_lock(&handle.jf_device_id);
        tokio::time::timeout(REPORT_ORDER_WAIT, report_lock.write_owned())
            .await
            .ok()
    };

    let resp = match req.kind {
        PlaybackEventKind::Start => {
            let telem = handle.telemetry_snapshot();
            let body = build_session_report_body(&handle, telem, req);
            state
                .http
                .post(format!("{base}/Sessions/Playing"))
                .header(header::AUTHORIZATION, handle.jf_auth_header.clone())
                .json(&body)
                .send()
                .await
        }
        PlaybackEventKind::Ping => {
            // Jellyfin 12.4 expects playSessionId strictly in the query string with no body.
            let url = format!(
                "{base}/Sessions/Playing/Ping?playSessionId={}",
                urlencoding::encode(&handle.play_session_id)
            );
            state
                .http
                .post(url)
                .header(header::AUTHORIZATION, handle.jf_auth_header.clone())
                .send()
                .await
        }
        PlaybackEventKind::Stop => unreachable!(),
        PlaybackEventKind::Progress
        | PlaybackEventKind::Pause
        | PlaybackEventKind::Unpause
        | PlaybackEventKind::Seek
        | PlaybackEventKind::VolumeChange
        | PlaybackEventKind::AudioTrackChange
        | PlaybackEventKind::SubtitleTrackChange
        | PlaybackEventKind::RateChange => {
            let telem = handle.telemetry_snapshot();
            let body = build_session_report_body(&handle, telem, req);
            state
                .http
                .post(format!("{base}/Sessions/Playing/Progress"))
                .header(header::AUTHORIZATION, handle.jf_auth_header.clone())
                .json(&body)
                .send()
                .await
        }
    };

    match resp {
        Ok(r) if r.status().is_success() => Ok(PlaybackEventResponse {
            ok: true,
            handle_alive: true,
        }),
        Ok(r) if r.status() == StatusCode::UNAUTHORIZED => Err(ApiError::Unauthorized(
            "Jellyfin session expired or invalid".into(),
        )),
        Ok(r) if r.status() == StatusCode::TOO_MANY_REQUESTS => {
            Err(rate_limited("Jellyfin rate limit exceeded"))
        }
        Ok(r) => {
            tracing::warn!(
                status = r.status().as_u16(),
                kind = ?req.kind,
                "Jellyfin playback event returned non-success status"
            );
            Err(bad_gateway(format!(
                "Jellyfin event reporting failed (HTTP {})",
                r.status().as_u16()
            )))
        }
        Err(err) => {
            tracing::warn!(error = %err.without_url(), kind = ?req.kind, "Jellyfin playback event failed");
            Err(bad_gateway("Could not report playback event to Jellyfin"))
        }
    }
}

pub async fn fetch_stats(
    state: &AppState,
    handle: &StreamHandle,
) -> ApiResult<PlaybackServerStats> {
    let base = jellyfin_base(state)?;
    let url = format!(
        "{base}/Sessions?deviceId={}",
        urlencoding::encode(&handle.jf_device_id)
    );
    let resp = state
        .http
        .get(&url)
        .header(header::AUTHORIZATION, handle.jf_auth_header.clone())
        .send()
        .await
        .map_err(|err| {
            tracing::warn!(error = %err.without_url(), "Jellyfin /Sessions stats lookup failed");
            bad_gateway("Could not load playback stats from Jellyfin")
        })?;

    let status = resp.status();
    if status == StatusCode::UNAUTHORIZED {
        return Err(ApiError::Unauthorized(
            "Jellyfin session expired or invalid".into(),
        ));
    }
    if status == StatusCode::FORBIDDEN {
        // Non-admin Jellyfin tokens may be restricted from listing sessions depending on version/config.
        return Ok(PlaybackServerStats {
            play_method: handle.play_method,
            transcoding: None,
        });
    }
    if !status.is_success() {
        return Err(bad_gateway(format!(
            "Jellyfin stats request failed (HTTP {})",
            status.as_u16()
        )));
    }

    let sessions: Vec<JfSessionDto> = resp.json().await.map_err(|err| {
        tracing::warn!(error = %err.without_url(), "Failed decoding Jellyfin /Sessions stats JSON");
        bad_gateway("Invalid playback stats response from Jellyfin")
    })?;

    let matched = sessions
        .iter()
        .find(|s| {
            s.play_state
                .as_ref()
                .and_then(|ps| ps.play_session_id.as_deref())
                == Some(handle.play_session_id.as_str())
        })
        .or_else(|| {
            let lsid = handle.live_stream_id.as_deref()?;
            sessions.iter().find(|s| {
                s.play_state
                    .as_ref()
                    .and_then(|ps| ps.live_stream_id.as_deref())
                    == Some(lsid)
            })
        })
        .or_else(|| {
            sessions.iter().find(|s| {
                s.now_playing_item.as_ref().and_then(|i| i.id.as_deref())
                    == Some(handle.item_id.as_str())
                    && s.play_state
                        .as_ref()
                        .and_then(|ps| ps.media_source_id.as_deref())
                        == Some(handle.media_source_id.as_str())
            })
        })
        .or_else(|| {
            sessions.iter().find(|s| {
                s.now_playing_item.as_ref().and_then(|i| i.id.as_deref())
                    == Some(handle.item_id.as_str())
            })
        });

    let Some(sess) = matched else {
        return Ok(PlaybackServerStats {
            play_method: handle.play_method,
            transcoding: None,
        });
    };

    let play_method = sess
        .play_state
        .as_ref()
        .and_then(|ps| map_play_method_str(ps.play_method.as_deref()))
        .unwrap_or(handle.play_method);
    let transcoding = sess
        .transcoding_info
        .as_ref()
        .map(|t| PlayerTranscodingInfo {
            video_codec: t.video_codec.clone(),
            audio_codec: t.audio_codec.clone(),
            container: t.container.clone(),
            is_video_direct: t.is_video_direct,
            is_audio_direct: t.is_audio_direct,
            bitrate: t.bitrate,
            framerate: t.framerate,
            completion_percentage: t.completion_percentage,
            width: t.width,
            height: t.height,
            audio_channels: t.audio_channels,
            hardware_acceleration: t
                .hardware_acceleration_type
                .as_deref()
                .filter(|h| !h.trim().is_empty() && !h.eq_ignore_ascii_case("none"))
                .map(str::to_string),
            transcode_reasons: t.transcode_reasons.clone(),
        });

    Ok(PlaybackServerStats {
        play_method,
        transcoding,
    })
}

pub async fn stop_active_encodings_ctx(ctx: &TeardownCtx, handle: &StreamHandle) {
    let Some(base) = ctx.base.as_deref() else {
        return;
    };
    let url = format!(
        "{base}/Videos/ActiveEncodings?deviceId={}&playSessionId={}",
        urlencoding::encode(&handle.jf_device_id),
        urlencoding::encode(&handle.play_session_id),
    );
    match ctx
        .http
        .delete(&url)
        .timeout(TEARDOWN_REQUEST_TIMEOUT)
        .header(header::AUTHORIZATION, handle.jf_auth_header.clone())
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {}
        Ok(resp) => {
            tracing::debug!(
                status = resp.status().as_u16(),
                "Best-effort DELETE /Videos/ActiveEncodings returned non-success"
            );
        }
        Err(err) => {
            tracing::debug!(error = %err.without_url(), "Best-effort DELETE /Videos/ActiveEncodings failed");
        }
    }
}

async fn close_live_stream_with_auth(
    ctx: &TeardownCtx,
    auth_header: &HeaderValue,
    live_stream_id: &str,
) {
    let Some(base) = ctx.base.as_deref() else {
        return;
    };
    let url = format!(
        "{base}/LiveStreams/Close?liveStreamId={}",
        urlencoding::encode(live_stream_id)
    );
    match ctx
        .http
        .post(&url)
        .timeout(TEARDOWN_REQUEST_TIMEOUT)
        .header(header::AUTHORIZATION, auth_header.clone())
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {}
        Ok(resp) => {
            tracing::debug!(
                status = resp.status().as_u16(),
                "Best-effort POST /LiveStreams/Close returned non-success"
            );
        }
        Err(err) => {
            tracing::debug!(error = %err.without_url(), "Best-effort POST /LiveStreams/Close failed");
        }
    }
}

pub async fn close_live_stream_raw(
    ctx: &TeardownCtx,
    device_id: &str,
    access_token: &str,
    live_stream_id: &str,
) {
    let auth_header = StreamHandle::build_jf_auth_header(device_id, access_token);
    close_live_stream_with_auth(ctx, &auth_header, live_stream_id).await;
}

async fn close_live_streams_batch(
    ctx: &TeardownCtx,
    device_id: &str,
    access_token: &str,
    live_stream_ids: Vec<String>,
) {
    let auth_header = StreamHandle::build_jf_auth_header(device_id, access_token);
    let auth_ref = &auth_header;
    futures::stream::iter(live_stream_ids)
        .for_each_concurrent(TEARDOWN_CONCURRENCY, |lsid| async move {
            close_live_stream_with_auth(ctx, auth_ref, &lsid).await;
        })
        .await;
}

/// Reports `/Sessions/Playing/Stopped` (with `LiveStreamId` when live). On Jellyfin 12.4 a
/// successful `Stopped` already releases one shared live-stream consumer reference, so
/// `POST /LiveStreams/Close` is called only as a fallback when `Stopped` fails (transport error
/// or non-2xx).
///
/// A `Stopped` answered with 500 is retried once. Jellyfin 12.4 can fail the request with an
/// internal "Broken pipe" when it writes `q` to an ffmpeg process that is exiting on its own (the
/// stop races the end of a remux). It detaches the transcoding job before that write and skips
/// its session update when the write throws, so the retry finds no job and clears Now Playing
/// (releasing the live stream, which the failed attempt never reached). A 502/503 from a proxy is
/// retried too, live handles included: the request most likely never reached Jellyfin, and the
/// only alternative, the `/LiveStreams/Close` fallback, releases the same consumer reference
/// without clearing Now Playing or stopping the encode. If a proxy error ever hides a `Stopped`
/// that did land, the stream is released more than once (each landed `Stopped`, then the
/// fallback), which can end a tuner stream another viewer shares. That takes a proxy failing
/// after forwarding the request, a pathological case the old fallback-only path shared.
pub async fn report_stopped_and_close_ctx(ctx: &TeardownCtx, handle: &StreamHandle, failed: bool) {
    if handle.is_demo {
        return;
    }
    let Some(base) = ctx.base.as_deref() else {
        return;
    };
    // Shared hold: concurrent stops don't wait for each other, but the next `Start` or progress
    // report on this device waits until this stop (including its retry) has landed.
    let report_lock = ctx.player.device_report_lock(&handle.jf_device_id);
    let report_guard = tokio::time::timeout(REPORT_ORDER_WAIT, report_lock.read())
        .await
        .ok();
    let telem = handle.telemetry_snapshot();
    let body = JfStoppedReportBody {
        item_id: &handle.item_id,
        media_source_id: &handle.media_source_id,
        play_session_id: &handle.play_session_id,
        live_stream_id: handle.live_stream_id.as_deref(),
        position_ticks: telem.position_ticks.max(0),
        failed,
    };

    let mut stopped_ok = false;
    for attempt in 0..2 {
        match ctx
            .http
            .post(format!("{base}/Sessions/Playing/Stopped"))
            .timeout(TEARDOWN_REQUEST_TIMEOUT)
            .header(header::AUTHORIZATION, handle.jf_auth_header.clone())
            .json(&body)
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                stopped_ok = true;
                break;
            }
            Ok(resp) => {
                let status = resp.status();
                tracing::debug!(
                    status = status.as_u16(),
                    attempt,
                    "Best-effort POST /Sessions/Playing/Stopped returned non-success"
                );
                if attempt == 0 && stopped_status_is_retryable(status) {
                    tokio::time::sleep(STOPPED_RETRY_DELAY).await;
                    continue;
                }
                break;
            }
            Err(err) => {
                // A transport error or timeout leaves the upstream outcome unknown, and a second
                // attempt could stall teardown for another request timeout (past the report
                // ordering bound), so fall through to the fallback instead.
                tracing::debug!(error = %err.without_url(), "Best-effort POST /Sessions/Playing/Stopped failed");
                break;
            }
        }
    }

    // Closing a live stream doesn't touch Now Playing, so the next report needn't wait for it.
    drop(report_guard);
    if !stopped_ok {
        if let Some(ref lsid) = handle.live_stream_id {
            close_live_stream_with_auth(ctx, &handle.jf_auth_header, lsid).await;
        }
    }
}

/// Whether a non-2xx `Stopped` answer means Jellyfin (or a proxy in front of it) most likely
/// failed before recording the stop, so one retry is worth it (see
/// [`report_stopped_and_close_ctx`]). 504 is excluded: the upstream may have finished.
fn stopped_status_is_retryable(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR
            | StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE
    )
}

/// Runs [`report_stopped_and_close_ctx`] with `AppState`'s HTTP client and Jellyfin URL on a
/// detached task and waits for it. The caller still sees the stop complete before it responds,
/// yet a client that disconnects mid-request (an unloading page, a service worker being shut
/// down) cannot cancel the report after the handle has already left the registry.
pub async fn report_stopped_and_close_detached(
    state: &AppState,
    handle: Arc<StreamHandle>,
    failed: bool,
) {
    let ctx = TeardownCtx::from_state(state);
    let task = tokio::spawn(async move {
        report_stopped_and_close_ctx(&ctx, &handle, failed).await;
    });
    if let Err(err) = task.await {
        tracing::debug!(error = %err, "Detached Stopped report task failed");
    }
}

/// Runs [`report_stopped_and_close_ctx`] across a batch of drained handles with bounded
/// concurrency ([`TEARDOWN_CONCURRENCY`]).
pub async fn stop_handles_batch(ctx: &TeardownCtx, handles: Vec<Arc<StreamHandle>>, failed: bool) {
    futures::stream::iter(handles)
        .for_each_concurrent(TEARDOWN_CONCURRENCY, |handle| async move {
            report_stopped_and_close_ctx(ctx, &handle, failed).await;
        })
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stopped_retry_covers_server_and_proxy_errors_only() {
        for status in [
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::BAD_GATEWAY,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            assert!(stopped_status_is_retryable(status), "{status}");
        }
        for status in [
            StatusCode::GATEWAY_TIMEOUT,
            StatusCode::NOT_FOUND,
            StatusCode::BAD_REQUEST,
            StatusCode::UNAUTHORIZED,
        ] {
            assert!(!stopped_status_is_retryable(status), "{status}");
        }
    }

    #[test]
    fn synthesizes_segments_whole_name_case_insensitive() {
        let chapters = vec![
            PlayerChapter {
                start_ticks: 0,
                name: "Cold Open".into(),
                image_url: None,
            },
            PlayerChapter {
                start_ticks: 50_000_000,
                name: "  INTRO ".into(),
                image_url: None,
            },
            PlayerChapter {
                start_ticks: 150_000_000,
                name: "Introduction to Heroes".into(),
                image_url: None,
            },
            PlayerChapter {
                start_ticks: 600_000_000,
                name: "Credits".into(),
                image_url: None,
            },
        ];
        let segs = synthesize_segments_from_chapters(&chapters, Some(750_000_000));
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].kind, MediaSegmentKind::Intro);
        assert_eq!(segs[0].start_ticks, 50_000_000);
        assert_eq!(segs[0].end_ticks, 150_000_000);
        assert_eq!(segs[1].kind, MediaSegmentKind::Outro);
        assert_eq!(segs[1].start_ticks, 600_000_000);
        assert_eq!(segs[1].end_ticks, 750_000_000);
    }

    #[test]
    fn episode_neighbors_skip_specials_unless_watching_special() {
        let ep = |id: &str, season: u32, num: u32| PlayerQueueEntry {
            id: id.into(),
            title: id.into(),
            season_number: Some(season),
            episode_number: Some(num),
            ..Default::default()
        };
        let list = vec![
            ep("s0e1", 0, 1),
            ep("s1e1", 1, 1),
            ep("s0e2", 0, 2),
            ep("s1e2", 1, 2),
        ];
        let (prev, next) = episode_neighbors(&list, "s1e1", Some(1));
        assert!(prev.is_none());
        assert_eq!(next.unwrap().id, "s1e2");

        let (sp_prev, sp_next) = episode_neighbors(&list, "s0e2", Some(0));
        assert_eq!(sp_prev.unwrap().id, "s1e1");
        assert_eq!(sp_next.unwrap().id, "s1e2");
    }

    #[test]
    fn channel_numbers_sort_numerically() {
        let mut nums = vec![Some("206"), Some("4.1"), Some("101"), Some("4.2"), None];
        nums.sort_by(|a, b| compare_channel_numbers(*a, *b));
        assert_eq!(
            nums,
            vec![Some("4.1"), Some("4.2"), Some("101"), Some("206"), None]
        );
    }

    #[test]
    fn select_trickplay_prefers_item_id_then_default_msid_then_smallest_key() {
        let info = |w: u32| JfTrickplayInfo {
            width: w,
            height: 180,
            tile_width: 5,
            tile_height: 5,
            thumbnail_count: 10,
            interval: 10_000,
        };
        let mut item = JfItemDto {
            id: "item1234567890abcdef1234567890ab".into(),
            media_sources: vec![JfMediaSource {
                id: "ms-default.1".into(),
                ..Default::default()
            }],
            trickplay: HashMap::from([
                ("z-key".into(), HashMap::from([("320".into(), info(320))])),
                ("a-key".into(), HashMap::from([("320".into(), info(320))])),
            ]),
            ..Default::default()
        };
        // Neither item.id nor default msid present -> smallest key with ?msid=
        let smallest = select_trickplay(&item).unwrap();
        assert_eq!(
            smallest.sheet_url_template,
            "/api/hub/media/item1234567890abcdef1234567890ab/trickplay/320/{index}.jpg?msid=a-key"
        );
        // Default msid present -> preferred over lexicographically smaller key, with ?msid=
        item.trickplay.insert(
            "ms-default.1".into(),
            HashMap::from([("320".into(), info(320))]),
        );
        let by_msid = select_trickplay(&item).unwrap();
        assert_eq!(
            by_msid.sheet_url_template,
            "/api/hub/media/item1234567890abcdef1234567890ab/trickplay/320/{index}.jpg?msid=ms-default.1"
        );
        // item.id present -> preferred and omits ?msid=
        item.trickplay
            .insert(item.id.clone(), HashMap::from([("320".into(), info(320))]));
        let by_item = select_trickplay(&item).unwrap();
        assert_eq!(
            by_item.sheet_url_template,
            "/api/hub/media/item1234567890abcdef1234567890ab/trickplay/320/{index}.jpg"
        );
    }

    #[test]
    fn rfc3339_comparison_handles_offsets_and_fallback() {
        assert!(rfc3339_gte(
            "2026-12-11T17:30:00+01:00",
            "2026-12-11T16:30:00.0000000Z"
        ));
        assert!(!rfc3339_gte(
            "2026-12-11T17:29:59+01:00",
            "2026-12-11T16:30:00Z"
        ));
        assert!(rfc3339_gte(
            "2026-12-11T16:30:00.5Z",
            "2026-12-11T16:30:00.1000000Z"
        ));
        assert!(rfc3339_eq(
            "2026-12-11T17:00:00+01:00",
            "2026-12-11T16:00:00.000Z"
        ));
        assert!(rfc3339_gte("not-a-date-b", "not-a-date-a"));
    }

    #[test]
    fn window_around_id_centers_within_bounds() {
        let items: Vec<String> = (0..300).map(|i| format!("ep-{i}")).collect();
        let win = window_around_id(items, "ep-250", 200, String::as_str);
        assert_eq!(win.len(), 200);
        assert_eq!(win.first().unwrap(), "ep-100");
        assert_eq!(win.last().unwrap(), "ep-299");
        assert!(win.iter().any(|id| id == "ep-250"));
    }

    #[test]
    fn map_user_prefs_maps_subtitle_management_policy() {
        let regular = map_user_prefs(Some(JfUserMe {
            configuration: Some(JfUserConfiguration::default()),
            policy: Some(JfUserPolicy {
                is_administrator: false,
                enable_subtitle_management: false,
            }),
        }));
        assert!(!regular.can_manage_subtitles);

        let delegated = map_user_prefs(Some(JfUserMe {
            configuration: Some(JfUserConfiguration::default()),
            policy: Some(JfUserPolicy {
                is_administrator: false,
                enable_subtitle_management: true,
            }),
        }));
        assert!(delegated.can_manage_subtitles);

        // Admin without Configuration still gets can_manage_subtitles = true.
        let admin_no_cfg = map_user_prefs(Some(JfUserMe {
            configuration: None,
            policy: Some(JfUserPolicy {
                is_administrator: true,
                enable_subtitle_management: false,
            }),
        }));
        assert!(admin_no_cfg.can_manage_subtitles);
        assert!(admin_no_cfg.play_default_audio_track);

        assert!(!map_user_prefs(None).can_manage_subtitles);
    }
}
