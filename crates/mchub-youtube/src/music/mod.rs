//! Pure, zero-panic parsers for raw YouTube Music InnerTube JSON payloads
//! (`WEB_REMIX` and `ANDROID_MUSIC`), plus deterministic album-to-audio matching.
//!
//! Every parser tolerates missing fields (degrading only that row) and skips
//! unknown or non-music renderers while counting both in [`ParseStats`].

pub mod album;
pub mod browse;
pub mod common;
pub mod credits;
pub mod lyrics;
pub mod next;
pub mod playlist;
pub mod search;

#[cfg(test)]
mod tests;

pub use album::{
    match_album_audio_all, match_album_audio_track, match_search_audio_track, parse_album,
    AUDIO_MATCH_DURATION_TOLERANCE_MS,
};
pub use browse::{
    find_chart_song_playlists, parse_artist, parse_browse_page, parse_browse_page_with_hint,
    parse_charts, parse_moods, ChartSongPlaylists,
};
pub use common::{
    best_square_or_largest_thumbnail_url, normalize_artist_for_match, normalize_playlist_id,
    normalize_title_for_match, parse_duration_ms, parse_track_count, parse_year, RowKindHint,
};
pub use credits::parse_credits;
pub use lyrics::{parse_lyrics, parse_lyrics_timed, parse_lyrics_web};
pub use next::parse_next;
pub use playlist::parse_playlist;
pub use search::{
    parse_search, parse_suggestions, SEARCH_FILTER_ALBUMS, SEARCH_FILTER_ARTISTS,
    SEARCH_FILTER_COMMUNITY_PLAYLISTS, SEARCH_FILTER_FEATURED_PLAYLISTS, SEARCH_FILTER_SONGS,
    SEARCH_FILTER_VIDEOS,
};

use mchub_models::MusicAlbumKind;
use serde::{Deserialize, Serialize};

/// Non-fatal telemetry recorded by every parser so callers can observe drift.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParseStats {
    /// Count of unrecognised or non-music renderers cleanly skipped.
    pub skipped_renderers: usize,
    /// Count of individual items that degraded (e.g. missing optional metadata or dropped incomplete row).
    pub degraded_rows: usize,
}

impl ParseStats {
    pub fn merge(&mut self, other: ParseStats) {
        self.skipped_renderers = self
            .skipped_renderers
            .saturating_add(other.skipped_renderers);
        self.degraded_rows = self.degraded_rows.saturating_add(other.degraded_rows);
    }
}

/// YouTube Music `musicVideoType` classification.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RawVideoType {
    /// Audio Track Video (`MUSIC_VIDEO_TYPE_ATV`) — clean album audio.
    Atv,
    /// Official Music Video (`MUSIC_VIDEO_TYPE_OMV`) — may contain skits/intros.
    Omv,
    /// User-Generated Content (`MUSIC_VIDEO_TYPE_UGC`).
    Ugc,
    /// Official source music clip (`MUSIC_VIDEO_TYPE_OFFICIAL_SOURCE_MUSIC`).
    OfficialSourceMusic,
    #[default]
    Unknown,
}

impl RawVideoType {
    pub fn is_audio_track(self) -> bool {
        matches!(self, Self::Atv)
    }

    pub fn is_video_source(self) -> bool {
        matches!(self, Self::Omv | Self::Ugc | Self::OfficialSourceMusic)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawThumbnail {
    pub url: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawArtistRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawAlbumRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawSectionEndpoint {
    pub browse_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<String>,
    /// True when this "See all" endpoint originated from a shelf of videos (e.g. an artist's
    /// `Videos` or `Live performances` shelf), so section rows stay `RawItem::Video`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub videos: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawTrack {
    pub video_id: String,
    pub video_type: RawVideoType,
    pub title: String,
    #[serde(default)]
    pub artists: Vec<RawArtistRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<RawAlbumRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub explicit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_no: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plays_text: Option<String>,
    #[serde(default)]
    pub thumbnails: Vec<RawThumbnail>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits_browse_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub radio_playlist_id: Option<String>,
    #[serde(default)]
    pub unavailable: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawAlbumSummary {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub artists: Vec<RawArtistRef>,
    #[serde(default)]
    pub kind: MusicAlbumKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u16>,
    #[serde(default)]
    pub explicit: bool,
    #[serde(default)]
    pub thumbnails: Vec<RawThumbnail>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawArtistSummary {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub thumbnails: Vec<RawThumbnail>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawPlaylistSummary {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_count: Option<u32>,
    #[serde(default)]
    pub thumbnails: Vec<RawThumbnail>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawMoodCategory {
    pub title: String,
    pub browse_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tint_hex: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawChartCountry {
    pub code: String,
    pub name: String,
    #[serde(default)]
    pub selected: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "item_type", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum RawItem {
    Track(RawTrack),
    Video(RawTrack),
    Album(RawAlbumSummary),
    Artist(RawArtistSummary),
    Playlist(RawPlaylistSummary),
    Mood(RawMoodCategory),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RawShelfStyleHint {
    #[default]
    Cards,
    SquareGrid,
    SongRows,
    Circles,
    Chips,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawShelf {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub style_hint: RawShelfStyleHint,
    #[serde(default)]
    pub items: Vec<RawItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub see_all: Option<RawSectionEndpoint>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawBrowsePage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub shelves: Vec<RawShelf>,
    #[serde(default)]
    pub chips: Vec<RawMoodCategory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(default)]
    pub stats: ParseStats,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawChartsPage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_country: Option<String>,
    #[serde(default)]
    pub countries: Vec<RawChartCountry>,
    #[serde(default)]
    pub shelves: Vec<RawShelf>,
    #[serde(default)]
    pub stats: ParseStats,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawMoodsPage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub shelves: Vec<RawShelf>,
    #[serde(default)]
    pub stats: ParseStats,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawArtistPage {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub banner_thumbnails: Vec<RawThumbnail>,
    #[serde(default)]
    pub avatar_thumbnails: Vec<RawThumbnail>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listeners_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bio: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub radio_video_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub radio_playlist_id: Option<String>,
    #[serde(default)]
    pub shelves: Vec<RawShelf>,
    #[serde(default)]
    pub stats: ParseStats,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawAlbumPage {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub artists: Vec<RawArtistRef>,
    #[serde(default)]
    pub kind: MusicAlbumKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u16>,
    #[serde(default)]
    pub explicit: bool,
    #[serde(default)]
    pub thumbnails: Vec<RawThumbnail>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_playlist_id: Option<String>,
    #[serde(default)]
    pub tracks: Vec<RawTrack>,
    #[serde(default)]
    pub other_versions: Vec<RawAlbumSummary>,
    #[serde(default)]
    pub more_by_artist: Vec<RawAlbumSummary>,
    #[serde(default)]
    pub stats: ParseStats,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawPlaylistPage {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub thumbnails: Vec<RawThumbnail>,
    #[serde(default)]
    pub tracks: Vec<RawTrack>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(default)]
    pub stats: ParseStats,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawNextPage {
    #[serde(default)]
    pub tracks: Vec<RawTrack>,
    /// `(primary_video_id, counterpart_track)` extracted from `playlistPanelVideoWrapperRenderer`.
    #[serde(default)]
    pub counterparts: Vec<(String, RawTrack)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lyrics_browse_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub related_browse_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(default)]
    pub stats: ParseStats,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawSearchPage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top: Option<RawItem>,
    #[serde(default)]
    pub songs: Vec<RawTrack>,
    #[serde(default)]
    pub albums: Vec<RawAlbumSummary>,
    #[serde(default)]
    pub artists: Vec<RawArtistSummary>,
    #[serde(default)]
    pub playlists: Vec<RawPlaylistSummary>,
    #[serde(default)]
    pub videos: Vec<RawTrack>,
    /// Filter label -> YTM `params` tokens returned in search filter chips.
    #[serde(default)]
    pub filter_params: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(default)]
    pub stats: ParseStats,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawSuggestionsPage {
    #[serde(default)]
    pub queries: Vec<String>,
    #[serde(default)]
    pub items: Vec<RawItem>,
    #[serde(default)]
    pub stats: ParseStats,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawLyricLine {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_ms: Option<u64>,
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawLyricsPage {
    #[serde(default)]
    pub synced: bool,
    #[serde(default)]
    pub lines: Vec<RawLyricLine>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default)]
    pub stats: ParseStats,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawCreditSection {
    pub role: String,
    #[serde(default)]
    pub names: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawCreditsPage {
    #[serde(default)]
    pub sections: Vec<RawCreditSection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Track summary carried inside `dismissableDialogRenderer.metadata` when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_meta: Option<RawTrack>,
    #[serde(default)]
    pub stats: ParseStats,
}
