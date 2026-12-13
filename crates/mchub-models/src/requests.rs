//! Native McHub Requests contract shared by `mchub-server` (`/api/hub/requests/*`)
//! and the `mchub-web` Leptos frontend (`crates/mchub-web/src/pages/requests`).
//!
//! Design rules (see `docs/NATIVE_REQUESTS.md`):
//! - The browser talks only to McHub over same-origin routes; Seerr cookies, Seerr base URLs,
//!   and third-party `image.tmdb.org` origins never appear in client requests.
//! - Every TMDB artwork URL returned in DTOs is a same-origin `/api/hub/requests/image/{size}/{file}`
//!   path validated against strict size and filename allowlists.
//! - TMDB IDs (`u64`) are kept strictly separate from Jellyfin item IDs (`watch_item_id: Option<String>`).

use serde::{Deserialize, Serialize};

/// Allowed TMDB image size tiers for `GET /api/hub/requests/image/{size}/{file}`.
/// `original` is deliberately excluded to prevent unbounded multi-tens-of-MiB downloads.
pub const ALLOWED_TMDB_IMAGE_SIZES: &[&str] = &[
    "w92", "w154", "w185", "w300", "w342", "w500", "w780", "w1280", "h632",
];

/// Hard cap on the number of season numbers a client may pass in a single TV request.
pub const MAX_REQUEST_SEASONS: usize = 100;

/// Maximum JSON request body size accepted by `POST /api/hub/requests`.
pub const MAX_CREATE_REQUEST_BYTES: usize = 8 * 1024;

/// Maximum TMDB image bytes buffered/streamed by `GET /api/hub/requests/image/{size}/{file}`.
pub const MAX_TMDB_IMAGE_BYTES: usize = 4 * 1024 * 1024;

/// Returns true if `size` is one of the allowlisted TMDB image size tiers.
pub fn is_safe_tmdb_image_size(size: &str) -> bool {
    ALLOWED_TMDB_IMAGE_SIZES.contains(&size)
}

/// Returns true if `file` is a safe single-segment TMDB raster filename
/// (`^[A-Za-z0-9_-]{1,64}\.(jpg|jpeg|png|webp)$`, case-insensitive extension, no dots/slashes/`%`).
pub fn is_safe_tmdb_image_file(file: &str) -> bool {
    if file.is_empty() || file.len() > 70 {
        return false;
    }
    let Some((stem, ext)) = file.rsplit_once('.') else {
        return false;
    };
    if stem.is_empty() || stem.len() > 64 {
        return false;
    }
    if !stem
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return false;
    }
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "jpg" | "jpeg" | "png" | "webp"
    )
}

/// Normalizes a raw TMDB path (e.g. `"/abc123.jpg"` or `"abc123.jpg"`) into a safe filename if valid.
pub fn normalize_tmdb_image_file(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_start_matches('/');
    if is_safe_tmdb_image_file(trimmed) {
        Some(trimmed.to_string())
    } else {
        None
    }
}

/// Same-origin URL builders for every native-requests endpoint. Both `mchub-server` route
/// tests and `mchub-web` API callers use these so paths cannot drift.
pub mod requests_paths {
    use super::{DiscoverSection, RequestMediaKind, RequestsFilter};

    pub const BASE: &str = "/api/hub/requests";

    /// `GET` -> [`super::RequestBootstrapResponse`]
    pub fn bootstrap() -> &'static str {
        "/api/hub/requests/bootstrap"
    }

    /// `GET` -> [`super::RequestsDiscoverHome`]
    pub fn discover_home() -> &'static str {
        "/api/hub/requests/discover"
    }

    /// `GET` -> [`super::RequestsPagedTitles`]
    pub fn discover_section(section: DiscoverSection, page: u32) -> String {
        format!(
            "/api/hub/requests/discover/{}?page={}",
            section.as_str(),
            page.max(1)
        )
    }

    /// `GET` -> [`super::RequestsPagedTitles`]
    pub fn search(encoded_query: &str, page: u32) -> String {
        format!(
            "/api/hub/requests/search?q={encoded_query}&page={}",
            page.max(1)
        )
    }

    /// `GET` -> [`super::RequestTitleDetail`]
    pub fn title_detail(media_type: RequestMediaKind, tmdb_id: u64) -> String {
        format!("/api/hub/requests/title/{}/{tmdb_id}", media_type.as_str())
    }

    /// `POST` [`super::CreateMediaRequestBody`] -> [`super::RequestSummary`]
    pub fn create_request() -> &'static str {
        "/api/hub/requests"
    }

    /// `GET` -> [`super::RequestsListResponse`]
    pub fn my_requests(filter: RequestsFilter, page: u32) -> String {
        format!(
            "/api/hub/requests/mine?filter={}&page={}",
            filter.as_str(),
            page.max(1)
        )
    }

    /// `GET` -> [`super::RequestsListResponse`]
    pub fn queue(filter: RequestsFilter, page: u32) -> String {
        format!(
            "/api/hub/requests/queue?filter={}&page={}",
            filter.as_str(),
            page.max(1)
        )
    }

    /// `DELETE` -> `{"ok": true}`
    pub fn delete_request(request_id: u64) -> String {
        format!("/api/hub/requests/{request_id}")
    }

    /// `POST` -> [`super::RequestSummary`]
    pub fn approve_request(request_id: u64) -> String {
        format!("/api/hub/requests/{request_id}/approve")
    }

    /// `POST` -> [`super::RequestSummary`]
    pub fn decline_request(request_id: u64) -> String {
        format!("/api/hub/requests/{request_id}/decline")
    }

    /// `POST` -> [`super::RequestSummary`]
    pub fn retry_request(request_id: u64) -> String {
        format!("/api/hub/requests/{request_id}/retry")
    }

    /// `GET` -> raster image bytes (or demo SVG).
    pub fn image(size: &str, file: &str) -> String {
        let clean = file.trim_start_matches('/');
        format!("/api/hub/requests/image/{size}/{clean}")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestMediaKind {
    Movie,
    Tv,
}

impl RequestMediaKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Movie => "movie",
            Self::Tv => "tv",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Movie => "Movie",
            Self::Tv => "Series",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "movie" | "movies" => Some(Self::Movie),
            "tv" | "series" | "show" => Some(Self::Tv),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestAvailability {
    #[default]
    Unknown,
    Pending,
    Processing,
    PartiallyAvailable,
    Available,
    Blocklisted,
    Deleted,
}

impl RequestAvailability {
    /// Decodes Seerr v3 `MediaStatus` integers with a resilient fallback.
    pub fn from_seerr_code(code: i64) -> Self {
        match code {
            2 => Self::Pending,
            3 => Self::Processing,
            4 => Self::PartiallyAvailable,
            5 => Self::Available,
            6 => Self::Blocklisted,
            7 => Self::Deleted,
            _ => Self::Unknown,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "",
            Self::Pending => "Requested",
            Self::Processing => "Processing",
            Self::PartiallyAvailable => "Partial",
            Self::Available => "Available",
            Self::Blocklisted => "Unavailable",
            Self::Deleted => "Removed",
        }
    }

    pub fn tone(self) -> &'static str {
        match self {
            Self::Available => "ok",
            Self::PartiallyAvailable => "accent",
            Self::Processing => "sky",
            Self::Pending => "warn",
            Self::Blocklisted | Self::Deleted => "bad",
            Self::Unknown => "",
        }
    }

    pub fn is_requestable(self) -> bool {
        matches!(
            self,
            Self::Unknown | Self::PartiallyAvailable | Self::Deleted
        )
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaRequestStatus {
    Pending,
    Approved,
    Declined,
    Failed,
    Completed,
    #[default]
    Unknown,
}

impl MediaRequestStatus {
    /// Decodes Seerr v3 `MediaRequestStatus` integers with a resilient fallback.
    pub fn from_seerr_code(code: i64) -> Self {
        match code {
            1 => Self::Pending,
            2 => Self::Approved,
            3 => Self::Declined,
            4 => Self::Failed,
            5 => Self::Completed,
            _ => Self::Unknown,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "Pending",
            Self::Approved => "Approved",
            Self::Declined => "Declined",
            Self::Failed => "Failed",
            Self::Completed => "Completed",
            Self::Unknown => "Unknown",
        }
    }

    pub fn tone(self) -> &'static str {
        match self {
            Self::Pending => "warn",
            Self::Approved => "sky",
            Self::Completed => "ok",
            Self::Declined | Self::Failed => "bad",
            Self::Unknown => "",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoverSection {
    Trending,
    PopularMovies,
    PopularTv,
    UpcomingMovies,
    UpcomingTv,
}

impl DiscoverSection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Trending => "trending",
            Self::PopularMovies => "popular_movies",
            Self::PopularTv => "popular_tv",
            Self::UpcomingMovies => "upcoming_movies",
            Self::UpcomingTv => "upcoming_tv",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Trending => "Trending now",
            Self::PopularMovies => "Popular movies",
            Self::PopularTv => "Popular TV shows",
            Self::UpcomingMovies => "Upcoming movies",
            Self::UpcomingTv => "Upcoming TV shows",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "trending" => Some(Self::Trending),
            "popular_movies" | "movies" => Some(Self::PopularMovies),
            "popular_tv" | "tv" => Some(Self::PopularTv),
            "upcoming_movies" | "movies-upcoming" => Some(Self::UpcomingMovies),
            "upcoming_tv" | "tv-upcoming" => Some(Self::UpcomingTv),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestsFilter {
    #[default]
    All,
    Pending,
    Approved,
    Processing,
    Available,
    Unavailable,
    Declined,
    Failed,
    Completed,
}

impl RequestsFilter {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Processing => "processing",
            Self::Available => "available",
            Self::Unavailable => "unavailable",
            Self::Declined => "declined",
            Self::Failed => "failed",
            Self::Completed => "completed",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Pending => "Pending",
            Self::Approved => "Approved",
            Self::Processing => "Processing",
            Self::Available => "Available",
            Self::Unavailable => "Unavailable",
            Self::Declined => "Declined",
            Self::Failed => "Failed",
            Self::Completed => "Completed",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "all" => Some(Self::All),
            "pending" => Some(Self::Pending),
            "approved" => Some(Self::Approved),
            "processing" => Some(Self::Processing),
            "available" => Some(Self::Available),
            "unavailable" => Some(Self::Unavailable),
            "declined" => Some(Self::Declined),
            "failed" => Some(Self::Failed),
            "completed" => Some(Self::Completed),
            _ => None,
        }
    }
}

/// Seerr v3 permission bitmask flags (`server/lib/permissions.ts`).
pub mod seerr_perm {
    pub const ADMIN: u64 = 2;
    pub const MANAGE_SETTINGS: u64 = 4;
    pub const MANAGE_USERS: u64 = 8;
    pub const MANAGE_REQUESTS: u64 = 16;
    pub const REQUEST: u64 = 32;
    pub const AUTO_APPROVE: u64 = 128;
    pub const AUTO_APPROVE_MOVIE: u64 = 256;
    pub const AUTO_APPROVE_TV: u64 = 512;
    pub const REQUEST_4K: u64 = 1024;
    pub const REQUEST_4K_MOVIE: u64 = 2048;
    pub const REQUEST_4K_TV: u64 = 4096;
    pub const REQUEST_ADVANCED: u64 = 8192;
    pub const REQUEST_VIEW: u64 = 16384;
    pub const AUTO_APPROVE_4K: u64 = 32768;
    pub const AUTO_APPROVE_4K_MOVIE: u64 = 65536;
    pub const AUTO_APPROVE_4K_TV: u64 = 131072;
    pub const REQUEST_MOVIE: u64 = 262144;
    pub const REQUEST_TV: u64 = 524288;
    pub const MANAGE_BLOCKLIST: u64 = 268435456;
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RequestCapabilities {
    pub is_admin: bool,
    pub can_request_movie: bool,
    pub can_request_tv: bool,
    pub can_request_4k_movie: bool,
    pub can_request_4k_tv: bool,
    pub can_auto_approve_movie: bool,
    pub can_auto_approve_tv: bool,
    pub can_auto_approve_4k_movie: bool,
    pub can_auto_approve_4k_tv: bool,
    pub can_manage_requests: bool,
    pub can_view_all_requests: bool,
    pub can_request_advanced: bool,
    pub can_manage_blocklist: bool,
}

impl RequestCapabilities {
    /// Decodes a Seerr v3 integer permission bitmask.
    /// `ADMIN` implies every permission, matching Seerr's `hasPermission` semantics.
    pub fn from_seerr_bitmask(mask: u64) -> Self {
        let has = |bit: u64| (mask & seerr_perm::ADMIN) != 0 || (mask & bit) != 0;
        let is_admin = (mask & seerr_perm::ADMIN) != 0;
        let can_manage_requests = has(seerr_perm::MANAGE_REQUESTS);
        let req_all = has(seerr_perm::REQUEST);
        let req_4k_all = has(seerr_perm::REQUEST_4K);
        let auto_all = has(seerr_perm::AUTO_APPROVE);
        let auto_4k_all = has(seerr_perm::AUTO_APPROVE_4K);

        Self {
            is_admin,
            can_request_movie: req_all || has(seerr_perm::REQUEST_MOVIE),
            can_request_tv: req_all || has(seerr_perm::REQUEST_TV),
            can_request_4k_movie: req_4k_all || has(seerr_perm::REQUEST_4K_MOVIE),
            can_request_4k_tv: req_4k_all || has(seerr_perm::REQUEST_4K_TV),
            can_auto_approve_movie: auto_all
                || can_manage_requests
                || has(seerr_perm::AUTO_APPROVE_MOVIE),
            can_auto_approve_tv: auto_all
                || can_manage_requests
                || has(seerr_perm::AUTO_APPROVE_TV),
            can_auto_approve_4k_movie: auto_4k_all
                || can_manage_requests
                || has(seerr_perm::AUTO_APPROVE_4K_MOVIE),
            can_auto_approve_4k_tv: auto_4k_all
                || can_manage_requests
                || has(seerr_perm::AUTO_APPROVE_4K_TV),
            can_manage_requests,
            can_view_all_requests: can_manage_requests || has(seerr_perm::REQUEST_VIEW),
            can_request_advanced: can_manage_requests || has(seerr_perm::REQUEST_ADVANCED),
            can_manage_blocklist: has(seerr_perm::MANAGE_BLOCKLIST),
        }
    }

    pub fn can_request(&self, kind: RequestMediaKind, is_4k: bool) -> bool {
        match (kind, is_4k) {
            (RequestMediaKind::Movie, false) => self.can_request_movie,
            (RequestMediaKind::Tv, false) => self.can_request_tv,
            (RequestMediaKind::Movie, true) => self.can_request_4k_movie,
            (RequestMediaKind::Tv, true) => self.can_request_4k_tv,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RequestQuotaBucket {
    pub days: Option<u32>,
    pub limit: Option<u32>,
    pub used: u32,
    pub remaining: Option<u32>,
    pub restricted: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RequestQuota {
    pub movie: RequestQuotaBucket,
    pub tv: RequestQuotaBucket,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RequestServerFeatures {
    pub version: Option<String>,
    pub movie_4k_enabled: bool,
    pub series_4k_enabled: bool,
    pub partial_requests_enabled: bool,
    pub enable_special_episodes: bool,
    pub open_in_seerr_url: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RequestCounts {
    pub total: u64,
    pub pending: u64,
    pub approved: u64,
    pub processing: u64,
    pub available: u64,
    pub declined: u64,
    pub failed: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RequestBootstrapResponse {
    pub status: crate::SeerrStatus,
    pub seerr_user_id: Option<u64>,
    pub capabilities: RequestCapabilities,
    pub quota: Option<RequestQuota>,
    pub features: RequestServerFeatures,
    pub counts: Option<RequestCounts>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RequestableTitle {
    pub tmdb_id: u64,
    pub media_type: RequestMediaKind,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_title: Option<String>,
    #[serde(default)]
    pub overview: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vote_average: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poster_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backdrop_url: Option<String>,
    #[serde(default)]
    pub availability: RequestAvailability,
    #[serde(default)]
    pub availability_4k: RequestAvailability,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_item_id: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct RequestsDiscoverHome {
    pub trending: Vec<RequestableTitle>,
    pub popular_movies: Vec<RequestableTitle>,
    pub popular_tv: Vec<RequestableTitle>,
    pub upcoming_movies: Vec<RequestableTitle>,
    pub upcoming_tv: Vec<RequestableTitle>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct RequestsPagedTitles {
    pub page: u32,
    pub total_pages: u32,
    pub total_results: u64,
    pub results: Vec<RequestableTitle>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RequestSeasonInfo {
    pub season_number: u32,
    pub name: String,
    pub episode_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub air_date: Option<String>,
    #[serde(default)]
    pub overview: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poster_url: Option<String>,
    #[serde(default)]
    pub availability: RequestAvailability,
    #[serde(default)]
    pub availability_4k: RequestAvailability,
    #[serde(default)]
    pub requested: bool,
    #[serde(default)]
    pub requested_4k: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RequestCastMember {
    pub id: u64,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub character: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_url: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RequestSummary {
    pub id: u64,
    pub media_type: RequestMediaKind,
    pub tmdb_id: u64,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poster_url: Option<String>,
    pub status: MediaRequestStatus,
    pub availability: RequestAvailability,
    pub is_4k: bool,
    #[serde(default)]
    pub seasons: Vec<u32>,
    pub requested_by_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_by_user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_by_avatar_url: Option<String>,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_item_id: Option<String>,
    pub can_cancel: bool,
    pub can_approve: bool,
    pub can_decline: bool,
    pub can_delete: bool,
    pub can_retry: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RequestTitleDetail {
    pub tmdb_id: u64,
    pub media_type: RequestMediaKind,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tagline: Option<String>,
    #[serde(default)]
    pub overview: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_mins: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vote_average: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_rating: Option<String>,
    #[serde(default)]
    pub genres: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poster_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backdrop_url: Option<String>,
    pub availability: RequestAvailability,
    pub availability_4k: RequestAvailability,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trailer_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number_of_seasons: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number_of_episodes: Option<u32>,
    #[serde(default)]
    pub seasons: Vec<RequestSeasonInfo>,
    #[serde(default)]
    pub cast: Vec<RequestCastMember>,
    #[serde(default)]
    pub requests: Vec<RequestSummary>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "mode", content = "numbers", rename_all = "snake_case")]
pub enum RequestSeasonsSelection {
    All,
    Numbers(Vec<u32>),
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CreateMediaRequestBody {
    pub media_type: RequestMediaKind,
    pub tmdb_id: u64,
    #[serde(default)]
    pub seasons: Option<RequestSeasonsSelection>,
    #[serde(default)]
    pub is_4k: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RequestsListResponse {
    pub page: u32,
    pub total_pages: u32,
    pub total_results: u64,
    pub results: Vec<RequestSummary>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RequestDeleteResponse {
    pub ok: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tmdb_image_validators_enforce_allowlist_and_block_traversal() {
        assert!(is_safe_tmdb_image_size("w342"));
        assert!(is_safe_tmdb_image_size("w1280"));
        assert!(!is_safe_tmdb_image_size("original"));
        assert!(!is_safe_tmdb_image_size("../w342"));

        assert!(is_safe_tmdb_image_file("abcDEF_09-1.jpg"));
        assert!(is_safe_tmdb_image_file("poster123.webp"));
        assert!(is_safe_tmdb_image_file("logo.PNG"));
        assert!(!is_safe_tmdb_image_file("logo.svg"));
        assert!(!is_safe_tmdb_image_file("../evil.jpg"));
        assert!(!is_safe_tmdb_image_file("a/b.jpg"));
        assert!(!is_safe_tmdb_image_file("a%2eb.jpg"));
        assert!(!is_safe_tmdb_image_file("http://evil.com/a.jpg"));
        assert!(!is_safe_tmdb_image_file(""));
        assert_eq!(
            normalize_tmdb_image_file("/pB8BM7pdSp6B6Ih7QZ4DrQ3PmJK.jpg").as_deref(),
            Some("pB8BM7pdSp6B6Ih7QZ4DrQ3PmJK.jpg")
        );
    }

    #[test]
    fn seerr_bitmask_admin_implies_all_and_granular_bits_map_cleanly() {
        let admin = RequestCapabilities::from_seerr_bitmask(seerr_perm::ADMIN);
        assert!(admin.is_admin);
        assert!(admin.can_request_movie);
        assert!(admin.can_request_tv);
        assert!(admin.can_request_4k_movie);
        assert!(admin.can_request_4k_tv);
        assert!(admin.can_manage_requests);
        assert!(admin.can_view_all_requests);

        let movie_only = RequestCapabilities::from_seerr_bitmask(
            seerr_perm::REQUEST_MOVIE | seerr_perm::REQUEST_4K_MOVIE,
        );
        assert!(!movie_only.is_admin);
        assert!(movie_only.can_request_movie);
        assert!(!movie_only.can_request_tv);
        assert!(movie_only.can_request_4k_movie);
        assert!(!movie_only.can_request_4k_tv);
        assert!(!movie_only.can_manage_requests);

        let umbrella = RequestCapabilities::from_seerr_bitmask(seerr_perm::REQUEST);
        assert!(umbrella.can_request_movie);
        assert!(umbrella.can_request_tv);
        assert!(!umbrella.can_request_4k_movie);
    }

    #[test]
    fn status_codes_decode_v3_values_and_fallback_safely() {
        assert_eq!(
            RequestAvailability::from_seerr_code(5),
            RequestAvailability::Available
        );
        assert_eq!(
            RequestAvailability::from_seerr_code(6),
            RequestAvailability::Blocklisted
        );
        assert_eq!(
            RequestAvailability::from_seerr_code(7),
            RequestAvailability::Deleted
        );
        assert_eq!(
            RequestAvailability::from_seerr_code(99),
            RequestAvailability::Unknown
        );

        assert_eq!(
            MediaRequestStatus::from_seerr_code(1),
            MediaRequestStatus::Pending
        );
        assert_eq!(
            MediaRequestStatus::from_seerr_code(5),
            MediaRequestStatus::Completed
        );
        assert_eq!(
            MediaRequestStatus::from_seerr_code(42),
            MediaRequestStatus::Unknown
        );
    }

    #[test]
    fn requests_paths_match_expected_wire_urls() {
        assert_eq!(requests_paths::bootstrap(), "/api/hub/requests/bootstrap");
        assert_eq!(
            requests_paths::discover_section(DiscoverSection::PopularMovies, 2),
            "/api/hub/requests/discover/popular_movies?page=2"
        );
        assert_eq!(
            requests_paths::title_detail(RequestMediaKind::Tv, 95396),
            "/api/hub/requests/title/tv/95396"
        );
        assert_eq!(
            requests_paths::image("w342", "/abc123.jpg"),
            "/api/hub/requests/image/w342/abc123.jpg"
        );
    }
}
