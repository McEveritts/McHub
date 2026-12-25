//! Shared Music data transfer objects, validators, Apple-Music-style sort helpers,
//! and WebSocket payload contracts between `mchub-server` and `mchub-web`.
//!
//! All numeric fields use integers (milliseconds, tenths/hundredths of dB, basis points)
//! so every model and WebSocket event derives `PartialEq, Eq`.

use crate::{is_safe_media_id, is_valid_yt_video_id, UserSummary};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::BTreeMap;

pub const MUSIC_QUEUE_MAX_ITEMS: usize = 1_000;
pub const MUSIC_PINS_MAX: usize = 6;
pub const MUSIC_CROSSFADE_MAX_MS: u16 = 12_000;
pub const MUSIC_EQ_BAND_MIN_TENTHS_DB: i16 = -120;
pub const MUSIC_EQ_BAND_MAX_TENTHS_DB: i16 = 120;
pub const MUSIC_EQ_BAND_COUNT: usize = 10;
pub const MUSIC_PARTY_CODE_LEN: usize = 6;

/// Validates a Music track reference string:
/// - `yt:<11-char YouTube videoId>` for a catalogue row not yet persisted locally
/// - `trk_<id>` (4..=56 `[A-Za-z0-9_-]` chars) for our canonical local record
pub fn is_valid_music_track_ref(raw: &str) -> bool {
    if let Some(vid) = raw.strip_prefix("yt:") {
        return is_valid_yt_video_id(vid);
    }
    if let Some(id) = raw.strip_prefix("trk_") {
        return (4..=56).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    }
    false
}

/// Validates a Music entity identifier (album, artist, playlist, folder, station, mix slug).
pub fn is_valid_music_entity_id(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 128
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Validates a 6-character unambiguous Listen Together room code.
pub fn is_safe_music_party_code(code: &str) -> bool {
    code.len() == MUSIC_PARTY_CODE_LEN
        && code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// Builds a colon-free `MediaRef.item_id` safe for `is_safe_media_id`:
/// `track_<id>`, `album_<id>`, `artist_<id>`, or `playlist_<id>`.
/// For `yt:<videoId>` track refs, encodes as `track_yt_<videoId>`.
pub fn music_chat_media_id(kind: &str, raw_id: &str) -> Option<String> {
    let prefix = match kind {
        "track" | "album" | "artist" | "playlist" => kind,
        _ => return None,
    };
    let clean = if prefix == "track" {
        if let Some(vid) = raw_id.strip_prefix("yt:") {
            if !is_valid_yt_video_id(vid) {
                return None;
            }
            format!("yt_{vid}")
        } else {
            raw_id.to_string()
        }
    } else {
        raw_id.to_string()
    };
    let candidate = format!("{prefix}_{clean}");
    is_safe_media_id(&candidate).then_some(candidate)
}

/// Parses a colon-free Music `MediaRef.item_id` into `(kind, id)` and returns
/// the canonical `/music/...` route path.
pub fn music_media_item_href(item_id: &str) -> Option<String> {
    if !is_safe_media_id(item_id) {
        return None;
    }
    if let Some(rest) = item_id.strip_prefix("track_") {
        if rest.is_empty() {
            return None;
        }
        let target = rest
            .strip_prefix("yt_")
            .filter(|v| is_valid_yt_video_id(v))
            .map(|v| format!("yt:{v}"))
            .unwrap_or_else(|| rest.to_string());
        return Some(format!("/music/track/{target}"));
    }
    if let Some(rest) = item_id.strip_prefix("album_") {
        if !rest.is_empty() {
            return Some(format!("/music/album/{rest}"));
        }
    }
    if let Some(rest) = item_id.strip_prefix("artist_") {
        if !rest.is_empty() {
            return Some(format!("/music/artist/{rest}"));
        }
    }
    if let Some(rest) = item_id.strip_prefix("playlist_") {
        if !rest.is_empty() {
            return Some(format!("/music/playlist/{rest}"));
        }
    }
    None
}

/// Folds common Latin diacritics and ligatures to lowercase ASCII and drops combining marks.
fn fold_char(ch: char, out: &mut String) {
    // Drop Unicode combining diacritical marks (handles NFD-decomposed inputs identically to NFC).
    if matches!(
        ch as u32,
        0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F
    ) {
        return;
    }
    match ch {
        'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' | 'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'Ā' | 'ā' | 'Ă'
        | 'ă' | 'Ą' | 'ą' => out.push('a'),
        'Æ' | 'æ' => out.push_str("ae"),
        'Ç' | 'ç' | 'Ć' | 'ć' | 'Ĉ' | 'ĉ' | 'Ċ' | 'ċ' | 'Č' | 'č' => out.push('c'),
        'Ð' | 'ð' | 'Ď' | 'ď' | 'Đ' | 'đ' => out.push('d'),
        'È' | 'É' | 'Ê' | 'Ë' | 'è' | 'é' | 'ê' | 'ë' | 'Ē' | 'ē' | 'Ĕ' | 'ĕ' | 'Ė' | 'ė' | 'Ę'
        | 'ę' | 'Ě' | 'ě' => out.push('e'),
        'Ĝ' | 'ĝ' | 'Ğ' | 'ğ' | 'Ġ' | 'ġ' | 'Ģ' | 'ģ' => out.push('g'),
        'Ĥ' | 'ĥ' | 'Ħ' | 'ħ' => out.push('h'),
        'Ì' | 'Í' | 'Î' | 'Ï' | 'ì' | 'í' | 'î' | 'ï' | 'Ĩ' | 'ĩ' | 'Ī' | 'ī' | 'Ĭ' | 'ĭ' | 'Į'
        | 'į' | 'İ' | 'ı' => out.push('i'),
        'Ĳ' | 'ĳ' => out.push_str("ij"),
        'Ĵ' | 'ĵ' => out.push('j'),
        'Ķ' | 'ķ' | 'ĸ' => out.push('k'),
        'Ĺ' | 'ĺ' | 'Ļ' | 'ļ' | 'Ľ' | 'ľ' | 'Ŀ' | 'ŀ' | 'Ł' | 'ł' => out.push('l'),
        'Ñ' | 'ñ' | 'Ń' | 'ń' | 'Ņ' | 'ņ' | 'Ň' | 'ň' | 'ŉ' | 'Ŋ' | 'ŋ' => out.push('n'),
        'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø' | 'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'Ō' | 'ō' | 'Ŏ'
        | 'ŏ' | 'Ő' | 'ő' => out.push('o'),
        'Œ' | 'œ' => out.push_str("oe"),
        'Ŕ' | 'ŕ' | 'Ŗ' | 'ŗ' | 'Ř' | 'ř' => out.push('r'),
        'Ś' | 'ś' | 'Ŝ' | 'ŝ' | 'Ş' | 'ş' | 'Š' | 'š' | 'Ș' | 'ș' => out.push('s'),
        'ß' | 'ẞ' => out.push_str("ss"),
        'Ţ' | 'ţ' | 'Ť' | 'ť' | 'Ŧ' | 'ŧ' | 'Ț' | 'ț' => out.push('t'),
        'Þ' | 'þ' => out.push_str("th"),
        'Ù' | 'Ú' | 'Û' | 'Ü' | 'ù' | 'ú' | 'û' | 'ü' | 'Ũ' | 'ũ' | 'Ū' | 'ū' | 'Ŭ' | 'ŭ' | 'Ů'
        | 'ů' | 'Ű' | 'ű' | 'Ų' | 'ų' => out.push('u'),
        'Ŵ' | 'ŵ' => out.push('w'),
        'Ý' | 'ý' | 'ÿ' | 'Ŷ' | 'ŷ' | 'Ÿ' => out.push('y'),
        'Ź' | 'ź' | 'Ż' | 'ż' | 'Ž' | 'ž' => out.push('z'),
        other => {
            for lower in other.to_lowercase() {
                out.push(lower);
            }
        }
    }
}

/// Computes the canonical Apple-Music-style sort key shared by server and web:
/// 1. Trim outer whitespace and collapse internal whitespace runs.
/// 2. Lowercase and fold Latin diacritics (NFC and NFD).
/// 3. Strip a single leading English article (`"the "`, `"a "`, `"an "`) when followed by text.
pub fn music_sort_key(raw: &str) -> String {
    let mut folded = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.trim().chars() {
        if ch.is_whitespace() {
            if !prev_space {
                folded.push(' ');
                prev_space = true;
            }
        } else {
            fold_char(ch, &mut folded);
            prev_space = false;
        }
    }
    let trimmed = folded.trim();
    for article in ["the ", "an ", "a "] {
        if let Some(rest) = trimmed.strip_prefix(article) {
            let rest = rest.trim_start();
            if !rest.is_empty() {
                return rest.to_string();
            }
        }
    }
    trimmed.to_string()
}

/// Returns the A-Z jump-index bucket for a normalized `sort_key` (or `"#"` for digits/symbols).
pub fn music_sort_bucket(sort_key: &str) -> &'static str {
    const LETTERS: [&str; 26] = [
        "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P", "Q", "R",
        "S", "T", "U", "V", "W", "X", "Y", "Z",
    ];
    match sort_key.as_bytes().first().copied() {
        Some(b @ b'a'..=b'z') => LETTERS[(b - b'a') as usize],
        Some(b @ b'A'..=b'Z') => LETTERS[(b - b'A') as usize],
        _ => "#",
    }
}

/// Convenience helper: computes the A-Z / `#` bucket directly from an unnormalized display label.
pub fn music_label_bucket(raw: &str) -> &'static str {
    music_sort_bucket(&music_sort_key(raw))
}

/// Compares two normalized sort keys with Apple Music ordering: `A..=Z` first, `#` last.
pub fn cmp_music_sort_keys(a: &str, b: &str) -> Ordering {
    let a_alpha = a
        .as_bytes()
        .first()
        .is_some_and(|c| c.is_ascii_alphabetic());
    let b_alpha = b
        .as_bytes()
        .first()
        .is_some_and(|c| c.is_ascii_alphabetic());
    match (a_alpha, b_alpha) {
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        _ => a.cmp(b),
    }
}

/// Compares two tracks within an album: disc number ascending, then track number ascending,
/// then title sort key.
pub fn cmp_album_track_order(a: &MusicTrack, b: &MusicTrack) -> Ordering {
    let ad = a.disc_no.unwrap_or(1);
    let bd = b.disc_no.unwrap_or(1);
    ad.cmp(&bd)
        .then_with(|| {
            a.track_no
                .unwrap_or(u16::MAX)
                .cmp(&b.track_no.unwrap_or(u16::MAX))
        })
        .then_with(|| cmp_music_sort_keys(&music_sort_key(&a.title), &music_sort_key(&b.title)))
}

// =============================================================================================
// Status & Core Catalogue Entities
// =============================================================================================

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicStatus {
    pub enabled: bool,
    pub allowed: bool,
    #[serde(default)]
    pub song_cache: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicTrackState {
    #[serde(default)]
    pub in_library: bool,
    #[serde(default)]
    pub favorite: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating: Option<u8>,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub unavailable: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicArtistRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicAlbumRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicArt {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumb_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tint: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicTrack {
    #[serde(rename = "ref")]
    pub track_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub music_video_id: Option<String>,
    pub title: String,
    #[serde(default)]
    pub artists: Vec<MusicArtistRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<MusicAlbumRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub explicit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc_no: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_no: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genre: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub art: Option<MusicArt>,
    #[serde(default)]
    pub is_video: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plays_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_played_at: Option<String>,
    #[serde(default)]
    pub play_count: u64,
    #[serde(default)]
    pub state: MusicTrackState,
}

impl MusicTrack {
    /// Comma-separated artist display string.
    pub fn artist_display(&self) -> String {
        if self.artists.is_empty() {
            "Unknown Artist".to_string()
        } else {
            self.artists
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum MusicAlbumKind {
    #[default]
    Album,
    Single,
    Ep,
    Compilation,
}

impl MusicAlbumKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Album => "album",
            Self::Single => "single",
            Self::Ep => "ep",
            Self::Compilation => "compilation",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "single" => Self::Single,
            "ep" => Self::Ep,
            "compilation" => Self::Compilation,
            _ => Self::Album,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Album => "Album",
            Self::Single => "Single",
            Self::Ep => "EP",
            Self::Compilation => "Compilation",
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicAlbumSummary {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub artists: Vec<MusicArtistRef>,
    #[serde(default)]
    pub kind: MusicAlbumKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub art: Option<MusicArt>,
    #[serde(default)]
    pub explicit: bool,
    #[serde(default)]
    pub in_library: bool,
    #[serde(default)]
    pub favorite: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library_track_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_count: Option<u32>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicAlbumPage {
    pub album: MusicAlbumSummary,
    #[serde(default)]
    pub tracks: Vec<MusicTrack>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_playlist_id: Option<String>,
    #[serde(default)]
    pub other_versions: Vec<MusicAlbumSummary>,
    #[serde(default)]
    pub more_by_artist: Vec<MusicAlbumSummary>,
    #[serde(default)]
    pub complete_available: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicArtistSummary {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub art: Option<MusicArt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub in_library: bool,
    #[serde(default)]
    pub favorite: bool,
}

/// Opaque server-sealed `{browse_id, params}` section continuation token.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(transparent)]
pub struct MusicSectionToken(pub String);

impl MusicSectionToken {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for MusicSectionToken {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for MusicSectionToken {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicArtistPage {
    pub artist: MusicArtistSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banner: Option<MusicArt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listeners_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bio: Option<String>,
    #[serde(default)]
    pub shelves: Vec<MusicShelf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub radio_seed: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum MusicPlaylistSource {
    #[default]
    Local,
    Ytm,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum MusicPlaylistKind {
    #[default]
    User,
    Smart,
    Favorites,
    Mix,
}

impl MusicPlaylistKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Smart => "smart",
            Self::Favorites => "favorites",
            Self::Mix => "mix",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "smart" => Self::Smart,
            "favorites" | "favourites" => Self::Favorites,
            "mix" => Self::Mix,
            _ => Self::User,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicPlaylistSummary {
    pub id: String,
    #[serde(default)]
    pub source: MusicPlaylistSource,
    #[serde(default)]
    pub kind: MusicPlaylistKind,
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub art: Option<MusicArt>,
    /// Artwork of the first (up to four) different albums, for a 2x2 cover drawn by the page.
    /// Empty when the playlist has its own artwork or no songs with artwork.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cover_arts: Vec<MusicArt>,
    #[serde(default)]
    pub track_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub collaborative: bool,
    #[serde(default)]
    pub can_edit: bool,
    /// Only the owner may rename, move or delete the playlist; editors change its songs.
    #[serde(default)]
    pub is_owner: bool,
    #[serde(default)]
    pub revision: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicPlaylistItem {
    pub item_id: String,
    pub track: MusicTrack,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added_by: Option<UserSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added_at: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicPlaylistPage {
    pub playlist: MusicPlaylistSummary,
    #[serde(default)]
    pub items: Vec<MusicPlaylistItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules: Option<MusicSmartRules>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicStation {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    pub seed_kind: String,
    pub seed_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub art: Option<MusicArt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicMood {
    pub id: String,
    pub title: String,
    pub token: MusicSectionToken,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub art: Option<MusicArt>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "item_type", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum MusicItem {
    Track(MusicTrack),
    Album(MusicAlbumSummary),
    Artist(MusicArtistSummary),
    Playlist(MusicPlaylistSummary),
    Station(MusicStation),
    Mood(MusicMood),
    Video(MusicTrack),
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum MusicShelfStyle {
    Hero,
    #[default]
    Cards,
    SquareGrid,
    SongRows,
    Circles,
    Chips,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicShelf {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub style: MusicShelfStyle,
    #[serde(default)]
    pub items: Vec<MusicItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub see_all: Option<MusicSectionToken>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicShelfPage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub shelves: Vec<MusicShelf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicChartCountry {
    pub code: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicChartsPage {
    pub country: String,
    #[serde(default)]
    pub countries: Vec<MusicChartCountry>,
    #[serde(default)]
    pub shelves: Vec<MusicShelf>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicSearchResponse {
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top: Option<MusicItem>,
    #[serde(default)]
    pub songs: Vec<MusicTrack>,
    #[serde(default)]
    pub albums: Vec<MusicAlbumSummary>,
    #[serde(default)]
    pub artists: Vec<MusicArtistSummary>,
    #[serde(default)]
    pub playlists: Vec<MusicPlaylistSummary>,
    #[serde(default)]
    pub videos: Vec<MusicTrack>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicSuggestions {
    #[serde(default)]
    pub queries: Vec<String>,
    #[serde(default)]
    pub items: Vec<MusicItem>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicResolveResponse {
    pub path: String,
    pub kind: String,
    pub id: String,
}

// =============================================================================================
// Lyrics, Credits & Playback
// =============================================================================================

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicLyricLine {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_ms: Option<u64>,
    pub text: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicLyrics {
    #[serde(default)]
    pub synced: bool,
    #[serde(default)]
    pub lines: Vec<MusicLyricLine>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicCreditSection {
    pub role: String,
    #[serde(default)]
    pub names: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicCredits {
    #[serde(default)]
    pub sections: Vec<MusicCreditSection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicPlayback {
    #[serde(rename = "ref")]
    pub track_ref: String,
    pub video_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub music_video_id: Option<String>,
    pub url: String,
    pub mime: String,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loudness_centi_db: Option<i32>,
    pub expires_at: String,
    #[serde(default)]
    pub cached: bool,
    #[serde(default)]
    pub is_video_audio: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicRadioPage {
    #[serde(default)]
    pub tracks: Vec<MusicTrack>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicRecordPlayRequest {
    #[serde(rename = "ref")]
    pub track_ref: String,
    /// Client-generated id that makes retries and unload beacons idempotent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_play_id: Option<String>,
    #[serde(default)]
    pub ms_played: u64,
    #[serde(default)]
    pub completed: bool,
    #[serde(default)]
    pub skipped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
}

// =============================================================================================
// Library, Sorting, Smart Playlists, Folders, Pins & Export
// =============================================================================================

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicLibraryPage<T> {
    #[serde(default)]
    pub items: Vec<T>,
    #[serde(default)]
    pub total: u64,
    #[serde(default)]
    pub buckets: Vec<(String, u32)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicGenreSummary {
    pub name: String,
    #[serde(default)]
    pub track_count: u32,
    #[serde(default)]
    pub album_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub art: Option<MusicArt>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicComposerSummary {
    pub name: String,
    #[serde(default)]
    pub track_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub art: Option<MusicArt>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicLibrarySearchResponse {
    pub query: String,
    #[serde(default)]
    pub songs: Vec<MusicTrack>,
    #[serde(default)]
    pub albums: Vec<MusicAlbumSummary>,
    #[serde(default)]
    pub artists: Vec<MusicArtistSummary>,
    #[serde(default)]
    pub playlists: Vec<MusicPlaylistSummary>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum MusicSort {
    #[default]
    Title,
    Artist,
    Album,
    Year,
    RecentlyAdded,
    RecentlyPlayed,
    Plays,
    Rating,
    Duration,
}

impl MusicSort {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Title => "title",
            Self::Artist => "artist",
            Self::Album => "album",
            Self::Year => "year",
            Self::RecentlyAdded => "recently_added",
            Self::RecentlyPlayed => "recently_played",
            Self::Plays => "plays",
            Self::Rating => "rating",
            Self::Duration => "duration",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "artist" => Self::Artist,
            "album" => Self::Album,
            "year" => Self::Year,
            "recently_added" | "recent" | "added" => Self::RecentlyAdded,
            "recently_played" | "played" => Self::RecentlyPlayed,
            "plays" | "play_count" => Self::Plays,
            "rating" => Self::Rating,
            "duration" => Self::Duration,
            _ => Self::Title,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SortDir {
    #[default]
    Asc,
    Desc,
}

impl SortDir {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Asc => "asc",
            Self::Desc => "desc",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "desc" => Self::Desc,
            _ => Self::Asc,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum MusicSmartField {
    #[default]
    Title,
    Artist,
    Album,
    Genre,
    Year,
    AddedAt,
    LastPlayedAt,
    PlayCount,
    SkipCount,
    Favorite,
    Rating,
    Explicit,
    DurationMs,
    InPlaylist,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum MusicSmartOp {
    #[default]
    Contains,
    NotContains,
    Is,
    IsNot,
    Gt,
    Lt,
    InLastDays,
    NotInLastDays,
    IsTrue,
    IsFalse,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicSmartRule {
    pub field: MusicSmartField,
    pub op: MusicSmartOp,
    #[serde(default)]
    pub value: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicSmartRules {
    #[serde(default = "default_true")]
    pub match_all: bool,
    #[serde(default)]
    pub rules: Vec<MusicSmartRule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(default)]
    pub sort: MusicSort,
    #[serde(default)]
    pub dir: SortDir,
    #[serde(default = "default_true")]
    pub live: bool,
}

impl Default for MusicSmartRules {
    fn default() -> Self {
        Self {
            match_all: true,
            rules: Vec::new(),
            limit: Some(50),
            sort: MusicSort::RecentlyAdded,
            dir: SortDir::Desc,
            live: true,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicTrackFavoriteRequest {
    pub favorite: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicTrackRatingRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating: Option<u8>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicTrackHiddenRequest {
    pub hidden: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicEntityFavoriteRequest {
    pub favorite: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicTrackInfoPatchRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genre: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc_no: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_no: Option<u16>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicTrackReplaceRequest {
    pub video_id: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicCreatePlaylistRequest {
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub kind: MusicPlaylistKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
    #[serde(default)]
    pub collaborative: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules: Option<MusicSmartRules>,
    #[serde(default)]
    pub track_refs: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicUpdatePlaylistRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::deserialize_double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub folder_id: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collaborative: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules: Option<MusicSmartRules>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicPlaylistAddItemsRequest {
    pub track_refs: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicPlaylistReorderRequest {
    pub item_ids: Vec<String>,
    pub revision: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicPlaylistImportRequest {
    pub url_or_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MusicPlaylistImportStatus {
    #[default]
    Queued,
    Running,
    Completed,
    Failed,
}

/// Progress of one background playlist import.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicPlaylistImportJob {
    pub job_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playlist_id: Option<String>,
    pub source_playlist_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub status: MusicPlaylistImportStatus,
    #[serde(default)]
    pub imported_tracks: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tracks: Option<u32>,
    #[serde(default)]
    pub skipped_tracks: u32,
    #[serde(default)]
    pub pages_fetched: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicPlaylistFolder {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub title: String,
    #[serde(default)]
    pub sort_key: i64,
    #[serde(default)]
    pub playlist_count: u32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicCreateFolderRequest {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicUpdateFolderRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::deserialize_double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub parent_id: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort_key: Option<i64>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum MusicPinKind {
    #[default]
    Playlist,
    Album,
    Artist,
    Track,
}

impl MusicPinKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Playlist => "playlist",
            Self::Album => "album",
            Self::Artist => "artist",
            Self::Track => "track",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "playlist" => Some(Self::Playlist),
            "album" => Some(Self::Album),
            "artist" => Some(Self::Artist),
            "track" => Some(Self::Track),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicPin {
    pub kind: MusicPinKind,
    pub target_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub art: Option<MusicArt>,
    #[serde(default)]
    pub sort_key: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicPinInput {
    pub kind: MusicPinKind,
    pub target_id: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicPinsUpdateRequest {
    pub pins: Vec<MusicPinInput>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicLibraryExportPayload {
    pub schema_version: u32,
    pub exported_at: String,
    #[serde(default)]
    pub songs: Vec<MusicTrack>,
    #[serde(default)]
    pub albums: Vec<MusicAlbumSummary>,
    #[serde(default)]
    pub artists: Vec<MusicArtistSummary>,
    #[serde(default)]
    pub playlists: Vec<MusicPlaylistPage>,
    #[serde(default)]
    pub folders: Vec<MusicPlaylistFolder>,
    #[serde(default)]
    pub pins: Vec<MusicPin>,
    #[serde(default)]
    pub prefs: MusicPrefs,
}

// =============================================================================================
// Preferences & Queue
// =============================================================================================

fn default_true() -> bool {
    true
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum MusicLibraryViewMode {
    #[default]
    Grid,
    List,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicSectionPref {
    #[serde(default)]
    pub view: MusicLibraryViewMode,
    #[serde(default)]
    pub sort: MusicSort,
    #[serde(default)]
    pub dir: SortDir,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicPrefs {
    /// Crossfade duration in milliseconds (`0..=12000`; `0` = off).
    #[serde(default)]
    pub crossfade_ms: u16,
    #[serde(default = "default_true")]
    pub gapless: bool,
    #[serde(default = "default_true")]
    pub sound_check: bool,
    #[serde(default)]
    pub eq_enabled: bool,
    #[serde(default = "default_eq_preset")]
    pub eq_preset: String,
    /// 10-band graphic EQ gains in tenths of a dB (`-120..=120` = `-12.0..=+12.0 dB`).
    #[serde(default)]
    pub eq_bands: [i16; MUSIC_EQ_BAND_COUNT],
    #[serde(default = "default_true")]
    pub autoplay: bool,
    #[serde(default = "default_true")]
    pub allow_explicit: bool,
    /// Opt-in: other household members see recent listening only after the user turns this on.
    #[serde(default)]
    pub share_listening: bool,
    /// Favouriting a song, album or artist also adds it to the library.
    #[serde(default = "default_true")]
    pub add_favorites_to_library: bool,
    #[serde(default)]
    pub onboarding_done: bool,
    #[serde(default)]
    pub section_prefs: BTreeMap<String, MusicSectionPref>,
}

fn default_eq_preset() -> String {
    "flat".to_string()
}

impl Default for MusicPrefs {
    fn default() -> Self {
        Self {
            crossfade_ms: 0,
            gapless: true,
            sound_check: true,
            eq_enabled: false,
            eq_preset: default_eq_preset(),
            eq_bands: [0; MUSIC_EQ_BAND_COUNT],
            autoplay: true,
            allow_explicit: true,
            share_listening: false,
            add_favorites_to_library: true,
            onboarding_done: false,
            section_prefs: BTreeMap::new(),
        }
    }
}

impl MusicPrefs {
    /// Clamps numeric fields to safe contract bounds.
    pub fn clamp_in_place(&mut self) {
        self.crossfade_ms = self.crossfade_ms.min(MUSIC_CROSSFADE_MAX_MS);
        for band in &mut self.eq_bands {
            *band = (*band).clamp(MUSIC_EQ_BAND_MIN_TENTHS_DB, MUSIC_EQ_BAND_MAX_TENTHS_DB);
        }
        if self.eq_preset.trim().is_empty() {
            self.eq_preset = default_eq_preset();
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicPrefsEnvelope {
    pub prefs: MusicPrefs,
    #[serde(default)]
    pub revision: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum MusicRepeatMode {
    #[default]
    Off,
    All,
    One,
}

impl MusicRepeatMode {
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::All,
            Self::All => Self::One,
            Self::One => Self::Off,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicQueueEntry {
    pub entry_id: String,
    pub track: MusicTrack,
    #[serde(default)]
    pub source: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicQueueState {
    #[serde(default)]
    pub items: Vec<MusicQueueEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<u32>,
    #[serde(default)]
    pub position_ms: u64,
    #[serde(default)]
    pub repeat: MusicRepeatMode,
    #[serde(default)]
    pub shuffle: bool,
    #[serde(default = "default_true")]
    pub autoplay: bool,
    #[serde(default)]
    pub revision: i64,
    #[serde(default)]
    pub updated_by_device_id: String,
    #[serde(default)]
    pub updated_at: String,
}

// =============================================================================================
// Personalization, Replay, History & Onboarding
// =============================================================================================

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicMix {
    pub slug: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub art: Option<MusicArt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub track_count: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicFriendActivity {
    pub user: UserSummary,
    pub track: MusicTrack,
    pub played_at: String,
    #[serde(default)]
    pub listening_now: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicForYouPage {
    #[serde(default)]
    pub onboarding_needed: bool,
    #[serde(default)]
    pub top_picks: Vec<MusicItem>,
    #[serde(default)]
    pub recently_played: Vec<MusicItem>,
    #[serde(default)]
    pub heavy_rotation: Vec<MusicItem>,
    #[serde(default)]
    pub mixes: Vec<MusicMix>,
    #[serde(default)]
    pub stations: Vec<MusicStation>,
    #[serde(default)]
    pub more_like: Vec<MusicShelf>,
    #[serde(default)]
    pub friends_listening: Vec<MusicFriendActivity>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicReplayEntry<T> {
    pub rank: u32,
    pub item: T,
    #[serde(default)]
    pub plays: u64,
    #[serde(default)]
    pub minutes: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicReplayMilestone {
    pub id: String,
    pub title: String,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub achieved_at: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicReplay {
    #[serde(default)]
    pub available_periods: Vec<String>,
    pub period: String,
    #[serde(default)]
    pub minutes: u64,
    #[serde(default)]
    pub plays: u64,
    #[serde(default)]
    pub songs: Vec<MusicReplayEntry<MusicTrack>>,
    #[serde(default)]
    pub albums: Vec<MusicReplayEntry<MusicAlbumSummary>>,
    #[serde(default)]
    pub artists: Vec<MusicReplayEntry<MusicArtistSummary>>,
    #[serde(default)]
    pub milestones: Vec<MusicReplayMilestone>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicPlayHistoryEntry {
    pub id: i64,
    pub track: MusicTrack,
    pub played_at: String,
    #[serde(default)]
    pub ms_played: u64,
    #[serde(default)]
    pub completed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicPlayHistoryPage {
    #[serde(default)]
    pub items: Vec<MusicPlayHistoryEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicCreateStationRequest {
    pub seed_kind: String,
    pub seed_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicOnboardingArtist {
    pub artist: MusicArtistSummary,
    #[serde(default)]
    pub from_tube_subscription: bool,
    #[serde(default)]
    pub preselected: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicOnboardingArtistsResponse {
    #[serde(default)]
    pub already_done: bool,
    #[serde(default)]
    pub candidates: Vec<MusicOnboardingArtist>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicOnboardingSubmitRequest {
    #[serde(default)]
    pub artist_ids: Vec<String>,
    #[serde(default)]
    pub skipped: bool,
}

// =============================================================================================
// Social: Collaborative Playlists, Listen Together Parties & Friends
// =============================================================================================

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicPlaylistInviteResponse {
    pub playlist_id: String,
    pub invite_code: String,
    pub join_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicPlaylistMember {
    pub user: UserSummary,
    pub role: String,
    pub joined_at: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicPartyParticipant {
    pub user_id: String,
    pub username: String,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    #[serde(default)]
    pub is_host: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicPartyRoom {
    pub code: String,
    pub host_user_id: String,
    #[serde(default)]
    pub queue: Vec<MusicQueueEntry>,
    #[serde(default)]
    pub current_index: u32,
    #[serde(default = "default_true")]
    pub is_paused: bool,
    #[serde(default)]
    pub position_ms: u64,
    /// Playback rate in basis points (`10_000` = `1.00x`), integer for `Eq`.
    #[serde(default = "default_rate_bps")]
    pub playback_rate_bps: u32,
    #[serde(default)]
    pub shared_controls: bool,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub updated_at_ms: i64,
    #[serde(default)]
    pub participants: Vec<MusicPartyParticipant>,
}

fn default_rate_bps() -> u32 {
    10_000
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicPartyCreateRequest {
    #[serde(default)]
    pub queue: Vec<MusicQueueEntry>,
    #[serde(default)]
    pub current_index: u32,
    #[serde(default)]
    pub position_ms: u64,
    #[serde(default)]
    pub shared_controls: bool,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum MusicPartyControlAction {
    Play,
    Pause,
    Seek,
    Next,
    Prev,
    Jump,
    QueueAdd,
    QueueRemove,
    QueueReorder,
    SetRate,
    ToggleSharedControls,
    /// Reports that `entry_id` finished playing on a participant's device.
    /// Any room participant may send this without control permission; idempotent per entry.
    TrackEnded,
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicPartyControlRequest {
    pub action: MusicPartyControlAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<MusicQueueEntry>,
    /// Several songs for one `queue_add`, in place of `entry`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<MusicQueueEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_ids: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playback_rate_bps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_controls: Option<bool>,
}

// =============================================================================================
// Admin Health, Canary & Song Cache
// =============================================================================================

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicAdminHealthResponse {
    pub enabled: bool,
    pub demo_mode: bool,
    pub song_cache_enabled: bool,
    pub song_cache_max_mb: u64,
    pub song_cache_used_bytes: u64,
    pub song_cache_entries: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_canary_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_canary_ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_canary_error: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicAdminCanaryResponse {
    pub ok: bool,
    pub checked_at: String,
    #[serde(default)]
    pub latency_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicAdminCachePurgeResponse {
    pub ok: bool,
    pub removed_entries: u64,
    pub freed_bytes: u64,
}

// =============================================================================================
// Unit tests
// =============================================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// `MusicItem` is internally tagged, so its tag must not collide with a field of any variant:
    /// albums and playlists carry their own `kind`, and a duplicate key cannot be read back.
    #[test]
    fn every_music_item_variant_survives_a_json_round_trip() {
        let items = vec![
            MusicItem::Track(MusicTrack::default()),
            MusicItem::Album(MusicAlbumSummary {
                kind: MusicAlbumKind::Ep,
                ..Default::default()
            }),
            MusicItem::Artist(MusicArtistSummary::default()),
            MusicItem::Playlist(MusicPlaylistSummary {
                kind: MusicPlaylistKind::Smart,
                ..Default::default()
            }),
            MusicItem::Station(MusicStation::default()),
            MusicItem::Mood(MusicMood::default()),
            MusicItem::Video(MusicTrack::default()),
        ];
        let page = MusicShelfPage {
            shelves: vec![MusicShelf {
                items,
                ..Default::default()
            }],
            ..Default::default()
        };
        let json = serde_json::to_string(&page).unwrap();
        let back: MusicShelfPage = serde_json::from_str(&json).unwrap();
        assert_eq!(back, page);
    }

    #[test]
    fn track_ref_validation_accepts_canonical_and_yt_only() {
        assert!(is_valid_music_track_ref("yt:dQw4w9WgXcQ"));
        assert!(is_valid_music_track_ref("yt:abcDEF012_-"));
        assert!(is_valid_music_track_ref("trk_0123456789abcdef"));
        assert!(is_valid_music_track_ref("trk_demo_001"));

        assert!(!is_valid_music_track_ref(""));
        assert!(!is_valid_music_track_ref("yt:short"));
        assert!(!is_valid_music_track_ref("yt:too_long_video_id"));
        assert!(!is_valid_music_track_ref("yt:bad/char123"));
        assert!(!is_valid_music_track_ref("trk_"));
        assert!(!is_valid_music_track_ref("trk_ab"));
        assert!(!is_valid_music_track_ref("trk_has:colon"));
        assert!(!is_valid_music_track_ref("trk_../escape"));
        assert!(!is_valid_music_track_ref("other:dQw4w9WgXcQ"));
    }

    #[test]
    fn apple_music_sort_keys_strip_articles_fold_diacritics_and_bucket_hash_last() {
        assert_eq!(music_sort_key("The Midnight Signal"), "midnight signal");
        assert_eq!(music_label_bucket("The Midnight Signal"), "M");

        assert_eq!(music_sort_key("A Quiet Harbor"), "quiet harbor");
        assert_eq!(music_label_bucket("A Quiet Harbor"), "Q");

        assert_eq!(music_sort_key("An Analog Dream"), "analog dream");
        assert_eq!(music_label_bucket("An Analog Dream"), "A");

        // Both NFC and NFD diacritics fold identically.
        assert_eq!(music_sort_key("Élan Noir"), "elan noir");
        assert_eq!(music_sort_key("E\u{0301}lan Noir"), "elan noir");
        assert_eq!(music_label_bucket("Élan Noir"), "E");

        // Digits & symbols land in `#` and sort strictly after `Z`.
        assert_eq!(music_sort_key("404 Orchestra"), "404 orchestra");
        assert_eq!(music_label_bucket("404 Orchestra"), "#");
        assert_eq!(music_label_bucket("!!!"), "#");

        // Standalone article is not stripped to empty.
        assert_eq!(music_sort_key("The"), "the");
        assert_eq!(music_label_bucket("The"), "T");

        let mut names = vec![
            "404 Orchestra",
            "The Midnight Signal",
            "A Quiet Harbor",
            "Élan Noir",
            "Zeta Wave",
            "An Analog Dream",
            "!Pulse",
        ];
        names.sort_by(|a, b| cmp_music_sort_keys(&music_sort_key(a), &music_sort_key(b)));
        assert_eq!(
            names,
            vec![
                "An Analog Dream",
                "Élan Noir",
                "The Midnight Signal",
                "A Quiet Harbor",
                "Zeta Wave",
                "!Pulse",
                "404 Orchestra",
            ]
        );
    }

    #[test]
    fn album_track_order_sorts_by_disc_then_track_then_title() {
        let mk = |title: &str, disc: Option<u16>, track: Option<u16>| MusicTrack {
            track_ref: "trk_test0001".to_string(),
            title: title.to_string(),
            disc_no: disc,
            track_no: track,
            ..Default::default()
        };
        let mut tracks = [
            mk("Disc 2 Track 1", Some(2), Some(1)),
            mk("Disc 1 Track 2", Some(1), Some(2)),
            mk("Disc 1 Track 1", Some(1), Some(1)),
            mk("Disc 2 Track 2", Some(2), Some(2)),
        ];
        tracks.sort_by(cmp_album_track_order);
        let titles: Vec<&str> = tracks.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "Disc 1 Track 1",
                "Disc 1 Track 2",
                "Disc 2 Track 1",
                "Disc 2 Track 2",
            ]
        );
    }

    #[test]
    fn music_track_serializes_track_ref_as_ref() {
        let track = MusicTrack {
            track_ref: "yt:dQw4w9WgXcQ".to_string(),
            title: "Test Track".to_string(),
            ..Default::default()
        };
        let json = serde_json::to_value(&track).expect("serialize MusicTrack");
        assert_eq!(json["ref"], "yt:dQw4w9WgXcQ");
        assert!(json.get("track_ref").is_none());
        let roundtrip: MusicTrack = serde_json::from_value(json).expect("deserialize MusicTrack");
        assert_eq!(roundtrip, track);
    }

    #[test]
    fn chat_media_ids_are_colon_free_and_roundtrip_to_music_hrefs() {
        let trk = music_chat_media_id("track", "trk_demo_001").expect("track id");
        assert!(is_safe_media_id(&trk));
        assert_eq!(
            music_media_item_href(&trk).as_deref(),
            Some("/music/track/trk_demo_001")
        );

        let yt = music_chat_media_id("track", "yt:dQw4w9WgXcQ").expect("yt track id");
        assert!(is_safe_media_id(&yt));
        assert!(!yt.contains(':'));
        assert_eq!(
            music_media_item_href(&yt).as_deref(),
            Some("/music/track/yt:dQw4w9WgXcQ")
        );

        let alb = music_chat_media_id("album", "alb_demo_01").expect("album id");
        assert_eq!(
            music_media_item_href(&alb).as_deref(),
            Some("/music/album/alb_demo_01")
        );

        let art = music_chat_media_id("artist", "art_demo_01").expect("artist id");
        assert_eq!(
            music_media_item_href(&art).as_deref(),
            Some("/music/artist/art_demo_01")
        );

        let pl = music_chat_media_id("playlist", "pl_demo_01").expect("playlist id");
        assert_eq!(
            music_media_item_href(&pl).as_deref(),
            Some("/music/playlist/pl_demo_01")
        );
    }

    #[test]
    fn music_ws_events_roundtrip_and_stay_eq() {
        let events = vec![
            crate::WsServerEvent::MusicStatusUpdated {
                music: MusicStatus {
                    enabled: true,
                    allowed: true,
                    song_cache: false,
                },
            },
            crate::WsServerEvent::MusicLibraryChanged { revision: 7 },
            crate::WsServerEvent::MusicPlaylistChanged {
                playlist_id: "pl_demo_01".to_string(),
                revision: 3,
            },
            crate::WsServerEvent::MusicPrefsSynced {
                revision: 2,
                prefs_json: serde_json::to_string(&MusicPrefs::default()).unwrap(),
            },
            crate::WsServerEvent::MusicQueueChanged {
                revision: 9,
                origin_device_id: "dev_1".to_string(),
            },
            crate::WsServerEvent::MusicPartyUpdated {
                code: "MCHUB2".to_string(),
                revision: 4,
                room_json: serde_json::to_string(&MusicPartyRoom::default()).unwrap(),
            },
            crate::WsServerEvent::MusicActivityChanged,
        ];
        for ev in events {
            let encoded = serde_json::to_string(&ev).expect("encode ws event");
            let decoded: crate::WsServerEvent =
                serde_json::from_str(&encoded).expect("decode ws event");
            assert_eq!(decoded, ev);
        }

        // TrackEnded roundtrips as snake_case "track_ended".
        let req = MusicPartyControlRequest {
            action: MusicPartyControlAction::TrackEnded,
            entry_id: Some("e1".to_string()),
            ..Default::default()
        };
        let enc = serde_json::to_string(&req).expect("encode TrackEnded");
        assert!(enc.contains("\"track_ended\""), "got {enc}");
        let dec: MusicPartyControlRequest = serde_json::from_str(&enc).expect("decode TrackEnded");
        assert_eq!(dec, req);
    }
}
