//! Demo-only preview engine: simulates playback for `preview-*` ids when
//! `PublicConfig.demo_mode` is true (see `docs/NATIVE_PLAYER.md` §7.10).
//!
//! Fixture ids (any other `preview-*` id plays the episode fixture):
//! - `preview-ep-1` … `preview-ep-8`: episodes of a fictional show (ep 2 has a resume point).
//! - `preview-movie`: a movie with chapters and no queue.
//! - `preview-live`: a live TV channel (not seekable) with a channel guide in `episodes`.
//! - `preview-error`: fails with a recoverable "no compatible stream" error.

#![cfg(target_arch = "wasm32")]

use std::cell::{Cell, RefCell};

use gloo_timers::callback::{Interval, Timeout};
use leptos::prelude::*;
use leptos::reactive::effect::batch;
use mchub_models::{
    secs_to_ticks, ticks_to_secs, MediaKind, MediaSegmentKind, PlayMethodKind, PlaybackServerStats,
    PlaybackSession, PlaybackStream, PlayerAudioTrack, PlayerChapter, PlayerItem,
    PlayerItemResponse, PlayerLiveInfo, PlayerMediaSegment, PlayerQueueEntry, PlayerServerPrefs,
    PlayerSubtitleTrack, PlayerTranscodingInfo, PlayerVersion, PlayerVideoStream, SubtitleDelivery,
    SubtitlePlaybackMode, SubtitleRenderer,
};

use super::controller::{
    OpenOptions, PlaybackStats, PlayerController, PlayerDom, PlayerError, PlayerErrorCode,
    PlayerLocalPrefs, PlayerStatus, QualityPreference, StartAt, SubtitleCue, UpNextReason,
    UpNextState,
};

const TICK_MS: u32 = 250;
const SWITCH_MS: u32 = 700;
const PREVIEW_LIVE_ID: &str = "preview-live";
const PREVIEW_ERROR_ID: &str = "preview-error";
const PREVIEW_MOVIE_ID: &str = "preview-movie";
const UP_NEXT_LEAD_SECS: f64 = 25.0;

const EPISODE_TITLES: [&str; 8] = [
    "Pilot",
    "Fog Signals",
    "The Keeper's Log",
    "Low Tide",
    "Distress Call",
    "Breakwater",
    "Lantern Room",
    "First Light",
];

const CUE_LINES: [&str; 6] = [
    "Did you hear that? The horn's been going since midnight.",
    "Nobody's sailed past the point in three days.",
    "Then who keeps lighting the lamp?",
    "Check the log again.\nEvery entry is in my handwriting.",
    "We'll go up together. Bring the lantern.",
    "[distant foghorn]",
];

const SECONDARY_CUE_LINES: [&str; 6] = [
    "¿Oíste eso? La sirena suena desde medianoche.",
    "Nadie ha pasado el cabo en tres días.",
    "¿Entonces quién sigue encendiendo la lámpara?",
    "Revisa el registro otra vez.\nCada entrada está escrita por mí.",
    "Subiremos juntos. Trae la linterna.",
    "[sirena a lo lejos]",
];

thread_local! {
    static TICKER: RefCell<Option<Interval>> = const { RefCell::new(None) };
    static SWITCH_TIMER: RefCell<Option<Timeout>> = const { RefCell::new(None) };
    static SEEK_TIMER: RefCell<Option<Timeout>> = const { RefCell::new(None) };
    static DOM: RefCell<Option<PlayerDom>> = const { RefCell::new(None) };
    static PENDING: RefCell<Option<OpenOptions>> = const { RefCell::new(None) };
    static UP_NEXT_DISMISSED: Cell<bool> = const { Cell::new(false) };
    static AUTO_SKIPPED: RefCell<Vec<i64>> = const { RefCell::new(Vec::new()) };
    static BUFFER_START: Cell<f64> = const { Cell::new(0.0) };
    static LIVE_PAUSED_AT_MS: Cell<Option<f64>> = const { Cell::new(None) };
    static LAST_STATS_MS: Cell<f64> = const { Cell::new(0.0) };
}

// ---------------------------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------------------------

pub(super) fn attach(ctrl: PlayerController, dom: PlayerDom) {
    ctrl.pip_supported.set(true);
    DOM.with(|slot| *slot.borrow_mut() = Some(dom));
}

pub(super) fn open(ctrl: PlayerController, item_id: &str, opts: OpenOptions) {
    stop_ticker();
    SWITCH_TIMER.with(|slot| slot.borrow_mut().take());
    SEEK_TIMER.with(|slot| slot.borrow_mut().take());
    LIVE_PAUSED_AT_MS.with(|cell| cell.set(None));
    reset_timeline(ctrl);
    ctrl.requested_item_id.set(Some(item_id.to_string()));
    ctrl.error.set(None);
    ctrl.status.set(PlayerStatus::LoadingItem);
    ctrl.item.set(None);

    if item_id == PREVIEW_ERROR_ID {
        ctrl.error.set(Some(PlayerError {
            title: "This video can't play in this browser".into(),
            detail: "McHub couldn't find a format your browser supports. Try again, or report the problem so an admin can look at it.".into(),
            recoverable: true,
            code: PlayerErrorCode::NoCompatibleStream,
        }));
        ctrl.status.set(PlayerStatus::Error);
        return;
    }

    let item = fixture_item(item_id);
    let has_resume = item.item.resume_position_ticks > 0;
    let is_live = item.live.is_some();
    ctrl.item.set(Some(item));
    if let Some(source) = opts.media_source_id.clone() {
        ctrl.selected_version.set(Some(source));
    }

    let user_initiated = opts.user_initiated;
    let requested = opts.start;
    PENDING.with(|slot| *slot.borrow_mut() = Some(opts));
    match requested {
        Some(at) if user_initiated => start(ctrl, at),
        None if user_initiated && (!has_resume || is_live) => start(ctrl, StartAt::Beginning),
        _ => ctrl.status.set(PlayerStatus::AwaitingStart),
    }
}

pub(super) fn start(ctrl: PlayerController, at: StartAt) {
    let Some(item) = ctrl.item.get_untracked() else {
        return;
    };
    stop_ticker();
    SWITCH_TIMER.with(|slot| slot.borrow_mut().take());
    SEEK_TIMER.with(|slot| slot.borrow_mut().take());
    LIVE_PAUSED_AT_MS.with(|cell| cell.set(None));
    ctrl.error.set(None);
    ctrl.status.set(PlayerStatus::Negotiating);

    let start_secs = match at {
        StartAt::Beginning => 0.0,
        StartAt::Resume => ticks_to_secs(item.item.resume_position_ticks),
        StartAt::Seconds(secs) => secs.max(0.0),
    };
    let pending = PENDING
        .with(|slot| slot.borrow_mut().take())
        .unwrap_or_default();
    let session = fixture_session(
        &item,
        start_secs,
        ctrl.selected_version.get_untracked(),
        pending.audio_index,
        pending.subtitle_index,
    );

    BUFFER_START.with(|cell| cell.set(start_secs));
    LAST_STATS_MS.with(|cell| cell.set(0.0));
    UP_NEXT_DISMISSED.with(|cell| cell.set(false));
    AUTO_SKIPPED.with(|cell| cell.borrow_mut().clear());

    batch(|| {
        ctrl.is_live.set(session.is_live);
        ctrl.behind_live.set(false);
        ctrl.duration_secs.set(
            session
                .runtime_ticks
                .map(ticks_to_secs)
                .filter(|_| !session.is_live),
        );
        ctrl.seekable.set(
            session
                .runtime_ticks
                .filter(|_| session.can_seek)
                .map(|ticks| (0.0, ticks_to_secs(ticks))),
        );
        ctrl.position_secs.set(start_secs);
        ctrl.selected_audio.set(session.selected_audio_index);
        ctrl.selected_subtitle.set(session.selected_subtitle_index);
        ctrl.selected_version
            .set(Some(session.media_source_id.clone()));
        ctrl.video_size.set(Some((1920, 1080)));
        ctrl.stats.set(PlaybackStats {
            engine: if session.is_live {
                "hls.js".into()
            } else {
                "Direct".into()
            },
            video_resolution: Some((1920, 1080)),
            current_level: session.is_live.then(|| "1920x1080 · 8.0 Mbps".to_string()),
            bandwidth_estimate_bps: Some(42_000_000.0),
            server: Some(PlaybackServerStats {
                play_method: session.play_method,
                transcoding: session.is_live.then(|| PlayerTranscodingInfo {
                    video_codec: Some("h264".into()),
                    audio_codec: Some("aac".into()),
                    container: Some("ts".into()),
                    is_video_direct: true,
                    is_audio_direct: false,
                    bitrate: Some(8_000_000),
                    framerate: Some(59.94),
                    completion_percentage: None,
                    width: Some(1920),
                    height: Some(1080),
                    audio_channels: Some(2),
                    hardware_acceleration: Some("vaapi".into()),
                    transcode_reasons: vec!["AudioCodecNotSupported".into()],
                }),
            }),
            ..PlaybackStats::default()
        });
        ctrl.session.set(Some(session));
        ctrl.status.set(PlayerStatus::Playing);
    });
    start_ticker(ctrl);
}

pub(super) fn play_item(ctrl: PlayerController, item_id: &str, at: Option<StartAt>) {
    if !mchub_models::is_safe_media_id(item_id) {
        return;
    }
    ctrl.requested_item_id.set(Some(item_id.to_string()));
    ctrl.replace_path(&format!("/watch/{item_id}"));
    open(
        ctrl,
        item_id,
        OpenOptions {
            start: at,
            user_initiated: true,
            ..OpenOptions::default()
        },
    );
}

pub(super) fn play(ctrl: PlayerController) {
    match ctrl.status.get_untracked() {
        PlayerStatus::AwaitingStart => {
            let has_resume = ctrl.item.with_untracked(|item| {
                item.as_ref()
                    .is_some_and(|i| i.item.resume_position_ticks > 0)
            });
            start(
                ctrl,
                if has_resume {
                    StartAt::Resume
                } else {
                    StartAt::Beginning
                },
            );
        }
        PlayerStatus::Ended => {
            seek_to(ctrl, 0.0);
            ctrl.status.set(PlayerStatus::Playing);
        }
        PlayerStatus::Paused => {
            if ctrl.is_live.get_untracked() {
                let behind = LIVE_PAUSED_AT_MS
                    .with(Cell::get)
                    .is_some_and(|t| js_sys::Date::now() - t > 10_000.0);
                ctrl.behind_live.set(behind);
                LIVE_PAUSED_AT_MS.with(|cell| cell.set(None));
            }
            ctrl.status.set(PlayerStatus::Playing);
        }
        _ => {}
    }
}

pub(super) fn pause(ctrl: PlayerController) {
    if matches!(
        ctrl.status.get_untracked(),
        PlayerStatus::Playing | PlayerStatus::Buffering
    ) {
        ctrl.status.set(PlayerStatus::Paused);
        if ctrl.is_live.get_untracked() {
            ctrl.behind_live.set(true);
            LIVE_PAUSED_AT_MS.with(|cell| cell.set(Some(js_sys::Date::now())));
        }
    }
}

pub(super) fn go_live(ctrl: PlayerController) {
    if !ctrl.is_live.get_untracked() {
        return;
    }
    LIVE_PAUSED_AT_MS.with(|cell| cell.set(None));
    ctrl.behind_live.set(false);
    if ctrl.status.get_untracked() != PlayerStatus::Playing {
        ctrl.status.set(PlayerStatus::Playing);
    }
}

pub(super) fn seek_to(ctrl: PlayerController, secs: f64) {
    let can_seek = ctrl
        .session
        .with_untracked(|s| s.as_ref().is_some_and(|s| s.can_seek));
    if !can_seek || !secs.is_finite() {
        return;
    }
    let max = ctrl.duration_secs.get_untracked().unwrap_or(f64::MAX);
    let target = secs.clamp(0.0, max);
    ctrl.seeking.set(true);
    ctrl.position_secs.set(target);
    BUFFER_START.with(|cell| cell.set(target));
    if ctrl.status.get_untracked() == PlayerStatus::Ended && target < max {
        ctrl.status.set(PlayerStatus::Paused);
    }
    if target < max - UP_NEXT_LEAD_SECS {
        ctrl.up_next.set(None);
    }
    refresh_overlays(ctrl, target);
    let timer = Timeout::new(300, move || {
        let _ = ctrl.seeking.try_set(false);
        SEEK_TIMER.with(|slot| *slot.borrow_mut() = None);
    });
    SEEK_TIMER.with(|slot| *slot.borrow_mut() = Some(timer));
}

pub(super) fn frame_step(ctrl: PlayerController, forward: bool) {
    if ctrl.status.get_untracked() != PlayerStatus::Paused {
        return;
    }
    let step = if forward { 1.0 / 24.0 } else { -1.0 / 24.0 };
    seek_to(ctrl, ctrl.position_secs.get_untracked() + step);
}

pub(super) fn set_volume(ctrl: PlayerController, volume: f64) {
    let volume = if volume.is_finite() {
        volume.clamp(0.0, 1.0)
    } else {
        1.0
    };
    ctrl.volume.set(volume);
    if volume > 0.0 && ctrl.muted.get_untracked() {
        ctrl.muted.set(false);
    }
    ctrl.prefs.update(|p| {
        p.volume = volume;
        p.muted = ctrl.muted.get_untracked();
    });
}

pub(super) fn set_muted(ctrl: PlayerController, muted: bool) {
    ctrl.muted.set(muted);
    ctrl.prefs.update(|p| p.muted = muted);
}

pub(super) fn set_playback_rate(ctrl: PlayerController, rate: f64) {
    if rate.is_finite() {
        ctrl.playback_rate.set(rate.clamp(0.25, 4.0));
    }
}

pub(super) fn select_audio(ctrl: PlayerController, index: i32) {
    let exists = ctrl.session.with_untracked(|s| {
        s.as_ref()
            .is_some_and(|s| s.audio_tracks.iter().any(|t| t.index == index))
    });
    if exists && ctrl.selected_audio.get_untracked() != Some(index) {
        ctrl.selected_audio.set(Some(index));
        simulate_switch(ctrl);
    }
}

pub(super) fn select_subtitle(ctrl: PlayerController, index: Option<i32>) {
    if ctrl.selected_subtitle.get_untracked() == index {
        return;
    }
    let renderer = index.and_then(|idx| subtitle_renderer(ctrl, idx));
    if index.is_some() && renderer.is_none() {
        return;
    }
    ctrl.selected_subtitle.set(index);
    if index.is_some() && ctrl.secondary_subtitle.get_untracked() == index {
        ctrl.secondary_subtitle.set(None);
    }
    if renderer == Some(SubtitleRenderer::BurnIn) {
        simulate_switch(ctrl);
    }
    refresh_overlays(ctrl, ctrl.position_secs.get_untracked());
}

pub(super) fn select_secondary_subtitle(ctrl: PlayerController, index: Option<i32>) {
    if let Some(idx) = index {
        if subtitle_renderer(ctrl, idx) != Some(SubtitleRenderer::Text)
            || ctrl.selected_subtitle.get_untracked() == Some(idx)
        {
            return;
        }
    }
    ctrl.secondary_subtitle.set(index);
    refresh_overlays(ctrl, ctrl.position_secs.get_untracked());
}

pub(super) fn set_subtitle_offset(ctrl: PlayerController, secs: f64) {
    if secs.is_finite() {
        ctrl.subtitle_offset_secs
            .set(super::controller::clamp_subtitle_offset(secs));
        refresh_overlays(ctrl, ctrl.position_secs.get_untracked());
    }
}

pub(super) fn set_quality(ctrl: PlayerController, quality: QualityPreference) {
    if ctrl.quality.get_untracked() != quality {
        ctrl.quality.set(quality);
        ctrl.prefs.update(|p| p.quality = quality);
        simulate_switch(ctrl);
    }
}

pub(super) fn select_version(ctrl: PlayerController, media_source_id: &str) {
    if ctrl.selected_version.get_untracked().as_deref() != Some(media_source_id) {
        ctrl.selected_version.set(Some(media_source_id.to_string()));
        simulate_switch(ctrl);
    }
}

pub(super) fn set_aspect(ctrl: PlayerController, aspect: super::controller::AspectMode) {
    ctrl.aspect.set(aspect);
    ctrl.prefs.update(|p| p.aspect = aspect);
    DOM.with(|slot| {
        if let Some(dom) = slot.borrow().as_ref() {
            let _ = web_sys::HtmlElement::style(&dom.video)
                .set_property("object-fit", super::engine::aspect_object_fit(aspect));
        }
    });
}

pub(super) fn toggle_fullscreen(ctrl: PlayerController) {
    let Some(document) = web_sys::window().and_then(|w| w.document()) else {
        return;
    };
    if document.fullscreen_element().is_some() {
        document.exit_fullscreen();
        ctrl.fullscreen.set(false);
        return;
    }
    let entered = DOM.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|dom| dom.root.request_fullscreen().is_ok())
    });
    ctrl.fullscreen
        .set(entered || !ctrl.fullscreen.get_untracked());
}

pub(super) fn toggle_pip(ctrl: PlayerController) {
    ctrl.pip.update(|pip| *pip = !*pip);
}

pub(super) fn show_airplay_picker(_ctrl: PlayerController) {}

pub(super) fn skip_segment(ctrl: PlayerController) {
    if let Some(segment) = ctrl.active_segment.get_untracked() {
        ctrl.active_segment.set(None);
        seek_to(ctrl, ticks_to_secs(segment.end_ticks));
    }
}

pub(super) fn play_next(ctrl: PlayerController) {
    let next = ctrl
        .item
        .with_untracked(|item| item.as_ref().and_then(|i| i.next.clone()));
    if let Some(next) = next {
        play_item(ctrl, &next.id, Some(StartAt::Beginning));
    }
}

pub(super) fn play_previous(ctrl: PlayerController) {
    if ctrl.position_secs.get_untracked() > 5.0 && !ctrl.is_live.get_untracked() {
        seek_to(ctrl, 0.0);
        return;
    }
    let previous = ctrl
        .item
        .with_untracked(|item| item.as_ref().and_then(|i| i.previous.clone()));
    if let Some(previous) = previous {
        play_item(ctrl, &previous.id, Some(StartAt::Beginning));
    }
}

pub(super) fn cancel_up_next(ctrl: PlayerController) {
    UP_NEXT_DISMISSED.with(|cell| cell.set(true));
    ctrl.up_next.set(None);
}

pub(super) fn update_prefs(ctrl: PlayerController, next: PlayerLocalPrefs) {
    ctrl.volume.set(next.volume.clamp(0.0, 1.0));
    ctrl.muted.set(next.muted);
    ctrl.quality.set(next.quality);
    ctrl.aspect.set(next.aspect);
    ctrl.prefs.set(next);
}

pub(super) fn retry(ctrl: PlayerController) {
    if ctrl.item.with_untracked(Option::is_some) {
        start(ctrl, StartAt::Seconds(ctrl.position_secs.get_untracked()));
    } else if let Some(id) = ctrl.requested_item_id.get_untracked() {
        let fallback = if id == PREVIEW_ERROR_ID {
            "preview-ep-2".to_string()
        } else {
            id
        };
        open(
            ctrl,
            &fallback,
            OpenOptions {
                user_initiated: true,
                ..OpenOptions::default()
            },
        );
    }
}

pub(super) fn set_stats_open(ctrl: PlayerController, open: bool) {
    if !open {
        return;
    }
    let position = ctrl.position_secs.try_get_untracked().unwrap_or(0.0);
    let duration = ctrl.duration_secs.try_get_untracked().flatten();
    let buffer_end = duration.map_or(position + 30.0, |d| (position + 30.0).min(d));
    LAST_STATS_MS.with(|cell| cell.set(js_sys::Date::now()));
    let _ = ctrl.stats.try_update(|stats| {
        stats.buffer_ahead_secs = (buffer_end - position).max(0.0);
        stats.total_frames = (position * 23.976) as u32;
        stats.dropped_frames = (position / 600.0) as u32;
    });
}

pub(super) fn close(ctrl: PlayerController) {
    stop_ticker();
    SWITCH_TIMER.with(|slot| slot.borrow_mut().take());
    SEEK_TIMER.with(|slot| slot.borrow_mut().take());
    LIVE_PAUSED_AT_MS.with(|cell| cell.set(None));
    LAST_STATS_MS.with(|cell| cell.set(0.0));
    if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
        if doc.fullscreen_element().is_some() {
            doc.exit_fullscreen();
        }
    }
    DOM.with(|slot| slot.borrow_mut().take());
    PENDING.with(|slot| slot.borrow_mut().take());
    batch(|| {
        let _ = ctrl.status.try_set(PlayerStatus::Idle);
        let _ = ctrl.session.try_set(None);
        let _ = ctrl.behind_live.try_set(false);
        let _ = ctrl.up_next.try_set(None);
        let _ = ctrl.requested_item_id.try_set(None);
    });
}

// ---------------------------------------------------------------------------------------------
// Simulation
// ---------------------------------------------------------------------------------------------

fn reset_timeline(ctrl: PlayerController) {
    batch(|| {
        ctrl.session.set(None);
        ctrl.switching.set(false);
        ctrl.position_secs.set(0.0);
        ctrl.duration_secs.set(None);
        ctrl.buffered.set(Vec::new());
        ctrl.seekable.set(None);
        ctrl.is_live.set(false);
        ctrl.behind_live.set(false);
        ctrl.seeking.set(false);
        ctrl.active_cues.set(Vec::new());
        ctrl.secondary_cues.set(Vec::new());
        ctrl.active_segment.set(None);
        ctrl.up_next.set(None);
        ctrl.selected_audio.set(None);
        ctrl.selected_subtitle.set(None);
        ctrl.secondary_subtitle.set(None);
        ctrl.selected_version.set(None);
    });
}

fn stop_ticker() {
    TICKER.with(|slot| slot.borrow_mut().take());
}

fn start_ticker(ctrl: PlayerController) {
    stop_ticker();
    let interval = Interval::new(TICK_MS, move || tick(ctrl));
    TICKER.with(|slot| *slot.borrow_mut() = Some(interval));
}

fn simulate_switch(ctrl: PlayerController) {
    ctrl.switching.set(true);
    let timer = Timeout::new(SWITCH_MS, move || {
        let _ = ctrl.switching.try_set(false);
    });
    SWITCH_TIMER.with(|slot| *slot.borrow_mut() = Some(timer));
}

fn tick(ctrl: PlayerController) {
    if ctrl.status.try_get_untracked() != Some(PlayerStatus::Playing)
        || ctrl.switching.get_untracked()
    {
        return;
    }
    let rate = ctrl.playback_rate.get_untracked();
    let mut position = ctrl.position_secs.get_untracked() + rate * f64::from(TICK_MS) / 1000.0;
    let duration = ctrl.duration_secs.get_untracked();
    if let Some(duration) = duration {
        if position >= duration {
            position = duration;
            ctrl.position_secs.set(position);
            on_ended(ctrl);
            return;
        }
    }
    ctrl.position_secs.set(position);

    let buffer_start =
        super::engine::quantize_quarter_sec(BUFFER_START.with(Cell::get).min(position)).max(0.0);
    let raw_buffer_end = duration.map_or(position + 30.0, |d| (position + 30.0).min(d));
    let buffer_end = super::engine::quantize_quarter_sec(raw_buffer_end).max(buffer_start);
    let next_buf = vec![(buffer_start, buffer_end)];
    if ctrl.buffered.with_untracked(|cur| cur != &next_buf) {
        ctrl.buffered.set(next_buf);
    }
    if ctrl.is_live.get_untracked() && ctrl.seekable.with_untracked(Option::is_some) {
        ctrl.seekable.set(None);
    }
    if ctrl.stats_open.try_get_untracked() == Some(true) {
        let now_ms = js_sys::Date::now();
        let last_ms = LAST_STATS_MS.with(Cell::get);
        if now_ms - last_ms >= 1000.0 {
            LAST_STATS_MS.with(|cell| cell.set(now_ms));
            ctrl.stats.update(|stats| {
                stats.buffer_ahead_secs = (raw_buffer_end - position).max(0.0);
                stats.total_frames = (position * 23.976) as u32;
                stats.dropped_frames = (position / 600.0) as u32;
            });
        }
    }
    refresh_overlays(ctrl, position);
}

fn refresh_overlays(ctrl: PlayerController, position: f64) {
    let offset = ctrl.subtitle_offset_secs.get_untracked();
    let primary = ctrl.selected_subtitle.get_untracked();
    let primary_is_text = primary
        .and_then(|idx| subtitle_renderer(ctrl, idx))
        .is_some_and(|r| r == SubtitleRenderer::Text);
    let next_primary = if primary_is_text {
        cues_at(position - offset, &CUE_LINES)
    } else {
        Vec::new()
    };
    if ctrl.active_cues.with_untracked(|cur| cur != &next_primary) {
        ctrl.active_cues.set(next_primary);
    }
    let next_secondary = if ctrl.secondary_subtitle.get_untracked().is_some() {
        cues_at(position - offset, &SECONDARY_CUE_LINES)
    } else {
        Vec::new()
    };
    if ctrl
        .secondary_cues
        .with_untracked(|cur| cur != &next_secondary)
    {
        ctrl.secondary_cues.set(next_secondary);
    }

    let is_live = ctrl.is_live.get_untracked();
    if is_live {
        return;
    }
    let duration = ctrl.duration_secs.get_untracked();
    let dismissed = UP_NEXT_DISMISSED.with(Cell::get);

    enum PreviewOverlayAction {
        None,
        AutoSkip(f64),
        Apply {
            active_segment: Option<Option<PlayerMediaSegment>>,
            up_next: Option<Option<UpNextState>>,
        },
    }

    let action = ctrl.item.with_untracked(|item_opt| {
        let Some(item) = item_opt.as_ref() else {
            return PreviewOverlayAction::None;
        };
        ctrl.prefs.with_untracked(|prefs| {
            let decision = AUTO_SKIPPED.with(|skipped| {
                super::engine::evaluate_overlays_light(
                    position,
                    duration,
                    false,
                    &item.segments,
                    item.next.is_some(),
                    item.prefs.enable_next_episode_auto_play,
                    prefs,
                    &skipped.borrow(),
                    dismissed,
                )
            });
            if let Some((seg_idx, target)) = decision.auto_skip {
                AUTO_SKIPPED.with(|skipped| {
                    skipped
                        .borrow_mut()
                        .push(item.segments[seg_idx].start_ticks);
                });
                return PreviewOverlayAction::AutoSkip(target);
            }
            let desired_seg = decision.ask_segment_idx.map(|i| &item.segments[i]);
            let seg_changed = ctrl
                .active_segment
                .with_untracked(|cur| cur.as_ref() != desired_seg);
            let active_segment = seg_changed.then(|| desired_seg.cloned());

            let up_next_changed = match (decision.up_next, item.next.as_ref()) {
                (Some((reason, countdown)), Some(entry)) => {
                    ctrl.up_next.with_untracked(|cur| match cur.as_ref() {
                        Some(u) => {
                            u.reason != reason
                                || u.countdown_secs != countdown
                                || u.entry.id != entry.id
                        }
                        None => true,
                    })
                }
                _ => ctrl.up_next.with_untracked(Option::is_some),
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
                PreviewOverlayAction::None
            } else {
                PreviewOverlayAction::Apply {
                    active_segment,
                    up_next,
                }
            }
        })
    });

    match action {
        PreviewOverlayAction::None => {}
        PreviewOverlayAction::AutoSkip(target) => {
            if ctrl.active_segment.with_untracked(Option::is_some) {
                ctrl.active_segment.set(None);
            }
            seek_to(ctrl, target);
        }
        PreviewOverlayAction::Apply {
            active_segment,
            up_next,
        } => {
            if let Some(seg) = active_segment {
                ctrl.active_segment.set(seg);
            }
            if let Some(next) = up_next {
                ctrl.up_next.set(next);
            }
        }
    }
}

fn on_ended(ctrl: PlayerController) {
    stop_ticker();
    ctrl.active_cues.set(Vec::new());
    ctrl.secondary_cues.set(Vec::new());
    ctrl.active_segment.set(None);
    let (next, autoplay_server) = ctrl.item.with_untracked(|item| {
        item.as_ref().map_or((None, false), |i| {
            (i.next.clone(), i.prefs.enable_next_episode_auto_play)
        })
    });
    let autoplay = ctrl
        .prefs
        .with_untracked(|p| p.autoplay_next)
        .unwrap_or(autoplay_server);
    match next {
        Some(_) if autoplay && !UP_NEXT_DISMISSED.with(Cell::get) => play_next(ctrl),
        Some(entry) => {
            ctrl.status.set(PlayerStatus::Ended);
            ctrl.up_next.set(Some(UpNextState {
                entry,
                countdown_secs: None,
                reason: UpNextReason::Ended,
            }));
        }
        _ => ctrl.status.set(PlayerStatus::Ended),
    }
}

fn subtitle_renderer(ctrl: PlayerController, index: i32) -> Option<SubtitleRenderer> {
    ctrl.session.with_untracked(|s| {
        s.as_ref()?
            .subtitle_tracks
            .iter()
            .find(|t| t.index == index)
            .map(|t| t.renderer)
    })
}

fn cues_at(t: f64, lines: &[&str]) -> Vec<SubtitleCue> {
    if t < 0.0 {
        return Vec::new();
    }
    let slot = (t / 6.0).floor();
    let within = t - slot * 6.0;
    if within > 3.5 {
        return Vec::new();
    }
    let idx = (slot as usize) % lines.len();
    vec![SubtitleCue {
        id: format!("cue-{slot}"),
        text: lines[idx].to_string(),
        start_secs: slot * 6.0,
        end_secs: slot * 6.0 + 3.5,
    }]
}

// ---------------------------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------------------------

fn fixture_item(item_id: &str) -> PlayerItemResponse {
    match item_id {
        PREVIEW_MOVIE_ID => movie_fixture(),
        id if id == PREVIEW_LIVE_ID || id.starts_with("preview-live-") => live_fixture(id),
        _ => episode_fixture(item_id),
    }
}

fn episode_entry(number: u32) -> PlayerQueueEntry {
    let played = number == 1;
    let resume = if number == 2 { secs_to_ticks(734.0) } else { 0 };
    PlayerQueueEntry {
        id: format!("preview-ep-{number}"),
        title: EPISODE_TITLES[(number as usize - 1) % EPISODE_TITLES.len()].to_string(),
        subtitle: Some(format!("S1 · E{number}")),
        kind: MediaKind::Episode,
        season_number: Some(1),
        episode_number: Some(number),
        image_url: None,
        runtime_ticks: Some(secs_to_ticks(2550.0)),
        resume_position_ticks: resume,
        played,
        played_percentage: (resume > 0).then_some(28.8),
    }
}

fn episode_fixture(item_id: &str) -> PlayerItemResponse {
    let number = item_id
        .strip_prefix("preview-ep-")
        .and_then(|n| n.parse::<u32>().ok())
        .filter(|n| (1..=8).contains(n))
        .unwrap_or(2);
    let entry = episode_entry(number);
    let runtime = 2550.0;
    let episodes: Vec<PlayerQueueEntry> = (1..=8).map(episode_entry).collect();
    PlayerItemResponse {
        item: PlayerItem {
            id: item_id.to_string(),
            title: entry.title.clone(),
            kind: MediaKind::Episode,
            subtitle: Some(format!("Harbor Lights · S1 · E{number}")),
            series_id: Some("preview-series".into()),
            series_name: Some("Harbor Lights".into()),
            season_id: Some("preview-season-1".into()),
            season_number: Some(1),
            episode_number: Some(number),
            year: Some(2026),
            overview: Some(
                "A storm cuts the island off from the mainland, and the night keeper finds entries in the lighthouse log that nobody remembers writing."
                    .into(),
            ),
            official_rating: Some("TV-14".into()),
            community_rating: Some(8.1),
            runtime_ticks: Some(secs_to_ticks(runtime)),
            resume_position_ticks: entry.resume_position_ticks,
            played: entry.played,
            played_percentage: entry.played_percentage,
            is_favorite: false,
            image_url: None,
            backdrop_url: None,
            channel_number: None,
        },
        resolved_from: None,
        prefs: PlayerServerPrefs {
            audio_language: Some("eng".into()),
            subtitle_language: Some("eng".into()),
            subtitle_mode: SubtitlePlaybackMode::Default,
            play_default_audio_track: true,
            remember_audio_selections: true,
            remember_subtitle_selections: true,
            enable_next_episode_auto_play: true,
            can_manage_subtitles: true,
        },
        chapters: [
            (0.0, "Cold open"),
            (62.0, "Opening titles"),
            (152.0, "The inspection"),
            (1010.0, "Night shift"),
            (1735.0, "Storm warning"),
            (2460.0, "End credits"),
        ]
        .into_iter()
        .map(|(start, name)| PlayerChapter {
            start_ticks: secs_to_ticks(start),
            name: name.to_string(),
            image_url: None,
        })
        .collect(),
        trickplay: None,
        segments: vec![
            PlayerMediaSegment {
                kind: MediaSegmentKind::Intro,
                start_ticks: secs_to_ticks(62.0),
                end_ticks: secs_to_ticks(152.0),
            },
            PlayerMediaSegment {
                kind: MediaSegmentKind::Outro,
                start_ticks: secs_to_ticks(2460.0),
                end_ticks: secs_to_ticks(runtime),
            },
        ],
        versions: vec![
            PlayerVersion {
                media_source_id: "preview-src-1080".into(),
                name: "1080p · HEVC HDR10".into(),
            },
            PlayerVersion {
                media_source_id: "preview-src-2160".into(),
                name: "4K · HEVC Dolby Vision".into(),
            },
        ],
        previous: (number > 1).then(|| episode_entry(number - 1)),
        next: (number < 8).then(|| episode_entry(number + 1)),
        episodes,
        live: None,
    }
}

fn movie_fixture() -> PlayerItemResponse {
    let runtime = 7440.0;
    PlayerItemResponse {
        item: PlayerItem {
            id: PREVIEW_MOVIE_ID.into(),
            title: "The Long Crossing".into(),
            kind: MediaKind::Movie,
            subtitle: Some("2025 · Drama".into()),
            year: Some(2025),
            overview: Some(
                "Two strangers share the last ferry across a frozen strait and a secret neither meant to keep."
                    .into(),
            ),
            official_rating: Some("PG-13".into()),
            community_rating: Some(7.4),
            runtime_ticks: Some(secs_to_ticks(runtime)),
            ..PlayerItem::default()
        },
        chapters: (0..8)
            .map(|i| PlayerChapter {
                start_ticks: secs_to_ticks(f64::from(i) * 930.0),
                name: format!("Chapter {}", i + 1),
                image_url: None,
            })
            .collect(),
        versions: vec![PlayerVersion {
            media_source_id: "preview-src-movie".into(),
            name: "1080p · H.264".into(),
        }],
        ..PlayerItemResponse::default()
    }
}

/// Demo channels: number, name, the programme on now, and the one after it.
const LIVE_CHANNELS: [(&str, &str, &str, &str); 4] = [
    ("101", "McHub News", "Evening Bulletin", "World Tonight"),
    (
        "102",
        "Harbor Sports",
        "Coastal League Highlights",
        "Match Night Live",
    ),
    (
        "103",
        "Classic Cinema",
        "Night of the Comet",
        "The Late Double Bill",
    ),
    ("104", "Kids Zone", "Puzzle Pals", "Story Time"),
];

/// The current clock hour as ISO timestamps, so the demo programme bar shows real progress.
fn current_hour_window() -> (String, String) {
    const HOUR_MS: f64 = 3_600_000.0;
    let start = (js_sys::Date::now() / HOUR_MS).floor() * HOUR_MS;
    let iso = |ms: f64| -> String {
        js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(ms))
            .to_iso_string()
            .into()
    };
    (iso(start), iso(start + HOUR_MS))
}

/// `preview-live` is channel 101; `preview-live-{number}` is that channel (zapping and the
/// Channels panel navigate to those ids).
fn live_fixture(item_id: &str) -> PlayerItemResponse {
    let current = item_id
        .strip_prefix("preview-live-")
        .and_then(|number| LIVE_CHANNELS.iter().position(|c| c.0 == number))
        .unwrap_or(0);
    let channels: Vec<PlayerQueueEntry> = LIVE_CHANNELS
        .iter()
        .map(|(number, name, program, _)| PlayerQueueEntry {
            id: format!("preview-live-{number}"),
            title: format!("{number} · {name}"),
            subtitle: Some((*program).to_string()),
            kind: MediaKind::LiveTv,
            ..PlayerQueueEntry::default()
        })
        .collect();
    let (number, name, program, next_program) = LIVE_CHANNELS[current];
    let (program_start, program_end) = current_hour_window();
    let count = channels.len();
    PlayerItemResponse {
        item: PlayerItem {
            id: item_id.into(),
            title: name.into(),
            kind: MediaKind::LiveTv,
            subtitle: Some(program.into()),
            channel_number: Some(number.into()),
            ..PlayerItem::default()
        },
        live: Some(PlayerLiveInfo {
            channel_id: item_id.into(),
            channel_name: name.into(),
            channel_number: Some(number.into()),
            program_title: Some(program.into()),
            program_start: Some(program_start),
            program_end: Some(program_end.clone()),
            next_program_title: Some(next_program.into()),
            next_program_start: Some(program_end),
        }),
        next: channels.get((current + 1) % count).cloned(),
        previous: channels.get((current + count - 1) % count).cloned(),
        episodes: channels,
        ..PlayerItemResponse::default()
    }
}

fn fixture_session(
    item: &PlayerItemResponse,
    start_secs: f64,
    media_source_id: Option<String>,
    audio_index: Option<i32>,
    subtitle_index: Option<i32>,
) -> PlaybackSession {
    let is_live = item.live.is_some();
    let media_source_id = media_source_id
        .or_else(|| item.versions.first().map(|v| v.media_source_id.clone()))
        .unwrap_or_else(|| item.item.id.clone());
    let audio_tracks = vec![
        PlayerAudioTrack {
            index: 1,
            display_title: "English · Dolby Digital+ 5.1".into(),
            language: Some("eng".into()),
            codec: Some("eac3".into()),
            channels: Some(6),
            channel_layout: Some("5.1".into()),
            bitrate: Some(640_000),
            is_default: true,
            ..PlayerAudioTrack::default()
        },
        PlayerAudioTrack {
            index: 2,
            display_title: "Japanese · AAC Stereo".into(),
            language: Some("jpn".into()),
            codec: Some("aac".into()),
            channels: Some(2),
            channel_layout: Some("stereo".into()),
            bitrate: Some(192_000),
            ..PlayerAudioTrack::default()
        },
        PlayerAudioTrack {
            index: 3,
            display_title: "Director's commentary · English · AAC Stereo".into(),
            title: Some("Director's commentary".into()),
            language: Some("eng".into()),
            codec: Some("aac".into()),
            channels: Some(2),
            channel_layout: Some("stereo".into()),
            bitrate: Some(128_000),
            ..PlayerAudioTrack::default()
        },
    ];
    let subtitle = |index: i32,
                    display_title: &str,
                    language: &str,
                    codec: &str,
                    renderer: SubtitleRenderer| PlayerSubtitleTrack {
        index,
        display_title: display_title.to_string(),
        language: Some(language.to_string()),
        codec: Some(codec.to_string()),
        is_text: matches!(renderer, SubtitleRenderer::Text | SubtitleRenderer::Ass),
        delivery: if renderer == SubtitleRenderer::BurnIn {
            SubtitleDelivery::Encode
        } else {
            SubtitleDelivery::External
        },
        renderer,
        ..PlayerSubtitleTrack::default()
    };
    let mut subtitle_tracks = vec![
        subtitle(4, "English · SRT", "eng", "subrip", SubtitleRenderer::Text),
        subtitle(
            5,
            "English SDH · SRT",
            "eng",
            "subrip",
            SubtitleRenderer::Text,
        ),
        subtitle(
            6,
            "Japanese · Signs & Songs · ASS",
            "jpn",
            "ass",
            SubtitleRenderer::Ass,
        ),
        subtitle(
            7,
            "English Forced · PGS",
            "eng",
            "pgssub",
            SubtitleRenderer::Bitmap,
        ),
        subtitle(8, "Spanish · SRT", "spa", "subrip", SubtitleRenderer::Text),
        subtitle(
            9,
            "Korean · DVD (burn-in)",
            "kor",
            "dvdsub",
            SubtitleRenderer::BurnIn,
        ),
    ];
    subtitle_tracks[1].is_hearing_impaired = true;
    subtitle_tracks[3].is_forced = true;

    PlaybackSession {
        handle: "preview0000".into(),
        item_id: item.item.id.clone(),
        media_source_id,
        play_method: if is_live {
            PlayMethodKind::Transcode
        } else {
            PlayMethodKind::DirectPlay
        },
        stream: PlaybackStream::default(),
        is_live,
        can_seek: !is_live,
        runtime_ticks: item.item.runtime_ticks,
        start_position_ticks: secs_to_ticks(start_secs),
        transcoding_offset_ticks: 0,
        transcode_reasons: if is_live {
            vec!["AudioCodecNotSupported".into()]
        } else {
            Vec::new()
        },
        container: Some(if is_live { "ts" } else { "mkv" }.into()),
        bitrate: Some(8_400_000),
        video: Some(PlayerVideoStream {
            codec: Some("hevc".into()),
            profile: Some("Main 10".into()),
            level: Some(150.0),
            width: Some(1920),
            height: Some(1080),
            bit_depth: Some(10),
            frame_rate: Some(23.976),
            bitrate: Some(7_800_000),
            video_range: Some("HDR".into()),
            video_range_type: Some("HDR10".into()),
            display_title: Some("1080p · HEVC · HDR10".into()),
        }),
        selected_audio_index: audio_index
            .filter(|idx| audio_tracks.iter().any(|t| t.index == *idx))
            .or(Some(1)),
        selected_subtitle_index: subtitle_index
            .filter(|idx| subtitle_tracks.iter().any(|t| t.index == *idx)),
        audio_tracks: if is_live {
            audio_tracks.into_iter().take(1).collect()
        } else {
            audio_tracks
        },
        subtitle_tracks: if is_live { Vec::new() } else { subtitle_tracks },
        fonts: Vec::new(),
        max_streaming_bitrate: None,
    }
}
