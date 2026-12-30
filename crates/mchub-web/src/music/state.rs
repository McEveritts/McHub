//! Reactive Music player & workspace context shared between `<MusicPlayerHost/>`
//! and all `/music/*` pages.
//!
//! Provided once inside `AuthenticatedShell`; never remounts on route navigation.

use gloo_timers::callback::{Interval, Timeout};
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    MusicAlbumPage, MusicPartyControlAction, MusicPartyControlRequest, MusicPartyRoom,
    MusicPlayback, MusicPrefs, MusicPrefsEnvelope, MusicQueueEntry, MusicQueueState,
    MusicRadioPage, MusicRecordPlayRequest, MusicRepeatMode, MusicTrack, MusicTrackFavoriteRequest,
    MusicTrackState, WsServerEvent,
};
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    api_get, api_post, api_put, encode_uri_component, get_json_cancellable, iso_to_ms,
    RequestCanceler,
};
use crate::music::audio::{
    self, FailureRecoveryAction, LookaheadBackoff, MusicLoadOrigin, PlayExitReason, PlayTracker,
    PrefsSyncDecision, PrefsSyncTracker,
};
use crate::music::bridge::{self, MusicMediaSession, MusicMediaSessionHandlers};
use crate::music::queue::{self, PlayAfterEnd};
use crate::music::social::{
    self, LocalPlaybackView, PartyClientState, PartyEffect, PartyNotice, PartyTransition,
    SnapshotSource,
};
use crate::playback_arbiter::{playback_arbiter, MediaSessionLease, PlayerSource};
use crate::AppContext;

const STORAGE_VOLUME_KEY: &str = "mchub.music.volume";
const STORAGE_MUTED_KEY: &str = "mchub.music.muted";
const STORAGE_RATE_KEY: &str = "mchub.music.rate";
const STORAGE_QUEUE_PREFIX: &str = "mchub.music.queue.";

const MAX_REEXTRACT_PER_ENTRY: u8 = 2;
const MAX_STALL_RETRIES: u8 = 2;
const STALL_WATCHDOG_MS: u32 = 10_000;
const QUEUE_SAVE_DEBOUNCE_MS: u32 = 1_500;
const PREFS_SAVE_DEBOUNCE_MS: u32 = 300;
const MEDIA_SESSION_POS_INTERVAL_MS: f64 = 1_000.0;

/// Display mode of the persistent Music player.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MusicPlayerMode {
    #[default]
    Off,
    Mini,
    Full,
}

/// One request to play something that still has to be loaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlayTicket(u64);

/// This device's copy of the personal queue, for when the server cannot be reached.
#[derive(serde::Deserialize)]
struct QueueBackup {
    queue: MusicQueueState,
    #[serde(default)]
    unsaved: bool,
}

#[derive(serde::Serialize)]
struct QueueBackupRef<'a> {
    queue: &'a MusicQueueState,
    unsaved: bool,
}

impl QueueBackup {
    /// A copy without songs is worth nothing, and restoring it would empty the saved queue.
    fn parse(raw: &str) -> Option<Self> {
        serde_json::from_str::<Self>(raw)
            .ok()
            .filter(|backup| !backup.queue.items.is_empty())
    }

    /// True when the server never got this version and nobody changed the queue since.
    fn is_newer_than(&self, server: &MusicQueueState) -> bool {
        !self.queue.items.is_empty()
            && (server.revision == 0
                || self.queue.revision > server.revision
                || (self.unsaved && self.queue.revision == server.revision))
    }
}

/// Lifecycle of the currently loaded track's audio stream.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum MusicLoadState {
    #[default]
    Idle,
    Loading,
    Ready,
    Failed(String),
}

/// Seed passed to [`MusicUiContext::start_station`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MusicStationSeed {
    Track(String),
    Artist(String),
    Album(String),
    Station(String),
}

/// Sleep timer target for Music playback.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MusicSleepTimer {
    #[default]
    Off,
    UntilEpochMs(u64),
    EndOfTrack,
    EndOfAlbum,
}

/// Remote device handoff offer for `/music/*` paths (never auto-navigates or auto-plays).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MusicRemoteHandoff {
    pub path: String,
    pub device_label: String,
    pub summary: String,
}

/// Confirmation payload shown when a listener starts new music while in a Listen Together room
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MusicPartyPlayPrompt {
    PlayNow {
        tracks: Vec<MusicTrack>,
        start: usize,
        source: String,
        label: String,
    },
    StartStation {
        seed: MusicStationSeed,
        label: String,
    },
}

/// Snapshot of a user's personal queue kept aside while inside a Listen Together room.
#[derive(Clone, Debug, Default)]
struct SavedPersonalQueue {
    queue: MusicQueueState,
    original_order: Vec<String>,
    position_ms: u64,
    duration_ms: u64,
    queue_ended: bool,
}

fn now_ms() -> f64 {
    #[cfg(target_arch = "wasm32")]
    {
        js_sys::Date::now()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        0.0
    }
}

fn storage_get(key: &str) -> Option<String> {
    #[cfg(target_arch = "wasm32")]
    {
        web_sys::window()
            .and_then(|w| w.local_storage().ok().flatten())
            .and_then(|s| s.get_item(key).ok().flatten())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = key;
        None
    }
}

fn storage_set(key: &str, value: &str) {
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(s) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
            let _ = s.set_item(key, value);
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (key, value);
    }
}

fn is_browser_online() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        web_sys::window()
            .map(|w| w.navigator().on_line())
            .unwrap_or(true)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        true
    }
}

fn is_document_hidden() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        web_sys::window()
            .and_then(|w| w.document())
            .is_some_and(|d| d.visibility_state() == web_sys::VisibilityState::Hidden)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        false
    }
}

/// Copies favorite, rating and library marks from `known` to the same songs in `items`.
fn carry_own_track_states(known: &[MusicQueueEntry], items: &mut [MusicQueueEntry]) {
    let own: std::collections::HashMap<&str, &MusicTrackState> = known
        .iter()
        .map(|e| (e.track.track_ref.as_str(), &e.track.state))
        .collect();
    for entry in items {
        if let Some(state) = own.get(entry.track.track_ref.as_str()) {
            let unavailable = entry.track.state.unavailable;
            entry.track.state = (*state).clone();
            entry.track.state.unavailable = unavailable;
        }
    }
}

fn load_saved_volume() -> f64 {
    storage_get(STORAGE_VOLUME_KEY)
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(0.0, 1.0))
        .unwrap_or(1.0)
}

fn load_saved_muted() -> bool {
    storage_get(STORAGE_MUTED_KEY).is_some_and(|s| s == "1" || s == "true")
}

fn load_saved_rate() -> f64 {
    storage_get(STORAGE_RATE_KEY)
        .and_then(|s| s.parse::<f64>().ok())
        .map(audio::clamp_playback_rate)
        .unwrap_or(1.0)
}

#[derive(Clone, Copy)]
pub struct MusicUiContext {
    // Player & playback state
    pub mode: RwSignal<MusicPlayerMode>,
    pub queue: RwSignal<MusicQueueState>,
    pub playing: RwSignal<bool>,
    pub wants_to_play: RwSignal<bool>,
    pub buffering: RwSignal<bool>,
    pub load_state: RwSignal<MusicLoadState>,
    pub position_ms: RwSignal<u64>,
    pub duration_ms: RwSignal<u64>,
    pub volume: RwSignal<f64>,
    pub muted: RwSignal<bool>,
    pub playback_rate: RwSignal<f64>,
    pub sleep_timer: RwSignal<MusicSleepTimer>,
    pub sleep_remaining_secs: RwSignal<Option<u64>>,
    pub playback: RwSignal<Option<MusicPlayback>>,
    pub queue_ended: RwSignal<bool>,
    pub autoplay_loading: RwSignal<bool>,
    pub autoplay_blocked: RwSignal<bool>,
    pub offline: RwSignal<bool>,
    pub favorite_busy: RwSignal<bool>,
    pub engine_metrics: RwSignal<String>,

    // Synced prefs, party & UI overlays
    pub prefs: RwSignal<MusicPrefsEnvelope>,
    pub prefs_loaded: RwSignal<bool>,
    pub party: RwSignal<Option<MusicPartyRoom>>,
    pub party_local_hold: RwSignal<bool>,
    pub party_play_prompt: RwSignal<Option<MusicPartyPlayPrompt>>,
    pub now_playing_open: RwSignal<bool>,
    pub queue_drawer_open: RwSignal<bool>,
    pub lyrics_open: RwSignal<bool>,
    pub credits_track: RwSignal<Option<MusicTrack>>,
    pub add_to_playlist: RwSignal<Option<Vec<MusicTrack>>>,
    pub audio_settings_open: RwSignal<bool>,
    pub still_listening: RwSignal<bool>,
    still_listening_song_over: StoredValue<bool>,
    pub open_track_menu: RwSignal<Option<String>>,
    pub remote_handoff: RwSignal<Option<MusicRemoteHandoff>>,

    // Live revision signals for the Music pages
    pub library_revision: RwSignal<i64>,
    pub playlist_revision: RwSignal<Option<(String, i64)>>,
    pub activity_revision: RwSignal<u64>,

    // Platform capability flag (iPhone/iPad uses single `<audio>`, no Web Audio/EQ/crossfade)
    pub is_apple_mobile: bool,

    // Internals
    app: Option<AppContext>,
    next_entry_seq: StoredValue<u64>,
    fetch_seq: StoredValue<u64>,
    play_request_seq: StoredValue<u64>,
    hydrating: StoredValue<bool>,
    original_order: StoredValue<Vec<String>>,
    play_canceler: StoredValue<RequestCanceler, LocalStorage>,
    preload_canceler: StoredValue<RequestCanceler, LocalStorage>,
    preloaded_entry_id: StoredValue<Option<String>>,
    preloaded_playback: StoredValue<Option<(String, MusicPlayback)>>,
    preload_backoff: StoredValue<LookaheadBackoff>,
    autoplay_backoff: StoredValue<LookaheadBackoff>,
    last_skip_ms: StoredValue<Option<f64>>,
    skip_debounce_timer: StoredValue<Option<Timeout>, LocalStorage>,
    play_tracker: StoredValue<PlayTracker>,
    play_id_seq: StoredValue<u64>,
    session_generation: StoredValue<u64>,
    last_interaction_ms: StoredValue<f64>,
    autoplay_fetching: StoredValue<bool>,
    /// Queue entry that ended (or was skipped) while more songs are being loaded: playback goes on
    /// when they arrive.
    autoplay_advance: StoredValue<Option<(String, MusicLoadOrigin)>>,
    autoplay_cursor: StoredValue<Option<String>>,
    reextract_attempts: StoredValue<(String, u8)>,
    stall_timer: StoredValue<Option<Timeout>, LocalStorage>,
    stall_anchor_ms: StoredValue<u64>,
    stall_retries: StoredValue<u8>,
    resume_on_online: StoredValue<bool>,
    consecutive_auto_failures: StoredValue<u8>,
    current_load_origin: StoredValue<MusicLoadOrigin>,
    queue_save_timer: StoredValue<Option<Timeout>, LocalStorage>,
    server_queue_revision: StoredValue<i64>,
    /// Counts the changes to the personal queue; equal to `queue_saved_seq` once all are saved.
    queue_edit_seq: StoredValue<u64>,
    queue_saved_seq: StoredValue<u64>,
    /// Song position the server knows for the saved queue.
    queue_saved_position_ms: StoredValue<u64>,
    prefs_sync: StoredValue<PrefsSyncTracker>,
    prefs_save_timer: StoredValue<Option<Timeout>, LocalStorage>,
    saved_personal_queue: StoredValue<Option<SavedPersonalQueue>>,
    party_sync: StoredValue<PartyClientState>,
    party_momentary_rate: StoredValue<Option<f64>>,
    party_ended_wait: StoredValue<Option<(String, u64)>>,
    party_track_ended_timer: StoredValue<Option<Interval>, LocalStorage>,
    pending_party_user_skip: StoredValue<Option<(String, String, f64)>>,
    last_party_tick_ms: StoredValue<f64>,
    last_ms_pos_sync_ms: StoredValue<f64>,
    media_session: StoredValue<Option<MusicMediaSession>, LocalStorage>,
    playback_lease: StoredValue<Option<MediaSessionLease>, LocalStorage>,
}

impl MusicUiContext {
    // -- Read helpers -------------------------------------------------------------------------

    /// Currently active queue entry, if any.
    pub fn current_entry(&self) -> Option<MusicQueueEntry> {
        self.queue.with_untracked(|q| {
            let idx = q.current? as usize;
            q.items.get(idx).cloned()
        })
    }

    /// Currently active track in the queue, if any.
    pub fn current_track(&self) -> Option<MusicTrack> {
        self.current_entry().map(|e| e.track)
    }

    /// True while Music is actively playing on this device.
    pub fn is_playing_locally(&self) -> bool {
        self.mode.get_untracked() != MusicPlayerMode::Off && self.playing.get_untracked()
    }

    /// True when play/pause controls should display Pause / active loading intent.
    pub fn is_effectively_playing(&self) -> bool {
        audio::is_effectively_playing(
            self.playing.get_untracked(),
            self.wants_to_play.get_untracked(),
        )
    }

    /// True when the device supports Web Audio effects (EQ, Sound Check, crossfade, volume slider).
    pub fn can_use_audio_effects(&self) -> bool {
        !self.is_apple_mobile
    }

    /// True when the active `<audio>` should own Media Session updates.
    pub fn owns_media_session(&self) -> bool {
        self.playback_lease
            .try_with_value(|slot| slot.as_ref().is_some_and(MediaSessionLease::is_current))
            .unwrap_or(false)
    }

    /// True when currently connected to a Listen Together room.
    pub fn in_party(&self) -> bool {
        self.party.with_untracked(Option::is_some)
    }

    /// True when the personal queue may be sent now: the server refuses it while Music is off for
    /// this person, and a room's queue is not theirs.
    fn may_send_queue(&self) -> bool {
        let allowed = self.app.is_some_and(|app| {
            app.session
                .with_untracked(|s| s.as_ref().is_some_and(|sess| sess.music.allowed))
        });
        allowed && !self.in_party()
    }

    /// Returns the shell [`AppContext`] stored at context creation.
    /// Used by non-reactive callbacks (lock screen, timers, audio events, key listeners) instead of
    /// `use_context::<AppContext>()`.
    pub(crate) fn app_context(&self) -> Option<AppContext> {
        self.app
    }

    /// Estimated `server_now_ms - local_now_ms` clock offset maintained by the single room engine
    pub fn party_clock_offset_ms(&self) -> f64 {
        self.party_sync
            .try_with_value(PartyClientState::clock_offset_ms)
            .unwrap_or(0.0)
    }

    /// Human-readable label describing what the current track is playing from.
    pub fn current_source_label(&self) -> Option<String> {
        let source = self.current_entry()?.source;
        let trimmed = source.trim();
        if trimmed.is_empty() {
            return None;
        }
        if queue::is_autoplay_source(trimmed) {
            return Some("Autoplay".to_string());
        }
        let kind = trimmed.split(':').next().unwrap_or(trimmed);
        let label = match kind {
            "album" => "Album",
            "artist" => "Artist",
            "playlist" => "Playlist",
            "station" => "Station",
            "mix" => "Mix",
            "search" => "Search",
            "library" => "Library",
            "charts" => "Charts",
            "play_next" => "Playing Next",
            "play_last" => "Up Next",
            "history" => "History",
            "party" => "Listen Together",
            _ => "Queue",
        };
        Some(label.to_string())
    }

    pub(crate) fn current_user_id(&self) -> Option<String> {
        self.app_context().and_then(|a| {
            a.session
                .with_untracked(|s| s.as_ref().map(|sess| sess.user.id.clone()))
        })
    }

    fn local_device_id(&self) -> String {
        self.app_context()
            .map(|a| a.local_device_id())
            .unwrap_or_default()
    }

    fn effective_engine_rate(&self) -> f64 {
        if self.in_party() {
            self.party_momentary_rate
                .try_get_value()
                .flatten()
                .map(audio::clamp_playback_rate)
                .unwrap_or(1.0)
        } else {
            audio::clamp_playback_rate(self.playback_rate.get_untracked())
        }
    }

    fn record_user_interaction(&self) {
        let _ = self.last_interaction_ms.try_set_value(now_ms());
        if self.still_listening.get_untracked() {
            self.still_listening.set(false);
        }
    }

    // -- Host binding & reactive engine sync --------------------------------------------------

    /// Applies current prefs, volume, mute, rate, and party flag to the JS dual-deck engine.
    pub(crate) fn sync_engine_audio_prefs(&self) {
        let prefs = self.prefs.with_untracked(|env| env.prefs.clone());
        let in_party = self.in_party();
        let bands_csv = audio::eq_bands_to_csv(&prefs.eq_bands);
        bridge::engine_set_audio_prefs(
            prefs.crossfade_ms,
            prefs.gapless,
            prefs.sound_check,
            prefs.eq_enabled,
            &bands_csv,
            in_party,
        );
        bridge::engine_set_volume(self.volume.get_untracked(), self.muted.get_untracked());
        bridge::engine_set_playback_rate(self.effective_engine_rate());
        self.refresh_engine_metrics();
    }

    pub(crate) fn refresh_engine_metrics(&self) {
        let _ = self.engine_metrics.try_set(bridge::engine_metrics_json());
    }

    /// False once the signed-in shell that owns this context is gone. Replies that arrive later
    /// must not touch it: reading a disposed signal stops the whole app.
    fn alive(&self) -> bool {
        self.queue.try_with_untracked(|_| ()).is_some()
    }

    fn is_same_session(&self, start_gen: Option<u64>) -> bool {
        self.alive() && self.session_generation.try_get_value() == start_gen
    }

    /// Ensures prefs and saved queue are loaded once when Music access is allowed.
    pub fn ensure_hydrated(&self) {
        if self.prefs_loaded.get_untracked() || self.hydrating.try_get_value().unwrap_or(false) {
            return;
        }
        let _ = self.hydrating.try_set_value(true);
        let start_gen = self.session_generation.try_get_value();
        let this = *self;
        spawn_local(async move {
            let prefs = api_get::<MusicPrefsEnvelope>("/api/hub/music/prefs").await;
            if !this.is_same_session(start_gen) {
                return;
            }
            if let Ok(env) = prefs {
                let apply = this
                    .prefs_sync
                    .try_update_value(|sync| sync.hydrate(env.clone()))
                    .unwrap_or(true);
                if apply {
                    let _ = this.prefs.try_set(env);
                    this.sync_engine_audio_prefs();
                }
                let _ = this.prefs_loaded.try_set(true);
            }
            if this.queue.with_untracked(|q| q.items.is_empty()) && !this.in_party() {
                let server_saved = api_get::<MusicQueueState>("/api/hub/music/queue")
                    .await
                    .ok();
                if !this.is_same_session(start_gen) {
                    return;
                }
                let _ = this.hydrating.try_set_value(false);
                let server_revision = server_saved.as_ref().map(|q| q.revision);
                // A song or a room may have been started while the saved queue was loading.
                if this.in_party() || this.queue.with_untracked(|q| !q.items.is_empty()) {
                    if let Some(revision) = server_revision {
                        let _ = this
                            .server_queue_revision
                            .try_update_value(|known| *known = revision.max(*known));
                    }
                    return;
                }
                let local_backup = this.read_local_queue_backup();
                let (chosen, from_backup) = match (server_saved, local_backup) {
                    (Some(srv), Some(loc)) if loc.is_newer_than(&srv) => (Some(loc.queue), true),
                    (Some(srv), _) => (Some(srv), false),
                    (None, loc) => (loc.map(|l| l.queue), true),
                };
                if let Some(saved) = chosen {
                    this.apply_restored_queue_paused(saved);
                    if from_backup {
                        // Changes made just before the page closed never reached the server.
                        if let Some(revision) = server_revision {
                            let _ = this.server_queue_revision.try_set_value(revision);
                        }
                        this.schedule_queue_save(false);
                    }
                }
            }
            let _ = this.hydrating.try_set_value(false);
        });
    }

    fn apply_restored_queue_paused(&self, saved: MusicQueueState) {
        let pre_pos = self.live_position_ms_for_tracker();
        self.finalize_play(PlayExitReason::NonSkipExit, pre_pos, false);
        self.clear_preload();
        bridge::engine_stop_and_clear();
        let _ = self.playback.try_set(None);
        let _ = self.load_state.try_set(MusicLoadState::Idle);
        let _ = self.autoplay_blocked.try_set(false);
        let has_items = !saved.items.is_empty();
        let pos = if has_items { saved.position_ms } else { 0 };
        let dur = saved
            .current
            .and_then(|i| saved.items.get(i as usize))
            .and_then(|e| e.track.duration_ms)
            .unwrap_or(0);
        let max_seq = queue::max_entry_seq(&saved);
        let orig: Vec<String> = saved.items.iter().map(|e| e.entry_id.clone()).collect();
        let rev = saved.revision;
        let _ = self.next_entry_seq.try_update_value(|s| {
            if *s < max_seq {
                *s = max_seq;
            }
        });
        let _ = self.original_order.try_set_value(orig);
        let _ = self.server_queue_revision.try_set_value(rev);
        self.note_queue_saved(self.queue_edit_seq.try_get_value().unwrap_or(0), pos);
        let _ = self.queue.try_set(saved);
        let _ = self.queue_ended.try_set(false);
        let _ = self.position_ms.try_set(pos);
        let _ = self.duration_ms.try_set(dur);
        if has_items {
            if self.mode.get_untracked() == MusicPlayerMode::Off {
                let _ = self.mode.try_set(MusicPlayerMode::Mini);
            }
        } else if self.mode.get_untracked() != MusicPlayerMode::Off {
            let _ = self.now_playing_open.try_set(false);
            let _ = self.queue_drawer_open.try_set(false);
            let _ = self.lyrics_open.try_set(false);
            let _ = self.mode.try_set(MusicPlayerMode::Off);
        }
    }

    // -- Section 9, 13 & 14 public playback & queue API ---------------------------------------

    /// Call inside the tap when the songs still have to be loaded before `play_now` or
    /// `shuffle_play`: Safari refuses sound that starts after a wait unless the tap itself unlocked
    /// the audio element.
    ///
    /// Check the ticket with [`Self::is_play_wanted`] once the songs are there.
    pub fn unlock_for_upcoming_play(&self) -> PlayTicket {
        if !self.in_party() {
            bridge::unlock_audio_for_gesture(true);
        }
        self.new_play_request()
    }

    /// False when something else was started or playback was paused after `ticket` was issued, so
    /// that the slower of two taps never replaces the newer one.
    pub fn is_play_wanted(&self, ticket: PlayTicket) -> bool {
        self.play_request_seq.try_get_value() == Some(ticket.0)
    }

    fn new_play_request(&self) -> PlayTicket {
        PlayTicket(
            self.play_request_seq
                .try_update_value(|s| {
                    *s = s.wrapping_add(1);
                    *s
                })
                .unwrap_or(0),
        )
    }

    pub fn play_now(&self, tracks: Vec<MusicTrack>, start: usize, source: impl Into<String>) {
        let src = source.into();
        if self.in_party() {
            let label = tracks
                .get(start.min(tracks.len().saturating_sub(1)))
                .map(|t| t.title.clone())
                .unwrap_or_else(|| "this music".to_string());
            self.party_play_prompt
                .set(Some(MusicPartyPlayPrompt::PlayNow {
                    tracks,
                    start,
                    source: src,
                    label,
                }));
            return;
        }
        self.play_now_local(tracks, start, src);
    }

    fn play_now_local(&self, tracks: Vec<MusicTrack>, start: usize, src: String) {
        let prev_track_ref = self.current_track().map(|t| t.track_ref);
        let pre_pos = self.live_position_ms_for_tracker();
        // Unlock `<audio>` synchronously inside the user tap before async `/play`.
        self.new_play_request();
        bridge::unlock_audio_for_gesture(true);
        self.record_user_interaction();
        self.cancel_skip_debounce();

        let allow_explicit = self.prefs.with_untracked(|p| p.prefs.allow_explicit);
        let default_autoplay = self.prefs.with_untracked(|p| p.prefs.autoplay);
        let had_explicit_only = !allow_explicit
            && !tracks.is_empty()
            && tracks.iter().any(|t| !t.state.unavailable && t.explicit);

        let mut seq = self.next_entry_seq.try_get_value().unwrap_or(0);
        let mut orig = self.original_order.try_get_value().unwrap_or_default();
        let mut kept_ids: Option<Vec<String>> = None;
        self.queue.update(|q| {
            kept_ids = queue::replace_queue_playable_preserving_manual(
                q,
                &mut orig,
                tracks,
                start,
                &src,
                allow_explicit,
                default_autoplay,
                &mut seq,
            );
        });
        let Some(kept_ids) = kept_ids else {
            if let Some(app) = self.app {
                let msg = if had_explicit_only {
                    "Explicit content is disabled in Playback Settings."
                } else {
                    "No playable tracks available."
                };
                app.show_toast("warn", msg);
            }
            return;
        };
        let next_track_ref = self.current_track().map(|t| t.track_ref);
        let exit_reason = if prev_track_ref != next_track_ref {
            PlayExitReason::UserSkip
        } else {
            PlayExitReason::NonSkipExit
        };
        self.finalize_play(exit_reason, pre_pos, false);
        let _ = self.next_entry_seq.try_set_value(seq);
        let _ = self.original_order.try_set_value(orig);
        let _ = self.autoplay_cursor.try_set_value(None);
        self.queue_ended.set(false);
        self.autoplay_blocked.set(false);
        self.clear_preload();
        if self.mode.get_untracked() == MusicPlayerMode::Off {
            self.mode.set(MusicPlayerMode::Mini);
        }
        self.load_current_track_at(true, 0, false);
        self.schedule_queue_save(false);
        self.notify_kept_manual_entries(kept_ids);
        // Hydrate playback prefs immediately if playback starts before deferred hydration.
        self.ensure_hydrated();
    }

    pub fn shuffle_play(&self, tracks: Vec<MusicTrack>, source: impl Into<String>) {
        let src = source.into();
        if self.in_party() {
            let label = tracks
                .first()
                .map(|t| t.title.clone())
                .unwrap_or_else(|| "these tracks".to_string());
            self.party_play_prompt
                .set(Some(MusicPartyPlayPrompt::PlayNow {
                    tracks,
                    start: 0,
                    source: src,
                    label,
                }));
            return;
        }
        let prev_track_ref = self.current_track().map(|t| t.track_ref);
        let pre_pos = self.live_position_ms_for_tracker();
        self.new_play_request();
        bridge::unlock_audio_for_gesture(true);
        self.record_user_interaction();
        self.cancel_skip_debounce();

        let allow_explicit = self.prefs.with_untracked(|p| p.prefs.allow_explicit);
        let default_autoplay = self.prefs.with_untracked(|p| p.prefs.autoplay);
        let seed = (now_ms() as u64) ^ (tracks.len() as u64).wrapping_mul(0x9E37_79B9);
        let mut seq = self.next_entry_seq.try_get_value().unwrap_or(0);
        let mut orig = self.original_order.try_get_value().unwrap_or_default();
        let mut kept_ids: Option<Vec<String>> = None;
        self.queue.update(|q| {
            kept_ids = queue::replace_queue_shuffled_preserving_manual(
                q,
                &mut orig,
                tracks,
                &src,
                allow_explicit,
                default_autoplay,
                seed,
                &mut seq,
            );
        });
        let Some(kept_ids) = kept_ids else {
            if let Some(app) = self.app {
                app.show_toast("warn", "No playable tracks to shuffle.");
            }
            return;
        };
        let next_track_ref = self.current_track().map(|t| t.track_ref);
        let exit_reason = if prev_track_ref != next_track_ref {
            PlayExitReason::UserSkip
        } else {
            PlayExitReason::NonSkipExit
        };
        self.finalize_play(exit_reason, pre_pos, false);
        let _ = self.next_entry_seq.try_set_value(seq);
        let _ = self.original_order.try_set_value(orig);
        let _ = self.autoplay_cursor.try_set_value(None);
        self.queue_ended.set(false);
        self.autoplay_blocked.set(false);
        self.clear_preload();
        if self.mode.get_untracked() == MusicPlayerMode::Off {
            self.mode.set(MusicPlayerMode::Mini);
        }
        self.load_current_track_at(true, 0, false);
        self.schedule_queue_save(false);
        self.notify_kept_manual_entries(kept_ids);
        // Hydrate playback prefs immediately if playback starts before deferred hydration.
        self.ensure_hydrated();
    }

    fn notify_kept_manual_entries(&self, kept_ids: Vec<String>) {
        let Some(msg) = queue::kept_queued_songs_toast(kept_ids.len()) else {
            return;
        };
        if let Some(app) = self.app {
            let this = *self;
            app.show_toast_with_action(
                "ok",
                msg,
                "Clear",
                Callback::new(move |_| this.clear_kept_queued_entries(&kept_ids)),
                6_000,
            );
        }
    }

    fn clear_kept_queued_entries(&self, entry_ids: &[String]) {
        if entry_ids.is_empty() || self.in_party() {
            return;
        }
        let mut orig = self.original_order.try_get_value().unwrap_or_default();
        let mut removed = 0usize;
        self.queue.update(|q| {
            removed = queue::remove_upcoming_entries_by_ids_tracked(q, &mut orig, entry_ids);
        });
        if removed > 0 {
            let _ = self.original_order.try_set_value(orig);
            self.clear_preload();
            self.schedule_queue_save(false);
        }
    }

    pub fn play_next(&self, tracks: Vec<MusicTrack>) {
        self.record_user_interaction();
        let allow_explicit = self.prefs.with_untracked(|p| p.prefs.allow_explicit);
        let playable: Vec<MusicTrack> = tracks
            .into_iter()
            .filter(|t| queue::is_track_playable(t, allow_explicit))
            .collect();
        if playable.is_empty() {
            if let Some(app) = self.app {
                app.show_toast("warn", "No playable tracks to add.");
            }
            return;
        }
        if self.in_party() {
            let insert_at = self
                .party
                .with_untracked(|r| r.as_ref().map(|rm| rm.current_index.saturating_add(1)));
            self.send_party_queue_add(playable, insert_at);
            return;
        }
        // Closing the player keeps its songs but none of them is current: this starts afresh.
        let was_empty = self.current_entry().is_none();
        if was_empty {
            bridge::unlock_audio_for_gesture(true);
        }
        let mut seq = self.next_entry_seq.try_get_value().unwrap_or(0);
        let mut orig = self.original_order.try_get_value().unwrap_or_default();
        let default_autoplay = self.prefs.with_untracked(|p| p.prefs.autoplay);
        self.queue.update(|q| {
            if was_empty {
                q.items.clear();
                q.current = None;
                orig.clear();
                q.autoplay = default_autoplay;
            }
            queue::insert_play_next_tracked(q, &mut orig, playable, &mut seq);
        });
        let _ = self.next_entry_seq.try_set_value(seq);
        let _ = self.original_order.try_set_value(orig);
        self.clear_preload();
        if was_empty {
            self.queue_ended.set(false);
            if self.mode.get_untracked() == MusicPlayerMode::Off {
                self.mode.set(MusicPlayerMode::Mini);
            }
            self.load_current_track_at(true, 0, false);
        } else if let Some(app) = self.app {
            app.show_toast("ok", "Playing next.");
        }
        self.schedule_queue_save(false);
    }

    pub fn play_last(&self, tracks: Vec<MusicTrack>) {
        self.record_user_interaction();
        let allow_explicit = self.prefs.with_untracked(|p| p.prefs.allow_explicit);
        let playable: Vec<MusicTrack> = tracks
            .into_iter()
            .filter(|t| queue::is_track_playable(t, allow_explicit))
            .collect();
        if playable.is_empty() {
            if let Some(app) = self.app {
                app.show_toast("warn", "No playable tracks to add.");
            }
            return;
        }
        if self.in_party() {
            self.send_party_queue_add(playable, None);
            return;
        }
        // Closing the player keeps its songs but none of them is current: this starts afresh.
        let was_empty = self.current_entry().is_none();
        if was_empty {
            bridge::unlock_audio_for_gesture(true);
        }
        let mut seq = self.next_entry_seq.try_get_value().unwrap_or(0);
        let mut orig = self.original_order.try_get_value().unwrap_or_default();
        let default_autoplay = self.prefs.with_untracked(|p| p.prefs.autoplay);
        self.queue.update(|q| {
            if was_empty {
                q.items.clear();
                q.current = None;
                orig.clear();
                q.autoplay = default_autoplay;
            }
            queue::append_play_last_tracked(q, &mut orig, playable, &mut seq);
        });
        let _ = self.next_entry_seq.try_set_value(seq);
        let _ = self.original_order.try_set_value(orig);
        self.clear_preload();
        if was_empty {
            self.queue_ended.set(false);
            if self.mode.get_untracked() == MusicPlayerMode::Off {
                self.mode.set(MusicPlayerMode::Mini);
            }
            self.load_current_track_at(true, 0, false);
        } else if let Some(app) = self.app {
            app.show_toast("ok", "Added to end of queue.");
        }
        self.schedule_queue_save(false);
    }

    /// Adds the songs of a long list that were still loading when it started playing with `source`.
    /// Does nothing when other music was started meanwhile. Rooms keep the songs they were given.
    pub fn extend_playing_list(&self, tracks: Vec<MusicTrack>, source: &str) {
        // `None`: signed out while the songs were loading.
        if self.party.try_with_untracked(Option::is_some) != Some(false) {
            return;
        }
        let allow_explicit = self.prefs.with_untracked(|p| p.prefs.allow_explicit);
        let playable: Vec<MusicTrack> = tracks
            .into_iter()
            .filter(|t| queue::is_track_playable(t, allow_explicit))
            .collect();
        let mut seq = self.next_entry_seq.try_get_value().unwrap_or(0);
        let mut orig = self.original_order.try_get_value().unwrap_or_default();
        let mut added = 0usize;
        let _ = self.queue.try_update(|q| {
            added = queue::append_to_list_tracked(q, &mut orig, playable, source, &mut seq);
        });
        if added > 0 {
            let _ = self.next_entry_seq.try_set_value(seq);
            let _ = self.original_order.try_set_value(orig);
            self.clear_preload();
            self.schedule_queue_save(false);
        }
    }

    pub fn start_station(&self, seed: MusicStationSeed) {
        if self.in_party() {
            self.party_play_prompt
                .set(Some(MusicPartyPlayPrompt::StartStation {
                    seed,
                    label: "this station".to_string(),
                }));
            return;
        }
        self.start_station_local(seed);
    }

    fn start_station_local(&self, seed: MusicStationSeed) {
        self.new_play_request();
        bridge::unlock_audio_for_gesture(true);
        self.record_user_interaction();
        self.cancel_skip_debounce();

        let this = *self;
        let had_current = self.current_track().is_some();
        let prev_wants_to_play = self.wants_to_play.get_untracked();
        let prev_load_state = self.load_state.get_untracked();
        let prev_buffering = self.buffering.get_untracked();
        // The new request below drops the reply for a song that is still loading. If the station
        // cannot start, that song has to be requested again.
        let restore_current = move |wants_to_play: bool| {
            if prev_load_state == MusicLoadState::Loading {
                let position = this.position_ms.get_untracked();
                this.load_current_track_at(wants_to_play, position, false);
            } else {
                this.wants_to_play.set(wants_to_play);
                this.buffering.set(wants_to_play && prev_buffering);
                this.load_state.set(prev_load_state.clone());
            }
        };
        let seq = self
            .fetch_seq
            .try_update_value(|s| {
                *s = s.wrapping_add(1);
                *s
            })
            .unwrap_or(1);
        self.wants_to_play.set(true);
        if !had_current {
            self.load_state.set(MusicLoadState::Loading);
            self.buffering.set(true);
        }
        let lease = self.ensure_playback_lease();

        spawn_local(async move {
            let tracks_res: Result<(Vec<MusicTrack>, String), String> = match seed {
                MusicStationSeed::Track(ref track_ref) => {
                    let seed_id = format!("track:{track_ref}");
                    let url = format!(
                        "/api/hub/music/stations/{}/tracks",
                        encode_uri_component(&seed_id)
                    );
                    api_get::<MusicRadioPage>(&url)
                        .await
                        .map(|p| (p.tracks, format!("station:{seed_id}")))
                        .map_err(|e| e.message)
                }
                MusicStationSeed::Station(ref id) => {
                    let url = format!(
                        "/api/hub/music/stations/{}/tracks",
                        encode_uri_component(id)
                    );
                    api_get::<MusicRadioPage>(&url)
                        .await
                        .map(|p| (p.tracks, format!("station:{id}")))
                        .map_err(|e| e.message)
                }
                MusicStationSeed::Album(ref id) => {
                    let url = format!("/api/hub/music/albums/{}", encode_uri_component(id));
                    api_get::<MusicAlbumPage>(&url)
                        .await
                        .map(|p| (p.tracks, format!("station:album:{id}")))
                        .map_err(|e| e.message)
                }
                MusicStationSeed::Artist(ref id) => {
                    let seed_id = format!("artist:{id}");
                    let url = format!(
                        "/api/hub/music/stations/{}/tracks",
                        encode_uri_component(&seed_id)
                    );
                    api_get::<MusicRadioPage>(&url)
                        .await
                        .map(|p| (p.tracks, format!("station:{seed_id}")))
                        .map_err(|e| e.message)
                }
            };
            if !this.alive() || this.fetch_seq.try_get_value() != Some(seq) {
                return;
            }
            if !audio::should_start_after_load(
                true,
                this.wants_to_play.get_untracked(),
                lease.is_current(),
            ) {
                if had_current {
                    restore_current(false);
                } else {
                    let _ = this.buffering.try_set(false);
                    let _ = this.load_state.try_set(MusicLoadState::Idle);
                }
                return;
            }
            match tracks_res {
                Ok((tracks, src)) if !tracks.is_empty() => {
                    this.play_now_local(tracks, 0, src);
                }
                Ok(_) => {
                    if had_current {
                        restore_current(prev_wants_to_play);
                    } else {
                        bridge::engine_pause();
                        this.playing.set(false);
                        this.wants_to_play.set(false);
                        this.buffering.set(false);
                        this.load_state.set(MusicLoadState::Idle);
                    }
                    if let Some(app) = this.app {
                        app.show_toast("warn", "No tracks found for this station.");
                    }
                }
                Err(msg) => {
                    if had_current {
                        restore_current(prev_wants_to_play);
                    } else {
                        bridge::engine_pause();
                        this.playing.set(false);
                        this.wants_to_play.set(false);
                        this.buffering.set(false);
                        this.load_state.set(MusicLoadState::Failed(msg.clone()));
                    }
                    if let Some(app) = this.app {
                        app.show_toast("bad", &msg);
                    }
                }
            }
        });
    }

    /// Resolves a Listen Together `play_now`/`start_station` prompt by leaving the room
    /// (notifying the server) and starting the requested music locally.
    pub fn resolve_party_play_leave(&self) {
        let Some(prompt) = self.party_play_prompt.get_untracked() else {
            return;
        };
        self.party_play_prompt.set(None);
        social::leave_party(*self);
        match prompt {
            MusicPartyPlayPrompt::PlayNow {
                tracks,
                start,
                source,
                ..
            } => self.play_now_local(tracks, start, source),
            MusicPartyPlayPrompt::StartStation { seed, .. } => self.start_station_local(seed),
        }
    }

    /// Resolves a Listen Together `play_now` prompt by adding the tracks to the room's queue.
    pub fn resolve_party_play_add_to_room(&self) {
        let Some(prompt) = self.party_play_prompt.get_untracked() else {
            return;
        };
        self.party_play_prompt.set(None);
        if let MusicPartyPlayPrompt::PlayNow { tracks, start, .. } = prompt {
            let allow_explicit = self.prefs.with_untracked(|p| p.prefs.allow_explicit);
            if let Some((playable, mapped_start)) =
                queue::filter_playable_with_start(tracks, start, allow_explicit)
            {
                let to_add: Vec<MusicTrack> =
                    playable.into_iter().skip(mapped_start).take(10).collect();
                self.send_party_queue_add(to_add, None);
            }
        }
    }

    fn send_party_queue_add(&self, tracks: Vec<MusicTrack>, insert_at: Option<u32>) {
        if tracks.is_empty() || !self.in_party() {
            return;
        }
        let mut seq = self.next_entry_seq.try_get_value().unwrap_or(0);
        let stamp = now_ms() as u64;
        let entries = tracks
            .into_iter()
            .map(|track| {
                seq = seq.wrapping_add(1).max(1);
                MusicQueueEntry {
                    entry_id: format!("p_{stamp}_{seq}"),
                    track,
                    source: "party".to_string(),
                }
            })
            .collect();
        let _ = self.next_entry_seq.try_set_value(seq);
        social::send_party_control(
            *self,
            MusicPartyControlRequest {
                action: MusicPartyControlAction::QueueAdd,
                entries,
                index: insert_at,
                ..Default::default()
            },
        );
    }

    /// Dismisses the Listen Together play confirmation prompt without changing the room.
    pub fn dismiss_party_play_prompt(&self) {
        self.party_play_prompt.set(None);
    }

    pub fn toggle(&self) {
        // If loading with play intent (`wants_to_play`), toggle pauses immediately.
        if self.is_effectively_playing() {
            self.pause();
        } else {
            self.play();
        }
    }

    pub fn play(&self) {
        self.record_user_interaction();
        self.autoplay_blocked.set(false);

        // In a Listen Together room, pressing Play clears local hold and rejoins,
        // or forwards Play to the room when the room itself is paused.
        if self.in_party() {
            if self.party_local_hold.get_untracked() {
                bridge::unlock_audio_for_gesture(false);
                self.party_local_hold.set(false);
                // This tap asks for the room's music, so a video that is playing has to stop.
                let _ = self.ensure_playback_lease();
                let resume_effect = self
                    .party_sync
                    .try_update_value(|ps| ps.resume_from_local_hold(now_ms() as i64))
                    .flatten();
                if let Some(effect) = resume_effect {
                    self.execute_party_effects(vec![effect]);
                }
                if self
                    .party
                    .with_untracked(|r| r.as_ref().is_some_and(|rm| rm.is_paused))
                {
                    social::send_party_control(
                        *self,
                        MusicPartyControlRequest {
                            action: MusicPartyControlAction::Play,
                            ..Default::default()
                        },
                    );
                }
                return;
            }
            if self
                .party
                .with_untracked(|r| r.as_ref().is_some_and(|rm| rm.is_paused))
            {
                bridge::unlock_audio_for_gesture(false);
                social::send_party_control(
                    *self,
                    MusicPartyControlRequest {
                        action: MusicPartyControlAction::Play,
                        ..Default::default()
                    },
                );
                return;
            }
        }

        // If the queue's last song finished and new songs were added via Play Next /
        // Play Last (or Repeat All was turned on), advance to the next song cleanly.
        let mut play_after_end = PlayAfterEnd::ResumeCurrent;
        if self.queue_ended.get_untracked() {
            self.queue.update(|q| {
                play_after_end = queue::resolve_play_after_end(q, true);
            });
            self.queue_ended.set(false);
        }

        let Some(entry) = self.current_entry() else {
            return;
        };
        if self.mode.get_untracked() == MusicPlayerMode::Off {
            self.mode.set(MusicPlayerMode::Mini);
        }
        let track = entry.track.clone();
        let entry_id = entry.entry_id.clone();
        let _ = self.consecutive_auto_failures.try_set_value(0);
        let _ = self.resume_on_online.try_set_value(false);

        match play_after_end {
            PlayAfterEnd::AdvanceTo(_) => {
                bridge::unlock_audio_for_gesture(true);
                self.clear_preload();
                self.load_current_track_at(true, 0, false);
                self.schedule_queue_save(false);
                return;
            }
            PlayAfterEnd::RestartCurrent => {
                self.position_ms.set(0);
                let active_matches = bridge::engine_active_entry_id().as_deref()
                    == Some(entry_id.as_str())
                    && bridge::engine_has_loaded_track(&track.track_ref);
                if active_matches && !self.is_current_url_expiring() {
                    bridge::unlock_audio_for_gesture(false);
                    self.wants_to_play.set(true);
                    let lease = self.ensure_playback_lease();
                    self.install_media_session_for_track(&track, lease);
                    self.start_play_tracker_for_current(0);
                    bridge::engine_seek(0.0);
                    bridge::engine_play();
                } else {
                    bridge::unlock_audio_for_gesture(true);
                    self.load_current_track_at(true, 0, self.is_current_url_expiring());
                }
                return;
            }
            PlayAfterEnd::ResumeCurrent => {}
        }

        // Restored queue has no loaded src yet -> load and resume at saved `position_ms`.
        let has_loaded = bridge::engine_active_entry_id().as_deref() == Some(entry_id.as_str())
            && bridge::engine_has_loaded_track(&track.track_ref);
        let matches_loaded = self
            .playback
            .with_untracked(|p| p.as_ref().is_some_and(|pb| pb.track_ref == track.track_ref));
        let expiring = self.is_current_url_expiring();

        if !has_loaded || !matches_loaded || expiring {
            bridge::unlock_audio_for_gesture(true);
            let resume_ms = audio::initial_resume_position_ms(
                self.position_ms.get_untracked(),
                self.duration_ms.get_untracked(),
            );
            self.load_current_track_at(true, resume_ms, expiring);
            return;
        }

        bridge::unlock_audio_for_gesture(false);
        self.wants_to_play.set(true);
        let lease = self.ensure_playback_lease();
        self.install_media_session_for_track(&track, lease);
        if let Some(entry) = self.current_entry() {
            let needs_tracker = self
                .play_tracker
                .try_with_value(|t| !t.is_tracking_entry(&entry.entry_id))
                .unwrap_or(true);
            if needs_tracker {
                self.start_play_tracker_for_current(self.position_ms.get_untracked());
            }
        }
        bridge::engine_play();
    }

    /// Pauses playback on this device (also cancels any pending load or skip debounce).
    /// Inside a Listen Together room, sets `party_local_hold = true`.
    pub fn pause(&self) {
        self.pause_internal(true, false);
    }

    /// Pause triggered by [`PlaybackArbiter`] when YouTube or Jellyfin claims playback.
    /// Always local; marks `party_local_hold` if inside a Listen Together room.
    pub(crate) fn pause_from_arbiter(&self) {
        self.pause_internal(false, true);
    }

    fn pause_internal(&self, user_initiated: bool, from_arbiter: bool) {
        self.pause_play_tracker();
        if user_initiated {
            self.record_user_interaction();
        }
        if self.in_party() && (user_initiated || from_arbiter) {
            self.party_local_hold.set(true);
        }
        self.silence();
        self.save_paused_queue();
        self.refresh_engine_metrics();
    }

    /// Stops the sound and any plan to go on, without saving the queue.
    fn silence(&self) {
        self.new_play_request();
        let _ = self.resume_on_online.try_set_value(false);
        let _ = self.autoplay_advance.try_set_value(None);
        self.wants_to_play.set(false);
        self.playing.set(false);
        self.buffering.set(false);
        self.cancel_skip_debounce();
        self.cancel_stall_watchdog();
        bridge::engine_pause();
        self.media_session.with_value(|slot| {
            if let Some(ms) = slot.as_ref() {
                ms.set_playback_state("paused");
            }
        });
    }

    fn pause_with_fade(&self, fade_ms: u32) {
        self.pause_play_tracker();
        if self.in_party() {
            self.party_local_hold.set(true);
        }
        self.new_play_request();
        let _ = self.resume_on_online.try_set_value(false);
        let _ = self.autoplay_advance.try_set_value(None);
        self.wants_to_play.set(false);
        self.playing.set(false);
        self.buffering.set(false);
        self.cancel_skip_debounce();
        self.cancel_stall_watchdog();
        bridge::engine_fade_out_and_pause(fade_ms);
        self.media_session.with_value(|slot| {
            if let Some(ms) = slot.as_ref() {
                ms.set_playback_state("paused");
            }
        });
        self.save_paused_queue();
    }

    /// Saves where the song was paused, unless the server already has all of it. A video pauses
    /// Music even when nothing plays or the saved queue is still loading, and what this device
    /// holds then must not replace the saved queue.
    fn save_paused_queue(&self) {
        let pos = self.position_ms.get_untracked();
        self.queue.update(|q| q.position_ms = pos);
        if self.queue_differs_from_saved() {
            self.schedule_queue_save(true);
        }
    }

    pub fn next(&self) {
        let pre_pos = self.live_position_ms_for_tracker();
        bridge::unlock_audio_for_gesture(true);
        self.record_user_interaction();
        self.autoplay_blocked.set(false);

        if self.in_party() {
            if let Some(cur) = self.current_entry() {
                let _ = self.pending_party_user_skip.try_set_value(Some((
                    cur.entry_id,
                    cur.track.track_ref,
                    now_ms(),
                )));
            }
            social::send_party_control(
                *self,
                MusicPartyControlRequest {
                    action: MusicPartyControlAction::Next,
                    ..Default::default()
                },
            );
            return;
        }

        let prev_track_ref = self.current_track().map(|t| t.track_ref);
        let target = self.queue.with_untracked(|q| queue::next_index(q, true));
        match target {
            Some(idx) => {
                let next_track_ref = self
                    .queue
                    .with_untracked(|q| q.items.get(idx).map(|e| e.track.track_ref.clone()));
                let exit_reason = if prev_track_ref != next_track_ref {
                    PlayExitReason::UserSkip
                } else {
                    PlayExitReason::NonSkipExit
                };
                self.finalize_play(exit_reason, pre_pos, false);
                self.queue_ended.set(false);
                self.queue.update(|q| {
                    q.current = Some(idx as u32);
                    q.position_ms = 0;
                    q.revision = q.revision.saturating_add(1);
                });
                self.clear_preload();
                self.load_current_track_debounced_skip();
                self.schedule_queue_save(false);
            }
            None => {
                let autoplay_on = self
                    .queue
                    .with_untracked(|q| q.autoplay && q.repeat == MusicRepeatMode::Off);
                if autoplay_on && !self.in_party() {
                    self.fetch_autoplay_and_advance(true, MusicLoadOrigin::UserInitiated);
                } else {
                    self.finalize_play(PlayExitReason::UserSkip, pre_pos, false);
                    self.queue_ended.set(true);
                    self.pause();
                }
            }
        }
    }

    pub fn prev(&self) {
        let pre_pos = self.live_position_ms_for_tracker();
        bridge::unlock_audio_for_gesture(true);
        self.record_user_interaction();
        self.autoplay_blocked.set(false);

        if self.in_party() {
            let _ = self.pending_party_user_skip.try_set_value(None);
            social::send_party_control(
                *self,
                MusicPartyControlRequest {
                    action: MusicPartyControlAction::Prev,
                    ..Default::default()
                },
            );
            return;
        }

        let pos = self.position_ms.get_untracked();
        let target = self.queue.with_untracked(|q| queue::prev_index(q, pos));
        match target {
            Some(idx) => {
                self.finalize_play(PlayExitReason::UserPrev, pre_pos, false);
                self.queue_ended.set(false);
                self.queue.update(|q| {
                    q.current = Some(idx as u32);
                    q.position_ms = 0;
                    q.revision = q.revision.saturating_add(1);
                });
                self.clear_preload();
                self.load_current_track_debounced_skip();
                self.schedule_queue_save(false);
            }
            None => {
                self.queue_ended.set(false);
                self.seek_ms(0);
                if !self.is_effectively_playing() && self.current_track().is_some() {
                    self.play();
                }
            }
        }
    }

    pub fn seek_ms(&self, ms: u64) {
        self.record_user_interaction();
        let dur = self.duration_ms.get_untracked();
        let clamped = if dur > 0 { ms.min(dur) } else { ms };
        if self.in_party() {
            social::send_party_control(
                *self,
                MusicPartyControlRequest {
                    action: MusicPartyControlAction::Seek,
                    position_ms: Some(clamped),
                    ..Default::default()
                },
            );
            return;
        }
        let pre_pos = self.live_position_ms_for_tracker();
        self.queue_ended.set(false);
        let _ = self
            .play_tracker
            .try_update_value(|t| t.on_seek(pre_pos, clamped, now_ms()));
        bridge::engine_seek((clamped as f64) / 1000.0);
        self.position_ms.set(clamped);
        self.queue.update(|q| q.position_ms = clamped);
        if dur > 0 {
            let rate = self.effective_engine_rate();
            self.media_session.with_value(|slot| {
                if let Some(ms_sess) = slot.as_ref() {
                    ms_sess.update_position(dur as f64 / 1000.0, rate, clamped as f64 / 1000.0);
                }
            });
        }
        self.schedule_queue_save(false);
    }

    /// Relative seek helper for keyboard shortcuts and skip buttons.
    pub fn seek_by_ms(&self, delta_ms: i64) {
        let cur = self.position_ms.get_untracked() as i64;
        let next = (cur + delta_ms).max(0) as u64;
        self.seek_ms(next);
    }

    pub fn set_repeat(&self, repeat: MusicRepeatMode) {
        self.record_user_interaction();
        self.queue.update(|q| {
            q.repeat = repeat;
            q.revision = q.revision.saturating_add(1);
        });
        self.clear_preload();
        self.schedule_queue_save(false);
    }

    pub fn cycle_repeat(&self) {
        let next = self.queue.with_untracked(|q| q.repeat.next());
        self.set_repeat(next);
    }

    pub fn set_shuffle(&self, shuffle: bool) {
        self.record_user_interaction();
        let seed = (now_ms() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut orig = self.original_order.try_get_value().unwrap_or_default();
        self.queue.update(|q| {
            queue::toggle_shuffle(q, &mut orig, shuffle, seed);
        });
        let _ = self.original_order.try_set_value(orig);
        self.clear_preload();
        self.schedule_queue_save(false);
    }

    /// Unified autoplay toggle: updates both `queue.autoplay` and `prefs.autoplay`.
    pub fn set_autoplay(&self, autoplay: bool) {
        self.record_user_interaction();
        self.queue.update(|q| {
            q.autoplay = autoplay;
            q.revision = q.revision.saturating_add(1);
        });
        self.update_prefs(|p| p.autoplay = autoplay);
        self.schedule_queue_save(false);
    }

    /// Sets device-local playback speed clamped to `0.5..=2.0`.
    pub fn set_playback_rate(&self, rate: f64) {
        self.record_user_interaction();
        let clamped = audio::clamp_playback_rate(rate);
        self.playback_rate.set(clamped);
        storage_set(STORAGE_RATE_KEY, &format!("{clamped:.2}"));
        if !self.in_party() {
            let live_pos = self.live_position_ms_for_tracker();
            let _ = self
                .play_tracker
                .try_update_value(|t| t.on_rate_change(live_pos, clamped, now_ms()));
            bridge::engine_set_playback_rate(clamped);
            let dur = self.duration_ms.get_untracked();
            if dur > 0 {
                let pos = self.position_ms.get_untracked().min(dur);
                self.media_session.with_value(|slot| {
                    if let Some(ms) = slot.as_ref() {
                        ms.update_position(dur as f64 / 1000.0, clamped, pos as f64 / 1000.0);
                    }
                });
            }
        }
    }

    /// Steps playback speed up or down along [`audio::MUSIC_PLAYBACK_RATES`].
    pub fn step_playback_rate(&self, faster: bool) {
        let next = audio::step_playback_rate(self.playback_rate.get_untracked(), faster);
        self.set_playback_rate(next);
    }

    /// Sets or clears the Music sleep timer.
    pub fn set_sleep_timer(&self, timer: MusicSleepTimer) {
        self.record_user_interaction();
        self.sleep_timer.set(timer);
        match timer {
            MusicSleepTimer::UntilEpochMs(deadline) => {
                let rem = deadline.saturating_sub(now_ms() as u64) / 1000;
                self.sleep_remaining_secs.set(Some(rem));
            }
            MusicSleepTimer::EndOfTrack | MusicSleepTimer::EndOfAlbum => {
                self.sleep_remaining_secs.set(None);
                // Prevent crossfade from starting into the next song across a sleep boundary.
                self.clear_preload();
            }
            MusicSleepTimer::Off => {
                self.sleep_remaining_secs.set(None);
            }
        }
    }

    /// Convenience helper setting a countdown sleep timer in minutes (`0` turns it off).
    pub fn set_sleep_timer_minutes(&self, minutes: u32) {
        if minutes == 0 {
            self.set_sleep_timer(MusicSleepTimer::Off);
        } else {
            let deadline = (now_ms() as u64).saturating_add(u64::from(minutes) * 60_000);
            self.set_sleep_timer(MusicSleepTimer::UntilEpochMs(deadline));
        }
    }

    /// Called every 1 second by `<MusicPlayerHost/>` while a timed sleep timer is armed.
    pub(crate) fn tick_sleep_timer(&self) {
        let MusicSleepTimer::UntilEpochMs(deadline) = self.sleep_timer.get_untracked() else {
            if self.sleep_remaining_secs.get_untracked().is_some() {
                self.sleep_remaining_secs.set(None);
            }
            return;
        };
        let now = now_ms() as u64;
        if now >= deadline {
            self.sleep_timer.set(MusicSleepTimer::Off);
            self.sleep_remaining_secs.set(None);
            self.pause_with_fade(1_500);
            if let Some(app) = self.app {
                app.show_toast("ok", "Sleep timer paused playback.");
            }
        } else {
            let rem = (deadline - now).div_ceil(1000);
            if self.sleep_remaining_secs.get_untracked() != Some(rem) {
                self.sleep_remaining_secs.set(Some(rem));
            }
        }
    }

    /// Clears the "still listening?" prompt, restarts the 4-hour idle timer, and resumes playback
    pub fn confirm_still_listening(&self) {
        bridge::unlock_audio_for_gesture(false);
        self.record_user_interaction();
        self.still_listening.set(false);
        let is_song_over = self
            .still_listening_song_over
            .try_get_value()
            .unwrap_or(false);
        if is_song_over && !self.in_party() {
            self.next();
        } else {
            self.play();
        }
    }

    /// `is_song_over`: the question came between two songs, so continuing means the next one.
    fn ask_still_listening(&self, is_song_over: bool) {
        let _ = self.still_listening_song_over.try_set_value(is_song_over);
        self.still_listening.set(true);
    }

    /// Dismisses the "still listening?" prompt and stays paused.
    pub fn dismiss_still_listening(&self) {
        self.still_listening.set(false);
        self.pause();
    }

    /// Sole writer for Music preferences.
    ///
    /// No-ops until `prefs_loaded` is true so defaults never overwrite saved settings.
    /// Applies immediately to `prefs` and the audio engine, coalesces rapid changes into one
    /// `PUT /api/hub/music/prefs`, and rolls back to the last saved prefs with a toast on failure.
    pub fn update_prefs(&self, f: impl FnOnce(&mut MusicPrefs)) {
        if !self.prefs_loaded.get_untracked() {
            return;
        }
        let before = self.prefs.with_untracked(|env| env.prefs.clone());
        let mut next_prefs = before.clone();
        f(&mut next_prefs);
        next_prefs.clamp_in_place();
        let next_autoplay = next_prefs.autoplay;
        if self.queue.with_untracked(|q| q.autoplay) != next_autoplay {
            self.queue.update(|q| {
                q.autoplay = next_autoplay;
                q.revision = q.revision.saturating_add(1);
            });
        }
        if next_prefs == before {
            return;
        }
        self.prefs.update(|env| {
            env.prefs = next_prefs.clone();
        });
        self.sync_engine_audio_prefs();

        let save_seq = self
            .prefs_sync
            .try_update_value(|sync| sync.begin_local_edit(&before, &next_prefs))
            .unwrap_or(1);
        let this = *self;
        let timer = Timeout::new(PREFS_SAVE_DEBOUNCE_MS, move || {
            let _ = this.prefs_save_timer.try_set_value(None);
            this.dispatch_prefs_put(save_seq);
        });
        let _ = self.prefs_save_timer.try_set_value(Some(timer));
    }

    /// The settings changed here and not saved yet.
    fn pending_prefs_changes(&self) -> serde_json::Map<String, serde_json::Value> {
        self.prefs_sync
            .try_with_value(PrefsSyncTracker::pending_changes)
            .unwrap_or_default()
    }

    fn dispatch_prefs_put(&self, save_seq: u64) {
        let payload = self.pending_prefs_changes();
        let start_gen = self.session_generation.try_get_value();
        let this = *self;
        spawn_local(async move {
            let reply = api_put::<serde_json::Map<String, serde_json::Value>, MusicPrefsEnvelope>(
                "/api/hub/music/prefs",
                &payload,
            )
            .await;
            if !this.is_same_session(start_gen) {
                return;
            }
            match reply {
                Ok(saved) => {
                    let decision = this
                        .prefs_sync
                        .try_update_value(|sync| sync.on_save_ok(save_seq, saved))
                        .unwrap_or(PrefsSyncDecision::IgnoreForUi);
                    this.apply_prefs_sync_decision(decision, None);
                }
                Err(err) => {
                    let decision = this
                        .prefs_sync
                        .try_update_value(|sync| sync.on_save_err(save_seq))
                        .unwrap_or(PrefsSyncDecision::IgnoreForUi);
                    this.apply_prefs_sync_decision(decision, Some(err.message));
                }
            }
        });
    }

    fn apply_prefs_sync_decision(&self, decision: PrefsSyncDecision, error_toast: Option<String>) {
        match decision {
            PrefsSyncDecision::IgnoreForUi => {}
            PrefsSyncDecision::ApplyToUi(env) => {
                let synced_autoplay = env.prefs.autoplay;
                let _ = self.prefs.try_set(env);
                let _ = self.prefs_loaded.try_set(true);
                if self.queue.with_untracked(|q| q.autoplay) != synced_autoplay {
                    self.queue.update(|q| q.autoplay = synced_autoplay);
                }
                self.sync_engine_audio_prefs();
            }
            PrefsSyncDecision::RollbackTo(prev) => {
                let prev_autoplay = prev.prefs.autoplay;
                let _ = self.prefs.try_set(prev);
                self.queue.update(|q| q.autoplay = prev_autoplay);
                self.sync_engine_audio_prefs();
                if let (Some(app), Some(msg)) = (self.app, error_toast) {
                    app.show_toast("bad", &msg);
                }
            }
        }
    }

    fn flush_pending_prefs(&self, keepalive_unload: bool) {
        if !self.prefs_loaded.get_untracked() {
            return;
        }
        let had_timer = self
            .prefs_save_timer
            .try_update_value(Option::take)
            .flatten()
            .is_some();
        let pending_seq = self
            .prefs_sync
            .try_with_value(|sync| {
                sync.has_pending_local_edits()
                    .then_some(sync.last_edit_seq())
            })
            .flatten();
        if keepalive_unload {
            if had_timer || pending_seq.is_some() {
                if let Ok(json) = serde_json::to_string(&self.pending_prefs_changes()) {
                    bridge::send_music_keepalive_put("/api/hub/music/prefs", &json);
                }
                let _ = self
                    .prefs_sync
                    .try_update_value(PrefsSyncTracker::mark_flushed);
            }
        } else if had_timer {
            if let Some(seq) = pending_seq {
                self.dispatch_prefs_put(seq);
            }
        }
    }

    /// Applies a named 10-band EQ preset via [`Self::update_prefs`].
    pub fn set_eq_preset(&self, preset_id: &str) {
        if let Some(preset) = audio::find_eq_preset(preset_id) {
            let id = preset.id.to_string();
            let bands = preset.bands;
            self.update_prefs(|p| {
                p.eq_preset = id;
                p.eq_bands = bands;
            });
        }
    }

    /// Adjusts a single EQ band (`0..10`, tenths of dB `-120..=120`) and switches preset to `"custom"`.
    pub fn set_eq_band(&self, band_idx: usize, tenths_db: i16) {
        if band_idx >= mchub_models::MUSIC_EQ_BAND_COUNT {
            return;
        }
        self.update_prefs(|p| {
            p.eq_bands[band_idx] = tenths_db;
            p.eq_preset = "custom".to_string();
        });
    }

    pub fn set_volume(&self, volume: f64) {
        self.record_user_interaction();
        let clamped = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            1.0
        };
        self.volume.set(clamped);
        storage_set(STORAGE_VOLUME_KEY, &format!("{clamped:.3}"));
        if !self.is_apple_mobile {
            if clamped > 0.0 && self.muted.get_untracked() {
                self.muted.set(false);
                storage_set(STORAGE_MUTED_KEY, "0");
            }
            bridge::engine_set_volume(clamped, self.muted.get_untracked());
        }
    }

    pub fn toggle_mute(&self) {
        self.record_user_interaction();
        let next = !self.muted.get_untracked();
        self.muted.set(next);
        storage_set(STORAGE_MUTED_KEY, if next { "1" } else { "0" });
        bridge::engine_set_volume(self.volume.get_untracked(), next);
    }

    /// Toggles favourite state on the currently active track (optimistic UI + server PUT).
    pub fn toggle_favorite_current(&self) {
        if let Some(track) = self.current_track() {
            self.toggle_favorite_track(&track.track_ref);
        }
    }

    /// Toggles favourite state on any track matching `track_ref` in the queue.
    pub fn toggle_favorite_track(&self, track_ref: &str) {
        if self.favorite_busy.get_untracked() {
            return;
        }
        let current_fav = self.queue.with_untracked(|q| {
            q.items
                .iter()
                .find(|e| e.track.track_ref == track_ref)
                .map(|e| e.track.state.favorite)
        });
        let Some(prev_fav) = current_fav else {
            return;
        };
        let next_fav = !prev_fav;
        let tref = track_ref.to_string();
        self.set_queue_track_favorite(&tref, next_fav);
        self.favorite_busy.set(true);

        let start_gen = self.session_generation.try_get_value();
        let this = *self;
        spawn_local(async move {
            let url = format!(
                "/api/hub/music/tracks/{}/favorite",
                encode_uri_component(&tref)
            );
            let res = api_put::<MusicTrackFavoriteRequest, serde_json::Value>(
                &url,
                &MusicTrackFavoriteRequest { favorite: next_fav },
            )
            .await;
            if !this.is_same_session(start_gen) {
                return;
            }
            this.favorite_busy.set(false);
            if let Err(err) = res {
                this.set_queue_track_favorite(&tref, prev_fav);
                if let Some(app) = this.app {
                    app.show_toast("bad", &err.message);
                }
            }
        });
    }

    fn set_queue_track_favorite(&self, track_ref: &str, favorite: bool) {
        self.queue.update(|q| {
            for entry in &mut q.items {
                if entry.track.track_ref == track_ref {
                    entry.track.state.favorite = favorite;
                }
            }
        });
    }

    /// Retries loading/playing the current track after an error or offline interruption.
    pub fn retry_current(&self) {
        bridge::unlock_audio_for_gesture(true);
        self.record_user_interaction();
        self.autoplay_blocked.set(false);
        let resume_ms = audio::initial_resume_position_ms(
            self.position_ms.get_untracked(),
            self.duration_ms.get_untracked(),
        );
        self.load_current_track_at(true, resume_ms, true);
    }

    /// Hands off the current track's music video to the YouTube player at the current position.
    pub fn switch_to_music_video(&self) {
        let vid = self.playback.with_untracked(|pb| {
            pb.as_ref().and_then(|p| {
                p.music_video_id
                    .clone()
                    .or_else(|| Some(p.video_id.clone()))
            })
        });
        let fallback_vid = self
            .current_track()
            .and_then(|t| t.music_video_id.or(t.video_id));
        let Some(video_id) = vid.or(fallback_vid).filter(|v| !v.is_empty()) else {
            if let Some(app) = self.app {
                app.show_toast("warn", "No music video available for this track.");
            }
            return;
        };
        let pos_secs = self.position_ms.get_untracked() / 1000;
        self.pause();
        self.close_now_playing();
        if let Some(app) = self.app {
            app.navigate(&format!(
                "/watch?v={}&t={pos_secs}",
                encode_uri_component(&video_id)
            ));
        }
    }

    pub fn jump_to(&self, entry_id: &str) {
        let pre_pos = self.live_position_ms_for_tracker();
        self.new_play_request();
        bridge::unlock_audio_for_gesture(true);
        self.record_user_interaction();
        if self.in_party() {
            if let Some(cur) = self.current_entry() {
                let _ = self.pending_party_user_skip.try_set_value(Some((
                    cur.entry_id,
                    cur.track.track_ref,
                    now_ms(),
                )));
            }
            social::send_party_control(
                *self,
                MusicPartyControlRequest {
                    action: MusicPartyControlAction::Jump,
                    entry_id: Some(entry_id.to_string()),
                    ..Default::default()
                },
            );
            return;
        }
        self.cancel_skip_debounce();
        let prev_track_ref = self.current_track().map(|t| t.track_ref);
        let mut found = false;
        self.queue.update(|q| {
            found = queue::jump_to_entry(q, entry_id);
        });
        if found {
            let next_track_ref = self.current_track().map(|t| t.track_ref);
            let exit_reason = if prev_track_ref != next_track_ref {
                PlayExitReason::UserSkip
            } else {
                PlayExitReason::NonSkipExit
            };
            self.finalize_play(exit_reason, pre_pos, false);
            self.queue_ended.set(false);
            self.autoplay_blocked.set(false);
            self.clear_preload();
            self.load_current_track_at(true, 0, false);
            self.schedule_queue_save(false);
        }
    }

    pub fn move_entry(&self, entry_id: &str, to_index: usize) {
        self.record_user_interaction();
        if self.in_party() {
            let reordered = self.queue.with_untracked(|q| {
                let mut ids: Vec<String> = q.items.iter().map(|e| e.entry_id.clone()).collect();
                let from = ids.iter().position(|id| id == entry_id)?;
                if ids.is_empty() {
                    return None;
                }
                let target = to_index.min(ids.len() - 1);
                if from == target {
                    return None;
                }
                let moved = ids.remove(from);
                ids.insert(target, moved);
                Some(ids)
            });
            if let Some(entry_ids) = reordered {
                social::send_party_control(
                    *self,
                    MusicPartyControlRequest {
                        action: MusicPartyControlAction::QueueReorder,
                        entry_ids: Some(entry_ids),
                        ..Default::default()
                    },
                );
            }
            return;
        }
        let mut orig = self.original_order.try_get_value().unwrap_or_default();
        self.queue.update(|q| {
            let _ = queue::move_entry_tracked(q, &mut orig, entry_id, to_index);
        });
        let _ = self.original_order.try_set_value(orig);
        self.clear_preload();
        self.schedule_queue_save(false);
    }

    pub fn remove_entry(&self, entry_id: &str) {
        self.record_user_interaction();
        if self.in_party() {
            social::send_party_control(
                *self,
                MusicPartyControlRequest {
                    action: MusicPartyControlAction::QueueRemove,
                    entry_id: Some(entry_id.to_string()),
                    ..Default::default()
                },
            );
            return;
        }
        let pre_pos = self.live_position_ms_for_tracker();
        let mut removed_current = false;
        let mut now_empty = false;
        let mut orig = self.original_order.try_get_value().unwrap_or_default();
        self.queue.update(|q| {
            if let Some(was_cur) = queue::remove_entry_tracked(q, &mut orig, entry_id) {
                removed_current = was_cur;
            }
            now_empty = q.items.is_empty();
        });
        let _ = self.original_order.try_set_value(orig);
        self.clear_preload();
        if now_empty {
            self.close_player();
        } else if removed_current {
            self.finalize_play(PlayExitReason::UserSkip, pre_pos, false);
            self.queue_ended.set(false);
            self.load_current_track_at(self.is_effectively_playing(), 0, false);
        }
        self.schedule_queue_save(false);
    }

    pub fn clear_upcoming(&self) {
        self.record_user_interaction();
        let mut orig = self.original_order.try_get_value().unwrap_or_default();
        self.queue.update(|q| {
            queue::clear_upcoming_tracked(q, &mut orig);
        });
        let _ = self.original_order.try_set_value(orig);
        self.clear_preload();
        self.schedule_queue_save(false);
    }

    fn local_party_view(&self) -> LocalPlaybackView {
        let other_player_active = playback_arbiter().is_other_player_audible(PlayerSource::Music);
        if other_player_active && !self.party_local_hold.get_untracked() {
            self.party_local_hold.set(true);
        }
        LocalPlaybackView {
            position_ms: self.position_ms.get_untracked(),
            is_playing: self.playing.get_untracked(),
            is_buffering: self.buffering.get_untracked(),
            allow_rate_nudge: !self.is_apple_mobile,
            local_hold: self.party_local_hold.get_untracked() || other_player_active,
        }
    }

    fn execute_party_effects(&self, effects: Vec<PartyEffect>) {
        for effect in effects {
            match effect {
                PartyEffect::SyncPlayback {
                    queue,
                    current_index,
                    start_position_ms,
                    autoplay,
                    rate,
                } => {
                    self.sync_party_playback(
                        queue,
                        current_index,
                        start_position_ms,
                        autoplay,
                        rate,
                    );
                }
                PartyEffect::UpdateQueueInPlace {
                    queue,
                    current_index,
                } => {
                    let prev_entry = self.current_entry();
                    let next_entry = current_index.and_then(|i| queue.get(i as usize));
                    let new_entry = prev_entry.as_ref().map(|p| p.entry_id.as_str())
                        != next_entry.map(|n| n.entry_id.as_str());
                    if prev_entry.as_ref().is_some_and(|p| {
                        next_entry.map(|n| n.entry_id.as_str()) != Some(p.entry_id.as_str())
                    }) {
                        let pre_pos = self.live_position_ms_for_tracker();
                        let reason = self.party_switch_exit_reason(
                            prev_entry
                                .as_ref()
                                .map(|p| p.entry_id.as_str())
                                .unwrap_or(""),
                            prev_entry.as_ref().map(|p| p.track.track_ref.as_str()),
                            next_entry.map(|n| n.track.track_ref.as_str()),
                        );
                        self.finalize_play(reason, pre_pos, false);
                    }
                    let mut items = queue;
                    self.keep_own_track_states(&mut items);
                    self.queue.update(|q| {
                        q.items = items;
                        q.current = current_index;
                        q.autoplay = false;
                    });
                    if new_entry {
                        self.load_own_track_state();
                    }
                }
                PartyEffect::SetPlaying(want_play) => {
                    if want_play {
                        if !self.party_local_hold.get_untracked() {
                            self.wants_to_play.set(true);
                            if let Some(track) = self.current_track() {
                                let lease = self.ensure_playback_lease();
                                self.install_media_session_for_track(&track, lease);
                            }
                            if !bridge::engine_play() {
                                let pos = self.position_ms.get_untracked();
                                self.load_current_track_at(true, pos, false);
                            }
                        }
                    } else {
                        self.pause_internal(false, false);
                    }
                }
                PartyEffect::SeekMs(ms) => {
                    let pre_pos = self.live_position_ms_for_tracker();
                    let _ = self
                        .play_tracker
                        .try_update_value(|t| t.on_seek(pre_pos, ms, now_ms()));
                    bridge::engine_seek(ms as f64 / 1000.0);
                    self.position_ms.set(ms);
                    self.queue.update(|q| q.position_ms = ms);
                }
                PartyEffect::SetPlaybackRate(rate) => {
                    let clamped = audio::clamp_playback_rate(rate);
                    let live_pos = self.live_position_ms_for_tracker();
                    let _ = self
                        .play_tracker
                        .try_update_value(|t| t.on_rate_change(live_pos, clamped, now_ms()));
                    let _ = self.party_momentary_rate.try_set_value(Some(clamped));
                    bridge::engine_set_playback_rate(clamped);
                }
                PartyEffect::ClearRoom => {
                    self.leave_party_locally();
                }
                PartyEffect::SendLeaveRequest { .. }
                | PartyEffect::FetchRejoinRoom { .. }
                | PartyEffect::ScheduleReconnect { .. } => {}
            }
        }
    }

    fn emit_party_notices(&self, notices: Vec<PartyNotice>) {
        let Some(app) = self.app else {
            return;
        };
        for notice in notices {
            match notice {
                PartyNotice::BecameHost { .. } => {
                    app.show_toast("ok", "You are now the Listen Together host.");
                }
                PartyNotice::RemovedFromRoom { .. } => {
                    app.show_toast("warn", "You were removed from the Listen Together room.");
                }
                PartyNotice::RoomEnded { .. } => {
                    app.show_toast("info", "The Listen Together room ended.");
                }
                PartyNotice::ReconnectFailed { .. } => {
                    app.show_toast("warn", "Could not reconnect to Listen Together.");
                }
                _ => {}
            }
        }
    }

    fn cancel_party_track_ended_timer(&self) {
        let _ = self.party_track_ended_timer.try_set_value(None);
    }

    fn clear_party_end_wait(&self) {
        let _ = self.party_ended_wait.try_set_value(None);
        self.cancel_party_track_ended_timer();
    }

    fn send_party_track_ended_once(&self, entry_id: String) {
        if !self.in_party() {
            self.clear_party_end_wait();
            return;
        }
        social::send_party_control(
            *self,
            MusicPartyControlRequest {
                action: MusicPartyControlAction::TrackEnded,
                entry_id: Some(entry_id),
                ..Default::default()
            },
        );
    }

    fn begin_party_track_ended_reporting(&self, finished_entry_id: String, actual_ended_ms: u64) {
        self.clear_party_end_wait();
        let _ = self
            .party_ended_wait
            .try_set_value(Some((finished_entry_id.clone(), actual_ended_ms)));
        self.playing.set(false);
        self.buffering.set(true);
        self.send_party_track_ended_once(finished_entry_id.clone());

        // Repeat every 3 s while the room is still playing on `finished_entry_id`.
        let this = *self;
        let iv = Interval::new(3_000, move || {
            let still_waiting_locally = this
                .party_ended_wait
                .try_get_value()
                .flatten()
                .is_some_and(|(eid, _)| eid == finished_entry_id);
            let still_waiting_room = this.party.with_untracked(|r| {
                r.as_ref().is_some_and(|rm| {
                    !rm.is_paused
                        && rm
                            .queue
                            .get(rm.current_index as usize)
                            .is_some_and(|e| e.entry_id == finished_entry_id)
                })
            });
            if !still_waiting_locally
                || !still_waiting_room
                || this.party_local_hold.get_untracked()
            {
                this.clear_party_end_wait();
                return;
            }
            this.send_party_track_ended_once(finished_entry_id.clone());
        });
        let _ = self.party_track_ended_timer.try_set_value(Some(iv));
    }

    fn leave_party_locally(&self) {
        let was_in_party = self.in_party();
        if was_in_party {
            let pre_pos = self.live_position_ms_for_tracker();
            self.finalize_play(PlayExitReason::NonSkipExit, pre_pos, false);
        }
        self.clear_party_end_wait();
        let _ = self.pending_party_user_skip.try_set_value(None);
        social::reset_host_only_notice();
        if was_in_party {
            // Before `party` is cleared: outside a room, pausing saves the queue as the user's own.
            self.pause_internal(false, false);
            bridge::engine_stop_and_clear();
        }
        let _ = self
            .party_sync
            .try_set_value(PartyClientState::new(self.current_user_id()));
        self.party.set(None);
        self.party_local_hold.set(false);
        self.party_play_prompt.set(None);
        let _ = self.party_momentary_rate.try_set_value(None);
        let _ = self.resume_on_online.try_set_value(false);
        let _ = self.consecutive_auto_failures.try_set_value(0);
        if was_in_party {
            self.playback.set(None);
            self.load_state.set(MusicLoadState::Idle);
            if let Some(saved) = self
                .saved_personal_queue
                .try_update_value(Option::take)
                .flatten()
            {
                let has_items = !saved.queue.items.is_empty();
                let _ = self.original_order.try_set_value(saved.original_order);
                self.queue.set(saved.queue);
                self.position_ms.set(saved.position_ms);
                self.duration_ms.set(saved.duration_ms);
                self.queue_ended.set(saved.queue_ended);
                if !has_items {
                    self.mode.set(MusicPlayerMode::Off);
                }
            }
            if self.queue_has_unsaved_edits() {
                self.schedule_queue_save(false);
            }
            self.sync_engine_audio_prefs();
        }
    }

    /// Applies an authoritative Listen Together room snapshot through the single room engine
    /// with its exact [`SnapshotSource`].
    ///
    /// Preserves the user's personal queue on join and calibrates clock offset / revision rules
    /// according to `source` (so HTTP rejoin replies with an equal revision are never dropped).
    pub fn apply_party_snapshot(&self, r: MusicPartyRoom, source: SnapshotSource) {
        let was_in_party = self.in_party();
        if !was_in_party {
            let pre_pos = self.live_position_ms_for_tracker();
            self.finalize_play(PlayExitReason::NonSkipExit, pre_pos, false);
            let snapshot = SavedPersonalQueue {
                queue: self.queue.get_untracked(),
                original_order: self.original_order.try_get_value().unwrap_or_default(),
                position_ms: self.position_ms.get_untracked(),
                duration_ms: self.duration_ms.get_untracked(),
                queue_ended: self.queue_ended.get_untracked(),
            };
            let _ = self.saved_personal_queue.try_set_value(Some(snapshot));
            let _ = self.queue_save_timer.try_set_value(None);
            self.clear_preload();
        }

        let uid = self.current_user_id();
        let local_view = self.local_party_view();
        let transition = self.party_sync.try_update_value(|ps| {
            ps.set_local_user_id(uid);
            ps.apply_snapshot(r.clone(), source, now_ms() as i64, local_view)
        });

        match transition {
            Some(PartyTransition::Applied {
                room: applied_room,
                effects,
                notices,
                ..
            }) => {
                // While waiting at the end of a finished entry for the room to advance, ignore
                // `SetPlaying(true)` and `SeekMs` for that same entry (calling `play()` on an
                // ended `<audio>` element would restart it from 0) unless the room moved to a
                // different entry, paused (last song finished), or seeked clearly before the end.
                let waiting_snap = self.party_ended_wait.try_get_value().flatten();
                let room_entry = applied_room.queue.get(applied_room.current_index as usize);
                let room_entry_id = room_entry.map(|e| e.entry_id.as_str());
                let listed_dur_ms = room_entry.and_then(|e| e.track.duration_ms).unwrap_or(0);
                let expected_ms = social::expected_position_ms(
                    &applied_room,
                    now_ms() as i64,
                    self.party_clock_offset_ms(),
                );
                let keep_end_wait = audio::should_keep_party_end_wait(
                    waiting_snap.as_ref().map(|(eid, _)| eid.as_str()),
                    waiting_snap.as_ref().map(|(_, ms)| *ms).unwrap_or(0),
                    room_entry_id,
                    applied_room.is_paused,
                    expected_ms,
                    listed_dur_ms,
                );
                if !keep_end_wait && waiting_snap.is_some() {
                    self.clear_party_end_wait();
                    if applied_room.is_paused {
                        self.buffering.set(false);
                        self.wants_to_play.set(false);
                    }
                }
                let filtered_effects: Vec<PartyEffect> = if keep_end_wait {
                    effects
                        .into_iter()
                        .filter(|ef| {
                            !matches!(ef, PartyEffect::SetPlaying(true) | PartyEffect::SeekMs(_))
                        })
                        .collect()
                } else {
                    effects
                };
                self.party.set(Some(applied_room));
                self.sync_engine_audio_prefs();
                self.execute_party_effects(filtered_effects);
                self.emit_party_notices(notices);
            }
            Some(PartyTransition::Exited {
                effects, notices, ..
            }) => {
                self.execute_party_effects(effects);
                self.emit_party_notices(notices);
            }
            Some(PartyTransition::IgnoredStale | PartyTransition::IgnoredDuplicate) => {}
            None => {
                self.party.set(Some(r));
                self.sync_engine_audio_prefs();
            }
        }
    }

    /// Updates Listen Together room state through Together's pure sync state machine,
    /// preserving the user's personal queue on join and restoring it paused on leave
    pub fn apply_party_state(&self, room: Option<MusicPartyRoom>) {
        match room {
            Some(r) => self.apply_party_snapshot(r, SnapshotSource::WebSocket),
            None => self.leave_party_locally(),
        }
    }

    /// The room sends songs without anyone's favorites and ratings; what this person's queue
    /// already knows about a song stays with it.
    fn keep_own_track_states(&self, items: &mut [MusicQueueEntry]) {
        self.queue
            .with_untracked(|q| carry_own_track_states(&q.items, items));
    }

    /// Asks whether this person has the current song of the room as a favorite.
    fn load_own_track_state(&self) {
        let Some(track_ref) = self.current_track().map(|t| t.track_ref) else {
            return;
        };
        let start_gen = self.session_generation.try_get_value();
        let this = *self;
        spawn_local(async move {
            let url = format!("/api/hub/music/tracks/{}", encode_uri_component(&track_ref));
            let Ok(track) = api_get::<MusicTrack>(&url).await else {
                return;
            };
            if !this.is_same_session(start_gen) || this.favorite_busy.get_untracked() {
                return;
            }
            this.queue.update(|q| {
                for entry in &mut q.items {
                    if entry.track.track_ref == track_ref {
                        let unavailable = entry.track.state.unavailable;
                        entry.track.state = track.state.clone();
                        entry.track.state.unavailable = unavailable;
                    }
                }
            });
        });
    }

    /// Synchronizes local deck playback to Listen Together room state.
    ///
    /// Applies the momentary `rate` without modifying the user-visible `playback_rate` signal,
    /// never persists the room queue to the server, never takes playback away from another active
    /// player, and respects `party_local_hold`.
    pub fn sync_party_playback(
        &self,
        items: Vec<MusicQueueEntry>,
        current: Option<u32>,
        start_position_ms: u64,
        autoplay: bool,
        rate: f64,
    ) {
        let clamped_current = current.and_then(|idx| {
            if items.is_empty() {
                None
            } else {
                Some(idx.min((items.len() - 1) as u32))
            }
        });
        let has_items = !items.is_empty();
        let prev_entry = self.current_entry();
        let prev_entry_id = prev_entry.as_ref().map(|e| e.entry_id.clone());
        let prev_track_ref = prev_entry.as_ref().map(|e| e.track.track_ref.clone());
        let next_entry_id = clamped_current
            .and_then(|c| items.get(c as usize))
            .map(|e| e.entry_id.clone());
        let next_track_ref = clamped_current
            .and_then(|c| items.get(c as usize))
            .map(|e| e.track.track_ref.clone());
        let same_entry = prev_entry_id.is_some()
            && prev_entry_id == next_entry_id
            && prev_track_ref == next_track_ref;
        let pre_pos = self.live_position_ms_for_tracker();
        if prev_entry_id.is_some() && !same_entry {
            let reason = self.party_switch_exit_reason(
                prev_entry_id.as_deref().unwrap_or(""),
                prev_track_ref.as_deref(),
                next_track_ref.as_deref(),
            );
            self.finalize_play(reason, pre_pos, false);
        }

        let mut items = items;
        self.keep_own_track_states(&mut items);
        let mut next_q = self.queue.get_untracked();
        next_q.items = items;
        next_q.current = clamped_current;
        next_q.position_ms = start_position_ms;
        next_q.autoplay = false;
        // A held or paused guest does not load the new song, so its length has to come from the
        // room; otherwise the bar keeps the length of the song before.
        let next_duration_ms = next_q
            .current
            .and_then(|c| next_q.items.get(c as usize))
            .and_then(|e| e.track.duration_ms)
            .unwrap_or(0);
        self.queue.set(next_q);
        if !same_entry {
            self.duration_ms.set(next_duration_ms);
            self.load_own_track_state();
        }

        if has_items && self.mode.get_untracked() == MusicPlayerMode::Off {
            self.mode.set(MusicPlayerMode::Mini);
        }

        let effective_rate = audio::clamp_playback_rate(rate);
        let _ = self
            .play_tracker
            .try_update_value(|t| t.on_rate_change(pre_pos, effective_rate, now_ms()));
        let _ = self
            .party_momentary_rate
            .try_set_value(Some(effective_rate));
        bridge::engine_set_playback_rate(effective_rate);

        // Never take playback from another active player (YouTube or Jellyfin).
        let other_player_active = playback_arbiter().is_other_player_audible(PlayerSource::Music);
        if other_player_active {
            self.party_local_hold.set(true);
        }

        if self.party_local_hold.get_untracked() {
            self.position_ms.set(start_position_ms);
            if self.playing.get_untracked() || self.wants_to_play.get_untracked() {
                self.pause_internal(false, false);
            }
            return;
        }

        if !autoplay {
            self.position_ms.set(start_position_ms);
            if self.playing.get_untracked() || self.wants_to_play.get_untracked() {
                self.pause_internal(false, false);
            }
            if same_entry
                && bridge::engine_has_loaded_track(next_track_ref.as_deref().unwrap_or(""))
            {
                let _ = self
                    .play_tracker
                    .try_update_value(|t| t.on_seek(pre_pos, start_position_ms, now_ms()));
                bridge::engine_seek(start_position_ms as f64 / 1000.0);
            }
            return;
        }

        let already_loaded = next_track_ref
            .as_deref()
            .is_some_and(bridge::engine_has_loaded_track)
            && bridge::engine_active_entry_id() == next_entry_id;
        if same_entry && already_loaded {
            let local_pos = self.position_ms.get_untracked();
            if local_pos.abs_diff(start_position_ms) > 1_500 {
                let _ = self
                    .play_tracker
                    .try_update_value(|t| t.on_seek(pre_pos, start_position_ms, now_ms()));
                bridge::engine_seek(start_position_ms as f64 / 1000.0);
                self.position_ms.set(start_position_ms);
            }
            if !self.playing.get_untracked() {
                self.wants_to_play.set(true);
                if let Some(track) = self.current_track() {
                    let lease = self.ensure_playback_lease();
                    self.install_media_session_for_track(&track, lease);
                }
                bridge::engine_play();
            }
        } else if clamped_current.is_some() {
            self.position_ms.set(start_position_ms);
            self.load_current_track_at(true, start_position_ms, false);
        }
    }

    pub fn open_now_playing(&self) {
        if self.current_track().is_some() {
            self.now_playing_open.set(true);
            self.mode.set(MusicPlayerMode::Full);
        }
    }

    pub fn open_add_to_playlist(&self, tracks: Vec<MusicTrack>) {
        if !tracks.is_empty() {
            self.add_to_playlist.set(Some(tracks));
        }
    }

    pub fn close_now_playing(&self) {
        self.now_playing_open.set(false);
        if self.current_track().is_some() {
            self.mode.set(MusicPlayerMode::Mini);
        } else {
            self.mode.set(MusicPlayerMode::Off);
        }
    }

    pub fn close_player(&self) {
        let pre_pos = self.live_position_ms_for_tracker();
        self.finalize_play(PlayExitReason::NonSkipExit, pre_pos, false);
        // Closing the player while in a Listen Together room leaves the room
        // and notifies the server so subsequent room updates never restart audio.
        if self.in_party() {
            social::leave_party(*self);
        }
        let _ = self.fetch_seq.try_update_value(|s| *s = s.wrapping_add(1));
        self.play_canceler.with_value(RequestCanceler::abort);
        self.preload_canceler.with_value(RequestCanceler::abort);
        self.cancel_skip_debounce();
        self.cancel_stall_watchdog();
        self.clear_party_end_wait();
        let _ = self.pending_party_user_skip.try_set_value(None);
        let _ = self.resume_on_online.try_set_value(false);
        let _ = self.consecutive_auto_failures.try_set_value(0);
        let _ = self
            .current_load_origin
            .try_set_value(MusicLoadOrigin::UserInitiated);
        bridge::engine_stop_and_clear();
        self.release_media_session();
        let _ = self.play_tracker.try_update_value(PlayTracker::clear);
        self.clear_preload();
        self.playing.set(false);
        self.wants_to_play.set(false);
        self.buffering.set(false);
        self.queue_ended.set(false);
        self.autoplay_blocked.set(false);
        self.position_ms.set(0);
        self.duration_ms.set(0);
        self.queue.update(|q| {
            q.current = None;
            q.position_ms = 0;
        });
        self.sleep_timer.set(MusicSleepTimer::Off);
        self.sleep_remaining_secs.set(None);
        self.playback.set(None);
        self.load_state.set(MusicLoadState::Idle);
        self.now_playing_open.set(false);
        self.queue_drawer_open.set(false);
        self.lyrics_open.set(false);
        self.mode.set(MusicPlayerMode::Off);
        self.refresh_engine_metrics();
    }

    /// Full session teardown for sign-out, session expiry, and live access revocation:
    /// stops audio, clears `src`, releases the Media Session lease, removes `mchub.music.*`
    /// storage keys, discards personal and party queues, and resets every signal.
    pub fn teardown(&self) {
        // Flush any uncommitted preference edit and final play report while the session cookie is
        // still valid (sign-out runs teardown synchronously right before POST /api/hub/auth/logout).
        self.flush_pending_prefs(true);
        let pre_pos = self.live_position_ms_for_tracker();
        self.finalize_play(PlayExitReason::NonSkipExit, pre_pos, true);
        self.discard_session();
    }

    /// Teardown when the browser is already signed in as somebody else: nothing of the previous
    /// user may be sent, because it would be stored for the new one.
    pub fn teardown_without_saving(&self) {
        let _ = self.prefs_save_timer.try_set_value(None);
        let _ = self.queue_save_timer.try_set_value(None);
        let _ = self.prefs_sync.try_set_value(PrefsSyncTracker::default());
        let _ = self.play_tracker.try_update_value(PlayTracker::clear);
        self.discard_session();
    }

    fn discard_session(&self) {
        // Invalidate any pending final play-report retry from this session.
        let _ = self
            .session_generation
            .try_update_value(|g| *g = g.wrapping_add(1));
        // Sign-out / expiry / revocation: clear party locally without firing a leave HTTP call
        // (the server removes the user from all rooms on sign-out and revocation).
        if self.in_party() {
            self.leave_party_locally();
        }
        self.close_player();
        bridge::clear_music_storage_keys();
        let _ = self.queue.try_set(MusicQueueState::default());
        let _ = self.original_order.try_set_value(Vec::new());
        let _ = self.saved_personal_queue.try_set_value(None);
        let _ = self.party_momentary_rate.try_set_value(None);
        let _ = self.prefs.try_set(MusicPrefsEnvelope::default());
        let _ = self.prefs_sync.try_set_value(PrefsSyncTracker::default());
        let _ = self.prefs_save_timer.try_set_value(None);
        let _ = self.queue_save_timer.try_set_value(None);
        let _ = self.prefs_loaded.try_set(false);
        let _ = self.playback_rate.try_set(1.0);
        let _ = self.volume.try_set(1.0);
        let _ = self.muted.try_set(false);
        let _ = self.sleep_timer.try_set(MusicSleepTimer::Off);
        let _ = self.sleep_remaining_secs.try_set(None);
        let _ = self.party.try_set(None);
        let _ = self.party_local_hold.try_set(false);
        let _ = self.party_play_prompt.try_set(None);
        let _ = self.party_sync.try_set_value(PartyClientState::default());
        social::reset_host_only_notice();
        let _ = self.credits_track.try_set(None);
        let _ = self.add_to_playlist.try_set(None);
        let _ = self.audio_settings_open.try_set(false);
        let _ = self.still_listening.try_set(false);
        let _ = self.still_listening_song_over.try_set_value(false);
        let _ = self.favorite_busy.try_set(false);
        let _ = self.autoplay_loading.try_set(false);
        let _ = self.autoplay_blocked.try_set(false);
        let _ = self.open_track_menu.try_set(None);
        let _ = self.remote_handoff.try_set(None);
        let _ = self.hydrating.try_set_value(false);
        let _ = self.autoplay_fetching.try_set_value(false);
        let _ = self.autoplay_advance.try_set_value(None);
        let _ = self.autoplay_cursor.try_set_value(None);
        let _ = self.reextract_attempts.try_set_value((String::new(), 0));
        let _ = self.stall_anchor_ms.try_set_value(0);
        let _ = self.stall_retries.try_set_value(0);
        let _ = self.last_skip_ms.try_set_value(None);
        let _ = self.next_entry_seq.try_set_value(0);
        let _ = self.server_queue_revision.try_set_value(0);
        let _ = self.queue_edit_seq.try_set_value(0);
        let _ = self.queue_saved_seq.try_set_value(0);
        let _ = self.queue_saved_position_ms.try_set_value(0);
        self.sync_engine_audio_prefs();
    }

    // -- WebSocket & remote device sync -------------------------------------------------------

    pub fn handle_ws_event(&self, ev: &WsServerEvent) {
        match ev {
            WsServerEvent::MusicStatusUpdated { music } => {
                if !music.allowed {
                    self.teardown();
                    if let Some(app) = self.app {
                        if app.route.try_get_untracked() == Some(crate::Route::Music) {
                            app.navigate("/");
                            app.show_toast("warn", "Music access was disabled for your account.");
                        }
                    }
                } else {
                    self.ensure_hydrated();
                }
            }
            WsServerEvent::MusicLibraryChanged { revision } => {
                let _ = self.library_revision.try_set(*revision);
            }
            WsServerEvent::MusicPlaylistChanged {
                playlist_id,
                revision,
            } => {
                let _ = self
                    .playlist_revision
                    .try_set(Some((playlist_id.clone(), *revision)));
            }
            WsServerEvent::MusicPrefsSynced {
                revision,
                prefs_json,
            } => {
                if let Ok(parsed) = serde_json::from_str::<MusicPrefs>(prefs_json) {
                    let env = MusicPrefsEnvelope {
                        prefs: parsed,
                        revision: *revision,
                        updated_at: None,
                    };
                    let decision = self
                        .prefs_sync
                        .try_update_value(|sync| sync.on_ws_synced(env))
                        .unwrap_or(PrefsSyncDecision::IgnoreForUi);
                    self.apply_prefs_sync_decision(decision, None);
                }
            }
            WsServerEvent::MusicQueueChanged { revision, .. } => {
                let known = self.server_queue_revision.try_get_value().unwrap_or(0);
                if should_pull_queue_revision(*revision, known, self.is_queue_idle()) {
                    self.pull_queue_from_other_device();
                }
            }
            WsServerEvent::MusicPartyUpdated {
                code,
                revision,
                room_json,
            } => {
                if let Ok(room) = serde_json::from_str::<MusicPartyRoom>(room_json) {
                    let matches_current = self.party.with_untracked(|p| {
                        p.as_ref()
                            .is_some_and(|cur| cur.code == *code && *revision >= cur.revision)
                    });
                    if matches_current {
                        self.apply_party_state(Some(room));
                    }
                }
            }
            WsServerEvent::MusicActivityChanged => {
                let _ = self
                    .activity_revision
                    .try_update(|v| *v = v.wrapping_add(1));
            }
            _ => {}
        }
    }

    /// True while this device neither plays nor has queue changes of its own to save.
    fn is_queue_idle(&self) -> bool {
        !self.is_playing_locally()
            && !self.wants_to_play.get_untracked()
            && !self.in_party()
            && !self.queue_has_unsaved_edits()
    }

    /// Loads the queue saved by another device, paused, and offers to continue there. Does nothing
    /// when this device is in use by the time the reply arrives.
    fn pull_queue_from_other_device(&self) {
        if !self.is_queue_idle() {
            return;
        }
        let start_gen = self.session_generation.try_get_value();
        let this = *self;
        spawn_local(async move {
            let reply = api_get::<MusicQueueState>("/api/hub/music/queue").await;
            if !this.is_same_session(start_gen) || !this.is_queue_idle() {
                return;
            }
            let Ok(saved) = reply else {
                return;
            };
            let known = this.server_queue_revision.try_get_value().unwrap_or(0);
            if saved.revision <= known {
                return;
            }
            let from_other_device = saved.updated_by_device_id != this.local_device_id();
            let summary = from_other_device
                .then(|| {
                    saved
                        .current
                        .and_then(|i| saved.items.get(i as usize))
                        .map(|e| {
                            let artists = e.track.artist_display();
                            if artists.is_empty() {
                                e.track.title.clone()
                            } else {
                                format!("{} by {artists}", e.track.title)
                            }
                        })
                })
                .flatten();
            this.apply_restored_queue_paused(saved);
            if let Some(summary) = summary {
                if this.remote_handoff.with_untracked(Option::is_none) {
                    this.remote_handoff.set(Some(MusicRemoteHandoff {
                        path: "/music".to_string(),
                        device_label: "Another device".to_string(),
                        summary: format!("Continue listening: {summary}"),
                    }));
                }
            }
        });
    }

    /// Catches up after the live connection was lost: settings and the queue may have changed on
    /// another device meanwhile.
    pub(crate) fn resync_after_reconnect(&self) {
        if !self.prefs_loaded.get_untracked() {
            self.ensure_hydrated();
            return;
        }
        let start_gen = self.session_generation.try_get_value();
        let this = *self;
        spawn_local(async move {
            let Ok(env) = api_get::<MusicPrefsEnvelope>("/api/hub/music/prefs").await else {
                return;
            };
            if !this.is_same_session(start_gen) {
                return;
            }
            let decision = this
                .prefs_sync
                .try_update_value(|sync| sync.on_ws_synced(env))
                .unwrap_or(PrefsSyncDecision::IgnoreForUi);
            this.apply_prefs_sync_decision(decision, None);
        });
        if self.queue_has_unsaved_edits() {
            self.schedule_queue_save(false);
        } else {
            self.pull_queue_from_other_device();
        }
    }

    pub fn handle_remote_music_path(&self, remote_path: &str, device_label: &str) {
        let path = remote_path.trim();
        if path.is_empty() || !crate::music::is_music_path(path) {
            return;
        }
        let _ = self.remote_handoff.try_set(Some(MusicRemoteHandoff {
            path: path.to_string(),
            device_label: device_label.to_string(),
            summary: "Continue listening to Music".to_string(),
        }));
    }

    /// Accepts a "Continue here" offer from another device: navigates and loads the synced queue
    /// at its saved position WITHOUT auto-playing.
    pub fn accept_remote_handoff(&self) {
        let Some(handoff) = self.remote_handoff.get_untracked() else {
            return;
        };
        self.remote_handoff.set(None);
        if let Some(app) = self.app {
            if !handoff.path.is_empty() {
                app.navigate(&handoff.path);
            }
        }
        let this = *self;
        let started_seq = self.fetch_seq.try_get_value();
        spawn_local(async move {
            let reply = api_get::<MusicQueueState>("/api/hub/music/queue").await;
            // Another song or a room started while the queue was loading: keep that.
            if !this.alive() || this.in_party() || this.fetch_seq.try_get_value() != started_seq {
                return;
            }
            if let Ok(saved) = reply {
                if !saved.items.is_empty() {
                    this.silence();
                    let _ = this.queue_save_timer.try_set_value(None);
                    this.apply_restored_queue_paused(saved);
                }
            }
        });
    }

    pub fn dismiss_remote_handoff(&self) {
        let _ = self.remote_handoff.try_set(None);
    }

    // -- JS dual-deck engine & lifecycle event hooks (called by `<MusicPlayerHost/>`) ----------

    fn event_matches_current_entry(&self, entry_id: &str) -> bool {
        let cur = self.current_entry().map(|e| e.entry_id);
        audio::is_event_for_current_entry(entry_id, cur.as_deref())
    }

    pub(crate) fn on_engine_play(&self, entry_id: String) {
        if !self.event_matches_current_entry(&entry_id) {
            return;
        }
        self.autoplay_blocked.set(false);
        self.playing.set(true);
        self.buffering.set(false);
        self.queue_ended.set(false);
        if let Some(lease) = self
            .playback_lease
            .try_with_value(|slot| slot.clone().filter(MediaSessionLease::is_current))
            .flatten()
        {
            if let Some(track) = self.current_track() {
                self.install_media_session_for_track(&track, lease);
            }
        }
        self.media_session.with_value(|slot| {
            if let Some(ms) = slot.as_ref() {
                ms.set_playback_state("playing");
            }
        });
        self.refresh_engine_metrics();
    }

    pub(crate) fn on_engine_playing(&self, entry_id: String) {
        if !self.event_matches_current_entry(&entry_id) {
            return;
        }
        self.playing.set(true);
        self.buffering.set(false);
        self.autoplay_blocked.set(false);
        self.cancel_stall_watchdog();
        let _ = self.stall_retries.try_set_value(0);
        let _ = self.consecutive_auto_failures.try_set_value(0);
        let _ = self.resume_on_online.try_set_value(false);
        let live_pos = self.live_position_ms_for_tracker();
        let rate = self.effective_engine_rate();
        let _ = self
            .play_tracker
            .try_update_value(|t| t.on_playing(live_pos, rate, now_ms()));
        self.media_session.with_value(|slot| {
            if let Some(ms) = slot.as_ref() {
                ms.set_playback_state("playing");
            }
        });
        self.refresh_engine_metrics();
    }

    pub(crate) fn on_engine_pause(&self, entry_id: String, is_external: bool) {
        if !self.event_matches_current_entry(&entry_id) {
            return;
        }
        self.pause_play_tracker();
        self.playing.set(false);
        self.cancel_stall_watchdog();
        let is_loading = matches!(self.load_state.get_untracked(), MusicLoadState::Loading);
        if audio::should_clear_wants_on_pause(is_external, is_loading) {
            self.wants_to_play.set(false);
            self.buffering.set(false);
            let _ = self.resume_on_online.try_set_value(false);
            if self.in_party() {
                self.party_local_hold.set(true);
            }
            let pos = self.position_ms.get_untracked();
            self.queue.update(|q| q.position_ms = pos);
            self.schedule_queue_save(false);
        }
        self.media_session.with_value(|slot| {
            if let Some(ms) = slot.as_ref() {
                ms.set_playback_state("paused");
            }
        });
        self.refresh_engine_metrics();
    }

    pub(crate) fn on_engine_waiting(&self, entry_id: String) {
        if !self.event_matches_current_entry(&entry_id) {
            return;
        }
        self.pause_play_tracker();
        self.buffering.set(true);
        if !self.wants_to_play.get_untracked() || self.offline.get_untracked() {
            return;
        }
        self.arm_stall_watchdog();
    }

    pub(crate) fn on_engine_autoplay_blocked(&self, entry_id: String) {
        if !self.event_matches_current_entry(&entry_id) {
            return;
        }
        self.pause_play_tracker();
        self.playing.set(false);
        self.wants_to_play.set(false);
        self.buffering.set(false);
        self.autoplay_blocked.set(true);
        let _ = self.resume_on_online.try_set_value(false);
        self.media_session.with_value(|slot| {
            if let Some(ms) = slot.as_ref() {
                ms.set_playback_state("paused");
            }
        });
        if let Some(app) = self.app {
            app.show_toast(
                "warn",
                "Your browser blocked the sound. Press Play to start.",
            );
        }
    }

    pub(crate) fn on_engine_time_update(
        &self,
        entry_id: String,
        current_secs: f64,
        duration_secs: f64,
    ) {
        if !self.event_matches_current_entry(&entry_id) {
            return;
        }
        let mut pos_ms = self.position_ms.get_untracked();
        let mut dur_ms = self.duration_ms.get_untracked();

        if current_secs.is_finite() && current_secs >= 0.0 {
            pos_ms = (current_secs * 1000.0).round() as u64;
            self.position_ms.set(pos_ms);
            if pos_ms != self.stall_anchor_ms.try_get_value().unwrap_or(0) {
                let _ = self.stall_anchor_ms.try_set_value(pos_ms);
                self.cancel_stall_watchdog();
            }
        }
        if duration_secs.is_finite() && duration_secs > 0.0 {
            dur_ms = (duration_secs * 1000.0).round() as u64;
            if self.duration_ms.get_untracked() != dur_ms {
                self.duration_ms.set(dur_ms);
            }
            let now = now_ms();
            let last_sync = self.last_ms_pos_sync_ms.try_get_value().unwrap_or(0.0);
            if now - last_sync >= MEDIA_SESSION_POS_INTERVAL_MS {
                let _ = self.last_ms_pos_sync_ms.try_set_value(now);
                let rate = self.effective_engine_rate();
                self.media_session.with_value(|slot| {
                    if let Some(ms) = slot.as_ref() {
                        ms.update_position(
                            duration_secs,
                            rate,
                            current_secs.clamp(0.0, duration_secs),
                        );
                    }
                });
            }
        }

        // Play-count threshold check (once at 30 s or 50 %, whichever is first).
        let is_playing = self.playing.get_untracked();
        let is_actively_playing = is_playing && !self.buffering.get_untracked();
        let rate = self.effective_engine_rate();
        let now = now_ms();
        let maybe_report = self
            .play_tracker
            .try_update_value(|t| t.on_time_update(pos_ms, dur_ms, is_actively_playing, rate, now))
            .flatten();
        if let Some(req) = maybe_report {
            self.submit_play_report(req, false);
        }

        // Periodic Listen Together drift check (~1 s cadence) while in a room.
        if is_playing && self.in_party() && !self.party_local_hold.get_untracked() {
            let now = now_ms();
            let last_tick = self.last_party_tick_ms.try_get_value().unwrap_or(0.0);
            if now - last_tick >= 1_000.0 {
                let _ = self.last_party_tick_ms.try_set_value(now);
                let view = self.local_party_view();
                let cur_rate = self.effective_engine_rate();
                let effects = self
                    .party_sync
                    .try_update_value(|ps| ps.on_tick(now as i64, view, cur_rate))
                    .unwrap_or_default();
                if !effects.is_empty() {
                    self.execute_party_effects(effects);
                }
            }
        }

        // Early autoplay prefetch (~10 s into the last song) + late audio
        // preload check (last 20 s + crossfade only).
        if is_playing {
            self.maybe_prefetch_autoplay(pos_ms, dur_ms);
            self.maybe_preload_next_track(pos_ms, dur_ms);
        }
    }

    /// Called by the JS bridge when equal-power crossfade, gapless handover, or iOS single-element
    /// `ended` swap transitions directly into the preloaded next track.
    pub(crate) fn on_engine_deck_transition(
        &self,
        next_entry_id: String,
        next_track_ref: String,
        _kind: String,
    ) {
        if self.in_party() {
            return;
        }
        let target_in_queue = self
            .queue
            .with_untracked(|q| q.items.iter().any(|e| e.entry_id == next_entry_id));
        if !target_in_queue {
            bridge::engine_pause();
            return;
        }
        let out_pos = bridge::engine_last_transition_out_ms()
            .unwrap_or_else(|| self.position_ms.get_untracked());
        self.finalize_play(PlayExitReason::NaturalEnd, out_pos, false);

        // Advance queue cursor to the incoming preloaded entry.
        let mut advanced_idx: Option<usize> = None;
        self.queue.update(|q| {
            let found = q
                .items
                .iter()
                .position(|e| e.entry_id == next_entry_id)
                .or_else(|| queue::next_index(q, false));
            if let Some(idx) = found {
                q.current = Some(idx as u32);
                q.position_ms = 0;
                q.revision = q.revision.saturating_add(1);
                advanced_idx = Some(idx);
            }
        });

        let _ = self
            .current_load_origin
            .try_set_value(MusicLoadOrigin::Automatic);
        self.position_ms.set(0);
        self.queue_ended.set(false);
        self.playing.set(true);
        self.buffering.set(false);
        let _ = self.preloaded_entry_id.try_set_value(None);
        let _ = self
            .preload_backoff
            .try_update_value(LookaheadBackoff::reset);
        let _ = self
            .autoplay_backoff
            .try_update_value(LookaheadBackoff::reset);

        let promoted = self
            .preloaded_playback
            .try_update_value(Option::take)
            .flatten()
            .filter(|(eid, pb)| eid == &next_entry_id || pb.track_ref == next_track_ref)
            .map(|(_, pb)| pb);

        if let Some(pb) = promoted {
            if pb.duration_ms > 0 {
                self.duration_ms.set(pb.duration_ms);
            }
            self.playback.set(Some(pb));
            self.load_state.set(MusicLoadState::Ready);
        } else if let Some(track) = self.current_track() {
            self.duration_ms.set(track.duration_ms.unwrap_or(0));
        }

        self.start_play_tracker_for_current(0);

        // Update Media Session metadata if we still own the active lease.
        if let Some(track) = self.current_track() {
            if let Some(lease) = self
                .playback_lease
                .try_with_value(|slot| slot.clone().filter(MediaSessionLease::is_current))
                .flatten()
            {
                self.install_media_session_for_track(&track, lease);
                self.media_session.with_value(|slot| {
                    if let Some(ms) = slot.as_ref() {
                        ms.set_playback_state("playing");
                    }
                });
            }
        }

        // Check 4-hour "still listening?" guard if we just entered an autoplay entry.
        if let Some(entry) = self.current_entry() {
            if queue::is_autoplay_source(&entry.source) {
                let last_act = self.last_interaction_ms.try_get_value().unwrap_or(0.0);
                if audio::is_still_listening_due(now_ms(), last_act) {
                    self.ask_still_listening(false);
                    if self.in_party() {
                        self.party_local_hold.set(true);
                    }
                    self.pause_internal(false, false);
                }
            }
        }

        self.schedule_queue_save(false);
        self.refresh_engine_metrics();
    }

    pub(crate) fn on_engine_ended(&self, entry_id: String) {
        if !self.event_matches_current_entry(&entry_id) {
            return;
        }
        let end_pos = self.live_position_ms_for_tracker();
        self.finalize_play(PlayExitReason::NaturalEnd, end_pos, false);

        let cur_idx = self.queue.with_untracked(|q| q.current.map(|c| c as usize));
        let next = self.queue.with_untracked(|q| queue::next_index(q, false));

        // Sleep timer: EndOfTrack / EndOfAlbum checks (always sets party_local_hold in a room).
        match self.sleep_timer.get_untracked() {
            MusicSleepTimer::EndOfTrack => {
                self.sleep_timer.set(MusicSleepTimer::Off);
                self.sleep_remaining_secs.set(None);
                if self.in_party() {
                    self.party_local_hold.set(true);
                }
                self.pause_internal(false, false);
                if let Some(app) = self.app {
                    app.show_toast("ok", "Sleep timer paused at end of song.");
                }
                return;
            }
            MusicSleepTimer::EndOfAlbum => {
                let boundary = cur_idx.is_none_or(|ci| {
                    self.queue
                        .with_untracked(|q| queue::is_end_of_album_boundary(q, ci, next))
                });
                if boundary {
                    self.sleep_timer.set(MusicSleepTimer::Off);
                    self.sleep_remaining_secs.set(None);
                    if self.in_party() {
                        self.party_local_hold.set(true);
                    }
                    self.pause_internal(false, false);
                    if let Some(app) = self.app {
                        app.show_toast("ok", "Sleep timer paused at end of album.");
                    }
                    return;
                }
            }
            _ => {}
        }

        // In a Listen Together room, a finished song never advances locally.
        // Send `TrackEnded` immediately and repeat every 3 s while the room stays on this entry.
        if self.in_party() {
            if let Some(entry) = self.current_entry() {
                let ended_ms = {
                    let p = self.position_ms.get_untracked();
                    if p > 0 {
                        p
                    } else {
                        self.duration_ms.get_untracked()
                    }
                };
                self.begin_party_track_ended_reporting(entry.entry_id, ended_ms);
            } else {
                self.playing.set(false);
                self.buffering.set(false);
            }
            return;
        }

        match next {
            Some(idx) => {
                let is_same = cur_idx == Some(idx);
                if is_same {
                    // Repeat One: restart the same track from 0 with a fresh play session.
                    self.position_ms.set(0);
                    self.queue.update(|q| q.position_ms = 0);
                    self.start_play_tracker_for_current(0);
                    if self.is_current_url_expiring() {
                        self.load_current_track_at(true, 0, true);
                    } else {
                        bridge::engine_seek(0.0);
                        bridge::engine_play();
                    }
                    return;
                }

                // Check 4-hour "still listening?" guard before entering an autoplay entry.
                let next_is_autoplay = self.queue.with_untracked(|q| {
                    q.items
                        .get(idx)
                        .is_some_and(|e| queue::is_autoplay_source(&e.source))
                });
                if next_is_autoplay {
                    let last_act = self.last_interaction_ms.try_get_value().unwrap_or(0.0);
                    if audio::is_still_listening_due(now_ms(), last_act) {
                        self.ask_still_listening(true);
                        if self.in_party() {
                            self.party_local_hold.set(true);
                        }
                        self.pause_internal(false, false);
                        return;
                    }
                }

                self.queue.update(|q| {
                    q.current = Some(idx as u32);
                    q.position_ms = 0;
                    q.revision = q.revision.saturating_add(1);
                });
                self.clear_preload();
                self.load_current_track_with_origin(true, 0, false, MusicLoadOrigin::Automatic);
                self.schedule_queue_save(false);
            }
            None => {
                let autoplay_on = self
                    .queue
                    .with_untracked(|q| q.autoplay && q.repeat == MusicRepeatMode::Off);
                if autoplay_on && !self.in_party() {
                    let last_act = self.last_interaction_ms.try_get_value().unwrap_or(0.0);
                    if audio::is_still_listening_due(now_ms(), last_act) {
                        self.ask_still_listening(true);
                        self.pause_internal(false, false);
                        return;
                    }
                    self.fetch_autoplay_and_advance(true, MusicLoadOrigin::Automatic);
                } else {
                    self.queue_ended.set(true);
                    self.playing.set(false);
                    self.wants_to_play.set(false);
                    self.buffering.set(false);
                    self.media_session.with_value(|slot| {
                        if let Some(ms) = slot.as_ref() {
                            ms.set_playback_state("paused");
                        }
                    });
                    self.schedule_queue_save(true);
                }
            }
        }
    }

    pub(crate) fn on_engine_error(&self, entry_id: String, code: u32, detail: String) {
        if !self.event_matches_current_entry(&entry_id) {
            return;
        }
        self.pause_play_tracker();
        self.cancel_stall_watchdog();
        if self
            .load_state
            .with_untracked(|s| matches!(s, MusicLoadState::Idle))
        {
            return;
        }
        let wanted = self.wants_to_play.get_untracked() || self.playing.get_untracked();
        if !is_browser_online() {
            if wanted && !self.party_local_hold.get_untracked() {
                let _ = self.resume_on_online.try_set_value(true);
            }
            bridge::engine_pause();
            self.offline.set(true);
            self.playing.set(false);
            self.wants_to_play.set(false);
            self.buffering.set(false);
            self.load_state.set(MusicLoadState::Failed(
                "You appear to be offline. Playback will resume when your connection returns."
                    .to_string(),
            ));
            return;
        }

        let stream_url = self
            .playback
            .with_untracked(|pb| pb.as_ref().map(|p| p.url.clone()))
            .unwrap_or_default();
        let resume_ms = self.position_ms.get_untracked();
        let origin = self.current_load_origin.try_get_value().unwrap_or_default();
        let seq = self.fetch_seq.try_get_value().unwrap_or(0);

        let this = *self;
        spawn_local(async move {
            let probe = bridge::probe_stream_status(&stream_url).await;
            if !this.alive()
                || this.fetch_seq.try_get_value() != Some(seq)
                || !this.event_matches_current_entry(&entry_id)
            {
                return;
            }
            if !is_browser_online() {
                if wanted && !this.party_local_hold.get_untracked() {
                    let _ = this.resume_on_online.try_set_value(true);
                }
                bridge::engine_pause();
                let _ = this.offline.try_set(true);
                let _ = this.playing.try_set(false);
                let _ = this.wants_to_play.try_set(false);
                let _ = this.buffering.try_set(false);
                let _ = this.load_state.try_set(MusicLoadState::Failed(
                    "You appear to be offline. Playback will resume when your connection returns."
                        .to_string(),
                ));
                return;
            }
            let status_num = probe.parse::<u16>().unwrap_or(0);
            let needs_reextract = audio::should_reextract_status(status_num, probe == "reextract")
                || this.is_current_url_expiring();
            let inconclusive = !needs_reextract && audio::is_probe_inconclusive(status_num);

            if (needs_reextract || inconclusive) && !entry_id.is_empty() {
                let attempts = this
                    .reextract_attempts
                    .try_update_value(|(last_eid, count)| {
                        if *last_eid == entry_id {
                            *count = count.saturating_add(1);
                        } else {
                            *last_eid = entry_id.clone();
                            *count = 1;
                        }
                        *count
                    })
                    .unwrap_or(MAX_REEXTRACT_PER_ENTRY + 1);
                let allowed = if inconclusive {
                    1
                } else {
                    MAX_REEXTRACT_PER_ENTRY
                };
                if attempts <= allowed {
                    this.load_current_track_with_origin(wanted, resume_ms, true, origin);
                    return;
                }
            }

            let friendly = if this.in_party() {
                "Could not play this song on your device. Waiting for the room.".to_string()
            } else if probe == "network" || code == 2 {
                "The connection was lost. Try again.".to_string()
            } else if status_num == 410 {
                "This song could not be loaded. Try again.".to_string()
            } else {
                // The browser's own wording ("MEDIA_ELEMENT_ERROR: Format error") says
                // nothing to a listener, so it only goes to the console.
                if !detail.trim().is_empty() {
                    leptos::logging::warn!("music: {entry_id} failed: {detail}");
                }
                "Cannot play this song".to_string()
            };
            this.handle_track_failure(&entry_id, origin, friendly);
        });
    }

    pub(crate) fn on_engine_wake_from_sleep(&self, wall_clock_jumped: bool) {
        self.tick_sleep_timer();
        if wall_clock_jumped
            && self.is_current_url_expiring()
            && (self.wants_to_play.get_untracked() || self.playing.get_untracked())
        {
            let resume_ms = self.position_ms.get_untracked();
            self.load_current_track_at(true, resume_ms, true);
        }
        // Re-sync Media Session after OS sleep/visibility return if we still own the lease.
        if let Some(track) = self.current_track() {
            if let Some(lease) = self
                .playback_lease
                .try_with_value(|slot| slot.clone().filter(MediaSessionLease::is_current))
                .flatten()
            {
                self.install_media_session_for_track(&track, lease);
                let state = if self.playing.get_untracked() {
                    "playing"
                } else {
                    "paused"
                };
                self.media_session.with_value(|slot| {
                    if let Some(ms) = slot.as_ref() {
                        ms.set_playback_state(state);
                    }
                });
            }
        }
    }

    pub(crate) fn on_network_offline(&self) {
        self.offline.set(true);
        self.cancel_stall_watchdog();
        if (self.wants_to_play.get_untracked() || self.playing.get_untracked())
            && !self.party_local_hold.get_untracked()
        {
            let _ = self.resume_on_online.try_set_value(true);
        }
    }

    pub(crate) fn on_network_online(&self) {
        self.offline.set(false);
        let wanted_when_offline = self
            .resume_on_online
            .try_update_value(|v| std::mem::replace(v, false))
            .unwrap_or(false);
        let other_player_active = playback_arbiter().is_other_player_audible(PlayerSource::Music);
        if !audio::should_resume_on_network_online(
            wanted_when_offline,
            self.wants_to_play.get_untracked(),
            self.current_track().is_some(),
            self.party_local_hold.get_untracked(),
            other_player_active,
        ) {
            return;
        }
        let resume_ms = audio::initial_resume_position_ms(
            self.position_ms.get_untracked(),
            self.duration_ms.get_untracked(),
        );
        let expiring = self.is_current_url_expiring();
        let entry_loaded = self.current_entry().is_some_and(|e| {
            bridge::engine_active_entry_id().as_deref() == Some(e.entry_id.as_str())
                && bridge::engine_has_loaded_track(&e.track.track_ref)
        });
        let failed = matches!(self.load_state.get_untracked(), MusicLoadState::Failed(_));
        if expiring || failed || !entry_loaded {
            let origin = self.current_load_origin.try_get_value().unwrap_or_default();
            self.load_current_track_with_origin(true, resume_ms, expiring, origin);
        } else {
            self.wants_to_play.set(true);
            if let Some(track) = self.current_track() {
                let lease = self.ensure_playback_lease();
                self.install_media_session_for_track(&track, lease);
            }
            bridge::engine_play();
        }
    }

    /// Flushes any pending play-count beacon, preference edit, and queue snapshot on `pagehide`
    /// or host unmount.
    pub(crate) fn flush_unload(&self) {
        self.flush_pending_prefs(true);
        self.flush_play_and_queue_unload(false);
    }

    /// Flushes any unconfirmed play-count beacon, debounced preference save (via normal async PUT so
    /// the reply still settles sync state if the tab returns), and queue snapshot when hidden.
    pub(crate) fn flush_hidden(&self) {
        self.flush_pending_prefs(false);
        self.flush_play_and_queue_unload(true);
    }

    fn flush_play_and_queue_unload(&self, hidden_only: bool) {
        let live_pos = self.live_position_ms_for_tracker();
        let now = now_ms();
        let maybe_beacon = self
            .play_tracker
            .try_update_value(|t| {
                if hidden_only {
                    t.on_hidden_beacon(live_pos, now)
                } else {
                    t.on_unload_beacon(live_pos, now)
                }
            })
            .flatten();
        if let Some(req) = maybe_beacon {
            if let Ok(json) = serde_json::to_string(&req) {
                bridge::send_music_beacon("/api/hub/music/plays", &json);
            }
        }
        if !self.may_send_queue() || self.queue.with_untracked(|q| q.items.is_empty()) {
            return;
        }
        let position_ms = self.position_ms.get_untracked();
        let revision = self.server_queue_revision.try_get_value().unwrap_or(0);
        if !self.queue_has_unsaved_edits() {
            // Only the position moved. A closing page may send no more than 64 KB, which a long
            // queue exceeds.
            if self.queue_differs_from_saved() {
                let body = serde_json::json!({ "revision": revision, "position_ms": position_ms });
                bridge::send_music_beacon("/api/hub/music/queue/position", &body.to_string());
                let _ = self.queue_saved_position_ms.try_set_value(position_ms);
            }
        } else if hidden_only {
            self.schedule_queue_save(true);
        } else {
            let mut q = self.queue.get_untracked();
            q.position_ms = position_ms;
            q.updated_by_device_id = self.local_device_id();
            q.revision = revision;
            self.write_local_queue_backup(&q, true);
            if let Ok(json) = serde_json::to_string(&q) {
                bridge::send_music_keepalive_put("/api/hub/music/queue", &json);
            }
        }
    }

    /// Notes a change to the personal queue that the server does not have yet.
    fn note_queue_edited(&self) {
        let _ = self
            .queue_edit_seq
            .try_update_value(|s| *s = s.wrapping_add(1));
    }

    fn note_queue_saved(&self, edit_seq: u64, position_ms: u64) {
        let _ = self.queue_saved_seq.try_set_value(edit_seq);
        let _ = self.queue_saved_position_ms.try_set_value(position_ms);
    }

    fn queue_has_unsaved_edits(&self) -> bool {
        self.queue_edit_seq.try_get_value() != self.queue_saved_seq.try_get_value()
    }

    /// True when the server lacks a change of the queue or the place within the song.
    fn queue_differs_from_saved(&self) -> bool {
        self.queue_has_unsaved_edits()
            || (self.queue.with_untracked(|q| !q.items.is_empty())
                && self.queue_saved_position_ms.try_get_value()
                    != Some(self.position_ms.get_untracked()))
    }

    // -- Internal playback pipeline -----------------------------------------------------------

    fn is_current_url_expiring(&self) -> bool {
        let expires_ms = self
            .playback
            .with_untracked(|pb| pb.as_ref().and_then(|p| iso_to_ms(&p.expires_at)));
        audio::is_playback_expiring(expires_ms, now_ms())
    }

    fn ensure_playback_lease(&self) -> MediaSessionLease {
        if let Some(existing) = self
            .playback_lease
            .try_with_value(|slot| slot.clone().filter(MediaSessionLease::is_current))
            .flatten()
        {
            return existing;
        }
        let lease = playback_arbiter().claim(PlayerSource::Music);
        let _ = self.playback_lease.try_set_value(Some(lease.clone()));
        lease
    }

    fn release_media_session(&self) {
        if let Some(ms) = self.media_session.try_update_value(Option::take).flatten() {
            ms.clear();
        }
        if let Some(lease) = self.playback_lease.try_update_value(Option::take).flatten() {
            lease.release_and_clear(bridge::clear_music_media_session);
        }
    }

    fn install_media_session_for_track(&self, track: &MusicTrack, lease: MediaSessionLease) {
        let this = *self;
        let album_title = track
            .album
            .as_ref()
            .map(|a| a.name.clone())
            .unwrap_or_default();
        let art_url = track
            .art
            .as_ref()
            .map(|a| a.url.clone())
            .unwrap_or_default();
        let art_thumb_url = track
            .art
            .as_ref()
            .and_then(|a| a.thumb_url.clone())
            .unwrap_or_default();
        let has_next = self
            .queue
            .with_untracked(|q| queue::next_index(q, true).is_some() || q.autoplay);
        let handlers = MusicMediaSessionHandlers {
            on_play: Box::new(move || this.play()),
            on_pause: Box::new(move || this.pause()),
            on_prev: Some(Box::new(move || this.prev())),
            on_next: has_next.then(|| Box::new(move || this.next()) as Box<dyn FnMut()>),
            on_seek_to: Box::new(move |secs| this.seek_ms((secs.max(0.0) * 1000.0).round() as u64)),
        };
        let session = MusicMediaSession::install(
            lease,
            &track.title,
            &track.artist_display(),
            &album_title,
            &art_url,
            &art_thumb_url,
            handlers,
        );
        let _ = self
            .media_session
            .try_update_value(|slot| slot.replace(session));
    }

    fn cancel_skip_debounce(&self) {
        let _ = self.skip_debounce_timer.try_set_value(None);
    }

    fn load_current_track_debounced_skip(&self) {
        let now = now_ms();
        let last = self.last_skip_ms.try_get_value().flatten();
        let delay = audio::skip_debounce_delay_ms(now, last);
        let _ = self.last_skip_ms.try_set_value(Some(now));

        // Always abort any in-flight `/play` fetch immediately when skipping.
        self.play_canceler.with_value(RequestCanceler::abort);
        self.cancel_skip_debounce();

        if delay == 0 {
            self.load_current_track_at(true, 0, false);
            return;
        }

        // Rapid skip detected (< 1.5 s since previous skip): show track metadata & loading state
        // immediately, wait `delay` ms for user to settle, then fetch once.
        let _ = self.fetch_seq.try_update_value(|s| *s = s.wrapping_add(1));
        let _ = self.consecutive_auto_failures.try_set_value(0);
        let _ = self.resume_on_online.try_set_value(false);
        self.wants_to_play.set(true);
        self.load_state.set(MusicLoadState::Loading);
        self.buffering.set(true);
        self.position_ms.set(0);
        if let Some(entry) = self.current_entry() {
            self.duration_ms.set(entry.track.duration_ms.unwrap_or(0));
            if audio::should_stop_active_deck_on_switch(
                bridge::engine_active_entry_id().as_deref(),
                &entry.entry_id,
                self.is_apple_mobile,
                is_document_hidden(),
            ) {
                bridge::engine_pause();
                self.playing.set(false);
            }
        }

        let this = *self;
        let timer = Timeout::new(delay, move || {
            if this.wants_to_play.get_untracked() {
                this.load_current_track_at(true, 0, false);
            }
        });
        let _ = self.skip_debounce_timer.try_set_value(Some(timer));
    }

    fn load_current_track_at(&self, autoplay: bool, start_pos_ms: u64, force_refresh: bool) {
        self.load_current_track_with_origin(
            autoplay,
            start_pos_ms,
            force_refresh,
            MusicLoadOrigin::UserInitiated,
        );
    }

    fn load_current_track_with_origin(
        &self,
        autoplay: bool,
        start_pos_ms: u64,
        force_refresh: bool,
        origin: MusicLoadOrigin,
    ) {
        let Some(entry) = self.current_entry() else {
            return;
        };
        let track = entry.track.clone();
        let entry_id = entry.entry_id.clone();

        let _ = self.current_load_origin.try_set_value(origin);
        if origin == MusicLoadOrigin::UserInitiated {
            let _ = self.consecutive_auto_failures.try_set_value(0);
            let _ = self.resume_on_online.try_set_value(false);
        }

        // Stop the outgoing deck immediately when switching to a different entry, except on Apple
        // mobile while the page is hidden (lock-screen Next, where silence can suspend the page).
        if audio::should_stop_active_deck_on_switch(
            bridge::engine_active_entry_id().as_deref(),
            &entry_id,
            self.is_apple_mobile,
            is_document_hidden(),
        ) {
            bridge::engine_pause();
            self.playing.set(false);
        }

        // Set explicit play intent BEFORE the async fetch.
        self.wants_to_play.set(autoplay);
        let lease = if autoplay {
            Some(self.ensure_playback_lease())
        } else {
            None
        };

        let seq = self
            .fetch_seq
            .try_update_value(|s| {
                *s = s.wrapping_add(1);
                *s
            })
            .unwrap_or(1);

        // If the requested track is already preloaded and not forced to refresh, reuse it cleanly!
        if !force_refresh {
            let preloaded_hit = self
                .preloaded_playback
                .try_update_value(|slot| {
                    if slot.as_ref().is_some_and(|(eid, pb)| {
                        eid == &entry_id && pb.track_ref == track.track_ref
                    }) {
                        slot.take().map(|(_, pb)| pb)
                    } else {
                        None
                    }
                })
                .flatten();
            if let Some(pb) = preloaded_hit {
                self.apply_loaded_playback(pb, track, entry_id, autoplay, start_pos_ms, lease);
                return;
            }
        }

        self.load_state.set(MusicLoadState::Loading);
        self.buffering.set(autoplay);
        // Preserve `start_pos_ms` instead of unconditionally resetting to 0!
        self.position_ms.set(start_pos_ms);
        self.duration_ms.set(track.duration_ms.unwrap_or(0));

        let this = *self;
        let canceler = self.play_canceler.try_get_value().unwrap_or_default();
        spawn_local(async move {
            let mut url = format!(
                "/api/hub/music/tracks/{}/play",
                encode_uri_component(&track.track_ref)
            );
            if force_refresh {
                url.push_str("?refresh=1");
            }
            let Some(result) = get_json_cancellable::<MusicPlayback>(&url, &canceler).await else {
                // Aborted by a newer skip or teardown.
                return;
            };
            if !this.alive()
                || this.fetch_seq.try_get_value() != Some(seq)
                || !this.event_matches_current_entry(&entry_id)
            {
                return;
            }
            match result {
                Ok(pb) => {
                    this.apply_loaded_playback(pb, track, entry_id, autoplay, start_pos_ms, lease);
                }
                Err(err) => {
                    // Always stop any outgoing deck (including iOS hidden lock-screen Next) on failure.
                    bridge::engine_pause();
                    let still_wanted = autoplay && this.wants_to_play.get_untracked();
                    if !is_browser_online()
                        || (this.offline.get_untracked() && err.code == "network_error")
                    {
                        if still_wanted && !this.party_local_hold.get_untracked() {
                            let _ = this.resume_on_online.try_set_value(true);
                        }
                        let _ = this.offline.try_set(true);
                        let _ = this.buffering.try_set(false);
                        let _ = this.playing.try_set(false);
                        let _ = this.wants_to_play.try_set(false);
                        let _ = this.load_state.try_set(MusicLoadState::Failed(
                            "You appear to be offline. Playback will resume when your connection returns."
                                .to_string(),
                        ));
                        return;
                    }
                    if !still_wanted {
                        let _ = this.buffering.try_set(false);
                        let _ = this.playing.try_set(false);
                        let _ = this.wants_to_play.try_set(false);
                        let _ = this
                            .load_state
                            .try_set(MusicLoadState::Failed(err.message.clone()));
                        return;
                    }
                    let msg = if this.in_party() {
                        "Could not play this song on your device. Waiting for the room.".to_string()
                    } else {
                        err.message
                    };
                    this.handle_track_failure(&entry_id, origin, msg);
                }
            }
        });
    }

    fn handle_track_failure(
        &self,
        failed_entry_id: &str,
        origin: MusicLoadOrigin,
        friendly: String,
    ) {
        if !self.event_matches_current_entry(failed_entry_id) {
            return;
        }
        bridge::engine_pause();
        let (cur_title, next_different_index) = self.queue.with_untracked(|q| {
            let cur_i = q.current.map(|c| c as usize);
            let title = cur_i
                .and_then(|i| q.items.get(i))
                .map(|e| e.track.title.clone())
                .unwrap_or_else(|| "Track".to_string());
            let next_i = queue::next_index(q, false).filter(|&ni| Some(ni) != cur_i);
            (title, next_i)
        });
        let streak = self.consecutive_auto_failures.try_get_value().unwrap_or(0);
        let offline = !is_browser_online() || self.offline.get_untracked();

        match audio::decide_failure_recovery(
            origin,
            self.in_party(),
            offline,
            streak,
            next_different_index,
        ) {
            FailureRecoveryAction::AutoSkipNext {
                next_index,
                consecutive_failures,
            } => {
                // Automatic skipping of a bad song is NEVER a user skip.
                let pre_pos = self.live_position_ms_for_tracker();
                self.finalize_play(PlayExitReason::NonSkipExit, pre_pos, false);
                let _ = self
                    .consecutive_auto_failures
                    .try_set_value(consecutive_failures);
                if let Some(app) = self.app {
                    app.show_toast("warn", format!("Skipped \"{cur_title}\". {friendly}"));
                }
                self.queue.update(|q| {
                    q.current = Some(next_index as u32);
                    q.position_ms = 0;
                    q.revision = q.revision.saturating_add(1);
                });
                self.clear_preload();
                self.load_current_track_with_origin(true, 0, false, MusicLoadOrigin::Automatic);
                self.schedule_queue_save(false);
            }
            FailureRecoveryAction::ShowErrorAndStop { hit_limit } => {
                self.pause_play_tracker();
                let _ = self.consecutive_auto_failures.try_set_value(0);
                let _ = self.playing.try_set(false);
                let _ = self.wants_to_play.try_set(false);
                let _ = self.buffering.try_set(false);
                let msg = if hit_limit {
                    format!(
                        "Stopped after {} tracks failed to play. {friendly}",
                        audio::MAX_CONSECUTIVE_AUTO_SKIP_FAILURES
                    )
                } else {
                    friendly
                };
                let _ = self.load_state.try_set(MusicLoadState::Failed(msg.clone()));
                self.media_session.with_value(|slot| {
                    if let Some(ms) = slot.as_ref() {
                        ms.set_playback_state("paused");
                    }
                });
                if let Some(app) = self.app {
                    app.show_toast("bad", &msg);
                }
                self.refresh_engine_metrics();
            }
        }
    }

    fn apply_loaded_playback(
        &self,
        pb: MusicPlayback,
        track: MusicTrack,
        entry_id: String,
        requested_autoplay: bool,
        start_pos_ms: u64,
        lease: Option<MediaSessionLease>,
    ) {
        let dur_ms = if pb.duration_ms > 0 {
            pb.duration_ms
        } else {
            track.duration_ms.unwrap_or(0)
        };
        let safe_pos_ms = audio::initial_resume_position_ms(start_pos_ms, dur_ms);
        let stream_url = pb.url.clone();
        let track_ref = pb.track_ref.clone();
        let loudness = pb.loudness_centi_db;

        if dur_ms > 0 {
            let _ = self.duration_ms.try_set(dur_ms);
        }
        let _ = self.position_ms.try_set(safe_pos_ms);
        let _ = self.playback.try_set(Some(pb));
        let _ = self.load_state.try_set(MusicLoadState::Ready);

        // Defects #2 & #3: ONLY start playback and install Media Session if the user still wants
        // playback AND our original playback lease is still current (NEVER reclaim a lost lease!).
        let lease_ok = lease.as_ref().is_some_and(MediaSessionLease::is_current);
        let start_now = audio::should_start_after_load(
            requested_autoplay,
            self.wants_to_play.get_untracked(),
            lease_ok,
        );

        let rate = self.effective_engine_rate();
        let keep_existing_tracker = self
            .play_tracker
            .try_with_value(|t| t.is_tracking_entry(&entry_id))
            .unwrap_or(false);
        if keep_existing_tracker {
            let _ = self
                .play_tracker
                .try_update_value(|t| t.on_reloaded(safe_pos_ms, dur_ms, rate));
        } else {
            self.start_play_tracker_for_current(safe_pos_ms);
        }

        if start_now {
            if self.mode.get_untracked() == MusicPlayerMode::Off {
                let _ = self.mode.try_set(MusicPlayerMode::Mini);
            }
            if let Some(active_lease) = lease {
                self.install_media_session_for_track(&track, active_lease);
            }
        } else {
            let _ = self.buffering.try_set(false);
            let _ = self.playing.try_set(false);
        }

        bridge::engine_load_track(
            &stream_url,
            &track_ref,
            &entry_id,
            safe_pos_ms as f64 / 1000.0,
            loudness,
            start_now,
            rate,
        );
        self.refresh_engine_metrics();
    }

    fn live_position_ms_for_tracker(&self) -> u64 {
        let active_eid = bridge::engine_active_entry_id();
        let tracker_matches_deck = active_eid.as_deref().is_some_and(|eid| {
            self.play_tracker
                .try_with_value(|t| t.is_tracking_entry(eid))
                .unwrap_or(false)
        });
        if tracker_matches_deck {
            bridge::engine_current_time_ms().unwrap_or_else(|| self.position_ms.get_untracked())
        } else {
            self.position_ms.get_untracked()
        }
    }

    fn pause_play_tracker(&self) {
        let pos = self.live_position_ms_for_tracker();
        let _ = self
            .play_tracker
            .try_update_value(|t| t.on_paused(pos, now_ms()));
    }

    fn finalize_play(&self, reason: PlayExitReason, pos_ms: u64, use_beacon: bool) {
        if let Some(req) = self
            .play_tracker
            .try_update_value(|t| t.on_exit(reason, pos_ms, now_ms()))
            .flatten()
        {
            if use_beacon {
                if let Ok(json) = serde_json::to_string(&req) {
                    bridge::send_music_beacon("/api/hub/music/plays", &json);
                }
            } else {
                self.submit_play_report(req, true);
            }
        }
    }

    fn party_switch_exit_reason(
        &self,
        prev_entry_id: &str,
        prev_track_ref: Option<&str>,
        next_track_ref: Option<&str>,
    ) -> PlayExitReason {
        let pending = self
            .pending_party_user_skip
            .try_update_value(Option::take)
            .flatten();
        let is_user_skip = pending.is_some_and(|(eid, _tref, ts)| {
            eid == prev_entry_id
                && (now_ms() - ts).abs() <= 5_000.0
                && prev_track_ref != next_track_ref
        });
        if is_user_skip {
            PlayExitReason::UserSkip
        } else {
            PlayExitReason::NonSkipExit
        }
    }

    fn start_play_tracker_for_current(&self, start_pos_ms: u64) {
        let Some(entry) = self.current_entry() else {
            return;
        };
        let seq = self
            .play_id_seq
            .try_update_value(|s| {
                *s = s.wrapping_add(1).max(1);
                *s
            })
            .unwrap_or(1);
        let client_play_id = format!("pl_{}_{}", now_ms() as u64, seq);
        let dur_ms = self
            .duration_ms
            .get_untracked()
            .max(entry.track.duration_ms.unwrap_or(0));
        let rate = self.effective_engine_rate();
        let _ = self.play_tracker.try_update_value(|t| {
            t.start(
                entry.entry_id,
                entry.track.track_ref,
                &entry.source,
                dur_ms,
                client_play_id,
                start_pos_ms,
                rate,
            );
        });
    }

    fn is_play_report_session_still_valid(&self, start_gen: Option<u64>) -> bool {
        let Some(expected_gen) = start_gen else {
            return false;
        };
        if self.session_generation.try_get_value() != Some(expected_gen) {
            return false;
        }
        if let Some(app) = self.app {
            if app.session.try_get_untracked().flatten().is_none() {
                return false;
            }
        }
        true
    }

    fn submit_play_report(&self, req: MusicRecordPlayRequest, is_final: bool) {
        let play_id = req.client_play_id.clone().unwrap_or_default();
        let ms_played = req.ms_played;
        let completed = req.completed;
        let skipped = req.skipped;
        let start_gen = self.session_generation.try_get_value();
        let this = *self;
        spawn_local(async move {
            let mut attempt: u8 = 0;
            loop {
                match api_post::<MusicRecordPlayRequest, serde_json::Value>(
                    "/api/hub/music/plays",
                    &req,
                )
                .await
                {
                    Ok(val) => {
                        let server_acked = val
                            .get("counted")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(true)
                            || val
                                .get("duplicate")
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(false);
                        if !skipped && server_acked {
                            let _ = this.play_tracker.try_update_value(|t| {
                                t.mark_confirmed(&play_id, ms_played, completed)
                            });
                        }
                        break;
                    }
                    Err(err) => {
                        let signed_out = !this.is_play_report_session_still_valid(start_gen);
                        if !audio::should_retry_play_report(
                            is_final, attempt, err.status, signed_out,
                        ) {
                            break;
                        }
                        TimeoutFuture::new(audio::FINAL_PLAY_REPORT_RETRY_DELAY_MS).await;
                        if !this.is_play_report_session_still_valid(start_gen) {
                            break;
                        }
                        attempt = attempt.saturating_add(1);
                    }
                }
            }
        });
    }

    fn clear_preload(&self) {
        self.preload_canceler.with_value(RequestCanceler::abort);
        let _ = self.preloaded_entry_id.try_set_value(None);
        let _ = self.preloaded_playback.try_set_value(None);
        let _ = self
            .preload_backoff
            .try_update_value(LookaheadBackoff::reset);
        let _ = self
            .autoplay_backoff
            .try_update_value(LookaheadBackoff::reset);
        bridge::engine_clear_preload();
    }

    /// Prefetches similar Autoplay songs ~10 seconds into the last song of the queue so they
    /// appear in their own Autoplay group without waiting for the final 20 s.
    fn maybe_prefetch_autoplay(&self, pos_ms: u64, dur_ms: u64) {
        if self.in_party() || !audio::should_prefetch_autoplay(pos_ms, dur_ms) {
            return;
        }
        let (autoplay_on, cur_idx, next_idx) = self.queue.with_untracked(|q| {
            (
                q.autoplay && q.repeat == MusicRepeatMode::Off,
                q.current.map(|c| c as usize),
                queue::next_index(q, false),
            )
        });
        if !autoplay_on || next_idx.is_some() {
            return;
        }
        match self.sleep_timer.get_untracked() {
            MusicSleepTimer::EndOfTrack => return,
            MusicSleepTimer::EndOfAlbum
                if cur_idx.is_none_or(|ci| {
                    self.queue
                        .with_untracked(|q| queue::is_end_of_album_boundary(q, ci, next_idx))
                }) =>
            {
                return;
            }
            _ => {}
        }
        let last_act = self.last_interaction_ms.try_get_value().unwrap_or(0.0);
        if audio::is_still_listening_due(now_ms(), last_act) {
            return;
        }
        self.fetch_autoplay_and_advance(false, MusicLoadOrigin::Automatic);
    }

    fn maybe_preload_next_track(&self, pos_ms: u64, dur_ms: u64) {
        let in_party = self.in_party();
        if in_party {
            return;
        }
        let crossfade_ms = self.prefs.with_untracked(|p| p.prefs.crossfade_ms);
        if !audio::should_preload_next(pos_ms, dur_ms, crossfade_ms, self.is_apple_mobile, in_party)
        {
            return;
        }

        // Never preload across Repeat One or an active EndOfTrack / EndOfAlbum sleep boundary.
        let (repeat, cur_idx, next_idx) = self.queue.with_untracked(|q| {
            (
                q.repeat,
                q.current.map(|c| c as usize),
                queue::next_index(q, false),
            )
        });
        if repeat == MusicRepeatMode::One {
            return;
        }
        match self.sleep_timer.get_untracked() {
            MusicSleepTimer::EndOfTrack => return,
            MusicSleepTimer::EndOfAlbum
                if cur_idx.is_none_or(|ci| {
                    self.queue
                        .with_untracked(|q| queue::is_end_of_album_boundary(q, ci, next_idx))
                }) =>
            {
                return;
            }
            _ => {}
        }

        let Some(next_i) = next_idx else {
            // Queue is on its final track: prefetch endless radio autoplay if enabled.
            let autoplay_on = self
                .queue
                .with_untracked(|q| q.autoplay && q.repeat == MusicRepeatMode::Off);
            if autoplay_on && !in_party {
                let last_act = self.last_interaction_ms.try_get_value().unwrap_or(0.0);
                if !audio::is_still_listening_due(now_ms(), last_act) {
                    self.fetch_autoplay_and_advance(false, MusicLoadOrigin::Automatic);
                }
            }
            return;
        };

        let Some(next_entry) = self.queue.with_untracked(|q| q.items.get(next_i).cloned()) else {
            return;
        };
        if self
            .preloaded_entry_id
            .try_with_value(|id| id.as_deref() == Some(next_entry.entry_id.as_str()))
            .unwrap_or(false)
        {
            return;
        }
        if !self
            .preload_backoff
            .try_with_value(|b| b.should_attempt(&next_entry.entry_id, now_ms()))
            .unwrap_or(true)
        {
            return;
        }
        let _ = self
            .preloaded_entry_id
            .try_set_value(Some(next_entry.entry_id.clone()));

        let this = *self;
        let canceler = self.preload_canceler.try_get_value().unwrap_or_default();
        let entry_id = next_entry.entry_id.clone();
        let track_ref = next_entry.track.track_ref.clone();

        spawn_local(async move {
            let url = format!(
                "/api/hub/music/tracks/{}/play",
                encode_uri_component(&track_ref)
            );
            let Some(res) = get_json_cancellable::<MusicPlayback>(&url, &canceler).await else {
                return;
            };
            let Ok(pb) = res else {
                // Record failure with 10 s backoff (max 1 look-ahead retry per entry, then leave
                // loading to the real track transition so failing resolutions are never hammered).
                let _ = this
                    .preload_backoff
                    .try_update_value(|b| b.record_failure(&entry_id, now_ms()));
                let _ = this.preloaded_entry_id.try_update_value(|slot| {
                    if slot.as_deref() == Some(entry_id.as_str()) {
                        *slot = None;
                    }
                });
                return;
            };
            let _ = this
                .preload_backoff
                .try_update_value(|b| b.record_success(&entry_id));
            // Verify this entry is still the immediate next item before arming the standby deck.
            if !this.alive() {
                return;
            }
            let still_next = this.queue.with_untracked(|q| {
                queue::next_index(q, false)
                    .and_then(|idx| q.items.get(idx))
                    .is_some_and(|e| e.entry_id == entry_id)
            });
            if !still_next {
                return;
            }
            let stream_url = pb.url.clone();
            let pb_ref = pb.track_ref.clone();
            let loudness = pb.loudness_centi_db;
            let _ = this
                .preloaded_playback
                .try_set_value(Some((entry_id.clone(), pb)));
            bridge::engine_preload_next(&stream_url, &pb_ref, &entry_id, loudness);
            this.refresh_engine_metrics();
        });
    }

    fn fetch_autoplay_and_advance(&self, advance_immediately: bool, origin: MusicLoadOrigin) {
        if advance_immediately {
            let ended = self.current_entry().map(|e| (e.entry_id, origin));
            let _ = self.autoplay_advance.try_set_value(ended);
        }
        if self.autoplay_fetching.try_get_value().unwrap_or(false) {
            return;
        }
        let Some((seed_entry_id, seed_ref)) = self.queue.with_untracked(|q| {
            q.items
                .last()
                .map(|e| (e.entry_id.clone(), e.track.track_ref.clone()))
        }) else {
            if advance_immediately {
                self.queue_ended.set(true);
                self.pause_internal(false, false);
            }
            return;
        };

        // Look-ahead prefetch obeys the 10 s / 1-retry per-entry backoff; when the song actually
        // ends (`advance_immediately == true`), allow one final real try.
        if !advance_immediately
            && !self
                .autoplay_backoff
                .try_with_value(|b| b.should_attempt(&seed_entry_id, now_ms()))
                .unwrap_or(true)
        {
            return;
        }

        let _ = self.autoplay_fetching.try_set_value(true);
        self.autoplay_loading.set(true);
        let cursor = self.autoplay_cursor.try_get_value().flatten();
        let this = *self;

        spawn_local(async move {
            let mut url = format!(
                "/api/hub/music/tracks/{}/radio",
                encode_uri_component(&seed_ref)
            );
            if let Some(ref c) = cursor {
                url.push_str("?cursor=");
                url.push_str(&encode_uri_component(c));
            }
            let res = api_get::<MusicRadioPage>(&url).await;
            if !this.alive() {
                return;
            }
            let _ = this.autoplay_fetching.try_set_value(false);
            this.autoplay_loading.set(false);
            // Set at the start, or while the songs were loading, when the last song is over.
            let advance = this
                .autoplay_advance
                .try_update_value(Option::take)
                .flatten()
                .filter(|(ended, _)| {
                    this.current_entry()
                        .is_some_and(|cur| cur.entry_id == *ended)
                })
                .map(|(_, origin)| origin);
            if this.in_party() {
                return;
            }
            let seed_is_last = this
                .queue
                .with_untracked(|q| q.items.last().is_some_and(|e| e.entry_id == seed_entry_id));
            if !seed_is_last {
                // Songs were added meanwhile, so these no longer follow on from the end.
                if let Some(origin) = advance {
                    this.advance_to_next_entry(origin);
                }
                return;
            }

            match res {
                Ok(page) => {
                    let _ = this.autoplay_cursor.try_set_value(page.next_cursor);
                    let allow_explicit = this.prefs.with_untracked(|p| p.prefs.allow_explicit);
                    let mut seq = this.next_entry_seq.try_get_value().unwrap_or(0);
                    let mut orig = this.original_order.try_get_value().unwrap_or_default();
                    let mut added = 0usize;
                    this.queue.update(|q| {
                        added = queue::append_autoplay(
                            q,
                            &mut orig,
                            page.tracks,
                            queue::AUTOPLAY_SOURCE,
                            allow_explicit,
                            &mut seq,
                        );
                    });
                    let _ = this.next_entry_seq.try_set_value(seq);
                    let _ = this.original_order.try_set_value(orig);
                    if added > 0 {
                        let _ = this
                            .autoplay_backoff
                            .try_update_value(|b| b.record_success(&seed_entry_id));
                        this.schedule_queue_save(false);
                        if let Some(origin) = advance {
                            this.advance_to_next_entry(origin);
                        }
                    } else if advance.is_some() {
                        this.queue_ended.set(true);
                        this.pause_internal(false, false);
                    } else {
                        let _ = this
                            .autoplay_backoff
                            .try_update_value(|b| b.record_failure(&seed_entry_id, now_ms()));
                    }
                }
                Err(_) => {
                    // YouTube may have stopped accepting the saved place in the list.
                    let _ = this.autoplay_cursor.try_set_value(None);
                    if let Some(origin) = advance {
                        if cursor.is_some() {
                            this.fetch_autoplay_and_advance(true, origin);
                        } else {
                            this.queue_ended.set(true);
                            this.pause_internal(false, false);
                        }
                        return;
                    }
                    let _ = this
                        .autoplay_backoff
                        .try_update_value(|b| b.record_failure(&seed_entry_id, now_ms()));
                }
            }
        });
    }

    /// Starts the entry after the current one, if there is one.
    fn advance_to_next_entry(&self, origin: MusicLoadOrigin) {
        let Some(next_i) = self.queue.with_untracked(|q| queue::next_index(q, false)) else {
            return;
        };
        let reason = if origin == MusicLoadOrigin::UserInitiated {
            PlayExitReason::UserSkip
        } else {
            PlayExitReason::NonSkipExit
        };
        let pre_pos = self.live_position_ms_for_tracker();
        self.finalize_play(reason, pre_pos, false);
        self.queue.update(|q| {
            q.current = Some(next_i as u32);
            q.position_ms = 0;
            q.revision = q.revision.saturating_add(1);
        });
        self.queue_ended.set(false);
        self.load_current_track_with_origin(true, 0, false, origin);
        self.schedule_queue_save(false);
    }

    fn cancel_stall_watchdog(&self) {
        let _ = self.stall_timer.try_set_value(None);
    }

    fn arm_stall_watchdog(&self) {
        if self
            .stall_timer
            .try_with_value(Option::is_some)
            .unwrap_or(false)
        {
            return;
        }
        let anchor = self.position_ms.get_untracked();
        let _ = self.stall_anchor_ms.try_set_value(anchor);
        let this = *self;
        let timer = Timeout::new(STALL_WATCHDOG_MS, move || {
            let _ = this.stall_timer.try_set_value(None);
            if !this.wants_to_play.get_untracked()
                || !this.buffering.get_untracked()
                || this.offline.get_untracked()
            {
                return;
            }
            if this.position_ms.get_untracked() != anchor {
                return;
            }
            let retries = this
                .stall_retries
                .try_update_value(|r| {
                    *r = r.saturating_add(1);
                    *r
                })
                .unwrap_or(MAX_STALL_RETRIES + 1);
            if retries <= MAX_STALL_RETRIES {
                let force_refresh = this.is_current_url_expiring() || retries > 1;
                let origin = this.current_load_origin.try_get_value().unwrap_or_default();
                this.load_current_track_with_origin(true, anchor, force_refresh, origin);
            } else if let Some(entry) = this.current_entry() {
                let origin = this.current_load_origin.try_get_value().unwrap_or_default();
                this.handle_track_failure(
                    &entry.entry_id,
                    origin,
                    "Playback stalled. Tap Retry to resume.".to_string(),
                );
            } else {
                this.playing.set(false);
                this.wants_to_play.set(false);
                this.buffering.set(false);
                this.load_state.set(MusicLoadState::Failed(
                    "Playback stalled. Tap Retry to resume.".to_string(),
                ));
            }
        });
        let _ = self.stall_timer.try_set_value(Some(timer));
    }

    /// Keeps a copy on this device. `unsaved`: the server does not have this version yet, and
    /// `q.revision` is the server version it was made from.
    fn write_local_queue_backup(&self, q: &MusicQueueState, unsaved: bool) {
        let Some(uid) = self.current_user_id() else {
            return;
        };
        let backup = QueueBackupRef { queue: q, unsaved };
        if let Ok(json) = serde_json::to_string(&backup) {
            storage_set(&format!("{STORAGE_QUEUE_PREFIX}{uid}"), &json);
        }
    }

    fn read_local_queue_backup(&self) -> Option<QueueBackup> {
        let uid = self.current_user_id()?;
        let raw = storage_get(&format!("{STORAGE_QUEUE_PREFIX}{uid}"))?;
        QueueBackup::parse(&raw)
    }

    fn schedule_queue_save(&self, immediate: bool) {
        if self.in_party() {
            return;
        }
        self.note_queue_edited();
        let mut snap = self.queue.get_untracked();
        snap.position_ms = self.position_ms.get_untracked();
        snap.updated_by_device_id = self.local_device_id();
        snap.revision = self.server_queue_revision.try_get_value().unwrap_or(0);
        self.write_local_queue_backup(&snap, true);

        let delay = if immediate { 0 } else { QUEUE_SAVE_DEBOUNCE_MS };
        let this = *self;
        let send_now = move || {
            if !this.may_send_queue() {
                // The change stays noted as unsaved, for the next save.
                return;
            }
            let mut payload = this.queue.get_untracked();
            payload.position_ms = this.position_ms.get_untracked();
            payload.updated_by_device_id = this.local_device_id();
            payload.revision = this.server_queue_revision.try_get_value().unwrap_or(0);
            this.write_local_queue_backup(&payload, true);
            let edit_seq = this.queue_edit_seq.try_get_value().unwrap_or(0);
            let session = this.session_generation.try_get_value();
            // False once this session or the personal queue is no longer the one being saved.
            let still_wanted = move || {
                this.alive()
                    && this.session_generation.try_get_value() == session
                    && this.may_send_queue()
            };
            spawn_local(async move {
                let reply =
                    api_put::<MusicQueueState, MusicQueueState>("/api/hub/music/queue", &payload)
                        .await;
                if !still_wanted() {
                    return;
                }
                match reply {
                    Ok(saved) => this.on_queue_saved(saved, edit_seq),
                    Err(err) if err.status == 409 => {
                        let Ok(remote) = api_get::<MusicQueueState>("/api/hub/music/queue").await
                        else {
                            return;
                        };
                        if !still_wanted() {
                            return;
                        }
                        let _ = this.server_queue_revision.try_set_value(remote.revision);
                        let edit_seq = this.queue_edit_seq.try_get_value().unwrap_or(0);
                        let mut retry = this.queue.get_untracked();
                        retry.position_ms = this.position_ms.get_untracked();
                        retry.updated_by_device_id = this.local_device_id();
                        retry.revision = remote.revision;
                        let reply = api_put::<MusicQueueState, MusicQueueState>(
                            "/api/hub/music/queue",
                            &retry,
                        )
                        .await;
                        if let Ok(saved) = reply {
                            if still_wanted() {
                                this.on_queue_saved(saved, edit_seq);
                            }
                        }
                    }
                    Err(_) => {}
                }
            });
        };

        if delay == 0 {
            let _ = self.queue_save_timer.try_set_value(None);
            send_now();
        } else {
            let timer = Timeout::new(delay, send_now);
            let _ = self.queue_save_timer.try_set_value(Some(timer));
        }
    }

    fn on_queue_saved(&self, saved: MusicQueueState, edit_seq: u64) {
        let _ = self.server_queue_revision.try_set_value(saved.revision);
        self.queue.update(|q| q.revision = saved.revision);
        self.note_queue_saved(edit_seq, saved.position_ms);
        if self.queue_has_unsaved_edits() {
            // The queue changed while this one was being saved. The next save starts from here.
            let mut newer = self.queue.get_untracked();
            newer.position_ms = self.position_ms.get_untracked();
            self.write_local_queue_backup(&newer, true);
        } else {
            self.write_local_queue_backup(&saved, false);
        }
    }
}

/// Whether a `MusicQueueChanged` WebSocket event should pull the server queue.
/// Tabs in the same browser share one `device_id`, so an idle sibling tab still pulls newer
/// revisions while the tab that wrote the revision ignores its own echo.
fn should_pull_queue_revision(revision: i64, known_revision: i64, idle: bool) -> bool {
    idle && revision > known_revision
}

/// Provides the single [`MusicUiContext`] inside `AuthenticatedShell`.
pub fn provide_music_context() -> MusicUiContext {
    let ctx = MusicUiContext {
        mode: RwSignal::new(MusicPlayerMode::Off),
        queue: RwSignal::new(MusicQueueState::default()),
        playing: RwSignal::new(false),
        wants_to_play: RwSignal::new(false),
        buffering: RwSignal::new(false),
        load_state: RwSignal::new(MusicLoadState::Idle),
        position_ms: RwSignal::new(0),
        duration_ms: RwSignal::new(0),
        volume: RwSignal::new(load_saved_volume()),
        muted: RwSignal::new(load_saved_muted()),
        playback_rate: RwSignal::new(load_saved_rate()),
        sleep_timer: RwSignal::new(MusicSleepTimer::Off),
        sleep_remaining_secs: RwSignal::new(None),
        playback: RwSignal::new(None),
        queue_ended: RwSignal::new(false),
        autoplay_loading: RwSignal::new(false),
        autoplay_blocked: RwSignal::new(false),
        offline: RwSignal::new(!is_browser_online()),
        favorite_busy: RwSignal::new(false),
        engine_metrics: RwSignal::new("{}".to_string()),
        prefs: RwSignal::new(MusicPrefsEnvelope::default()),
        prefs_loaded: RwSignal::new(false),
        party: RwSignal::new(None),
        party_local_hold: RwSignal::new(false),
        party_play_prompt: RwSignal::new(None),
        now_playing_open: RwSignal::new(false),
        queue_drawer_open: RwSignal::new(false),
        lyrics_open: RwSignal::new(false),
        credits_track: RwSignal::new(None),
        add_to_playlist: RwSignal::new(None),
        audio_settings_open: RwSignal::new(false),
        still_listening: RwSignal::new(false),
        still_listening_song_over: StoredValue::new(false),
        open_track_menu: RwSignal::new(None),
        remote_handoff: RwSignal::new(None),
        library_revision: RwSignal::new(0),
        playlist_revision: RwSignal::new(None),
        activity_revision: RwSignal::new(0),
        is_apple_mobile: bridge::is_apple_mobile(),
        app: use_context::<AppContext>(),
        next_entry_seq: StoredValue::new(0),
        fetch_seq: StoredValue::new(0),
        play_request_seq: StoredValue::new(0),
        hydrating: StoredValue::new(false),
        original_order: StoredValue::new(Vec::new()),
        play_canceler: StoredValue::new_local(RequestCanceler::new()),
        preload_canceler: StoredValue::new_local(RequestCanceler::new()),
        preloaded_entry_id: StoredValue::new(None),
        preloaded_playback: StoredValue::new(None),
        preload_backoff: StoredValue::new(LookaheadBackoff::default()),
        autoplay_backoff: StoredValue::new(LookaheadBackoff::default()),
        last_skip_ms: StoredValue::new(None),
        skip_debounce_timer: StoredValue::new_local(None),
        play_tracker: StoredValue::new(PlayTracker::default()),
        play_id_seq: StoredValue::new(0),
        session_generation: StoredValue::new(0),
        last_interaction_ms: StoredValue::new(now_ms()),
        autoplay_fetching: StoredValue::new(false),
        autoplay_advance: StoredValue::new(None),
        autoplay_cursor: StoredValue::new(None),
        reextract_attempts: StoredValue::new((String::new(), 0)),
        stall_timer: StoredValue::new_local(None),
        stall_anchor_ms: StoredValue::new(0),
        stall_retries: StoredValue::new(0),
        resume_on_online: StoredValue::new(false),
        consecutive_auto_failures: StoredValue::new(0),
        current_load_origin: StoredValue::new(MusicLoadOrigin::UserInitiated),
        queue_save_timer: StoredValue::new_local(None),
        server_queue_revision: StoredValue::new(0),
        queue_edit_seq: StoredValue::new(0),
        queue_saved_seq: StoredValue::new(0),
        queue_saved_position_ms: StoredValue::new(0),
        prefs_sync: StoredValue::new(PrefsSyncTracker::default()),
        prefs_save_timer: StoredValue::new_local(None),
        saved_personal_queue: StoredValue::new(None),
        party_sync: StoredValue::new(PartyClientState::default()),
        party_momentary_rate: StoredValue::new(None),
        party_ended_wait: StoredValue::new(None),
        party_track_ended_timer: StoredValue::new_local(None),
        pending_party_user_skip: StoredValue::new(None),
        last_party_tick_ms: StoredValue::new(0.0),
        last_ms_pos_sync_ms: StoredValue::new(0.0),
        media_session: StoredValue::new_local(None),
        playback_lease: StoredValue::new_local(None),
    };
    provide_context(ctx);
    ctx
}

/// Fetches the shell's [`MusicUiContext`], if mounted.
pub fn music_ctx() -> Option<MusicUiContext> {
    use_context::<MusicUiContext>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playback_arbiter::PlaybackArbiter;
    use std::cell::Cell;
    use std::rc::Rc;

    #[test]
    fn room_songs_keep_the_marks_of_their_own_listener() {
        let entry = |track_ref: &str, favorite: bool| MusicQueueEntry {
            entry_id: format!("e_{track_ref}"),
            track: MusicTrack {
                track_ref: track_ref.to_string(),
                state: MusicTrackState {
                    favorite,
                    ..Default::default()
                },
                ..Default::default()
            },
            source: "party".to_string(),
        };
        let known = [entry("a", true), entry("b", false)];
        let mut room = [entry("a", false), entry("c", false)];
        room[0].track.state.unavailable = true;

        carry_own_track_states(&known, &mut room);

        assert!(room[0].track.state.favorite);
        assert!(room[0].track.state.unavailable);
        assert!(!room[1].track.state.favorite);
    }

    #[test]
    fn defect2_arbiter_takeover_while_loading_prevents_music_reclaim() {
        let arbiter = PlaybackArbiter::new();
        let music_wants_to_play = Rc::new(Cell::new(true));
        let wants_clone = Rc::clone(&music_wants_to_play);

        // Music registers its arbiter pause hook.
        let _guard = arbiter.register(PlayerSource::Music, move || {
            wants_clone.set(false);
        });

        // 1. User taps a song: Music claims a lease and starts fetching `/play`.
        let music_lease = arbiter.claim(PlayerSource::Music);
        assert!(music_lease.is_current());

        // 2. While `/play` is in flight, user starts a YouTube video.
        let tube_lease = arbiter.claim(PlayerSource::Tube);
        assert!(tube_lease.is_current());
        assert!(!music_lease.is_current());
        assert!(!music_wants_to_play.get());

        // 3. `/play` reply arrives: Music MUST NOT start playback or reclaim the lease!
        assert!(!audio::should_start_after_load(
            true,
            music_wants_to_play.get(),
            music_lease.is_current()
        ));
        assert_eq!(arbiter.active_owner(), Some(PlayerSource::Tube));
        assert!(tube_lease.is_current());
    }

    /// A paused queue as the server keeps it, two songs long.
    fn saved_queue(position_ms: u64) -> MusicQueueState {
        MusicQueueState {
            items: vec![Default::default(); 2],
            current: Some(1),
            position_ms,
            revision: 7,
            ..Default::default()
        }
    }

    /// Runs `check` with Music as nobody is signed in, so nothing is sent, and with a function that
    /// starts a video and tells how often the queue was to be saved until now.
    fn with_videos(check: impl FnOnce(MusicUiContext, &dyn Fn() -> u64)) {
        Owner::new().with(|| {
            let music = provide_music_context();
            let arbiter = PlaybackArbiter::new();
            let _guard = arbiter.register(PlayerSource::Music, move || music.pause_from_arbiter());
            check(music, &|| {
                arbiter.claim(PlayerSource::Tube);
                music.queue_edit_seq.get_value()
            });
        });
    }

    #[test]
    fn a_video_that_pauses_nothing_new_saves_no_queue() {
        with_videos(|music, start_video| {
            assert_eq!(
                start_video(),
                0,
                "Music is off, or its queue has yet to load"
            );

            music.apply_restored_queue_paused(saved_queue(40_000));
            assert_eq!(start_video(), 0, "the queue is as it was saved");

            music.position_ms.set(41_000);
            assert_eq!(start_video(), 1, "the song went on");
        });
        with_videos(|music, start_video| {
            music.apply_restored_queue_paused(MusicQueueState {
                position_ms: 40_000,
                ..Default::default()
            });
            assert_eq!(start_video(), 0, "a position without a song");
        });
    }

    #[test]
    fn a_queue_that_was_not_saved_is_saved_by_the_next_pause() {
        with_videos(|music, start_video| {
            music.apply_restored_queue_paused(saved_queue(40_000));

            // Nobody is signed in, so this save is refused before it is sent.
            music.schedule_queue_save(true);
            assert!(music.queue_has_unsaved_edits());
            assert_eq!(start_video(), 2, "the next pause tries again");
            assert_eq!(start_video(), 3, "and so does the one after it");

            music.on_queue_saved(saved_queue(40_000), 3);
            assert_eq!(start_video(), 3, "until the server has it");
        });
    }

    #[test]
    fn a_local_copy_without_songs_is_not_restored() {
        let read = |songs: usize| {
            let queue = MusicQueueState {
                items: vec![Default::default(); songs],
                ..Default::default()
            };
            let unsaved = true;
            let raw = serde_json::to_string(&QueueBackupRef {
                queue: &queue,
                unsaved,
            });
            QueueBackup::parse(&raw.unwrap())
        };
        assert!(read(0).is_none());
        assert!(read(1).is_some_and(|backup| backup.unsaved));
    }

    #[test]
    fn a_local_queue_wins_only_when_the_server_never_got_it() {
        let queue = |revision, songs: usize| MusicQueueState {
            items: vec![Default::default(); songs],
            revision,
            ..Default::default()
        };
        let local = |revision, songs, unsaved| QueueBackup {
            queue: queue(revision, songs),
            unsaved,
        };
        assert!(local(7, 3, true).is_newer_than(&queue(7, 2)));
        assert!(!local(7, 3, false).is_newer_than(&queue(7, 2)));
        // Another device saved a newer queue meanwhile.
        assert!(!local(7, 3, true).is_newer_than(&queue(8, 2)));
        // The server has nothing, and an empty copy never replaces anything.
        assert!(local(0, 3, false).is_newer_than(&queue(0, 0)));
        assert!(!local(9, 0, true).is_newer_than(&queue(7, 2)));

        let written = serde_json::to_string(&QueueBackupRef {
            queue: &queue(7, 3),
            unsaved: true,
        })
        .unwrap();
        let read: QueueBackup = serde_json::from_str(&written).unwrap();
        assert!(read.unsaved && read.queue.items.len() == 3 && read.queue.revision == 7);
    }

    #[test]
    fn sleep_timer_default_and_variants_match_contract() {
        assert_eq!(MusicSleepTimer::default(), MusicSleepTimer::Off);
        assert_ne!(MusicSleepTimer::UntilEpochMs(1234), MusicSleepTimer::Off);
        assert_ne!(MusicSleepTimer::EndOfTrack, MusicSleepTimer::EndOfAlbum);
    }

    #[test]
    fn queue_sync_pulls_newer_revisions_for_idle_sibling_tabs_only() {
        assert!(should_pull_queue_revision(6, 5, true));
        assert!(!should_pull_queue_revision(5, 5, true));
        assert!(!should_pull_queue_revision(4, 5, true));
        assert!(!should_pull_queue_revision(6, 5, false));
    }

    #[test]
    fn restore_paused_clears_stale_playback_error_and_hides_empty_mini_player() {
        Owner::new().with(|| {
            let music = provide_music_context();
            music.mode.set(MusicPlayerMode::Mini);
            music.playback.set(Some(MusicPlayback {
                track_ref: "trk_old".to_string(),
                url: "/stream/old".to_string(),
                ..Default::default()
            }));
            music
                .load_state
                .set(MusicLoadState::Failed("old error".to_string()));
            music.autoplay_blocked.set(true);

            music.apply_restored_queue_paused(saved_queue(95_000));
            assert!(music.playback.get_untracked().is_none());
            assert_eq!(music.load_state.get_untracked(), MusicLoadState::Idle);
            assert!(!music.autoplay_blocked.get_untracked());
            assert_eq!(music.position_ms.get_untracked(), 95_000);
            assert_eq!(music.mode.get_untracked(), MusicPlayerMode::Mini);

            music.apply_restored_queue_paused(MusicQueueState {
                revision: 8,
                ..Default::default()
            });
            assert_eq!(music.mode.get_untracked(), MusicPlayerMode::Off);
            assert_eq!(music.position_ms.get_untracked(), 0);
            assert_eq!(music.duration_ms.get_untracked(), 0);
        });
    }

    #[test]
    fn discard_session_resets_saved_position_busy_flags_and_bumps_generation() {
        Owner::new().with(|| {
            let music = provide_music_context();
            let gen_before = music.session_generation.get_value();
            music.favorite_busy.set(true);
            music.still_listening_song_over.set_value(true);
            music.queue_saved_position_ms.set_value(42_000);
            music.stall_retries.set_value(2);
            music.reextract_attempts.set_value(("q_1".to_string(), 2));

            music.teardown_without_saving();

            assert_ne!(music.session_generation.get_value(), gen_before);
            assert!(!music.is_same_session(Some(gen_before)));
            assert!(!music.favorite_busy.get_untracked());
            assert!(!music.still_listening_song_over.get_value());
            assert_eq!(music.queue_saved_position_ms.get_value(), 0);
            assert_eq!(music.stall_retries.get_value(), 0);
            assert_eq!(music.reextract_attempts.get_value(), (String::new(), 0));
        });
    }
}
