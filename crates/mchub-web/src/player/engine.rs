//! Real browser playback engine backing [`PlayerController`] (§7).
//!
//! All live handles, DOM listeners, timers, and JS library instances stay in a thread-local slot
//! keyed by `PlayerController`'s private `instance_id` (outside child-owned Leptos reactive nodes)
//! so `close()` running inside `on_cleanup` is always safe and idempotent.

#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

#[cfg(target_arch = "wasm32")]
use std::cell::RefCell;
use std::collections::HashSet;

#[cfg(target_arch = "wasm32")]
use futures::channel::oneshot;
#[cfg(target_arch = "wasm32")]
use futures::future::{select, Either};
#[cfg(target_arch = "wasm32")]
use gloo_events::EventListener;
#[cfg(target_arch = "wasm32")]
use gloo_timers::callback::{Interval, Timeout};
#[cfg(target_arch = "wasm32")]
use gloo_timers::future::TimeoutFuture;
#[cfg(target_arch = "wasm32")]
use leptos::prelude::*;
#[cfg(target_arch = "wasm32")]
use leptos::reactive::effect::batch;
#[cfg(test)]
use mchub_models::PlayerQueueEntry;
#[cfg(target_arch = "wasm32")]
use mchub_models::{
    is_safe_media_id, library_paths, player_paths, MediaKind, PlaybackSession, PlaybackStream,
    PlayerItemResponse, PublicConfig, SubtitleDelivery, SubtitleRenderer, UserDataStatus,
};
use mchub_models::{
    secs_to_ticks, ticks_to_secs, ClientMediaCapabilities, MediaSegmentKind, PlayMethodKind,
    PlaybackStartReason, PlaybackStartRequest, PlayerAudioTrack, PlayerMediaSegment,
    PlayerSubtitleTrack, SyncedPlayerPrefs,
};
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::closure::Closure;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::{JsCast, JsValue};
#[cfg(target_arch = "wasm32")]
use wasm_bindgen_futures::{spawn_local, JsFuture};
#[cfg(target_arch = "wasm32")]
use web_sys::{HtmlCanvasElement, HtmlVideoElement, ResizeObserver};

#[cfg(target_arch = "wasm32")]
use crate::api;
use crate::api::ApiErr;

#[cfg(target_arch = "wasm32")]
use super::bridge;
#[cfg(target_arch = "wasm32")]
use super::capabilities;
#[cfg(any(target_arch = "wasm32", test))]
use super::controller::UpNextState;
use super::controller::{
    AspectMode, PlayerError, PlayerErrorCode, PlayerLocalPrefs, PlayerStatus, QualityPreference,
    SegmentAction, SleepTimerMode, UpNextReason,
};
#[cfg(target_arch = "wasm32")]
use super::controller::{OpenOptions, PlaybackStats, PlayerController, PlayerDom, StartAt};
#[cfg(target_arch = "wasm32")]
use super::media_session::{self, MediaSessionGuard};
#[cfg(target_arch = "wasm32")]
use super::prefs;
#[cfg(target_arch = "wasm32")]
use super::preview;
#[cfg(target_arch = "wasm32")]
use super::session::{self, EventSnapshot, SessionReporter};
#[cfg(target_arch = "wasm32")]
use super::subtitles::SubtitleManager;

pub(crate) const UP_NEXT_LEAD_SECS: f64 = 25.0;
pub(crate) const LIVE_BEHIND_THRESHOLD_SECS: f64 = 10.0;
pub(crate) const LIVE_EDGE_FALLBACK_OFFSET_SECS: f64 = 3.0;
#[cfg(target_arch = "wasm32")]
const DIRECT_CANPLAY_TIMEOUT_MS: u32 = 15_000;
/// Watchdog for the initial HLS load and each manifest (`loadSource`) retry. hls.js makes one
/// 20 s manifest attempt with no internal retries (`manifestLoadPolicy` in the bridge), so a
/// manifest timeout arrives here as a fatal error and gets the bounded `loadSource` backoff; the
/// watchdog sits 1 s past it and only catches silent hangs where none of `MANIFEST_PARSED`,
/// `FRAG_LOADED` or `playing` arrives. `startLoad()` retries of playlist and fragment errors don't
/// arm it: those loads carry hls.js's own timeouts, and a paused stream with a full buffer, or a
/// fragment a busy transcoder is still producing, legitimately loads nothing for longer.
#[cfg(target_arch = "wasm32")]
const HLS_LOAD_WATCHDOG_MS: u32 = 21_000;
#[cfg(target_arch = "wasm32")]
const HLS_STALL_NUDGE_MS: u32 = 20_000;
#[cfg(target_arch = "wasm32")]
const HLS_STALL_FATAL_MS: u32 = 45_000;
#[cfg(target_arch = "wasm32")]
const LIVE_PROGRAM_REFRESH_MS: u32 = 60_000;
#[cfg(target_arch = "wasm32")]
const AUTO_BITRATE_PROBE_BYTES: u64 = 2 * 1024 * 1024;
#[cfg(target_arch = "wasm32")]
const AUTO_BITRATE_WAIT_BUDGET_MS: u32 = 80;
#[cfg(target_arch = "wasm32")]
const STATS_UPDATE_THROTTLE_MS: f64 = 1000.0;
#[cfg(target_arch = "wasm32")]
const VOLUME_PREFS_DEBOUNCE_MS: u32 = 300;
#[cfg(target_arch = "wasm32")]
const HEALTHY_RESET_SECS: f64 = 30.0;
#[cfg(target_arch = "wasm32")]
const SLEEP_TIMER_TICK_MS: u32 = 1_000;
#[cfg(target_arch = "wasm32")]
const SUBTITLE_REFRESH_MAX_ATTEMPTS: usize = 4;
#[cfg(target_arch = "wasm32")]
const SUBTITLE_REFRESH_INTERVAL_MS: u32 = 1_500;

/// Compute remaining seconds until a wall-clock sleep timer deadline (`ms` since epoch).
/// Immune to background-tab `setInterval` throttling.
/// Returns `(next_remaining_secs, expired)`.
pub(crate) fn remaining_secs_until_deadline(
    deadline_ms: Option<f64>,
    now_ms: f64,
) -> (Option<u32>, bool) {
    let Some(deadline) = deadline_ms else {
        return (None, false);
    };
    let rem_ms = deadline - now_ms;
    if !rem_ms.is_finite() || rem_ms <= 0.0 {
        (None, true)
    } else {
        (
            Some(((rem_ms / 1000.0).ceil() as u64).min(u64::from(u32::MAX)) as u32),
            false,
        )
    }
}

/// Step the session-only sleep timer countdown by one second.
/// Returns `(next_remaining_secs, expired)`.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) fn step_sleep_countdown(remaining: Option<u32>) -> (Option<u32>, bool) {
    match remaining {
        Some(secs) if secs > 1 => (Some(secs - 1), false),
        Some(_) => (None, true),
        None => (None, false),
    }
}

/// True when a refreshed `PlaybackSession` exposes at least one subtitle track that was not
/// present before downloading a remote subtitle.
pub(crate) fn has_new_subtitle_track(
    prev_indices: &HashSet<i32>,
    prev_count: usize,
    tracks: &[PlayerSubtitleTrack],
) -> bool {
    tracks.len() > prev_count || tracks.iter().any(|t| !prev_indices.contains(&t.index))
}

// ---------------------------------------------------------------------------------------------
// Pure engine logic (compiled and unit-tested natively)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FallbackFlags {
    pub enable_direct_play: bool,
    pub enable_direct_stream: bool,
    pub allow_video_stream_copy: bool,
    pub allow_audio_stream_copy: bool,
}

impl Default for FallbackFlags {
    fn default() -> Self {
        Self {
            enable_direct_play: true,
            enable_direct_stream: true,
            allow_video_stream_copy: true,
            allow_audio_stream_copy: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FallbackFailure {
    DirectDecodeOrUnsupported,
    DirectLoadTimeout,
    HlsCodecError,
    MediaDecodeAfterRecovery,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    NetworkFatal,
}

/// Advance the §7.5 transcode fallback ladder. Returns `None` once exhausted.
pub(crate) fn next_fallback_step(
    play_method: PlayMethodKind,
    flags: FallbackFlags,
    failure: FallbackFailure,
) -> Option<FallbackFlags> {
    match failure {
        FallbackFailure::DirectDecodeOrUnsupported | FallbackFailure::DirectLoadTimeout => {
            if play_method == PlayMethodKind::DirectPlay && flags.enable_direct_play {
                Some(FallbackFlags {
                    enable_direct_play: false,
                    ..flags
                })
            } else if matches!(
                play_method,
                PlayMethodKind::DirectPlay | PlayMethodKind::DirectStream
            ) && flags.enable_direct_stream
            {
                Some(FallbackFlags {
                    enable_direct_play: false,
                    enable_direct_stream: false,
                    ..flags
                })
            } else {
                None
            }
        }
        FallbackFailure::HlsCodecError | FallbackFailure::MediaDecodeAfterRecovery => {
            if play_method == PlayMethodKind::Transcode
                && (flags.allow_video_stream_copy || flags.allow_audio_stream_copy)
            {
                Some(FallbackFlags {
                    enable_direct_play: false,
                    enable_direct_stream: false,
                    allow_video_stream_copy: false,
                    allow_audio_stream_copy: false,
                })
            } else {
                None
            }
        }
        FallbackFailure::NetworkFatal => None,
    }
}

/// Backoff delays (ms) for hls.js fatal network errors (§7.5): 1 s, 2 s, 4 s, then fail.
pub(crate) fn hls_network_backoff_ms(attempt: u32) -> Option<u32> {
    match attempt {
        0 => Some(1_000),
        1 => Some(2_000),
        2 => Some(4_000),
        _ => None,
    }
}

/// Delay before the engine's next retry of a fatal HLS network error, or `None` to escalate.
/// A manifest timeout gets one retry only: hls.js has already waited the full 20 s, which is
/// enough for a slow live tuner to come up on the second try, and more identical waits would
/// only hold back the renegotiation or the error card.
pub(crate) fn hls_retry_delay_ms(attempt: u32, details: &str) -> Option<u32> {
    if details == "manifestLoadTimeOut" && attempt >= 1 {
        return None;
    }
    hls_network_backoff_ms(attempt)
}

/// Preview backend runs strictly when `PublicConfig.demo_mode` is true and the id starts with
/// `preview-` (§7.10).
pub(crate) fn should_use_preview(demo_mode: bool, item_id: &str) -> bool {
    demo_mode && item_id.starts_with("preview-")
}

/// Map [`AspectMode`] to the CSS `object-fit` value applied to `<video>`.
pub(crate) fn aspect_object_fit(aspect: AspectMode) -> &'static str {
    match aspect {
        AspectMode::Auto => "contain",
        AspectMode::Cover => "cover",
        AspectMode::Fill => "fill",
    }
}

#[derive(Clone, Debug)]
pub(crate) struct NegotiateParams {
    pub capabilities: ClientMediaCapabilities,
    pub start_position_ticks: Option<i64>,
    pub media_source_id: Option<String>,
    pub audio_stream_index: Option<i32>,
    pub subtitle_stream_index: Option<i32>,
    pub max_streaming_bitrate: Option<u64>,
    pub fallback: FallbackFlags,
    pub burn_in_subtitles: bool,
    pub replaces_handle: Option<String>,
    pub reason: PlaybackStartReason,
}

pub(crate) fn build_playback_start_request(params: NegotiateParams) -> PlaybackStartRequest {
    PlaybackStartRequest {
        capabilities: params.capabilities,
        start_position_ticks: params.start_position_ticks,
        media_source_id: params.media_source_id,
        audio_stream_index: params.audio_stream_index,
        subtitle_stream_index: params.subtitle_stream_index,
        max_streaming_bitrate: params.max_streaming_bitrate,
        enable_direct_play: (!params.fallback.enable_direct_play).then_some(false),
        enable_direct_stream: (!params.fallback.enable_direct_stream).then_some(false),
        allow_video_stream_copy: (!params.fallback.allow_video_stream_copy).then_some(false),
        allow_audio_stream_copy: (!params.fallback.allow_audio_stream_copy).then_some(false),
        burn_in_subtitles: params.burn_in_subtitles,
        replaces_handle: params.replaces_handle,
        reason: params.reason,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RememberedAudio {
    pub series_id: String,
    pub language: Option<String>,
    pub codec: Option<String>,
    pub title: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RememberedSubtitle {
    pub series_id: String,
    pub off: bool,
    pub language: Option<String>,
    pub codec: Option<String>,
    pub title: Option<String>,
    pub is_forced: bool,
    pub is_hearing_impaired: bool,
}

fn eq_opt_ci(a: Option<&str>, b: Option<&str>) -> bool {
    match (a.map(str::trim), b.map(str::trim)) {
        (Some(x), Some(y)) if !x.is_empty() && !y.is_empty() => x.eq_ignore_ascii_case(y),
        _ => false,
    }
}

/// Score a candidate audio track against the previously selected track in the same series (§7.4):
/// language + codec match: +3; title match: +2.
pub(crate) fn score_audio_track(prev: &RememberedAudio, cand: &PlayerAudioTrack) -> i32 {
    let mut score = 0;
    if eq_opt_ci(prev.language.as_deref(), cand.language.as_deref())
        && eq_opt_ci(prev.codec.as_deref(), cand.codec.as_deref())
    {
        score += 3;
    }
    if eq_opt_ci(prev.title.as_deref(), cand.title.as_deref()) {
        score += 2;
    }
    score
}

pub(crate) fn pick_remembered_audio(
    prev: &RememberedAudio,
    tracks: &[PlayerAudioTrack],
) -> Option<i32> {
    tracks
        .iter()
        .map(|t| (t.index, score_audio_track(prev, t)))
        .filter(|(_, score)| *score >= 2)
        .max_by_key(|(_, score)| *score)
        .map(|(idx, _)| idx)
}

/// Score a candidate subtitle track against the previously selected track in the same series
/// (§7.4): language + codec match: +3; title match: +2; forced/SDH flags match: +1.
pub(crate) fn score_subtitle_track(
    prev: &RememberedSubtitle,
    cand: &mchub_models::PlayerSubtitleTrack,
) -> i32 {
    if prev.off {
        return 0;
    }
    let mut score = 0;
    if eq_opt_ci(prev.language.as_deref(), cand.language.as_deref())
        && eq_opt_ci(prev.codec.as_deref(), cand.codec.as_deref())
    {
        score += 3;
    }
    if eq_opt_ci(prev.title.as_deref(), cand.title.as_deref()) {
        score += 2;
    }
    if prev.is_forced == cand.is_forced && prev.is_hearing_impaired == cand.is_hearing_impaired {
        score += 1;
    }
    score
}

/// Return `Some(Some(index))` to pick a track, `Some(None)` when the user explicitly disabled
/// subtitles on the previous episode, or `None` when nothing scored high enough to override the
/// server default.
pub(crate) fn pick_remembered_subtitle(
    prev: &RememberedSubtitle,
    tracks: &[mchub_models::PlayerSubtitleTrack],
) -> Option<Option<i32>> {
    if prev.off {
        return Some(None);
    }
    tracks
        .iter()
        .map(|t| (t.index, score_subtitle_track(prev, t)))
        .filter(|(_, score)| *score >= 2)
        .max_by_key(|(_, score)| *score)
        .map(|(idx, _)| Some(idx))
}

/// Map server HTTP status and `ApiErrorResponse.code` (§4 table) to plain-language [`PlayerError`].
pub(crate) fn map_api_error(err: &ApiErr) -> PlayerError {
    match (err.status, err.code.as_str()) {
        (404, "not_playable") | (404, "not_found") => PlayerError {
            title: "This title isn't available to play".into(),
            detail: "It may have been moved, removed, or isn't a playable video or live channel."
                .into(),
            recoverable: false,
            code: PlayerErrorCode::NotFound,
        },
        (403, "not_allowed") | (403, _) => PlayerError {
            title: "Playback isn't allowed".into(),
            detail: "Your account doesn't have permission to play this title. Contact your server admin if this looks wrong.".into(),
            recoverable: false,
            code: PlayerErrorCode::NotAllowed,
        },
        (422, "no_compatible_stream") => PlayerError {
            title: "This video can't play in this browser".into(),
            detail: "McHub couldn't find a format your browser supports. Try reporting the problem so an admin can inspect the file.".into(),
            recoverable: false,
            code: PlayerErrorCode::NoCompatibleStream,
        },
        (429, _) | (_, "rate_limited") | (_, "too_many_requests") => PlayerError {
            title: "Too many playback requests".into(),
            detail: "Wait a few seconds and try again.".into(),
            recoverable: true,
            code: PlayerErrorCode::Stream,
        },
        (404, "handle_expired") => PlayerError {
            title: "Playback session expired".into(),
            detail: "Your stream timed out while inactive and couldn't reconnect automatically. Try again to pick up where you left off.".into(),
            recoverable: true,
            code: PlayerErrorCode::Stream,
        },
        (0, _)
        | (502, _)
        | (503, _)
        | (504, _)
        | (_, "bad_gateway")
        | (_, "service_unavailable")
        | (_, "network_error") => PlayerError {
            title: "Couldn't reach the media server".into(),
            detail: "Check your connection or wait a moment for Jellyfin to respond, then try again."
                .into(),
            recoverable: true,
            code: PlayerErrorCode::Network,
        },
        (401, _) => PlayerError {
            title: "Your session has ended".into(),
            detail: "Sign in again to continue watching.".into(),
            recoverable: false,
            code: PlayerErrorCode::Unauthorized,
        },
        (404, _) => PlayerError {
            title: "This title wasn't found".into(),
            detail: "It may have been removed from the library.".into(),
            recoverable: false,
            code: PlayerErrorCode::NotFound,
        },
        _ => PlayerError {
            title: "Playback couldn't start".into(),
            detail: "Something went wrong while preparing this stream. Try again, or report the problem.".into(),
            recoverable: true,
            code: PlayerErrorCode::Unknown,
        },
    }
}

/// Quantize buffered range endpoints to 0.25 s so tiny MSE float wobble does not rebuild the seek
/// bar's buffered `<span>` elements on every event.
pub(crate) fn quantize_quarter_sec(secs: f64) -> f64 {
    (secs * 4.0).round() * 0.25
}

/// Seed an initial auto-bitrate estimate from `navigator.connection.downlink` when the background
/// streaming probe exceeds its startup wait budget. Chromium caps `downlink` at 10 Mbps for
/// fingerprinting privacy, so only apply the hint when genuinely constrained below 10 Mbps;
/// otherwise return `None` so fast links keep the server default (120 Mbps) until the probe lands.
pub(crate) fn seed_bitrate_from_downlink_bps(downlink_bps: f64) -> Option<u64> {
    if !downlink_bps.is_finite() || downlink_bps <= 0.0 || downlink_bps >= 10_000_000.0 {
        return None;
    }
    let scaled = (downlink_bps * super::prefs::AUTO_BITRATE_SAFETY_FACTOR).round();
    Some(scaled.clamp(
        super::prefs::MIN_AUTO_BITRATE_BPS as f64,
        super::prefs::MAX_AUTO_BITRATE_BPS as f64,
    ) as u64)
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct OverlayDecision {
    pub ask_segment_idx: Option<usize>,
    pub auto_skip: Option<(usize, f64)>,
    pub up_next: Option<(UpNextReason, Option<u32>)>,
}

/// Zero-allocation overlay evaluation returning lightweight indices and countdowns so steady-state
/// `timeupdate` ticks never clone [`PlayerMediaSegment`] or [`PlayerQueueEntry`] unless state
/// actually changed.
#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_overlays_light(
    position_secs: f64,
    duration_secs: Option<f64>,
    is_live: bool,
    segments: &[PlayerMediaSegment],
    has_next: bool,
    autoplay_server: bool,
    prefs: &PlayerLocalPrefs,
    auto_skipped: &[i64],
    up_next_dismissed: bool,
) -> OverlayDecision {
    if is_live || !position_secs.is_finite() {
        return OverlayDecision::default();
    }
    let ticks = secs_to_ticks(position_secs);
    let current = segments
        .iter()
        .enumerate()
        .find(|(_, s)| s.start_ticks <= ticks && ticks < s.end_ticks);
    let mut ask_segment_idx = None;
    if let Some((idx, segment)) = current {
        match prefs.segment_actions.for_kind(segment.kind) {
            SegmentAction::Ask => ask_segment_idx = Some(idx),
            SegmentAction::Skip => {
                if !auto_skipped.contains(&segment.start_ticks) {
                    return OverlayDecision {
                        ask_segment_idx: None,
                        auto_skip: Some((idx, ticks_to_secs(segment.end_ticks))),
                        up_next: None,
                    };
                }
            }
            SegmentAction::Ignore => {}
        }
    }

    let up_next = if has_next && !up_next_dismissed {
        let in_outro = current.is_some_and(|(_, s)| s.kind == MediaSegmentKind::Outro);
        let near_end = duration_secs
            .filter(|d| d.is_finite() && *d > 0.0)
            .is_some_and(|d| position_secs >= d - UP_NEXT_LEAD_SECS);
        if in_outro || near_end {
            let autoplay = prefs.autoplay_next.unwrap_or(autoplay_server);
            let remaining = duration_secs.map_or(0, |d| (d - position_secs).max(0.0).ceil() as u32);
            let reason = if in_outro {
                UpNextReason::Outro
            } else {
                UpNextReason::NearEnd
            };
            Some((reason, autoplay.then_some(remaining)))
        } else {
            None
        }
    } else {
        None
    };

    OverlayDecision {
        ask_segment_idx,
        auto_skip: None,
        up_next,
    }
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OverlayOutcome {
    pub active_segment: Option<PlayerMediaSegment>,
    pub auto_skip_to_secs: Option<f64>,
    pub up_next: Option<UpNextState>,
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_overlays(
    position_secs: f64,
    duration_secs: Option<f64>,
    is_live: bool,
    segments: &[PlayerMediaSegment],
    next: Option<&PlayerQueueEntry>,
    autoplay_server: bool,
    prefs: &PlayerLocalPrefs,
    auto_skipped: &[i64],
    up_next_dismissed: bool,
) -> OverlayOutcome {
    let decision = evaluate_overlays_light(
        position_secs,
        duration_secs,
        is_live,
        segments,
        next.is_some(),
        autoplay_server,
        prefs,
        auto_skipped,
        up_next_dismissed,
    );
    OverlayOutcome {
        active_segment: decision.ask_segment_idx.map(|i| segments[i].clone()),
        auto_skip_to_secs: decision.auto_skip.map(|(_, target)| target),
        up_next: decision.up_next.and_then(|(reason, countdown_secs)| {
            next.map(|entry| UpNextState {
                entry: entry.clone(),
                countdown_secs,
                reason,
            })
        }),
    }
}

pub(crate) fn compute_behind_live(
    is_live: bool,
    paused: bool,
    current_time: f64,
    live_edge: Option<f64>,
) -> bool {
    if !is_live {
        return false;
    }
    if paused {
        return true;
    }
    match live_edge {
        Some(edge) if edge.is_finite() && current_time.is_finite() => {
            edge - current_time > LIVE_BEHIND_THRESHOLD_SECS
        }
        _ => false,
    }
}

pub(crate) fn compute_go_live_target(
    hls_live_sync: Option<f64>,
    seekable_end: Option<f64>,
) -> Option<f64> {
    if let Some(sync) = hls_live_sync.filter(|s| s.is_finite() && *s >= 0.0) {
        return Some(sync);
    }
    seekable_end
        .filter(|e| e.is_finite() && *e >= 0.0)
        .map(|e| (e - LIVE_EDGE_FALLBACK_OFFSET_SECS).max(0.0))
}

pub(crate) fn effective_snapshot_position(
    pending_seek: Option<f64>,
    start_position_applied: bool,
    session_is_live: bool,
    session_start_ticks: i64,
    video_time: Option<f64>,
    transcoding_offset_ticks: i64,
    ctrl_pos: f64,
) -> f64 {
    if let Some(pending) = pending_seek.filter(|s| s.is_finite() && *s >= 0.0) {
        return pending;
    }
    if !start_position_applied && !session_is_live && session_start_ticks > 0 {
        return ticks_to_secs(session_start_ticks).max(0.0);
    }
    match video_time {
        Some(t) => {
            let base = if t.is_finite() && t > 0.0 { t } else { 0.0 };
            (base + ticks_to_secs(transcoding_offset_ticks)).max(0.0)
        }
        None => {
            if ctrl_pos.is_finite() && ctrl_pos >= 0.0 {
                ctrl_pos
            } else {
                0.0
            }
        }
    }
}

pub(crate) fn should_short_circuit_hls_network_status(status: u16) -> bool {
    matches!(status, 401 | 403 | 404 | 429 | 504)
}

/// True for fatal hls.js manifest errors where `startLoad()` is a no-op because no levels exist
/// yet, so retries must reload the manifest via `loadSource(url)`.
pub(crate) fn is_hls_manifest_error(details: &str) -> bool {
    matches!(
        details,
        "manifestLoadError" | "manifestLoadTimeOut" | "manifestParsingError"
    )
}

/// Arm `DIRECT_CANPLAY_TIMEOUT_MS` only for progressive direct sources when playback is wanted
/// and the first frame has not loaded yet.
pub(crate) fn should_arm_direct_canplay_timeout(
    is_progressive: bool,
    want_play: bool,
    ready: bool,
) -> bool {
    is_progressive && want_play && !ready
}

/// Whether a stream switch or error fallback should preserve the paused state rather than
/// autoplaying the replacement stream.
pub(crate) fn switch_preserves_paused(
    want_play: bool,
    video_paused: bool,
    status: PlayerStatus,
) -> bool {
    !want_play && video_paused && status == PlayerStatus::Paused
}

pub(crate) fn parse_finite_i32(val: f64) -> Option<i32> {
    if !val.is_finite()
        || val.fract() != 0.0
        || val < f64::from(i32::MIN)
        || val > f64::from(i32::MAX)
    {
        return None;
    }
    Some(val as i32)
}

#[derive(Clone, Debug, Default, serde::Deserialize, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct NativeAudioTrackInfo {
    pub language: String,
    pub label: String,
}

fn canonical_audio_lang(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase().replace('_', "-");
    let primary = trimmed.split('-').next().unwrap_or("");
    match primary {
        "" | "und" | "unk" => String::new(),
        "eng" => "en".to_string(),
        "jpn" => "ja".to_string(),
        "spa" => "es".to_string(),
        "fre" | "fra" => "fr".to_string(),
        "ger" | "deu" => "de".to_string(),
        "ita" => "it".to_string(),
        "por" => "pt".to_string(),
        "rus" => "ru".to_string(),
        "chi" | "zho" => "zh".to_string(),
        "kor" => "ko".to_string(),
        "ara" => "ar".to_string(),
        "hin" => "hi".to_string(),
        "dut" | "nld" => "nl".to_string(),
        "swe" => "sv".to_string(),
        "nor" | "nob" | "nno" => "no".to_string(),
        "dan" => "da".to_string(),
        "fin" => "fi".to_string(),
        "pol" => "pl".to_string(),
        "tur" => "tr".to_string(),
        "cze" | "ces" => "cs".to_string(),
        "hun" => "hu".to_string(),
        "gre" | "ell" => "el".to_string(),
        "heb" => "he".to_string(),
        "tha" => "th".to_string(),
        "vie" => "vi".to_string(),
        "ind" => "id".to_string(),
        "ukr" => "uk".to_string(),
        "rum" | "ron" => "ro".to_string(),
        "cat" => "ca".to_string(),
        "hrv" => "hr".to_string(),
        "srp" => "sr".to_string(),
        "slk" | "slo" => "sk".to_string(),
        "slv" => "sl".to_string(),
        "bul" => "bg".to_string(),
        "fas" | "per" => "fa".to_string(),
        "msa" | "may" => "ms".to_string(),
        "fil" | "tgl" => "tl".to_string(),
        other => other.to_string(),
    }
}

/// Match `target_index` against Safari/WebKit's `video.audioTracks` list.
/// Returns `Some(ordinal)` only when the native list has more than one track, has the exact same
/// length as `expected`, and every track is consistent in language and label; otherwise `None`
/// forces safe server renegotiation.
pub(crate) fn match_native_audio_track(
    native: &[NativeAudioTrackInfo],
    expected: &[PlayerAudioTrack],
    target_index: i32,
) -> Option<usize> {
    if expected.len() <= 1 || native.len() != expected.len() {
        return None;
    }
    let target_ordinal = expected.iter().position(|t| t.index == target_index)?;
    for (nat, exp) in native.iter().zip(expected.iter()) {
        let nat_lang = canonical_audio_lang(&nat.language);
        let exp_lang = exp
            .language
            .as_deref()
            .map(canonical_audio_lang)
            .unwrap_or_default();
        if !nat_lang.is_empty() && !exp_lang.is_empty() && nat_lang != exp_lang {
            return None;
        }
        let nat_label = nat.label.trim().to_ascii_lowercase();
        let exp_title = exp
            .title
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let exp_display = exp.display_title.trim().to_ascii_lowercase();
        if !nat_label.is_empty() {
            if !exp_title.is_empty() {
                if nat_label != exp_title && nat_label != exp_display {
                    return None;
                }
            } else if nat_lang.is_empty()
                && !exp_display.is_empty()
                && !exp_display.contains(&nat_label)
            {
                return None;
            }
        }
    }
    Some(target_ordinal)
}

#[cfg(target_arch = "wasm32")]
fn is_burn_in_session(session: &PlaybackSession, forced: bool) -> bool {
    if forced {
        return true;
    }
    let Some(idx) = session.selected_subtitle_index else {
        return false;
    };
    session.subtitle_tracks.iter().any(|t| {
        t.index == idx
            && (t.renderer == SubtitleRenderer::BurnIn || t.delivery == SubtitleDelivery::Encode)
    })
}

#[cfg(target_arch = "wasm32")]
fn format_hls_level(width: u32, height: u32, bitrate: u64) -> Option<String> {
    if width == 0 && height == 0 && bitrate == 0 {
        return None;
    }
    let res = if width > 0 && height > 0 {
        format!("{width}x{height}")
    } else {
        String::new()
    };
    let rate = if bitrate >= 1_000_000 {
        format!("{:.1} Mbps", bitrate as f64 / 1_000_000.0)
    } else if bitrate >= 1_000 {
        format!("{} kbps", bitrate / 1_000)
    } else {
        String::new()
    };
    match (res.is_empty(), rate.is_empty()) {
        (false, false) => Some(format!("{res} · {rate}")),
        (false, true) => Some(res),
        (true, false) => Some(rate),
        (true, true) => None,
    }
}

// ---------------------------------------------------------------------------------------------
// Runtime state (wasm32)
// ---------------------------------------------------------------------------------------------

#[cfg(target_arch = "wasm32")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum BackendMode {
    #[default]
    Real,
    Preview,
}

#[cfg(target_arch = "wasm32")]
struct HlsAttachment {
    handle: JsValue,
    url: String,
    _on_manifest: Closure<dyn FnMut()>,
    _on_level: Closure<dyn FnMut(u32, u32, f64)>,
    _on_bandwidth: Closure<dyn FnMut(f64)>,
    _on_error: Closure<dyn FnMut(bool, String, String, u16, String)>,
}

#[cfg(target_arch = "wasm32")]
impl Drop for HlsAttachment {
    fn drop(&mut self) {
        bridge::destroy_hls(&self.handle);
    }
}

#[cfg(target_arch = "wasm32")]
struct DomBindings {
    _listeners: Vec<EventListener>,
    _resize_observer: Option<ResizeObserver>,
    _resize_cb: Option<Closure<dyn FnMut(js_sys::Array)>>,
    airplay_dispose: JsValue,
    _airplay_cb: Option<Closure<dyn FnMut(bool)>>,
    _api_closures: Vec<Box<dyn std::any::Any>>,
}

#[cfg(target_arch = "wasm32")]
impl Drop for DomBindings {
    fn drop(&mut self) {
        if let Some(ro) = self._resize_observer.take() {
            ro.disconnect();
        }
        if !self.airplay_dispose.is_null() && !self.airplay_dispose.is_undefined() {
            bridge::dispose_callback(&self.airplay_dispose);
        }
    }
}

#[cfg(target_arch = "wasm32")]
#[derive(Clone, Copy)]
struct PendingSwitchRestore {
    was_paused: bool,
    playback_rate: f64,
    secondary_subtitle: Option<i32>,
}

#[cfg(target_arch = "wasm32")]
#[derive(Clone, Debug, Default)]
struct SavedSelection {
    media_source_id: Option<String>,
    audio_stream_index: Option<i32>,
    subtitle_stream_index: Option<i32>,
    secondary_subtitle: Option<i32>,
    burn_in_subtitles: bool,
    explicit_audio: bool,
    explicit_subtitle: bool,
}

#[cfg(target_arch = "wasm32")]
struct EngineState {
    instance_id: u64,
    ctrl: PlayerController,
    mode: BackendMode,
    op_gen: u64,
    dom: Option<PlayerDom>,
    dom_bindings: Option<DomBindings>,
    media_session: Option<MediaSessionGuard>,
    caps: Option<ClientMediaCapabilities>,
    pending_open: Option<OpenOptions>,
    pending_attach: Option<(PlaybackSession, PendingSwitchRestore)>,
    saved_selection: Option<SavedSelection>,
    canonical_item_id: Option<String>,
    session: Option<PlaybackSession>,
    reporter: Option<SessionReporter>,
    hls: Option<HlsAttachment>,
    subtitles: SubtitleManager,
    fallback: FallbackFlags,
    current_burn_in: bool,
    bitmap_fallback_indices: HashSet<i32>,
    pending_seek_secs: Option<f64>,
    start_position_applied: bool,
    suppress_next_seek_event: bool,
    want_play: bool,
    play_seq: u64,
    reconnect_attempted_for: Option<String>,
    hls_network_retries: u32,
    hls_network_retry_timer: Option<Timeout>,
    hls_load_watchdog_timer: Option<Timeout>,
    hls_load_settled: bool,
    hls_load_renegotiated: bool,
    hls_media_recovery_attempts: u32,
    playing_since_ms: Option<f64>,
    direct_stream_ready: bool,
    direct_canplay_timer: Option<Timeout>,
    stall_nudge_timer: Option<Timeout>,
    stall_fatal_timer: Option<Timeout>,
    live_refresh_timer: Option<Interval>,
    sleep_timer: Option<Interval>,
    sleep_deadline_ms: Option<f64>,
    subtitle_refresh_gen: u64,
    volume_prefs_timer: Option<Timeout>,
    latest_bandwidth_bps: Option<f64>,
    latest_level: Option<String>,
    latest_video_resolution: Option<(u32, u32)>,
    last_stats_update_ms: f64,
    up_next_dismissed: bool,
    auto_skipped: Vec<i64>,
    from_same_series_nav: bool,
    last_series_id: Option<String>,
    last_audio: Option<RememberedAudio>,
    last_subtitle: Option<RememberedSubtitle>,
}

#[cfg(target_arch = "wasm32")]
impl EngineState {
    fn new(ctrl: PlayerController) -> Self {
        Self {
            instance_id: ctrl.instance_id(),
            ctrl,
            mode: BackendMode::Real,
            op_gen: 0,
            dom: None,
            dom_bindings: None,
            media_session: None,
            caps: None,
            pending_open: None,
            pending_attach: None,
            saved_selection: None,
            canonical_item_id: None,
            session: None,
            reporter: None,
            hls: None,
            subtitles: SubtitleManager::default(),
            fallback: FallbackFlags::default(),
            current_burn_in: false,
            bitmap_fallback_indices: HashSet::new(),
            pending_seek_secs: None,
            start_position_applied: false,
            suppress_next_seek_event: false,
            want_play: false,
            play_seq: 0,
            reconnect_attempted_for: None,
            hls_network_retries: 0,
            hls_network_retry_timer: None,
            hls_load_watchdog_timer: None,
            hls_load_settled: false,
            hls_load_renegotiated: false,
            hls_media_recovery_attempts: 0,
            playing_since_ms: None,
            direct_stream_ready: false,
            direct_canplay_timer: None,
            stall_nudge_timer: None,
            stall_fatal_timer: None,
            live_refresh_timer: None,
            sleep_timer: None,
            sleep_deadline_ms: None,
            subtitle_refresh_gen: 0,
            volume_prefs_timer: None,
            latest_bandwidth_bps: None,
            latest_level: None,
            latest_video_resolution: None,
            last_stats_update_ms: 0.0,
            up_next_dismissed: false,
            auto_skipped: Vec::new(),
            from_same_series_nav: false,
            last_series_id: None,
            last_audio: None,
            last_subtitle: None,
        }
    }

    fn bump_gen(&mut self) -> u64 {
        self.op_gen = self.op_gen.wrapping_add(1);
        self.op_gen
    }

    fn clear_watchdogs(&mut self) {
        self.direct_canplay_timer = None;
        self.stall_nudge_timer = None;
        self.stall_fatal_timer = None;
        self.hls_network_retry_timer = None;
        self.hls_load_watchdog_timer = None;
    }

    fn current_snapshot(&self, is_paused_override: Option<bool>) -> EventSnapshot {
        let paused = is_paused_override
            .unwrap_or_else(|| self.dom.as_ref().map(|d| d.video.paused()).unwrap_or(true));
        let (is_live, start_ticks, offset) = self.session.as_ref().map_or((false, 0, 0), |s| {
            (
                s.is_live,
                s.start_position_ticks,
                s.transcoding_offset_ticks,
            )
        });
        let video_time = self.dom.as_ref().map(|d| d.video.current_time());
        let ctrl_pos = self.ctrl.position_secs.try_get_untracked().unwrap_or(0.0);
        let pos = effective_snapshot_position(
            self.pending_seek_secs,
            self.start_position_applied,
            is_live,
            start_ticks,
            video_time,
            offset,
            ctrl_pos,
        );
        EventSnapshot {
            position_secs: pos,
            is_paused: paused,
            is_muted: self.ctrl.muted.try_get_untracked().unwrap_or(false),
            volume: self.ctrl.volume.try_get_untracked().unwrap_or(1.0),
            audio_stream_index: self.ctrl.selected_audio.try_get_untracked().flatten(),
            subtitle_stream_index: self.ctrl.selected_subtitle.try_get_untracked().flatten(),
            playback_rate: self.ctrl.playback_rate.try_get_untracked().unwrap_or(1.0),
        }
    }

    fn detach_stream(&mut self, report_stop: bool, failed: bool) {
        let stop_snap =
            (report_stop && self.reporter.is_some()).then(|| self.current_snapshot(None));
        self.clear_watchdogs();
        if let Some((pending_sess, _)) = self.pending_attach.take() {
            send_orphan_stop(&pending_sess.item_id, &pending_sess.handle);
        }
        self.pending_seek_secs = None;
        self.start_position_applied = false;
        self.suppress_next_seek_event = false;
        self.want_play = false;
        self.play_seq = self.play_seq.wrapping_add(1);
        self.playing_since_ms = None;
        self.direct_stream_ready = false;
        self.hls_network_retries = 0;
        self.hls_load_settled = false;
        self.hls_media_recovery_attempts = 0;
        self.latest_bandwidth_bps = None;
        self.latest_level = None;
        self.latest_video_resolution = None;
        self.last_stats_update_ms = 0.0;

        if let Some(mut rep) = self.reporter.take() {
            if let Some(snap) = stop_snap {
                rep.send_stop(snap, failed);
            } else {
                rep.retire_replaced();
            }
        }
        self.hls = None;
        self.subtitles.clear_all(self.ctrl, self.dom.as_mut());
        if let Some(dom) = self.dom.as_ref() {
            bridge::set_disable_remote_playback(&dom.video, false);
            bridge::detach_video_element(&dom.video);
        }
        self.session = None;
        media_session::release_wake_lock();
        if let Some(ms) = self.media_session.as_ref() {
            ms.set_playback_state("none");
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn exit_presentation_modes(dom: &PlayerDom) {
    if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
        if doc.fullscreen_element().is_some() {
            doc.exit_fullscreen();
        }
    }
    if bridge::is_webkit_displaying_fullscreen(&dom.video) {
        let _ = bridge::webkit_exit_fullscreen(&dom.video);
    }
    bridge::unlock_orientation();
    if bridge::is_in_pip(&dom.video) {
        bridge::exit_pip();
    }
}

#[cfg(target_arch = "wasm32")]
thread_local! {
    static ENGINE: RefCell<Option<EngineState>> = const { RefCell::new(None) };
    static CACHED_AUTO_BITRATE_MEM: RefCell<Option<(u64, f64)>> = const { RefCell::new(None) };
    static IN_FLIGHT_BITRATE_PROBE: RefCell<Option<Vec<oneshot::Sender<Option<u64>>>>> =
        const { RefCell::new(None) };
}

#[cfg(target_arch = "wasm32")]
#[inline]
fn set_if_changed<T: PartialEq + Send + Sync + 'static>(sig: RwSignal<T>, val: T) {
    if sig.try_with_untracked(|cur| cur != &val) == Some(true) {
        let _ = sig.try_set(val);
    }
}

#[cfg(target_arch = "wasm32")]
#[inline]
fn is_document_visible() -> bool {
    web_sys::window()
        .and_then(|w| w.document())
        .is_none_or(|d| d.visibility_state() == web_sys::VisibilityState::Visible)
}

#[cfg(target_arch = "wasm32")]
fn ensure_engine(ctrl: PlayerController) {
    let id = ctrl.instance_id();
    let replace = ENGINE.with(|slot| slot.borrow().as_ref().is_none_or(|s| s.instance_id != id));
    if replace {
        let old = ENGINE.with(|slot| slot.borrow_mut().take());
        if let Some(mut prev) = old {
            if prev.mode == BackendMode::Preview {
                preview::close(prev.ctrl);
            }
            if let Some(dom) = prev.dom.as_ref() {
                exit_presentation_modes(dom);
                bridge::clear_element_controller_api(&dom.root);
            }
            prev.live_refresh_timer = None;
            prev.detach_stream(true, false);
            prev.dom_bindings = None;
            prev.media_session = None;
            prev.dom = None;
        }
        ENGINE.with(|slot| *slot.borrow_mut() = Some(EngineState::new(ctrl)));
    }
}

#[cfg(target_arch = "wasm32")]
fn is_preview_active(ctrl: PlayerController) -> bool {
    let id = ctrl.instance_id();
    ENGINE.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|s| s.instance_id == id && s.mode == BackendMode::Preview)
    })
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn is_generation_current(instance_id: u64, op_gen: u64) -> bool {
    ENGINE.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|s| s.instance_id == instance_id && s.op_gen == op_gen)
    })
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn is_primary_sub_gen_current(instance_id: u64, op_gen: u64, sub_gen: u64) -> bool {
    ENGINE.with(|slot| {
        slot.borrow().as_ref().is_some_and(|s| {
            s.instance_id == instance_id
                && s.op_gen == op_gen
                && s.subtitles.is_primary_gen(sub_gen)
        })
    })
}

#[cfg(target_arch = "wasm32")]
fn apply_aspect_css(video: &HtmlVideoElement, aspect: AspectMode) {
    let _ =
        web_sys::HtmlElement::style(video).set_property("object-fit", aspect_object_fit(aspect));
}

#[cfg(target_arch = "wasm32")]
fn reset_timeline_signals(ctrl: PlayerController) {
    batch(|| {
        let _ = ctrl.session.try_set(None);
        set_if_changed(ctrl.switching, false);
        set_if_changed(ctrl.autoplay_blocked, false);
        set_if_changed(ctrl.position_secs, 0.0);
        set_if_changed(ctrl.duration_secs, None);
        if ctrl.buffered.try_with_untracked(|b| !b.is_empty()) == Some(true) {
            let _ = ctrl.buffered.try_set(Vec::new());
        }
        set_if_changed(ctrl.seekable, None);
        set_if_changed(ctrl.is_live, false);
        set_if_changed(ctrl.behind_live, false);
        set_if_changed(ctrl.seeking, false);
        if ctrl.active_cues.try_with_untracked(|c| !c.is_empty()) == Some(true) {
            let _ = ctrl.active_cues.try_set(Vec::new());
        }
        if ctrl.secondary_cues.try_with_untracked(|c| !c.is_empty()) == Some(true) {
            let _ = ctrl.secondary_cues.try_set(Vec::new());
        }
        if ctrl.active_segment.try_with_untracked(Option::is_some) == Some(true) {
            let _ = ctrl.active_segment.try_set(None);
        }
        if ctrl.up_next.try_with_untracked(Option::is_some) == Some(true) {
            let _ = ctrl.up_next.try_set(None);
        }
        set_if_changed(ctrl.selected_audio, None);
        set_if_changed(ctrl.selected_subtitle, None);
        set_if_changed(ctrl.secondary_subtitle, None);
        set_if_changed(ctrl.selected_version, None);
        set_if_changed(ctrl.video_size, None);
        let _ = ctrl.stats.try_set(PlaybackStats::default());
    });
}

#[cfg(target_arch = "wasm32")]
fn set_fatal_error(instance_id: u64, op_gen: u64, ctrl: PlayerController, err: PlayerError) {
    let matched = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(state) = guard.as_mut() else {
            return false;
        };
        if state.instance_id != instance_id || state.op_gen != op_gen {
            return false;
        }
        state.detach_stream(true, true);
        true
    });
    if !matched {
        return;
    }
    batch(|| {
        set_if_changed(ctrl.switching, false);
        set_if_changed(ctrl.autoplay_blocked, false);
        let _ = ctrl.error.try_set(Some(err));
        set_if_changed(ctrl.status, PlayerStatus::Error);
    });
}

/// Build an up-to-date [`PlaybackStats`] snapshot even when `ctrl.stats_open` is false (used by
/// "Report a problem" diagnostics and the inspection facade without triggering reactive writes).
#[cfg(target_arch = "wasm32")]
pub(crate) fn snapshot_stats(ctrl: PlayerController) -> PlaybackStats {
    let mut stats = ctrl.stats.try_get_untracked().unwrap_or_default();
    if is_preview_active(ctrl) {
        return stats;
    }
    let instance_id = ctrl.instance_id();
    let live = ENGINE.with(|slot| {
        let guard = slot.borrow();
        let state = guard.as_ref()?;
        if state.instance_id != instance_id {
            return None;
        }
        Some((
            state.latest_bandwidth_bps,
            state.latest_level.clone(),
            state.latest_video_resolution,
            state.dom.as_ref().map(|d| d.video.clone()),
            state
                .session
                .as_ref()
                .map_or(0, |s| s.transcoding_offset_ticks),
        ))
    });
    if let Some((bw, level, res, video_opt, offset_ticks)) = live {
        if let Some(bw) = bw {
            stats.bandwidth_estimate_bps = Some(bw);
        }
        if let Some(level) = level {
            stats.current_level = Some(level);
        }
        if let Some(res) = res {
            stats.video_resolution = Some(res);
        }
        if ctrl.stats_open.try_get_untracked() != Some(true) {
            if let Some(video) = video_opt {
                let q = bridge::read_playback_quality(&video);
                stats.dropped_frames = q.get(0).as_f64().unwrap_or(0.0).max(0.0) as u32;
                stats.total_frames = q.get(1).as_f64().unwrap_or(0.0).max(0.0) as u32;
                let vw = video.video_width();
                let vh = video.video_height();
                if vw > 0 && vh > 0 {
                    stats.video_resolution = Some((vw, vh));
                }
                let pos = session::media_timeline_secs(video.current_time(), offset_ticks);
                let (_, buffer_ahead) = read_quantized_buffered(&video, pos, offset_ticks);
                stats.buffer_ahead_secs = buffer_ahead;
            }
        }
    }
    stats
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn snapshot_stats(
    ctrl: super::controller::PlayerController,
) -> super::controller::PlaybackStats {
    use leptos::prelude::GetUntracked;
    ctrl.stats.try_get_untracked().unwrap_or_default()
}

#[cfg(target_arch = "wasm32")]
fn record_remembered_from_session(state: &mut EngineState, session: &PlaybackSession) {
    let Some(series_id) = state.last_series_id.clone() else {
        return;
    };
    if let Some(audio_idx) = session.selected_audio_index {
        if let Some(track) = session.audio_tracks.iter().find(|t| t.index == audio_idx) {
            state.last_audio = Some(RememberedAudio {
                series_id: series_id.clone(),
                language: track.language.clone(),
                codec: track.codec.clone(),
                title: track.title.clone(),
            });
        }
    }
    state.last_subtitle = match session.selected_subtitle_index {
        Some(sub_idx) => session
            .subtitle_tracks
            .iter()
            .find(|t| t.index == sub_idx)
            .map(|track| RememberedSubtitle {
                series_id,
                off: false,
                language: track.language.clone(),
                codec: track.codec.clone(),
                title: track.title.clone(),
                is_forced: track.is_forced,
                is_hearing_impaired: track.is_hearing_impaired,
            }),
        None => Some(RememberedSubtitle {
            series_id,
            off: true,
            language: None,
            codec: None,
            title: None,
            is_forced: false,
            is_hearing_impaired: false,
        }),
    };
}

// ---------------------------------------------------------------------------------------------
// Mounted-element inspection & command facade (non-enumerable `root.__mchubPlayer`, cleared on
// close; omits stream handles and upstream URLs).
// ---------------------------------------------------------------------------------------------

#[cfg(target_arch = "wasm32")]
fn build_element_api(ctrl: PlayerController) -> (JsValue, Vec<Box<dyn std::any::Any>>) {
    let obj = js_sys::Object::new();
    let mut keep: Vec<Box<dyn std::any::Any>> = Vec::new();

    fn push_fn0(
        obj: &js_sys::Object,
        keep: &mut Vec<Box<dyn std::any::Any>>,
        name: &str,
        f: impl FnMut() + 'static,
    ) {
        let cb = Closure::<dyn FnMut()>::new(f);
        let _ = js_sys::Reflect::set(obj, &JsValue::from_str(name), cb.as_ref());
        keep.push(Box::new(cb));
    }
    fn push_fn1_f64(
        obj: &js_sys::Object,
        keep: &mut Vec<Box<dyn std::any::Any>>,
        name: &str,
        f: impl FnMut(f64) + 'static,
    ) {
        let cb = Closure::<dyn FnMut(f64)>::new(f);
        let _ = js_sys::Reflect::set(obj, &JsValue::from_str(name), cb.as_ref());
        keep.push(Box::new(cb));
    }
    fn push_fn1_val(
        obj: &js_sys::Object,
        keep: &mut Vec<Box<dyn std::any::Any>>,
        name: &str,
        f: impl FnMut(JsValue) + 'static,
    ) {
        let cb = Closure::<dyn FnMut(JsValue)>::new(f);
        let _ = js_sys::Reflect::set(obj, &JsValue::from_str(name), cb.as_ref());
        keep.push(Box::new(cb));
    }

    push_fn0(&obj, &mut keep, "play", move || ctrl.play());
    push_fn0(&obj, &mut keep, "pause", move || ctrl.pause());
    push_fn0(&obj, &mut keep, "togglePlay", move || ctrl.toggle_play());
    push_fn0(&obj, &mut keep, "goLive", move || ctrl.go_live());
    push_fn0(&obj, &mut keep, "skipSegment", move || ctrl.skip_segment());
    push_fn0(&obj, &mut keep, "playNext", move || ctrl.play_next());
    push_fn0(&obj, &mut keep, "playPrevious", move || {
        ctrl.play_previous()
    });
    push_fn0(&obj, &mut keep, "cancelUpNext", move || {
        ctrl.cancel_up_next()
    });
    push_fn0(&obj, &mut keep, "retry", move || ctrl.retry());

    push_fn1_f64(&obj, &mut keep, "seekTo", move |s| {
        if s.is_finite() {
            ctrl.seek_to(s);
        }
    });
    push_fn1_f64(&obj, &mut keep, "seekBy", move |d| {
        if d.is_finite() {
            ctrl.seek_by(d);
        }
    });
    push_fn1_f64(&obj, &mut keep, "setVolume", move |v| {
        if v.is_finite() {
            ctrl.set_volume(v);
        }
    });
    push_fn1_f64(&obj, &mut keep, "setPlaybackRate", move |r| {
        if r.is_finite() {
            ctrl.set_playback_rate(r);
        }
    });
    push_fn1_f64(&obj, &mut keep, "setSubtitleOffset", move |s| {
        if s.is_finite() {
            ctrl.set_subtitle_offset(s);
        }
    });
    push_fn1_f64(&obj, &mut keep, "selectAudio", move |i| {
        if let Some(idx) = parse_finite_i32(i) {
            ctrl.select_audio(idx);
        }
    });

    push_fn1_val(&obj, &mut keep, "setMuted", move |v| {
        ctrl.set_muted(v.as_bool().unwrap_or(false));
    });
    push_fn1_val(&obj, &mut keep, "setStatsOpen", move |v| {
        ctrl.set_stats_open(v.as_bool().unwrap_or(false));
    });
    push_fn1_val(&obj, &mut keep, "selectSubtitle", move |v| {
        if v.is_null() || v.is_undefined() {
            ctrl.select_subtitle(None);
        } else if let Some(idx) = v.as_f64().and_then(parse_finite_i32) {
            ctrl.select_subtitle(Some(idx));
        }
    });
    push_fn1_val(&obj, &mut keep, "selectSecondarySubtitle", move |v| {
        if v.is_null() || v.is_undefined() {
            ctrl.select_secondary_subtitle(None);
        } else if let Some(idx) = v.as_f64().and_then(parse_finite_i32) {
            ctrl.select_secondary_subtitle(Some(idx));
        }
    });
    push_fn1_val(&obj, &mut keep, "setQuality", move |v| {
        if v.is_null() || v.is_undefined() || v.as_string().as_deref() == Some("auto") {
            ctrl.set_quality(QualityPreference::Auto);
        } else if let Some(bps) = v.as_f64().filter(|n| n.is_finite() && *n > 0.0) {
            ctrl.set_quality(QualityPreference::MaxBitrate(bps as u64));
        }
    });
    push_fn1_val(&obj, &mut keep, "selectVersion", move |v| {
        if let Some(msid) = v.as_string() {
            ctrl.select_version(&msid);
        }
    });
    push_fn1_val(&obj, &mut keep, "setAspect", move |v| {
        let mode = match v.as_string().as_deref() {
            Some("cover") => AspectMode::Cover,
            Some("fill") => AspectMode::Fill,
            _ => AspectMode::Auto,
        };
        ctrl.set_aspect(mode);
    });
    push_fn1_val(&obj, &mut keep, "start", move |v| {
        if let Some(s) = v.as_string() {
            let at = match s.as_str() {
                "resume" => StartAt::Resume,
                _ => StartAt::Beginning,
            };
            ctrl.start(at);
        } else if v.is_null() || v.is_undefined() {
            ctrl.start(StartAt::Beginning);
        } else if let Some(secs) = v.as_f64().filter(|n| n.is_finite() && *n >= 0.0) {
            ctrl.start(StartAt::Seconds(secs));
        }
    });
    push_fn1_val(&obj, &mut keep, "playItem", move |v| {
        if let Some(id) = v.as_string() {
            ctrl.play_item(&id, Some(StartAt::Beginning));
        }
    });

    let snapshot_cb = Closure::<dyn FnMut() -> String>::new(move || {
        let status = ctrl
            .status
            .try_get_untracked()
            .map(|s| format!("{s:?}"))
            .unwrap_or_default();
        let error = ctrl.error.try_get_untracked().flatten().map(|e| {
            serde_json::json!({
                "title": e.title,
                "detail": e.detail,
                "recoverable": e.recoverable,
                "code": format!("{:?}", e.code),
            })
        });
        let item_id = ctrl
            .item
            .try_with_untracked(|i| i.as_ref().map(|r| r.item.id.clone()))
            .flatten();
        let (play_method, audio_tracks, subtitle_tracks) = ctrl
            .session
            .try_with_untracked(|s| match s.as_ref() {
                Some(sess) => (
                    Some(format!("{:?}", sess.play_method)),
                    sess.audio_tracks
                        .iter()
                        .map(|t| {
                            serde_json::json!({
                                "index": t.index,
                                "language": t.language,
                                "codec": t.codec,
                                "displayTitle": t.display_title,
                            })
                        })
                        .collect::<Vec<_>>(),
                    sess.subtitle_tracks
                        .iter()
                        .map(|t| {
                            serde_json::json!({
                                "index": t.index,
                                "language": t.language,
                                "codec": t.codec,
                                "renderer": format!("{:?}", t.renderer),
                                "displayTitle": t.display_title,
                            })
                        })
                        .collect::<Vec<_>>(),
                ),
                None => (None, Vec::new(), Vec::new()),
            })
            .unwrap_or_default();
        let active_cues: Vec<serde_json::Value> = ctrl
            .active_cues
            .try_get_untracked()
            .unwrap_or_default()
            .into_iter()
            .map(|c| {
                serde_json::json!({
                    "id": c.id,
                    "text": c.text,
                    "startSecs": c.start_secs,
                    "endSecs": c.end_secs,
                })
            })
            .collect();
        let secondary_cues: Vec<serde_json::Value> = ctrl
            .secondary_cues
            .try_get_untracked()
            .unwrap_or_default()
            .into_iter()
            .map(|c| {
                serde_json::json!({
                    "id": c.id,
                    "text": c.text,
                    "startSecs": c.start_secs,
                    "endSecs": c.end_secs,
                })
            })
            .collect();
        let stats = snapshot_stats(ctrl);
        let mode = if is_preview_active(ctrl) {
            "preview"
        } else {
            "real"
        };
        serde_json::json!({
            "mode": mode,
            "status": status,
            "autoplayBlocked": ctrl.autoplay_blocked.try_get_untracked().unwrap_or(false),
            "error": error,
            "itemId": item_id,
            "positionSecs": ctrl.position_secs.try_get_untracked().unwrap_or(0.0),
            "durationSecs": ctrl.duration_secs.try_get_untracked().flatten(),
            "isLive": ctrl.is_live.try_get_untracked().unwrap_or(false),
            "behindLive": ctrl.behind_live.try_get_untracked().unwrap_or(false),
            "switching": ctrl.switching.try_get_untracked().unwrap_or(false),
            "playMethod": play_method,
            "engine": stats.engine,
            "volume": ctrl.volume.try_get_untracked().unwrap_or(1.0),
            "muted": ctrl.muted.try_get_untracked().unwrap_or(false),
            "playbackRate": ctrl.playback_rate.try_get_untracked().unwrap_or(1.0),
            "selectedAudio": ctrl.selected_audio.try_get_untracked().flatten(),
            "selectedSubtitle": ctrl.selected_subtitle.try_get_untracked().flatten(),
            "secondarySubtitle": ctrl.secondary_subtitle.try_get_untracked().flatten(),
            "subtitleOffsetSecs": ctrl.subtitle_offset_secs.try_get_untracked().unwrap_or(0.0),
            "audioTracks": audio_tracks,
            "subtitleTracks": subtitle_tracks,
            "activeCues": active_cues,
            "secondaryCues": secondary_cues,
            "activeSegment": ctrl.active_segment.try_get_untracked().flatten(),
            "upNext": ctrl.up_next.try_get_untracked().flatten().map(|u| serde_json::json!({
                "id": u.entry.id,
                "countdownSecs": u.countdown_secs,
                "reason": format!("{:?}", u.reason),
            })),
            "aspect": ctrl.aspect.try_get_untracked().unwrap_or_default(),
            "estimatedAutoBitrate": ctrl.estimated_auto_bitrate.try_get_untracked().flatten(),
            "stats": {
                "engine": stats.engine,
                "droppedFrames": stats.dropped_frames,
                "totalFrames": stats.total_frames,
                "bufferAheadSecs": stats.buffer_ahead_secs,
                "bandwidthEstimateBps": stats.bandwidth_estimate_bps,
                "videoResolution": stats.video_resolution,
                "currentLevel": stats.current_level,
                "hasServer": stats.server.is_some(),
            },
        })
        .to_string()
    });
    let _ = js_sys::Reflect::set(&obj, &JsValue::from_str("snapshot"), snapshot_cb.as_ref());
    keep.push(Box::new(snapshot_cb));

    (obj.into(), keep)
}

// ---------------------------------------------------------------------------------------------
// Commands (wasm32 implementations)
// ---------------------------------------------------------------------------------------------

#[cfg(target_arch = "wasm32")]
pub(super) fn attach(ctrl: PlayerController, dom: PlayerDom) {
    ensure_engine(ctrl);
    if is_preview_active(ctrl) {
        preview::attach(ctrl, dom.clone());
    }

    let instance_id = ctrl.instance_id();
    let volume = ctrl
        .volume
        .try_get_untracked()
        .unwrap_or(1.0)
        .clamp(0.0, 1.0);
    let muted = ctrl.muted.try_get_untracked().unwrap_or(false);
    let rate = ctrl.playback_rate.try_get_untracked().unwrap_or(1.0);
    let aspect = ctrl.aspect.try_get_untracked().unwrap_or_default();

    dom.video.set_volume(volume);
    dom.video.set_muted(muted);
    dom.video.set_playback_rate(rate);
    apply_aspect_css(&dom.video, aspect);
    let _ = ctrl
        .pip_supported
        .try_set(bridge::is_pip_supported(&dom.video));

    // Drop any previous MediaSessionGuard before installing the new one so its Drop
    // (`clear_media_session`) cannot wipe the newly installed handlers or metadata.
    let old_media_session = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id {
            return None;
        }
        state.media_session.take()
    });
    drop(old_media_session);

    let bindings = install_dom_listeners(instance_id, ctrl, &dom);
    let ms = MediaSessionGuard::install(ctrl);
    if let Some(item) = ctrl.item.try_get_untracked().flatten() {
        ms.set_metadata(&item.item);
    }

    let pending = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id {
            return None;
        }
        state.dom_bindings = None;
        state.dom = Some(dom);
        state.dom_bindings = Some(bindings);
        state.media_session = Some(ms);
        let op_gen = state.op_gen;
        state.pending_attach.take().map(|p| (op_gen, p.0, p.1))
    });

    if let Some((op_gen, session, restore)) = pending {
        attach_session_to_dom(instance_id, op_gen, ctrl, session, restore);
    }
}

#[cfg(target_arch = "wasm32")]
fn install_dom_listeners(instance_id: u64, ctrl: PlayerController, dom: &PlayerDom) -> DomBindings {
    let mut listeners = Vec::new();
    let video = dom.video.clone();

    let push_video =
        |listeners: &mut Vec<EventListener>, event: &'static str, mut handler: Box<dyn FnMut()>| {
            let target: &web_sys::EventTarget = video.as_ref();
            listeners.push(EventListener::new(target, event, move |_| {
                if is_preview_active(ctrl) {
                    return;
                }
                handler();
            }));
        };

    push_video(
        &mut listeners,
        "loadedmetadata",
        Box::new(move || on_loaded_metadata(instance_id, ctrl)),
    );
    push_video(
        &mut listeners,
        "loadeddata",
        Box::new(move || on_loaded_data(instance_id, ctrl)),
    );
    push_video(
        &mut listeners,
        "canplay",
        Box::new(move || on_can_play(instance_id, ctrl)),
    );
    push_video(
        &mut listeners,
        "playing",
        Box::new(move || on_playing(instance_id, ctrl)),
    );
    push_video(
        &mut listeners,
        "pause",
        Box::new(move || on_pause(instance_id, ctrl)),
    );
    push_video(
        &mut listeners,
        "waiting",
        Box::new(move || on_waiting(instance_id, ctrl)),
    );
    push_video(
        &mut listeners,
        "seeking",
        Box::new(move || {
            set_if_changed(ctrl.seeking, true);
        }),
    );
    push_video(
        &mut listeners,
        "seeked",
        Box::new(move || on_seeked(instance_id, ctrl)),
    );
    push_video(
        &mut listeners,
        "timeupdate",
        Box::new(move || on_time_update(instance_id, ctrl)),
    );
    push_video(
        &mut listeners,
        "progress",
        Box::new(move || sync_buffered(instance_id, ctrl)),
    );
    push_video(
        &mut listeners,
        "durationchange",
        Box::new(move || sync_duration(instance_id, ctrl)),
    );
    push_video(
        &mut listeners,
        "resize",
        Box::new(move || on_video_resize(instance_id, ctrl)),
    );
    push_video(
        &mut listeners,
        "volumechange",
        Box::new(move || on_video_volume_change(instance_id, ctrl)),
    );
    push_video(
        &mut listeners,
        "ratechange",
        Box::new(move || on_video_rate_change(instance_id, ctrl)),
    );
    push_video(
        &mut listeners,
        "ended",
        Box::new(move || on_video_ended(instance_id, ctrl)),
    );
    push_video(
        &mut listeners,
        "error",
        Box::new(move || on_video_error(instance_id, ctrl)),
    );
    push_video(
        &mut listeners,
        "enterpictureinpicture",
        Box::new(move || {
            let _ = ctrl.pip.try_set(true);
        }),
    );
    push_video(
        &mut listeners,
        "leavepictureinpicture",
        Box::new(move || {
            let _ = ctrl.pip.try_set(false);
        }),
    );
    push_video(
        &mut listeners,
        "webkitbeginfullscreen",
        Box::new(move || on_webkit_fullscreen(instance_id, ctrl, true)),
    );
    push_video(
        &mut listeners,
        "webkitendfullscreen",
        Box::new(move || on_webkit_fullscreen(instance_id, ctrl, false)),
    );

    if let Some(window) = web_sys::window() {
        let win_target: &web_sys::EventTarget = window.as_ref();
        listeners.push(EventListener::new(win_target, "pagehide", move |_| {
            on_pagehide(instance_id);
        }));
        listeners.push(EventListener::new(win_target, "pageshow", move |ev| {
            let persisted = js_sys::Reflect::get(ev.as_ref(), &JsValue::from_str("persisted"))
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if persisted {
                on_pageshow_persisted(instance_id, ctrl);
            }
        }));
        if let Some(document) = window.document() {
            let doc_target: &web_sys::EventTarget = document.as_ref();
            listeners.push(EventListener::new(
                doc_target,
                "fullscreenchange",
                move |_| {
                    let is_fs = web_sys::window()
                        .and_then(|w| w.document())
                        .is_some_and(|d| d.fullscreen_element().is_some());
                    let _ = ctrl.fullscreen.try_set(is_fs);
                    if !is_fs {
                        bridge::unlock_orientation();
                    }
                    on_video_resize(instance_id, ctrl);
                },
            ));
            listeners.push(EventListener::new(
                doc_target,
                "visibilitychange",
                move |_| {
                    let visible = is_document_visible();
                    if visible {
                        if ctrl.status.try_get_untracked() == Some(PlayerStatus::Playing) {
                            media_session::acquire_wake_lock();
                        }
                        ENGINE.with(|slot| {
                            if let Some(state) = slot.borrow_mut().as_mut() {
                                if state.instance_id == instance_id
                                    && state.mode == BackendMode::Real
                                    && state.subtitles.has_text_tracks()
                                {
                                    if let Some(dom) = state.dom.as_ref() {
                                        let is_playing = !dom.video.paused() && !dom.video.ended();
                                        if is_playing {
                                            let offset = state
                                                .session
                                                .as_ref()
                                                .map_or(0, |s| s.transcoding_offset_ticks);
                                            let pos = session::media_timeline_secs(
                                                dom.video.current_time(),
                                                offset,
                                            );
                                            let rate = dom.video.playback_rate();
                                            state.subtitles.sync_text_cues_and_schedule(
                                                instance_id,
                                                ctrl,
                                                pos,
                                                rate,
                                                true,
                                            );
                                        }
                                    }
                                }
                            }
                        });
                    } else {
                        ENGINE.with(|slot| {
                            if let Some(state) = slot.borrow_mut().as_mut() {
                                if state.instance_id == instance_id {
                                    state.subtitles.stop_timer();
                                }
                            }
                        });
                    }
                },
            ));
        }
    }

    let resize_cb = Closure::<dyn FnMut(js_sys::Array)>::new(move |_: js_sys::Array| {
        if !is_preview_active(ctrl) {
            on_video_resize(instance_id, ctrl);
        }
    });
    let resize_observer = ResizeObserver::new(resize_cb.as_ref().unchecked_ref()).ok();
    if let Some(ro) = resize_observer.as_ref() {
        ro.observe(&dom.video);
    }

    let airplay_cb = Closure::<dyn FnMut(bool)>::new(move |available: bool| {
        let _ = ctrl.airplay_available.try_set(available);
    });
    let airplay_dispose =
        bridge::attach_airplay_listener(&dom.video, airplay_cb.as_ref().unchecked_ref());

    let (api_obj, api_closures) = build_element_api(ctrl);
    bridge::set_element_controller_api(&dom.root, &api_obj);

    DomBindings {
        _listeners: listeners,
        _resize_observer: resize_observer,
        _resize_cb: Some(resize_cb),
        airplay_dispose,
        _airplay_cb: Some(airplay_cb),
        _api_closures: api_closures,
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn open(ctrl: PlayerController, item_id: &str, opts: OpenOptions) {
    open_inner(ctrl, item_id, opts, false);
}

#[cfg(target_arch = "wasm32")]
fn open_inner(ctrl: PlayerController, item_id: &str, opts: OpenOptions, preserve_series_nav: bool) {
    ensure_engine(ctrl);
    let instance_id = ctrl.instance_id();
    let was_preview = is_preview_active(ctrl);
    if was_preview {
        preview::close(ctrl);
    }

    let op_gen = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut().expect("engine initialized");
        let gen = state.bump_gen();
        state.live_refresh_timer = None;
        state.subtitle_refresh_gen = state.subtitle_refresh_gen.wrapping_add(1);
        state.detach_stream(!was_preview, false);
        state.canonical_item_id = None;
        state.pending_open = None;
        state.saved_selection = None;
        state.fallback = FallbackFlags::default();
        state.current_burn_in = false;
        state.bitmap_fallback_indices.clear();
        state.reconnect_attempted_for = None;
        state.hls_load_renegotiated = false;
        state.up_next_dismissed = false;
        state.auto_skipped.clear();
        state.from_same_series_nav = preserve_series_nav;
        if !preserve_series_nav {
            state.last_series_id = None;
            state.last_audio = None;
            state.last_subtitle = None;
        }
        state.mode = BackendMode::Real;
        gen
    });

    reset_timeline_signals(ctrl);
    let _ = ctrl.error.try_set(None);
    let _ = ctrl.item.try_set(None);
    let _ = ctrl.is_favorite.try_set(false);
    let _ = ctrl.is_played.try_set(false);
    let _ = ctrl.favorite_busy.try_set(false);
    let _ = ctrl.played_busy.try_set(false);
    let _ = ctrl.subtitles_refreshing.try_set(false);

    if !is_safe_media_id(item_id) {
        let _ = ctrl.requested_item_id.try_set(None);
        let _ = ctrl.error.try_set(Some(PlayerError {
            title: "This title isn't available to play".into(),
            detail: "The media link isn't valid.".into(),
            recoverable: false,
            code: PlayerErrorCode::NotFound,
        }));
        let _ = ctrl.status.try_set(PlayerStatus::Error);
        return;
    }

    // Write requested_item_id synchronously before any async fetch (§7.11).
    let _ = ctrl.requested_item_id.try_set(Some(item_id.to_string()));
    let _ = ctrl.status.try_set(PlayerStatus::LoadingItem);

    if item_id.starts_with("preview-") {
        match ctrl.demo_mode() {
            Some(true) => {
                enter_preview(instance_id, ctrl, item_id, opts);
                return;
            }
            Some(false) => {}
            None => {
                let id_owned = item_id.to_string();
                spawn_local(async move {
                    let demo = match api::api_get::<PublicConfig>("/api/hub/config").await {
                        Ok(cfg) => {
                            let flag = cfg.demo_mode;
                            ctrl.cache_public_config(cfg);
                            flag
                        }
                        Err(_) => false,
                    };
                    if !is_generation_current(instance_id, op_gen) {
                        return;
                    }
                    if should_use_preview(demo, &id_owned) {
                        enter_preview(instance_id, ctrl, &id_owned, opts);
                    } else {
                        warm_startup_probes(instance_id, ctrl);
                        fetch_and_open_real(instance_id, op_gen, ctrl, id_owned, opts).await;
                    }
                });
                return;
            }
        }
    }

    let id_owned = item_id.to_string();
    warm_startup_probes(instance_id, ctrl);
    spawn_local(async move {
        fetch_and_open_real(instance_id, op_gen, ctrl, id_owned, opts).await;
    });
}

#[cfg(target_arch = "wasm32")]
fn warm_startup_probes(instance_id: u64, ctrl: PlayerController) {
    // 1. Warm capabilities in parallel with `GET /player` (instant <0.1 ms on warm tabs via
    //    `sessionStorage`, deduplicated across concurrent callers).
    if let Some(cached) = capabilities::cached_capabilities_sync() {
        ENGINE.with(|slot| {
            if let Some(state) = slot.borrow_mut().as_mut() {
                if state.instance_id == instance_id && state.caps.is_none() {
                    state.caps = Some(cached);
                }
            }
        });
    } else {
        spawn_local(async move {
            let probed = capabilities::probe_capabilities().await;
            ENGINE.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    if state.instance_id == instance_id && state.caps.is_none() {
                        state.caps = Some(probed);
                    }
                }
            });
        });
    }

    // 2. When Auto quality is active and the bitrate cache is cold, kick off the single
    //    non-blocking early-stopping streaming probe concurrently with `GET /player`.
    if ctrl.quality.try_get_untracked().unwrap_or_default() == QualityPreference::Auto {
        start_background_bitrate_probe(ctrl);
    }
}

#[cfg(target_arch = "wasm32")]
fn maybe_preload_hls_module(instance_id: u64) {
    if !(bridge::has_media_source() || bridge::has_managed_media_source()) {
        return;
    }
    let is_ios = ENGINE
        .with(|slot| {
            slot.borrow()
                .as_ref()
                .filter(|s| s.instance_id == instance_id)
                .and_then(|s| s.caps.as_ref())
                .map(|c| c.is_ios)
        })
        .or_else(|| capabilities::cached_capabilities_sync().map(|c| c.is_ios))
        .unwrap_or(false);
    if !is_ios {
        bridge::preload_hls_module();
    }
}

#[cfg(target_arch = "wasm32")]
fn enter_preview(instance_id: u64, ctrl: PlayerController, item_id: &str, opts: OpenOptions) {
    let dom = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id {
            return None;
        }
        state.mode = BackendMode::Preview;
        state.dom.clone()
    });
    if let Some(dom) = dom {
        preview::attach(ctrl, dom);
    }
    preview::open(ctrl, item_id, opts);
}

#[cfg(target_arch = "wasm32")]
async fn fetch_and_open_real(
    instance_id: u64,
    op_gen: u64,
    ctrl: PlayerController,
    requested_id: String,
    opts: OpenOptions,
) {
    let url = player_paths::player_item(&requested_id);
    let item_resp = match api::api_get::<PlayerItemResponse>(&url).await {
        Ok(resp) => resp,
        Err(err) => {
            if is_generation_current(instance_id, op_gen) {
                let _ = ctrl.error.try_set(Some(map_api_error(&err)));
                let _ = ctrl.status.try_set(PlayerStatus::Error);
            }
            return;
        }
    };
    if !is_generation_current(instance_id, op_gen) {
        return;
    }

    let canonical_id = if item_resp.item.id.is_empty() {
        requested_id.clone()
    } else {
        item_resp.item.id.clone()
    };
    if canonical_id != requested_id && is_safe_media_id(&canonical_id) {
        // Series/season resolved to a concrete episode: sync URL without remounting/reopening.
        let _ = ctrl.requested_item_id.try_set(Some(canonical_id.clone()));
        ctrl.replace_path(&format!("/watch/{canonical_id}"));
    }

    let has_resume = item_resp.item.resume_position_ticks > 0;
    let is_live = item_resp.live.is_some();
    let new_series_id = item_resp.item.series_id.clone();

    ENGINE.with(|slot| {
        if let Some(state) = slot.borrow_mut().as_mut() {
            if state.instance_id == instance_id && state.op_gen == op_gen {
                let same_series = state.from_same_series_nav
                    && state.last_series_id.is_some()
                    && state.last_series_id == new_series_id;
                state.from_same_series_nav = same_series;
                state.last_series_id = new_series_id;
                if !same_series {
                    state.last_audio = None;
                    state.last_subtitle = None;
                }
                state.canonical_item_id = Some(canonical_id.clone());
                state.pending_open = Some(opts.clone());
                if let Some(ms) = state.media_session.as_ref() {
                    ms.set_metadata(&item_resp.item);
                }
                if is_live {
                    let cid = canonical_id.clone();
                    state.live_refresh_timer =
                        Some(Interval::new(LIVE_PROGRAM_REFRESH_MS, move || {
                            refresh_live_program(instance_id, ctrl, cid.clone());
                        }));
                }
            }
        }
    });

    if is_live {
        maybe_preload_hls_module(instance_id);
    }

    if let Some(source) = opts.media_source_id.clone() {
        let _ = ctrl.selected_version.try_set(Some(source));
    }
    set_if_changed(ctrl.is_live, is_live);
    set_if_changed(ctrl.is_favorite, item_resp.item.is_favorite);
    set_if_changed(ctrl.is_played, item_resp.item.played);
    set_if_changed(ctrl.favorite_busy, false);
    set_if_changed(ctrl.played_busy, false);
    if ctrl.sleep_timer_mode.try_get_untracked() == Some(SleepTimerMode::EndOfEpisode)
        && (is_live || item_resp.item.kind != MediaKind::Episode)
    {
        set_sleep_timer(ctrl, SleepTimerMode::Off);
    }
    let _ = ctrl.item.try_set(Some(item_resp));

    match opts.start {
        Some(at) if opts.user_initiated => start(ctrl, at),
        None if opts.user_initiated && (!has_resume || is_live) => start(ctrl, StartAt::Beginning),
        _ => {
            maybe_preload_hls_module(instance_id);
            set_if_changed(ctrl.autoplay_blocked, false);
            set_if_changed(ctrl.status, PlayerStatus::AwaitingStart);
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn refresh_live_program(instance_id: u64, ctrl: PlayerController, item_id: String) {
    spawn_local(async move {
        let url = player_paths::player_item(&item_id);
        let Ok(updated) = api::api_get::<PlayerItemResponse>(&url).await else {
            return;
        };
        let changed = ctrl
            .item
            .try_with_untracked(|cur| cur.as_ref() != Some(&updated))
            == Some(true);
        if !changed {
            return;
        }
        let still_same_item = ENGINE.with(|slot| {
            let guard = slot.borrow();
            let Some(state) = guard.as_ref() else {
                return false;
            };
            if state.instance_id != instance_id
                || state.mode != BackendMode::Real
                || state.canonical_item_id.as_deref() != Some(item_id.as_str())
            {
                return false;
            }
            if let Some(ms) = state.media_session.as_ref() {
                ms.set_metadata(&updated.item);
            }
            true
        });
        if still_same_item {
            let _ = ctrl.item.try_set(Some(updated));
        }
    });
}

#[cfg(target_arch = "wasm32")]
#[derive(serde::Deserialize)]
struct StreamBitrateProbeResult {
    bytes: u64,
    elapsed_ms: f64,
}

#[cfg(target_arch = "wasm32")]
struct InFlightBitrateGuard {
    finished: bool,
}

#[cfg(target_arch = "wasm32")]
impl Drop for InFlightBitrateGuard {
    fn drop(&mut self) {
        if !self.finished {
            IN_FLIGHT_BITRATE_PROBE.with(|slot| {
                let _ = slot.borrow_mut().take();
            });
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn cached_auto_bitrate_fresh(now_ms: f64) -> Option<u64> {
    let mem = CACHED_AUTO_BITRATE_MEM.with(|slot| {
        let mut guard = slot.borrow_mut();
        if let Some((bps, measured_at_ms)) = *guard {
            if prefs::is_auto_bitrate_fresh(measured_at_ms, now_ms) {
                return Some(bps);
            }
            *guard = None;
        }
        None
    });
    if mem.is_some() {
        return mem;
    }
    let (bps, measured_at_ms) = prefs::load_cached_auto_bitrate_entry(now_ms)?;
    CACHED_AUTO_BITRATE_MEM.with(|slot| *slot.borrow_mut() = Some((bps, measured_at_ms)));
    Some(bps)
}

#[cfg(target_arch = "wasm32")]
fn start_background_bitrate_probe(ctrl: PlayerController) {
    let now_ms = js_sys::Date::now();
    if let Some(bps) = cached_auto_bitrate_fresh(now_ms) {
        set_if_changed(ctrl.estimated_auto_bitrate, Some(bps));
        return;
    }
    let should_spawn = IN_FLIGHT_BITRATE_PROBE.with(|slot| {
        let mut guard = slot.borrow_mut();
        if guard.is_some() {
            false
        } else {
            *guard = Some(Vec::new());
            true
        }
    });
    if !should_spawn {
        return;
    }

    spawn_local(async move {
        let mut guard = InFlightBitrateGuard { finished: false };
        let url = player_paths::bitrate_test(AUTO_BITRATE_PROBE_BYTES);
        let measured = JsFuture::from(bridge::stream_bitrate_probe(
            &url,
            prefs::MAX_AUTO_BITRATE_BPS as f64,
            prefs::AUTO_BITRATE_SAFETY_FACTOR,
        ))
        .await
        .ok()
        .and_then(|v| v.as_string())
        .filter(|s| !s.is_empty())
        .and_then(|json| serde_json::from_str::<StreamBitrateProbeResult>(&json).ok())
        .and_then(|res| prefs::compute_auto_bitrate_bps(res.bytes, res.elapsed_ms));

        if let Some(bps) = measured {
            let measured_at = js_sys::Date::now();
            CACHED_AUTO_BITRATE_MEM.with(|slot| *slot.borrow_mut() = Some((bps, measured_at)));
            prefs::save_cached_auto_bitrate_at(bps, measured_at);
            set_if_changed(ctrl.estimated_auto_bitrate, Some(bps));
        }

        guard.finished = true;
        let waiters = IN_FLIGHT_BITRATE_PROBE
            .with(|slot| slot.borrow_mut().take())
            .unwrap_or_default();
        for tx in waiters {
            let _ = tx.send(measured);
        }
    });
}

#[cfg(target_arch = "wasm32")]
async fn resolve_max_bitrate(ctrl: PlayerController, quality: QualityPreference) -> Option<u64> {
    match quality {
        QualityPreference::MaxBitrate(bps) => Some(bps),
        QualityPreference::Auto => {
            if let Some(bps) = cached_auto_bitrate_fresh(js_sys::Date::now()) {
                set_if_changed(ctrl.estimated_auto_bitrate, Some(bps));
                return Some(bps);
            }
            start_background_bitrate_probe(ctrl);
            let waiter = IN_FLIGHT_BITRATE_PROBE.with(|slot| {
                let mut guard = slot.borrow_mut();
                guard.as_mut().map(|waiters| {
                    let (tx, rx) = oneshot::channel();
                    waiters.push(tx);
                    rx
                })
            });
            if let Some(rx) = waiter {
                let budget = TimeoutFuture::new(AUTO_BITRATE_WAIT_BUDGET_MS);
                futures::pin_mut!(rx);
                futures::pin_mut!(budget);
                match select(rx, budget).await {
                    Either::Left((Ok(Some(bps)), _)) => {
                        set_if_changed(ctrl.estimated_auto_bitrate, Some(bps));
                        return Some(bps);
                    }
                    Either::Left((Ok(None) | Err(_), _)) => {}
                    Either::Right((_, _)) => {
                        // Wait budget elapsed: let the background streaming probe finish and cache
                        // for subsequent plays/switches, and seed immediately so `POST /playback`
                        // is never blocked.
                    }
                }
            }
            if let Some(bps) = cached_auto_bitrate_fresh(js_sys::Date::now()) {
                set_if_changed(ctrl.estimated_auto_bitrate, Some(bps));
                return Some(bps);
            }
            seed_bitrate_from_downlink_bps(bridge::read_navigator_downlink_bps())
        }
    }
}

#[cfg(target_arch = "wasm32")]
struct SwitchSpec {
    item_id: String,
    start_position_ticks: Option<i64>,
    media_source_id: Option<String>,
    audio_stream_index: Option<i32>,
    subtitle_stream_index: Option<i32>,
    burn_in_subtitles: bool,
    replaces_handle: Option<String>,
    reason: PlaybackStartReason,
    is_switch: bool,
    explicit_audio: bool,
    explicit_subtitle: bool,
    restore: PendingSwitchRestore,
}

#[cfg(target_arch = "wasm32")]
fn begin_negotiation(ctrl: PlayerController, spec: SwitchSpec) {
    let instance_id = ctrl.instance_id();
    let (op_gen, fallback, cached_caps) = match ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id {
            return None;
        }
        let gen = state.bump_gen();
        state.clear_watchdogs();
        state.saved_selection = Some(SavedSelection {
            media_source_id: spec.media_source_id.clone(),
            audio_stream_index: spec.audio_stream_index,
            subtitle_stream_index: spec.subtitle_stream_index,
            secondary_subtitle: spec.restore.secondary_subtitle,
            burn_in_subtitles: spec.burn_in_subtitles,
            explicit_audio: spec.explicit_audio,
            explicit_subtitle: spec.explicit_subtitle,
        });
        if !spec.is_switch {
            state.detach_stream(true, false);
        }
        Some((gen, state.fallback, state.caps.clone()))
    }) {
        Some(v) => v,
        None => return,
    };

    let _ = ctrl.error.try_set(None);
    let _ = ctrl.autoplay_blocked.try_set(false);
    if spec.is_switch {
        let _ = ctrl.switching.try_set(true);
    } else {
        let _ = ctrl.status.try_set(PlayerStatus::Negotiating);
    }

    let quality = ctrl.quality.try_get_untracked().unwrap_or_default();
    spawn_local(async move {
        let caps = match cached_caps {
            Some(c) => c,
            None => {
                let probed = capabilities::probe_capabilities().await;
                ENGINE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        if state.instance_id == instance_id {
                            state.caps = Some(probed.clone());
                        }
                    }
                });
                probed
            }
        };
        if !is_generation_current(instance_id, op_gen) {
            return;
        }
        let max_streaming_bitrate = resolve_max_bitrate(ctrl, quality).await;
        if !is_generation_current(instance_id, op_gen) {
            return;
        }

        let req = build_playback_start_request(NegotiateParams {
            capabilities: caps.clone(),
            start_position_ticks: spec.start_position_ticks,
            media_source_id: spec.media_source_id.clone(),
            audio_stream_index: spec.audio_stream_index,
            subtitle_stream_index: spec.subtitle_stream_index,
            max_streaming_bitrate,
            fallback,
            burn_in_subtitles: spec.burn_in_subtitles,
            replaces_handle: spec.replaces_handle.clone(),
            reason: spec.reason,
        });
        let url = player_paths::playback_start(&spec.item_id);
        let mut session = match api::api_post::<_, PlaybackSession>(&url, &req).await {
            Ok(s) => s,
            Err(err) => {
                if !is_generation_current(instance_id, op_gen) {
                    return;
                }
                if spec.is_switch
                    && spec.reason != PlaybackStartReason::Reconnect
                    && err.status == 404
                    && err.code == "handle_expired"
                {
                    if let Some(old_h) = spec.replaces_handle.as_deref() {
                        on_handle_expired(instance_id, op_gen, old_h);
                        return;
                    }
                }
                set_fatal_error(instance_id, op_gen, ctrl, map_api_error(&err));
                return;
            }
        };
        if !is_generation_current(instance_id, op_gen) {
            send_orphan_stop(&session.item_id, &session.handle);
            return;
        }

        let mut burn_in = is_burn_in_session(&session, spec.burn_in_subtitles);

        // §7.4: Match remembered audio/subtitle selections within the same series and renegotiate
        // before attaching media if the preferred track differs from the server default.
        if spec.reason == PlaybackStartReason::Initial {
            let remembered_override = compute_remembered_override(
                instance_id,
                ctrl,
                &session,
                spec.explicit_audio,
                spec.explicit_subtitle,
            );
            if let Some((want_audio, want_sub, want_burn_in)) = remembered_override {
                let re_req = build_playback_start_request(NegotiateParams {
                    capabilities: caps,
                    start_position_ticks: spec.start_position_ticks,
                    media_source_id: Some(session.media_source_id.clone()),
                    audio_stream_index: want_audio,
                    subtitle_stream_index: Some(want_sub.unwrap_or(-1)),
                    max_streaming_bitrate,
                    fallback,
                    burn_in_subtitles: want_burn_in,
                    replaces_handle: Some(session.handle.clone()),
                    reason: PlaybackStartReason::TrackChange,
                });
                match api::api_post::<_, PlaybackSession>(&url, &re_req).await {
                    Ok(switched) => {
                        if !is_generation_current(instance_id, op_gen) {
                            send_orphan_stop(&switched.item_id, &switched.handle);
                            return;
                        }
                        session = switched;
                        burn_in = is_burn_in_session(&session, want_burn_in);
                    }
                    Err(_) => {
                        if !is_generation_current(instance_id, op_gen) {
                            send_orphan_stop(&session.item_id, &session.handle);
                            return;
                        }
                    }
                }
            }
        }

        ENGINE.with(|slot| {
            if let Some(state) = slot.borrow_mut().as_mut() {
                if state.instance_id == instance_id && state.op_gen == op_gen {
                    state.current_burn_in = burn_in;
                    state.from_same_series_nav = false;
                }
            }
        });

        attach_session_to_dom(instance_id, op_gen, ctrl, session, spec.restore);
    });
}

#[cfg(target_arch = "wasm32")]
fn send_orphan_stop(item_id: &str, handle: &str) {
    if item_id.is_empty() || handle.is_empty() {
        return;
    }
    let url = player_paths::playback_events(item_id, handle);
    let payload = serde_json::json!({ "kind": "stop" });
    spawn_local(async move {
        let _ = api::api_post::<_, mchub_models::PlaybackEventResponse>(&url, &payload).await;
    });
}

#[cfg(target_arch = "wasm32")]
fn compute_remembered_override(
    instance_id: u64,
    ctrl: PlayerController,
    session: &PlaybackSession,
    explicit_audio: bool,
    explicit_subtitle: bool,
) -> Option<(Option<i32>, Option<i32>, bool)> {
    let (remember_audio, remember_sub) = ctrl
        .item
        .try_with_untracked(|item| {
            item.as_ref().map(|i| {
                (
                    i.prefs.remember_audio_selections,
                    i.prefs.remember_subtitle_selections,
                )
            })
        })
        .flatten()?;
    let (last_audio, last_sub, active_nav) = ENGINE.with(|slot| {
        let guard = slot.borrow();
        let Some(state) = guard.as_ref() else {
            return (None, None, false);
        };
        if state.instance_id != instance_id {
            return (None, None, false);
        }
        (
            state.last_audio.clone(),
            state.last_subtitle.clone(),
            state.from_same_series_nav,
        )
    });
    if !active_nav {
        return None;
    }
    let matched_audio = if remember_audio && !explicit_audio {
        last_audio
            .as_ref()
            .and_then(|prev| pick_remembered_audio(prev, &session.audio_tracks))
    } else {
        None
    };
    let want_audio = matched_audio.or(session.selected_audio_index);

    let matched_sub = if remember_sub && !explicit_subtitle {
        last_sub
            .as_ref()
            .and_then(|prev| pick_remembered_subtitle(prev, &session.subtitle_tracks))
    } else {
        None
    };
    let want_sub = matched_sub.unwrap_or(session.selected_subtitle_index);

    if want_audio == session.selected_audio_index && want_sub == session.selected_subtitle_index {
        return None;
    }
    let want_burn_in = want_sub.is_some_and(|idx| {
        session
            .subtitle_tracks
            .iter()
            .any(|t| t.index == idx && t.renderer == SubtitleRenderer::BurnIn)
    });
    Some((want_audio, want_sub, want_burn_in))
}

#[cfg(target_arch = "wasm32")]
fn attach_session_to_dom(
    instance_id: u64,
    op_gen: u64,
    ctrl: PlayerController,
    session: PlaybackSession,
    restore: PendingSwitchRestore,
) {
    let item_id = session.item_id.clone();
    let handle = session.handle.clone();
    let stream = session.stream.clone();
    let start_secs = ticks_to_secs(session.start_position_ticks).max(0.0);
    let is_live = session.is_live;
    let can_seek = session.can_seek;
    let runtime_secs = session
        .runtime_ticks
        .map(ticks_to_secs)
        .filter(|d| *d > 0.0 && !is_live);
    let selected_audio = session.selected_audio_index;
    let selected_sub = session.selected_subtitle_index;
    let media_source_id = session.media_source_id.clone();

    let next_secondary = restore.secondary_subtitle.filter(|sec_idx| {
        Some(*sec_idx) != selected_sub
            && session
                .subtitle_tracks
                .iter()
                .any(|t| t.index == *sec_idx && t.renderer == SubtitleRenderer::Text)
    });

    let primary_track = selected_sub.and_then(|idx| {
        session
            .subtitle_tracks
            .iter()
            .find(|t| t.index == idx)
            .cloned()
    });
    let secondary_track = next_secondary.and_then(|idx| {
        session
            .subtitle_tracks
            .iter()
            .find(|t| t.index == idx)
            .cloned()
    });
    let fonts = session.fonts.clone();
    let offset_secs = ctrl.subtitle_offset_secs.try_get_untracked().unwrap_or(0.0);
    let stats_open = ctrl.stats_open.try_get_untracked().unwrap_or(false);

    enum AttachOutcome {
        Attached(HtmlVideoElement, bool, bool),
        Deferred,
        Stale,
    }

    let (video, is_ios, managed_mse) = match ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(state) = guard.as_mut() else {
            return AttachOutcome::Stale;
        };
        if state.instance_id != instance_id || state.op_gen != op_gen {
            return AttachOutcome::Stale;
        }
        if state.dom.is_none() {
            if let Some((prev_pending, _)) =
                state.pending_attach.replace((session.clone(), restore))
            {
                send_orphan_stop(&prev_pending.item_id, &prev_pending.handle);
            }
            return AttachOutcome::Deferred;
        }
        // Replace old stream without emitting `Stop` (initial already detached before fetch;
        // switches retired the old handle server-side via `replaces_handle`).
        state.detach_stream(false, false);

        let mut reporter =
            SessionReporter::new(instance_id, op_gen, item_id.clone(), handle.clone());
        if stats_open {
            reporter.set_stats_polling(ctrl, true);
        }
        if restore.was_paused {
            reporter.set_paused_cadence(ctrl);
        }
        state.reporter = Some(reporter);
        state.subtitles.set_session_handle(&handle);
        record_remembered_from_session(state, &session);
        state.want_play = !restore.was_paused;
        state.start_position_applied = is_live || start_secs <= 0.25;
        state.saved_selection = Some(SavedSelection {
            media_source_id: Some(session.media_source_id.clone()),
            audio_stream_index: selected_audio,
            subtitle_stream_index: Some(selected_sub.unwrap_or(-1)),
            secondary_subtitle: next_secondary,
            burn_in_subtitles: state.current_burn_in,
            explicit_audio: true,
            explicit_subtitle: true,
        });
        state.session = Some(session.clone());
        let is_ios = state.caps.as_ref().is_some_and(|c| c.is_ios);
        let managed_mse = state.caps.as_ref().is_some_and(|c| c.managed_mse);

        if let Some(dom) = state.dom.as_mut() {
            let init_pos = if is_live { 0.0 } else { start_secs };
            state.subtitles.activate_primary(
                instance_id,
                op_gen,
                ctrl,
                dom,
                primary_track.as_ref(),
                &fonts,
                is_ios,
                offset_secs,
                init_pos,
                restore.playback_rate,
                false,
            );
            state.subtitles.activate_secondary(
                instance_id,
                op_gen,
                ctrl,
                secondary_track.as_ref(),
                init_pos,
                restore.playback_rate,
                false,
            );
            AttachOutcome::Attached(dom.video.clone(), is_ios, managed_mse)
        } else {
            AttachOutcome::Deferred
        }
    }) {
        AttachOutcome::Attached(v, is_ios, managed_mse) => (v, is_ios, managed_mse),
        AttachOutcome::Deferred => return,
        AttachOutcome::Stale => {
            send_orphan_stop(&item_id, &handle);
            return;
        }
    };

    let session_max_bitrate = session.max_streaming_bitrate;
    batch(|| {
        set_if_changed(ctrl.is_live, is_live);
        set_if_changed(ctrl.behind_live, false);
        set_if_changed(ctrl.duration_secs, runtime_secs);
        set_if_changed(
            ctrl.seekable,
            runtime_secs.filter(|_| can_seek).map(|d| (0.0, d)),
        );
        set_if_changed(ctrl.position_secs, if is_live { 0.0 } else { start_secs });
        set_if_changed(ctrl.selected_audio, selected_audio);
        set_if_changed(ctrl.selected_subtitle, selected_sub);
        set_if_changed(ctrl.secondary_subtitle, next_secondary);
        set_if_changed(ctrl.selected_version, Some(media_source_id));
        let _ = ctrl.session.try_set(Some(session));
        if !ctrl.switching.try_get_untracked().unwrap_or(false) {
            set_if_changed(ctrl.status, PlayerStatus::Loading);
        }
    });

    let volume = ctrl
        .volume
        .try_get_untracked()
        .unwrap_or(1.0)
        .clamp(0.0, 1.0);
    let muted = ctrl.muted.try_get_untracked().unwrap_or(false);
    let aspect = ctrl.aspect.try_get_untracked().unwrap_or_default();
    video.set_volume(volume);
    video.set_muted(muted);
    video.set_playback_rate(restore.playback_rate);
    apply_aspect_css(&video, aspect);

    let want_play = !restore.was_paused;
    match stream {
        PlaybackStream::Progressive { url, .. } => {
            let _ = ctrl.stats.try_update(|s| {
                s.engine = "Direct".into();
                s.current_level = None;
                s.bandwidth_estimate_bps = None;
                s.dropped_frames = 0;
                s.total_frames = 0;
                s.buffer_ahead_secs = 0.0;
            });
            attach_native_src(
                instance_id,
                op_gen,
                ctrl,
                &video,
                &url,
                start_secs,
                is_live,
                want_play,
                restore.playback_rate,
                true,
            );
        }
        PlaybackStream::Hls { url } => {
            if is_ios {
                // §7.2: prefer native HLS on iOS so AirPlay stays enabled.
                bridge::set_disable_remote_playback(&video, false);
                let _ = ctrl.stats.try_update(|s| {
                    s.engine = "Native HLS".into();
                    s.current_level = None;
                    s.bandwidth_estimate_bps = None;
                    s.dropped_frames = 0;
                    s.total_frames = 0;
                    s.buffer_ahead_secs = 0.0;
                });
                attach_native_src(
                    instance_id,
                    op_gen,
                    ctrl,
                    &video,
                    &url,
                    start_secs,
                    is_live,
                    want_play,
                    restore.playback_rate,
                    false,
                );
                return;
            }
            if managed_mse {
                // §7.2: ManagedMediaSource requires disableRemotePlayback = true when using MSE.
                bridge::set_disable_remote_playback(&video, true);
            }
            let initial_bandwidth_bps = match ctrl.quality.try_get_untracked().unwrap_or_default() {
                QualityPreference::MaxBitrate(bps) => bps as f64,
                QualityPreference::Auto => ctrl
                    .estimated_auto_bitrate
                    .try_get_untracked()
                    .flatten()
                    .or(session_max_bitrate)
                    .map_or(0.0, |bps| bps as f64),
            };
            let rate = restore.playback_rate;
            spawn_local(async move {
                let on_manifest = {
                    let video = video.clone();
                    Closure::<dyn FnMut()>::new(move || {
                        let live_want_play = ENGINE.with(|slot| {
                            let mut guard = slot.borrow_mut();
                            let state = guard.as_mut()?;
                            if state.instance_id != instance_id || state.op_gen != op_gen {
                                return None;
                            }
                            state.hls_load_settled = true;
                            state.hls_load_watchdog_timer = None;
                            state.hls_network_retries = 0;
                            state.hls_network_retry_timer = None;
                            Some(state.want_play)
                        });
                        let Some(live_want_play) = live_want_play else {
                            return;
                        };
                        video.set_playback_rate(rate);
                        if live_want_play {
                            attempt_play(instance_id, op_gen, ctrl, video.clone());
                        } else {
                            set_if_changed(ctrl.switching, false);
                            if ctrl.autoplay_blocked.try_get_untracked() != Some(true) {
                                set_if_changed(ctrl.status, PlayerStatus::Paused);
                            }
                        }
                    })
                };
                let on_level =
                    Closure::<dyn FnMut(u32, u32, f64)>::new(move |w: u32, h: u32, br: f64| {
                        let label = format_hls_level(w, h, br.max(0.0) as u64);
                        let res = (w > 0 && h > 0).then_some((w, h));
                        let matched = ENGINE.with(|slot| {
                            let mut guard = slot.borrow_mut();
                            let Some(state) = guard.as_mut() else {
                                return false;
                            };
                            if state.instance_id != instance_id || state.op_gen != op_gen {
                                return false;
                            }
                            state.latest_level = label.clone();
                            if res.is_some() {
                                state.latest_video_resolution = res;
                            }
                            true
                        });
                        if !matched || ctrl.stats_open.try_get_untracked() != Some(true) {
                            return;
                        }
                        let needs_update = ctrl.stats.try_with_untracked(|s| {
                            s.current_level != label || (res.is_some() && s.video_resolution != res)
                        }) == Some(true);
                        if needs_update {
                            let _ = ctrl.stats.try_update(|s| {
                                s.current_level = label;
                                if let Some(r) = res {
                                    s.video_resolution = Some(r);
                                }
                            });
                        }
                    });
                let on_bandwidth = Closure::<dyn FnMut(f64)>::new(move |bw: f64| {
                    let valid_bw = (bw.is_finite() && bw > 0.0).then_some(bw);
                    let stats_open = ctrl.stats_open.try_get_untracked() == Some(true);
                    let should_flush = ENGINE.with(|slot| {
                        let mut guard = slot.borrow_mut();
                        let Some(state) = guard.as_mut() else {
                            return false;
                        };
                        if state.instance_id != instance_id || state.op_gen != op_gen {
                            return false;
                        }
                        state.hls_load_settled = true;
                        state.hls_load_watchdog_timer = None;
                        state.hls_network_retries = 0;
                        state.hls_network_retry_timer = None;
                        state.hls_load_renegotiated = false;
                        if let Some(val) = valid_bw {
                            state.latest_bandwidth_bps = Some(val);
                            if stats_open {
                                let now = js_sys::Date::now();
                                if now - state.last_stats_update_ms >= STATS_UPDATE_THROTTLE_MS {
                                    state.last_stats_update_ms = now;
                                    return true;
                                }
                            }
                        }
                        false
                    });
                    if should_flush {
                        if let Some(val) = valid_bw {
                            let _ = ctrl
                                .stats
                                .try_update(|s| s.bandwidth_estimate_bps = Some(val));
                        }
                    }
                });
                let on_error = Closure::<dyn FnMut(bool, String, String, u16, String)>::new(
                    move |fatal: bool,
                          err_type: String,
                          details: String,
                          status_code: u16,
                          api_code: String| {
                        on_hls_error(
                            instance_id,
                            op_gen,
                            ctrl,
                            fatal,
                            &err_type,
                            &details,
                            status_code,
                            &api_code,
                        );
                    },
                );

                let start_pos = if is_live || start_secs <= 0.0 {
                    -1.0
                } else {
                    start_secs
                };
                let is_current = Closure::<dyn FnMut() -> bool>::new(move || {
                    is_generation_current(instance_id, op_gen)
                });
                let attach_res = JsFuture::from(bridge::attach_hls(
                    &video,
                    &url,
                    start_pos,
                    is_live,
                    initial_bandwidth_bps,
                    is_current.as_ref().unchecked_ref(),
                    on_manifest.as_ref().unchecked_ref(),
                    on_level.as_ref().unchecked_ref(),
                    on_bandwidth.as_ref().unchecked_ref(),
                    on_error.as_ref().unchecked_ref(),
                ))
                .await;
                drop(is_current);

                match attach_res {
                    Ok(hls_val) if !hls_val.is_null() && !hls_val.is_undefined() => {
                        if !is_generation_current(instance_id, op_gen) {
                            bridge::destroy_hls(&hls_val);
                            return;
                        }
                        let (bw, level, res) = ENGINE.with(|slot| {
                            let mut guard = slot.borrow_mut();
                            let Some(state) = guard.as_mut() else {
                                return (None, None, None);
                            };
                            if state.instance_id != instance_id || state.op_gen != op_gen {
                                return (None, None, None);
                            }
                            state.hls = Some(HlsAttachment {
                                handle: hls_val,
                                url: url.clone(),
                                _on_manifest: on_manifest,
                                _on_level: on_level,
                                _on_bandwidth: on_bandwidth,
                                _on_error: on_error,
                            });
                            if !state.hls_load_settled && state.hls_network_retry_timer.is_none() {
                                state.hls_load_watchdog_timer =
                                    Some(make_hls_load_watchdog(instance_id, op_gen, ctrl));
                            }
                            (
                                state.latest_bandwidth_bps,
                                state.latest_level.clone(),
                                state.latest_video_resolution,
                            )
                        });
                        // Preserve any `server` stats already populated while `attachHls` loaded.
                        let _ = ctrl.stats.try_update(|s| {
                            s.engine = "hls.js".into();
                            if bw.is_some() {
                                s.bandwidth_estimate_bps = bw;
                            }
                            if level.is_some() {
                                s.current_level = level;
                            }
                            if res.is_some() {
                                s.video_resolution = res;
                            }
                        });
                    }
                    Err(err) => {
                        if !is_generation_current(instance_id, op_gen) {
                            return;
                        }
                        web_sys::console::warn_2(
                            &JsValue::from_str("[mchub-player] hls.js module failed to load:"),
                            &err,
                        );
                        bridge::set_disable_remote_playback(&video, false);
                        let can_native = ENGINE.with(|slot| {
                            slot.borrow()
                                .as_ref()
                                .and_then(|s| s.caps.as_ref())
                                .is_some_and(|c| c.native_hls)
                        });
                        if can_native {
                            let _ = ctrl.stats.try_update(|s| {
                                s.engine = "Native HLS".into();
                            });
                            attach_native_src(
                                instance_id,
                                op_gen,
                                ctrl,
                                &video,
                                &url,
                                start_secs,
                                is_live,
                                want_play,
                                rate,
                                false,
                            );
                        } else {
                            set_fatal_error(
                                instance_id,
                                op_gen,
                                ctrl,
                                PlayerError {
                                    title: "Couldn't load the video player".into(),
                                    detail:
                                        "Check your connection and try again to download the streaming engine."
                                            .into(),
                                    recoverable: true,
                                    code: PlayerErrorCode::Network,
                                },
                            );
                        }
                    }
                    Ok(_) => {
                        if !is_generation_current(instance_id, op_gen) {
                            return;
                        }
                        bridge::set_disable_remote_playback(&video, false);
                        let can_native = ENGINE.with(|slot| {
                            slot.borrow()
                                .as_ref()
                                .and_then(|s| s.caps.as_ref())
                                .is_some_and(|c| c.native_hls)
                        });
                        if can_native {
                            let _ = ctrl.stats.try_update(|s| {
                                s.engine = "Native HLS".into();
                            });
                            attach_native_src(
                                instance_id,
                                op_gen,
                                ctrl,
                                &video,
                                &url,
                                start_secs,
                                is_live,
                                want_play,
                                rate,
                                false,
                            );
                        } else {
                            set_fatal_error(
                                instance_id,
                                op_gen,
                                ctrl,
                                PlayerError {
                                    title: "This browser can't play HLS streams".into(),
                                    detail:
                                        "Media Source Extensions aren't available in this browser."
                                            .into(),
                                    recoverable: false,
                                    code: PlayerErrorCode::MediaSourceNotSupported,
                                },
                            );
                        }
                    }
                }
            });
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn make_direct_canplay_timer(instance_id: u64, op_gen: u64, ctrl: PlayerController) -> Timeout {
    Timeout::new(DIRECT_CANPLAY_TIMEOUT_MS, move || {
        trigger_fallback_or_error(
            instance_id,
            op_gen,
            ctrl,
            FallbackFailure::DirectLoadTimeout,
            PlayerError {
                title: "The video took too long to load".into(),
                detail: "Direct playback didn't become ready in time. Try again.".into(),
                recoverable: true,
                code: PlayerErrorCode::Network,
            },
        );
    })
}

#[cfg(target_arch = "wasm32")]
fn make_hls_load_watchdog(instance_id: u64, op_gen: u64, ctrl: PlayerController) -> Timeout {
    Timeout::new(HLS_LOAD_WATCHDOG_MS, move || {
        escalate_hls_load_failure(
            instance_id,
            op_gen,
            ctrl,
            "The stream didn't respond in time. Check your connection and try again.",
        );
    })
}

#[cfg(target_arch = "wasm32")]
#[allow(clippy::too_many_arguments)]
fn attach_native_src(
    instance_id: u64,
    op_gen: u64,
    ctrl: PlayerController,
    video: &HtmlVideoElement,
    url: &str,
    start_secs: f64,
    is_live: bool,
    want_play: bool,
    playback_rate: f64,
    start_direct_timeout: bool,
) {
    bridge::set_disable_remote_playback(video, false);
    let pending_seek = (!is_live && start_secs > 0.25).then_some(start_secs);
    // Use `preload="metadata"` when an initial resume seek is pending on progressive direct play so
    // the browser does not waste bandwidth buffering from t=0 before seeking in `loadedmetadata`.
    video.set_preload(if start_direct_timeout && pending_seek.is_none() {
        "auto"
    } else {
        "metadata"
    });
    let timer = should_arm_direct_canplay_timeout(start_direct_timeout, want_play, false)
        .then(|| make_direct_canplay_timer(instance_id, op_gen, ctrl));
    ENGINE.with(|slot| {
        if let Some(state) = slot.borrow_mut().as_mut() {
            if state.instance_id == instance_id && state.op_gen == op_gen {
                state.pending_seek_secs = pending_seek;
                state.want_play = want_play;
                state.direct_stream_ready = false;
                state.direct_canplay_timer = timer;
            }
        }
    });
    video.set_default_playback_rate(playback_rate);
    video.set_src(url);
    video.set_playback_rate(playback_rate);
    if want_play {
        attempt_play(instance_id, op_gen, ctrl, video.clone());
    } else {
        set_if_changed(ctrl.switching, false);
        set_if_changed(ctrl.status, PlayerStatus::Paused);
    }
}

#[cfg(target_arch = "wasm32")]
fn attempt_play(instance_id: u64, op_gen: u64, ctrl: PlayerController, video: HtmlVideoElement) {
    let Some(my_seq) = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id || state.op_gen != op_gen {
            return None;
        }
        state.want_play = true;
        state.play_seq = state.play_seq.wrapping_add(1);
        let is_progressive = state.hls.is_none()
            && matches!(
                state.session.as_ref().map(|s| &s.stream),
                Some(PlaybackStream::Progressive { .. })
            );
        let ready = state.direct_stream_ready || video.ready_state() >= 2;
        if state.direct_canplay_timer.is_none()
            && should_arm_direct_canplay_timeout(is_progressive, true, ready)
        {
            state.direct_canplay_timer = Some(make_direct_canplay_timer(instance_id, op_gen, ctrl));
        }
        Some(state.play_seq)
    }) else {
        return;
    };
    // Invoke video.play() synchronously inside the caller's gesture turn; await the resulting
    // Promise asynchronously so transient user activation is never lost across a microtask hop.
    let play_promise = bridge::play_video(&video);
    spawn_local(async move {
        let err_name = JsFuture::from(play_promise)
            .await
            .ok()
            .and_then(|v| v.as_string())
            .unwrap_or_default();
        if !is_generation_current(instance_id, op_gen) {
            return;
        }
        if err_name == "NotAllowedError" {
            let still_current_seq = ENGINE.with(|slot| {
                let mut guard = slot.borrow_mut();
                let Some(state) = guard.as_mut() else {
                    return false;
                };
                if state.instance_id != instance_id
                    || state.op_gen != op_gen
                    || state.play_seq != my_seq
                {
                    return false;
                }
                state.want_play = false;
                state.direct_canplay_timer = None;
                if let Some(rep) = state.reporter.as_mut() {
                    rep.set_paused_cadence(ctrl);
                }
                true
            });
            if still_current_seq {
                let _ = ctrl.switching.try_set(false);
                let _ = ctrl.autoplay_blocked.try_set(true);
                let _ = ctrl.status.try_set(PlayerStatus::AwaitingStart);
            }
        } else if !err_name.is_empty() {
            ENGINE.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    if state.instance_id == instance_id
                        && state.op_gen == op_gen
                        && state.play_seq == my_seq
                    {
                        state.want_play = false;
                        state.direct_canplay_timer = None;
                    }
                }
            });
        }
    });
}

#[cfg(target_arch = "wasm32")]
pub(super) fn start(ctrl: PlayerController, at: StartAt) {
    start_inner(ctrl, at, PlaybackStartReason::Initial, false);
}

#[cfg(target_arch = "wasm32")]
fn start_inner(
    ctrl: PlayerController,
    at: StartAt,
    reason: PlaybackStartReason,
    preserve_bitmap_fallbacks: bool,
) {
    if is_preview_active(ctrl) {
        preview::start(ctrl, at);
        return;
    }
    let Some(item) = ctrl.item.try_get_untracked().flatten() else {
        return;
    };
    let instance_id = ctrl.instance_id();

    // If playback is already negotiated with a live handle and only paused for browser autoplay
    // policy, resume the attached media element in response to the user gesture instead of
    // renegotiating.
    let resume_attached = if ctrl.autoplay_blocked.try_get_untracked() == Some(true) {
        ENGINE.with(|slot| {
            let guard = slot.borrow();
            let state = guard.as_ref()?;
            if state.instance_id != instance_id
                || state.session.is_none()
                || state
                    .reporter
                    .as_ref()
                    .is_none_or(SessionReporter::stop_sent)
            {
                return None;
            }
            Some((state.op_gen, state.dom.as_ref()?.video.clone()))
        })
    } else {
        None
    };
    if let Some((op_gen, video)) = resume_attached {
        if let StartAt::Beginning = at {
            if !ctrl.is_live.try_get_untracked().unwrap_or(false) && video.current_time() > 0.5 {
                video.set_current_time(0.0);
            }
            ENGINE.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    if state.instance_id == instance_id && state.op_gen == op_gen {
                        state.pending_seek_secs = None;
                        state.start_position_applied = true;
                    }
                }
            });
        } else if let StartAt::Seconds(secs) = at {
            if !ctrl.is_live.try_get_untracked().unwrap_or(false) && secs.is_finite() {
                video.set_current_time(secs.max(0.0));
            }
            ENGINE.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    if state.instance_id == instance_id && state.op_gen == op_gen {
                        state.pending_seek_secs = None;
                        state.start_position_applied = true;
                    }
                }
            });
        }
        let _ = ctrl.autoplay_blocked.try_set(false);
        let _ = ctrl.status.try_set(PlayerStatus::Loading);
        attempt_play(instance_id, op_gen, ctrl, video);
        return;
    }

    let is_live = item.live.is_some();
    let start_secs = if is_live {
        0.0
    } else {
        match at {
            StartAt::Beginning => 0.0,
            StartAt::Resume => ticks_to_secs(item.item.resume_position_ticks).max(0.0),
            StartAt::Seconds(secs) if secs.is_finite() => secs.max(0.0),
            StartAt::Seconds(_) => 0.0,
        }
    };

    let (item_id, pending, saved, rate) = match ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id {
            return None;
        }
        state.fallback = FallbackFlags::default();
        if !preserve_bitmap_fallbacks {
            state.bitmap_fallback_indices.clear();
        }
        state.reconnect_attempted_for = None;
        state.hls_load_renegotiated = false;
        state.up_next_dismissed = false;
        state.auto_skipped.clear();
        let cid = state
            .canonical_item_id
            .clone()
            .unwrap_or_else(|| item.item.id.clone());
        let pending = state.pending_open.take();
        let saved = state.saved_selection.clone();
        state.current_burn_in = if pending.is_some() {
            false
        } else {
            saved.as_ref().is_some_and(|s| s.burn_in_subtitles)
        };
        Some((
            cid,
            pending,
            saved,
            ctrl.playback_rate.try_get_untracked().unwrap_or(1.0),
        ))
    }) {
        Some(v) => v,
        None => return,
    };

    let (
        media_source_id,
        audio_stream_index,
        subtitle_stream_index,
        burn_in_subtitles,
        explicit_audio,
        explicit_subtitle,
        secondary_subtitle,
        effective_reason,
    ) = if let Some(pending) = pending {
        (
            pending
                .media_source_id
                .or_else(|| ctrl.selected_version.try_get_untracked().flatten()),
            pending.audio_index,
            pending.subtitle_index,
            false,
            pending.audio_index.is_some(),
            pending.subtitle_index.is_some(),
            None,
            reason,
        )
    } else if let Some(saved) = saved {
        (
            saved
                .media_source_id
                .or_else(|| ctrl.selected_version.try_get_untracked().flatten()),
            saved
                .audio_stream_index
                .or_else(|| ctrl.selected_audio.try_get_untracked().flatten()),
            saved.subtitle_stream_index,
            saved.burn_in_subtitles,
            saved.explicit_audio,
            saved.explicit_subtitle,
            saved
                .secondary_subtitle
                .or_else(|| ctrl.secondary_subtitle.try_get_untracked().flatten()),
            if reason == PlaybackStartReason::Initial
                && (saved.explicit_audio || saved.explicit_subtitle)
            {
                PlaybackStartReason::Reconnect
            } else {
                reason
            },
        )
    } else {
        (
            ctrl.selected_version.try_get_untracked().flatten(),
            ctrl.selected_audio.try_get_untracked().flatten(),
            ctrl.selected_subtitle.try_get_untracked().flatten(),
            false,
            false,
            false,
            ctrl.secondary_subtitle.try_get_untracked().flatten(),
            reason,
        )
    };

    begin_negotiation(
        ctrl,
        SwitchSpec {
            item_id,
            start_position_ticks: (!is_live).then_some(secs_to_ticks(start_secs)),
            media_source_id,
            audio_stream_index,
            subtitle_stream_index,
            burn_in_subtitles,
            replaces_handle: None,
            reason: effective_reason,
            is_switch: false,
            explicit_audio,
            explicit_subtitle,
            restore: PendingSwitchRestore {
                was_paused: false,
                playback_rate: rate,
                secondary_subtitle,
            },
        },
    );
}

#[cfg(target_arch = "wasm32")]
fn build_current_switch_spec(
    ctrl: PlayerController,
    reason: PlaybackStartReason,
    include_replaces: bool,
) -> Option<SwitchSpec> {
    let instance_id = ctrl.instance_id();
    ENGINE.with(|slot| {
        let guard = slot.borrow();
        let state = guard.as_ref()?;
        if state.instance_id != instance_id {
            return None;
        }
        let session = state.session.as_ref()?;
        let snap = state.current_snapshot(None);
        let subtitle_stream_index = Some(snap.subtitle_stream_index.unwrap_or(-1));
        let status = ctrl.status.try_get_untracked().unwrap_or_default();
        let was_paused = switch_preserves_paused(state.want_play, snap.is_paused, status);
        Some(SwitchSpec {
            item_id: session.item_id.clone(),
            start_position_ticks: (!session.is_live).then_some(secs_to_ticks(snap.position_secs)),
            media_source_id: Some(session.media_source_id.clone()),
            audio_stream_index: snap.audio_stream_index,
            subtitle_stream_index,
            burn_in_subtitles: state.current_burn_in,
            replaces_handle: include_replaces.then(|| session.handle.clone()),
            reason,
            is_switch: true,
            explicit_audio: true,
            explicit_subtitle: true,
            restore: PendingSwitchRestore {
                was_paused,
                playback_rate: snap.playback_rate,
                secondary_subtitle: ctrl.secondary_subtitle.try_get_untracked().flatten(),
            },
        })
    })
}

#[cfg(target_arch = "wasm32")]
pub(super) fn play_item(ctrl: PlayerController, item_id: &str, at: Option<StartAt>) {
    if !is_safe_media_id(item_id) {
        return;
    }
    ensure_engine(ctrl);
    let id_owned = item_id.to_string();
    let preserve_series = !is_preview_active(ctrl);
    // §7.11 order: 1. stop old handle (synchronously via detach_stream inside open_inner),
    //              2. set requested_item_id synchronously + replace_path("/watch/{id}"),
    //              3. open the new item.
    let instance_id = ctrl.instance_id();
    if is_preview_active(ctrl) {
        preview::close(ctrl);
    } else {
        ENGINE.with(|slot| {
            if let Some(state) = slot.borrow_mut().as_mut() {
                if state.instance_id == instance_id {
                    state.bump_gen();
                    state.live_refresh_timer = None;
                    state.detach_stream(true, false);
                }
            }
        });
    }
    let _ = ctrl.requested_item_id.try_set(Some(id_owned.clone()));
    ctrl.replace_path(&format!("/watch/{id_owned}"));
    open_inner(
        ctrl,
        &id_owned,
        OpenOptions {
            start: at,
            user_initiated: true,
            ..OpenOptions::default()
        },
        preserve_series,
    );
}

#[cfg(target_arch = "wasm32")]
pub(super) fn play(ctrl: PlayerController) {
    if is_preview_active(ctrl) {
        preview::play(ctrl);
        return;
    }
    let instance_id_for_claim = ctrl.instance_id();
    let reclaimed = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard
            .as_mut()
            .filter(|s| s.instance_id == instance_id_for_claim)?;
        state.media_session.as_mut().map(|ms| ms.ensure_lease())
    });
    if reclaimed == Some(true) {
        if let Some(item) = ctrl.item.try_get_untracked().flatten() {
            ENGINE.with(|slot| {
                if let Some(state) = slot.borrow().as_ref() {
                    if let Some(ms) = state.media_session.as_ref() {
                        ms.set_metadata(&item.item);
                    }
                }
            });
        }
    } else if reclaimed.is_none() {
        let arbiter = crate::playback_arbiter::playback_arbiter();
        if !arbiter.is_source_active(crate::playback_arbiter::PlayerSource::Jellyfin) {
            let _ = arbiter.claim(crate::playback_arbiter::PlayerSource::Jellyfin);
        }
    }
    let status = ctrl.status.try_get_untracked().unwrap_or_default();
    match status {
        PlayerStatus::AwaitingStart => {
            if ctrl.autoplay_blocked.try_get_untracked() == Some(true) {
                start(ctrl, StartAt::Resume);
            } else {
                let has_resume = ctrl
                    .item
                    .try_with_untracked(|i| {
                        i.as_ref().is_some_and(|r| r.item.resume_position_ticks > 0)
                    })
                    .unwrap_or(false);
                start(
                    ctrl,
                    if has_resume {
                        StartAt::Resume
                    } else {
                        StartAt::Beginning
                    },
                );
            }
        }
        PlayerStatus::Ended => {
            start(ctrl, StartAt::Beginning);
        }
        PlayerStatus::Paused | PlayerStatus::Loading | PlayerStatus::Buffering => {
            let instance_id = ctrl.instance_id();
            enum PlayTarget {
                Resume(u64, HtmlVideoElement),
                Renegotiate(f64, bool),
                None,
            }
            let target = ENGINE.with(|slot| {
                let guard = slot.borrow();
                let Some(state) = guard.as_ref() else {
                    return PlayTarget::None;
                };
                if state.instance_id != instance_id {
                    return PlayTarget::None;
                }
                let retired = state.session.is_none()
                    || state
                        .reporter
                        .as_ref()
                        .is_none_or(SessionReporter::stop_sent);
                if retired {
                    if ctrl.item.try_with_untracked(Option::is_some) == Some(true) {
                        let is_live = ctrl.is_live.try_get_untracked().unwrap_or(false);
                        let pos = state.current_snapshot(Some(true)).position_secs;
                        return PlayTarget::Renegotiate(pos, is_live);
                    }
                    return PlayTarget::None;
                }
                match state.dom.as_ref() {
                    Some(dom) => PlayTarget::Resume(state.op_gen, dom.video.clone()),
                    None => PlayTarget::None,
                }
            });
            match target {
                PlayTarget::Resume(op_gen, video) => {
                    attempt_play(instance_id, op_gen, ctrl, video);
                }
                PlayTarget::Renegotiate(pos, is_live) => {
                    let at = if is_live {
                        StartAt::Beginning
                    } else {
                        StartAt::Seconds(pos)
                    };
                    start_inner(ctrl, at, PlaybackStartReason::Reconnect, true);
                }
                PlayTarget::None => {}
            }
        }
        _ => {}
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn pause(ctrl: PlayerController) {
    if is_preview_active(ctrl) {
        preview::pause(ctrl);
        return;
    }
    let instance_id = ctrl.instance_id();
    let pause_info = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id {
            return None;
        }
        state.want_play = false;
        state.play_seq = state.play_seq.wrapping_add(1);
        state.direct_canplay_timer = None;
        if let Some(rep) = state.reporter.as_mut() {
            if !rep.start_sent() {
                rep.set_paused_cadence(ctrl);
            }
        }
        let has_session = state.session.is_some();
        Some((has_session, state.dom.as_ref().map(|d| d.video.clone())))
    });
    if let Some((has_session, video)) = pause_info {
        if let Some(video) = video {
            let _ = video.pause();
        }
        if has_session
            && ctrl.status.try_get_untracked() == Some(PlayerStatus::Loading)
            && ctrl.autoplay_blocked.try_get_untracked() != Some(true)
        {
            let _ = ctrl.switching.try_set(false);
            let _ = ctrl.status.try_set(PlayerStatus::Paused);
            sync_behind_live(instance_id, ctrl);
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn retire_session_to_awaiting_start(instance_id: u64, ctrl: PlayerController, report_stop: bool) {
    let retired = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id || state.mode != BackendMode::Real {
            return None;
        }
        let is_live = state.session.as_ref()?.is_live;
        let pos = state.current_snapshot(Some(true)).position_secs;
        state.bump_gen();
        state.detach_stream(report_stop, false);
        Some((pos, is_live))
    });
    let Some((pos, is_live)) = retired else {
        return;
    };
    batch(|| {
        if !is_live {
            set_if_changed(ctrl.position_secs, pos);
            let resume_ticks = secs_to_ticks(pos);
            let _ = ctrl.item.try_update(|opt| {
                if let Some(item) = opt.as_mut() {
                    item.item.resume_position_ticks = resume_ticks;
                }
            });
        }
        let _ = ctrl.session.try_set(None);
        set_if_changed(ctrl.switching, false);
        set_if_changed(ctrl.autoplay_blocked, false);
        set_if_changed(ctrl.behind_live, false);
        set_if_changed(ctrl.status, PlayerStatus::AwaitingStart);
    });
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn stop_from_media_session(ctrl: PlayerController) {
    if is_preview_active(ctrl) {
        preview::pause(ctrl);
        return;
    }
    // An ended item already reported its stop; retiring it would turn the end card into a
    // resume prompt at the very end of the item.
    if ctrl.status.try_get_untracked() == Some(PlayerStatus::Ended) {
        return;
    }
    retire_session_to_awaiting_start(ctrl.instance_id(), ctrl, true);
}

#[cfg(target_arch = "wasm32")]
fn on_pageshow_persisted(instance_id: u64, ctrl: PlayerController) {
    if ctrl.status.try_get_untracked() == Some(PlayerStatus::Ended) {
        return;
    }
    let needs_retire = ENGINE.with(|slot| {
        let guard = slot.borrow();
        let Some(state) = guard.as_ref() else {
            return false;
        };
        state.instance_id == instance_id
            && state.mode == BackendMode::Real
            && state.session.is_some()
            && state
                .reporter
                .as_ref()
                .is_none_or(SessionReporter::stop_sent)
    });
    if needs_retire {
        retire_session_to_awaiting_start(instance_id, ctrl, false);
    }
}

#[cfg(target_arch = "wasm32")]
fn video_seekable_end(video: &HtmlVideoElement) -> Option<f64> {
    let ranges = video.seekable();
    let len = ranges.length();
    if len == 0 {
        return None;
    }
    ranges
        .end(len - 1)
        .ok()
        .filter(|end| end.is_finite() && *end >= 0.0)
}

#[cfg(target_arch = "wasm32")]
fn live_edge_secs(
    hls: Option<&HlsAttachment>,
    video: &HtmlVideoElement,
) -> (Option<f64>, Option<f64>) {
    let hls_sync = hls
        .map(|h| bridge::hls_live_sync_position(&h.handle))
        .filter(|p| p.is_finite() && *p >= 0.0);
    let seekable_end = video_seekable_end(video);
    (hls_sync, seekable_end)
}

#[cfg(target_arch = "wasm32")]
fn sync_behind_live(instance_id: u64, ctrl: PlayerController) {
    if ctrl.is_live.try_get_untracked() != Some(true) {
        return;
    }
    let next = ENGINE.with(|slot| {
        let guard = slot.borrow();
        let state = guard.as_ref()?;
        if state.instance_id != instance_id {
            return None;
        }
        let is_live = state.session.as_ref().is_some_and(|s| s.is_live);
        if !is_live {
            return None;
        }
        let dom = state.dom.as_ref()?;
        let (hls_sync, seekable_end) = live_edge_secs(state.hls.as_ref(), &dom.video);
        let edge = hls_sync.or(seekable_end);
        Some(compute_behind_live(
            true,
            dom.video.paused(),
            dom.video.current_time(),
            edge,
        ))
    });
    if let Some(behind) = next {
        set_if_changed(ctrl.behind_live, behind);
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn go_live(ctrl: PlayerController) {
    if is_preview_active(ctrl) {
        preview::go_live(ctrl);
        return;
    }
    if ctrl.is_live.try_get_untracked() != Some(true) {
        return;
    }
    let instance_id = ctrl.instance_id();
    enum LiveAction {
        Jump {
            op_gen: u64,
            video: HtmlVideoElement,
            target: Option<f64>,
            offset_ticks: i64,
        },
        Restart,
        None,
    }
    let action = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(state) = guard.as_mut() else {
            return LiveAction::None;
        };
        if state.instance_id != instance_id {
            return LiveAction::None;
        }
        let retired = state.session.is_none()
            || state
                .reporter
                .as_ref()
                .is_none_or(SessionReporter::stop_sent);
        if retired {
            return LiveAction::Restart;
        }
        let Some(session) = state.session.as_ref() else {
            return LiveAction::Restart;
        };
        if !session.is_live {
            return LiveAction::None;
        }
        let Some(dom) = state.dom.as_ref() else {
            return LiveAction::None;
        };
        let (hls_sync, seekable_end) = live_edge_secs(state.hls.as_ref(), &dom.video);
        let target = compute_go_live_target(hls_sync, seekable_end);
        if let Some(t) = target {
            if (dom.video.current_time() - t).abs() > 0.25 {
                state.suppress_next_seek_event = true;
            }
        }
        LiveAction::Jump {
            op_gen: state.op_gen,
            video: dom.video.clone(),
            target,
            offset_ticks: session.transcoding_offset_ticks,
        }
    });

    match action {
        LiveAction::None => {}
        LiveAction::Restart => {
            start_inner(
                ctrl,
                StartAt::Beginning,
                PlaybackStartReason::Reconnect,
                true,
            );
        }
        LiveAction::Jump {
            op_gen,
            video,
            target,
            offset_ticks,
        } => {
            if let Some(t) = target {
                if (video.current_time() - t).abs() > 0.25 {
                    video.set_current_time(t);
                }
                let _ = ctrl
                    .position_secs
                    .try_set(session::media_timeline_secs(t, offset_ticks));
            }
            let _ = ctrl.behind_live.try_set(false);
            let _ = ctrl.autoplay_blocked.try_set(false);
            if video.paused() || ctrl.status.try_get_untracked() != Some(PlayerStatus::Playing) {
                attempt_play(instance_id, op_gen, ctrl, video);
            }
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn seek_to(ctrl: PlayerController, secs: f64) {
    if is_preview_active(ctrl) {
        preview::seek_to(ctrl, secs);
        return;
    }
    if !secs.is_finite() || ctrl.is_live.try_get_untracked().unwrap_or(false) {
        return;
    }
    let instance_id = ctrl.instance_id();
    let target_info = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id {
            return None;
        }
        let session = state.session.as_ref()?;
        if !session.can_seek || session.is_live {
            return None;
        }
        let video = state.dom.as_ref()?.video.clone();
        let offset = session.transcoding_offset_ticks;
        state.pending_seek_secs = None;
        state.start_position_applied = true;
        Some((video, offset))
    });
    let Some((video, offset_ticks)) = target_info else {
        return;
    };
    let max = ctrl
        .duration_secs
        .try_get_untracked()
        .flatten()
        .or_else(|| {
            let d = video.duration();
            (d.is_finite() && d > 0.0).then_some(d + ticks_to_secs(offset_ticks))
        })
        .unwrap_or(f64::MAX);
    let clamped = secs.clamp(0.0, max);
    let element_time = (clamped - ticks_to_secs(offset_ticks)).max(0.0);
    video.set_current_time(element_time);
    let _ = ctrl.position_secs.try_set(clamped);
    if max.is_finite() && clamped < max - UP_NEXT_LEAD_SECS {
        let _ = ctrl.up_next.try_set(None);
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn frame_step(ctrl: PlayerController, forward: bool) {
    if is_preview_active(ctrl) {
        preview::frame_step(ctrl, forward);
        return;
    }
    if ctrl.status.try_get_untracked() != Some(PlayerStatus::Paused) {
        return;
    }
    let fps = ctrl
        .session
        .try_with_untracked(|s| {
            s.as_ref()?
                .video
                .as_ref()?
                .frame_rate
                .filter(|f| f.is_finite() && *f > 1.0 && *f <= 240.0)
                .map(f64::from)
        })
        .flatten()
        .unwrap_or(24.0);
    let step = if forward { 1.0 / fps } else { -1.0 / fps };
    seek_to(
        ctrl,
        ctrl.position_secs.try_get_untracked().unwrap_or(0.0) + step,
    );
}

#[cfg(target_arch = "wasm32")]
fn schedule_volume_prefs_sync(instance_id: u64, ctrl: PlayerController) {
    let timer = Timeout::new(VOLUME_PREFS_DEBOUNCE_MS, move || {
        ENGINE.with(|slot| {
            if let Some(state) = slot.borrow_mut().as_mut() {
                if state.instance_id == instance_id {
                    state.volume_prefs_timer = None;
                }
            }
        });
        let vol = ctrl
            .volume
            .try_get_untracked()
            .unwrap_or(1.0)
            .clamp(0.0, 1.0);
        let muted = ctrl.muted.try_get_untracked().unwrap_or(false);
        let mut p = ctrl.prefs.try_get_untracked().unwrap_or_default();
        if (p.volume - vol).abs() > 0.001 || p.muted != muted {
            p.volume = vol;
            p.muted = muted;
            let _ = ctrl.prefs.try_set(p);
        }
    });
    ENGINE.with(|slot| {
        if let Some(state) = slot.borrow_mut().as_mut() {
            if state.instance_id == instance_id {
                state.volume_prefs_timer = Some(timer);
            }
        }
    });
}

#[cfg(target_arch = "wasm32")]
fn cancel_volume_prefs_sync(instance_id: u64) {
    ENGINE.with(|slot| {
        if let Some(state) = slot.borrow_mut().as_mut() {
            if state.instance_id == instance_id {
                state.volume_prefs_timer = None;
            }
        }
    });
}

#[cfg(target_arch = "wasm32")]
pub(super) fn set_volume(ctrl: PlayerController, volume: f64) {
    if is_preview_active(ctrl) {
        preview::set_volume(ctrl, volume);
        return;
    }
    let clamped = if volume.is_finite() {
        volume.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let prev_vol = ctrl.volume.try_get_untracked().unwrap_or(1.0);
    let prev_muted = ctrl.muted.try_get_untracked().unwrap_or(false);
    let unmute = clamped > 0.0 && prev_muted;
    let next_muted = if unmute { false } else { prev_muted };
    let vol_changed = (prev_vol - clamped).abs() > 0.001;
    let mute_changed = next_muted != prev_muted;
    if !vol_changed && !mute_changed {
        return;
    }
    let _ = ctrl.volume.try_set(clamped);
    if unmute {
        let _ = ctrl.muted.try_set(false);
    }

    let instance_id = ctrl.instance_id();
    let mut save_prefs = ctrl.prefs.try_get_untracked().unwrap_or_default();
    save_prefs.volume = clamped;
    save_prefs.muted = next_muted;
    prefs::schedule_save_prefs(save_prefs.clone());
    if mute_changed {
        cancel_volume_prefs_sync(instance_id);
        let _ = ctrl.prefs.try_set(save_prefs);
    } else {
        // Keep `ctrl.volume` instant while debouncing `ctrl.prefs` updates so dragging the slider
        // does not fire all `ctrl.prefs` subscribers on every 1% step.
        schedule_volume_prefs_sync(instance_id, ctrl);
    }

    let video = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id {
            return None;
        }
        let paused = state.dom.as_ref().map(|d| d.video.paused()).unwrap_or(true);
        if let Some(rep) = state.reporter.as_mut() {
            rep.schedule_volume_change(ctrl, paused);
        }
        state.dom.as_ref().map(|d| d.video.clone())
    });
    if let Some(video) = video {
        if (video.volume() - clamped).abs() > 0.001 {
            video.set_volume(clamped);
        }
        if video.muted() != next_muted {
            video.set_muted(next_muted);
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn set_muted(ctrl: PlayerController, muted: bool) {
    if is_preview_active(ctrl) {
        preview::set_muted(ctrl, muted);
        return;
    }
    if ctrl.muted.try_get_untracked() == Some(muted) {
        return;
    }
    let instance_id = ctrl.instance_id();
    cancel_volume_prefs_sync(instance_id);
    let _ = ctrl.muted.try_set(muted);
    let mut updated_prefs = ctrl.prefs.try_get_untracked().unwrap_or_default();
    if let Some(vol) = ctrl.volume.try_get_untracked() {
        updated_prefs.volume = vol;
    }
    updated_prefs.muted = muted;
    let _ = ctrl.prefs.try_set(updated_prefs.clone());
    prefs::schedule_save_prefs(updated_prefs);

    let video = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id {
            return None;
        }
        let paused = state.dom.as_ref().map(|d| d.video.paused()).unwrap_or(true);
        if let Some(rep) = state.reporter.as_mut() {
            rep.schedule_volume_change(ctrl, paused);
        }
        state.dom.as_ref().map(|d| d.video.clone())
    });
    if let Some(video) = video {
        if video.muted() != muted {
            video.set_muted(muted);
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn set_playback_rate(ctrl: PlayerController, rate: f64) {
    if is_preview_active(ctrl) {
        preview::set_playback_rate(ctrl, rate);
        return;
    }
    if !rate.is_finite() {
        return;
    }
    let clamped = rate.clamp(0.25, 4.0);
    let changed = ctrl
        .playback_rate
        .try_get_untracked()
        .is_none_or(|cur| (cur - clamped).abs() > 0.001);
    if changed {
        let _ = ctrl.playback_rate.try_set(clamped);
    }

    let instance_id = ctrl.instance_id();
    let now_ms = js_sys::Date::now();
    let visible = is_document_visible();
    let video = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id {
            return None;
        }
        let snap = state.current_snapshot(None);
        let duration = ctrl.duration_secs.try_get_untracked().flatten();
        let is_live = ctrl.is_live.try_get_untracked().unwrap_or(false);
        if let Some(ms) = state.media_session.as_mut() {
            ms.update_position(duration, clamped, snap.position_secs, is_live, true, now_ms);
        }
        let is_playing = state
            .dom
            .as_ref()
            .is_some_and(|d| !d.video.paused() && !d.video.ended());
        state.subtitles.sync_text_cues_and_schedule(
            instance_id,
            ctrl,
            snap.position_secs,
            clamped,
            is_playing && visible,
        );
        if changed {
            if let Some(rep) = state.reporter.as_ref().filter(|r| r.start_sent()) {
                rep.send_now(mchub_models::PlaybackEventKind::RateChange, snap, false);
            }
        }
        state.dom.as_ref().map(|d| d.video.clone())
    });
    if let Some(video) = video {
        if (video.playback_rate() - clamped).abs() > 0.001 {
            video.set_playback_rate(clamped);
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn select_audio(ctrl: PlayerController, index: i32) {
    if is_preview_active(ctrl) {
        preview::select_audio(ctrl, index);
        return;
    }
    if ctrl.selected_audio.try_get_untracked().flatten() == Some(index) {
        return;
    }
    let instance_id = ctrl.instance_id();
    let in_place_check = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id {
            return None;
        }
        let session = state.session.as_ref()?;
        let ordinal = session.audio_tracks.iter().position(|t| t.index == index)?;
        let can_in_place = session.play_method != PlayMethodKind::Transcode
            && state
                .dom
                .as_ref()
                .is_some_and(|d| bridge::has_audio_tracks(&d.video));
        let track = session.audio_tracks[ordinal].clone();
        if let Some(series_id) = state.last_series_id.clone() {
            state.last_audio = Some(RememberedAudio {
                series_id,
                language: track.language,
                codec: track.codec,
                title: track.title,
            });
        }
        if can_in_place {
            let video = state.dom.as_ref()?.video.clone();
            let raw_native = bridge::list_native_audio_tracks_json(&video);
            let native_tracks =
                serde_json::from_str::<Vec<NativeAudioTrackInfo>>(&raw_native).unwrap_or_default();
            if let Some(matched_ordinal) =
                match_native_audio_track(&native_tracks, &session.audio_tracks, index)
            {
                if bridge::select_native_audio_track(
                    &video,
                    matched_ordinal as i32,
                    session.audio_tracks.len(),
                ) {
                    if let Some(sess) = state.session.as_mut() {
                        sess.selected_audio_index = Some(index);
                    }
                    if let Some(saved) = state.saved_selection.as_mut() {
                        saved.audio_stream_index = Some(index);
                        saved.explicit_audio = true;
                    }
                    let mut snap = state.current_snapshot(None);
                    snap.audio_stream_index = Some(index);
                    if let Some(rep) = state.reporter.as_ref().filter(|r| r.start_sent()) {
                        rep.send_now(
                            mchub_models::PlaybackEventKind::AudioTrackChange,
                            snap,
                            false,
                        );
                    }
                    return Some(true);
                }
            }
        }
        Some(false)
    });

    match in_place_check {
        None => {}
        Some(true) => {
            let _ = ctrl.selected_audio.try_set(Some(index));
        }
        Some(false) => {
            if let Some(mut spec) =
                build_current_switch_spec(ctrl, PlaybackStartReason::TrackChange, true)
            {
                spec.audio_stream_index = Some(index);
                let _ = ctrl.selected_audio.try_set(Some(index));
                begin_negotiation(ctrl, spec);
            }
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn select_subtitle(ctrl: PlayerController, index: Option<i32>) {
    if is_preview_active(ctrl) {
        preview::select_subtitle(ctrl, index);
        return;
    }
    if ctrl.selected_subtitle.try_get_untracked().flatten() == index {
        return;
    }
    let instance_id = ctrl.instance_id();
    let offset_secs = ctrl.subtitle_offset_secs.try_get_untracked().unwrap_or(0.0);

    enum SubAction {
        Noop,
        Renegotiate { burn_in: bool },
        SwitchedLocally { clear_secondary: bool },
    }

    let action = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(state) = guard.as_mut() else {
            return SubAction::Noop;
        };
        if state.instance_id != instance_id {
            return SubAction::Noop;
        }
        let Some(session) = state.session.as_ref() else {
            return SubAction::Noop;
        };
        let track = match index {
            Some(idx) => {
                let Some(t) = session.subtitle_tracks.iter().find(|t| t.index == idx) else {
                    return SubAction::Noop;
                };
                if t.renderer == SubtitleRenderer::Unsupported {
                    return SubAction::Noop;
                }
                Some(t.clone())
            }
            None => None,
        };
        if let Some(series_id) = state.last_series_id.clone() {
            state.last_subtitle = Some(match track.as_ref() {
                Some(t) => RememberedSubtitle {
                    series_id,
                    off: false,
                    language: t.language.clone(),
                    codec: t.codec.clone(),
                    title: t.title.clone(),
                    is_forced: t.is_forced,
                    is_hearing_impaired: t.is_hearing_impaired,
                },
                None => RememberedSubtitle {
                    series_id,
                    off: true,
                    language: None,
                    codec: None,
                    title: None,
                    is_forced: false,
                    is_hearing_impaired: false,
                },
            });
        }
        let needs_burn_in = track.as_ref().is_some_and(|t| {
            t.renderer == SubtitleRenderer::BurnIn
                || (t.renderer == SubtitleRenderer::Bitmap
                    && state.bitmap_fallback_indices.contains(&t.index))
        });
        if needs_burn_in {
            return SubAction::Renegotiate { burn_in: true };
        }
        if state.current_burn_in {
            return SubAction::Renegotiate { burn_in: false };
        }

        let op_gen = state.op_gen;
        let fonts = session.fonts.clone();
        let is_ios = state.caps.as_ref().is_some_and(|c| c.is_ios);
        let clear_secondary =
            index.is_some() && ctrl.secondary_subtitle.try_get_untracked().flatten() == index;
        if clear_secondary {
            state.subtitles.clear_secondary(ctrl);
        }
        let offset_ticks = session.transcoding_offset_ticks;
        if let Some(dom) = state.dom.as_mut() {
            let is_playing = !dom.video.paused() && !dom.video.ended();
            let pos = session::media_timeline_secs(dom.video.current_time(), offset_ticks);
            let rate = dom.video.playback_rate();
            state.subtitles.activate_primary(
                instance_id,
                op_gen,
                ctrl,
                dom,
                track.as_ref(),
                &fonts,
                is_ios,
                offset_secs,
                pos,
                rate,
                is_playing && is_document_visible(),
            );
        }
        if let Some(sess) = state.session.as_mut() {
            sess.selected_subtitle_index = index;
        }
        if let Some(saved) = state.saved_selection.as_mut() {
            saved.subtitle_stream_index = Some(index.unwrap_or(-1));
            saved.burn_in_subtitles = false;
            saved.explicit_subtitle = true;
            if clear_secondary {
                saved.secondary_subtitle = None;
            }
        }
        let mut snap = state.current_snapshot(None);
        snap.subtitle_stream_index = index;
        if let Some(rep) = state.reporter.as_ref().filter(|r| r.start_sent()) {
            rep.send_now(
                mchub_models::PlaybackEventKind::SubtitleTrackChange,
                snap,
                false,
            );
        }
        SubAction::SwitchedLocally { clear_secondary }
    });

    match action {
        SubAction::Noop => {}
        SubAction::SwitchedLocally { clear_secondary } => {
            let _ = ctrl.selected_subtitle.try_set(index);
            if clear_secondary {
                let _ = ctrl.secondary_subtitle.try_set(None);
            }
        }
        SubAction::Renegotiate { burn_in } => {
            if index.is_some() && ctrl.secondary_subtitle.try_get_untracked().flatten() == index {
                let _ = ctrl.secondary_subtitle.try_set(None);
            }
            if let Some(mut spec) =
                build_current_switch_spec(ctrl, PlaybackStartReason::TrackChange, true)
            {
                spec.subtitle_stream_index = Some(index.unwrap_or(-1));
                spec.burn_in_subtitles = burn_in;
                let _ = ctrl.selected_subtitle.try_set(index);
                begin_negotiation(ctrl, spec);
            }
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn select_secondary_subtitle(ctrl: PlayerController, index: Option<i32>) {
    if is_preview_active(ctrl) {
        preview::select_secondary_subtitle(ctrl, index);
        return;
    }
    let instance_id = ctrl.instance_id();
    let accepted = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(state) = guard.as_mut() else {
            return false;
        };
        if state.instance_id != instance_id {
            return false;
        }
        let track = match index {
            Some(idx) => {
                if ctrl.selected_subtitle.try_get_untracked().flatten() == Some(idx) {
                    return false;
                }
                let Some(t) = state
                    .session
                    .as_ref()
                    .and_then(|s| s.subtitle_tracks.iter().find(|t| t.index == idx))
                else {
                    return false;
                };
                if t.renderer != SubtitleRenderer::Text {
                    return false;
                }
                Some(t.clone())
            }
            None => None,
        };
        let op_gen = state.op_gen;
        let offset_ticks = state
            .session
            .as_ref()
            .map_or(0, |s| s.transcoding_offset_ticks);
        let (pos, rate, is_playing) = state.dom.as_ref().map_or_else(
            || {
                (
                    ctrl.position_secs.try_get_untracked().unwrap_or(0.0),
                    ctrl.playback_rate.try_get_untracked().unwrap_or(1.0),
                    false,
                )
            },
            |d| {
                (
                    session::media_timeline_secs(d.video.current_time(), offset_ticks),
                    d.video.playback_rate(),
                    !d.video.paused() && !d.video.ended(),
                )
            },
        );
        state.subtitles.activate_secondary(
            instance_id,
            op_gen,
            ctrl,
            track.as_ref(),
            pos,
            rate,
            is_playing && is_document_visible(),
        );
        if let Some(saved) = state.saved_selection.as_mut() {
            saved.secondary_subtitle = index;
        }
        true
    });
    if accepted {
        let _ = ctrl.secondary_subtitle.try_set(index);
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn set_subtitle_offset(ctrl: PlayerController, secs: f64) {
    if is_preview_active(ctrl) {
        preview::set_subtitle_offset(ctrl, secs);
        return;
    }
    if !secs.is_finite() {
        return;
    }
    let rounded = super::controller::clamp_subtitle_offset(secs);
    set_if_changed(ctrl.subtitle_offset_secs, rounded);
    let instance_id = ctrl.instance_id();
    let visible = is_document_visible();
    ENGINE.with(|slot| {
        if let Some(state) = slot.borrow_mut().as_mut() {
            if state.instance_id == instance_id {
                let offset_ticks = state
                    .session
                    .as_ref()
                    .map_or(0, |s| s.transcoding_offset_ticks);
                let (pos, rate, is_playing) = state.dom.as_ref().map_or_else(
                    || {
                        (
                            ctrl.position_secs.try_get_untracked().unwrap_or(0.0),
                            ctrl.playback_rate.try_get_untracked().unwrap_or(1.0),
                            false,
                        )
                    },
                    |d| {
                        (
                            session::media_timeline_secs(d.video.current_time(), offset_ticks),
                            d.video.playback_rate(),
                            !d.video.paused() && !d.video.ended(),
                        )
                    },
                );
                state.subtitles.set_offset(
                    instance_id,
                    ctrl,
                    pos,
                    rounded,
                    rate,
                    is_playing && visible,
                );
            }
        }
    });
}

#[cfg(target_arch = "wasm32")]
pub(super) fn set_quality(ctrl: PlayerController, quality: QualityPreference) {
    if is_preview_active(ctrl) {
        preview::set_quality(ctrl, quality);
        return;
    }
    if ctrl.quality.try_get_untracked() == Some(quality) {
        return;
    }
    let instance_id = ctrl.instance_id();
    cancel_volume_prefs_sync(instance_id);
    let _ = ctrl.quality.try_set(quality);
    let mut updated_prefs = ctrl.prefs.try_get_untracked().unwrap_or_default();
    if let Some(vol) = ctrl.volume.try_get_untracked() {
        updated_prefs.volume = vol;
    }
    updated_prefs.quality = quality;
    let _ = ctrl.prefs.try_set(updated_prefs.clone());
    prefs::schedule_save_prefs(updated_prefs);

    if let Some(spec) = build_current_switch_spec(ctrl, PlaybackStartReason::QualityChange, true) {
        begin_negotiation(ctrl, spec);
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn select_version(ctrl: PlayerController, media_source_id: &str) {
    if is_preview_active(ctrl) {
        preview::select_version(ctrl, media_source_id);
        return;
    }
    if ctrl
        .selected_version
        .try_get_untracked()
        .flatten()
        .as_deref()
        == Some(media_source_id)
    {
        return;
    }
    let instance_id = ctrl.instance_id();
    ENGINE.with(|slot| {
        if let Some(state) = slot.borrow_mut().as_mut() {
            if state.instance_id == instance_id {
                state.fallback = FallbackFlags::default();
                state.bitmap_fallback_indices.clear();
            }
        }
    });
    let _ = ctrl
        .selected_version
        .try_set(Some(media_source_id.to_string()));
    if let Some(mut spec) =
        build_current_switch_spec(ctrl, PlaybackStartReason::VersionChange, true)
    {
        spec.media_source_id = Some(media_source_id.to_string());
        spec.audio_stream_index = None;
        spec.subtitle_stream_index = None;
        spec.burn_in_subtitles = false;
        begin_negotiation(ctrl, spec);
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn set_aspect(ctrl: PlayerController, aspect: AspectMode) {
    if is_preview_active(ctrl) {
        preview::set_aspect(ctrl, aspect);
        return;
    }
    let instance_id = ctrl.instance_id();
    cancel_volume_prefs_sync(instance_id);
    set_if_changed(ctrl.aspect, aspect);
    let mut updated_prefs = ctrl.prefs.try_get_untracked().unwrap_or_default();
    if let Some(vol) = ctrl.volume.try_get_untracked() {
        updated_prefs.volume = vol;
    }
    updated_prefs.aspect = aspect;
    let _ = ctrl.prefs.try_set(updated_prefs.clone());
    prefs::schedule_save_prefs(updated_prefs);

    ENGINE.with(|slot| {
        if let Some(state) = slot.borrow().as_ref() {
            if state.instance_id == instance_id {
                if let Some(dom) = state.dom.as_ref() {
                    apply_aspect_css(&dom.video, aspect);
                    state.subtitles.resize(dom, aspect, dom.video.paused());
                }
            }
        }
    });
}

#[cfg(target_arch = "wasm32")]
pub(super) fn toggle_fullscreen(ctrl: PlayerController) {
    if is_preview_active(ctrl) {
        preview::toggle_fullscreen(ctrl);
        return;
    }
    let Some(document) = web_sys::window().and_then(|w| w.document()) else {
        return;
    };
    let instance_id = ctrl.instance_id();
    let info = ENGINE.with(|slot| {
        let guard = slot.borrow();
        let state = guard.as_ref()?;
        if state.instance_id != instance_id {
            return None;
        }
        let dom = state.dom.as_ref()?;
        let is_mobile = state.caps.as_ref().is_some_and(|c| c.is_mobile);
        let is_ios = state.caps.as_ref().is_some_and(|c| c.is_ios);
        Some((dom.root.clone(), dom.video.clone(), is_mobile, is_ios))
    });
    let Some((root, video, is_mobile, is_ios)) = info else {
        return;
    };
    if document.fullscreen_element().is_some() {
        document.exit_fullscreen();
        bridge::unlock_orientation();
        return;
    }
    if bridge::is_webkit_displaying_fullscreen(&video) {
        let _ = bridge::webkit_exit_fullscreen(&video);
        return;
    }
    if is_ios {
        let _ = bridge::webkit_enter_fullscreen(&video);
        return;
    }
    if root.request_fullscreen().is_ok() {
        if is_mobile {
            bridge::lock_landscape();
        }
    } else {
        let _ = bridge::webkit_enter_fullscreen(&video);
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn toggle_pip(ctrl: PlayerController) {
    if is_preview_active(ctrl) {
        preview::toggle_pip(ctrl);
        return;
    }
    let instance_id = ctrl.instance_id();
    let video = ENGINE.with(|slot| {
        let guard = slot.borrow();
        let state = guard.as_ref()?;
        (state.instance_id == instance_id).then(|| state.dom.as_ref().map(|d| d.video.clone()))?
    });
    let Some(video) = video else {
        return;
    };
    if bridge::is_in_pip(&video) {
        bridge::exit_pip();
    } else if bridge::is_pip_supported(&video) {
        bridge::request_pip(&video);
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn show_airplay_picker(ctrl: PlayerController) {
    if is_preview_active(ctrl) {
        preview::show_airplay_picker(ctrl);
        return;
    }
    let instance_id = ctrl.instance_id();
    let video = ENGINE.with(|slot| {
        let guard = slot.borrow();
        let state = guard.as_ref()?;
        (state.instance_id == instance_id).then(|| state.dom.as_ref().map(|d| d.video.clone()))?
    });
    if let Some(video) = video {
        bridge::show_airplay_picker(&video);
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn skip_segment(ctrl: PlayerController) {
    if is_preview_active(ctrl) {
        preview::skip_segment(ctrl);
        return;
    }
    if let Some(segment) = ctrl.active_segment.try_get_untracked().flatten() {
        let _ = ctrl.active_segment.try_set(None);
        seek_to(ctrl, ticks_to_secs(segment.end_ticks));
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn play_next(ctrl: PlayerController) {
    if is_preview_active(ctrl) {
        preview::play_next(ctrl);
        return;
    }
    let next = ctrl
        .item
        .try_with_untracked(|i| i.as_ref().and_then(|r| r.next.clone()))
        .flatten();
    if let Some(next) = next {
        play_item(ctrl, &next.id, Some(StartAt::Beginning));
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn play_previous(ctrl: PlayerController) {
    if is_preview_active(ctrl) {
        preview::play_previous(ctrl);
        return;
    }
    if ctrl.position_secs.try_get_untracked().unwrap_or(0.0) > 5.0
        && !ctrl.is_live.try_get_untracked().unwrap_or(false)
    {
        seek_to(ctrl, 0.0);
        return;
    }
    let prev = ctrl
        .item
        .try_with_untracked(|i| i.as_ref().and_then(|r| r.previous.clone()))
        .flatten();
    if let Some(prev) = prev {
        play_item(ctrl, &prev.id, Some(StartAt::Beginning));
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn cancel_up_next(ctrl: PlayerController) {
    if is_preview_active(ctrl) {
        preview::cancel_up_next(ctrl);
        return;
    }
    let instance_id = ctrl.instance_id();
    ENGINE.with(|slot| {
        if let Some(state) = slot.borrow_mut().as_mut() {
            if state.instance_id == instance_id {
                state.up_next_dismissed = true;
            }
        }
    });
    let _ = ctrl.up_next.try_set(None);
}

#[cfg(target_arch = "wasm32")]
pub(super) fn update_prefs(ctrl: PlayerController, next: PlayerLocalPrefs) {
    let prev = ctrl.prefs.try_get_untracked().unwrap_or_default();
    let sanitized = prefs::sanitize_prefs(next);
    if is_preview_active(ctrl) {
        preview::update_prefs(ctrl, sanitized);
        return;
    }
    let instance_id = ctrl.instance_id();
    cancel_volume_prefs_sync(instance_id);

    let prev_volume = ctrl.volume.try_get_untracked().unwrap_or(1.0);
    let prev_muted = ctrl.muted.try_get_untracked().unwrap_or(false);
    let prev_aspect = ctrl.aspect.try_get_untracked().unwrap_or_default();
    let prev_quality = ctrl.quality.try_get_untracked().unwrap_or_default();

    let vol_changed = (sanitized.volume - prev_volume).abs() > 0.001;
    let mute_changed = sanitized.muted != prev_muted;
    let aspect_changed = sanitized.aspect != prev_aspect;
    let quality_changed = sanitized.quality != prev_quality;

    // Write `ctrl.prefs` and schedule persistence exactly once, then apply side-effects directly.
    batch(|| {
        set_if_changed(ctrl.prefs, sanitized.clone());
        if vol_changed {
            let _ = ctrl.volume.try_set(sanitized.volume);
        }
        if mute_changed {
            let _ = ctrl.muted.try_set(sanitized.muted);
        }
        if aspect_changed {
            let _ = ctrl.aspect.try_set(sanitized.aspect);
        }
        if quality_changed {
            let _ = ctrl.quality.try_set(sanitized.quality);
        }
    });
    prefs::schedule_save_prefs(sanitized.clone());

    if prefs::portable_prefs_changed(&prev, &sanitized) {
        if let Some(ctx) = ctrl.app_ctx() {
            prefs::schedule_sync_player_prefs(ctx, prefs::extract_synced_prefs(&sanitized));
        }
    }

    if vol_changed || mute_changed || aspect_changed {
        let video = ENGINE.with(|slot| {
            let mut guard = slot.borrow_mut();
            let state = guard.as_mut()?;
            if state.instance_id != instance_id {
                return None;
            }
            if vol_changed || mute_changed {
                let paused = state.dom.as_ref().map(|d| d.video.paused()).unwrap_or(true);
                if let Some(rep) = state.reporter.as_mut() {
                    rep.schedule_volume_change(ctrl, paused);
                }
            }
            if aspect_changed {
                if let Some(dom) = state.dom.as_ref() {
                    apply_aspect_css(&dom.video, sanitized.aspect);
                    state
                        .subtitles
                        .resize(dom, sanitized.aspect, dom.video.paused());
                }
            }
            state.dom.as_ref().map(|d| d.video.clone())
        });
        if let Some(video) = video {
            if vol_changed && (video.volume() - sanitized.volume).abs() > 0.001 {
                video.set_volume(sanitized.volume);
            }
            if mute_changed && video.muted() != sanitized.muted {
                video.set_muted(sanitized.muted);
            }
        }
    }

    if quality_changed {
        if let Some(spec) =
            build_current_switch_spec(ctrl, PlaybackStartReason::QualityChange, true)
        {
            begin_negotiation(ctrl, spec);
        }
    }
    refresh_overlays_now(instance_id, ctrl);
}

#[cfg(target_arch = "wasm32")]
pub(super) fn apply_synced_prefs(ctrl: PlayerController, synced: SyncedPlayerPrefs) {
    let current = ctrl.prefs.try_get_untracked().unwrap_or_default();
    let merged = prefs::merge_synced_prefs(&current, &synced);
    if merged == current {
        return;
    }
    let _ = ctrl.prefs.try_set(merged.clone());
    prefs::apply_synced_prefs_to_storage(&synced);
    if !is_preview_active(ctrl) {
        refresh_overlays_now(ctrl.instance_id(), ctrl);
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn set_stats_open(ctrl: PlayerController, open: bool) {
    set_if_changed(ctrl.stats_open, open);
    if is_preview_active(ctrl) {
        preview::set_stats_open(ctrl, open);
        return;
    }
    let instance_id = ctrl.instance_id();
    let now_ms = if open { js_sys::Date::now() } else { 0.0 };
    let refresh_info = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id {
            return None;
        }
        if let Some(rep) = state.reporter.as_mut() {
            rep.set_stats_polling(ctrl, open);
        }
        if !open {
            return None;
        }
        state.last_stats_update_ms = now_ms;
        let video = state.dom.as_ref()?.video.clone();
        let offset = state
            .session
            .as_ref()
            .map_or(0, |s| s.transcoding_offset_ticks);
        let pos = session::media_timeline_secs(video.current_time(), offset);
        Some((
            video,
            pos,
            offset,
            state.latest_bandwidth_bps,
            state.latest_level.clone(),
            state.latest_video_resolution,
        ))
    });
    if let Some((video, pos, offset, bw, level, res)) = refresh_info {
        update_buffered_and_stats(ctrl, &video, pos, offset, true, bw, level, res);
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn retry(ctrl: PlayerController) {
    if is_preview_active(ctrl) {
        preview::retry(ctrl);
        return;
    }
    if ctrl.item.try_with_untracked(Option::is_some) == Some(true) {
        let pos = ctrl.position_secs.try_get_untracked().unwrap_or(0.0);
        let at = if ctrl.is_live.try_get_untracked().unwrap_or(false) {
            StartAt::Beginning
        } else {
            StartAt::Seconds(pos)
        };
        start_inner(ctrl, at, PlaybackStartReason::Reconnect, true);
    } else if let Some(id) = ctrl.requested_item_id.try_get_untracked().flatten() {
        open(
            ctrl,
            &id,
            OpenOptions {
                user_initiated: true,
                ..OpenOptions::default()
            },
        );
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn close(ctrl: PlayerController) {
    let instance_id = ctrl.instance_id();
    prefs::flush_pending_prefs();
    let owned = ENGINE.with(|slot| {
        let matches = slot
            .borrow()
            .as_ref()
            .is_some_and(|s| s.instance_id == instance_id);
        if matches {
            slot.borrow_mut().take()
        } else {
            None
        }
    });
    if let Some(mut state) = owned {
        if state.mode == BackendMode::Preview {
            preview::close(ctrl);
        }
        state.bump_gen();
        state.live_refresh_timer = None;
        state.sleep_timer = None;
        state.sleep_deadline_ms = None;
        state.subtitle_refresh_gen = state.subtitle_refresh_gen.wrapping_add(1);
        state.volume_prefs_timer = None;
        state.detach_stream(state.mode == BackendMode::Real, false);
        if let Some(dom) = state.dom.as_ref() {
            exit_presentation_modes(dom);
            bridge::clear_element_controller_api(&dom.root);
        }
        state.dom_bindings = None;
        state.media_session = None;
        state.dom = None;
    }
    batch(|| {
        set_if_changed(ctrl.status, PlayerStatus::Idle);
        let _ = ctrl.session.try_set(None);
        set_if_changed(ctrl.switching, false);
        set_if_changed(ctrl.autoplay_blocked, false);
        set_if_changed(ctrl.fullscreen, false);
        set_if_changed(ctrl.pip, false);
        set_if_changed(ctrl.behind_live, false);
        if ctrl.active_cues.try_with_untracked(|c| !c.is_empty()) == Some(true) {
            let _ = ctrl.active_cues.try_set(Vec::new());
        }
        if ctrl.secondary_cues.try_with_untracked(|c| !c.is_empty()) == Some(true) {
            let _ = ctrl.secondary_cues.try_set(Vec::new());
        }
        if ctrl.active_segment.try_with_untracked(Option::is_some) == Some(true) {
            let _ = ctrl.active_segment.try_set(None);
        }
        if ctrl.up_next.try_with_untracked(Option::is_some) == Some(true) {
            let _ = ctrl.up_next.try_set(None);
        }
        set_if_changed(ctrl.requested_item_id, None);
        set_if_changed(ctrl.is_favorite, false);
        set_if_changed(ctrl.is_played, false);
        set_if_changed(ctrl.favorite_busy, false);
        set_if_changed(ctrl.played_busy, false);
        set_if_changed(ctrl.sleep_timer_mode, SleepTimerMode::Off);
        set_if_changed(ctrl.sleep_timer_remaining_secs, None);
        set_if_changed(ctrl.subtitles_refreshing, false);
    });
}

#[cfg(target_arch = "wasm32")]
fn current_non_live_item_id(ctrl: PlayerController) -> Option<String> {
    if ctrl.is_live.try_get_untracked().unwrap_or(false) {
        return None;
    }
    ctrl.item
        .try_with_untracked(|opt| {
            let item = &opt.as_ref()?.item;
            if item.kind == MediaKind::LiveTv || !is_safe_media_id(&item.id) {
                None
            } else {
                Some(item.id.clone())
            }
        })
        .flatten()
}

#[cfg(target_arch = "wasm32")]
pub(super) fn toggle_favorite(ctrl: PlayerController) {
    let Some(item_id) = current_non_live_item_id(ctrl) else {
        return;
    };
    if ctrl.favorite_busy.try_get_untracked().unwrap_or(false) {
        return;
    }
    let prev = ctrl.is_favorite.try_get_untracked().unwrap_or(false);
    let next = !prev;
    let _ = ctrl.favorite_busy.try_set(true);
    let _ = ctrl.is_favorite.try_set(next);
    let _ = ctrl.item.try_update(|opt| {
        if let Some(resp) = opt.as_mut() {
            if resp.item.id == item_id {
                resp.item.is_favorite = next;
            }
        }
    });

    let path = library_paths::item_favorite(&item_id);
    spawn_local(async move {
        let outcome = if next {
            api::api_put::<serde_json::Value, UserDataStatus>(&path, &serde_json::json!({})).await
        } else {
            api::api_delete::<UserDataStatus>(&path).await
        };
        if current_non_live_item_id(ctrl).as_deref() != Some(item_id.as_str()) {
            return;
        }
        match outcome {
            Ok(status) => {
                let _ = ctrl.is_favorite.try_set(status.is_favorite);
                let _ = ctrl.item.try_update(|opt| {
                    if let Some(resp) = opt.as_mut() {
                        if resp.item.id == item_id {
                            resp.item.is_favorite = status.is_favorite;
                        }
                    }
                });
                let _ = ctrl.favorite_busy.try_set(false);
                ctrl.emit_notice(
                    if status.is_favorite {
                        "Added to favorites"
                    } else {
                        "Removed from favorites"
                    },
                    false,
                );
            }
            Err(_) => {
                let _ = ctrl.is_favorite.try_set(prev);
                let _ = ctrl.item.try_update(|opt| {
                    if let Some(resp) = opt.as_mut() {
                        if resp.item.id == item_id {
                            resp.item.is_favorite = prev;
                        }
                    }
                });
                let _ = ctrl.favorite_busy.try_set(false);
                ctrl.emit_notice("Couldn't update favorites", true);
            }
        }
    });
}

#[cfg(target_arch = "wasm32")]
pub(super) fn toggle_played(ctrl: PlayerController) {
    let Some(item_id) = current_non_live_item_id(ctrl) else {
        return;
    };
    if ctrl.played_busy.try_get_untracked().unwrap_or(false) {
        return;
    }
    let prev = ctrl.is_played.try_get_untracked().unwrap_or(false);
    let next = !prev;
    let _ = ctrl.played_busy.try_set(true);
    let _ = ctrl.is_played.try_set(next);
    let _ = ctrl.item.try_update(|opt| {
        if let Some(resp) = opt.as_mut() {
            if resp.item.id == item_id {
                resp.item.played = next;
            }
        }
    });

    let path = library_paths::item_played(&item_id);
    spawn_local(async move {
        let outcome = if next {
            api::api_put::<serde_json::Value, UserDataStatus>(&path, &serde_json::json!({})).await
        } else {
            api::api_delete::<UserDataStatus>(&path).await
        };
        if current_non_live_item_id(ctrl).as_deref() != Some(item_id.as_str()) {
            return;
        }
        match outcome {
            Ok(status) => {
                let _ = ctrl.is_played.try_set(status.played);
                let _ = ctrl.item.try_update(|opt| {
                    if let Some(resp) = opt.as_mut() {
                        if resp.item.id == item_id {
                            resp.item.played = status.played;
                        }
                    }
                });
                let _ = ctrl.played_busy.try_set(false);
                ctrl.emit_notice(
                    if status.played {
                        "Marked as watched"
                    } else {
                        "Marked as unwatched"
                    },
                    false,
                );
            }
            Err(_) => {
                let _ = ctrl.is_played.try_set(prev);
                let _ = ctrl.item.try_update(|opt| {
                    if let Some(resp) = opt.as_mut() {
                        if resp.item.id == item_id {
                            resp.item.played = prev;
                        }
                    }
                });
                let _ = ctrl.played_busy.try_set(false);
                ctrl.emit_notice("Couldn't update watched status", true);
            }
        }
    });
}

#[cfg(target_arch = "wasm32")]
fn tick_sleep_timer(instance_id: u64, ctrl: PlayerController) {
    let mode = ctrl
        .sleep_timer_mode
        .try_get_untracked()
        .unwrap_or(SleepTimerMode::Off);
    if !matches!(mode, SleepTimerMode::Minutes(_)) {
        ENGINE.with(|slot| {
            if let Some(state) = slot.borrow_mut().as_mut() {
                if state.instance_id == instance_id {
                    state.sleep_timer = None;
                    state.sleep_deadline_ms = None;
                }
            }
        });
        return;
    }
    let deadline_ms = ENGINE.with(|slot| {
        slot.borrow()
            .as_ref()
            .filter(|s| s.instance_id == instance_id)
            .and_then(|s| s.sleep_deadline_ms)
    });
    let (next_rem, expired) = remaining_secs_until_deadline(deadline_ms, js_sys::Date::now());
    if expired {
        ENGINE.with(|slot| {
            if let Some(state) = slot.borrow_mut().as_mut() {
                if state.instance_id == instance_id {
                    state.sleep_timer = None;
                    state.sleep_deadline_ms = None;
                }
            }
        });
        let _ = ctrl.sleep_timer_mode.try_set(SleepTimerMode::Off);
        let _ = ctrl.sleep_timer_remaining_secs.try_set(None);
        pause(ctrl);
        ctrl.emit_notice("Sleep timer ended — playback paused", false);
    } else {
        let _ = ctrl.sleep_timer_remaining_secs.try_set(next_rem);
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn set_sleep_timer(ctrl: PlayerController, mode: SleepTimerMode) {
    ensure_engine(ctrl);
    let instance_id = ctrl.instance_id();
    let effective_mode = match mode {
        SleepTimerMode::Minutes(0) => SleepTimerMode::Off,
        other => other,
    };

    ENGINE.with(|slot| {
        if let Some(state) = slot.borrow_mut().as_mut() {
            if state.instance_id == instance_id {
                state.sleep_timer = None;
                state.sleep_deadline_ms = None;
            }
        }
    });

    let _ = ctrl.sleep_timer_mode.try_set(effective_mode);
    match effective_mode {
        SleepTimerMode::Off => {
            let _ = ctrl.sleep_timer_remaining_secs.try_set(None);
            if !is_preview_active(ctrl) {
                refresh_overlays_now(instance_id, ctrl);
            }
        }
        SleepTimerMode::Minutes(mins) => {
            let total_secs = mins.saturating_mul(60);
            let deadline = js_sys::Date::now() + f64::from(total_secs) * 1000.0;
            let _ = ctrl.sleep_timer_remaining_secs.try_set(Some(total_secs));
            ENGINE.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    if state.instance_id == instance_id {
                        state.sleep_deadline_ms = Some(deadline);
                        state.sleep_timer = Some(Interval::new(SLEEP_TIMER_TICK_MS, move || {
                            tick_sleep_timer(instance_id, ctrl);
                        }));
                    }
                }
            });
            if !is_preview_active(ctrl) {
                refresh_overlays_now(instance_id, ctrl);
            }
        }
        SleepTimerMode::EndOfEpisode => {
            let _ = ctrl.sleep_timer_remaining_secs.try_set(None);
            let _ = ctrl.up_next.try_set(None);
            if is_preview_active(ctrl) {
                preview::cancel_up_next(ctrl);
            } else {
                refresh_overlays_now(instance_id, ctrl);
            }
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn stop_local_for_remote(ctrl: PlayerController) {
    if is_preview_active(ctrl) {
        preview::pause(ctrl);
        return;
    }
    if ctrl.status.try_get_untracked() == Some(PlayerStatus::Ended) {
        return;
    }
    retire_session_to_awaiting_start(ctrl.instance_id(), ctrl, true);
}

#[cfg(target_arch = "wasm32")]
fn is_subtitle_refresh_current(instance_id: u64, refresh_gen: u64, item_id: &str) -> bool {
    ENGINE.with(|slot| {
        slot.borrow().as_ref().is_some_and(|s| {
            s.instance_id == instance_id
                && s.mode == BackendMode::Real
                && s.subtitle_refresh_gen == refresh_gen
                && s.session
                    .as_ref()
                    .is_some_and(|sess| sess.item_id == item_id)
        })
    })
}

#[cfg(target_arch = "wasm32")]
fn clear_subtitle_refreshing_if_current(
    instance_id: u64,
    refresh_gen: u64,
    ctrl: PlayerController,
) {
    let still_this_refresh = ENGINE.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|s| s.instance_id == instance_id && s.subtitle_refresh_gen == refresh_gen)
    });
    if still_this_refresh {
        let _ = ctrl.subtitles_refreshing.try_set(false);
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn refresh_subtitles(ctrl: PlayerController) {
    if is_preview_active(ctrl) || ctrl.is_live.try_get_untracked().unwrap_or(false) {
        let _ = ctrl.subtitles_refreshing.try_set(false);
        return;
    }
    let instance_id = ctrl.instance_id();
    let setup = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id || state.mode != BackendMode::Real {
            return None;
        }
        let session = state.session.as_ref()?;
        state.subtitle_refresh_gen = state.subtitle_refresh_gen.wrapping_add(1);
        let prev_indices: HashSet<i32> = session.subtitle_tracks.iter().map(|t| t.index).collect();
        let prev_count = session.subtitle_tracks.len();
        Some((
            state.subtitle_refresh_gen,
            session.item_id.clone(),
            prev_indices,
            prev_count,
        ))
    });
    let Some((refresh_gen, item_id, prev_indices, prev_count)) = setup else {
        let _ = ctrl.subtitles_refreshing.try_set(false);
        return;
    };

    let _ = ctrl.subtitles_refreshing.try_set(true);
    spawn_local(async move {
        let mut found_new = false;
        let mut had_error = false;
        let is_demo = ctrl.demo_mode() == Some(true);

        // Phase 1: probe without tearing down or interrupting live playback until a new
        // subtitle track actually appears in Jellyfin's PlaybackInfo response.
        for attempt in 0..SUBTITLE_REFRESH_MAX_ATTEMPTS {
            TimeoutFuture::new(SUBTITLE_REFRESH_INTERVAL_MS).await;
            if !is_subtitle_refresh_current(instance_id, refresh_gen, &item_id) {
                clear_subtitle_refreshing_if_current(instance_id, refresh_gen, ctrl);
                return;
            }
            let Some(probe_spec) =
                build_current_switch_spec(ctrl, PlaybackStartReason::TrackChange, false)
            else {
                break;
            };
            let probe_prep = ENGINE.with(|slot| {
                let guard = slot.borrow();
                let state = guard.as_ref()?;
                if state.instance_id != instance_id || state.subtitle_refresh_gen != refresh_gen {
                    return None;
                }
                Some((state.fallback, state.caps.clone()))
            });
            let Some((fallback, cached_caps)) = probe_prep else {
                break;
            };

            let quality = ctrl.quality.try_get_untracked().unwrap_or_default();
            let caps = match cached_caps {
                Some(c) => c,
                None => {
                    let probed = capabilities::probe_capabilities().await;
                    ENGINE.with(|slot| {
                        if let Some(state) = slot.borrow_mut().as_mut() {
                            if state.instance_id == instance_id {
                                state.caps = Some(probed.clone());
                            }
                        }
                    });
                    probed
                }
            };
            if !is_subtitle_refresh_current(instance_id, refresh_gen, &item_id) {
                clear_subtitle_refreshing_if_current(instance_id, refresh_gen, ctrl);
                return;
            }
            let max_streaming_bitrate = resolve_max_bitrate(ctrl, quality).await;
            if !is_subtitle_refresh_current(instance_id, refresh_gen, &item_id) {
                clear_subtitle_refreshing_if_current(instance_id, refresh_gen, ctrl);
                return;
            }

            let probe_req = build_playback_start_request(NegotiateParams {
                capabilities: caps.clone(),
                start_position_ticks: probe_spec.start_position_ticks,
                media_source_id: probe_spec.media_source_id.clone(),
                audio_stream_index: probe_spec.audio_stream_index,
                subtitle_stream_index: probe_spec.subtitle_stream_index,
                max_streaming_bitrate,
                fallback,
                burn_in_subtitles: probe_spec.burn_in_subtitles,
                replaces_handle: None,
                reason: PlaybackStartReason::TrackChange,
            });
            let url = player_paths::playback_start(&probe_spec.item_id);
            let probe_session = match api::api_post::<_, PlaybackSession>(&url, &probe_req).await {
                Ok(s) => s,
                Err(_) => {
                    had_error = true;
                    break;
                }
            };
            let has_new =
                has_new_subtitle_track(&prev_indices, prev_count, &probe_session.subtitle_tracks);
            // Always release the temporary probe handle before either continuing or switching.
            send_orphan_stop(&probe_session.item_id, &probe_session.handle);

            if !is_subtitle_refresh_current(instance_id, refresh_gen, &item_id) {
                clear_subtitle_refreshing_if_current(instance_id, refresh_gen, ctrl);
                return;
            }

            if !has_new {
                if is_demo || attempt + 1 >= SUBTITLE_REFRESH_MAX_ATTEMPTS {
                    break;
                }
                continue;
            }

            // Phase 2: new track detected — perform ONE clean live renegotiation at the fresh
            // playback position so the new subtitle track is immediately selectable.
            let Some(live_spec) =
                build_current_switch_spec(ctrl, PlaybackStartReason::TrackChange, true)
            else {
                break;
            };
            let live_prep = ENGINE.with(|slot| {
                let mut guard = slot.borrow_mut();
                let state = guard.as_mut()?;
                if state.instance_id != instance_id || state.subtitle_refresh_gen != refresh_gen {
                    return None;
                }
                let gen = state.bump_gen();
                state.clear_watchdogs();
                Some((gen, state.fallback))
            });
            let Some((op_gen, live_fallback)) = live_prep else {
                break;
            };

            let _ = ctrl.switching.try_set(true);
            let live_req = build_playback_start_request(NegotiateParams {
                capabilities: caps,
                start_position_ticks: live_spec.start_position_ticks,
                media_source_id: live_spec.media_source_id.clone(),
                audio_stream_index: live_spec.audio_stream_index,
                subtitle_stream_index: live_spec.subtitle_stream_index,
                max_streaming_bitrate,
                fallback: live_fallback,
                burn_in_subtitles: live_spec.burn_in_subtitles,
                replaces_handle: live_spec.replaces_handle.clone(),
                reason: PlaybackStartReason::TrackChange,
            });
            let live_session = match api::api_post::<_, PlaybackSession>(&url, &live_req).await {
                Ok(s) => s,
                Err(_) => {
                    had_error = true;
                    if is_generation_current(instance_id, op_gen) {
                        let _ = ctrl.switching.try_set(false);
                    }
                    break;
                }
            };
            if !is_generation_current(instance_id, op_gen) {
                send_orphan_stop(&live_session.item_id, &live_session.handle);
                clear_subtitle_refreshing_if_current(instance_id, refresh_gen, ctrl);
                return;
            }

            let burn_in = is_burn_in_session(&live_session, live_spec.burn_in_subtitles);
            ENGINE.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    if state.instance_id == instance_id && state.op_gen == op_gen {
                        state.current_burn_in = burn_in;
                    }
                }
            });
            attach_session_to_dom(instance_id, op_gen, ctrl, live_session, live_spec.restore);
            found_new = true;
            break;
        }

        if is_subtitle_refresh_current(instance_id, refresh_gen, &item_id) {
            let _ = ctrl.subtitles_refreshing.try_set(false);
            if found_new {
                ctrl.emit_notice("New subtitle track ready", false);
            } else if had_error {
                ctrl.emit_notice("Couldn't refresh subtitle tracks yet", true);
            } else if is_demo {
                ctrl.emit_notice("Subtitle tracks refreshed", false);
            } else {
                ctrl.emit_notice(
                    "Subtitles are still processing on the server — check back shortly",
                    false,
                );
            }
        } else {
            clear_subtitle_refreshing_if_current(instance_id, refresh_gen, ctrl);
        }
    });
}

// ---------------------------------------------------------------------------------------------
// Media element, HLS, subtitle, and reconnect event handlers (wasm32)
// ---------------------------------------------------------------------------------------------

#[cfg(target_arch = "wasm32")]
fn on_pagehide(instance_id: u64) {
    prefs::flush_pending_prefs();
    ENGINE.with(|slot| {
        if let Some(state) = slot.borrow_mut().as_mut() {
            if state.instance_id == instance_id && state.mode == BackendMode::Real {
                let snap = state.current_snapshot(None);
                if let Some(rep) = state.reporter.as_mut() {
                    rep.send_stop_beacon(snap);
                }
            }
        }
    });
}

#[cfg(target_arch = "wasm32")]
fn on_loaded_metadata(instance_id: u64, ctrl: PlayerController) {
    let seek_action = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id {
            return None;
        }
        if !state.want_play {
            state.direct_canplay_timer = None;
        }
        let video = state.dom.as_ref()?.video.clone();
        let is_progressive = state.hls.is_none()
            && matches!(
                state.session.as_ref().map(|s| &s.stream),
                Some(PlaybackStream::Progressive { .. })
            );
        let offset = state
            .session
            .as_ref()
            .map_or(0, |s| s.transcoding_offset_ticks);
        let pending = state.pending_seek_secs.take();
        let target = pending.and_then(|p| {
            let el_target = (p - ticks_to_secs(offset)).max(0.0);
            if (video.current_time() - el_target).abs() > 0.25 {
                state.suppress_next_seek_event = true;
                Some(el_target)
            } else {
                state.start_position_applied = true;
                None
            }
        });
        Some((video, target, is_progressive))
    });
    if let Some((video, el_target, is_progressive)) = seek_action {
        if let Some(el_target) = el_target {
            video.set_current_time(el_target);
        }
        if is_progressive && video.preload() != "auto" {
            video.set_preload("auto");
        }
    }
    sync_duration(instance_id, ctrl);
    on_video_resize(instance_id, ctrl);
}

#[cfg(target_arch = "wasm32")]
fn on_loaded_data(instance_id: u64, ctrl: PlayerController) {
    let info = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id {
            return None;
        }
        state.direct_stream_ready = true;
        state.direct_canplay_timer = None;
        let video = state.dom.as_ref()?.video.clone();
        let paused = video.paused();
        let want_play = state.want_play;
        let offset = state
            .session
            .as_ref()
            .map_or(0, |s| s.transcoding_offset_ticks);
        let pos = session::media_timeline_secs(video.current_time(), offset);
        Some((
            paused,
            want_play,
            video,
            pos,
            offset,
            state.latest_bandwidth_bps,
            state.latest_level.clone(),
            state.latest_video_resolution,
        ))
    });
    let Some((paused, want_play, video, pos, offset, bw, level, res)) = info else {
        return;
    };
    let stats_open = ctrl.stats_open.try_get_untracked() == Some(true);
    update_buffered_and_stats(ctrl, &video, pos, offset, stats_open, bw, level, res);
    if want_play && paused {
        return;
    }
    set_if_changed(ctrl.switching, false);
}

#[cfg(target_arch = "wasm32")]
fn on_can_play(instance_id: u64, ctrl: PlayerController) {
    let info = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id {
            return None;
        }
        state.direct_stream_ready = true;
        state.direct_canplay_timer = None;
        state.stall_nudge_timer = None;
        state.stall_fatal_timer = None;
        let paused = state.dom.as_ref().map(|d| d.video.paused()).unwrap_or(true);
        let want_play = state.want_play;
        if paused && !want_play {
            state.subtitles.stop_timer();
        }
        Some((paused, want_play))
    });
    let Some((paused, want_play)) = info else {
        return;
    };
    if want_play && paused {
        return;
    }
    set_if_changed(ctrl.switching, false);
    if paused
        && matches!(
            ctrl.status.try_get_untracked(),
            Some(PlayerStatus::Loading | PlayerStatus::Buffering)
        )
    {
        set_if_changed(ctrl.status, PlayerStatus::Paused);
    }
}

#[cfg(target_arch = "wasm32")]
fn on_playing(instance_id: u64, ctrl: PlayerController) {
    let prev_status = ctrl.status.try_get_untracked().unwrap_or_default();
    let now_ms = js_sys::Date::now();
    let visible = is_document_visible();
    let active = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(state) = guard.as_mut() else {
            return false;
        };
        if state.instance_id != instance_id || state.session.is_none() {
            return false;
        }
        state.want_play = false;
        state.start_position_applied = true;
        state.direct_stream_ready = true;
        state.direct_canplay_timer = None;
        state.stall_nudge_timer = None;
        state.stall_fatal_timer = None;
        state.hls_network_retries = 0;
        state.hls_network_retry_timer = None;
        state.hls_load_watchdog_timer = None;
        state.hls_load_settled = true;
        state.hls_load_renegotiated = false;
        state.reconnect_attempted_for = None;
        if state.hls_media_recovery_attempts > 0 && state.playing_since_ms.is_none() {
            state.playing_since_ms = Some(now_ms);
        }
        let snap = state.current_snapshot(Some(false));
        state.subtitles.sync_text_cues_and_schedule(
            instance_id,
            ctrl,
            snap.position_secs,
            snap.playback_rate,
            visible,
        );
        if let Some(rep) = state.reporter.as_mut() {
            if !rep.start_sent() {
                rep.mark_started_and_send(ctrl, snap);
            } else {
                if prev_status == PlayerStatus::Paused {
                    rep.send_now(mchub_models::PlaybackEventKind::Unpause, snap, false);
                }
                rep.set_playing_cadence(ctrl);
            }
        }
        let duration = ctrl.duration_secs.try_get_untracked().flatten();
        let is_live = ctrl.is_live.try_get_untracked().unwrap_or(false);
        if let Some(ms) = state.media_session.as_mut() {
            if ms.ensure_lease() {
                if let Some(item) = ctrl.item.try_get_untracked().flatten() {
                    ms.set_metadata(&item.item);
                }
            }
            ms.set_playback_state("playing");
            ms.update_position(
                duration,
                snap.playback_rate,
                snap.position_secs,
                is_live,
                true,
                now_ms,
            );
        }
        true
    });
    if !active {
        return;
    }
    media_session::acquire_wake_lock();
    sync_behind_live(instance_id, ctrl);
    batch(|| {
        set_if_changed(ctrl.switching, false);
        set_if_changed(ctrl.autoplay_blocked, false);
        set_if_changed(ctrl.status, PlayerStatus::Playing);
    });
}

#[cfg(target_arch = "wasm32")]
fn on_pause(instance_id: u64, ctrl: PlayerController) {
    let should_pause = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(state) = guard.as_mut() else {
            return false;
        };
        if state.instance_id != instance_id || state.session.is_none() {
            return false;
        }
        if state
            .dom
            .as_ref()
            .is_some_and(|d| d.video.ended() || d.video.error().is_some())
        {
            return false;
        }
        if !matches!(
            ctrl.status.try_get_untracked(),
            Some(PlayerStatus::Playing | PlayerStatus::Buffering)
        ) {
            return false;
        }
        if ctrl.switching.try_get_untracked() == Some(true)
            || ctrl.autoplay_blocked.try_get_untracked() == Some(true)
        {
            return false;
        }
        state.want_play = false;
        state.subtitles.stop_timer();
        state.stall_nudge_timer = None;
        state.stall_fatal_timer = None;
        state.playing_since_ms = None;
        let snap = state.current_snapshot(Some(true));
        if let Some(rep) = state.reporter.as_mut() {
            if rep.start_sent() {
                rep.send_now(mchub_models::PlaybackEventKind::Pause, snap, false);
            }
            rep.set_paused_cadence(ctrl);
        }
        if let Some(ms) = state.media_session.as_ref() {
            ms.set_playback_state("paused");
        }
        true
    });
    if !should_pause {
        return;
    }
    media_session::release_wake_lock();
    sync_behind_live(instance_id, ctrl);
    set_if_changed(ctrl.status, PlayerStatus::Paused);
}

#[cfg(target_arch = "wasm32")]
fn on_waiting(instance_id: u64, ctrl: PlayerController) {
    let enter_buffering = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(state) = guard.as_mut() else {
            return false;
        };
        if state.instance_id != instance_id || state.session.is_none() {
            return false;
        }
        if state.dom.as_ref().is_some_and(|d| d.video.paused()) {
            return false;
        }
        state.subtitles.stop_timer();
        let op_gen = state.op_gen;
        if state.hls.is_some() && state.stall_nudge_timer.is_none() {
            state.stall_nudge_timer = Some(Timeout::new(HLS_STALL_NUDGE_MS, move || {
                ENGINE.with(|inner| {
                    if let Some(st) = inner.borrow().as_ref() {
                        if st.instance_id == instance_id && st.op_gen == op_gen {
                            if let Some(hls) = st.hls.as_ref() {
                                bridge::hls_recover_media_error(&hls.handle);
                            }
                        }
                    }
                });
            }));
            state.stall_fatal_timer = Some(Timeout::new(HLS_STALL_FATAL_MS, move || {
                set_fatal_error(
                    instance_id,
                    op_gen,
                    ctrl,
                    PlayerError {
                        title: "Playback stalled while buffering".into(),
                        detail: "The stream stopped receiving new data. Check your connection and try again.".into(),
                        recoverable: true,
                        code: PlayerErrorCode::Network,
                    },
                );
            }));
        }
        true
    });
    if enter_buffering {
        set_if_changed(ctrl.status, PlayerStatus::Buffering);
    }
}

#[cfg(target_arch = "wasm32")]
fn on_seeked(instance_id: u64, ctrl: PlayerController) {
    set_if_changed(ctrl.seeking, false);
    let now_ms = js_sys::Date::now();
    let visible = is_document_visible();
    let stats_open = ctrl.stats_open.try_get_untracked() == Some(true);
    let info = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id || state.session.is_none() {
            return None;
        }
        state.start_position_applied = true;
        let snap = state.current_snapshot(None);
        let suppressed = std::mem::take(&mut state.suppress_next_seek_event);
        if !suppressed {
            if let Some(rep) = state.reporter.as_ref().filter(|r| r.start_sent()) {
                rep.send_now(mchub_models::PlaybackEventKind::Seek, snap, false);
            }
        }
        let video = state.dom.as_ref()?.video.clone();
        let is_playing = !video.paused() && !video.ended();
        state.subtitles.sync_text_cues_and_schedule(
            instance_id,
            ctrl,
            snap.position_secs,
            snap.playback_rate,
            is_playing && visible,
        );
        let duration = ctrl.duration_secs.try_get_untracked().flatten();
        let is_live = ctrl.is_live.try_get_untracked().unwrap_or(false);
        if let Some(ms) = state.media_session.as_mut() {
            ms.update_position(
                duration,
                snap.playback_rate,
                snap.position_secs,
                is_live,
                true,
                now_ms,
            );
        }
        if stats_open {
            state.last_stats_update_ms = now_ms;
        }
        let offset = state
            .session
            .as_ref()
            .map_or(0, |s| s.transcoding_offset_ticks);
        let is_progressive = state.hls.is_none()
            && matches!(
                state.session.as_ref().map(|s| &s.stream),
                Some(PlaybackStream::Progressive { .. })
            );
        Some((
            snap.position_secs,
            video,
            offset,
            is_progressive,
            state.latest_bandwidth_bps,
            state.latest_level.clone(),
            state.latest_video_resolution,
        ))
    });
    if let Some((pos, video, offset, is_progressive, bw, level, res)) = info {
        if is_progressive && video.preload() != "auto" {
            video.set_preload("auto");
        }
        set_if_changed(ctrl.position_secs, pos);
        update_buffered_and_stats(ctrl, &video, pos, offset, stats_open, bw, level, res);
        sync_behind_live(instance_id, ctrl);
        refresh_overlays_now(instance_id, ctrl);
    }
}

#[cfg(target_arch = "wasm32")]
enum OverlayUpdate {
    None,
    AutoSkip(f64),
    Apply {
        active_segment: Option<Option<PlayerMediaSegment>>,
        up_next: Option<Option<UpNextState>>,
    },
}

#[cfg(target_arch = "wasm32")]
fn compute_overlay_update(
    ctrl: PlayerController,
    state: &mut EngineState,
    pos: f64,
    dur: Option<f64>,
    is_live: bool,
) -> OverlayUpdate {
    if is_live {
        return OverlayUpdate::None;
    }
    ctrl.item
        .try_with_untracked(|item| {
            let item = item.as_ref()?;
            ctrl.prefs.try_with_untracked(|local_prefs| {
                // An end-of-episode sleep timer pauses at the credits, so Up Next never counts down.
                let sleep_end_of_ep =
                    ctrl.sleep_timer_mode.try_get_untracked() == Some(SleepTimerMode::EndOfEpisode);
                let decision = evaluate_overlays_light(
                    pos,
                    dur,
                    false,
                    &item.segments,
                    item.next.is_some(),
                    item.prefs.enable_next_episode_auto_play,
                    local_prefs,
                    &state.auto_skipped,
                    state.up_next_dismissed || sleep_end_of_ep,
                );
                if let Some((seg_idx, target)) = decision.auto_skip {
                    state.auto_skipped.push(item.segments[seg_idx].start_ticks);
                    return OverlayUpdate::AutoSkip(target);
                }

                let desired_seg = decision.ask_segment_idx.map(|i| &item.segments[i]);
                let seg_changed = ctrl
                    .active_segment
                    .try_with_untracked(|cur| cur.as_ref() != desired_seg)
                    == Some(true);
                let active_segment = seg_changed.then(|| desired_seg.cloned());

                let up_next_changed = match (decision.up_next, item.next.as_ref()) {
                    (Some((reason, countdown)), Some(entry)) => {
                        ctrl.up_next.try_with_untracked(|cur| match cur.as_ref() {
                            Some(u) => {
                                u.reason != reason
                                    || u.countdown_secs != countdown
                                    || u.entry.id != entry.id
                            }
                            None => true,
                        }) == Some(true)
                    }
                    _ => ctrl.up_next.try_with_untracked(Option::is_some) == Some(true),
                };
                let up_next = up_next_changed.then(|| {
                    decision.up_next.and_then(|(reason, countdown_secs)| {
                        item.next.as_ref().map(|entry| UpNextState {
                            entry: entry.clone(),
                            countdown_secs,
                            reason,
                        })
                    })
                });

                if active_segment.is_none() && up_next.is_none() {
                    OverlayUpdate::None
                } else {
                    OverlayUpdate::Apply {
                        active_segment,
                        up_next,
                    }
                }
            })
        })
        .flatten()
        .unwrap_or(OverlayUpdate::None)
}

#[cfg(target_arch = "wasm32")]
fn apply_overlay_update(ctrl: PlayerController, update: OverlayUpdate) {
    match update {
        OverlayUpdate::None => {}
        OverlayUpdate::AutoSkip(target) => {
            if ctrl.active_segment.try_with_untracked(Option::is_some) == Some(true) {
                let _ = ctrl.active_segment.try_set(None);
            }
            seek_to(ctrl, target);
        }
        OverlayUpdate::Apply {
            active_segment,
            up_next,
        } => {
            if let Some(seg) = active_segment {
                let _ = ctrl.active_segment.try_set(seg);
            }
            if let Some(next) = up_next {
                let _ = ctrl.up_next.try_set(next);
            }
        }
    }
}

#[cfg(target_arch = "wasm32")]
struct TimeUpdateStatsTask {
    video: HtmlVideoElement,
    offset: i64,
    bw: Option<f64>,
    level: Option<String>,
    res: Option<(u32, u32)>,
}

#[cfg(target_arch = "wasm32")]
fn on_time_update(instance_id: u64, ctrl: PlayerController) {
    let prev_pos = ctrl.position_secs.try_get_untracked().unwrap_or(0.0);
    let duration = ctrl.duration_secs.try_get_untracked().flatten();
    let stats_open = ctrl.stats_open.try_get_untracked() == Some(true);
    let visible = is_document_visible();

    // Consolidate steady-state `timeupdate` work into a single `ENGINE.with` borrow.
    let tick = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id || state.session.is_none() {
            return None;
        }
        let dom = state.dom.as_ref()?;
        let video = &dom.video;
        let offset = state
            .session
            .as_ref()
            .map_or(0, |s| s.transcoding_offset_ticks);
        let is_live = state.session.as_ref().is_some_and(|s| s.is_live);
        let raw_time = video.current_time();
        let pos = session::media_timeline_secs(raw_time, offset);
        let paused = video.paused();
        let ended = video.ended();
        let rate = video.playback_rate();

        // "Repeat this video" restarts through `loop`, whose seek to the start reports its first
        // `timeupdate` before `seeked`: treat each pass as a fresh play-through so skippable
        // segments auto-skip again.
        if video.loop_()
            && pos < 1.0
            && duration.is_some_and(|d| d.is_finite() && d > 2.0 && prev_pos >= d - 2.0)
        {
            state.auto_skipped.clear();
        }
        if !state.start_position_applied && pos > 0.25 {
            state.start_position_applied = true;
        }

        let need_now = !is_live || stats_open || state.hls_media_recovery_attempts > 0;
        let now_ms = if need_now { js_sys::Date::now() } else { 0.0 };

        if state.hls_media_recovery_attempts > 0 {
            if let Some(started_ms) = state.playing_since_ms {
                if now_ms - started_ms >= HEALTHY_RESET_SECS * 1000.0 {
                    state.hls_media_recovery_attempts = 0;
                    state.playing_since_ms = None;
                }
            } else if !paused && !ended {
                state.playing_since_ms = Some(now_ms);
            }
        } else if state.playing_since_ms.is_some() {
            state.playing_since_ms = None;
        }

        if let Some(ms) = state.media_session.as_mut() {
            ms.update_position(duration, rate, pos, is_live, false, now_ms);
        }

        // O(1) invariant window check (catches drift/stalls with 0 allocs on steady-state hits).
        state.subtitles.on_time_update_tick(
            instance_id,
            ctrl,
            pos,
            rate,
            !paused && !ended && visible,
        );

        let behind_live = if is_live {
            let (hls_sync, seekable_end) = live_edge_secs(state.hls.as_ref(), video);
            let edge = hls_sync.or(seekable_end);
            Some(compute_behind_live(true, paused, raw_time, edge))
        } else {
            None
        };

        let stats_task =
            if stats_open && now_ms - state.last_stats_update_ms >= STATS_UPDATE_THROTTLE_MS {
                state.last_stats_update_ms = now_ms;
                Some(TimeUpdateStatsTask {
                    video: video.clone(),
                    offset,
                    bw: state.latest_bandwidth_bps,
                    level: state.latest_level.clone(),
                    res: state.latest_video_resolution,
                })
            } else {
                None
            };

        let overlay_update = compute_overlay_update(ctrl, state, pos, duration, is_live);

        Some((pos, behind_live, stats_task, overlay_update))
    });
    let Some((pos, behind_live, stats_task, overlay_update)) = tick else {
        return;
    };
    set_if_changed(ctrl.position_secs, pos);
    if let Some(behind) = behind_live {
        set_if_changed(ctrl.behind_live, behind);
    }
    if let Some(task) = stats_task {
        update_buffered_and_stats(
            ctrl,
            &task.video,
            pos,
            task.offset,
            true,
            task.bw,
            task.level,
            task.res,
        );
    }
    apply_overlay_update(ctrl, overlay_update);
}

#[cfg(target_arch = "wasm32")]
fn sync_buffered(instance_id: u64, ctrl: PlayerController) {
    let stats_open = ctrl.stats_open.try_get_untracked() == Some(true);
    let now_ms = if stats_open { js_sys::Date::now() } else { 0.0 };
    let info = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id || state.session.is_none() {
            return None;
        }
        let dom = state.dom.as_ref()?;
        let video = dom.video.clone();
        let offset = state
            .session
            .as_ref()
            .map_or(0, |s| s.transcoding_offset_ticks);
        let is_live = state.session.as_ref().is_some_and(|s| s.is_live);
        let raw_time = video.current_time();
        let pos = session::media_timeline_secs(raw_time, offset);
        let behind_live = if is_live {
            let (hls_sync, seekable_end) = live_edge_secs(state.hls.as_ref(), &video);
            Some(compute_behind_live(
                true,
                video.paused(),
                raw_time,
                hls_sync.or(seekable_end),
            ))
        } else {
            None
        };
        let should_update_stats =
            stats_open && now_ms - state.last_stats_update_ms >= STATS_UPDATE_THROTTLE_MS;
        if should_update_stats {
            state.last_stats_update_ms = now_ms;
        }
        Some((
            video,
            pos,
            offset,
            behind_live,
            should_update_stats,
            state.latest_bandwidth_bps,
            state.latest_level.clone(),
            state.latest_video_resolution,
        ))
    });
    if let Some((video, pos, offset, behind_live, should_update_stats, bw, level, res)) = info {
        update_buffered_and_stats(
            ctrl,
            &video,
            pos,
            offset,
            should_update_stats,
            bw,
            level,
            res,
        );
        if let Some(behind) = behind_live {
            set_if_changed(ctrl.behind_live, behind);
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn read_quantized_buffered(
    video: &HtmlVideoElement,
    pos_secs: f64,
    offset_ticks: i64,
) -> (Vec<(f64, f64)>, f64) {
    let offset_secs = ticks_to_secs(offset_ticks);
    let ranges_obj = video.buffered();
    let len = ranges_obj.length();
    let mut ranges: Vec<(f64, f64)> = Vec::with_capacity(len as usize);
    let mut buffer_ahead = 0.0f64;
    for i in 0..len {
        if let (Ok(start), Ok(end)) = (ranges_obj.start(i), ranges_obj.end(i)) {
            if start.is_finite() && end.is_finite() {
                let raw_s = (start + offset_secs).max(0.0);
                let raw_e = (end + offset_secs).max(raw_s);
                if raw_s <= pos_secs + 0.5 && raw_e > pos_secs {
                    buffer_ahead = buffer_ahead.max(raw_e - pos_secs);
                }
                let q_s = quantize_quarter_sec(raw_s).max(0.0);
                let q_e = quantize_quarter_sec(raw_e).max(q_s);
                if let Some(last) = ranges.last_mut() {
                    if q_s <= last.1 {
                        last.1 = last.1.max(q_e);
                        continue;
                    }
                }
                ranges.push((q_s, q_e));
            }
        }
    }
    (ranges, buffer_ahead)
}

#[cfg(target_arch = "wasm32")]
#[allow(clippy::too_many_arguments)]
fn update_buffered_and_stats(
    ctrl: PlayerController,
    video: &HtmlVideoElement,
    pos_secs: f64,
    offset_ticks: i64,
    update_stats: bool,
    latest_bw: Option<f64>,
    latest_level: Option<String>,
    latest_res: Option<(u32, u32)>,
) {
    let (ranges, buffer_ahead) = read_quantized_buffered(video, pos_secs, offset_ticks);
    if ctrl.buffered.try_with_untracked(|cur| cur != &ranges) == Some(true) {
        let _ = ctrl.buffered.try_set(ranges);
    }
    if !update_stats {
        return;
    }
    let q = bridge::read_playback_quality(video);
    let dropped = q.get(0).as_f64().unwrap_or(0.0).max(0.0) as u32;
    let total = q.get(1).as_f64().unwrap_or(0.0).max(0.0) as u32;
    let vw = video.video_width();
    let vh = video.video_height();
    let video_res = (vw > 0 && vh > 0).then_some((vw, vh)).or(latest_res);
    let _ = ctrl.stats.try_update(|s| {
        s.buffer_ahead_secs = buffer_ahead;
        s.dropped_frames = dropped;
        s.total_frames = total;
        if let Some(r) = video_res {
            s.video_resolution = Some(r);
        }
        if let Some(bw) = latest_bw {
            s.bandwidth_estimate_bps = Some(bw);
        }
        if let Some(level) = latest_level {
            s.current_level = Some(level);
        }
    });
}

#[cfg(target_arch = "wasm32")]
fn sync_duration(instance_id: u64, ctrl: PlayerController) {
    let info = ENGINE.with(|slot| {
        let guard = slot.borrow();
        let state = guard.as_ref()?;
        if state.instance_id != instance_id {
            return None;
        }
        let session = state.session.as_ref()?;
        let video = state.dom.as_ref()?.video.clone();
        Some((
            video.duration(),
            session.is_live,
            session.can_seek,
            session.runtime_ticks,
            session.transcoding_offset_ticks,
        ))
    });
    let Some((raw_dur, is_live, can_seek, runtime_ticks, offset_ticks)) = info else {
        return;
    };
    if is_live {
        set_if_changed(ctrl.duration_secs, None);
        set_if_changed(ctrl.seekable, None);
        return;
    }
    let dur = if raw_dur.is_finite() && raw_dur > 0.0 {
        Some(raw_dur + ticks_to_secs(offset_ticks))
    } else {
        runtime_ticks.map(ticks_to_secs).filter(|d| *d > 0.0)
    };
    let next_seekable = dur.filter(|_| can_seek).map(|d| (0.0, d));
    set_if_changed(ctrl.duration_secs, dur);
    set_if_changed(ctrl.seekable, next_seekable);
}

#[cfg(target_arch = "wasm32")]
fn on_video_resize(instance_id: u64, ctrl: PlayerController) {
    let aspect = ctrl.aspect.try_get_untracked().unwrap_or_default();
    let size = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id {
            return None;
        }
        let dom = state.dom.as_ref()?;
        state.subtitles.resize(dom, aspect, dom.video.paused());
        let w = dom.video.video_width();
        let h = dom.video.video_height();
        let res = (w > 0 && h > 0).then_some((w, h));
        if res.is_some() {
            state.latest_video_resolution = res;
        }
        res
    });
    if let Some((w, h)) = size {
        if ctrl.video_size.try_get_untracked() != Some(Some((w, h))) {
            let _ = ctrl.video_size.try_set(Some((w, h)));
        }
        if ctrl.stats_open.try_get_untracked() == Some(true)
            && ctrl
                .stats
                .try_with_untracked(|s| s.video_resolution != Some((w, h)))
                == Some(true)
        {
            let _ = ctrl.stats.try_update(|s| s.video_resolution = Some((w, h)));
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn on_video_volume_change(instance_id: u64, ctrl: PlayerController) {
    let vals = ENGINE.with(|slot| {
        let guard = slot.borrow();
        let state = guard.as_ref()?;
        if state.instance_id != instance_id {
            return None;
        }
        let v = &state.dom.as_ref()?.video;
        Some((v.volume().clamp(0.0, 1.0), v.muted(), v.paused()))
    });
    let Some((vol, muted, paused)) = vals else {
        return;
    };
    let vol_changed = ctrl
        .volume
        .try_get_untracked()
        .is_none_or(|cur| (cur - vol).abs() > 0.005);
    let mute_changed = ctrl.muted.try_get_untracked() != Some(muted);
    if vol_changed {
        let _ = ctrl.volume.try_set(vol);
    }
    if mute_changed {
        let _ = ctrl.muted.try_set(muted);
    }
    if vol_changed || mute_changed {
        let mut p = ctrl.prefs.try_get_untracked().unwrap_or_default();
        p.volume = vol;
        p.muted = muted;
        prefs::schedule_save_prefs(p.clone());
        if mute_changed {
            cancel_volume_prefs_sync(instance_id);
            let _ = ctrl.prefs.try_set(p);
        } else {
            schedule_volume_prefs_sync(instance_id, ctrl);
        }
        ENGINE.with(|slot| {
            if let Some(state) = slot.borrow_mut().as_mut() {
                if state.instance_id == instance_id {
                    if let Some(rep) = state.reporter.as_mut() {
                        rep.schedule_volume_change(ctrl, paused);
                    }
                }
            }
        });
    }
}

#[cfg(target_arch = "wasm32")]
fn on_video_rate_change(instance_id: u64, ctrl: PlayerController) {
    let visible = is_document_visible();
    let rate = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id {
            return None;
        }
        let dom = state.dom.as_ref()?;
        let rate = dom.video.playback_rate();
        if rate.is_finite() && rate > 0.0 {
            let offset = state
                .session
                .as_ref()
                .map_or(0, |s| s.transcoding_offset_ticks);
            let pos = session::media_timeline_secs(dom.video.current_time(), offset);
            let is_playing = !dom.video.paused() && !dom.video.ended();
            state.subtitles.sync_text_cues_and_schedule(
                instance_id,
                ctrl,
                pos,
                rate,
                is_playing && visible,
            );
            Some(rate)
        } else {
            None
        }
    });
    let Some(rate) = rate else {
        return;
    };
    if ctrl
        .playback_rate
        .try_get_untracked()
        .is_none_or(|cur| (cur - rate).abs() > 0.005)
    {
        let _ = ctrl.playback_rate.try_set(rate);
    }
}

#[cfg(target_arch = "wasm32")]
fn on_webkit_fullscreen(instance_id: u64, ctrl: PlayerController, entering: bool) {
    set_if_changed(ctrl.fullscreen, entering);
    ENGINE.with(|slot| {
        if let Some(state) = slot.borrow().as_ref() {
            if state.instance_id == instance_id {
                if let Some(dom) = state.dom.as_ref() {
                    bridge::update_ios_text_track_visibility(&dom.video, entering);
                }
            }
        }
    });
}

#[cfg(target_arch = "wasm32")]
fn refresh_overlays_now(instance_id: u64, ctrl: PlayerController) {
    let pos = ctrl.position_secs.try_get_untracked().unwrap_or(0.0);
    let dur = ctrl.duration_secs.try_get_untracked().flatten();
    let is_live = ctrl.is_live.try_get_untracked().unwrap_or(false);
    if is_live {
        return;
    }
    let update = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(state) = guard.as_mut() else {
            return OverlayUpdate::None;
        };
        if state.instance_id != instance_id {
            return OverlayUpdate::None;
        }
        compute_overlay_update(ctrl, state, pos, dur, false)
    });
    apply_overlay_update(ctrl, update);
}

#[cfg(target_arch = "wasm32")]
fn on_video_ended(instance_id: u64, ctrl: PlayerController) {
    let dismissed = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id || state.session.is_none() {
            return None;
        }
        state.want_play = false;
        state.subtitles.stop_timer();
        state.clear_watchdogs();
        state.playing_since_ms = None;
        let snap = state.current_snapshot(Some(true));
        if let Some(rep) = state.reporter.as_mut() {
            rep.send_stop(snap, false);
        }
        if let Some(ms) = state.media_session.as_ref() {
            ms.set_playback_state("paused");
        }
        Some(state.up_next_dismissed)
    });
    let Some(dismissed) = dismissed else {
        return;
    };
    media_session::release_wake_lock();
    let _ = ctrl.behind_live.try_set(false);
    let _ = ctrl.active_cues.try_set(Vec::new());
    let _ = ctrl.secondary_cues.try_set(Vec::new());
    let _ = ctrl.active_segment.try_set(None);

    let (next, autoplay_server, is_live) = ctrl
        .item
        .try_with_untracked(|item| {
            item.as_ref().map_or((None, false, false), |i| {
                (
                    i.next.clone(),
                    i.prefs.enable_next_episode_auto_play,
                    i.live.is_some(),
                )
            })
        })
        .unwrap_or((None, false, false));
    if is_live {
        let _ = ctrl.status.try_set(PlayerStatus::Ended);
        return;
    }
    if ctrl.sleep_timer_mode.try_get_untracked() == Some(SleepTimerMode::EndOfEpisode) {
        set_sleep_timer(ctrl, SleepTimerMode::Off);
        let _ = ctrl.up_next.try_set(None);
        let _ = ctrl.status.try_set(PlayerStatus::Ended);
        ctrl.emit_notice("Sleep timer ended — playback paused", false);
        return;
    }
    let autoplay = ctrl
        .prefs
        .try_with_untracked(|p| p.autoplay_next)
        .flatten()
        .unwrap_or(autoplay_server);
    // Cancelling Up Next only stops the countdown; the end card still offers the next item.
    match next {
        Some(_) if autoplay && !dismissed => play_next(ctrl),
        Some(entry) => {
            let _ = ctrl.status.try_set(PlayerStatus::Ended);
            let _ = ctrl.up_next.try_set(Some(UpNextState {
                entry,
                countdown_secs: None,
                reason: UpNextReason::Ended,
            }));
        }
        _ => {
            let _ = ctrl.status.try_set(PlayerStatus::Ended);
        }
    }
}

#[cfg(target_arch = "wasm32")]
#[derive(serde::Deserialize, Default)]
struct MediaProbeResult {
    #[serde(default)]
    status: u16,
    #[serde(default)]
    code: String,
}

#[cfg(target_arch = "wasm32")]
fn on_video_error(instance_id: u64, ctrl: PlayerController) {
    let info = ENGINE.with(|slot| {
        let guard = slot.borrow();
        let state = guard.as_ref()?;
        if state.instance_id != instance_id || state.hls.is_some() {
            // hls.js owns error recovery while attached.
            return None;
        }
        let session = state.session.as_ref()?;
        let code = state
            .dom
            .as_ref()?
            .video
            .error()
            .map(|e| e.code())
            .unwrap_or(0);
        let url = match &session.stream {
            PlaybackStream::Progressive { url, .. } | PlaybackStream::Hls { url } => url.clone(),
        };
        Some((state.op_gen, session.handle.clone(), url, code))
    });
    let Some((op_gen, handle, url, media_err_code)) = info else {
        return;
    };
    if media_err_code == 1 {
        // MEDIA_ERR_ABORTED: expected during load/seek/detach; skip media probing.
        return;
    }

    spawn_local(async move {
        if !url.is_empty() {
            if let Ok(raw) = JsFuture::from(bridge::probe_media_error_json(&url)).await {
                if let Some(json) = raw.as_string() {
                    if let Ok(probe) = serde_json::from_str::<MediaProbeResult>(&json) {
                        if !is_generation_current(instance_id, op_gen) {
                            return;
                        }
                        if probe.status == 404 && probe.code == "handle_expired" {
                            on_handle_expired(instance_id, op_gen, &handle);
                            return;
                        }
                        if matches!(probe.status, 401 | 403 | 404 | 429 | 502 | 503 | 504) {
                            let mapped = map_api_error(&ApiErr {
                                status: probe.status,
                                code: probe.code,
                                message: String::new(),
                            });
                            set_fatal_error(instance_id, op_gen, ctrl, mapped);
                            return;
                        }
                    }
                }
            }
        }
        if !is_generation_current(instance_id, op_gen) {
            return;
        }
        match media_err_code {
            // MEDIA_ERR_ABORTED
            1 => {}
            // MEDIA_ERR_NETWORK
            2 => set_fatal_error(
                instance_id,
                op_gen,
                ctrl,
                PlayerError {
                    title: "Network connection interrupted".into(),
                    detail: "The video download stopped unexpectedly. Try again to resume.".into(),
                    recoverable: true,
                    code: PlayerErrorCode::Network,
                },
            ),
            // MEDIA_ERR_DECODE
            3 => trigger_fallback_or_error(
                instance_id,
                op_gen,
                ctrl,
                FallbackFailure::DirectDecodeOrUnsupported,
                PlayerError {
                    title: "Couldn't decode this video".into(),
                    detail: "Your browser ran into a decoding error playing this stream.".into(),
                    recoverable: false,
                    code: PlayerErrorCode::MediaDecode,
                },
            ),
            // MEDIA_ERR_SRC_NOT_SUPPORTED
            4 => trigger_fallback_or_error(
                instance_id,
                op_gen,
                ctrl,
                FallbackFailure::DirectDecodeOrUnsupported,
                PlayerError {
                    title: "This video can't play in this browser".into(),
                    detail: "The media format isn't supported here.".into(),
                    recoverable: false,
                    code: PlayerErrorCode::MediaSourceNotSupported,
                },
            ),
            _ => set_fatal_error(
                instance_id,
                op_gen,
                ctrl,
                PlayerError {
                    title: "Playback stopped unexpectedly".into(),
                    detail: "Try again to restart the stream from your current position.".into(),
                    recoverable: true,
                    code: PlayerErrorCode::Unknown,
                },
            ),
        }
    });
}

#[cfg(target_arch = "wasm32")]
#[allow(clippy::too_many_arguments)]
fn on_hls_error(
    instance_id: u64,
    op_gen: u64,
    ctrl: PlayerController,
    fatal: bool,
    err_type: &str,
    details: &str,
    status_code: u16,
    api_code: &str,
) {
    if !is_generation_current(instance_id, op_gen) {
        return;
    }
    if status_code == 404 && api_code == "handle_expired" {
        let handle = ENGINE.with(|slot| {
            slot.borrow()
                .as_ref()
                .and_then(|s| s.reporter.as_ref())
                .map(|r| r.handle().to_string())
        });
        if let Some(h) = handle {
            on_handle_expired(instance_id, op_gen, &h);
            return;
        }
    }
    if err_type == "networkError" && matches!(status_code, 401 | 403) {
        set_fatal_error(
            instance_id,
            op_gen,
            ctrl,
            map_api_error(&ApiErr {
                status: status_code,
                code: api_code.to_string(),
                message: String::new(),
            }),
        );
        return;
    }
    if !fatal {
        return;
    }

    if details == "bufferAddCodecError" || details == "manifestIncompatibleCodecsError" {
        trigger_fallback_or_error(
            instance_id,
            op_gen,
            ctrl,
            FallbackFailure::HlsCodecError,
            PlayerError {
                title: "This video can't play in this browser".into(),
                detail: "McHub couldn't find a compatible video or audio codec for this stream."
                    .into(),
                recoverable: false,
                code: PlayerErrorCode::MediaDecode,
            },
        );
        return;
    }

    match err_type {
        "networkError" => {
            if should_short_circuit_hls_network_status(status_code) {
                set_fatal_error(
                    instance_id,
                    op_gen,
                    ctrl,
                    map_api_error(&ApiErr {
                        status: status_code,
                        code: api_code.to_string(),
                        message: String::new(),
                    }),
                );
                return;
            }
            let is_manifest = is_hls_manifest_error(details);
            let scheduled = ENGINE.with(|slot| {
                let mut guard = slot.borrow_mut();
                let Some(state) = guard.as_mut() else {
                    return false;
                };
                if state.instance_id != instance_id || state.op_gen != op_gen {
                    return false;
                }
                state.hls_load_watchdog_timer = None;
                let Some(delay_ms) = hls_retry_delay_ms(state.hls_network_retries, details) else {
                    return false;
                };
                state.hls_network_retries += 1;
                state.hls_network_retry_timer = Some(Timeout::new(delay_ms, move || {
                    let target = ENGINE.with(|inner| {
                        let mut inner_guard = inner.borrow_mut();
                        let st = inner_guard.as_mut()?;
                        if st.instance_id != instance_id || st.op_gen != op_gen {
                            return None;
                        }
                        let hls = st.hls.as_ref()?;
                        let target = (hls.handle.clone(), hls.url.clone());
                        if is_manifest {
                            st.hls_load_settled = false;
                            st.hls_load_watchdog_timer =
                                Some(make_hls_load_watchdog(instance_id, op_gen, ctrl));
                        }
                        Some(target)
                    });
                    if let Some((handle, url)) = target {
                        if is_manifest {
                            bridge::hls_load_source(&handle, &url);
                        } else {
                            bridge::hls_start_load(&handle);
                        }
                    }
                }));
                true
            });
            if !scheduled {
                escalate_hls_load_failure(
                    instance_id,
                    op_gen,
                    ctrl,
                    "Check your connection and try again to resume playback.",
                );
            }
        }
        "mediaError" => {
            let attempt = ENGINE.with(|slot| {
                let mut guard = slot.borrow_mut();
                let state = guard.as_mut()?;
                if state.instance_id != instance_id || state.op_gen != op_gen {
                    return None;
                }
                let n = state.hls_media_recovery_attempts;
                state.hls_media_recovery_attempts += 1;
                let hls = state.hls.as_ref()?.handle.clone();
                Some((n, hls))
            });
            match attempt {
                Some((0, hls)) => bridge::hls_recover_media_error(&hls),
                Some((1, hls)) => {
                    bridge::hls_swap_audio_codec(&hls);
                    bridge::hls_recover_media_error(&hls);
                }
                _ => trigger_fallback_or_error(
                    instance_id,
                    op_gen,
                    ctrl,
                    FallbackFailure::MediaDecodeAfterRecovery,
                    PlayerError {
                        title: "Couldn't decode this video".into(),
                        detail: "Playback ran into repeated decode errors even after transcoding."
                            .into(),
                        recoverable: false,
                        code: PlayerErrorCode::MediaDecode,
                    },
                ),
            }
        }
        _ => set_fatal_error(
            instance_id,
            op_gen,
            ctrl,
            PlayerError {
                title: "Playback stopped unexpectedly".into(),
                detail: "Something went wrong inside the HLS player. Try again.".into(),
                recoverable: true,
                code: PlayerErrorCode::Stream,
            },
        ),
    }
}

#[cfg(target_arch = "wasm32")]
fn escalate_hls_load_failure(instance_id: u64, op_gen: u64, ctrl: PlayerController, detail: &str) {
    let can_renegotiate = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id || state.op_gen != op_gen {
            return None;
        }
        state.clear_watchdogs();
        if !state.hls_load_renegotiated && state.session.is_some() {
            state.hls_load_renegotiated = true;
            Some(true)
        } else {
            Some(false)
        }
    });
    let Some(can_renegotiate) = can_renegotiate else {
        return;
    };
    if can_renegotiate {
        if let Some(spec) = build_current_switch_spec(ctrl, PlaybackStartReason::Reconnect, true) {
            begin_negotiation(ctrl, spec);
            return;
        }
    }
    set_fatal_error(
        instance_id,
        op_gen,
        ctrl,
        PlayerError {
            title: "Couldn't load the stream".into(),
            detail: detail.into(),
            recoverable: true,
            code: PlayerErrorCode::Network,
        },
    );
}

#[cfg(target_arch = "wasm32")]
fn trigger_fallback_or_error(
    instance_id: u64,
    op_gen: u64,
    ctrl: PlayerController,
    failure: FallbackFailure,
    terminal_error: PlayerError,
) {
    let advanced = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id || state.op_gen != op_gen {
            return None;
        }
        let method = state.session.as_ref()?.play_method;
        let next = next_fallback_step(method, state.fallback, failure)?;
        state.fallback = next;
        Some(())
    });
    if advanced.is_some() {
        if let Some(spec) =
            build_current_switch_spec(ctrl, PlaybackStartReason::ErrorFallback, true)
        {
            begin_negotiation(ctrl, spec);
            return;
        }
    }
    set_fatal_error(instance_id, op_gen, ctrl, terminal_error);
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn on_handle_expired(instance_id: u64, op_gen: u64, expired_handle: &str) {
    let ctrl_opt = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id || state.op_gen != op_gen {
            return None;
        }
        if state.reconnect_attempted_for.is_some() {
            return Some((state.ctrl, false));
        }
        state.reconnect_attempted_for = Some(expired_handle.to_string());
        Some((state.ctrl, true))
    });
    let Some((ctrl, can_reconnect)) = ctrl_opt else {
        return;
    };
    if !can_reconnect {
        set_fatal_error(
            instance_id,
            op_gen,
            ctrl,
            map_api_error(&ApiErr {
                status: 404,
                code: "handle_expired".into(),
                message: String::new(),
            }),
        );
        return;
    }
    if let Some(spec) = build_current_switch_spec(ctrl, PlaybackStartReason::Reconnect, false) {
        begin_negotiation(ctrl, spec);
    } else {
        set_fatal_error(
            instance_id,
            op_gen,
            ctrl,
            map_api_error(&ApiErr {
                status: 404,
                code: "handle_expired".into(),
                message: String::new(),
            }),
        );
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn on_text_cues_loaded(
    instance_id: u64,
    op_gen: u64,
    sub_gen: u64,
    is_primary: bool,
    handle: String,
    index: i32,
    cues: Vec<super::controller::SubtitleCue>,
) {
    let visible = is_document_visible();
    ENGINE.with(|slot| {
        if let Some(state) = slot.borrow_mut().as_mut() {
            if state.instance_id == instance_id && state.op_gen == op_gen {
                let offset = state
                    .session
                    .as_ref()
                    .map_or(0, |s| s.transcoding_offset_ticks);
                let (pos, rate, is_playing) = state.dom.as_ref().map_or_else(
                    || {
                        (
                            state.ctrl.position_secs.try_get_untracked().unwrap_or(0.0),
                            state.ctrl.playback_rate.try_get_untracked().unwrap_or(1.0),
                            false,
                        )
                    },
                    |d| {
                        (
                            session::media_timeline_secs(d.video.current_time(), offset),
                            d.video.playback_rate(),
                            !d.video.paused() && !d.video.ended(),
                        )
                    },
                );
                let ctrl = state.ctrl;
                state.subtitles.finish_text_load(
                    instance_id,
                    sub_gen,
                    is_primary,
                    handle,
                    index,
                    cues,
                    ctrl,
                    pos,
                    rate,
                    is_playing && visible,
                );
            }
        }
    });
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn on_subtitle_boundary_timer(instance_id: u64, ctrl: PlayerController) {
    let visible = is_document_visible();
    ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(state) = guard.as_mut() else {
            return;
        };
        if state.instance_id != instance_id
            || state.session.is_none()
            || !state.subtitles.has_text_tracks()
        {
            state.subtitles.stop_timer();
            return;
        }
        let Some(dom) = state.dom.as_ref() else {
            state.subtitles.stop_timer();
            return;
        };
        if dom.video.paused() || dom.video.ended() || !visible {
            state.subtitles.stop_timer();
            return;
        }
        let offset = state
            .session
            .as_ref()
            .map_or(0, |s| s.transcoding_offset_ticks);
        let pos = session::media_timeline_secs(dom.video.current_time(), offset);
        let rate = dom.video.playback_rate();
        state
            .subtitles
            .sync_text_cues_and_schedule(instance_id, ctrl, pos, rate, true);
    });
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn on_jassub_ready(
    instance_id: u64,
    op_gen: u64,
    sub_gen: u64,
    handle: JsValue,
    owner_canvas: HtmlCanvasElement,
    new_canvas: Option<HtmlCanvasElement>,
) {
    let effective_canvas = new_canvas.unwrap_or(owner_canvas);
    let mut stale_handle = Some(handle);
    ENGINE.with(|slot| {
        if let Some(state) = slot.borrow_mut().as_mut() {
            if state.instance_id == instance_id {
                let h = stale_handle.take().expect("jassub handle present");
                if state.op_gen == op_gen {
                    let aspect = state.ctrl.aspect.try_get_untracked().unwrap_or_default();
                    state.subtitles.finish_jassub_ready(
                        sub_gen,
                        h,
                        effective_canvas,
                        state.dom.as_mut(),
                        aspect,
                    );
                } else {
                    let fresh = bridge::destroy_jassub(&h);
                    if let Some(dom) = state.dom.as_mut() {
                        super::subtitles::replace_canvas_if_same(
                            &mut dom.ass_canvas,
                            &effective_canvas,
                            fresh,
                        );
                    } else if let Some(c) = fresh {
                        c.remove();
                    }
                }
            }
        }
    });
    if let Some(h) = stale_handle {
        if let Some(c) = bridge::destroy_jassub(&h) {
            c.remove();
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn on_jassub_failed(
    instance_id: u64,
    op_gen: u64,
    sub_gen: u64,
    owner_canvas: HtmlCanvasElement,
    replacement: Option<HtmlCanvasElement>,
    fallback_track: PlayerSubtitleTrack,
) {
    ENGINE.with(|slot| {
        if let Some(state) = slot.borrow_mut().as_mut() {
            if state.instance_id != instance_id {
                if let Some(c) = replacement {
                    c.remove();
                }
                return;
            }
            if let Some(dom) = state.dom.as_mut() {
                super::subtitles::replace_canvas_if_same(
                    &mut dom.ass_canvas,
                    &owner_canvas,
                    replacement,
                );
            } else if let Some(c) = replacement {
                c.remove();
            }
            if state.op_gen == op_gen && state.subtitles.is_primary_gen(sub_gen) {
                let ctrl = state.ctrl;
                let is_ios = state.caps.as_ref().is_some_and(|c| c.is_ios);
                if is_ios {
                    if let Some(dom) = state.dom.as_ref() {
                        super::subtitles::ensure_ios_text_track(&dom.video, &fallback_track);
                    }
                }
                let offset = state
                    .session
                    .as_ref()
                    .map_or(0, |s| s.transcoding_offset_ticks);
                let (pos, rate, is_playing) = state.dom.as_ref().map_or_else(
                    || {
                        (
                            ctrl.position_secs.try_get_untracked().unwrap_or(0.0),
                            ctrl.playback_rate.try_get_untracked().unwrap_or(1.0),
                            false,
                        )
                    },
                    |d| {
                        (
                            session::media_timeline_secs(d.video.current_time(), offset),
                            d.video.playback_rate(),
                            !d.video.paused() && !d.video.ended(),
                        )
                    },
                );
                state.subtitles.activate_text_primary(
                    instance_id,
                    op_gen,
                    ctrl,
                    &fallback_track,
                    pos,
                    rate,
                    is_playing && is_document_visible(),
                );
            }
        } else if let Some(c) = replacement {
            c.remove();
        }
    });
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn on_bitmap_ready(
    instance_id: u64,
    op_gen: u64,
    sub_gen: u64,
    handle: JsValue,
    owner_canvas: HtmlCanvasElement,
    on_loaded: Closure<dyn FnMut()>,
    on_error: Closure<dyn FnMut(String)>,
) {
    let mut stale_handle = Some(handle);
    let mut keep_loaded = Some(on_loaded);
    let mut keep_error = Some(on_error);
    ENGINE.with(|slot| {
        if let Some(state) = slot.borrow_mut().as_mut() {
            if state.instance_id == instance_id {
                let h = stale_handle.take().expect("bitmap handle present");
                if state.op_gen == op_gen {
                    let loaded = keep_loaded.take().expect("on_loaded closure present");
                    let error = keep_error.take().expect("on_error closure present");
                    state.subtitles.finish_bitmap_ready(
                        sub_gen,
                        h,
                        owner_canvas,
                        loaded,
                        error,
                        state.dom.as_mut(),
                    );
                } else {
                    let fresh = bridge::destroy_bitmap_subtitle(&h);
                    if let Some(dom) = state.dom.as_mut() {
                        super::subtitles::replace_canvas_if_same(
                            &mut dom.bitmap_canvas,
                            &owner_canvas,
                            fresh,
                        );
                    } else if let Some(c) = fresh {
                        c.remove();
                    }
                }
            }
        }
    });
    if let Some(h) = stale_handle {
        if let Some(c) = bridge::destroy_bitmap_subtitle(&h) {
            c.remove();
        }
    }
    drop(keep_loaded);
    drop(keep_error);
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn on_bitmap_failed(instance_id: u64, op_gen: u64, sub_gen: u64, track_index: i32) {
    let ctrl_opt = ENGINE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.instance_id != instance_id
            || state.op_gen != op_gen
            || !state.subtitles.is_primary_gen(sub_gen)
        {
            return None;
        }
        let ctrl = state.ctrl;
        state.subtitles.clear_primary(ctrl, state.dom.as_mut());
        if !state.bitmap_fallback_indices.insert(track_index) {
            return None;
        }
        Some(ctrl)
    });
    let Some(ctrl) = ctrl_opt else {
        return;
    };
    if let Some(mut spec) = build_current_switch_spec(ctrl, PlaybackStartReason::TrackChange, true)
    {
        spec.subtitle_stream_index = Some(track_index);
        spec.burn_in_subtitles = true;
        begin_negotiation(ctrl, spec);
    }
}

// ---------------------------------------------------------------------------------------------
// Native (non-wasm32) no-op command shims so host `cargo test` / `clippy --all-targets` build
// cleanly without linking browser imports.
// ---------------------------------------------------------------------------------------------

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn attach(
    _ctrl: super::controller::PlayerController,
    _dom: super::controller::PlayerDom,
) {
}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn open(
    ctrl: super::controller::PlayerController,
    item_id: &str,
    _opts: super::controller::OpenOptions,
) {
    use leptos::prelude::Set;
    ctrl.requested_item_id.set(Some(item_id.to_string()));
}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn start(_ctrl: super::controller::PlayerController, _at: super::controller::StartAt) {}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn play_item(
    _ctrl: super::controller::PlayerController,
    _item_id: &str,
    _at: Option<super::controller::StartAt>,
) {
}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn play(_ctrl: super::controller::PlayerController) {}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn pause(_ctrl: super::controller::PlayerController) {}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn seek_to(_ctrl: super::controller::PlayerController, _secs: f64) {}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn go_live(_ctrl: super::controller::PlayerController) {}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn frame_step(_ctrl: super::controller::PlayerController, _forward: bool) {}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn set_volume(_ctrl: super::controller::PlayerController, _volume: f64) {}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn set_muted(_ctrl: super::controller::PlayerController, _muted: bool) {}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn set_playback_rate(_ctrl: super::controller::PlayerController, _rate: f64) {}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn select_audio(_ctrl: super::controller::PlayerController, _index: i32) {}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn select_subtitle(_ctrl: super::controller::PlayerController, _index: Option<i32>) {}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn select_secondary_subtitle(
    _ctrl: super::controller::PlayerController,
    _index: Option<i32>,
) {
}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn set_subtitle_offset(_ctrl: super::controller::PlayerController, _secs: f64) {}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn set_quality(_ctrl: super::controller::PlayerController, _quality: QualityPreference) {
}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn select_version(_ctrl: super::controller::PlayerController, _media_source_id: &str) {}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn set_aspect(_ctrl: super::controller::PlayerController, _aspect: AspectMode) {}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn toggle_fullscreen(_ctrl: super::controller::PlayerController) {}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn toggle_pip(_ctrl: super::controller::PlayerController) {}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn show_airplay_picker(_ctrl: super::controller::PlayerController) {}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn skip_segment(_ctrl: super::controller::PlayerController) {}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn play_next(_ctrl: super::controller::PlayerController) {}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn play_previous(_ctrl: super::controller::PlayerController) {}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn cancel_up_next(_ctrl: super::controller::PlayerController) {}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn update_prefs(_ctrl: super::controller::PlayerController, _next: PlayerLocalPrefs) {}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn apply_synced_prefs(
    _ctrl: super::controller::PlayerController,
    _synced: SyncedPlayerPrefs,
) {
}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn set_stats_open(ctrl: super::controller::PlayerController, open: bool) {
    use leptos::prelude::Set;
    let _ = ctrl.stats_open.try_set(open);
}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn retry(_ctrl: super::controller::PlayerController) {}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn toggle_favorite(_ctrl: super::controller::PlayerController) {}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn toggle_played(_ctrl: super::controller::PlayerController) {}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn set_sleep_timer(ctrl: super::controller::PlayerController, mode: SleepTimerMode) {
    use leptos::prelude::Set;
    let _ = ctrl.sleep_timer_mode.try_set(mode);
    let rem = match mode {
        SleepTimerMode::Minutes(m) if m > 0 => Some(m.saturating_mul(60)),
        _ => None,
    };
    let _ = ctrl.sleep_timer_remaining_secs.try_set(rem);
}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn refresh_subtitles(_ctrl: super::controller::PlayerController) {}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn stop_local_for_remote(_ctrl: super::controller::PlayerController) {}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn close(_ctrl: super::controller::PlayerController) {}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::{PlayerSubtitleTrack, TICKS_PER_SECOND};

    #[test]
    fn fallback_ladder_steps_through_direct_play_stream_and_copy() {
        let f0 = FallbackFlags::default();
        let f1 = next_fallback_step(
            PlayMethodKind::DirectPlay,
            f0,
            FallbackFailure::DirectDecodeOrUnsupported,
        )
        .unwrap();
        assert!(!f1.enable_direct_play);
        assert!(f1.enable_direct_stream);

        let f2 = next_fallback_step(
            PlayMethodKind::DirectStream,
            f1,
            FallbackFailure::DirectLoadTimeout,
        )
        .unwrap();
        assert!(!f2.enable_direct_play);
        assert!(!f2.enable_direct_stream);
        assert!(f2.allow_video_stream_copy);

        let f3 = next_fallback_step(
            PlayMethodKind::Transcode,
            f2,
            FallbackFailure::HlsCodecError,
        )
        .unwrap();
        assert!(!f3.allow_video_stream_copy);
        assert!(!f3.allow_audio_stream_copy);

        assert_eq!(
            next_fallback_step(
                PlayMethodKind::Transcode,
                f3,
                FallbackFailure::MediaDecodeAfterRecovery
            ),
            None
        );
        assert_eq!(
            next_fallback_step(
                PlayMethodKind::DirectPlay,
                f0,
                FallbackFailure::NetworkFatal
            ),
            None
        );
    }

    #[test]
    fn hls_backoff_schedule_matches_contract() {
        assert_eq!(hls_network_backoff_ms(0), Some(1_000));
        assert_eq!(hls_network_backoff_ms(1), Some(2_000));
        assert_eq!(hls_network_backoff_ms(2), Some(4_000));
        assert_eq!(hls_network_backoff_ms(3), None);
        assert_eq!(hls_retry_delay_ms(0, "manifestLoadTimeOut"), Some(1_000));
        assert_eq!(hls_retry_delay_ms(1, "manifestLoadTimeOut"), None);
        assert_eq!(hls_retry_delay_ms(1, "manifestLoadError"), Some(2_000));
        assert_eq!(hls_retry_delay_ms(2, "levelLoadTimeOut"), Some(4_000));
        assert_eq!(hls_retry_delay_ms(3, "fragLoadError"), None);
    }

    #[test]
    fn preview_mode_requires_demo_mode_and_prefix() {
        assert!(should_use_preview(true, "preview-ep-2"));
        assert!(!should_use_preview(false, "preview-ep-2"));
        assert!(!should_use_preview(true, "demo-movie-1"));
        assert!(!should_use_preview(
            true,
            "b778646b861175bb94a71cdc9bb5561f"
        ));
    }

    #[test]
    fn request_mapping_omits_default_true_flags_and_sets_false_flags() {
        let caps = ClientMediaCapabilities {
            mse: true,
            max_audio_channels: 6,
            ..ClientMediaCapabilities::default()
        };
        let req = build_playback_start_request(NegotiateParams {
            capabilities: caps.clone(),
            start_position_ticks: Some(120 * TICKS_PER_SECOND),
            media_source_id: Some("ms-1".into()),
            audio_stream_index: Some(2),
            subtitle_stream_index: Some(-1),
            max_streaming_bitrate: Some(8_000_000),
            fallback: FallbackFlags {
                enable_direct_play: false,
                enable_direct_stream: true,
                allow_video_stream_copy: false,
                allow_audio_stream_copy: true,
            },
            burn_in_subtitles: true,
            replaces_handle: Some("deadbeef".into()),
            reason: PlaybackStartReason::ErrorFallback,
        });
        assert_eq!(req.capabilities, caps);
        assert_eq!(req.enable_direct_play, Some(false));
        assert_eq!(req.enable_direct_stream, None);
        assert_eq!(req.allow_video_stream_copy, Some(false));
        assert_eq!(req.allow_audio_stream_copy, None);
        assert!(req.burn_in_subtitles);
        assert_eq!(req.replaces_handle.as_deref(), Some("deadbeef"));
        assert_eq!(req.reason, PlaybackStartReason::ErrorFallback);
    }

    #[test]
    fn audio_and_subtitle_remembered_track_scoring() {
        let prev_audio = RememberedAudio {
            series_id: "s1".into(),
            language: Some("jpn".into()),
            codec: Some("aac".into()),
            title: Some("Original".into()),
        };
        let audio_tracks = vec![
            PlayerAudioTrack {
                index: 1,
                language: Some("eng".into()),
                codec: Some("aac".into()),
                ..PlayerAudioTrack::default()
            },
            PlayerAudioTrack {
                index: 2,
                language: Some("JPN".into()),
                codec: Some("AAC".into()),
                ..PlayerAudioTrack::default()
            },
            PlayerAudioTrack {
                index: 3,
                language: Some("jpn".into()),
                codec: Some("aac".into()),
                title: Some("original".into()),
                ..PlayerAudioTrack::default()
            },
        ];
        assert_eq!(score_audio_track(&prev_audio, &audio_tracks[0]), 0);
        assert_eq!(score_audio_track(&prev_audio, &audio_tracks[1]), 3);
        assert_eq!(score_audio_track(&prev_audio, &audio_tracks[2]), 5);
        assert_eq!(pick_remembered_audio(&prev_audio, &audio_tracks), Some(3));

        let prev_sub = RememberedSubtitle {
            series_id: "s1".into(),
            off: false,
            language: Some("eng".into()),
            codec: Some("ass".into()),
            title: Some("Signs & Songs".into()),
            is_forced: true,
            is_hearing_impaired: false,
        };
        let sub_tracks = vec![
            PlayerSubtitleTrack {
                index: 4,
                language: Some("spa".into()),
                codec: Some("subrip".into()),
                is_forced: true,
                ..PlayerSubtitleTrack::default()
            },
            PlayerSubtitleTrack {
                index: 5,
                language: Some("eng".into()),
                codec: Some("ass".into()),
                ..PlayerSubtitleTrack::default()
            },
            PlayerSubtitleTrack {
                index: 6,
                language: Some("eng".into()),
                codec: Some("ass".into()),
                title: Some("Signs & Songs".into()),
                is_forced: true,
                ..PlayerSubtitleTrack::default()
            },
        ];
        // Unrelated track matching only forced flag scores 1 and won't override default on its own.
        assert_eq!(score_subtitle_track(&prev_sub, &sub_tracks[0]), 1);
        assert_eq!(pick_remembered_subtitle(&prev_sub, &sub_tracks[..1]), None);
        assert_eq!(score_subtitle_track(&prev_sub, &sub_tracks[1]), 3);
        assert_eq!(score_subtitle_track(&prev_sub, &sub_tracks[2]), 6);
        assert_eq!(
            pick_remembered_subtitle(&prev_sub, &sub_tracks),
            Some(Some(6))
        );

        let off_sub = RememberedSubtitle {
            off: true,
            ..prev_sub
        };
        assert_eq!(pick_remembered_subtitle(&off_sub, &sub_tracks), Some(None));
    }

    #[test]
    fn maps_contract_error_codes_to_plain_language_errors() {
        let mk = |status: u16, code: &str| {
            map_api_error(&ApiErr {
                status,
                code: code.into(),
                message: "raw upstream stack".into(),
            })
        };
        assert_eq!(mk(404, "not_playable").code, PlayerErrorCode::NotFound);
        assert!(!mk(404, "not_playable").recoverable);
        assert_eq!(mk(403, "not_allowed").code, PlayerErrorCode::NotAllowed);
        assert_eq!(
            mk(422, "no_compatible_stream").code,
            PlayerErrorCode::NoCompatibleStream
        );
        let rl = mk(429, "rate_limited");
        assert_eq!(rl.code, PlayerErrorCode::Stream);
        assert!(rl.recoverable);
        let exp = mk(404, "handle_expired");
        assert_eq!(exp.code, PlayerErrorCode::Stream);
        assert!(exp.recoverable);
        let gw = mk(502, "bad_gateway");
        assert_eq!(gw.code, PlayerErrorCode::Network);
        assert!(gw.recoverable);
        assert!(!gw.detail.contains("raw upstream stack"));
    }

    #[test]
    fn evaluates_segment_ask_skip_ignore_and_up_next() {
        let intro = PlayerMediaSegment {
            kind: MediaSegmentKind::Intro,
            start_ticks: 5 * TICKS_PER_SECOND,
            end_ticks: 15 * TICKS_PER_SECOND,
        };
        let outro = PlayerMediaSegment {
            kind: MediaSegmentKind::Outro,
            start_ticks: 100 * TICKS_PER_SECOND,
            end_ticks: 120 * TICKS_PER_SECOND,
        };
        let next = PlayerQueueEntry {
            id: "ep2".into(),
            title: "Episode 2".into(),
            ..PlayerQueueEntry::default()
        };
        let mut prefs = PlayerLocalPrefs::default();
        let out = evaluate_overlays(
            7.0,
            Some(120.0),
            false,
            &[intro.clone(), outro.clone()],
            Some(&next),
            true,
            &prefs,
            &[],
            false,
        );
        assert_eq!(out.active_segment, Some(intro.clone()));
        assert_eq!(out.auto_skip_to_secs, None);

        prefs.segment_actions.intro = SegmentAction::Skip;
        let skip = evaluate_overlays(
            7.0,
            Some(120.0),
            false,
            &[intro.clone(), outro.clone()],
            Some(&next),
            true,
            &prefs,
            &[],
            false,
        );
        assert_eq!(skip.auto_skip_to_secs, Some(15.0));

        // Second visit after auto-skipping must not skip again.
        let repeat = evaluate_overlays(
            7.0,
            Some(120.0),
            false,
            &[intro.clone(), outro.clone()],
            Some(&next),
            true,
            &prefs,
            &[intro.start_ticks],
            false,
        );
        assert_eq!(repeat.auto_skip_to_secs, None);

        // Outro raises Up Next with countdown when autoplay enabled.
        let ending = evaluate_overlays(
            105.2,
            Some(120.0),
            false,
            &[intro, outro],
            Some(&next),
            true,
            &prefs,
            &[],
            false,
        );
        let up = ending.up_next.unwrap();
        assert_eq!(up.reason, UpNextReason::Outro);
        assert_eq!(up.countdown_secs, Some(15));
    }

    #[test]
    fn snapshot_position_prefers_pending_seek_and_unapplied_session_start() {
        // Pending seek overrides video.currentTime == 0.
        assert_eq!(
            effective_snapshot_position(
                Some(2700.0),
                false,
                false,
                2700 * TICKS_PER_SECOND,
                Some(0.0),
                0,
                0.0
            ),
            2700.0
        );
        // Before start position is applied, session.start_position_ticks is preserved.
        assert_eq!(
            effective_snapshot_position(
                None,
                false,
                false,
                2700 * TICKS_PER_SECOND,
                Some(0.0),
                0,
                0.0
            ),
            2700.0
        );
        // Once start position is applied, video.currentTime + offset is used.
        assert_eq!(
            effective_snapshot_position(
                None,
                true,
                false,
                2700 * TICKS_PER_SECOND,
                Some(42.5),
                10 * TICKS_PER_SECOND,
                0.0
            ),
            52.5
        );
        // Live sessions never synthesize start_position_ticks.
        assert_eq!(
            effective_snapshot_position(
                None,
                false,
                true,
                2700 * TICKS_PER_SECOND,
                Some(12.0),
                0,
                0.0
            ),
            12.0
        );
    }

    #[test]
    fn native_audio_matching_requires_unambiguous_multi_track_alignment() {
        let tracks = vec![
            PlayerAudioTrack {
                index: 1,
                display_title: "English - AAC - Stereo".into(),
                language: Some("eng".into()),
                title: Some("Main".into()),
                ..PlayerAudioTrack::default()
            },
            PlayerAudioTrack {
                index: 2,
                display_title: "Japanese - AAC - Stereo".into(),
                language: Some("jpn".into()),
                title: Some("Original".into()),
                ..PlayerAudioTrack::default()
            },
        ];
        // Exact match with BCP-47 2-letter codes and matching labels.
        let matching = vec![
            NativeAudioTrackInfo {
                language: "en-US".into(),
                label: "Main".into(),
            },
            NativeAudioTrackInfo {
                language: "ja".into(),
                label: "Original".into(),
            },
        ];
        assert_eq!(match_native_audio_track(&matching, &tracks, 2), Some(1));

        // Omitted unsupported track (different length) rejects in-place switching.
        assert_eq!(match_native_audio_track(&matching[..1], &tracks, 1), None);

        // Single-track lists never switch in place.
        assert_eq!(
            match_native_audio_track(&matching[..1], &tracks[..1], 1),
            None
        );

        // Swapped languages reject in-place switching.
        let swapped_lang = vec![matching[1].clone(), matching[0].clone()];
        assert_eq!(match_native_audio_track(&swapped_lang, &tracks, 1), None);

        // Swapped labels within the same language reject in-place switching.
        let same_lang_tracks = vec![
            PlayerAudioTrack {
                index: 1,
                display_title: "English - Main".into(),
                language: Some("eng".into()),
                title: Some("Main".into()),
                ..PlayerAudioTrack::default()
            },
            PlayerAudioTrack {
                index: 2,
                display_title: "English - Commentary".into(),
                language: Some("eng".into()),
                title: Some("Commentary".into()),
                ..PlayerAudioTrack::default()
            },
        ];
        let swapped_labels = vec![
            NativeAudioTrackInfo {
                language: "en".into(),
                label: "Commentary".into(),
            },
            NativeAudioTrackInfo {
                language: "en".into(),
                label: "Main".into(),
            },
        ];
        assert_eq!(
            match_native_audio_track(&swapped_labels, &same_lang_tracks, 2),
            None
        );
    }

    #[test]
    fn finite_i32_and_hls_status_and_live_edge_helpers() {
        assert_eq!(parse_finite_i32(3.0), Some(3));
        assert_eq!(parse_finite_i32(-1.0), Some(-1));
        assert_eq!(parse_finite_i32(f64::NAN), None);
        assert_eq!(parse_finite_i32(f64::INFINITY), None);
        assert_eq!(parse_finite_i32(1.5), None);

        assert!(should_short_circuit_hls_network_status(401));
        assert!(should_short_circuit_hls_network_status(403));
        assert!(should_short_circuit_hls_network_status(404));
        assert!(should_short_circuit_hls_network_status(429));
        assert!(should_short_circuit_hls_network_status(504));
        assert!(!should_short_circuit_hls_network_status(502));
        assert!(!should_short_circuit_hls_network_status(503));
        assert!(!should_short_circuit_hls_network_status(0));

        assert!(!compute_behind_live(false, true, 0.0, Some(100.0)));
        assert!(compute_behind_live(true, true, 100.0, Some(100.0)));
        assert!(!compute_behind_live(true, false, 95.0, Some(100.0)));
        assert!(compute_behind_live(true, false, 89.0, Some(100.0)));

        assert_eq!(compute_go_live_target(Some(92.0), Some(100.0)), Some(92.0));
        assert_eq!(compute_go_live_target(None, Some(100.0)), Some(97.0));
        assert_eq!(compute_go_live_target(None, Some(1.0)), Some(0.0));
        assert_eq!(compute_go_live_target(None, None), None);
    }

    #[test]
    fn hls_manifest_error_and_direct_timeout_helpers() {
        assert!(is_hls_manifest_error("manifestLoadError"));
        assert!(is_hls_manifest_error("manifestLoadTimeOut"));
        assert!(is_hls_manifest_error("manifestParsingError"));
        assert!(!is_hls_manifest_error("manifestIncompatibleCodecsError"));
        assert!(!is_hls_manifest_error("fragLoadError"));
        assert!(!is_hls_manifest_error("levelLoadError"));

        // Direct canplay timeout arms only for unready progressive streams when playback is wanted.
        assert!(should_arm_direct_canplay_timeout(true, true, false));
        assert!(!should_arm_direct_canplay_timeout(true, false, false));
        assert!(!should_arm_direct_canplay_timeout(true, true, true));
        assert!(!should_arm_direct_canplay_timeout(false, true, false));

        // Paused switches stay paused across fallbacks/reconnects, while active loads play.
        assert!(switch_preserves_paused(false, true, PlayerStatus::Paused));
        assert!(!switch_preserves_paused(true, true, PlayerStatus::Paused));
        assert!(!switch_preserves_paused(false, true, PlayerStatus::Loading));
        assert!(!switch_preserves_paused(
            false,
            false,
            PlayerStatus::Playing
        ));
        assert!(!switch_preserves_paused(
            false,
            true,
            PlayerStatus::AwaitingStart
        ));
    }

    #[test]
    fn sleep_countdown_and_subtitle_refresh_detection_helpers() {
        assert_eq!(step_sleep_countdown(Some(10)), (Some(9), false));
        assert_eq!(step_sleep_countdown(Some(2)), (Some(1), false));
        assert_eq!(step_sleep_countdown(Some(1)), (None, true));
        assert_eq!(step_sleep_countdown(Some(0)), (None, true));
        assert_eq!(step_sleep_countdown(None), (None, false));

        // Wall-clock deadline helper stays accurate even when a background tab jumps 15 minutes.
        assert_eq!(remaining_secs_until_deadline(None, 1_000.0), (None, false));
        assert_eq!(
            remaining_secs_until_deadline(Some(901_000.0), 1_000.0),
            (Some(900), false)
        );
        assert_eq!(
            remaining_secs_until_deadline(Some(901_000.0), 900_250.0),
            (Some(1), false)
        );
        assert_eq!(
            remaining_secs_until_deadline(Some(901_000.0), 901_000.0),
            (None, true)
        );
        assert_eq!(
            remaining_secs_until_deadline(Some(901_000.0), 1_500_000.0),
            (None, true)
        );

        let prev: HashSet<i32> = [2, 3].into_iter().collect();
        let existing = vec![
            PlayerSubtitleTrack {
                index: 2,
                ..Default::default()
            },
            PlayerSubtitleTrack {
                index: 3,
                ..Default::default()
            },
        ];
        assert!(!has_new_subtitle_track(&prev, 2, &existing));

        let mut added = existing.clone();
        added.push(PlayerSubtitleTrack {
            index: 4,
            ..Default::default()
        });
        assert!(has_new_subtitle_track(&prev, 2, &added));

        let replaced_index = vec![
            PlayerSubtitleTrack {
                index: 2,
                ..Default::default()
            },
            PlayerSubtitleTrack {
                index: 5,
                ..Default::default()
            },
        ];
        assert!(has_new_subtitle_track(&prev, 2, &replaced_index));
    }

    #[test]
    fn quantize_quarter_sec_and_downlink_seeding() {
        assert_eq!(quantize_quarter_sec(10.04), 10.0);
        assert_eq!(quantize_quarter_sec(10.13), 10.25);
        assert_eq!(quantize_quarter_sec(10.49), 10.5);
        assert_eq!(quantize_quarter_sec(10.88), 11.0);

        // Constrained links below Chromium's 10 Mbps cap seed scaled bitrate.
        assert_eq!(seed_bitrate_from_downlink_bps(5_000_000.0), Some(4_000_000));
        assert_eq!(
            seed_bitrate_from_downlink_bps(100_000.0),
            Some(super::super::prefs::MIN_AUTO_BITRATE_BPS)
        );
        // 10 Mbps privacy ceiling and missing/invalid values defer to server default (`None`).
        assert_eq!(seed_bitrate_from_downlink_bps(10_000_000.0), None);
        assert_eq!(seed_bitrate_from_downlink_bps(25_000_000.0), None);
        assert_eq!(seed_bitrate_from_downlink_bps(-1.0), None);
        assert_eq!(seed_bitrate_from_downlink_bps(f64::NAN), None);
    }
}
