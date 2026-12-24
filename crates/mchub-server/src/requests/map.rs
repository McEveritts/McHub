//! Pure mapping functions from Seerr v3+ upstream payloads to McHub `mchub_models::requests` DTOs.
//!
//! Security guarantees enforced here:
//! - Every TMDB image path is normalized via `normalize_tmdb_image_file` and rewritten to a
//!   same-origin `/api/hub/requests/image/{size}/{file}` URL.
//! - Trailer URLs are reconstructed exclusively from strictly validated YouTube/Vimeo keys
//!   (never trusting arbitrary external URLs or schemes).
//! - Requester avatars resolve strictly through McHub's SQLite `users` lookup (`jellyfin_user_id`),
//!   never third-party Gravatar/Plex/avatarproxy URLs.
//! - `jellyfinMediaId4k` is never promoted to `watch_item_id`.

use std::collections::{HashMap, HashSet};

use mchub_models::{
    is_safe_tmdb_image_size, normalize_tmdb_image_file, requests_paths, MediaRequestStatus,
    RequestAvailability, RequestCapabilities, RequestCastMember, RequestCounts, RequestMediaKind,
    RequestQuota, RequestQuotaBucket, RequestSeasonInfo, RequestServerFeatures, RequestSummary,
    RequestTitleDetail, RequestableTitle, RequestsPagedTitles, UserSummary,
};

use super::cache::{CachedGlobalFeatures, StaticTitleMeta};
use super::upstream::{
    SeerrContentRatings, SeerrCredits, SeerrDiscoverItem, SeerrDiscoverPage, SeerrMediaInfo,
    SeerrMovieDetail, SeerrPublicSettings, SeerrQuotaBucket, SeerrQuotaResponse, SeerrRelatedVideo,
    SeerrReleases, SeerrRequestCountResponse, SeerrRequestRecord, SeerrServerStatus, SeerrTvDetail,
};

const MAX_CAST_MEMBERS: usize = 12;

/// Maps a raw TMDB image path (`"/abc123.jpg"`) into a same-origin McHub artwork proxy path.
pub fn map_tmdb_image(size: &str, raw_path: Option<&str>) -> Option<String> {
    if !is_safe_tmdb_image_size(size) {
        return None;
    }
    let file = normalize_tmdb_image_file(raw_path?)?;
    Some(requests_paths::image(size, &file))
}

/// Parses a leading 4-digit year from an ISO-like TMDB date string (`YYYY-MM-DD`).
pub fn parse_year(raw_date: Option<&str>) -> Option<u32> {
    let prefix = raw_date?.trim().get(..4)?;
    if !prefix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    prefix
        .parse::<u32>()
        .ok()
        .filter(|&y| (1870..=2100).contains(&y))
}

fn non_empty_trimmed(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn is_safe_youtube_key(key: &str) -> bool {
    (6..=32).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_safe_vimeo_key(key: &str) -> bool {
    (4..=16).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_digit())
}

fn extract_youtube_key_from_url(raw_url: &str) -> Option<&str> {
    let trimmed = raw_url.trim();
    if let Some(idx) = trimmed.find("v=") {
        let rest = &trimmed[idx + 2..];
        let key = rest.split(['&', '#', '/']).next().unwrap_or(rest);
        if is_safe_youtube_key(key) {
            return Some(key);
        }
    }
    for prefix in [
        "https://youtu.be/",
        "http://youtu.be/",
        "https://www.youtube.com/embed/",
        "https://youtube.com/embed/",
    ] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let key = rest.split(['?', '&', '#', '/']).next().unwrap_or(rest);
            if is_safe_youtube_key(key) {
                return Some(key);
            }
        }
    }
    None
}

fn extract_vimeo_key_from_url(raw_url: &str) -> Option<&str> {
    let trimmed = raw_url.trim();
    for prefix in [
        "https://vimeo.com/",
        "https://www.vimeo.com/",
        "https://player.vimeo.com/video/",
    ] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let key = rest.split(['?', '&', '#', '/']).next().unwrap_or(rest);
            if is_safe_vimeo_key(key) {
                return Some(key);
            }
        }
    }
    None
}

/// Extracts a single safe external YouTube or Vimeo trailer URL from Seerr `relatedVideos`.
pub fn extract_safe_trailer_url(videos: &[SeerrRelatedVideo]) -> Option<String> {
    let build_url = |v: &SeerrRelatedVideo| -> Option<String> {
        let site = v.site.as_deref().map(str::trim).unwrap_or("");
        let url_str = v.url.as_deref().map(str::trim).unwrap_or("");
        let key_str = v.key.as_deref().map(str::trim).unwrap_or("");

        if site.eq_ignore_ascii_case("youtube")
            || (site.is_empty()
                && (url_str.contains("youtube.com") || url_str.contains("youtu.be")))
        {
            let key = if is_safe_youtube_key(key_str) {
                Some(key_str)
            } else {
                extract_youtube_key_from_url(url_str)
            }?;
            return Some(format!("https://www.youtube.com/watch?v={key}"));
        }

        if site.eq_ignore_ascii_case("vimeo") || (site.is_empty() && url_str.contains("vimeo.com"))
        {
            let key = if is_safe_vimeo_key(key_str) {
                Some(key_str)
            } else {
                extract_vimeo_key_from_url(url_str)
            }?;
            return Some(format!("https://vimeo.com/{key}"));
        }

        None
    };

    // Prefer an official Trailer, then Teaser, then any valid YouTube/Vimeo related video.
    if let Some(url) = videos
        .iter()
        .filter(|v| {
            v.video_type
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case("trailer"))
        })
        .find_map(build_url)
    {
        return Some(url);
    }

    if let Some(url) = videos
        .iter()
        .filter(|v| {
            v.video_type
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case("teaser"))
        })
        .find_map(build_url)
    {
        return Some(url);
    }

    videos.iter().find_map(build_url)
}

fn extract_movie_certification(releases: Option<&SeerrReleases>) -> Option<String> {
    let results = &releases?.results;
    let find_in_country = |country_code: Option<&str>| -> Option<String> {
        results
            .iter()
            .filter(|c| match country_code {
                Some(code) => c
                    .iso_3166_1
                    .as_deref()
                    .is_some_and(|iso| iso.eq_ignore_ascii_case(code)),
                None => true,
            })
            .flat_map(|c| c.release_dates.iter())
            .filter_map(|rd| non_empty_trimmed(rd.certification.as_deref()))
            .next()
    };

    find_in_country(Some("US")).or_else(|| find_in_country(None))
}

fn extract_tv_content_rating(ratings: Option<&SeerrContentRatings>) -> Option<String> {
    let results = &ratings?.results;
    results
        .iter()
        .find(|r| {
            r.iso_3166_1
                .as_deref()
                .is_some_and(|iso| iso.eq_ignore_ascii_case("US"))
                && non_empty_trimmed(r.rating.as_deref()).is_some()
        })
        .and_then(|r| non_empty_trimmed(r.rating.as_deref()))
        .or_else(|| {
            results
                .iter()
                .find_map(|r| non_empty_trimmed(r.rating.as_deref()))
        })
}

fn map_cast(credits: Option<&SeerrCredits>) -> Vec<RequestCastMember> {
    let Some(credits) = credits else {
        return Vec::new();
    };
    credits
        .cast
        .iter()
        .filter(|m| !m.name.trim().is_empty())
        .take(MAX_CAST_MEMBERS)
        .map(|m| RequestCastMember {
            id: m.id,
            name: m.name.trim().to_string(),
            character: non_empty_trimmed(m.character.as_deref()),
            profile_url: map_tmdb_image("w185", m.profile_path.as_deref()),
        })
        .collect()
}

pub fn map_global_features(
    status: Option<&SeerrServerStatus>,
    settings: Option<&SeerrPublicSettings>,
) -> CachedGlobalFeatures {
    CachedGlobalFeatures {
        version: status.and_then(|s| non_empty_trimmed(s.version.as_deref())),
        movie_4k_enabled: settings.is_some_and(|s| s.movie_4k_enabled),
        series_4k_enabled: settings.is_some_and(|s| s.series_4k_enabled),
        partial_requests_enabled: settings.is_some_and(|s| s.partial_requests_enabled),
        enable_special_episodes: settings.is_some_and(|s| s.enable_special_episodes),
    }
}

pub fn features_with_public_url(
    cached: &CachedGlobalFeatures,
    open_in_seerr_url: Option<String>,
) -> RequestServerFeatures {
    RequestServerFeatures {
        version: cached.version.clone(),
        movie_4k_enabled: cached.movie_4k_enabled,
        series_4k_enabled: cached.series_4k_enabled,
        partial_requests_enabled: cached.partial_requests_enabled,
        enable_special_episodes: cached.enable_special_episodes,
        open_in_seerr_url,
    }
}

fn map_quota_bucket(raw: &SeerrQuotaBucket) -> RequestQuotaBucket {
    let days = raw
        .days
        .filter(|&v| v > 0)
        .and_then(|v| u32::try_from(v).ok());
    let limit = raw
        .limit
        .filter(|&v| v >= 0)
        .and_then(|v| u32::try_from(v).ok());
    let used = raw
        .used
        .map(|v| u32::try_from(v.max(0)).unwrap_or(u32::MAX))
        .unwrap_or(0);
    let remaining = raw
        .remaining
        .map(|v| u32::try_from(v.max(0)).unwrap_or(u32::MAX));

    RequestQuotaBucket {
        days,
        limit,
        used,
        remaining,
        restricted: raw.restricted,
    }
}

pub fn map_quota(raw: &SeerrQuotaResponse) -> RequestQuota {
    RequestQuota {
        movie: map_quota_bucket(&raw.movie),
        tv: map_quota_bucket(&raw.tv),
    }
}

pub fn map_counts(raw: &SeerrRequestCountResponse) -> RequestCounts {
    RequestCounts {
        total: raw.total,
        pending: raw.pending,
        approved: raw.approved,
        processing: raw.processing,
        available: raw.available,
        declined: raw.declined,
        failed: raw.failed,
    }
}

fn map_availability_pair(
    media_info: Option<&SeerrMediaInfo>,
) -> (RequestAvailability, RequestAvailability) {
    let std = media_info
        .and_then(|m| m.status)
        .map(RequestAvailability::from_seerr_code)
        .unwrap_or(RequestAvailability::Unknown);
    let uhd = media_info
        .and_then(|m| m.status_4k)
        .map(RequestAvailability::from_seerr_code)
        .unwrap_or(RequestAvailability::Unknown);
    (std, uhd)
}

/// Maps a single discover or search item, returning `None` for non-movie/TV results (e.g. `person`).
pub fn map_discover_item(
    item: SeerrDiscoverItem,
    default_kind: Option<RequestMediaKind>,
) -> Option<RequestableTitle> {
    if item.id == 0 {
        return None;
    }

    let media_type = match item.media_type.as_deref().map(str::trim) {
        Some(raw) if !raw.is_empty() => RequestMediaKind::parse(raw)?,
        _ => default_kind?,
    };

    let (title, raw_original, raw_date) = match media_type {
        RequestMediaKind::Movie => (
            non_empty_trimmed(item.title.as_deref())
                .or_else(|| non_empty_trimmed(item.name.as_deref()))?,
            non_empty_trimmed(item.original_title.as_deref())
                .or_else(|| non_empty_trimmed(item.original_name.as_deref())),
            non_empty_trimmed(item.release_date.as_deref())
                .or_else(|| non_empty_trimmed(item.first_air_date.as_deref())),
        ),
        RequestMediaKind::Tv => (
            non_empty_trimmed(item.name.as_deref())
                .or_else(|| non_empty_trimmed(item.title.as_deref()))?,
            non_empty_trimmed(item.original_name.as_deref())
                .or_else(|| non_empty_trimmed(item.original_title.as_deref())),
            non_empty_trimmed(item.first_air_date.as_deref())
                .or_else(|| non_empty_trimmed(item.release_date.as_deref())),
        ),
    };

    let original_title = raw_original.filter(|orig| orig != &title);
    let year = parse_year(raw_date.as_deref());
    let (availability, availability_4k) = map_availability_pair(item.media_info.as_ref());

    Some(RequestableTitle {
        tmdb_id: item.id,
        media_type,
        title,
        original_title,
        overview: item.overview.unwrap_or_default().trim().to_string(),
        release_date: raw_date,
        year,
        vote_average: item.vote_average.filter(|v| v.is_finite() && *v > 0.0),
        poster_url: map_tmdb_image("w342", item.poster_path.as_deref()),
        backdrop_url: map_tmdb_image("w780", item.backdrop_path.as_deref()),
        availability,
        availability_4k,
        // Never emit unverified watch IDs on list/discover cards; detail view verifies Jellyfin access.
        watch_item_id: None,
    })
}

pub fn map_discover_page(
    page: SeerrDiscoverPage,
    default_kind: Option<RequestMediaKind>,
) -> RequestsPagedTitles {
    let results = page
        .results
        .into_iter()
        .filter_map(|item| map_discover_item(item, default_kind))
        .collect();

    RequestsPagedTitles {
        page: page.page.max(1),
        total_pages: page.total_pages,
        total_results: page.total_results,
        results,
    }
}

/// Strictly user-agnostic static metadata extracted from a movie detail payload.
pub fn extract_static_title_from_movie(detail: &SeerrMovieDetail) -> StaticTitleMeta {
    let title = non_empty_trimmed(detail.title.as_deref())
        .or_else(|| non_empty_trimmed(detail.original_title.as_deref()))
        .unwrap_or_else(|| format!("Movie #{}", detail.id));
    StaticTitleMeta {
        title,
        year: parse_year(detail.release_date.as_deref()),
        poster_url: map_tmdb_image("w342", detail.poster_path.as_deref()),
    }
}

/// Strictly user-agnostic static metadata extracted from a TV detail payload.
pub fn extract_static_title_from_tv(detail: &SeerrTvDetail) -> StaticTitleMeta {
    let title = non_empty_trimmed(detail.name.as_deref())
        .or_else(|| non_empty_trimmed(detail.original_name.as_deref()))
        .unwrap_or_else(|| format!("Series #{}", detail.id));
    StaticTitleMeta {
        title,
        year: parse_year(detail.first_air_date.as_deref()),
        poster_url: map_tmdb_image("w342", detail.poster_path.as_deref()),
    }
}

/// Context passed when mapping a `SeerrRequestRecord` into a `RequestSummary`.
pub struct RequestSummaryContext<'a> {
    pub viewer_seerr_user_id: Option<u64>,
    pub viewer_caps: &'a RequestCapabilities,
    pub users_by_id: &'a HashMap<String, UserSummary>,
    pub fallback_media_type: Option<RequestMediaKind>,
    pub fallback_tmdb_id: Option<u64>,
    pub title_meta: Option<&'a StaticTitleMeta>,
    pub verified_watch_item_id: Option<&'a str>,
}

/// Maps a Seerr request record into McHub's `RequestSummary` DTO with action capabilities and
/// McHub-local requester avatar resolution.
pub fn map_request_summary(
    record: &SeerrRequestRecord,
    ctx: &RequestSummaryContext<'_>,
) -> RequestSummary {
    let media_type = record
        .request_type
        .as_deref()
        .and_then(RequestMediaKind::parse)
        .or_else(|| {
            record
                .media
                .as_ref()
                .and_then(|m| m.media_type.as_deref())
                .and_then(RequestMediaKind::parse)
        })
        .or(ctx.fallback_media_type)
        .unwrap_or(RequestMediaKind::Movie);

    let tmdb_id = record
        .media
        .as_ref()
        .and_then(|m| m.tmdb_id)
        .filter(|&id| id > 0)
        .or(ctx.fallback_tmdb_id)
        .unwrap_or(0);

    let status = MediaRequestStatus::from_seerr_code(record.status);

    let availability = match record.media.as_ref() {
        Some(media) if record.is_4k => media
            .status_4k
            .map(RequestAvailability::from_seerr_code)
            .unwrap_or(RequestAvailability::Unknown),
        Some(media) => media
            .status
            .map(RequestAvailability::from_seerr_code)
            .unwrap_or(RequestAvailability::Unknown),
        None => RequestAvailability::Unknown,
    };

    let mut seasons: Vec<u32> = record.seasons.iter().map(|s| s.season_number).collect();
    seasons.sort_unstable();
    seasons.dedup();

    // Resolve requester identity/avatar STRICTLY via McHub SQLite user lookup on jellyfin_user_id.
    let matched_user = record
        .requested_by
        .as_ref()
        .and_then(|u| u.jellyfin_user_id.as_deref())
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .and_then(|jf_id| ctx.users_by_id.get(jf_id));

    let (requested_by_name, requested_by_user_id, requested_by_avatar_url) = match matched_user {
        Some(user) => (
            user.display_name.clone(),
            Some(user.id.clone()),
            user.avatar_url.clone(),
        ),
        None => (
            record
                .requested_by
                .as_ref()
                .map(super::upstream::SeerrRequestUser::display_name_or_fallback)
                .unwrap_or_else(|| "Member".to_string()),
            None,
            None,
        ),
    };

    let is_owner = ctx.viewer_seerr_user_id.is_some()
        && record
            .requested_by
            .as_ref()
            .is_some_and(|u| u.id > 0 && Some(u.id) == ctx.viewer_seerr_user_id);
    let can_manage = ctx.viewer_caps.can_manage_requests;

    let can_cancel = is_owner && status == MediaRequestStatus::Pending;
    let can_approve = can_manage && status == MediaRequestStatus::Pending;
    let can_decline = can_manage && status == MediaRequestStatus::Pending;
    let can_delete = can_manage;
    let can_retry = can_manage && status == MediaRequestStatus::Failed;

    let (title, year, poster_url) = match ctx.title_meta {
        Some(meta) => (meta.title.clone(), meta.year, meta.poster_url.clone()),
        None => (
            if tmdb_id > 0 {
                format!("{} #{tmdb_id}", media_type.label())
            } else {
                "Requested title".to_string()
            },
            None,
            None,
        ),
    };

    // Never link 4K items automatically; only pass verified standard watch IDs.
    let watch_item_id = if record.is_4k {
        None
    } else {
        ctx.verified_watch_item_id.map(str::to_string)
    };

    RequestSummary {
        id: record.id,
        media_type,
        tmdb_id,
        title,
        year,
        poster_url,
        status,
        availability,
        is_4k: record.is_4k,
        seasons,
        requested_by_name,
        requested_by_user_id,
        requested_by_avatar_url,
        created_at: record.created_at.clone().unwrap_or_default(),
        updated_at: non_empty_trimmed(record.updated_at.as_deref()),
        watch_item_id,
        can_cancel,
        can_approve,
        can_decline,
        can_delete,
        can_retry,
    }
}

pub fn map_movie_detail(
    detail: &SeerrMovieDetail,
    verified_watch_item_id: Option<String>,
    viewer_seerr_user_id: Option<u64>,
    viewer_caps: &RequestCapabilities,
    users_by_id: &HashMap<String, UserSummary>,
) -> RequestTitleDetail {
    let static_meta = extract_static_title_from_movie(detail);
    let title = static_meta.title.clone();
    let original_title =
        non_empty_trimmed(detail.original_title.as_deref()).filter(|o| o != &title);
    let release_date = non_empty_trimmed(detail.release_date.as_deref());
    let (availability, availability_4k) = map_availability_pair(detail.media_info.as_ref());

    let req_ctx = RequestSummaryContext {
        viewer_seerr_user_id,
        viewer_caps,
        users_by_id,
        fallback_media_type: Some(RequestMediaKind::Movie),
        fallback_tmdb_id: Some(detail.id),
        title_meta: Some(&static_meta),
        verified_watch_item_id: verified_watch_item_id.as_deref(),
    };
    // Other users' requests (requester name/avatar/McHub id/status/seasons) are only visible to
    // viewers holding Seerr MANAGE_REQUESTS / REQUEST_VIEW, matching `/queue` and `/api/v1/request`.
    let requests = detail
        .media_info
        .as_ref()
        .map(|m| {
            m.requests
                .iter()
                .filter(|r| {
                    viewer_caps.can_view_all_requests
                        || r.requested_by
                            .as_ref()
                            .is_some_and(|u| u.id > 0 && Some(u.id) == viewer_seerr_user_id)
                })
                .map(|r| map_request_summary(r, &req_ctx))
                .collect()
        })
        .unwrap_or_default();

    RequestTitleDetail {
        tmdb_id: detail.id,
        media_type: RequestMediaKind::Movie,
        title,
        original_title,
        tagline: non_empty_trimmed(detail.tagline.as_deref()),
        overview: detail.overview.as_deref().unwrap_or("").trim().to_string(),
        release_date,
        year: static_meta.year,
        runtime_mins: detail.runtime.filter(|&r| r > 0),
        status_text: non_empty_trimmed(detail.status.as_deref()),
        vote_average: detail.vote_average.filter(|v| v.is_finite() && *v > 0.0),
        content_rating: extract_movie_certification(detail.releases.as_ref()),
        genres: detail
            .genres
            .iter()
            .filter_map(|g| non_empty_trimmed(Some(g.name.as_str())))
            .collect(),
        poster_url: map_tmdb_image("w500", detail.poster_path.as_deref()),
        backdrop_url: map_tmdb_image("w1280", detail.backdrop_path.as_deref()),
        availability,
        availability_4k,
        watch_item_id: verified_watch_item_id,
        trailer_url: extract_safe_trailer_url(&detail.related_videos),
        number_of_seasons: None,
        number_of_episodes: None,
        seasons: Vec::new(),
        cast: map_cast(detail.credits.as_ref()),
        requests,
    }
}

pub fn map_tv_detail(
    detail: &SeerrTvDetail,
    verified_watch_item_id: Option<String>,
    viewer_seerr_user_id: Option<u64>,
    viewer_caps: &RequestCapabilities,
    users_by_id: &HashMap<String, UserSummary>,
) -> RequestTitleDetail {
    let static_meta = extract_static_title_from_tv(detail);
    let title = static_meta.title.clone();
    let original_title = non_empty_trimmed(detail.original_name.as_deref()).filter(|o| o != &title);
    let release_date = non_empty_trimmed(detail.first_air_date.as_deref());
    let (availability, availability_4k) = map_availability_pair(detail.media_info.as_ref());

    let mut season_status_map: HashMap<u32, (RequestAvailability, RequestAvailability)> =
        HashMap::new();
    let mut requested_std: HashSet<u32> = HashSet::new();
    let mut requested_4k: HashSet<u32> = HashSet::new();

    if let Some(media) = detail.media_info.as_ref() {
        for s in &media.seasons {
            let std_av = s
                .status
                .map(RequestAvailability::from_seerr_code)
                .unwrap_or(RequestAvailability::Unknown);
            let uhd_av = s
                .status_4k
                .map(RequestAvailability::from_seerr_code)
                .unwrap_or(RequestAvailability::Unknown);
            season_status_map.insert(s.season_number, (std_av, uhd_av));
        }

        for req in &media.requests {
            let req_status = MediaRequestStatus::from_seerr_code(req.status);
            if matches!(
                req_status,
                MediaRequestStatus::Pending
                    | MediaRequestStatus::Approved
                    | MediaRequestStatus::Completed
            ) {
                for s in &req.seasons {
                    if req.is_4k {
                        requested_4k.insert(s.season_number);
                    } else {
                        requested_std.insert(s.season_number);
                    }
                }
            }
        }
    }

    let mut seasons: Vec<RequestSeasonInfo> = detail
        .seasons
        .iter()
        .map(|s| {
            let (av_std, av_4k) = season_status_map
                .get(&s.season_number)
                .copied()
                .unwrap_or((RequestAvailability::Unknown, RequestAvailability::Unknown));
            let is_active_av = |av: RequestAvailability| {
                matches!(
                    av,
                    RequestAvailability::Pending
                        | RequestAvailability::Processing
                        | RequestAvailability::PartiallyAvailable
                        | RequestAvailability::Available
                )
            };
            let name = non_empty_trimmed(s.name.as_deref()).unwrap_or_else(|| {
                if s.season_number == 0 {
                    "Specials".to_string()
                } else {
                    format!("Season {}", s.season_number)
                }
            });
            RequestSeasonInfo {
                season_number: s.season_number,
                name,
                episode_count: s.episode_count,
                air_date: non_empty_trimmed(s.air_date.as_deref()),
                overview: s.overview.as_deref().unwrap_or("").trim().to_string(),
                poster_url: map_tmdb_image("w342", s.poster_path.as_deref()),
                availability: av_std,
                availability_4k: av_4k,
                requested: is_active_av(av_std) || requested_std.contains(&s.season_number),
                requested_4k: is_active_av(av_4k) || requested_4k.contains(&s.season_number),
            }
        })
        .collect();
    seasons.sort_by_key(|s| (s.season_number == 0, s.season_number));

    let req_ctx = RequestSummaryContext {
        viewer_seerr_user_id,
        viewer_caps,
        users_by_id,
        fallback_media_type: Some(RequestMediaKind::Tv),
        fallback_tmdb_id: Some(detail.id),
        title_meta: Some(&static_meta),
        verified_watch_item_id: verified_watch_item_id.as_deref(),
    };
    // Other users' requests are only visible to MANAGE_REQUESTS / REQUEST_VIEW viewers; the
    // anonymous per-season `requested` flags above still aggregate every request.
    let requests = detail
        .media_info
        .as_ref()
        .map(|m| {
            m.requests
                .iter()
                .filter(|r| {
                    viewer_caps.can_view_all_requests
                        || r.requested_by
                            .as_ref()
                            .is_some_and(|u| u.id > 0 && Some(u.id) == viewer_seerr_user_id)
                })
                .map(|r| map_request_summary(r, &req_ctx))
                .collect()
        })
        .unwrap_or_default();

    let runtime_mins = detail.episode_run_time.iter().copied().find(|&m| m > 0);

    RequestTitleDetail {
        tmdb_id: detail.id,
        media_type: RequestMediaKind::Tv,
        title,
        original_title,
        tagline: non_empty_trimmed(detail.tagline.as_deref()),
        overview: detail.overview.as_deref().unwrap_or("").trim().to_string(),
        release_date,
        year: static_meta.year,
        runtime_mins,
        status_text: non_empty_trimmed(detail.status.as_deref()),
        vote_average: detail.vote_average.filter(|v| v.is_finite() && *v > 0.0),
        content_rating: extract_tv_content_rating(detail.content_ratings.as_ref()),
        genres: detail
            .genres
            .iter()
            .filter_map(|g| non_empty_trimmed(Some(g.name.as_str())))
            .collect(),
        poster_url: map_tmdb_image("w500", detail.poster_path.as_deref()),
        backdrop_url: map_tmdb_image("w1280", detail.backdrop_path.as_deref()),
        availability,
        availability_4k,
        watch_item_id: verified_watch_item_id,
        trailer_url: extract_safe_trailer_url(&detail.related_videos),
        number_of_seasons: detail.number_of_seasons,
        number_of_episodes: detail.number_of_episodes,
        seasons,
        cast: map_cast(detail.credits.as_ref()),
        requests,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::seerr_perm;

    #[test]
    fn parse_year_reads_only_a_leading_ascii_year() {
        assert_eq!(parse_year(Some(" 2024-02-27 ")), Some(2024));
        for raw in ["202é", "202é-01-01", "２０２４", "202", "", "1492-01-01"] {
            assert_eq!(parse_year(Some(raw)), None, "{raw}");
        }
    }

    #[test]
    fn maps_seerr_v3_discover_page_and_filters_person_results() {
        let json = r#"{
            "page": 1,
            "totalPages": 4,
            "totalResults": 78,
            "results": [
                {
                    "id": 693134,
                    "mediaType": "movie",
                    "title": "Dune: Part Two",
                    "originalTitle": "Dune: Part Two",
                    "overview": "Paul unites with the Fremen.",
                    "releaseDate": "2024-02-27",
                    "voteAverage": 8.3,
                    "posterPath": "/1pdfLvkbY9ohJlCjQH2CZjjYVvJ.jpg",
                    "backdropPath": "/xOMo8BRK7PfcJv9JCnx7s5hj0PX.jpg",
                    "mediaInfo": {
                        "status": 5,
                        "status4k": 2,
                        "jellyfinMediaId": "jf-movie-dune2",
                        "jellyfinMediaId4k": "jf-movie-dune2-4k"
                    }
                },
                {
                    "id": 999,
                    "mediaType": "person",
                    "name": "Denis Villeneuve"
                },
                {
                    "id": 95396,
                    "mediaType": "tv",
                    "name": "Severance",
                    "firstAirDate": "2022-02-18",
                    "posterPath": "/../../evil.svg",
                    "mediaInfo": {
                        "status": 4,
                        "status4k": 6
                    }
                }
            ]
        }"#;

        let raw: SeerrDiscoverPage = serde_json::from_str(json).expect("valid discover json");
        let mapped = map_discover_page(raw, None);

        assert_eq!(mapped.page, 1);
        assert_eq!(mapped.total_pages, 4);
        assert_eq!(mapped.total_results, 78);
        assert_eq!(mapped.results.len(), 2);

        let dune = &mapped.results[0];
        assert_eq!(dune.tmdb_id, 693134);
        assert_eq!(dune.media_type, RequestMediaKind::Movie);
        assert_eq!(dune.year, Some(2024));
        assert_eq!(dune.original_title, None); // suppressed when identical to title
        assert_eq!(
            dune.poster_url.as_deref(),
            Some("/api/hub/requests/image/w342/1pdfLvkbY9ohJlCjQH2CZjjYVvJ.jpg")
        );
        assert_eq!(dune.availability, RequestAvailability::Available);
        assert_eq!(dune.availability_4k, RequestAvailability::Pending);
        assert_eq!(dune.watch_item_id, None); // unverified on list cards

        let sev = &mapped.results[1];
        assert_eq!(sev.media_type, RequestMediaKind::Tv);
        assert_eq!(sev.poster_url, None); // traversal / svg rejected
        assert_eq!(sev.availability, RequestAvailability::PartiallyAvailable);
        assert_eq!(sev.availability_4k, RequestAvailability::Blocklisted);
    }

    #[test]
    fn maps_seerr_v3_tv_detail_seasons_cast_trailer_and_local_avatar() {
        let json = r#"{
            "id": 95396,
            "name": "Severance",
            "tagline": "There's more to work than life.",
            "overview": "Mark leads a team of severed workers.",
            "firstAirDate": "2022-02-18",
            "episodeRunTime": [50],
            "status": "Returning Series",
            "voteAverage": 8.4,
            "genres": [{"id": 18, "name": "Drama"}, {"id": 9648, "name": "Mystery"}],
            "posterPath": "/lFf6LLrQjYldcZItzOkGmMMigP7.jpg",
            "backdropPath": "/sMp34cNKjIb18UBOCoAv4DpCxwY.jpg",
            "numberOfSeasons": 2,
            "numberOfEpisodes": 19,
            "contentRatings": {
                "results": [
                    {"iso_3166_1": "GB", "rating": "15"},
                    {"iso_3166_1": "US", "rating": "TV-MA"}
                ]
            },
            "seasons": [
                {"seasonNumber": 0, "name": "Specials", "episodeCount": 1},
                {"seasonNumber": 1, "name": "Season 1", "episodeCount": 9, "airDate": "2022-02-18"},
                {"seasonNumber": 2, "name": "Season 2", "episodeCount": 10, "airDate": "2025-01-17"}
            ],
            "credits": {
                "cast": [
                    {"id": 1, "name": "Adam Scott", "character": "Mark Scout", "profilePath": "/adam123.jpg"}
                ]
            },
            "relatedVideos": [
                {"site": "YouTube", "type": "Clip", "key": "javascript:alert(1)"},
                {"site": "YouTube", "type": "Trailer", "key": "xEQP4VVuyrY"}
            ],
            "mediaInfo": {
                "status": 4,
                "status4k": 2,
                "jellyfinMediaId": "jf-show-sev",
                "jellyfinMediaId4k": "jf-show-sev-4k",
                "seasons": [
                    {"seasonNumber": 1, "status": 5, "status4k": 5},
                    {"seasonNumber": 2, "status": 2, "status4k": 1}
                ],
                "requests": [
                    {
                        "id": 77,
                        "status": 1,
                        "type": "tv",
                        "is4k": false,
                        "createdAt": "2026-01-10T12:00:00.000Z",
                        "media": {"tmdbId": 95396, "mediaType": "tv", "status": 4, "status4k": 2},
                        "seasons": [{"seasonNumber": 2, "status": 1}],
                        "requestedBy": {
                            "id": 4,
                            "displayName": "Alex Rivera",
                            "jellyfinUserId": "jf-alex"
                        }
                    },
                    {
                        "id": 78,
                        "status": 4,
                        "type": "tv",
                        "is4k": true,
                        "createdAt": "2026-01-11T12:00:00.000Z",
                        "media": {"tmdbId": 95396, "mediaType": "tv", "status": 4, "status4k": 2},
                        "seasons": [{"seasonNumber": 2, "status": 4}],
                        "requestedBy": {
                            "id": 9,
                            "displayName": "External User",
                            "jellyfinUserId": "jf-unknown"
                        }
                    }
                ]
            }
        }"#;

        let raw: SeerrTvDetail = serde_json::from_str(json).expect("valid tv detail json");
        let mut users = HashMap::new();
        users.insert(
            "jf-alex".to_string(),
            UserSummary {
                id: "jf-alex".to_string(),
                username: "alex".to_string(),
                display_name: "Alex Rivera".to_string(),
                is_admin: false,
                has_avatar: true,
                avatar_url: Some("/api/hub/users/jf-alex/avatar".to_string()),
            },
        );

        let admin_caps = RequestCapabilities::from_seerr_bitmask(seerr_perm::ADMIN);
        let mapped = map_tv_detail(
            &raw,
            Some("jf-show-sev".to_string()),
            Some(4),
            &admin_caps,
            &users,
        );

        assert_eq!(mapped.content_rating.as_deref(), Some("TV-MA"));
        assert_eq!(
            mapped.trailer_url.as_deref(),
            Some("https://www.youtube.com/watch?v=xEQP4VVuyrY")
        );
        assert_eq!(
            mapped.poster_url.as_deref(),
            Some("/api/hub/requests/image/w500/lFf6LLrQjYldcZItzOkGmMMigP7.jpg")
        );
        assert_eq!(
            mapped.backdrop_url.as_deref(),
            Some("/api/hub/requests/image/w1280/sMp34cNKjIb18UBOCoAv4DpCxwY.jpg")
        );
        assert_eq!(mapped.watch_item_id.as_deref(), Some("jf-show-sev"));
        assert_eq!(mapped.cast.len(), 1);
        assert_eq!(
            mapped.cast[0].profile_url.as_deref(),
            Some("/api/hub/requests/image/w185/adam123.jpg")
        );

        // Regular seasons sorted before Specials (0).
        assert_eq!(mapped.seasons[0].season_number, 1);
        assert!(mapped.seasons[0].requested);
        assert!(mapped.seasons[0].requested_4k);
        assert_eq!(mapped.seasons[1].season_number, 2);
        assert!(mapped.seasons[1].requested);
        assert!(!mapped.seasons[1].requested_4k); // request 78 is Failed, so not active
        assert_eq!(mapped.seasons[2].season_number, 0);

        // Request 77: owned by viewer 4 + admin caps + Pending + local avatar resolved
        let r77 = &mapped.requests[0];
        assert_eq!(
            r77.requested_by_avatar_url.as_deref(),
            Some("/api/hub/users/jf-alex/avatar")
        );
        assert_eq!(r77.watch_item_id.as_deref(), Some("jf-show-sev"));
        assert!(r77.can_cancel);
        assert!(r77.can_approve);
        assert!(r77.can_decline);
        assert!(r77.can_delete);
        assert!(!r77.can_retry);

        // Request 78: 4K + Failed + unknown user (no external avatar, no watch_item_id on 4K)
        let r78 = &mapped.requests[1];
        assert_eq!(r78.requested_by_avatar_url, None);
        assert_eq!(r78.watch_item_id, None);
        assert!(!r78.can_cancel);
        assert!(!r78.can_approve);
        assert!(r78.can_delete);
        assert!(r78.can_retry);
    }

    #[test]
    fn trailer_extractor_blocks_unsafe_keys_and_accepts_youtube_and_vimeo() {
        let bad = vec![SeerrRelatedVideo {
            site: Some("YouTube".to_string()),
            key: Some("evil/../../xss".to_string()),
            url: Some("javascript:alert(1)".to_string()),
            video_type: Some("Trailer".to_string()),
            name: None,
        }];
        assert_eq!(extract_safe_trailer_url(&bad), None);

        let vimeo = vec![SeerrRelatedVideo {
            site: Some("Vimeo".to_string()),
            key: Some("123456789".to_string()),
            url: None,
            video_type: Some("Trailer".to_string()),
            name: None,
        }];
        assert_eq!(
            extract_safe_trailer_url(&vimeo).as_deref(),
            Some("https://vimeo.com/123456789")
        );
    }

    #[test]
    fn request_permissions_for_non_admin_owner_vs_other_user() {
        let member_caps = RequestCapabilities::from_seerr_bitmask(seerr_perm::REQUEST);
        let users = HashMap::new();
        let rec: SeerrRequestRecord = serde_json::from_str(
            r#"{
                "id": 12,
                "status": 1,
                "type": "movie",
                "is4k": false,
                "createdAt": "2026-02-01T00:00:00Z",
                "media": {"tmdbId": 550, "mediaType": "movie", "status": 2},
                "requestedBy": {"id": 7, "username": "sam"}
            }"#,
        )
        .expect("valid request");

        let owner_ctx = RequestSummaryContext {
            viewer_seerr_user_id: Some(7),
            viewer_caps: &member_caps,
            users_by_id: &users,
            fallback_media_type: None,
            fallback_tmdb_id: None,
            title_meta: None,
            verified_watch_item_id: None,
        };
        let as_owner = map_request_summary(&rec, &owner_ctx);
        assert!(as_owner.can_cancel);
        assert!(!as_owner.can_approve);
        assert!(!as_owner.can_decline);
        assert!(!as_owner.can_delete);
        assert!(!as_owner.can_retry);

        let other_ctx = RequestSummaryContext {
            viewer_seerr_user_id: Some(8),
            ..owner_ctx
        };
        let as_other = map_request_summary(&rec, &other_ctx);
        assert!(!as_other.can_cancel);
        assert!(!as_other.can_delete);
    }

    #[test]
    fn maps_quota_and_counts_safely_with_nulls_and_negatives() {
        let q: SeerrQuotaResponse = serde_json::from_str(
            r#"{
                "movie": {"days": 7, "limit": 5, "used": 6, "remaining": -1, "restricted": true},
                "tv": {"days": null, "limit": null, "used": null, "remaining": null, "restricted": false}
            }"#,
        )
        .expect("valid quota");
        let mapped_q = map_quota(&q);
        assert_eq!(mapped_q.movie.days, Some(7));
        assert_eq!(mapped_q.movie.limit, Some(5));
        assert_eq!(mapped_q.movie.used, 6);
        assert_eq!(mapped_q.movie.remaining, Some(0));
        assert!(mapped_q.movie.restricted);
        assert_eq!(mapped_q.tv.limit, None);
        assert_eq!(mapped_q.tv.used, 0);
        assert!(!mapped_q.tv.restricted);
    }
}
