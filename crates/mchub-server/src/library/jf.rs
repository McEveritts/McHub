//! Upstream Jellyfin 12.4 queries and Favorite/Played mutations for Native Library.
//!
//! All upstream calls authenticate strictly with the caller's own Jellyfin token via
//! `crate::jellyfin::build_auth_header` (never `JELLYFIN_API_KEY`).

use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use crate::jellyfin::{build_auth_header, read_json_bounded};
use crate::library::LibraryItemsParams;
use crate::player::jf::jellyfin_base;
use crate::state::AppState;
use axum::http::StatusCode;
use chrono::{DateTime, Datelike, NaiveDate, Utc};
use mchub_models::{
    is_safe_media_id, library_paths, EpisodeEntry, LibraryChildrenResponse, LibraryFilter,
    LibraryGenre, LibraryGenresResponse, LibraryItem, LibraryItemsResponse, LibraryKind,
    LibraryOrder, LibrarySimilarResponse, LibrarySort, LibraryView, LibraryViewsResponse,
    MediaKind, PersonCredit, SeasonEntry, SeriesEpisodesResponse, TitleDetailResponse,
    TitleMediaSpecs, TitleTrailer, UserDataStatus, MAX_SIMILAR_ITEMS, MAX_TITLE_CAST,
    MAX_TITLE_CREW,
};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

const MAX_LIBRARY_DETAIL_BYTES: usize = 2 * 1024 * 1024;
const MAX_LIBRARY_LIST_BYTES: usize = 4 * 1024 * 1024;
const MAX_REMOTE_TRAILER_URL_LEN: usize = 2048;
const SERIES_EPISODES_FALLBACK_LIMIT: usize = 500;

const LIST_ITEM_FIELDS: &str = "Overview,Genres,ProductionYear,OfficialRating,CommunityRating,RunTimeTicks,UserData,ChildCount,RecursiveItemCount";
const DETAIL_ITEM_FIELDS: &str = "Overview,Genres,Taglines,People,MediaSources,MediaStreams,RemoteTrailers,LocalTrailerCount,Chapters,ProductionYear,PremiereDate,OfficialRating,CommunityRating,CriticRating,RunTimeTicks,UserData,ChildCount,RecursiveItemCount,Studios,ParentId,SeriesId,SeasonId";

// ---------------------------------------------------------------------------------------------
// Jellyfin 12.4 wire DTOs
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfViewsEnvelope {
    items: Vec<JfViewDto>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfViewDto {
    id: String,
    name: String,
    collection_type: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfGenresEnvelope {
    items: Vec<JfGenreDto>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfGenreDto {
    id: String,
    name: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfUserData {
    playback_position_ticks: i64,
    is_favorite: bool,
    played: bool,
    played_percentage: Option<f32>,
    unplayed_item_count: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfPersonDto {
    id: Option<String>,
    name: String,
    role: Option<String>,
    #[serde(rename = "Type")]
    person_type: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfRemoteTrailer {
    url: Option<String>,
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum JfNamedItem {
    Object {
        #[serde(rename = "Name", default)]
        name: String,
    },
    Plain(String),
}

impl JfNamedItem {
    fn into_name(self) -> String {
        match self {
            JfNamedItem::Object { name } => name,
            JfNamedItem::Plain(name) => name,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfMediaSource {
    container: Option<String>,
    default_audio_stream_index: Option<i32>,
    media_streams: Vec<JfMediaStream>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfMediaStream {
    #[serde(rename = "Type")]
    stream_type: Option<String>,
    index: i32,
    codec: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    video_range: Option<String>,
    video_range_type: Option<String>,
    language: Option<String>,
    localized_language: Option<String>,
    channels: Option<u32>,
    channel_layout: Option<String>,
    is_default: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfItemDto {
    id: String,
    name: String,
    #[serde(rename = "Type")]
    item_type: Option<String>,
    overview: Option<String>,
    genres: Vec<String>,
    taglines: Vec<String>,
    people: Vec<JfPersonDto>,
    studios: Vec<JfNamedItem>,
    media_sources: Vec<JfMediaSource>,
    media_streams: Vec<JfMediaStream>,
    container: Option<String>,
    remote_trailers: Vec<JfRemoteTrailer>,
    local_trailer_count: Option<u32>,
    production_year: Option<u32>,
    end_date: Option<String>,
    premiere_date: Option<String>,
    official_rating: Option<String>,
    community_rating: Option<f32>,
    critic_rating: Option<f32>,
    run_time_ticks: Option<i64>,
    user_data: Option<JfUserData>,
    child_count: Option<u32>,
    recursive_item_count: Option<u32>,
    parent_id: Option<String>,
    series_id: Option<String>,
    series_name: Option<String>,
    season_id: Option<String>,
    parent_index_number: Option<u32>,
    index_number: Option<u32>,
    image_tags: HashMap<String, String>,
    backdrop_image_tags: Vec<String>,
    parent_backdrop_item_id: Option<String>,
    location_type: Option<String>,
    is_unaired: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfItemsEnvelope {
    items: Vec<JfItemDto>,
    total_record_count: Option<usize>,
}

// ---------------------------------------------------------------------------------------------
// Bounded upstream HTTP helpers (user-token-only)
// ---------------------------------------------------------------------------------------------

fn user_auth_header(auth: &AuthUser) -> String {
    build_auth_header(&auth.session.jf_device_id, Some(&auth.jf_access_token))
}

async fn jf_get_bounded_required<T: serde::de::DeserializeOwned>(
    state: &AppState,
    url: &str,
    auth_header: &str,
    max_bytes: usize,
    not_found_msg: &str,
    bad_req_as_not_found: bool,
    context: &str,
) -> ApiResult<T> {
    let resp = state
        .http
        .get(url)
        .header("Authorization", auth_header)
        .send()
        .await
        .map_err(|err| {
            tracing::warn!(error = %err.without_url(), context, "Jellyfin library GET failed");
            ApiError::BadGateway("Could not reach Jellyfin server".into())
        })?;
    let status = resp.status();
    match status {
        StatusCode::OK => read_json_bounded(resp, max_bytes, context).await,
        StatusCode::NOT_FOUND => Err(ApiError::NotFound(not_found_msg.into())),
        StatusCode::BAD_REQUEST if bad_req_as_not_found => {
            Err(ApiError::NotFound(not_found_msg.into()))
        }
        StatusCode::BAD_REQUEST => Err(ApiError::BadRequest(
            "Invalid library request parameters".into(),
        )),
        StatusCode::UNAUTHORIZED => Err(ApiError::Unauthorized(
            "Jellyfin session expired or invalid".into(),
        )),
        StatusCode::FORBIDDEN => Err(ApiError::Forbidden(
            "Access to this library item is not allowed".into(),
        )),
        StatusCode::TOO_MANY_REQUESTS => Err(ApiError::TooManyRequests(
            "Jellyfin rate limit exceeded".into(),
        )),
        _ => {
            tracing::warn!(
                status = status.as_u16(),
                context,
                "Unexpected Jellyfin library status"
            );
            Err(ApiError::BadGateway(format!(
                "Jellyfin request failed (HTTP {})",
                status.as_u16()
            )))
        }
    }
}

async fn jf_get_bounded_optional<T: serde::de::DeserializeOwned>(
    state: &AppState,
    url: &str,
    auth_header: &str,
    max_bytes: usize,
    context: &str,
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
    read_json_bounded(resp, max_bytes, context).await.ok()
}

async fn jf_mutate_user_data(
    state: &AppState,
    method: reqwest::Method,
    url: &str,
    auth_header: &str,
    fallback: UserDataStatus,
    context: &str,
) -> ApiResult<UserDataStatus> {
    let resp = state
        .http
        .request(method, url)
        .header("Authorization", auth_header)
        .send()
        .await
        .map_err(|err| {
            tracing::warn!(error = %err.without_url(), context, "Jellyfin user data mutation failed");
            ApiError::BadGateway("Could not reach Jellyfin server".into())
        })?;
    let status = resp.status();
    match status {
        StatusCode::OK => {
            let dto: JfUserData =
                read_json_bounded(resp, MAX_LIBRARY_DETAIL_BYTES, context).await?;
            Ok(map_user_data(Some(&dto), None))
        }
        StatusCode::NO_CONTENT => Ok(fallback),
        StatusCode::NOT_FOUND | StatusCode::BAD_REQUEST => {
            Err(ApiError::NotFound("Media item not found".into()))
        }
        StatusCode::UNAUTHORIZED => Err(ApiError::Unauthorized(
            "Jellyfin session expired or invalid".into(),
        )),
        StatusCode::FORBIDDEN => Err(ApiError::Forbidden(
            "You do not have permission to update this item".into(),
        )),
        StatusCode::TOO_MANY_REQUESTS => Err(ApiError::TooManyRequests(
            "Jellyfin rate limit exceeded".into(),
        )),
        _ => {
            tracing::warn!(
                status = status.as_u16(),
                context,
                "Unexpected Jellyfin mutation status"
            );
            Err(ApiError::BadGateway(format!(
                "Jellyfin request failed (HTTP {})",
                status.as_u16()
            )))
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Mapping & sanitization helpers
// ---------------------------------------------------------------------------------------------

pub(crate) fn non_empty_trimmed(opt: Option<String>) -> Option<String> {
    opt.and_then(|s| {
        let t = s.trim();
        if t.is_empty() {
            None
        } else {
            Some(t.to_string())
        }
    })
}

pub(crate) fn ticks_to_minutes(ticks: Option<i64>) -> Option<u32> {
    ticks
        .filter(|&t| t > 0)
        .map(|t| (t / 600_000_000) as u32)
        .filter(|&m| m > 0)
}

pub(crate) fn format_duration_short(minutes: u32) -> String {
    let h = minutes / 60;
    let m = minutes % 60;
    if h > 0 && m > 0 {
        format!("{h}h {m:02}m")
    } else if h > 0 {
        format!("{h}h")
    } else {
        format!("{m}m")
    }
}

pub(crate) fn format_episode_play_label(
    season: Option<u32>,
    episode: Option<u32>,
    resume_ticks: i64,
) -> String {
    let verb = if resume_ticks > 0 { "Resume" } else { "Play" };
    match (season, episode) {
        (Some(s), Some(e)) => format!("{verb} S{s}E{e}"),
        (None, Some(e)) => format!("{verb} E{e}"),
        _ => verb.to_string(),
    }
}

pub(crate) fn build_jellyfin_url(public_jf: Option<&str>, item_id: &str) -> Option<String> {
    if !is_safe_media_id(item_id) {
        return None;
    }
    public_jf.map(|base| {
        let base = base.trim_end_matches('/');
        format!("{base}/web/index.html#!/details?id={item_id}")
    })
}

fn include_item_types_for_kind(kind: LibraryKind) -> &'static str {
    match kind {
        LibraryKind::Movies => "Movie",
        LibraryKind::Shows => "Series",
        LibraryKind::Collections => "BoxSet",
        LibraryKind::Favorites => "Movie,Series,BoxSet",
    }
}

fn jellyfin_sort_by(sort: LibrarySort) -> &'static str {
    match sort {
        LibrarySort::Name => "SortName",
        LibrarySort::Added => "DateCreated",
        LibrarySort::Released => "PremiereDate",
        LibrarySort::Rating => "CommunityRating",
        LibrarySort::Runtime => "Runtime",
    }
}

fn jellyfin_sort_order(order: LibraryOrder) -> &'static str {
    match order {
        LibraryOrder::Asc => "Ascending",
        LibraryOrder::Desc => "Descending",
    }
}

fn normalize_item_type(raw: Option<&str>) -> String {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) if t.eq_ignore_ascii_case("Movie") => "Movie".to_string(),
        Some(t) if t.eq_ignore_ascii_case("Series") => "Series".to_string(),
        Some(t) if t.eq_ignore_ascii_case("BoxSet") => "BoxSet".to_string(),
        Some(t) if t.eq_ignore_ascii_case("Episode") => "Episode".to_string(),
        Some(t) if t.eq_ignore_ascii_case("Season") => "Season".to_string(),
        Some(t) if t.eq_ignore_ascii_case("Video") => "Video".to_string(),
        Some(t) if t.eq_ignore_ascii_case("MusicVideo") => "MusicVideo".to_string(),
        Some(t) => t.to_string(),
        None => "Item".to_string(),
    }
}

fn map_media_kind(item_type: &str) -> MediaKind {
    match item_type {
        "Movie" => MediaKind::Movie,
        "Series" => MediaKind::Series,
        "Episode" => MediaKind::Episode,
        "TvChannel" => MediaKind::LiveTv,
        _ => MediaKind::General,
    }
}

fn map_user_data(dto: Option<&JfUserData>, runtime_ticks: Option<i64>) -> UserDataStatus {
    let Some(ud) = dto else {
        return UserDataStatus::default();
    };
    let resume_position_ticks = ud.playback_position_ticks.max(0);
    let played_percentage = ud
        .played_percentage
        .filter(|p| p.is_finite() && *p > 0.0)
        .map(|p| p.clamp(0.0, 100.0))
        .or_else(|| {
            if resume_position_ticks > 0 {
                runtime_ticks.filter(|&rt| rt > 0).map(|rt| {
                    ((resume_position_ticks as f64 / rt as f64) * 100.0).clamp(0.0, 100.0) as f32
                })
            } else {
                None
            }
        });
    UserDataStatus {
        is_favorite: ud.is_favorite,
        played: ud.played,
        resume_position_ticks,
        played_percentage,
        unplayed_count: ud.unplayed_item_count,
    }
}

fn item_image_urls(item: &JfItemDto) -> (Option<String>, Option<String>) {
    let image_url = if !is_safe_media_id(&item.id) {
        None
    } else if item.image_tags.contains_key("Primary") {
        Some(library_paths::image(&item.id, "primary"))
    } else if item.image_tags.contains_key("Thumb") {
        Some(library_paths::image(&item.id, "thumb"))
    } else {
        None
    };

    let backdrop_url = if is_safe_media_id(&item.id) && !item.backdrop_image_tags.is_empty() {
        Some(library_paths::image(&item.id, "backdrop"))
    } else {
        item.parent_backdrop_item_id
            .as_deref()
            .filter(|s| is_safe_media_id(s))
            .map(|pid| library_paths::image(pid, "backdrop"))
    };

    (image_url, backdrop_url)
}

fn build_library_subtitle(
    item: &JfItemDto,
    item_type: &str,
    runtime_minutes: Option<u32>,
    child_count: Option<u32>,
) -> Option<String> {
    match item_type {
        "BoxSet" => child_count.map(|n| {
            if n == 1 {
                "1 title".to_string()
            } else {
                format!("{n} titles")
            }
        }),
        "Series" => {
            let seasons_part = child_count.filter(|&n| n > 0).map(|n| {
                if n == 1 {
                    "1 Season".to_string()
                } else {
                    format!("{n} Seasons")
                }
            });
            let genre_part = item
                .genres
                .first()
                .map(|g| g.trim())
                .filter(|g| !g.is_empty())
                .map(str::to_string);
            match (seasons_part, genre_part) {
                (Some(s), Some(g)) => Some(format!("{s} · {g}")),
                (Some(s), None) => Some(s),
                (None, Some(g)) => Some(g),
                (None, None) => item.production_year.map(|y| y.to_string()),
            }
        }
        "Episode" => {
            let code = match (item.parent_index_number, item.index_number) {
                (Some(s), Some(e)) => Some(format!("S{s:02}E{e:02}")),
                (None, Some(e)) => Some(format!("Ep {e}")),
                _ => None,
            };
            match (
                item.series_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
                code,
            ) {
                (Some(series), Some(c)) => Some(format!("{series} · {c}")),
                (Some(series), None) => Some(series.to_string()),
                (None, Some(c)) => Some(c),
                (None, None) => item.production_year.map(|y| y.to_string()),
            }
        }
        _ => match (item.production_year, runtime_minutes) {
            (Some(y), Some(m)) => Some(format!("{y} · {}", format_duration_short(m))),
            (Some(y), None) => Some(y.to_string()),
            (None, Some(m)) => Some(format_duration_short(m)),
            (None, None) => None,
        },
    }
}

fn map_library_item(item: JfItemDto, public_jf: Option<&str>) -> Option<LibraryItem> {
    if !is_safe_media_id(&item.id) {
        return None;
    }
    let item_type = normalize_item_type(item.item_type.as_deref());
    let is_collection = item_type == "BoxSet";
    let kind = map_media_kind(&item_type);
    let runtime_ticks = item.run_time_ticks.filter(|&t| t > 0);
    let runtime_minutes = ticks_to_minutes(runtime_ticks);
    let child_count = if is_collection {
        item.child_count.or(item.recursive_item_count)
    } else {
        item.child_count
    };
    let subtitle = build_library_subtitle(&item, &item_type, runtime_minutes, child_count);
    let (image_url, backdrop_url) = item_image_urls(&item);
    let user_data = map_user_data(item.user_data.as_ref(), runtime_ticks);
    let jellyfin_url = build_jellyfin_url(public_jf, &item.id);
    let genres = item
        .genres
        .into_iter()
        .map(|g| g.trim().to_string())
        .filter(|g| !g.is_empty())
        .collect();

    Some(LibraryItem {
        id: item.id,
        title: item.name,
        kind,
        item_type,
        is_collection,
        subtitle,
        year: item.production_year,
        runtime_minutes,
        runtime_ticks,
        community_rating: item.community_rating.filter(|r| r.is_finite() && *r > 0.0),
        official_rating: non_empty_trimmed(item.official_rating),
        genres,
        overview: non_empty_trimmed(item.overview),
        image_url,
        backdrop_url,
        is_favorite: user_data.is_favorite,
        played: user_data.played,
        played_percentage: user_data.played_percentage,
        resume_position_ticks: user_data.resume_position_ticks,
        unplayed_count: user_data.unplayed_count,
        child_count,
        jellyfin_url,
    })
}

fn parse_year_from_iso(raw: Option<&str>) -> Option<u32> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return u32::try_from(dt.year()).ok().filter(|&y| y > 0);
    }
    trimmed.get(..4)?.parse::<u32>().ok().filter(|&y| y > 0)
}

fn is_future_premiere_date(raw: Option<&str>, now: DateTime<Utc>) -> bool {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return dt.with_timezone(&Utc) > now;
    }
    if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        return date > now.date_naive();
    }
    false
}

fn is_virtual_location(location_type: Option<&str>) -> bool {
    location_type
        .map(str::trim)
        .is_some_and(|l| l.eq_ignore_ascii_case("Virtual"))
}

pub(crate) fn sanitize_remote_trailer_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_REMOTE_TRAILER_URL_LEN
        || trimmed.chars().any(char::is_control)
    {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    if parsed.scheme() != "https" {
        return None;
    }
    if !parsed.has_host() || !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    Some(parsed.to_string())
}

fn extract_cast_and_crew(people: Vec<JfPersonDto>) -> (Vec<PersonCredit>, Vec<PersonCredit>) {
    let mut cast = Vec::new();
    let mut crew = Vec::new();

    for person in people {
        let name = person.name.trim().to_string();
        if name.is_empty() {
            continue;
        }
        let Some(raw_kind) = person.person_type.as_deref().map(str::trim) else {
            continue;
        };

        let safe_id = person
            .id
            .as_deref()
            .map(str::trim)
            .filter(|id| is_safe_media_id(id))
            .map(str::to_string);
        let image_url = safe_id.as_deref().map(library_paths::person_image);
        let role = non_empty_trimmed(person.role);

        if raw_kind.eq_ignore_ascii_case("Actor") {
            if cast.len() < MAX_TITLE_CAST {
                cast.push(PersonCredit {
                    id: safe_id,
                    name,
                    role,
                    kind: "Actor".to_string(),
                    image_url,
                });
            }
        } else if let Some(normalized_crew_kind) = match raw_kind.to_ascii_lowercase().as_str() {
            "director" => Some("Director"),
            "writer" => Some("Writer"),
            "producer" => Some("Producer"),
            "creator" => Some("Creator"),
            _ => None,
        } {
            if crew.len() < MAX_TITLE_CREW {
                crew.push(PersonCredit {
                    id: safe_id,
                    name,
                    role,
                    kind: normalized_crew_kind.to_string(),
                    image_url,
                });
            }
        }

        if cast.len() >= MAX_TITLE_CAST && crew.len() >= MAX_TITLE_CREW {
            break;
        }
    }

    (cast, crew)
}

fn format_resolution(width: Option<u32>, height: Option<u32>) -> Option<String> {
    let w = width.unwrap_or(0);
    let h = height.unwrap_or(0);
    if w == 0 && h == 0 {
        return None;
    }
    let label = if w >= 3800 || h >= 2000 {
        "4K".to_string()
    } else if w >= 2500 || h >= 1400 {
        "1440p".to_string()
    } else if w >= 1800 || h >= 1000 {
        "1080p".to_string()
    } else if w >= 1200 || h >= 700 {
        "720p".to_string()
    } else if h >= 500 {
        "576p".to_string()
    } else if h >= 400 {
        "480p".to_string()
    } else if h > 0 {
        format!("{h}p")
    } else {
        format!("{w}w")
    };
    Some(label)
}

fn format_hdr_label(video_range_type: Option<&str>, video_range: Option<&str>) -> Option<String> {
    let range_type = video_range_type.map(str::trim).unwrap_or("");
    let upper_type = range_type.to_ascii_uppercase();
    if upper_type.contains("DOVI") || upper_type.contains("DOLBY") {
        return Some("Dolby Vision".to_string());
    }
    if upper_type.contains("HDR10PLUS") || upper_type.contains("HDR10+") {
        return Some("HDR10+".to_string());
    }
    if upper_type.contains("HDR10") {
        return Some("HDR10".to_string());
    }
    if upper_type.contains("HLG") {
        return Some("HLG".to_string());
    }
    if upper_type == "HDR" {
        return Some("HDR".to_string());
    }

    let range = video_range.map(str::trim).unwrap_or("");
    if range.eq_ignore_ascii_case("HDR") {
        return Some("HDR".to_string());
    }
    None
}

fn format_video_codec(raw: Option<&str>) -> Option<String> {
    let codec = raw?.trim();
    if codec.is_empty() {
        return None;
    }
    let label = match codec.to_ascii_lowercase().as_str() {
        "hevc" | "h265" | "h.265" => "HEVC".to_string(),
        "h264" | "h.264" | "avc" => "H.264".to_string(),
        "av1" => "AV1".to_string(),
        "vp9" => "VP9".to_string(),
        "vp8" => "VP8".to_string(),
        "mpeg4" => "MPEG-4".to_string(),
        "mpeg2video" | "mpeg2" => "MPEG-2".to_string(),
        "vc1" => "VC-1".to_string(),
        _ => codec.to_ascii_uppercase(),
    };
    Some(label)
}

fn format_audio_codec(raw: Option<&str>) -> Option<String> {
    let codec = raw?.trim();
    if codec.is_empty() {
        return None;
    }
    let lower = codec.to_ascii_lowercase();
    let label = match lower.as_str() {
        "truehd" => "TrueHD".to_string(),
        "dts" | "dca" => "DTS".to_string(),
        "eac3" | "ec3" => "EAC3".to_string(),
        "ac3" => "AC3".to_string(),
        "aac" => "AAC".to_string(),
        "flac" => "FLAC".to_string(),
        "opus" => "Opus".to_string(),
        "mp3" => "MP3".to_string(),
        "vorbis" => "Vorbis".to_string(),
        "alac" => "ALAC".to_string(),
        _ if lower.starts_with("pcm") => "PCM".to_string(),
        _ => codec.to_ascii_uppercase(),
    };
    Some(label)
}

fn format_audio_channels(channel_layout: Option<&str>, channels: Option<u32>) -> Option<String> {
    if let Some(ch) = channels {
        match ch {
            8 => return Some("7.1".to_string()),
            6 => return Some("5.1".to_string()),
            2 => return Some("Stereo".to_string()),
            1 => return Some("Mono".to_string()),
            _ => {}
        }
    }
    if let Some(layout) = channel_layout.map(str::trim).filter(|s| !s.is_empty()) {
        let lower = layout.to_ascii_lowercase();
        if lower.starts_with("7.1") {
            return Some("7.1".to_string());
        }
        if lower.starts_with("5.1") {
            return Some("5.1".to_string());
        }
        if lower == "stereo" || lower == "2.0" {
            return Some("Stereo".to_string());
        }
        if lower == "mono" || lower == "1.0" {
            return Some("Mono".to_string());
        }
        if lower == "quad" {
            return Some("Quad".to_string());
        }
        return Some(layout.to_string());
    }
    channels.filter(|&c| c > 0).map(|c| format!("{c}ch"))
}

fn format_language_label(localized: Option<&str>, code: Option<&str>) -> Option<String> {
    if let Some(loc) = localized.map(str::trim).filter(|s| !s.is_empty()) {
        if !loc.eq_ignore_ascii_case("undefined") && !loc.eq_ignore_ascii_case("und") {
            return Some(loc.to_string());
        }
    }
    let raw = code.map(str::trim).filter(|s| !s.is_empty())?;
    let lower = raw.to_ascii_lowercase();
    if lower == "und" || lower == "undefined" {
        return None;
    }
    let mapped = match lower.as_str() {
        "eng" | "en" => "English",
        "spa" | "es" => "Spanish",
        "fre" | "fra" | "fr" => "French",
        "ger" | "deu" | "de" => "German",
        "ita" | "it" => "Italian",
        "por" | "pt" => "Portuguese",
        "jpn" | "ja" => "Japanese",
        "kor" | "ko" => "Korean",
        "chi" | "zho" | "zh" => "Chinese",
        "ara" | "ar" => "Arabic",
        "dut" | "nld" | "nl" => "Dutch",
        "pol" | "pl" => "Polish",
        "rus" | "ru" => "Russian",
        "swe" | "sv" => "Swedish",
        "nor" | "no" | "nob" => "Norwegian",
        "dan" | "da" => "Danish",
        "fin" | "fi" => "Finnish",
        "tur" | "tr" => "Turkish",
        "hin" | "hi" => "Hindi",
        "heb" | "he" => "Hebrew",
        "ces" | "cze" | "cs" => "Czech",
        "hun" | "hu" => "Hungarian",
        "ron" | "rum" | "ro" => "Romanian",
        "ell" | "gre" | "el" => "Greek",
        "ukr" | "uk" => "Ukrainian",
        "vie" | "vi" => "Vietnamese",
        "tha" | "th" => "Thai",
        "ind" | "id" => "Indonesian",
        _ => return Some(raw.to_ascii_uppercase()),
    };
    Some(mapped.to_string())
}

fn format_container(raw: Option<&str>) -> Option<String> {
    let first = raw?.split(',').map(str::trim).find(|s| !s.is_empty())?;
    Some(first.to_ascii_uppercase())
}

fn compute_media_specs(item: &JfItemDto) -> Option<TitleMediaSpecs> {
    let default_source = item.media_sources.first();
    let version_count = if !item.media_sources.is_empty() {
        item.media_sources.len()
    } else if !item.media_streams.is_empty() {
        1
    } else {
        return None;
    };

    let streams: &[JfMediaStream] = match default_source {
        Some(src) if !src.media_streams.is_empty() => &src.media_streams,
        _ => &item.media_streams,
    };

    let video_stream = streams
        .iter()
        .filter(|s| {
            s.stream_type
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case("Video"))
        })
        .find(|s| s.is_default)
        .or_else(|| {
            streams.iter().find(|s| {
                s.stream_type
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case("Video"))
            })
        });

    let default_audio_idx = default_source.and_then(|s| s.default_audio_stream_index);
    let audio_stream = default_audio_idx
        .and_then(|idx| {
            streams.iter().find(|s| {
                s.index == idx
                    && s.stream_type
                        .as_deref()
                        .is_some_and(|t| t.eq_ignore_ascii_case("Audio"))
            })
        })
        .or_else(|| {
            streams
                .iter()
                .filter(|s| {
                    s.stream_type
                        .as_deref()
                        .is_some_and(|t| t.eq_ignore_ascii_case("Audio"))
                })
                .find(|s| s.is_default)
        })
        .or_else(|| {
            streams.iter().find(|s| {
                s.stream_type
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case("Audio"))
            })
        });

    let mut subtitle_languages = Vec::new();
    let mut seen_subs = HashSet::new();
    for stream in streams {
        if stream
            .stream_type
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("Subtitle"))
        {
            if let Some(label) = format_language_label(
                stream.localized_language.as_deref(),
                stream.language.as_deref(),
            ) {
                let key = label.to_ascii_lowercase();
                if seen_subs.insert(key) {
                    subtitle_languages.push(label);
                }
            }
        }
    }

    let resolution = video_stream.and_then(|v| format_resolution(v.width, v.height));
    let hdr = video_stream
        .and_then(|v| format_hdr_label(v.video_range_type.as_deref(), v.video_range.as_deref()));
    let video_codec = video_stream.and_then(|v| format_video_codec(v.codec.as_deref()));
    let audio_codec = audio_stream.and_then(|a| format_audio_codec(a.codec.as_deref()));
    let audio_channels =
        audio_stream.and_then(|a| format_audio_channels(a.channel_layout.as_deref(), a.channels));
    let container = format_container(
        default_source
            .and_then(|s| s.container.as_deref())
            .or(item.container.as_deref()),
    );

    if resolution.is_none()
        && hdr.is_none()
        && video_codec.is_none()
        && audio_codec.is_none()
        && audio_channels.is_none()
        && subtitle_languages.is_empty()
        && container.is_none()
        && version_count == 0
    {
        return None;
    }

    Some(TitleMediaSpecs {
        resolution,
        hdr,
        video_codec,
        audio_codec,
        audio_channels,
        subtitle_languages,
        container,
        version_count,
    })
}

fn map_and_sort_seasons(raw_seasons: Vec<JfItemDto>) -> Vec<SeasonEntry> {
    let mut keyed: Vec<((u8, u32, String), SeasonEntry)> = raw_seasons
        .into_iter()
        .filter(|s| is_safe_media_id(&s.id))
        .map(|s| {
            let trimmed_name = s.name.trim().to_string();
            let is_specials = s.index_number == Some(0)
                || (s.index_number.is_none() && trimmed_name.eq_ignore_ascii_case("Specials"));
            let season_number = if is_specials {
                0
            } else {
                s.index_number.unwrap_or(0)
            };
            let bucket = if is_specials {
                2u8
            } else if s.index_number.is_some() {
                0u8
            } else {
                1u8
            };
            let display_name = if !trimmed_name.is_empty() {
                trimmed_name
            } else if is_specials {
                "Specials".to_string()
            } else {
                format!("Season {season_number}")
            };
            let image_url = s
                .image_tags
                .contains_key("Primary")
                .then(|| library_paths::image(&s.id, "primary"));
            let ud = s.user_data.as_ref();
            let entry = SeasonEntry {
                id: s.id,
                name: display_name.clone(),
                season_number,
                episode_count: s.recursive_item_count.or(s.child_count),
                unplayed_count: ud.and_then(|u| u.unplayed_item_count),
                played: ud.is_some_and(|u| u.played),
                image_url,
            };
            (
                (bucket, season_number, display_name.to_ascii_lowercase()),
                entry,
            )
        })
        .collect();

    keyed.sort_by(|(ka, _), (kb, _)| ka.cmp(kb));
    keyed.into_iter().map(|(_, entry)| entry).collect()
}

fn map_episode_entry(
    ep: JfItemDto,
    fallback_season_id: Option<&str>,
    now: DateTime<Utc>,
) -> Option<EpisodeEntry> {
    if !is_safe_media_id(&ep.id) {
        return None;
    }
    let runtime_ticks = ep.run_time_ticks.filter(|&t| t > 0);
    let runtime_minutes = ticks_to_minutes(runtime_ticks);
    let user_data = map_user_data(ep.user_data.as_ref(), runtime_ticks);
    let is_missing = is_virtual_location(ep.location_type.as_deref());
    let premiere_date = non_empty_trimmed(ep.premiere_date);
    let is_unaired =
        ep.is_unaired.unwrap_or(false) || is_future_premiere_date(premiere_date.as_deref(), now);
    let image_url = if ep.image_tags.contains_key("Primary") {
        Some(library_paths::image(&ep.id, "primary"))
    } else if ep.image_tags.contains_key("Thumb") {
        Some(library_paths::image(&ep.id, "thumb"))
    } else {
        None
    };
    let season_id = ep
        .season_id
        .as_deref()
        .filter(|s| is_safe_media_id(s))
        .map(str::to_string)
        .or_else(|| fallback_season_id.map(str::to_string));

    Some(EpisodeEntry {
        id: ep.id,
        title: ep.name,
        season_id,
        season_number: ep.parent_index_number,
        episode_number: ep.index_number,
        overview: non_empty_trimmed(ep.overview),
        premiere_date,
        runtime_ticks,
        runtime_minutes,
        community_rating: ep.community_rating.filter(|r| r.is_finite() && *r > 0.0),
        image_url,
        user_data,
        is_missing,
        is_unaired,
    })
}

async fn resolve_series_play_target(
    state: &AppState,
    base: &str,
    uid: &str,
    series_id: &str,
    auth_header: &str,
    next_up: Option<JfItemsEnvelope>,
) -> (Option<String>, Option<String>, i64) {
    if let Some(ep) = next_up.and_then(|env| {
        env.items.into_iter().find(|ep| {
            is_safe_media_id(&ep.id) && !is_virtual_location(ep.location_type.as_deref())
        })
    }) {
        let resume_ticks = ep
            .user_data
            .as_ref()
            .map_or(0, |u| u.playback_position_ticks.max(0));
        let label =
            format_episode_play_label(ep.parent_index_number, ep.index_number, resume_ticks);
        return (Some(ep.id), Some(label), resume_ticks);
    }

    let eps_url = format!(
        "{base}/Shows/{series_id}/Episodes?userId={uid}&EnableUserData=true&Limit={SERIES_EPISODES_FALLBACK_LIMIT}"
    );
    let Some(env) = jf_get_bounded_optional::<JfItemsEnvelope>(
        state,
        &eps_url,
        auth_header,
        MAX_LIBRARY_LIST_BYTES,
        "Jellyfin series episodes fallback",
    )
    .await
    else {
        return (None, None, 0);
    };

    let playable: Vec<JfItemDto> = env
        .items
        .into_iter()
        .filter(|ep| is_safe_media_id(&ep.id) && !is_virtual_location(ep.location_type.as_deref()))
        .collect();

    let chosen = playable
        .iter()
        .find(|ep| {
            ep.parent_index_number != Some(0) && !ep.user_data.as_ref().is_some_and(|u| u.played)
        })
        .or_else(|| {
            playable
                .iter()
                .find(|ep| !ep.user_data.as_ref().is_some_and(|u| u.played))
        })
        .or_else(|| playable.iter().find(|ep| ep.parent_index_number != Some(0)))
        .or_else(|| playable.first());

    match chosen {
        Some(ep) => {
            let resume_ticks = ep
                .user_data
                .as_ref()
                .map_or(0, |u| u.playback_position_ticks.max(0));
            let label =
                format_episode_play_label(ep.parent_index_number, ep.index_number, resume_ticks);
            (Some(ep.id.clone()), Some(label), resume_ticks)
        }
        None => (None, None, 0),
    }
}

// ---------------------------------------------------------------------------------------------
// Public endpoint drivers
// ---------------------------------------------------------------------------------------------

pub async fn fetch_views(state: &AppState, auth: &AuthUser) -> ApiResult<LibraryViewsResponse> {
    if let Some(cached) = state.library.get_cached_views(&auth.session.user.id) {
        return Ok(LibraryViewsResponse { views: cached });
    }

    let base = jellyfin_base(state)?;
    let auth_header = user_auth_header(auth);
    let uid = urlencoding::encode(&auth.session.user.id);
    let url = format!("{base}/UserViews?userId={uid}");

    let env: JfViewsEnvelope = jf_get_bounded_required(
        state,
        &url,
        &auth_header,
        MAX_LIBRARY_DETAIL_BYTES,
        "Library views not found",
        false,
        "Jellyfin library views",
    )
    .await?;

    let views: Vec<LibraryView> = env
        .items
        .into_iter()
        .filter_map(|v| {
            if !is_safe_media_id(&v.id) {
                return None;
            }
            let ct = v.collection_type?.trim().to_ascii_lowercase();
            if !matches!(ct.as_str(), "movies" | "tvshows" | "boxsets") {
                return None;
            }
            let name = non_empty_trimmed(Some(v.name)).unwrap_or_else(|| ct.clone());
            Some(LibraryView {
                id: v.id,
                name,
                collection_type: ct,
            })
        })
        .collect();

    state
        .library
        .set_cached_views(&auth.session.user.id, views.clone());
    Ok(LibraryViewsResponse { views })
}

pub async fn fetch_items(
    state: &AppState,
    auth: &AuthUser,
    params: &LibraryItemsParams,
) -> ApiResult<LibraryItemsResponse> {
    let base = jellyfin_base(state)?;
    let auth_header = user_auth_header(auth);
    let uid = urlencoding::encode(&auth.session.user.id);
    let public_jf = state.config.effective_jellyfin_public_url();

    let include_types = include_item_types_for_kind(params.kind);
    let sort_by = jellyfin_sort_by(params.sort);
    let sort_order = jellyfin_sort_order(params.order);

    let mut filters: Vec<&'static str> = Vec::new();
    if params.kind == LibraryKind::Favorites {
        filters.push("IsFavorite");
    }
    match params.filter {
        LibraryFilter::All => {}
        LibraryFilter::Unplayed => filters.push("IsUnplayed"),
        LibraryFilter::Played => filters.push("IsPlayed"),
        LibraryFilter::Resumable => filters.push("IsResumable"),
        LibraryFilter::Favorites => {
            if !filters.contains(&"IsFavorite") {
                filters.push("IsFavorite");
            }
        }
    }

    let mut url = format!(
        "{base}/Items?userId={uid}&IncludeItemTypes={include_types}&Recursive=true&SortBy={sort_by}&SortOrder={sort_order}&StartIndex={}&Limit={}&EnableUserData=true&Fields={LIST_ITEM_FIELDS}&ImageTypeLimit=1&EnableImageTypes=Primary,Backdrop,Thumb",
        params.start_index, params.limit
    );
    if !filters.is_empty() {
        url.push_str("&Filters=");
        url.push_str(&filters.join(","));
    }
    if let Some(ref view_id) = params.view {
        url.push_str("&ParentId=");
        url.push_str(view_id);
    }
    if let Some(ref genre_id) = params.genre {
        url.push_str("&GenreIds=");
        url.push_str(genre_id);
    }

    let env: JfItemsEnvelope = jf_get_bounded_required(
        state,
        &url,
        &auth_header,
        MAX_LIBRARY_LIST_BYTES,
        "Library items not found",
        false,
        "Jellyfin library items",
    )
    .await?;

    let raw_count = env.items.len();
    let items: Vec<LibraryItem> = env
        .items
        .into_iter()
        .filter_map(|item| map_library_item(item, public_jf))
        .collect();
    let total_count = env
        .total_record_count
        .unwrap_or_else(|| params.start_index.saturating_add(raw_count));
    let has_more = raw_count > 0 && params.start_index.saturating_add(raw_count) < total_count;

    Ok(LibraryItemsResponse {
        items,
        total_count,
        start_index: params.start_index,
        limit: params.limit,
        has_more,
    })
}

pub async fn fetch_genres(
    state: &AppState,
    auth: &AuthUser,
    kind: LibraryKind,
    view: Option<&str>,
) -> ApiResult<LibraryGenresResponse> {
    let include_types = include_item_types_for_kind(kind);
    let cache_key = format!(
        "{}\0{}\0{}",
        auth.session.user.id,
        include_types,
        view.unwrap_or("")
    );
    if let Some(cached) = state.library.get_cached_genres(&cache_key) {
        return Ok(LibraryGenresResponse { genres: cached });
    }

    let base = jellyfin_base(state)?;
    let auth_header = user_auth_header(auth);
    let uid = urlencoding::encode(&auth.session.user.id);

    let mut url = format!("{base}/Genres?userId={uid}&IncludeItemTypes={include_types}");
    if let Some(view_id) = view {
        url.push_str("&ParentId=");
        url.push_str(view_id);
    }

    let env: JfGenresEnvelope = jf_get_bounded_required(
        state,
        &url,
        &auth_header,
        MAX_LIBRARY_DETAIL_BYTES,
        "Library genres not found",
        false,
        "Jellyfin library genres",
    )
    .await?;

    let mut seen = HashSet::new();
    let mut genres: Vec<LibraryGenre> = env
        .items
        .into_iter()
        .filter_map(|g| {
            if !is_safe_media_id(&g.id) || !seen.insert(g.id.clone()) {
                return None;
            }
            let name = non_empty_trimmed(Some(g.name))?;
            Some(LibraryGenre { id: g.id, name })
        })
        .collect();
    genres.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });

    state.library.set_cached_genres(&cache_key, genres.clone());
    Ok(LibraryGenresResponse { genres })
}

pub async fn fetch_item_detail(
    state: &AppState,
    auth: &AuthUser,
    requested_id: &str,
) -> ApiResult<TitleDetailResponse> {
    let base = jellyfin_base(state)?;
    let auth_header = user_auth_header(auth);
    let uid = urlencoding::encode(&auth.session.user.id);
    let public_jf = state.config.effective_jellyfin_public_url();

    let initial_url =
        format!("{base}/Items/{requested_id}?userId={uid}&Fields={DETAIL_ITEM_FIELDS}");
    let initial: JfItemDto = jf_get_bounded_required(
        state,
        &initial_url,
        &auth_header,
        MAX_LIBRARY_DETAIL_BYTES,
        "Title not found",
        true,
        "Jellyfin title detail",
    )
    .await?;

    let initial_type = normalize_item_type(initial.item_type.as_deref());
    let (item, resolved_season_id, resolved_episode_id) = match initial_type.as_str() {
        "Episode" => {
            let ep_id = is_safe_media_id(&initial.id).then(|| initial.id.clone());
            let season_id = initial
                .season_id
                .as_deref()
                .or(initial.parent_id.as_deref())
                .filter(|s| is_safe_media_id(s))
                .map(str::to_string);
            if let Some(series_id) = initial.series_id.as_deref().filter(|s| is_safe_media_id(s)) {
                let series_url =
                    format!("{base}/Items/{series_id}?userId={uid}&Fields={DETAIL_ITEM_FIELDS}");
                let series: JfItemDto = jf_get_bounded_required(
                    state,
                    &series_url,
                    &auth_header,
                    MAX_LIBRARY_DETAIL_BYTES,
                    "Parent series not found",
                    true,
                    "Jellyfin parent series detail",
                )
                .await?;
                (series, season_id, ep_id)
            } else {
                (initial, season_id, ep_id)
            }
        }
        "Season" => {
            let season_id = is_safe_media_id(&initial.id).then(|| initial.id.clone());
            if let Some(series_id) = initial
                .series_id
                .as_deref()
                .or(initial.parent_id.as_deref())
                .filter(|s| is_safe_media_id(s))
            {
                let series_url =
                    format!("{base}/Items/{series_id}?userId={uid}&Fields={DETAIL_ITEM_FIELDS}");
                let series: JfItemDto = jf_get_bounded_required(
                    state,
                    &series_url,
                    &auth_header,
                    MAX_LIBRARY_DETAIL_BYTES,
                    "Parent series not found",
                    true,
                    "Jellyfin parent series detail",
                )
                .await?;
                (series, season_id, None)
            } else {
                (initial, season_id, None)
            }
        }
        _ => (initial, None, None),
    };

    if !is_safe_media_id(&item.id) {
        return Err(ApiError::BadGateway(
            "Jellyfin returned an invalid media item ID".into(),
        ));
    }

    let item_type = normalize_item_type(item.item_type.as_deref());
    let kind = map_media_kind(&item_type);
    let runtime_ticks = item.run_time_ticks.filter(|&t| t > 0);
    let runtime_minutes = ticks_to_minutes(runtime_ticks);
    let user_data = map_user_data(item.user_data.as_ref(), runtime_ticks);
    let (image_url, backdrop_url) = item_image_urls(&item);
    let jellyfin_url = build_jellyfin_url(public_jf, &item.id);
    let media_specs = compute_media_specs(&item);
    let end_year = parse_year_from_iso(item.end_date.as_deref());
    let premiere_date = non_empty_trimmed(item.premiere_date.clone());
    let official_rating = non_empty_trimmed(item.official_rating.clone());
    let community_rating = item.community_rating.filter(|r| r.is_finite() && *r > 0.0);
    let critic_rating = item.critic_rating.filter(|r| r.is_finite() && *r > 0.0);
    let overview = non_empty_trimmed(item.overview.clone());
    let tagline = item
        .taglines
        .iter()
        .map(|t| t.trim())
        .find(|t| !t.is_empty())
        .map(str::to_string);
    let genres: Vec<String> = item
        .genres
        .iter()
        .map(|g| g.trim().to_string())
        .filter(|g| !g.is_empty())
        .collect();

    let mut seen_studios = HashSet::new();
    let mut studios = Vec::new();
    for studio in item.studios {
        let name = studio.into_name();
        let trimmed = name.trim();
        if !trimmed.is_empty() && seen_studios.insert(trimmed.to_ascii_lowercase()) {
            studios.push(trimmed.to_string());
        }
    }

    let (cast, crew) = extract_cast_and_crew(item.people);

    let should_fetch_local_trailers = item.local_trailer_count.unwrap_or(0) > 0;
    let is_series = item_type == "Series";

    let local_trailers_fut = async {
        if !should_fetch_local_trailers {
            return Vec::new();
        }
        let trailers_url = format!("{base}/Items/{}/LocalTrailers?userId={uid}", item.id);
        jf_get_bounded_optional::<Vec<JfItemDto>>(
            state,
            &trailers_url,
            &auth_header,
            MAX_LIBRARY_DETAIL_BYTES,
            "Jellyfin local trailers",
        )
        .await
        .unwrap_or_default()
    };

    let seasons_fut = async {
        if !is_series {
            return Vec::new();
        }
        let seasons_url = format!(
            "{base}/Shows/{}/Seasons?userId={uid}&EnableUserData=true&Fields=Overview,UserData",
            item.id
        );
        jf_get_bounded_optional::<JfItemsEnvelope>(
            state,
            &seasons_url,
            &auth_header,
            MAX_LIBRARY_LIST_BYTES,
            "Jellyfin series seasons",
        )
        .await
        .map(|env| map_and_sort_seasons(env.items))
        .unwrap_or_default()
    };

    let next_up_fut = async {
        if !is_series {
            return None;
        }
        let next_up_url = format!(
            "{base}/Shows/NextUp?seriesId={}&userId={uid}&limit=1&EnableUserData=true",
            item.id
        );
        jf_get_bounded_optional::<JfItemsEnvelope>(
            state,
            &next_up_url,
            &auth_header,
            MAX_LIBRARY_DETAIL_BYTES,
            "Jellyfin series next up",
        )
        .await
    };

    let (local_trailers, seasons, next_up) =
        tokio::join!(local_trailers_fut, seasons_fut, next_up_fut);

    let mut trailers = Vec::new();
    for lt in local_trailers {
        if is_safe_media_id(&lt.id) {
            trailers.push(TitleTrailer {
                name: non_empty_trimmed(Some(lt.name)).unwrap_or_else(|| "Trailer".to_string()),
                local_item_id: Some(lt.id),
                remote_url: None,
            });
        }
    }
    for rt in item.remote_trailers {
        if let Some(raw_url) = rt.url.as_deref() {
            if let Some(safe_url) = sanitize_remote_trailer_url(raw_url) {
                trailers.push(TitleTrailer {
                    name: non_empty_trimmed(rt.name)
                        .unwrap_or_else(|| "Official Trailer".to_string()),
                    local_item_id: None,
                    remote_url: Some(safe_url),
                });
            }
        }
    }

    let (play_item_id, play_label, play_resume_ticks) = match item_type.as_str() {
        "Series" => {
            resolve_series_play_target(state, base, &uid, &item.id, &auth_header, next_up).await
        }
        "Movie" | "Video" | "Episode" | "MusicVideo" => {
            let resume = user_data.resume_position_ticks;
            let label = if resume > 0 {
                "Resume".to_string()
            } else {
                "Play".to_string()
            };
            (Some(item.id.clone()), Some(label), resume)
        }
        _ => (None, None, 0),
    };

    let child_count = match item_type.as_str() {
        "BoxSet" => item.child_count.or(item.recursive_item_count),
        "Series" => item
            .child_count
            .or_else(|| (!seasons.is_empty()).then_some(seasons.len() as u32)),
        _ => item.child_count,
    };

    Ok(TitleDetailResponse {
        id: item.id,
        title: item.name,
        kind,
        item_type,
        year: item.production_year,
        end_year,
        premiere_date,
        official_rating,
        community_rating,
        critic_rating,
        runtime_ticks,
        runtime_minutes,
        genres,
        studios,
        tagline,
        overview,
        image_url,
        backdrop_url,
        jellyfin_url,
        user_data,
        play_item_id,
        play_label,
        play_resume_ticks,
        resolved_season_id,
        resolved_episode_id,
        cast,
        crew,
        media_specs,
        trailers,
        seasons,
        child_count,
    })
}

pub async fn fetch_series_episodes(
    state: &AppState,
    auth: &AuthUser,
    series_id: &str,
    requested_season_id: Option<&str>,
) -> ApiResult<SeriesEpisodesResponse> {
    let base = jellyfin_base(state)?;
    let auth_header = user_auth_header(auth);
    let uid = urlencoding::encode(&auth.session.user.id);

    let seasons_url = format!(
        "{base}/Shows/{series_id}/Seasons?userId={uid}&EnableUserData=true&Fields=Overview,UserData"
    );
    let seasons_env: JfItemsEnvelope = jf_get_bounded_required(
        state,
        &seasons_url,
        &auth_header,
        MAX_LIBRARY_LIST_BYTES,
        "Series not found",
        true,
        "Jellyfin series seasons",
    )
    .await?;

    let seasons = map_and_sort_seasons(seasons_env.items);
    let active_season_id = requested_season_id
        .and_then(|req_sid| {
            seasons
                .iter()
                .find(|s| s.id == req_sid)
                .map(|s| s.id.clone())
        })
        .or_else(|| {
            seasons
                .iter()
                .find(|s| s.season_number > 0)
                .map(|s| s.id.clone())
        })
        .or_else(|| seasons.first().map(|s| s.id.clone()));

    let episodes = if let Some(ref sid) = active_season_id {
        let eps_url = format!(
            "{base}/Shows/{series_id}/Episodes?userId={uid}&SeasonId={sid}&EnableUserData=true&Fields=Overview,MediaSources,PremiereDate"
        );
        let eps_env: JfItemsEnvelope = jf_get_bounded_required(
            state,
            &eps_url,
            &auth_header,
            MAX_LIBRARY_LIST_BYTES,
            "Episodes not found",
            true,
            "Jellyfin season episodes",
        )
        .await?;
        let now = Utc::now();
        eps_env
            .items
            .into_iter()
            .filter_map(|ep| map_episode_entry(ep, Some(sid), now))
            .collect()
    } else {
        Vec::new()
    };

    Ok(SeriesEpisodesResponse {
        series_id: series_id.to_string(),
        seasons,
        active_season_id,
        episodes,
    })
}

pub async fn fetch_item_children(
    state: &AppState,
    auth: &AuthUser,
    parent_id: &str,
) -> ApiResult<LibraryChildrenResponse> {
    let base = jellyfin_base(state)?;
    let auth_header = user_auth_header(auth);
    let uid = urlencoding::encode(&auth.session.user.id);
    let public_jf = state.config.effective_jellyfin_public_url();

    let url = format!(
        "{base}/Items?userId={uid}&ParentId={parent_id}&Recursive=false&EnableUserData=true&Fields={LIST_ITEM_FIELDS}&ImageTypeLimit=1&EnableImageTypes=Primary,Backdrop,Thumb"
    );
    let env: JfItemsEnvelope = jf_get_bounded_required(
        state,
        &url,
        &auth_header,
        MAX_LIBRARY_LIST_BYTES,
        "Collection not found",
        true,
        "Jellyfin collection children",
    )
    .await?;

    let items: Vec<LibraryItem> = env
        .items
        .into_iter()
        .filter_map(|item| map_library_item(item, public_jf))
        .collect();
    let total_count = env.total_record_count.unwrap_or(items.len());

    Ok(LibraryChildrenResponse {
        parent_id: parent_id.to_string(),
        items,
        total_count,
    })
}

pub async fn fetch_item_similar(
    state: &AppState,
    auth: &AuthUser,
    item_id: &str,
) -> ApiResult<LibrarySimilarResponse> {
    let base = jellyfin_base(state)?;
    let auth_header = user_auth_header(auth);
    let uid = urlencoding::encode(&auth.session.user.id);
    let public_jf = state.config.effective_jellyfin_public_url();

    let url = format!(
        "{base}/Items/{item_id}/Similar?userId={uid}&Limit={MAX_SIMILAR_ITEMS}&EnableUserData=true&Fields={LIST_ITEM_FIELDS}&ImageTypeLimit=1&EnableImageTypes=Primary,Backdrop,Thumb"
    );
    let env: JfItemsEnvelope = jf_get_bounded_required(
        state,
        &url,
        &auth_header,
        MAX_LIBRARY_LIST_BYTES,
        "Title not found",
        true,
        "Jellyfin similar items",
    )
    .await?;

    let items: Vec<LibraryItem> = env
        .items
        .into_iter()
        .filter_map(|item| map_library_item(item, public_jf))
        .take(MAX_SIMILAR_ITEMS)
        .collect();

    Ok(LibrarySimilarResponse {
        item_id: item_id.to_string(),
        items,
    })
}

pub async fn set_favorite(
    state: &AppState,
    auth: &AuthUser,
    item_id: &str,
    is_favorite: bool,
) -> ApiResult<UserDataStatus> {
    let base = jellyfin_base(state)?;
    let auth_header = user_auth_header(auth);
    let uid = urlencoding::encode(&auth.session.user.id);
    let url = format!("{base}/UserFavoriteItems/{item_id}?userId={uid}");
    let method = if is_favorite {
        reqwest::Method::POST
    } else {
        reqwest::Method::DELETE
    };
    let fallback = UserDataStatus {
        is_favorite,
        ..Default::default()
    };
    jf_mutate_user_data(
        state,
        method,
        &url,
        &auth_header,
        fallback,
        "Jellyfin favorite toggle",
    )
    .await
}

pub async fn set_played(
    state: &AppState,
    auth: &AuthUser,
    item_id: &str,
    played: bool,
) -> ApiResult<UserDataStatus> {
    let base = jellyfin_base(state)?;
    let auth_header = user_auth_header(auth);
    let uid = urlencoding::encode(&auth.session.user.id);
    let url = format!("{base}/UserPlayedItems/{item_id}?userId={uid}");
    let method = if played {
        reqwest::Method::POST
    } else {
        reqwest::Method::DELETE
    };
    let fallback = UserDataStatus {
        played,
        ..Default::default()
    };
    jf_mutate_user_data(
        state,
        method,
        &url,
        &auth_header,
        fallback,
        "Jellyfin played toggle",
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_remote_trailer_url_rejects_unsafe_schemes() {
        assert_eq!(
            sanitize_remote_trailer_url("https://www.youtube.com/watch?v=abc123").as_deref(),
            Some("https://www.youtube.com/watch?v=abc123")
        );
        assert!(sanitize_remote_trailer_url("http://www.youtube.com/watch?v=abc123").is_none());
        assert!(sanitize_remote_trailer_url("javascript:alert(1)").is_none());
        assert!(sanitize_remote_trailer_url("data:text/html,<script>alert(1)</script>").is_none());
        assert!(sanitize_remote_trailer_url("https://user:pass@example.com/trailer").is_none());
        assert!(sanitize_remote_trailer_url("/relative/trailer").is_none());
    }

    #[test]
    fn parse_year_from_iso_survives_non_ascii_dates() {
        assert_eq!(
            parse_year_from_iso(Some("2024-02-27T00:00:00Z")),
            Some(2024)
        );
        assert_eq!(parse_year_from_iso(Some("2024")), Some(2024));
        for raw in ["202é", "20２4", "0000", "202", ""] {
            assert_eq!(parse_year_from_iso(Some(raw)), None, "{raw}");
        }
    }

    #[test]
    fn seasons_order_specials_last() {
        let raw = vec![
            JfItemDto {
                id: "s0".into(),
                name: "Specials".into(),
                index_number: Some(0),
                ..Default::default()
            },
            JfItemDto {
                id: "s2".into(),
                name: "Season 2".into(),
                index_number: Some(2),
                ..Default::default()
            },
            JfItemDto {
                id: "s1".into(),
                name: "Season 1".into(),
                index_number: Some(1),
                ..Default::default()
            },
        ];
        let sorted = map_and_sort_seasons(raw);
        let ids: Vec<&str> = sorted.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["s1", "s2", "s0"]);
    }
}
