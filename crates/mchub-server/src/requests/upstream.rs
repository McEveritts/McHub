//! Resilient serde DTOs for Seerr v3+ `/api/v1/*` JSON payloads.
//!
//! Every struct uses `#[serde(default)]` and null-safe collection/scalar helpers so optional,
//! missing, or `null` upstream fields never cause spurious deserialization failures.

use serde::{Deserialize, Deserializer};

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    let opt = Option::<T>::deserialize(deserializer)?;
    Ok(opt.unwrap_or_default())
}

/// Response from `GET /api/v1/status`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrServerStatus {
    pub version: Option<String>,
    pub commit_tag: Option<String>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub update_available: bool,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub commits_behind: i64,
}

/// Response from `GET /api/v1/settings/public`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrPublicSettings {
    #[serde(deserialize_with = "deserialize_null_default")]
    pub initialized: bool,
    pub application_title: Option<String>,
    #[serde(
        rename = "movie4kEnabled",
        deserialize_with = "deserialize_null_default"
    )]
    pub movie_4k_enabled: bool,
    #[serde(
        rename = "series4kEnabled",
        deserialize_with = "deserialize_null_default"
    )]
    pub series_4k_enabled: bool,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub partial_requests_enabled: bool,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub enable_special_episodes: bool,
}

/// Response from `GET /api/v1/auth/me`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrMeResponse {
    #[serde(deserialize_with = "deserialize_null_default")]
    pub id: u64,
    pub email: Option<String>,
    pub username: Option<String>,
    pub jellyfin_username: Option<String>,
    pub display_name: Option<String>,
    pub jellyfin_user_id: Option<String>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub permissions: u64,
}

impl SeerrMeResponse {
    /// Returns the best available non-empty username or display name for link records and logs.
    pub fn username_or_display(&self) -> Option<String> {
        [
            self.jellyfin_username.as_deref(),
            self.username.as_deref(),
            self.display_name.as_deref(),
            self.email.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(str::to_string)
    }
}

/// Quota bucket inside `GET /api/v1/user/{id}/quota`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrQuotaBucket {
    pub days: Option<i64>,
    pub limit: Option<i64>,
    pub used: Option<i64>,
    pub remaining: Option<i64>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub restricted: bool,
}

/// Response from `GET /api/v1/user/{id}/quota`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrQuotaResponse {
    #[serde(deserialize_with = "deserialize_null_default")]
    pub movie: SeerrQuotaBucket,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub tv: SeerrQuotaBucket,
}

/// Paginated response from `GET /api/v1/discover/*` and `GET /api/v1/search`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrDiscoverPage {
    #[serde(deserialize_with = "deserialize_null_default")]
    pub page: u32,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub total_pages: u32,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub total_results: u64,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub results: Vec<SeerrDiscoverItem>,
}

/// Title entry inside discover or search pages.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrDiscoverItem {
    #[serde(deserialize_with = "deserialize_null_default")]
    pub id: u64,
    pub media_type: Option<String>,
    pub title: Option<String>,
    pub original_title: Option<String>,
    pub name: Option<String>,
    pub original_name: Option<String>,
    pub overview: Option<String>,
    pub release_date: Option<String>,
    pub first_air_date: Option<String>,
    pub vote_average: Option<f32>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    pub media_info: Option<SeerrMediaInfo>,
}

/// Per-season availability attached to `mediaInfo.seasons`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrMediaSeasonStatus {
    pub id: Option<u64>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub season_number: u32,
    pub status: Option<i64>,
    #[serde(rename = "status4k")]
    pub status_4k: Option<i64>,
}

/// Seerr library/availability metadata attached to discover items and movie/TV detail payloads.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrMediaInfo {
    pub id: Option<u64>,
    pub tmdb_id: Option<u64>,
    pub media_type: Option<String>,
    pub status: Option<i64>,
    #[serde(rename = "status4k")]
    pub status_4k: Option<i64>,
    pub jellyfin_media_id: Option<String>,
    #[serde(rename = "jellyfinMediaId4k")]
    pub jellyfin_media_id_4k: Option<String>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub seasons: Vec<SeerrMediaSeasonStatus>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub requests: Vec<SeerrRequestRecord>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrGenre {
    #[serde(deserialize_with = "deserialize_null_default")]
    pub id: u64,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub name: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrCastMember {
    #[serde(deserialize_with = "deserialize_null_default")]
    pub id: u64,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub name: String,
    pub character: Option<String>,
    pub profile_path: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrCredits {
    #[serde(deserialize_with = "deserialize_null_default")]
    pub cast: Vec<SeerrCastMember>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrRelatedVideo {
    pub url: Option<String>,
    pub key: Option<String>,
    pub name: Option<String>,
    pub site: Option<String>,
    #[serde(rename = "type")]
    pub video_type: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrReleaseDateEntry {
    pub certification: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrReleaseDateCountry {
    #[serde(rename = "iso_3166_1")]
    pub iso_3166_1: Option<String>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub release_dates: Vec<SeerrReleaseDateEntry>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrReleases {
    #[serde(deserialize_with = "deserialize_null_default")]
    pub results: Vec<SeerrReleaseDateCountry>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrContentRatingEntry {
    #[serde(rename = "iso_3166_1")]
    pub iso_3166_1: Option<String>,
    pub rating: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrContentRatings {
    #[serde(deserialize_with = "deserialize_null_default")]
    pub results: Vec<SeerrContentRatingEntry>,
}

/// Response from `GET /api/v1/movie/{tmdb_id}`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrMovieDetail {
    #[serde(deserialize_with = "deserialize_null_default")]
    pub id: u64,
    pub title: Option<String>,
    pub original_title: Option<String>,
    pub tagline: Option<String>,
    pub overview: Option<String>,
    pub release_date: Option<String>,
    pub runtime: Option<u32>,
    pub status: Option<String>,
    pub vote_average: Option<f32>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub genres: Vec<SeerrGenre>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    pub credits: Option<SeerrCredits>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub related_videos: Vec<SeerrRelatedVideo>,
    pub releases: Option<SeerrReleases>,
    pub media_info: Option<SeerrMediaInfo>,
}

/// Season definition inside `GET /api/v1/tv/{tmdb_id}`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrTvSeason {
    pub id: Option<u64>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub season_number: u32,
    pub name: Option<String>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub episode_count: u32,
    pub air_date: Option<String>,
    pub overview: Option<String>,
    pub poster_path: Option<String>,
}

/// Response from `GET /api/v1/tv/{tmdb_id}`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrTvDetail {
    #[serde(deserialize_with = "deserialize_null_default")]
    pub id: u64,
    pub name: Option<String>,
    pub original_name: Option<String>,
    pub tagline: Option<String>,
    pub overview: Option<String>,
    pub first_air_date: Option<String>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub episode_run_time: Vec<u32>,
    pub status: Option<String>,
    pub vote_average: Option<f32>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub genres: Vec<SeerrGenre>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    pub number_of_seasons: Option<u32>,
    pub number_of_episodes: Option<u32>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub seasons: Vec<SeerrTvSeason>,
    pub credits: Option<SeerrCredits>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub related_videos: Vec<SeerrRelatedVideo>,
    pub content_ratings: Option<SeerrContentRatings>,
    pub media_info: Option<SeerrMediaInfo>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrRequestSeason {
    pub id: Option<u64>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub season_number: u32,
    pub status: Option<i64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrRequestUser {
    #[serde(deserialize_with = "deserialize_null_default")]
    pub id: u64,
    pub email: Option<String>,
    pub username: Option<String>,
    pub jellyfin_username: Option<String>,
    pub display_name: Option<String>,
    pub jellyfin_user_id: Option<String>,
}

impl SeerrRequestUser {
    pub fn display_name_or_fallback(&self) -> String {
        [
            self.display_name.as_deref(),
            self.jellyfin_username.as_deref(),
            self.username.as_deref(),
            self.email.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| "Member".to_string())
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrRequestMediaRef {
    pub id: Option<u64>,
    pub tmdb_id: Option<u64>,
    pub media_type: Option<String>,
    pub status: Option<i64>,
    #[serde(rename = "status4k")]
    pub status_4k: Option<i64>,
    pub jellyfin_media_id: Option<String>,
    #[serde(rename = "jellyfinMediaId4k")]
    pub jellyfin_media_id_4k: Option<String>,
}

/// Request entry returned by `GET /api/v1/request`, `POST /api/v1/request`,
/// `POST /api/v1/request/{id}/{approve,decline,retry}`, and `mediaInfo.requests`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrRequestRecord {
    #[serde(deserialize_with = "deserialize_null_default")]
    pub id: u64,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub status: i64,
    #[serde(rename = "type")]
    pub request_type: Option<String>,
    #[serde(rename = "is4k", deserialize_with = "deserialize_null_default")]
    pub is_4k: bool,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub media: Option<SeerrRequestMediaRef>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub seasons: Vec<SeerrRequestSeason>,
    pub requested_by: Option<SeerrRequestUser>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrPageInfo {
    #[serde(deserialize_with = "deserialize_null_default")]
    pub pages: u32,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub page_size: u32,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub results: u64,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub page: u32,
}

/// Response from `GET /api/v1/request`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrRequestPage {
    #[serde(deserialize_with = "deserialize_null_default")]
    pub page_info: SeerrPageInfo,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub results: Vec<SeerrRequestRecord>,
}

/// Response from `GET /api/v1/request/count`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SeerrRequestCountResponse {
    #[serde(deserialize_with = "deserialize_null_default")]
    pub total: u64,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub pending: u64,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub approved: u64,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub processing: u64,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub available: u64,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub declined: u64,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub failed: u64,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub completed: u64,
}
