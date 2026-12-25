//! Pure SponsorBlock decision engine for the native YouTube dock.
//!
//! The UI owns the timers and the `<video>` element; this module only answers "what should
//! happen at time `t`?" so it stays deterministic and host-testable:
//!
//! - auto-skip (with chained adjacent segments), manual skip prompts, mute ranges,
//! - precise timer arming (`next_arm_delay_ms`) scaled by playback rate,
//! - manual-seek suppression (never auto-skip a segment the user just seeked into),
//! - session "Undo" (`mark_unskipped`), and mute prior-state restoration,
//! - SSAI downgrade (`AutoSkip` -> `ManualPrompt` when server-side ads shift timestamps),
//! - `poi_highlight` / full-video labels and seekbar marker geometry.

use std::collections::HashSet;

use mchub_models::{SponsorAction, SponsorSegment, TubeSponsorBlockPrefs};

/// Category used by point-of-interest ("jump to highlight") segments.
pub const POI_CATEGORY: &str = "poi_highlight";
/// A timer may fire a hair before `start` because of `currentTime` granularity.
pub const START_TOLERANCE_SECS: f64 = 0.03;
/// Landing within this distance of `end` counts as "past the segment" (avoids skip loops).
pub const END_TOLERANCE_SECS: f64 = 0.05;
/// Auto-skip segments separated by at most this gap are skipped in one jump.
pub const CHAIN_GAP_SECS: f64 = 0.2;

/// Human label for a SponsorBlock category (seekbar tooltips, prompts, toasts).
pub fn category_label(category: &str) -> &'static str {
    match category {
        "sponsor" => "Sponsor",
        "selfpromo" => "Self-promotion",
        "interaction" => "Interaction reminder",
        "intro" => "Intro",
        "outro" => "Endcards/Credits",
        "preview" => "Preview/Recap",
        "music_offtopic" => "Non-music section",
        "filler" => "Filler tangent",
        "poi_highlight" => "Highlight",
        "exclusive_access" => "Exclusive access",
        "chapter" => "Chapter",
        _ => "Segment",
    }
}

/// What the UI should do right now. Fields are independent; `skip_to` wins over `active_prompt`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SponsorDecision {
    /// Seek to `.0` now; `.1` is the first skipped segment (for the Undo toast).
    pub skip_to: Option<(f64, SponsorSegment)>,
    /// Show a "Skip {category}" button for this segment.
    pub active_prompt: Option<SponsorSegment>,
    /// `Some(true)` = mute now, `Some(prior)` = restore the pre-segment mute state.
    pub should_mute: Option<bool>,
    /// Arm a one-shot timer and call `evaluate_at` again after this many ms.
    pub next_arm_delay_ms: Option<u32>,
    /// The best `poi_highlight` point (for a "Jump to highlight" action).
    pub highlight: Option<SponsorSegment>,
    /// Whole-video labels (`action_type == "full"`), e.g. "Sponsored video".
    pub full_labels: Vec<SponsorSegment>,
}

/// A flat seekbar range (`width_pct == 0` for highlight points).
#[derive(Clone, Debug, PartialEq)]
pub struct SeekbarMarker {
    pub uuid: String,
    pub category: String,
    pub left_pct: f64,
    pub width_pct: f64,
    pub label: String,
    pub action: SponsorAction,
}

#[derive(Clone, Debug, Default)]
pub struct SponsorBlockEngine {
    segments: Vec<SponsorSegment>,
    ssai_suspected: bool,
    /// Session-scoped "Undo" set: never act on these again for this video.
    unskipped: HashSet<String>,
    /// Auto-skip segments the user manually seeked into; cleared once the playhead leaves them.
    seek_suppressed: HashSet<String>,
    /// `(uuid, mute state before SponsorBlock muted)` while a mute segment is active.
    muted_by_sb: Option<(String, bool)>,
    /// The user's own mute state (kept current via [`SponsorBlockEngine::set_player_muted`]).
    player_muted: bool,
}

fn is_valid_segment(seg: &SponsorSegment) -> bool {
    if seg.uuid.trim().is_empty() || !seg.start_secs.is_finite() || !seg.end_secs.is_finite() {
        return false;
    }
    match seg.action_type.as_str() {
        "full" => true,
        "poi" => seg.start_secs >= 0.0,
        _ => seg.start_secs >= 0.0 && seg.end_secs > seg.start_secs,
    }
}

/// Well-formed segments, each once, by start.
fn usable_segments(segments: Vec<SponsorSegment>) -> Vec<SponsorSegment> {
    let mut seen = HashSet::new();
    let mut segments: Vec<SponsorSegment> = segments
        .into_iter()
        .filter(is_valid_segment)
        .filter(|s| seen.insert(s.uuid.clone()))
        .collect();
    segments.sort_by(|a, b| a.start_secs.total_cmp(&b.start_secs));
    segments
}

fn inside(seg: &SponsorSegment, t: f64) -> bool {
    t >= seg.start_secs - START_TOLERANCE_SECS && t < seg.end_secs - END_TOLERANCE_SECS
}

fn delay_ms(secs: f64, playback_rate: f64) -> u32 {
    let ms = (secs.max(0.0) / playback_rate * 1000.0).ceil();
    if ms >= u32::MAX as f64 {
        u32::MAX
    } else {
        ms as u32
    }
}

impl SponsorBlockEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the current video's segments (dedupes by uuid, drops malformed rows, sorts by
    /// start) and resets session state. Returns the mute state to restore if SponsorBlock had
    /// muted the previous video.
    pub fn load_video(
        &mut self,
        segments: Vec<SponsorSegment>,
        ssai_suspected: bool,
    ) -> Option<bool> {
        let restore = self.clear();
        self.segments = usable_segments(segments);
        self.ssai_suspected = ssai_suspected;
        restore
    }

    /// Takes over segments that arrived after playback began. What the viewer undid or seeked
    /// into stays as it is. Returns whether anything changed.
    pub fn update_segments(&mut self, segments: Vec<SponsorSegment>, ssai_suspected: bool) -> bool {
        let segments = usable_segments(segments);
        if segments == self.segments && ssai_suspected == self.ssai_suspected {
            return false;
        }
        self.segments = segments;
        self.ssai_suspected = ssai_suspected;
        true
    }

    /// Forgets the current video. Returns the mute state to restore, if SponsorBlock muted.
    pub fn clear(&mut self) -> Option<bool> {
        self.segments.clear();
        self.ssai_suspected = false;
        self.unskipped.clear();
        self.seek_suppressed.clear();
        self.muted_by_sb.take().map(|(_, prior)| prior)
    }

    pub fn segments(&self) -> &[SponsorSegment] {
        &self.segments
    }

    pub fn ssai_suspected(&self) -> bool {
        self.ssai_suspected
    }

    /// Records the user's own mute choice (mute button, keyboard, device prefs). If it changes
    /// while a mute segment is active, that choice is what gets restored afterwards.
    pub fn set_player_muted(&mut self, muted: bool) {
        self.player_muted = muted;
        if let Some((_, prior)) = self.muted_by_sb.as_mut() {
            *prior = muted;
        }
    }

    pub fn is_muting(&self) -> bool {
        self.muted_by_sb.is_some()
    }

    /// Undo: stop acting on `uuid` for the rest of this video (it stays on the seekbar).
    pub fn mark_unskipped(&mut self, uuid: &str) {
        self.unskipped.insert(uuid.to_string());
        self.seek_suppressed.remove(uuid);
    }

    pub fn is_unskipped(&self, uuid: &str) -> bool {
        self.unskipped.contains(uuid)
    }

    /// The action to take for `seg` under `prefs`, after Undo, action-type, minimum-length and
    /// SSAI rules.
    pub fn effective_action(
        &self,
        seg: &SponsorSegment,
        prefs: &TubeSponsorBlockPrefs,
    ) -> SponsorAction {
        if !prefs.enabled {
            return SponsorAction::Off;
        }
        let configured = match prefs.categories.get(&seg.category) {
            None | Some(SponsorAction::Off) => return SponsorAction::Off,
            Some(SponsorAction::Unknown) => SponsorAction::ShowOnly,
            Some(action) => *action,
        };
        if self.unskipped.contains(&seg.uuid) {
            return SponsorAction::ShowOnly;
        }
        let action = match seg.action_type.as_str() {
            "poi" | "full" => return SponsorAction::ShowOnly,
            "chapter" => return SponsorAction::Off,
            "mute" => SponsorAction::Mute,
            _ => configured,
        };
        let min_len = if prefs.min_segment_secs.is_finite() {
            prefs.min_segment_secs.max(0.0)
        } else {
            0.0
        };
        if seg.end_secs - seg.start_secs < min_len {
            return SponsorAction::ShowOnly;
        }
        if self.ssai_suspected && action == SponsorAction::AutoSkip {
            return SponsorAction::ManualPrompt;
        }
        action
    }

    /// Decides what to do at `current_time`. Call on every `timeupdate`, after each armed timer
    /// fires, and after every seek (`is_manual_seek = true` for user-initiated seeks).
    pub fn evaluate_at(
        &mut self,
        current_time: f64,
        playback_rate: f64,
        is_manual_seek: bool,
        prefs: &TubeSponsorBlockPrefs,
    ) -> SponsorDecision {
        let mut decision = SponsorDecision {
            highlight: self.highlight(prefs),
            full_labels: self.full_labels(prefs),
            ..SponsorDecision::default()
        };
        let t = current_time;
        let actions: Vec<SponsorAction> = self
            .segments
            .iter()
            .map(|s| self.effective_action(s, prefs))
            .collect();

        if !t.is_finite() {
            if let Some((_, prior)) = self.muted_by_sb.take() {
                decision.should_mute = Some(prior);
            }
            return decision;
        }

        let segments = &self.segments;
        self.seek_suppressed
            .retain(|uuid| segments.iter().any(|s| s.uuid == *uuid && inside(s, t)));

        let mut active_mute: Option<usize> = None;
        for (idx, seg) in self.segments.iter().enumerate() {
            if !inside(seg, t) {
                continue;
            }
            match actions[idx] {
                SponsorAction::AutoSkip => {
                    if is_manual_seek {
                        self.seek_suppressed.insert(seg.uuid.clone());
                    }
                    if self.seek_suppressed.contains(&seg.uuid) {
                        if decision.active_prompt.is_none() {
                            decision.active_prompt = Some(seg.clone());
                        }
                    } else if decision.skip_to.is_none() {
                        let target = self.chain_end(seg.end_secs, &actions);
                        decision.skip_to = Some((target, seg.clone()));
                    }
                }
                SponsorAction::ManualPrompt if decision.active_prompt.is_none() => {
                    decision.active_prompt = Some(seg.clone());
                }
                SponsorAction::Mute if active_mute.is_none() => active_mute = Some(idx),
                _ => {}
            }
        }

        let active_mute_uuid = active_mute.map(|idx| self.segments[idx].uuid.clone());
        match (active_mute_uuid, self.muted_by_sb.take()) {
            (Some(uuid), None) => {
                self.muted_by_sb = Some((uuid, self.player_muted));
                decision.should_mute = Some(true);
            }
            (Some(uuid), Some((_, prior))) => {
                // Still muted (possibly moved into an adjacent mute segment): keep the prior state.
                self.muted_by_sb = Some((uuid, prior));
            }
            (None, Some((_, prior))) => decision.should_mute = Some(prior),
            (None, None) => {}
        }

        decision.next_arm_delay_ms = self.next_arm_delay(t, playback_rate, &actions);
        decision
    }

    /// Furthest end reachable by chaining overlapping/adjacent auto-skip segments.
    fn chain_end(&self, first_end: f64, actions: &[SponsorAction]) -> f64 {
        let mut end = first_end;
        loop {
            let extended = self
                .segments
                .iter()
                .zip(actions)
                .filter(|(s, a)| {
                    **a == SponsorAction::AutoSkip && !self.seek_suppressed.contains(&s.uuid)
                })
                .filter(|(s, _)| s.start_secs <= end + CHAIN_GAP_SECS && s.end_secs > end)
                .map(|(s, _)| s.end_secs)
                .fold(end, f64::max);
            if extended <= end {
                return end;
            }
            end = extended;
        }
    }

    fn next_arm_delay(&self, t: f64, playback_rate: f64, actions: &[SponsorAction]) -> Option<u32> {
        if !playback_rate.is_finite() || playback_rate <= 0.0 {
            return None;
        }
        let mut best: Option<f64> = None;
        let mut consider = |secs: f64| {
            if secs.is_finite() && secs >= 0.0 && best.is_none_or(|b| secs < b) {
                best = Some(secs);
            }
        };
        for (seg, action) in self.segments.iter().zip(actions) {
            let upcoming = seg.start_secs - START_TOLERANCE_SECS > t;
            let armable = matches!(action, SponsorAction::AutoSkip | SponsorAction::Mute)
                && !self.seek_suppressed.contains(&seg.uuid);
            if upcoming && armable {
                consider(seg.start_secs - t);
            }
        }
        if let Some((uuid, _)) = &self.muted_by_sb {
            if let Some(seg) = self.segments.iter().find(|s| &s.uuid == uuid) {
                consider(seg.end_secs - t);
            }
        }
        best.map(|secs| delay_ms(secs, playback_rate))
    }

    /// The best `poi_highlight` point (locked first, then most votes).
    pub fn highlight(&self, prefs: &TubeSponsorBlockPrefs) -> Option<SponsorSegment> {
        self.segments
            .iter()
            .filter(|s| s.action_type == "poi" || s.category == POI_CATEGORY)
            .filter(|s| self.effective_action(s, prefs) != SponsorAction::Off)
            .max_by(|a, b| a.locked.cmp(&b.locked).then(a.votes.cmp(&b.votes)))
            .cloned()
    }

    /// Whole-video labels (`action_type == "full"`).
    pub fn full_labels(&self, prefs: &TubeSponsorBlockPrefs) -> Vec<SponsorSegment> {
        self.segments
            .iter()
            .filter(|s| s.action_type == "full")
            .filter(|s| self.effective_action(s, prefs) != SponsorAction::Off)
            .cloned()
            .collect()
    }

    /// Seekbar ranges as percentages clamped to `0..=100`. Falls back to the segments'
    /// `video_duration` when `duration_secs` is unknown. Full-video labels are excluded.
    pub fn seekbar_markers(
        &self,
        duration_secs: f64,
        prefs: &TubeSponsorBlockPrefs,
    ) -> Vec<SeekbarMarker> {
        let duration = if duration_secs.is_finite() && duration_secs > 0.0 {
            duration_secs
        } else {
            self.segments
                .iter()
                .map(|s| s.video_duration)
                .find(|d| d.is_finite() && *d > 0.0)
                .unwrap_or(0.0)
        };
        if duration <= 0.0 {
            return Vec::new();
        }
        let pct = |secs: f64| (secs / duration * 100.0).clamp(0.0, 100.0);
        let mut markers: Vec<SeekbarMarker> = self
            .segments
            .iter()
            .filter(|s| s.action_type != "full")
            .filter_map(|s| {
                let action = self.effective_action(s, prefs);
                if action == SponsorAction::Off {
                    return None;
                }
                let left_pct = pct(s.start_secs);
                let width_pct = if s.action_type == "poi" {
                    0.0
                } else {
                    (pct(s.end_secs) - left_pct).max(0.0)
                };
                Some(SeekbarMarker {
                    uuid: s.uuid.clone(),
                    category: s.category.clone(),
                    left_pct,
                    width_pct,
                    label: category_label(&s.category).to_string(),
                    action,
                })
            })
            .collect();
        markers.sort_by(|a, b| a.left_pct.total_cmp(&b.left_pct));
        markers
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(uuid: &str, category: &str, action_type: &str, start: f64, end: f64) -> SponsorSegment {
        SponsorSegment {
            uuid: uuid.to_string(),
            category: category.to_string(),
            action_type: action_type.to_string(),
            start_secs: start,
            end_secs: end,
            video_duration: 600.0,
            votes: 0,
            locked: false,
            description: None,
        }
    }

    fn prefs() -> TubeSponsorBlockPrefs {
        TubeSponsorBlockPrefs::default()
    }

    fn engine(segments: Vec<SponsorSegment>) -> SponsorBlockEngine {
        let mut e = SponsorBlockEngine::new();
        e.load_video(segments, false);
        e
    }

    #[test]
    fn auto_skips_sponsor_segment() {
        let mut e = engine(vec![seg("a", "sponsor", "skip", 30.0, 60.0)]);
        let d = e.evaluate_at(30.5, 1.0, false, &prefs());
        let (target, s) = d.skip_to.expect("skip");
        assert_eq!(target, 60.0);
        assert_eq!(s.uuid, "a");
        assert!(d.active_prompt.is_none());
        // After the jump we're past the segment (even a hair before `end`).
        let d = e.evaluate_at(59.99, 1.0, false, &prefs());
        assert!(d.skip_to.is_none());
    }

    #[test]
    fn chains_adjacent_auto_skip_segments() {
        let mut e = engine(vec![
            seg("a", "sponsor", "skip", 30.0, 60.0),
            seg("b", "sponsor", "skip", 60.1, 75.0),
            seg("c", "sponsor", "skip", 90.0, 95.0),
        ]);
        let (target, first) = e.evaluate_at(31.0, 1.0, false, &prefs()).skip_to.unwrap();
        assert_eq!(target, 75.0);
        assert_eq!(first.uuid, "a");
    }

    #[test]
    fn timer_delay_scales_with_playback_rate() {
        let mut e = engine(vec![seg("a", "sponsor", "skip", 30.0, 60.0)]);
        assert_eq!(
            e.evaluate_at(10.0, 1.0, false, &prefs()).next_arm_delay_ms,
            Some(20_000)
        );
        assert_eq!(
            e.evaluate_at(10.0, 2.0, false, &prefs()).next_arm_delay_ms,
            Some(10_000)
        );
        // 20s / 1.5 = 13333.33ms -> ceil so the timer never fires before the boundary.
        assert_eq!(
            e.evaluate_at(10.0, 1.5, false, &prefs()).next_arm_delay_ms,
            Some(13_334)
        );
        assert_eq!(
            e.evaluate_at(29.5, 1.5, false, &prefs()).next_arm_delay_ms,
            Some(334)
        );
        assert_eq!(
            e.evaluate_at(10.0, 0.0, false, &prefs()).next_arm_delay_ms,
            None
        );
        assert_eq!(
            e.evaluate_at(70.0, 1.0, false, &prefs()).next_arm_delay_ms,
            None
        );
    }

    #[test]
    fn timer_ignores_prompt_and_show_only_segments() {
        let mut e = engine(vec![
            seg("intro", "intro", "skip", 20.0, 40.0),
            seg("promo", "selfpromo", "skip", 25.0, 35.0),
            seg("sp", "sponsor", "skip", 50.0, 60.0),
        ]);
        assert_eq!(
            e.evaluate_at(10.0, 1.0, false, &prefs()).next_arm_delay_ms,
            Some(40_000)
        );
    }

    #[test]
    fn manual_seek_into_segment_never_auto_skips() {
        let mut e = engine(vec![seg("a", "sponsor", "skip", 30.0, 60.0)]);
        let d = e.evaluate_at(45.0, 1.0, true, &prefs());
        assert!(d.skip_to.is_none());
        assert_eq!(d.active_prompt.as_ref().map(|s| s.uuid.as_str()), Some("a"));
        // Continued playback inside the same segment stays suppressed.
        let d = e.evaluate_at(46.0, 1.0, false, &prefs());
        assert!(d.skip_to.is_none());
        assert!(d.active_prompt.is_some());
        // Leaving the segment re-arms it: playing through it again auto-skips.
        e.evaluate_at(10.0, 1.0, true, &prefs());
        assert!(e.evaluate_at(30.0, 1.0, false, &prefs()).skip_to.is_some());
    }

    #[test]
    fn undo_unskip_stops_acting_but_keeps_marker() {
        let mut e = engine(vec![seg("a", "sponsor", "skip", 30.0, 60.0)]);
        assert!(e.evaluate_at(30.0, 1.0, false, &prefs()).skip_to.is_some());
        e.mark_unskipped("a");
        assert!(e.is_unskipped("a"));
        let d = e.evaluate_at(30.0, 1.0, false, &prefs());
        assert!(d.skip_to.is_none());
        assert!(d.active_prompt.is_none());
        assert_eq!(d.next_arm_delay_ms, None);
        let markers = e.seekbar_markers(600.0, &prefs());
        assert_eq!(markers.len(), 1);
        assert_eq!(markers[0].action, SponsorAction::ShowOnly);
        // A new video resets the session Undo set.
        e.load_video(vec![seg("a", "sponsor", "skip", 30.0, 60.0)], false);
        assert!(!e.is_unskipped("a"));
    }

    #[test]
    fn segments_that_arrive_late_keep_what_the_viewer_did() {
        let mut e = engine(vec![seg("a", "sponsor", "skip", 30.0, 60.0)]);
        e.mark_unskipped("a");
        let late = vec![
            seg("a", "sponsor", "skip", 30.0, 60.0),
            seg("m", "sponsor", "mute", 70.0, 80.0),
            seg("b", "sponsor", "skip", 5.0, 9.0),
        ];
        assert!(e.update_segments(late.clone(), false));
        assert!(!e.update_segments(late, false), "nothing new");
        assert!(e.is_unskipped("a"));
        assert!(e.evaluate_at(31.0, 1.0, false, &prefs()).skip_to.is_none());
        // Playback is already inside a segment nobody knew about: it is skipped from there.
        let (target, _) = e.evaluate_at(6.0, 1.0, false, &prefs()).skip_to.unwrap();
        assert_eq!(target, 9.0);
        // A mute in progress ends when its segment turns out to be gone.
        assert_eq!(
            e.evaluate_at(71.0, 1.0, false, &prefs()).should_mute,
            Some(true)
        );
        assert!(e.update_segments(Vec::new(), false));
        assert_eq!(
            e.evaluate_at(72.0, 1.0, false, &prefs()).should_mute,
            Some(false)
        );
    }

    #[test]
    fn mute_segment_restores_unmuted_state() {
        let mut e = engine(vec![seg("m", "sponsor", "mute", 30.0, 40.0)]);
        let d = e.evaluate_at(20.0, 1.0, false, &prefs());
        assert_eq!(d.should_mute, None);
        assert_eq!(d.next_arm_delay_ms, Some(10_000));
        let d = e.evaluate_at(30.0, 1.0, false, &prefs());
        assert_eq!(d.should_mute, Some(true));
        assert!(d.skip_to.is_none());
        assert!(e.is_muting());
        // End-of-mute timer: (40 - 32) / 2x = 4s.
        let d = e.evaluate_at(32.0, 2.0, false, &prefs());
        assert_eq!(d.should_mute, None);
        assert_eq!(d.next_arm_delay_ms, Some(4_000));
        let d = e.evaluate_at(40.0, 1.0, false, &prefs());
        assert_eq!(d.should_mute, Some(false));
        assert!(!e.is_muting());
    }

    #[test]
    fn mute_segment_restores_prior_muted_state_and_user_changes() {
        let mut e = engine(vec![seg("m", "sponsor", "mute", 30.0, 40.0)]);
        e.set_player_muted(true);
        assert_eq!(
            e.evaluate_at(31.0, 1.0, false, &prefs()).should_mute,
            Some(true)
        );
        assert_eq!(
            e.evaluate_at(41.0, 1.0, false, &prefs()).should_mute,
            Some(true)
        );

        let mut e = engine(vec![seg("m", "sponsor", "mute", 30.0, 40.0)]);
        assert_eq!(
            e.evaluate_at(31.0, 1.0, false, &prefs()).should_mute,
            Some(true)
        );
        // User explicitly mutes during the segment: that choice survives the segment end.
        e.set_player_muted(true);
        assert_eq!(
            e.evaluate_at(41.0, 1.0, false, &prefs()).should_mute,
            Some(true)
        );
    }

    #[test]
    fn mute_applies_on_manual_seek_and_restores_on_video_change() {
        let mut e = engine(vec![seg("m", "sponsor", "mute", 30.0, 40.0)]);
        assert_eq!(
            e.evaluate_at(35.0, 1.0, true, &prefs()).should_mute,
            Some(true)
        );
        assert_eq!(e.load_video(Vec::new(), false), Some(false));
        assert_eq!(e.clear(), None);
    }

    #[test]
    fn unskipping_active_mute_restores_audio() {
        let mut e = engine(vec![seg("m", "sponsor", "mute", 30.0, 40.0)]);
        assert_eq!(
            e.evaluate_at(31.0, 1.0, false, &prefs()).should_mute,
            Some(true)
        );
        e.mark_unskipped("m");
        assert_eq!(
            e.evaluate_at(32.0, 1.0, false, &prefs()).should_mute,
            Some(false)
        );
    }

    #[test]
    fn ssai_downgrades_auto_skip_to_prompt() {
        let mut e = SponsorBlockEngine::new();
        e.load_video(vec![seg("a", "sponsor", "skip", 30.0, 60.0)], true);
        assert!(e.ssai_suspected());
        let first = e.segments()[0].clone();
        assert_eq!(
            e.effective_action(&first, &prefs()),
            SponsorAction::ManualPrompt
        );
        let d = e.evaluate_at(31.0, 1.0, false, &prefs());
        assert!(d.skip_to.is_none());
        assert_eq!(d.active_prompt.map(|s| s.uuid), Some("a".to_string()));
        assert_eq!(
            e.evaluate_at(10.0, 1.0, false, &prefs()).next_arm_delay_ms,
            None
        );
    }

    #[test]
    fn effective_action_rules() {
        let e = SponsorBlockEngine::new();
        let mut p = prefs();
        assert_eq!(
            e.effective_action(&seg("1", "sponsor", "skip", 0.0, 10.0), &p),
            SponsorAction::AutoSkip
        );
        assert_eq!(
            e.effective_action(&seg("2", "intro", "skip", 0.0, 10.0), &p),
            SponsorAction::ManualPrompt
        );
        assert_eq!(
            e.effective_action(&seg("3", "selfpromo", "skip", 0.0, 10.0), &p),
            SponsorAction::ShowOnly
        );
        assert_eq!(
            e.effective_action(&seg("4", "music_offtopic", "skip", 0.0, 10.0), &p),
            SponsorAction::Off
        );
        assert_eq!(
            e.effective_action(&seg("5", "brand_new", "skip", 0.0, 10.0), &p),
            SponsorAction::Off
        );
        assert_eq!(
            e.effective_action(&seg("6", "intro", "mute", 0.0, 10.0), &p),
            SponsorAction::Mute
        );
        assert_eq!(
            e.effective_action(&seg("7", "music_offtopic", "mute", 0.0, 10.0), &p),
            SponsorAction::Off
        );
        assert_eq!(
            e.effective_action(&seg("8", "sponsor", "full", 0.0, 0.0), &p),
            SponsorAction::ShowOnly
        );
        assert_eq!(
            e.effective_action(&seg("9", "poi_highlight", "poi", 42.0, 42.0), &p),
            SponsorAction::ShowOnly
        );
        assert_eq!(
            e.effective_action(&seg("10", "sponsor", "chapter", 0.0, 10.0), &p),
            SponsorAction::Off
        );
        // Below the minimum length: shown, never acted on.
        assert_eq!(
            e.effective_action(&seg("11", "sponsor", "skip", 0.0, 0.5), &p),
            SponsorAction::ShowOnly
        );
        p.categories
            .insert("brand_new".into(), SponsorAction::Unknown);
        assert_eq!(
            e.effective_action(&seg("12", "brand_new", "skip", 0.0, 10.0), &p),
            SponsorAction::ShowOnly
        );
        p.enabled = false;
        assert_eq!(
            e.effective_action(&seg("13", "sponsor", "skip", 0.0, 10.0), &p),
            SponsorAction::Off
        );
    }

    #[test]
    fn manual_prompt_category_shows_prompt() {
        let mut e = engine(vec![seg("i", "intro", "skip", 0.0, 12.0)]);
        let d = e.evaluate_at(1.0, 1.0, false, &prefs());
        assert!(d.skip_to.is_none());
        assert_eq!(d.active_prompt.map(|s| s.uuid), Some("i".to_string()));
        assert!(e
            .evaluate_at(12.0, 1.0, false, &prefs())
            .active_prompt
            .is_none());
    }

    #[test]
    fn extracts_highlight_and_full_labels() {
        let mut low = seg("h1", "poi_highlight", "poi", 100.0, 100.0);
        low.votes = 1;
        let mut best = seg("h2", "poi_highlight", "poi", 200.0, 200.0);
        best.votes = 9;
        let mut e = engine(vec![
            low,
            best,
            seg("f", "sponsor", "full", 0.0, 0.0),
            seg("x", "music_offtopic", "full", 0.0, 0.0),
        ]);
        let d = e.evaluate_at(0.0, 1.0, false, &prefs());
        assert_eq!(d.highlight.map(|s| s.uuid), Some("h2".to_string()));
        let labels: Vec<String> = d.full_labels.into_iter().map(|s| s.uuid).collect();
        assert_eq!(labels, vec!["f"]);
        // A highlight point is never skipped or prompted.
        let d = e.evaluate_at(200.0, 1.0, false, &prefs());
        assert!(d.skip_to.is_none() && d.active_prompt.is_none());
    }

    #[test]
    fn seekbar_markers_are_clamped_percentages() {
        let e = engine(vec![
            seg("b", "sponsor", "skip", 150.0, 300.0),
            seg("a", "intro", "skip", -5.0, 30.0),
            seg("c", "outro", "skip", 570.0, 700.0),
            seg("h", "poi_highlight", "poi", 60.0, 60.0),
            seg("f", "sponsor", "full", 0.0, 0.0),
            seg("off", "music_offtopic", "skip", 10.0, 20.0),
        ]);
        let m = e.seekbar_markers(600.0, &prefs());
        let ids: Vec<&str> = m.iter().map(|x| x.uuid.as_str()).collect();
        // `a` has a negative start and is dropped as malformed; `f` and `off` are excluded.
        assert_eq!(ids, vec!["h", "b", "c"]);
        assert!((m[0].left_pct - 10.0).abs() < 1e-9);
        assert_eq!(m[0].width_pct, 0.0);
        assert_eq!(m[0].label, "Highlight");
        assert!((m[1].left_pct - 25.0).abs() < 1e-9);
        assert!((m[1].width_pct - 25.0).abs() < 1e-9);
        assert_eq!(m[1].label, "Sponsor");
        assert!((m[2].left_pct - 95.0).abs() < 1e-9);
        assert!((m[2].left_pct + m[2].width_pct - 100.0).abs() < 1e-9);
        for marker in &m {
            assert!((0.0..=100.0).contains(&marker.left_pct));
            assert!(marker.left_pct + marker.width_pct <= 100.0 + 1e-9);
        }
        // Unknown duration falls back to the segments' `video_duration` (600).
        assert_eq!(e.seekbar_markers(f64::NAN, &prefs()).len(), 3);
        assert!(SponsorBlockEngine::new()
            .seekbar_markers(0.0, &prefs())
            .is_empty());
    }

    #[test]
    fn load_video_dedupes_sorts_and_validates() {
        let e = engine(vec![
            seg("b", "sponsor", "skip", 50.0, 60.0),
            seg("a", "sponsor", "skip", 10.0, 20.0),
            seg("a", "sponsor", "skip", 11.0, 21.0),
            seg("bad", "sponsor", "skip", 30.0, 30.0),
            seg("nan", "sponsor", "skip", f64::NAN, 30.0),
            seg("", "sponsor", "skip", 1.0, 2.0),
        ]);
        let ids: Vec<&str> = e.segments().iter().map(|s| s.uuid.as_str()).collect();
        assert_eq!(ids, vec!["a", "b"]);
        assert_eq!(e.segments()[0].start_secs, 10.0);
    }

    #[test]
    fn disabled_prefs_do_nothing() {
        let mut e = engine(vec![seg("a", "sponsor", "skip", 30.0, 60.0)]);
        let mut p = prefs();
        p.enabled = false;
        let d = e.evaluate_at(31.0, 1.0, false, &p);
        assert_eq!(d, SponsorDecision::default());
        assert!(e.seekbar_markers(600.0, &p).is_empty());
    }
}
