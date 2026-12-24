//! Clock maths for broadcasts: the rewindable window, how far behind the edge the viewer is and
//! how fast to play. Pure, so every rule is testable on the host.
//!
//! All times are seconds on the player's media timeline. Its zero is arbitrary for a broadcast,
//! so nothing here may ever be shown or stored as "position in the video".

use mchub_models::TubeLiveInfo;

/// Without word from the server, a window this long means the viewer may rewind.
const GUESSED_DVR_SECS: f64 = 60.0;
/// A broadcast that just started has almost nothing to rewind to yet.
const SHORTEST_BAR_SECS: f64 = 15.0;
/// Segment length to assume when nobody told us.
const USUAL_SEGMENT_SECS: f64 = 5.0;
/// Playback rate while closing a gap: too small a change to hear.
pub const CATCH_UP_RATE: f64 = 1.05;
/// Media that must stay buffered while playing faster than the broadcast.
const CATCH_UP_BUFFER_SECS: f64 = 4.0;

/// What the player reports about the stream it is playing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LiveReading {
    /// Oldest and newest position the viewer can seek to.
    pub start: f64,
    pub end: f64,
    /// Still growing. `false` once the broadcast ended and only its recording is left.
    pub on_air: bool,
    /// How far from `end` the player itself chooses to sit. Zero for Shaka, whose window
    /// already ends at the playable edge; about three segments for the browser's own HLS.
    pub hold_back: f64,
}

/// The broadcast clock the controls are drawn from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LiveView {
    pub start: f64,
    pub end: f64,
    /// The playhead when this was measured: kept with the window so both move together.
    pub position: f64,
    pub hold_back: f64,
    pub segment_secs: f64,
    pub on_air: bool,
    /// The viewer may rewind, so there is a seek bar.
    pub dvr: bool,
    /// Playing the newest there is.
    pub at_edge: bool,
}

/// Is this bundle a broadcast that is running right now?
pub fn is_on_air(is_live: bool, info: Option<&TubeLiveInfo>) -> bool {
    info.map_or(is_live, |i| i.on_air)
}

impl LiveView {
    /// `following`: the viewer has not moved away from the edge on purpose.
    pub fn observe(
        reading: LiveReading,
        info: Option<&TubeLiveInfo>,
        position: f64,
        following: bool,
        previous: Option<&LiveView>,
    ) -> Option<Self> {
        if !(reading.start.is_finite() && reading.end.is_finite() && position.is_finite())
            || reading.end <= reading.start
        {
            return None;
        }
        let segment_secs = info
            .map(|i| i.segment_secs)
            .filter(|s| s.is_finite() && *s > 0.0)
            .unwrap_or(USUAL_SEGMENT_SECS);
        let span = reading.end - reading.start;
        let dvr = match info {
            _ if !reading.on_air => true,
            Some(i) => i.dvr && span >= SHORTEST_BAR_SECS,
            None => span >= GUESSED_DVR_SECS,
        };
        let mut view = Self {
            start: reading.start,
            end: reading.end,
            position,
            hold_back: reading.hold_back.max(0.0),
            segment_secs,
            on_air: reading.on_air,
            dvr,
            at_edge: false,
        };
        // Leaving takes a little more than arriving, so the button does not flicker.
        let slack = match previous {
            Some(p) if p.at_edge => 4.0,
            _ => 0.0,
        };
        view.at_edge = reading.on_air
            && (!dvr || view.behind() <= view.hold_back + view.edge_width(following) + slack);
        Some(view)
    }

    /// Drift that still counts as live. Generous for someone who never left the edge (segments
    /// arrive in steps), tight for someone who rewound a few seconds and wants to stay there.
    fn edge_width(&self, following: bool) -> f64 {
        if following {
            (2.0 * self.segment_secs + 2.0).clamp(6.0, 20.0)
        } else {
            (self.segment_secs * 0.5).clamp(1.5, 4.0)
        }
    }

    pub fn span(&self) -> f64 {
        self.end - self.start
    }

    /// Position counted from the start of the window. Once a broadcast is over, that is what a
    /// player outside this page, which only knows a length, can work with.
    pub fn elapsed(&self, secs: f64) -> f64 {
        (secs - self.start).clamp(0.0, self.span())
    }

    /// Seconds between the playhead and the newest position.
    pub fn behind(&self) -> f64 {
        (self.end - self.position).max(0.0)
    }

    /// Where "go to live" lands.
    pub fn edge(&self) -> f64 {
        (self.end - self.hold_back).max(self.start)
    }

    /// Position on the bar, `0.0..=1.0`.
    pub fn fraction(&self, secs: f64) -> f64 {
        ((secs - self.start) / self.span()).clamp(0.0, 1.0)
    }

    pub fn time_at(&self, fraction: f64) -> f64 {
        self.start + self.span() * fraction.clamp(0.0, 1.0)
    }

    /// Keeps a seek inside the window. While on air the newest reachable point is the edge.
    pub fn clamp_seek(&self, secs: f64) -> f64 {
        let newest = if self.on_air {
            self.edge()
        } else {
            (self.end - 0.25).max(self.start)
        };
        if secs.is_finite() {
            secs.clamp(self.start, newest)
        } else {
            newest
        }
    }

    /// Would a seek to `secs` put the viewer back on the edge?
    pub fn reaches_edge(&self, secs: f64) -> bool {
        self.on_air && secs >= self.edge() - self.edge_width(false)
    }

    /// The playhead dropped out of the window (long pause, sleep).
    pub fn fell_out(&self) -> bool {
        self.on_air && self.position < self.start - 1.0
    }
}

/// How the clock reads at `secs`: `-12:34` behind the edge, or elapsed time once it ended.
pub fn clock_text(view: &LiveView, secs: f64, fmt: impl Fn(f64) -> String) -> String {
    if view.on_air {
        let behind = (view.end - secs).max(0.0);
        if behind < 1.0 {
            "Live".to_string()
        } else {
            format!("-{}", fmt(behind))
        }
    } else {
        fmt(secs - view.start)
    }
}

/// Should playback run slightly faster to close a gap that a stall opened? `active` is the
/// current answer: it starts late and stops close to the edge, so it does not flip back and
/// forth.
pub fn catch_up(view: &LiveView, following: bool, buffered_ahead: f64, active: bool) -> bool {
    if !view.on_air || !following || view.hold_back > 0.0 || buffered_ahead < CATCH_UP_BUFFER_SECS {
        return false;
    }
    let behind = view.behind();
    if active {
        behind > (view.segment_secs * 0.3).max(1.0)
    } else {
        behind > view.segment_secs + 3.0
    }
}

/// The rate to play at: the viewer's choice, except that nothing can be played faster than it
/// is broadcast.
pub fn effective_rate(chosen: f64, view: Option<&LiveView>, catching_up: bool) -> f64 {
    match view {
        Some(v) if v.on_air && v.at_edge => {
            if catching_up && (chosen - 1.0).abs() < 0.001 {
                CATCH_UP_RATE
            } else {
                chosen.min(1.0)
            }
        }
        Some(v) if v.on_air && catching_up && (chosen - 1.0).abs() < 0.001 => CATCH_UP_RATE,
        _ => chosen,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(dvr: bool, segment_secs: f64) -> TubeLiveInfo {
        TubeLiveInfo {
            on_air: true,
            dvr,
            window_secs: 3_600.0,
            segment_secs,
            latency_secs: 15.0,
            started_at: None,
        }
    }

    fn reading(start: f64, end: f64) -> LiveReading {
        LiveReading {
            start,
            end,
            on_air: true,
            hold_back: 0.0,
        }
    }

    fn view(position: f64, following: bool) -> LiveView {
        LiveView::observe(
            reading(1_000.0, 4_600.0),
            Some(&info(true, 5.0)),
            position,
            following,
            None,
        )
        .expect("a valid window")
    }

    fn fmt(secs: f64) -> String {
        crate::tube::state::fmt_clock(secs)
    }

    #[test]
    fn window_positions_map_to_the_bar_and_back() {
        let v = view(2_800.0, false);
        assert_eq!(v.span(), 3_600.0);
        assert!((v.fraction(2_800.0) - 0.5).abs() < 1e-9);
        assert_eq!(v.fraction(0.0), 0.0);
        assert_eq!(v.fraction(9_999.0), 1.0);
        assert_eq!(v.time_at(0.5), 2_800.0);
        assert_eq!(v.time_at(7.0), 4_600.0);
        assert_eq!(v.clamp_seek(10.0), 1_000.0);
        assert_eq!(v.clamp_seek(1e9), 4_600.0);
        assert_eq!(v.clamp_seek(f64::NAN), 4_600.0);
    }

    #[test]
    fn a_recording_is_counted_from_its_first_moment() {
        let v = view(2_800.0, false);
        assert_eq!(v.elapsed(2_800.0), 1_800.0);
        assert_eq!(v.start + v.elapsed(2_800.0), 2_800.0, "and back");
        assert_eq!(v.elapsed(0.0), 0.0);
        assert_eq!(v.elapsed(9_999.0), v.span());
    }

    #[test]
    fn the_edge_is_wide_for_followers_and_tight_after_a_rewind() {
        // 10 s behind: drift for someone who never left, a deliberate rewind for someone who did.
        assert!(view(4_590.0, true).at_edge);
        assert!(!view(4_590.0, false).at_edge);
        assert!(view(4_599.0, false).at_edge);
        assert!(!view(4_500.0, true).at_edge);
    }

    #[test]
    fn leaving_the_edge_takes_more_than_reaching_it() {
        let at = |position: f64, previous: Option<&LiveView>| {
            LiveView::observe(
                reading(1_000.0, 4_600.0),
                Some(&info(true, 5.0)),
                position,
                true,
                previous,
            )
            .unwrap()
        };
        let on_edge = at(4_595.0, None);
        assert!(on_edge.at_edge);
        assert!(at(4_586.0, Some(&on_edge)).at_edge);
        assert!(!at(4_586.0, None).at_edge);
        assert!(!at(4_580.0, Some(&on_edge)).at_edge);
    }

    #[test]
    fn rewinding_follows_the_server_and_falls_back_to_the_window() {
        let observe = |start, end, info: Option<&TubeLiveInfo>| {
            LiveView::observe(reading(start, end), info, end, true, None).unwrap()
        };
        assert!(observe(0.0, 3_600.0, Some(&info(true, 5.0))).dvr);
        assert!(!observe(0.0, 3_600.0, Some(&info(false, 5.0))).dvr);
        // Just started: a bar over eight seconds helps nobody.
        assert!(!observe(0.0, 8.0, Some(&info(true, 5.0))).dvr);
        assert!(observe(0.0, 3_600.0, None).dvr);
        assert!(!observe(0.0, 30.0, None).dvr);
        // No rewinding means always live, whatever the numbers say.
        let no_dvr = LiveView::observe(
            reading(0.0, 30.0),
            Some(&info(false, 5.0)),
            2.0,
            false,
            None,
        );
        assert!(no_dvr.unwrap().at_edge);
    }

    #[test]
    fn unusable_readings_are_refused() {
        for (start, end, position) in [
            (0.0, 0.0, 0.0),
            (10.0, 5.0, 7.0),
            (f64::NAN, 5.0, 1.0),
            (0.0, f64::INFINITY, 1.0),
            (0.0, 100.0, f64::NAN),
        ] {
            assert_eq!(
                LiveView::observe(reading(start, end), None, position, true, None),
                None
            );
        }
    }

    #[test]
    fn an_ended_broadcast_is_an_ordinary_recording() {
        let ended = LiveView::observe(
            LiveReading {
                on_air: false,
                ..reading(1_000.0, 4_600.0)
            },
            Some(&info(false, 5.0)),
            4_600.0,
            true,
            None,
        )
        .unwrap();
        assert!(ended.dvr, "the recording can be seeked even without DVR");
        assert!(!ended.at_edge);
        assert!(!ended.fell_out());
        assert_eq!(clock_text(&ended, 1_065.0, fmt), "1:05");
        assert_eq!(effective_rate(2.0, Some(&ended), false), 2.0);
        assert_eq!(ended.clamp_seek(9_999.0), 4_599.75);
    }

    #[test]
    fn the_clock_reads_behind_live() {
        let v = view(3_845.0, false);
        assert_eq!(clock_text(&v, v.position, fmt), "-12:35");
        assert_eq!(clock_text(&v, 4_600.0, fmt), "Live");
        assert_eq!(clock_text(&v, 1_000.0, fmt), "-1:00:00");
    }

    #[test]
    fn native_hls_sits_behind_its_window_and_still_counts_as_live() {
        let native = LiveReading {
            hold_back: 15.0,
            ..reading(0.0, 600.0)
        };
        let v = LiveView::observe(native, Some(&info(true, 5.0)), 583.0, true, None).unwrap();
        assert!(v.at_edge);
        assert_eq!(v.edge(), 585.0);
        assert_eq!(v.clamp_seek(600.0), 585.0);
        assert!(v.reaches_edge(584.0));
        assert!(!v.reaches_edge(560.0));
        assert!(
            !catch_up(&v, true, 30.0, false),
            "the browser does that itself"
        );
    }

    #[test]
    fn catching_up_is_gentle_and_only_for_followers() {
        let v = view(4_590.0, true);
        assert!(catch_up(&v, true, 12.0, false));
        assert!(!catch_up(&v, false, 12.0, false), "a rewind is respected");
        assert!(!catch_up(&v, true, 2.0, false), "too little buffered");
        // Starts at more than a segment of drift, stops close to the edge.
        assert!(!catch_up(&view(4_594.0, true), true, 12.0, false));
        assert!(catch_up(&view(4_594.0, true), true, 12.0, true));
        assert!(!catch_up(&view(4_599.0, true), true, 12.0, true));
    }

    #[test]
    fn nothing_plays_faster_than_it_is_broadcast() {
        let edge = view(4_599.0, true);
        let behind = view(2_000.0, false);
        assert_eq!(effective_rate(2.0, Some(&edge), false), 1.0);
        assert_eq!(effective_rate(0.5, Some(&edge), false), 0.5);
        assert_eq!(effective_rate(1.0, Some(&edge), true), CATCH_UP_RATE);
        assert_eq!(effective_rate(0.75, Some(&edge), true), 0.75);
        assert_eq!(effective_rate(2.0, Some(&behind), false), 2.0);
        assert_eq!(effective_rate(1.5, None, false), 1.5);
    }

    #[test]
    fn a_long_pause_drops_out_of_the_window() {
        assert!(view(900.0, false).fell_out());
        assert!(!view(1_000.0, false).fell_out());
        assert!(view(4_597.0, false).reaches_edge(4_598.0));
    }

    #[test]
    fn the_servers_word_on_air_wins() {
        assert!(is_on_air(true, None));
        assert!(!is_on_air(false, None));
        assert!(is_on_air(false, Some(&info(true, 5.0))));
        let ended = TubeLiveInfo {
            on_air: false,
            ..info(true, 5.0)
        };
        assert!(!is_on_air(true, Some(&ended)));
    }
}
