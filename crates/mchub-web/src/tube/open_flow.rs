//! Opening a video: `/play` and `/watch` are asked at the same time and either may be first.
//!
//! `/play` answers as soon as the video can start, `/watch` fills the page. The first answer
//! with a stream starts playback, the other one only adds to it. Pure decisions only; the
//! player context carries them out.

use mchub_models::{TubeVideoKind, TubeVideoSummary, TubeWatchResponse};

use crate::api::ApiErr;

/// API code for a broadcast or premiere that hasn't started.
pub const LIVE_OFFLINE_CODE: &str = "tube_live_offline";
/// A resume point that arrives with `/watch` may still move playback this early on.
const LATE_RESUME_SECS: f64 = 5.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Play,
    Watch,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Outcome {
    #[default]
    Pending,
    /// Has something to play.
    Playable,
    /// A broadcast or premiere that hasn't started.
    NotYet,
    /// Answered, but there is nothing to play.
    Nothing,
    Failed,
}

impl Outcome {
    pub fn of(result: Result<&TubeWatchResponse, &ApiErr>) -> Self {
        match result {
            Ok(bundle) if has_stream(bundle) => Self::Playable,
            Ok(bundle) if bundle.video.kind == TubeVideoKind::Upcoming => Self::NotYet,
            Ok(_) => Self::Nothing,
            Err(err) if err.code == LIVE_OFFLINE_CODE => Self::NotYet,
            Err(_) => Self::Failed,
        }
    }
}

/// What an answer means for playback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Start playing from this answer.
    Start,
    /// Nothing changes for playback.
    Carry,
    /// Wait for the broadcast to begin.
    Await,
    /// Both routes are out: nothing will play.
    Fail,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpenFlow {
    play: Outcome,
    watch: Outcome,
    started: bool,
}

impl OpenFlow {
    pub fn started(&self) -> bool {
        self.started
    }

    /// While waiting for a broadcast `/play` alone decides.
    pub fn look_again() -> Self {
        Self {
            watch: Outcome::Nothing,
            ..Self::default()
        }
    }

    pub fn answer(&mut self, from: Route, outcome: Outcome) -> Verdict {
        let other = match from {
            Route::Play => {
                self.play = outcome;
                self.watch
            }
            Route::Watch => {
                self.watch = outcome;
                self.play
            }
        };
        if self.started {
            return Verdict::Carry;
        }
        match (outcome, other) {
            (Outcome::Playable, _) => {
                self.started = true;
                Verdict::Start
            }
            (Outcome::NotYet, _) => Verdict::Await,
            // The other route may still have a stream, or is already waiting for one.
            (_, Outcome::Pending | Outcome::NotYet) => Verdict::Carry,
            _ => Verdict::Fail,
        }
    }
}

fn filled(url: &Option<String>) -> bool {
    url.as_deref().is_some_and(|u| !u.trim().is_empty())
}

pub fn has_stream(bundle: &TubeWatchResponse) -> bool {
    filled(&bundle.mpd_url)
        || filled(&bundle.hls_url)
        || filled(&bundle.progressive_url)
        || filled(&bundle.audio_only_url)
}

/// Fills gaps in the full answer from the one that is already playing, so nothing the player
/// uses disappears when the page details arrive.
pub fn keep_playable(full: &mut TubeWatchResponse, playing: &TubeWatchResponse) {
    if full.video.video_id != playing.video.video_id {
        return;
    }
    for (new, old) in [
        (&mut full.mpd_url, &playing.mpd_url),
        (&mut full.hls_url, &playing.hls_url),
        (&mut full.progressive_url, &playing.progressive_url),
        (&mut full.audio_only_url, &playing.audio_only_url),
    ] {
        if !filled(new) {
            new.clone_from(old);
        }
    }
    if full.audio_tracks.is_empty() {
        full.audio_tracks.clone_from(&playing.audio_tracks);
    }
    if full.qualities.is_empty() {
        full.qualities.clone_from(&playing.qualities);
    }
    if full.captions.is_empty() {
        full.captions.clone_from(&playing.captions);
    }
    if full.chapters.is_empty() {
        full.chapters.clone_from(&playing.chapters);
    }
    if full.storyboard.is_none() {
        full.storyboard.clone_from(&playing.storyboard);
    }
    if full.sponsor_segments.is_empty() {
        full.sponsor_segments.clone_from(&playing.sponsor_segments);
        full.ssai_suspected |= playing.ssai_suspected;
    }
    if full.live.is_none() {
        full.live.clone_from(&playing.live);
    }
    // Still being looked up is not the same as none.
    if full.extras_pending {
        let (new, old) = (&mut full.video, &playing.video);
        if new.dearrow_title.is_none() {
            new.dearrow_title.clone_from(&old.dearrow_title);
        }
        if new.dearrow_thumbnail_url.is_none() {
            new.dearrow_thumbnail_url
                .clone_from(&old.dearrow_thumbnail_url);
        }
    }
}

/// Fresh stream addresses for a page that is already showing. When YouTube sent nothing but
/// the streams this time, the page keeps what it has.
pub fn renew_streams(shown: TubeWatchResponse, fresh: TubeWatchResponse) -> TubeWatchResponse {
    if !fresh.partial || shown.partial || shown.video.video_id != fresh.video.video_id {
        return fresh;
    }
    with_streams(shown, fresh)
}

/// The page of `shown` with the streams of `fresh`, for the same video.
pub fn with_streams(mut shown: TubeWatchResponse, fresh: TubeWatchResponse) -> TubeWatchResponse {
    keep_playable(&mut shown, &fresh);
    // A broadcast that was announced may be running by now.
    let video = TubeVideoSummary {
        kind: fresh.video.kind,
        duration_secs: fresh.video.duration_secs.or(shown.video.duration_secs),
        ..shown.video
    };
    TubeWatchResponse {
        video,
        mpd_url: fresh.mpd_url,
        hls_url: fresh.hls_url,
        progressive_url: fresh.progressive_url,
        audio_only_url: fresh.audio_only_url,
        expires_at: fresh.expires_at,
        client_used: fresh.client_used,
        quality_note: fresh.quality_note,
        qualities: fresh.qualities,
        audio_tracks: fresh.audio_tracks,
        captions: fresh.captions,
        is_live: fresh.is_live,
        live: fresh.live,
        ..shown
    }
}

/// A resume point that only `/watch` knew. Playback is moved only while it has barely begun
/// and the viewer hasn't chosen a position.
pub fn late_resume(chosen: bool, position: f64, resume: Option<f64>) -> Option<f64> {
    resume.filter(|r| !chosen && position < LATE_RESUME_SECS && *r > position)
}

/// Seconds until the next look at a broadcast that hasn't started. YouTube's own wording tells
/// roughly how long it will take; nobody needs a request every ten seconds for that.
pub fn wait_secs(attempt: u32, message: &str) -> u32 {
    let text = message.to_ascii_lowercase();
    let floor = if text.contains("day") || text.contains("hour") {
        300
    } else if text.contains("minute") {
        45
    } else {
        10
    };
    let usual = match attempt {
        0 => 10,
        1 => 15,
        2 => 30,
        3..=10 => 60,
        _ => 180,
    };
    usual.max(floor)
}

/// No answer, or an error page from a proxy in front of McHub.
pub fn unreachable(err: &ApiErr) -> bool {
    err.status == 0 || err.code.starts_with("http_5")
}

/// Delay before opening is tried again after a failure that may pass by itself.
pub fn retry_open_ms(attempt: u32, err: &ApiErr) -> Option<u32> {
    // An answer from McHub itself means YouTube said no, and asking again at once would only
    // add load.
    match attempt {
        0 if unreachable(err) => Some(1_000),
        1 if unreachable(err) => Some(4_000),
        _ => None,
    }
}

/// Whether to go on waiting for a broadcast after a look at it failed. The next look is a while
/// away, so YouTube having a bad moment is no reason to stop looking.
pub fn keep_waiting(err: &ApiErr) -> bool {
    err.status == 0 || err.status >= 500
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::TubeCaptionTrack;

    fn err(status: u16, code: &str) -> ApiErr {
        ApiErr {
            status,
            code: code.into(),
            message: "m".into(),
        }
    }

    fn bundle(mpd: Option<&str>) -> TubeWatchResponse {
        TubeWatchResponse {
            video: TubeVideoSummary {
                video_id: "dQw4w9WgXcQ".into(),
                ..TubeVideoSummary::default()
            },
            mpd_url: mpd.map(str::to_string),
            ..TubeWatchResponse::default()
        }
    }

    #[test]
    fn the_first_stream_starts_and_the_second_answer_only_adds() {
        for (first, second) in [(Route::Play, Route::Watch), (Route::Watch, Route::Play)] {
            let mut flow = OpenFlow::default();
            assert_eq!(flow.answer(first, Outcome::Playable), Verdict::Start);
            assert!(flow.started());
            for later in [
                Outcome::Playable,
                Outcome::Nothing,
                Outcome::NotYet,
                Outcome::Failed,
            ] {
                assert_eq!(flow.answer(second, later), Verdict::Carry);
            }
        }
    }

    #[test]
    fn one_failing_route_waits_for_the_other() {
        let mut flow = OpenFlow::default();
        assert_eq!(flow.answer(Route::Play, Outcome::Failed), Verdict::Carry);
        assert_eq!(flow.answer(Route::Watch, Outcome::Playable), Verdict::Start);

        let mut flow = OpenFlow::default();
        assert_eq!(flow.answer(Route::Watch, Outcome::Failed), Verdict::Carry);
        assert_eq!(flow.answer(Route::Play, Outcome::Failed), Verdict::Fail);

        let mut flow = OpenFlow::default();
        assert_eq!(flow.answer(Route::Watch, Outcome::Nothing), Verdict::Carry);
        assert_eq!(flow.answer(Route::Play, Outcome::Nothing), Verdict::Fail);
    }

    #[test]
    fn a_broadcast_that_has_not_started_is_awaited() {
        let mut flow = OpenFlow::default();
        assert_eq!(flow.answer(Route::Play, Outcome::NotYet), Verdict::Await);
        assert_eq!(
            flow.answer(Route::Watch, Outcome::Failed),
            Verdict::Carry,
            "still waiting"
        );
        // Looking again: still nothing, then called off or running.
        flow = OpenFlow::look_again();
        assert_eq!(flow.answer(Route::Play, Outcome::NotYet), Verdict::Await);
        let mut called_off = flow;
        assert_eq!(
            called_off.answer(Route::Play, Outcome::Failed),
            Verdict::Fail
        );
        assert_eq!(flow.answer(Route::Play, Outcome::Playable), Verdict::Start);
    }

    #[test]
    fn answers_are_understood() {
        assert_eq!(Outcome::of(Ok(&bundle(Some("/m.mpd")))), Outcome::Playable);
        assert_eq!(Outcome::of(Ok(&bundle(Some("  ")))), Outcome::Nothing);
        let mut upcoming = bundle(None);
        upcoming.video.kind = TubeVideoKind::Upcoming;
        assert_eq!(Outcome::of(Ok(&upcoming)), Outcome::NotYet);
        assert_eq!(
            Outcome::of(Err(&err(409, LIVE_OFFLINE_CODE))),
            Outcome::NotYet
        );
        assert_eq!(Outcome::of(Err(&err(502, "x"))), Outcome::Failed);
    }

    #[test]
    fn a_community_title_stays_while_it_is_looked_up_again() {
        let mut playing = bundle(Some("/playing.mpd"));
        playing.video.dearrow_title = Some("Community".into());
        playing.video.dearrow_thumbnail_url = Some("/community.jpg".into());
        let mut full = bundle(Some("/new.mpd"));
        full.extras_pending = true;
        keep_playable(&mut full, &playing);
        assert_eq!(full.video.dearrow_title.as_deref(), Some("Community"));
        let thumbnail = full.video.dearrow_thumbnail_url.as_deref();
        assert_eq!(thumbnail, Some("/community.jpg"));

        // Looked up: there is none any more.
        let mut full = bundle(Some("/new.mpd"));
        keep_playable(&mut full, &playing);
        assert_eq!(full.video.dearrow_title, None);
    }

    #[test]
    fn details_never_take_a_playing_stream_away() {
        let mut playing = bundle(Some("/playing.mpd"));
        playing.hls_url = Some("/playing.m3u8".into());
        playing.captions = vec![TubeCaptionTrack {
            lang: "en".into(),
            label: "English".into(),
            is_auto: false,
            vtt_url: "/en.vtt".into(),
        }];
        let mut full = bundle(None);
        full.hls_url = Some("/new.m3u8".into());
        full.description = "text".into();
        keep_playable(&mut full, &playing);
        assert_eq!(full.mpd_url.as_deref(), Some("/playing.mpd"));
        assert_eq!(full.hls_url.as_deref(), Some("/new.m3u8"));
        assert_eq!(full.captions.len(), 1);
        assert_eq!(full.description, "text");

        let mut other = bundle(None);
        other.video.video_id = "aaaaaaaaaaa".into();
        keep_playable(&mut other, &playing);
        assert_eq!(other.mpd_url, None, "another video keeps to itself");
    }

    #[test]
    fn new_addresses_never_empty_the_page() {
        let mut shown = bundle(Some("/old.mpd"));
        shown.description = "text".into();
        let mut fresh = bundle(Some("/new.mpd"));
        fresh.partial = true;
        let renewed = renew_streams(shown.clone(), fresh.clone());
        assert_eq!(renewed.mpd_url.as_deref(), Some("/new.mpd"));
        assert_eq!(renewed.description, "text");
        assert!(!renewed.partial);
        // A complete answer replaces everything.
        fresh.partial = false;
        assert_eq!(renew_streams(shown, fresh.clone()), fresh);
    }

    #[test]
    fn streams_that_come_after_the_page_leave_it_as_it_is() {
        let mut page = bundle(None);
        page.description = "text".into();
        page.liked = true;
        page.resume_secs = Some(120.0);
        page.extras_pending = true;
        page.video.kind = TubeVideoKind::Upcoming;
        page.video.channel_avatar_url = Some("/a.jpg".into());
        for partial in [false, true] {
            page.partial = partial;
            let mut started = bundle(Some("/new.mpd"));
            started.partial = true;
            started.is_live = true;
            started.video.kind = TubeVideoKind::Live;
            let both = with_streams(page.clone(), started);
            assert_eq!(both.mpd_url.as_deref(), Some("/new.mpd"));
            assert!(both.is_live && both.video.kind == TubeVideoKind::Live);
            assert!(both.liked && both.extras_pending);
            assert_eq!(both.description, "text");
            assert_eq!(both.resume_secs, Some(120.0));
            assert_eq!(both.video.channel_avatar_url.as_deref(), Some("/a.jpg"));
            assert_eq!(both.partial, partial);
        }
    }

    #[test]
    fn a_late_resume_point_never_overrides_the_viewer() {
        assert_eq!(late_resume(false, 0.8, Some(120.0)), Some(120.0));
        assert_eq!(late_resume(true, 0.8, Some(120.0)), None);
        assert_eq!(late_resume(false, 30.0, Some(120.0)), None);
        assert_eq!(late_resume(false, 0.8, None), None);
    }

    #[test]
    fn waiting_gets_more_patient() {
        assert_eq!(
            wait_secs(0, "This live event will begin in a few moments."),
            10
        );
        assert_eq!(wait_secs(5, ""), 60);
        assert_eq!(wait_secs(99, ""), 180);
        assert_eq!(wait_secs(0, "Premieres in 5 minutes"), 45);
        assert_eq!(wait_secs(0, "This live event will begin in 3 hours."), 300);
        assert_eq!(wait_secs(0, "Premieres in 2 days"), 300);
    }

    #[test]
    fn opening_is_only_retried_when_mchub_was_unreachable() {
        assert_eq!(retry_open_ms(0, &err(0, "network_error")), Some(1_000));
        assert_eq!(retry_open_ms(1, &err(502, "http_502")), Some(4_000));
        assert_eq!(retry_open_ms(2, &err(0, "network_error")), None);
        assert_eq!(retry_open_ms(0, &err(502, "upstream_error")), None);
        assert_eq!(retry_open_ms(0, &err(404, "not_found")), None);
    }

    #[test]
    fn a_bad_moment_does_not_end_the_wait_for_a_broadcast() {
        for (status, code) in [
            (0, "network_error"),
            (500, "internal_error"),
            (502, "upstream_error"),
            (502, "http_502"),
            (503, "service_unavailable"),
        ] {
            assert!(keep_waiting(&err(status, code)), "{status} {code}");
        }
        assert!(!keep_waiting(&err(404, "not_found")));
        assert!(!keep_waiting(&err(451, "tube_not_playable")));
    }
}
