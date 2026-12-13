//! `PlayerController`: the single contract between the playback engine and the player UI.
//!
//! Ownership rules (see `docs/NATIVE_PLAYER.md` §Frontend):
//! - The **engine** (`engine.rs`, `session.rs`, `subtitles.rs`, `bridge.rs`, `capabilities.rs`,
//!   `prefs.rs`) owns every *write* to these signals and implements the command methods.
//! - The **UI** (`player/ui/*`, `pages/watch.rs`) only *reads* signals and *calls* commands. It never
//!   touches the `<video>` element, hls.js, jassub, or libbitsub directly.
//! - Commands dispatch to [`super::engine`], which serves the real playback backend and routes
//!   `preview-*` ids to the demo-only [`super::preview`] backend strictly when
//!   `PublicConfig.demo_mode` is true.

use std::sync::atomic::{AtomicU64, Ordering};

use leptos::prelude::*;
use mchub_models::{
    MediaSegmentKind, PlaybackServerStats, PlaybackSession, PlayerItemResponse, PlayerMediaSegment,
    PlayerQueueEntry,
};
use serde::{Deserialize, Serialize};
use web_sys::{HtmlCanvasElement, HtmlElement, HtmlVideoElement};

/// Duration presets (in minutes) offered by the player sleep timer menu.
pub const SLEEP_TIMER_MINUTE_PRESETS: [u32; 5] = [15, 30, 45, 60, 90];

/// Session-only sleep timer mode (kept strictly in memory, never saved to `localStorage`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SleepTimerMode {
    #[default]
    Off,
    Minutes(u32),
    EndOfEpisode,
}

/// Largest subtitle timing offset, either way, that the menu, the `G`/`H` keys and the engine
/// accept.
pub const SUBTITLE_OFFSET_LIMIT_SECS: f64 = 30.0;

/// Clamp a subtitle offset to [`SUBTITLE_OFFSET_LIMIT_SECS`] and round it to 0.1 s.
pub fn clamp_subtitle_offset(secs: f64) -> f64 {
    (secs.clamp(-SUBTITLE_OFFSET_LIMIT_SECS, SUBTITLE_OFFSET_LIMIT_SECS) * 10.0).round() / 10.0
}

/// Coarse lifecycle state the UI renders from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlayerStatus {
    #[default]
    Idle,
    /// Fetching `GET /api/hub/media/{id}/player`.
    LoadingItem,
    /// Item metadata is loaded; waiting for the user to choose Resume / Start over, or for a
    /// user gesture because the browser blocked autoplay.
    AwaitingStart,
    /// `POST /api/hub/media/{id}/playback` in flight (initial or stream switch).
    Negotiating,
    /// Media attached; waiting for the first frame.
    Loading,
    Playing,
    Paused,
    Buffering,
    Ended,
    Error,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlayerErrorCode {
    Network,
    NotFound,
    Unauthorized,
    /// Jellyfin `PlaybackErrorCode::NoCompatibleStream` or no usable stream after fallbacks.
    NoCompatibleStream,
    /// Jellyfin `NotAllowed` (parental controls, disabled playback/transcoding permission).
    NotAllowed,
    MediaDecode,
    MediaSourceNotSupported,
    /// The server-side transcode failed or the stream handle expired and renegotiation failed.
    Stream,
    #[default]
    Unknown,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlayerError {
    /// Short, user-facing headline ("This video can't play in this browser").
    pub title: String,
    /// One or two plain sentences with the next step; never raw upstream errors.
    pub detail: String,
    /// When true the UI offers "Try again" (calls [`PlayerController::retry`]).
    pub recoverable: bool,
    pub code: PlayerErrorCode,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AspectMode {
    /// Letterbox (`object-fit: contain`).
    #[default]
    Auto,
    /// Crop to fill (`object-fit: cover`).
    Cover,
    /// Stretch (`object-fit: fill`).
    Fill,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityPreference {
    /// Server/bandwidth-probe driven.
    #[default]
    Auto,
    /// Cap in bits per second (one of `mchub_models::PLAYER_QUALITY_PRESETS`).
    MaxBitrate(u64),
}

/// Where to start when [`PlayerController::start`] is called.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StartAt {
    Beginning,
    /// Jellyfin resume point (`PlayerItem::resume_position_ticks`).
    Resume,
    Seconds(f64),
}

/// Options for [`PlayerController::open`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OpenOptions {
    /// `None` = the controller decides: start immediately when there is no resume point,
    /// otherwise stop in [`PlayerStatus::AwaitingStart`] so the UI can ask Resume / Start over.
    pub start: Option<StartAt>,
    pub media_source_id: Option<String>,
    pub audio_index: Option<i32>,
    pub subtitle_index: Option<i32>,
    /// False when the navigation did not come from a user gesture in this tab (e.g. a synced
    /// route from another device); the controller then waits in `AwaitingStart`.
    pub user_initiated: bool,
}

/// One text cue currently on screen (ASS override tags already stripped, `\n` line breaks).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SubtitleCue {
    pub id: String,
    pub text: String,
    pub start_secs: f64,
    pub end_secs: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UpNextReason {
    /// An `Outro` media segment started.
    Outro,
    /// Near the end of an episode without segment data.
    #[default]
    NearEnd,
    /// Playback ended; counting down to auto-play.
    Ended,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct UpNextState {
    pub entry: PlayerQueueEntry,
    /// Seconds until auto-play; `None` when auto-play is disabled (card stays until dismissed).
    pub countdown_secs: Option<u32>,
    pub reason: UpNextReason,
}

/// Client-side playback statistics for the "Playback info" panel.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlaybackStats {
    /// `"Direct"`, `"hls.js"`, or `"Native HLS"`.
    pub engine: String,
    pub dropped_frames: u32,
    pub total_frames: u32,
    pub buffer_ahead_secs: f64,
    pub bandwidth_estimate_bps: Option<f64>,
    /// Decoded size of the current rendition.
    pub video_resolution: Option<(u32, u32)>,
    /// hls.js rendition label (`"1280x720 · 4.2 Mbps"`), if any.
    pub current_level: Option<String>,
    /// Latest `GET .../stats` snapshot from Jellyfin (transcode progress, hw accel, reasons).
    pub server: Option<PlaybackServerStats>,
}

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

/// Device-local preferences persisted in `localStorage["mchub_player_prefs_v1"]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlayerLocalPrefs {
    /// 0.0..=1.0
    pub volume: f64,
    pub muted: bool,
    pub skip_back_secs: u32,
    pub skip_forward_secs: u32,
    pub quality: QualityPreference,
    pub segment_actions: SegmentActions,
    pub subtitle_appearance: SubtitleAppearance,
    /// `None` = follow the Jellyfin `EnableNextEpisodeAutoPlay` user setting.
    pub autoplay_next: Option<bool>,
    pub aspect: AspectMode,
}

impl Default for PlayerLocalPrefs {
    fn default() -> Self {
        Self {
            volume: 1.0,
            muted: false,
            skip_back_secs: 10,
            skip_forward_secs: 30,
            quality: QualityPreference::Auto,
            segment_actions: SegmentActions::default(),
            subtitle_appearance: SubtitleAppearance::default(),
            autoplay_next: None,
            aspect: AspectMode::Auto,
        }
    }
}

/// DOM nodes rendered by the UI and handed to the engine once mounted.
#[derive(Clone)]
pub struct PlayerDom {
    /// Fullscreen target that contains the video, subtitle layers, and the OSD.
    pub root: HtmlElement,
    pub video: HtmlVideoElement,
    /// Canvas for jassub (ASS/SSA). Sized/positioned by the engine via CSSOM only.
    pub ass_canvas: HtmlCanvasElement,
    /// Canvas for libbitsub (PGS/VobSub/DVB).
    pub bitmap_canvas: HtmlCanvasElement,
}

/// Reactive player state + commands. `Copy`, so it can be moved into any closure.
#[derive(Clone, Copy)]
pub struct PlayerController {
    // ----- lifecycle -----
    /// The id most recently passed to [`Self::open`] / [`Self::play_item`], written
    /// synchronously (before any fetch) so the page can tell whether the URL already matches.
    pub requested_item_id: RwSignal<Option<String>>,
    pub status: RwSignal<PlayerStatus>,
    pub error: RwSignal<Option<PlayerError>>,
    /// Item metadata (title, chapters, trickplay, segments, queue, prefs, live info).
    pub item: RwSignal<Option<PlayerItemResponse>>,
    /// Current negotiated stream (handle, play method, tracks). Replaced on every stream switch.
    pub session: RwSignal<Option<PlaybackSession>>,
    /// True while a stream switch (track/quality/version change, fallback) is in progress; the
    /// UI keeps the last frame and shows a small spinner instead of the loading screen.
    pub switching: RwSignal<bool>,

    // ----- timeline (seconds on the media timeline; transcoding offsets already applied) -----
    pub position_secs: RwSignal<f64>,
    pub duration_secs: RwSignal<Option<f64>>,
    pub buffered: RwSignal<Vec<(f64, f64)>>,
    /// Live DVR window when seekable; `None` when not seekable.
    pub seekable: RwSignal<Option<(f64, f64)>>,
    pub is_live: RwSignal<bool>,
    /// True while a live stream is paused or lagged more than ~10 s behind the live edge.
    pub behind_live: RwSignal<bool>,
    pub seeking: RwSignal<bool>,

    // ----- audio -----
    pub volume: RwSignal<f64>,
    pub muted: RwSignal<bool>,
    pub playback_rate: RwSignal<f64>,

    // ----- tracks -----
    pub selected_audio: RwSignal<Option<i32>>,
    pub selected_subtitle: RwSignal<Option<i32>>,
    pub secondary_subtitle: RwSignal<Option<i32>>,
    /// Seconds added to subtitle timing (positive = later).
    pub subtitle_offset_secs: RwSignal<f64>,
    /// Text cues to draw right now (primary track).
    pub active_cues: RwSignal<Vec<SubtitleCue>>,
    /// Text cues to draw right now (secondary track, text renderer only).
    pub secondary_cues: RwSignal<Vec<SubtitleCue>>,
    pub quality: RwSignal<QualityPreference>,
    pub selected_version: RwSignal<Option<String>>,

    // ----- presentation -----
    pub fullscreen: RwSignal<bool>,
    pub pip: RwSignal<bool>,
    pub pip_supported: RwSignal<bool>,
    pub airplay_available: RwSignal<bool>,
    pub aspect: RwSignal<AspectMode>,
    /// Intrinsic video size once known.
    pub video_size: RwSignal<Option<(u32, u32)>>,

    // ----- segments & queue -----
    /// The media segment containing the current position whose action is `Ask`.
    pub active_segment: RwSignal<Option<PlayerMediaSegment>>,
    pub up_next: RwSignal<Option<UpNextState>>,

    // ----- diagnostics & prefs -----
    pub stats: RwSignal<PlaybackStats>,
    /// True while the Playback info (stats) panel is visible; enables 5 s server stats polling.
    pub stats_open: RwSignal<bool>,
    /// True when [`PlayerStatus::AwaitingStart`] was entered because browser autoplay was blocked.
    pub autoplay_blocked: RwSignal<bool>,
    /// Latest measured automatic-quality cap in bits/s (displayed on the Auto quality row).
    pub estimated_auto_bitrate: RwSignal<Option<u64>>,
    pub prefs: RwSignal<PlayerLocalPrefs>,

    // ----- user data (favorite & watched, hydrated from PlayerItem) -----
    pub is_favorite: RwSignal<bool>,
    pub is_played: RwSignal<bool>,
    pub favorite_busy: RwSignal<bool>,
    pub played_busy: RwSignal<bool>,

    // ----- session-only sleep timer (strictly in-memory, never persisted) -----
    pub sleep_timer_mode: RwSignal<SleepTimerMode>,
    pub sleep_timer_remaining_secs: RwSignal<Option<u32>>,

    // ----- remote subtitle refresh -----
    pub subtitles_refreshing: RwSignal<bool>,

    // ----- controller-emitted status notices `(seq, message, is_error)` -----
    pub notice: RwSignal<Option<(u64, String, bool)>>,

    // ----- private engine routing state -----
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    instance_id: u64,
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    app_ctx: Option<crate::AppContext>,
}

static NEXT_CONTROLLER_ID: AtomicU64 = AtomicU64::new(1);

impl Default for PlayerController {
    fn default() -> Self {
        Self::new()
    }
}

impl PlayerController {
    pub fn new() -> Self {
        let prefs = super::prefs::load_prefs();
        let instance_id = NEXT_CONTROLLER_ID.fetch_add(1, Ordering::Relaxed);
        let app_ctx = use_context::<crate::AppContext>();
        Self {
            requested_item_id: RwSignal::new(None),
            status: RwSignal::new(PlayerStatus::Idle),
            error: RwSignal::new(None),
            item: RwSignal::new(None),
            session: RwSignal::new(None),
            switching: RwSignal::new(false),
            position_secs: RwSignal::new(0.0),
            duration_secs: RwSignal::new(None),
            buffered: RwSignal::new(Vec::new()),
            seekable: RwSignal::new(None),
            is_live: RwSignal::new(false),
            behind_live: RwSignal::new(false),
            seeking: RwSignal::new(false),
            volume: RwSignal::new(prefs.volume),
            muted: RwSignal::new(prefs.muted),
            playback_rate: RwSignal::new(1.0),
            selected_audio: RwSignal::new(None),
            selected_subtitle: RwSignal::new(None),
            secondary_subtitle: RwSignal::new(None),
            subtitle_offset_secs: RwSignal::new(0.0),
            active_cues: RwSignal::new(Vec::new()),
            secondary_cues: RwSignal::new(Vec::new()),
            quality: RwSignal::new(prefs.quality),
            selected_version: RwSignal::new(None),
            fullscreen: RwSignal::new(false),
            pip: RwSignal::new(false),
            pip_supported: RwSignal::new(false),
            airplay_available: RwSignal::new(false),
            aspect: RwSignal::new(prefs.aspect),
            video_size: RwSignal::new(None),
            active_segment: RwSignal::new(None),
            up_next: RwSignal::new(None),
            stats: RwSignal::new(PlaybackStats::default()),
            stats_open: RwSignal::new(false),
            autoplay_blocked: RwSignal::new(false),
            estimated_auto_bitrate: RwSignal::new(None),
            prefs: RwSignal::new(prefs),
            is_favorite: RwSignal::new(false),
            is_played: RwSignal::new(false),
            favorite_busy: RwSignal::new(false),
            played_busy: RwSignal::new(false),
            sleep_timer_mode: RwSignal::new(SleepTimerMode::Off),
            sleep_timer_remaining_secs: RwSignal::new(None),
            subtitles_refreshing: RwSignal::new(false),
            notice: RwSignal::new(None),
            instance_id,
            app_ctx,
        }
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) fn instance_id(&self) -> u64 {
        self.instance_id
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) fn demo_mode(&self) -> Option<bool> {
        self.app_ctx
            .and_then(|ctx| {
                ctx.config
                    .try_with_untracked(|c| c.as_ref().map(|cfg| cfg.demo_mode))
            })
            .flatten()
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) fn cache_public_config(&self, cfg: mchub_models::PublicConfig) {
        if let Some(ctx) = self.app_ctx {
            if ctx.config.try_with_untracked(Option::is_none) == Some(true) {
                let _ = ctx.config.try_set(Some(cfg));
            }
        }
    }

    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub(super) fn replace_path(&self, path: &str) {
        if let Some(ctx) = self.app_ctx.or_else(use_context::<crate::AppContext>) {
            ctx.replace_path(path);
        }
    }

    /// Emit a one-shot player status notice for the UI live region and feedback chip.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub(crate) fn emit_notice(&self, message: impl Into<String>, is_error: bool) {
        let next_seq = self
            .notice
            .try_with_untracked(|cur| cur.as_ref().map_or(0, |(seq, _, _)| *seq))
            .unwrap_or(0)
            .wrapping_add(1);
        let _ = self
            .notice
            .try_set(Some((next_seq, message.into(), is_error)));
    }

    /// Derived: the chapter index containing the current position.
    pub fn current_chapter_index(&self) -> Option<usize> {
        let pos = self.position_secs.get();
        self.item.with(|item| {
            let chapters = &item.as_ref()?.chapters;
            let mut found = None;
            for (idx, ch) in chapters.iter().enumerate() {
                if mchub_models::ticks_to_secs(ch.start_ticks) <= pos + 0.25 {
                    found = Some(idx);
                } else {
                    break;
                }
            }
            found
        })
    }

    // ------------------------------------------------------------------------------------------
    // Commands. The UI calls these; the engine implements them. Every command must be safe to
    // call in any status (no-ops when not applicable) and must never panic.
    // ------------------------------------------------------------------------------------------

    /// Bind to the mounted DOM. Called once by the UI after the surface mounts.
    pub fn attach(&self, dom: PlayerDom) {
        super::engine::attach(*self, dom);
    }

    /// Load item metadata and (depending on `opts.start`) start playback.
    pub fn open(&self, item_id: &str, opts: OpenOptions) {
        super::engine::open(*self, item_id, opts);
    }

    /// Start (or restart) playback of the loaded item from `at`.
    pub fn start(&self, at: StartAt) {
        super::engine::start(*self, at);
    }

    /// Replace the current item in place (episode list, next/previous, channel zapping).
    /// Updates the URL with `history.replaceState` to `/watch/{item_id}`.
    pub fn play_item(&self, item_id: &str, at: Option<StartAt>) {
        super::engine::play_item(*self, item_id, at);
    }

    pub fn play(&self) {
        super::engine::play(*self);
    }

    pub fn pause(&self) {
        super::engine::pause(*self);
    }

    pub fn toggle_play(&self) {
        if matches!(
            self.status.try_get_untracked(),
            Some(PlayerStatus::Playing | PlayerStatus::Buffering)
        ) {
            self.pause();
        } else {
            self.play();
        }
    }

    /// Absolute seek (clamped to the seekable range).
    pub fn seek_to(&self, secs: f64) {
        super::engine::seek_to(*self, secs);
    }

    /// Relative seek.
    pub fn seek_by(&self, delta_secs: f64) {
        let target = self.position_secs.try_get_untracked().unwrap_or(0.0) + delta_secs;
        self.seek_to(target);
    }

    /// Jump a live stream back to the live edge and resume playback.
    pub fn go_live(&self) {
        super::engine::go_live(*self);
    }

    /// Step one frame while paused (`forward = false` steps back).
    pub fn frame_step(&self, forward: bool) {
        super::engine::frame_step(*self, forward);
    }

    pub fn set_volume(&self, volume: f64) {
        super::engine::set_volume(*self, volume);
    }

    pub fn set_muted(&self, muted: bool) {
        super::engine::set_muted(*self, muted);
    }

    pub fn toggle_mute(&self) {
        self.set_muted(!self.muted.try_get_untracked().unwrap_or(false));
    }

    pub fn set_playback_rate(&self, rate: f64) {
        super::engine::set_playback_rate(*self, rate);
    }

    /// Switch audio track (may renegotiate the stream).
    pub fn select_audio(&self, index: i32) {
        super::engine::select_audio(*self, index);
    }

    /// Switch subtitle track; `None` turns subtitles off. Burn-in tracks renegotiate.
    pub fn select_subtitle(&self, index: Option<i32>) {
        super::engine::select_subtitle(*self, index);
    }

    /// Secondary text subtitle (text renderer only); `None` turns it off.
    pub fn select_secondary_subtitle(&self, index: Option<i32>) {
        super::engine::select_secondary_subtitle(*self, index);
    }

    pub fn set_subtitle_offset(&self, secs: f64) {
        super::engine::set_subtitle_offset(*self, secs);
    }

    pub fn set_quality(&self, quality: QualityPreference) {
        super::engine::set_quality(*self, quality);
    }

    /// Switch to another version (media source) of the same item.
    pub fn select_version(&self, media_source_id: &str) {
        super::engine::select_version(*self, media_source_id);
    }

    pub fn set_aspect(&self, aspect: AspectMode) {
        super::engine::set_aspect(*self, aspect);
    }

    pub fn toggle_fullscreen(&self) {
        super::engine::toggle_fullscreen(*self);
    }

    pub fn toggle_pip(&self) {
        super::engine::toggle_pip(*self);
    }

    /// Safari AirPlay device picker.
    pub fn show_airplay_picker(&self) {
        super::engine::show_airplay_picker(*self);
    }

    /// Seek to the end of [`Self::active_segment`].
    pub fn skip_segment(&self) {
        super::engine::skip_segment(*self);
    }

    pub fn play_next(&self) {
        super::engine::play_next(*self);
    }

    pub fn play_previous(&self) {
        super::engine::play_previous(*self);
    }

    /// Hide the Up Next card and cancel any countdown for this item.
    pub fn cancel_up_next(&self) {
        super::engine::cancel_up_next(*self);
    }

    /// Notify the engine whether the Playback info (stats) panel is open (controls 5 s server
    /// stats polling per `docs/NATIVE_PLAYER.md` §4.4).
    pub fn set_stats_open(&self, open: bool) {
        super::engine::set_stats_open(*self, open);
    }

    /// Persist new device-local preferences and apply them (volume, subtitle appearance, ...).
    pub fn update_prefs(&self, update: impl FnOnce(&mut PlayerLocalPrefs)) {
        let mut next = self.prefs.try_get_untracked().unwrap_or_default();
        update(&mut next);
        super::engine::update_prefs(*self, next);
    }

    /// Retry after a recoverable error (renegotiates at the last position).
    pub fn retry(&self) {
        super::engine::retry(*self);
    }

    /// Optimistically toggle the current item's favorite state via the library API.
    pub fn toggle_favorite(&self) {
        super::engine::toggle_favorite(*self);
    }

    /// Optimistically toggle the current item's watched state via the library API.
    pub fn toggle_played(&self) {
        super::engine::toggle_played(*self);
    }

    /// Configure or cancel the session-only sleep timer (never persisted to `localStorage`).
    pub fn set_sleep_timer(&self, mode: SleepTimerMode) {
        super::engine::set_sleep_timer(*self, mode);
    }

    /// Re-fetch playback subtitle tracks after downloading a remote subtitle, preserving position.
    pub fn refresh_subtitles(&self) {
        super::engine::refresh_subtitles(*self);
    }

    /// Cleanly stop the active local playback handle after handing off playback to a TV session.
    pub fn stop_local_for_remote(&self) {
        super::engine::stop_local_for_remote(*self);
    }

    /// Report `Stopped`, release the stream handle and every renderer, and detach from the DOM.
    /// Called by the page on unmount; also wired to `pagehide` by the engine.
    pub fn close(&self) {
        super::engine::close(*self);
    }
}
