//! Shared Native Library & Title Detail contract between `mchub-server` (`/api/hub/library/...`)
//! and `mchub-web` (`crates/mchub-web/src/pages/library`).
//!
//! Design rules:
//! - Dedicated [`LibraryItem`] DTO (does not widen [`crate::MediaItem`]).
//! - Same-origin URL builders live in [`library_paths`] so server routes and web callers never drift.
//! - All upstream Jellyfin calls authenticate with the caller's own session token.

use serde::{Deserialize, Serialize};

use crate::MediaKind;

/// Default page size for `GET /api/hub/library/items`.
pub const DEFAULT_LIBRARY_PAGE_LIMIT: usize = 48;
/// Hard cap for `GET /api/hub/library/items`.
pub const MAX_LIBRARY_PAGE_LIMIT: usize = 100;
/// Maximum cast credits returned in [`TitleDetailResponse::cast`].
pub const MAX_TITLE_CAST: usize = 12;
/// Maximum key crew credits returned in [`TitleDetailResponse::crew`].
pub const MAX_TITLE_CREW: usize = 6;
/// Maximum similar items returned by `GET /api/hub/library/items/{id}/similar`.
pub const MAX_SIMILAR_ITEMS: usize = 12;

/// Same-origin URL builders for every Native Library endpoint.
/// Callers must pass item/season/person IDs validated by [`crate::is_safe_media_id`].
pub mod library_paths {
    /// `GET` -> [`super::LibraryViewsResponse`]
    pub fn views() -> &'static str {
        "/api/hub/library/views"
    }

    /// `GET` -> [`super::LibraryItemsResponse`]
    pub fn items() -> &'static str {
        "/api/hub/library/items"
    }

    /// `GET` -> [`super::LibraryGenresResponse`]
    pub fn genres() -> &'static str {
        "/api/hub/library/genres"
    }

    /// `GET` -> [`super::TitleDetailResponse`]
    pub fn item_detail(item_id: &str) -> String {
        format!("/api/hub/library/items/{item_id}")
    }

    /// `GET` -> [`super::SeriesEpisodesResponse`]
    pub fn item_episodes(item_id: &str, season_id: Option<&str>) -> String {
        match season_id.filter(|s| !s.is_empty()) {
            Some(sid) => format!("/api/hub/library/items/{item_id}/episodes?season={sid}"),
            None => format!("/api/hub/library/items/{item_id}/episodes"),
        }
    }

    /// `GET` -> [`super::LibraryChildrenResponse`]
    pub fn item_children(item_id: &str) -> String {
        format!("/api/hub/library/items/{item_id}/children")
    }

    /// `GET` -> [`super::LibrarySimilarResponse`]
    pub fn item_similar(item_id: &str) -> String {
        format!("/api/hub/library/items/{item_id}/similar")
    }

    /// `PUT` / `DELETE` -> [`super::UserDataStatus`]
    pub fn item_favorite(item_id: &str) -> String {
        format!("/api/hub/library/items/{item_id}/favorite")
    }

    /// `PUT` / `DELETE` -> [`super::UserDataStatus`]
    pub fn item_played(item_id: &str) -> String {
        format!("/api/hub/library/items/{item_id}/played")
    }

    /// Same-origin media artwork proxy (`kind` = `primary` | `backdrop` | `thumb` | `logo`).
    pub fn image(item_id: &str, kind: &str) -> String {
        format!("/api/hub/media/image/{item_id}?kind={kind}")
    }

    /// Same-origin person headshot via the existing media image proxy.
    pub fn person_image(person_id: &str) -> String {
        format!("/api/hub/media/image/{person_id}?kind=primary")
    }
}

/// Top-level browse tabs under `/library/{kind}`.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum LibraryKind {
    #[default]
    Movies,
    Shows,
    Collections,
    Favorites,
}

impl LibraryKind {
    pub const ALL: [LibraryKind; 4] = [
        LibraryKind::Movies,
        LibraryKind::Shows,
        LibraryKind::Collections,
        LibraryKind::Favorites,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            LibraryKind::Movies => "movies",
            LibraryKind::Shows => "shows",
            LibraryKind::Collections => "collections",
            LibraryKind::Favorites => "favorites",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            LibraryKind::Movies => "Movies",
            LibraryKind::Shows => "Shows",
            LibraryKind::Collections => "Collections",
            LibraryKind::Favorites => "Favorites",
        }
    }

    pub fn path(self) -> &'static str {
        match self {
            LibraryKind::Movies => "/library/movies",
            LibraryKind::Shows => "/library/shows",
            LibraryKind::Collections => "/library/collections",
            LibraryKind::Favorites => "/library/favorites",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "movies" | "movie" => Some(LibraryKind::Movies),
            "shows" | "show" | "series" | "tvshows" | "tv" => Some(LibraryKind::Shows),
            "collections" | "collection" | "boxsets" | "boxset" => Some(LibraryKind::Collections),
            "favorites" | "favorite" | "favs" => Some(LibraryKind::Favorites),
            _ => None,
        }
    }
}

/// Allowlisted sort keys for `GET /api/hub/library/items`.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum LibrarySort {
    #[default]
    Name,
    Added,
    Released,
    Rating,
    Runtime,
}

impl LibrarySort {
    pub const ALL: [LibrarySort; 5] = [
        LibrarySort::Name,
        LibrarySort::Added,
        LibrarySort::Released,
        LibrarySort::Rating,
        LibrarySort::Runtime,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            LibrarySort::Name => "name",
            LibrarySort::Added => "added",
            LibrarySort::Released => "released",
            LibrarySort::Rating => "rating",
            LibrarySort::Runtime => "runtime",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            LibrarySort::Name => "Title",
            LibrarySort::Added => "Date added",
            LibrarySort::Released => "Release date",
            LibrarySort::Rating => "Rating",
            LibrarySort::Runtime => "Runtime",
        }
    }

    pub fn default_order(self) -> LibraryOrder {
        match self {
            LibrarySort::Name => LibraryOrder::Asc,
            LibrarySort::Added
            | LibrarySort::Released
            | LibrarySort::Rating
            | LibrarySort::Runtime => LibraryOrder::Desc,
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "name" | "title" | "sortname" => Some(LibrarySort::Name),
            "added" | "datecreated" | "date_added" => Some(LibrarySort::Added),
            "released" | "premieredate" | "year" => Some(LibrarySort::Released),
            "rating" | "communityrating" => Some(LibrarySort::Rating),
            "runtime" | "duration" => Some(LibrarySort::Runtime),
            _ => None,
        }
    }
}

/// Sort direction for `GET /api/hub/library/items`.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum LibraryOrder {
    #[default]
    Asc,
    Desc,
}

impl LibraryOrder {
    pub fn as_str(self) -> &'static str {
        match self {
            LibraryOrder::Asc => "asc",
            LibraryOrder::Desc => "desc",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "asc" | "ascending" => Some(LibraryOrder::Asc),
            "desc" | "descending" => Some(LibraryOrder::Desc),
            _ => None,
        }
    }
}

/// Watched/favorite filter for `GET /api/hub/library/items`.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum LibraryFilter {
    #[default]
    All,
    Unplayed,
    Played,
    Resumable,
    Favorites,
}

impl LibraryFilter {
    pub const ALL: [LibraryFilter; 5] = [
        LibraryFilter::All,
        LibraryFilter::Unplayed,
        LibraryFilter::Played,
        LibraryFilter::Resumable,
        LibraryFilter::Favorites,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            LibraryFilter::All => "all",
            LibraryFilter::Unplayed => "unplayed",
            LibraryFilter::Played => "played",
            LibraryFilter::Resumable => "resumable",
            LibraryFilter::Favorites => "favorites",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            LibraryFilter::All => "All",
            LibraryFilter::Unplayed => "Unwatched",
            LibraryFilter::Played => "Watched",
            LibraryFilter::Resumable => "In progress",
            LibraryFilter::Favorites => "Favorites",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "all" => Some(LibraryFilter::All),
            "unplayed" | "unwatched" => Some(LibraryFilter::Unplayed),
            "played" | "watched" => Some(LibraryFilter::Played),
            "resumable" | "in_progress" | "inprogress" => Some(LibraryFilter::Resumable),
            "favorites" | "favorite" => Some(LibraryFilter::Favorites),
            _ => None,
        }
    }
}

/// A single allowed Jellyfin library view (`movies`, `tvshows`, `boxsets`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LibraryView {
    pub id: String,
    pub name: String,
    /// Lowercase Jellyfin `CollectionType`: `"movies"`, `"tvshows"`, or `"boxsets"`.
    pub collection_type: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LibraryViewsResponse {
    pub views: Vec<LibraryView>,
}

/// A genre available within the selected library view / item type.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LibraryGenre {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LibraryGenresResponse {
    pub genres: Vec<LibraryGenre>,
}

/// Per-user watched & favorite state for an item, season, or episode.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct UserDataStatus {
    pub is_favorite: bool,
    pub played: bool,
    pub resume_position_ticks: i64,
    pub played_percentage: Option<f32>,
    pub unplayed_count: Option<u32>,
}

/// Dedicated library browse card DTO (kept separate from [`crate::MediaItem`]).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LibraryItem {
    pub id: String,
    pub title: String,
    pub kind: MediaKind,
    /// Raw normalized item type (`"Movie"`, `"Series"`, `"BoxSet"`, `"Episode"`, `"Video"`).
    pub item_type: String,
    pub is_collection: bool,
    pub subtitle: Option<String>,
    pub year: Option<u32>,
    pub runtime_minutes: Option<u32>,
    pub runtime_ticks: Option<i64>,
    pub community_rating: Option<f32>,
    pub official_rating: Option<String>,
    pub genres: Vec<String>,
    pub overview: Option<String>,
    /// Same-origin poster URL (`/api/hub/media/image/{id}?kind=primary`).
    pub image_url: Option<String>,
    /// Same-origin backdrop URL (`/api/hub/media/image/{id}?kind=backdrop`).
    pub backdrop_url: Option<String>,
    pub is_favorite: bool,
    pub played: bool,
    pub played_percentage: Option<f32>,
    pub resume_position_ticks: i64,
    /// Unwatched episode count on series posters.
    pub unplayed_count: Option<u32>,
    /// Number of items inside a collection (`BoxSet`).
    pub child_count: Option<u32>,
    pub jellyfin_url: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LibraryItemsResponse {
    pub items: Vec<LibraryItem>,
    pub total_count: usize,
    pub start_index: usize,
    pub limit: usize,
    pub has_more: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PersonCredit {
    pub id: Option<String>,
    pub name: String,
    pub role: Option<String>,
    /// `"Actor"`, `"Director"`, `"Writer"`, `"Producer"`, etc.
    pub kind: String,
    /// Same-origin headshot URL when `id` is safe.
    pub image_url: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TitleMediaSpecs {
    pub resolution: Option<String>,
    pub hdr: Option<String>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub audio_channels: Option<String>,
    pub subtitle_languages: Vec<String>,
    pub container: Option<String>,
    pub version_count: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TitleTrailer {
    pub name: String,
    /// Local Jellyfin trailer item ID (opens in `/watch/{id}`).
    pub local_item_id: Option<String>,
    /// Sanitized external `https://` trailer URL (opens in a new tab only).
    pub remote_url: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SeasonEntry {
    pub id: String,
    pub name: String,
    pub season_number: u32,
    pub episode_count: Option<u32>,
    pub unplayed_count: Option<u32>,
    pub played: bool,
    pub image_url: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct EpisodeEntry {
    pub id: String,
    pub title: String,
    pub season_id: Option<String>,
    pub season_number: Option<u32>,
    pub episode_number: Option<u32>,
    pub overview: Option<String>,
    pub premiere_date: Option<String>,
    pub runtime_ticks: Option<i64>,
    pub runtime_minutes: Option<u32>,
    pub community_rating: Option<f32>,
    pub image_url: Option<String>,
    pub user_data: UserDataStatus,
    /// True when Jellyfin marks the episode `LocationType == "Virtual"` (missing on disk).
    pub is_missing: bool,
    /// True when the premiere date is in the future or Jellyfin marks it unaired.
    pub is_unaired: bool,
}

/// Rich detail payload for `/library/title/{id}` (Movie, Series, or Collection).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TitleDetailResponse {
    pub id: String,
    pub title: String,
    pub kind: MediaKind,
    pub item_type: String,
    pub year: Option<u32>,
    pub end_year: Option<u32>,
    pub premiere_date: Option<String>,
    pub official_rating: Option<String>,
    pub community_rating: Option<f32>,
    pub critic_rating: Option<f32>,
    pub runtime_ticks: Option<i64>,
    pub runtime_minutes: Option<u32>,
    pub genres: Vec<String>,
    pub studios: Vec<String>,
    pub tagline: Option<String>,
    pub overview: Option<String>,
    pub image_url: Option<String>,
    pub backdrop_url: Option<String>,
    pub jellyfin_url: Option<String>,
    pub user_data: UserDataStatus,
    /// Explicit playable target ID (`movie.id` or resolved Next Up / resume / first episode ID).
    pub play_item_id: Option<String>,
    /// Plain-language primary CTA label (e.g. `"Play"`, `"Resume"`, `"Play S2E4"`, `"Resume S2E4"`).
    pub play_label: Option<String>,
    /// Resume position ticks for `play_item_id` (0 when starting from the beginning).
    pub play_resume_ticks: i64,
    /// Set when the requested ID was a Season or Episode resolved to its parent Series.
    pub resolved_season_id: Option<String>,
    /// Set when the requested ID was an Episode resolved to its parent Series.
    pub resolved_episode_id: Option<String>,
    pub cast: Vec<PersonCredit>,
    pub crew: Vec<PersonCredit>,
    pub media_specs: Option<TitleMediaSpecs>,
    pub trailers: Vec<TitleTrailer>,
    pub seasons: Vec<SeasonEntry>,
    pub child_count: Option<u32>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SeriesEpisodesResponse {
    pub series_id: String,
    pub seasons: Vec<SeasonEntry>,
    pub active_season_id: Option<String>,
    pub episodes: Vec<EpisodeEntry>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LibraryChildrenResponse {
    pub parent_id: String,
    pub items: Vec<LibraryItem>,
    pub total_count: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LibrarySimilarResponse {
    pub item_id: String,
    pub items: Vec<LibraryItem>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_paths_match_route_contract() {
        assert_eq!(library_paths::views(), "/api/hub/library/views");
        assert_eq!(library_paths::items(), "/api/hub/library/items");
        assert_eq!(library_paths::genres(), "/api/hub/library/genres");
        assert_eq!(
            library_paths::item_detail("abc123"),
            "/api/hub/library/items/abc123"
        );
        assert_eq!(
            library_paths::item_episodes("abc123", None),
            "/api/hub/library/items/abc123/episodes"
        );
        assert_eq!(
            library_paths::item_episodes("abc123", Some("s1")),
            "/api/hub/library/items/abc123/episodes?season=s1"
        );
        assert_eq!(
            library_paths::item_children("box1"),
            "/api/hub/library/items/box1/children"
        );
        assert_eq!(
            library_paths::item_similar("abc123"),
            "/api/hub/library/items/abc123/similar"
        );
        assert_eq!(
            library_paths::item_favorite("abc123"),
            "/api/hub/library/items/abc123/favorite"
        );
        assert_eq!(
            library_paths::item_played("abc123"),
            "/api/hub/library/items/abc123/played"
        );
    }

    #[test]
    fn query_enum_round_trips() {
        for kind in LibraryKind::ALL {
            assert_eq!(LibraryKind::parse(kind.as_str()), Some(kind));
        }
        for sort in LibrarySort::ALL {
            assert_eq!(LibrarySort::parse(sort.as_str()), Some(sort));
        }
        for filter in LibraryFilter::ALL {
            assert_eq!(LibraryFilter::parse(filter.as_str()), Some(filter));
        }
        assert_eq!(LibraryOrder::parse("asc"), Some(LibraryOrder::Asc));
        assert_eq!(LibraryOrder::parse("desc"), Some(LibraryOrder::Desc));
    }
}
