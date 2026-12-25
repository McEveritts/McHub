//! Pure audio engine math, 10-band EQ presets, Sound Check loudness normalization,
//! equal-power crossfade curves, preload/debounce policies, play-count accounting,
//! and keyboard shortcut mapping for McHub Music.

use std::f64::consts::FRAC_PI_2;

use mchub_models::{
    MusicPrefs, MusicPrefsEnvelope, MusicRecordPlayRequest, MUSIC_CROSSFADE_MAX_MS,
    MUSIC_EQ_BAND_COUNT,
};

/// Standard 10-band octave center frequencies (Hz) for the graphic EQ.
pub const EQ_BAND_FREQUENCIES_HZ: [u32; MUSIC_EQ_BAND_COUNT] =
    [32, 64, 125, 250, 500, 1_000, 2_000, 4_000, 8_000, 16_000];

/// Compact UI labels matching [`EQ_BAND_FREQUENCIES_HZ`].
pub const EQ_BAND_LABELS: [&str; MUSIC_EQ_BAND_COUNT] = [
    "32", "64", "125", "250", "500", "1K", "2K", "4K", "8K", "16K",
];

/// Supported device-local playback speeds (matches McHub player conventions).
pub const MUSIC_PLAYBACK_RATES: &[f64] = &[0.5, 0.75, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0];

/// Next track is requested only within the last 20 seconds plus active crossfade.
pub const PRELOAD_LEAD_MS: u64 = 20_000;

/// Minimum playback time on the current track before triggering a preload so rapid skips
/// across very short tracks never storm the server.
pub const PRELOAD_MIN_ELAPSED_MS: u64 = 1_500;

/// Elapsed playback time (~10 s) into the last song of the queue before prefetching Autoplay
/// suggestions so they appear in their own queue group early.
pub const AUTOPLAY_PREFETCH_ELAPSED_MS: u64 = 10_000;

/// A skip within 1.5 s of the previous skip cancels the pending request and debounces.
pub const SKIP_DEBOUNCE_WINDOW_MS: f64 = 1_500.0;

/// Settle delay once rapid skipping is detected.
pub const SKIP_DEBOUNCE_SETTLE_MS: u32 = 350;

/// A play counts at 30 s or 50 % of track duration, whichever comes first.
pub const PLAY_COUNT_MAX_THRESHOLD_MS: u64 = 30_000;

/// Minimum time actually heard (1 s) before leaving a song early counts as a skip.
pub const PLAY_SKIP_MIN_MS: u64 = 1_000;

/// Bounds for small wall-vs-audio clock jitter tolerance when validating a playing segment.
const PLAY_AUDIO_JITTER_MIN_MS: u64 = 100;
const PLAY_AUDIO_JITTER_MAX_MS: u64 = 500;

/// Forward audio jump beyond `wall_delta * rate` treated as an untracked seek (credits 0 ms).
const PLAY_UNTRACKED_SEEK_TOLERANCE_MS: u64 = 1_500;

/// Wall duration with zero audio advancement treated as a stall or OS sleep and discarded.
const PLAY_STALL_RESET_MS: u64 = 1_000;

/// Autoplay asks "still listening?" after 4 hours without user interaction.
pub const STILL_LISTENING_IDLE_MS: f64 = 4.0 * 60.0 * 60.0 * 1_000.0;

/// Stream URLs within 30 s of `expires_at` are proactively refreshed before resuming.
pub const EXPIRY_SAFETY_MARGIN_MS: f64 = 30_000.0;

/// Target integrated loudness for absolute LUFS Sound Check normalization.
pub const SOUND_CHECK_TARGET_LUFS: f64 = -16.0;

/// Sound Check attenuation / boost bounds (dB) to prevent extreme gain swings.
pub const SOUND_CHECK_MIN_DB: f64 = -12.0;
pub const SOUND_CHECK_MAX_DB: f64 = 6.0;

/// Named 10-band graphic EQ preset (gains in tenths of dB, `-120..=120`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MusicEqPreset {
    pub id: &'static str,
    pub label: &'static str,
    pub bands: [i16; MUSIC_EQ_BAND_COUNT],
}

/// Built-in 10-band EQ presets.
pub const EQ_PRESETS: &[MusicEqPreset] = &[
    MusicEqPreset {
        id: "flat",
        label: "Flat",
        bands: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    },
    MusicEqPreset {
        id: "acoustic",
        label: "Acoustic",
        bands: [50, 45, 35, 10, 20, 15, 35, 40, 35, 20],
    },
    MusicEqPreset {
        id: "bass_booster",
        label: "Bass Booster",
        bands: [60, 50, 35, 15, 0, 0, 0, 0, 0, 0],
    },
    MusicEqPreset {
        id: "bass_reducer",
        label: "Bass Reducer",
        bands: [-60, -50, -35, -15, 0, 0, 0, 0, 0, 0],
    },
    MusicEqPreset {
        id: "classical",
        label: "Classical",
        bands: [45, 35, 25, 20, -15, -15, 0, 20, 30, 35],
    },
    MusicEqPreset {
        id: "dance",
        label: "Dance",
        bands: [40, 65, 45, 0, 20, 35, 50, 40, 30, 10],
    },
    MusicEqPreset {
        id: "electronic",
        label: "Electronic",
        bands: [45, 40, 15, 0, -20, 20, 10, 15, 40, 45],
    },
    MusicEqPreset {
        id: "hip_hop",
        label: "Hip-Hop",
        bands: [50, 45, 15, 30, -10, -10, 15, -5, 20, 30],
    },
    MusicEqPreset {
        id: "jazz",
        label: "Jazz",
        bands: [40, 30, 15, 20, -15, -15, 0, 15, 30, 40],
    },
    MusicEqPreset {
        id: "late_night",
        label: "Late Night",
        bands: [35, 30, 15, 5, 10, 20, 30, 25, 15, 10],
    },
    MusicEqPreset {
        id: "pop",
        label: "Pop",
        bands: [-15, -10, 0, 20, 40, 40, 20, 0, -10, -15],
    },
    MusicEqPreset {
        id: "rnb",
        label: "R&B",
        bands: [30, 65, 55, 15, -20, -15, 20, 25, 30, 35],
    },
    MusicEqPreset {
        id: "rock",
        label: "Rock",
        bands: [50, 40, 30, 15, -5, -10, 5, 25, 35, 45],
    },
    MusicEqPreset {
        id: "spoken_word",
        label: "Spoken Word",
        bands: [-30, -10, 0, 15, 40, 50, 45, 30, 0, -20],
    },
    MusicEqPreset {
        id: "treble_booster",
        label: "Treble Booster",
        bands: [0, 0, 0, 0, 0, 10, 25, 40, 50, 55],
    },
    MusicEqPreset {
        id: "vocal_booster",
        label: "Vocal Booster",
        bands: [-15, -25, -25, 15, 35, 40, 35, 15, 0, -15],
    },
];

/// Looks up a built-in EQ preset by id (case-insensitive).
pub fn find_eq_preset(id: &str) -> Option<&'static MusicEqPreset> {
    let key = id.trim();
    EQ_PRESETS.iter().find(|p| p.id.eq_ignore_ascii_case(key))
}

/// Clamps playback rate to the contract range `0.5..=2.0`, defaulting non-finite values to `1.0`.
pub fn clamp_playback_rate(rate: f64) -> f64 {
    if rate.is_finite() {
        rate.clamp(0.5, 2.0)
    } else {
        1.0
    }
}

/// Steps up or down along [`MUSIC_PLAYBACK_RATES`].
pub fn step_playback_rate(current: f64, faster: bool) -> f64 {
    let cur = clamp_playback_rate(current);
    if faster {
        MUSIC_PLAYBACK_RATES
            .iter()
            .copied()
            .find(|&r| r > cur + 0.001)
            .unwrap_or(2.0)
    } else {
        MUSIC_PLAYBACK_RATES
            .iter()
            .rev()
            .copied()
            .find(|&r| r < cur - 0.001)
            .unwrap_or(0.5)
    }
}

/// Computes Sound Check gain adjustment in dB for `loudness_centi_db`.
///
/// Handles both:
/// - YouTube `loudnessDb` relative to -14 LUFS (e.g., `+525` = +5.25 dB above ref -> `-5.25 dB` gain)
/// - Absolute integrated LUFS (e.g., demo clips `-1200..-2100` -> target `-16.0 LUFS`)
///
/// Output is clamped to `[-12.0, +6.0] dB`.
pub fn sound_check_gain_db(loudness_centi_db: Option<i32>, enabled: bool) -> f64 {
    if !enabled {
        return 0.0;
    }
    let Some(centi_db) = loudness_centi_db else {
        return 0.0;
    };
    let raw_db = f64::from(centi_db) / 100.0;
    let delta = if raw_db <= -10.5 {
        SOUND_CHECK_TARGET_LUFS - raw_db
    } else {
        -raw_db
    };
    delta.clamp(SOUND_CHECK_MIN_DB, SOUND_CHECK_MAX_DB)
}

/// Converts Sound Check dB adjustment to a linear gain multiplier.
pub fn sound_check_linear_gain(loudness_centi_db: Option<i32>, enabled: bool) -> f64 {
    let db = sound_check_gain_db(loudness_centi_db, enabled);
    if db.abs() < 0.001 {
        1.0
    } else {
        10_f64.powf(db / 20.0)
    }
}

/// True only when Web Audio should be initialized:
/// never on iOS/iPadOS, and only when EQ is enabled or Sound Check has loudness data to apply.
pub fn needs_web_audio(
    is_apple_mobile: bool,
    eq_enabled: bool,
    sound_check: bool,
    has_loudness_data: bool,
) -> bool {
    !is_apple_mobile && (eq_enabled || (sound_check && has_loudness_data))
}

/// Equal-power crossfade `(outgoing_gain, incoming_gain)` for normalized progress `0.0..=1.0`.
/// Guarantees `out^2 + in^2 == 1.0` across the entire fade so loudness stays constant.
pub fn equal_power_gains(progress: f64) -> (f64, f64) {
    let t = if progress.is_finite() {
        progress.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let angle = t * FRAC_PI_2;
    (angle.cos(), angle.sin())
}

/// Computes the effective crossfade duration in ms for a track transition.
/// Always 0 on iOS/iPadOS, in a Listen Together party, on Repeat One, or when disabled.
pub fn effective_crossfade_ms(
    requested_ms: u16,
    current_duration_ms: u64,
    next_duration_ms: u64,
    is_apple_mobile: bool,
    repeat_one: bool,
    in_party: bool,
) -> u64 {
    if is_apple_mobile || in_party || repeat_one || requested_ms == 0 {
        return 0;
    }
    let mut cap = u64::from(requested_ms.min(MUSIC_CROSSFADE_MAX_MS));
    if current_duration_ms > 0 {
        cap = cap.min(current_duration_ms / 3);
    }
    if next_duration_ms > 0 {
        cap = cap.min(next_duration_ms / 3);
    }
    cap
}

/// Window before track end (in ms) during which the next track's stream URL may be requested.
pub fn preload_window_ms(crossfade_ms: u16, is_apple_mobile: bool, in_party: bool) -> u64 {
    let extra = if is_apple_mobile || in_party {
        0
    } else {
        u64::from(crossfade_ms.min(MUSIC_CROSSFADE_MAX_MS))
    };
    PRELOAD_LEAD_MS + extra
}

/// Returns `true` only when the current track is inside the late-preload window (last 20 s
/// plus crossfade) and has played past the skip-debounce floor.
pub fn should_preload_next(
    position_ms: u64,
    duration_ms: u64,
    crossfade_ms: u16,
    is_apple_mobile: bool,
    in_party: bool,
) -> bool {
    if duration_ms == 0 {
        return false;
    }
    let min_elapsed = if duration_ms <= 3_000 {
        1
    } else {
        PRELOAD_MIN_ELAPSED_MS
    };
    if position_ms < min_elapsed {
        return false;
    }
    let remaining = duration_ms.saturating_sub(position_ms);
    remaining <= preload_window_ms(crossfade_ms, is_apple_mobile, in_party)
}

/// Returns `true` when playback is far enough into the last song of the queue to prefetch
/// Autoplay suggestions (~10 s into the last song, or halfway on very short
/// tracks while respecting the 1.5 s rapid-skip floor).
pub fn should_prefetch_autoplay(position_ms: u64, duration_ms: u64) -> bool {
    let floor = if duration_ms > 0 && duration_ms <= 3_000 {
        1
    } else {
        PRELOAD_MIN_ELAPSED_MS
    };
    let trigger_ms = if duration_ms == 0 || duration_ms > AUTOPLAY_PREFETCH_ELAPSED_MS * 2 {
        AUTOPLAY_PREFETCH_ELAPSED_MS
    } else {
        duration_ms / 2
    };
    position_ms >= trigger_ms.max(floor)
}

/// Returns `0` for an isolated skip (snappy immediate fetch), or [`SKIP_DEBOUNCE_SETTLE_MS`]
/// when the user skips again within [`SKIP_DEBOUNCE_WINDOW_MS`] (1.5 s).
pub fn skip_debounce_delay_ms(now_ms: f64, last_skip_ms: Option<f64>) -> u32 {
    match last_skip_ms {
        Some(prev) if now_ms >= prev && (now_ms - prev) < SKIP_DEBOUNCE_WINDOW_MS => {
            SKIP_DEBOUNCE_SETTLE_MS
        }
        _ => 0,
    }
}

/// Pure gate deciding whether a newly fetched `/play` stream should begin playback (Defects #2 & #3).
///
/// If the user pressed Pause (`wants_to_play == false`) or another player claimed the arbiter
/// lease (`lease_still_current == false`) while waiting on `/play`, the stream is loaded ready
/// without stealing playback.
pub fn should_start_after_load(
    requested_autoplay: bool,
    wants_to_play: bool,
    lease_still_current: bool,
) -> bool {
    requested_autoplay && wants_to_play && lease_still_current
}

/// True when play controls should show Pause / active loading intent.
pub fn is_effectively_playing(playing: bool, wants_to_play: bool) -> bool {
    playing || wants_to_play
}

/// Computes safe resume position when starting playback on a restored queue
/// or reloading after 410 expiry, avoiding immediate end-of-track overshoot.
pub fn initial_resume_position_ms(saved_position_ms: u64, duration_ms: u64) -> u64 {
    if duration_ms == 0 {
        return saved_position_ms;
    }
    if duration_ms <= 1_000 {
        return saved_position_ms.min(duration_ms.saturating_sub(100));
    }
    saved_position_ms.min(duration_ms.saturating_sub(500))
}

/// Threshold in ms after which a track play counts: 30 s or 50 % of duration, whichever is first.
/// Uses `div_ceil(2)` so `ms_played * 2 >= duration_ms` matches the server's `play_qualifies`.
pub fn play_count_threshold_ms(duration_ms: u64) -> u64 {
    if duration_ms == 0 {
        PLAY_COUNT_MAX_THRESHOLD_MS
    } else {
        duration_ms
            .div_ceil(2)
            .clamp(1, PLAY_COUNT_MAX_THRESHOLD_MS)
    }
}

/// Splits an internal queue `source` string (`"album:alb_01"`, `"autoplay:radio"`, `"play_next"`)
/// into `(source_kind, source_id)` for play-event recording.
pub fn parse_source_kind_and_id(source: &str) -> (Option<String>, Option<String>) {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return (None, None);
    }
    match trimmed.split_once(':') {
        Some((kind, id)) => {
            let k = kind.trim();
            let i = id.trim();
            (
                (!k.is_empty()).then(|| k.to_string()),
                (!i.is_empty()).then(|| i.to_string()),
            )
        }
        None => (Some(trimmed.to_string()), None),
    }
}

/// Why the current song stopped being the active song.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayExitReason {
    /// Song reached its natural end (`ended`, crossfade handover, gapless handover, or iOS swap).
    /// Marks `completed = true` iff `ms_played` reached the threshold. Never a skip.
    NaturalEnd,
    /// User deliberately left the song for another one (Next, picking another song, removing
    /// the current entry while continuing, or user's own Listen Together Next/Jump).
    /// Marks `skipped = true` iff `PLAY_SKIP_MIN_MS <= ms_played < threshold`.
    UserSkip,
    /// User pressed Previous to go to an earlier song. Emits a final play report if
    /// `>= threshold`, never a skip.
    UserPrev,
    /// Any other non-skip exit: playback error / auto-skipping a bad song, room change by someone
    /// else, restarting the same song, closing the player, sign-out, or remote device takeover.
    /// Emits a final play report if `>= threshold`, never a skip.
    NonSkipExit,
}

/// Stateful per-play listening & skip tracker:
/// - Measures **real wall-clock listening time** actually heard (bounded by `audio_delta /
///   playback_rate`, not accelerated audio-timeline duration — e.g. listening to a 240 s song
///   end-to-end at `1.5x` takes 160 s of real time and records `160_000 ms`), independent of
///   `timeupdate` timer rate (hidden tabs, playback rate changes, and slow machines lose 0 ms;
///   seeks, pauses, stalls, and OS sleep add 0 ms).
/// - Emits a threshold report at 30 s or 50 % so plays count immediately (`completed: false`),
///   then at most one final report with the same `client_play_id`, real `ms_played`, and
///   `completed` when the song stops being current (suppressed if nothing changed since the
///   last confirmed report).
/// - Emits `skipped: true` with real `ms_played` only on [`PlayExitReason::UserSkip`] when
///   `1 s <= ms_played < threshold`.
#[derive(Clone, Debug, PartialEq)]
pub struct PlayTracker {
    entry_id: String,
    track_ref: String,
    client_play_id: String,
    source_kind: Option<String>,
    source_id: Option<String>,
    duration_ms: u64,
    playback_rate: f64,
    accumulated_ms: u64,
    playing_since_ms: Option<f64>,
    segment_start_pos_ms: Option<u64>,
    threshold_reported: bool,
    ever_confirmed: bool,
    confirmed_ms: u64,
    confirmed_completed: bool,
    beacon_sent_ms: Option<u64>,
}

impl Default for PlayTracker {
    fn default() -> Self {
        Self {
            entry_id: String::new(),
            track_ref: String::new(),
            client_play_id: String::new(),
            source_kind: None,
            source_id: None,
            duration_ms: 0,
            playback_rate: 1.0,
            accumulated_ms: 0,
            playing_since_ms: None,
            segment_start_pos_ms: None,
            threshold_reported: false,
            ever_confirmed: false,
            confirmed_ms: 0,
            confirmed_completed: false,
            beacon_sent_ms: None,
        }
    }
}

impl PlayTracker {
    /// Begins tracking a fresh playback session with a brand-new `client_play_id`.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        &mut self,
        entry_id: impl Into<String>,
        track_ref: impl Into<String>,
        source: &str,
        duration_ms: u64,
        client_play_id: impl Into<String>,
        start_pos_ms: u64,
        playback_rate: f64,
    ) {
        let (source_kind, source_id) = parse_source_kind_and_id(source);
        *self = Self {
            entry_id: entry_id.into(),
            track_ref: track_ref.into(),
            client_play_id: client_play_id.into(),
            source_kind,
            source_id,
            duration_ms,
            playback_rate: clamp_playback_rate(playback_rate),
            accumulated_ms: 0,
            playing_since_ms: None,
            segment_start_pos_ms: Some(start_pos_ms),
            threshold_reported: false,
            ever_confirmed: false,
            confirmed_ms: 0,
            confirmed_completed: false,
            beacon_sent_ms: None,
        };
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn is_tracking_entry(&self, entry_id: &str) -> bool {
        !self.entry_id.is_empty() && self.entry_id == entry_id
    }

    pub fn client_play_id(&self) -> &str {
        &self.client_play_id
    }

    pub fn accumulated_ms(&self) -> u64 {
        self.accumulated_ms
    }

    pub fn is_reported(&self) -> bool {
        self.threshold_reported
    }

    pub fn reached_threshold(&self) -> bool {
        !self.track_ref.is_empty()
            && self.accumulated_ms > 0
            && self.accumulated_ms >= play_count_threshold_ms(self.duration_ms)
    }

    /// Keeps the same `client_play_id` and accumulated listening time across a mid-song
    /// stream re-extract / stall reload for the same queue entry.
    pub fn on_reloaded(&mut self, start_pos_ms: u64, duration_ms: u64, playback_rate: f64) {
        if self.track_ref.is_empty() {
            return;
        }
        if duration_ms > 0 {
            self.duration_ms = self.duration_ms.max(duration_ms);
        }
        self.playback_rate = clamp_playback_rate(playback_rate);
        self.playing_since_ms = None;
        self.segment_start_pos_ms = Some(start_pos_ms);
    }

    /// Starts (or re-anchors) the active listening stopwatch when `<audio>` begins playing audio.
    pub fn on_playing(&mut self, pos_ms: u64, playback_rate: f64, now_ms: f64) {
        if self.track_ref.is_empty() {
            return;
        }
        if self.playing_since_ms.is_some() {
            self.flush_playing_segment(pos_ms, now_ms, true);
        } else {
            self.segment_start_pos_ms = Some(pos_ms);
            self.playing_since_ms = now_ms.is_finite().then_some(now_ms);
        }
        self.playback_rate = clamp_playback_rate(playback_rate);
    }

    /// Flushes any active listening time up to `pos_ms` and pauses the stopwatch (pause, waiting,
    /// error, or arbiter takeover).
    pub fn on_paused(&mut self, pos_ms: u64, now_ms: f64) {
        if self.track_ref.is_empty() {
            return;
        }
        self.flush_playing_segment(pos_ms, now_ms, false);
    }

    /// Flushes any active segment at the previous playback rate before switching to `new_rate`.
    pub fn on_rate_change(&mut self, pos_ms: u64, new_rate: f64, now_ms: f64) {
        if self.track_ref.is_empty() {
            return;
        }
        let was_playing = self.playing_since_ms.is_some();
        if was_playing {
            self.flush_playing_segment(pos_ms, now_ms, true);
        }
        self.playback_rate = clamp_playback_rate(new_rate);
    }

    /// Flushes listening time up to `pre_seek_pos_ms` and re-anchors at `new_pos_ms` so seeking
    /// adds 0 ms to `ms_played`.
    pub fn on_seek(&mut self, pre_seek_pos_ms: u64, new_pos_ms: u64, now_ms: f64) {
        if self.track_ref.is_empty() {
            return;
        }
        let was_playing = self.playing_since_ms.is_some();
        if was_playing {
            self.flush_playing_segment(pre_seek_pos_ms, now_ms, true);
        }
        self.segment_start_pos_ms = Some(new_pos_ms);
        if was_playing && now_ms.is_finite() {
            self.playing_since_ms = Some(now_ms);
        }
    }

    /// Advances accumulated listening time on `timeupdate`. Returns `Some(request)` at most once
    /// per play when the counting threshold (30 s or 50 %) is crossed (`completed: false`).
    pub fn on_time_update(
        &mut self,
        position_ms: u64,
        duration_ms: u64,
        playing: bool,
        playback_rate: f64,
        now_ms: f64,
    ) -> Option<MusicRecordPlayRequest> {
        if self.track_ref.is_empty() {
            return None;
        }
        if duration_ms > 0 {
            self.duration_ms = self.duration_ms.max(duration_ms);
        }
        self.playback_rate = clamp_playback_rate(playback_rate);
        if playing {
            self.flush_playing_segment(position_ms, now_ms, true);
        } else {
            self.flush_playing_segment(position_ms, now_ms, false);
            return None;
        }

        if self.threshold_reported {
            return None;
        }
        if self.reached_threshold() {
            self.threshold_reported = true;
            return Some(self.build_request(false, false));
        }
        None
    }

    /// Finalizes the current play when the song stops being current,
    /// returning at most one final report (or below-threshold user skip) and clearing the tracker.
    pub fn on_exit(
        &mut self,
        reason: PlayExitReason,
        pos_ms: u64,
        now_ms: f64,
    ) -> Option<MusicRecordPlayRequest> {
        if self.track_ref.is_empty() {
            self.clear();
            return None;
        }
        self.flush_playing_segment(pos_ms, now_ms, false);

        let req = if self.reached_threshold() {
            let completed = reason == PlayExitReason::NaturalEnd;
            let ack_ms = self.confirmed_ms.max(self.beacon_sent_ms.unwrap_or(0));
            let already_sent_same = (self.ever_confirmed || self.beacon_sent_ms.is_some())
                && self.accumulated_ms <= ack_ms
                && (!completed || self.confirmed_completed);
            (!already_sent_same).then(|| self.build_request(completed, false))
        } else {
            let is_skip =
                reason == PlayExitReason::UserSkip && self.accumulated_ms >= PLAY_SKIP_MIN_MS;
            is_skip.then(|| self.build_request(false, true))
        };

        self.clear();
        req
    }

    /// Records server confirmation of a non-skip play report so subsequent unchanged exits or
    /// unloads do not emit duplicate requests.
    pub fn mark_confirmed(&mut self, client_play_id: &str, ms_played: u64, completed: bool) {
        if self.client_play_id == client_play_id {
            self.ever_confirmed = true;
            self.confirmed_ms = self.confirmed_ms.max(ms_played);
            self.confirmed_completed |= completed;
        }
    }

    /// Emits an idempotent unload beacon (`pagehide` / host unmount) when the play reached the
    /// threshold and has unreported progress since the last confirmed report or beacon.
    /// Never emits a skip.
    pub fn on_unload_beacon(&mut self, pos_ms: u64, now_ms: f64) -> Option<MusicRecordPlayRequest> {
        if self.track_ref.is_empty() {
            return None;
        }
        let was_playing = self.playing_since_ms.is_some();
        if was_playing {
            self.flush_playing_segment(pos_ms, now_ms, true);
        }
        if !self.reached_threshold() {
            return None;
        }
        let ack_ms = self.confirmed_ms.max(self.beacon_sent_ms.unwrap_or(0));
        if (self.ever_confirmed || self.beacon_sent_ms.is_some()) && self.accumulated_ms <= ack_ms {
            return None;
        }
        self.beacon_sent_ms = Some(self.accumulated_ms);
        Some(self.build_request(false, false))
    }

    /// Emits a beacon on `visibilitychange: hidden` ONLY when the play crossed the threshold and
    /// has not yet been confirmed or beaconed, so normal tab switching never exceeds two reports.
    pub fn on_hidden_beacon(&mut self, pos_ms: u64, now_ms: f64) -> Option<MusicRecordPlayRequest> {
        if self.track_ref.is_empty() || self.ever_confirmed || self.beacon_sent_ms.is_some() {
            return None;
        }
        let was_playing = self.playing_since_ms.is_some();
        if was_playing {
            self.flush_playing_segment(pos_ms, now_ms, true);
        }
        if !self.reached_threshold() {
            return None;
        }
        self.beacon_sent_ms = Some(self.accumulated_ms);
        Some(self.build_request(false, false))
    }

    /// Advances `accumulated_ms` by real wall-clock listening time (`wall_delta`) while audio
    /// genuinely progresses at `self.playback_rate`. We count real wall-clock listening time
    /// rather than raw audio-timeline advance so Replay listening totals reflect actual human
    /// listening duration (a 240 s track heard end-to-end at `1.5x` is 160 s of listening, not
    /// 240 s), while bounding wall time by `audio_delta / playback_rate` rejects pauses, stalls,
    /// and OS sleep.
    fn flush_playing_segment(&mut self, pos_ms: u64, now_ms: f64, keep_playing: bool) {
        let Some(since) = self.playing_since_ms else {
            self.segment_start_pos_ms = Some(pos_ms);
            self.playing_since_ms = keep_playing.then_some(now_ms).filter(|t| t.is_finite());
            return;
        };
        if !now_ms.is_finite() || !since.is_finite() {
            self.segment_start_pos_ms = Some(pos_ms);
            self.playing_since_ms = keep_playing.then_some(now_ms).filter(|t| t.is_finite());
            return;
        }

        let wall_delta_f = (now_ms - since).max(0.0);
        let wall_delta = wall_delta_f.round() as u64;
        let rate = clamp_playback_rate(self.playback_rate);

        match self.segment_start_pos_ms {
            Some(prev_pos) if pos_ms > prev_pos => {
                let audio_delta = pos_ms - prev_pos;
                let expected_audio = (wall_delta_f * rate).round() as u64;
                if audio_delta > expected_audio.saturating_add(PLAY_UNTRACKED_SEEK_TOLERANCE_MS) {
                    // Untracked forward seek (e.g. direct DOM `currentTime` jump): add 0 ms.
                } else if wall_delta > 0 {
                    let audio_wall_ms = ((audio_delta as f64) / rate).round() as u64;
                    let tolerance = (audio_wall_ms / 10)
                        .clamp(PLAY_AUDIO_JITTER_MIN_MS, PLAY_AUDIO_JITTER_MAX_MS);
                    let credit = wall_delta.min(audio_wall_ms.saturating_add(tolerance));
                    self.accumulated_ms = self.accumulated_ms.saturating_add(credit);
                }
                self.segment_start_pos_ms = Some(pos_ms);
                self.playing_since_ms = keep_playing.then_some(now_ms);
            }
            Some(prev_pos) if pos_ms == prev_pos => {
                if !keep_playing {
                    self.playing_since_ms = None;
                } else if wall_delta >= PLAY_STALL_RESET_MS {
                    // Stalled audio or OS sleep with no position progress: discard dead wall span.
                    self.playing_since_ms = Some(now_ms);
                }
            }
            Some(_) => {
                // Backward seek without explicit `on_seek`: add 0 ms and re-anchor.
                self.segment_start_pos_ms = Some(pos_ms);
                self.playing_since_ms = keep_playing.then_some(now_ms);
            }
            None => {
                self.segment_start_pos_ms = Some(pos_ms);
                self.playing_since_ms = keep_playing.then_some(now_ms);
            }
        }
    }

    fn build_request(&self, completed: bool, skipped: bool) -> MusicRecordPlayRequest {
        MusicRecordPlayRequest {
            track_ref: self.track_ref.clone(),
            client_play_id: Some(self.client_play_id.clone()),
            ms_played: self.accumulated_ms,
            completed,
            skipped,
            source_kind: self.source_kind.clone(),
            source_id: self.source_id.clone(),
        }
    }
}

/// Delay (ms) before automatically retrying a failed final play report once.
pub const FINAL_PLAY_REPORT_RETRY_DELAY_MS: u32 = 3_000;

/// Returns `true` when a failed `POST /api/hub/music/plays` should be retried once automatically.
///
/// Only the FINAL play report (`is_final == true`) retries, at most once (`attempt == 0`), when
/// the user is still signed in (`!signed_out`) and the failure was a network error (`err_status ==
/// 0`) or a 5xx server error (`500..=599`). Client errors (`4xx`), mid-song threshold reports
/// (which already retry on exit if unconfirmed), and signed-out sessions never retry.
pub fn should_retry_play_report(
    is_final: bool,
    attempt: u8,
    err_status: u16,
    signed_out: bool,
) -> bool {
    if !is_final || attempt > 0 || signed_out {
        return false;
    }
    err_status == 0 || (500..=599).contains(&err_status)
}

/// True when 4 hours have elapsed without user interaction during endless autoplay.
pub fn is_still_listening_due(now_ms: f64, last_interaction_ms: f64) -> bool {
    now_ms.is_finite()
        && last_interaction_ms.is_finite()
        && last_interaction_ms > 0.0
        && (now_ms - last_interaction_ms) >= STILL_LISTENING_IDLE_MS
}

/// True when a playback URL has expired or will expire within [`EXPIRY_SAFETY_MARGIN_MS`].
pub fn is_playback_expiring(expires_at_ms: Option<f64>, now_ms: f64) -> bool {
    match expires_at_ms {
        Some(exp) if exp.is_finite() && now_ms.is_finite() => {
            now_ms + EXPIRY_SAFETY_MARGIN_MS >= exp
        }
        _ => false,
    }
}

/// True when a media stream probe indicates the signed URL expired and must be re-extracted.
pub fn should_reextract_status(status: u16, has_reextract_header: bool) -> bool {
    status == 410 || status == 403 || has_reextract_header
}

/// True when the one-byte probe succeeded although the song just failed. YouTube can serve the
/// start of a file and refuse the rest, so the address deserves one replacement.
pub fn is_probe_inconclusive(status: u16) -> bool {
    (200..300).contains(&status)
}

/// How playback of the current track was initiated (controls automatic failure skipping).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MusicLoadOrigin {
    /// Explicitly requested by the user (tap track, Next/Prev, Jump, Play, Retry, Station).
    /// On failure, stays on the track and displays its error.
    #[default]
    UserInitiated,
    /// Reached automatically when the previous track finished or skipped past a bad track.
    /// On failure after retries, skips to the next entry up to [`MAX_CONSECUTIVE_AUTO_SKIP_FAILURES`].
    Automatic,
}

/// Stop automatic failure-skipping after this many consecutive track failures.
pub const MAX_CONSECUTIVE_AUTO_SKIP_FAILURES: u8 = 3;

/// Recovery action chosen when a track cannot be played after retries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureRecoveryAction {
    /// Advance automatically to `next_index` with a short notice and updated failure streak.
    AutoSkipNext {
        next_index: usize,
        consecutive_failures: u8,
    },
    /// Stop playback on the current track and show the error.
    ShowErrorAndStop { hit_limit: bool },
}

/// Returns `true` when requesting `requested_entry_id` should immediately pause the outgoing deck
/// before waiting on `/tracks/{ref}/play`.
///
/// Exception: on Apple mobile with the page hidden (lock-screen Next), stopping audio before the
/// next stream is ready can suspend the page in WebKit; keep the outgoing song audible until the
/// new stream is ready or fails, and ignore stale events from the outgoing entry.
pub fn should_stop_active_deck_on_switch(
    active_entry_id: Option<&str>,
    requested_entry_id: &str,
    is_apple_mobile: bool,
    document_hidden: bool,
) -> bool {
    let Some(active) = active_entry_id.filter(|s| !s.is_empty()) else {
        return false;
    };
    if active == requested_entry_id {
        return false;
    }
    !(is_apple_mobile && document_hidden)
}

/// Returns `true` only when a JS audio engine event's `event_entry_id` matches the currently
/// active queue entry (`current_entry_id`). Prevents stale time/ended/pause/playing/error events
/// from an outgoing deck from corrupting the newly selected track.
pub fn is_event_for_current_entry(event_entry_id: &str, current_entry_id: Option<&str>) -> bool {
    !event_entry_id.is_empty() && current_entry_id == Some(event_entry_id)
}

/// Returns `true` when coming back online should resume playback.
///
/// Resumes ONLY if the user actively wanted playback when the network dropped (or is still waiting
/// to play), a track is queued, Music is not on Listen Together local hold, and no other player
/// took the arbiter lease. A track that failed earlier while online MUST NOT auto-start on wake.
pub fn should_resume_on_network_online(
    wanted_when_offline: bool,
    wants_to_play_now: bool,
    has_current_track: bool,
    party_local_hold: bool,
    other_player_active: bool,
) -> bool {
    (wanted_when_offline || wants_to_play_now)
        && has_current_track
        && !party_local_hold
        && !other_player_active
}

/// Returns `true` when a `pause` event from `<audio>` came from outside the player engine
/// (headphones unplugged, phone call, another app) and should clear `wants_to_play` so controls
/// immediately show Play and resume on a single tap.
pub fn should_clear_wants_on_pause(is_external: bool, is_loading_new_track: bool) -> bool {
    is_external && !is_loading_new_track
}

/// Minimum backoff (10 s) before allowing the single look-ahead retry for a failed entry.
pub const LOOKAHEAD_RETRY_BACKOFF_MS: f64 = 10_000.0;
/// Maximum look-ahead failure attempts per entry before leaving loading to the real transition
/// (initial attempt + at most one retry after >= 10 s = 2 total look-ahead attempts).
pub const LOOKAHEAD_MAX_ATTEMPTS_PER_ENTRY: u8 = 2;

/// Tracks failed look-ahead resolutions (next-track preload or autoplay prefetch) keyed by
/// `entry_id` so a failing upstream resolution is never hammered on every `timeupdate` tick.
///
/// Policy: allow at most one look-ahead retry per entry, at least `10 s` after the first failure,
/// then leave it to the real load (or track-end advance for autoplay). Resets whenever the entry
/// or queue changes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LookaheadBackoff {
    entry_id: String,
    failures: u8,
    last_failure_ms: f64,
}

impl LookaheadBackoff {
    pub fn reset(&mut self) {
        self.entry_id.clear();
        self.failures = 0;
        self.last_failure_ms = 0.0;
    }

    /// Returns `true` when look-ahead for `entry_id` is allowed at `now_ms`.
    pub fn should_attempt(&self, entry_id: &str, now_ms: f64) -> bool {
        if entry_id.is_empty() {
            return false;
        }
        if self.entry_id != entry_id || self.failures == 0 {
            return true;
        }
        if self.failures >= LOOKAHEAD_MAX_ATTEMPTS_PER_ENTRY {
            return false;
        }
        now_ms.is_finite()
            && self.last_failure_ms.is_finite()
            && (now_ms - self.last_failure_ms) >= LOOKAHEAD_RETRY_BACKOFF_MS
    }

    /// Records a failed look-ahead attempt for `entry_id` at `now_ms`.
    pub fn record_failure(&mut self, entry_id: &str, now_ms: f64) {
        if self.entry_id == entry_id {
            self.failures = self.failures.saturating_add(1);
        } else {
            self.entry_id = entry_id.to_string();
            self.failures = 1;
        }
        self.last_failure_ms = now_ms;
    }

    /// Clears backoff state once `entry_id` succeeds.
    pub fn record_success(&mut self, entry_id: &str) {
        if self.entry_id == entry_id {
            self.reset();
        }
    }
}

/// Action returned by [`PrefsSyncTracker`] indicating whether a WebSocket sync or HTTP save
/// completion should update the live UI `prefs` signal, roll it back, or leave uncommitted local
/// edits untouched.
#[derive(Clone, Debug, PartialEq)]
pub enum PrefsSyncDecision {
    /// Leave the live `prefs` signal untouched (local unconfirmed edits are still newer, or this
    /// response belongs to a superseded/stale revision).
    IgnoreForUi,
    /// Apply the authoritative server envelope to the live `prefs` signal and audio engine.
    ApplyToUi(MusicPrefsEnvelope),
    /// The latest save failed; roll back the live `prefs` signal to the newest server-confirmed
    /// snapshot (`last_saved`) and notify the user.
    RollbackTo(MusicPrefsEnvelope),
}

/// Tracks unconfirmed local preference edits (`last_edit_seq > settled_seq`) against HTTP PUT
/// completions and `WsServerEvent::MusicPrefsSynced` broadcasts.
///
/// Guarantees:
/// - While local edits are unconfirmed, WS echoes of earlier PUTs never clobber `prefs`; they
///   only advance `last_saved` so any later rollback restores the newest server state.
/// - When the latest PUT settles, its reply wins unless an even newer revision from another device
///   arrived meanwhile (in which case that newer revision wins).
/// - A failed latest PUT clears pending state and rolls back to `last_saved` so future WS syncs
///   from other devices continue working instead of wedging.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PrefsSyncTracker {
    last_edit_seq: u64,
    settled_seq: u64,
    last_saved: MusicPrefsEnvelope,
    /// Fields changed here and not confirmed yet. Only these are sent, so a device never writes
    /// back an older value of a setting that was changed on another device.
    pending: serde_json::Map<String, serde_json::Value>,
}

/// Adds the fields that differ between `before` and `after` to `pending`. `section_prefs` is
/// compared section by section; a section that is gone is noted as `null`.
fn note_changed_prefs(
    pending: &mut serde_json::Map<String, serde_json::Value>,
    before: &MusicPrefs,
    after: &MusicPrefs,
) {
    use serde_json::Value;
    let as_map = |prefs: &MusicPrefs| match serde_json::to_value(prefs) {
        Ok(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    let old = as_map(before);
    for (key, value) in as_map(after) {
        let previous = old.get(&key);
        if previous == Some(&value) {
            continue;
        }
        let Value::Object(sections) = value else {
            pending.insert(key, value);
            continue;
        };
        let no_sections = serde_json::Map::new();
        let old_sections = previous.and_then(Value::as_object).unwrap_or(&no_sections);
        let Some(changed) = pending
            .entry(key)
            .or_insert_with(|| Value::Object(serde_json::Map::new()))
            .as_object_mut()
        else {
            continue;
        };
        for name in old_sections.keys() {
            if !sections.contains_key(name) {
                changed.insert(name.clone(), Value::Null);
            }
        }
        for (name, section) in sections {
            if old_sections.get(&name) != Some(&section) {
                changed.insert(name, section);
            }
        }
    }
}

impl PrefsSyncTracker {
    pub fn last_edit_seq(&self) -> u64 {
        self.last_edit_seq
    }

    pub fn settled_seq(&self) -> u64 {
        self.settled_seq
    }

    pub fn has_pending_local_edits(&self) -> bool {
        self.last_edit_seq > self.settled_seq
    }

    pub fn last_saved(&self) -> &MusicPrefsEnvelope {
        &self.last_saved
    }

    /// Records the initial `GET /api/hub/music/prefs` payload. Returns `true` if it should be
    /// applied to the live UI signal (always true unless local edits are already pending).
    pub fn hydrate(&mut self, env: MusicPrefsEnvelope) -> bool {
        if env.revision >= self.last_saved.revision {
            self.last_saved = env;
        }
        !self.has_pending_local_edits()
    }

    /// Starts a new local preference edit, returning its monotonic `save_seq`.
    pub fn begin_local_edit(&mut self, before: &MusicPrefs, after: &MusicPrefs) -> u64 {
        note_changed_prefs(&mut self.pending, before, after);
        self.last_edit_seq = self.last_edit_seq.saturating_add(1);
        self.last_edit_seq
    }

    /// The changed fields to send with the next save.
    pub fn pending_changes(&self) -> serde_json::Map<String, serde_json::Value> {
        self.pending.clone()
    }

    /// Handles an incoming `WsServerEvent::MusicPrefsSynced` snapshot.
    pub fn on_ws_synced(&mut self, incoming: MusicPrefsEnvelope) -> PrefsSyncDecision {
        if incoming.revision < self.last_saved.revision {
            return PrefsSyncDecision::IgnoreForUi;
        }
        self.last_saved = incoming.clone();
        if self.has_pending_local_edits() {
            PrefsSyncDecision::IgnoreForUi
        } else {
            PrefsSyncDecision::ApplyToUi(incoming)
        }
    }

    /// Handles a successful `PUT /api/hub/music/prefs` reply for `save_seq`.
    pub fn on_save_ok(&mut self, save_seq: u64, saved: MusicPrefsEnvelope) -> PrefsSyncDecision {
        if save_seq != self.last_edit_seq {
            if saved.revision >= self.last_saved.revision {
                self.last_saved = saved;
            }
            if save_seq > self.settled_seq {
                self.settled_seq = save_seq;
            }
            return PrefsSyncDecision::IgnoreForUi;
        }
        self.mark_flushed();
        if self.last_saved.revision > saved.revision {
            PrefsSyncDecision::ApplyToUi(self.last_saved.clone())
        } else {
            self.last_saved = saved.clone();
            PrefsSyncDecision::ApplyToUi(saved)
        }
    }

    /// Marks all pending local edits as flushed (used on `pagehide` / unload keepalive so
    /// restoring from bfcache never leaves WS sync wedged).
    pub fn mark_flushed(&mut self) {
        self.settled_seq = self.last_edit_seq;
        self.pending.clear();
    }

    /// Handles a failed `PUT /api/hub/music/prefs` for `save_seq`.
    pub fn on_save_err(&mut self, save_seq: u64) -> PrefsSyncDecision {
        if save_seq != self.last_edit_seq {
            return PrefsSyncDecision::IgnoreForUi;
        }
        // Clear pending state so subsequent WS syncs from other devices are never blocked.
        self.mark_flushed();
        PrefsSyncDecision::RollbackTo(self.last_saved.clone())
    }
}

/// Margin before track end (10 s) used to distinguish waiting at the end of a Listen Together
/// track from an explicit backward seek.
pub const PARTY_END_WAIT_SEEK_BACK_MARGIN_MS: u64 = 10_000;

/// Decides whether the local player should remain in the "waiting at the end of `waiting_entry_id`
/// for the Listen Together room to advance" state after an updated room snapshot arrives.
///
/// While `true`, `PartyEffect::SetPlaying(true)` and `PartyEffect::SeekMs` for that same entry
/// MUST be ignored so calling `play()` on an ended `<audio>` element never restarts the song from 0.
///
/// Returns `false` (clearing the wait) when:
/// - the room is paused (e.g. the last song in the queue ended and the server paused at the end),
/// - the room moved to a different entry (or the queue became empty),
/// - someone seeked back clearly before the end (more than 10 s before the effective track end).
pub fn should_keep_party_end_wait(
    waiting_entry_id: Option<&str>,
    actual_ended_ms: u64,
    room_entry_id: Option<&str>,
    room_is_paused: bool,
    room_expected_pos_ms: u64,
    listed_duration_ms: u64,
) -> bool {
    let Some(waiting) = waiting_entry_id.filter(|s| !s.is_empty()) else {
        return false;
    };
    if room_is_paused || room_entry_id != Some(waiting) {
        return false;
    }
    let effective_end_ms = match (listed_duration_ms > 0, actual_ended_ms > 0) {
        (true, true) => listed_duration_ms.min(actual_ended_ms),
        (true, false) => listed_duration_ms,
        (false, true) => actual_ended_ms,
        (false, false) => 0,
    };
    if effective_end_ms == 0 {
        return true;
    }
    let seek_back_cutoff = if effective_end_ms > PARTY_END_WAIT_SEEK_BACK_MARGIN_MS {
        effective_end_ms - PARTY_END_WAIT_SEEK_BACK_MARGIN_MS
    } else {
        effective_end_ms / 2
    };
    room_expected_pos_ms >= seek_back_cutoff
}

/// Decides whether a terminal load/playback failure should automatically skip to the next song or
/// stop and display the error.
///
/// - In a Listen Together room (`in_party`), NEVER skips locally.
/// - While offline, NEVER burns through the queue.
/// - User-tapped songs (`UserInitiated`) stay on the track and show their error.
/// - Automatically-reached songs (`Automatic`) skip to `next_different_index` until
///   [`MAX_CONSECUTIVE_AUTO_SKIP_FAILURES`] failures occur in a row, then stop.
pub fn decide_failure_recovery(
    origin: MusicLoadOrigin,
    in_party: bool,
    offline: bool,
    consecutive_auto_failures: u8,
    next_different_index: Option<usize>,
) -> FailureRecoveryAction {
    if in_party || offline || origin != MusicLoadOrigin::Automatic {
        return FailureRecoveryAction::ShowErrorAndStop { hit_limit: false };
    }
    let next_failures = consecutive_auto_failures.saturating_add(1);
    if next_failures >= MAX_CONSECUTIVE_AUTO_SKIP_FAILURES {
        return FailureRecoveryAction::ShowErrorAndStop { hit_limit: true };
    }
    match next_different_index {
        Some(next_index) => FailureRecoveryAction::AutoSkipNext {
            next_index,
            consecutive_failures: next_failures,
        },
        None => FailureRecoveryAction::ShowErrorAndStop { hit_limit: false },
    }
}

/// Formats `EQ` bands as a compact comma-separated string for the JS bridge.
pub fn eq_bands_to_csv(bands: &[i16; MUSIC_EQ_BAND_COUNT]) -> String {
    bands
        .iter()
        .map(i16::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// Keyboard shortcuts for the persistent Music player (consistent with McHub's Jellyfin & Tube
/// shortcuts).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MusicShortcut {
    TogglePlay,
    Pause,
    SeekByMs(i64),
    NextTrack,
    PrevTrack,
    ToggleMute,
    VolumeDelta(f64),
    Slower,
    Faster,
    ToggleShuffle,
    CycleRepeat,
    SeekPercent(u8),
    Escape,
}

/// True when `key` is a hardware media key.
pub fn is_media_shortcut_key(key: &str) -> bool {
    matches!(
        key,
        "MediaPlayPause" | "MediaTrackNext" | "MediaTrackPrevious" | "MediaStop"
    )
}

/// Maps a keyboard event to a [`MusicShortcut`].
///
/// Scope:
/// - Outside Music pages and outside the player (`extended_scope == false`), ONLY hardware media
///   keys (`MediaPlayPause`, `MediaTrackNext`, `MediaTrackPrevious`, `MediaStop`) and `Escape`
///   (for open Music overlays) are handled.
/// - On `/music/*` pages, in Now Playing, or when focus is inside `.mu-host`
///   (`extended_scope == true`), letter, number, Space, and playback shortcuts apply.
pub fn music_shortcut_for(key: &str, shift: bool, extended_scope: bool) -> Option<MusicShortcut> {
    match key {
        "Escape" => return Some(MusicShortcut::Escape),
        "MediaPlayPause" => return Some(MusicShortcut::TogglePlay),
        "MediaTrackNext" => return Some(MusicShortcut::NextTrack),
        "MediaTrackPrevious" => return Some(MusicShortcut::PrevTrack),
        "MediaStop" => return Some(MusicShortcut::Pause),
        _ => {}
    }
    if !extended_scope {
        return None;
    }
    match key {
        " " | "k" | "K" => Some(MusicShortcut::TogglePlay),
        "j" | "J" => Some(MusicShortcut::SeekByMs(-10_000)),
        "l" | "L" => Some(MusicShortcut::SeekByMs(10_000)),
        "ArrowLeft" => Some(MusicShortcut::SeekByMs(-5_000)),
        "ArrowRight" => Some(MusicShortcut::SeekByMs(5_000)),
        "N" if shift => Some(MusicShortcut::NextTrack),
        "P" if shift => Some(MusicShortcut::PrevTrack),
        "]" => Some(MusicShortcut::NextTrack),
        "[" => Some(MusicShortcut::PrevTrack),
        "m" | "M" => Some(MusicShortcut::ToggleMute),
        "ArrowUp" => Some(MusicShortcut::VolumeDelta(0.05)),
        "ArrowDown" => Some(MusicShortcut::VolumeDelta(-0.05)),
        "<" => Some(MusicShortcut::Slower),
        ">" => Some(MusicShortcut::Faster),
        "s" | "S" => Some(MusicShortcut::ToggleShuffle),
        "r" | "R" => Some(MusicShortcut::CycleRepeat),
        "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" => {
            let digit = key.as_bytes()[0] - b'0';
            Some(MusicShortcut::SeekPercent(digit))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_power_crossfade_preserves_constant_power() {
        for step in 0..=20 {
            let t = f64::from(step) / 20.0;
            let (out_g, in_g) = equal_power_gains(t);
            let power = out_g * out_g + in_g * in_g;
            assert!(
                (power - 1.0).abs() < 1e-9,
                "power at t={t} was {power}, expected 1.0"
            );
        }
        assert_eq!(equal_power_gains(0.0), (1.0, 0.0));
        assert!((equal_power_gains(1.0).0).abs() < 1e-9);
        assert!((equal_power_gains(1.0).1 - 1.0).abs() < 1e-9);
    }

    #[test]
    fn sound_check_normalizes_both_youtube_relative_and_demo_lufs() {
        assert_eq!(sound_check_gain_db(Some(500), false), 0.0);
        assert_eq!(sound_check_gain_db(None, true), 0.0);
        // YouTube loud pop track (+5.25 dB over -14 LUFS) -> attenuated -5.25 dB.
        assert!((sound_check_gain_db(Some(525), true) - (-5.25)).abs() < 1e-6);
        // YouTube quiet track (-6.2 dB under -14 LUFS) -> clamped to +6.0 dB boost.
        assert!((sound_check_gain_db(Some(-620), true) - 6.0).abs() < 1e-6);
        // Demo absolute LUFS clips centered on -16 LUFS:
        assert!((sound_check_gain_db(Some(-1600), true) - 0.0).abs() < 1e-6);
        assert!((sound_check_gain_db(Some(-1200), true) - (-4.0)).abs() < 1e-6);
        assert!((sound_check_gain_db(Some(-2100), true) - 5.0).abs() < 1e-6);
        assert!((sound_check_linear_gain(Some(-1600), true) - 1.0).abs() < 1e-6);
        assert!(sound_check_linear_gain(Some(-2100), true) > 1.7);
        assert!(sound_check_linear_gain(Some(600), true) < 0.51);
    }

    #[test]
    fn web_audio_never_created_on_ios_and_only_when_needed_elsewhere() {
        assert!(!needs_web_audio(true, true, true, true));
        assert!(!needs_web_audio(false, false, false, true));
        assert!(!needs_web_audio(false, false, true, false));
        assert!(needs_web_audio(false, true, false, false));
        assert!(needs_web_audio(false, false, true, true));
    }

    #[test]
    fn effective_crossfade_respects_ios_party_repeat_one_and_short_tracks() {
        assert_eq!(
            effective_crossfade_ms(6000, 180_000, 180_000, true, false, false),
            0
        );
        assert_eq!(
            effective_crossfade_ms(6000, 180_000, 180_000, false, true, false),
            0
        );
        assert_eq!(
            effective_crossfade_ms(6000, 180_000, 180_000, false, false, true),
            0
        );
        assert_eq!(
            effective_crossfade_ms(0, 180_000, 180_000, false, false, false),
            0
        );
        assert_eq!(
            effective_crossfade_ms(6000, 180_000, 180_000, false, false, false),
            6000
        );
        // Clamped to 1/3 of shorter track (12s / 3 = 4s).
        assert_eq!(
            effective_crossfade_ms(8000, 28_000, 12_000, false, false, false),
            4000
        );
    }

    #[test]
    fn preload_window_only_fires_in_last_20s_plus_crossfade_and_after_skip_floor() {
        // 3-minute song, no crossfade -> preload only at <= 20s remaining (pos >= 160s).
        assert!(!should_preload_next(10_000, 180_000, 0, false, false));
        assert!(!should_preload_next(159_000, 180_000, 0, false, false));
        assert!(should_preload_next(160_000, 180_000, 0, false, false));

        // 3-minute song, 6s crossfade -> preload at <= 26s remaining (pos >= 154s).
        assert!(!should_preload_next(153_000, 180_000, 6_000, false, false));
        assert!(should_preload_next(154_000, 180_000, 6_000, false, false));

        // On iOS, crossfade is ignored in preload window (strictly 20s).
        assert!(!should_preload_next(155_000, 180_000, 6_000, true, false));
        assert!(should_preload_next(160_000, 180_000, 6_000, true, false));

        // Rapid skip protection: even on a 15s track, do not preload before 1.5s elapsed.
        assert!(!should_preload_next(500, 15_000, 0, false, false));
        assert!(should_preload_next(1_600, 15_000, 0, false, false));
    }

    #[test]
    fn skip_debounce_cancels_and_settles_within_1500ms() {
        assert_eq!(skip_debounce_delay_ms(10_000.0, None), 0);
        assert_eq!(
            skip_debounce_delay_ms(10_400.0, Some(10_000.0)),
            SKIP_DEBOUNCE_SETTLE_MS
        );
        assert_eq!(
            skip_debounce_delay_ms(11_499.0, Some(10_000.0)),
            SKIP_DEBOUNCE_SETTLE_MS
        );
        assert_eq!(skip_debounce_delay_ms(11_500.0, Some(10_000.0)), 0);
    }

    #[test]
    fn defects2_3_4_load_gate_intent_and_resume_position() {
        // Losing playback lease while waiting on /play must NOT start playback.
        assert!(!should_start_after_load(true, true, false));
        // Pressing Pause while waiting on /play must NOT start playback.
        assert!(!should_start_after_load(true, false, true));
        assert!(should_start_after_load(true, true, true));
        assert!(!should_start_after_load(false, true, true));

        // What the play button shows:
        assert!(is_effectively_playing(false, true));
        assert!(is_effectively_playing(true, false));
        assert!(!is_effectively_playing(false, false));

        // A restored position is kept:
        assert_eq!(initial_resume_position_ms(47_500, 180_000), 47_500);
        assert_eq!(initial_resume_position_ms(180_000, 180_000), 179_500);
        assert_eq!(initial_resume_position_ms(12_000, 0), 12_000);
    }

    #[test]
    fn play_tracker_sends_threshold_then_final_report_with_same_id_and_completed() {
        // 30 s demo track -> threshold is 15 s (50 %); 4-minute track -> 30 s; odd ms rounds up.
        assert_eq!(play_count_threshold_ms(30_000), 15_000);
        assert_eq!(play_count_threshold_ms(240_000), 30_000);
        assert_eq!(play_count_threshold_ms(25_001), 12_501);

        let mut tracker = PlayTracker::default();
        tracker.start("q_1", "trk_song1", "album:alb_1", 30_000, "pl_1", 0, 1.0);
        tracker.on_playing(0, 1.0, 1_000.0);

        // Steady 1 s ticks: threshold report fires once at 15 s with completed = false.
        let mut threshold_req = None;
        for sec in 1..=25u64 {
            if let Some(req) = tracker.on_time_update(
                sec * 1_000,
                30_000,
                true,
                1.0,
                1_000.0 + (sec * 1_000) as f64,
            ) {
                assert!(
                    threshold_req.is_none(),
                    "threshold report must only fire once"
                );
                threshold_req = Some(req);
            }
        }
        let r1 = threshold_req.expect("threshold report should fire at 15 s");
        assert_eq!(r1.track_ref, "trk_song1");
        assert_eq!(r1.client_play_id.as_deref(), Some("pl_1"));
        assert_eq!(r1.ms_played, 15_000);
        assert!(!r1.completed);
        assert!(!r1.skipped);
        assert_eq!(r1.source_kind.as_deref(), Some("album"));
        assert_eq!(r1.source_id.as_deref(), Some("alb_1"));
        tracker.mark_confirmed("pl_1", r1.ms_played, r1.completed);

        // Natural end at 30 s sends the final report with the SAME client_play_id, full
        // ms_played (30_000), and completed = true.
        let r2 = tracker
            .on_exit(PlayExitReason::NaturalEnd, 30_000, 31_000.0)
            .expect("natural end must send final report with updated ms_played & completed");
        assert_eq!(r2.client_play_id.as_deref(), Some("pl_1"));
        assert_eq!(r2.ms_played, 30_000);
        assert!(r2.completed);
        assert!(!r2.skipped);

        // Tracker is cleared after exit: no third report is possible.
        assert!(tracker
            .on_exit(PlayExitReason::NonSkipExit, 30_000, 32_000.0)
            .is_none());
    }

    #[test]
    fn play_tracker_suppresses_unchanged_final_report_and_retries_unconfirmed() {
        // 1. Confirmed at 30 s, immediately paused, then closed -> nothing changed -> NO report.
        let mut tracker = PlayTracker::default();
        tracker.start("q_1", "trk_song1", "album:alb_1", 240_000, "pl_a", 0, 1.0);
        tracker.on_playing(0, 1.0, 0.0);
        let r1 = tracker
            .on_time_update(30_000, 240_000, true, 1.0, 30_000.0)
            .expect("threshold at 30 s");
        tracker.on_paused(30_000, 30_000.0);
        tracker.mark_confirmed("pl_a", r1.ms_played, false);

        assert!(tracker.on_unload_beacon(30_000, 35_000.0).is_none());
        assert!(tracker
            .on_exit(PlayExitReason::NonSkipExit, 30_000, 40_000.0)
            .is_none());

        // 2. Same scenario but threshold POST was NOT confirmed -> exit MUST still send report.
        tracker.start("q_1", "trk_song1", "album:alb_1", 240_000, "pl_b", 0, 1.0);
        tracker.on_playing(0, 1.0, 0.0);
        assert!(tracker
            .on_time_update(30_000, 240_000, true, 1.0, 30_000.0)
            .is_some());
        tracker.on_paused(30_000, 30_000.0);
        let fallback = tracker
            .on_exit(PlayExitReason::NonSkipExit, 30_000, 35_000.0)
            .expect("unconfirmed play must emit final report on exit");
        assert_eq!(fallback.client_play_id.as_deref(), Some("pl_b"));
        assert_eq!(fallback.ms_played, 30_000);
        assert!(!fallback.completed);

        // 3. Confirmed at 30 s, user listens 12 s more, then presses Previous -> final report sent.
        tracker.start("q_1", "trk_song1", "album:alb_1", 240_000, "pl_c", 0, 1.0);
        tracker.on_playing(0, 1.0, 0.0);
        assert!(tracker
            .on_time_update(30_000, 240_000, true, 1.0, 30_000.0)
            .is_some());
        tracker.mark_confirmed("pl_c", 30_000, false);
        let final_prev = tracker
            .on_exit(PlayExitReason::UserPrev, 42_000, 42_000.0)
            .expect("extra listening after threshold must emit final report on Prev");
        assert_eq!(final_prev.client_play_id.as_deref(), Some("pl_c"));
        assert_eq!(final_prev.ms_played, 42_000);
        assert!(!final_prev.completed);
        assert!(!final_prev.skipped);

        // 4. Confirmed at 15 s (completed=false) on 30 s song; immediately reaches natural end at
        //    same accumulated_ms -> completed flipped to true so final report MUST still be sent.
        tracker.start("q_1", "trk_short", "album:alb_1", 30_000, "pl_d", 0, 1.0);
        tracker.on_playing(0, 1.0, 0.0);
        tracker.on_seek(0, 15_000, 0.0);
        assert!(tracker
            .on_time_update(30_000, 30_000, true, 1.0, 15_000.0)
            .is_some());
        tracker.mark_confirmed("pl_d", 15_000, false);
        let end_flip = tracker
            .on_exit(PlayExitReason::NaturalEnd, 30_000, 15_000.0)
            .expect("completed=true transition must emit final report even if ms_played unchanged");
        assert!(end_flip.completed);
        assert_eq!(end_flip.ms_played, 15_000);
    }

    #[test]
    fn play_tracker_seeking_adds_nothing_and_jumping_to_end_never_completes() {
        let mut tracker = PlayTracker::default();
        tracker.start("q_1", "trk_song1", "album:alb_1", 30_000, "pl_seek", 0, 1.0);
        tracker.on_playing(0, 1.0, 0.0);

        // Explicit seek straight to 29.5 s adds 0 ms; playing final 500 ms does NOT complete.
        tracker.on_seek(0, 29_500, 0.0);
        assert_eq!(tracker.accumulated_ms(), 0);
        assert!(tracker
            .on_time_update(30_000, 30_000, true, 1.0, 500.0)
            .is_none());
        assert_eq!(tracker.accumulated_ms(), 500);
        assert!(tracker
            .on_exit(PlayExitReason::NaturalEnd, 30_000, 500.0)
            .is_none());

        // Untracked DOM seek (pos jumps 0 -> 28_000 in 200 ms wall) adds 0 ms and does NOT complete.
        tracker.start(
            "q_1",
            "trk_song1",
            "album:alb_1",
            30_000,
            "pl_untracked",
            0,
            1.0,
        );
        tracker.on_playing(0, 1.0, 0.0);
        assert!(tracker
            .on_time_update(28_000, 30_000, true, 1.0, 200.0)
            .is_none());
        assert_eq!(tracker.accumulated_ms(), 0);
        assert!(tracker
            .on_exit(PlayExitReason::NaturalEnd, 30_000, 2_200.0)
            .is_none());

        // Rewinding backwards adds 0 ms for the jump, then subsequent listening counts normally.
        tracker.start(
            "q_1",
            "trk_song1",
            "album:alb_1",
            30_000,
            "pl_rewind",
            0,
            1.0,
        );
        tracker.on_playing(0, 1.0, 0.0);
        assert!(tracker
            .on_time_update(10_000, 30_000, true, 1.0, 10_000.0)
            .is_none());
        assert_eq!(tracker.accumulated_ms(), 10_000);
        tracker.on_seek(10_000, 2_000, 10_000.0);
        assert_eq!(tracker.accumulated_ms(), 10_000);
        let req = tracker
            .on_time_update(7_000, 30_000, true, 1.0, 15_000.0)
            .expect("10s + 5s after rewind reaches 15s threshold");
        assert_eq!(req.ms_played, 15_000);
    }

    #[test]
    fn play_tracker_loses_zero_time_across_hidden_tab_slow_ticks_rate_changes_and_ignores_sleep() {
        // 1. Hidden tab / slow machine: sparse ticks (every 6 s, then a 12 s gap) lose 0 ms.
        let mut tracker = PlayTracker::default();
        tracker.start(
            "q_1",
            "trk_long",
            "playlist:pl_1",
            240_000,
            "pl_sparse",
            0,
            1.0,
        );
        tracker.on_playing(0, 1.0, 0.0);
        assert!(tracker
            .on_time_update(6_000, 240_000, true, 1.0, 6_000.0)
            .is_none());
        assert!(tracker
            .on_time_update(18_000, 240_000, true, 1.0, 18_000.0)
            .is_none());
        let req = tracker
            .on_time_update(30_000, 240_000, true, 1.0, 30_000.0)
            .expect("30 s across sparse ticks must cross threshold with zero time lost");
        assert_eq!(req.ms_played, 30_000);

        // 2. Playback rate changes: 10 s @ 1.0x + 10 s @ 2.0x (20 s audio) + 10 s @ 0.5x (5 s audio)
        //    = exact 30_000 ms actually heard.
        tracker.start("q_2", "trk_rate", "album:alb_2", 240_000, "pl_rate", 0, 1.0);
        tracker.on_playing(0, 1.0, 0.0);
        assert!(tracker
            .on_time_update(10_000, 240_000, true, 1.0, 10_000.0)
            .is_none());
        assert_eq!(tracker.accumulated_ms(), 10_000);

        tracker.on_rate_change(10_000, 2.0, 10_000.0);
        // 10 s wall at 2.0x advances audio by 20 s (10s -> 30s); old 2.5s cap would have dropped this!
        assert!(tracker
            .on_time_update(30_000, 240_000, true, 2.0, 20_000.0)
            .is_none());
        assert_eq!(tracker.accumulated_ms(), 20_000);

        tracker.on_rate_change(30_000, 0.5, 20_000.0);
        // 10 s wall at 0.5x advances audio by 5 s (30s -> 35s).
        let rate_req = tracker
            .on_time_update(35_000, 240_000, true, 0.5, 30_000.0)
            .expect("30 s real listening across 1x/2x/0.5x must cross threshold");
        assert_eq!(rate_req.ms_played, 30_000);

        // 3. Paused time & OS sleep (audio position stalled) add 0 ms.
        tracker.on_paused(35_000, 30_000.0);
        assert!(tracker
            .on_time_update(35_000, 240_000, false, 0.5, 90_000.0)
            .is_none());
        assert_eq!(tracker.accumulated_ms(), 30_000);

        tracker.on_playing(35_000, 1.0, 90_000.0);
        // Laptop sleeps 2 minutes while position stays at 35_000 -> adds 0 ms.
        assert!(tracker
            .on_time_update(35_000, 240_000, true, 1.0, 210_000.0)
            .is_none());
        assert_eq!(tracker.accumulated_ms(), 30_000);
        // Normal playback resumes for 5 s -> adds exact 5_000 ms.
        assert!(tracker
            .on_time_update(40_000, 240_000, true, 1.0, 215_000.0)
            .is_none());
        assert_eq!(tracker.accumulated_ms(), 35_000);
    }

    #[test]
    fn play_tracker_skip_rules_and_beacon_deduplication() {
        let mut tracker = PlayTracker::default();

        // < 1 s heard on UserSkip -> NOT a skip.
        tracker.start("q_1", "trk_1", "album:alb_1", 180_000, "pl_s1", 0, 1.0);
        tracker.on_playing(0, 1.0, 0.0);
        assert!(tracker
            .on_exit(PlayExitReason::UserSkip, 900, 900.0)
            .is_none());

        // 4.5 s heard on UserSkip (< 30 s threshold) -> skipped = true with real ms_played.
        tracker.start("q_2", "trk_2", "album:alb_1", 180_000, "pl_s2", 0, 1.0);
        tracker.on_playing(0, 1.0, 0.0);
        let skip_req = tracker
            .on_exit(PlayExitReason::UserSkip, 4_500, 4_500.0)
            .expect("leaving via Next/pick at 4.5 s must report skipped=true");
        assert_eq!(skip_req.client_play_id.as_deref(), Some("pl_s2"));
        assert_eq!(skip_req.ms_played, 4_500);
        assert!(skip_req.skipped);
        assert!(!skip_req.completed);

        // NonSkipExit (error, auto-skip bad song, someone else's room change, close, sign-out)
        // and UserPrev below threshold -> NOT a skip.
        for reason in [
            PlayExitReason::NonSkipExit,
            PlayExitReason::UserPrev,
            PlayExitReason::NaturalEnd,
        ] {
            tracker.start("q_3", "trk_3", "album:alb_1", 180_000, "pl_ns", 0, 1.0);
            tracker.on_playing(0, 1.0, 0.0);
            assert!(
                tracker.on_exit(reason, 8_000, 8_000.0).is_none(),
                "{reason:?} below threshold must not emit a skip"
            );
        }

        // Unload beacon below threshold -> NOT a skip.
        tracker.start("q_4", "trk_4", "album:alb_1", 180_000, "pl_u1", 0, 1.0);
        tracker.on_playing(0, 1.0, 0.0);
        assert!(tracker.on_unload_beacon(8_000, 8_000.0).is_none());

        // UserSkip AFTER threshold (35 s) -> final non-skip play report, NEVER skipped=true.
        tracker.start("q_5", "trk_5", "album:alb_1", 180_000, "pl_post", 0, 1.0);
        tracker.on_playing(0, 1.0, 0.0);
        assert!(tracker
            .on_time_update(30_000, 180_000, true, 1.0, 30_000.0)
            .is_some());
        tracker.mark_confirmed("pl_post", 30_000, false);
        let post_skip = tracker
            .on_exit(PlayExitReason::UserSkip, 35_000, 35_000.0)
            .expect("UserSkip after threshold emits final non-skip report");
        assert!(!post_skip.skipped);
        assert!(!post_skip.completed);
        assert_eq!(post_skip.ms_played, 35_000);

        // Unload beacon deduplication: beacon at 45 s suppresses redundant immediate close_player exit,
        // and hidden beacon stays silent once threshold is already confirmed.
        tracker.start("q_6", "trk_6", "album:alb_1", 180_000, "pl_bcn", 0, 1.0);
        tracker.on_playing(0, 1.0, 0.0);
        assert!(tracker
            .on_time_update(30_000, 180_000, true, 1.0, 30_000.0)
            .is_some());
        tracker.mark_confirmed("pl_bcn", 30_000, false);
        assert!(tracker.on_hidden_beacon(35_000, 35_000.0).is_none());
        let b1 = tracker
            .on_unload_beacon(45_000, 45_000.0)
            .expect("pagehide unload beacon sends updated ms_played");
        assert_eq!(b1.ms_played, 45_000);
        assert!(!b1.skipped);
        assert!(!b1.completed);
        assert!(tracker.on_unload_beacon(45_000, 45_000.0).is_none());
        assert!(tracker
            .on_exit(PlayExitReason::NonSkipExit, 45_000, 45_000.0)
            .is_none());
    }

    #[test]
    fn play_tracker_preserves_id_on_mid_song_reload_and_mints_fresh_on_repeat_one() {
        let mut tracker = PlayTracker::default();
        tracker.start("q_1", "trk_1", "album:alb_1", 40_000, "pl_r1", 0, 1.0);
        tracker.on_playing(0, 1.0, 0.0);
        assert!(tracker
            .on_time_update(15_000, 40_000, true, 1.0, 15_000.0)
            .is_none());
        assert_eq!(tracker.accumulated_ms(), 15_000);

        // Mid-song 410 stream re-extract on the same entry preserves `client_play_id` and progress.
        tracker.on_paused(15_000, 15_000.0);
        tracker.on_reloaded(15_000, 40_000, 1.0);
        assert_eq!(tracker.client_play_id(), "pl_r1");
        assert!(tracker.is_tracking_entry("q_1"));
        tracker.on_playing(15_000, 1.0, 20_000.0);
        let req = tracker
            .on_time_update(20_000, 40_000, true, 1.0, 25_000.0)
            .expect("15 s before reload + 5 s after reload reaches 20 s threshold");
        assert_eq!(req.client_play_id.as_deref(), Some("pl_r1"));
        assert_eq!(req.ms_played, 20_000);
        tracker.mark_confirmed("pl_r1", 20_000, false);

        // Natural end finishes pl_r1 with completed=true; Repeat One starts a brand-new pl_r2.
        let end1 = tracker
            .on_exit(PlayExitReason::NaturalEnd, 40_000, 45_000.0)
            .expect("natural end final report");
        assert_eq!(end1.client_play_id.as_deref(), Some("pl_r1"));
        assert!(end1.completed);
        assert_eq!(end1.ms_played, 40_000);

        tracker.start("q_1", "trk_1", "album:alb_1", 40_000, "pl_r2", 0, 1.0);
        assert_eq!(tracker.client_play_id(), "pl_r2");
        assert_eq!(tracker.accumulated_ms(), 0);
        assert!(!tracker.is_reported());
    }

    #[test]
    fn eq_presets_rates_shortcuts_and_expiry_helpers_are_valid() {
        assert_eq!(EQ_PRESETS.len(), 16);
        assert_eq!(find_eq_preset("flat").unwrap().bands, [0; 10]);
        assert!(find_eq_preset("Bass_Booster").is_some());
        assert_eq!(eq_bands_to_csv(&[0; 10]), "0,0,0,0,0,0,0,0,0,0");

        assert_eq!(clamp_playback_rate(0.1), 0.5);
        assert_eq!(clamp_playback_rate(5.0), 2.0);
        assert_eq!(clamp_playback_rate(f64::NAN), 1.0);
        assert_eq!(step_playback_rate(1.0, true), 1.1);
        assert_eq!(step_playback_rate(1.0, false), 0.9);
        assert_eq!(step_playback_rate(2.0, true), 2.0);
        assert_eq!(step_playback_rate(0.5, false), 0.5);

        assert!(is_still_listening_due(
            STILL_LISTENING_IDLE_MS + 1000.0,
            1000.0
        ));
        assert!(!is_still_listening_due(STILL_LISTENING_IDLE_MS, 1000.0));
        assert!(is_playback_expiring(Some(50_000.0), 25_000.0));
        assert!(!is_playback_expiring(Some(100_000.0), 25_000.0));
        assert!(should_reextract_status(410, false));
        assert!(should_reextract_status(200, true));
        assert!(!should_reextract_status(200, false));
        assert!(is_probe_inconclusive(206));
        assert!(!is_probe_inconclusive(0) && !is_probe_inconclusive(410));

        assert_eq!(
            music_shortcut_for(" ", false, true),
            Some(MusicShortcut::TogglePlay)
        );
        assert_eq!(music_shortcut_for(" ", false, false), None);
        assert_eq!(
            music_shortcut_for("Escape", false, false),
            Some(MusicShortcut::Escape)
        );
        assert_eq!(
            music_shortcut_for("N", true, true),
            Some(MusicShortcut::NextTrack)
        );
        assert_eq!(music_shortcut_for("n", false, true), None);
        assert_eq!(
            music_shortcut_for("]", false, true),
            Some(MusicShortcut::NextTrack)
        );
        assert_eq!(
            music_shortcut_for("5", false, true),
            Some(MusicShortcut::SeekPercent(5))
        );
    }

    #[test]
    fn switching_tracks_stops_outgoing_deck_except_ios_hidden_and_filters_stale_events() {
        // Desktop / Android / visible iOS: stop the old deck immediately when switching entries.
        assert!(should_stop_active_deck_on_switch(
            Some("q_1"),
            "q_2",
            false,
            false
        ));
        assert!(should_stop_active_deck_on_switch(
            Some("q_1"),
            "q_2",
            false,
            true
        ));
        assert!(should_stop_active_deck_on_switch(
            Some("q_1"),
            "q_2",
            true,
            false
        ));
        // Exception: Apple mobile with page hidden (lock-screen Next) keeps audio alive until ready/failed.
        assert!(!should_stop_active_deck_on_switch(
            Some("q_1"),
            "q_2",
            true,
            true
        ));
        // Same entry or no loaded entry does not trigger a switch-stop.
        assert!(!should_stop_active_deck_on_switch(
            Some("q_1"),
            "q_1",
            false,
            false
        ));
        assert!(!should_stop_active_deck_on_switch(
            None, "q_2", false, false
        ));
        assert!(!should_stop_active_deck_on_switch(
            Some(""),
            "q_2",
            false,
            false
        ));

        // Stale deck events from an outgoing entry are always ignored.
        assert!(is_event_for_current_entry("q_2", Some("q_2")));
        assert!(!is_event_for_current_entry("q_1", Some("q_2")));
        assert!(!is_event_for_current_entry("", Some("q_2")));
        assert!(!is_event_for_current_entry("q_2", None));
    }

    #[test]
    fn online_recovery_only_resumes_when_user_wanted_playback_before_drop() {
        // Song failed an hour ago while online -> wants=false, wanted_when_offline=false -> must NOT start.
        assert!(!should_resume_on_network_online(
            false, false, true, false, false
        ));
        // Playing when network dropped, network error cleared wants_to_play -> explicit flag resumes.
        assert!(should_resume_on_network_online(
            true, false, true, false, false
        ));
        // Still actively trying to play when network returns -> resumes.
        assert!(should_resume_on_network_online(
            false, true, true, false, false
        ));
        // Respects empty queue, Listen Together local hold, and arbiter takeover by YouTube/Jellyfin.
        assert!(!should_resume_on_network_online(
            true, true, false, false, false
        ));
        assert!(!should_resume_on_network_online(
            true, true, true, true, false
        ));
        assert!(!should_resume_on_network_online(
            true, true, true, false, true
        ));
    }

    #[test]
    fn external_pause_clears_play_intent_while_internal_and_loading_pauses_do_not() {
        assert!(should_clear_wants_on_pause(true, false));
        assert!(!should_clear_wants_on_pause(false, false));
        assert!(!should_clear_wants_on_pause(true, true));
        assert!(!should_clear_wants_on_pause(false, true));
    }

    #[test]
    fn automatic_failure_skips_up_to_three_consecutive_failures_and_respects_taps_and_rooms() {
        // User-tapped song stays and shows error immediately.
        assert_eq!(
            decide_failure_recovery(MusicLoadOrigin::UserInitiated, false, false, 0, Some(2)),
            FailureRecoveryAction::ShowErrorAndStop { hit_limit: false }
        );
        // Listen Together room NEVER skips locally.
        assert_eq!(
            decide_failure_recovery(MusicLoadOrigin::Automatic, true, false, 0, Some(2)),
            FailureRecoveryAction::ShowErrorAndStop { hit_limit: false }
        );
        // Offline NEVER burns through the queue.
        assert_eq!(
            decide_failure_recovery(MusicLoadOrigin::Automatic, false, true, 0, Some(2)),
            FailureRecoveryAction::ShowErrorAndStop { hit_limit: false }
        );
        // Automatic 1st & 2nd consecutive failures skip to next track.
        assert_eq!(
            decide_failure_recovery(MusicLoadOrigin::Automatic, false, false, 0, Some(2)),
            FailureRecoveryAction::AutoSkipNext {
                next_index: 2,
                consecutive_failures: 1,
            }
        );
        assert_eq!(
            decide_failure_recovery(MusicLoadOrigin::Automatic, false, false, 1, Some(3)),
            FailureRecoveryAction::AutoSkipNext {
                next_index: 3,
                consecutive_failures: 2,
            }
        );
        // 3rd consecutive failure stops playback cleanly.
        assert_eq!(
            decide_failure_recovery(MusicLoadOrigin::Automatic, false, false, 2, Some(4)),
            FailureRecoveryAction::ShowErrorAndStop { hit_limit: true }
        );
        // No distinct next track (end of queue or Repeat One) stops without looping.
        assert_eq!(
            decide_failure_recovery(MusicLoadOrigin::Automatic, false, false, 0, None),
            FailureRecoveryAction::ShowErrorAndStop { hit_limit: false }
        );
    }

    #[test]
    fn party_end_wait_blocks_restart_until_advance_pause_or_explicit_seek_back() {
        // 1. Audio shorter than listed length (28s actual vs 45s listed): room still on `e1`
        //    at 28s..35s while server waits for 10s window -> keep waiting (ignore SetPlaying/Seek).
        assert!(should_keep_party_end_wait(
            Some("e1"),
            28_000,
            Some("e1"),
            false,
            28_500,
            45_000
        ));
        assert!(should_keep_party_end_wait(
            Some("e1"),
            28_000,
            Some("e1"),
            false,
            34_500,
            45_000
        ));

        // 2. Another person joins while waiting near the end -> WS broadcast on same entry
        //    must keep waiting and NEVER restart `<audio>` from 0.
        assert!(should_keep_party_end_wait(
            Some("e1"),
            178_000,
            Some("e1"),
            false,
            179_000,
            180_000
        ));

        // 3. Someone explicitly seeks back > 10s before the end -> clear wait so seek & play run.
        assert!(!should_keep_party_end_wait(
            Some("e1"),
            180_000,
            Some("e1"),
            false,
            165_000,
            180_000
        ));
        assert!(!should_keep_party_end_wait(
            Some("e1"),
            28_000,
            Some("e1"),
            false,
            10_000,
            45_000
        ));

        // 4. Room advances to `e2` -> clear wait immediately.
        assert!(!should_keep_party_end_wait(
            Some("e1"),
            28_000,
            Some("e2"),
            false,
            0,
            30_000
        ));

        // 5. Last song in queue: server pauses room at the end -> clear wait cleanly.
        assert!(!should_keep_party_end_wait(
            Some("e_last"),
            30_000,
            Some("e_last"),
            true,
            30_000,
            30_000
        ));

        // 6. Not waiting -> always false.
        assert!(!should_keep_party_end_wait(
            None,
            0,
            Some("e1"),
            false,
            29_000,
            30_000
        ));
    }

    #[test]
    fn lookahead_backoff_allows_one_retry_after_10s_then_stops_and_resets_on_change() {
        let mut backoff = LookaheadBackoff::default();

        // Empty entry id is never attempted.
        assert!(!backoff.should_attempt("", 1_000.0));
        // Initial look-ahead attempt is allowed.
        assert!(backoff.should_attempt("q_2", 1_000.0));

        // 1st failure at t = 1_000 ms -> blocked for the entire 10 s window (prevents timeupdate hammering).
        backoff.record_failure("q_2", 1_000.0);
        assert!(!backoff.should_attempt("q_2", 1_250.0));
        assert!(!backoff.should_attempt("q_2", 5_999.0));
        assert!(!backoff.should_attempt("q_2", 10_999.0));

        // At >= 10 s later (t = 11_000 ms) -> single retry is allowed.
        assert!(backoff.should_attempt("q_2", 11_000.0));

        // 2nd failure at t = 11_200 ms -> no further look-ahead retries for `q_2`, even minutes later.
        backoff.record_failure("q_2", 11_200.0);
        assert!(!backoff.should_attempt("q_2", 25_000.0));
        assert!(!backoff.should_attempt("q_2", 120_000.0));

        // A different entry id is unaffected immediately.
        assert!(backoff.should_attempt("q_3", 11_500.0));

        // Explicit reset (queue edited/reordered/replaced) clears backoff for `q_2`.
        backoff.reset();
        assert!(backoff.should_attempt("q_2", 12_000.0));

        // Success clears prior single failure cleanly.
        backoff.record_failure("q_2", 20_000.0);
        assert!(!backoff.should_attempt("q_2", 21_000.0));
        backoff.record_success("q_2");
        assert!(backoff.should_attempt("q_2", 21_000.0));
    }

    fn prefs_env(
        rev: i64,
        crossfade_ms: u16,
        gapless: bool,
        eq_enabled: bool,
    ) -> MusicPrefsEnvelope {
        let prefs = mchub_models::MusicPrefs {
            crossfade_ms,
            gapless,
            eq_enabled,
            ..Default::default()
        };
        MusicPrefsEnvelope {
            prefs,
            revision: rev,
            updated_at: None,
        }
    }

    #[test]
    fn prefs_sync_ignores_ws_echo_during_pending_edit_and_keeps_rollback_fresh() {
        let mut sync = PrefsSyncTracker::default();
        assert!(sync.hydrate(prefs_env(1, 0, true, false)));
        assert!(!sync.has_pending_local_edits());

        // Edit 1 (crossfade=4000) fires PUT #1; user immediately makes Edit 2 (gapless=false).
        let start = prefs_env(1, 0, true, false).prefs;
        let edit1 = prefs_env(1, 4_000, true, false).prefs;
        let edit2 = prefs_env(1, 4_000, false, false).prefs;
        let seq1 = sync.begin_local_edit(&start, &edit1);
        assert_eq!(
            serde_json::Value::Object(sync.pending_changes()),
            serde_json::json!({ "crossfade_ms": 4_000 })
        );
        let seq2 = sync.begin_local_edit(&edit1, &edit2);
        assert!(sync.has_pending_local_edits());
        assert_eq!(
            serde_json::Value::Object(sync.pending_changes()),
            serde_json::json!({ "crossfade_ms": 4_000, "gapless": false })
        );

        // WS echo of PUT #1 arrives with rev 2 (old gapless=true) while Edit 2 is pending:
        // MUST NOT overwrite UI prefs, but DOES update `last_saved` to rev 2.
        let echo1 = prefs_env(2, 4_000, true, false);
        assert_eq!(
            sync.on_ws_synced(echo1.clone()),
            PrefsSyncDecision::IgnoreForUi
        );
        assert_eq!(sync.last_saved(), &echo1);
        assert!(sync.has_pending_local_edits());

        // HTTP reply of PUT #1 arrives after Edit 2 started -> ignored for UI, still pending.
        assert_eq!(sync.on_save_ok(seq1, echo1), PrefsSyncDecision::IgnoreForUi);
        assert!(sync.has_pending_local_edits());

        // PUT #2 settles with rev 3 (crossfade=4000, gapless=false) -> wins and clears pending.
        let reply2 = prefs_env(3, 4_000, false, false);
        assert_eq!(
            sync.on_save_ok(seq2, reply2.clone()),
            PrefsSyncDecision::ApplyToUi(reply2)
        );
        assert!(!sync.has_pending_local_edits());
        assert!(sync.pending_changes().is_empty());
    }

    #[test]
    fn prefs_changes_name_only_what_was_edited() {
        let section = |dir| mchub_models::MusicSectionPref {
            dir,
            ..Default::default()
        };
        let (asc, desc) = (mchub_models::SortDir::Asc, mchub_models::SortDir::Desc);
        let mut before = MusicPrefs::default();
        before
            .section_prefs
            .insert("albums".to_string(), section(asc));
        before
            .section_prefs
            .insert("songs".to_string(), section(asc));
        let mut after = before.clone();
        after
            .section_prefs
            .insert("albums".to_string(), section(desc));
        after.section_prefs.remove("songs");

        let mut sync = PrefsSyncTracker::default();
        sync.begin_local_edit(&before, &after);
        let changes = sync.pending_changes();
        assert_eq!(changes.len(), 1);
        let sections = changes["section_prefs"].as_object().unwrap();
        assert_eq!(sections.len(), 2);
        assert_eq!(sections["albums"]["dir"], serde_json::json!("desc"));
        assert!(sections["songs"].is_null());
    }

    #[test]
    fn prefs_sync_applies_other_device_change_when_idle_and_rejects_stale_revisions() {
        let mut sync = PrefsSyncTracker::default();
        assert!(sync.hydrate(prefs_env(2, 0, true, false)));

        // Change from another device with nothing pending applies immediately.
        let remote = prefs_env(3, 6_000, true, true);
        assert_eq!(
            sync.on_ws_synced(remote.clone()),
            PrefsSyncDecision::ApplyToUi(remote.clone())
        );
        assert_eq!(sync.last_saved(), &remote);

        // Older out-of-order WS message is ignored.
        assert_eq!(
            sync.on_ws_synced(prefs_env(2, 0, true, false)),
            PrefsSyncDecision::IgnoreForUi
        );
    }

    #[test]
    fn prefs_sync_failed_save_rolls_back_to_newest_server_state_and_resumes_syncing() {
        let mut sync = PrefsSyncTracker::default();
        assert!(sync.hydrate(prefs_env(1, 0, true, false)));

        let base = prefs_env(1, 0, true, false).prefs;
        let edited = prefs_env(1, 4_000, true, false).prefs;
        let seq1 = sync.begin_local_edit(&base, &edited);
        let seq2 = sync.begin_local_edit(&edited, &base);
        // WS echo of PUT #1 brings `last_saved` up to rev 2 before PUT #2 fails.
        let rev2 = prefs_env(2, 4_000, true, false);
        assert_eq!(
            sync.on_ws_synced(rev2.clone()),
            PrefsSyncDecision::IgnoreForUi
        );

        // Stale PUT #1 failing does NOT roll back Edit 2 or clear pending.
        assert_eq!(sync.on_save_err(seq1), PrefsSyncDecision::IgnoreForUi);
        assert!(sync.has_pending_local_edits());

        // Latest PUT #2 fails -> rolls back to rev 2 (newest server state) AND clears pending.
        assert_eq!(sync.on_save_err(seq2), PrefsSyncDecision::RollbackTo(rev2));
        assert!(!sync.has_pending_local_edits());

        // Subsequent change from another device is NOT blocked.
        let rev3 = prefs_env(3, 4_000, false, true);
        assert_eq!(
            sync.on_ws_synced(rev3.clone()),
            PrefsSyncDecision::ApplyToUi(rev3)
        );
    }

    #[test]
    fn prefs_sync_two_quick_edits_and_concurrent_newer_remote_revision() {
        let mut sync = PrefsSyncTracker::default();
        assert!(sync.hydrate(prefs_env(1, 0, true, false)));

        // Two rapid edits coalesce so only the second save is dispatched.
        let base = prefs_env(1, 0, true, false).prefs;
        let edited = prefs_env(1, 4_000, true, false).prefs;
        let _seq1 = sync.begin_local_edit(&base, &edited);
        let seq2 = sync.begin_local_edit(&edited, &base);

        // While PUT #2 (which produces rev 2) is in flight, another device writes rev 3 and its
        // WS event arrives first.
        let remote_rev3 = prefs_env(3, 8_000, false, true);
        assert_eq!(
            sync.on_ws_synced(remote_rev3.clone()),
            PrefsSyncDecision::IgnoreForUi
        );
        assert!(sync.has_pending_local_edits());

        // When PUT #2 confirms with rev 2, the newer rev 3 from the other device wins.
        let local_rev2 = prefs_env(2, 4_000, false, false);
        assert_eq!(
            sync.on_save_ok(seq2, local_rev2),
            PrefsSyncDecision::ApplyToUi(remote_rev3)
        );
        assert!(!sync.has_pending_local_edits());
    }

    #[test]
    fn early_autoplay_prefetch_triggers_at_10s_on_last_song_and_scales_for_short_tracks() {
        // 3-minute song: does not trigger at 9.9 s, triggers at 10 s (long before the last 20 s).
        assert!(!should_prefetch_autoplay(9_900, 180_000));
        assert!(should_prefetch_autoplay(10_000, 180_000));

        // 28 s demo clip: triggers at 10 s.
        assert!(!should_prefetch_autoplay(9_500, 28_000));
        assert!(should_prefetch_autoplay(10_000, 28_000));

        // 16 s short song: triggers halfway at 8 s.
        assert!(!should_prefetch_autoplay(7_500, 16_000));
        assert!(should_prefetch_autoplay(8_000, 16_000));

        // Very short 3 s clip: respects skip floor, triggers at 1.5 s.
        assert!(!should_prefetch_autoplay(0, 3_000));
        assert!(should_prefetch_autoplay(1_500, 3_000));

        // Unknown duration (0): waits for 10 s.
        assert!(!should_prefetch_autoplay(9_000, 0));
        assert!(should_prefetch_autoplay(10_000, 0));
    }

    #[test]
    fn shortcuts_restrict_letters_and_numbers_to_music_scope_while_media_keys_work_globally() {
        // Outside Music pages & player (`extended_scope = false`): letters, numbers, Space, and
        // arrows are ignored; ONLY hardware media keys & Escape map.
        for key in [
            "k",
            "j",
            "l",
            "m",
            "s",
            "r",
            "0",
            "5",
            "9",
            " ",
            "[",
            "]",
            "ArrowLeft",
        ] {
            assert_eq!(
                music_shortcut_for(key, false, false),
                None,
                "key {key:?} must not trigger outside Music pages/player"
            );
        }
        assert!(is_media_shortcut_key("MediaPlayPause"));
        assert!(is_media_shortcut_key("MediaTrackNext"));
        assert!(is_media_shortcut_key("MediaTrackPrevious"));
        assert!(is_media_shortcut_key("MediaStop"));
        assert!(!is_media_shortcut_key("k"));

        assert_eq!(
            music_shortcut_for("MediaPlayPause", false, false),
            Some(MusicShortcut::TogglePlay)
        );
        assert_eq!(
            music_shortcut_for("MediaTrackNext", false, false),
            Some(MusicShortcut::NextTrack)
        );
        assert_eq!(
            music_shortcut_for("MediaTrackPrevious", false, false),
            Some(MusicShortcut::PrevTrack)
        );
        assert_eq!(
            music_shortcut_for("MediaStop", false, false),
            Some(MusicShortcut::Pause)
        );

        // Inside Music pages / player (`extended_scope = true`): letters & numbers work.
        assert_eq!(
            music_shortcut_for("k", false, true),
            Some(MusicShortcut::TogglePlay)
        );
        assert_eq!(
            music_shortcut_for("s", false, true),
            Some(MusicShortcut::ToggleShuffle)
        );
        assert_eq!(
            music_shortcut_for("r", false, true),
            Some(MusicShortcut::CycleRepeat)
        );
        assert_eq!(
            music_shortcut_for("3", false, true),
            Some(MusicShortcut::SeekPercent(3))
        );
    }

    #[test]
    fn final_play_report_retry_policy_retries_once_on_network_or_5xx_only() {
        // Final report retries once on network failure (status 0) or 5xx while signed in.
        assert!(should_retry_play_report(true, 0, 0, false));
        assert!(should_retry_play_report(true, 0, 500, false));
        assert!(should_retry_play_report(true, 0, 502, false));
        assert!(should_retry_play_report(true, 0, 503, false));
        assert!(should_retry_play_report(true, 0, 504, false));

        // Never retries more than once.
        assert!(!should_retry_play_report(true, 1, 0, false));
        assert!(!should_retry_play_report(true, 1, 503, false));
        assert!(!should_retry_play_report(true, 2, 500, false));

        // Never retries on 4xx client errors or 2xx decode errors.
        for status in [200, 400, 401, 403, 404, 409, 422, 429] {
            assert!(
                !should_retry_play_report(true, 0, status, false),
                "HTTP {status} must not retry"
            );
        }

        // Never retries after sign-out.
        assert!(!should_retry_play_report(true, 0, 0, true));
        assert!(!should_retry_play_report(true, 0, 503, true));

        // Mid-song threshold report never auto-retries here (unconfirmed plays emit on exit).
        assert!(!should_retry_play_report(false, 0, 0, false));
        assert!(!should_retry_play_report(false, 0, 502, false));
    }

    #[test]
    fn play_tracker_counts_wall_clock_listening_time_at_1_5x_speed() {
        // 240 s track heard end-to-end at 1.5x takes 160 s of real wall-clock listening time
        // (160_000 ms), NOT 240_000 ms of audio timeline.
        let mut tracker = PlayTracker::default();
        tracker.start(
            "q_1",
            "trk_fast",
            "album:alb_fast",
            240_000,
            "pl_15x",
            0,
            1.5,
        );
        tracker.on_playing(0, 1.5, 0.0);

        // At 20 s wall clock, audio position is 30 s — must NOT hit the 30 s wall threshold yet.
        let mut threshold_req = None;
        for sec in 1..=20u64 {
            assert!(tracker
                .on_time_update(sec * 1_500, 240_000, true, 1.5, (sec * 1_000) as f64)
                .is_none());
        }
        assert_eq!(tracker.accumulated_ms(), 20_000);

        // Continuing to 159 s wall (238.5 s audio): threshold fires once at exact 30 s wall (45 s audio).
        for sec in 21..=159u64 {
            if let Some(req) =
                tracker.on_time_update(sec * 1_500, 240_000, true, 1.5, (sec * 1_000) as f64)
            {
                assert!(threshold_req.is_none(), "threshold must fire only once");
                threshold_req = Some(req);
            }
        }
        let r1 = threshold_req.expect("threshold fires at 30 s wall clock (45 s audio)");
        assert_eq!(r1.client_play_id.as_deref(), Some("pl_15x"));
        assert_eq!(r1.ms_played, 30_000);
        assert!(!r1.completed);
        assert!(!r1.skipped);
        tracker.mark_confirmed("pl_15x", r1.ms_played, false);

        // Natural end at 160 s wall (240 s audio): final report carries same id, 160_000 ms wall
        // listening time, and completed = true.
        let r2 = tracker
            .on_exit(PlayExitReason::NaturalEnd, 240_000, 160_000.0)
            .expect("natural end emits final report");
        assert_eq!(r2.client_play_id.as_deref(), Some("pl_15x"));
        assert_eq!(r2.ms_played, 160_000);
        assert!(r2.completed);
        assert!(!r2.skipped);
    }
}
