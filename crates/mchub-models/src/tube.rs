//! Shared data transfer objects, preference schemas, and validators for McHub's
//! native self-contained Rust YouTube frontend & engine (`/api/hub/tube/*`).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const TUBE_MAX_SUBSCRIPTIONS: usize = 2_000;
pub const TUBE_MAX_HISTORY_ITEMS: usize = 20_000;
pub const TUBE_MAX_BLOCKED_CHANNELS: usize = 1_000;
pub const TUBE_MAX_KEYWORD_FILTERS: usize = 200;
pub const TUBE_MAX_REGEX_FILTERS: usize = 50;
pub const TUBE_MAX_REGEX_CHARS: usize = 200;
pub const TUBE_MAX_PREFS_BYTES: usize = 32 * 1024;
pub const TUBE_MAX_PLAYLIST_TITLE_CHARS: usize = 120;
pub const TUBE_MAX_PLAYLIST_DESC_CHARS: usize = 500;
pub const TUBE_MAX_GROUP_NAME_CHARS: usize = 60;
pub const TUBE_MAX_IMPORT_BATCH_ITEMS: usize = 1_000;
/// Channels one pending import review can hold (a Takeout file can far exceed
/// [`TUBE_MAX_SUBSCRIPTIONS`]; the review is where it gets cut down).
pub const TUBE_MAX_IMPORT_REVIEW_CHANNELS: usize = 10_000;
pub const TUBE_PARTY_CODE_LEN: usize = 6;

pub const SPONSORBLOCK_CATEGORIES: [&str; 10] = [
    "sponsor",
    "selfpromo",
    "interaction",
    "intro",
    "outro",
    "preview",
    "music_offtopic",
    "filler",
    "poi_highlight",
    "exclusive_access",
];

pub fn is_valid_yt_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn is_valid_yt_channel_id(id: &str) -> bool {
    id.len() == 24
        && id.starts_with("UC")
        && id[2..]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn is_valid_yt_playlist_id(id: &str) -> bool {
    (10..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn is_valid_yt_handle(raw: &str) -> bool {
    let Some(rest) = raw.strip_prefix('@') else {
        return false;
    };
    (3..=60).contains(&rest.len())
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

pub fn is_safe_tube_party_code(code: &str) -> bool {
    code.len() == TUBE_PARTY_CODE_LEN
        && code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeStatus {
    /// Server-wide feature enabled flag (`TUBE_ENABLED`).
    #[serde(default)]
    pub enabled: bool,
    /// Per-user access flag (`users.tube_enabled`, default true).
    #[serde(default)]
    pub allowed: bool,
    /// True when serving built-in demo YouTube fixtures.
    #[serde(default)]
    pub demo_mode: bool,
    /// Configured quality cap (`0` = Auto / uncapped).
    #[serde(default)]
    pub max_height: u16,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeAccessUpdateRequest {
    pub enabled: bool,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum TubeVideoKind {
    #[default]
    Video,
    Short,
    Live,
    Upcoming,
    #[serde(other)]
    Unknown,
}

impl TubeVideoKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Short => "short",
            Self::Live => "live",
            Self::Upcoming => "upcoming",
            Self::Unknown => "video",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "short" | "shorts" => Self::Short,
            "live" => Self::Live,
            "upcoming" | "premiere" => Self::Upcoming,
            _ => Self::Video,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct TubeVideoSummary {
    pub video_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dearrow_title: Option<String>,
    pub channel_id: String,
    pub channel_name: String,
    #[serde(default)]
    pub channel_verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_avatar_url: Option<String>,
    pub thumbnail_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dearrow_thumbnail_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub views: Option<u64>,
    #[serde(default)]
    pub kind: TubeVideoKind,
    #[serde(default)]
    pub is_members_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watched_secs: Option<f64>,
    #[serde(default)]
    pub completed: bool,
    /// The community title and thumbnail are still being looked up. Ask
    /// `GET /api/hub/tube/branding` for them once.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub branding_pending: bool,
}

/// `GET /api/hub/tube/branding?ids=`: what was still pending when a list was sent.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeBrandingResponse {
    /// Only videos the community changed something about.
    #[serde(default)]
    pub items: Vec<TubeBranding>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeBranding {
    pub video_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail_url: Option<String>,
    /// `title` matches one of the viewer's keyword or regex filters.
    #[serde(default)]
    pub filtered: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeChannelSummary {
    pub channel_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    #[serde(default)]
    pub verified: bool,
    /// YouTube marks this as an official artist channel (music-note badge).
    #[serde(default)]
    pub is_artist: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscriber_count_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_snippet: Option<String>,
    #[serde(default)]
    pub subscribed: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct TubeChannelDetail {
    pub channel: TubeChannelSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banner_url: Option<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub tab: String,
    #[serde(default)]
    pub videos: Vec<TubeVideoSummary>,
    #[serde(default)]
    pub playlists: Vec<TubeRemotePlaylistSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TubeChapter {
    pub title: String,
    pub start_secs: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail_url: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeCaptionTrack {
    pub lang: String,
    pub label: String,
    #[serde(default)]
    pub is_auto: bool,
    pub vtt_url: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TubeStoryboardSpec {
    pub frame_width: u32,
    pub frame_height: u32,
    pub cols: u32,
    pub rows: u32,
    pub interval_secs: f64,
    #[serde(default)]
    pub sheet_urls: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeAudioTrackOption {
    pub id: String,
    pub lang: String,
    pub label: String,
    #[serde(default)]
    pub is_original: bool,
    #[serde(default)]
    pub is_drc: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeQualityOption {
    pub height: u16,
    pub fps: u16,
    pub codec: String,
    pub label: String,
    /// Enhanced-bitrate YouTube Premium rendition (`1080p Premium`, `1080p60 Premium`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_premium: bool,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SponsorAction {
    AutoSkip,
    #[default]
    ManualPrompt,
    Mute,
    ShowOnly,
    Off,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SponsorSegment {
    pub uuid: String,
    pub category: String,
    pub action_type: String,
    pub start_secs: f64,
    pub end_secs: f64,
    #[serde(default)]
    pub video_duration: f64,
    #[serde(default)]
    pub votes: i64,
    #[serde(default)]
    pub locked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SponsorVoteRequest {
    pub uuid: String,
    /// `1` = upvote, `0` = downvote, `20` = undo.
    pub vote_type: i32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SponsorSubmitRequest {
    pub video_id: String,
    pub start_secs: f64,
    pub end_secs: f64,
    pub category: String,
    #[serde(default = "default_skip_action_type")]
    pub action_type: String,
    pub video_duration: f64,
}

fn default_skip_action_type() -> String {
    "skip".to_string()
}

/// What the player needs to know about a broadcast.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct TubeLiveInfo {
    /// Still being broadcast. `false`: it ended and its recording is being served.
    #[serde(default)]
    pub on_air: bool,
    /// The viewer may rewind.
    #[serde(default)]
    pub dvr: bool,
    /// How far back the viewer may rewind, in seconds.
    #[serde(default)]
    pub window_secs: f64,
    /// Length of one upstream segment, in seconds.
    #[serde(default)]
    pub segment_secs: f64,
    /// How far behind the broadcast playback normally sits, in seconds.
    #[serde(default)]
    pub latency_secs: f64,
    /// When the broadcast started (RFC 3339).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct TubeWatchResponse {
    pub video: TubeVideoSummary,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub like_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dislike_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload_date: Option<String>,
    #[serde(default)]
    pub is_live: bool,
    #[serde(default)]
    pub is_made_for_kids: bool,
    #[serde(default)]
    pub client_used: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mpd_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hls_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progressive_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_only_url: Option<String>,
    pub expires_at: String,
    #[serde(default)]
    pub audio_tracks: Vec<TubeAudioTrackOption>,
    #[serde(default)]
    pub qualities: Vec<TubeQualityOption>,
    #[serde(default)]
    pub chapters: Vec<TubeChapter>,
    #[serde(default)]
    pub captions: Vec<TubeCaptionTrack>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storyboard: Option<TubeStoryboardSpec>,
    #[serde(default)]
    pub sponsor_segments: Vec<SponsorSegment>,
    #[serde(default)]
    pub ssai_suspected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_secs: Option<f64>,
    #[serde(default)]
    pub related: Vec<TubeVideoSummary>,
    #[serde(default)]
    pub subscribed: bool,
    #[serde(default)]
    pub in_watch_later: bool,
    #[serde(default)]
    pub liked: bool,
    #[serde(default)]
    pub playlist_ids: Vec<String>,
    /// The `related` video to autoplay next, chosen for this viewer. Absent until their picks
    /// have foreseen their choices better than YouTube's own order, which the client uses until
    /// then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub up_next_id: Option<String>,
    /// Set for broadcasts that are on air or just ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live: Option<TubeLiveInfo>,
    /// Only what playback needs. The rest of the page (related videos, counts, playlists)
    /// follows from `GET /watch/{id}`. Always set by `GET /play/{id}`; set by `/watch` when
    /// YouTube did not deliver the rest, in which case asking again later tries again.
    #[serde(default)]
    pub partial: bool,
    /// What the community has to say about this video (sponsor segments, title and thumbnail,
    /// dislikes) was still being looked up. `GET /segments/{id}` has it a moment later.
    #[serde(default)]
    pub extras_pending: bool,
}

/// `GET /segments/{id}`: what the community has to say about a video, as far as the viewer's
/// preferences ask for it.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct TubeSegmentsResponse {
    pub video_id: String,
    #[serde(default)]
    pub segments: Vec<SponsorSegment>,
    /// SponsorBlock did not answer, so `segments` says nothing. Asking again later may help.
    #[serde(default)]
    pub segments_missing: bool,
    #[serde(default)]
    pub ssai_suspected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dislike_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dearrow_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dearrow_thumbnail_url: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeComment {
    pub id: String,
    pub author: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_channel_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_avatar_url: Option<String>,
    #[serde(default)]
    pub is_channel_owner: bool,
    #[serde(default)]
    pub is_pinned: bool,
    #[serde(default)]
    pub is_hearted: bool,
    pub text: String,
    #[serde(default)]
    pub published_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub like_count_text: Option<String>,
    #[serde(default)]
    pub reply_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replies_cursor: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeCommentsResponse {
    pub video_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_count_text: Option<String>,
    #[serde(default)]
    pub comments: Vec<TubeComment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeRemotePlaylistSummary {
    pub playlist_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_count: Option<u64>,
    #[serde(default)]
    pub saved: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "item_type", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum TubeSearchItem {
    Video(TubeVideoSummary),
    Channel(TubeChannelSummary),
    Playlist(TubeRemotePlaylistSummary),
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct TubeSearchResponse {
    pub query: String,
    #[serde(default)]
    pub filter: String,
    #[serde(default)]
    pub items: Vec<TubeSearchItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(default)]
    pub filtered_out: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeSuggestionsResponse {
    pub query: String,
    #[serde(default)]
    pub suggestions: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeResolveResponse {
    pub target_path: String,
    pub kind: String,
    pub id: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeFeedHealth {
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub rss_breaker_open: bool,
    #[serde(default)]
    pub stale_channels: usize,
    #[serde(default)]
    pub total_channels: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_poll_at: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct TubeFeedResponse {
    #[serde(default)]
    pub items: Vec<TubeVideoSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(default)]
    pub health: TubeFeedHealth,
    #[serde(default)]
    pub filtered_out: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeSubscriptionItem {
    pub channel_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    #[serde(default)]
    pub verified: bool,
    #[serde(default)]
    pub notify: bool,
    #[serde(default)]
    pub group_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_upload_at: Option<String>,
    pub subscribed_at: String,
}

impl TubeSubscriptionItem {
    /// Human-readable label: trimmed non-empty `name`, else trimmed non-empty `handle`, else
    /// `channel_id`. Used for consistent sorting and UI labels.
    pub fn display_name(&self) -> &str {
        let name = self.name.trim();
        if !name.is_empty() {
            return name;
        }
        if let Some(handle) = self
            .handle
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
        {
            return handle;
        }
        self.channel_id.as_str()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeSubscriptionSnapshot {
    #[serde(default)]
    pub items: Vec<TubeSubscriptionItem>,
    #[serde(default)]
    pub groups: Vec<TubeChannelGroup>,
    #[serde(default)]
    pub total: usize,
    #[serde(default)]
    pub limit: usize,
    #[serde(default)]
    pub enrichment_degraded: bool,
    #[serde(default)]
    pub generated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TubeSubscriptionBulkAction {
    Unsubscribe,
    AddToGroup { group_id: String },
    RemoveFromGroup { group_id: String },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeSubscriptionBulkRequest {
    pub action: TubeSubscriptionBulkAction,
    #[serde(default)]
    pub channel_ids: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeSubscriptionBulkResult {
    #[serde(default)]
    pub affected: usize,
    #[serde(default)]
    pub missing: usize,
    #[serde(default)]
    pub removed: Vec<TubeSubscriptionItem>,
    #[serde(default)]
    pub groups: Vec<TubeChannelGroup>,
    #[serde(default)]
    pub total: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeDeleteAllSubscriptionsResult {
    #[serde(default)]
    pub removed: Vec<TubeSubscriptionItem>,
    #[serde(default)]
    pub groups_deleted: usize,
    #[serde(default)]
    pub groups: Vec<TubeChannelGroup>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeSubscriptionRestoreRequest {
    #[serde(default)]
    pub items: Vec<TubeSubscriptionItem>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeSubscriptionRestoreResult {
    #[serde(default)]
    pub imported: usize,
    #[serde(default)]
    pub skipped: usize,
    #[serde(default)]
    pub total_count: usize,
    #[serde(default)]
    pub groups: Vec<TubeChannelGroup>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeSubscribeRequest {
    pub channel_id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub handle: Option<String>,
    #[serde(default)]
    pub avatar_url: Option<String>,
    #[serde(default)]
    pub verified: Option<bool>,
    #[serde(default)]
    pub notify: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeChannelGroup {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub sort_order: i32,
    #[serde(default)]
    pub channel_ids: Vec<String>,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeChannelGroupRequest {
    pub name: String,
    #[serde(default)]
    pub channel_ids: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TubeWatchHistoryItem {
    pub video_id: String,
    pub title: String,
    pub channel_id: String,
    pub channel_name: String,
    pub thumbnail_url: String,
    pub position_secs: f64,
    pub duration_secs: f64,
    #[serde(default)]
    pub completed: bool,
    pub watched_at: String,
    #[serde(default)]
    pub updated_by_device_id: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct TubeHistoryResponse {
    #[serde(default)]
    pub items: Vec<TubeWatchHistoryItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(default)]
    pub paused: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TubeProgressRequest {
    pub video_id: String,
    pub position_secs: f64,
    pub duration_secs: f64,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub channel_id: Option<String>,
    #[serde(default)]
    pub channel_name: Option<String>,
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub completed: Option<bool>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum TubePlaylistKind {
    #[default]
    User,
    WatchLater,
    Liked,
    #[serde(other)]
    Unknown,
}

impl TubePlaylistKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::WatchLater => "watch_later",
            Self::Liked => "liked",
            Self::Unknown => "user",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "watch_later" => Self::WatchLater,
            "liked" => Self::Liked,
            _ => Self::User,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubePlaylistSummary {
    pub id: String,
    pub kind: TubePlaylistKind,
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub item_count: i64,
    pub revision: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_video_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_thumbnail_url: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubePlaylistItem {
    pub video_id: String,
    pub sort_key: i64,
    pub title: String,
    pub channel_id: String,
    pub channel_name: String,
    pub thumbnail_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<u64>,
    pub added_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubePlaylistDetail {
    pub playlist: TubePlaylistSummary,
    #[serde(default)]
    pub items: Vec<TubePlaylistItem>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeCreatePlaylistRequest {
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeUpdatePlaylistRequest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubePlaylistItemAddRequest {
    pub video_id: String,
    pub title: String,
    pub channel_id: String,
    pub channel_name: String,
    #[serde(default)]
    pub duration_secs: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubePlaylistItemReorderRequest {
    pub video_id: String,
    pub new_index: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct TubeRemotePlaylistDetail {
    pub playlist: TubeRemotePlaylistSummary,
    #[serde(default)]
    pub items: Vec<TubeVideoSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TubeQualityPref {
    #[default]
    Auto,
    MaxHeight(u16),
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TubeCodecPref {
    #[default]
    Auto,
    H264,
    Vp9,
    Av1,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TubeWatchedMode {
    #[default]
    Show,
    Dim,
    Hide,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TubeLayoutMode {
    #[default]
    Grid,
    List,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TubeSponsorBlockPrefs {
    pub enabled: bool,
    pub categories: BTreeMap<String, SponsorAction>,
    pub min_segment_secs: f64,
    pub undo_toast: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
}

impl Default for TubeSponsorBlockPrefs {
    fn default() -> Self {
        let mut categories = BTreeMap::new();
        categories.insert("sponsor".to_string(), SponsorAction::AutoSkip);
        categories.insert("selfpromo".to_string(), SponsorAction::ShowOnly);
        categories.insert("interaction".to_string(), SponsorAction::ShowOnly);
        categories.insert("exclusive_access".to_string(), SponsorAction::ShowOnly);
        categories.insert("intro".to_string(), SponsorAction::ManualPrompt);
        categories.insert("outro".to_string(), SponsorAction::ManualPrompt);
        categories.insert("preview".to_string(), SponsorAction::ManualPrompt);
        categories.insert("filler".to_string(), SponsorAction::ManualPrompt);
        categories.insert("poi_highlight".to_string(), SponsorAction::ShowOnly);
        categories.insert("music_offtopic".to_string(), SponsorAction::Off);
        Self {
            enabled: true,
            categories,
            min_segment_secs: 1.0,
            undo_toast: true,
            user_id: None,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TubeFilterPrefs {
    pub hide_shorts: bool,
    pub hide_live: bool,
    pub hide_upcoming: bool,
    pub hide_members_only: bool,
    pub watched: TubeWatchedMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_secs: Option<u64>,
    #[serde(default)]
    pub blocked_channels: Vec<String>,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub regex: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TubeDeArrowPrefs {
    pub titles: bool,
    pub thumbnails: bool,
    pub return_dislikes: bool,
}

impl Default for TubeDeArrowPrefs {
    fn default() -> Self {
        Self {
            titles: false,
            thumbnails: false,
            return_dislikes: true,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TubePrefs {
    pub version: u32,
    pub autoplay: bool,
    pub quality: TubeQualityPref,
    pub codec: TubeCodecPref,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_lang: Option<String>,
    pub captions_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captions_lang: Option<String>,
    pub captions_allow_auto: bool,
    pub resume_enabled: bool,
    pub history_paused: bool,
    /// Learn this person's taste for "For you" and autoplay. Off: nothing is recorded or used.
    pub personalize: bool,
    pub sponsorblock: TubeSponsorBlockPrefs,
    pub filters: TubeFilterPrefs,
    pub dearrow: TubeDeArrowPrefs,
    pub layout: TubeLayoutMode,
}

impl Default for TubePrefs {
    fn default() -> Self {
        Self {
            version: 1,
            autoplay: true,
            quality: TubeQualityPref::Auto,
            codec: TubeCodecPref::Auto,
            audio_lang: None,
            captions_enabled: false,
            captions_lang: None,
            captions_allow_auto: true,
            resume_enabled: true,
            history_paused: false,
            personalize: true,
            sponsorblock: TubeSponsorBlockPrefs::default(),
            filters: TubeFilterPrefs::default(),
            dearrow: TubeDeArrowPrefs::default(),
            layout: TubeLayoutMode::Grid,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct TubePrefsEnvelope {
    pub prefs: TubePrefs,
    pub revision: i64,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeImportChannelEntry {
    pub channel_id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub handle: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeImportSubscriptionsRequest {
    pub channels: Vec<TubeImportChannelEntry>,
    #[serde(default)]
    pub batch_index: usize,
    #[serde(default = "default_one")]
    pub total_batches: usize,
}

fn default_one() -> usize {
    1
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeImportHistoryEntry {
    pub video_id: String,
    pub title: String,
    #[serde(default)]
    pub channel_id: Option<String>,
    #[serde(default)]
    pub channel_name: Option<String>,
    pub watched_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeImportHistoryRequest {
    pub items: Vec<TubeImportHistoryEntry>,
    #[serde(default)]
    pub batch_index: usize,
    #[serde(default = "default_one")]
    pub total_batches: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeImportResult {
    pub imported: usize,
    pub skipped: usize,
    pub total_count: usize,
}

// ---------------------------------------------------------------------------
// Personal recommendations ("For you")
// ---------------------------------------------------------------------------

/// Largest accepted `POST /for-you/signals` batch.
pub const TUBE_MAX_SIGNALS_PER_BATCH: usize = 100;

/// Why a video is in "For you". The page turns this into one short line.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TubeForYouReason {
    /// Related to a video this person watched or liked.
    SimilarTo { title: String },
    /// From a channel they are subscribed to.
    Subscribed,
    /// From a channel they are not subscribed to but keep watching.
    WatchedChannel,
    /// From a channel they have never watched: a deliberate try.
    SomethingNew,
    #[default]
    #[serde(other)]
    Other,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct TubeForYouItem {
    pub video: TubeVideoSummary,
    #[serde(default)]
    pub reason: TubeForYouReason,
}

/// How far along the learning is for one person.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TubeTasteStage {
    /// The person turned learning off.
    Off,
    /// Watch history is paused, so nothing new is learned.
    Paused,
    /// The person's own weights predict their choices better than the standard ones.
    Personal,
    /// Not there yet: ranking uses their history with the standard weights.
    #[default]
    #[serde(other)]
    Starting,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct TubeForYouResponse {
    #[serde(default)]
    pub items: Vec<TubeForYouItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(default)]
    pub stage: TubeTasteStage,
}

/// Videos several people on this server finished. Carries no names and no counts.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct TubePopularResponse {
    #[serde(default)]
    pub items: Vec<TubeVideoSummary>,
}

/// What McHub has learned about one person, shown in their own settings only.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeTasteStatus {
    #[serde(default)]
    pub stage: TubeTasteStage,
    /// Videos currently used as examples.
    #[serde(default)]
    pub examples: usize,
    /// True once autoplay picks have beaten YouTube's own order.
    #[serde(default)]
    pub up_next: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TubeSignalKind {
    /// The card was on screen long enough to be seen.
    Shown,
    NotInterested,
    /// Takes back `NotInterested`.
    UndoNotInterested,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeSignal {
    pub video_id: String,
    pub kind: TubeSignalKind,
    /// `Shown` in the related list of this video. Absent: on the "For you" page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub beside: Option<String>,
    /// Its place in that list, counted from 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<u16>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeSignalsRequest {
    pub signals: Vec<TubeSignal>,
}

// ---------------------------------------------------------------------------
// Subscription import review
// ---------------------------------------------------------------------------

/// True for the channels YouTube Music generates automatically (`"Example Artist - Topic"`).
pub fn is_yt_topic_channel_name(name: &str) -> bool {
    name.trim_end()
        .strip_suffix(" - Topic")
        .is_some_and(|artist| !artist.trim().is_empty())
}

/// How a channel in an import review was classified. Each kind is one group on the review page.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum TubeImportKind {
    /// Auto-generated YouTube Music channel (see [`is_yt_topic_channel_name`]).
    Topic,
    /// Official artist channel.
    Artist,
    /// Looked up and neither of the above.
    Other,
    /// YouTube no longer has this channel. Never importable.
    Unavailable,
    /// Not looked up yet, or the lookup kept failing.
    #[default]
    #[serde(other)]
    Unchecked,
}

/// Whether each group is ticked. Applies to every channel without its own override.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TubeImportGroupDefaults {
    pub topic: bool,
    pub artist: bool,
    pub other: bool,
    pub unchecked: bool,
}

impl Default for TubeImportGroupDefaults {
    fn default() -> Self {
        Self {
            topic: false,
            artist: false,
            other: true,
            unchecked: false,
        }
    }
}

impl TubeImportGroupDefaults {
    pub fn get(&self, kind: TubeImportKind) -> bool {
        match kind {
            TubeImportKind::Topic => self.topic,
            TubeImportKind::Artist => self.artist,
            TubeImportKind::Other => self.other,
            TubeImportKind::Unchecked => self.unchecked,
            TubeImportKind::Unavailable => false,
        }
    }

    /// Sets a group's tick. Returns `false` (and changes nothing) for `Unavailable`.
    pub fn set(&mut self, kind: TubeImportKind, selected: bool) -> bool {
        match kind {
            TubeImportKind::Topic => self.topic = selected,
            TubeImportKind::Artist => self.artist = selected,
            TubeImportKind::Other => self.other = selected,
            TubeImportKind::Unchecked => self.unchecked = selected,
            TubeImportKind::Unavailable => return false,
        }
        true
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeImportReviewItem {
    pub channel_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    #[serde(default)]
    pub kind: TubeImportKind,
    /// The user's own tick for this channel; `None` follows the group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<bool>,
}

impl TubeImportReviewItem {
    /// Effective tick: the channel's own override, else its group's default.
    pub fn is_selected(&self, defaults: &TubeImportGroupDefaults) -> bool {
        self.kind != TubeImportKind::Unavailable
            && self.selected.unwrap_or_else(|| defaults.get(self.kind))
    }
}

/// `GET /import/review/status`: everything a "review in progress" link needs, without the list.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TubeImportReviewStatus {
    /// `false` when there is no pending review (every other field is then zero).
    pub active: bool,
    /// Channels still listed in the review (already-subscribed ones are not).
    pub channels: usize,
    /// Channels that need a lookup, including any imported since the review started.
    pub to_check: usize,
    /// How many of `to_check` are done (classified, or given up on after repeated failures).
    pub checked: usize,
    /// Lookups are waiting for YouTube to stop rate-limiting McHub.
    pub check_paused: bool,
}

/// A user's pending subscription import (at most one per user).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TubeImportReview {
    /// Changes whenever a new file replaces the review; echoed by every mutation.
    pub review_id: String,
    pub created_at: String,
    /// In file order, without channels the user is already subscribed to.
    pub items: Vec<TubeImportReviewItem>,
    pub defaults: TubeImportGroupDefaults,
    pub already_subscribed: usize,
    /// Current subscriptions and the cap ([`TUBE_MAX_SUBSCRIPTIONS`]).
    pub subscribed_total: usize,
    pub limit: usize,
    pub status: TubeImportReviewStatus,
}

/// `GET /import/review`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeImportReviewResponse {
    #[serde(default)]
    pub review: Option<TubeImportReview>,
}

/// `PUT /import/review`: starts a review, replacing any pending one.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeImportReviewCreateRequest {
    pub channels: Vec<TubeImportChannelEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TubeImportSelection {
    /// Ticks or unticks a whole group and drops the overrides inside it.
    Group {
        kind: TubeImportKind,
        selected: bool,
    },
    /// Ticks or unticks individual channels.
    Channels {
        channel_ids: Vec<String>,
        selected: bool,
    },
}

/// `POST /import/review/selection`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeImportReviewSelectionRequest {
    pub review_id: String,
    pub selection: TubeImportSelection,
}

/// `POST /import/review/commit`. Carries the exact channels the user saw ticked, so lookups
/// finishing in the background can never change what gets imported.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeImportReviewCommitRequest {
    pub review_id: String,
    pub channel_ids: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TubeImportReviewCommitResult {
    pub imported: usize,
    pub subscribed_total: usize,
    /// `true` when nothing was left to look up, so the review was closed.
    pub finished: bool,
    /// Lookups still outstanding when `finished` is `false`.
    pub still_checking: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TubeExportPayload {
    pub exported_at: String,
    pub version: u32,
    #[serde(default)]
    pub subscriptions: Vec<TubeSubscriptionItem>,
    #[serde(default)]
    pub groups: Vec<TubeChannelGroup>,
    #[serde(default)]
    pub playlists: Vec<TubePlaylistDetail>,
    #[serde(default)]
    pub history: Vec<TubeWatchHistoryItem>,
    #[serde(default)]
    pub prefs: TubePrefs,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubePartyParticipant {
    pub user_id: String,
    pub username: String,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    #[serde(default)]
    pub is_host: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TubePartyRoomState {
    pub code: String,
    pub host_user_id: String,
    pub video_id: String,
    pub video_title: String,
    #[serde(default)]
    pub channel_name: String,
    #[serde(default)]
    pub is_paused: bool,
    #[serde(default)]
    pub position_secs: f64,
    #[serde(default = "default_playback_rate")]
    pub playback_rate: f64,
    #[serde(default)]
    pub shared_controls: bool,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub updated_at_ms: i64,
    #[serde(default)]
    pub participants: Vec<TubePartyParticipant>,
}

fn default_playback_rate() -> f64 {
    1.0
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TubePartyCreateRequest {
    pub video_id: String,
    #[serde(default)]
    pub video_title: Option<String>,
    #[serde(default)]
    pub channel_name: Option<String>,
    #[serde(default)]
    pub position_secs: Option<f64>,
    #[serde(default)]
    pub shared_controls: Option<bool>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TubePartyControlAction {
    #[default]
    Play,
    Pause,
    Seek,
    ChangeVideo,
    SetRate,
    ToggleSharedControls,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TubePartyControlRequest {
    pub action: TubePartyControlAction,
    #[serde(default)]
    pub position_secs: Option<f64>,
    #[serde(default)]
    pub playback_rate: Option<f64>,
    #[serde(default)]
    pub video_id: Option<String>,
    #[serde(default)]
    pub video_title: Option<String>,
    #[serde(default)]
    pub channel_name: Option<String>,
    #[serde(default)]
    pub shared_controls: Option<bool>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TubeArchiveStatus {
    #[default]
    Queued,
    Running,
    Completed,
    Failed,
    #[serde(other)]
    Unknown,
}

impl TubeArchiveStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Unknown => "queued",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "running" => Self::Running,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            _ => Self::Queued,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeArchiveJob {
    pub id: String,
    pub user_id: String,
    pub video_id: String,
    pub title: String,
    pub channel_name: String,
    pub status: TubeArchiveStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_path: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeArchiveRequest {
    pub video_id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub channel_name: Option<String>,
    #[serde(default)]
    pub audio_only: Option<bool>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeClientHealthEntry {
    pub client: String,
    pub healthy: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backoff_until: Option<String>,
    #[serde(default)]
    pub consecutive_failures: u32,
    #[serde(default)]
    pub trips: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Where the instance's YouTube account stands.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TubeAccountState {
    /// There is none.
    #[default]
    Missing,
    /// Not used since McHub started, or due for another check.
    Unchecked,
    SignedIn,
    /// YouTube no longer accepts it.
    SignedOut,
}

/// The YouTube account every video is asked for with.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeAccountStatus {
    pub state: TubeAccountState,
    /// Whether it had YouTube Premium when it was last checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub premium: Option<bool>,
    /// Whether YouTube reported a device-bound session (`IS_DBSC`), which can expire quickly when
    /// copied from a desktop browser such as Chrome on Windows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_bound: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<String>,
    /// Why the last check came to nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Signs the instance in to YouTube.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeAccountRequest {
    /// A `Cookie` header or the contents of a `cookies.txt`.
    pub cookies: String,
}

impl std::fmt::Debug for TubeAccountRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TubeAccountRequest").finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeAdminHealthResponse {
    pub enabled: bool,
    pub demo_mode: bool,
    /// `None` from a server that doesn't sign in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<TubeAccountStatus>,
    /// True when `TUBE_ACCOUNT_KEEPER_SOCKET` is configured on the server.
    #[serde(default)]
    pub account_keeper_configured: bool,
    /// Last non-secret error from the external YouTube cookie keeper, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_keeper_error: Option<String>,
    pub pot_configured: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pot_healthy: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pot_last_error: Option<String>,
    /// The provider is the helper McHub runs itself.
    #[serde(default)]
    pub pot_builtin: bool,
    /// Why the installed helper isn't running, e.g. "Needs Node.js 22.13 or newer".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pot_blocked: Option<String>,
    pub jsc_mode: String,
    pub active_streams: usize,
    pub cached_players: usize,
    #[serde(default)]
    pub cached_preprocessed_players: usize,
    pub cached_channels: i64,
    pub cached_videos: i64,
    pub rss_breaker_open: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rss_breaker_until: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed_poll_paused_reason: Option<String>,
    #[serde(default)]
    pub clients: Vec<TubeClientHealthEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress_family: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub player_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visitor_data_age_secs: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_canary_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_canary_ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_canary_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_canary_client: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_canary_latency_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TubeAdminUserRow {
    pub user_id: String,
    pub username: String,
    pub display_name: String,
    pub is_admin: bool,
    pub tube_enabled: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_youtube_ids_and_handles() {
        assert!(is_valid_yt_video_id("dQw4w9WgXcQ"));
        assert!(!is_valid_yt_video_id("short"));
        assert!(!is_valid_yt_video_id("dQw4w9WgXc/"));
        assert!(is_valid_yt_channel_id("UC_x5XG1OV2P6uZZ5FSM9Ttw"));
        assert!(!is_valid_yt_channel_id("PL_x5XG1OV2P6uZZ5FSM9Ttw"));
        assert!(is_valid_yt_playlist_id("PL590L5WQmH8dsxxjXuVgJ6"));
        assert!(is_valid_yt_handle("@john.doe_1"));
        assert!(!is_valid_yt_handle("john.doe"));
    }

    #[test]
    fn prefs_deserialization_survives_unknown_variants_and_categories() {
        let json = r#"{
            "quality": "future_8k",
            "codec": "vvc",
            "sponsorblock": {
                "enabled": true,
                "categories": {
                    "sponsor": "auto_skip",
                    "brand_new_cat": "future_action"
                }
            }
        }"#;
        let prefs: TubePrefs = serde_json::from_str(json).expect("deserialize future prefs");
        assert_eq!(prefs.quality, TubeQualityPref::Unknown);
        assert_eq!(prefs.codec, TubeCodecPref::Unknown);
        assert_eq!(
            prefs.sponsorblock.categories.get("brand_new_cat"),
            Some(&SponsorAction::Unknown)
        );
    }

    #[test]
    fn subscription_display_name_falls_back_cleanly() {
        let mut item = TubeSubscriptionItem {
            channel_id: "UC_x5XG1OV2P6uZZ5FSM9Ttw".into(),
            name: "  Aurora Labs  ".into(),
            handle: Some("@auroralabs".into()),
            avatar_url: None,
            verified: false,
            notify: false,
            group_ids: vec![],
            last_upload_at: None,
            subscribed_at: "2026-01-01T00:00:00.000Z".into(),
        };
        assert_eq!(item.display_name(), "Aurora Labs");
        item.name = "   ".into();
        assert_eq!(item.display_name(), "@auroralabs");
        item.handle = Some("  ".into());
        assert_eq!(item.display_name(), "UC_x5XG1OV2P6uZZ5FSM9Ttw");
    }

    #[test]
    fn subscription_bulk_and_snapshot_models_round_trip() {
        let req = TubeSubscriptionBulkRequest {
            action: TubeSubscriptionBulkAction::AddToGroup {
                group_id: "grp-1".into(),
            },
            channel_ids: vec!["UC_x5XG1OV2P6uZZ5FSM9Ttw".into()],
        };
        let json = serde_json::to_string(&req).expect("serialize bulk req");
        assert!(json.contains("\"type\":\"add_to_group\""));
        let decoded: TubeSubscriptionBulkRequest =
            serde_json::from_str(&json).expect("deserialize bulk req");
        assert_eq!(decoded, req);

        let snap = TubeSubscriptionSnapshot {
            items: vec![],
            groups: vec![],
            total: 0,
            limit: TUBE_MAX_SUBSCRIPTIONS,
            enrichment_degraded: true,
            generated_at: "2026-12-17T00:00:00.000Z".into(),
        };
        let snap_json = serde_json::to_string(&snap).expect("serialize snapshot");
        let snap_back: TubeSubscriptionSnapshot =
            serde_json::from_str(&snap_json).expect("deserialize snapshot");
        assert_eq!(snap_back, snap);
    }

    #[test]
    fn topic_channel_names_need_the_exact_suffix() {
        assert!(is_yt_topic_channel_name("Example Artist - Topic"));
        assert!(is_yt_topic_channel_name("One, Two & Three - Topic  "));
        assert!(!is_yt_topic_channel_name("Hot Topic"));
        assert!(!is_yt_topic_channel_name("Off - Topic Podcast"));
        assert!(!is_yt_topic_channel_name(" - Topic"));
        assert!(!is_yt_topic_channel_name(""));
    }

    #[test]
    fn import_review_ticks_follow_the_group_until_overridden() {
        let mut defaults = TubeImportGroupDefaults::default();
        let mut item = TubeImportReviewItem {
            channel_id: "UC_x5XG1OV2P6uZZ5FSM9Ttw".into(),
            ..TubeImportReviewItem::default()
        };
        assert_eq!(item.kind, TubeImportKind::Unchecked);
        assert!(!item.is_selected(&defaults));
        item.kind = TubeImportKind::Other;
        assert!(item.is_selected(&defaults));
        for kind in [TubeImportKind::Topic, TubeImportKind::Artist] {
            item.kind = kind;
            assert!(!item.is_selected(&defaults), "{kind:?} starts unticked");
        }
        item.selected = Some(true);
        assert!(item.is_selected(&defaults));
        item.kind = TubeImportKind::Unavailable;
        assert!(!item.is_selected(&defaults));
        assert!(!defaults.set(TubeImportKind::Unavailable, true));
        assert!(defaults.set(TubeImportKind::Artist, true));
        assert!(defaults.get(TubeImportKind::Artist));
    }

    #[test]
    fn import_review_models_tolerate_unknown_kinds_and_missing_fields() {
        let item: TubeImportReviewItem = serde_json::from_str(
            r#"{"channel_id":"UC_x5XG1OV2P6uZZ5FSM9Ttw","kind":"from_the_future"}"#,
        )
        .expect("unknown kind");
        assert_eq!(item.kind, TubeImportKind::Unchecked);
        let defaults: TubeImportGroupDefaults =
            serde_json::from_str(r#"{"artist":true}"#).expect("partial defaults");
        assert!(defaults.artist && defaults.other && !defaults.topic);
        let selection = TubeImportSelection::Group {
            kind: TubeImportKind::Artist,
            selected: true,
        };
        assert_eq!(
            serde_json::to_string(&selection).expect("serialize"),
            r#"{"type":"group","kind":"artist","selected":true}"#
        );
    }

    #[test]
    fn quality_option_premium_flag_roundtrips_and_defaults_false() {
        let legacy: TubeQualityOption =
            serde_json::from_str(r#"{"height":1080,"fps":30,"codec":"vp9","label":"1080p · VP9"}"#)
                .expect("legacy json without is_premium");
        assert!(!legacy.is_premium);
        let serialized_standard = serde_json::to_string(&legacy).expect("serialize standard");
        assert!(
            !serialized_standard.contains("is_premium"),
            "non-premium should omit default flag: {serialized_standard}"
        );

        let premium = TubeQualityOption {
            height: 1080,
            fps: 60,
            codec: "av01".into(),
            label: "1080p60 Premium · AV1".into(),
            is_premium: true,
        };
        let serialized_premium = serde_json::to_string(&premium).expect("serialize premium");
        assert!(serialized_premium.contains(r#""is_premium":true"#));
        let back: TubeQualityOption =
            serde_json::from_str(&serialized_premium).expect("deserialize premium");
        assert_eq!(back, premium);
    }
}
