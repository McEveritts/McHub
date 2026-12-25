//! Shared data transfer objects and validation constants between `mchub-server`
//! and the `mchub-web` Leptos WebAssembly client.

use serde::{Deserialize, Serialize};

fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}

pub mod library;
pub use library::*;
pub mod epg;
pub mod player;
pub mod push_devices;
pub mod s3_ops;
pub mod syncplay;
pub mod text;
pub use epg::*;
pub use player::*;
pub mod music;
pub mod requests;
pub mod tube;
pub use music::*;
pub use push_devices::*;
pub use requests::*;
pub use s3_ops::*;
pub use syncplay::*;
pub use tube::*;

pub const MAX_CHAT_BODY_CHARS: usize = 4_000;
pub const MAX_THREAD_TITLE_CHARS: usize = 120;
pub const MAX_MEDIA_TITLE_CHARS: usize = 180;
pub const MAX_MEDIA_DETAIL_CHARS: usize = 120;
pub const MAX_PLATFORM_DETAIL_CHARS: usize = 100;
pub const MAX_SYMPTOM_CHARS: usize = 80;
pub const MAX_ISSUE_SUMMARY_CHARS: usize = 160;
pub const MAX_ISSUE_DESCRIPTION_CHARS: usize = 4_000;
pub const MAX_ADMIN_NOTE_CHARS: usize = 2_000;
pub const MAX_COMMENT_BODY_CHARS: usize = 2_000;
pub const MAX_SEARCH_QUERY_CHARS: usize = 120;
pub const MAX_ANNOUNCEMENT_TITLE_CHARS: usize = 140;
pub const MAX_ANNOUNCEMENT_BODY_CHARS: usize = 600;
pub const MAX_SCREENSHOT_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_MUTE_REASON_CHARS: usize = 240;
pub const MAX_BAN_REASON_CHARS: usize = 240;
pub const MAX_REPORT_NOTE_CHARS: usize = 500;
pub const DEFAULT_CHAT_PAGE_LIMIT: i64 = 60;
pub const MAX_CHAT_PAGE_LIMIT: i64 = 150;
pub const DEFAULT_ISSUE_PAGE_LIMIT: i64 = 50;
pub const MAX_ISSUE_PAGE_LIMIT: i64 = 100;
pub const MAX_DEVICE_ID_CHARS: usize = 64;
pub const MAX_DEVICE_LABEL_CHARS: usize = 80;
pub const MAX_SYNC_PATH_CHARS: usize = 256;
pub const MAX_ACTIVITY_SUMMARY_CHARS: usize = 140;
pub const MAX_DRAFT_SCOPE_CHARS: usize = 96;
pub const MAX_DRAFT_JSON_CHARS: usize = 8_192;
pub const MAX_CHANNEL_NAME_CHARS: usize = 40;
pub const MAX_CHANNEL_DESC_CHARS: usize = 140;
pub const MAX_CHANNEL_SLUG_CHARS: usize = 48;
pub const MAX_ACTIVE_CHANNELS: usize = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CannedReplyPreset {
    pub id: &'static str,
    pub label: &'static str,
    pub note: &'static str,
    pub suggested_status: Option<IssueStatus>,
}

pub const ADMIN_CANNED_REPLIES: &[CannedReplyPreset] = &[
    CannedReplyPreset {
        id: "switched-source",
        label: "Switched stream source",
        note: "Switched the underlying release / stream source. Please reload playback and let us know if it behaves cleanly.",
        suggested_status: Some(IssueStatus::Resolved),
    },
    CannedReplyPreset {
        id: "better-subtitles",
        label: "Grabbing better subtitles",
        note: "Downloading a newly synced subtitle track now — check back in a few minutes.",
        suggested_status: Some(IssueStatus::Investigating),
    },
    CannedReplyPreset {
        id: "restarted-tuner",
        label: "Restarted tuner",
        note: "Restarted the Live TV tuner / stream pipeline. Reload the channel to verify.",
        suggested_status: Some(IssueStatus::Resolved),
    },
    CannedReplyPreset {
        id: "waiting-release",
        label: "Waiting on release",
        note: "Tracking an upstream fix / cleaner release for this title — we'll update this ticket once imported.",
        suggested_status: Some(IssueStatus::Investigating),
    },
    CannedReplyPreset {
        id: "refreshed-metadata",
        label: "Refreshed metadata",
        note: "Triggered a fresh Jellyfin metadata and artwork scan for this item.",
        suggested_status: Some(IssueStatus::Resolved),
    },
    CannedReplyPreset {
        id: "use-native-client",
        label: "Use native client",
        note: "This appears specific to browser transcoding or subtitle burn-in — try a native Jellyfin app or external player if available.",
        suggested_status: Some(IssueStatus::Investigating),
    },
];

/// Fixed reaction palette for Discuss messages: `(key, emoji, accessible_label)`.
pub const REACTION_CHOICES: [(&str, &str, &str); 6] = [
    ("thumbs_up", "👍", "Like"),
    ("heart", "❤️", "Love"),
    ("laugh", "😂", "Haha"),
    ("wow", "😮", "Whoa"),
    ("fire", "🔥", "Fire"),
    ("popcorn", "🍿", "Popcorn"),
];

pub fn reaction_meta(key: &str) -> Option<(&'static str, &'static str)> {
    REACTION_CHOICES
        .iter()
        .find(|(k, _, _)| *k == key)
        .map(|(_, emoji, label)| (*emoji, *label))
}

pub fn is_valid_reaction(key: &str) -> bool {
    reaction_meta(key).is_some()
}

pub const DEFAULT_CHANNELS: [(&str, &str, &str, &str, i32); 3] = [
    (
        "tv",
        "TV Shows",
        "Episode reactions, season threads, and series recommendations.",
        "tv",
        1,
    ),
    (
        "movies",
        "Movies",
        "Film talk, watchlists, and spoiler-friendly discussions.",
        "film",
        2,
    ),
    (
        "live-tv",
        "Live TV",
        "Sports, live broadcasts, premieres, and channel chatter.",
        "radio",
        3,
    ),
];

/// Chat channel for songs. It is only added where Music is switched on.
pub const MUSIC_CHANNEL: (&str, &str, &str, &str, i32) = (
    "music",
    "Music",
    "New finds, playlists, and what everyone is listening to.",
    "music",
    4,
);

pub const SYMPTOM_PRESETS: [&str; 10] = [
    "Won't play",
    "Buffering or stuttering",
    "Audio out of sync",
    "Missing subtitles",
    "Wrong audio or language",
    "Poor video quality",
    "Missing episode or movie",
    "Live TV frozen or offline",
    "App crash",
    "Other",
];

/// Validate an upstream Jellyfin identifier before interpolating into a URL path.
pub fn is_safe_media_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Allowlisted channel icon keys `(key, accessible_label)` backed by Lucide
/// stroke icons already present in `mchub-web/src/icons.rs`.
pub const CHANNEL_ICON_CHOICES: [(&str, &str); 17] = [
    ("tv", "TV"),
    ("film", "Film"),
    ("radio", "Live broadcast"),
    ("hash", "Topic"),
    ("message-square", "Chat"),
    ("play", "Watch"),
    ("tv-minimal-play", "Streaming"),
    ("sparkles", "Highlights"),
    ("star", "Favorites"),
    ("flame", "Trending"),
    ("megaphone", "Announcements"),
    ("calendar", "Schedule"),
    ("users", "Household"),
    ("globe", "World"),
    ("book-open", "Guide"),
    ("compass", "Discover"),
    ("music", "Music"),
];

pub fn is_valid_channel_icon(icon: &str) -> bool {
    CHANNEL_ICON_CHOICES.iter().any(|(k, _)| *k == icon)
}

/// Validate channel slug syntax: lowercase ASCII letters/digits separated by single hyphens.
pub fn is_valid_channel_slug(slug: &str) -> bool {
    let bytes = slug.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_CHANNEL_SLUG_CHARS {
        return false;
    }
    if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        return false;
    }
    let last = bytes[bytes.len() - 1];
    if !last.is_ascii_lowercase() && !last.is_ascii_digit() {
        return false;
    }
    let mut prev_hyphen = false;
    for &b in bytes {
        if b == b'-' {
            if prev_hyphen {
                return false;
            }
            prev_hyphen = true;
        } else if b.is_ascii_lowercase() || b.is_ascii_digit() {
            prev_hyphen = false;
        } else {
            return false;
        }
    }
    true
}

/// Derive a URL-safe base channel slug from a human-readable channel name.
pub fn slugify_channel_name(name: &str) -> String {
    let mut out = String::new();
    let mut prev_hyphen = true;
    for ch in name.trim().chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
            out.push(lower);
            prev_hyphen = false;
        } else if !prev_hyphen {
            out.push('-');
            prev_hyphen = true;
        }
        if out.len() >= 40 {
            break;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "channel".to_string()
    } else {
        out
    }
}

pub fn is_safe_device_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_DEVICE_ID_CHARS
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn is_valid_draft_scope(scope: &str) -> bool {
    !scope.is_empty()
        && scope.len() <= MAX_DRAFT_SCOPE_CHARS
        && scope
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'-' | b'_'))
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApiErrorResponse {
    pub error: String,
    pub code: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PublicConfig {
    pub app_name: String,
    pub public_url: String,
    pub demo_mode: bool,
    pub jellyfin_configured: bool,
    pub jellyfin_public_url: Option<String>,
    pub seerr_configured: bool,
    #[serde(default)]
    pub tube_enabled: bool,
    #[serde(default)]
    pub music_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_channel: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserSummary {
    pub id: String,
    pub username: String,
    pub display_name: String,
    pub is_admin: bool,
    pub has_avatar: bool,
    pub avatar_url: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SeerrAuthType {
    #[default]
    Jellyfin,
    Local,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SeerrStatus {
    pub configured: bool,
    pub connected: bool,
    pub username: Option<String>,
    pub email: Option<String>,
    pub demo_mode: bool,
    /// Legacy compatibility field retained for one release (defaults to `"/requests"`).
    #[serde(default)]
    pub proxy_url: String,
    /// Optional external browser-facing Seerr URL (`JELLYSEERR_PUBLIC_URL`) for admin escape-hatch links.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_url: Option<String>,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionResponse {
    pub user: UserSummary,
    pub seerr: SeerrStatus,
    #[serde(default)]
    pub tube: TubeStatus,
    #[serde(default)]
    pub music: MusicStatus,
    pub demo_mode: bool,
    pub jellyfin_public_url: Option<String>,
    pub expires_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthSessionInfo {
    /// Opaque public session identifier derived from the server-side token hash (never the token).
    pub id: String,
    pub created_at: String,
    pub last_seen_at: String,
    pub expires_at: String,
    pub device_label: String,
    pub ip_prefix: Option<String>,
    pub is_current: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthSessionsResponse {
    pub sessions: Vec<AuthSessionInfo>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RevokeSessionResponse {
    pub ok: bool,
    pub revoked_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RevokeOtherSessionsResponse {
    pub ok: bool,
    pub revoked_count: usize,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for LoginRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginRequest")
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .finish()
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SeerrConnectRequest {
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub auth_type: SeerrAuthType,
}

impl std::fmt::Debug for SeerrConnectRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SeerrConnectRequest")
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .field("auth_type", &self.auth_type)
            .finish()
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Movie,
    #[default]
    Series,
    Episode,
    LiveTv,
    General,
    #[serde(rename = "youtube")]
    YouTube,
    #[serde(rename = "music")]
    Music,
    #[serde(other)]
    Unknown,
}

impl MediaKind {
    pub const ISSUE_CHOICES: [MediaKind; 6] = [
        MediaKind::Series,
        MediaKind::Movie,
        MediaKind::LiveTv,
        MediaKind::YouTube,
        MediaKind::Music,
        MediaKind::General,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            MediaKind::Movie => "movie",
            MediaKind::Series => "series",
            MediaKind::Episode => "episode",
            MediaKind::LiveTv => "live_tv",
            MediaKind::General => "general",
            MediaKind::YouTube => "youtube",
            MediaKind::Music => "music",
            MediaKind::Unknown => "general",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "movie" | "movies" => Some(MediaKind::Movie),
            "series" | "tv" | "show" | "tv_show" => Some(MediaKind::Series),
            "episode" => Some(MediaKind::Episode),
            "live_tv" | "live-tv" | "tvchannel" | "live" | "channel" => Some(MediaKind::LiveTv),
            "youtube" | "tube" | "yt" => Some(MediaKind::YouTube),
            "music" | "song" | "album" | "audio" => Some(MediaKind::Music),
            "general" | "other" => Some(MediaKind::General),
            _ => None,
        }
    }

    /// True when a search-filter `kind` value means "every kind": blank,
    /// `all`, or `any`. The Home "All" chip is stored as the empty string;
    /// older clients and synced workspace rows may still carry `all`.
    pub fn is_all_filter(raw: &str) -> bool {
        matches!(raw.trim().to_ascii_lowercase().as_str(), "" | "all" | "any")
    }

    pub fn label(self) -> &'static str {
        match self {
            MediaKind::Movie => "Movie",
            MediaKind::Series => "TV show",
            MediaKind::Episode => "Episode",
            MediaKind::LiveTv => "Live TV",
            MediaKind::YouTube => "YouTube",
            MediaKind::Music => "Music",
            MediaKind::General | MediaKind::Unknown => "General",
        }
    }

    pub fn default_channel(self) -> &'static str {
        match self {
            MediaKind::Movie => "movies",
            MediaKind::Series
            | MediaKind::Episode
            | MediaKind::General
            | MediaKind::YouTube
            | MediaKind::Music
            | MediaKind::Unknown => "tv",
            MediaKind::LiveTv => "live-tv",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct MediaItem {
    pub id: String,
    pub title: String,
    pub subtitle: Option<String>,
    pub kind: MediaKind,
    pub year: Option<u32>,
    pub series_name: Option<String>,
    pub season_number: Option<u32>,
    pub episode_number: Option<u32>,
    pub channel_number: Option<String>,
    pub current_program: Option<String>,
    #[serde(default)]
    pub current_program_start: Option<String>,
    #[serde(default)]
    pub current_program_end: Option<String>,
    #[serde(default)]
    pub current_program_progress: Option<f32>,
    #[serde(default)]
    pub next_program: Option<String>,
    #[serde(default)]
    pub next_program_start: Option<String>,
    pub runtime_minutes: Option<u32>,
    pub played_percentage: Option<f32>,
    pub community_rating: Option<f32>,
    pub overview: Option<String>,
    pub image_url: Option<String>,
    pub jellyfin_url: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LibrarySummary {
    pub movies_count: u64,
    pub series_count: u64,
    pub episodes_count: u64,
    pub live_channels_count: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct HubCounts {
    pub open_issues: u64,
    pub investigating_issues: u64,
    pub resolved_issues: u64,
    pub total_messages: u64,
    pub online_users: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpcomingDrop {
    pub id: String,
    pub title: String,
    pub kind: MediaKind,
    pub detail: Option<String>,
    pub release_date: String,
    pub source: String,
    pub monitored: bool,
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmdb_id: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct MediaHomeResponse {
    pub jellyfin_online: bool,
    pub jellyfin_server_name: Option<String>,
    pub jellyfin_version: Option<String>,
    pub jellyfin_error: Option<String>,
    pub counts: HubCounts,
    pub library: LibrarySummary,
    pub continue_watching: Vec<MediaItem>,
    /// Next unstarted episode of each series the viewer is following (Jellyfin Next Up), most
    /// recently watched series first. Episodes already in `continue_watching` are excluded.
    #[serde(default)]
    pub up_next: Vec<MediaItem>,
    pub recent_movies: Vec<MediaItem>,
    pub recent_shows: Vec<MediaItem>,
    pub live_channels: Vec<MediaItem>,
    #[serde(default)]
    pub upcoming_drops: Vec<UpcomingDrop>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuickConnectStatus {
    pub enabled: bool,
    pub demo_mode: bool,
    pub message: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuickConnectAuthorizeRequest {
    pub code: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuickConnectAuthorizeResponse {
    pub authorized: bool,
    pub message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct MediaSearchResponse {
    pub query: String,
    pub items: Vec<MediaItem>,
    pub jellyfin_error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MediaRef {
    pub item_id: Option<String>,
    pub title: String,
    pub kind: MediaKind,
    pub subtitle: Option<String>,
    pub year: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmdb_id: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChannelSummary {
    pub slug: String,
    pub name: String,
    pub description: String,
    pub icon: String,
    pub sort_order: i32,
    pub message_count: i64,
    pub thread_count: i64,
    pub last_message_at: Option<String>,
    #[serde(default)]
    pub unread_count: i64,
    #[serde(default)]
    pub last_read_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
}

impl ChannelSummary {
    pub fn is_archived(&self) -> bool {
        self.archived_at.is_some()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AdminChannelsResponse {
    pub channels: Vec<ChannelSummary>,
    pub active_count: usize,
    pub max_active: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CreateChannelRequest {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub icon: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateChannelRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub archived: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReorderChannelsRequest {
    pub slugs: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReactionSummary {
    pub reaction: String,
    pub count: i64,
    pub viewer_reacted: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToggleReactionRequest {
    pub reaction: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MessageReactionsResponse {
    pub message_id: String,
    pub channel_slug: String,
    pub parent_id: Option<String>,
    pub reactions: Vec<ReactionSummary>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct MarkChannelReadRequest {
    #[serde(default)]
    pub last_read_message_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MarkChannelReadResponse {
    pub channel_slug: String,
    pub last_read_message_id: Option<String>,
    pub last_read_at: String,
    pub unread_count: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatMessage {
    pub id: String,
    pub channel_slug: String,
    pub parent_id: Option<String>,
    pub thread_title: Option<String>,
    pub author: UserSummary,
    pub body: String,
    pub media_ref: Option<MediaRef>,
    pub pinned: bool,
    pub reply_count: i64,
    pub last_reply_at: Option<String>,
    pub created_at: String,
    pub edited_at: Option<String>,
    #[serde(default)]
    pub reactions: Vec<ReactionSummary>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChannelsResponse {
    pub channels: Vec<ChannelSummary>,
    pub online: Vec<UserSummary>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChannelMessagesResponse {
    pub channel: ChannelSummary,
    pub messages: Vec<ChatMessage>,
    pub pinned: Vec<ChatMessage>,
    pub has_more: bool,
    #[serde(default)]
    pub next_before: Option<String>,
    #[serde(default)]
    pub last_read_message_id: Option<String>,
    #[serde(default)]
    pub last_read_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ThreadResponse {
    pub root: ChatMessage,
    pub replies: Vec<ChatMessage>,
    #[serde(default)]
    pub has_more: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SendMessageRequest {
    pub body: String,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub thread_title: Option<String>,
    #[serde(default)]
    pub media_ref: Option<MediaRef>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EditMessageRequest {
    pub body: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PinMessageRequest {
    pub pinned: bool,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum DeviceFormFactor {
    Desktop,
    Tablet,
    Foldable,
    Phone,
    Tv,
    #[default]
    Unknown,
}

impl DeviceFormFactor {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Tablet => "tablet",
            Self::Foldable => "foldable",
            Self::Phone => "phone",
            Self::Tv => "tv",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "desktop" => Self::Desktop,
            "tablet" => Self::Tablet,
            "foldable" => Self::Foldable,
            "phone" => Self::Phone,
            "tv" => Self::Tv,
            _ => Self::Unknown,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Desktop => "Computer",
            Self::Tablet => "Tablet",
            Self::Foldable => "Foldable",
            Self::Phone => "Phone",
            Self::Tv => "TV",
            Self::Unknown => "Device",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConnectedDevice {
    pub device_id: String,
    pub device_label: String,
    #[serde(default)]
    pub form_factor: DeviceFormFactor,
    #[serde(default)]
    pub active_path: String,
    #[serde(default)]
    pub active_summary: String,
    #[serde(default)]
    pub online: bool,
    pub last_seen_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncedDraft {
    pub scope: String,
    pub payload_json: String,
    pub updated_by_device_id: String,
    pub updated_by_device_label: String,
    pub revision: i64,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserWorkspaceState {
    pub revision: i64,
    pub last_path: String,
    pub last_activity_summary: String,
    pub last_device_id: String,
    pub last_device_label: String,
    pub theme: String,
    pub text_size: String,
    pub home_search_query: String,
    pub home_search_kind: String,
    pub discuss_channel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discuss_thread_id: Option<String>,
    pub issues_status_filter: String,
    pub issues_media_filter: String,
    pub issues_platform_filter: String,
    pub issues_sort: String,
    pub issues_mine_only: bool,
    pub issues_search_query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issues_detail_id: Option<String>,
    pub follow_live_devices: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub player_prefs: Option<SyncedPlayerPrefs>,
    pub updated_at: String,
}

impl Default for UserWorkspaceState {
    fn default() -> Self {
        Self {
            revision: 0,
            last_path: "/".to_string(),
            last_activity_summary: "Home".to_string(),
            last_device_id: String::new(),
            last_device_label: String::new(),
            theme: "dark".to_string(),
            text_size: "normal".to_string(),
            home_search_query: String::new(),
            home_search_kind: String::new(),
            discuss_channel: "tv".to_string(),
            discuss_thread_id: None,
            issues_status_filter: String::new(),
            issues_media_filter: String::new(),
            issues_platform_filter: String::new(),
            issues_sort: "newest".to_string(),
            issues_mine_only: false,
            issues_search_query: String::new(),
            issues_detail_id: None,
            follow_live_devices: false,
            player_prefs: None,
            updated_at: String::new(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateWorkspaceStateRequest {
    pub device_id: String,
    pub device_label: String,
    #[serde(default)]
    pub form_factor: DeviceFormFactor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_size: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_search_query: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_search_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discuss_channel: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub discuss_thread_id: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issues_status_filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issues_media_filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issues_platform_filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issues_sort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issues_mine_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issues_search_query: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub issues_detail_id: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_live_devices: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub player_prefs: Option<SyncedPlayerPrefs>,
    /// Client-assigned sequence number for this patch. The server echoes it back as
    /// `WorkspaceStateSynced.origin_client_seq` so the sender can acknowledge exactly the
    /// patch it sent, even when the server normalizes values (trimming, collapsing).
    /// Not persisted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_seq: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpsertDraftRequest {
    pub scope: String,
    pub payload_json: String,
    pub device_id: String,
    pub device_label: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeleteDraftQuery {
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub device_label: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncSnapshotResponse {
    pub state: UserWorkspaceState,
    pub drafts: Vec<SyncedDraft>,
    pub devices: Vec<ConnectedDevice>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum WsClientEvent {
    Subscribe {
        channel: String,
    },
    Typing {
        channel: String,
        #[serde(default)]
        parent_id: Option<String>,
    },
    Ping,
    DeviceHello {
        device_id: String,
        device_label: String,
        #[serde(default)]
        form_factor: DeviceFormFactor,
        #[serde(default)]
        active_path: String,
        #[serde(default)]
        active_summary: String,
    },
    SyncWorkspace {
        patch: UpdateWorkspaceStateRequest,
    },
    SyncDraft {
        scope: String,
        payload_json: String,
        device_id: String,
        device_label: String,
    },
    ClearDraft {
        scope: String,
        device_id: String,
        device_label: String,
    },
    TubeProgress {
        video_id: String,
        position_secs: i64,
        duration_secs: i64,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        channel_id: Option<String>,
        #[serde(default)]
        channel_name: Option<String>,
        #[serde(default)]
        device_id: String,
    },
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum AnnouncementTone {
    #[default]
    Info,
    Warn,
    Bad,
    Ok,
}

impl AnnouncementTone {
    pub const ALL: [AnnouncementTone; 4] = [
        AnnouncementTone::Info,
        AnnouncementTone::Warn,
        AnnouncementTone::Bad,
        AnnouncementTone::Ok,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            AnnouncementTone::Info => "info",
            AnnouncementTone::Warn => "warn",
            AnnouncementTone::Bad => "bad",
            AnnouncementTone::Ok => "ok",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "info" | "accent" => Some(AnnouncementTone::Info),
            "warn" | "maintenance" => Some(AnnouncementTone::Warn),
            "bad" | "outage" => Some(AnnouncementTone::Bad),
            "ok" | "resolved" => Some(AnnouncementTone::Ok),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            AnnouncementTone::Info => "Info",
            AnnouncementTone::Warn => "Maintenance",
            AnnouncementTone::Bad => "Outage",
            AnnouncementTone::Ok => "All clear",
        }
    }

    pub fn css_tone(self) -> &'static str {
        match self {
            AnnouncementTone::Info => "accent",
            AnnouncementTone::Warn => "warn",
            AnnouncementTone::Bad => "bad",
            AnnouncementTone::Ok => "ok",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Announcement {
    pub id: String,
    pub title: String,
    pub body: String,
    pub tone: AnnouncementTone,
    pub author: UserSummary,
    pub active: bool,
    pub expires_at: Option<String>,
    pub created_at: String,
    #[serde(default)]
    pub dismissed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateAnnouncementRequest {
    pub title: String,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub tone: AnnouncementTone,
    #[serde(default)]
    pub expires_in_hours: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AnnouncementsResponse {
    pub announcements: Vec<Announcement>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum NotificationKind {
    IssueStatus,
    IssueComment,
    ThreadReply,
    Mention,
    SeerrAvailable,
    Moderation,
}

impl NotificationKind {
    pub const ALL: [NotificationKind; 5] = [
        NotificationKind::Mention,
        NotificationKind::ThreadReply,
        NotificationKind::IssueStatus,
        NotificationKind::IssueComment,
        NotificationKind::SeerrAvailable,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            NotificationKind::IssueStatus => "issue_status",
            NotificationKind::IssueComment => "issue_comment",
            NotificationKind::ThreadReply => "thread_reply",
            NotificationKind::Mention => "mention",
            NotificationKind::SeerrAvailable => "seerr_available",
            NotificationKind::Moderation => "moderation",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "issue_status" => Some(NotificationKind::IssueStatus),
            "issue_comment" => Some(NotificationKind::IssueComment),
            "thread_reply" => Some(NotificationKind::ThreadReply),
            "mention" => Some(NotificationKind::Mention),
            "seerr_available" => Some(NotificationKind::SeerrAvailable),
            "moderation" => Some(NotificationKind::Moderation),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            NotificationKind::IssueStatus => "Issue update",
            NotificationKind::IssueComment => "Issue reply",
            NotificationKind::ThreadReply => "Thread reply",
            NotificationKind::Mention => "Mention",
            NotificationKind::SeerrAvailable => "Request update",
            NotificationKind::Moderation => "Moderation",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct NotificationItem {
    pub id: String,
    pub kind: NotificationKind,
    pub title: String,
    pub body: String,
    pub link_path: String,
    pub actor: Option<UserSummary>,
    pub read: bool,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct NotificationsResponse {
    pub notifications: Vec<NotificationItem>,
    pub unread_count: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct NotificationReadResponse {
    pub ok: bool,
    pub unread_count: i64,
}

fn default_notif_pref_enabled() -> bool {
    true
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct NotificationPrefs {
    #[serde(default = "default_notif_pref_enabled")]
    pub mention: bool,
    #[serde(default = "default_notif_pref_enabled")]
    pub thread_reply: bool,
    #[serde(default = "default_notif_pref_enabled")]
    pub issue_status: bool,
    #[serde(default = "default_notif_pref_enabled")]
    pub issue_comment: bool,
    #[serde(default = "default_notif_pref_enabled")]
    pub seerr_available: bool,
}

impl Default for NotificationPrefs {
    fn default() -> Self {
        Self {
            mention: true,
            thread_reply: true,
            issue_status: true,
            issue_comment: true,
            seerr_available: true,
        }
    }
}

impl NotificationPrefs {
    pub fn is_enabled(&self, kind: NotificationKind) -> bool {
        match kind {
            NotificationKind::Mention => self.mention,
            NotificationKind::ThreadReply => self.thread_reply,
            NotificationKind::IssueStatus => self.issue_status,
            NotificationKind::IssueComment => self.issue_comment,
            NotificationKind::SeerrAvailable => self.seerr_available,
            // Moderation outcomes (e.g. "a moderator reviewed your report") are always delivered,
            // like announcements, so they have no user-facing toggle.
            NotificationKind::Moderation => true,
        }
    }

    pub fn set_kind(&mut self, kind: NotificationKind, enabled: bool) {
        match kind {
            NotificationKind::Mention => self.mention = enabled,
            NotificationKind::ThreadReply => self.thread_reply = enabled,
            NotificationKind::IssueStatus => self.issue_status = enabled,
            NotificationKind::IssueComment => self.issue_comment = enabled,
            NotificationKind::SeerrAvailable => self.seerr_available = enabled,
            NotificationKind::Moderation => {}
        }
    }

    pub fn entries(&self) -> [(NotificationKind, bool); 5] {
        [
            (NotificationKind::Mention, self.mention),
            (NotificationKind::ThreadReply, self.thread_reply),
            (NotificationKind::IssueStatus, self.issue_status),
            (NotificationKind::IssueComment, self.issue_comment),
            (NotificationKind::SeerrAvailable, self.seerr_available),
        ]
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct NotificationPrefsResponse {
    pub prefs: NotificationPrefs,
    #[serde(default)]
    pub updated_at: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateNotificationPrefsRequest {
    #[serde(default)]
    pub mention: Option<bool>,
    #[serde(default)]
    pub thread_reply: Option<bool>,
    #[serde(default)]
    pub issue_status: Option<bool>,
    #[serde(default)]
    pub issue_comment: Option<bool>,
    #[serde(default)]
    pub seerr_available: Option<bool>,
}

impl UpdateNotificationPrefsRequest {
    pub fn from_prefs(prefs: NotificationPrefs) -> Self {
        Self {
            mention: Some(prefs.mention),
            thread_reply: Some(prefs.thread_reply),
            issue_status: Some(prefs.issue_status),
            issue_comment: Some(prefs.issue_comment),
            seerr_available: Some(prefs.seerr_available),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccountExportProfile {
    pub id: String,
    pub username: String,
    pub display_name: String,
    pub is_admin: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccountExportChatMessage {
    pub id: String,
    pub channel_slug: String,
    pub parent_id: Option<String>,
    pub thread_title: Option<String>,
    pub body: String,
    pub media_ref: Option<MediaRef>,
    pub pinned: bool,
    pub created_at: String,
    pub edited_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccountExportReaction {
    pub message_id: String,
    pub reaction: String,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccountExportIssue {
    pub id: String,
    pub platform: Platform,
    pub platform_details: Option<String>,
    pub media_kind: MediaKind,
    pub media_item_id: Option<String>,
    pub media_title: String,
    pub media_detail: Option<String>,
    pub symptom: Option<String>,
    pub summary: String,
    pub description: String,
    pub severity: IssueSeverity,
    pub status: IssueStatus,
    pub admin_note: Option<String>,
    pub resolved_by: Option<String>,
    pub merged_into_id: Option<String>,
    pub has_screenshot: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccountExportIssueComment {
    pub id: String,
    pub issue_id: String,
    pub body: String,
    pub is_status_note: bool,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccountExportIssueVote {
    pub issue_id: String,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccountExport {
    pub schema_version: u32,
    pub exported_at: String,
    pub profile: AccountExportProfile,
    pub sessions: Vec<AuthSessionInfo>,
    pub devices: Vec<ConnectedDevice>,
    pub workspace_state: UserWorkspaceState,
    pub drafts: Vec<SyncedDraft>,
    pub chat_messages: Vec<AccountExportChatMessage>,
    pub chat_reactions: Vec<AccountExportReaction>,
    pub reported_issues: Vec<AccountExportIssue>,
    pub issue_comments: Vec<AccountExportIssueComment>,
    pub issue_votes: Vec<AccountExportIssueVote>,
    pub notifications: Vec<NotificationItem>,
    pub notification_prefs: NotificationPrefs,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeleteAccountDataRequest {
    pub confirm_username: String,
    pub password: String,
}

impl std::fmt::Debug for DeleteAccountDataRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeleteAccountDataRequest")
            .field("confirm_username", &self.confirm_username)
            .field("password", &"[REDACTED]")
            .finish()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeleteAccountDataResponse {
    pub ok: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PurgedMessageRef {
    pub id: String,
    pub channel_slug: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum WsServerEvent {
    Ready {
        user: UserSummary,
        online: Vec<UserSummary>,
    },
    Presence {
        online: Vec<UserSummary>,
    },
    MessageCreated {
        message: ChatMessage,
    },
    MessageUpdated {
        message: ChatMessage,
    },
    MessageDeleted {
        id: String,
        channel_slug: String,
        parent_id: Option<String>,
    },
    MessagesPurged {
        user_id: String,
        messages: Vec<PurgedMessageRef>,
    },
    UserContentAnonymized {
        user_id: String,
        former_member: UserSummary,
        removed_body: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        resolved_issue_ids: Vec<String>,
    },
    MessageReactionUpdated {
        message_id: String,
        channel_slug: String,
        parent_id: Option<String>,
        reaction: String,
        count: i64,
        actor_id: String,
        added: bool,
    },
    ChannelReadUpdated {
        channel_slug: String,
        last_read_message_id: Option<String>,
        unread_count: i64,
    },
    ChannelsUpdated {
        channels: Vec<ChannelSummary>,
    },
    AnnouncementCreated {
        announcement: Announcement,
    },
    AnnouncementRemoved {
        id: String,
    },
    NotificationCreated {
        notification: NotificationItem,
    },
    NotificationsRead {
        id: Option<String>,
        unread_count: i64,
    },
    Typing {
        channel: String,
        parent_id: Option<String>,
        user: UserSummary,
    },
    Pong,
    Error {
        message: String,
    },
    IssueCreated {
        issue: IssueSummary,
        counts: IssueCounts,
    },
    IssueUpdated {
        issue: IssueSummary,
        counts: IssueCounts,
    },
    IssueDeleted {
        id: String,
        counts: IssueCounts,
    },
    IssueVoted {
        issue_id: String,
        vote_count: i64,
        actor_id: String,
        actor_voted: bool,
        counts: IssueCounts,
    },
    IssueCommentCreated {
        issue_id: String,
        comment: IssueComment,
        comment_count: i64,
    },
    IssueMerged {
        source: IssueSummary,
        target: IssueSummary,
        counts: IssueCounts,
    },
    AnnouncementDismissed {
        id: String,
    },
    SeerrStatusUpdated {
        seerr: SeerrStatus,
    },
    RequestsUpdated {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        media_type: Option<RequestMediaKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tmdb_id: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<u64>,
    },
    SyncSnapshot {
        snapshot: SyncSnapshotResponse,
    },
    WorkspaceStateSynced {
        state: UserWorkspaceState,
        origin_device_id: String,
        origin_device_label: String,
        /// Echo of the originating patch's `client_seq`, when the sender supplied one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin_client_seq: Option<u64>,
    },
    DraftSynced {
        draft: SyncedDraft,
    },
    DraftCleared {
        scope: String,
        origin_device_id: String,
        origin_device_label: String,
        revision: i64,
    },
    DevicesUpdated {
        devices: Vec<ConnectedDevice>,
    },
    ModerationReportsUpdated {
        open_count: i64,
    },
    NotificationPrefsUpdated {
        prefs: NotificationPrefs,
    },
    TubeStatusUpdated {
        tube: TubeStatus,
    },
    TubeProgressUpdated {
        video_id: String,
        position_secs: i64,
        duration_secs: i64,
        completed: bool,
        origin_device_id: String,
    },
    TubePrefsSynced {
        revision: i64,
        prefs_json: String,
    },
    TubeImportProgress {
        kind: String,
        done: usize,
        total: usize,
    },
    TubePartyUpdated {
        code: String,
        revision: u64,
        room_json: String,
    },
    TubeSubscriptionsChanged,
    /// The user's pending import review was replaced, imported, discarded, or gained lookups.
    TubeImportReviewChanged,
    MusicStatusUpdated {
        music: MusicStatus,
    },
    MusicLibraryChanged {
        revision: i64,
    },
    MusicPlaylistChanged {
        playlist_id: String,
        revision: i64,
    },
    MusicPrefsSynced {
        revision: i64,
        prefs_json: String,
    },
    MusicQueueChanged {
        revision: i64,
        origin_device_id: String,
    },
    MusicPartyUpdated {
        code: String,
        revision: u64,
        room_json: String,
    },
    MusicActivityChanged,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    AppleTv,
    Roku,
    FireTv,
    AndroidTv,
    Ios,
    Android,
    #[default]
    Web,
    SmartTv,
    Desktop,
    Kodi,
    Other,
}

impl Platform {
    pub const ALL: [Platform; 11] = [
        Platform::AppleTv,
        Platform::Roku,
        Platform::FireTv,
        Platform::AndroidTv,
        Platform::Ios,
        Platform::Android,
        Platform::Web,
        Platform::SmartTv,
        Platform::Desktop,
        Platform::Kodi,
        Platform::Other,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Platform::AppleTv => "apple_tv",
            Platform::Roku => "roku",
            Platform::FireTv => "fire_tv",
            Platform::AndroidTv => "android_tv",
            Platform::Ios => "ios",
            Platform::Android => "android",
            Platform::Web => "web",
            Platform::SmartTv => "smart_tv",
            Platform::Desktop => "desktop",
            Platform::Kodi => "kodi",
            Platform::Other => "other",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "apple_tv" => Some(Platform::AppleTv),
            "roku" => Some(Platform::Roku),
            "fire_tv" => Some(Platform::FireTv),
            "android_tv" => Some(Platform::AndroidTv),
            "ios" => Some(Platform::Ios),
            "android" => Some(Platform::Android),
            "web" => Some(Platform::Web),
            "smart_tv" => Some(Platform::SmartTv),
            "desktop" => Some(Platform::Desktop),
            "kodi" => Some(Platform::Kodi),
            "other" => Some(Platform::Other),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Platform::AppleTv => "Apple TV",
            Platform::Roku => "Roku",
            Platform::FireTv => "Fire TV",
            Platform::AndroidTv => "Android TV",
            Platform::Ios => "iPhone / iPad",
            Platform::Android => "Android",
            Platform::Web => "Web browser",
            Platform::SmartTv => "Smart TV",
            Platform::Desktop => "Desktop app",
            Platform::Kodi => "Kodi / Infuse",
            Platform::Other => "Other",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum IssueSeverity {
    Low,
    #[default]
    Normal,
    High,
    Outage,
}

impl IssueSeverity {
    pub const ALL: [IssueSeverity; 4] = [
        IssueSeverity::Low,
        IssueSeverity::Normal,
        IssueSeverity::High,
        IssueSeverity::Outage,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            IssueSeverity::Low => "low",
            IssueSeverity::Normal => "normal",
            IssueSeverity::High => "high",
            IssueSeverity::Outage => "outage",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "low" => Some(IssueSeverity::Low),
            "normal" => Some(IssueSeverity::Normal),
            "high" => Some(IssueSeverity::High),
            "outage" => Some(IssueSeverity::Outage),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            IssueSeverity::Low => "Minor",
            IssueSeverity::Normal => "Normal",
            IssueSeverity::High => "Unwatchable",
            IssueSeverity::Outage => "Down for all",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum IssueStatus {
    #[default]
    Open,
    Investigating,
    Resolved,
    WontFix,
}

impl IssueStatus {
    pub const ALL: [IssueStatus; 4] = [
        IssueStatus::Open,
        IssueStatus::Investigating,
        IssueStatus::Resolved,
        IssueStatus::WontFix,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            IssueStatus::Open => "open",
            IssueStatus::Investigating => "investigating",
            IssueStatus::Resolved => "resolved",
            IssueStatus::WontFix => "wont_fix",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "open" => Some(IssueStatus::Open),
            "investigating" => Some(IssueStatus::Investigating),
            "resolved" => Some(IssueStatus::Resolved),
            "wont_fix" => Some(IssueStatus::WontFix),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            IssueStatus::Open => "Open",
            IssueStatus::Investigating => "Investigating",
            IssueStatus::Resolved => "Resolved",
            IssueStatus::WontFix => "Won't fix",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct IssueSummary {
    pub id: String,
    pub reporter: UserSummary,
    pub platform: Platform,
    pub platform_details: Option<String>,
    pub media_kind: MediaKind,
    pub media_item_id: Option<String>,
    pub media_title: String,
    pub media_detail: Option<String>,
    pub symptom: Option<String>,
    pub summary: String,
    pub description: String,
    pub severity: IssueSeverity,
    pub status: IssueStatus,
    pub admin_note: Option<String>,
    pub resolved_by: Option<String>,
    pub vote_count: i64,
    pub viewer_voted: bool,
    pub comment_count: i64,
    #[serde(default)]
    pub has_screenshot: bool,
    #[serde(default)]
    pub has_playback_snapshot: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_into_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct IssueComment {
    pub id: String,
    pub issue_id: String,
    pub author: UserSummary,
    pub body: String,
    pub is_status_note: bool,
    pub created_at: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct IssueCounts {
    pub open: i64,
    pub investigating: i64,
    pub resolved: i64,
    pub wont_fix: i64,
    pub total: i64,
    pub total_votes: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct IssueListResponse {
    pub counts: IssueCounts,
    pub issues: Vec<IssueSummary>,
    pub total_matching: i64,
    pub has_more: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct IssueDetailResponse {
    pub issue: IssueSummary,
    pub comments: Vec<IssueComment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playback_snapshot: Option<PlaybackSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jellyfin_admin_url: Option<String>,
    #[serde(default)]
    pub can_refresh_metadata: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_into_summary: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateIssueRequest {
    pub platform: Platform,
    #[serde(default)]
    pub platform_details: Option<String>,
    pub media_kind: MediaKind,
    #[serde(default)]
    pub media_item_id: Option<String>,
    pub media_title: String,
    #[serde(default)]
    pub media_detail: Option<String>,
    #[serde(default)]
    pub symptom: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    pub description: String,
    #[serde(default)]
    pub severity: IssueSeverity,
    #[serde(default)]
    pub snapshot_token: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PlayMethodKind {
    DirectPlay,
    DirectStream,
    Transcode,
    #[default]
    Unknown,
}

impl PlayMethodKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::DirectPlay => "Direct Play",
            Self::DirectStream => "Direct Stream",
            Self::Transcode => "Transcode",
            Self::Unknown => "Unknown",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlaybackSnapshot {
    pub session_id: String,
    #[serde(default)]
    pub captured_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    pub suggested_platform: Platform,
    pub media_kind: MediaKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_item_id: Option<String>,
    pub media_title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_detail: Option<String>,
    #[serde(default)]
    pub play_method: PlayMethodKind,
    #[serde(default)]
    pub transcode_reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_codec: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_codec: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate_kbps: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle_codec: Option<String>,
    #[serde(default)]
    pub subtitle_burn_in: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position_label: Option<String>,
    #[serde(default)]
    pub is_paused: bool,
    #[serde(default)]
    pub is_live: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlaybackSuggestion {
    pub snapshot_token: String,
    pub media_kind: MediaKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_item_id: Option<String>,
    pub media_title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_detail: Option<String>,
    pub device_label: String,
    pub platform: Platform,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position_label: Option<String>,
    pub is_active_now: bool,
    pub captured_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlaybackContextResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<PlaybackSuggestion>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DuplicateCheckResponse {
    pub matches: Vec<IssueSummary>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MergeIssueRequest {
    pub target_issue_id: String,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MergeIssueResponse {
    pub source: IssueSummary,
    pub target: IssueSummary,
    pub votes_added: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScreenshotUploadResponse {
    pub issue: IssueSummary,
    pub content_type: String,
    pub bytes: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RefreshMetadataResponse {
    pub ok: bool,
    pub message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActiveStreamSummary {
    pub session_id: String,
    pub username: String,
    pub client_name: String,
    pub device_name: String,
    pub platform: Platform,
    pub media_title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_detail: Option<String>,
    pub media_kind: MediaKind,
    pub play_method: PlayMethodKind,
    #[serde(default)]
    pub transcode_reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_codec: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_codec: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate_kbps: Option<u64>,
    #[serde(default)]
    pub subtitle_burn_in: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position_label: Option<String>,
    pub is_paused: bool,
    pub is_live: bool,
}

/// Safe, secret-free metadata for an active McHub native-player stream handle surfaced
/// in Admin Live Pulse. Never contains Jellyfin access tokens, session hashes, upstream
/// URLs, or raw stream capability handles.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AdminNativePlayerHandle {
    /// Opaque admin-scoped identifier used only for admin inspection and stop-handle actions.
    pub handle_id: String,
    pub user_id: String,
    pub username: String,
    pub browser: String,
    pub media_title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_detail: Option<String>,
    pub media_kind: MediaKind,
    pub play_method: PlayMethodKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_codec: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_codec: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate_kbps: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position_label: Option<String>,
    #[serde(default)]
    pub subtitle_burn_in: bool,
    pub is_paused: bool,
    pub is_live: bool,
    #[serde(default)]
    pub is_demo: bool,
    /// Seconds since this handle was negotiated.
    pub age_secs: u64,
    /// Seconds since the most recent playback event or stream/segment request on this handle.
    pub idle_secs: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct NativePlayerPulseSummary {
    pub active_handles: usize,
    pub direct_play_count: usize,
    pub direct_stream_count: usize,
    pub transcode_count: usize,
    pub live_count: usize,
    pub paused_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub handles: Vec<AdminNativePlayerHandle>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StopNativePlayerHandleResponse {
    pub stopped: bool,
    pub handle_id: String,
    pub media_title: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AdminLivePulseResponse {
    pub active_streams: usize,
    pub paused_streams: usize,
    pub direct_play_count: usize,
    pub direct_stream_count: usize,
    pub transcode_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tuners: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tuners: Option<usize>,
    pub streams: Vec<ActiveStreamSummary>,
    pub fetched_at: String,
    pub demo_mode: bool,
    #[serde(default)]
    pub jellyfin_reachable: bool,
    #[serde(default)]
    pub native_player: NativePlayerPulseSummary,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlatformInsightRow {
    pub platform: Platform,
    pub ticket_count: i64,
    pub open_count: i64,
    pub share_pct: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_symptom: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LabelCountRow {
    pub label: String,
    pub count: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct UsageInsightsResponse {
    pub window_days: i64,
    pub total_tickets: i64,
    pub open_tickets: i64,
    pub outage_tickets: i64,
    pub merged_tickets: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_resolution_hours: Option<f64>,
    pub by_platform: Vec<PlatformInsightRow>,
    pub by_symptom: Vec<LabelCountRow>,
    pub by_media_kind: Vec<LabelCountRow>,
    pub top_media_titles: Vec<LabelCountRow>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserMute {
    pub user: UserSummary,
    pub muted_until: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub muted_by: UserSummary,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateMuteRequest {
    pub user_id: String,
    pub duration_minutes: i64,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportReason {
    Spam,
    Harassment,
    Spoiler,
    OffTopic,
    Other,
}

impl ReportReason {
    pub const ALL: [ReportReason; 5] = [
        ReportReason::Spam,
        ReportReason::Harassment,
        ReportReason::Spoiler,
        ReportReason::OffTopic,
        ReportReason::Other,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ReportReason::Spam => "spam",
            ReportReason::Harassment => "harassment",
            ReportReason::Spoiler => "spoiler",
            ReportReason::OffTopic => "off_topic",
            ReportReason::Other => "other",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "spam" => Some(ReportReason::Spam),
            "harassment" => Some(ReportReason::Harassment),
            "spoiler" => Some(ReportReason::Spoiler),
            "off_topic" => Some(ReportReason::OffTopic),
            "other" => Some(ReportReason::Other),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ReportReason::Spam => "Spam",
            ReportReason::Harassment => "Harassment",
            ReportReason::Spoiler => "Unmarked spoiler",
            ReportReason::OffTopic => "Off-topic",
            ReportReason::Other => "Other",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportStatus {
    Open,
    Resolved,
}

impl ReportStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ReportStatus::Open => "open",
            ReportStatus::Resolved => "resolved",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "open" => Some(ReportStatus::Open),
            "resolved" => Some(ReportStatus::Resolved),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportResolveAction {
    Dismiss,
    DeleteMessage,
    MuteAuthor,
}

impl ReportResolveAction {
    pub fn as_str(self) -> &'static str {
        match self {
            ReportResolveAction::Dismiss => "dismiss",
            ReportResolveAction::DeleteMessage => "delete_message",
            ReportResolveAction::MuteAuthor => "mute_author",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "dismiss" => Some(ReportResolveAction::Dismiss),
            "delete_message" => Some(ReportResolveAction::DeleteMessage),
            "mute_author" => Some(ReportResolveAction::MuteAuthor),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ReportResolveAction::Dismiss => "Dismissed",
            ReportResolveAction::DeleteMessage => "Message deleted",
            ReportResolveAction::MuteAuthor => "Author timed out",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateMessageReportRequest {
    pub reason: ReportReason,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MessageReportResponse {
    pub id: String,
    pub message_id: String,
    pub reason: ReportReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub status: ReportStatus,
    pub created_at: String,
    pub already_reported: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AdminMessageReport {
    pub id: String,
    pub message_id: String,
    pub channel_slug: String,
    pub message_excerpt: String,
    pub message_deleted: bool,
    pub author: UserSummary,
    pub reporter_count: i64,
    pub reasons: Vec<ReportReason>,
    #[serde(default)]
    pub notes: Vec<String>,
    pub status: ReportStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution_action: Option<ReportResolveAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_by: Option<UserSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<String>,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AdminReportsResponse {
    pub open_count: i64,
    pub reports: Vec<AdminMessageReport>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResolveMessageReportRequest {
    pub action: ReportResolveAction,
    #[serde(default)]
    pub mute_hours: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResolveMessageReportResponse {
    pub resolved_count: usize,
    pub message_id: String,
    pub action: ReportResolveAction,
    pub open_count: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserBan {
    pub user: UserSummary,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banned_until: Option<String>,
    pub banned_by: UserSummary,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateBanRequest {
    pub user_id: String,
    pub reason: String,
    #[serde(default)]
    pub hours: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PurgeUserMessagesResponse {
    pub user_id: String,
    pub deleted_count: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AdminAuditEntry {
    pub id: String,
    pub actor_name: String,
    pub action: String,
    pub target_type: String,
    pub target_id: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_json: Option<String>,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupFileInfo {
    pub filename: String,
    pub bytes: u64,
    pub created_at: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum S3BackupUploadOutcome {
    Uploaded,
    Failed,
}

impl S3BackupUploadOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Uploaded => "uploaded",
            Self::Failed => "failed",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Uploaded => "Uploaded",
            Self::Failed => "Failed",
        }
    }
}

/// Safe, secret-free off-site S3 backup metadata and last upload outcome.
/// Never includes access keys, secret keys, Authorization headers, credentials, or presigned URLs.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct S3BackupStatus {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bucket: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_outcome: Option<S3BackupUploadOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_upload_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupStatusResponse {
    pub enabled: bool,
    pub interval_hours: u64,
    pub retain_count: usize,
    pub backup_dir: String,
    pub backups: Vec<BackupFileInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pre_migration_backups: Vec<BackupFileInfo>,
    #[serde(default)]
    pub pre_migration_retain_count: usize,
    #[serde(default)]
    pub s3: S3BackupStatus,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum UpdateChannel {
    #[default]
    Stable,
    Nightly,
}

impl UpdateChannel {
    pub const ALL: [Self; 2] = [Self::Stable, Self::Nightly];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Nightly => "nightly",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "stable" => Some(Self::Stable),
            "nightly" => Some(Self::Nightly),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Stable => "Stable",
            Self::Nightly => "Nightly",
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UpdateMode {
    Systemd,
    Container,
    Managed,
    Notify,
    Off,
    Demo,
}

impl UpdateMode {
    pub const ALL: [Self; 6] = [
        Self::Systemd,
        Self::Container,
        Self::Managed,
        Self::Notify,
        Self::Off,
        Self::Demo,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Systemd => "systemd",
            Self::Container => "container",
            Self::Managed => "managed",
            Self::Notify => "notify",
            Self::Off => "off",
            Self::Demo => "demo",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "systemd" => Some(Self::Systemd),
            "container" => Some(Self::Container),
            "managed" => Some(Self::Managed),
            "notify" => Some(Self::Notify),
            "off" => Some(Self::Off),
            "demo" => Some(Self::Demo),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Systemd => "Systemd managed",
            Self::Container => "Container image",
            Self::Managed => "Marketplace managed",
            Self::Notify => "Notify only",
            Self::Off => "Disabled",
            Self::Demo => "Demo preview",
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateCapabilities {
    pub can_check: bool,
    pub can_change_channel: bool,
    pub can_apply: bool,
    pub can_rollback: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateDisabledReason {
    pub code: String,
    pub message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateBuildInfo {
    pub version: String,
    pub tag: String,
    pub git_sha: String,
    pub build_id: String,
    pub build_channel: String,
    #[serde(default)]
    pub built_at: String,
    pub arch: String,
    pub updater_protocol: u32,
    pub db_schema_version: i64,
    pub db_min_reader_version: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateSlotInfo {
    pub version: String,
    pub tag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db_schema_version: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updater_protocol: Option<u32>,
    #[serde(default)]
    pub snapshot_available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_created_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_schema_version: Option<i64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateCheckSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<String>,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limited_until: Option<String>,
    #[serde(default)]
    pub from_cache: bool,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UpdateSchemaChange {
    #[default]
    None,
    Upgrade,
    CompatibleDowngrade,
    IncompatibleDowngrade,
    Unknown,
}

impl UpdateSchemaChange {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Upgrade => "upgrade",
            Self::CompatibleDowngrade => "compatible_downgrade",
            Self::IncompatibleDowngrade => "incompatible_downgrade",
            Self::Unknown => "unknown",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "No schema change",
            Self::Upgrade => "Schema upgrade",
            Self::CompatibleDowngrade => "Compatible downgrade",
            Self::IncompatibleDowngrade => "Incompatible schema downgrade",
            Self::Unknown => "Unknown schema",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UpdateSignaturePolicy {
    #[default]
    Auto,
    Required,
    Off,
}

impl UpdateSignaturePolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Required => "required",
            Self::Off => "off",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "required" => Some(Self::Required),
            "off" => Some(Self::Off),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto (v0.1.9+ required)",
            Self::Required => "Required",
            Self::Off => "Off",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UpdateSignatureStatus {
    Verified,
    LegacyUnsigned,
    CustomRepoUnsigned,
    Missing,
    Invalid,
    Disabled,
    #[default]
    Unknown,
}

impl UpdateSignatureStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::LegacyUnsigned => "legacy_unsigned",
            Self::CustomRepoUnsigned => "custom_repo_unsigned",
            Self::Missing => "missing",
            Self::Invalid => "invalid",
            Self::Disabled => "disabled",
            Self::Unknown => "unknown",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Verified => "Signed",
            Self::LegacyUnsigned => "Legacy checksum-only",
            Self::CustomRepoUnsigned => "Checksum-only (custom repo)",
            Self::Missing => "Signature required / missing",
            Self::Invalid => "Signature invalid",
            Self::Disabled => "Verification off",
            Self::Unknown => "Unchecked",
        }
    }

    pub const fn blocks_apply(self) -> bool {
        matches!(self, Self::Missing | Self::Invalid)
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UpdateContainerHookKind {
    Watchtower,
    Portainer,
    #[default]
    Generic,
}

impl UpdateContainerHookKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Watchtower => "watchtower",
            Self::Portainer => "portainer",
            Self::Generic => "generic",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "watchtower" => Some(Self::Watchtower),
            "portainer" => Some(Self::Portainer),
            "generic" => Some(Self::Generic),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Watchtower => "Watchtower",
            Self::Portainer => "Portainer",
            Self::Generic => "Generic webhook",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateContainerHookSummary {
    pub kind: UpdateContainerHookKind,
    pub target_host: String,
    #[serde(default)]
    pub token_configured: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateAutoWindowSummary {
    pub window: String,
    pub next_start_at: String,
    #[serde(default)]
    pub active_now: bool,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UpdateReadinessStatus {
    Pass,
    #[default]
    Warn,
    Fail,
}

impl UpdateReadinessStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Pass => "Pass",
            Self::Warn => "Warn",
            Self::Fail => "Fail",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateReadinessCheck {
    pub id: String,
    pub title: String,
    pub status: UpdateReadinessStatus,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateReadinessResponse {
    pub mode: UpdateMode,
    pub overall: UpdateReadinessStatus,
    pub checked_at: String,
    pub checks: Vec<UpdateReadinessCheck>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateReleaseInfo {
    pub tag: String,
    pub version: String,
    pub channel: UpdateChannel,
    pub prerelease: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    pub html_url: String,
    pub download_url: String,
    pub asset_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_sha: Option<String>,
    #[serde(default)]
    pub notes_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db_schema_version: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db_min_reader_version: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updater_protocol: Option<u32>,
    #[serde(default)]
    pub schema_change: UpdateSchemaChange,
    #[serde(default)]
    pub is_upgrade: bool,
    #[serde(default)]
    pub is_downgrade: bool,
    #[serde(default)]
    pub requires_schema_restore: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended_snapshot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended_snapshot_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_command: Option<String>,
    #[serde(default)]
    pub signature_status: UpdateSignatureStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_key_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_detail: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateSkippedRelease {
    pub tag: String,
    pub reason: String,
    pub detail: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UpdateOperationAction {
    Apply,
    Rollback,
}

impl UpdateOperationAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Apply => "apply",
            Self::Rollback => "rollback",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Apply => "Update",
            Self::Rollback => "Rollback",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UpdateOperationState {
    #[default]
    Idle,
    Requested,
    Claimed,
    Resolving,
    Downloading,
    Verifying,
    Staged,
    Stopping,
    Snapshotting,
    Swapping,
    Starting,
    Probing,
    Succeeded,
    RollingBack,
    RolledBack,
    Rejected,
    FailedPreflight,
    Failed,
    RecoveryRequired,
}

impl UpdateOperationState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Requested => "requested",
            Self::Claimed => "claimed",
            Self::Resolving => "resolving",
            Self::Downloading => "downloading",
            Self::Verifying => "verifying",
            Self::Staged => "staged",
            Self::Stopping => "stopping",
            Self::Snapshotting => "snapshotting",
            Self::Swapping => "swapping",
            Self::Starting => "starting",
            Self::Probing => "probing",
            Self::Succeeded => "succeeded",
            Self::RollingBack => "rolling_back",
            Self::RolledBack => "rolled_back",
            Self::Rejected => "rejected",
            Self::FailedPreflight => "failed_preflight",
            Self::Failed => "failed",
            Self::RecoveryRequired => "recovery_required",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Requested => "Queued",
            Self::Claimed => "Starting",
            Self::Resolving => "Resolving release",
            Self::Downloading => "Downloading archive",
            Self::Verifying => "Verifying integrity",
            Self::Staged => "Staged",
            Self::Stopping => "Stopping server",
            Self::Snapshotting => "Snapshotting database",
            Self::Swapping => "Switching release slot",
            Self::Starting => "Starting server",
            Self::Probing => "Verifying health",
            Self::Succeeded => "Completed",
            Self::RollingBack => "Rolling back",
            Self::RolledBack => "Rolled back",
            Self::Rejected => "Rejected",
            Self::FailedPreflight => "Preflight failed",
            Self::Failed => "Failed",
            Self::RecoveryRequired => "Recovery required",
        }
    }

    pub const fn is_active(self) -> bool {
        matches!(
            self,
            Self::Requested
                | Self::Claimed
                | Self::Resolving
                | Self::Downloading
                | Self::Verifying
                | Self::Staged
                | Self::Stopping
                | Self::Snapshotting
                | Self::Swapping
                | Self::Starting
                | Self::Probing
                | Self::RollingBack
        )
    }

    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded
                | Self::RolledBack
                | Self::Rejected
                | Self::FailedPreflight
                | Self::Failed
                | Self::RecoveryRequired
        )
    }

    pub const fn progress_percent(self) -> u8 {
        match self {
            Self::Idle => 0,
            Self::Requested => 8,
            Self::Claimed => 15,
            Self::Resolving => 24,
            Self::Downloading => 42,
            Self::Verifying => 56,
            Self::Staged => 64,
            Self::Stopping => 72,
            Self::Snapshotting => 80,
            Self::Swapping => 86,
            Self::Starting => 92,
            Self::Probing => 96,
            Self::RollingBack => 88,
            Self::Succeeded
            | Self::RolledBack
            | Self::Rejected
            | Self::FailedPreflight
            | Self::Failed
            | Self::RecoveryRequired => 100,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateOperationSummary {
    pub id: String,
    pub action: UpdateOperationAction,
    pub state: UpdateOperationState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<UpdateChannel>,
    pub from_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_version: Option<String>,
    pub started_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_schema_version: Option<i64>,
    #[serde(default)]
    pub has_log: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_status: Option<UpdateSignatureStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_key_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateStatusResponse {
    pub mode: UpdateMode,
    pub repo: String,
    pub capabilities: UpdateCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<UpdateDisabledReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_pull_command: Option<String>,
    pub layout_ok: bool,
    pub recovery_required: bool,
    pub allow_ui_downgrade: bool,
    #[serde(default)]
    pub require_password: bool,
    #[serde(default)]
    pub signature_policy: UpdateSignaturePolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_hook: Option<UpdateContainerHookSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_window: Option<UpdateAutoWindowSummary>,
    pub current: UpdateBuildInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<UpdateSlotInfo>,
    pub channel: UpdateChannel,
    pub update_available: bool,
    pub pinned_ahead_of_channel: bool,
    pub last_check: UpdateCheckSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available: Option<UpdateReleaseInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<UpdateSkippedRelease>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<UpdateOperationSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_operations: Vec<UpdateOperationSummary>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SetUpdateChannelRequest {
    pub channel: UpdateChannel,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApplyUpdateRequest {
    pub target_tag: String,
    pub expected_current_version: String,
    #[serde(default)]
    pub allow_schema_restore: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acknowledge_data_loss_since: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

impl std::fmt::Debug for ApplyUpdateRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApplyUpdateRequest")
            .field("target_tag", &self.target_tag)
            .field("expected_current_version", &self.expected_current_version)
            .field("allow_schema_restore", &self.allow_schema_restore)
            .field(
                "acknowledge_data_loss_since",
                &self.acknowledge_data_loss_since,
            )
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RollbackUpdateRequest {
    pub expected_current_version: String,
    #[serde(default)]
    pub restore_snapshot: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

impl std::fmt::Debug for RollbackUpdateRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RollbackUpdateRequest")
            .field("expected_current_version", &self.expected_current_version)
            .field("restore_snapshot", &self.restore_snapshot)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateOperationAccepted {
    pub operation_id: String,
    pub action: UpdateOperationAction,
    pub state: UpdateOperationState,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AlertOutboxHealth {
    pub pending_count: i64,
    pub failed_last_24h: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct OpsStatusResponse {
    pub alert_channels: Vec<String>,
    pub alert_vote_threshold: i64,
    pub ingest_webhook_configured: bool,
    pub ingest_debounce_secs: u64,
    pub recent_ingest_posts: i64,
    pub chat_rate_limit_max: usize,
    pub chat_rate_limit_window_secs: u64,
    pub backup_enabled: bool,
    pub backup_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_backup_at: Option<String>,
    #[serde(default)]
    pub alert_outbox: AlertOutboxHealth,
    #[serde(default)]
    pub backup_s3: S3BackupStatus,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WebPushConfigResponse {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_key: Option<String>,
    pub subscription_count: usize,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WebPushSubscriptionKeys {
    pub p256dh: String,
    pub auth: String,
}

impl std::fmt::Debug for WebPushSubscriptionKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebPushSubscriptionKeys")
            .field("p256dh", &"[REDACTED]")
            .field("auth", &"[REDACTED]")
            .finish()
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WebPushSubscriptionRequest {
    pub endpoint: String,
    pub keys: WebPushSubscriptionKeys,
}

impl std::fmt::Debug for WebPushSubscriptionRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebPushSubscriptionRequest")
            .field("endpoint", &"[REDACTED]")
            .field("keys", &self.keys)
            .finish()
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WebPushUnsubscribeRequest {
    pub endpoint: String,
}

impl std::fmt::Debug for WebPushUnsubscribeRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebPushUnsubscribeRequest")
            .field("endpoint", &"[REDACTED]")
            .finish()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WebPushStatusResponse {
    pub ok: bool,
    pub subscription_count: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WebPushTestResponse {
    pub ok: bool,
    pub attempted: usize,
    pub sent: usize,
    pub failed: usize,
    #[serde(default)]
    pub removed_stale: usize,
    #[serde(default)]
    pub skipped: usize,
    #[serde(default)]
    pub remaining_subscriptions: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AlertTestResponse {
    pub attempted: usize,
    pub succeeded: usize,
    pub channels: Vec<String>,
    pub errors: Vec<String>,
    #[serde(default)]
    pub queued: usize,
    #[serde(default)]
    pub pending: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outbox_ids: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UpdateIssueRequest {
    #[serde(default)]
    pub status: Option<IssueStatus>,
    #[serde(default)]
    pub severity: Option<IssueSeverity>,
    #[serde(default)]
    pub admin_note: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateIssueCommentRequest {
    pub body: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct VoteResponse {
    pub issue_id: String,
    pub vote_count: i64,
    pub viewer_voted: bool,
}

/// Segment parsed from a Discuss chat message body (`||spoiler||` and `@mention`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MessageSegment {
    Text(String),
    Spoiler(String),
    Mention(String),
}

fn push_text_segment(out: &mut Vec<MessageSegment>, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(MessageSegment::Text(existing)) = out.last_mut() {
        existing.push_str(text);
    } else {
        out.push(MessageSegment::Text(text.to_string()));
    }
}

fn is_mention_handle_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || ch == '.'
}

fn scan_mentions(input: &str, out: &mut Vec<MessageSegment>) {
    let mut cursor = 0usize;
    let mut chunk_start = 0usize;

    while cursor < input.len() {
        let Some(rel_at) = input[cursor..].find('@') else {
            break;
        };
        let at_idx = cursor + rel_at;
        let preceded_by_ident = input[..at_idx]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');

        if preceded_by_ident {
            cursor = at_idx + 1;
            continue;
        }

        let after_at = &input[at_idx + 1..];
        let mut raw_end = 0usize;
        for (idx, ch) in after_at.char_indices() {
            if is_mention_handle_char(ch) {
                raw_end = idx + ch.len_utf8();
            } else {
                break;
            }
        }

        let raw_slice = &after_at[..raw_end];
        let trimmed = raw_slice.trim_end_matches(['.', '-']);
        let valid = !trimmed.is_empty()
            && trimmed.chars().count() <= 48
            && trimmed.chars().any(|c| c.is_ascii_alphanumeric());

        if valid {
            push_text_segment(out, &input[chunk_start..at_idx]);
            out.push(MessageSegment::Mention(trimmed.to_string()));
            cursor = at_idx + 1 + trimmed.len();
            chunk_start = cursor;
        } else {
            cursor = at_idx + 1;
        }
    }

    if chunk_start < input.len() {
        push_text_segment(out, &input[chunk_start..]);
    }
}

/// Parse inline `||spoiler text||` spans and `@username` mentions from a chat body.
pub fn parse_message_segments(body: &str) -> Vec<MessageSegment> {
    let mut out = Vec::new();
    let mut cursor = 0usize;

    while cursor < body.len() {
        let Some(rel_open) = body[cursor..].find("||") else {
            scan_mentions(&body[cursor..], &mut out);
            break;
        };
        let open_idx = cursor + rel_open;
        let after_open = &body[open_idx + 2..];
        if let Some(rel_close) = after_open.find("||") {
            let inner = &after_open[..rel_close];
            if inner.trim().is_empty() {
                // Keep empty `||||` or whitespace-only `|| ||` as literal text.
                scan_mentions(&body[cursor..open_idx + 2 + rel_close + 2], &mut out);
            } else {
                scan_mentions(&body[cursor..open_idx], &mut out);
                out.push(MessageSegment::Spoiler(inner.to_string()));
            }
            cursor = open_idx + 2 + rel_close + 2;
        } else {
            scan_mentions(&body[cursor..], &mut out);
            break;
        }
    }

    out
}

/// Extract up to 10 deduplicated lowercase `@username` mentions from a body
/// (including mentions placed inside `||spoilers||`).
pub fn extract_mentions(body: &str) -> Vec<String> {
    let mut handles: Vec<String> = Vec::new();
    let mut push_handle = |raw: &str| {
        let lower = raw.to_ascii_lowercase();
        if !handles.contains(&lower) && handles.len() < 10 {
            handles.push(lower);
        }
    };

    for seg in parse_message_segments(body) {
        match seg {
            MessageSegment::Mention(h) => push_handle(&h),
            MessageSegment::Spoiler(inner) => {
                let mut inner_segs = Vec::new();
                scan_mentions(&inner, &mut inner_segs);
                for sub in inner_segs {
                    if let MessageSegment::Mention(h) = sub {
                        push_handle(&h);
                    }
                }
            }
            MessageSegment::Text(_) => {}
        }
    }

    handles
}

/// Build a concise default issue headline when the reporter leaves `summary` blank.
pub fn derive_issue_summary(
    media_title: &str,
    symptom: Option<&str>,
    platform: Platform,
) -> String {
    let title = media_title.trim();
    let raw = match symptom.map(str::trim).filter(|s| !s.is_empty()) {
        Some(sym) => format!("{title} — {sym} ({})", platform.label()),
        None => format!("{title} ({})", platform.label()),
    };
    raw.chars().take(MAX_ISSUE_SUMMARY_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_media_id_rejects_traversal_and_special_chars() {
        assert!(is_safe_media_id("abc123_DEF-456"));
        assert!(!is_safe_media_id(""));
        assert!(!is_safe_media_id("../etc/passwd"));
        assert!(!is_safe_media_id("a/b"));
        assert!(!is_safe_media_id("id?foo=bar"));
        assert!(!is_safe_media_id(&"a".repeat(65)));
    }

    #[test]
    fn derive_summary_formats_and_truncates() {
        let s = derive_issue_summary("Severance", Some("Won't play"), Platform::AppleTv);
        assert_eq!(s, "Severance — Won't play (Apple TV)");
        let long = derive_issue_summary(&"x".repeat(200), Some("Buffering"), Platform::Roku);
        assert_eq!(long.chars().count(), MAX_ISSUE_SUMMARY_CHARS);
    }

    #[test]
    fn media_home_response_defaults_up_next_when_absent() {
        // Payloads from servers predating Up Next must still deserialize.
        let raw = serde_json::json!({
            "jellyfin_online": true,
            "jellyfin_server_name": "Jellyfin",
            "jellyfin_version": "12.4.0",
            "jellyfin_error": null,
            "counts": HubCounts::default(),
            "library": LibrarySummary::default(),
            "continue_watching": [],
            "recent_movies": [],
            "recent_shows": [],
            "live_channels": []
        });
        let home: MediaHomeResponse = serde_json::from_value(raw).expect("legacy home payload");
        assert!(home.up_next.is_empty());
        assert!(home.upcoming_drops.is_empty());
    }

    #[test]
    fn media_kind_channel_mapping() {
        assert_eq!(MediaKind::Movie.default_channel(), "movies");
        assert_eq!(MediaKind::Series.default_channel(), "tv");
        assert_eq!(MediaKind::Episode.default_channel(), "tv");
        assert_eq!(MediaKind::LiveTv.default_channel(), "live-tv");
    }

    #[test]
    fn media_kind_all_filter() {
        for raw in ["", "  ", "all", "ALL", " any "] {
            assert!(
                MediaKind::is_all_filter(raw),
                "{raw:?} should mean all kinds"
            );
        }
        for raw in ["movie", "series", "live_tv", "bogus"] {
            assert!(
                !MediaKind::is_all_filter(raw),
                "{raw:?} is not the all filter"
            );
        }
    }

    #[test]
    fn reaction_palette_validation() {
        assert!(is_valid_reaction("thumbs_up"));
        assert!(is_valid_reaction("popcorn"));
        assert!(!is_valid_reaction("unknown"));
        assert_eq!(reaction_meta("fire"), Some(("🔥", "Fire")));
    }

    #[test]
    fn parses_spoilers_and_mentions() {
        let segs = parse_message_segments(
            "Hey @alex, watch out for ||Helena is an Eagan\ncheck @sam|| — email foo@example.com or unclosed ||end.",
        );
        assert_eq!(
            segs,
            vec![
                MessageSegment::Text("Hey ".to_string()),
                MessageSegment::Mention("alex".to_string()),
                MessageSegment::Text(", watch out for ".to_string()),
                MessageSegment::Spoiler("Helena is an Eagan\ncheck @sam".to_string()),
                MessageSegment::Text(" — email foo@example.com or unclosed ||end.".to_string()),
            ]
        );

        let adjacent = parse_message_segments("||one||||two|| and |||| @Sam.");
        assert_eq!(
            adjacent,
            vec![
                MessageSegment::Spoiler("one".to_string()),
                MessageSegment::Spoiler("two".to_string()),
                MessageSegment::Text(" and |||| ".to_string()),
                MessageSegment::Mention("Sam".to_string()),
                MessageSegment::Text(".".to_string()),
            ]
        );

        assert_eq!(
            extract_mentions("Hi @Alex and @sam and @alex inside ||@Taylor|| plus mail@a.com"),
            vec!["alex", "sam", "taylor"]
        );

        let many = (0..15)
            .map(|i| format!("@user{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(extract_mentions(&many).len(), 10);
    }

    #[test]
    fn ops_models_and_canned_replies_roundtrip() {
        assert!(!ADMIN_CANNED_REPLIES.is_empty());
        assert_eq!(PlayMethodKind::DirectPlay.label(), "Direct Play");
        assert_eq!(PlayMethodKind::Transcode.label(), "Transcode");

        let detail = IssueDetailResponse {
            issue: IssueSummary {
                id: "iss-1".to_string(),
                reporter: UserSummary {
                    id: "u1".to_string(),
                    username: "alex".to_string(),
                    display_name: "Alex".to_string(),
                    is_admin: false,
                    has_avatar: false,
                    avatar_url: None,
                },
                platform: Platform::AppleTv,
                platform_details: None,
                media_kind: MediaKind::Series,
                media_item_id: Some("item123".to_string()),
                media_title: "Severance".to_string(),
                media_detail: Some("S02E04".to_string()),
                symptom: Some("Buffering / freezing".to_string()),
                summary: "Severance — Buffering / freezing (Apple TV)".to_string(),
                description: "Stutters mid-episode".to_string(),
                severity: IssueSeverity::High,
                status: IssueStatus::Open,
                admin_note: None,
                resolved_by: None,
                vote_count: 3,
                viewer_voted: true,
                comment_count: 0,
                has_screenshot: false,
                has_playback_snapshot: true,
                merged_into_id: None,
                created_at: "2026-01-01T00:00:00Z".to_string(),
                updated_at: "2026-01-01T00:00:00Z".to_string(),
            },
            comments: Vec::new(),
            playback_snapshot: Some(PlaybackSnapshot {
                session_id: "sess-1".to_string(),
                captured_at: "2026-01-01T00:00:00Z".to_string(),
                client_name: Some("Jellyfin Apple TV".to_string()),
                device_name: Some("Living Room".to_string()),
                app_version: Some("1.9.2".to_string()),
                suggested_platform: Platform::AppleTv,
                media_kind: MediaKind::Series,
                media_item_id: Some("item123".to_string()),
                media_title: "Severance".to_string(),
                media_detail: Some("S02E04".to_string()),
                play_method: PlayMethodKind::Transcode,
                transcode_reasons: vec!["SubtitleCodecNotSupported".to_string()],
                video_codec: Some("hevc".to_string()),
                audio_codec: Some("eac3".to_string()),
                container: Some("mkv".to_string()),
                bitrate_kbps: Some(18400),
                subtitle_codec: Some("ass".to_string()),
                subtitle_burn_in: true,
                position_label: Some("34:18".to_string()),
                is_paused: false,
                is_live: false,
            }),
            jellyfin_admin_url: Some(
                "https://jf.example.com/web/index.html#!/details?id=item123".to_string(),
            ),
            can_refresh_metadata: true,
            merged_into_summary: None,
        };

        assert!(detail.issue.has_playback_snapshot);
        assert!(detail.can_refresh_metadata);
        assert_eq!(detail.clone(), detail);
    }

    mod test_json {
        use serde::de::{self, DeserializeOwned, MapAccess, SeqAccess, Visitor};
        use serde::ser::{
            self, Serialize, SerializeMap, SerializeSeq, SerializeStruct, SerializeStructVariant,
            SerializeTuple, SerializeTupleStruct, SerializeTupleVariant,
        };
        use std::fmt;

        #[derive(Debug)]
        pub struct Error(String);

        impl fmt::Display for Error {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl std::error::Error for Error {}

        impl ser::Error for Error {
            fn custom<T: fmt::Display>(msg: T) -> Self {
                Self(msg.to_string())
            }
        }

        impl de::Error for Error {
            fn custom<T: fmt::Display>(msg: T) -> Self {
                Self(msg.to_string())
            }
        }

        fn write_escaped_str(out: &mut String, value: &str) {
            out.push('"');
            for ch in value.chars() {
                match ch {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if (c as u32) < 0x20 => {
                        let code = c as u32;
                        out.push_str(&format!("\\u{code:04x}"));
                    }
                    c => out.push(c),
                }
            }
            out.push('"');
        }

        struct JsonSerializer {
            out: String,
        }

        impl JsonSerializer {
            fn new() -> Self {
                Self { out: String::new() }
            }
        }

        pub fn to_string<T: Serialize>(value: &T) -> Result<String, Error> {
            let mut ser = JsonSerializer::new();
            value.serialize(&mut ser)?;
            Ok(ser.out)
        }

        struct SeqSer<'a> {
            ser: &'a mut JsonSerializer,
            first: bool,
        }

        impl<'a> SerializeSeq for SeqSer<'a> {
            type Ok = ();
            type Error = Error;

            fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
                if !self.first {
                    self.ser.out.push(',');
                }
                self.first = false;
                value.serialize(&mut *self.ser)
            }

            fn end(self) -> Result<(), Error> {
                self.ser.out.push(']');
                Ok(())
            }
        }

        impl<'a> SerializeTuple for SeqSer<'a> {
            type Ok = ();
            type Error = Error;

            fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
                SerializeSeq::serialize_element(self, value)
            }

            fn end(self) -> Result<(), Error> {
                SerializeSeq::end(self)
            }
        }

        impl<'a> SerializeTupleStruct for SeqSer<'a> {
            type Ok = ();
            type Error = Error;

            fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
                SerializeSeq::serialize_element(self, value)
            }

            fn end(self) -> Result<(), Error> {
                SerializeSeq::end(self)
            }
        }

        struct TupleVariantSer<'a> {
            ser: &'a mut JsonSerializer,
            first: bool,
        }

        impl<'a> SerializeTupleVariant for TupleVariantSer<'a> {
            type Ok = ();
            type Error = Error;

            fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
                if !self.first {
                    self.ser.out.push(',');
                }
                self.first = false;
                value.serialize(&mut *self.ser)
            }

            fn end(self) -> Result<(), Error> {
                self.ser.out.push_str("]}");
                Ok(())
            }
        }

        struct MapSer<'a> {
            ser: &'a mut JsonSerializer,
            first: bool,
            closing: &'static str,
        }

        impl<'a> SerializeMap for MapSer<'a> {
            type Ok = ();
            type Error = Error;

            fn serialize_key<T: ?Sized + Serialize>(&mut self, key: &T) -> Result<(), Error> {
                if !self.first {
                    self.ser.out.push(',');
                }
                self.first = false;
                key.serialize(&mut *self.ser)
            }

            fn serialize_value<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
                self.ser.out.push(':');
                value.serialize(&mut *self.ser)
            }

            fn end(self) -> Result<(), Error> {
                self.ser.out.push_str(self.closing);
                Ok(())
            }
        }

        impl<'a> SerializeStruct for MapSer<'a> {
            type Ok = ();
            type Error = Error;

            fn serialize_field<T: ?Sized + Serialize>(
                &mut self,
                key: &'static str,
                value: &T,
            ) -> Result<(), Error> {
                if !self.first {
                    self.ser.out.push(',');
                }
                self.first = false;
                write_escaped_str(&mut self.ser.out, key);
                self.ser.out.push(':');
                value.serialize(&mut *self.ser)
            }

            fn end(self) -> Result<(), Error> {
                self.ser.out.push_str(self.closing);
                Ok(())
            }
        }

        impl<'a> SerializeStructVariant for MapSer<'a> {
            type Ok = ();
            type Error = Error;

            fn serialize_field<T: ?Sized + Serialize>(
                &mut self,
                key: &'static str,
                value: &T,
            ) -> Result<(), Error> {
                SerializeStruct::serialize_field(self, key, value)
            }

            fn end(self) -> Result<(), Error> {
                SerializeStruct::end(self)
            }
        }

        impl<'a> ser::Serializer for &'a mut JsonSerializer {
            type Ok = ();
            type Error = Error;
            type SerializeSeq = SeqSer<'a>;
            type SerializeTuple = SeqSer<'a>;
            type SerializeTupleStruct = SeqSer<'a>;
            type SerializeTupleVariant = TupleVariantSer<'a>;
            type SerializeMap = MapSer<'a>;
            type SerializeStruct = MapSer<'a>;
            type SerializeStructVariant = MapSer<'a>;

            fn serialize_bool(self, v: bool) -> Result<(), Error> {
                self.out.push_str(if v { "true" } else { "false" });
                Ok(())
            }

            fn serialize_i8(self, v: i8) -> Result<(), Error> {
                self.serialize_i64(i64::from(v))
            }

            fn serialize_i16(self, v: i16) -> Result<(), Error> {
                self.serialize_i64(i64::from(v))
            }

            fn serialize_i32(self, v: i32) -> Result<(), Error> {
                self.serialize_i64(i64::from(v))
            }

            fn serialize_i64(self, v: i64) -> Result<(), Error> {
                self.out.push_str(&v.to_string());
                Ok(())
            }

            fn serialize_u8(self, v: u8) -> Result<(), Error> {
                self.serialize_u64(u64::from(v))
            }

            fn serialize_u16(self, v: u16) -> Result<(), Error> {
                self.serialize_u64(u64::from(v))
            }

            fn serialize_u32(self, v: u32) -> Result<(), Error> {
                self.serialize_u64(u64::from(v))
            }

            fn serialize_u64(self, v: u64) -> Result<(), Error> {
                self.out.push_str(&v.to_string());
                Ok(())
            }

            fn serialize_f32(self, v: f32) -> Result<(), Error> {
                self.serialize_f64(f64::from(v))
            }

            fn serialize_f64(self, v: f64) -> Result<(), Error> {
                self.out.push_str(&v.to_string());
                Ok(())
            }

            fn serialize_char(self, v: char) -> Result<(), Error> {
                let mut buf = [0u8; 4];
                self.serialize_str(v.encode_utf8(&mut buf))
            }

            fn serialize_str(self, v: &str) -> Result<(), Error> {
                write_escaped_str(&mut self.out, v);
                Ok(())
            }

            fn serialize_bytes(self, v: &[u8]) -> Result<(), Error> {
                let mut seq = self.serialize_seq(Some(v.len()))?;
                for b in v {
                    SerializeSeq::serialize_element(&mut seq, b)?;
                }
                SerializeSeq::end(seq)
            }

            fn serialize_none(self) -> Result<(), Error> {
                self.out.push_str("null");
                Ok(())
            }

            fn serialize_some<T: ?Sized + Serialize>(self, value: &T) -> Result<(), Error> {
                value.serialize(self)
            }

            fn serialize_unit(self) -> Result<(), Error> {
                self.out.push_str("null");
                Ok(())
            }

            fn serialize_unit_struct(self, _name: &'static str) -> Result<(), Error> {
                self.serialize_unit()
            }

            fn serialize_unit_variant(
                self,
                _name: &'static str,
                _variant_index: u32,
                variant: &'static str,
            ) -> Result<(), Error> {
                self.serialize_str(variant)
            }

            fn serialize_newtype_struct<T: ?Sized + Serialize>(
                self,
                _name: &'static str,
                value: &T,
            ) -> Result<(), Error> {
                value.serialize(self)
            }

            fn serialize_newtype_variant<T: ?Sized + Serialize>(
                self,
                _name: &'static str,
                _variant_index: u32,
                variant: &'static str,
                value: &T,
            ) -> Result<(), Error> {
                self.out.push('{');
                write_escaped_str(&mut self.out, variant);
                self.out.push(':');
                value.serialize(&mut *self)?;
                self.out.push('}');
                Ok(())
            }

            fn serialize_seq(self, _len: Option<usize>) -> Result<Self::SerializeSeq, Error> {
                self.out.push('[');
                Ok(SeqSer {
                    ser: self,
                    first: true,
                })
            }

            fn serialize_tuple(self, len: usize) -> Result<Self::SerializeTuple, Error> {
                self.serialize_seq(Some(len))
            }

            fn serialize_tuple_struct(
                self,
                _name: &'static str,
                len: usize,
            ) -> Result<Self::SerializeTupleStruct, Error> {
                self.serialize_seq(Some(len))
            }

            fn serialize_tuple_variant(
                self,
                _name: &'static str,
                _variant_index: u32,
                variant: &'static str,
                _len: usize,
            ) -> Result<Self::SerializeTupleVariant, Error> {
                self.out.push('{');
                write_escaped_str(&mut self.out, variant);
                self.out.push_str(":[");
                Ok(TupleVariantSer {
                    ser: self,
                    first: true,
                })
            }

            fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, Error> {
                self.out.push('{');
                Ok(MapSer {
                    ser: self,
                    first: true,
                    closing: "}",
                })
            }

            fn serialize_struct(
                self,
                _name: &'static str,
                len: usize,
            ) -> Result<Self::SerializeStruct, Error> {
                self.serialize_map(Some(len))
            }

            fn serialize_struct_variant(
                self,
                _name: &'static str,
                _variant_index: u32,
                variant: &'static str,
                _len: usize,
            ) -> Result<Self::SerializeStructVariant, Error> {
                self.out.push('{');
                write_escaped_str(&mut self.out, variant);
                self.out.push_str(":{");
                Ok(MapSer {
                    ser: self,
                    first: true,
                    closing: "}}",
                })
            }
        }

        #[derive(Debug, Clone)]
        enum JsonValue {
            Null,
            Bool(bool),
            Int(i64),
            Uint(u64),
            Float(f64),
            Str(String),
            Array(Vec<JsonValue>),
            Object(Vec<(String, JsonValue)>),
        }

        struct Parser<'a> {
            bytes: &'a [u8],
            pos: usize,
        }

        impl<'a> Parser<'a> {
            fn new(input: &'a str) -> Self {
                Self {
                    bytes: input.as_bytes(),
                    pos: 0,
                }
            }

            fn skip_ws(&mut self) {
                while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
                    self.pos += 1;
                }
            }

            fn peek(&mut self) -> Option<u8> {
                self.skip_ws();
                self.bytes.get(self.pos).copied()
            }

            fn parse_value(&mut self) -> Result<JsonValue, Error> {
                match self.peek().ok_or_else(|| Error("unexpected eof".into()))? {
                    b'n' => {
                        self.expect_bytes(b"null")?;
                        Ok(JsonValue::Null)
                    }
                    b't' => {
                        self.expect_bytes(b"true")?;
                        Ok(JsonValue::Bool(true))
                    }
                    b'f' => {
                        self.expect_bytes(b"false")?;
                        Ok(JsonValue::Bool(false))
                    }
                    b'"' => Ok(JsonValue::Str(self.parse_string()?)),
                    b'[' => self.parse_array(),
                    b'{' => self.parse_object(),
                    b'-' | b'0'..=b'9' => self.parse_number(),
                    other => Err(Error(format!("unexpected byte: {}", other as char))),
                }
            }

            fn expect_bytes(&mut self, expected: &[u8]) -> Result<(), Error> {
                self.skip_ws();
                if self.bytes[self.pos..].starts_with(expected) {
                    self.pos += expected.len();
                    Ok(())
                } else {
                    Err(Error("unexpected token".into()))
                }
            }

            fn parse_string(&mut self) -> Result<String, Error> {
                self.skip_ws();
                if self.bytes.get(self.pos) != Some(&b'"') {
                    return Err(Error("expected '\"'".into()));
                }
                self.pos += 1;
                let mut out = String::new();
                while self.pos < self.bytes.len() {
                    let b = self.bytes[self.pos];
                    if b == b'"' {
                        self.pos += 1;
                        return Ok(out);
                    }
                    if b == b'\\' {
                        self.pos += 1;
                        let esc = *self
                            .bytes
                            .get(self.pos)
                            .ok_or_else(|| Error("unterminated escape".into()))?;
                        self.pos += 1;
                        match esc {
                            b'"' => out.push('"'),
                            b'\\' => out.push('\\'),
                            b'/' => out.push('/'),
                            b'b' => out.push('\u{0008}'),
                            b'f' => out.push('\u{000c}'),
                            b'n' => out.push('\n'),
                            b'r' => out.push('\r'),
                            b't' => out.push('\t'),
                            b'u' => {
                                let hex = std::str::from_utf8(
                                    self.bytes
                                        .get(self.pos..self.pos + 4)
                                        .ok_or_else(|| Error("bad \\u escape".into()))?,
                                )
                                .map_err(|_| Error("bad utf8 in \\u".into()))?;
                                self.pos += 4;
                                let code = u32::from_str_radix(hex, 16)
                                    .map_err(|_| Error("bad hex in \\u".into()))?;
                                let ch = char::from_u32(code)
                                    .ok_or_else(|| Error("invalid unicode scalar".into()))?;
                                out.push(ch);
                            }
                            _ => return Err(Error("unsupported escape".into())),
                        }
                    } else {
                        let rest = std::str::from_utf8(&self.bytes[self.pos..])
                            .map_err(|_| Error("invalid utf8".into()))?;
                        let ch = rest.chars().next().ok_or_else(|| Error("eof".into()))?;
                        out.push(ch);
                        self.pos += ch.len_utf8();
                    }
                }
                Err(Error("unterminated string".into()))
            }

            fn parse_number(&mut self) -> Result<JsonValue, Error> {
                self.skip_ws();
                let start = self.pos;
                if self.bytes.get(self.pos) == Some(&b'-') {
                    self.pos += 1;
                }
                while self.pos < self.bytes.len()
                    && matches!(
                        self.bytes[self.pos],
                        b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-'
                    )
                {
                    self.pos += 1;
                }
                let raw = std::str::from_utf8(&self.bytes[start..self.pos])
                    .map_err(|_| Error("invalid number".into()))?;
                if raw.contains('.') || raw.contains('e') || raw.contains('E') {
                    let f = raw
                        .parse::<f64>()
                        .map_err(|_| Error(format!("bad float: {raw}")))?;
                    Ok(JsonValue::Float(f))
                } else if raw.starts_with('-') {
                    let i = raw
                        .parse::<i64>()
                        .map_err(|_| Error(format!("bad int: {raw}")))?;
                    Ok(JsonValue::Int(i))
                } else if let Ok(i) = raw.parse::<i64>() {
                    Ok(JsonValue::Int(i))
                } else {
                    let u = raw
                        .parse::<u64>()
                        .map_err(|_| Error(format!("bad uint: {raw}")))?;
                    Ok(JsonValue::Uint(u))
                }
            }

            fn parse_array(&mut self) -> Result<JsonValue, Error> {
                self.expect_bytes(b"[")?;
                let mut items = Vec::new();
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                loop {
                    items.push(self.parse_value()?);
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return Ok(JsonValue::Array(items));
                        }
                        _ => return Err(Error("expected ',' or ']'".into())),
                    }
                }
            }

            fn parse_object(&mut self) -> Result<JsonValue, Error> {
                self.expect_bytes(b"{")?;
                let mut entries = Vec::new();
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Ok(JsonValue::Object(entries));
                }
                loop {
                    let key = self.parse_string()?;
                    self.expect_bytes(b":")?;
                    let val = self.parse_value()?;
                    entries.push((key, val));
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return Ok(JsonValue::Object(entries));
                        }
                        _ => return Err(Error("expected ',' or '}'".into())),
                    }
                }
            }
        }

        struct SeqAcc(std::vec::IntoIter<JsonValue>);

        impl<'de> SeqAccess<'de> for SeqAcc {
            type Error = Error;

            fn next_element_seed<T: de::DeserializeSeed<'de>>(
                &mut self,
                seed: T,
            ) -> Result<Option<T::Value>, Error> {
                match self.0.next() {
                    Some(v) => seed.deserialize(v).map(Some),
                    None => Ok(None),
                }
            }
        }

        struct MapAcc {
            iter: std::vec::IntoIter<(String, JsonValue)>,
            value: Option<JsonValue>,
        }

        impl<'de> MapAccess<'de> for MapAcc {
            type Error = Error;

            fn next_key_seed<K: de::DeserializeSeed<'de>>(
                &mut self,
                seed: K,
            ) -> Result<Option<K::Value>, Error> {
                match self.iter.next() {
                    Some((k, v)) => {
                        self.value = Some(v);
                        seed.deserialize(JsonValue::Str(k)).map(Some)
                    }
                    None => Ok(None),
                }
            }

            fn next_value_seed<V: de::DeserializeSeed<'de>>(
                &mut self,
                seed: V,
            ) -> Result<V::Value, Error> {
                let v = self
                    .value
                    .take()
                    .ok_or_else(|| Error("missing map value".into()))?;
                seed.deserialize(v)
            }
        }

        impl<'de> de::Deserializer<'de> for JsonValue {
            type Error = Error;

            fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
                match self {
                    JsonValue::Null => visitor.visit_unit(),
                    JsonValue::Bool(b) => visitor.visit_bool(b),
                    JsonValue::Int(i) => visitor.visit_i64(i),
                    JsonValue::Uint(u) => visitor.visit_u64(u),
                    JsonValue::Float(f) => visitor.visit_f64(f),
                    JsonValue::Str(s) => visitor.visit_string(s),
                    JsonValue::Array(arr) => visitor.visit_seq(SeqAcc(arr.into_iter())),
                    JsonValue::Object(entries) => visitor.visit_map(MapAcc {
                        iter: entries.into_iter(),
                        value: None,
                    }),
                }
            }

            fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
                match self {
                    JsonValue::Null => visitor.visit_none(),
                    other => visitor.visit_some(other),
                }
            }

            fn deserialize_enum<V: Visitor<'de>>(
                self,
                _name: &'static str,
                _variants: &'static [&'static str],
                visitor: V,
            ) -> Result<V::Value, Error> {
                match self {
                    JsonValue::Str(s) => visitor.visit_enum(de::value::StringDeserializer::new(s)),
                    other => Err(Error(format!("expected enum string, got {other:?}"))),
                }
            }

            serde::forward_to_deserialize_any! {
                bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char str string
                bytes byte_buf unit unit_struct newtype_struct seq tuple
                tuple_struct map struct identifier ignored_any
            }
        }

        pub fn from_str<T: DeserializeOwned>(input: &str) -> Result<T, Error> {
            let mut parser = Parser::new(input);
            let value = parser.parse_value()?;
            parser.skip_ws();
            if parser.pos != parser.bytes.len() {
                return Err(Error("trailing characters".into()));
            }
            T::deserialize(value)
        }
    }

    fn sample_user() -> UserSummary {
        UserSummary {
            id: "u-1".to_string(),
            username: "alex".to_string(),
            display_name: "Alex".to_string(),
            is_admin: true,
            has_avatar: true,
            avatar_url: Some("/api/users/u-1/avatar".to_string()),
        }
    }

    fn sample_issue(id: &str) -> IssueSummary {
        IssueSummary {
            id: id.to_string(),
            reporter: sample_user(),
            platform: Platform::AppleTv,
            platform_details: Some("tvOS 18".to_string()),
            media_kind: MediaKind::Series,
            media_item_id: Some("item-123".to_string()),
            media_title: "Severance".to_string(),
            media_detail: Some("S02E04".to_string()),
            symptom: Some("Buffering or stuttering".to_string()),
            summary: "Severance — Buffering or stuttering (Apple TV)".to_string(),
            description: "Stutters at 22:10".to_string(),
            severity: IssueSeverity::High,
            status: IssueStatus::Investigating,
            admin_note: Some("Checking stream source".to_string()),
            resolved_by: None,
            vote_count: 4,
            viewer_voted: true,
            comment_count: 2,
            has_screenshot: true,
            has_playback_snapshot: true,
            merged_into_id: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T01:00:00Z".to_string(),
        }
    }

    fn sample_counts() -> IssueCounts {
        IssueCounts {
            open: 3,
            investigating: 2,
            resolved: 7,
            wont_fix: 1,
            total: 13,
            total_votes: 29,
        }
    }

    fn sample_snapshot() -> SyncSnapshotResponse {
        SyncSnapshotResponse {
            state: UserWorkspaceState {
                revision: 12,
                last_path: "/discuss/movies".to_string(),
                last_activity_summary: "Discuss · Movies".to_string(),
                last_device_id: "dev_macbook-1".to_string(),
                last_device_label: "MacBook Pro".to_string(),
                theme: "light".to_string(),
                text_size: "large".to_string(),
                home_search_query: "Dune".to_string(),
                home_search_kind: "movie".to_string(),
                discuss_channel: "movies".to_string(),
                discuss_thread_id: Some("thread-42".to_string()),
                issues_status_filter: "open".to_string(),
                issues_media_filter: "series".to_string(),
                issues_platform_filter: "apple_tv".to_string(),
                issues_sort: "votes".to_string(),
                issues_mine_only: true,
                issues_search_query: "subtitles".to_string(),
                issues_detail_id: Some("iss-7".to_string()),
                follow_live_devices: true,
                player_prefs: Some(SyncedPlayerPrefs {
                    skip_back_secs: 15,
                    skip_forward_secs: 45,
                    autoplay_next: Some(false),
                    ..SyncedPlayerPrefs::default()
                }),
                updated_at: "2026-01-02T03:04:05Z".to_string(),
            },
            drafts: vec![SyncedDraft {
                scope: "discuss:channel:movies".to_string(),
                payload_json: "{\"body\":\"Great cinematography\"}".to_string(),
                updated_by_device_id: "dev_macbook-1".to_string(),
                updated_by_device_label: "MacBook Pro".to_string(),
                revision: 5,
                updated_at: "2026-01-02T03:04:00Z".to_string(),
            }],
            devices: vec![
                ConnectedDevice {
                    device_id: "dev_macbook-1".to_string(),
                    device_label: "MacBook Pro".to_string(),
                    form_factor: DeviceFormFactor::Desktop,
                    active_path: "/discuss/movies".to_string(),
                    active_summary: "Discuss · Movies".to_string(),
                    online: true,
                    last_seen_at: "2026-01-02T03:04:05Z".to_string(),
                },
                ConnectedDevice {
                    device_id: "dev_pixel-fold".to_string(),
                    device_label: "Pixel Fold".to_string(),
                    form_factor: DeviceFormFactor::Foldable,
                    active_path: "/issues".to_string(),
                    active_summary: "Issues".to_string(),
                    online: false,
                    last_seen_at: "2026-01-02T02:55:00Z".to_string(),
                },
            ],
        }
    }

    #[test]
    fn device_id_and_draft_scope_validators() {
        assert!(is_safe_device_id("dev_01-AZ"));
        assert!(is_safe_device_id(&"a".repeat(MAX_DEVICE_ID_CHARS)));
        assert!(!is_safe_device_id(""));
        assert!(!is_safe_device_id(&"a".repeat(MAX_DEVICE_ID_CHARS + 1)));
        assert!(!is_safe_device_id("dev:colon"));
        assert!(!is_safe_device_id("dev/slash"));
        assert!(!is_safe_device_id("dev space"));
        assert!(!is_safe_device_id("../etc"));

        assert!(is_valid_draft_scope("discuss:channel:tv"));
        assert!(is_valid_draft_scope("issue_comment:iss-123_abc"));
        assert!(is_valid_draft_scope(&"s".repeat(MAX_DRAFT_SCOPE_CHARS)));
        assert!(!is_valid_draft_scope(""));
        assert!(!is_valid_draft_scope(
            &"s".repeat(MAX_DRAFT_SCOPE_CHARS + 1)
        ));
        assert!(!is_valid_draft_scope("discuss/channel"));
        assert!(!is_valid_draft_scope("discuss channel"));
        assert!(!is_valid_draft_scope("draft.scope"));

        assert_eq!(DeviceFormFactor::default(), DeviceFormFactor::Unknown);
        for (raw, expected, label) in [
            ("desktop", DeviceFormFactor::Desktop, "Computer"),
            ("TABLET", DeviceFormFactor::Tablet, "Tablet"),
            (" foldable ", DeviceFormFactor::Foldable, "Foldable"),
            ("phone", DeviceFormFactor::Phone, "Phone"),
            ("tv", DeviceFormFactor::Tv, "TV"),
            ("other", DeviceFormFactor::Unknown, "Device"),
        ] {
            let parsed = DeviceFormFactor::parse(raw);
            assert_eq!(parsed, expected);
            assert_eq!(parsed.label(), label);
            assert_eq!(DeviceFormFactor::parse(parsed.as_str()), expected);
        }
    }

    #[test]
    fn sync_snapshot_and_request_dtos_roundtrip() {
        let snapshot = sample_snapshot();
        let encoded = test_json::to_string(&snapshot).expect("serialize SyncSnapshotResponse");
        let decoded: SyncSnapshotResponse =
            test_json::from_str(&encoded).expect("deserialize SyncSnapshotResponse");
        assert_eq!(decoded, snapshot);

        let default_state = UserWorkspaceState::default();
        let state_json = test_json::to_string(&default_state).expect("serialize default state");
        assert!(!state_json.contains("discuss_thread_id"));
        assert!(!state_json.contains("issues_detail_id"));
        assert!(!state_json.contains("player_prefs"));
        let decoded_state: UserWorkspaceState =
            test_json::from_str(&state_json).expect("deserialize default state");
        assert_eq!(decoded_state, default_state);

        let upsert = UpsertDraftRequest {
            scope: "issue:new".to_string(),
            payload_json: "{\"title\":\"No audio\"}".to_string(),
            device_id: "dev_1".to_string(),
            device_label: "Living Room TV".to_string(),
        };
        let upsert_json = test_json::to_string(&upsert).expect("serialize UpsertDraftRequest");
        let upsert_rt: UpsertDraftRequest =
            test_json::from_str(&upsert_json).expect("deserialize UpsertDraftRequest");
        assert_eq!(upsert_rt, upsert);

        let query: DeleteDraftQuery =
            test_json::from_str("{}").expect("deserialize empty DeleteDraftQuery");
        assert_eq!(query, DeleteDraftQuery::default());
    }

    #[test]
    fn ws_client_sync_events_roundtrip() {
        let events = vec![
            WsClientEvent::DeviceHello {
                device_id: "dev_phone-9".to_string(),
                device_label: "iPhone 16".to_string(),
                form_factor: DeviceFormFactor::Phone,
                active_path: "/issues".to_string(),
                active_summary: "Issues".to_string(),
            },
            WsClientEvent::SyncWorkspace {
                patch: UpdateWorkspaceStateRequest {
                    device_id: "dev_phone-9".to_string(),
                    device_label: "iPhone 16".to_string(),
                    form_factor: DeviceFormFactor::Phone,
                    last_path: Some("/discuss/tv".to_string()),
                    last_activity_summary: Some("Discuss · TV Shows".to_string()),
                    theme: Some("dark".to_string()),
                    discuss_thread_id: Some(Some("t-99".to_string())),
                    issues_mine_only: Some(true),
                    follow_live_devices: Some(false),
                    client_seq: Some(17),
                    ..Default::default()
                },
            },
            WsClientEvent::SyncDraft {
                scope: "discuss:thread:t-99".to_string(),
                payload_json: "{\"body\":\"Halfway written\"}".to_string(),
                device_id: "dev_phone-9".to_string(),
                device_label: "iPhone 16".to_string(),
            },
            WsClientEvent::ClearDraft {
                scope: "discuss:thread:t-99".to_string(),
                device_id: "dev_phone-9".to_string(),
                device_label: "iPhone 16".to_string(),
            },
        ];

        for event in events {
            let encoded = test_json::to_string(&event).expect("serialize WsClientEvent");
            let decoded: WsClientEvent =
                test_json::from_str(&encoded).expect("deserialize WsClientEvent");
            assert_eq!(decoded, event);
        }

        let minimal_hello: WsClientEvent = test_json::from_str(
            r#"{"type":"device_hello","device_id":"dev_1","device_label":"Browser"}"#,
        )
        .expect("deserialize minimal DeviceHello");
        assert_eq!(
            minimal_hello,
            WsClientEvent::DeviceHello {
                device_id: "dev_1".to_string(),
                device_label: "Browser".to_string(),
                form_factor: DeviceFormFactor::Unknown,
                active_path: String::new(),
                active_summary: String::new(),
            }
        );

        // Older clients do not send `client_seq`; it must stay optional and omitted when unset.
        let legacy_patch: WsClientEvent = test_json::from_str(
            r#"{"type":"sync_workspace","patch":{"device_id":"dev_1","device_label":"Browser","theme":"dark"}}"#,
        )
        .expect("deserialize SyncWorkspace without client_seq");
        match legacy_patch {
            WsClientEvent::SyncWorkspace { patch } => {
                assert_eq!(patch.client_seq, None);
                assert_eq!(patch.theme.as_deref(), Some("dark"));
            }
            other => panic!("unexpected event: {other:?}"),
        }
        let encoded = test_json::to_string(&UpdateWorkspaceStateRequest::default())
            .expect("serialize default patch");
        assert!(
            !encoded.contains("client_seq"),
            "unset client_seq must be omitted: {encoded}"
        );
    }

    #[test]
    fn workspace_state_synced_origin_client_seq_is_optional() {
        let state_json =
            test_json::to_string(&UserWorkspaceState::default()).expect("serialize default state");
        let legacy = format!(
            r#"{{"type":"workspace_state_synced","state":{state_json},"origin_device_id":"dev_1","origin_device_label":"Browser"}}"#
        );
        let decoded: WsServerEvent =
            test_json::from_str(&legacy).expect("deserialize legacy WorkspaceStateSynced");
        assert_eq!(
            decoded,
            WsServerEvent::WorkspaceStateSynced {
                state: UserWorkspaceState::default(),
                origin_device_id: "dev_1".to_string(),
                origin_device_label: "Browser".to_string(),
                origin_client_seq: None,
            }
        );
        let encoded = test_json::to_string(&decoded).expect("serialize WorkspaceStateSynced");
        assert!(
            !encoded.contains("origin_client_seq"),
            "unset origin_client_seq must be omitted: {encoded}"
        );
    }

    #[test]
    fn ws_server_live_and_sync_events_roundtrip() {
        let user = sample_user();
        let issue = sample_issue("iss-1");
        let target_issue = sample_issue("iss-2");
        let counts = sample_counts();
        let snapshot = sample_snapshot();

        let events = vec![
            WsServerEvent::Ready {
                user: user.clone(),
                online: vec![user.clone()],
            },
            WsServerEvent::IssueCreated {
                issue: issue.clone(),
                counts: counts.clone(),
            },
            WsServerEvent::IssueUpdated {
                issue: issue.clone(),
                counts: counts.clone(),
            },
            WsServerEvent::IssueDeleted {
                id: "iss-1".to_string(),
                counts: counts.clone(),
            },
            WsServerEvent::IssueVoted {
                issue_id: "iss-1".to_string(),
                vote_count: 5,
                actor_id: "u-1".to_string(),
                actor_voted: true,
                counts: counts.clone(),
            },
            WsServerEvent::IssueCommentCreated {
                issue_id: "iss-1".to_string(),
                comment: IssueComment {
                    id: "cmt-1".to_string(),
                    issue_id: "iss-1".to_string(),
                    author: user.clone(),
                    body: "Switched release".to_string(),
                    is_status_note: true,
                    created_at: "2026-01-01T02:00:00Z".to_string(),
                },
                comment_count: 3,
            },
            WsServerEvent::IssueMerged {
                source: issue,
                target: target_issue,
                counts,
            },
            WsServerEvent::AnnouncementDismissed {
                id: "ann-1".to_string(),
            },
            WsServerEvent::SeerrStatusUpdated {
                seerr: SeerrStatus {
                    configured: true,
                    connected: true,
                    username: Some("alex".to_string()),
                    email: Some("alex@example.com".to_string()),
                    demo_mode: false,
                    proxy_url: "/requests".to_string(),
                    public_url: Some("https://seerr.example.com".to_string()),
                    last_error: None,
                },
            },
            WsServerEvent::RequestsUpdated {
                media_type: Some(RequestMediaKind::Movie),
                tmdb_id: Some(693134),
                request_id: Some(42),
            },
            WsServerEvent::SyncSnapshot {
                snapshot: snapshot.clone(),
            },
            WsServerEvent::WorkspaceStateSynced {
                state: snapshot.state.clone(),
                origin_device_id: "dev_macbook-1".to_string(),
                origin_device_label: "MacBook Pro".to_string(),
                origin_client_seq: Some(17),
            },
            WsServerEvent::WorkspaceStateSynced {
                state: snapshot.state.clone(),
                origin_device_id: "dev_macbook-1".to_string(),
                origin_device_label: "MacBook Pro".to_string(),
                origin_client_seq: None,
            },
            WsServerEvent::DraftSynced {
                draft: snapshot.drafts[0].clone(),
            },
            WsServerEvent::DraftCleared {
                scope: "discuss:channel:movies".to_string(),
                origin_device_id: "dev_macbook-1".to_string(),
                origin_device_label: "MacBook Pro".to_string(),
                revision: 6,
            },
            WsServerEvent::DevicesUpdated {
                devices: snapshot.devices,
            },
            WsServerEvent::NotificationPrefsUpdated {
                prefs: NotificationPrefs {
                    mention: true,
                    thread_reply: false,
                    issue_status: true,
                    issue_comment: false,
                    seerr_available: true,
                },
            },
            WsServerEvent::ChannelsUpdated {
                channels: vec![ChannelSummary {
                    slug: "tv".to_string(),
                    name: "TV Shows".to_string(),
                    description: "Series talk".to_string(),
                    icon: "tv".to_string(),
                    sort_order: 1,
                    message_count: 10,
                    thread_count: 2,
                    last_message_at: Some("2026-01-01T00:00:00Z".to_string()),
                    unread_count: 0,
                    last_read_message_id: None,
                    archived_at: None,
                    created_by: None,
                }],
            },
        ];

        for event in events {
            let encoded = test_json::to_string(&event).expect("serialize WsServerEvent");
            let decoded: WsServerEvent =
                test_json::from_str(&encoded).expect("deserialize WsServerEvent");
            assert_eq!(decoded, event);
        }
    }

    #[test]
    fn channel_slug_icon_and_dto_helpers() {
        assert!(is_valid_channel_slug("tv"));
        assert!(is_valid_channel_slug("live-tv"));
        assert!(is_valid_channel_slug("sci-fi-2"));
        assert!(!is_valid_channel_slug(""));
        assert!(!is_valid_channel_slug("-bad"));
        assert!(!is_valid_channel_slug("bad-"));
        assert!(!is_valid_channel_slug("bad--slug"));
        assert!(!is_valid_channel_slug("BadUpper"));
        assert!(!is_valid_channel_slug("bad_under"));

        assert_eq!(slugify_channel_name("  Sci-Fi & Anime! "), "sci-fi-anime");
        assert_eq!(slugify_channel_name("4K Releases"), "4k-releases");
        assert_eq!(slugify_channel_name("!!!"), "channel");

        assert!(is_valid_channel_icon("tv"));
        assert!(is_valid_channel_icon("film"));
        assert!(is_valid_channel_icon("sparkles"));
        assert!(!is_valid_channel_icon("nonexistent-icon"));
    }

    #[test]
    fn debug_impls_redact_passwords() {
        let delete_req = DeleteAccountDataRequest {
            confirm_username: "alex".to_string(),
            password: "super-secret-delete-pw".to_string(),
        };
        let delete_dbg = format!("{delete_req:?}");
        assert!(!delete_dbg.contains("super-secret-delete-pw"));
        assert!(delete_dbg.contains("[REDACTED]"));

        let apply_req = ApplyUpdateRequest {
            target_tag: "v1.2.3".to_string(),
            expected_current_version: "1.2.2".to_string(),
            allow_schema_restore: false,
            acknowledge_data_loss_since: None,
            password: Some("super-secret-apply-pw".to_string()),
        };
        let apply_dbg = format!("{apply_req:?}");
        assert!(!apply_dbg.contains("super-secret-apply-pw"));
        assert!(apply_dbg.contains("[REDACTED]"));

        let apply_none = ApplyUpdateRequest {
            password: None,
            ..apply_req
        };
        assert!(!format!("{apply_none:?}").contains("[REDACTED]"));

        let rollback_req = RollbackUpdateRequest {
            expected_current_version: "1.2.3".to_string(),
            restore_snapshot: false,
            password: Some("super-secret-rollback-pw".to_string()),
        };
        let rollback_dbg = format!("{rollback_req:?}");
        assert!(!rollback_dbg.contains("super-secret-rollback-pw"));
        assert!(rollback_dbg.contains("[REDACTED]"));

        let rollback_none = RollbackUpdateRequest {
            password: None,
            ..rollback_req
        };
        assert!(!format!("{rollback_none:?}").contains("[REDACTED]"));
    }

    #[test]
    fn workspace_state_double_option_deserialization() {
        let absent: UpdateWorkspaceStateRequest =
            test_json::from_str(r#"{"device_id":"d1","device_label":"Desk"}"#)
                .expect("deserialize absent double options");
        assert_eq!(absent.discuss_thread_id, None);
        assert_eq!(absent.issues_detail_id, None);

        let cleared: UpdateWorkspaceStateRequest = test_json::from_str(concat!(
            r#"{"device_id":"d1","device_label":"Desk","#,
            r#""discuss_thread_id":null,"issues_detail_id":null}"#,
        ))
        .expect("deserialize explicit null double options");
        assert_eq!(cleared.discuss_thread_id, Some(None));
        assert_eq!(cleared.issues_detail_id, Some(None));

        let set: UpdateWorkspaceStateRequest = test_json::from_str(concat!(
            r#"{"device_id":"d1","device_label":"Desk","#,
            r#""discuss_thread_id":"t-99","issues_detail_id":"t-99"}"#,
        ))
        .expect("deserialize populated double options");
        assert_eq!(set.discuss_thread_id, Some(Some("t-99".to_string())));
        assert_eq!(set.issues_detail_id, Some(Some("t-99".to_string())));
    }

    #[test]
    fn workspace_state_player_prefs_backward_compatible_deserialization() {
        // Legacy workspace state payload without `player_prefs` deserializes with `None`.
        let legacy_state: UserWorkspaceState = test_json::from_str(
            r#"{
                "revision": 3,
                "last_path": "/watch/movie-1",
                "last_activity_summary": "Watching · Dune",
                "last_device_id": "dev-1",
                "last_device_label": "Desktop",
                "theme": "dark",
                "text_size": "normal",
                "home_search_query": "",
                "home_search_kind": "",
                "discuss_channel": "tv",
                "issues_status_filter": "",
                "issues_media_filter": "",
                "issues_platform_filter": "",
                "issues_sort": "newest",
                "issues_mine_only": false,
                "issues_search_query": "",
                "follow_live_devices": true,
                "updated_at": "2026-12-12T00:00:00Z"
            }"#,
        )
        .expect("deserialize legacy UserWorkspaceState");
        assert_eq!(legacy_state.player_prefs, None);
        assert_eq!(legacy_state.last_activity_summary, "Watching · Dune");

        // Partial `player_prefs` in patch fills missing fields with defaults.
        let partial_req: UpdateWorkspaceStateRequest = test_json::from_str(
            r#"{
                "device_id": "dev-1",
                "device_label": "Desktop",
                "player_prefs": {
                    "skip_back_secs": 15,
                    "subtitle_appearance": {"color": "cyan"}
                }
            }"#,
        )
        .expect("deserialize partial player_prefs patch");
        let prefs = partial_req.player_prefs.expect("player_prefs present");
        assert_eq!(prefs.skip_back_secs, 15);
        assert_eq!(prefs.skip_forward_secs, DEFAULT_PLAYER_SKIP_FORWARD_SECS);
        assert_eq!(prefs.subtitle_appearance.color, SubtitleColor::Cyan);
        assert_eq!(prefs.subtitle_appearance.size, SubtitleSize::Normal);
        assert_eq!(prefs.autoplay_next, None);

        // Absent `player_prefs` in patch deserializes as `None`.
        let absent_req: UpdateWorkspaceStateRequest =
            test_json::from_str(r#"{"device_id":"dev-1","device_label":"Desktop"}"#)
                .expect("deserialize absent player_prefs patch");
        assert_eq!(absent_req.player_prefs, None);
    }
}
