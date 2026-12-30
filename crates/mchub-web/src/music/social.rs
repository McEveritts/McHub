//! Listen Together client synchronization state machine and social music helpers.
//!
//! All sync, clock-offset, drift-correction,
//! revision-ordering, reconnect, host-handoff, and teardown logic is pure and
//! unit-tested natively without requiring DOM or WASM globals.

use crate::api::{api_get, api_post, api_post_empty, copy_to_clipboard, encode_uri_component};
use crate::components::{Avatar, Dot};
use crate::icons::{Icon, IconName};
use crate::music::bridge;
use crate::music::components::{
    format_duration_ms, menu_placement, ExplicitBadge, MenuPlacement, MenuSheetPortal, MusicArtwork,
};
use crate::music::mini_player::VolumeControl;
use crate::music::state::{music_ctx, MusicUiContext};
use crate::music::ui::NowPlayingBars;
use crate::AppContext;
use gloo_timers::callback::{Interval, Timeout};
use leptos::prelude::*;
use mchub_models::{
    is_safe_music_party_code, music_chat_media_id, music_media_item_href, MediaKind, MediaRef,
    MusicAlbumPage, MusicArtistRef, MusicPartyControlAction, MusicPartyControlRequest,
    MusicPartyCreateRequest, MusicPartyParticipant, MusicPartyRoom, MusicPlaylistPage,
    MusicQueueEntry, MusicTrack, UserSummary,
};
use std::cell::RefCell;
use std::collections::HashSet;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

/// Basis-point denominator matching `MusicPartyRoom.playback_rate_bps` (`10_000` = `1.00x`).
pub const PARTY_RATE_BPS_BASE: f64 = 10_000.0;
/// Client playback rate clamp (`set_playback_rate`).
pub const PARTY_MIN_CLIENT_RATE: f64 = 0.5;
pub const PARTY_MAX_CLIENT_RATE: f64 = 2.0;

/// Server room playback rate bounds matching `crates/mchub-server/src/music/party.rs`.
const ROOM_MIN_RATE: f64 = 0.25;
const ROOM_MAX_RATE: f64 = 4.0;

/// Drift within `±120 ms` is left untouched (imperceptible; avoids churn).
pub const PARTY_DRIFT_DEADBAND_MS: i64 = 120;
/// Drift of `1.5 s` or more triggers an immediate hard seek instead of rate nudging.
pub const PARTY_DRIFT_SEEK_THRESHOLD_MS: i64 = 1_500;
/// While paused, re-seek if local playhead differs from the anchor by `>= 300 ms`.
pub const PARTY_PAUSED_SEEK_THRESHOLD_MS: i64 = 300;
/// Maximum relative speed nudge (`±5%`) used to converge drift smoothly without stutter.
pub const PARTY_NUDGE_MAX_DELTA: f64 = 0.05;
/// Proportional divisor (`500 ms` drift -> `5%` nudge; `200 ms` -> `2%`).
pub const PARTY_NUDGE_DIVISOR_MS: f64 = 10_000.0;
/// Minimum interval between consecutive automatic hard seeks to avoid seek storms.
pub const PARTY_SEEK_COOLDOWN_MS: i64 = 1_500;
/// Safety upper bound on projected elapsed time (`6 hours`).
pub const PARTY_MAX_PROJECT_ELAPSED_MS: f64 = 6.0 * 3_600_000.0;

/// Clock offset EWMA smoothing factor for normal samples.
const CLOCK_OFFSET_EWMA_ALPHA: f64 = 0.25;
/// Reduced smoothing factor when a sample jumps suddenly (guards against network stalls).
const CLOCK_OFFSET_OUTLIER_ALPHA: f64 = 0.10;
/// Delta above which a subsequent clock sample is treated as a possible transient spike.
const CLOCK_OFFSET_OUTLIER_JUMP_MS: f64 = 3_000.0;
/// Maximum HTTP round-trip time accepted for clock-offset calibration (`10 s`).
const CLOCK_OFFSET_MAX_RTT_MS: i64 = 10_000;
/// Sanity clamp on estimated `server_now - local_now` (`±24 hours`).
const CLOCK_OFFSET_MAX_ABS_MS: f64 = 24.0 * 3_600_000.0;

/// Reconnect backoff schedule on transient errors after WebSocket reconnect.
pub const RECONNECT_BASE_DELAY_MS: u64 = 1_000;
pub const RECONNECT_MAX_DELAY_MS: u64 = 15_000;
pub const RECONNECT_MAX_ATTEMPTS: u32 = 5;

// =============================================================================================
// Clock Offset Estimation
// =============================================================================================

/// Smoothly estimates `offset_ms = server_now_ms - local_now_ms` from server timestamps.
///
/// Only fresh server timestamps (HTTP mutation replies, live playing HTTP sync snapshots,
/// or newly arrived WebSocket broadcasts) should be fed into this estimator — never stale
/// paused-room anchors.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClockOffsetEstimator {
    offset_ms: f64,
    samples: u32,
}

impl ClockOffsetEstimator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Current estimated `server_now_ms - local_now_ms` in milliseconds (`0.0` before sampling).
    pub fn offset_ms(&self) -> f64 {
        self.offset_ms
    }

    pub fn sample_count(&self) -> u32 {
        self.samples
    }

    /// Converts a local epoch millisecond timestamp into estimated server epoch milliseconds.
    pub fn estimate_server_now_ms(&self, local_now_ms: i64) -> f64 {
        local_now_ms as f64 + self.offset_ms
    }

    /// Records a round-trip HTTP observation where the server emitted `server_ms` between
    /// `req_started_local_ms` and `resp_received_local_ms`.
    ///
    /// Returns `true` when the sample was valid and incorporated.
    pub fn observe_http(
        &mut self,
        server_ms: i64,
        req_started_local_ms: i64,
        resp_received_local_ms: i64,
    ) -> bool {
        if server_ms <= 0 || req_started_local_ms <= 0 || resp_received_local_ms <= 0 {
            return false;
        }
        let rtt_ms = resp_received_local_ms.saturating_sub(req_started_local_ms);
        if !(0..=CLOCK_OFFSET_MAX_RTT_MS).contains(&rtt_ms) {
            return false;
        }
        let midpoint_local = req_started_local_ms as f64 + (rtt_ms as f64) * 0.5;
        self.record_sample(server_ms as f64 - midpoint_local)
    }

    /// Records a one-way WebSocket push timestamp emitted by the server right before broadcast.
    ///
    /// Returns `true` when the sample was valid and incorporated.
    pub fn observe_one_way(&mut self, server_ms: i64, local_recv_ms: i64) -> bool {
        if server_ms <= 0 || local_recv_ms <= 0 {
            return false;
        }
        self.record_sample(server_ms as f64 - local_recv_ms as f64)
    }

    fn record_sample(&mut self, raw_sample: f64) -> bool {
        if !raw_sample.is_finite() || raw_sample.abs() > CLOCK_OFFSET_MAX_ABS_MS {
            return false;
        }
        if self.samples == 0 {
            self.offset_ms = raw_sample;
        } else {
            let delta = (raw_sample - self.offset_ms).abs();
            let alpha = if delta > CLOCK_OFFSET_OUTLIER_JUMP_MS {
                CLOCK_OFFSET_OUTLIER_ALPHA
            } else {
                CLOCK_OFFSET_EWMA_ALPHA
            };
            self.offset_ms += alpha * (raw_sample - self.offset_ms);
        }
        self.samples = self.samples.saturating_add(1);
        true
    }

    pub fn reset(&mut self) {
        self.offset_ms = 0.0;
        self.samples = 0;
    }
}

// =============================================================================================
// Expected Position & Drift Correction
// =============================================================================================

/// Converts a room's `playback_rate_bps` into the nominal client playback rate (`0.5..=2.0`).
pub fn room_client_rate(room: &MusicPartyRoom) -> f64 {
    let raw = raw_room_rate(room);
    raw.clamp(PARTY_MIN_CLIENT_RATE, PARTY_MAX_CLIENT_RATE)
}

fn raw_room_rate(room: &MusicPartyRoom) -> f64 {
    if room.playback_rate_bps == 0 {
        1.0
    } else {
        (f64::from(room.playback_rate_bps) / PARTY_RATE_BPS_BASE)
            .clamp(ROOM_MIN_RATE, ROOM_MAX_RATE)
    }
}

/// Projects where a Listen Together participant's playhead should be at `local_now_ms`
/// given an estimated `clock_offset_ms = server_now_ms - local_now_ms`.
///
/// Mirrors the server's `PartySlot::projected_position` formula:
/// - Paused or empty queue -> returns `room.position_ms` unchanged.
/// - Playing -> `position_ms + clamp(server_now - updated_at_ms, 0, 6h) * rate`, capped at
///   the current track's `duration_ms.max(position_ms)` when known.
pub fn expected_position_ms(room: &MusicPartyRoom, local_now_ms: i64, clock_offset_ms: f64) -> u64 {
    if room.is_paused || room.queue.is_empty() || room.updated_at_ms <= 0 {
        return room.position_ms;
    }
    let offset = if clock_offset_ms.is_finite() {
        clock_offset_ms.clamp(-CLOCK_OFFSET_MAX_ABS_MS, CLOCK_OFFSET_MAX_ABS_MS)
    } else {
        0.0
    };
    let server_now = local_now_ms as f64 + offset;
    let elapsed_ms =
        (server_now - room.updated_at_ms as f64).clamp(0.0, PARTY_MAX_PROJECT_ELAPSED_MS);
    let projected = (room.position_ms as f64 + elapsed_ms * raw_room_rate(room)).round() as u64;

    if let Some(dur) = room
        .queue
        .get(room.current_index as usize)
        .and_then(|e| e.track.duration_ms)
        .filter(|&d| d > 0)
    {
        projected.min(dur.max(room.position_ms))
    } else {
        projected
    }
}

/// Inputs to the pure drift correction planner.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DriftInput {
    pub expected_ms: u64,
    pub actual_ms: u64,
    pub nominal_rate: f64,
    pub is_paused: bool,
    pub is_buffering: bool,
    /// Set `true` on initial join, track switches, explicit seeks, or reconnects.
    pub force_seek: bool,
    /// Whether smooth playback-rate nudging is permitted on this device.
    pub allow_rate_nudge: bool,
    pub local_now_ms: i64,
    pub last_seek_at_ms: Option<i64>,
}

/// Concrete corrective action chosen by [`plan_drift_correction`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DriftAction {
    /// Playhead is within tolerance (or waiting on buffering); keep/restore nominal rate.
    Hold { rate: f64 },
    /// Gently nudge playback rate (at most `±5%`) so drift converges without audible stutter.
    NudgeRate { rate: f64, drift_ms: i64 },
    /// Seek directly to `target_ms` and restore nominal `rate`.
    Seek {
        target_ms: u64,
        rate: f64,
        drift_ms: i64,
    },
}

/// Decides whether to hold nominal speed, gently nudge speed, or perform a hard seek.
///
/// Positive `drift_ms` means the local player is behind the room (needs to speed up or seek
/// forward); negative `drift_ms` means the local player is ahead (needs to slow down or seek
/// backward).
pub fn plan_drift_correction(input: DriftInput) -> DriftAction {
    let nominal_rate = if input.nominal_rate.is_finite() {
        input
            .nominal_rate
            .clamp(PARTY_MIN_CLIENT_RATE, PARTY_MAX_CLIENT_RATE)
    } else {
        1.0
    };
    let drift_ms = (input.expected_ms as i128 - input.actual_ms as i128)
        .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
    let abs_drift = drift_ms.saturating_abs();

    if input.is_buffering && !input.force_seek {
        return DriftAction::Hold { rate: nominal_rate };
    }

    if input.is_paused {
        if input.force_seek || abs_drift >= PARTY_PAUSED_SEEK_THRESHOLD_MS {
            return DriftAction::Seek {
                target_ms: input.expected_ms,
                rate: nominal_rate,
                drift_ms,
            };
        }
        return DriftAction::Hold { rate: nominal_rate };
    }

    if abs_drift <= PARTY_DRIFT_DEADBAND_MS {
        return DriftAction::Hold { rate: nominal_rate };
    }

    let seek_cooldown_ready = input.force_seek
        || input
            .last_seek_at_ms
            .is_none_or(|prev| input.local_now_ms.saturating_sub(prev) >= PARTY_SEEK_COOLDOWN_MS);

    if (input.force_seek && abs_drift > PARTY_DRIFT_DEADBAND_MS)
        || (abs_drift >= PARTY_DRIFT_SEEK_THRESHOLD_MS && seek_cooldown_ready)
    {
        return DriftAction::Seek {
            target_ms: input.expected_ms,
            rate: nominal_rate,
            drift_ms,
        };
    }

    if input.allow_rate_nudge {
        let delta = (drift_ms as f64 / PARTY_NUDGE_DIVISOR_MS)
            .clamp(-PARTY_NUDGE_MAX_DELTA, PARTY_NUDGE_MAX_DELTA);
        let nudged =
            (nominal_rate * (1.0 + delta)).clamp(PARTY_MIN_CLIENT_RATE, PARTY_MAX_CLIENT_RATE);
        if (nudged - nominal_rate).abs() >= 0.001 {
            return DriftAction::NudgeRate {
                rate: nudged,
                drift_ms,
            };
        }
    }

    DriftAction::Hold { rate: nominal_rate }
}

// =============================================================================================
// Reconnect Backoff
// =============================================================================================

/// Computes capped exponential backoff in milliseconds for 1-based reconnect attempt `attempt`.
/// Returns `None` once `attempt > RECONNECT_MAX_ATTEMPTS`.
pub fn reconnect_delay_ms(attempt: u32) -> Option<u64> {
    if attempt == 0 || attempt > RECONNECT_MAX_ATTEMPTS {
        return None;
    }
    let shift = (attempt - 1).min(10);
    let raw = RECONNECT_BASE_DELAY_MS.saturating_mul(1u64 << shift);
    Some(raw.min(RECONNECT_MAX_DELAY_MS))
}

// =============================================================================================
// Pure Listen Together Client State Machine
// =============================================================================================

/// Origin of an incoming [`MusicPartyRoom`] snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotSource {
    /// Response from `POST /parties`, `POST /control`, or a newly-joining `POST /join`.
    /// Its `updated_at_ms` is always freshly stamped by the server.
    HttpMutation { req_started_local_ms: i64 },
    /// Response from `GET /parties/{code}` or an idempotent reconnect `POST /join`.
    /// Its `updated_at_ms` is freshly stamped by the server only while actively playing.
    HttpSync { req_started_local_ms: i64 },
    /// Live `WsServerEvent::MusicPartyUpdated` push.
    WebSocket,
}

/// Snapshot of local playback state passed into [`PartyClientState::apply_snapshot`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LocalPlaybackView {
    pub position_ms: u64,
    pub is_playing: bool,
    pub is_buffering: bool,
    pub allow_rate_nudge: bool,
    /// When `true` (`party_local_hold`), the user paused on this device or another player
    /// (YouTube/Jellyfin) took over via the arbiter: room updates update displayed queue/state
    /// but NEVER start playback or seek/nudge audio.
    pub local_hold: bool,
}

/// Why the local client is tearing down its Listen Together session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TeardownReason {
    ExplicitLeave,
    SignOut,
    SessionExpired,
    AccessRevoked,
    PlayerClosed,
}

/// Result of attempting to rejoin a room after WebSocket reconnect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReconnectOutcome {
    Rejoined {
        room: MusicPartyRoom,
        req_started_local_ms: i64,
        local_now_ms: i64,
    },
    RoomNotFound,
    AccessForbidden,
    TransientError,
}

/// How a local transport/queue control should be routed while in or out of a room.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PartyControlRoute {
    /// Not in a Listen Together room: mutate local player normally.
    LocalPlayback,
    /// Caller may drive the room (host, or `shared_controls == true`).
    SendToParty { code: String },
    /// Caller is a guest in a host-only room.
    BlockedHostOnly,
}

/// User-facing status/toast notices produced by state transitions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PartyNotice {
    Joined { code: String, host_name: String },
    Reconnected { code: String },
    BecameHost { code: String },
    HostChanged { code: String, host_name: String },
    SharedControlsChanged { enabled: bool },
    ParticipantJoined { display_name: String },
    ParticipantLeft { display_name: String },
    LeftRoom { code: String },
    RemovedFromRoom { code: String },
    RoomEnded { code: String },
    ReconnectFailed { code: String },
}

/// Side-effect commands returned by [`PartyClientState`] for the shell/player host to execute.
#[derive(Clone, Debug, PartialEq)]
pub enum PartyEffect {
    /// Load/replace queue and seek to `start_position_ms` before playing (`autoplay`).
    SyncPlayback {
        queue: Vec<MusicQueueEntry>,
        current_index: Option<u32>,
        start_position_ms: u64,
        autoplay: bool,
        rate: f64,
    },
    /// Update queue entries/current index in place without reloading or interrupting audio.
    UpdateQueueInPlace {
        queue: Vec<MusicQueueEntry>,
        current_index: Option<u32>,
    },
    SetPlaying(bool),
    SeekMs(u64),
    SetPlaybackRate(f64),
    ClearRoom,
    SendLeaveRequest {
        code: String,
    },
    FetchRejoinRoom {
        code: String,
    },
    ScheduleReconnect {
        code: String,
        delay_ms: u64,
        attempt: u32,
    },
}

/// Result of applying a room snapshot to [`PartyClientState`].
#[derive(Clone, Debug, PartialEq)]
pub enum PartyTransition {
    /// Snapshot had a strictly older revision for the current room and was dropped.
    IgnoredStale,
    /// WebSocket snapshot repeated an already-applied revision and was dropped.
    IgnoredDuplicate,
    /// Room state advanced cleanly.
    Applied {
        room: MusicPartyRoom,
        expected_position_ms: u64,
        effects: Vec<PartyEffect>,
        notices: Vec<PartyNotice>,
    },
    /// Local user is no longer in `participants` (left, kicked, or room emptied).
    Exited {
        code: String,
        effects: Vec<PartyEffect>,
        notices: Vec<PartyNotice>,
    },
}

/// Pure Listen Together client state machine.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PartyClientState {
    local_user_id: Option<String>,
    room: Option<MusicPartyRoom>,
    last_revision: u64,
    clock: ClockOffsetEstimator,
    last_seek_at_ms: Option<i64>,
    loaded_entry_key: Option<(String, String)>,
    ws_disconnected: bool,
    reconnect_attempts: u32,
}

impl PartyClientState {
    pub fn new(local_user_id: Option<String>) -> Self {
        Self {
            local_user_id,
            ..Self::default()
        }
    }

    pub fn set_local_user_id(&mut self, user_id: Option<String>) {
        self.local_user_id = user_id;
    }

    pub fn room(&self) -> Option<&MusicPartyRoom> {
        self.room.as_ref()
    }

    pub fn room_code(&self) -> Option<&str> {
        self.room.as_ref().map(|r| r.code.as_str())
    }

    pub fn last_revision(&self) -> u64 {
        self.last_revision
    }

    pub fn clock_offset_ms(&self) -> f64 {
        self.clock.offset_ms()
    }

    pub fn is_ws_disconnected(&self) -> bool {
        self.ws_disconnected
    }

    pub fn is_host(&self) -> bool {
        let Some(me) = self.local_user_id.as_deref() else {
            return false;
        };
        self.room.as_ref().is_some_and(|r| r.host_user_id == me)
    }

    pub fn can_control(&self) -> bool {
        match self.room.as_ref() {
            None => true,
            Some(r) => r.shared_controls || self.is_host(),
        }
    }

    pub fn can_toggle_shared_controls(&self) -> bool {
        self.is_host()
    }

    pub fn control_route(&self) -> PartyControlRoute {
        match self.room.as_ref() {
            None => PartyControlRoute::LocalPlayback,
            Some(r) if r.shared_controls || self.is_host() => PartyControlRoute::SendToParty {
                code: r.code.clone(),
            },
            Some(_) => PartyControlRoute::BlockedHostOnly,
        }
    }

    /// Computes expected playback position of the active room at `local_now_ms`.
    pub fn expected_position_ms(&self, local_now_ms: i64) -> Option<u64> {
        self.room
            .as_ref()
            .map(|r| expected_position_ms(r, local_now_ms, self.clock.offset_ms()))
    }

    /// Reconciles an incoming server room snapshot against local state, handling:
    /// - strict revision ordering (dropping stale/duplicate WS frames),
    /// - clock-offset calibration from fresh server timestamps,
    /// - eviction / room-ended detection,
    /// - host handoff & participant join/leave notices,
    /// - track changes vs in-place queue edits vs smooth drift correction.
    pub fn apply_snapshot(
        &mut self,
        incoming: MusicPartyRoom,
        source: SnapshotSource,
        local_now_ms: i64,
        local_view: LocalPlaybackView,
    ) -> PartyTransition {
        let same_room = self
            .room
            .as_ref()
            .is_some_and(|cur| cur.code == incoming.code);

        if same_room {
            if incoming.revision < self.last_revision {
                return PartyTransition::IgnoredStale;
            }
            if incoming.revision == self.last_revision
                && matches!(source, SnapshotSource::WebSocket)
            {
                return PartyTransition::IgnoredDuplicate;
            }
        }

        // Check whether the local user is still a participant of this room.
        if let Some(me) = self.local_user_id.as_deref() {
            let still_member = incoming.participants.iter().any(|p| p.user_id == me);
            if !still_member {
                let code = incoming.code.clone();
                let notice = if incoming.participants.is_empty() {
                    PartyNotice::RoomEnded { code: code.clone() }
                } else {
                    PartyNotice::RemovedFromRoom { code: code.clone() }
                };
                self.reset_room_state();
                return PartyTransition::Exited {
                    code,
                    effects: vec![PartyEffect::SetPlaybackRate(1.0), PartyEffect::ClearRoom],
                    notices: vec![notice],
                };
            }
        }

        // Switching to a different room resets revision, clock, and seek cooldown.
        if !same_room && self.room.is_some() {
            self.last_revision = 0;
            self.last_seek_at_ms = None;
            self.loaded_entry_key = None;
            self.clock.reset();
            self.reconnect_attempts = 0;
        }

        // Calibrate clock offset ONLY when `updated_at_ms` is freshly stamped by the server.
        match source {
            SnapshotSource::HttpMutation {
                req_started_local_ms,
            } => {
                self.clock
                    .observe_http(incoming.updated_at_ms, req_started_local_ms, local_now_ms);
            }
            SnapshotSource::HttpSync {
                req_started_local_ms,
            } => {
                if !incoming.is_paused && !incoming.queue.is_empty() {
                    self.clock.observe_http(
                        incoming.updated_at_ms,
                        req_started_local_ms,
                        local_now_ms,
                    );
                }
            }
            SnapshotSource::WebSocket => {
                self.clock
                    .observe_one_way(incoming.updated_at_ms, local_now_ms);
            }
        }

        let prev = self.room.clone();
        let was_disconnected = self.ws_disconnected;
        self.ws_disconnected = false;
        self.reconnect_attempts = 0;

        let mut notices = Vec::new();
        match prev.as_ref() {
            None => {
                let host_name = host_display_name(&incoming);
                notices.push(PartyNotice::Joined {
                    code: incoming.code.clone(),
                    host_name,
                });
            }
            Some(old) if old.code != incoming.code => {
                let host_name = host_display_name(&incoming);
                notices.push(PartyNotice::Joined {
                    code: incoming.code.clone(),
                    host_name,
                });
            }
            Some(old) => {
                if was_disconnected {
                    notices.push(PartyNotice::Reconnected {
                        code: incoming.code.clone(),
                    });
                }
                if old.host_user_id != incoming.host_user_id {
                    if self.local_user_id.as_deref() == Some(incoming.host_user_id.as_str()) {
                        notices.push(PartyNotice::BecameHost {
                            code: incoming.code.clone(),
                        });
                    } else {
                        notices.push(PartyNotice::HostChanged {
                            code: incoming.code.clone(),
                            host_name: host_display_name(&incoming),
                        });
                    }
                }
                if old.shared_controls != incoming.shared_controls {
                    notices.push(PartyNotice::SharedControlsChanged {
                        enabled: incoming.shared_controls,
                    });
                }
                collect_participant_notices(
                    old,
                    &incoming,
                    self.local_user_id.as_deref(),
                    &mut notices,
                );
            }
        }

        let expected_ms = expected_position_ms(&incoming, local_now_ms, self.clock.offset_ms());
        let nominal_rate = room_client_rate(&incoming);
        let next_current = if incoming.queue.is_empty() {
            None
        } else {
            Some(
                incoming
                    .current_index
                    .min((incoming.queue.len() - 1) as u32),
            )
        };

        let mut effects = Vec::new();
        let prev_entry_key = prev
            .as_ref()
            .filter(|old| old.code == incoming.code)
            .and_then(active_entry_key);
        let next_entry_key = active_entry_key(&incoming);
        let is_initial_or_switched = prev.as_ref().is_none_or(|old| old.code != incoming.code);
        let track_changed = is_initial_or_switched || prev_entry_key != next_entry_key;
        let autoplay = !incoming.is_paused && !local_view.local_hold && next_current.is_some();
        let needs_load = autoplay && self.loaded_entry_key != next_entry_key;

        if track_changed || needs_load {
            self.last_seek_at_ms = Some(local_now_ms);
            if autoplay {
                self.loaded_entry_key = next_entry_key;
            } else if track_changed {
                self.loaded_entry_key = None;
            }
            effects.push(PartyEffect::SyncPlayback {
                queue: incoming.queue.clone(),
                current_index: next_current,
                start_position_ms: expected_ms,
                autoplay,
                rate: nominal_rate,
            });
        } else {
            // Same active track: check if upcoming queue entries or index shifted.
            let queue_changed = prev.as_ref().is_some_and(|old| {
                old.queue != incoming.queue || old.current_index != incoming.current_index
            });
            if queue_changed {
                effects.push(PartyEffect::UpdateQueueInPlace {
                    queue: incoming.queue.clone(),
                    current_index: next_current,
                });
            }

            // While locally held (user paused this device or another player took over),
            // room updates refresh displayed queue/state but never start playback or drive audio.
            if local_view.local_hold {
                if local_view.is_playing {
                    effects.push(PartyEffect::SetPlaying(false));
                }
            } else {
                let at_track_end =
                    !incoming.is_paused && at_or_past_track_end(&incoming, expected_ms);
                if at_track_end {
                    // Stop seeking or nudging once the projected position
                    // has reached the song's listed length (real audio can run slightly longer
                    // or shorter); restore nominal speed if room speed changed.
                    let rate_changed = prev
                        .as_ref()
                        .is_some_and(|old| old.playback_rate_bps != incoming.playback_rate_bps);
                    if rate_changed {
                        effects.push(PartyEffect::SetPlaybackRate(nominal_rate));
                    }
                } else {
                    // Detect an explicit server seek / jump vs normal elapsed playback.
                    let prev_expected_at_now = prev
                        .as_ref()
                        .map(|old| expected_position_ms(old, local_now_ms, self.clock.offset_ms()));
                    let explicit_jump = prev_expected_at_now.is_some_and(|pe| {
                        (expected_ms as i64 - pe as i64).saturating_abs()
                            >= PARTY_DRIFT_SEEK_THRESHOLD_MS
                    });
                    let force_seek = was_disconnected
                        || explicit_jump
                        || matches!(source, SnapshotSource::HttpSync { .. });

                    let drift = plan_drift_correction(DriftInput {
                        expected_ms,
                        actual_ms: local_view.position_ms,
                        nominal_rate,
                        is_paused: incoming.is_paused,
                        is_buffering: local_view.is_buffering,
                        force_seek,
                        allow_rate_nudge: local_view.allow_rate_nudge,
                        local_now_ms,
                        last_seek_at_ms: self.last_seek_at_ms,
                    });
                    match drift {
                        DriftAction::Seek {
                            target_ms, rate, ..
                        } => {
                            self.last_seek_at_ms = Some(local_now_ms);
                            effects.push(PartyEffect::SeekMs(target_ms));
                            effects.push(PartyEffect::SetPlaybackRate(rate));
                        }
                        DriftAction::NudgeRate { rate, .. } => {
                            effects.push(PartyEffect::SetPlaybackRate(rate));
                        }
                        DriftAction::Hold { rate } => {
                            // Always enforce nominal rate if room playback_rate_bps changed.
                            let rate_changed = prev.as_ref().is_some_and(|old| {
                                old.playback_rate_bps != incoming.playback_rate_bps
                            });
                            if rate_changed {
                                effects.push(PartyEffect::SetPlaybackRate(rate));
                            }
                        }
                    }
                }

                let want_playing = !incoming.is_paused && next_current.is_some();
                if want_playing != local_view.is_playing {
                    effects.push(PartyEffect::SetPlaying(want_playing));
                }
            }
        }

        self.last_revision = incoming.revision;
        self.room = Some(incoming.clone());

        PartyTransition::Applied {
            room: incoming,
            expected_position_ms: expected_ms,
            effects,
            notices,
        }
    }

    /// Periodic drift check called during playback (e.g. every `timeupdate` / 1s tick).
    ///
    /// Returns zero, one, or two effects (`SetPlaybackRate` or `SeekMs` + `SetPlaybackRate`)
    /// so playback stays tightly synced without audible stutter. Stops seeking and nudging
    /// once the projected position reaches the song's listed length.
    pub fn on_tick(
        &mut self,
        local_now_ms: i64,
        local_view: LocalPlaybackView,
        current_client_rate: f64,
    ) -> Vec<PartyEffect> {
        let Some(room) = self.room.as_ref() else {
            return Vec::new();
        };
        if room.queue.is_empty() || local_view.local_hold {
            return Vec::new();
        }
        let expected_ms = expected_position_ms(room, local_now_ms, self.clock.offset_ms());
        let nominal_rate = room_client_rate(room);
        if !room.is_paused && at_or_past_track_end(room, expected_ms) {
            if (current_client_rate - nominal_rate).abs() >= 0.005 {
                return vec![PartyEffect::SetPlaybackRate(nominal_rate)];
            }
            return Vec::new();
        }
        let action = plan_drift_correction(DriftInput {
            expected_ms,
            actual_ms: local_view.position_ms,
            nominal_rate,
            is_paused: room.is_paused,
            is_buffering: local_view.is_buffering,
            force_seek: false,
            allow_rate_nudge: local_view.allow_rate_nudge,
            local_now_ms,
            last_seek_at_ms: self.last_seek_at_ms,
        });

        let mut effects = Vec::new();
        match action {
            DriftAction::Hold { rate } => {
                if (current_client_rate - rate).abs() >= 0.005 {
                    effects.push(PartyEffect::SetPlaybackRate(rate));
                }
            }
            DriftAction::NudgeRate { rate, .. } => {
                if (current_client_rate - rate).abs() >= 0.005 {
                    effects.push(PartyEffect::SetPlaybackRate(rate));
                }
            }
            DriftAction::Seek {
                target_ms, rate, ..
            } => {
                self.last_seek_at_ms = Some(local_now_ms);
                effects.push(PartyEffect::SeekMs(target_ms));
                if (current_client_rate - rate).abs() >= 0.005 {
                    effects.push(PartyEffect::SetPlaybackRate(rate));
                }
            }
        }
        effects
    }

    /// Plans the resync effect when the user clears `party_local_hold` by pressing Play:
    /// rejoins immediately at the room's projected live position without waiting for a new WS frame.
    pub fn resume_from_local_hold(&mut self, local_now_ms: i64) -> Option<PartyEffect> {
        let room = self.room.as_ref()?;
        let expected_ms = expected_position_ms(room, local_now_ms, self.clock.offset_ms());
        let current_index = if room.queue.is_empty() {
            None
        } else {
            Some(room.current_index.min((room.queue.len() - 1) as u32))
        };
        self.last_seek_at_ms = Some(local_now_ms);
        let autoplay = !room.is_paused && current_index.is_some();
        let next_key = active_entry_key(room);
        let effect = PartyEffect::SyncPlayback {
            queue: room.queue.clone(),
            current_index,
            start_position_ms: expected_ms,
            autoplay,
            rate: room_client_rate(room),
        };
        if autoplay {
            self.loaded_entry_key = next_key;
        }
        Some(effect)
    }

    /// Marks the hub WebSocket as disconnected while keeping the local room active so audio
    /// continues uninterrupted until reconnection completes.
    pub fn on_ws_disconnected(&mut self) {
        if self.room.is_some() {
            self.ws_disconnected = true;
        }
    }

    /// Called when the hub WebSocket reconnects: requests a room rejoin/resync if active.
    pub fn on_ws_reconnected(&mut self) -> Option<PartyEffect> {
        let code = self.room.as_ref().map(|r| r.code.clone())?;
        self.reconnect_attempts = 0;
        Some(PartyEffect::FetchRejoinRoom { code })
    }

    /// Handles the result of a reconnect `POST /api/hub/music/parties/{code}/join` call.
    pub fn on_reconnect_outcome(
        &mut self,
        outcome: ReconnectOutcome,
        local_view: LocalPlaybackView,
    ) -> (Vec<PartyEffect>, Vec<PartyNotice>) {
        let Some(code) = self.room.as_ref().map(|r| r.code.clone()) else {
            return (Vec::new(), Vec::new());
        };
        match outcome {
            ReconnectOutcome::Rejoined {
                room,
                req_started_local_ms,
                local_now_ms,
            } => match self.apply_snapshot(
                room,
                SnapshotSource::HttpSync {
                    req_started_local_ms,
                },
                local_now_ms,
                local_view,
            ) {
                PartyTransition::Applied {
                    effects, notices, ..
                }
                | PartyTransition::Exited {
                    effects, notices, ..
                } => (effects, notices),
                PartyTransition::IgnoredStale | PartyTransition::IgnoredDuplicate => {
                    (Vec::new(), Vec::new())
                }
            },
            ReconnectOutcome::RoomNotFound => {
                self.reset_room_state();
                (
                    vec![PartyEffect::SetPlaybackRate(1.0), PartyEffect::ClearRoom],
                    vec![PartyNotice::RoomEnded { code }],
                )
            }
            ReconnectOutcome::AccessForbidden => {
                self.reset_room_state();
                (
                    vec![PartyEffect::SetPlaybackRate(1.0), PartyEffect::ClearRoom],
                    vec![PartyNotice::RemovedFromRoom { code }],
                )
            }
            ReconnectOutcome::TransientError => {
                self.reconnect_attempts = self.reconnect_attempts.saturating_add(1);
                if let Some(delay_ms) = reconnect_delay_ms(self.reconnect_attempts) {
                    (
                        vec![PartyEffect::ScheduleReconnect {
                            code,
                            delay_ms,
                            attempt: self.reconnect_attempts,
                        }],
                        Vec::new(),
                    )
                } else {
                    self.reset_room_state();
                    (
                        vec![PartyEffect::SetPlaybackRate(1.0), PartyEffect::ClearRoom],
                        vec![PartyNotice::ReconnectFailed { code }],
                    )
                }
            }
        }
    }

    /// Leaves the active room cleanly on explicit leave, player close, sign-out, session
    /// expiry, or access revocation.
    pub fn begin_teardown(
        &mut self,
        reason: TeardownReason,
    ) -> (Vec<PartyEffect>, Vec<PartyNotice>) {
        let Some(code) = self.room.as_ref().map(|r| r.code.clone()) else {
            return (Vec::new(), Vec::new());
        };
        self.reset_room_state();

        let mut effects = Vec::with_capacity(3);
        let send_leave = matches!(
            reason,
            TeardownReason::ExplicitLeave | TeardownReason::SignOut | TeardownReason::PlayerClosed
        );
        if send_leave {
            effects.push(PartyEffect::SendLeaveRequest { code: code.clone() });
        }
        effects.push(PartyEffect::SetPlaybackRate(1.0));
        effects.push(PartyEffect::ClearRoom);

        let notices = match reason {
            TeardownReason::ExplicitLeave => vec![PartyNotice::LeftRoom { code }],
            TeardownReason::AccessRevoked => vec![PartyNotice::RemovedFromRoom { code }],
            TeardownReason::SignOut
            | TeardownReason::SessionExpired
            | TeardownReason::PlayerClosed => Vec::new(),
        };
        (effects, notices)
    }

    fn reset_room_state(&mut self) {
        self.room = None;
        self.last_revision = 0;
        self.clock.reset();
        self.last_seek_at_ms = None;
        self.loaded_entry_key = None;
        self.ws_disconnected = false;
        self.reconnect_attempts = 0;
    }
}

fn active_entry_key(room: &MusicPartyRoom) -> Option<(String, String)> {
    let entry = room.queue.get(room.current_index as usize)?;
    Some((entry.entry_id.clone(), entry.track.track_ref.clone()))
}

fn at_or_past_track_end(room: &MusicPartyRoom, expected_ms: u64) -> bool {
    room.queue
        .get(room.current_index as usize)
        .and_then(|e| e.track.duration_ms)
        .filter(|&dur| dur > 0)
        .is_some_and(|dur| expected_ms >= dur)
}

/// Speed of a room as its button shows it: "1×", "1.25×".
fn room_rate_label(bps: u32) -> String {
    format!("{}×", f64::from(bps) / 10_000.0)
}

fn host_display_name(room: &MusicPartyRoom) -> String {
    room.participants
        .iter()
        .find(|p| p.user_id == room.host_user_id)
        .map(|p| {
            if p.display_name.trim().is_empty() {
                p.username.clone()
            } else {
                p.display_name.clone()
            }
        })
        .unwrap_or_else(|| "Host".to_string())
}

fn collect_participant_notices(
    old: &MusicPartyRoom,
    new: &MusicPartyRoom,
    local_user_id: Option<&str>,
    out: &mut Vec<PartyNotice>,
) {
    let old_ids: HashSet<&str> = old
        .participants
        .iter()
        .map(|p| p.user_id.as_str())
        .collect();
    let new_ids: HashSet<&str> = new
        .participants
        .iter()
        .map(|p| p.user_id.as_str())
        .collect();

    for p in &new.participants {
        if local_user_id != Some(p.user_id.as_str()) && !old_ids.contains(p.user_id.as_str()) {
            out.push(PartyNotice::ParticipantJoined {
                display_name: p.display_name.clone(),
            });
        }
    }
    for p in &old.participants {
        if local_user_id != Some(p.user_id.as_str()) && !new_ids.contains(p.user_id.as_str()) {
            out.push(PartyNotice::ParticipantLeft {
                display_name: p.display_name.clone(),
            });
        }
    }
}

// =============================================================================================
// Control dispatch (`send_party_control`, `leave_party`)
// =============================================================================================

thread_local! {
    /// Tracks the room code for which we already showed the host-only control toast once
    static HOST_ONLY_TOAST_ROOM: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Clears the once-per-room host-only warning flag (call on room leave/switch/teardown).
pub fn reset_host_only_notice() {
    HOST_ONLY_TOAST_ROOM.with(|slot| {
        *slot.borrow_mut() = None;
    });
}

/// Returns whether `local_user_id` is authorized to dispatch `action` to `room`.
///
/// Any room participant may send [`MusicPartyControlAction::TrackEnded`] without control
/// permission.
pub fn can_send_party_control(
    room: &MusicPartyRoom,
    local_user_id: Option<&str>,
    action: MusicPartyControlAction,
) -> bool {
    let Some(me) = local_user_id else {
        return false;
    };
    if action == MusicPartyControlAction::TrackEnded {
        return room.participants.iter().any(|p| p.user_id == me);
    }
    let is_host = room.host_user_id == me;
    if action == MusicPartyControlAction::ToggleSharedControls {
        is_host
    } else {
        is_host || room.shared_controls
    }
}

fn toast_host_only_once(app: Option<AppContext>, room_code: &str) {
    let should_toast = HOST_ONLY_TOAST_ROOM.with(|slot| {
        let mut guard = slot.borrow_mut();
        if guard.as_deref() == Some(room_code) {
            false
        } else {
            *guard = Some(room_code.to_string());
            true
        }
    });
    if should_toast {
        if let Some(a) = app {
            a.show_toast(
                "info",
                "Only the host can control this Listen Together room.",
            );
        }
    }
}

/// Sends a Listen Together control command to the server for the active room.
///
/// Uses `ctx.app_context()` (never `use_context`) so lock-screen buttons, timers, audio events,
/// and window key listeners outside a Leptos owner resolve the host identity accurately.
///
/// Feeds the authoritative HTTP reply into `ctx.apply_party_snapshot` with the request start time
/// so the player's clock offset stays calibrated and equal revisions are never dropped.
pub fn send_party_control(ctx: MusicUiContext, req: MusicPartyControlRequest) {
    let Some(room) = ctx.party.get_untracked() else {
        return;
    };
    let app = ctx.app_context();
    let local_user_id = app.and_then(|a| {
        a.session
            .with_untracked(|s| s.as_ref().map(|sess| sess.user.id.clone()))
    });
    if !can_send_party_control(&room, local_user_id.as_deref(), req.action) {
        toast_host_only_once(app, &room.code);
        return;
    }

    let code = room.code.clone();
    let req_started_local_ms = js_sys::Date::now() as i64;
    let source = if req.action == MusicPartyControlAction::TrackEnded {
        SnapshotSource::HttpSync {
            req_started_local_ms,
        }
    } else {
        SnapshotSource::HttpMutation {
            req_started_local_ms,
        }
    };
    spawn_local(async move {
        let path = format!(
            "/api/hub/music/parties/{}/control",
            encode_uri_component(&code)
        );
        let reply = api_post::<MusicPartyControlRequest, MusicPartyRoom>(&path, &req).await;
        // The user may have left, joined another room or signed out in the meantime.
        let still_in_room = ctx
            .party
            .try_with_untracked(|p| p.as_ref().is_some_and(|cur| cur.code == code))
            .unwrap_or(false);
        if !still_in_room {
            return;
        }
        match reply {
            Ok(updated) => ctx.apply_party_snapshot(updated, source),
            Err(err) if err.status == 404 => {
                reset_host_only_notice();
                ctx.party_local_hold.set(false);
                ctx.apply_party_state(None);
                if let Some(a) = app {
                    a.show_toast("warn", "The Listen Together room ended.");
                }
            }
            Err(err) => {
                if let Some(a) = app {
                    a.show_toast("bad", format!("Listen Together: {}", err.message));
                }
            }
        }
    });
}

/// Leaves the active Listen Together room: clears the room locally at once
/// and posts `/leave` to the server in the background so host handoff runs immediately.
///
/// Never modifies `ctx.playback_rate` (the user's own saved speed).
pub fn leave_party(ctx: MusicUiContext) {
    let Some(code) = ctx
        .party
        .with_untracked(|p| p.as_ref().map(|r| r.code.clone()))
    else {
        return;
    };
    reset_host_only_notice();
    ctx.party_local_hold.set(false);
    ctx.apply_party_state(None);

    spawn_local(async move {
        let path = format!(
            "/api/hub/music/parties/{}/leave",
            encode_uri_component(&code)
        );
        let _ = api_post_empty::<serde_json::Value>(&path).await;
    });
}

// =============================================================================================
// Reconnect watchdog (`PartyReconnect`)
// =============================================================================================

/// Disposition of an HTTP error returned while rejoining a Listen Together room after a
/// WebSocket drop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReconnectHttpDisposition {
    ClearNotFound,
    ClearForbidden,
    RetryTransient,
}

/// Classifies an HTTP status from `POST /api/hub/music/parties/{code}/join` during reconnect.
pub fn classify_reconnect_http_error(status: u16) -> ReconnectHttpDisposition {
    match status {
        404 => ReconnectHttpDisposition::ClearNotFound,
        403 => ReconnectHttpDisposition::ClearForbidden,
        _ => ReconnectHttpDisposition::RetryTransient,
    }
}

fn schedule_party_rejoin_attempt(
    music: MusicUiContext,
    code: String,
    expected_gen: u64,
    attempt: u32,
    gen_slot: StoredValue<u64>,
    retry_timer: StoredValue<Option<Timeout>, LocalStorage>,
) {
    if gen_slot.try_get_value() != Some(expected_gen) {
        return;
    }
    let still_same_room = music
        .party
        .with_untracked(|p| p.as_ref().is_some_and(|r| r.code == code));
    if !still_same_room {
        return;
    }

    let req_started_local_ms = js_sys::Date::now() as i64;
    spawn_local(async move {
        let path = format!(
            "/api/hub/music/parties/{}/join",
            encode_uri_component(&code)
        );
        let res = api_post_empty::<MusicPartyRoom>(&path).await;
        if gen_slot.try_get_value() != Some(expected_gen) {
            return;
        }
        let still_same = music
            .party
            .with_untracked(|p| p.as_ref().is_some_and(|r| r.code == code));
        if !still_same {
            return;
        }

        match res {
            Ok(room) => {
                let _ = retry_timer.try_set_value(None);
                music.apply_party_snapshot(
                    room,
                    SnapshotSource::HttpSync {
                        req_started_local_ms,
                    },
                );
            }
            Err(err) => match classify_reconnect_http_error(err.status) {
                ReconnectHttpDisposition::ClearNotFound => {
                    let _ = retry_timer.try_set_value(None);
                    reset_host_only_notice();
                    music.party_local_hold.set(false);
                    music.apply_party_state(None);
                    if let Some(app) = music.app_context() {
                        app.show_toast("info", "The Listen Together room ended.");
                    }
                }
                ReconnectHttpDisposition::ClearForbidden => {
                    let _ = retry_timer.try_set_value(None);
                    reset_host_only_notice();
                    music.party_local_hold.set(false);
                    music.apply_party_state(None);
                    if let Some(app) = music.app_context() {
                        app.show_toast(
                            "warn",
                            "You no longer have access to this Listen Together room.",
                        );
                    }
                }
                ReconnectHttpDisposition::RetryTransient => {
                    let next_attempt = attempt.saturating_add(1);
                    if let Some(delay_ms) = reconnect_delay_ms(next_attempt) {
                        let retry_code = code.clone();
                        let timer = Timeout::new(delay_ms as u32, move || {
                            schedule_party_rejoin_attempt(
                                music,
                                retry_code,
                                expected_gen,
                                next_attempt,
                                gen_slot,
                                retry_timer,
                            );
                        });
                        let _ = retry_timer.try_set_value(Some(timer));
                    } else {
                        let _ = retry_timer.try_set_value(None);
                        reset_host_only_notice();
                        music.party_local_hold.set(false);
                        music.apply_party_state(None);
                        if let Some(app) = music.app_context() {
                            app.show_toast("bad", "Lost connection to the Listen Together room.");
                        }
                    }
                }
            },
        }
    });
}

/// Visual-free Listen Together reconnect manager mounted once inside `<MusicPlayerHost/>`
///
/// Works on every route even when `<ListenTogetherPanel/>` is not mounted. Whenever the hub
/// WebSocket drops and reconnects while in a room, rejoins the room, feeds the reply into
/// `apply_party_snapshot`, retries every transient failure via [`reconnect_delay_ms`] (attempts
/// 1..=5), and clears the room cleanly on 404, 403, or retry exhaustion.
#[component]
pub fn PartyReconnect() -> impl IntoView {
    let Some(music) = music_ctx() else {
        return;
    };
    let Some(app) = music.app_context() else {
        return;
    };

    let gen_slot = StoredValue::new(0u64);
    let was_disconnected = StoredValue::new(false);
    let active_code = StoredValue::new(None::<String>);
    let retry_timer = StoredValue::new_local(None::<Timeout>);

    // Cancel pending retries whenever the user leaves or switches rooms.
    Effect::new(move |_| {
        let next_code = music.party.with(|p| p.as_ref().map(|r| r.code.clone()));
        let changed = active_code.try_get_value().flatten() != next_code;
        if changed {
            let _ = active_code.try_set_value(next_code);
            let _ = gen_slot.try_update_value(|g| *g = g.wrapping_add(1));
            let _ = was_disconnected.try_set_value(false);
            let _ = retry_timer.try_set_value(None);
        }
    });

    // Trigger rejoin when hub WebSocket returns after a drop while in a room.
    Effect::new(move |prev_connected: Option<bool>| {
        let connected = app.ws_connected.get();
        let current_code = music
            .party
            .with_untracked(|p| p.as_ref().map(|r| r.code.clone()));
        if let Some(code) = current_code {
            if prev_connected == Some(true) && !connected {
                let _ = was_disconnected.try_set_value(true);
                let _ = gen_slot.try_update_value(|g| *g = g.wrapping_add(1));
                let _ = retry_timer.try_set_value(None);
            } else if connected && was_disconnected.try_get_value().unwrap_or(false) {
                let _ = was_disconnected.try_set_value(false);
                let next_gen = gen_slot
                    .try_update_value(|g| {
                        *g = g.wrapping_add(1);
                        *g
                    })
                    .unwrap_or(1);
                let _ = retry_timer.try_set_value(None);
                schedule_party_rejoin_attempt(music, code, next_gen, 0, gen_slot, retry_timer);
            }
        }
        connected
    });

    on_cleanup(move || {
        let _ = gen_slot.try_update_value(|g| *g = g.wrapping_add(1));
        let _ = retry_timer.try_set_value(None);
    });
}

// =============================================================================================
// Invite Code, Room Code & Chat Share Helpers
// =============================================================================================

/// Normalizes and validates a 6-character Listen Together room code.
pub fn normalize_party_code(raw: &str) -> Option<String> {
    let code = raw.trim().to_ascii_uppercase();
    is_safe_music_party_code(&code).then_some(code)
}

/// Normalizes and validates a collaborative playlist invite code (`6..=32` safe chars).
pub fn normalize_playlist_invite_code(raw: &str) -> Option<String> {
    let code = raw.trim().to_ascii_uppercase();
    let valid = (6..=32).contains(&code.len())
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    valid.then_some(code)
}

/// Extracts an invite code from either a raw code (`ROAD26`) or a pasted `/music/join/<code>`
/// URL (relative or full origin, ignoring query/fragment suffixes).
pub fn extract_invite_code_from_input(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if let Some((_, after)) = trimmed.split_once("/music/join/") {
        after
            .split(['?', '#', '/'])
            .next()
            .unwrap_or_default()
            .trim()
    } else {
        trimmed
    };
    normalize_playlist_invite_code(candidate)
}

/// Formats a quoted lyric line ready to prefill into McHub Chat alongside a track card.
pub fn format_lyric_share_body(lyric_line: &str, track_title: &str, artist: &str) -> String {
    let line = lyric_line.trim();
    let title = track_title.trim();
    let artist = artist.trim();
    if line.is_empty() {
        return if artist.is_empty() {
            title.to_string()
        } else {
            format!("{title} — {artist}")
        };
    }
    if artist.is_empty() {
        format!("\"{line}\" — {title}")
    } else {
        format!("\"{line}\" — {title} ({artist})")
    }
}

/// Builds a colon-free [`MediaRef`] of kind [`MediaKind::Music`] for sharing a song, album,
/// artist, or playlist to Chat.
pub fn build_music_share_media_ref(
    kind: &str,
    raw_id: &str,
    title: &str,
    subtitle: Option<String>,
    year: Option<u16>,
) -> Option<MediaRef> {
    let clean_title = title.trim();
    if clean_title.is_empty() {
        return None;
    }
    let item_id = music_chat_media_id(kind, raw_id.trim())?;
    let clean_sub = subtitle
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Some(MediaRef {
        item_id: Some(item_id),
        title: clean_title.to_string(),
        kind: MediaKind::Music,
        subtitle: clean_sub,
        year: year.map(u32::from),
        tmdb_id: None,
    })
}

/// Parsed playable Music target from a Chat `MediaRef.item_id`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MusicChatTarget {
    Track(String),
    Album(String),
    Artist(String),
    Playlist(String),
}

impl MusicChatTarget {
    pub fn kind_label(&self) -> &'static str {
        match self {
            Self::Track(_) => "Song",
            Self::Album(_) => "Album",
            Self::Artist(_) => "Artist",
            Self::Playlist(_) => "Playlist",
        }
    }

    pub fn icon(&self) -> IconName {
        match self {
            Self::Track(_) => IconName::Music,
            Self::Album(_) => IconName::Disc3,
            Self::Artist(_) => IconName::Mic2,
            Self::Playlist(_) => IconName::ListMusic,
        }
    }
}

/// Parses a colon-free Chat `MediaRef.item_id` (e.g. `track_yt_dQw4w9WgXcQ`, `album_alb_demo_01`,
/// `playlist_pl_demo_collab`) into a typed [`MusicChatTarget`].
pub fn parse_music_chat_target(item_id: &str) -> Option<MusicChatTarget> {
    let href = music_media_item_href(item_id)?;
    if let Some(id) = href.strip_prefix("/music/track/").filter(|s| !s.is_empty()) {
        return Some(MusicChatTarget::Track(id.to_string()));
    }
    if let Some(id) = href.strip_prefix("/music/album/").filter(|s| !s.is_empty()) {
        return Some(MusicChatTarget::Album(id.to_string()));
    }
    if let Some(id) = href
        .strip_prefix("/music/artist/")
        .filter(|s| !s.is_empty())
    {
        return Some(MusicChatTarget::Artist(id.to_string()));
    }
    if let Some(id) = href
        .strip_prefix("/music/playlist/")
        .filter(|s| !s.is_empty())
    {
        return Some(MusicChatTarget::Playlist(id.to_string()));
    }
    None
}

/// Opens McHub Chat prefilled with a playable Music card (song, album, artist, or playlist).
pub fn share_to_chat(
    app: AppContext,
    kind: &str,
    raw_id: &str,
    title: &str,
    subtitle: Option<String>,
    year: Option<u16>,
    prefill_body: Option<String>,
) {
    if let Some(mref) = build_music_share_media_ref(kind, raw_id, title, subtitle, year) {
        app.open_discuss_with_media_ref_and_body(mref, prefill_body);
    }
}

/// Opens McHub Chat prefilled with a quoted lyric line and its playable song card.
pub fn share_lyric_to_chat(app: AppContext, track: &MusicTrack, lyric_line: &str) {
    let artist = track.artist_display();
    let body = format_lyric_share_body(lyric_line, &track.title, &artist);
    share_to_chat(
        app,
        "track",
        &track.track_ref,
        &track.title,
        (!artist.is_empty()).then_some(artist),
        track.year,
        Some(body),
    );
}

// =============================================================================================
// Playable Music Card for Chat (`MusicChatCard`)
// =============================================================================================

/// Playable Music card rendered for `MediaKind::Music` attachments in McHub Chat.
///
/// Plays songs, albums, playlists, or artist radio directly through `MusicUiContext` without
/// leaving Chat, and opens the canonical `/music/*` destination on click. Degrades safely to a
/// non-playable summary when the viewer does not have Music access.
#[component]
pub fn MusicChatCard(media: MediaRef, path: String) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();
    let busy = RwSignal::new(false);

    let music_allowed = Memo::new(move |_| {
        app.session
            .with(|s| s.as_ref().is_some_and(|sess| sess.music.allowed))
    });

    let target = media.item_id.as_deref().and_then(parse_music_chat_target);
    let kind_label = target.as_ref().map_or("Music", MusicChatTarget::kind_label);
    let kind_icon = target
        .as_ref()
        .map_or(IconName::Music, MusicChatTarget::icon);
    let kicker = match media.year {
        Some(y) => format!("{kind_label} · {y}"),
        None => kind_label.to_string(),
    };

    let track_ref_for_active = match &target {
        Some(MusicChatTarget::Track(tref)) => Some(tref.clone()),
        _ => None,
    };
    let is_this_track_playing = {
        let tref = track_ref_for_active.clone();
        Memo::new(move |_| {
            let Some(ref expected) = tref else {
                return false;
            };
            music.is_some_and(|m| {
                m.playing.get()
                    && m.queue.with(|q| {
                        q.current
                            .and_then(|idx| q.items.get(idx as usize))
                            .is_some_and(|e| e.track.track_ref == *expected)
                    })
            })
        })
    };

    let play_target = StoredValue::new(target);
    let media_title = StoredValue::new(media.title.clone());
    let media_subtitle = StoredValue::new(media.subtitle.clone());
    let media_year = media.year;

    let on_play = move |ev: web_sys::MouseEvent| {
        ev.stop_propagation();
        if busy.get_untracked() || !music_allowed.get_untracked() {
            return;
        }
        let Some(m) = music else {
            return;
        };
        let Some(tgt) = play_target.get_value() else {
            return;
        };
        match tgt {
            MusicChatTarget::Track(track_ref) => {
                let already_cur = m.queue.with_untracked(|q| {
                    q.current
                        .and_then(|idx| q.items.get(idx as usize))
                        .is_some_and(|e| e.track.track_ref == track_ref)
                });
                if already_cur {
                    m.toggle();
                    return;
                }
                let artists = media_subtitle
                    .get_value()
                    .filter(|s| !s.trim().is_empty())
                    .map(|name| vec![MusicArtistRef { id: None, name }])
                    .unwrap_or_default();
                let seed_track = MusicTrack {
                    track_ref: track_ref.clone(),
                    title: media_title.get_value(),
                    artists,
                    year: media_year.and_then(|y| u16::try_from(y).ok()),
                    ..Default::default()
                };
                m.play_now(vec![seed_track], 0, format!("chat:track:{track_ref}"));
            }
            MusicChatTarget::Album(album_id) => {
                busy.set(true);
                let ticket = m.unlock_for_upcoming_play();
                spawn_local(async move {
                    let url = format!("/api/hub/music/albums/{}", encode_uri_component(&album_id));
                    let res = api_get::<MusicAlbumPage>(&url).await;
                    let _ = busy.try_set(false);
                    if !m.is_play_wanted(ticket) {
                        return;
                    }
                    match res {
                        Ok(page) => m.play_now(page.tracks, 0, format!("chat:album:{album_id}")),
                        Err(err) => app.show_toast("bad", &err.message),
                    }
                });
            }
            MusicChatTarget::Playlist(playlist_id) => {
                busy.set(true);
                let ticket = m.unlock_for_upcoming_play();
                spawn_local(async move {
                    let url = format!(
                        "/api/hub/music/playlists/{}",
                        encode_uri_component(&playlist_id)
                    );
                    let res = api_get::<MusicPlaylistPage>(&url).await;
                    let _ = busy.try_set(false);
                    if !m.is_play_wanted(ticket) {
                        return;
                    }
                    match res {
                        Ok(page) => {
                            let tracks: Vec<MusicTrack> =
                                page.items.into_iter().map(|i| i.track).collect();
                            m.play_now(tracks, 0, format!("chat:playlist:{playlist_id}"));
                        }
                        Err(err) => app.show_toast("bad", &err.message),
                    }
                });
            }
            MusicChatTarget::Artist(artist_id) => {
                crate::pages::music::home::browse::play_artist_top_songs(app, m, artist_id);
            }
        }
    };

    let nav_path = path.clone();
    let title_display = media.title.clone();
    let title_open_aria = format!("Open {} in Music", media.title);
    let title_aria = media.title.clone();
    let subtitle_display = media.subtitle.clone().filter(|s| !s.trim().is_empty());

    view! {
        <div class="mu-chat-card" data-music-kind=kind_label.to_ascii_lowercase()>
            {move || {
                let can_play = music_allowed.get() && play_target.with_value(Option::is_some);
                if can_play {
                    let play_label = if is_this_track_playing.get() {
                        format!("Pause {}", title_aria)
                    } else {
                        format!("Play {}", title_aria)
                    };
                    view! {
                        <button
                            type="button"
                            class="mu-chat-card-play"
                            aria-label=play_label
                            aria-busy=move || busy.get().to_string()
                            disabled=move || busy.get()
                            on:click=on_play
                        >
                            {move || if is_this_track_playing.get() {
                                view! { <Icon name=IconName::Pause class="af-icon--sm" /> }.into_any()
                            } else {
                                view! { <Icon name=IconName::Play class="af-icon--sm" /> }.into_any()
                            }}
                        </button>
                    }
                    .into_any()
                } else {
                    view! {
                        <span class="mu-chat-card-badge" aria-hidden="true">
                            <Icon name=kind_icon class="af-icon--sm" />
                        </span>
                    }
                    .into_any()
                }
            }}

            <a
                href=path
                class="mu-chat-card-link"
                aria-label=title_open_aria
                on:click=move |ev: web_sys::MouseEvent| {
                    if ev.button() == 0
                        && !ev.meta_key()
                        && !ev.ctrl_key()
                        && !ev.shift_key()
                        && !ev.alt_key()
                    {
                        ev.prevent_default();
                        if music_allowed.get_untracked() {
                            app.navigate(&nav_path);
                        } else {
                            app.show_toast("info", "Music is not enabled for your account.");
                        }
                    }
                }
            >
                <span class="mu-chat-card-copy">
                    <span class="mu-chat-card-kicker">
                        <Icon name=kind_icon class="af-icon--sm" />
                        <span>{kicker}</span>
                    </span>
                    <span class="mu-chat-card-title">{title_display}</span>
                    {subtitle_display.map(|sub| view! {
                        <span class="mu-chat-card-sub">{sub}</span>
                    })}
                </span>
                <span class="mu-chat-card-open" aria-hidden="true">
                    <Icon name=IconName::ChevronRight class="af-icon--sm" />
                </span>
            </a>
        </div>
    }
}

// =============================================================================================
// Listen Together UI Panel (`ListenTogetherPanel`)
// =============================================================================================

fn participant_to_user_summary(p: &MusicPartyParticipant) -> UserSummary {
    let has_avatar = p
        .avatar_url
        .as_deref()
        .is_some_and(|u| !u.trim().is_empty());
    UserSummary {
        id: p.user_id.clone(),
        username: p.username.clone(),
        display_name: p.display_name.clone(),
        is_admin: false,
        has_avatar,
        avatar_url: p.avatar_url.clone(),
    }
}

fn party_join_url(code: &str) -> String {
    let path = format!("/music/join/{code}");
    match web_sys::window().and_then(|w| w.location().origin().ok()) {
        Some(origin) if !origin.trim().is_empty() => {
            format!("{}{path}", origin.trim_end_matches('/'))
        }
        _ => path,
    }
}

fn rate_bps_label(bps: u32) -> &'static str {
    match bps {
        7_500 => "0.75x",
        12_500 => "1.25x",
        15_000 => "1.5x",
        _ => "1x",
    }
}

/// Sends an invitation to the room to Chat, with the current song as its card.
fn share_room(app: AppContext, music: MusicUiContext, code: &str) {
    let url = party_join_url(code);
    let body = format!("Join my Listen Together room ({code}): {url}");
    let current = music.party.with_untracked(|p| {
        p.as_ref()
            .and_then(|r| r.queue.get(r.current_index as usize))
            .map(|e| e.track.clone())
    });
    if let Some(trk) = current {
        share_to_chat(
            app,
            "track",
            &trk.track_ref,
            &trk.title,
            Some(trk.artist_display()),
            trk.year,
            Some(body),
        );
    } else {
        spawn_local(async move {
            let _ = copy_to_clipboard(&body).await;
        });
        app.navigate("/discuss");
        app.show_toast("info", "Room invite copied. Paste in Chat.");
    }
}

/// Plays the song at `idx` of the shared queue for everyone.
fn jump_to(music: MusicUiContext, idx: usize) {
    send_party_control(
        music,
        MusicPartyControlRequest {
            action: MusicPartyControlAction::Jump,
            index: Some(idx as u32),
            ..Default::default()
        },
    );
}

/// The one slim row that says who may control the room.
fn shared_controls_row(on: bool, toggle: Callback<()>) -> impl IntoView {
    view! {
        <button
            type="button"
            class="mh-pref-row mu-party-toggle-row"
            role="switch"
            aria-checked=on.to_string()
            on:click=move |_| toggle.run(())
        >
            <span class="mh-pref-copy">
                <span class="mh-pref-title">"Shared Controls"</span>
                <span class="mh-pref-hint">
                    "Everyone in the room can play, pause, skip and change the queue."
                </span>
            </span>
            <span class=if on { "mh-switch mh-switch--on" } else { "mh-switch" } aria-hidden="true">
                <span class="mh-switch-thumb"></span>
            </span>
        </button>
    }
}

/// "…" of a song in the shared queue.
#[component]
fn RoomQueueMenu(
    #[prop(into)] title: String,
    idx: usize,
    entry_id: String,
    entry_ids: StoredValue<Vec<String>>,
    /// Entry whose menu is open. It lives outside the list, which is drawn anew on every update.
    open_entry: RwSignal<Option<String>>,
) -> impl IntoView {
    let Some(music) = music_ctx() else {
        return ().into_any();
    };
    let trigger_ref = NodeRef::<leptos::html::Button>::new();
    let placement = RwSignal::new(MenuPlacement::default());
    let label = format!("More options for {title}");
    let entry_id = StoredValue::new(entry_id);
    let is_open = Memo::new(move |_| {
        entry_id.with_value(|id| open_entry.with(|open| open.as_deref() == Some(id.as_str())))
    });
    let last = entry_ids.with_value(Vec::len).saturating_sub(1);
    Effect::new(move |_| {
        if is_open.get() {
            if let Some(btn) = trigger_ref.get() {
                placement.set(menu_placement(&btn));
            }
        }
    });
    let move_by = move |to: usize| {
        open_entry.set(None);
        let mut ids = entry_ids.get_value();
        if idx < ids.len() && to < ids.len() {
            ids.swap(idx, to);
            send_party_control(
                music,
                MusicPartyControlRequest {
                    action: MusicPartyControlAction::QueueReorder,
                    entry_ids: Some(ids),
                    ..Default::default()
                },
            );
        }
    };
    view! {
        <div class="mu-menu-wrap" data-mu-track-menu="1">
            <button
                node_ref=trigger_ref
                type="button"
                class="af-v2-icon-btn mu-touch-btn mu-party-q-more"
                data-variant="ghost"
                data-testid=format!("party-q-more-{idx}")
                aria-haspopup="menu"
                aria-expanded=move || is_open.get().to_string()
                aria-label=label
                on:click=move |ev| {
                    ev.stop_propagation();
                    let next = (!is_open.get_untracked()).then(|| entry_id.get_value());
                    open_entry.set(next);
                }
            >
                <Icon name=IconName::MoreHorizontal class="af-icon--sm" />
            </button>
            <Show when=move || is_open.get()>
                <MenuSheetPortal
                    placement=placement.into()
                    trigger_ref=trigger_ref
                    title=title.clone()
                    aria_label="Song in the shared queue"
                    menu_class="mu-head-menu"
                    on_close=Callback::new(move |()| {
                        let _ = open_entry.try_set(None);
                    })
                >
                    <button
                        type="button"
                        class="mh-menu-item"
                        role="menuitem"
                        on:click=move |_| {
                            open_entry.set(None);
                            jump_to(music, idx);
                        }
                    >
                        <Icon name=IconName::Play class="af-icon--sm" />
                        <span>"Play now"</span>
                    </button>
                    {(idx > 0).then(|| view! {
                        <button
                            type="button"
                            class="mh-menu-item"
                            role="menuitem"
                            on:click=move |_| move_by(idx - 1)
                        >
                            <Icon name=IconName::ArrowUp class="af-icon--sm" />
                            <span>"Move up"</span>
                        </button>
                    })}
                    {(idx < last).then(|| view! {
                        <button
                            type="button"
                            class="mh-menu-item"
                            role="menuitem"
                            on:click=move |_| move_by(idx + 1)
                        >
                            <Icon name=IconName::ArrowDown class="af-icon--sm" />
                            <span>"Move down"</span>
                        </button>
                    })}
                    <div class="mh-menu-divider" role="separator"></div>
                    <button
                        type="button"
                        class="mh-menu-item"
                        data-tone="bad"
                        role="menuitem"
                        on:click=move |_| {
                            open_entry.set(None);
                            send_party_control(
                                music,
                                MusicPartyControlRequest {
                                    action: MusicPartyControlAction::QueueRemove,
                                    entry_id: Some(entry_id.get_value()),
                                    ..Default::default()
                                },
                            );
                        }
                    >
                        <Icon name=IconName::Trash2 class="af-icon--sm" />
                        <span>"Remove from queue"</span>
                    </button>
                </MenuSheetPortal>
            </Show>
        </div>
    }
    .into_any()
}

/// Listen Together room view & controls.
///
/// Pure view over `MusicUiContext`: holds no `PartyClientState`, never seeks or changes playback
/// rate, and emits no room-transition notices (all sync, drift, notices, and reconnect logic live
/// in the player host and [`PartyReconnect`]). Keeps only a display-only 1-second clock derived
/// from `expected_position_ms(&room, now, music.party_clock_offset_ms())`.
#[component]
pub fn ListenTogetherPanel() -> impl IntoView {
    let app = crate::app();
    let Some(music) = music_ctx() else {
        return view! { <div></div> }.into_any();
    };

    let me_id = Memo::new(move |_| {
        app.session
            .with(|s| s.as_ref().map(|sess| sess.user.id.clone()))
    });

    let live_pos_ms = RwSignal::new(0u64);
    let active_rooms = RwSignal::new(Vec::<MusicPartyRoom>::new());
    let join_input = RwSignal::new(String::new());
    let join_error = RwSignal::new(None::<String>);
    let create_error = RwSignal::new(None::<String>);
    let create_shared = RwSignal::new(false);
    let busy = RwSignal::new(false);
    let copied_code = RwSignal::new(false);
    let display_clock = StoredValue::new_local(None::<Interval>);
    let invite_open = RwSignal::new(false);
    let queue_menu = RwSignal::new(None::<String>);
    let speed_menu_open = RwSignal::new(false);
    let speed_trigger_ref = NodeRef::<leptos::html::Button>::new();
    let speed_placement = RwSignal::new(MenuPlacement::default());

    Effect::new(move |prev: Option<bool>| {
        let is_open = speed_menu_open.get();
        if is_open && prev != Some(true) {
            if let Some(btn) = speed_trigger_ref.get_untracked() {
                speed_placement.set(menu_placement(&btn));
            }
        }
        is_open
    });

    // Hydrate any room this user is already a participant in when not attached yet.
    Effect::new(move |_| {
        let _ = me_id.get();
        if music.party.with_untracked(Option::is_none) {
            spawn_local(async move {
                if let Ok(rooms) = api_get::<Vec<MusicPartyRoom>>("/api/hub/music/parties").await {
                    let _ = active_rooms.try_set(rooms);
                }
            });
        }
    });

    // Display-only 1-second clock for the elapsed timestamp readout (never seeks or changes speed).
    Effect::new(move |_| {
        let room_opt = music.party.get();
        match room_opt {
            Some(room) => {
                let now_ms = js_sys::Date::now() as i64;
                let exp = expected_position_ms(&room, now_ms, music.party_clock_offset_ms());
                let _ = live_pos_ms.try_set(exp);

                let interval = Interval::new(1_000, move || {
                    let now = js_sys::Date::now() as i64;
                    let exp_now = music.party.with_untracked(|p| {
                        p.as_ref()
                            .map(|r| expected_position_ms(r, now, music.party_clock_offset_ms()))
                            .unwrap_or(0)
                    });
                    let _ = live_pos_ms.try_set(exp_now);
                });
                let _ = display_clock.try_set_value(Some(interval));
            }
            None => {
                let _ = display_clock.try_set_value(None);
                let _ = live_pos_ms.try_set(0);
            }
        }
    });

    on_cleanup(move || {
        let _ = display_clock.try_set_value(None);
    });

    let start_room = move |_| {
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        create_error.set(None);
        music.unlock_for_upcoming_play();
        let q = music.queue.get_untracked();
        let pos = music.position_ms.get_untracked();
        let req = MusicPartyCreateRequest {
            queue: q.items,
            current_index: q.current.unwrap_or(0),
            position_ms: pos,
            shared_controls: create_shared.get_untracked(),
        };
        let req_started_local_ms = js_sys::Date::now() as i64;
        spawn_local(async move {
            let res =
                api_post::<MusicPartyCreateRequest, MusicPartyRoom>("/api/hub/music/parties", &req)
                    .await;
            let _ = busy.try_set(false);
            match res {
                Ok(room) => {
                    if music.party_local_hold.try_set(false).is_none() {
                        reset_host_only_notice();
                        music.apply_party_snapshot(
                            room,
                            SnapshotSource::HttpMutation {
                                req_started_local_ms,
                            },
                        );
                    }
                    let _ = active_rooms.try_set(Vec::new());
                }
                Err(err) => {
                    let _ = create_error.try_set(Some(err.message));
                }
            }
        });
    };

    let join_by_code = move |raw: String| {
        if busy.get_untracked() {
            return;
        }
        let extracted =
            extract_invite_code_from_input(&raw).unwrap_or_else(|| raw.trim().to_string());
        let Some(code) = normalize_party_code(&extracted) else {
            join_error.set(Some(
                "Enter a 6-character Listen Together room code (for example, MCHUB2).".to_string(),
            ));
            return;
        };
        busy.set(true);
        join_error.set(None);
        music.unlock_for_upcoming_play();
        let req_started_local_ms = js_sys::Date::now() as i64;
        spawn_local(async move {
            let url = format!(
                "/api/hub/music/parties/{}/join",
                encode_uri_component(&code)
            );
            let res = api_post_empty::<MusicPartyRoom>(&url).await;
            let _ = busy.try_set(false);
            match res {
                Ok(room) => {
                    if music.party_local_hold.try_set(false).is_none() {
                        reset_host_only_notice();
                        music.apply_party_snapshot(
                            room,
                            SnapshotSource::HttpMutation {
                                req_started_local_ms,
                            },
                        );
                    }
                    let _ = join_input.try_set(String::new());
                    let _ = active_rooms.try_set(Vec::new());
                }
                Err(err) => {
                    let _ = join_error.try_set(Some(err.message.clone()));
                }
            }
        });
    };

    // Code, link and share buttons of the room, for the block shown while you are alone and for the
    // Invite button.
    let invite_details = move |code: String| {
        let code = StoredValue::new(code);
        view! {
            <div class="mu-party-invite-details">
                <span class="mu-code-badge" data-testid="party-code">{code.get_value()}</span>
                <div class="mu-party-invite-actions">
                    <button
                        type="button"
                        class="af-v2-btn"
                        on:click=move |_| {
                            let c = code.get_value();
                            spawn_local(async move {
                                if copy_to_clipboard(&c).await {
                                    let _ = copied_code.try_set(true);
                                    app.show_toast("ok", format!("Room code {c} copied."));
                                }
                            });
                        }
                    >
                        <Icon name=IconName::Copy class="af-icon--sm" />
                        <span>{move || if copied_code.get() { "Copied" } else { "Copy Code" }}</span>
                    </button>
                    <button
                        type="button"
                        class="af-v2-btn"
                        on:click=move |_| {
                            let url = party_join_url(&code.get_value());
                            spawn_local(async move {
                                if copy_to_clipboard(&url).await {
                                    app.show_toast("ok", "Join link copied.");
                                }
                            });
                        }
                    >
                        <Icon name=IconName::Link class="af-icon--sm" />
                        <span>"Copy Link"</span>
                    </button>
                    <button
                        type="button"
                        class="af-v2-btn"
                        on:click=move |_| share_room(app, music, &code.get_value())
                    >
                        <Icon name=IconName::Share2 class="af-icon--sm" />
                        <span>"Share"</span>
                    </button>
                </div>
            </div>
        }
    };

    let room_favorite = move || music.current_track().is_some_and(|t| t.state.favorite);

    view! {
        <section class="mu-party-card" aria-label="Listen Together">
            {move || match music.party.get() {
                None => view! {
                    <div class="mu-party-idle">
                        {move || {
                            let existing = active_rooms.get();
                            (!existing.is_empty()).then(|| view! {
                                <div class="mu-party-resume-list">
                                    {existing.into_iter().map(|r| {
                                        let code = r.code.clone();
                                        let code_click = code.clone();
                                        let count = r.participants.len();
                                        view! {
                                            <button
                                                type="button"
                                                class="mu-party-resume-row"
                                                on:click=move |_| join_by_code(code_click.clone())
                                            >
                                                <Dot tone="ok" />
                                                <span class="mu-code-badge">{code}</span>
                                                <span class="mu-party-resume-meta">
                                                    {format!("{count} listening now · Rejoin")}
                                                </span>
                                                <Icon name=IconName::ChevronRight class="af-icon--sm" />
                                            </button>
                                        }
                                    }).collect_view()}
                                </div>
                            })
                        }}

                        <div class="mu-party-idle-row">
                            <div class="mu-party-start-box">
                                <div class="mu-party-intro">
                                    <h2 class="mu-sec-title">"Listen Together"</h2>
                                    <p class="mu-party-note">"Everyone hears the same song at the same moment."</p>
                                </div>
                                <button
                                    type="button"
                                    class="af-v2-btn-primary"
                                    disabled=move || busy.get()
                                    on:click=start_room
                                >
                                    <Icon name=IconName::Headphones class="af-icon--sm" />
                                    <span>"Start Listen Together"</span>
                                </button>
                                {move || create_error.get().map(|err| view! {
                                    <p class="mu-inline-error" role="alert">{err}</p>
                                })}
                                {move || {
                                    let on = create_shared.get();
                                    shared_controls_row(on, Callback::new(move |()| create_shared.set(!on)))
                                }}
                            </div>

                            <form
                                class="mu-party-join-form"
                                on:submit=move |ev: web_sys::SubmitEvent| {
                                    ev.prevent_default();
                                    join_by_code(join_input.get_untracked());
                                }
                            >
                                <div class="mu-party-intro">
                                    <h2 class="mu-sec-title">"Join a Room"</h2>
                                    <p class="mu-party-note">"Someone in the room can send you its code or link."</p>
                                </div>
                                <label class="mu-sr-only" for="mu-party-code-input">
                                    "Join with a room code or link"
                                </label>
                                <div class="mu-party-join-row">
                                    <input
                                        id="mu-party-code-input"
                                        type="text"
                                        class="af-v2-input mu-party-code-input"
                                        placeholder="Room code or link"
                                        maxlength="128"
                                        autocomplete="off"
                                        prop:value=move || join_input.get()
                                        on:input=move |ev| {
                                            join_input.set(event_target_value(&ev));
                                            if join_error.with_untracked(Option::is_some) {
                                                join_error.set(None);
                                            }
                                        }
                                    />
                                    <button
                                        type="submit"
                                        class="af-v2-btn-primary"
                                        disabled=move || {
                                            busy.get() || join_input.with(|s| s.trim().is_empty())
                                        }
                                    >
                                        "Join Room"
                                    </button>
                                </div>
                                {move || join_error.get().map(|err| view! {
                                    <p class="mu-inline-error" role="alert">{err}</p>
                                })}
                            </form>
                        </div>
                    </div>
                }
                .into_any(),

                Some(room) => {
                    let code = room.code.clone();
                    let me = me_id.get();
                    let am_host = me.as_deref() == Some(room.host_user_id.as_str());
                    let can_ctrl = am_host || room.shared_controls;
                    let shared_on = room.shared_controls;
                    let room_paused = room.is_paused;
                    let rate_bps = room.playback_rate_bps;
                    let cur_idx = room.current_index as usize;
                    let current_entry = room.queue.get(cur_idx).cloned();
                    let queue_len = room.queue.len();
                    let queue_entries = room.queue.clone();
                    let listed: Vec<String> =
                        room.queue.iter().map(|e| e.track.track_ref.clone()).collect();
                    let entry_ids = StoredValue::new(
                        room.queue.iter().map(|e| e.entry_id.clone()).collect::<Vec<String>>(),
                    );
                    let participants = room.participants.clone();
                    let alone = participants.len() <= 1;
                    let host_name = participants
                        .iter()
                        .find(|p| p.is_host)
                        .map(|p| p.display_name.clone())
                        .unwrap_or_default();
                    let cur_track_ref = current_entry.as_ref().map(|e| e.track.track_ref.clone());
                    let cur_meta_dur_ms = current_entry
                        .as_ref()
                        .and_then(|e| e.track.duration_ms)
                        .unwrap_or(0);
                    let effective_cur_dur_ms = Signal::derive(move || {
                        let live_d = music.duration_ms.get();
                        let same_track = cur_track_ref.as_deref().is_some_and(|tref| {
                            music.queue.with(|q| {
                                q.current
                                    .and_then(|c| q.items.get(c as usize))
                                    .is_some_and(|e| e.track.track_ref == tref)
                            })
                        });
                        // The player may still hold the song before this one.
                        if cur_meta_dur_ms == 0 && same_track {
                            live_d
                        } else {
                            cur_meta_dur_ms
                        }
                    });

                    view! {
                        <div class="mu-party-live" data-alone=alone.to_string()>
                            <div class="mu-party-stage">
                                {match current_entry.as_ref() {
                                    Some(entry) => view! {
                                        <div class="mu-party-now">
                                            <button
                                                type="button"
                                                class="mu-party-now-cover"
                                                aria-label="Open the player"
                                                on:click=move |_| music.open_now_playing()
                                            >
                                                <MusicArtwork
                                                    art=entry.track.art.clone()
                                                    alt=entry.track.title.clone()
                                                    size=160
                                                />
                                            </button>
                                            <div class="mu-party-now-copy">
                                                <p class="mu-party-state">
                                                    {move || {
                                                        let (tone, text) = if !app.ws_connected.get() {
                                                            ("warn", "Reconnecting…")
                                                        } else if music.party_local_hold.get() {
                                                            ("warn", "Paused on this device only")
                                                        } else if room_paused {
                                                            ("neutral", "Paused for everyone")
                                                        } else {
                                                            ("ok", "Playing for everyone")
                                                        };
                                                        view! {
                                                            <Dot tone=tone />
                                                            <span>{text}</span>
                                                        }
                                                    }}
                                                </p>
                                                <h2 class="mu-party-now-title">
                                                    {entry.track.title.clone()}
                                                    {entry.track.explicit.then(|| view! { "\u{a0}" <ExplicitBadge /> })}
                                                </h2>
                                                <p class="mu-party-now-sub">{entry.track.artist_display()}</p>
                                            </div>
                                        </div>
                                    }
                                    .into_any(),
                                    None => view! {
                                        <div class="mu-party-now-empty">
                                            <p class="mu-party-now-title">"No song yet"</p>
                                            <p class="mu-party-note">
                                                {if can_ctrl {
                                                    "Play a song and everyone in the room hears it."
                                                } else {
                                                    "The music starts when the host plays a song."
                                                }}
                                            </p>
                                            {can_ctrl.then(|| view! {
                                                <button
                                                    type="button"
                                                    class="af-v2-btn-primary"
                                                    on:click=move |_| app.navigate("/music")
                                                >
                                                    "Find Music"
                                                </button>
                                            })}
                                        </div>
                                    }
                                    .into_any(),
                                }}

                                {current_entry.is_some().then(|| {
                                    let pct = move || {
                                        let dur = effective_cur_dur_ms.get();
                                        if dur == 0 {
                                            0.0f64
                                        } else {
                                            ((live_pos_ms.get() as f64 / dur as f64) * 100.0).clamp(0.0, 100.0)
                                        }
                                    };
                                    let on_seek_click = move |ev: web_sys::MouseEvent| {
                                        if !can_ctrl {
                                            return;
                                        }
                                        let dur = effective_cur_dur_ms.get_untracked();
                                        if dur == 0 {
                                            return;
                                        }
                                        let Some(el) = ev
                                            .current_target()
                                            .and_then(|t| t.dyn_into::<web_sys::HtmlElement>().ok())
                                        else {
                                            return;
                                        };
                                        let rect = el.get_bounding_client_rect();
                                        if rect.width() <= 0.0 {
                                            return;
                                        }
                                        let frac = ((f64::from(ev.client_x()) - rect.left()) / rect.width()).clamp(0.0, 1.0);
                                        let ms = (frac * dur as f64).round() as u64;
                                        send_party_control(
                                            music,
                                            MusicPartyControlRequest {
                                                action: MusicPartyControlAction::Seek,
                                                position_ms: Some(ms),
                                                ..Default::default()
                                            },
                                        );
                                    };
                                    let on_seek_keydown = move |ev: web_sys::KeyboardEvent| {
                                        if !can_ctrl {
                                            return;
                                        }
                                        let dur = effective_cur_dur_ms.get_untracked();
                                        if dur == 0 {
                                            return;
                                        }
                                        let cur = live_pos_ms.get_untracked().min(dur);
                                        let next = match ev.key().as_str() {
                                            "ArrowRight" | "ArrowUp" => Some(cur.saturating_add(5_000).min(dur)),
                                            "ArrowLeft" | "ArrowDown" => Some(cur.saturating_sub(5_000)),
                                            "Home" => Some(0),
                                            "End" => Some(dur),
                                            _ => None,
                                        };
                                        if let Some(ms) = next {
                                            ev.prevent_default();
                                            send_party_control(
                                                music,
                                                MusicPartyControlRequest {
                                                    action: MusicPartyControlAction::Seek,
                                                    position_ms: Some(ms),
                                                    ..Default::default()
                                                },
                                            );
                                        }
                                    };
                                    if can_ctrl {
                                        view! {
                                            <div
                                                class="mu-party-progress mu-party-progress--seekable"
                                                role="slider"
                                                tabindex="0"
                                                aria-label="Room playback position"
                                                aria-valuemin="0"
                                                aria-valuemax=move || effective_cur_dur_ms.get().to_string()
                                                aria-valuenow=move || live_pos_ms.get().min(effective_cur_dur_ms.get()).to_string()
                                                aria-valuetext=move || {
                                                    let d = effective_cur_dur_ms.get();
                                                    let p = if d > 0 { live_pos_ms.get().min(d) } else { live_pos_ms.get() };
                                                    format!("{} of {}", format_duration_ms(p), format_duration_ms(d))
                                                }
                                                on:click=on_seek_click
                                                on:keydown=on_seek_keydown
                                            >
                                                <div class="mu-party-progress-track" aria-hidden="true">
                                                    <div
                                                        class="mu-party-progress-fill"
                                                        style:width=move || format!("{:.2}%", pct())
                                                    ></div>
                                                </div>
                                            </div>
                                        }.into_any()
                                    } else {
                                        view! {
                                            <div
                                                class="mu-party-progress"
                                                role="progressbar"
                                                aria-label="Room playback position"
                                                aria-valuemin="0"
                                                aria-valuemax=move || effective_cur_dur_ms.get().to_string()
                                                aria-valuenow=move || live_pos_ms.get().min(effective_cur_dur_ms.get()).to_string()
                                            >
                                                <div class="mu-party-progress-track" aria-hidden="true">
                                                    <div
                                                        class="mu-party-progress-fill"
                                                        style:width=move || format!("{:.2}%", pct())
                                                    ></div>
                                                </div>
                                            </div>
                                        }.into_any()
                                    }
                                })}
                                {(current_entry.is_some()).then(|| view! {
                                    <div class="mu-party-times" aria-hidden="true">
                                        <span>
                                            {move || {
                                                let dur = effective_cur_dur_ms.get();
                                                let pos = live_pos_ms.get();
                                                format_duration_ms(if dur > 0 { pos.min(dur) } else { pos })
                                            }}
                                        </span>
                                        {(rate_bps != 10_000).then(|| view! { <span>{rate_bps_label(rate_bps)}</span> })}
                                        <span>
                                            {move || {
                                                let dur = effective_cur_dur_ms.get();
                                                if dur > 0 { format_duration_ms(dur) } else { String::new() }
                                            }}
                                        </span>
                                    </div>
                                })}

                                {(current_entry.is_some()).then(|| view! {
                                <div class="mu-party-controls" aria-label="Listen Together controls">
                                    {can_ctrl.then(|| view! {
                                        <button
                                            type="button"
                                            class="af-v2-icon-btn mu-touch-btn"
                                            data-variant="ghost"
                                            aria-label="Previous song for room"
                                            disabled=queue_len == 0
                                            on:click=move |_| {
                                                send_party_control(
                                                    music,
                                                    MusicPartyControlRequest {
                                                        action: MusicPartyControlAction::Prev,
                                                        ..Default::default()
                                                    },
                                                );
                                            }
                                        >
                                            <Icon name=IconName::SkipBack class="mu-icon-solid" />
                                        </button>
                                        {if room_paused {
                                            view! {
                                                <button
                                                    type="button"
                                                    class="af-v2-btn-primary"
                                                    disabled=queue_len == 0
                                                    on:click=move |_| {
                                                        bridge::unlock_audio_for_gesture(false);
                                                        music.party_local_hold.set(false);
                                                        send_party_control(
                                                            music,
                                                            MusicPartyControlRequest {
                                                                action: MusicPartyControlAction::Play,
                                                                ..Default::default()
                                                            },
                                                        );
                                                    }
                                                >
                                                    <Icon name=IconName::Play class="af-icon--sm" />
                                                    <span>"Play for Everyone"</span>
                                                </button>
                                            }
                                            .into_any()
                                        } else {
                                            view! {
                                                <button
                                                    type="button"
                                                    class="af-v2-btn-primary"
                                                    on:click=move |_| {
                                                        send_party_control(
                                                            music,
                                                            MusicPartyControlRequest {
                                                                action: MusicPartyControlAction::Pause,
                                                                ..Default::default()
                                                            },
                                                        );
                                                    }
                                                >
                                                    <Icon name=IconName::Pause class="af-icon--sm" />
                                                    <span>"Pause for Everyone"</span>
                                                </button>
                                            }
                                            .into_any()
                                        }}
                                        <button
                                            type="button"
                                            class="af-v2-icon-btn mu-touch-btn"
                                            data-variant="ghost"
                                            aria-label="Next song for room"
                                            disabled=queue_len == 0
                                            on:click=move |_| {
                                                send_party_control(
                                                    music,
                                                    MusicPartyControlRequest {
                                                        action: MusicPartyControlAction::Next,
                                                        ..Default::default()
                                                    },
                                                );
                                            }
                                        >
                                            <Icon name=IconName::SkipForward class="mu-icon-solid" />
                                        </button>
                                    })}

                                    {(!room_paused).then(|| view! {
                                        <Show
                                            when=move || music.party_local_hold.get()
                                            fallback=move || view! {
                                                <button
                                                    type="button"
                                                    class="af-v2-btn"
                                                    on:click=move |_| {
                                                        music.party_local_hold.set(true);
                                                        music.pause();
                                                    }
                                                >
                                                    <Icon name=IconName::Pause class="af-icon--sm" />
                                                    <span>"Pause Here"</span>
                                                </button>
                                            }
                                        >
                                            <button
                                                type="button"
                                                class="af-v2-btn"
                                                data-tone="accent"
                                                on:click=move |_| {
                                            if let Some(cur) = music.party.get_untracked() {
                                                bridge::unlock_audio_for_gesture(false);
                                                music.party_local_hold.set(false);
                                                music.apply_party_snapshot(
                                                    cur,
                                                    SnapshotSource::HttpSync {
                                                        req_started_local_ms: 0,
                                                    },
                                                );
                                            }
                                                }
                                            >
                                                <Icon name=IconName::Play class="af-icon--sm" />
                                                <span>"Rejoin Live"</span>
                                            </button>
                                        </Show>
                                    })}

                                    {can_ctrl.then(|| view! {
                                        <div class="mu-menu-wrap" data-mu-track-menu="1">
                                            <button
                                                node_ref=speed_trigger_ref
                                                type="button"
                                                class="af-v2-btn mu-party-speed"
                                                aria-haspopup="menu"
                                                aria-expanded=move || speed_menu_open.get().to_string()
                                                aria-label=format!("Room playback speed, {}", room_rate_label(rate_bps))
                                                title="Playback speed"
                                                on:click=move |ev| {
                                                    ev.stop_propagation();
                                                    speed_menu_open.update(|v| *v = !*v);
                                                }
                                                on:keydown=move |ev| {
                                                    if matches!(ev.key().as_str(), "ArrowDown" | "ArrowUp")
                                                        && !speed_menu_open.get_untracked()
                                                    {
                                                        ev.prevent_default();
                                                        ev.stop_propagation();
                                                        speed_menu_open.set(true);
                                                    }
                                                }
                                            >
                                                <Icon name=IconName::Gauge class="af-icon--sm" />
                                                <span>{room_rate_label(rate_bps)}</span>
                                            </button>
                                            <Show when=move || speed_menu_open.get()>
                                                <MenuSheetPortal
                                                    placement=speed_placement.into()
                                                    trigger_ref=speed_trigger_ref
                                                    title="Playback speed"
                                                    aria_label="Room playback speed"
                                                    menu_class="mu-head-menu"
                                                    on_close=Callback::new(move |()| {
                                                        let _ = speed_menu_open.try_set(false);
                                                    })
                                                >
                                                        {[(7500u32, "0.75x"), (10_000, "1x (Normal)"), (12_500, "1.25x"), (15_000, "1.5x")]
                                                            .into_iter()
                                                            .map(|(bps, lbl)| {
                                                                let active_rate = rate_bps == bps;
                                                                view! {
                                                                    <button
                                                                        type="button"
                                                                        class="mh-menu-item"
                                                                        role="menuitemradio"
                                                                        aria-checked=active_rate.to_string()
                                                                        on:click=move |_| {
                                                                            speed_menu_open.set(false);
                                                                            send_party_control(
                                                                                music,
                                                                                MusicPartyControlRequest {
                                                                                    action: MusicPartyControlAction::SetRate,
                                                                                    playback_rate_bps: Some(bps),
                                                                                    ..Default::default()
                                                                                },
                                                                            );
                                                                        }
                                                                    >
                                                                        {active_rate.then(|| view! {
                                                                            <Icon name=IconName::Check class="af-icon--sm" />
                                                                        })}
                                                                        <span>{lbl}</span>
                                                                    </button>
                                                                }
                                                            })
                                                            .collect_view()}
                                                </MenuSheetPortal>
                                            </Show>
                                        </div>
                                    })}

                                    <div class="mu-party-own">
                                        <button
                                            type="button"
                                            class="af-v2-btn mu-party-own-fav"
                                            disabled=move || music.favorite_busy.get()
                                            aria-pressed=move || room_favorite().to_string()
                                            on:click=move |_| music.toggle_favorite_current()
                                        >
                                            <Icon name=IconName::Heart class="af-icon--sm" />
                                            <span>{move || if room_favorite() { "Favorited" } else { "Favorite" }}</span>
                                        </button>
                                        <button
                                            type="button"
                                            class="af-v2-btn"
                                            on:click=move |_| {
                                                music.queue_drawer_open.set(false);
                                                music.lyrics_open.set(true);
                                                music.open_now_playing();
                                            }
                                        >
                                            <Icon name=IconName::Quote class="af-icon--sm" />
                                            <span>"Lyrics"</span>
                                        </button>
                                        {(!music.is_apple_mobile).then(|| view! {
                                            <VolumeControl music=music class="" />
                                        })}
                                    </div>
                                </div>
                                })}
                            </div>

                            {alone.then(|| view! {
                                <section class="mu-party-invite" aria-label="Invite">
                                    <h3 class="mu-party-heading">"Invite someone to listen with you"</h3>
                                    {invite_details(code.clone())}
                                </section>
                            })}

                            <section class="mu-party-queue" aria-label="Shared queue">
                                <div class="mu-party-queue-head">
                                    <h3 class="mu-party-heading">"Shared Queue"</h3>
                                    <span class="mu-party-note">
                                        {match queue_len {
                                            0 => String::new(),
                                            1 => "1 song".to_string(),
                                            n => format!("{n} songs"),
                                        }}
                                    </span>
                                    {move || {
                                        let trk = music
                                            .current_track()
                                            .filter(|t| can_ctrl && !listed.contains(&t.track_ref))?;
                                        Some(view! {
                                            <button
                                                type="button"
                                                class="mu-lib-side-action"
                                                on:click=move |_| {
                                                    let entry = MusicQueueEntry {
                                                        entry_id: format!("p_{}", js_sys::Date::now() as u64),
                                                        track: trk.clone(),
                                                        source: "party".to_string(),
                                                    };
                                                    send_party_control(
                                                        music,
                                                        MusicPartyControlRequest {
                                                            action: MusicPartyControlAction::QueueAdd,
                                                            entry: Some(entry),
                                                            ..Default::default()
                                                        },
                                                    );
                                                }
                                            >
                                                "Add Current Song"
                                            </button>
                                        })
                                    }}
                                </div>

                                {if queue_entries.is_empty() {
                                    view! {
                                        <p class="mu-party-note">"Songs you play or add show up here for everyone."</p>
                                    }
                                    .into_any()
                                } else {
                                    view! {
                                        <ol class="mu-party-queue-list">
                                            {queue_entries
                                                .into_iter()
                                                .enumerate()
                                                .map(|(idx, entry)| {
                                                    let is_cur = idx == cur_idx;
                                                    let meta_dur = entry
                                                        .track
                                                        .duration_ms
                                                        .map(format_duration_ms)
                                                        .unwrap_or_default();
                                                    let title = entry.track.title.clone();
                                                    view! {
                                                        <li class=if is_cur { "mu-party-q-row mu-party-q-row--active" } else { "mu-party-q-row" }>
                                                            <button
                                                                type="button"
                                                                class="mu-party-q-main"
                                                                disabled=!can_ctrl
                                                                on:click=move |_| jump_to(music, idx)
                                                            >
                                                                <span class="mu-track-art-wrap">
                                                                    <MusicArtwork
                                                                        art=entry.track.art.clone()
                                                                        alt=title.clone()
                                                                        size=40
                                                                        thumb=true
                                                                    />
                                                                    {is_cur.then(|| view! {
                                                                        <span class="mu-party-q-mark">
                                                                            <NowPlayingBars playing=Signal::derive(move || !room_paused) disc=true />
                                                                        </span>
                                                                    })}
                                                                </span>
                                                                <span class="mu-party-q-copy">
                                                                    <span class="mu-party-q-title-line">
                                                                        <span class="mu-party-q-title">{title.clone()}</span>
                                                                        {entry.track.explicit.then(|| view! { <ExplicitBadge /> })}
                                                                    </span>
                                                                    <span class="mu-party-q-sub">{entry.track.artist_display()}</span>
                                                                </span>
                                                                <span class="mu-track-duration">
                                                                    {move || {
                                                                        let live = if is_cur { effective_cur_dur_ms.get() } else { 0 };
                                                                        if live > 0 { format_duration_ms(live) } else { meta_dur.clone() }
                                                                    }}
                                                                </span>
                                                            </button>
                                                            {can_ctrl.then(|| view! {
                                                                <RoomQueueMenu
                                                                    title=title
                                                                    idx=idx
                                                                    entry_id=entry.entry_id.clone()
                                                                    entry_ids=entry_ids
                                                                    open_entry=queue_menu
                                                                />
                                                            })}
                                                        </li>
                                                    }
                                                })
                                                .collect_view()}
                                        </ol>
                                    }
                                    .into_any()
                                }}
                            </section>

                            <section class="mu-party-people" aria-label="Room participants">
                                <div class="mu-party-queue-head">
                                    <h3 class="mu-party-heading">"In the Room"</h3>
                                    {(!alone).then(|| view! {
                                        <button
                                            type="button"
                                            class="af-v2-btn mu-party-invite-btn"
                                            aria-expanded=move || invite_open.get().to_string()
                                            on:click=move |_| invite_open.update(|v| *v = !*v)
                                        >
                                            <Icon name=IconName::UserPlus class="af-icon--sm" />
                                            <span>"Invite"</span>
                                        </button>
                                    })}
                                </div>
                                {(!alone).then(|| {
                                    let code = StoredValue::new(code.clone());
                                    view! {
                                        <Show when=move || invite_open.get()>
                                            {invite_details(code.get_value())}
                                        </Show>
                                    }
                                })}
                                <ul class="mu-party-people-list">
                                    {participants
                                        .into_iter()
                                        .map(|p| {
                                            let user = participant_to_user_summary(&p);
                                            let is_me = me.as_deref() == Some(p.user_id.as_str());
                                            view! {
                                                <li class="mu-party-person">
                                                    <Avatar user=user size="sm" />
                                                    <span class="mu-party-person-name">{p.display_name}</span>
                                                    {match (p.is_host, is_me) {
                                                        (true, true) => Some("Host · You"),
                                                        (true, false) => Some("Host"),
                                                        (false, true) => Some("You"),
                                                        (false, false) => None,
                                                    }
                                                    .map(|note| view! { <span class="mu-party-note">{note}</span> })}
                                                </li>
                                            }
                                        })
                                        .collect_view()}
                                </ul>
                                {if am_host {
                                    shared_controls_row(
                                        shared_on,
                                        Callback::new(move |()| {
                                            send_party_control(
                                                music,
                                                MusicPartyControlRequest {
                                                    action: MusicPartyControlAction::ToggleSharedControls,
                                                    shared_controls: Some(!shared_on),
                                                    ..Default::default()
                                                },
                                            );
                                        }),
                                    )
                                    .into_any()
                                } else {
                                    view! {
                                        <p class="mu-party-note">
                                            {if shared_on {
                                                "Everyone in the room can control the music.".to_string()
                                            } else {
                                                let host = if host_name.is_empty() { "the host" } else { host_name.as_str() };
                                                if room_paused {
                                                    format!("Only {host} controls the music. It starts here when they press play.")
                                                } else {
                                                    format!("Only {host} controls the music. You can pause it for yourself.")
                                                }
                                            }}
                                        </p>
                                    }
                                    .into_any()
                                }}
                            </section>
                        </div>
                    }
                    .into_any()
                }
            }}
        </section>
    }
    .into_any()
}

// =============================================================================================
// Unit Tests
// =============================================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::{MusicPartyParticipant, MusicTrack};

    fn participant(id: &str, name: &str, is_host: bool) -> MusicPartyParticipant {
        MusicPartyParticipant {
            user_id: id.into(),
            username: id.into(),
            display_name: name.into(),
            avatar_url: None,
            is_host,
        }
    }

    fn entry(entry_id: &str, track_ref: &str, title: &str, dur_ms: u64) -> MusicQueueEntry {
        MusicQueueEntry {
            entry_id: entry_id.into(),
            track: MusicTrack {
                track_ref: track_ref.into(),
                title: title.into(),
                duration_ms: Some(dur_ms),
                ..Default::default()
            },
            source: "party".into(),
        }
    }

    fn base_room(revision: u64, updated_at_ms: i64) -> MusicPartyRoom {
        MusicPartyRoom {
            code: "MCHUB2".into(),
            host_user_id: "u_host".into(),
            queue: vec![
                entry("e1", "trk_demo_001", "Beacon Over West Pier", 180_000),
                entry("e2", "trk_demo_002", "Harbor Static", 210_000),
            ],
            current_index: 0,
            is_paused: false,
            position_ms: 10_000,
            playback_rate_bps: 10_000,
            shared_controls: false,
            revision,
            updated_at_ms,
            participants: vec![
                participant("u_host", "Host", true),
                participant("u_guest", "Guest", false),
            ],
        }
    }

    #[test]
    fn clock_offset_estimator_calibrates_rtt_and_resists_spikes() {
        let mut est = ClockOffsetEstimator::new();
        assert_eq!(est.offset_ms(), 0.0);
        assert_eq!(est.sample_count(), 0);

        // Server is +500ms ahead of local clock; HTTP RTT is 100ms (midpoint = 1_000_050).
        assert!(est.observe_http(1_000_550, 1_000_000, 1_000_100));
        assert!((est.offset_ms() - 500.0).abs() < 1e-6);
        assert!((est.estimate_server_now_ms(2_000_000) - 2_000_500.0).abs() < 1e-6);

        // Wild RTT (>10s) or negative RTT is rejected.
        assert!(!est.observe_http(1_000_500, 1_000_000, 1_020_000));
        assert!(!est.observe_http(1_000_500, 1_000_500, 1_000_100));
        assert!(!est.observe_one_way(0, 1_000_000));
        assert_eq!(est.sample_count(), 1);

        // Sudden 5-second transient network stall is dampened with outlier alpha (0.10).
        assert!(est.observe_one_way(1_005_500, 1_000_000));
        assert!(
            (est.offset_ms() - 1_000.0).abs() < 1.0,
            "expected damped offset ~1000ms, got {}",
            est.offset_ms()
        );

        est.reset();
        assert_eq!(est.offset_ms(), 0.0);
        assert_eq!(est.sample_count(), 0);
    }

    #[test]
    fn expected_position_projects_with_clock_offset_rate_and_duration_cap() {
        let mut room = base_room(1, 1_000_000);
        room.position_ms = 20_000;
        room.playback_rate_bps = 12_500; // 1.25x

        // Local clock is 2_000ms behind server (offset = +2_000ms).
        // At local_now = 1_008_000 -> server_now = 1_010_000 -> elapsed = 10_000ms.
        // 20_000 + 10_000 * 1.25 = 32_500ms.
        assert_eq!(expected_position_ms(&room, 1_008_000, 2_000.0), 32_500);

        // Paused rooms stay pinned at anchor regardless of elapsed time.
        room.is_paused = true;
        assert_eq!(expected_position_ms(&room, 1_090_000, 2_000.0), 20_000);

        // Playing past track duration caps cleanly at track duration (180_000ms).
        room.is_paused = false;
        assert_eq!(expected_position_ms(&room, 1_500_000, 0.0), 180_000);
    }

    #[test]
    fn drift_correction_holds_in_deadband_nudges_smoothly_and_seeks_above_threshold() {
        let base = |expected_ms, actual_ms| DriftInput {
            expected_ms,
            actual_ms,
            nominal_rate: 1.0,
            is_paused: false,
            is_buffering: false,
            force_seek: false,
            allow_rate_nudge: true,
            local_now_ms: 50_000,
            last_seek_at_ms: None,
        };

        // 1. Within ±120ms deadband -> Hold at nominal rate (zero stutter).
        assert_eq!(
            plan_drift_correction(base(30_000, 29_900)),
            DriftAction::Hold { rate: 1.0 }
        );
        assert_eq!(
            plan_drift_correction(base(30_000, 30_120)),
            DriftAction::Hold { rate: 1.0 }
        );

        // 2. Behind by 400ms -> Nudge speed up to 1.04x (no seek!).
        match plan_drift_correction(base(30_400, 30_000)) {
            DriftAction::NudgeRate { rate, drift_ms } => {
                assert_eq!(drift_ms, 400);
                assert!((rate - 1.04).abs() < 1e-6);
            }
            other => panic!("expected NudgeRate, got {other:?}"),
        }

        // 3. Ahead by 900ms -> Clamped to -5% nudge (0.95x).
        match plan_drift_correction(base(29_100, 30_000)) {
            DriftAction::NudgeRate { rate, drift_ms } => {
                assert_eq!(drift_ms, -900);
                assert!((rate - 0.95).abs() < 1e-6);
            }
            other => panic!("expected NudgeRate, got {other:?}"),
        }

        // 4. Behind by 2_000ms (>= 1.5s) -> Hard seek & restore nominal rate.
        assert_eq!(
            plan_drift_correction(base(32_000, 30_000)),
            DriftAction::Seek {
                target_ms: 32_000,
                rate: 1.0,
                drift_ms: 2_000,
            }
        );

        // 5. Hard seek blocked during cooldown -> falls back to smooth nudge instead of seek storm.
        let mut cooling = base(32_000, 30_000);
        cooling.last_seek_at_ms = Some(49_500); // only 500ms since last seek
        assert!(matches!(
            plan_drift_correction(cooling),
            DriftAction::NudgeRate { .. }
        ));

        // 6. Buffering suppresses non-forced seek/nudge.
        let mut buf = base(35_000, 30_000);
        buf.is_buffering = true;
        assert_eq!(plan_drift_correction(buf), DriftAction::Hold { rate: 1.0 });

        // 7. Paused room never nudges rate; seeks only above 300ms.
        let mut paused_close = base(30_200, 30_000);
        paused_close.is_paused = true;
        assert_eq!(
            plan_drift_correction(paused_close),
            DriftAction::Hold { rate: 1.0 }
        );
        let mut paused_far = base(30_500, 30_000);
        paused_far.is_paused = true;
        assert!(matches!(
            plan_drift_correction(paused_far),
            DriftAction::Seek {
                target_ms: 30_500,
                ..
            }
        ));
    }

    #[test]
    fn revision_ordering_and_in_place_queue_edits_do_not_interrupt_playback() {
        let mut st = PartyClientState::new(Some("u_guest".into()));
        let view = LocalPlaybackView {
            position_ms: 10_000,
            is_playing: true,
            is_buffering: false,
            allow_rate_nudge: true,
            local_hold: false,
        };

        // Initial join at rev 3 loads queue and starts playback.
        let r3 = base_room(3, 1_000_000);
        let t1 = st.apply_snapshot(
            r3.clone(),
            SnapshotSource::HttpMutation {
                req_started_local_ms: 999_950,
            },
            1_000_050,
            view,
        );
        assert!(matches!(
            t1,
            PartyTransition::Applied { ref effects, .. }
                if effects.iter().any(|e| matches!(e, PartyEffect::SyncPlayback { autoplay: true, .. }))
        ));
        assert_eq!(st.last_revision(), 3);

        // Older WS rev 2 is ignored; duplicate WS rev 3 is ignored.
        let r2 = base_room(2, 999_000);
        assert_eq!(
            st.apply_snapshot(r2, SnapshotSource::WebSocket, 1_000_100, view),
            PartyTransition::IgnoredStale
        );
        assert_eq!(
            st.apply_snapshot(r3, SnapshotSource::WebSocket, 1_000_150, view),
            PartyTransition::IgnoredDuplicate
        );

        // Rev 4 adds a 3rd track to the queue while track 0 keeps playing -> UpdateQueueInPlace (NO SyncPlayback reload!).
        let mut r4 = base_room(4, 1_002_000);
        r4.position_ms = 12_000;
        r4.queue
            .push(entry("e3", "trk_demo_003", "Night Ferry", 190_000));
        let t4 = st.apply_snapshot(
            r4,
            SnapshotSource::WebSocket,
            1_002_000,
            LocalPlaybackView {
                position_ms: 11_980,
                is_playing: true,
                is_buffering: false,
                allow_rate_nudge: true,
                local_hold: false,
            },
        );
        match t4 {
            PartyTransition::Applied { effects, .. } => {
                assert!(effects
                    .iter()
                    .any(|e| matches!(e, PartyEffect::UpdateQueueInPlace { .. })));
                assert!(!effects
                    .iter()
                    .any(|e| matches!(e, PartyEffect::SyncPlayback { .. })));
            }
            other => panic!("expected Applied, got {other:?}"),
        }
    }

    #[test]
    fn host_handoff_permissions_eviction_and_paused_clock_safety() {
        let mut st = PartyClientState::new(Some("u_guest".into()));
        let view = LocalPlaybackView {
            position_ms: 10_000,
            is_playing: true,
            is_buffering: false,
            allow_rate_nudge: true,
            local_hold: false,
        };

        // Join as guest while shared_controls is false.
        let r1 = base_room(1, 1_000_000);
        st.apply_snapshot(
            r1,
            SnapshotSource::HttpMutation {
                req_started_local_ms: 999_980,
            },
            1_000_020,
            view,
        );
        assert!(!st.is_host());
        assert!(!st.can_control());
        assert_eq!(st.control_route(), PartyControlRoute::BlockedHostOnly);

        // Paused HttpSync with an ancient updated_at_ms MUST NOT poison the clock offset.
        let mut r1_paused = base_room(1, 500_000);
        r1_paused.is_paused = true;
        st.apply_snapshot(
            r1_paused,
            SnapshotSource::HttpSync {
                req_started_local_ms: 1_001_000,
            },
            1_001_040,
            view,
        );
        assert!(
            st.clock_offset_ms().abs() < 100.0,
            "paused sync must not corrupt clock offset, got {}",
            st.clock_offset_ms()
        );

        // Host leaves -> u_guest becomes host, gets BecameHost + ParticipantLeft notices & control permission.
        let mut r2 = base_room(2, 1_005_000);
        r2.host_user_id = "u_guest".into();
        r2.participants = vec![participant("u_guest", "Guest", true)];
        let handoff = st.apply_snapshot(r2, SnapshotSource::WebSocket, 1_005_000, view);
        match handoff {
            PartyTransition::Applied { notices, .. } => {
                assert!(notices.contains(&PartyNotice::BecameHost {
                    code: "MCHUB2".into()
                }));
                assert!(notices.contains(&PartyNotice::ParticipantLeft {
                    display_name: "Host".into()
                }));
            }
            other => panic!("expected Applied on handoff, got {other:?}"),
        }
        assert!(st.is_host());
        assert!(st.can_control());
        assert!(st.can_toggle_shared_controls());
        assert_eq!(
            st.control_route(),
            PartyControlRoute::SendToParty {
                code: "MCHUB2".into()
            }
        );

        // Broadcast without u_guest in participants (evicted / ended) exits room cleanly.
        let mut r3 = base_room(3, 1_006_000);
        r3.participants.clear();
        let exited = st.apply_snapshot(r3, SnapshotSource::WebSocket, 1_006_000, view);
        match exited {
            PartyTransition::Exited {
                code,
                effects,
                notices,
            } => {
                assert_eq!(code, "MCHUB2");
                assert!(effects.contains(&PartyEffect::ClearRoom));
                assert!(effects.contains(&PartyEffect::SetPlaybackRate(1.0)));
                assert!(notices.contains(&PartyNotice::RoomEnded {
                    code: "MCHUB2".into()
                }));
            }
            other => panic!("expected Exited, got {other:?}"),
        }
        assert!(st.room().is_none());
        assert_eq!(st.control_route(), PartyControlRoute::LocalPlayback);
    }

    #[test]
    fn reconnect_backoff_resync_and_teardown_paths() {
        let mut st = PartyClientState::new(Some("u_guest".into()));
        let view = LocalPlaybackView {
            position_ms: 10_000,
            is_playing: true,
            is_buffering: false,
            allow_rate_nudge: true,
            local_hold: false,
        };
        st.apply_snapshot(
            base_room(1, 1_000_000),
            SnapshotSource::HttpMutation {
                req_started_local_ms: 1_000_000,
            },
            1_000_000,
            view,
        );

        // Disconnect & reconnect triggers FetchRejoinRoom.
        st.on_ws_disconnected();
        assert!(st.is_ws_disconnected());
        assert_eq!(
            st.on_ws_reconnected(),
            Some(PartyEffect::FetchRejoinRoom {
                code: "MCHUB2".into()
            })
        );

        // Transient errors back off exponentially and stop after RECONNECT_MAX_ATTEMPTS.
        assert_eq!(reconnect_delay_ms(1), Some(1_000));
        assert_eq!(reconnect_delay_ms(2), Some(2_000));
        assert_eq!(reconnect_delay_ms(3), Some(4_000));
        assert_eq!(reconnect_delay_ms(4), Some(8_000));
        assert_eq!(reconnect_delay_ms(5), Some(15_000));
        assert_eq!(reconnect_delay_ms(6), None);

        let (eff1, _) = st.on_reconnect_outcome(ReconnectOutcome::TransientError, view);
        assert_eq!(
            eff1,
            vec![PartyEffect::ScheduleReconnect {
                code: "MCHUB2".into(),
                delay_ms: 1_000,
                attempt: 1,
            }]
        );

        // Successful rejoin at same revision (idempotent server reply) lands back in sync!
        let mut live_room = base_room(1, 1_025_000);
        live_room.position_ms = 35_000;
        let (eff_ok, notices_ok) = st.on_reconnect_outcome(
            ReconnectOutcome::Rejoined {
                room: live_room,
                req_started_local_ms: 1_024_980,
                local_now_ms: 1_025_020,
            },
            view,
        );
        assert!(!st.is_ws_disconnected());
        assert!(notices_ok.contains(&PartyNotice::Reconnected {
            code: "MCHUB2".into()
        }));
        // Server stamped 35_000ms at midpoint 1_025_000; by receipt at 1_025_020 (+20ms half-RTT),
        // expected live playhead is 35_020ms.
        assert!(eff_ok.contains(&PartyEffect::SeekMs(35_020)));

        // Teardown on SignOut sends leave request & resets rate; on AccessRevoked skips HTTP leave.
        let (signout_eff, _) = st.begin_teardown(TeardownReason::SignOut);
        assert!(signout_eff.contains(&PartyEffect::SendLeaveRequest {
            code: "MCHUB2".into()
        }));
        assert!(signout_eff.contains(&PartyEffect::SetPlaybackRate(1.0)));
        assert!(signout_eff.contains(&PartyEffect::ClearRoom));
        assert!(st.room().is_none());

        // Rejoin then teardown on AccessRevoked -> no HTTP leave request, RemovedFromRoom notice.
        st.apply_snapshot(
            base_room(1, 2_000_000),
            SnapshotSource::HttpMutation {
                req_started_local_ms: 2_000_000,
            },
            2_000_000,
            view,
        );
        let (rev_eff, rev_notices) = st.begin_teardown(TeardownReason::AccessRevoked);
        assert!(!rev_eff
            .iter()
            .any(|e| matches!(e, PartyEffect::SendLeaveRequest { .. })));
        assert!(rev_notices.contains(&PartyNotice::RemovedFromRoom {
            code: "MCHUB2".into()
        }));
        assert!(st.room().is_none());
    }

    #[test]
    fn periodic_tick_nudges_then_restores_nominal_rate() {
        let mut st = PartyClientState::new(Some("u_guest".into()));
        let init_view = LocalPlaybackView {
            position_ms: 10_000,
            is_playing: true,
            is_buffering: false,
            allow_rate_nudge: true,
            local_hold: false,
        };
        st.apply_snapshot(
            base_room(1, 1_000_000),
            SnapshotSource::HttpMutation {
                req_started_local_ms: 1_000_000,
            },
            1_000_000,
            init_view,
        );

        // 5s later (expected 15_000ms), client is at 14_500ms (+500ms behind) -> nudge to 1.05x.
        let eff = st.on_tick(
            1_005_000,
            LocalPlaybackView {
                position_ms: 14_500,
                is_playing: true,
                is_buffering: false,
                allow_rate_nudge: true,
                local_hold: false,
            },
            1.0,
        );
        assert_eq!(eff, vec![PartyEffect::SetPlaybackRate(1.05)]);

        // Once converged (expected 20_000ms, actual 19_960ms -> within 120ms deadband), restore 1.0x.
        let restore = st.on_tick(
            1_010_000,
            LocalPlaybackView {
                position_ms: 19_960,
                is_playing: true,
                is_buffering: false,
                allow_rate_nudge: true,
                local_hold: false,
            },
            1.05,
        );
        assert_eq!(restore, vec![PartyEffect::SetPlaybackRate(1.0)]);
    }

    #[test]
    fn invite_extract_and_chat_share_helpers() {
        assert_eq!(normalize_party_code(" mchub2 ").as_deref(), Some("MCHUB2"));
        assert_eq!(normalize_party_code("bad!"), None);

        assert_eq!(
            extract_invite_code_from_input("https://hub.example/music/join/ROAD26?ref=chat"),
            Some("ROAD26".into())
        );
        assert_eq!(
            extract_invite_code_from_input("/music/join/abcdefgh1234#top"),
            Some("ABCDEFGH1234".into())
        );
        assert_eq!(
            extract_invite_code_from_input("  road26 "),
            Some("ROAD26".into())
        );
        assert_eq!(extract_invite_code_from_input("bad"), None);

        assert_eq!(
            format_lyric_share_body("Headlights in the rain", "Neon Highway", "Signal Wave"),
            "\"Headlights in the rain\" — Neon Highway (Signal Wave)"
        );

        let trk_ref = build_music_share_media_ref(
            "track",
            "yt:dQw4w9WgXcQ",
            "Test Song",
            Some("Artist".into()),
            Some(2026),
        )
        .expect("valid track share");
        assert_eq!(trk_ref.kind, MediaKind::Music);
        assert_eq!(trk_ref.item_id.as_deref(), Some("track_yt_dQw4w9WgXcQ"));
    }

    #[test]
    fn reconnect_exhaustion_room_not_found_and_room_switch_reset_state() {
        let mut st = PartyClientState::new(Some("u_guest".into()));
        let view = LocalPlaybackView {
            position_ms: 10_000,
            is_playing: true,
            is_buffering: false,
            allow_rate_nudge: false,
            local_hold: false,
        };
        st.apply_snapshot(
            base_room(5, 1_000_000),
            SnapshotSource::HttpMutation {
                req_started_local_ms: 1_000_000,
            },
            1_000_000,
            view,
        );

        // Exhaust all 5 transient retry attempts -> 6th gives up cleanly.
        for expected_attempt in 1..=RECONNECT_MAX_ATTEMPTS {
            let (eff, notices) = st.on_reconnect_outcome(ReconnectOutcome::TransientError, view);
            assert!(notices.is_empty());
            assert!(matches!(
                eff.as_slice(),
                [PartyEffect::ScheduleReconnect { attempt, .. }] if *attempt == expected_attempt
            ));
        }
        let (final_eff, final_notices) =
            st.on_reconnect_outcome(ReconnectOutcome::TransientError, view);
        assert!(final_eff.contains(&PartyEffect::ClearRoom));
        assert!(final_eff.contains(&PartyEffect::SetPlaybackRate(1.0)));
        assert!(final_notices.contains(&PartyNotice::ReconnectFailed {
            code: "MCHUB2".into()
        }));
        assert!(st.room().is_none());

        // Switching directly from room A (rev 5) to room B (rev 1) resets revision cleanly.
        st.apply_snapshot(
            base_room(5, 1_000_000),
            SnapshotSource::HttpMutation {
                req_started_local_ms: 1_000_000,
            },
            1_000_000,
            view,
        );
        let mut room_b = base_room(1, 2_000_000);
        room_b.code = "ROOMB2".into();
        let switched = st.apply_snapshot(
            room_b,
            SnapshotSource::HttpMutation {
                req_started_local_ms: 2_000_000,
            },
            2_000_000,
            view,
        );
        assert!(matches!(
            switched,
            PartyTransition::Applied { ref notices, .. }
                if notices.contains(&PartyNotice::Joined {
                    code: "ROOMB2".into(),
                    host_name: "Host".into(),
                })
        ));
        assert_eq!(st.room_code(), Some("ROOMB2"));
        assert_eq!(st.last_revision(), 1);

        // RoomNotFound on reconnect clears room and emits RoomEnded.
        let (nf_eff, nf_notices) = st.on_reconnect_outcome(ReconnectOutcome::RoomNotFound, view);
        assert!(nf_eff.contains(&PartyEffect::ClearRoom));
        assert!(nf_notices.contains(&PartyNotice::RoomEnded {
            code: "ROOMB2".into()
        }));
        assert!(st.room().is_none());
    }

    #[test]
    fn third_party_host_handoff_shared_controls_and_no_nudge_mode() {
        let mut st = PartyClientState::new(Some("u_guest".into()));
        let view = LocalPlaybackView {
            position_ms: 10_000,
            is_playing: true,
            is_buffering: false,
            allow_rate_nudge: false,
            local_hold: false,
        };
        st.apply_snapshot(
            base_room(1, 1_000_000),
            SnapshotSource::HttpMutation {
                req_started_local_ms: 1_000_000,
            },
            1_000_000,
            view,
        );

        // Third participant joins, becomes host, and enables shared controls.
        let mut r2 = base_room(2, 1_002_000);
        r2.host_user_id = "u_third".into();
        r2.shared_controls = true;
        r2.participants = vec![
            participant("u_third", "Sam", true),
            participant("u_guest", "Guest", false),
        ];
        match st.apply_snapshot(r2, SnapshotSource::WebSocket, 1_002_000, view) {
            PartyTransition::Applied { notices, .. } => {
                assert!(notices.contains(&PartyNotice::HostChanged {
                    code: "MCHUB2".into(),
                    host_name: "Sam".into(),
                }));
                assert!(notices.contains(&PartyNotice::SharedControlsChanged { enabled: true }));
                assert!(notices.contains(&PartyNotice::ParticipantJoined {
                    display_name: "Sam".into(),
                }));
                assert!(notices.contains(&PartyNotice::ParticipantLeft {
                    display_name: "Host".into(),
                }));
            }
            other => panic!("expected Applied, got {other:?}"),
        }
        assert!(!st.is_host());
        assert!(st.can_control());
        assert!(!st.can_toggle_shared_controls());

        // When allow_rate_nudge == false, drift of 500ms holds instead of nudging; 2000ms seeks.
        assert_eq!(
            plan_drift_correction(DriftInput {
                expected_ms: 20_500,
                actual_ms: 20_000,
                nominal_rate: 1.0,
                is_paused: false,
                is_buffering: false,
                force_seek: false,
                allow_rate_nudge: false,
                local_now_ms: 50_000,
                last_seek_at_ms: None,
            }),
            DriftAction::Hold { rate: 1.0 }
        );
        assert!(matches!(
            plan_drift_correction(DriftInput {
                expected_ms: 22_000,
                actual_ms: 20_000,
                nominal_rate: 1.0,
                is_paused: false,
                is_buffering: false,
                force_seek: false,
                allow_rate_nudge: false,
                local_now_ms: 50_000,
                last_seek_at_ms: None,
            }),
            DriftAction::Seek {
                target_ms: 22_000,
                ..
            }
        ));
    }

    #[test]
    fn local_hold_blocks_remote_takeover_and_resume_rejoins_at_live_position() {
        let mut st = PartyClientState::new(Some("u_guest".into()));
        let active_view = LocalPlaybackView {
            position_ms: 10_000,
            is_playing: true,
            is_buffering: false,
            allow_rate_nudge: true,
            local_hold: false,
        };
        st.apply_snapshot(
            base_room(1, 1_000_000),
            SnapshotSource::HttpMutation {
                req_started_local_ms: 1_000_000,
            },
            1_000_000,
            active_view,
        );

        // User pauses locally or switches to YouTube -> local_hold = true.
        let held_view = LocalPlaybackView {
            position_ms: 12_000,
            is_playing: false,
            is_buffering: false,
            allow_rate_nudge: true,
            local_hold: true,
        };

        // 1. Remote play/seek on the same track MUST NOT start playback or seek while held.
        let mut r2 = base_room(2, 1_010_000);
        r2.position_ms = 45_000;
        r2.is_paused = false;
        match st.apply_snapshot(r2, SnapshotSource::WebSocket, 1_010_000, held_view) {
            PartyTransition::Applied { effects, .. } => {
                assert!(
                    effects.is_empty(),
                    "held device must not play, seek, or nudge on same-track update: {effects:?}"
                );
            }
            other => panic!("expected Applied, got {other:?}"),
        }

        // 2. Remote track switch while held updates displayed queue/track with autoplay == false!
        let mut r3 = base_room(3, 1_020_000);
        r3.current_index = 1;
        r3.position_ms = 5_000;
        r3.is_paused = false;
        match st.apply_snapshot(r3, SnapshotSource::WebSocket, 1_020_000, held_view) {
            PartyTransition::Applied { effects, .. } => {
                assert!(matches!(
                    effects.as_slice(),
                    [PartyEffect::SyncPlayback {
                        current_index: Some(1),
                        start_position_ms: 5_000,
                        autoplay: false,
                        ..
                    }]
                ));
            }
            other => panic!("expected Applied, got {other:?}"),
        }

        // 3. Periodic tick while held produces zero effects.
        assert!(st.on_tick(1_025_000, held_view, 1.0).is_empty());

        // 4. User clears hold and presses Play at 1_032_000 -> rejoins track 1 at 5_000 + 12_000 = 17_000ms!
        assert_eq!(
            st.resume_from_local_hold(1_032_000),
            Some(PartyEffect::SyncPlayback {
                queue: base_room(3, 1_020_000).queue,
                current_index: Some(1),
                start_position_ms: 17_000,
                autoplay: true,
                rate: 1.0,
            })
        );
    }

    #[test]
    fn can_send_party_control_enforces_host_and_shared_controls() {
        let mut room = base_room(1, 1_000_000);
        room.shared_controls = false;
        assert!(can_send_party_control(
            &room,
            Some("u_host"),
            MusicPartyControlAction::Play
        ));
        assert!(can_send_party_control(
            &room,
            Some("u_host"),
            MusicPartyControlAction::ToggleSharedControls
        ));
        assert!(!can_send_party_control(
            &room,
            Some("u_guest"),
            MusicPartyControlAction::Play
        ));
        assert!(!can_send_party_control(
            &room,
            None,
            MusicPartyControlAction::Play
        ));

        room.shared_controls = true;
        assert!(can_send_party_control(
            &room,
            Some("u_guest"),
            MusicPartyControlAction::Play
        ));
        assert!(can_send_party_control(
            &room,
            Some("u_guest"),
            MusicPartyControlAction::QueueAdd
        ));
        assert!(!can_send_party_control(
            &room,
            Some("u_guest"),
            MusicPartyControlAction::ToggleSharedControls
        ));

        // Any participant may send TrackEnded even in a host-only room; strangers cannot.
        room.shared_controls = false;
        assert!(can_send_party_control(
            &room,
            Some("u_guest"),
            MusicPartyControlAction::TrackEnded
        ));
        assert!(can_send_party_control(
            &room,
            Some("u_host"),
            MusicPartyControlAction::TrackEnded
        ));
        assert!(!can_send_party_control(
            &room,
            Some("u_stranger"),
            MusicPartyControlAction::TrackEnded
        ));
    }

    #[test]
    fn at_or_past_track_end_stops_seeking_and_nudging_in_on_tick_and_apply_snapshot() {
        let mut st = PartyClientState::new(Some("u_guest".into()));
        // Track 0 duration is 180_000 ms; playing from 170_000 ms at t=1_000_000.
        let mut r1 = base_room(1, 1_000_000);
        r1.position_ms = 170_000;
        r1.is_paused = false;
        let _ = st.apply_snapshot(
            r1,
            SnapshotSource::HttpMutation {
                req_started_local_ms: 999_980,
            },
            1_000_020,
            LocalPlaybackView::default(),
        );

        // At t=1_012_000, projected position hits track duration (180_000 ms).
        // Even if real audio is slightly behind (176_000 ms) or slightly longer (183_000 ms),
        // `on_tick` must NOT seek or nudge the rate!
        let behind_view = LocalPlaybackView {
            position_ms: 176_000,
            is_playing: true,
            is_buffering: false,
            allow_rate_nudge: true,
            local_hold: false,
        };
        assert!(st.on_tick(1_012_000, behind_view, 1.0).is_empty());

        let longer_view = LocalPlaybackView {
            position_ms: 183_000,
            is_playing: true,
            is_buffering: false,
            allow_rate_nudge: true,
            local_hold: false,
        };
        assert!(st.on_tick(1_012_000, longer_view, 1.0).is_empty());

        // If previously nudged (e.g. 1.04x), `on_tick` restores nominal 1.0x cleanly without seeking.
        assert_eq!(
            st.on_tick(1_012_000, behind_view, 1.04),
            vec![PartyEffect::SetPlaybackRate(1.0)]
        );

        // Same-track snapshot arriving once at/past duration must also emit no SeekMs or rate nudge.
        let mut r2 = base_room(2, 1_012_000);
        r2.position_ms = 180_000;
        r2.is_paused = false;
        let tr = st.apply_snapshot(r2, SnapshotSource::WebSocket, 1_012_000, behind_view);
        match tr {
            PartyTransition::Applied { effects, .. } => {
                assert!(
                    !effects.iter().any(|e| matches!(
                        e,
                        PartyEffect::SeekMs(_) | PartyEffect::SetPlaybackRate(_)
                    )),
                    "unexpected seek/nudge at track end: {effects:?}"
                );
            }
            other => panic!("expected Applied, got {other:?}"),
        }
    }

    #[test]
    fn reconnect_http_error_classification_and_retry_schedule() {
        assert_eq!(
            classify_reconnect_http_error(404),
            ReconnectHttpDisposition::ClearNotFound
        );
        assert_eq!(
            classify_reconnect_http_error(403),
            ReconnectHttpDisposition::ClearForbidden
        );
        assert_eq!(
            classify_reconnect_http_error(503),
            ReconnectHttpDisposition::RetryTransient
        );
        assert_eq!(
            classify_reconnect_http_error(0),
            ReconnectHttpDisposition::RetryTransient
        );
        // Retries 1..=5 schedule backoff delays; attempt 6 exhausts retries cleanly.
        assert_eq!(reconnect_delay_ms(1), Some(1_000));
        assert_eq!(reconnect_delay_ms(2), Some(2_000));
        assert_eq!(reconnect_delay_ms(3), Some(4_000));
        assert_eq!(reconnect_delay_ms(4), Some(8_000));
        assert_eq!(reconnect_delay_ms(5), Some(15_000));
        assert_eq!(reconnect_delay_ms(6), None);
    }

    #[test]
    fn parse_music_chat_target_decodes_all_kinds_and_rejects_unsafe_ids() {
        assert_eq!(
            parse_music_chat_target("track_trk_demo_001"),
            Some(MusicChatTarget::Track("trk_demo_001".to_string()))
        );
        assert_eq!(
            parse_music_chat_target("track_yt_dQw4w9WgXcQ"),
            Some(MusicChatTarget::Track("yt:dQw4w9WgXcQ".to_string()))
        );
        assert_eq!(
            parse_music_chat_target("album_alb_demo_01"),
            Some(MusicChatTarget::Album("alb_demo_01".to_string()))
        );
        assert_eq!(
            parse_music_chat_target("artist_art_demo_01"),
            Some(MusicChatTarget::Artist("art_demo_01".to_string()))
        );
        assert_eq!(
            parse_music_chat_target("playlist_pl_demo_collab"),
            Some(MusicChatTarget::Playlist("pl_demo_collab".to_string()))
        );
        assert_eq!(
            MusicChatTarget::Track("trk_demo_001".into()).kind_label(),
            "Song"
        );
        assert_eq!(
            MusicChatTarget::Playlist("pl_1".into()).kind_label(),
            "Playlist"
        );
        assert_eq!(parse_music_chat_target("track_"), None);
        assert_eq!(parse_music_chat_target("unknown_abc"), None);
        assert_eq!(parse_music_chat_target("track_../escape"), None);
    }

    #[test]
    fn jump_while_paused_then_play_emits_sync_playback_to_load_new_track() {
        let view = |position_ms: u64, is_playing: bool| LocalPlaybackView {
            position_ms,
            is_playing,
            is_buffering: false,
            allow_rate_nudge: true,
            local_hold: false,
        };
        let mut st = PartyClientState::new(Some("u_host".into()));
        let mut room = base_room(1, 10_000);
        room.position_ms = 0;
        room.is_paused = false;
        // Play track 0 first so the deck loads entry e1.
        let t1 = st.apply_snapshot(
            room.clone(),
            SnapshotSource::HttpMutation {
                req_started_local_ms: 10_000,
            },
            10_000,
            view(0, false),
        );
        assert!(matches!(
            t1,
            PartyTransition::Applied { ref effects, .. }
            if effects.iter().any(|e| matches!(e, PartyEffect::SyncPlayback { current_index: Some(0), autoplay: true, .. }))
        ));

        // Pause room, then jump to track 1 while still paused.
        room.revision = 2;
        room.is_paused = true;
        room.position_ms = 5_000;
        room.updated_at_ms = 15_000;
        st.apply_snapshot(
            room.clone(),
            SnapshotSource::WebSocket,
            15_000,
            view(5_000, true),
        );

        room.revision = 3;
        room.current_index = 1;
        room.position_ms = 0;
        room.updated_at_ms = 16_000;
        let t_jump = st.apply_snapshot(
            room.clone(),
            SnapshotSource::WebSocket,
            16_000,
            view(5_000, false),
        );
        assert!(matches!(
            t_jump,
            PartyTransition::Applied { ref effects, .. }
            if effects.iter().any(|e| matches!(e, PartyEffect::SyncPlayback { current_index: Some(1), autoplay: false, .. }))
        ));

        // Now play: because track 1 was never loaded with autoplay=true, must emit SyncPlayback
        // (not bare SetPlaying(true), which would resume stale track 0 in the audio deck).
        room.revision = 4;
        room.is_paused = false;
        room.updated_at_ms = 17_000;
        let t_play = st.apply_snapshot(
            room.clone(),
            SnapshotSource::WebSocket,
            17_000,
            view(0, false),
        );
        assert!(matches!(
            t_play,
            PartyTransition::Applied { ref effects, .. }
            if effects.iter().any(|e| matches!(e, PartyEffect::SyncPlayback { current_index: Some(1), autoplay: true, .. }))
        ));

        // Subsequent pause + resume on the SAME already-loaded track 1 still uses SetPlaying(true).
        room.revision = 5;
        room.is_paused = true;
        room.position_ms = 4_000;
        room.updated_at_ms = 21_000;
        st.apply_snapshot(
            room.clone(),
            SnapshotSource::WebSocket,
            21_000,
            view(4_000, true),
        );

        room.revision = 6;
        room.is_paused = false;
        room.updated_at_ms = 22_000;
        let t_resume =
            st.apply_snapshot(room, SnapshotSource::WebSocket, 22_000, view(4_000, false));
        assert!(matches!(
            t_resume,
            PartyTransition::Applied { ref effects, .. }
            if effects.iter().any(|e| matches!(e, PartyEffect::SetPlaying(true)))
                && !effects.iter().any(|e| matches!(e, PartyEffect::SyncPlayback { .. }))
        ));
    }
}
