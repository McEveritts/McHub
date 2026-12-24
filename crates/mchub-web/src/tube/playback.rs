//! The moving parts of playback: opening a video, keeping it running and looking ahead.
//!
//! - **Opening** asks `/play` and `/watch` at the same time ([`open_flow`]); whichever has a
//!   stream first starts it, the other one only adds to what is there.
//! - **Repairing** follows [`recovery`]: one step at a time, never while the device is offline.
//! - **Broadcasts** keep a clock ([`live_clock`]) that a one-second tick refreshes.
//! - **Looking ahead** has the next video resolved and its first seconds loaded before the
//!   current one ends.
//!
//! [`open_flow`]: crate::tube::open_flow
//! [`recovery`]: crate::tube::recovery
//! [`live_clock`]: crate::tube::live_clock

use futures::future::{FutureExt, LocalBoxFuture, Shared};
use gloo_timers::callback::{Interval, Timeout};
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    is_valid_yt_video_id, SponsorSegment, TubeAudioTrackOption, TubeCodecPref,
    TubeSegmentsResponse, TubeWatchResponse,
};
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlMediaElement;

use crate::api::{api_get, api_post_empty, encode_uri_component, ApiErr};
use crate::tube::bridge::{self, ShakaErrorInfo, ShakaVariantInfo};
use crate::tube::live_clock::{self, LiveReading, LiveView};
use crate::tube::open_flow::{
    keep_playable, late_resume, renew_streams, retry_open_ms, wait_secs, with_streams, OpenFlow,
    Outcome, Route, Verdict,
};
use crate::tube::player_host;
use crate::tube::recovery::{Fault, Options, Recovery, StallWatch, Step, SLEPT_AFTER_MS};
use crate::tube::seen;
use crate::tube::state::{
    now_ms, resume_start, set_if_changed, TubeFlushReason, TubeLoadState, TubeMediaTarget,
    TubePlayerMode, TubeUiContext,
};

const TICK_MS: u32 = 1_000;
const DETAILS_RETRY_MS: u32 = 3_000;
const DETAILS_MISSING: &str = "YouTube didn't send the rest of this page.";
/// How long the answer to a pressed card is kept for the click that follows.
const CLICK_KEEP_MS: f64 = 20_000.0;
/// The next video is resolved on the server this long before the current one ends ...
const NEXT_RESOLVE_SECS: f64 = 40.0;
/// ... and its first seconds are loaded this long before.
const NEXT_LOAD_SECS: f64 = 15.0;
/// Nothing is prepared for someone who may still be skimming.
const SKIMMING_SECS: f64 = 5.0;
const NEXT_KEEP_MS: f64 = 5.0 * 60_000.0;
/// Card images wait for the first frame, but not longer than this.
const SETTLE_AT_LATEST_MS: u32 = 2_500;
/// Delays before asking for sponsor segments that weren't ready with the page.
const SEGMENT_DELAYS_MS: [u32; 3] = [1_200, 4_000, 12_000];
/// Captions that failed with the connection are asked for again after this, a few times.
const CAPTIONS_RETRY_MS: u32 = 10_000;
const CAPTIONS_RETRIES: u8 = 5;
const BANDWIDTH_SAVE_SECS: f64 = 15.0;
const NATIVE_HOLD_BACK_SEGMENTS: f64 = 3.0;

type PlayAnswer = Result<TubeWatchResponse, ApiErr>;

/// A `/play` answer asked for ahead of time.
pub(super) struct Primed {
    video_id: String,
    until_ms: f64,
    answer: Shared<LocalBoxFuture<'static, PlayAnswer>>,
}

/// Adds the late answer of `/segments` to the page. What is already known stays where nothing new
/// arrived.
fn add_extras(answer: TubeSegmentsResponse, watch: &mut TubeWatchResponse) {
    watch.sponsor_segments = answer.segments;
    watch.ssai_suspected |= answer.ssai_suspected;
    let video = &mut watch.video;
    for (known, new) in [
        (&mut video.dearrow_title, answer.dearrow_title),
        (
            &mut video.dearrow_thumbnail_url,
            answer.dearrow_thumbnail_url,
        ),
    ] {
        if new.is_some() {
            *known = new;
        }
    }
    if answer.dislike_count.is_some() {
        watch.dislike_count = answer.dislike_count;
    }
}

/// What the viewer picked in the player menus. A repair that loads the video again puts it back.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Choices {
    pub height_fps: Option<(u32, Option<u32>)>,
    pub audio: Option<TubeAudioTrackOption>,
    pub caption: Option<Option<String>>,
}

/// Something to do once its delay has passed or the connection is back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pending {
    Reopen,
    Repair(Step),
}

/// Bookkeeping for the current video that no view depends on.
#[derive(Clone, Debug, Default)]
pub(super) struct PlaySession {
    flow: OpenFlow,
    /// Opened by autoplay or a party, not by this viewer.
    auto: bool,
    /// Position asked for by whoever opened the video.
    asked_start: Option<f64>,
    open_attempts: u32,
    watch_error: Option<ApiErr>,
    wait_checks: u32,
    checking: bool,
    details_retried: bool,
    segment_tries: usize,

    /// Where and how the next load starts.
    next_start: f64,
    /// A position chosen before the stream had begun.
    wanted_position: Option<f64>,
    autoplay: bool,
    source: usize,
    source_count: usize,
    safe_codec: bool,
    /// The browser plays the address itself, so its own errors count.
    native: bool,
    /// The current source has got as far as a length and a size.
    worked: bool,
    caption_retries: u8,

    recovery: Recovery,
    pending: Option<Pending>,
    failed_by: Option<Fault>,
    stall: StallWatch,

    /// The viewer chose a position since the video was opened.
    moved: bool,
    played_secs: f64,
    buffer: (f64, f64),
    last_tick_ms: f64,

    /// Opened while it was on air: its clock says nothing about a recording.
    pub(super) broadcast: bool,
    /// The viewer wants to be at the edge.
    following: bool,
    catching_up: bool,

    pub(super) choices: Choices,
}

/// Seconds to buffer ahead of and behind the playhead.
///
/// Small at first, so a video that is closed again after a few seconds costs little; then
/// enough to sit out a gap in the connection. High bitrates are held to a byte budget, because
/// browsers refuse more than about 150 MB.
fn buffer_goals(played_secs: f64, bits_per_sec: f64, on_air: bool, save_data: bool) -> (f64, f64) {
    const AHEAD_BYTES: f64 = 90e6;
    const BEHIND_BYTES: f64 = 45e6;
    let ahead: f64 = match (save_data, on_air) {
        (true, _) => 12.0,
        (false, true) => 30.0,
        (false, false) if played_secs < 15.0 => 12.0,
        (false, false) => 60.0,
    };
    let behind: f64 = if save_data { 30.0 } else { 60.0 };
    if bits_per_sec <= 0.0 || !bits_per_sec.is_finite() {
        return (ahead, behind);
    }
    (
        ahead.min((AHEAD_BYTES * 8.0 / bits_per_sec).max(12.0)),
        behind.min((BEHIND_BYTES * 8.0 / bits_per_sec).max(10.0)),
    )
}

/// The codec to fall back to when the current one can't be decoded.
fn has_safer_codec(active: Option<&ShakaVariantInfo>, bundle: &TubeWatchResponse) -> bool {
    let family = active.map(|v| v.codec_family()).unwrap_or_default();
    !matches!(family, "" | "H.264")
        && bundle
            .qualities
            .iter()
            .any(|q| bridge::codec_family(&q.codec) == "H.264")
}

fn play_path(video_id: &str, start: Option<f64>) -> String {
    let mut path = format!("/api/hub/tube/play/{}", encode_uri_component(video_id));
    if let Some(start) = start.filter(|s| s.is_finite() && *s >= 1.0) {
        path.push_str(&format!("?t={}", start.floor()));
    }
    path
}

/// Whether the playhead means anything yet. Until the stream is known it reads 0, and moving it
/// while the player is about to place it can leave Safari seeking for ever.
fn has_begun(media: &HtmlMediaElement) -> bool {
    media.ready_state() >= HtmlMediaElement::HAVE_METADATA
}

fn browser_offline() -> bool {
    web_sys::window().is_some_and(|w| !w.navigator().on_line())
}

impl PlaySession {
    fn use_source(&mut self, source: usize) {
        if self.source != source {
            self.source = source;
            self.worked = false;
        }
    }
}

impl TubeUiContext {
    fn with_session<R>(&self, f: impl FnOnce(&mut PlaySession) -> R) -> Option<R> {
        self.play_session.try_update_value(f)
    }

    fn read_session<R>(&self, f: impl FnOnce(&PlaySession) -> R) -> Option<R> {
        self.play_session.try_with_value(f)
    }

    // -- Opening ------------------------------------------------------------------------------------

    /// Opens `video_id` (no-op when it is already the current video, apart from seeking to
    /// `start` and resuming playback).
    pub fn open_video(&self, video_id: &str, start: Option<f64>, autoplay: bool) {
        if !is_valid_yt_video_id(video_id) {
            return;
        }
        let same = self.video_id.get_untracked().as_deref() == Some(video_id);
        let state = self.load_state.get_untracked();
        if same && state.error().is_none() {
            if matches!(state, TubeLoadState::Waiting(_)) {
                self.check_broadcast();
                return;
            }
            if let Some(t) = start {
                if (self.precise_time() - t).abs() > 1.0 {
                    self.media_seek(t);
                    self.sb_evaluate(true);
                }
            }
            if autoplay && !self.playing.get_untracked() && !state.is_busy() {
                self.media_play();
            }
            return;
        }
        self.begin_video_switch();
        self.video_id.set(Some(video_id.to_string()));
        let _ = self.queue.try_update(|q| {
            if q.position_of(video_id).is_some() {
                q.set_current(video_id);
            }
        });
        // What they chose from has to arrive before the choice.
        seen::send(false);
        let unchosen = self.unchosen.try_update_value(Option::take).flatten();
        self.play_session.set_value(PlaySession {
            auto: unchosen.as_deref() == Some(video_id),
            asked_start: start,
            autoplay,
            ..PlaySession::default()
        });
        self.settle_at_latest();
        // The player is made ready while the answers are on their way.
        player_host::warm_up(*self);
        self.ask_both();
    }

    fn ask_both(&self) {
        self.load_state.set(TubeLoadState::Fetching);
        self.details_error.set(None);
        let _ = self.with_session(|s| {
            s.flow = OpenFlow::default();
            s.watch_error = None;
        });
        self.next_fetch_seq();
        self.ask(Route::Play);
        self.ask(Route::Watch);
    }

    fn ask(&self, route: Route) {
        let Some(id) = self.video_id.get_untracked() else {
            return;
        };
        let (auto, start) = self
            .read_session(|s| (s.auto, s.asked_start))
            .unwrap_or_default();
        let primed = match route {
            Route::Play => self.take_primed(&id),
            Route::Watch => None,
        };
        let ctx = *self;
        let seq = self.fetch_seq.get_value();
        spawn_local(async move {
            let result = match route {
                Route::Play => {
                    let ahead = match primed {
                        Some(answer) => answer.await.ok(),
                        None => None,
                    };
                    match ahead {
                        Some(bundle) => Ok(bundle),
                        None => api_get(&play_path(&id, start)).await,
                    }
                }
                Route::Watch => {
                    let mut path = format!("/api/hub/tube/watch/{}", encode_uri_component(&id));
                    if auto {
                        path.push_str("?auto=1");
                    }
                    api_get(&path).await
                }
            };
            if ctx.fetch_seq.try_get_value() != Some(seq) {
                return;
            }
            // `/play` is still waiting for them more often than not; `/watch` is on its way.
            let extras_pending = route == Route::Watch
                && matches!(
                    &result,
                    Ok(TubeWatchResponse {
                        extras_pending: true,
                        ..
                    })
                );
            ctx.take_answer(route, result);
            if extras_pending {
                ctx.ask_segments_later();
            }
        });
    }

    fn take_answer(&self, route: Route, result: PlayAnswer) {
        let outcome = Outcome::of(result.as_ref());
        let verdict = self
            .with_session(|s| {
                match route {
                    Route::Play => s.checking = false,
                    Route::Watch => s.watch_error = result.as_ref().err().cloned(),
                }
                s.flow.answer(route, outcome)
            })
            .unwrap_or(Verdict::Carry);
        let error = result.as_ref().err().cloned();
        let note = result.as_ref().ok().and_then(|b| b.quality_note.clone());
        match result {
            Ok(bundle) if verdict == Verdict::Start => self.start_bundle(route, bundle),
            Ok(bundle) => self.add_details(route, bundle),
            Err(err) if route == Route::Watch && self.has_started() => {
                self.details_missing(err.message);
            }
            Err(_) => {}
        }
        match verdict {
            Verdict::Await => {
                let message = error.map(|e| e.message).or(note).unwrap_or_default();
                self.await_broadcast(message);
            }
            Verdict::Fail => {
                // `/watch` explains best why a video can't be played.
                let error = self
                    .read_session(|s| s.watch_error.clone())
                    .flatten()
                    .or(error);
                self.opening_failed(error, note);
            }
            Verdict::Start | Verdict::Carry => {}
        }
    }

    fn opening_failed(&self, error: Option<ApiErr>, note: Option<String>) {
        let unreachable = error
            .as_ref()
            .is_some_and(|e| retry_open_ms(0, e).is_some());
        if let (true, TubeLoadState::Waiting(message)) =
            (unreachable, self.load_state.get_untracked())
        {
            self.await_broadcast(message);
            return;
        }
        if let Some(err) = &error {
            let attempt = self.read_session(|s| s.open_attempts).unwrap_or(u32::MAX);
            if let Some(delay) = retry_open_ms(attempt, err) {
                let _ = self.with_session(|s| s.open_attempts += 1);
                self.recovering.set(true);
                self.schedule(Pending::Reopen, delay);
                return;
            }
        }
        let message = error
            .map(|e| e.message)
            .or(note.filter(|n| !n.trim().is_empty()))
            .unwrap_or_else(|| Fault::Source.message().to_string());
        let _ = self.with_session(|s| {
            s.failed_by = Some(if unreachable {
                Fault::Network
            } else {
                Fault::Source
            });
        });
        self.show_failure(message);
    }

    fn has_started(&self) -> bool {
        self.read_session(|s| s.flow.started()).unwrap_or(false)
    }

    /// The video plays, but the rest of its page did not come. Asks once more quietly before
    /// saying so.
    fn details_missing(&self, message: String) {
        self.ask_segments_later();
        let first = self
            .with_session(|s| !std::mem::replace(&mut s.details_retried, true))
            .unwrap_or(false);
        if !first {
            self.details_error.set(Some(message));
            return;
        }
        let ctx = *self;
        let seq = self.fetch_seq.get_value();
        spawn_local(async move {
            TimeoutFuture::new(DETAILS_RETRY_MS).await;
            if ctx.fetch_seq.try_get_value() == Some(seq) {
                ctx.ask(Route::Watch);
            }
        });
    }

    /// "Try again" next to the note that the page is incomplete.
    pub fn retry_details(&self) {
        if self.details_error.get_untracked().is_some() {
            self.details_error.set(None);
            self.ask(Route::Watch);
        }
    }

    pub(super) fn next_fetch_seq(&self) -> u64 {
        let seq = self.fetch_seq.get_value().wrapping_add(1);
        self.fetch_seq.set_value(seq);
        seq
    }

    /// Flushes the outgoing video and resets per-video state.
    pub(super) fn begin_video_switch(&self) {
        if self.video_id.get_untracked().is_some() {
            self.flush_progress(TubeFlushReason::Switch);
        }
        self.stop_timers();
        self.next_fetch_seq();
        self.media_pause();
        if let Some(restore) = self.sb_engine.try_update_value(|e| e.clear()).flatten() {
            self.each_media(|m| m.set_muted(restore));
        }
        self.play_session.set_value(PlaySession::default());
        self.sb_muting.set(false);
        self.watch.set(None);
        self.live.set(None);
        self.recovering.set(false);
        self.page_known.set(false);
        self.details_error.set(None);
        self.settled.set(false);
        self.playing.set(false);
        self.current_time.set(0.0);
        self.duration.set(0.0);
        self.buffered_end.set(0.0);
        self.buffering.set(false);
        self.variants.set(Vec::new());
        self.active_variant.set(None);
        self.abr_auto.set(true);
        self.caption_lang.set(None);
        self.audio_lang.set(None);
        self.audio_track_id.set(None);
        self.sb_markers.set(Vec::new());
        self.sb_prompt.set(None);
        self.sb_toast.set(None);
        self.sb_highlight.set(None);
        self.sb_full_labels.set(Vec::new());
        self.still_watching.set(false);
        self.last_flush.set_value(None);
        // Whatever is still loading belongs to the video that was just left.
        self.media_epoch.update(|e| *e = e.wrapping_add(1));
    }

    fn start_bundle(&self, route: Route, bundle: TubeWatchResponse) {
        // `/watch` may have filled the page already without knowing a stream.
        let page = self
            .watch
            .get_untracked()
            .filter(|w| route == Route::Play && w.video.video_id == bundle.video.video_id)
            .filter(|_| self.page_known.get_untracked());
        let extras_pending = page.as_ref().is_some_and(|page| page.extras_pending);
        let bundle = match page {
            Some(page) => with_streams(page, bundle),
            None => bundle,
        };
        let on_air = live_clock::is_on_air(bundle.is_live, bundle.live.as_ref());
        let in_party = self.party.with_untracked(Option::is_some);
        let duration = bundle.video.duration_secs.map(|d| d as f64);
        let asked = self.read_session(|s| s.asked_start).flatten();
        let start = if on_air {
            // Positions of a broadcast only mean something to people watching it together.
            asked.filter(|_| in_party)
        } else {
            asked.or_else(|| self.resume_point_of(&bundle))
        };
        let _ = self.with_session(|s| {
            s.next_start = start.unwrap_or(0.0);
            s.broadcast = on_air;
            s.following = on_air && start.is_none();
            s.pending = None;
        });
        self.load_segments(&bundle);
        if let Some(d) = duration.filter(|d| *d > 0.0 && !on_air) {
            self.duration.set(d);
        }
        self.reset_reextracts(&bundle.video.video_id);
        self.recovering.set(false);
        let incomplete = route == Route::Watch && bundle.partial;
        if route == Route::Watch {
            self.page_known.set(true);
        }
        self.watch.set(Some(bundle));
        self.load_state.set(TubeLoadState::Loading);
        self.refresh_sb_markers();
        self.media_epoch.update(|e| *e = e.wrapping_add(1));
        self.party_announce_video();
        let unanswered = self
            .read_session(|s| s.watch_error.as_ref().map(|e| e.message.clone()))
            .flatten()
            .or(incomplete.then(|| DETAILS_MISSING.to_string()));
        if let Some(message) = unanswered {
            self.details_missing(message);
        } else if extras_pending {
            self.ask_segments_later();
        }
    }

    fn resume_point_of(&self, bundle: &TubeWatchResponse) -> Option<f64> {
        let enabled = self.prefs.with_untracked(|e| e.prefs.resume_enabled);
        let duration = bundle.video.duration_secs.map(|d| d as f64);
        enabled
            .then(|| resume_start(bundle.resume_secs, duration))
            .flatten()
    }

    /// Adds what the second answer knows without touching playback.
    fn add_details(&self, route: Route, mut bundle: TubeWatchResponse) {
        let previous = self.watch.get_untracked();
        if route == Route::Play && previous.is_some() {
            return;
        }
        let started = self.has_started();
        let mut late_captions = false;
        if let Some(previous) = &previous {
            late_captions = previous.captions.is_empty() && !bundle.captions.is_empty();
            keep_playable(&mut bundle, previous);
        }
        if route == Route::Watch {
            self.page_known.set(true);
            self.details_error.set(None);
            if bundle.partial {
                self.details_missing(DETAILS_MISSING.to_string());
            }
        }
        if started {
            self.update_segments(bundle.sponsor_segments.clone(), bundle.ssai_suspected);
            self.resume_late(&bundle);
            if self.duration.get_untracked() <= 0.0 && !self.is_broadcast() {
                if let Some(d) = bundle.video.duration_secs.filter(|d| *d > 0) {
                    self.duration.set(d as f64);
                }
            }
            let ready = self
                .load_state
                .with_untracked(|s| *s == TubeLoadState::Ready);
            if ready {
                player_host::install_media_session(*self, &bundle);
            }
            self.watch.set(Some(bundle));
            self.refresh_sb_markers();
            if ready && late_captions {
                player_host::add_captions(*self);
            }
        } else {
            self.watch.set(Some(bundle));
        }
    }

    fn resume_late(&self, bundle: &TubeWatchResponse) {
        let chosen = self
            .read_session(|s| s.moved || s.broadcast || s.asked_start.is_some())
            .unwrap_or(true)
            || self.party.with_untracked(Option::is_some);
        let loading = self.load_state.with_untracked(TubeLoadState::is_busy);
        let position = if loading {
            self.read_session(|s| s.next_start).unwrap_or(0.0)
        } else {
            self.precise_time()
        };
        let Some(at) = late_resume(chosen, position, self.resume_point_of(bundle)) else {
            return;
        };
        let _ = self.with_session(|s| s.next_start = at);
        if !loading {
            self.media_seek(at);
        }
    }

    /// Lets card images load after a moment, should the video not show anything by then.
    fn settle_at_latest(&self) {
        let ctx = *self;
        let timer = Timeout::new(SETTLE_AT_LATEST_MS, move || ctx.settle());
        let _ = self
            .settle_timer
            .try_update_value(|slot| *slot = Some(timer));
    }

    pub(super) fn settle(&self) {
        set_if_changed(self.settled, true);
    }

    // -- Sponsor segments that arrive late ------------------------------------------------------------

    fn load_segments(&self, bundle: &TubeWatchResponse) {
        let segments = bundle.sponsor_segments.clone();
        let muted = self.device_prefs.with_untracked(|p| p.muted);
        let _ = self.sb_engine.try_update_value(|e| {
            e.load_video(segments, bundle.ssai_suspected);
            e.set_player_muted(muted);
        });
    }

    fn update_segments(&self, segments: Vec<SponsorSegment>, ssai: bool) {
        if segments.is_empty() && !ssai {
            return;
        }
        let changed = self
            .sb_engine
            .try_update_value(|e| e.update_segments(segments, ssai))
            .unwrap_or(false);
        if changed {
            self.refresh_sb_markers();
            // Someone who already chose a position inside a segment wants to see it.
            let moved = self.read_session(|s| s.moved).unwrap_or(false);
            self.sb_evaluate(moved);
        }
    }

    fn ask_segments_later(&self) {
        let tries = self.read_session(|s| s.segment_tries).unwrap_or(usize::MAX);
        let Some(delay) = SEGMENT_DELAYS_MS.get(tries).copied() else {
            return;
        };
        let started = self.has_started();
        if !started || self.is_broadcast() {
            return;
        }
        let _ = self.with_session(|s| s.segment_tries += 1);
        let ctx = *self;
        let timer = Timeout::new(delay, move || ctx.ask_segments());
        let _ = self
            .segments_timer
            .try_update_value(|slot| *slot = Some(timer));
    }

    fn ask_segments(&self) {
        let Some(id) = self.video_id.get_untracked() else {
            return;
        };
        let duration = self.duration.get_untracked();
        let mut path = format!("/api/hub/tube/segments/{}", encode_uri_component(&id));
        if duration > 0.0 {
            path.push_str(&format!("?duration={}", duration.round()));
        }
        let ctx = *self;
        spawn_local(async move {
            let result = api_get::<TubeSegmentsResponse>(&path).await;
            if ctx.video_id.try_get_untracked().flatten().as_deref() != Some(id.as_str()) {
                return;
            }
            match result {
                Ok(answer) => {
                    ctx.update_segments(answer.segments.clone(), answer.ssai_suspected);
                    let _ = ctx.watch.try_update(|w| {
                        if let Some(w) = w.as_mut() {
                            add_extras(answer, w);
                        }
                    });
                }
                Err(_) => ctx.ask_segments_later(),
            }
        });
    }

    // -- Waiting for a broadcast ------------------------------------------------------------------------

    fn await_broadcast(&self, message: String) {
        let checks = self.read_session(|s| s.wait_checks).unwrap_or(0);
        self.settle();
        let delay = wait_secs(checks, &message);
        set_if_changed(self.load_state, TubeLoadState::Waiting(message));
        let ctx = *self;
        let timer = Timeout::new(delay * 1_000, move || {
            // A hidden page looks again when it comes back.
            if !page_hidden() {
                // Only these count: opening asks two routes, and pressing "Check now" must not
                // make the next look later.
                let _ = ctx.with_session(|s| s.wait_checks += 1);
                ctx.check_broadcast();
            }
        });
        let _ = self
            .repair_timer
            .try_update_value(|slot| *slot = Some(timer));
    }

    /// Looks whether the broadcast has started, and starts it if so.
    pub fn check_broadcast(&self) {
        let waiting = self
            .load_state
            .with_untracked(|s| matches!(s, TubeLoadState::Waiting(_)));
        if !waiting {
            return;
        }
        let _ = self.repair_timer.try_update_value(|slot| *slot = None);
        let busy = self
            .with_session(|s| {
                s.flow = OpenFlow::look_again();
                std::mem::replace(&mut s.checking, true)
            })
            .unwrap_or(true);
        if busy {
            return;
        }
        self.ask(Route::Play);
        // Without details there is nothing on the page yet, and the visit isn't noted.
        if self
            .with_session(|s| s.watch_error.take())
            .flatten()
            .is_some()
        {
            self.ask(Route::Watch);
        }
    }

    // -- Repairs --------------------------------------------------------------------------------------

    /// Moves the playhead, or remembers where to once the stream has begun.
    pub(super) fn place_playhead(&self, media: &HtmlMediaElement, at: f64) {
        let begun = has_begun(media);
        let reload = begun && self.beyond_an_ended_broadcast(media, at);
        let _ = self.with_session(|s| {
            s.wanted_position = (!begun || reload).then_some(at);
            s.stall.reset();
        });
        if reload {
            self.reload_media();
        } else if begun {
            media.set_current_time(at);
        }
    }

    /// Until the last segment is buffered, Shaka leaves a broadcast that ended with an endless
    /// duration, and the browser seeks no further than the buffer. A new load knows the whole
    /// recording.
    fn beyond_an_ended_broadcast(&self, media: &HtmlMediaElement, at: f64) -> bool {
        let ended = self
            .live
            .with_untracked(|v| v.as_ref().is_some_and(|v| !v.on_air));
        if !ended || media.duration().is_finite() {
            return false;
        }
        let ranges = media.seekable();
        let reach = ranges
            .length()
            .checked_sub(1)
            .and_then(|last| ranges.end(last).ok());
        reach.is_none_or(|end| at > end)
    }

    /// The stream is known now, and so is what the playhead means.
    pub(crate) fn on_begun(&self) {
        let _ = self.with_session(|s| s.worked = true);
        self.refresh_live();
        if self
            .read_session(|s| s.wanted_position.is_none())
            .unwrap_or(true)
        {
            return;
        }
        let ctx = *self;
        spawn_local(async move {
            // Shaka places the playhead on the same event. Moving it before that makes Shaka
            // repeat the seek, and Safari can hang on seeks that follow each other closely.
            TimeoutFuture::new(0).await;
            let wanted = ctx.with_session(|s| s.wanted_position.take()).flatten();
            if let (Some(at), Some(media)) = (wanted, ctx.media()) {
                if (media.current_time() - at).abs() > 0.5 {
                    ctx.place_playhead(&media, at);
                }
            }
        });
    }

    /// The load that started at `loaded_at` is done. Its resume point may have come in since.
    pub(crate) fn catch_up_with_plan(&self, loaded_at: f64) {
        let (wanted, _) = self.load_plan();
        if (wanted - loaded_at).abs() > 0.5 {
            self.media_seek(wanted);
        }
    }

    /// Start position / autoplay for the load the host is about to run.
    pub(crate) fn load_plan(&self) -> (f64, bool) {
        self.read_session(|s| (s.next_start, s.autoplay))
            .unwrap_or((0.0, false))
    }

    pub(super) fn plan_load(&self, start: f64, autoplay: bool) {
        let _ = self.with_session(|s| {
            s.next_start = start;
            s.autoplay = autoplay;
        });
    }

    /// Whether playback begins once the stream is loaded.
    pub(super) fn plan_play(&self, play: bool) {
        let _ = self.with_session(|s| s.autoplay = play);
    }

    /// Playback runs. From here on only the player's own state says whether it should go on after
    /// a repair.
    pub(crate) fn on_started(&self) {
        let first = self
            .with_session(|s| std::mem::take(&mut s.autoplay))
            .unwrap_or(false);
        // Once per load: a slow connection must not seek for ever.
        if first {
            self.catch_up_with_party();
        }
    }

    /// Somebody decided against playing.
    pub(super) fn cancel_autoplay(&self) {
        self.plan_play(false);
    }

    /// Which of `count` sources to load.
    pub(crate) fn pick_source(&self, count: usize) -> usize {
        self.with_session(|s| {
            s.source_count = count;
            s.source.min(count.saturating_sub(1))
        })
        .unwrap_or(0)
    }

    /// The codec to ask for: the viewer's, unless this device couldn't decode it.
    pub(crate) fn codec_to_load(&self, chosen: TubeCodecPref) -> TubeCodecPref {
        if self.read_session(|s| s.safe_codec).unwrap_or(false) {
            TubeCodecPref::H264
        } else {
            chosen
        }
    }

    pub(crate) fn note_native(&self, native: bool) {
        let _ = self.with_session(|s| s.native = native);
    }

    pub(crate) fn plays_natively(&self) -> bool {
        self.read_session(|s| s.native).unwrap_or(false)
    }

    pub(super) fn choices(&self) -> Choices {
        self.read_session(|s| s.choices.clone()).unwrap_or_default()
    }

    pub(super) fn note_choice(&self, f: impl FnOnce(&mut Choices)) {
        let _ = self.with_session(|s| f(&mut s.choices));
    }

    pub(super) fn is_broadcast(&self) -> bool {
        self.read_session(|s| s.broadcast).unwrap_or(false)
    }

    pub(super) fn note_moved(&self) {
        let _ = self.with_session(|s| s.moved = true);
    }

    /// Where to continue: the playhead, or the position a load still in progress was meant for.
    fn continue_at(&self) -> f64 {
        let ready = self
            .load_state
            .with_untracked(|s| *s == TubeLoadState::Ready);
        self.read_session(|s| {
            if s.following {
                0.0
            } else if let Some(at) = s.wanted_position {
                at
            } else if ready {
                self.precise_time()
            } else {
                s.next_start
            }
        })
        .unwrap_or(0.0)
    }

    /// Plays, or would if it could: a failed start must not turn into a pause.
    fn wants_to_play(&self) -> bool {
        self.playing.get_untracked() || self.read_session(|s| s.autoplay).unwrap_or(false)
    }

    /// Loads the current video again where it stopped.
    pub(super) fn reload_media(&self) {
        let (at, play) = (self.continue_at(), self.wants_to_play());
        self.media_pause();
        let _ = self.with_session(|s| {
            s.next_start = at;
            s.wanted_position = None;
            s.autoplay = play;
            s.stall.reset();
        });
        self.load_state.set(TubeLoadState::Loading);
        self.media_epoch.update(|e| *e = e.wrapping_add(1));
    }

    pub(crate) fn on_shaka_error(&self, err: &ShakaErrorInfo) {
        let worked = self.read_session(|s| s.worked).unwrap_or(false);
        self.on_fault(Fault::from_shaka(
            err.category,
            err.code,
            err.status,
            worked,
        ));
    }

    /// `code`: the `MediaError.code` of an element that plays the address itself.
    pub(crate) fn on_native_error(&self, code: u16) {
        let worked = self.read_session(|s| s.worked).unwrap_or(false);
        self.on_fault(Fault::from_media_error(code, worked));
    }

    /// The captions that are switched on could not be loaded, and Shaka goes on without them.
    /// `status` is 0 when nobody answered.
    pub(crate) fn on_captions_missing(&self, status: u16) {
        let Some(lang) = self.caption_lang.get_untracked() else {
            return;
        };
        let again = status == 0
            && self
                .with_session(|s| {
                    s.caption_retries += 1;
                    s.caption_retries <= CAPTIONS_RETRIES
                })
                .unwrap_or(false);
        let ctx = *self;
        let epoch = self.media_epoch.get_untracked();
        spawn_local(async move {
            // Not before Shaka is done with the failure it is reporting.
            TimeoutFuture::new(if again { CAPTIONS_RETRY_MS } else { 0 }).await;
            let unchanged = ctx.media_epoch.try_get_untracked() == Some(epoch)
                && ctx.caption_lang.try_get_untracked().flatten().as_ref() == Some(&lang);
            let Some(player) = ctx.shaka_player().filter(|_| unchanged) else {
                return;
            };
            player.select_text_track(None);
            if again {
                player.select_text_track(Some(&lang));
            } else {
                // The button shows them as off now, so pressing it asks again.
                ctx.caption_lang.set(None);
                ctx.toast("info", "Captions couldn't be loaded.");
            }
        });
    }

    /// Something broke. Decides on the next repair and carries it out.
    pub(crate) fn on_fault(&self, fault: Fault) {
        if self.video_id.with_untracked(Option::is_none)
            || self.read_session(|s| s.pending.is_some()).unwrap_or(true)
        {
            return;
        }
        // One expired address is reported by the request and by the load it broke.
        let renewing = self
            .load_state
            .with_untracked(|s| *s == TubeLoadState::Fetching);
        if fault == Fault::Expired && renewing {
            return;
        }
        let loaded = self
            .load_state
            .with_untracked(|s| *s == TubeLoadState::Ready);
        if browser_offline() {
            self.offline.set(true);
            self.recovering.set(true);
            // Costs no attempt: nothing could work until the connection is back.
            let step = if loaded { Step::Resume } else { Step::Reload };
            let _ = self.with_session(|s| s.pending = Some(Pending::Repair(step)));
            return;
        }
        let active = self.active_variant.get_untracked();
        let safer_codec = self.watch.with_untracked(|w| {
            w.as_ref()
                .is_some_and(|w| has_safer_codec(active.as_ref(), w))
        });
        let Some(repair) = self.with_session(|s| {
            let options = Options {
                loaded,
                more_sources: s.source + 1 < s.source_count,
                safer_codec,
            };
            s.recovery.next(fault, options, now_ms())
        }) else {
            return;
        };
        if repair.step == Step::GiveUp {
            let _ = self.with_session(|s| s.failed_by = Some(fault));
            self.show_failure(fault.message().to_string());
            return;
        }
        // Moving on to the next source while opening is part of loading, not a breakdown.
        if loaded || fault != Fault::Source {
            self.recovering.set(true);
        }
        self.schedule(Pending::Repair(repair.step), repair.delay_ms);
    }

    fn show_failure(&self, message: String) {
        self.media_pause();
        self.playing.set(false);
        self.recovering.set(false);
        self.settle();
        self.load_state.set(TubeLoadState::Failed(message));
    }

    fn schedule(&self, pending: Pending, delay_ms: u32) {
        let _ = self.with_session(|s| s.pending = Some(pending));
        if delay_ms == 0 {
            self.run_pending();
            return;
        }
        let ctx = *self;
        let timer = Timeout::new(delay_ms, move || {
            // Offline: `online` runs it.
            if !browser_offline() {
                ctx.run_pending();
            }
        });
        let _ = self
            .repair_timer
            .try_update_value(|slot| *slot = Some(timer));
    }

    fn run_pending(&self) {
        let Some(pending) = self.with_session(|s| s.pending.take()).flatten() else {
            return;
        };
        let _ = self.with_session(|s| s.stall.reset());
        match pending {
            Pending::Reopen => self.ask_both(),
            Pending::Repair(Step::Resume) => {
                if !self.shaka_player().is_some_and(|p| p.resume()) {
                    self.reload_media();
                }
            }
            Pending::Repair(Step::Reload) => self.reload_media(),
            Pending::Repair(Step::Refresh) => self.reload_stream(),
            Pending::Repair(Step::SafeCodec) => {
                let _ = self.with_session(|s| s.safe_codec = true);
                self.reload_media();
            }
            Pending::Repair(Step::NextSource) => {
                let _ = self.with_session(|s| s.use_source(s.source + 1));
                self.reload_media();
            }
            Pending::Repair(Step::GiveUp) => {}
        }
    }

    /// "Try again" on the error card, or the play button while it is shown.
    pub fn try_again(&self) {
        let started = self.has_started();
        let _ = self.with_session(|s| {
            s.recovery = Recovery::default();
            s.pending = None;
            s.failed_by = None;
            s.open_attempts = 0;
            s.use_source(0);
            s.autoplay = true;
        });
        if started {
            self.reload_stream();
        } else {
            self.ask_both();
        }
    }

    pub(super) fn reset_reextracts(&self, video_id: &str) {
        let keep = self
            .reextracts
            .with_value(|(id, _, _)| id.as_str() == video_id);
        if !keep {
            self.reextracts.set_value((video_id.to_string(), 0, 0.0));
        }
    }

    /// Asks for fresh stream addresses (`?refresh=1`; HTTP 410 / `X-Tube-Reextract`) and loads
    /// the stream at the current position.
    pub fn reload_stream(&self) {
        let Some(id) = self.video_id.get_untracked() else {
            return;
        };
        if !self.may_reextract(&id) {
            let _ = self.with_session(|s| s.failed_by = Some(Fault::Expired));
            self.show_failure(Fault::Expired.message().to_string());
            return;
        }
        let (at, play) = (self.continue_at(), self.wants_to_play());
        self.media_pause();
        let _ = self.with_session(|s| {
            s.next_start = at;
            s.wanted_position = None;
            s.autoplay = play;
            s.pending = None;
        });
        self.load_state.set(TubeLoadState::Fetching);
        let seq = self.next_fetch_seq();
        let ctx = *self;
        spawn_local(async move {
            let path = format!(
                "/api/hub/tube/watch/{}?refresh=1",
                encode_uri_component(&id)
            );
            let result = api_get::<TubeWatchResponse>(&path).await;
            if ctx.fetch_seq.try_get_value() != Some(seq) {
                return;
            }
            match result {
                Ok(fresh) => {
                    let bundle = match ctx.watch.get_untracked() {
                        Some(shown) => renew_streams(shown, fresh),
                        None => fresh,
                    };
                    ctx.page_known.set(true);
                    ctx.details_error
                        .set(bundle.partial.then(|| DETAILS_MISSING.to_string()));
                    ctx.update_segments(bundle.sponsor_segments.clone(), bundle.ssai_suspected);
                    ctx.watch.set(Some(bundle));
                    ctx.load_state.set(TubeLoadState::Loading);
                    ctx.media_epoch.update(|e| *e = e.wrapping_add(1));
                }
                // The addresses at hand may still work; if not, the ladder goes on from here.
                Err(err) if err.status == 0 && ctx.watch.with_untracked(Option::is_some) => {
                    ctx.on_fault(Fault::Network);
                }
                Err(err) => {
                    let _ = ctx.with_session(|s| s.failed_by = Some(Fault::Source));
                    ctx.show_failure(err.message);
                }
            }
        });
    }

    // -- Connection, sleep and the one-second tick -----------------------------------------------------

    /// `online` / `offline` from the browser.
    pub(crate) fn on_connection(&self) {
        let offline = browser_offline();
        set_if_changed(self.offline, offline);
        if !offline {
            self.on_wake();
        }
    }

    /// The page is visible again, the device woke up, or the connection is back.
    pub(crate) fn on_wake(&self) {
        set_if_changed(self.offline, browser_offline());
        if self.video_id.with_untracked(Option::is_none) || browser_offline() {
            return;
        }
        let _ = self.with_session(|s| s.stall.reset());
        match self.load_state.get_untracked() {
            TubeLoadState::Waiting(_) => self.check_broadcast(),
            TubeLoadState::Failed(_) => {
                let by_network = self
                    .read_session(|s| s.failed_by == Some(Fault::Network))
                    .unwrap_or(false);
                if by_network {
                    self.try_again();
                }
            }
            TubeLoadState::Ready => {
                self.run_pending();
                self.return_to_window();
            }
            _ => self.run_pending(),
        }
    }

    pub(super) fn start_ticking(&self) {
        let running = self.ticker.try_with_value(Option::is_some).unwrap_or(true);
        if running {
            return;
        }
        let ctx = *self;
        let interval = Interval::new(TICK_MS, move || ctx.on_tick());
        let _ = self.ticker.try_update_value(|slot| *slot = Some(interval));
    }

    fn on_tick(&self) {
        let ready = self
            .load_state
            .with_untracked(|s| *s == TubeLoadState::Ready);
        let Some(media) = self.media().filter(|_| ready) else {
            return;
        };
        let now = now_ms();
        let slept = self
            .with_session(|s| {
                let gap = now - s.last_tick_ms;
                let slept = s.last_tick_ms > 0.0 && gap > SLEPT_AFTER_MS;
                s.last_tick_ms = now;
                slept
            })
            .unwrap_or(false);
        if slept && !media.paused() {
            self.on_wake();
        }
        self.refresh_live();
        if media.paused() || media.ended() {
            let _ = self.with_session(|s| s.stall.reset());
            return;
        }
        let position = self.precise_time();
        // Shaka nudges a player that hangs, so a changed position alone proves nothing.
        let moving = position != self.last_position.get_value()
            && media.ready_state() >= HtmlMediaElement::HAVE_CURRENT_DATA;
        self.last_position.set_value(position);
        if moving {
            let repaired = self
                .with_session(|s| {
                    s.played_secs += 1.0;
                    s.stall.reset();
                    s.recovery.note_healthy(now);
                    s.pending.is_none()
                })
                .unwrap_or(false);
            if repaired {
                set_if_changed(self.recovering, false);
            }
            self.tune_buffer();
            self.look_ahead(position);
        } else if !browser_offline() {
            let buffered = player_host::buffered_end(&media);
            let stuck = self
                .with_session(|s| {
                    let waiting = s.pending.is_none();
                    waiting.then(|| s.stall.stuck(position, buffered, now))
                })
                .flatten()
                .flatten();
            if let Some(fault) = stuck {
                self.on_fault(fault);
            }
        }
    }

    /// Playback moves (again).
    pub(super) fn on_playback_moves(&self) {
        self.settle();
        set_if_changed(self.recovering, false);
        self.start_ticking();
    }

    fn tune_buffer(&self) {
        let Some(player) = self.shaka_player() else {
            return;
        };
        let (played, current, on_air) = self
            .read_session(|s| (s.played_secs, s.buffer, s.broadcast))
            .unwrap_or_default();
        if played > 0.0 && played % BANDWIDTH_SAVE_SECS == 0.0 {
            player.remember_bandwidth();
        }
        let bandwidth = self
            .active_variant
            .with_untracked(|v| v.as_ref().map_or(0.0, |v| v.bandwidth));
        let goals = buffer_goals(played, bandwidth, on_air, bridge::link_hints().save_data);
        if goals != current {
            player.set_buffer(goals.0, goals.1);
            let _ = self.with_session(|s| s.buffer = goals);
        }
    }

    /// The first settings of a freshly loaded stream.
    pub(super) fn reset_buffer(&self) {
        let _ = self.with_session(|s| {
            s.played_secs = 0.0;
            s.buffer = (0.0, 0.0);
            s.last_tick_ms = 0.0;
            s.stall.reset();
        });
        self.tune_buffer();
    }

    // -- Broadcasts --------------------------------------------------------------------------------------

    fn live_reading(&self) -> Option<LiveReading> {
        let segment = self.watch.with_untracked(|w| {
            w.as_ref()
                .and_then(|w| w.live.as_ref())
                .map(|l| l.segment_secs)
                .filter(|s| *s > 0.0)
                .unwrap_or(5.0)
        });
        let hold_back = NATIVE_HOLD_BACK_SEGMENTS * segment;
        let video = self.target.get_untracked() == TubeMediaTarget::Video;
        if let Some(window) = self
            .shaka_player()
            .filter(|_| video)
            .and_then(|p| p.window())
        {
            return Some(LiveReading {
                start: window.start,
                end: window.end,
                on_air: window.live,
                hold_back: if window.native { hold_back } else { 0.0 },
            });
        }
        let media = self.media()?;
        let ranges = media.seekable();
        let last = ranges.length().checked_sub(1)?;
        Some(LiveReading {
            start: ranges.start(0).ok()?,
            end: ranges.end(last).ok()?,
            on_air: !media.duration().is_finite(),
            hold_back,
        })
    }

    /// Measures the window again. Cheap; runs every second and after every seek.
    pub(crate) fn refresh_live(&self) {
        if !self.is_broadcast() {
            return;
        }
        let Some(media) = self.media().filter(has_begun) else {
            return;
        };
        let Some(reading) = self.live_reading() else {
            return;
        };
        let position = self.precise_time();
        let paused = media.paused();
        let following = self
            .with_session(|s| {
                // Whoever pauses wants to go on from here, not from the edge.
                s.following &= !paused && reading.on_air;
                s.following
            })
            .unwrap_or(false);
        let previous = self.live.get_untracked();
        let Some(view) = self.watch.with_untracked(|w| {
            let info = w.as_ref().and_then(|w| w.live.as_ref());
            LiveView::observe(reading, info, position, following, previous.as_ref())
        }) else {
            return;
        };
        let ahead = player_host::buffered_end(&media) - position;
        let in_party = self.party.with_untracked(Option::is_some);
        let _ = self.with_session(|s| {
            s.following |= view.at_edge && !paused;
            s.catching_up = !in_party
                && !paused
                && live_clock::catch_up(&view, s.following, ahead, s.catching_up);
        });
        let ended = !view.on_air && previous.is_none_or(|p| p.on_air);
        set_if_changed(self.live, Some(view));
        self.apply_rate();
        if !view.on_air {
            // From here on it is a recording with a length, which may still settle.
            set_if_changed(self.duration, view.span());
        }
        if ended {
            let bundle = self.watch.get_untracked();
            if let Some(bundle) = bundle {
                player_host::install_media_session(*self, &bundle);
            }
        }
    }

    /// The rate playback should run at right now.
    pub(super) fn wanted_rate(&self) -> f64 {
        let chosen = self
            .party
            .with_untracked(|p| p.as_ref().map(|r| r.playback_rate))
            .filter(|r| r.is_finite() && *r > 0.0)
            .unwrap_or_else(|| self.device_prefs.with_untracked(|p| p.playback_rate));
        let catching_up = self.read_session(|s| s.catching_up).unwrap_or(false);
        self.live
            .with_untracked(|v| live_clock::effective_rate(chosen, v.as_ref(), catching_up))
    }

    fn apply_rate(&self) {
        let wanted = self.wanted_rate();
        if let Some(media) = self.media() {
            let current = media.playback_rate();
            // Shaka stops the clock with a rate of 0 while it buffers.
            if current > 0.0 && (current - wanted).abs() > 0.001 {
                media.set_playback_rate(wanted);
            }
        }
    }

    /// Is the current video a broadcast that is running right now? (tracked)
    pub fn on_air(&self) -> bool {
        match self.live.get() {
            Some(view) => view.on_air,
            None => self.watch.with(|w| {
                w.as_ref()
                    .is_some_and(|w| live_clock::is_on_air(w.is_live, w.live.as_ref()))
            }),
        }
    }

    /// Playing the newest moment of a broadcast (tracked).
    pub fn at_edge(&self) -> bool {
        self.live.with(|v| v.is_some_and(|v| v.at_edge))
    }

    /// Whether the viewer may move around in the current video at all (tracked).
    pub fn can_seek(&self) -> bool {
        self.live.with(|v| v.map(|v| v.dvr)).unwrap_or(true)
            && (self.live.with(Option::is_some) || !self.on_air())
    }

    /// Back to the newest moment of a broadcast.
    pub fn go_live(&self) {
        self.touch();
        self.jump_to_edge();
        if self.media().is_some_and(|m| m.paused()) {
            self.media_play();
        }
        self.party_send_seek();
    }

    fn jump_to_edge(&self) {
        let Some(view) = self.live.get_untracked().filter(|v| v.on_air) else {
            return;
        };
        let _ = self.with_session(|s| s.following = true);
        // Before that, a broadcast starts at the edge anyway.
        if let Some(media) = self.media().filter(has_begun) {
            self.place_playhead(&media, view.edge());
        }
        self.current_time.set(view.edge());
        self.refresh_live();
    }

    /// After a long pause the position may no longer exist, and a broadcast without rewinding
    /// only has a now.
    pub(super) fn return_to_window(&self) {
        if self.media().filter(has_begun).is_none() {
            return;
        }
        self.refresh_live();
        let gone = self
            .live
            .with_untracked(|v| v.is_some_and(|v| v.on_air && (v.fell_out() || !v.dvr)));
        let behind = self
            .live
            .with_untracked(|v| v.map_or(0.0, |v| v.behind() - v.hold_back));
        let following = self.read_session(|s| s.following).unwrap_or(false);
        if (gone && behind > 3.0) || (following && behind > 60.0) {
            self.jump_to_edge();
        }
    }

    /// Notes where a seek in a broadcast leads: back to the edge or away from it.
    pub(super) fn note_live_seek(&self, target: f64) {
        if let Some(view) = self.live.get_untracked() {
            let _ = self.with_session(|s| s.following = view.reaches_edge(target));
        }
    }

    // -- Looking ahead ------------------------------------------------------------------------------------

    /// Real videos on a connection that can afford it.
    fn may_prepare(&self, video_id: &str) -> bool {
        let real = self
            .app
            .and_then(|a| {
                a.session
                    .try_with_untracked(|s| {
                        s.as_ref()
                            .map(|s| s.tube.enabled && s.tube.allowed && !s.tube.demo_mode)
                    })
                    .flatten()
            })
            .unwrap_or(false);
        real && is_valid_yt_video_id(video_id)
            && self.video_id.get_untracked().as_deref() != Some(video_id)
            && bridge::link_hints().allows_prefetch()
    }

    /// Lets the server get `video_id` ready.
    pub(crate) fn prefetch(&self, video_id: &str) {
        if !self.may_prepare(video_id)
            || !self
                .prefetch_gate
                .try_update_value(|g| g.admit(video_id, now_ms()))
                .unwrap_or(false)
        {
            return;
        }
        let path = format!("/api/hub/tube/prefetch/{}", encode_uri_component(video_id));
        spawn_local(async move {
            // Only a hint: when it is refused, the click simply takes the usual time.
            let _ = api_post_empty::<serde_json::Value>(&path).await;
        });
    }

    /// A card was pressed: the answer is asked for now and used by the click that follows.
    pub(crate) fn prime_click(&self, video_id: &str) {
        if self.may_prepare(video_id) {
            self.prime(video_id, CLICK_KEEP_MS);
        }
    }

    /// Asks `/play` ahead of time. Returns the answer unless it was already asked for.
    fn prime(
        &self,
        video_id: &str,
        keep_ms: f64,
    ) -> Option<Shared<LocalBoxFuture<'static, PlayAnswer>>> {
        let now = now_ms();
        let known = self
            .primed
            .try_with_value(|p| {
                p.as_ref()
                    .is_some_and(|p| p.video_id == video_id && p.until_ms > now)
            })
            .unwrap_or(true);
        if known {
            return None;
        }
        let path = play_path(video_id, None);
        let answer = async move { api_get::<TubeWatchResponse>(&path).await }
            .boxed_local()
            .shared();
        spawn_local(answer.clone().map(|_| ()));
        let primed = Primed {
            video_id: video_id.to_string(),
            until_ms: now + keep_ms,
            answer: answer.clone(),
        };
        let _ = self.primed.try_update_value(|slot| *slot = Some(primed));
        Some(answer)
    }

    fn take_primed(&self, video_id: &str) -> Option<Shared<LocalBoxFuture<'static, PlayAnswer>>> {
        self.primed
            .try_update_value(Option::take)
            .flatten()
            .filter(|p| p.video_id == video_id && p.until_ms > now_ms())
            .map(|p| p.answer)
    }

    fn look_ahead(&self, position: f64) {
        let duration = self.duration.get_untracked();
        let played = self.read_session(|s| s.played_secs).unwrap_or(0.0);
        if self.is_broadcast() || duration <= 0.0 || played < SKIMMING_SECS {
            return;
        }
        let left = (duration - position) / self.wanted_rate().max(0.25);
        if left > NEXT_RESOLVE_SECS || self.party.with_untracked(Option::is_some) {
            return;
        }
        let allowed = self
            .guard
            .with_value(|g| g.can_autoplay_next(now_ms() as u64));
        let Some((next, _)) = self.next_up().filter(|_| allowed) else {
            return;
        };
        if left > NEXT_LOAD_SECS {
            self.prefetch(&next.video_id);
            return;
        }
        if !self.may_prepare(&next.video_id) {
            return;
        }
        if let Some(answer) = self.prime(&next.video_id, NEXT_KEEP_MS) {
            let ctx = *self;
            let id = next.video_id;
            spawn_local(async move {
                let Ok(bundle) = answer.await else { return };
                let still_next = ctx
                    .primed
                    .try_with_value(|p| p.as_ref().is_some_and(|p| p.video_id == id))
                    .unwrap_or(false);
                if still_next {
                    let start = ctx.resume_point_of(&bundle).unwrap_or(0.0);
                    player_host::preload(ctx, &bundle, start);
                }
            });
        }
    }

    pub(super) fn drop_lookahead(&self) {
        let _ = self.primed.try_update_value(|slot| *slot = None);
        if let Some(player) = self.shaka_player() {
            player.drop_preload();
        }
    }

    /// Prepares the player once YouTube is on screen, so the first video finds it ready.
    pub fn warm_up_when_idle(&self) {
        let ctx = *self;
        bridge::when_idle(move || {
            if ctx.mode.try_get_untracked() == Some(TubePlayerMode::Off) {
                player_host::warm_up(ctx);
            }
        });
    }
}

fn page_hidden() -> bool {
    web_sys::window()
        .and_then(|w| w.document())
        .is_some_and(|d| d.visibility_state() == web_sys::VisibilityState::Hidden)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::TubeQualityOption;

    #[test]
    fn buffering_grows_once_a_video_is_really_watched() {
        assert_eq!(buffer_goals(0.0, 3e6, false, false), (12.0, 60.0));
        assert_eq!(buffer_goals(25.0, 3e6, false, false), (60.0, 60.0));
        assert_eq!(buffer_goals(25.0, 0.0, false, false), (60.0, 60.0));
        assert_eq!(buffer_goals(25.0, 3e6, true, false), (30.0, 60.0));
        assert_eq!(buffer_goals(25.0, 3e6, false, true), (12.0, 30.0));
    }

    #[test]
    fn high_bitrates_stay_below_what_browsers_accept() {
        for mbps in [8.0, 20.0, 45.0, 80.0] {
            let (ahead, behind) = buffer_goals(100.0, mbps * 1e6, false, false);
            let bytes = (ahead + behind) * mbps * 1e6 / 8.0;
            assert!(bytes <= 230e6, "{mbps} Mbps keeps {bytes} bytes");
            assert!(ahead >= 12.0);
        }
        let (ahead, behind) = buffer_goals(100.0, 20e6, false, false);
        assert_eq!((ahead, behind), (36.0, 18.0));
    }

    #[test]
    fn only_a_codec_that_exists_is_a_way_out() {
        let bundle = |codecs: &[&str]| TubeWatchResponse {
            qualities: codecs
                .iter()
                .map(|c| TubeQualityOption {
                    height: 720,
                    fps: 30,
                    codec: (*c).to_string(),
                    label: "720p".into(),
                })
                .collect(),
            ..TubeWatchResponse::default()
        };
        let playing = |codec: &str| ShakaVariantInfo {
            video_codec: codec.into(),
            ..ShakaVariantInfo::default()
        };
        let both = bundle(&["avc1.640028", "vp09.00.40.08"]);
        assert!(has_safer_codec(Some(&playing("vp09.00.40.08")), &both));
        assert!(has_safer_codec(Some(&playing("av01.0.08M.08")), &both));
        assert!(!has_safer_codec(Some(&playing("avc1.640028")), &both));
        assert!(!has_safer_codec(None, &both));
        assert!(!has_safer_codec(
            Some(&playing("vp09.00.40.08")),
            &bundle(&["vp09.00.40.08"])
        ));
    }

    #[test]
    fn play_requests_carry_only_a_real_start() {
        assert_eq!(play_path("abc", None), "/api/hub/tube/play/abc");
        assert_eq!(play_path("abc", Some(0.4)), "/api/hub/tube/play/abc");
        assert_eq!(play_path("abc", Some(90.7)), "/api/hub/tube/play/abc?t=90");
    }

    #[test]
    fn late_community_data_adds_but_never_removes() {
        let mut watch = TubeWatchResponse {
            dislike_count: Some(4),
            ssai_suspected: true,
            ..TubeWatchResponse::default()
        };
        watch.video.dearrow_title = Some("Known".into());
        add_extras(TubeSegmentsResponse::default(), &mut watch);
        assert_eq!(watch.dislike_count, Some(4));
        assert_eq!(watch.video.dearrow_title.as_deref(), Some("Known"));
        assert!(watch.ssai_suspected);
        let better = TubeSegmentsResponse {
            dislike_count: Some(9),
            dearrow_title: Some("Better".into()),
            ..TubeSegmentsResponse::default()
        };
        add_extras(better, &mut watch);
        assert_eq!(watch.dislike_count, Some(9));
        assert_eq!(watch.video.dearrow_title.as_deref(), Some("Better"));
    }
}
