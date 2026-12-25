//! What to do when playback breaks: a short ladder from the cheapest repair to giving up.
//!
//! continue streaming -> load again at the same position -> fresh stream addresses -> another
//! source (DASH, HLS, progressive) -> error card. Every rung may be used a fixed number of
//! times and the whole climb is capped, so nothing can loop. A stretch of undisturbed playback
//! resets it. Pure: the player host carries the steps out.
//!
//! When the connection is at fault, another source or codec would only make things worse, and
//! what is loaded already keeps playing. So the climb waits until that runs out, and
//! [`Comeback`] decides when to leave the error card again.

use std::hash::{DefaultHasher, Hash, Hasher};

use crate::api::ApiErr;

/// Repairs per climb, whatever their kind.
const MAX_STEPS: u8 = 9;
/// Undisturbed playback after which the next fault starts at the bottom again.
const HEALTHY_AFTER_MS: f64 = 45_000.0;
/// Playback that neither moves nor buffers for this long is stuck.
const STALL_AFTER_MS: f64 = 20_000.0;
/// With this much data at hand nothing is left to wait for, so patience ends sooner.
const PLENTY_SECS: f64 = 6.0;
const FROZEN_AFTER_MS: f64 = 8_000.0;
/// A segment is asked for four times, which takes about three seconds. With less than this
/// loaded ahead, playback would stop before the next answer.
const SPARE_SECS: f64 = 5.0;
/// Pauses between attempts to go on streaming while the picture still moves.
const PATIENT_DELAYS_MS: [u32; 5] = [500, 2_500, 5_000, 10_000, 20_000];
/// How often McHub is asked whether playback can go on while the error card is shown.
pub const LOOK_AGAIN_MS: u32 = 20_000;
/// A gap between two one-second ticks that means the device slept.
pub const SLEPT_AFTER_MS: f64 = 15_000.0;

const NETWORK: u16 = 1;
const MEDIA: u16 = 3;
const BAD_HTTP_STATUS: u32 = 1001;
const QUOTA_EXCEEDED: u32 = 3017;
const VIDEO_ERROR: u32 = 3016;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// Requests fail or time out.
    Network,
    /// McHub answered, but could not get this stream from YouTube. Another one may still work.
    Upstream,
    /// The browser could not append or decode the media.
    Decode,
    /// Playback stands still for want of data and nobody reported why.
    Stall,
    /// Playback stands still although the data is there.
    Frozen,
    /// The stream addresses are no longer valid.
    Expired,
    /// This source can't be played at all (unusable manifest, no supported codec).
    Source,
}

impl Fault {
    /// Classifies a Shaka error. `status` is the HTTP status of a failed request, or the
    /// `MediaError` code of a [`VIDEO_ERROR`]. `answered`: the request was refused by McHub
    /// itself, not by a proxy in front of it. `worked`: see [`Self::from_media_error`].
    pub fn from_shaka(category: u16, code: u32, status: u16, answered: bool, worked: bool) -> Self {
        match (category, code) {
            (NETWORK, BAD_HTTP_STATUS) => match status {
                401 | 403 | 410 => Self::Expired,
                // Asked and refused: asking for the same again won't help.
                400 | 404 | 405 | 406 | 415 | 451 => Self::Source,
                _ if answered => Self::Upstream,
                _ => Self::Network,
            },
            (NETWORK, _) => Self::Network,
            (MEDIA, VIDEO_ERROR) => Self::from_media_error(status, worked),
            // Too much buffered, not broken media: loading again clears it.
            (MEDIA, QUOTA_EXCEEDED) => Self::Stall,
            (MEDIA, _) => Self::Decode,
            _ => Self::Source,
        }
    }

    /// Classifies a media element's `MediaError.code`. `worked`: this source has played before.
    pub fn from_media_error(code: u16, worked: bool) -> Self {
        match code {
            2 => Self::Network,
            // "Source not supported" also means that the address no longer answers.
            4 if worked => Self::Expired,
            4 => Self::Source,
            _ => Self::Decode,
        }
    }

    /// May be over without anybody doing anything about it.
    pub fn may_pass(self) -> bool {
        matches!(self, Self::Network | Self::Upstream | Self::Stall)
    }

    /// What the error card says when nothing helped.
    pub fn message(self) -> &'static str {
        match self {
            Self::Network => "McHub couldn't be reached. Check your connection and try again.",
            Self::Upstream => {
                "YouTube isn't delivering this stream right now. Try again in a minute."
            }
            Self::Decode => "This video couldn't be decoded on this device.",
            Self::Stall => "The stream stopped sending data.",
            Self::Frozen => "Playback got stuck on this device.",
            Self::Expired => "This stream keeps expiring. Try again in a minute.",
            Self::Source => "No playable stream was found for this video.",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Let the loaded stream continue where it stopped.
    Resume,
    /// Load the same source again at the current position.
    Reload,
    /// Ask the server for fresh stream addresses, then load.
    Refresh,
    /// Load again with the codec every device can decode.
    SafeCodec,
    NextSource,
    GiveUp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Repair {
    pub step: Step,
    pub delay_ms: u32,
}

/// What is possible right now.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Options {
    /// A stream is loaded; without one there is nothing to resume.
    pub loaded: bool,
    /// Seconds until playback runs out of loaded media. Endless while paused.
    pub ahead: f64,
    pub more_sources: bool,
    /// A more compatible codec than the current one exists.
    pub safer_codec: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Recovery {
    began: Option<Fault>,
    /// McHub has answered since the climb began, so whatever still fails isn't the connection.
    reached: bool,
    /// Playback goes on after the error card, where the whole climb has failed already.
    second: bool,
    patient: usize,
    steps: u8,
    resumes: u8,
    reloads: u8,
    refreshes: u8,
    codec_changed: bool,
    last_fault_ms: f64,
}

impl Recovery {
    /// The next repair for `fault`.
    pub fn next(&mut self, fault: Fault, options: Options, now_ms: f64) -> Repair {
        self.last_fault_ms = now_ms;
        self.began.get_or_insert(fault);
        let no_data = matches!(fault, Fault::Network | Fault::Upstream);
        if no_data && options.loaded && options.ahead > SPARE_SECS {
            // Nothing is missing yet, and anything but resuming would throw away what is loaded.
            let usual = PATIENT_DELAYS_MS[self.patient.min(PATIENT_DELAYS_MS.len() - 1)];
            self.patient += 1;
            let left_ms = (options.ahead - SPARE_SECS) * 1_000.0;
            return Repair {
                step: Step::Resume,
                delay_ms: f64::from(usual).min(left_ms).max(500.0) as u32,
            };
        }
        self.steps = self.steps.saturating_add(1);
        let step = if self.steps > MAX_STEPS {
            Step::GiveUp
        } else {
            self.pick(fault, options)
        };
        let delay_ms = match (step, fault) {
            (Step::Resume, Fault::Network | Fault::Upstream) => {
                [500, 2_500][usize::from(self.resumes.min(2) - 1)]
            }
            (Step::Reload, Fault::Network) => 1_500 * u32::from(self.reloads),
            (Step::Refresh, Fault::Network) => 4_000,
            // Brand-new addresses that are refused at once need a moment, not another request.
            (Step::Refresh, Fault::Expired) if self.refreshes > 1 => 2_000,
            _ => 0,
        };
        Repair { step, delay_ms }
    }

    fn pick(&mut self, fault: Fault, options: Options) -> Step {
        let max_resumes = match fault {
            Fault::Network | Fault::Upstream => 2,
            Fault::Stall => 1,
            _ => 0,
        };
        // Without a loaded stream a reload is the cheapest thing left.
        let max_reloads = match fault {
            Fault::Network if !options.loaded => 2,
            Fault::Upstream => u8::from(!options.loaded),
            Fault::Network | Fault::Stall | Fault::Frozen | Fault::Decode => 1,
            // It did play: a piece of a broadcast that is missing now may exist in a moment.
            Fault::Source if options.loaded => 1,
            Fault::Expired | Fault::Source => 0,
        };
        let max_refreshes = if fault == Fault::Expired { 2 } else { 1 };

        if self.second {
            return if options.loaded && self.resumes < max_resumes {
                self.resumes += 1;
                Step::Resume
            } else if fault == Fault::Expired && self.refreshes < max_refreshes {
                self.refreshes += 1;
                Step::Refresh
            } else {
                Step::GiveUp
            };
        }
        // Some decoders stop without a word, but a player may also just have got stuck once.
        let blame_codec = fault == Fault::Decode || (fault == Fault::Frozen && self.reloads > 0);
        if blame_codec && options.safer_codec && !self.codec_changed {
            self.codec_changed = true;
            return Step::SafeCodec;
        }
        if options.loaded && self.resumes < max_resumes {
            self.resumes += 1;
            return Step::Resume;
        }
        if self.reloads < max_reloads {
            self.reloads += 1;
            return Step::Reload;
        }
        // A source that can't be played won't get better with a new address, another one might.
        let refresh_first = match fault {
            Fault::Network | Fault::Stall | Fault::Expired => true,
            Fault::Upstream => options.loaded,
            Fault::Decode | Fault::Frozen | Fault::Source => false,
        };
        if refresh_first && self.refreshes < max_refreshes {
            self.refreshes += 1;
            return Step::Refresh;
        }
        // Every source comes from the same McHub. While it can't be reached, a plain file also
        // fails as if its address had expired.
        let unreachable = !self.reached
            && (fault == Fault::Network
                || (fault == Fault::Expired && self.began == Some(Fault::Network)));
        if options.more_sources && !unreachable {
            self.resumes = 0;
            self.reloads = 0;
            return Step::NextSource;
        }
        if self.refreshes < max_refreshes {
            self.refreshes += 1;
            return Step::Refresh;
        }
        Step::GiveUp
    }

    /// McHub answered a request.
    pub fn note_reached(&mut self) {
        self.reached = true;
        if self.began == Some(Fault::Network) {
            self.began = Some(Fault::Upstream);
        }
    }

    /// What broke first. Everything after it may be a consequence.
    pub fn began(&self) -> Option<Fault> {
        self.began
    }

    /// The error card goes away for another try. New addresses that were asked for before stay
    /// counted, so trying again and again never turns into a request to YouTube every time.
    pub fn come_back(&mut self, now_ms: f64) {
        *self = Self {
            second: true,
            refreshes: self.refreshes,
            codec_changed: self.codec_changed,
            last_fault_ms: now_ms,
            ..Self::default()
        };
    }

    /// Playback has been moving until `now_ms`: forgets old faults after a while. Returns
    /// whether it just did.
    pub fn note_healthy(&mut self, now_ms: f64) -> bool {
        let troubled = self.began.is_some() || self.second;
        let healthy = troubled && now_ms - self.last_fault_ms >= HEALTHY_AFTER_MS;
        if healthy {
            *self = Self {
                codec_changed: self.codec_changed,
                ..Self::default()
            };
        }
        healthy
    }
}

/// Decides, while the error card is shown for something that may pass, when to load again.
///
/// Looking costs one small request to McHub that never leads to one at YouTube. Loading may lead
/// to some, so it needs a reason, and it happens less often each time it didn't help.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Comeback {
    away: bool,
    tries: u32,
    /// Looks to let pass before the next load.
    sit_out: u32,
    /// The segments a broadcast listed at the last look.
    listed: Option<u64>,
}

impl Comeback {
    /// `answer` is a broadcast's manifest, or for anything else McHub's word that it is there.
    pub fn look(&mut self, answer: Result<&str, &ApiErr>, broadcast: bool) -> bool {
        let there = match answer {
            // Not the page of a proxy or of a hotel's Wi-Fi.
            Ok(text) if broadcast => text.contains("<MPD"),
            Ok(text) => text.trim_start().starts_with('{'),
            Err(err) => (400..500).contains(&err.status),
        };
        if !there {
            *self = Self {
                away: true,
                ..Self::default()
            };
            return false;
        }
        let back = std::mem::take(&mut self.away);
        let news = match answer {
            Ok(manifest) if broadcast => {
                let now = listed_segments(manifest);
                let before = self.listed.replace(now);
                before.is_some_and(|before| before != now)
            }
            _ => true,
        };
        if back {
            self.tries = 0;
            self.sit_out = 0;
        } else if !news {
            return false;
        } else if self.sit_out > 0 {
            self.sit_out -= 1;
            return false;
        }
        self.tries += 1;
        self.sit_out = (1 << self.tries.min(3)) - 1;
        true
    }

    /// Somebody came back to the page: the next look counts, however many failed.
    pub fn hurry(&mut self) {
        self.sit_out = 0;
    }
}

/// Tells manifests apart by what they list. Everything outside the period only says what time
/// it is, except that the broadcast is over.
fn listed_segments(manifest: &str) -> u64 {
    let period = manifest
        .split_once("<Period")
        .map_or(manifest, |(_, rest)| rest);
    let period = period.split("</Period>").next().unwrap_or(period);
    let mut hasher = DefaultHasher::new();
    (period, is_over(manifest)).hash(&mut hasher);
    hasher.finish()
}

/// Whether a manifest is that of a recording: the broadcast has ended.
pub fn is_over(manifest: &str) -> bool {
    manifest.contains(r#"type="static""#)
}

/// Notices playback that stands still for too long.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StallWatch {
    /// End of the buffer, and since when nothing has happened.
    mark: Option<(f64, f64)>,
}

impl StallWatch {
    /// Playback moves, was paused, or started afresh.
    pub fn reset(&mut self) {
        self.mark = None;
    }

    /// Call about once a second while playback should be running and isn't.
    pub fn stuck(&mut self, position: f64, buffered_end: f64, now_ms: f64) -> Option<Fault> {
        let (end, since) = *self.mark.get_or_insert((buffered_end, now_ms));
        let plenty = buffered_end - position >= PLENTY_SECS;
        if !plenty && (buffered_end - end).abs() > 0.05 {
            // Data still trickles in: slow, not stuck.
            self.mark = Some((buffered_end, now_ms));
            return None;
        }
        let (patience, fault) = if plenty {
            (FROZEN_AFTER_MS, Fault::Frozen)
        } else {
            (STALL_AFTER_MS, Fault::Stall)
        };
        if now_ms - since < patience {
            return None;
        }
        self.mark = None;
        Some(fault)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOADED: Options = Options {
        loaded: true,
        ahead: 0.0,
        more_sources: true,
        safer_codec: true,
    };

    /// Climbs with the same fault until it gives up, moving on through `sources` sources.
    fn climb(fault: Fault, mut options: Options, sources: usize) -> Vec<Step> {
        let mut recovery = Recovery::default();
        let mut left = sources;
        let mut steps = Vec::new();
        for n in 0..50 {
            options.more_sources = left > 0;
            let step = recovery.next(fault, options, f64::from(n) * 1_000.0).step;
            steps.push(step);
            match step {
                Step::GiveUp => return steps,
                Step::NextSource => left -= 1,
                _ => {}
            }
        }
        panic!("the ladder never ended: {steps:?}");
    }

    #[test]
    fn network_faults_climb_from_cheap_to_expensive() {
        assert_eq!(
            climb(Fault::Network, LOADED, 1),
            [
                Step::Resume,
                Step::Resume,
                Step::Reload,
                Step::Refresh,
                Step::GiveUp,
            ],
            "another source would fail in the same way"
        );
        assert_eq!(
            climb(Fault::Stall, LOADED, 1),
            [
                Step::Resume,
                Step::Reload,
                Step::Refresh,
                Step::NextSource,
                Step::Resume,
                Step::Reload,
                Step::GiveUp,
            ]
        );
    }

    #[test]
    fn a_source_mchub_cannot_get_leads_to_the_next_one() {
        let opening = Options {
            loaded: false,
            ..LOADED
        };
        assert_eq!(
            climb(Fault::Upstream, opening, 1),
            [
                Step::Reload,
                Step::NextSource,
                Step::Reload,
                Step::Refresh,
                Step::GiveUp,
            ]
        );
        // While it plays, new addresses are worth more than a stream of another kind.
        let mut recovery = Recovery::default();
        let mut next = |options| recovery.next(Fault::Upstream, options, 0.0).step;
        assert_eq!(next(LOADED), Step::Resume);
        assert_eq!(next(LOADED), Step::Resume);
        assert_eq!(next(LOADED), Step::Refresh);
        assert_eq!(next(opening), Step::Reload);
        assert_eq!(next(opening), Step::NextSource);
    }

    #[test]
    fn it_is_not_the_connection_once_mchub_has_answered() {
        // A proxy may replace McHub's answers with an error page of its own.
        let opening = Options {
            loaded: false,
            ..LOADED
        };
        let mut recovery = Recovery::default();
        let next = |recovery: &mut Recovery| recovery.next(Fault::Network, opening, 0.0).step;
        assert_eq!(next(&mut recovery), Step::Reload);
        assert_eq!(next(&mut recovery), Step::Reload);
        assert_eq!(next(&mut recovery), Step::Refresh);
        recovery.note_reached();
        assert_eq!(next(&mut recovery), Step::NextSource);
        assert_eq!(recovery.began(), Some(Fault::Upstream));
    }

    #[test]
    fn what_is_loaded_plays_on_while_the_connection_is_gone() {
        let mut recovery = Recovery::default();
        let mut ahead = 60.0;
        let mut now = 0.0;
        let mut attempts = 0;
        while ahead > SPARE_SECS {
            let options = Options { ahead, ..LOADED };
            let repair = recovery.next(Fault::Network, options, now);
            assert_eq!(repair.step, Step::Resume, "{ahead} s are still loaded");
            // The pause, and the time until the attempt has failed.
            let secs = f64::from(repair.delay_ms) / 1_000.0;
            assert!(
                ahead - secs >= SPARE_SECS - 0.51,
                "tried too late: {repair:?}"
            );
            ahead -= secs + 3.0;
            now += (secs + 3.0) * 1_000.0;
            attempts += 1;
        }
        assert!(attempts <= 10, "{attempts} attempts in a minute");
        let options = Options { ahead, ..LOADED };
        assert_eq!(
            recovery.next(Fault::Network, options, now),
            Repair {
                step: Step::Resume,
                delay_ms: 500
            },
            "only now does the climb begin"
        );
    }

    #[test]
    fn a_paused_video_is_left_as_it_is() {
        let mut recovery = Recovery::default();
        let paused = Options {
            ahead: f64::INFINITY,
            ..LOADED
        };
        for n in 0..200 {
            let repair = recovery.next(Fault::Network, paused, f64::from(n) * 20_000.0);
            assert_eq!(repair.step, Step::Resume);
            assert!(n < 4 || repair.delay_ms == 20_000);
        }
    }

    #[test]
    fn a_broken_stream_is_not_waited_out() {
        let options = Options {
            ahead: 60.0,
            ..LOADED
        };
        assert_eq!(climb(Fault::Decode, options, 0)[0], Step::SafeCodec);
        assert_eq!(climb(Fault::Expired, options, 0)[0], Step::Refresh);
    }

    #[test]
    fn the_first_fault_is_the_one_to_report() {
        let mut recovery = Recovery::default();
        let gone = Options {
            loaded: false,
            ..LOADED
        };
        assert_eq!(recovery.began(), None);
        recovery.next(Fault::Network, LOADED, 0.0);
        // A plain file whose server is away fails like one whose address expired.
        for n in 1..=4 {
            let step = recovery.next(Fault::Expired, gone, f64::from(n)).step;
            assert_ne!(step, Step::NextSource);
        }
        assert_eq!(recovery.next(Fault::Expired, gone, 5.0).step, Step::GiveUp);
        assert_eq!(recovery.began(), Some(Fault::Network));
        assert!(recovery.note_healthy(60_000.0));
        assert_eq!(recovery.began(), None);
    }

    #[test]
    fn coming_back_from_the_card_asks_for_no_new_addresses() {
        let mut recovery = Recovery::default();
        while recovery.next(Fault::Stall, LOADED, 0.0).step != Step::GiveUp {}
        for n in 1..20 {
            let now = f64::from(n) * 30_000.0;
            recovery.come_back(now);
            assert_eq!(recovery.next(Fault::Stall, LOADED, now).step, Step::Resume);
            assert_eq!(recovery.next(Fault::Stall, LOADED, now).step, Step::GiveUp);
            recovery.come_back(now);
            let gone = Options {
                loaded: false,
                ..LOADED
            };
            assert_eq!(recovery.next(Fault::Network, gone, now).step, Step::GiveUp);
        }
        // Addresses do expire while the card is shown. That is worth one more request, not many.
        recovery.come_back(0.0);
        assert_eq!(
            recovery.next(Fault::Expired, LOADED, 0.0).step,
            Step::Refresh
        );
        recovery.come_back(0.0);
        assert_eq!(
            recovery.next(Fault::Expired, LOADED, 0.0).step,
            Step::GiveUp
        );
        assert!(!recovery.note_healthy(20_000.0));
        assert!(recovery.note_healthy(45_000.0));
        assert_eq!(climb(Fault::Network, LOADED, 0).len(), 5);
    }

    #[test]
    fn every_climb_ends() {
        for fault in [
            Fault::Network,
            Fault::Upstream,
            Fault::Decode,
            Fault::Stall,
            Fault::Frozen,
            Fault::Expired,
            Fault::Source,
        ] {
            for loaded in [true, false] {
                let steps = climb(fault, Options { loaded, ..LOADED }, 3);
                assert!(steps.len() <= usize::from(MAX_STEPS) + 1, "{fault:?}");
            }
        }
    }

    #[test]
    fn decode_faults_change_the_codec_first_and_only_once() {
        assert_eq!(
            climb(Fault::Decode, LOADED, 1),
            [
                Step::SafeCodec,
                Step::Reload,
                Step::NextSource,
                Step::Reload,
                Step::Refresh,
                Step::GiveUp,
            ]
        );
        let h264 = Options {
            safer_codec: false,
            ..LOADED
        };
        assert_eq!(climb(Fault::Decode, h264, 0)[0], Step::Reload);
    }

    #[test]
    fn a_source_that_cannot_play_is_left_at_once() {
        let nothing_loaded = Options {
            loaded: false,
            ..LOADED
        };
        assert_eq!(
            climb(Fault::Source, nothing_loaded, 2),
            [
                Step::NextSource,
                Step::NextSource,
                Step::Refresh,
                Step::GiveUp
            ]
        );
        assert_eq!(climb(Fault::Source, LOADED, 2)[0], Step::Reload);
    }

    #[test]
    fn expired_addresses_are_renewed_before_anything_else() {
        assert_eq!(climb(Fault::Expired, LOADED, 0)[0], Step::Refresh);
        assert_eq!(
            Fault::from_shaka(1, 1001, 410, true, true),
            Fault::Expired,
            "the server says the token is gone"
        );
    }

    #[test]
    fn addresses_that_keep_expiring_end_at_another_source() {
        let mut recovery = Recovery::default();
        let steps: Vec<_> = (0..3)
            .map(|n| recovery.next(Fault::Expired, LOADED, f64::from(n) * 100.0))
            .map(|r| (r.step, r.delay_ms))
            .collect();
        assert_eq!(
            steps,
            [
                (Step::Refresh, 0),
                (Step::Refresh, 2_000),
                (Step::NextSource, 0)
            ]
        );
    }

    #[test]
    fn nothing_loaded_means_nothing_to_resume() {
        let mut recovery = Recovery::default();
        let options = Options {
            loaded: false,
            ..LOADED
        };
        assert_eq!(
            recovery.next(Fault::Network, options, 0.0),
            Repair {
                step: Step::Reload,
                delay_ms: 1_500
            }
        );
    }

    #[test]
    fn quiet_playback_resets_the_ladder_but_keeps_the_codec() {
        let mut recovery = Recovery::default();
        assert_eq!(
            recovery.next(Fault::Decode, LOADED, 0.0).step,
            Step::SafeCodec
        );
        assert_eq!(
            recovery.next(Fault::Network, LOADED, 1_000.0).step,
            Step::Resume
        );
        assert!(!recovery.note_healthy(20_000.0));
        assert_eq!(
            recovery.next(Fault::Network, LOADED, 20_000.0),
            Repair {
                step: Step::Resume,
                delay_ms: 2_500
            },
            "twenty seconds are not enough"
        );
        assert!(recovery.note_healthy(70_000.0));
        assert_eq!(
            recovery.next(Fault::Network, LOADED, 70_000.0),
            Repair {
                step: Step::Resume,
                delay_ms: 500
            }
        );
        assert_eq!(
            recovery.next(Fault::Decode, LOADED, 71_000.0).step,
            Step::Reload,
            "the codec was already changed for this video"
        );
    }

    #[test]
    fn shaka_errors_are_classified() {
        let fault = |category, code, status| Fault::from_shaka(category, code, status, false, true);
        let answered = |status| Fault::from_shaka(1, 1001, status, true, true);
        assert_eq!(answered(502), Fault::Upstream);
        assert_eq!(answered(429), Fault::Upstream);
        assert_eq!(answered(404), Fault::Source);
        assert_eq!(fault(1, 1002, 0), Fault::Network);
        assert_eq!(fault(1, 1003, 0), Fault::Network);
        assert_eq!(fault(1, 1001, 503), Fault::Network);
        assert_eq!(fault(1, 1001, 404), Fault::Source);
        assert_eq!(fault(1, 1001, 403), Fault::Expired);
        assert_eq!(fault(3, 3014, 0), Fault::Decode);
        assert_eq!(fault(3, 3016, 3), Fault::Decode);
        assert_eq!(fault(3, 3016, 2), Fault::Network);
        assert_eq!(fault(3, 3017, 0), Fault::Stall);
        assert_eq!(fault(3, 3018, 0), Fault::Decode);
        assert_eq!(fault(4, 4032, 0), Fault::Source);
    }

    #[test]
    fn an_address_the_browser_refuses_expired_only_if_it_ever_played() {
        for (worked, fault) in [(true, Fault::Expired), (false, Fault::Source)] {
            assert_eq!(Fault::from_media_error(4, worked), fault);
            assert_eq!(Fault::from_shaka(3, 3016, 4, false, worked), fault);
            assert_eq!(Fault::from_media_error(2, worked), Fault::Network);
            assert_eq!(Fault::from_media_error(3, worked), Fault::Decode);
        }
        let nothing_loaded = Options {
            loaded: false,
            ..LOADED
        };
        assert_eq!(
            climb(Fault::from_media_error(4, false), nothing_loaded, 1)[0],
            Step::NextSource,
            "no new address makes a browser play what it can't"
        );
    }

    fn err(status: u16, code: &str) -> ApiErr {
        ApiErr {
            status,
            code: code.into(),
            message: "m".into(),
        }
    }

    const HERE: Result<&str, &ApiErr> = Ok(r#"{"status":"ok"}"#);

    #[test]
    fn playback_goes_on_as_soon_as_mchub_is_back() {
        let (gone, proxy) = (err(0, "network_error"), err(502, "http_502"));
        let mut comeback = Comeback::default();
        for _ in 0..30 {
            assert!(!comeback.look(Err(&gone), false));
            assert!(!comeback.look(Err(&proxy), false));
            assert!(!comeback.look(Ok("<html>Please sign in</html>"), false));
        }
        assert!(comeback.look(HERE, false));
        assert!(!comeback.look(HERE, false), "that didn't help");
        assert!(!comeback.look(Err(&gone), false));
        assert!(comeback.look(HERE, false), "away and back once more");
    }

    #[test]
    fn loading_that_does_not_help_becomes_rare() {
        let mut comeback = Comeback::default();
        let loads: Vec<_> = (0..60).filter(|_| comeback.look(HERE, false)).collect();
        // 20 minutes of looking every 20 seconds.
        assert_eq!(loads, [0, 2, 6, 14, 22, 30, 38, 46, 54]);
        assert!(!comeback.look(HERE, false));
        comeback.hurry();
        assert!(comeback.look(HERE, false), "the viewer looks again too");
    }

    fn manifest(now: u32, first: u32, count: u32) -> String {
        format!(
            r#"<MPD type="dynamic" publishTime="{now}"><Period id="0" start="PT0S"><SegmentTemplate startNumber="{first}"><SegmentTimeline><S t="{first}000" d="5000" r="{count}"/></SegmentTimeline></SegmentTemplate></Period><UTCTiming value="{now}"/></MPD>"#
        )
    }

    #[test]
    fn a_silent_broadcast_is_loaded_again_once_it_goes_on() {
        let mut comeback = Comeback::default();
        for now in 0..30 {
            assert!(!comeback.look(Ok(&manifest(now, 100, 50)), true), "{now}");
        }
        assert!(comeback.look(Ok(&manifest(31, 104, 50)), true));
        // Over: what is left is a recording.
        let mut comeback = Comeback::default();
        assert!(!comeback.look(Ok(&manifest(0, 100, 50)), true));
        let ended = manifest(1, 100, 50).replace("dynamic", "static");
        assert!(is_over(&ended) && !is_over(&manifest(1, 100, 50)));
        assert!(comeback.look(Ok(&ended), true));
        // Gone for good, or in need of a new address: only a load can tell.
        assert!(Comeback::default().look(Err(&err(410, "tube_reextract")), true));
        assert!(!Comeback::default().look(Err(&err(503, "unavailable")), true));
    }

    #[test]
    fn a_frozen_player_is_loaded_again_before_the_codec_is_blamed() {
        assert_eq!(
            climb(Fault::Frozen, LOADED, 1)[..3],
            [Step::Reload, Step::SafeCodec, Step::NextSource]
        );
    }

    #[test]
    fn a_stall_needs_a_buffer_that_no_longer_grows() {
        let mut watch = StallWatch::default();
        assert_eq!(watch.stuck(10.0, 12.0, 0.0), None);
        assert_eq!(watch.stuck(10.0, 12.0, 19_000.0), None);
        assert_eq!(watch.stuck(10.0, 13.0, 21_000.0), None, "data trickles in");
        assert_eq!(watch.stuck(10.0, 13.0, 40_000.0), None);
        assert_eq!(watch.stuck(10.0, 13.0, 41_000.0), Some(Fault::Stall));
        assert_eq!(watch.stuck(10.0, 13.0, 42_000.0), None, "reported once");
        watch.reset();
        assert_eq!(watch.stuck(10.0, 13.0, 99_000.0), None);
    }

    #[test]
    fn standing_still_on_plenty_of_data_is_noticed_sooner() {
        let mut watch = StallWatch::default();
        // The buffer of a broadcast keeps growing, and Shaka nudges the playhead every second.
        let at = |n: f64| (9_155.1 + n / 10.0, 9_176.0 + n, n * 1_000.0);
        for n in 0..8 {
            let (position, end, now) = at(f64::from(n));
            assert_eq!(watch.stuck(position, end, now), None, "second {n}");
        }
        let (position, end, now) = at(8.0);
        assert_eq!(watch.stuck(position, end, now), Some(Fault::Frozen));
    }
}
