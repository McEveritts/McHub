//! Native McHub player contract shared by `mchub-server` (`/api/hub/media/{item_id}/...`)
//! and the `mchub-web` Leptos player (`crates/mchub-web/src/player`).
//!
//! Design rules (see `docs/NATIVE_PLAYER.md`):
//! - The browser never sees a Jellyfin access token, Jellyfin URL, or Jellyfin `PlaySessionId`-bearing
//!   upstream URL. Every URL in these DTOs is a same-origin McHub path.
//! - The browser describes *what it can decode* ([`ClientMediaCapabilities`]); the server builds the
//!   Jellyfin `DeviceProfile` from it, calls `PlaybackInfo`, and returns an opaque stream `handle`.
//! - Positions on the wire are Jellyfin ticks (100 ns, [`TICKS_PER_SECOND`]).

use serde::{Deserialize, Serialize};

use crate::{MediaKind, PlayMethodKind};

/// Jellyfin ticks per second (100 ns units).
pub const TICKS_PER_SECOND: i64 = 10_000_000;
/// Client sends a `progress` event at most this often while playing.
pub const PLAYER_PROGRESS_INTERVAL_SECS: u32 = 10;
/// Client sends a `ping` event this often while paused so Jellyfin keeps the transcode alive.
pub const PLAYER_PAUSED_PING_INTERVAL_SECS: u32 = 30;
/// Server reports `Stopped` and retires a handle after this long without any client activity
/// (no events and no stream/segment requests).
pub const PLAYER_HANDLE_IDLE_TIMEOUT_SECS: u64 = 300;
/// Hard cap on live stream handles per user (oldest is retired first).
pub const MAX_PLAYER_HANDLES_PER_USER: usize = 6;
/// Upper bound on the episode list returned for the in-player episode panel.
pub const MAX_PLAYER_EPISODES: usize = 200;
/// Upper bound on chapters returned for one item.
pub const MAX_PLAYER_CHAPTERS: usize = 256;
/// Largest payload served by `GET /api/hub/media/bitrate-test?size=`.
pub const MAX_BITRATE_TEST_BYTES: u64 = 10 * 1024 * 1024;

/// Streaming quality presets (max streaming bitrate in bits/s, label). `Auto` is represented by
/// `None` in [`PlaybackStartRequest::max_streaming_bitrate`].
pub const PLAYER_QUALITY_PRESETS: [(u64, &str); 14] = [
    (120_000_000, "120 Mbps · 4K"),
    (80_000_000, "80 Mbps · 4K"),
    (60_000_000, "60 Mbps · 4K"),
    (40_000_000, "40 Mbps · 1080p"),
    (20_000_000, "20 Mbps · 1080p"),
    (15_000_000, "15 Mbps · 1080p"),
    (10_000_000, "10 Mbps · 1080p"),
    (8_000_000, "8 Mbps · 1080p"),
    (6_000_000, "6 Mbps · 720p"),
    (4_000_000, "4 Mbps · 720p"),
    (3_000_000, "3 Mbps · 720p"),
    (1_500_000, "1.5 Mbps · 480p"),
    (720_000, "720 kbps · 360p"),
    (420_000, "420 kbps · 360p"),
];

/// Playback rates offered by the player speed menu.
pub const PLAYER_PLAYBACK_RATES: [f32; 8] = [0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0, 3.0];

pub fn ticks_to_secs(ticks: i64) -> f64 {
    ticks as f64 / TICKS_PER_SECOND as f64
}

pub fn secs_to_ticks(secs: f64) -> i64 {
    if !secs.is_finite() || secs <= 0.0 {
        return 0;
    }
    (secs * TICKS_PER_SECOND as f64).round() as i64
}

/// Same-origin URL builders for every native-player endpoint. The server router and the web client
/// both use these so the route contract cannot drift. Callers must pass ids that already satisfied
/// [`crate::is_safe_media_id`] and handles produced by the server (lowercase hex).
pub mod player_paths {
    /// `GET` -> [`super::PlayerItemResponse`]
    pub fn player_item(item_id: &str) -> String {
        format!("/api/hub/media/{item_id}/player")
    }
    /// `POST` [`super::PlaybackStartRequest`] -> [`super::PlaybackSession`]
    pub fn playback_start(item_id: &str) -> String {
        format!("/api/hub/media/{item_id}/playback")
    }
    /// `POST` [`super::PlaybackEventRequest`] -> [`super::PlaybackEventResponse`]
    pub fn playback_events(item_id: &str, handle: &str) -> String {
        format!("/api/hub/media/{item_id}/playback/{handle}/events")
    }
    /// `GET` -> [`super::PlaybackServerStats`]
    pub fn playback_stats(item_id: &str, handle: &str) -> String {
        format!("/api/hub/media/{item_id}/playback/{handle}/stats")
    }
    /// `GET`/`HEAD`, Range-aware progressive stream.
    pub fn stream_direct(item_id: &str, handle: &str) -> String {
        format!("/api/hub/media/{item_id}/stream/{handle}/direct")
    }
    /// Base directory for HLS playlists/segments; the master playlist is `{base}master.m3u8` and
    /// every relative URI inside Jellyfin playlists resolves under this base.
    pub fn stream_hls_base(item_id: &str, handle: &str) -> String {
        format!("/api/hub/media/{item_id}/stream/{handle}/hls/")
    }
    pub fn stream_hls_master(item_id: &str, handle: &str) -> String {
        format!("{}master.m3u8", stream_hls_base(item_id, handle))
    }
    /// `ext` is one of `js`, `vtt`, `ass`, `ssa`, `sup`, `sub`.
    pub fn subtitle(item_id: &str, handle: &str, index: i32, ext: &str) -> String {
        format!("/api/hub/media/{item_id}/subtitles/{handle}/{index}/stream.{ext}")
    }
    /// Font attachment bytes for jassub.
    pub fn attachment(item_id: &str, handle: &str, index: i32) -> String {
        format!("/api/hub/media/{item_id}/attachments/{handle}/{index}")
    }
    /// Trickplay sheet URL template with a literal `{index}` placeholder.
    pub fn trickplay_template(item_id: &str, width: u32) -> String {
        format!("/api/hub/media/{item_id}/trickplay/{width}/{{index}}.jpg")
    }
    pub fn trickplay_sheet(item_id: &str, width: u32, index: u32) -> String {
        format!("/api/hub/media/{item_id}/trickplay/{width}/{index}.jpg")
    }
    pub fn chapter_image(item_id: &str, index: usize) -> String {
        format!("/api/hub/media/{item_id}/chapters/{index}/image")
    }
    /// Poster or backdrop via the existing image proxy (`kind` = `primary` | `backdrop` | `thumb`).
    pub fn image(item_id: &str, kind: &str) -> String {
        format!("/api/hub/media/image/{item_id}?kind={kind}")
    }
    /// `GET` random bytes used by the automatic-quality bandwidth probe.
    pub fn bitrate_test(size_bytes: u64) -> String {
        format!("/api/hub/media/bitrate-test?size={size_bytes}")
    }
    /// `GET` -> [`super::RemoteSessionsResponse`]
    pub fn remote_sessions() -> &'static str {
        "/api/hub/media/remote/sessions"
    }
    /// `POST` [`super::RemotePlayRequest`] -> [`super::RemoteActionResponse`]
    pub fn remote_play(session_id: &str) -> String {
        format!("/api/hub/media/remote/sessions/{session_id}/play")
    }
    /// `POST` [`super::RemoteCommandRequest`] -> [`super::RemoteActionResponse`]
    pub fn remote_command(session_id: &str) -> String {
        format!("/api/hub/media/remote/sessions/{session_id}/command")
    }
    /// `GET` -> [`super::RemoteSubtitleSearchResponse`]
    pub fn subtitle_search(item_id: &str, language: &str) -> String {
        format!("/api/hub/media/{item_id}/subtitles/search?language={language}")
    }
    /// `POST` [`super::RemoteSubtitleDownloadRequest`] -> [`super::RemoteSubtitleDownloadResponse`]
    pub fn subtitle_download(item_id: &str) -> String {
        format!("/api/hub/media/{item_id}/subtitles/download")
    }
}

// ---------------------------------------------------------------------------------------------
// Client capabilities (browser probe results). The server turns these into a Jellyfin
// DeviceProfile; it never forwards client-supplied JSON to Jellyfin.
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ClientBrowserFamily {
    Chromium,
    Firefox,
    Safari,
    #[default]
    Other,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CodecHdrSupport {
    pub hdr10: bool,
    pub hdr10_plus: bool,
    pub hlg: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct VideoCodecSupport {
    pub h264: bool,
    pub h264_high10: bool,
    /// Highest H.264 level as Jellyfin writes it (e.g. 42, 51, 52).
    pub h264_max_level: u16,
    pub hevc: bool,
    pub hevc_main10: bool,
    /// Highest HEVC level as Jellyfin writes it (e.g. 120, 153, 183, 186).
    pub hevc_max_level: u16,
    pub av1: bool,
    pub av1_main10: bool,
    /// Highest AV1 level index as Jellyfin writes it (e.g. 15, 19).
    pub av1_max_level: u16,
    pub vp8: bool,
    pub vp9: bool,
    pub vp9_profile2: bool,
    pub mpeg2: bool,
    pub vc1: bool,
    /// Legacy aggregate HDR flags kept for backwards-compatible deserialization.
    /// Prefer per-codec [`Self::hevc_hdr`], [`Self::av1_hdr`], and [`Self::vp9_hdr`].
    pub hdr10: bool,
    pub hdr10_plus: bool,
    pub hlg: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hevc_hdr: Option<CodecHdrSupport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub av1_hdr: Option<CodecHdrSupport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vp9_hdr: Option<CodecHdrSupport>,
    /// Dolby Vision HEVC profiles the client can decode natively (e.g. `[5, 8]`).
    pub dolby_vision_hevc_profiles: Vec<u8>,
    pub dolby_vision_av1: bool,
    pub anamorphic: bool,
}

impl VideoCodecSupport {
    fn has_per_codec_hdr(&self) -> bool {
        self.hevc_hdr.is_some() || self.av1_hdr.is_some() || self.vp9_hdr.is_some()
    }

    fn legacy_hdr(&self) -> CodecHdrSupport {
        CodecHdrSupport {
            hdr10: self.hdr10,
            hdr10_plus: self.hdr10_plus,
            hlg: self.hlg,
        }
    }

    pub fn effective_hevc_hdr(&self) -> CodecHdrSupport {
        if let Some(hdr) = self.hevc_hdr {
            hdr
        } else if self.has_per_codec_hdr() {
            CodecHdrSupport::default()
        } else {
            self.legacy_hdr()
        }
    }

    pub fn effective_av1_hdr(&self) -> CodecHdrSupport {
        if let Some(hdr) = self.av1_hdr {
            hdr
        } else if self.has_per_codec_hdr() {
            CodecHdrSupport::default()
        } else {
            self.legacy_hdr()
        }
    }

    pub fn effective_vp9_hdr(&self) -> CodecHdrSupport {
        if let Some(hdr) = self.vp9_hdr {
            hdr
        } else if self.has_per_codec_hdr() {
            CodecHdrSupport::default()
        } else {
            self.legacy_hdr()
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AudioCodecSupport {
    pub aac: bool,
    pub aac_he: bool,
    pub mp3: bool,
    pub mp3_in_mp4: bool,
    pub ac3: bool,
    pub eac3: bool,
    pub dts: bool,
    pub truehd: bool,
    pub flac: bool,
    pub flac_in_mp4: bool,
    pub alac: bool,
    pub opus: bool,
    pub opus_in_mp4: bool,
    pub vorbis: bool,
    pub pcm: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ContainerSupport {
    pub mp4: bool,
    pub webm: bool,
    pub mkv: bool,
    pub mov: bool,
    /// Progressive MPEG-TS (almost never true in browsers).
    pub ts: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct HlsSupport {
    /// hls.js (MSE) can play fMP4 segments.
    pub mse_fmp4: bool,
    /// hls.js (MSE) can play MPEG-TS segments (transmuxed).
    pub mse_ts: bool,
    /// Codecs usable inside HLS (MSE or native) for the transcoding profile.
    pub h264: bool,
    pub hevc: bool,
    pub av1: bool,
    pub aac: bool,
    pub mp3: bool,
    pub ac3: bool,
    pub eac3: bool,
    pub opus: bool,
    pub flac: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SubtitleRendererSupport {
    /// The player can render text subtitles from Jellyfin track events (always true in McHub).
    pub text: bool,
    /// jassub (libass/WASM) is available for ASS/SSA.
    pub ass: bool,
    /// libbitsub is available for PGS.
    pub pgs: bool,
    /// libbitsub is available for VobSub.
    pub vobsub: bool,
    /// libbitsub is available for DVB subtitles.
    pub dvb: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ClientMediaCapabilities {
    pub browser: ClientBrowserFamily,
    pub is_mobile: bool,
    pub is_ios: bool,
    pub is_android: bool,
    pub is_tv: bool,
    /// `window.MediaSource` (or `ManagedMediaSource`) exists.
    pub mse: bool,
    /// Only `ManagedMediaSource` exists (iOS 17.1+).
    pub managed_mse: bool,
    /// `video.canPlayType('application/vnd.apple.mpegurl')` is non-empty.
    pub native_hls: bool,
    pub native_hls_fmp4: bool,
    /// 2, 6 or 8.
    pub max_audio_channels: u8,
    /// Optional cap on decoded width (TV-class devices); `None` means no client cap.
    pub max_video_width: Option<u32>,
    pub video: VideoCodecSupport,
    pub audio: AudioCodecSupport,
    pub containers: ContainerSupport,
    pub hls: HlsSupport,
    /// `HTMLMediaElement.audioTracks` can switch embedded audio tracks without a remux.
    pub secondary_audio: bool,
    pub subtitles: SubtitleRendererSupport,
}

// ---------------------------------------------------------------------------------------------
// Item metadata for the player page: GET /api/hub/media/{item_id}/player
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum SubtitlePlaybackMode {
    #[default]
    Default,
    Always,
    OnlyForced,
    None,
    Smart,
}

/// Jellyfin user playback configuration (`/Users/Me` -> `Configuration`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PlayerServerPrefs {
    pub audio_language: Option<String>,
    pub subtitle_language: Option<String>,
    pub subtitle_mode: SubtitlePlaybackMode,
    pub play_default_audio_track: bool,
    pub remember_audio_selections: bool,
    pub remember_subtitle_selections: bool,
    pub enable_next_episode_auto_play: bool,
    /// True when Jellyfin `Policy.EnableSubtitleManagement || Policy.IsAdministrator`.
    #[serde(default)]
    pub can_manage_subtitles: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PlayerItem {
    pub id: String,
    pub title: String,
    pub kind: MediaKind,
    /// Display line such as `Severance · S02E04`, a year, or the current programme.
    pub subtitle: Option<String>,
    pub series_id: Option<String>,
    pub series_name: Option<String>,
    pub season_id: Option<String>,
    pub season_number: Option<u32>,
    pub episode_number: Option<u32>,
    pub year: Option<u32>,
    pub overview: Option<String>,
    pub official_rating: Option<String>,
    pub community_rating: Option<f32>,
    pub runtime_ticks: Option<i64>,
    /// Jellyfin `UserData.PlaybackPositionTicks` (0 when not started).
    pub resume_position_ticks: i64,
    pub played: bool,
    pub played_percentage: Option<f32>,
    pub is_favorite: bool,
    /// Same-origin poster URL (`/api/hub/media/image/{id}`).
    pub image_url: Option<String>,
    /// Same-origin 16:9 backdrop URL (`/api/hub/media/image/{id}?kind=backdrop`).
    pub backdrop_url: Option<String>,
    pub channel_number: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PlayerChapter {
    pub start_ticks: i64,
    pub name: String,
    /// Same-origin chapter thumbnail (`/api/hub/media/{item_id}/chapters/{index}/image`).
    pub image_url: Option<String>,
}

/// Trickplay tile sheets for seek-bar hover previews.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TrickplayManifest {
    /// Thumbnail width/height in pixels.
    pub width: u32,
    pub height: u32,
    /// Thumbnails per row / per column in one sheet.
    pub tile_width: u32,
    pub tile_height: u32,
    pub thumbnail_count: u32,
    /// Milliseconds between consecutive thumbnails.
    pub interval_ms: u32,
    /// Same-origin sheet URL with a literal `{index}` placeholder, e.g.
    /// `/api/hub/media/{item_id}/trickplay/320/{index}.jpg`.
    pub sheet_url_template: String,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum MediaSegmentKind {
    #[default]
    Unknown,
    Commercial,
    Preview,
    Recap,
    Outro,
    Intro,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PlayerMediaSegment {
    pub kind: MediaSegmentKind,
    pub start_ticks: i64,
    pub end_ticks: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PlayerQueueEntry {
    pub id: String,
    pub title: String,
    pub subtitle: Option<String>,
    pub kind: MediaKind,
    pub season_number: Option<u32>,
    pub episode_number: Option<u32>,
    pub image_url: Option<String>,
    pub runtime_ticks: Option<i64>,
    pub resume_position_ticks: i64,
    pub played: bool,
    pub played_percentage: Option<f32>,
}

/// One playable version (Jellyfin media source) of an item with alternate versions.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PlayerVersion {
    pub media_source_id: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PlayerLiveInfo {
    pub channel_id: String,
    pub channel_name: String,
    pub channel_number: Option<String>,
    pub program_title: Option<String>,
    /// RFC 3339.
    pub program_start: Option<String>,
    pub program_end: Option<String>,
    pub next_program_title: Option<String>,
    pub next_program_start: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PlayerItemResponse {
    pub item: PlayerItem,
    /// Set when the requested id was a series/season and the server resolved the episode to play
    /// (Next Up, then first unplayed, then first episode). Holds the originally requested id.
    pub resolved_from: Option<String>,
    pub prefs: PlayerServerPrefs,
    pub chapters: Vec<PlayerChapter>,
    pub trickplay: Option<TrickplayManifest>,
    pub segments: Vec<PlayerMediaSegment>,
    /// Alternate versions; empty unless the item has more than one media source.
    pub versions: Vec<PlayerVersion>,
    pub previous: Option<PlayerQueueEntry>,
    pub next: Option<PlayerQueueEntry>,
    /// Episodes of the current season (bounded by [`MAX_PLAYER_EPISODES`]); empty for movies.
    pub episodes: Vec<PlayerQueueEntry>,
    /// Present for live TV channels.
    pub live: Option<PlayerLiveInfo>,
}

// ---------------------------------------------------------------------------------------------
// Stream negotiation: POST /api/hub/media/{item_id}/playback
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackStartReason {
    #[default]
    Initial,
    TrackChange,
    QualityChange,
    VersionChange,
    /// Direct play/stream failed in the browser; retry with direct play disabled.
    ErrorFallback,
    /// The previous handle expired or the network dropped; resume at the current position.
    Reconnect,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PlaybackStartRequest {
    pub capabilities: ClientMediaCapabilities,
    pub start_position_ticks: Option<i64>,
    pub media_source_id: Option<String>,
    pub audio_stream_index: Option<i32>,
    /// `Some(-1)` explicitly disables subtitles; `None` lets Jellyfin apply the user's defaults.
    pub subtitle_stream_index: Option<i32>,
    /// Bits per second; `None` = automatic.
    pub max_streaming_bitrate: Option<u64>,
    /// `None` = allowed.
    pub enable_direct_play: Option<bool>,
    pub enable_direct_stream: Option<bool>,
    pub allow_video_stream_copy: Option<bool>,
    pub allow_audio_stream_copy: Option<bool>,
    /// Force burn-in of the selected subtitle when transcoding.
    pub burn_in_subtitles: bool,
    /// Handle being replaced (track/quality/version switch). The server stops its encodings
    /// without reporting `Stopped`, so the Jellyfin session continues.
    pub replaces_handle: Option<String>,
    pub reason: PlaybackStartReason,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlaybackStream {
    /// Range-aware progressive stream (direct play / direct stream / demo media).
    Progressive { url: String, mime_type: String },
    /// HLS master playlist URL (hls.js or native HLS).
    Hls { url: String },
}

impl Default for PlaybackStream {
    fn default() -> Self {
        Self::Hls { url: String::new() }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PlayerVideoStream {
    pub codec: Option<String>,
    pub profile: Option<String>,
    pub level: Option<f64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub bit_depth: Option<u32>,
    pub frame_rate: Option<f32>,
    pub bitrate: Option<u64>,
    /// `SDR`, `HDR`, ... (Jellyfin `VideoRange`).
    pub video_range: Option<String>,
    /// `SDR`, `HDR10`, `DOVIWithHDR10`, ... (Jellyfin `VideoRangeType`).
    pub video_range_type: Option<String>,
    pub display_title: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PlayerAudioTrack {
    /// Jellyfin `MediaStream.Index`.
    pub index: i32,
    pub display_title: String,
    pub title: Option<String>,
    pub language: Option<String>,
    pub codec: Option<String>,
    pub channels: Option<u32>,
    pub channel_layout: Option<String>,
    pub bitrate: Option<u64>,
    pub is_default: bool,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SubtitleDelivery {
    #[default]
    External,
    Embed,
    Hls,
    Encode,
    Drop,
}

/// How the McHub player renders a subtitle track.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SubtitleRenderer {
    /// Text cues from `events_url` (Jellyfin track events JSON), drawn by the McHub overlay.
    #[default]
    Text,
    /// ASS/SSA drawn by jassub from `source_url` with `PlaybackSession::fonts`.
    Ass,
    /// PGS / VobSub / DVB drawn by libbitsub from `source_url`.
    Bitmap,
    /// Selecting this track requires renegotiating with `subtitle_stream_index` so Jellyfin
    /// burns it into a transcode.
    BurnIn,
    /// Cannot be displayed in this browser.
    Unsupported,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PlayerSubtitleTrack {
    /// Jellyfin `MediaStream.Index`.
    pub index: i32,
    pub display_title: String,
    pub title: Option<String>,
    pub language: Option<String>,
    /// Lowercase codec (`subrip`, `ass`, `ssa`, `webvtt`, `pgssub`, `dvdsub`, `dvbsub`, ...).
    pub codec: Option<String>,
    pub is_default: bool,
    pub is_forced: bool,
    pub is_hearing_impaired: bool,
    pub is_external: bool,
    pub is_text: bool,
    pub delivery: SubtitleDelivery,
    pub renderer: SubtitleRenderer,
    /// Track events JSON for [`SubtitleRenderer::Text`]:
    /// `/api/hub/media/{item_id}/subtitles/{handle}/{index}/stream.js`.
    pub events_url: Option<String>,
    /// Raw source for [`SubtitleRenderer::Ass`] / [`SubtitleRenderer::Bitmap`]:
    /// `/api/hub/media/{item_id}/subtitles/{handle}/{index}/stream.{ass|ssa|sup|...}`.
    pub source_url: Option<String>,
    /// WebVTT for native-track fallback (iOS native fullscreen):
    /// `/api/hub/media/{item_id}/subtitles/{handle}/{index}/stream.vtt`.
    pub vtt_url: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PlaybackSession {
    /// Opaque, unguessable stream handle bound to the caller's McHub session.
    pub handle: String,
    pub item_id: String,
    pub media_source_id: String,
    pub play_method: PlayMethodKind,
    pub stream: PlaybackStream,
    pub is_live: bool,
    pub can_seek: bool,
    pub runtime_ticks: Option<i64>,
    /// Where the client should start (already applied server-side for HLS transcodes that begin
    /// at an offset; the client seeks to it for progressive streams).
    pub start_position_ticks: i64,
    /// Non-zero only for progressive transcodes whose timeline starts at the offset.
    pub transcoding_offset_ticks: i64,
    /// Raw Jellyfin `TranscodeReason` values (humanize client-side).
    pub transcode_reasons: Vec<String>,
    pub container: Option<String>,
    pub bitrate: Option<u64>,
    pub video: Option<PlayerVideoStream>,
    pub audio_tracks: Vec<PlayerAudioTrack>,
    pub subtitle_tracks: Vec<PlayerSubtitleTrack>,
    pub selected_audio_index: Option<i32>,
    /// `None` = subtitles off.
    pub selected_subtitle_index: Option<i32>,
    /// Same-origin font URLs (`/api/hub/media/{item_id}/attachments/{handle}/{index}`) for jassub.
    pub fonts: Vec<String>,
    /// The bitrate cap the server negotiated with (`None` = automatic).
    pub max_streaming_bitrate: Option<u64>,
}

// ---------------------------------------------------------------------------------------------
// Lifecycle events: POST /api/hub/media/{item_id}/playback/{handle}/events
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackEventKind {
    Start,
    #[default]
    Progress,
    Pause,
    Unpause,
    Seek,
    VolumeChange,
    AudioTrackChange,
    SubtitleTrackChange,
    RateChange,
    Ping,
    /// Reports `Stopped`, stops encodings, closes live streams, and retires the handle.
    Stop,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PlaybackEventRequest {
    pub kind: PlaybackEventKind,
    pub position_ticks: i64,
    pub is_paused: bool,
    pub is_muted: bool,
    /// 0..=100.
    pub volume_level: u8,
    pub audio_stream_index: Option<i32>,
    pub subtitle_stream_index: Option<i32>,
    pub playback_rate: f32,
    /// `Stop` only: playback ended because of an error.
    pub failed: bool,
}

impl Default for PlaybackEventRequest {
    fn default() -> Self {
        Self {
            kind: PlaybackEventKind::Progress,
            position_ticks: 0,
            is_paused: false,
            is_muted: false,
            volume_level: 100,
            audio_stream_index: None,
            subtitle_stream_index: None,
            playback_rate: 1.0,
            failed: false,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PlaybackEventResponse {
    pub ok: bool,
    /// False when the handle is unknown or already retired; the client should renegotiate
    /// (`PlaybackStartReason::Reconnect`) if it is still playing.
    pub handle_alive: bool,
}

// ---------------------------------------------------------------------------------------------
// Live server-side stats: GET /api/hub/media/{item_id}/playback/{handle}/stats
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PlayerTranscodingInfo {
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub container: Option<String>,
    pub is_video_direct: bool,
    pub is_audio_direct: bool,
    pub bitrate: Option<u64>,
    pub framerate: Option<f32>,
    pub completion_percentage: Option<f32>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub audio_channels: Option<u32>,
    pub hardware_acceleration: Option<String>,
    pub transcode_reasons: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PlaybackServerStats {
    pub play_method: PlayMethodKind,
    pub transcoding: Option<PlayerTranscodingInfo>,
}

// ---------------------------------------------------------------------------------------------
// Portable cross-device player preferences (synced via `user_workspace_state`).
// Device-local / hardware-scoped settings (volume, muted, quality bitrate cap, aspect mode)
// intentionally stay out of this contract and live strictly in browser `localStorage`.
// ---------------------------------------------------------------------------------------------

pub const DEFAULT_PLAYER_SKIP_BACK_SECS: u32 = 10;
pub const DEFAULT_PLAYER_SKIP_FORWARD_SECS: u32 = 30;
pub const MIN_PLAYER_SKIP_SECS: u32 = 1;
pub const MAX_PLAYER_SKIP_SECS: u32 = 300;
/// Maximum serialized byte size allowed for `player_prefs_json` in storage.
pub const MAX_SYNCED_PLAYER_PREFS_BYTES: usize = 2048;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SegmentAction {
    /// Show a "Skip" button while the segment plays.
    #[default]
    Ask,
    /// Seek past the segment automatically (once per segment).
    Skip,
    /// Do nothing.
    Ignore,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SegmentActions {
    pub intro: SegmentAction,
    pub outro: SegmentAction,
    pub recap: SegmentAction,
    pub preview: SegmentAction,
    pub commercial: SegmentAction,
}

impl Default for SegmentActions {
    fn default() -> Self {
        Self {
            intro: SegmentAction::Ask,
            outro: SegmentAction::Ask,
            recap: SegmentAction::Ask,
            preview: SegmentAction::Ask,
            commercial: SegmentAction::Ask,
        }
    }
}

impl SegmentActions {
    pub fn for_kind(&self, kind: MediaSegmentKind) -> SegmentAction {
        match kind {
            MediaSegmentKind::Intro => self.intro,
            MediaSegmentKind::Outro => self.outro,
            MediaSegmentKind::Recap => self.recap,
            MediaSegmentKind::Preview => self.preview,
            MediaSegmentKind::Commercial => self.commercial,
            MediaSegmentKind::Unknown => SegmentAction::Ignore,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubtitleSize {
    Small,
    #[default]
    Normal,
    Large,
    ExtraLarge,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubtitleColor {
    #[default]
    White,
    Yellow,
    Cyan,
    Green,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubtitleBackground {
    None,
    #[default]
    Translucent,
    Opaque,
}

/// Text edge treatment. AetherFlow forbids `text-shadow`, so outlines use
/// `-webkit-text-stroke` + `paint-order`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubtitleEdge {
    #[default]
    None,
    Outline,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubtitlePosition {
    #[default]
    Bottom,
    Raised,
    Top,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubtitleFont {
    #[default]
    Sans,
    Serif,
    Mono,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubtitleAppearance {
    pub size: SubtitleSize,
    pub color: SubtitleColor,
    pub background: SubtitleBackground,
    pub edge: SubtitleEdge,
    pub position: SubtitlePosition,
    pub font: SubtitleFont,
}

/// Portable, non-hardware player preferences synced across a user's devices via
/// `UserWorkspaceState::player_prefs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncedPlayerPrefs {
    pub skip_back_secs: u32,
    pub skip_forward_secs: u32,
    pub segment_actions: SegmentActions,
    pub subtitle_appearance: SubtitleAppearance,
    /// `None` = follow the Jellyfin `EnableNextEpisodeAutoPlay` user setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autoplay_next: Option<bool>,
}

impl Default for SyncedPlayerPrefs {
    fn default() -> Self {
        Self {
            skip_back_secs: DEFAULT_PLAYER_SKIP_BACK_SECS,
            skip_forward_secs: DEFAULT_PLAYER_SKIP_FORWARD_SECS,
            segment_actions: SegmentActions::default(),
            subtitle_appearance: SubtitleAppearance::default(),
            autoplay_next: None,
        }
    }
}

impl SyncedPlayerPrefs {
    /// Clamp numeric skip bounds and replace invalid zero values with defaults.
    pub fn sanitized(mut self) -> Self {
        self.skip_back_secs = if self.skip_back_secs < MIN_PLAYER_SKIP_SECS {
            DEFAULT_PLAYER_SKIP_BACK_SECS
        } else {
            self.skip_back_secs.min(MAX_PLAYER_SKIP_SECS)
        };
        self.skip_forward_secs = if self.skip_forward_secs < MIN_PLAYER_SKIP_SECS {
            DEFAULT_PLAYER_SKIP_FORWARD_SECS
        } else {
            self.skip_forward_secs.min(MAX_PLAYER_SKIP_SECS)
        };
        self
    }
}

// ---------------------------------------------------------------------------------------------
// Play on TV (server-proxied Jellyfin session remote control)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct RemoteNowPlaying {
    pub item_id: Option<String>,
    pub title: String,
    pub subtitle: Option<String>,
    pub runtime_ticks: Option<i64>,
    pub position_ticks: i64,
    pub is_paused: bool,
    pub can_seek: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct RemoteSessionTarget {
    pub session_id: String,
    pub device_name: String,
    pub client_name: String,
    pub device_id: Option<String>,
    pub playable_media_types: Vec<String>,
    pub now_playing: Option<RemoteNowPlaying>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct RemoteSessionsResponse {
    pub sessions: Vec<RemoteSessionTarget>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct RemotePlayRequest {
    pub item_id: String,
    pub start_position_ticks: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum RemoteCommandRequest {
    Pause,
    Unpause,
    Stop,
    Seek { position_ticks: i64 },
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct RemoteActionResponse {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<RemoteSessionTarget>,
}

// ---------------------------------------------------------------------------------------------
// Remote subtitle search & download
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RemoteSubtitleCandidate {
    pub id: String,
    pub name: String,
    pub language: Option<String>,
    pub format: Option<String>,
    pub provider: Option<String>,
    pub community_rating: Option<f32>,
    pub download_count: Option<u64>,
    pub is_hash_match: bool,
    pub is_forced: bool,
    pub is_hearing_impaired: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RemoteSubtitleSearchResponse {
    pub item_id: String,
    pub language: String,
    pub results: Vec<RemoteSubtitleCandidate>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct RemoteSubtitleDownloadRequest {
    pub subtitle_id: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct RemoteSubtitleDownloadResponse {
    pub ok: bool,
    pub accepted: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tick_conversions_round_trip() {
        assert_eq!(secs_to_ticks(1.5), 15_000_000);
        assert_eq!(secs_to_ticks(-3.0), 0);
        assert_eq!(secs_to_ticks(f64::NAN), 0);
        assert!((ticks_to_secs(25_000_000) - 2.5).abs() < f64::EPSILON);
    }

    #[test]
    fn stream_enum_is_internally_tagged() {
        let json = serde_json::to_string(&PlaybackStream::Hls {
            url: "/x/master.m3u8".into(),
        })
        .unwrap();
        assert_eq!(json, r#"{"kind":"hls","url":"/x/master.m3u8"}"#);
    }

    #[test]
    fn path_builders_match_route_contract() {
        assert_eq!(
            player_paths::player_item("abc"),
            "/api/hub/media/abc/player"
        );
        assert_eq!(
            player_paths::stream_hls_master("abc", "ff00"),
            "/api/hub/media/abc/stream/ff00/hls/master.m3u8"
        );
        assert_eq!(
            player_paths::trickplay_template("abc", 320),
            "/api/hub/media/abc/trickplay/320/{index}.jpg"
        );
        assert_eq!(
            player_paths::subtitle("abc", "ff00", 3, "js"),
            "/api/hub/media/abc/subtitles/ff00/3/stream.js"
        );
    }

    #[test]
    fn start_request_defaults_from_empty_object() {
        let req: PlaybackStartRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(req.reason, PlaybackStartReason::Initial);
        assert!(req.enable_direct_play.is_none());
        let ev: PlaybackEventRequest = serde_json::from_str(r#"{"kind":"stop"}"#).unwrap();
        assert_eq!(ev.kind, PlaybackEventKind::Stop);
        assert_eq!(ev.volume_level, 100);
    }

    #[test]
    fn video_codec_hdr_defaults_and_per_codec_isolation() {
        // Legacy payload without per-codec HDR objects still maps to all codecs.
        let legacy: VideoCodecSupport =
            serde_json::from_str(r#"{"hdr10":true,"hlg":true}"#).unwrap();
        assert!(legacy.hevc_hdr.is_none());
        assert!(legacy.effective_hevc_hdr().hdr10);
        assert!(legacy.effective_hevc_hdr().hlg);
        assert!(legacy.effective_av1_hdr().hdr10);
        assert!(legacy.effective_vp9_hdr().hdr10);

        // Per-codec HDR prevents AV1 HDR from leaking into HEVC or VP9 even if legacy flags are set.
        let per_codec: VideoCodecSupport = serde_json::from_str(
            r#"{"hdr10":true,"av1_hdr":{"hdr10":true,"hdr10_plus":true,"hlg":false}}"#,
        )
        .unwrap();
        assert!(!per_codec.effective_hevc_hdr().hdr10);
        assert!(!per_codec.effective_vp9_hdr().hdr10);
        assert!(per_codec.effective_av1_hdr().hdr10);
        assert!(per_codec.effective_av1_hdr().hdr10_plus);
        assert!(!per_codec.effective_av1_hdr().hlg);
    }

    #[test]
    fn synced_player_prefs_defaults_sanitizes_and_ignores_hardware_fields() {
        let empty: SyncedPlayerPrefs = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, SyncedPlayerPrefs::default());
        assert_eq!(empty.skip_back_secs, DEFAULT_PLAYER_SKIP_BACK_SECS);
        assert_eq!(empty.skip_forward_secs, DEFAULT_PLAYER_SKIP_FORWARD_SECS);
        assert_eq!(empty.autoplay_next, None);

        // Out-of-bounds values clamp cleanly; device-local fields are ignored on wire.
        let raw: SyncedPlayerPrefs = serde_json::from_str(
            r#"{
                "volume": 0.25,
                "muted": true,
                "quality": {"max_bitrate": 8000000},
                "aspect": "cover",
                "skip_back_secs": 0,
                "skip_forward_secs": 9999,
                "segment_actions": {"intro": "skip", "commercial": "ignore"},
                "subtitle_appearance": {"size": "large", "color": "yellow", "edge": "outline"},
                "autoplay_next": false
            }"#,
        )
        .unwrap();
        let clamped = raw.sanitized();
        assert_eq!(clamped.skip_back_secs, DEFAULT_PLAYER_SKIP_BACK_SECS);
        assert_eq!(clamped.skip_forward_secs, MAX_PLAYER_SKIP_SECS);
        assert_eq!(
            clamped.segment_actions.for_kind(MediaSegmentKind::Intro),
            SegmentAction::Skip
        );
        assert_eq!(
            clamped
                .segment_actions
                .for_kind(MediaSegmentKind::Commercial),
            SegmentAction::Ignore
        );
        assert_eq!(
            clamped.segment_actions.for_kind(MediaSegmentKind::Recap),
            SegmentAction::Ask
        );
        assert_eq!(
            clamped.segment_actions.for_kind(MediaSegmentKind::Unknown),
            SegmentAction::Ignore
        );
        assert_eq!(clamped.subtitle_appearance.size, SubtitleSize::Large);
        assert_eq!(clamped.subtitle_appearance.color, SubtitleColor::Yellow);
        assert_eq!(clamped.subtitle_appearance.edge, SubtitleEdge::Outline);
        assert_eq!(
            clamped.subtitle_appearance.background,
            SubtitleBackground::Translucent
        );
        assert_eq!(clamped.autoplay_next, Some(false));

        let serialized = serde_json::to_string(&clamped).unwrap();
        assert!(!serialized.contains("volume"));
        assert!(!serialized.contains("muted"));
        assert!(!serialized.contains("quality"));
        assert!(!serialized.contains("aspect"));
        assert!(serialized.len() <= MAX_SYNCED_PLAYER_PREFS_BYTES);

        // Invalid enum variants are rejected strictly by serde.
        assert!(serde_json::from_str::<SyncedPlayerPrefs>(
            r#"{"subtitle_appearance":{"size":"gigantic"}}"#
        )
        .is_err());
        assert!(serde_json::from_str::<SyncedPlayerPrefs>(
            r#"{"segment_actions":{"intro":"teleport"}}"#
        )
        .is_err());
    }
}
