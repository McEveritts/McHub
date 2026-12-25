//! Reactive YouTube player & workspace context shared between `<TubePlayerHost>` and `<TubePage>`.
//!
//! [`TubeUiContext`] is provided once per authenticated session. It owns:
//! - the current watch bundle (`GET /api/hub/tube/watch/{id}`) and its 410 / re-extract reload,
//! - device-local controls ([`TubeDevicePrefs`]) and the synced server prefs envelope,
//! - the SponsorBlock engine + its precise one-shot timer, toast and prompt state,
//! - the Up Next queue and the "Still watching?" guard,
//! - Watch Party room state (REST control + `TubePartyUpdated` WS synchronisation),
//! - watch-progress flushing (15 s WS cadence, pause / seek / end, and `sendBeacon` on
//!   `visibilitychange` / `pagehide` / logout),
//! - the remote-device "Continue here" handoff offer.
//!
//! Opening videos, repairs, broadcasts and looking ahead live in [`crate::tube::playback`].
//!
//! The persistent `<TubePlayerHost>` binds its ONE `<video>` and ONE `<audio>` element here and
//! attaches the ONE Shaka player; everything else talks to playback through this context.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gloo_timers::callback::{Interval, Timeout};
use leptos::prelude::*;
use mchub_models::{
    is_safe_tube_party_code, SponsorSegment, SponsorSubmitRequest, SponsorVoteRequest,
    TubeAudioTrackOption, TubeCaptionTrack, TubePartyControlAction, TubePartyControlRequest,
    TubePartyCreateRequest, TubePartyRoomState, TubePrefs, TubePrefsEnvelope, TubeProgressRequest,
    TubeQualityPref, TubeSignal, TubeSignalKind, TubeSignalsRequest, TubeVideoKind,
    TubeVideoSummary, TubeWatchResponse, WsClientEvent, WsServerEvent,
};
use serde::de::DeserializeOwned;
use wasm_bindgen_futures::spawn_local;
use web_sys::{HtmlAudioElement, HtmlMediaElement, HtmlVideoElement};

use crate::api::{api_get, api_post, api_post_empty, api_put, encode_uri_component, ApiErr};
use crate::tube::branding::LateBranding;
use crate::tube::bridge::{self, ShakaPlayer, ShakaVariantInfo, TubeMediaSession};
use crate::tube::live_clock::LiveView;
use crate::tube::playback::{PlaySession, Primed};
use crate::tube::prefetch::PrefetchGate;
use crate::tube::queue::{
    clamp_playback_rate, clamp_volume, StillWatchingGuard, TubeDevicePrefs, TubeQueueItem,
    TubeQueueState,
};
use crate::tube::routing::{is_youtube_path, parse_tube_view, tube_watch_href, TubeView};
use crate::tube::seen;
use crate::tube::sponsorblock::{category_label, SeekbarMarker, SponsorBlockEngine};
use crate::AppContext;

/// Watch progress is pushed over the WebSocket at this cadence while playing.
pub const PROGRESS_FLUSH_INTERVAL_MS: u32 = 15_000;
/// `POST` / beacon endpoint for watch progress.
pub const PROGRESS_ENDPOINT: &str = "/api/hub/tube/progress";
/// `POST` / beacon endpoint for seen suggestions and "Not interested".
pub const SIGNALS_ENDPOINT: &str = "/api/hub/tube/for-you/signals";
/// Playback speeds offered by the speed menu and the `<` / `>` shortcuts.
pub const PLAYBACK_RATES: [f64; 7] = [0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0];
/// Quality caps offered in settings (`0` = Auto).
pub const QUALITY_HEIGHTS: [u16; 9] = [0, 2160, 1440, 1080, 720, 480, 360, 240, 144];
/// A party member further than this from the room clock is re-seeked.
pub const PARTY_DRIFT_TOLERANCE_SECS: f64 = 1.5;
/// How long the "Skipped {category} · Undo" toast stays up.
pub const SB_TOAST_MS: u32 = 6_000;
/// Resume points closer than this to either end restart / are ignored.
const RESUME_EDGE_SECS: f64 = 10.0;
/// Re-extractions allowed per video inside [`REEXTRACT_WINDOW_MS`].
const MAX_REEXTRACTS: u32 = 3;
const REEXTRACT_WINDOW_MS: f64 = 60_000.0;
/// User seeks are flushed once scrubbing settles.
const SEEK_FLUSH_DEBOUNCE_MS: u32 = 900;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TubePlayerMode {
    #[default]
    Off,
    Theater,
    Mini,
}

/// Which persistent media element currently drives playback.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TubeMediaTarget {
    #[default]
    Video,
    Audio,
}

/// Lifecycle of the current video's media pipeline.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TubeLoadState {
    #[default]
    Idle,
    /// Fetching the watch bundle.
    Fetching,
    /// Bundle ready, the host is loading the stream into its element.
    Loading,
    Ready,
    /// A broadcast or premiere that hasn't started, with YouTube's own words about it. It
    /// starts by itself.
    Waiting(String),
    Failed(String),
}

impl TubeLoadState {
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Fetching | Self::Loading)
    }

    pub fn error(&self) -> Option<&str> {
        match self {
            Self::Failed(msg) => Some(msg.as_str()),
            _ => None,
        }
    }
}

/// Why watch progress is being flushed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TubeFlushReason {
    Periodic,
    Pause,
    Seek,
    Ended,
    /// Switching to another video or closing the player.
    Switch,
    /// `visibilitychange` (hidden) or `pagehide`.
    Hidden,
    Logout,
}

impl TubeFlushReason {
    /// Unload-time flushes must survive the page going away.
    pub fn uses_beacon(self) -> bool {
        matches!(self, Self::Hidden | Self::Logout)
    }
}

/// Last known progress for a video (local playback or another device's WS update).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TubeProgressMark {
    pub position_secs: f64,
    pub duration_secs: f64,
    pub completed: bool,
}

impl TubeProgressMark {
    /// Watched fraction in `0.0..=1.0` (completed = 1).
    pub fn fraction(&self) -> f64 {
        if self.completed {
            return 1.0;
        }
        if self.duration_secs.is_finite() && self.duration_secs > 0.0 {
            (self.position_secs / self.duration_secs).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}

/// "Skipped {category} · Undo" toast.
#[derive(Clone, Debug, PartialEq)]
pub struct TubeSbToast {
    pub segment: SponsorSegment,
    /// Where Undo returns to.
    pub resume_secs: f64,
}

/// The ONE Shaka player of the session, attached lazily by the host.
#[derive(Default)]
pub(crate) enum ShakaSlot {
    #[default]
    Unattached,
    Attaching,
    Ready(Rc<ShakaPlayer>),
    /// Shaka failed to load / is unsupported: native `src=` playback only.
    Unavailable,
}

// ---------------------------------------------------------------------------
// Pure helpers (host-testable)
// ---------------------------------------------------------------------------

/// `m:ss` / `h:mm:ss` clock text (`0:00` for unknown values).
pub fn fmt_clock(secs: f64) -> String {
    let total = if secs.is_finite() && secs > 0.0 {
        secs.floor() as u64
    } else {
        0
    };
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Compact count text: `999`, `1.2K`, `34K`, `5.6M`, `1.1B`.
pub fn fmt_count(n: u64) -> String {
    fn scaled(n: u64, unit: u64, suffix: &str) -> String {
        let v = n as f64 / unit as f64;
        if v < 10.0 {
            let text = format!("{:.1}", (v * 10.0).floor() / 10.0);
            format!("{}{suffix}", text.trim_end_matches(".0"))
        } else {
            format!("{}{suffix}", v.floor() as u64)
        }
    }
    match n {
        0..=999 => n.to_string(),
        1_000..=999_999 => scaled(n, 1_000, "K"),
        1_000_000..=999_999_999 => scaled(n, 1_000_000, "M"),
        _ => scaled(n, 1_000_000_000, "B"),
    }
}

/// Mirrors the server's completion rule (`>= 90%` watched, or `< 30s` remaining on videos
/// of at least two minutes so short clips never complete on open).
pub fn progress_completed(position_secs: f64, duration_secs: f64) -> bool {
    if !(position_secs.is_finite() && duration_secs.is_finite()) || duration_secs <= 0.0 {
        return false;
    }
    position_secs >= duration_secs * 0.9
        || (duration_secs >= 120.0 && position_secs > 0.0 && duration_secs - position_secs < 30.0)
}

/// What autoplay plays after the current video when the queue is empty: the server's pick for
/// this viewer when there is one, otherwise the first related video they have not finished.
fn next_related<'a>(
    watch: &'a TubeWatchResponse,
    current: Option<&str>,
    skip: &HashSet<String>,
) -> Option<&'a TubeVideoSummary> {
    let playable = |v: &&TubeVideoSummary| {
        Some(v.video_id.as_str()) != current
            && !v.completed
            && v.kind != TubeVideoKind::Upcoming
            && !skip.contains(&v.video_id)
    };
    let pick = watch.up_next_id.as_deref();
    watch
        .related
        .iter()
        .filter(playable)
        .find(|v| Some(v.video_id.as_str()) == pick)
        .or_else(|| watch.related.iter().find(playable))
}

/// Where a video should start given the server resume point (ignores points near either end).
pub fn resume_start(resume_secs: Option<f64>, duration_secs: Option<f64>) -> Option<f64> {
    let resume = resume_secs.filter(|r| r.is_finite() && *r > RESUME_EDGE_SECS)?;
    match duration_secs.filter(|d| d.is_finite() && *d > 0.0) {
        Some(d) if resume >= d - RESUME_EDGE_SECS => None,
        _ => Some(resume),
    }
}

/// The room clock: where a party member should be at `now_ms`.
pub fn party_expected_position(room: &TubePartyRoomState, now_ms: f64) -> f64 {
    let base = if room.position_secs.is_finite() {
        room.position_secs.max(0.0)
    } else {
        0.0
    };
    if room.is_paused || room.updated_at_ms <= 0 || !now_ms.is_finite() {
        return base;
    }
    let rate = if room.playback_rate.is_finite() && room.playback_rate > 0.0 {
        room.playback_rate
    } else {
        1.0
    };
    let elapsed = ((now_ms - room.updated_at_ms as f64) / 1000.0).clamp(0.0, 6.0 * 3600.0);
    base + elapsed * rate
}

/// Where to jump once playback has begun: loading took time, and the others went on meanwhile.
/// A video that begins for everybody is left alone, so nobody misses its first seconds.
fn party_catch_up(
    room: &TubePartyRoomState,
    loaded_at: f64,
    position: f64,
    now_ms: f64,
) -> Option<f64> {
    let expected = party_expected_position(room, now_ms);
    let joined_midway = loaded_at > PARTY_DRIFT_TOLERANCE_SECS;
    (!room.is_paused && joined_midway && expected - position > PARTY_DRIFT_TOLERANCE_SECS)
        .then_some(expected)
}

/// Effective quality cap in pixels (`0` = uncapped): account pref, server cap and the device's
/// data-saver cap, whichever is smallest.
pub fn effective_quality_cap(
    quality: TubeQualityPref,
    server_cap: u16,
    device: &TubeDevicePrefs,
) -> u16 {
    let account = match quality {
        TubeQualityPref::MaxHeight(h) if h > 0 => h,
        _ => 0,
    };
    let combined = match (account, server_cap) {
        (0, s) => s,
        (a, 0) => a,
        (a, s) => a.min(s),
    };
    device.effective_max_height(combined)
}

/// The caption track to show for `prefs` (`None` when captions are off or nothing matches).
pub fn preferred_caption<'a>(
    captions: &'a [TubeCaptionTrack],
    prefs: &TubePrefs,
) -> Option<&'a TubeCaptionTrack> {
    if !prefs.captions_enabled {
        return None;
    }
    let allowed: Vec<&TubeCaptionTrack> = captions
        .iter()
        .filter(|c| prefs.captions_allow_auto || !c.is_auto)
        .collect();
    let wanted = prefs
        .captions_lang
        .as_deref()
        .map(|l| l.trim().to_ascii_lowercase())
        .filter(|l| !l.is_empty());
    let lang_of = |c: &TubeCaptionTrack| c.lang.trim().to_ascii_lowercase();
    if let Some(wanted) = wanted {
        let primary = |l: &str| l.split(['-', '_']).next().unwrap_or("").to_string();
        if let Some(found) = allowed
            .iter()
            .find(|c| !c.is_auto && lang_of(c) == wanted)
            .or_else(|| allowed.iter().find(|c| lang_of(c) == wanted))
            .or_else(|| {
                allowed
                    .iter()
                    .find(|c| primary(&lang_of(c)) == primary(&wanted))
            })
        {
            return Some(found);
        }
    }
    allowed
        .iter()
        .find(|c| !c.is_auto)
        .or_else(|| allowed.first())
        .copied()
}

/// True when a BCP-47 / ISO-639 language tag refers to English (`en`, `en-US`, `en_GB`, `eng`).
pub fn is_english_lang(lang: &str) -> bool {
    let primary = lang.trim().split(['-', '_']).next().unwrap_or_default();
    primary.eq_ignore_ascii_case("en") || primary.eq_ignore_ascii_case("eng")
}

fn norm_lang_tag(raw: &str) -> String {
    raw.trim().to_ascii_lowercase().replace('_', "-")
}

fn primary_lang_subtag(raw: &str) -> &str {
    raw.trim().split(['-', '_']).next().unwrap_or_default()
}

fn is_descriptive_audio_track(t: &TubeAudioTrackOption) -> bool {
    t.label.to_ascii_lowercase().contains("descriptive")
        || t.id.to_ascii_lowercase().contains("descriptive")
}

fn is_auto_dub_track(t: &TubeAudioTrackOption) -> bool {
    t.label.to_ascii_lowercase().contains("auto-dubbed")
}

/// Human-readable label for a row in the player's Audio track menu, avoiding duplicate
/// "(original)" or "stable volume" suffixes when YouTube already embeds them in `displayName`.
pub fn audio_track_menu_label(track: &TubeAudioTrackOption) -> String {
    let mut label = track.label.trim().to_string();
    if label.is_empty() {
        label = track.lang.trim().to_string();
    }
    let lower = label.to_ascii_lowercase();
    if track.is_original && !lower.contains("original") {
        label.push_str(" (original)");
    }
    if track.is_drc && !lower.contains("stable volume") {
        label.push_str(" · stable volume");
    }
    label
}

/// Default audio track to select for a video given the user's optional `prefs.audio_lang`.
/// When `pref_lang` is set and present on the video, that language wins (preferring normal,
/// non-DRC, original tracks). Otherwise English is preferred (normal, non-DRC, original before
/// dubbed), falling back to the original/first track only when no English track exists.
pub fn preferred_audio_track<'a>(
    tracks: &'a [TubeAudioTrackOption],
    pref_lang: Option<&str>,
) -> Option<&'a TubeAudioTrackOption> {
    if tracks.is_empty() {
        return None;
    }
    let pick_for_lang = |wanted_raw: &str| -> Option<&'a TubeAudioTrackOption> {
        let wanted = norm_lang_tag(wanted_raw);
        if wanted.is_empty() {
            return None;
        }
        let has_region = wanted.contains('-');
        let wanted_primary = primary_lang_subtag(&wanted).to_string();
        let wanted_is_en = is_english_lang(&wanted);
        let lang_eq = |t: &TubeAudioTrackOption| norm_lang_tag(&t.lang) == wanted;
        let lang_near = |t: &TubeAudioTrackOption| {
            let p = primary_lang_subtag(&t.lang);
            p.eq_ignore_ascii_case(&wanted_primary) || (wanted_is_en && is_english_lang(&t.lang))
        };
        tracks
            .iter()
            .enumerate()
            .filter(|(_, t)| lang_near(t))
            .max_by_key(|(idx, t)| {
                (
                    !is_descriptive_audio_track(t),
                    !t.is_drc,
                    has_region && lang_eq(t),
                    t.is_original,
                    lang_eq(t),
                    !is_auto_dub_track(t),
                    std::cmp::Reverse(*idx),
                )
            })
            .map(|(_, t)| t)
    };

    if let Some(wanted) = pref_lang.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(found) = pick_for_lang(wanted) {
            return Some(found);
        }
    }
    if let Some(en) = pick_for_lang("en") {
        return Some(en);
    }
    tracks
        .iter()
        .enumerate()
        .max_by_key(|(idx, t)| {
            (
                !is_descriptive_audio_track(t),
                !t.is_drc,
                t.is_original,
                !is_auto_dub_track(t),
                std::cmp::Reverse(*idx),
            )
        })
        .map(|(_, t)| t)
}

/// Maps Shaka's active variant back to the matching [`TubeAudioTrackOption`] in the watch bundle.
pub fn match_audio_track_for_variant<'a>(
    tracks: &'a [TubeAudioTrackOption],
    variant: &ShakaVariantInfo,
) -> Option<&'a TubeAudioTrackOption> {
    if tracks.is_empty() {
        return None;
    }
    let v_lang = norm_lang_tag(&variant.language);
    let v_primary = primary_lang_subtag(&v_lang);
    let v_label = variant.label.trim().to_ascii_lowercase();
    let v_is_main = variant
        .audio_roles
        .iter()
        .any(|r| r.eq_ignore_ascii_case("main"));

    let label_eq = |t: &TubeAudioTrackOption| {
        !v_label.is_empty() && t.label.trim().to_ascii_lowercase() == v_label
    };
    let lang_eq = |t: &TubeAudioTrackOption| {
        !v_lang.is_empty() && v_lang != "und" && norm_lang_tag(&t.lang) == v_lang
    };
    let lang_near = |t: &TubeAudioTrackOption| {
        !v_primary.is_empty()
            && v_primary != "und"
            && primary_lang_subtag(&t.lang).eq_ignore_ascii_case(v_primary)
    };

    tracks
        .iter()
        .find(|t| lang_eq(t) && label_eq(t))
        .or_else(|| tracks.iter().find(|t| lang_near(t) && label_eq(t)))
        .or_else(|| tracks.iter().find(|t| label_eq(t)))
        .or_else(|| {
            if v_is_main {
                tracks.iter().find(|t| lang_eq(t) && !t.is_drc)
            } else {
                None
            }
        })
        .or_else(|| tracks.iter().find(|t| lang_eq(t) && !t.is_drc))
        .or_else(|| tracks.iter().find(|t| lang_eq(t)))
        .or_else(|| tracks.iter().find(|t| lang_near(t) && !t.is_drc))
        .or_else(|| tracks.iter().find(|t| lang_near(t)))
}

/// Player dock mode for `path` given whether a YouTube video is loaded.
pub(crate) fn mode_for_path(path: &str, has_video: bool) -> TubePlayerMode {
    let on_watch = is_youtube_path(path)
        && matches!(
            parse_tube_view(path),
            TubeView::Watch { .. } | TubeView::Party { .. }
        );
    if on_watch {
        TubePlayerMode::Theater
    } else if has_video {
        TubePlayerMode::Mini
    } else {
        TubePlayerMode::Off
    }
}

/// Accepts a bare JSON array or an object wrapping one under any of `keys`, keeping every
/// element that deserializes (malformed rows are skipped).
pub fn list_from_json<T: DeserializeOwned>(value: serde_json::Value, keys: &[&str]) -> Vec<T> {
    let items = match value {
        serde_json::Value::Array(items) => items,
        serde_json::Value::Object(mut map) => keys
            .iter()
            .find_map(|k| match map.remove(*k) {
                Some(serde_json::Value::Array(items)) => Some(items),
                _ => None,
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    items
        .into_iter()
        .filter_map(|v| serde_json::from_value(v).ok())
        .collect()
}

/// Accepts a bare JSON array or an object wrapping one under any of `keys`, returning an error if
/// the payload is not an array / expected object or if any element fails to deserialize.
pub fn list_from_json_strict<T: DeserializeOwned>(
    value: serde_json::Value,
    keys: &[&str],
) -> Result<Vec<T>, String> {
    let items = match value {
        serde_json::Value::Array(items) => items,
        serde_json::Value::Object(mut map) => {
            let mut bad_key: Option<&str> = None;
            let mut found = None;
            for k in keys {
                if let Some(v) = map.remove(*k) {
                    match v {
                        serde_json::Value::Array(items) => {
                            found = Some(items);
                            break;
                        }
                        _ => {
                            bad_key.get_or_insert(*k);
                        }
                    }
                }
            }
            match found {
                Some(items) => items,
                None => {
                    if let Some(k) = bad_key {
                        return Err(format!("Expected JSON array under key '{k}'"));
                    }
                    if keys.is_empty() {
                        return Err("Expected a JSON array".to_string());
                    }
                    return Err(format!(
                        "Expected a JSON array under one of: {}",
                        keys.join(", ")
                    ));
                }
            }
        }
        _ => return Err("Expected a JSON array or object envelope".to_string()),
    };
    let mut out = Vec::with_capacity(items.len());
    for (idx, item) in items.into_iter().enumerate() {
        let parsed = serde_json::from_value::<T>(item)
            .map_err(|err| format!("Invalid item at index {idx}: {err}"))?;
        out.push(parsed);
    }
    Ok(out)
}

/// A boolean answer: a bare `true` / `false`, or the first boolean field among `keys`.
pub fn bool_from_json(value: &serde_json::Value, keys: &[&str]) -> Option<bool> {
    match value {
        serde_json::Value::Bool(b) => Some(*b),
        serde_json::Value::Object(map) => keys.iter().find_map(|k| map.get(*k)?.as_bool()),
        _ => None,
    }
}

/// Human label for a whole-video SponsorBlock label (`action_type == "full"`).
pub fn full_label_text(category: &str) -> String {
    match category {
        "sponsor" => "Paid promotion".to_string(),
        "exclusive_access" => "Exclusive access".to_string(),
        other => format!("{} video", category_label(other)),
    }
}

/// `GET` a list endpoint tolerant of `[...]` and `{ "<key>": [...] }` envelopes.
pub(crate) async fn api_get_list<T: DeserializeOwned>(
    path: &str,
    keys: &[&str],
) -> Result<Vec<T>, ApiErr> {
    let value = api_get::<serde_json::Value>(path).await?;
    Ok(list_from_json(value, keys))
}

/// `GET` a list endpoint tolerant of `[...]` and `{ "<key>": [...] }` envelopes, failing if the
/// envelope is unexpected or any row fails to deserialize.
#[allow(dead_code)]
pub(crate) async fn api_get_list_strict<T: DeserializeOwned>(
    path: &str,
    keys: &[&str],
) -> Result<Vec<T>, ApiErr> {
    let value = api_get::<serde_json::Value>(path).await?;
    list_from_json_strict(value, keys).map_err(|err| ApiErr {
        status: 200,
        code: "decode_error".to_string(),
        message: format!("Failed to parse server response: {err}"),
    })
}

/// `POST /api/hub/tube/playlists/builtin/{kind}/toggle`; returns the new membership when the
/// server reports it.
pub(crate) async fn toggle_builtin_playlist(
    kind: &str,
    video: &TubeVideoSummary,
) -> Result<Option<bool>, ApiErr> {
    let req = mchub_models::TubePlaylistItemAddRequest {
        video_id: video.video_id.clone(),
        title: video.title.clone(),
        channel_id: video.channel_id.clone(),
        channel_name: video.channel_name.clone(),
        duration_secs: video.duration_secs,
    };
    let value = api_post::<_, serde_json::Value>(
        &format!("/api/hub/tube/playlists/builtin/{kind}/toggle"),
        &req,
    )
    .await?;
    Ok(bool_from_json(
        &value,
        &[
            "added",
            "in_playlist",
            "member",
            "active",
            "enabled",
            "value",
        ],
    ))
}

pub(crate) fn set_if_changed<T>(signal: RwSignal<T>, value: T)
where
    T: PartialEq + Send + Sync + 'static,
{
    if signal
        .try_with_untracked(|cur| cur != &value)
        .unwrap_or(false)
    {
        signal.set(value);
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn now_ms() -> f64 {
    js_sys::Date::now()
}

/// There is no browser clock where the tests run.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn now_ms() -> f64 {
    0.0
}

// ---------------------------------------------------------------------------
// Context
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub struct TubeUiContext {
    pub mode: RwSignal<TubePlayerMode>,
    pub playing: RwSignal<bool>,
    /// `(path, summary, device_label)` offered by another device ("Continue here").
    pub remote_handoff: RwSignal<Option<(String, String, String)>>,

    // Current video
    pub video_id: RwSignal<Option<String>>,
    pub watch: RwSignal<Option<TubeWatchResponse>>,
    pub load_state: RwSignal<TubeLoadState>,
    /// Bumped whenever the host must (re)load media into its elements.
    pub media_epoch: RwSignal<u64>,
    /// `list=` playlist the current video was opened from.
    pub playlist_id: RwSignal<Option<String>>,

    // Telemetry
    pub current_time: RwSignal<f64>,
    pub duration: RwSignal<f64>,
    pub buffered_end: RwSignal<f64>,
    pub buffering: RwSignal<bool>,
    pub target: RwSignal<TubeMediaTarget>,
    /// SponsorBlock currently mutes a segment (independent of the user's mute).
    pub sb_muting: RwSignal<bool>,
    pub in_pip: RwSignal<bool>,
    pub fullscreen: RwSignal<bool>,
    /// The clock of a broadcast. `None` for recordings, and until the first measurement.
    pub live: RwSignal<Option<LiveView>>,
    /// Playback broke and is being repaired.
    pub recovering: RwSignal<bool>,
    /// The device has no connection.
    pub offline: RwSignal<bool>,
    /// `/watch` has answered, so [`TubeUiContext::watch`] is enough to fill the page.
    pub page_known: RwSignal<bool>,
    /// The page details failed to arrive while the video itself plays.
    pub details_error: RwSignal<Option<String>>,
    /// The current video showed its first frame, or won't soon: card images may load now.
    pub settled: RwSignal<bool>,

    // Preferences
    pub device_prefs: RwSignal<TubeDevicePrefs>,
    pub prefs: RwSignal<TubePrefsEnvelope>,
    pub prefs_loaded: RwSignal<bool>,

    // Tracks
    pub variants: RwSignal<Vec<ShakaVariantInfo>>,
    pub active_variant: RwSignal<Option<ShakaVariantInfo>>,
    pub abr_auto: RwSignal<bool>,
    pub caption_lang: RwSignal<Option<String>>,
    pub audio_lang: RwSignal<Option<String>>,
    pub audio_track_id: RwSignal<Option<String>>,

    // SponsorBlock
    pub sb_markers: RwSignal<Vec<SeekbarMarker>>,
    pub sb_prompt: RwSignal<Option<SponsorSegment>>,
    pub sb_toast: RwSignal<Option<TubeSbToast>>,
    pub sb_highlight: RwSignal<Option<SponsorSegment>>,
    pub sb_full_labels: RwSignal<Vec<SponsorSegment>>,
    pub sb_submit_open: RwSignal<bool>,

    // Queue
    pub queue: RwSignal<TubeQueueState>,
    pub queue_open: RwSignal<bool>,
    pub still_watching: RwSignal<bool>,
    pub pending_next: RwSignal<Option<TubeQueueItem>>,
    /// The next video to open, when autoplay or a party picks it instead of this viewer.
    pub(super) unchosen: StoredValue<Option<String>>,

    // Watch Party
    pub party: RwSignal<Option<TubePartyRoomState>>,
    pub party_open: RwSignal<bool>,
    pub party_busy: RwSignal<bool>,
    pub open_card_menu: RwSignal<Option<String>>,
    /// Community titles that arrive after the lists they belong to.
    pub(super) branding: LateBranding,
    /// Videos marked "Not interested" since this page loaded.
    pub not_interested: RwSignal<HashSet<String>>,

    // Progress & sync
    pub progress_marks: RwSignal<HashMap<String, TubeProgressMark>>,
    pub import_progress: RwSignal<Option<(String, usize, usize)>>,
    /// Monotonic counter bumped whenever subscriptions or channel groups change over WS.
    pub subscriptions_revision: RwSignal<u64>,
    /// Bumped whenever the server says the pending import review changed.
    pub import_review_revision: RwSignal<u64>,
    /// Last non-watch path (where "minimize" returns to).
    pub return_path: RwSignal<String>,

    pub(super) app: Option<AppContext>,
    pub(super) sb_engine: StoredValue<SponsorBlockEngine>,
    pub(super) guard: StoredValue<StillWatchingGuard>,
    pub(super) play_session: StoredValue<PlaySession>,
    pub(super) prefetch_gate: StoredValue<PrefetchGate>,
    pub(super) fetch_seq: StoredValue<u64>,
    prefs_fetching: StoredValue<bool>,
    pub(super) reextracts: StoredValue<(String, u32, f64)>,
    pub(super) last_flush: StoredValue<Option<(String, i64)>>,
    pub(super) last_position: StoredValue<f64>,
    party_revision: StoredValue<u64>,
    elements: StoredValue<Option<(HtmlVideoElement, HtmlAudioElement)>, LocalStorage>,
    pub(crate) shaka: StoredValue<ShakaSlot, LocalStorage>,
    media_session: StoredValue<Option<TubeMediaSession>, LocalStorage>,
    playback_lease: StoredValue<Option<crate::playback_arbiter::MediaSessionLease>, LocalStorage>,
    pub(super) primed: StoredValue<Option<Primed>, LocalStorage>,
    sb_timer: StoredValue<Option<Timeout>, LocalStorage>,
    toast_timer: StoredValue<Option<Timeout>, LocalStorage>,
    seek_flush_timer: StoredValue<Option<Timeout>, LocalStorage>,
    flush_timer: StoredValue<Option<Interval>, LocalStorage>,
    pub(super) repair_timer: StoredValue<Option<Timeout>, LocalStorage>,
    pub(super) segments_timer: StoredValue<Option<Timeout>, LocalStorage>,
    pub(super) settle_timer: StoredValue<Option<Timeout>, LocalStorage>,
    pub(super) ticker: StoredValue<Option<Interval>, LocalStorage>,
}

impl TubeUiContext {
    // -- Locked contract ----------------------------------------------------------------------

    pub fn is_playing_locally(&self) -> bool {
        self.mode.get_untracked() != TubePlayerMode::Off && self.playing.get_untracked()
    }

    /// Beacons the current position, leaves any active watch party, then stops local playback
    /// (the session is ending).
    pub fn flush_progress_before_logout(&self) {
        self.flush_progress(TubeFlushReason::Logout);
        if self.party.with_untracked(Option::is_some) {
            self.party_leave();
        }
        self.stop_timers();
        self.media_pause();
        self.clear_media_session_if_owned();
        let _ = self.fetch_seq.try_update_value(|s| *s = s.wrapping_add(1));
        self.drop_lookahead();
        let _ = self.playing.try_set(false);
        let _ = self.party.try_set(None);
        let _ = self.watch.try_set(None);
        let _ = self.video_id.try_set(None);
        let _ = self.load_state.try_set(TubeLoadState::Idle);
        let _ = self.mode.try_set(TubePlayerMode::Off);
    }

    pub fn handle_remote_tube_path(&self, remote_path: &str, device_label: &str) {
        let path = remote_path.trim();
        if path.is_empty() || !is_youtube_path(path) {
            return;
        }
        let view = parse_tube_view(path);
        if let TubeView::Watch { video_id, .. } = &view {
            let same = self.video_id.get_untracked().as_deref() == Some(video_id.as_str());
            if same && self.is_playing_locally() {
                return;
            }
        }
        let summary = match &view {
            TubeView::Watch { .. } => "Continue watching YouTube".to_string(),
            other => format!("Continue on YouTube · {}", other.title()),
        };
        self.remote_handoff
            .set(Some((path.to_string(), summary, device_label.to_string())));
    }

    pub fn handle_ws_event(&self, ev: &WsServerEvent) {
        match ev {
            WsServerEvent::TubeProgressUpdated {
                video_id,
                position_secs,
                duration_secs,
                completed,
                origin_device_id,
            } => {
                if self.local_device_id().as_deref() == Some(origin_device_id.as_str()) {
                    return;
                }
                let mark = TubeProgressMark {
                    position_secs: *position_secs as f64,
                    duration_secs: *duration_secs as f64,
                    completed: *completed,
                };
                let _ = self.progress_marks.try_update(|m| {
                    m.insert(video_id.clone(), mark);
                });
            }
            WsServerEvent::TubePrefsSynced {
                revision,
                prefs_json,
            } => {
                let current = self.prefs.with_untracked(|e| e.revision);
                if *revision < current {
                    return;
                }
                let parsed = serde_json::from_str::<TubePrefs>(prefs_json)
                    .ok()
                    .or_else(|| {
                        serde_json::from_str::<TubePrefsEnvelope>(prefs_json)
                            .ok()
                            .map(|e| e.prefs)
                    });
                if let Some(prefs) = parsed {
                    let _ = self.prefs.try_update(|e| {
                        e.prefs = prefs;
                        e.revision = *revision;
                    });
                    let _ = self.prefs_loaded.try_set(true);
                    self.refresh_sb_markers();
                }
            }
            WsServerEvent::TubeImportProgress { kind, done, total } => {
                let _ = self
                    .import_progress
                    .try_set(Some((kind.clone(), *done, *total)));
                if kind == "subscriptions" && *done >= *total {
                    let _ = self
                        .subscriptions_revision
                        .try_update(|v| *v = v.wrapping_add(1));
                }
            }
            WsServerEvent::TubeSubscriptionsChanged => {
                let _ = self
                    .subscriptions_revision
                    .try_update(|v| *v = v.wrapping_add(1));
            }
            WsServerEvent::TubeImportReviewChanged => {
                let _ = self
                    .import_review_revision
                    .try_update(|v| *v = v.wrapping_add(1));
            }
            WsServerEvent::TubePartyUpdated {
                code,
                revision,
                room_json,
            } => {
                let ours = self
                    .party
                    .with_untracked(|p| p.as_ref().map(|r| r.code == *code))
                    .unwrap_or(false);
                if !ours || *revision < self.party_revision.get_value() {
                    return;
                }
                match serde_json::from_str::<TubePartyRoomState>(room_json) {
                    Ok(room) => {
                        let me = self.local_user_id();
                        let still_member = me.as_deref().is_none_or(|me| {
                            room.participants.is_empty()
                                || room.participants.iter().any(|p| p.user_id == me)
                        });
                        if still_member {
                            self.apply_party_room(room);
                        } else {
                            self.party.set(None);
                            self.clear_party_url();
                            self.toast("warn", "You left the watch party.");
                        }
                    }
                    Err(_) if room_json.trim().is_empty() || room_json.trim() == "null" => {
                        self.party.set(None);
                        self.clear_party_url();
                        self.toast("warn", "The watch party ended.");
                    }
                    Err(_) => {}
                }
            }
            WsServerEvent::TubeStatusUpdated { tube }
                if !(tube.enabled && tube.allowed) && self.video_id.get_untracked().is_some() =>
            {
                self.close();
            }
            _ => {}
        }
    }

    // -- App plumbing ---------------------------------------------------------------------------

    fn local_device_id(&self) -> Option<String> {
        self.app.map(|a| a.local_device_id())
    }

    pub(crate) fn local_user_id(&self) -> Option<String> {
        self.app.and_then(|a| {
            a.session
                .try_with_untracked(|s| s.as_ref().map(|s| s.user.id.clone()))
                .flatten()
        })
    }

    pub(crate) fn toast(&self, tone: &str, message: impl Into<String>) {
        if let Some(app) = self.app {
            app.show_toast(tone, message);
        }
    }

    fn server_quality_cap(&self) -> u16 {
        self.app
            .and_then(|a| {
                a.session
                    .try_with_untracked(|s| s.as_ref().map(|s| s.tube.max_height))
                    .flatten()
            })
            .unwrap_or(0)
    }

    /// Quality cap for the next load / ABR reset (`0` = uncapped).
    pub fn effective_max_height(&self) -> u16 {
        let quality = self.prefs.with_untracked(|e| e.prefs.quality);
        let device = self.device_prefs.get_untracked();
        effective_quality_cap(quality, self.server_quality_cap(), &device)
    }

    /// Title to show for a video, honouring the DeArrow titles preference.
    pub fn display_title(&self, video: &TubeVideoSummary) -> String {
        let dearrow = self.prefs.with(|e| e.prefs.dearrow.titles);
        match (&video.dearrow_title, dearrow) {
            (Some(t), true) if !t.trim().is_empty() => t.clone(),
            _ => video.title.clone(),
        }
    }

    /// Thumbnail to show for a video, honouring the DeArrow thumbnails preference.
    pub fn display_thumb(&self, video: &TubeVideoSummary) -> String {
        let dearrow = self.prefs.with(|e| e.prefs.dearrow.thumbnails);
        match (&video.dearrow_thumbnail_url, dearrow) {
            (Some(u), true) if !u.trim().is_empty() => u.clone(),
            _ => video.thumbnail_url.clone(),
        }
    }

    /// Watched fraction for card progress bars: live marks first, then the summary itself.
    pub fn progress_fraction(&self, video: &TubeVideoSummary) -> Option<f64> {
        if let Some(mark) = self
            .progress_marks
            .with(|m| m.get(&video.video_id).copied())
        {
            return Some(mark.fraction());
        }
        if video.completed {
            return Some(1.0);
        }
        let watched = video.watched_secs.filter(|w| w.is_finite() && *w > 0.0)?;
        let duration = video.duration_secs.filter(|d| *d > 0)? as f64;
        Some((watched / duration).clamp(0.0, 1.0))
    }

    // -- Elements -------------------------------------------------------------------------------

    pub(crate) fn bind_elements(&self, video: HtmlVideoElement, audio: HtmlAudioElement) {
        self.elements.set_value(Some((video, audio)));
        self.apply_device_prefs_to_media();
    }

    pub(crate) fn unbind_elements(&self) {
        let _ = self.elements.try_update_value(|slot| *slot = None);
    }

    pub(crate) fn video_element(&self) -> Option<HtmlVideoElement> {
        self.elements
            .try_with_value(|e| e.as_ref().map(|(v, _)| v.clone()))
            .flatten()
    }

    pub(crate) fn audio_element(&self) -> Option<HtmlAudioElement> {
        self.elements
            .try_with_value(|e| e.as_ref().map(|(_, a)| a.clone()))
            .flatten()
    }

    pub(crate) fn shaka_player(&self) -> Option<Rc<ShakaPlayer>> {
        self.shaka
            .try_with_value(|slot| match slot {
                ShakaSlot::Ready(p) => Some(Rc::clone(p)),
                _ => None,
            })
            .flatten()
    }

    /// The element currently driving playback.
    pub(crate) fn media(&self) -> Option<HtmlMediaElement> {
        let target = self.target.try_get_untracked()?;
        self.elements
            .try_with_value(|e| {
                e.as_ref().map(|(v, a)| match target {
                    TubeMediaTarget::Video => HtmlMediaElement::from(v.clone()),
                    TubeMediaTarget::Audio => HtmlMediaElement::from(a.clone()),
                })
            })
            .flatten()
    }

    pub(super) fn each_media(&self, f: impl Fn(&HtmlMediaElement)) {
        let _ = self.elements.try_with_value(|e| {
            if let Some((v, a)) = e.as_ref() {
                f(v.as_ref());
                f(a.as_ref());
            }
        });
    }

    /// The precise playhead (element first, then the last `timeupdate`).
    pub fn precise_time(&self) -> f64 {
        self.media()
            .map(|m| m.current_time())
            .filter(|t| t.is_finite())
            .unwrap_or_else(|| self.current_time.get_untracked())
    }

    fn playback_rate(&self) -> f64 {
        self.media()
            .map(|m| m.playback_rate())
            .filter(|r| r.is_finite() && *r > 0.0)
            .unwrap_or_else(|| self.device_prefs.with_untracked(|p| p.playback_rate))
    }

    pub(crate) fn claim_playback(&self) -> crate::playback_arbiter::MediaSessionLease {
        if let Some(existing) = self
            .playback_lease
            .try_with_value(|slot| {
                slot.clone()
                    .filter(crate::playback_arbiter::MediaSessionLease::is_current)
            })
            .flatten()
        {
            return existing;
        }
        let lease = crate::playback_arbiter::playback_arbiter()
            .claim(crate::playback_arbiter::PlayerSource::Tube);
        let _ = self.playback_lease.try_set_value(Some(lease.clone()));
        lease
    }

    /// Takes playback ownership when the element starts playing. If Music or Jellyfin used
    /// `navigator.mediaSession` in between, their handlers are still registered there, so
    /// ownership alone is not enough: YouTube's own metadata and handlers go back too.
    fn resume_playback_ownership(&self) {
        if self.owns_media_session() {
            return;
        }
        let _ = self.claim_playback();
        if let Some(bundle) = self.watch.try_get_untracked().flatten() {
            crate::tube::player_host::install_media_session(*self, &bundle);
        }
    }

    pub(crate) fn owns_media_session(&self) -> bool {
        self.playback_lease
            .try_with_value(|slot| {
                slot.as_ref()
                    .is_some_and(crate::playback_arbiter::MediaSessionLease::is_current)
            })
            .unwrap_or(false)
    }

    pub(crate) fn clear_media_session_if_owned(&self) {
        if let Some(session) = self.media_session.try_update_value(Option::take).flatten() {
            session.clear();
        }
        if let Some(lease) = self.playback_lease.try_update_value(Option::take).flatten() {
            lease.release_and_clear(bridge::clear_tube_media_session);
        }
    }

    pub(crate) fn install_media_session(&self, session: TubeMediaSession) {
        // The new session already replaced the browser handlers; replacing the slot drops
        // any previous session's closures without calling `clear()`.
        let _ = self
            .media_session
            .try_update_value(|slot| slot.replace(session));
    }

    pub(crate) fn apply_device_prefs_to_media(&self) {
        let prefs = self.device_prefs.get_untracked();
        let sb_mute = self.sb_muting.get_untracked();
        let rate = clamp_playback_rate(self.wanted_rate());
        self.each_media(|m| {
            m.set_volume(clamp_volume(prefs.volume));
            m.set_muted(prefs.muted || sb_mute);
            m.set_playback_rate(rate);
        });
    }

    fn save_device_prefs(&self) {
        self.device_prefs.with_untracked(TubeDevicePrefs::save);
    }

    // -- Raw media operations (no party broadcast) ------------------------------------------------

    pub(crate) fn media_play(&self) {
        if self.app.is_some_and(|a| {
            a.route
                .try_get_untracked()
                .is_some_and(|r| r.is_immersive())
        }) {
            return;
        }
        let Some(media) = self.media() else {
            return;
        };
        self.resume_playback_ownership();
        if media.paused() {
            self.return_to_window();
        }
        if let Ok(promise) = media.play() {
            let ctx = *self;
            spawn_local(async move {
                if wasm_bindgen_futures::JsFuture::from(promise).await.is_err() {
                    let _ = ctx.playing.try_set(false);
                }
            });
        }
    }

    pub(crate) fn media_pause(&self) {
        if let Some(media) = self.media() {
            let _ = media.pause();
        }
    }

    pub(crate) fn media_seek(&self, secs: f64) {
        let target = match self.live.get_untracked() {
            Some(view) if !view.dvr => return,
            Some(view) => {
                self.note_live_seek(secs);
                view.clamp_seek(secs)
            }
            // A broadcast that hasn't been measured yet has no positions to go to.
            None if self.is_broadcast() => return,
            None => {
                let duration = self.duration.get_untracked();
                let target = if secs.is_finite() { secs.max(0.0) } else { 0.0 };
                if duration.is_finite() && duration > 0.0 {
                    target.min((duration - 0.25).max(0.0))
                } else {
                    target
                }
            }
        };
        if let Some(media) = self.media() {
            self.place_playhead(&media, target);
        }
        self.current_time.set(target);
        self.refresh_live();
    }

    // -- User playback actions --------------------------------------------------------------------

    /// Records deliberate input for the "Still watching?" guard.
    pub fn touch(&self) {
        let now = now_ms() as u64;
        let _ = self
            .guard
            .try_update_value(|g| g.record_user_interaction(now));
    }

    pub fn play(&self) {
        self.touch();
        self.still_watching.set(false);
        match self.load_state.get_untracked() {
            TubeLoadState::Failed(_) => {
                self.try_again();
                return;
            }
            TubeLoadState::Waiting(_) => {
                self.check_broadcast();
                return;
            }
            _ => {}
        }
        self.media_play();
        self.party_send(
            TubePartyControlAction::Play,
            Some(self.precise_time()),
            None,
        );
    }

    pub fn pause(&self) {
        self.touch();
        self.cancel_autoplay();
        self.media_pause();
        self.party_send(
            TubePartyControlAction::Pause,
            Some(self.precise_time()),
            None,
        );
    }

    pub fn toggle_play(&self) {
        let paused = self.media().map(|m| m.paused()).unwrap_or(true);
        if paused {
            self.play();
        } else {
            self.pause();
        }
    }

    /// A user seek (seekbar, keys, chapters, media session).
    pub fn seek_to(&self, secs: f64) {
        self.touch();
        self.note_moved();
        self.media_seek(secs);
        self.sb_evaluate(true);
        self.schedule_seek_flush();
        self.party_send_seek();
    }

    /// A seek from the system player, which counts from the start of what it shows.
    pub(crate) fn seek_to_elapsed(&self, secs: f64) {
        let start = self.live.with_untracked(|v| v.map_or(0.0, |v| v.start));
        self.seek_to(start + secs);
    }

    pub(super) fn party_send_seek(&self) {
        self.party_send(
            TubePartyControlAction::Seek,
            Some(self.precise_time()),
            None,
        );
    }

    pub fn seek_by(&self, delta: f64) {
        // Nothing lies ahead of a broadcast; seeking there would only interrupt it.
        if delta > 0.0 && self.live.with_untracked(|v| v.is_some_and(|v| v.at_edge)) {
            self.touch();
            return;
        }
        self.seek_to(self.precise_time() + delta);
    }

    /// Seeks to `fraction` (`0.0..=1.0`) of the video, or of a broadcast's rewindable window.
    pub fn seek_fraction(&self, fraction: f64) {
        if let Some(view) = self.live.get_untracked() {
            self.seek_to(view.time_at(fraction));
            return;
        }
        let d = self.duration.get_untracked();
        if d.is_finite() && d > 0.0 {
            self.seek_to(d * fraction.clamp(0.0, 1.0));
        }
    }

    pub fn set_volume(&self, volume: f64) {
        self.touch();
        let v = clamp_volume(volume);
        self.device_prefs.update(|p| {
            p.volume = v;
            if v > 0.0 && p.muted {
                p.muted = false;
            }
        });
        let muted = self.device_prefs.with_untracked(|p| p.muted);
        let _ = self
            .sb_engine
            .try_update_value(|e| e.set_player_muted(muted));
        self.apply_device_prefs_to_media();
        self.save_device_prefs();
    }

    pub fn set_muted(&self, muted: bool) {
        self.touch();
        self.device_prefs.update(|p| p.muted = muted);
        let _ = self
            .sb_engine
            .try_update_value(|e| e.set_player_muted(muted));
        self.apply_device_prefs_to_media();
        self.save_device_prefs();
    }

    pub fn toggle_mute(&self) {
        let muted = self.device_prefs.with_untracked(|p| p.muted);
        self.set_muted(!muted);
    }

    pub fn set_rate(&self, rate: f64) {
        self.touch();
        let mut r = clamp_playback_rate(rate);
        if self.live.with_untracked(|v| v.is_some_and(|v| v.at_edge)) {
            r = r.min(1.0);
        }
        self.device_prefs.update(|p| p.playback_rate = r);
        self.apply_device_prefs_to_media();
        self.save_device_prefs();
        self.sb_evaluate(false);
        self.party_send(TubePartyControlAction::SetRate, None, Some(r));
    }

    /// Steps through [`PLAYBACK_RATES`] (`<` / `>` shortcuts).
    pub fn step_rate(&self, faster: bool) {
        let current = self.device_prefs.with_untracked(|p| p.playback_rate);
        let next = if faster {
            PLAYBACK_RATES
                .iter()
                .copied()
                .find(|r| *r > current + 0.001)
                .unwrap_or(PLAYBACK_RATES[PLAYBACK_RATES.len() - 1])
        } else {
            PLAYBACK_RATES
                .iter()
                .rev()
                .copied()
                .find(|r| *r < current - 0.001)
                .unwrap_or(PLAYBACK_RATES[0])
        };
        self.set_rate(next);
    }

    /// Switches between the `<video>` pipeline and the progressive `<audio>` stream, keeping
    /// the position and play state.
    pub fn set_audio_only(&self, audio_only: bool) {
        self.touch();
        if self.device_prefs.with_untracked(|p| p.audio_only) == audio_only {
            return;
        }
        self.device_prefs.update(|p| p.audio_only = audio_only);
        self.save_device_prefs();
        if self.watch.with_untracked(Option::is_some) {
            self.reload_media();
        }
    }

    pub fn set_wide(&self, wide: bool) {
        self.device_prefs.update(|p| p.theater_mode = wide);
        self.save_device_prefs();
    }

    /// `None` = Auto (ABR); `Some(id)` pins a Shaka variant (or simulated demo ladder item).
    pub fn select_quality(&self, variant_id: Option<u32>) {
        self.touch();
        let shaka_has_video = self
            .shaka_player()
            .is_some_and(|s| s.variants().iter().any(|v| !v.is_audio_only()));
        if shaka_has_video {
            if let Some(shaka) = self.shaka_player() {
                match variant_id {
                    None => {
                        shaka.set_abr(true, self.effective_max_height());
                        self.abr_auto.set(true);
                        self.note_choice(|c| c.height_fps = None);
                    }
                    Some(id) => {
                        if shaka.select_variant(id) {
                            self.abr_auto.set(false);
                            let picked = shaka.variants().into_iter().find(|v| v.id == id);
                            self.note_choice(|c| {
                                c.height_fps = picked.map(|v| (v.height, v.high_frame_rate()));
                            });
                        }
                    }
                }
                self.variants.set(shaka.variants());
            }
            return;
        }
        // Demo progressive clips advertise a synthetic quality ladder without Shaka ABR tracks.
        let is_demo = self
            .watch
            .with_untracked(|w| w.as_ref().is_some_and(|w| w.client_used == "demo"));
        if !is_demo {
            return;
        }
        match variant_id {
            None => {
                self.abr_auto.set(true);
                let top = self.variants.with_untracked(|v| v.first().cloned());
                self.active_variant.set(top);
            }
            Some(id) => {
                if let Some(picked) = self
                    .variants
                    .with_untracked(|v| v.iter().find(|item| item.id == id).cloned())
                {
                    self.abr_auto.set(false);
                    self.active_variant.set(Some(picked));
                }
            }
        }
    }

    /// `None` hides captions.
    pub fn select_caption(&self, lang: Option<String>) {
        self.touch();
        if let Some(shaka) = self.shaka_player() {
            shaka.select_text_track(lang.as_deref());
        }
        self.note_choice(|c| c.caption = Some(lang.clone()));
        self.caption_lang.set(lang);
    }

    pub fn toggle_captions(&self) {
        if self.caption_lang.get_untracked().is_some() {
            self.select_caption(None);
            return;
        }
        let pick = self.watch.with_untracked(|w| {
            let w = w.as_ref()?;
            let mut prefs = self.prefs.with_untracked(|e| e.prefs.clone());
            prefs.captions_enabled = true;
            preferred_caption(&w.captions, &prefs).map(|c| c.lang.clone())
        });
        match pick {
            Some(lang) => self.select_caption(Some(lang)),
            None => self.toast("info", "No captions for this video."),
        }
    }

    pub fn select_audio_track(&self, track: TubeAudioTrackOption) {
        self.touch();
        if let Some(shaka) = self.shaka_player() {
            if shaka.select_audio_track(&track.lang, Some(&track.label)) {
                self.note_choice(|c| c.audio = Some(track.clone()));
                self.audio_track_id.set(Some(track.id));
                self.audio_lang.set(Some(track.lang));
                let variants = shaka.variants();
                if let Some(active) = variants.iter().find(|v| v.active).cloned() {
                    self.active_variant.set(Some(active));
                }
                self.variants.set(variants);
                return;
            }
        }
        let is_demo = self
            .watch
            .with_untracked(|w| w.as_ref().is_some_and(|w| w.client_used == "demo"));
        if is_demo {
            self.audio_track_id.set(Some(track.id));
            self.audio_lang.set(Some(track.lang));
        }
    }

    pub fn select_audio_lang(&self, lang: String) {
        let track = self.watch.with_untracked(|w| {
            w.as_ref()
                .and_then(|w| preferred_audio_track(&w.audio_tracks, Some(&lang)))
                .cloned()
        });
        match track {
            Some(track) => self.select_audio_track(track),
            None => {
                self.touch();
                if let Some(shaka) = self.shaka_player() {
                    if shaka.select_audio_lang(&lang) {
                        self.audio_track_id.set(None);
                        self.audio_lang.set(Some(lang));
                        self.variants.set(shaka.variants());
                        return;
                    }
                }
                let is_demo = self
                    .watch
                    .with_untracked(|w| w.as_ref().is_some_and(|w| w.client_used == "demo"));
                if is_demo {
                    self.audio_track_id.set(None);
                    self.audio_lang.set(Some(lang));
                }
            }
        }
    }

    pub(crate) fn sync_active_audio_from_variant(&self, variant: Option<&ShakaVariantInfo>) {
        let Some(variant) = variant else {
            return;
        };
        let matched = self.watch.try_with_untracked(|w| {
            w.as_ref()
                .and_then(|w| match_audio_track_for_variant(&w.audio_tracks, variant))
                .cloned()
        });
        if let Some(Some(track)) = matched {
            set_if_changed(self.audio_track_id, Some(track.id));
            set_if_changed(self.audio_lang, Some(track.lang));
        } else {
            let lang = variant.language.trim();
            if !lang.is_empty() && !lang.eq_ignore_ascii_case("und") {
                set_if_changed(self.audio_lang, Some(lang.to_string()));
            }
        }
    }

    // -- Video lifecycle ----------------------------------------------------------------------------

    /// Whether another re-extraction is allowed for `id` right now.
    pub(super) fn may_reextract(&self, id: &str) -> bool {
        let now = now_ms();
        self.reextracts
            .try_update_value(|(vid, count, first)| {
                if vid != id || now - *first > REEXTRACT_WINDOW_MS {
                    *vid = id.to_string();
                    *count = 0;
                    *first = now;
                }
                *count += 1;
                *count <= MAX_REEXTRACTS
            })
            .unwrap_or(false)
    }

    /// The last re-extraction never got as far as McHub.
    pub(super) fn forget_reextract(&self) {
        let _ = self
            .reextracts
            .try_update_value(|(_, count, _)| *count = count.saturating_sub(1));
    }

    /// Stops playback and hides the player.
    pub fn close(&self) {
        if self.party.with_untracked(Option::is_some) {
            self.party_leave();
        }
        self.begin_video_switch();
        self.drop_lookahead();
        if let Some(shaka) = self.shaka_player() {
            spawn_local(async move { shaka.unload().await });
        }
        if let Some(audio) = self.audio_element() {
            let _ = audio.remove_attribute("src");
            audio.load();
        }
        self.clear_media_session_if_owned();
        self.video_id.set(None);
        self.settle();
        self.load_state.set(TubeLoadState::Idle);
        self.playlist_id.set(None);
        self.queue_open.set(false);
        self.mode.set(TubePlayerMode::Off);
    }

    /// The canonical watch href for the current video at the current position.
    pub fn current_watch_href(&self) -> Option<String> {
        let id = self.video_id.get_untracked()?;
        let t = self.precise_time();
        // A position in a broadcast means nothing later on.
        let start = (t >= 1.0 && !self.is_broadcast()).then(|| t.floor() as u64);
        let mut href = tube_watch_href(&id, start, self.playlist_id.get_untracked().as_deref());
        if let Some(code) = self
            .party
            .with_untracked(|p| p.as_ref().map(|r| r.code.clone()))
        {
            href.push_str("&party=");
            href.push_str(&encode_uri_component(&code));
        }
        Some(href)
    }

    /// Opens a video: in place while the mini player is up on a non-YouTube page, otherwise by
    /// navigating to its watch page (which drives [`TubeUiContext::open_video`]).
    pub fn play_video(&self, video_id: &str, start: Option<u64>) {
        let path = self.app.map(|a| a.path.get_untracked()).unwrap_or_default();
        let in_tube = is_youtube_path(&path);
        match self.app {
            Some(app) if in_tube || self.mode.get_untracked() != TubePlayerMode::Mini => {
                app.navigate(&tube_watch_href(
                    video_id,
                    start,
                    self.playlist_id.get_untracked().as_deref(),
                ));
            }
            _ => self.open_video(video_id, start.map(|s| s as f64), true),
        }
    }

    /// Back to the full watch page.
    pub fn expand(&self) {
        if let (Some(app), Some(href)) = (self.app, self.current_watch_href()) {
            app.navigate(&href);
        }
    }

    /// Leaves the watch page while playback continues in the mini player.
    pub fn minimize(&self) {
        let Some(app) = self.app else {
            return;
        };
        let back = self.return_path.get_untracked();
        let target = if back.trim().is_empty() {
            "/youtube".to_string()
        } else {
            back
        };
        app.navigate(&target);
    }

    /// Keeps [`TubeUiContext::mode`] in step with the current path.
    pub(crate) fn sync_mode_with_path(&self, path: &str) {
        let on_watch = is_youtube_path(path)
            && matches!(
                parse_tube_view(path),
                TubeView::Watch { .. } | TubeView::Party { .. }
            );
        let on_immersive = crate::Route::from_path(path).is_immersive();
        if on_immersive {
            // Jellyfin's full-screen player owns audio/video while immersive; pause any
            // active YouTube stream and cancel pending autoplay so both players never play
            // simultaneously while the mini dock is hidden.
            self.cancel_autoplay();
            self.each_media(|m| {
                if !m.paused() {
                    let _ = m.pause();
                }
            });
        } else if !on_watch {
            set_if_changed(self.return_path, path.to_string());
        }
        let has_video = self.video_id.with_untracked(Option::is_some);
        let next = mode_for_path(path, has_video);
        if next != TubePlayerMode::Theater {
            set_if_changed(self.queue_open, false);
            set_if_changed(self.party_open, false);
        }
        set_if_changed(self.mode, next);
    }

    // -- Media element events (called by the host) -------------------------------------------------

    pub(crate) fn is_active(&self, target: TubeMediaTarget) -> bool {
        self.target.try_get_untracked() == Some(target)
    }

    pub(crate) fn on_time_update(&self) {
        let t = self.precise_time();
        let previous = self.current_time.get_untracked();
        set_if_changed(self.current_time, t);
        self.sb_evaluate(false);
        let view = self.live.get_untracked();
        if t.floor() != previous.floor()
            && self.owns_media_session()
            && !view.is_some_and(|v| v.on_air)
        {
            let d = self.duration.get_untracked();
            if d.is_finite() && d > 0.0 {
                let t = view.map_or(t, |v| v.elapsed(t));
                bridge::update_tube_position_state(d, self.playback_rate(), t.min(d));
            }
        }
    }

    pub(crate) fn on_duration(&self, duration: f64) {
        // Browsers invent lengths for broadcasts; the window says all there is to know.
        if duration.is_finite() && duration > 0.0 && !self.is_broadcast() {
            set_if_changed(self.duration, duration);
            self.refresh_sb_markers();
        }
    }

    pub(crate) fn on_buffered(&self, end: f64) {
        if end.is_finite() {
            set_if_changed(self.buffered_end, end);
        }
    }

    pub(crate) fn on_play_event(&self) {
        self.resume_playback_ownership();
        set_if_changed(self.playing, true);
        set_if_changed(self.buffering, false);
        self.on_playback_moves();
        self.start_flush_timer();
        self.sb_evaluate(false);
    }

    pub(crate) fn on_pause_event(&self) {
        set_if_changed(self.playing, false);
        self.stop_flush_timer();
        let _ = self.sb_timer.try_update_value(|t| *t = None);
        let ended = self.media().map(|m| m.ended()).unwrap_or(false);
        if !ended {
            self.flush_progress(TubeFlushReason::Pause);
        }
    }

    pub(crate) fn on_seeked(&self) {
        let t = self.precise_time();
        set_if_changed(self.current_time, t);
        self.refresh_live();
        self.sb_evaluate(false);
    }

    pub(crate) fn on_ended(&self) {
        set_if_changed(self.playing, false);
        self.stop_flush_timer();
        self.flush_progress(TubeFlushReason::Ended);
        if self.party.with_untracked(Option::is_some) {
            return;
        }
        let Some((item, queued)) = self.next_up() else {
            return;
        };
        if !queued {
            self.unchosen.set_value(Some(item.video_id.clone()));
        }
        let now = now_ms() as u64;
        let allowed = self.guard.with_value(|g| g.can_autoplay_next(now));
        if !allowed {
            self.pending_next.set(Some(item));
            self.still_watching.set(true);
            return;
        }
        let _ = self.guard.try_update_value(|g| g.record_autoplay(now));
        self.advance_to(item);
    }

    /// What plays after the current video, and whether the viewer queued it themselves.
    pub(super) fn next_up(&self) -> Option<(TubeQueueItem, bool)> {
        let queued = self.queue.with_untracked(|q| q.peek_next().cloned());
        if let Some(item) = queued {
            return Some((item, true));
        }
        if !self.prefs.with_untracked(|e| e.prefs.autoplay) {
            return None;
        }
        let current = self.video_id.get_untracked();
        self.watch.with_untracked(|w| {
            self.not_interested.with_untracked(|skip| {
                next_related(w.as_ref()?, current.as_deref(), skip)
                    .map(|v| (self.queue_item(v), false))
            })
        })
    }

    /// "Yes, keep watching".
    pub fn confirm_still_watching(&self) {
        self.touch();
        self.still_watching.set(false);
        match self.pending_next.get_untracked() {
            Some(item) => {
                self.pending_next.set(None);
                self.advance_to(item);
            }
            None => self.media_play(),
        }
    }

    pub fn dismiss_still_watching(&self) {
        self.touch();
        self.still_watching.set(false);
        self.pending_next.set(None);
        self.unchosen.set_value(None);
    }

    fn advance_to(&self, item: TubeQueueItem) {
        let _ = self.queue.try_update(|q| {
            if q.position_of(&item.video_id).is_some() {
                q.set_current(&item.video_id);
            }
        });
        self.play_video(&item.video_id, None);
    }

    pub(crate) fn on_buffering(&self, buffering: bool) {
        set_if_changed(self.buffering, buffering);
    }

    pub(crate) fn mark_ready(&self) {
        self.load_state.set(TubeLoadState::Ready);
        self.reset_buffer();
        self.start_ticking();
        self.refresh_live();
    }

    // -- Queue ----------------------------------------------------------------------------------

    pub fn enqueue(&self, item: TubeQueueItem) -> bool {
        let added = self.queue.try_update(|q| q.enqueue(item)).unwrap_or(false);
        if added {
            self.toast("ok", "Added to queue.");
        } else {
            self.toast("info", "Already in the queue.");
        }
        added
    }

    pub fn enqueue_next(&self, item: TubeQueueItem) {
        if self.queue.try_update(|q| q.add_next(item)).unwrap_or(false) {
            self.toast("ok", "Playing next.");
        }
    }

    /// Replaces the queue and starts playing `items[start]`.
    pub fn play_all(&self, items: Vec<TubeQueueItem>, start: usize, playlist_id: Option<String>) {
        if items.is_empty() {
            return;
        }
        self.touch();
        self.queue.update(|q| q.replace_from_playlist(items, start));
        self.playlist_id.set(playlist_id);
        let first = self.queue.with_untracked(|q| q.current().cloned());
        if let Some(item) = first {
            self.play_video(&item.video_id, None);
        }
    }

    pub fn play_queue_index(&self, index: usize) {
        self.touch();
        let item = self.queue.with_untracked(|q| q.items().get(index).cloned());
        if let Some(item) = item {
            self.queue.update(|q| {
                q.set_current(&item.video_id);
            });
            self.play_video(&item.video_id, None);
        }
    }

    pub fn has_next(&self) -> bool {
        self.queue.with(TubeQueueState::has_next)
    }

    /// The next video in the queue (tracked).
    pub fn next_id(&self) -> Option<String> {
        self.queue
            .with(|q| q.peek_next().map(|item| item.video_id.clone()))
    }

    pub fn has_prev(&self) -> bool {
        self.queue.with(TubeQueueState::has_prev)
    }

    pub fn next(&self) {
        self.touch();
        let item = self.queue.try_update(|q| q.next_item().cloned()).flatten();
        if let Some(item) = item {
            self.play_video(&item.video_id, None);
        }
    }

    /// Restarts the video when past 3 s, otherwise plays the previous queue item. A broadcast
    /// has no beginning to go back to.
    pub fn prev(&self) {
        self.touch();
        let has_prev = self.queue.with_untracked(TubeQueueState::has_prev);
        if self.is_broadcast() {
            if !has_prev {
                return;
            }
        } else if self.precise_time() > 3.0 || !has_prev {
            self.seek_to(0.0);
            return;
        }
        let item = self.queue.try_update(|q| q.prev_item().cloned()).flatten();
        if let Some(item) = item {
            self.play_video(&item.video_id, None);
        }
    }

    // -- Preferences ------------------------------------------------------------------------------

    pub fn ensure_prefs_loaded(&self) {
        if self.prefs_loaded.get_untracked() || self.prefs_fetching.get_value() {
            return;
        }
        let tube_allowed = self
            .app
            .and_then(|a| {
                a.session
                    .try_with_untracked(|s| s.as_ref().map(|s| s.tube.enabled && s.tube.allowed))
                    .flatten()
            })
            .unwrap_or(false);
        if !tube_allowed {
            return;
        }
        self.prefs_fetching.set_value(true);
        let ctx = *self;
        spawn_local(async move {
            let result = api_get::<TubePrefsEnvelope>("/api/hub/tube/prefs").await;
            let _ = ctx.prefs_fetching.try_set_value(false);
            if let Ok(env) = result {
                let current = ctx.prefs.try_with_untracked(|e| e.revision).unwrap_or(0);
                if env.revision >= current {
                    let _ = ctx.prefs.try_set(env);
                }
                let _ = ctx.prefs_loaded.try_set(true);
                ctx.refresh_sb_markers();
            }
        });
    }

    /// Optimistically applies `next` and persists it (`PUT /api/hub/tube/prefs`).
    pub fn save_prefs(&self, next: TubePrefs) {
        let previous = self.prefs.get_untracked();
        self.prefs.update(|e| e.prefs = next.clone());
        self.refresh_sb_markers();
        let ctx = *self;
        spawn_local(async move {
            match api_put::<_, TubePrefsEnvelope>("/api/hub/tube/prefs", &next).await {
                Ok(env) => {
                    let _ = ctx.prefs.try_set(env);
                    let _ = ctx.prefs_loaded.try_set(true);
                }
                Err(err) => {
                    let _ = ctx.prefs.try_set(previous);
                    ctx.refresh_sb_markers();
                    ctx.toast(
                        "bad",
                        format!("Couldn't save YouTube settings: {}", err.message),
                    );
                }
            }
        });
    }

    pub fn update_prefs(&self, f: impl FnOnce(&mut TubePrefs)) {
        let mut prefs = self.prefs.with_untracked(|e| e.prefs.clone());
        f(&mut prefs);
        self.save_prefs(prefs);
    }

    pub fn update_device_prefs(&self, f: impl FnOnce(&mut TubeDevicePrefs)) {
        self.device_prefs.update(|p| {
            f(p);
            *p = p.clone().sanitized();
        });
        self.save_device_prefs();
        self.apply_device_prefs_to_media();
    }

    // -- SponsorBlock -------------------------------------------------------------------------------

    pub fn refresh_sb_markers(&self) {
        let Some(sb) = self
            .prefs
            .try_with_untracked(|e| e.prefs.sponsorblock.clone())
        else {
            return;
        };
        let duration = self.duration.try_get_untracked().unwrap_or(0.0);
        if let Some(markers) = self
            .sb_engine
            .try_with_value(|e| e.seekbar_markers(duration, &sb))
        {
            set_if_changed(self.sb_markers, markers);
        }
        let highlight = self
            .sb_engine
            .try_with_value(|e| e.highlight(&sb))
            .flatten();
        set_if_changed(self.sb_highlight, highlight);
        let labels = self
            .sb_engine
            .try_with_value(|e| e.full_labels(&sb))
            .unwrap_or_default();
        set_if_changed(self.sb_full_labels, labels);
    }

    /// Runs the SponsorBlock engine at the precise playhead and applies its decision (skip,
    /// prompt, mute), then re-arms the one-shot timer for the next boundary.
    pub fn sb_evaluate(&self, manual_seek: bool) {
        self.sb_evaluate_inner(manual_seek, 0);
    }

    fn sb_evaluate_inner(&self, manual_seek: bool, depth: u8) {
        let Some(sb) = self
            .prefs
            .try_with_untracked(|e| e.prefs.sponsorblock.clone())
        else {
            return;
        };
        if self.watch.with_untracked(Option::is_none) {
            return;
        }
        let t = self.precise_time();
        let rate = self.playback_rate();
        let Some(decision) = self
            .sb_engine
            .try_update_value(|e| e.evaluate_at(t, rate, manual_seek, &sb))
        else {
            return;
        };
        if let Some(mute) = decision.should_mute {
            let user_muted = self.device_prefs.with_untracked(|p| p.muted);
            self.each_media(|m| m.set_muted(mute || user_muted));
        }
        let muting = self.sb_engine.with_value(SponsorBlockEngine::is_muting);
        set_if_changed(self.sb_muting, muting);
        set_if_changed(self.sb_highlight, decision.highlight.clone());
        set_if_changed(self.sb_full_labels, decision.full_labels.clone());

        if let Some((target, segment)) = decision.skip_to {
            self.media_seek(target);
            if sb.undo_toast {
                self.show_sb_toast(TubeSbToast {
                    resume_secs: segment.start_secs,
                    segment,
                });
            }
            set_if_changed(self.sb_prompt, None);
            if depth < 2 {
                self.sb_evaluate_inner(false, depth + 1);
            }
            return;
        }
        set_if_changed(self.sb_prompt, decision.active_prompt);

        let playing = self.media().map(|m| !m.paused()).unwrap_or(false);
        let timer = match decision.next_arm_delay_ms {
            Some(ms) if playing => {
                let ctx = *self;
                Some(Timeout::new(ms.max(1), move || ctx.sb_evaluate(false)))
            }
            _ => None,
        };
        let _ = self.sb_timer.try_update_value(|slot| *slot = timer);
    }

    fn show_sb_toast(&self, toast: TubeSbToast) {
        self.sb_toast.set(Some(toast));
        let ctx = *self;
        let timer = Timeout::new(SB_TOAST_MS, move || {
            let _ = ctx.sb_toast.try_set(None);
        });
        let _ = self
            .toast_timer
            .try_update_value(|slot| *slot = Some(timer));
    }

    pub fn dismiss_sb_toast(&self) {
        self.sb_toast.set(None);
        let _ = self.toast_timer.try_update_value(|slot| *slot = None);
    }

    /// Undo: stop acting on the skipped segment and return to its start.
    pub fn sb_undo(&self) {
        let Some(toast) = self.sb_toast.get_untracked() else {
            return;
        };
        let _ = self
            .sb_engine
            .try_update_value(|e| e.mark_unskipped(&toast.segment.uuid));
        self.dismiss_sb_toast();
        self.touch();
        self.media_seek(toast.resume_secs);
        self.sb_evaluate(false);
        self.refresh_sb_markers();
    }

    /// The manual "Skip {category}" prompt.
    pub fn sb_skip_prompt(&self) {
        let Some(segment) = self.sb_prompt.get_untracked() else {
            return;
        };
        self.touch();
        self.media_seek(segment.end_secs);
        self.sb_prompt.set(None);
        self.sb_evaluate(false);
        self.party_send(
            TubePartyControlAction::Seek,
            Some(self.precise_time()),
            None,
        );
    }

    pub fn sb_jump_highlight(&self) {
        if let Some(segment) = self.sb_highlight.get_untracked() {
            self.seek_to(segment.start_secs);
        }
    }

    /// `up = true` upvotes, `false` downvotes.
    pub fn sb_vote(&self, uuid: String, up: bool) {
        let ctx = *self;
        spawn_local(async move {
            let req = SponsorVoteRequest {
                uuid,
                vote_type: i32::from(up),
            };
            match api_post::<_, serde_json::Value>("/api/hub/tube/sponsorblock/vote", &req).await {
                Ok(_) => ctx.toast("ok", "Thanks — vote sent to SponsorBlock."),
                Err(err) => ctx.toast("bad", format!("Vote failed: {}", err.message)),
            }
        });
    }

    pub fn sb_submit(&self, req: SponsorSubmitRequest) {
        let ctx = *self;
        spawn_local(async move {
            match api_post::<_, serde_json::Value>("/api/hub/tube/sponsorblock/submit", &req).await
            {
                Ok(_) => {
                    let _ = ctx.sb_submit_open.try_set(false);
                    ctx.toast("ok", "Segment submitted to SponsorBlock.");
                }
                Err(err) => ctx.toast("bad", format!("Submit failed: {}", err.message)),
            }
        });
    }

    // -- Recommendations ----------------------------------------------------------------------------

    /// True while McHub may record what this person does with suggestions.
    #[cfg(target_arch = "wasm32")]
    pub(crate) fn is_learning(&self) -> bool {
        self.prefs_loaded.try_get_untracked().unwrap_or(false)
            && self
                .prefs
                .try_with_untracked(|e| e.prefs.personalize && !e.prefs.history_paused)
                .unwrap_or(false)
    }

    /// Marks a suggestion "Not interested", or takes that back.
    pub fn set_not_interested(&self, video_id: String, rejected: bool) {
        let apply =
            move |ctx: TubeUiContext, id: String, on: bool| {
                let _ = ctx.not_interested.try_update(|set| {
                    if on {
                        set.insert(id)
                    } else {
                        set.remove(&id)
                    }
                });
            };
        apply(*self, video_id.clone(), rejected);
        let ctx = *self;
        // What they chose from goes along: the server has to note that before the choice.
        let mut signals = seen::take();
        signals.push(TubeSignal {
            video_id: video_id.clone(),
            kind: if rejected {
                TubeSignalKind::NotInterested
            } else {
                TubeSignalKind::UndoNotInterested
            },
            beside: None,
            place: None,
        });
        spawn_local(async move {
            let req = TubeSignalsRequest { signals };
            if let Err(err) = api_post::<_, serde_json::Value>(SIGNALS_ENDPOINT, &req).await {
                apply(ctx, video_id, !rejected);
                ctx.toast("bad", format!("Couldn't save that: {}", err.message));
            }
        });
    }

    // -- Progress -----------------------------------------------------------------------------------

    pub fn flush_progress(&self, reason: TubeFlushReason) {
        let Some(meta) = self.watch.try_with_untracked(|w| {
            w.as_ref().map(|w| {
                (
                    w.video.video_id.clone(),
                    w.video.title.clone(),
                    w.video.channel_id.clone(),
                    w.video.channel_name.clone(),
                )
            })
        }) else {
            return;
        };
        let Some((video_id, title, channel_id, channel_name)) = meta else {
            return;
        };
        if self.is_broadcast() {
            return;
        }
        let duration = self.duration.get_untracked();
        let mut position = self.precise_time();
        if reason == TubeFlushReason::Ended && duration.is_finite() && duration > 0.0 {
            position = duration;
        }
        if !position.is_finite() || (position < 1.0 && reason != TubeFlushReason::Ended) {
            return;
        }
        let whole = position.floor() as i64;
        let key = Some((video_id.clone(), whole));
        if reason == TubeFlushReason::Periodic && self.last_flush.get_value() == key {
            return;
        }
        self.last_flush.set_value(key);
        let completed = reason == TubeFlushReason::Ended || progress_completed(position, duration);
        let _ = self.progress_marks.try_update(|m| {
            m.insert(
                video_id.clone(),
                TubeProgressMark {
                    position_secs: position,
                    duration_secs: duration,
                    completed,
                },
            );
        });
        if self
            .prefs
            .try_with_untracked(|e| e.prefs.history_paused)
            .unwrap_or(false)
        {
            return;
        }
        let device_id = self.local_device_id().unwrap_or_default();
        let ws_ready = self
            .app
            .and_then(|a| a.ws_connected.try_get_untracked())
            .unwrap_or(false);
        if !reason.uses_beacon() && ws_ready {
            if let Some(app) = self.app {
                app.send_ws(WsClientEvent::TubeProgress {
                    video_id,
                    position_secs: whole,
                    duration_secs: duration.max(0.0).round() as i64,
                    title: Some(title),
                    channel_id: Some(channel_id),
                    channel_name: Some(channel_name),
                    device_id,
                });
            }
            return;
        }
        let req = TubeProgressRequest {
            video_id,
            position_secs: position,
            duration_secs: duration.max(0.0),
            title: Some(title),
            channel_id: Some(channel_id),
            channel_name: Some(channel_name),
            device_id: Some(device_id),
            completed: completed.then_some(true),
        };
        if reason.uses_beacon() {
            if let Ok(json) = serde_json::to_string(&req) {
                bridge::send_beacon_text(PROGRESS_ENDPOINT, &json);
            }
            return;
        }
        spawn_local(async move {
            let _ = api_post::<_, serde_json::Value>(PROGRESS_ENDPOINT, &req).await;
        });
    }

    fn schedule_seek_flush(&self) {
        let ctx = *self;
        let timer = Timeout::new(SEEK_FLUSH_DEBOUNCE_MS, move || {
            ctx.flush_progress(TubeFlushReason::Seek);
        });
        let _ = self
            .seek_flush_timer
            .try_update_value(|slot| *slot = Some(timer));
    }

    fn start_flush_timer(&self) {
        let running = self
            .flush_timer
            .try_with_value(Option::is_some)
            .unwrap_or(true);
        if running {
            return;
        }
        let ctx = *self;
        let interval = Interval::new(PROGRESS_FLUSH_INTERVAL_MS, move || {
            ctx.flush_progress(TubeFlushReason::Periodic);
        });
        let _ = self
            .flush_timer
            .try_update_value(|slot| *slot = Some(interval));
    }

    fn stop_flush_timer(&self) {
        let _ = self.flush_timer.try_update_value(|slot| *slot = None);
    }

    pub(super) fn stop_timers(&self) {
        self.stop_flush_timer();
        let _ = self.sb_timer.try_update_value(|slot| *slot = None);
        let _ = self.toast_timer.try_update_value(|slot| *slot = None);
        let _ = self.seek_flush_timer.try_update_value(|slot| *slot = None);
        let _ = self.repair_timer.try_update_value(|slot| *slot = None);
        let _ = self.segments_timer.try_update_value(|slot| *slot = None);
        let _ = self.settle_timer.try_update_value(|slot| *slot = None);
        let _ = self.ticker.try_update_value(|slot| *slot = None);
    }

    // -- Remote handoff ----------------------------------------------------------------------------

    pub fn accept_handoff(&self) {
        if let (Some((path, _, _)), Some(app)) = (self.remote_handoff.get_untracked(), self.app) {
            self.remote_handoff.set(None);
            app.navigate(&path);
        }
    }

    pub fn dismiss_handoff(&self) {
        self.remote_handoff.set(None);
    }

    // -- Watch Party ------------------------------------------------------------------------------

    fn party_code(&self) -> Option<String> {
        self.party
            .try_with_untracked(|p| p.as_ref().map(|r| r.code.clone()))
            .flatten()
    }

    pub fn is_party_host(&self) -> bool {
        let me = self.local_user_id();
        self.party.with(|p| {
            p.as_ref()
                .is_some_and(|r| me.as_deref() == Some(r.host_user_id.as_str()))
        })
    }

    /// Whether local controls drive the room (host, shared controls, or no party at all).
    pub fn party_can_control(&self) -> bool {
        let me = self.local_user_id();
        self.party.with_untracked(|p| match p {
            None => true,
            Some(room) => room.shared_controls || me.as_deref() == Some(room.host_user_id.as_str()),
        })
    }

    fn party_send(&self, action: TubePartyControlAction, position: Option<f64>, rate: Option<f64>) {
        if self.party.with_untracked(Option::is_none) || !self.party_can_control() {
            return;
        }
        self.party_post(TubePartyControlRequest {
            action,
            position_secs: position,
            playback_rate: rate,
            video_id: None,
            video_title: None,
            channel_name: None,
            shared_controls: None,
        });
    }

    fn party_post(&self, req: TubePartyControlRequest) {
        let Some(code) = self.party_code() else {
            return;
        };
        let ctx = *self;
        spawn_local(async move {
            let path = format!(
                "/api/hub/tube/parties/{}/control",
                encode_uri_component(&code)
            );
            match api_post::<_, TubePartyRoomState>(&path, &req).await {
                Ok(room) => ctx.store_party_room(room),
                Err(err) => ctx.toast("bad", format!("Watch party: {}", err.message)),
            }
        });
    }

    /// Records a room snapshot without re-applying playback (we are its source).
    fn store_party_room(&self, room: TubePartyRoomState) {
        if room.revision < self.party_revision.get_value() {
            return;
        }
        self.party_revision.set_value(room.revision);
        let _ = self.party.try_set(Some(room));
    }

    /// Applies a room snapshot from another member: video, rate, position and play state.
    pub(crate) fn apply_party_room(&self, room: TubePartyRoomState) {
        if room.revision < self.party_revision.get_value() {
            return;
        }
        self.party_revision.set_value(room.revision);
        let expected = party_expected_position(&room, now_ms());
        let current_video = self.video_id.get_untracked();
        if current_video.as_deref() != Some(room.video_id.as_str()) && !room.video_id.is_empty() {
            let id = room.video_id.clone();
            let paused = room.is_paused;
            let code = room.code.clone();
            self.party.set(Some(room));
            self.unchosen.set_value(Some(id.clone()));
            if self.mode.get_untracked() == TubePlayerMode::Theater {
                if let Some(app) = self.app {
                    let mut href = tube_watch_href(&id, Some(expected.floor() as u64), None);
                    href.push_str("&party=");
                    href.push_str(&encode_uri_component(&code));
                    app.replace_path(&href);
                }
            }
            self.open_video(&id, Some(expected), !paused);
            return;
        }
        let rate = clamp_playback_rate(room.playback_rate);
        if let Some(media) = self.media() {
            let at_edge = self.live.with_untracked(|v| v.is_some_and(|v| v.at_edge));
            let rate = if at_edge { rate.min(1.0) } else { rate };
            if (media.playback_rate() - rate).abs() > 0.01 {
                media.set_playback_rate(rate);
            }
            if (media.current_time() - expected).abs() > PARTY_DRIFT_TOLERANCE_SECS {
                self.media_seek(expected);
                self.sb_evaluate(true);
            }
            let loading = self.load_state.get_untracked().is_busy();
            if loading || room.is_paused {
                self.plan_play(!room.is_paused);
            }
            if room.is_paused && !media.paused() {
                let _ = media.pause();
            } else if !room.is_paused && media.paused() && !loading {
                self.media_play();
            }
        } else {
            self.plan_load(expected, !room.is_paused);
        }
        self.party.set(Some(room));
    }

    pub(super) fn catch_up_with_party(&self) {
        let Some(media) = self.media() else {
            return;
        };
        let (loaded_at, _) = self.load_plan();
        let target = self.party.with_untracked(|p| {
            let room = p.as_ref()?;
            party_catch_up(room, loaded_at, media.current_time(), now_ms())
        });
        if let Some(target) = target {
            self.media_seek(target);
            self.sb_evaluate(true);
        }
    }

    pub fn party_create(&self, shared_controls: bool) {
        let Some(meta) = self.watch.with_untracked(|w| {
            w.as_ref().map(|w| {
                (
                    w.video.video_id.clone(),
                    w.video.title.clone(),
                    w.video.channel_name.clone(),
                )
            })
        }) else {
            self.toast("info", "Open a video to start a watch party.");
            return;
        };
        let (video_id, title, channel) = meta;
        let req = TubePartyCreateRequest {
            video_id,
            video_title: Some(title),
            channel_name: Some(channel),
            position_secs: Some(self.precise_time()),
            shared_controls: Some(shared_controls),
        };
        self.party_busy.set(true);
        let ctx = *self;
        spawn_local(async move {
            let result = api_post::<_, TubePartyRoomState>("/api/hub/tube/parties", &req).await;
            let _ = ctx.party_busy.try_set(false);
            match result {
                Ok(room) => {
                    ctx.party_revision.set_value(0);
                    let code = room.code.clone();
                    ctx.store_party_room(room);
                    // A new room counts as paused, and the first guest would pause everyone.
                    if ctx.playing.get_untracked() {
                        let at = ctx.precise_time();
                        ctx.party_send(TubePartyControlAction::Play, Some(at), None);
                    }
                    let _ = ctx.queue_open.try_set(false);
                    let _ = ctx.party_open.try_set(true);
                    if let (Some(app), Some(href)) = (ctx.app, ctx.current_watch_href()) {
                        if ctx.mode.get_untracked() == TubePlayerMode::Theater {
                            app.replace_path(&href);
                        }
                    }
                    ctx.toast("ok", format!("Watch party {code} started."));
                }
                Err(err) => ctx.toast(
                    "bad",
                    format!("Couldn't start a watch party: {}", err.message),
                ),
            }
        });
    }

    pub fn party_join(&self, code: &str) {
        let code = code.trim().to_ascii_uppercase();
        if !is_safe_tube_party_code(&code) {
            self.toast("bad", "Party codes are 6 letters or digits.");
            return;
        }
        if self.party_code().as_deref() == Some(code.as_str()) || self.party_busy.get_untracked() {
            return;
        }
        if self.party.with_untracked(Option::is_some) {
            self.party_leave();
        }
        self.party_busy.set(true);
        let ctx = *self;
        spawn_local(async move {
            let path = format!("/api/hub/tube/parties/{}/join", encode_uri_component(&code));
            let result = api_post_empty::<TubePartyRoomState>(&path).await;
            let _ = ctx.party_busy.try_set(false);
            match result {
                Ok(room) => {
                    ctx.party_revision.set_value(0);
                    let _ = ctx.queue_open.try_set(false);
                    let _ = ctx.party_open.try_set(true);
                    ctx.apply_party_room(room);
                }
                Err(err) => ctx.toast(
                    "bad",
                    format!("Couldn't join party {code}: {}", err.message),
                ),
            }
        });
    }

    fn clear_party_url(&self) {
        if self.mode.get_untracked() == TubePlayerMode::Theater {
            if let (Some(app), Some(href)) = (self.app, self.current_watch_href()) {
                app.replace_path(&href);
            }
        }
    }

    pub fn party_leave(&self) {
        let Some(code) = self.party_code() else {
            return;
        };
        self.party.set(None);
        self.party_open.set(false);
        self.party_revision.set_value(0);
        self.clear_party_url();
        spawn_local(async move {
            let path = format!(
                "/api/hub/tube/parties/{}/leave",
                encode_uri_component(&code)
            );
            let _ = api_post_empty::<serde_json::Value>(&path).await;
        });
    }

    pub fn party_set_shared(&self, shared: bool) {
        if !self.is_party_host() {
            return;
        }
        self.party_post(TubePartyControlRequest {
            action: TubePartyControlAction::ToggleSharedControls,
            position_secs: None,
            playback_rate: None,
            video_id: None,
            video_title: None,
            channel_name: None,
            shared_controls: Some(shared),
        });
    }

    /// Host-side: tell the room that the video changed (called after a local video switch).
    pub(crate) fn party_announce_video(&self) {
        if self.party.with_untracked(Option::is_none) || !self.party_can_control() {
            return;
        }
        let Some((id, title, channel)) = self.watch.with_untracked(|w| {
            w.as_ref().map(|w| {
                (
                    w.video.video_id.clone(),
                    w.video.title.clone(),
                    w.video.channel_name.clone(),
                )
            })
        }) else {
            return;
        };
        let room_video = self
            .party
            .with_untracked(|p| p.as_ref().map(|r| r.video_id.clone()));
        if room_video.as_deref() == Some(id.as_str()) {
            return;
        }
        self.party_post(TubePartyControlRequest {
            action: TubePartyControlAction::ChangeVideo,
            position_secs: Some(self.precise_time()),
            playback_rate: None,
            video_id: Some(id),
            video_title: Some(title),
            channel_name: Some(channel),
            shared_controls: None,
        });
    }
}

/// Creates the YouTube player context and provides it to everything below.
///
/// Always a new one: the shell is rebuilt at every sign-in, and after a sign-out without a page
/// reload `use_context` still finds the previous session's context, whose signals are disposed.
/// Pages that only want the shell's context use [`tube_ctx`].
pub fn provide_tube_context() -> TubeUiContext {
    let device_prefs = TubeDevicePrefs::load();
    let ctx = TubeUiContext {
        mode: RwSignal::new(TubePlayerMode::Off),
        playing: RwSignal::new(false),
        remote_handoff: RwSignal::new(None),
        video_id: RwSignal::new(None),
        watch: RwSignal::new(None),
        load_state: RwSignal::new(TubeLoadState::Idle),
        media_epoch: RwSignal::new(0),
        playlist_id: RwSignal::new(None),
        current_time: RwSignal::new(0.0),
        duration: RwSignal::new(0.0),
        buffered_end: RwSignal::new(0.0),
        buffering: RwSignal::new(false),
        target: RwSignal::new(TubeMediaTarget::Video),
        sb_muting: RwSignal::new(false),
        in_pip: RwSignal::new(false),
        fullscreen: RwSignal::new(false),
        live: RwSignal::new(None),
        recovering: RwSignal::new(false),
        offline: RwSignal::new(false),
        page_known: RwSignal::new(false),
        details_error: RwSignal::new(None),
        settled: RwSignal::new(true),
        device_prefs: RwSignal::new(device_prefs),
        prefs: RwSignal::new(TubePrefsEnvelope::default()),
        prefs_loaded: RwSignal::new(false),
        variants: RwSignal::new(Vec::new()),
        active_variant: RwSignal::new(None),
        abr_auto: RwSignal::new(true),
        caption_lang: RwSignal::new(None),
        audio_lang: RwSignal::new(None),
        audio_track_id: RwSignal::new(None),
        sb_markers: RwSignal::new(Vec::new()),
        sb_prompt: RwSignal::new(None),
        sb_toast: RwSignal::new(None),
        sb_highlight: RwSignal::new(None),
        sb_full_labels: RwSignal::new(Vec::new()),
        sb_submit_open: RwSignal::new(false),
        queue: RwSignal::new(TubeQueueState::new()),
        queue_open: RwSignal::new(false),
        still_watching: RwSignal::new(false),
        pending_next: RwSignal::new(None),
        unchosen: StoredValue::new(None),
        party: RwSignal::new(None),
        party_open: RwSignal::new(false),
        party_busy: RwSignal::new(false),
        open_card_menu: RwSignal::new(None),
        branding: LateBranding::new(),
        not_interested: RwSignal::new(HashSet::new()),
        progress_marks: RwSignal::new(HashMap::new()),
        import_progress: RwSignal::new(None),
        subscriptions_revision: RwSignal::new(0),
        import_review_revision: RwSignal::new(0),
        return_path: RwSignal::new("/youtube".to_string()),
        app: use_context::<AppContext>(),
        sb_engine: StoredValue::new(SponsorBlockEngine::new()),
        guard: StoredValue::new(StillWatchingGuard::new(now_ms() as u64)),
        play_session: StoredValue::new(PlaySession::default()),
        prefetch_gate: StoredValue::new(PrefetchGate::default()),
        fetch_seq: StoredValue::new(0),
        prefs_fetching: StoredValue::new(false),
        reextracts: StoredValue::new((String::new(), 0, 0.0)),
        last_flush: StoredValue::new(None),
        last_position: StoredValue::new(0.0),
        party_revision: StoredValue::new(0),
        elements: StoredValue::new_local(None),
        shaka: StoredValue::new_local(ShakaSlot::Unattached),
        media_session: StoredValue::new_local(None),
        playback_lease: StoredValue::new_local(None),
        primed: StoredValue::new_local(None),
        sb_timer: StoredValue::new_local(None),
        toast_timer: StoredValue::new_local(None),
        seek_flush_timer: StoredValue::new_local(None),
        flush_timer: StoredValue::new_local(None),
        repair_timer: StoredValue::new_local(None),
        segments_timer: StoredValue::new_local(None),
        settle_timer: StoredValue::new_local(None),
        ticker: StoredValue::new_local(None),
    };
    provide_context(ctx);
    ctx
}

pub fn tube_ctx() -> Option<TubeUiContext> {
    use_context::<TubeUiContext>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::TubePartyParticipant;

    #[test]
    fn autoplay_prefers_the_servers_pick_when_it_can_play() {
        let video = |id: &str| TubeVideoSummary {
            video_id: id.into(),
            ..TubeVideoSummary::default()
        };
        let mut watch = TubeWatchResponse {
            related: vec![video("a"), video("b"), video("c")],
            ..TubeWatchResponse::default()
        };
        let mut skip = HashSet::new();
        let next = |w: &TubeWatchResponse, current: &str, skip: &HashSet<String>| {
            next_related(w, Some(current), skip).map(|v| v.video_id.clone())
        };
        assert_eq!(next(&watch, "x", &skip).as_deref(), Some("a"));
        assert_eq!(next(&watch, "a", &skip).as_deref(), Some("b"));

        watch.up_next_id = Some("c".into());
        assert_eq!(next(&watch, "x", &skip).as_deref(), Some("c"));
        // A pick that was rejected, finished or is gone falls back to the usual order.
        skip.insert("c".to_string());
        assert_eq!(next(&watch, "x", &skip).as_deref(), Some("a"));
        skip.clear();
        watch.related[2].completed = true;
        assert_eq!(next(&watch, "x", &skip).as_deref(), Some("a"));
        watch.up_next_id = Some("gone".into());
        watch.related[0].kind = TubeVideoKind::Upcoming;
        assert_eq!(next(&watch, "x", &skip).as_deref(), Some("b"));
        watch.related.clear();
        assert_eq!(next(&watch, "x", &skip), None);
    }

    fn room(position: f64, paused: bool, rate: f64, updated_at_ms: i64) -> TubePartyRoomState {
        TubePartyRoomState {
            code: "AB12CD".into(),
            host_user_id: "u1".into(),
            video_id: "dQw4w9WgXcQ".into(),
            video_title: "T".into(),
            channel_name: "C".into(),
            is_paused: paused,
            position_secs: position,
            playback_rate: rate,
            shared_controls: false,
            revision: 3,
            updated_at_ms,
            participants: vec![TubePartyParticipant {
                user_id: "u1".into(),
                username: "a".into(),
                display_name: "A".into(),
                avatar_url: None,
                is_host: true,
            }],
        }
    }

    fn caption(lang: &str, auto: bool) -> TubeCaptionTrack {
        TubeCaptionTrack {
            lang: lang.into(),
            label: lang.into(),
            is_auto: auto,
            vtt_url: format!("/vtt/{lang}"),
        }
    }

    #[test]
    fn clock_and_counts_format() {
        assert_eq!(fmt_clock(0.0), "0:00");
        assert_eq!(fmt_clock(f64::NAN), "0:00");
        assert_eq!(fmt_clock(65.9), "1:05");
        assert_eq!(fmt_clock(3723.0), "1:02:03");
        assert_eq!(fmt_count(999), "999");
        assert_eq!(fmt_count(1_000), "1K");
        assert_eq!(fmt_count(1_250), "1.2K");
        assert_eq!(fmt_count(34_999), "34K");
        assert_eq!(fmt_count(5_600_000), "5.6M");
        assert_eq!(fmt_count(1_100_000_000), "1.1B");
    }

    #[test]
    fn completion_and_resume_rules() {
        assert!(!progress_completed(10.0, 0.0));
        assert!(!progress_completed(50.0, 100.0));
        assert!(progress_completed(90.0, 100.0));
        assert!(progress_completed(990.0, 1000.0));
        assert!(progress_completed(586.0, 600.0));
        assert!(!progress_completed(1.0, 20.0));
        assert!(!progress_completed(16.0, 45.0));
        assert_eq!(resume_start(None, Some(600.0)), None);
        assert_eq!(resume_start(Some(5.0), Some(600.0)), None);
        assert_eq!(resume_start(Some(120.0), Some(600.0)), Some(120.0));
        assert_eq!(resume_start(Some(595.0), Some(600.0)), None);
        assert_eq!(resume_start(Some(120.0), None), Some(120.0));
    }

    #[test]
    fn party_clock_advances_only_while_playing() {
        let r = room(100.0, false, 1.5, 1_000);
        assert!((party_expected_position(&r, 3_000.0) - 103.0).abs() < 1e-9);
        let paused = room(100.0, true, 1.5, 1_000);
        assert_eq!(party_expected_position(&paused, 3_000.0), 100.0);
        // Clock skew backwards never rewinds; unknown timestamps keep the base.
        assert_eq!(party_expected_position(&r, 0.0), 100.0);
        assert_eq!(party_expected_position(&room(5.0, false, 1.0, 0), 9e9), 5.0);
        assert_eq!(
            party_expected_position(&room(f64::NAN, false, 1.0, 0), 1.0),
            0.0
        );
    }

    #[test]
    fn a_guest_makes_up_the_time_loading_took() {
        // The room is at 103 s when playback begins.
        let r = room(100.0, false, 1.0, 1_000);
        assert_eq!(party_catch_up(&r, 100.0, 100.0, 4_000.0), Some(103.0));
        // Within the tolerance nobody notices, but everybody would see the jump.
        assert_eq!(party_catch_up(&r, 100.0, 102.0, 4_000.0), None);
        assert_eq!(party_catch_up(&r, 100.0, 104.0, 4_000.0), None);
        let paused = room(100.0, true, 1.0, 1_000);
        assert_eq!(party_catch_up(&paused, 100.0, 90.0, 4_000.0), None);
        // A new video starts from its beginning for everybody.
        let new = room(0.0, false, 1.0, 1_000);
        assert_eq!(party_catch_up(&new, 0.0, 0.0, 4_000.0), None);
    }

    #[test]
    fn quality_cap_takes_the_smallest() {
        let mut device = TubeDevicePrefs::default();
        assert_eq!(effective_quality_cap(TubeQualityPref::Auto, 0, &device), 0);
        assert_eq!(
            effective_quality_cap(TubeQualityPref::MaxHeight(1080), 0, &device),
            1080
        );
        assert_eq!(
            effective_quality_cap(TubeQualityPref::MaxHeight(1080), 720, &device),
            720
        );
        assert_eq!(
            effective_quality_cap(TubeQualityPref::Unknown, 480, &device),
            480
        );
        device.data_saver_max_height = Some(360);
        assert_eq!(
            effective_quality_cap(TubeQualityPref::MaxHeight(1080), 720, &device),
            360
        );
    }

    #[test]
    fn caption_preference_picks_language_then_manual_tracks() {
        let tracks = vec![
            caption("en", true),
            caption("de", false),
            caption("en-GB", false),
        ];
        let mut prefs = TubePrefs::default();
        assert!(preferred_caption(&tracks, &prefs).is_none());
        prefs.captions_enabled = true;
        assert_eq!(preferred_caption(&tracks, &prefs).unwrap().lang, "de");
        prefs.captions_lang = Some("en".into());
        assert_eq!(preferred_caption(&tracks, &prefs).unwrap().lang, "en");
        prefs.captions_allow_auto = false;
        assert_eq!(preferred_caption(&tracks, &prefs).unwrap().lang, "en-GB");
        prefs.captions_lang = Some("fr".into());
        assert_eq!(preferred_caption(&tracks, &prefs).unwrap().lang, "de");
        assert!(preferred_caption(&[caption("en", true)], &prefs).is_none());
    }

    fn audio_opt(
        id: &str,
        lang: &str,
        label: &str,
        is_original: bool,
        is_drc: bool,
    ) -> TubeAudioTrackOption {
        TubeAudioTrackOption {
            id: id.into(),
            lang: lang.into(),
            label: label.into(),
            is_original,
            is_drc,
        }
    }

    #[test]
    fn preferred_audio_track_defaults_to_english_while_respecting_explicit_pref() {
        let tracks = vec![
            audio_opt("ar.3", "ar", "Arabic", false, false),
            audio_opt("de.3", "de", "German", false, false),
            audio_opt(
                "en-US.2",
                "en-US",
                "English (United States) descriptive",
                false,
                false,
            ),
            audio_opt(
                "en-US.4.drc",
                "en-US",
                "English (United States) original (stable volume)",
                true,
                true,
            ),
            audio_opt(
                "en-US.4",
                "en-US",
                "English (United States) original",
                true,
                false,
            ),
            audio_opt("es.3", "es", "Spanish", false, false),
        ];
        // Unset pref defaults to standard non-DRC English.
        assert_eq!(preferred_audio_track(&tracks, None).unwrap().id, "en-US.4");
        // Explicit Spanish pref selects Spanish.
        assert_eq!(
            preferred_audio_track(&tracks, Some("es")).unwrap().id,
            "es.3"
        );
        // Unavailable explicit pref falls back to English (not Arabic).
        assert_eq!(
            preferred_audio_track(&tracks, Some("fr")).unwrap().id,
            "en-US.4"
        );

        // Non-English original with English dub defaults to English dub when pref is unset.
        let dubbed = vec![
            audio_opt("ar.3", "ar", "Arabic", false, false),
            audio_opt("es.4", "es", "Spanish original", true, false),
            audio_opt("en.3", "en", "English", false, false),
        ];
        assert_eq!(preferred_audio_track(&dubbed, None).unwrap().id, "en.3");
        assert_eq!(
            preferred_audio_track(&dubbed, Some("es")).unwrap().id,
            "es.4"
        );

        // Video with no English track falls back to the original non-DRC track, not Arabic.
        let no_en = vec![
            audio_opt("ar.3", "ar", "Arabic", false, false),
            audio_opt(
                "ja.4.drc",
                "ja",
                "Japanese original (stable volume)",
                true,
                true,
            ),
            audio_opt("ja.4", "ja", "Japanese original", true, false),
        ];
        assert_eq!(preferred_audio_track(&no_en, None).unwrap().id, "ja.4");
    }

    #[test]
    fn match_audio_track_distinguishes_drc_and_menu_labels_avoid_duplicates() {
        let tracks = vec![
            audio_opt(
                "en-US.4",
                "en-US",
                "English (United States) original",
                true,
                false,
            ),
            audio_opt(
                "en-US.4.drc",
                "en-US",
                "English (United States) original (stable volume)",
                true,
                true,
            ),
            audio_opt("es.3", "es", "Spanish", false, false),
        ];
        let drc_variant = ShakaVariantInfo {
            id: 2,
            height: 1080,
            language: "en-US".into(),
            label: "English (United States) original (stable volume)".into(),
            audio_roles: vec!["alternate".into()],
            active: true,
            ..Default::default()
        };
        assert_eq!(
            match_audio_track_for_variant(&tracks, &drc_variant)
                .unwrap()
                .id,
            "en-US.4.drc"
        );
        let main_variant = ShakaVariantInfo {
            id: 1,
            height: 1080,
            language: "en-US".into(),
            label: "English (United States) original".into(),
            audio_roles: vec!["main".into()],
            active: true,
            ..Default::default()
        };
        assert_eq!(
            match_audio_track_for_variant(&tracks, &main_variant)
                .unwrap()
                .id,
            "en-US.4"
        );
        assert_eq!(
            audio_track_menu_label(&tracks[0]),
            "English (United States) original"
        );
        assert_eq!(
            audio_track_menu_label(&tracks[1]),
            "English (United States) original (stable volume)"
        );
        assert_eq!(
            audio_track_menu_label(&audio_opt("en.orig", "en", "English", true, false)),
            "English (original)"
        );
    }

    #[test]
    fn json_list_envelopes_are_tolerated() {
        let bare = serde_json::json!([{"id": "a", "name": "A", "created_at": "x"}, {"bad": 1}]);
        let groups: Vec<mchub_models::TubeChannelGroup> = list_from_json(bare, &["groups"]);
        assert_eq!(groups.len(), 1);
        let wrapped = serde_json::json!({"groups": [{"id": "b", "name": "B", "created_at": "x"}]});
        let groups: Vec<mchub_models::TubeChannelGroup> =
            list_from_json(wrapped, &["items", "groups"]);
        assert_eq!(groups[0].id, "b");
        let none: Vec<mchub_models::TubeChannelGroup> =
            list_from_json(serde_json::json!({"other": []}), &["groups"]);
        assert!(none.is_empty());
        assert_eq!(bool_from_json(&serde_json::json!(true), &[]), Some(true));
        assert_eq!(
            bool_from_json(&serde_json::json!({"added": false}), &["added"]),
            Some(false)
        );
        assert_eq!(
            bool_from_json(&serde_json::json!({"x": 1}), &["added"]),
            None
        );
    }

    #[test]
    fn json_list_strict_rejects_bad_envelopes_and_rows() {
        let valid_bare = serde_json::json!([
            {"id": "a", "name": "A", "created_at": "2024-01-01T00:00:00Z"},
            {"id": "b", "name": "B", "created_at": "2024-01-02T00:00:00Z"}
        ]);
        let parsed: Vec<mchub_models::TubeChannelGroup> =
            list_from_json_strict(valid_bare, &["groups"]).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id, "a");
        assert_eq!(parsed[1].id, "b");

        let valid_wrapped = serde_json::json!({
            "groups": [{"id": "g1", "name": "Tech", "created_at": "2024-01-01T00:00:00Z"}]
        });
        let parsed: Vec<mchub_models::TubeChannelGroup> =
            list_from_json_strict(valid_wrapped, &["items", "groups"]).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id, "g1");

        let empty: Vec<mchub_models::TubeChannelGroup> =
            list_from_json_strict(serde_json::json!([]), &["groups"]).unwrap();
        assert!(empty.is_empty());

        // Malformed row fails instead of silently dropping it.
        let partial_bad = serde_json::json!([
            {"id": "a", "name": "A", "created_at": "x"},
            {"bad": 1}
        ]);
        let err = list_from_json_strict::<mchub_models::TubeChannelGroup>(partial_bad, &["groups"])
            .unwrap_err();
        assert!(err.contains("index 1"), "unexpected error: {err}");

        // Wrong envelope key fails.
        assert!(list_from_json_strict::<mchub_models::TubeChannelGroup>(
            serde_json::json!({"other": []}),
            &["groups"]
        )
        .is_err());

        // Expected key with non-array value fails.
        let err = list_from_json_strict::<mchub_models::TubeChannelGroup>(
            serde_json::json!({"groups": "not-an-array"}),
            &["groups"],
        )
        .unwrap_err();
        assert!(err.contains("groups"), "unexpected error: {err}");

        // Non-array / non-object payload fails.
        assert!(list_from_json_strict::<mchub_models::TubeChannelGroup>(
            serde_json::json!(null),
            &["groups"]
        )
        .is_err());
        assert!(list_from_json_strict::<mchub_models::TubeChannelGroup>(
            serde_json::json!(42),
            &["groups"]
        )
        .is_err());
    }

    #[test]
    fn progress_marks_and_labels() {
        let m = TubeProgressMark {
            position_secs: 30.0,
            duration_secs: 120.0,
            completed: false,
        };
        assert!((m.fraction() - 0.25).abs() < 1e-9);
        assert_eq!(
            TubeProgressMark {
                completed: true,
                ..m
            }
            .fraction(),
            1.0
        );
        assert_eq!(
            TubeProgressMark {
                duration_secs: 0.0,
                ..m
            }
            .fraction(),
            0.0
        );
        assert_eq!(full_label_text("sponsor"), "Paid promotion");
        assert_eq!(full_label_text("selfpromo"), "Self-promotion video");
        assert!(TubeFlushReason::Hidden.uses_beacon());
        assert!(TubeFlushReason::Logout.uses_beacon());
        assert!(!TubeFlushReason::Periodic.uses_beacon());
        assert!(TubeLoadState::Fetching.is_busy());
        assert_eq!(TubeLoadState::Failed("x".into()).error(), Some("x"));
    }

    #[test]
    fn mode_for_path_separates_youtube_watch_and_jellyfin_watch() {
        assert_eq!(
            mode_for_path("/youtube/watch?v=dQw4w9WgXcQ", false),
            TubePlayerMode::Theater
        );
        assert_eq!(
            mode_for_path("/watch?v=dQw4w9WgXcQ", true),
            TubePlayerMode::Theater
        );
        assert_eq!(
            mode_for_path("/youtube/party/AB12CD", false),
            TubePlayerMode::Theater
        );
        assert_eq!(
            mode_for_path("/watch/jellyfin-item-1", true),
            TubePlayerMode::Mini
        );
        assert_eq!(
            mode_for_path("/watch/jellyfin-item-1", false),
            TubePlayerMode::Off
        );
        assert!(crate::Route::from_path("/watch/jellyfin-item-1").is_immersive());
        assert!(!crate::Route::from_path("/watch?v=dQw4w9WgXcQ").is_immersive());
    }
}
