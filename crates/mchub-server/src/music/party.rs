//! Real-time Music Listen Together party hub (mirrors `tube::party::TubePartyHub`),
//! plus per-instance sliding-window rate limiters for invite and room code lookups.
//!
//! `position_ms` in a [`MusicPartyRoom`] is the anchor position at `updated_at_ms`; while
//! playing, listeners project:
//! `position_ms + (now_ms - updated_at_ms) * playback_rate_bps / 10_000`.
//! Every room mutation re-anchors at the server's projected position and increments
//! `revision`, so active listeners stay in sync without audible stutter and late joiners
//! land directly at the live playback position.

use crate::chat::ChatHub;
use crate::error::{ApiError, ApiResult};
use crate::state::LoginRateLimiter;
use crate::tube::{clean_text, now_unix_ms};
use mchub_models::{
    is_safe_music_party_code, is_valid_music_track_ref, is_valid_yt_video_id, MusicAlbumRef,
    MusicArt, MusicArtistRef, MusicPartyControlAction, MusicPartyControlRequest,
    MusicPartyCreateRequest, MusicPartyParticipant, MusicPartyRoom, MusicQueueEntry, MusicTrack,
    MusicTrackState, UserSummary, WsServerEvent, MUSIC_PARTY_CODE_LEN, MUSIC_QUEUE_MAX_ITEMS,
};
use rand::rngs::SysRng;
use rand::TryRng;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const MUSIC_PARTY_MAX_ROOMS: usize = 64;
pub const MUSIC_PARTY_MAX_PARTICIPANTS: usize = 24;
pub const MUSIC_PARTY_EMPTY_TTL: Duration = Duration::from_secs(5 * 60);
pub const MUSIC_PARTY_MAX_HOSTED_PER_USER: usize = 2;
pub const MUSIC_PARTY_MIN_RATE_BPS: u32 = 2_500;
pub const MUSIC_PARTY_MAX_RATE_BPS: u32 = 40_000;
pub const MUSIC_PARTY_DEFAULT_RATE_BPS: u32 = 10_000;
/// Maximum remaining duration window (`10 s`) within which `TrackEnded` is accepted
/// for a track with a known duration.
pub const MUSIC_PARTY_TRACK_ENDED_WINDOW_MS: u64 = 10_000;

const CODE_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const MAX_POSITION_MS: u64 = 7 * 86_400 * 1_000;
const MAX_ENTRY_ID_CHARS: usize = 96;
const MAX_TITLE_CHARS: usize = 240;
const MAX_SHORT_TEXT_CHARS: usize = 160;
const MAX_ART_URL_CHARS: usize = 2_048;
const MAX_ARTISTS_PER_TRACK: usize = 24;

/// Per-user sliding-window limit on collaborative playlist invite join attempts.
pub const PLAYLIST_INVITE_MAX_ATTEMPTS: usize = 10;
pub const PLAYLIST_INVITE_WINDOW: Duration = Duration::from_secs(60);

/// Per-user sliding-window limit on failed Listen Together room code lookups/joins.
pub const PARTY_CODE_MAX_FAILS: usize = 12;
pub const PARTY_CODE_WINDOW: Duration = Duration::from_secs(60);

struct PartySlot {
    state: MusicPartyRoom,
    empty_since: Option<Instant>,
}

impl PartySlot {
    fn projected_position(&self, now_ms: i64) -> u64 {
        let s = &self.state;
        if s.is_paused || s.queue.is_empty() {
            return s.position_ms;
        }
        let elapsed_ms = (now_ms - s.updated_at_ms).max(0) as u128;
        let rate_bps = u128::from(if s.playback_rate_bps == 0 {
            MUSIC_PARTY_DEFAULT_RATE_BPS
        } else {
            s.playback_rate_bps
        });
        let delta_ms = (elapsed_ms * rate_bps) / u128::from(MUSIC_PARTY_DEFAULT_RATE_BPS);
        let projected =
            (u128::from(s.position_ms) + delta_ms).min(u128::from(MAX_POSITION_MS)) as u64;
        if let Some(dur) = s
            .queue
            .get(s.current_index as usize)
            .and_then(|e| e.track.duration_ms)
            .filter(|&d| d > 0)
        {
            projected.min(dur.max(s.position_ms))
        } else {
            projected
        }
    }

    /// The room as it is at `now_ms`, without altering `revision`. The time is always the present
    /// one, also while paused: pages set their clock by it.
    fn snapshot_at(&self, now_ms: i64) -> MusicPartyRoom {
        let mut copy = self.state.clone();
        copy.position_ms = self.projected_position(now_ms);
        copy.updated_at_ms = now_ms;
        copy
    }

    /// Re-anchors the room at `position` (or the live projected position) and bumps `revision`.
    fn commit(&mut self, now_ms: i64, position: Option<u64>) {
        let pos = position.unwrap_or_else(|| self.projected_position(now_ms));
        self.state.position_ms = clamp_position(pos);
        self.state.updated_at_ms = now_ms;
        self.state.revision += 1;
    }

    fn is_participant(&self, user_id: &str) -> bool {
        self.state.participants.iter().any(|p| p.user_id == user_id)
    }

    fn expired(&self, now: Instant) -> bool {
        self.empty_since
            .is_some_and(|since| now.duration_since(since) >= MUSIC_PARTY_EMPTY_TTL)
    }
}

fn clamp_position(pos: u64) -> u64 {
    pos.min(MAX_POSITION_MS)
}

fn participant_for(user: &UserSummary, is_host: bool) -> MusicPartyParticipant {
    MusicPartyParticipant {
        user_id: user.id.clone(),
        username: user.username.clone(),
        display_name: user.display_name.clone(),
        avatar_url: user.avatar_url.clone(),
        is_host,
    }
}

/// Uppercases and validates a user-supplied 6-character Listen Together room code.
pub fn normalize_party_code(raw: &str) -> Option<String> {
    let code = raw.trim().to_ascii_uppercase();
    is_safe_music_party_code(&code).then_some(code)
}

fn generate_code(existing: &HashMap<String, PartySlot>) -> ApiResult<String> {
    let mut bytes = [0u8; MUSIC_PARTY_CODE_LEN];
    for _ in 0..64 {
        SysRng.try_fill_bytes(&mut bytes).map_err(|e| {
            ApiError::Internal(format!("OS RNG failure generating music party code: {e}"))
        })?;
        let code: String = bytes
            .iter()
            .map(|b| CODE_ALPHABET[usize::from(b & 0x1f)] as char)
            .collect();
        if !existing.contains_key(&code) {
            return Ok(code);
        }
    }
    Err(ApiError::Internal(
        "Failed to allocate a unique Listen Together party code".into(),
    ))
}

fn is_safe_same_origin_art_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    let is_playlist_cover = trimmed
        .strip_prefix("/api/hub/music/playlists/")
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(id, file)| !id.is_empty() && file.split('?').next() == Some("cover"));
    !trimmed.is_empty()
        && trimmed.len() <= MAX_ART_URL_CHARS
        && !trimmed.contains("..")
        && (crate::tube::is_safe_local_img_url(trimmed)
            || trimmed.starts_with("/api/hub/music/demo-art/")
            || is_playlist_cover)
        && !trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn is_valid_hex_tint(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() == 7 && bytes[0] == b'#' && bytes[1..].iter().all(|b| b.is_ascii_hexdigit())
}

fn sanitize_art(art: Option<&MusicArt>) -> Option<MusicArt> {
    let art = art?;
    let url = art.url.trim();
    if !is_safe_same_origin_art_url(url) {
        return None;
    }
    let thumb_url = art
        .thumb_url
        .as_deref()
        .map(str::trim)
        .filter(|u| is_safe_same_origin_art_url(u))
        .map(str::to_string);
    let tint = art
        .tint
        .as_deref()
        .map(str::trim)
        .filter(|t| is_valid_hex_tint(t))
        .map(str::to_string);
    Some(MusicArt {
        url: url.to_string(),
        thumb_url,
        tint,
    })
}

/// Validates and sanitizes a queue entry before storing it in shared in-memory room state.
///
/// Strips per-user library/favorite/rating/play-count overlays so one participant's private
/// listening metadata is never leaked to other listeners in the room, and restricts artwork
/// URLs to same-origin `/api/hub/` paths in compliance with the strict CSP.
fn sanitize_queue_entry(entry: &MusicQueueEntry) -> ApiResult<MusicQueueEntry> {
    let track_ref = entry.track.track_ref.trim();
    if !is_valid_music_track_ref(track_ref) {
        return Err(ApiError::BadRequest(
            "Invalid track reference in queue entry".into(),
        ));
    }

    let entry_id = {
        let cleaned = clean_text(&entry.entry_id, MAX_ENTRY_ID_CHARS);
        if cleaned.is_empty() {
            format!("mpe_{}", uuid::Uuid::new_v4().simple())
        } else {
            cleaned
        }
    };

    let video_id = entry
        .track
        .video_id
        .as_deref()
        .map(str::trim)
        .filter(|v| is_valid_yt_video_id(v))
        .map(str::to_string);
    let music_video_id = entry
        .track
        .music_video_id
        .as_deref()
        .map(str::trim)
        .filter(|v| is_valid_yt_video_id(v))
        .map(str::to_string);

    let artists = entry
        .track
        .artists
        .iter()
        .take(MAX_ARTISTS_PER_TRACK)
        .filter_map(|a| {
            let name = clean_text(&a.name, MAX_SHORT_TEXT_CHARS);
            if name.is_empty() {
                return None;
            }
            let id =
                a.id.as_deref()
                    .map(str::trim)
                    .filter(|id| mchub_models::is_valid_music_entity_id(id))
                    .map(str::to_string);
            Some(MusicArtistRef { id, name })
        })
        .collect();

    let album = entry.track.album.as_ref().and_then(|alb| {
        let name = clean_text(&alb.name, MAX_TITLE_CHARS);
        if name.is_empty() {
            return None;
        }
        let id = alb
            .id
            .as_deref()
            .map(str::trim)
            .filter(|id| mchub_models::is_valid_music_entity_id(id))
            .map(str::to_string);
        Some(MusicAlbumRef { id, name })
    });

    let title = {
        let cleaned = clean_text(&entry.track.title, MAX_TITLE_CHARS);
        if cleaned.is_empty() {
            "Untitled Track".to_string()
        } else {
            cleaned
        }
    };

    let track = MusicTrack {
        track_ref: track_ref.to_string(),
        video_id,
        music_video_id,
        title,
        artists,
        album,
        duration_ms: entry.track.duration_ms.map(clamp_position),
        explicit: entry.track.explicit,
        disc_no: entry.track.disc_no,
        track_no: entry.track.track_no,
        year: entry.track.year,
        genre: entry
            .track
            .genre
            .as_deref()
            .map(|g| clean_text(g, MAX_SHORT_TEXT_CHARS))
            .filter(|s| !s.is_empty()),
        composer: entry
            .track
            .composer
            .as_deref()
            .map(|c| clean_text(c, MAX_SHORT_TEXT_CHARS))
            .filter(|s| !s.is_empty()),
        art: sanitize_art(entry.track.art.as_ref()),
        is_video: entry.track.is_video,
        plays_text: None,
        added_at: None,
        last_played_at: None,
        play_count: 0,
        state: MusicTrackState {
            unavailable: entry.track.state.unavailable,
            ..Default::default()
        },
    };

    Ok(MusicQueueEntry {
        entry_id,
        track,
        source: clean_text(&entry.source, MAX_SHORT_TEXT_CHARS),
    })
}

#[derive(Default)]
struct PendingDisconnectTimers {
    next_gen: u64,
    entries: HashMap<String, (u64, Option<tokio::task::AbortHandle>)>,
}

pub struct MusicPartyHub {
    rooms: Mutex<HashMap<String, PartySlot>>,
    invite_limiter: LoginRateLimiter,
    party_code_limiter: LoginRateLimiter,
    disconnect_timers: Mutex<PendingDisconnectTimers>,
}

impl Drop for MusicPartyHub {
    fn drop(&mut self) {
        if let Ok(mut timers) = self.disconnect_timers.lock() {
            for (_, (_, handle)) in timers.entries.drain() {
                if let Some(h) = handle {
                    h.abort();
                }
            }
        }
    }
}

impl Default for MusicPartyHub {
    fn default() -> Self {
        Self::new()
    }
}

impl MusicPartyHub {
    pub fn new() -> Self {
        Self {
            rooms: Mutex::new(HashMap::new()),
            invite_limiter: LoginRateLimiter::new(
                PLAYLIST_INVITE_MAX_ATTEMPTS,
                PLAYLIST_INVITE_WINDOW,
            ),
            party_code_limiter: LoginRateLimiter::new(PARTY_CODE_MAX_FAILS, PARTY_CODE_WINDOW),
            disconnect_timers: Mutex::new(PendingDisconnectTimers::default()),
        }
    }

    /// Cancels any pending disconnect-grace timer for `user_id` (called when a fresh hub
    /// WebSocket opens so an earlier brief drop can never evict the user during a later drop).
    pub(crate) fn cancel_disconnect_leave(&self, user_id: &str) {
        let mut timers = self
            .disconnect_timers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((_, Some(handle))) = timers.entries.remove(user_id) {
            handle.abort();
        }
    }

    /// Allocates a new disconnect-grace generation for `user_id` and aborts any superseded timer.
    pub(crate) fn begin_disconnect_leave(&self, user_id: &str) -> u64 {
        let mut timers = self
            .disconnect_timers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        timers.next_gen = timers.next_gen.wrapping_add(1).max(1);
        let gen = timers.next_gen;
        if let Some((_, Some(old))) = timers.entries.insert(user_id.to_string(), (gen, None)) {
            old.abort();
        }
        gen
    }

    /// Stores the abort handle for `gen`, or immediately aborts it if `gen` was already superseded.
    pub(crate) fn attach_disconnect_abort_handle(
        &self,
        user_id: &str,
        gen: u64,
        handle: tokio::task::AbortHandle,
    ) {
        let mut timers = self
            .disconnect_timers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match timers.entries.get_mut(user_id) {
            Some((cur_gen, slot)) if *cur_gen == gen => {
                *slot = Some(handle);
            }
            _ => {
                handle.abort();
            }
        }
    }

    /// Returns `true` and clears the entry only if `gen` is still the active disconnect timer.
    pub(crate) fn finish_disconnect_leave(&self, user_id: &str, gen: u64) -> bool {
        let mut timers = self
            .disconnect_timers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if timers
            .entries
            .get(user_id)
            .is_some_and(|(cur_gen, _)| *cur_gen == gen)
        {
            timers.entries.remove(user_id);
            true
        } else {
            false
        }
    }

    /// Enforces per-user rate limiting on playlist invite join attempts.
    pub(crate) fn check_and_record_playlist_invite(&self, user_id: &str) -> ApiResult<()> {
        self.invite_limiter.check_and_record(user_id).map_err(|s| {
            ApiError::TooManyRequests(format!("Too many invite attempts; try again in {s}s"))
        })
    }

    /// Checks whether `user_id` is currently rate-limited for failed party code guesses.
    pub(crate) fn check_party_code_guess(&self, user_id: &str) -> ApiResult<()> {
        self.party_code_limiter.check_only(user_id).map_err(|s| {
            ApiError::TooManyRequests(format!(
                "Too many invalid party code attempts; try again in {s}s"
            ))
        })
    }

    /// Records a failed party code lookup/join for `user_id`.
    pub(crate) fn record_party_code_miss(&self, user_id: &str) {
        self.party_code_limiter.record(user_id);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, PartySlot>> {
        self.rooms.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn prune_locked(rooms: &mut HashMap<String, PartySlot>, now: Instant) -> usize {
        let before = rooms.len();
        rooms.retain(|_, slot| !slot.expired(now));
        before - rooms.len()
    }

    /// Removes rooms that have been empty for longer than [`MUSIC_PARTY_EMPTY_TTL`].
    pub fn prune_expired(&self) -> usize {
        Self::prune_locked(&mut self.lock(), Instant::now())
    }

    /// Inserts a pre-built room directly (used by tests and foundation seams).
    pub fn insert_room(&self, mut room: MusicPartyRoom) {
        if room.playback_rate_bps == 0 {
            room.playback_rate_bps = MUSIC_PARTY_DEFAULT_RATE_BPS;
        }
        let mut rooms = self.lock();
        let code = room.code.trim().to_ascii_uppercase();
        room.code = code.clone();
        let empty_since = room.participants.is_empty().then(Instant::now);
        rooms.insert(
            code,
            PartySlot {
                state: room,
                empty_since,
            },
        );
    }

    /// Creates a new Listen Together room hosted by `host`.
    pub fn create_room(
        &self,
        host: &UserSummary,
        req: &MusicPartyCreateRequest,
    ) -> ApiResult<MusicPartyRoom> {
        if req.queue.len() > MUSIC_QUEUE_MAX_ITEMS {
            return Err(ApiError::BadRequest(format!(
                "Queue cannot exceed {MUSIC_QUEUE_MAX_ITEMS} tracks"
            )));
        }
        let mut queue = Vec::with_capacity(req.queue.len());
        let mut seen_ids = HashSet::with_capacity(req.queue.len());
        for raw_entry in &req.queue {
            let entry = sanitize_queue_entry(raw_entry)?;
            if !seen_ids.insert(entry.entry_id.clone()) {
                return Err(ApiError::BadRequest(
                    "Duplicate entry_id in party queue".into(),
                ));
            }
            queue.push(entry);
        }
        let current_index = if queue.is_empty() {
            0
        } else if (req.current_index as usize) >= queue.len() {
            return Err(ApiError::BadRequest(
                "current_index is out of bounds for the initial queue".into(),
            ));
        } else {
            req.current_index
        };
        let position_ms = if queue.is_empty() {
            0
        } else {
            clamp_position(req.position_ms)
        };

        let mut rooms = self.lock();
        Self::prune_locked(&mut rooms, Instant::now());
        // Reclaim any empty rooms previously hosted by this user so start -> leave -> start
        // never self-locks during the rejoin TTL.
        rooms.retain(|_, r| !(r.state.host_user_id == host.id && r.state.participants.is_empty()));
        if rooms.len() >= MUSIC_PARTY_MAX_ROOMS {
            return Err(ApiError::ServiceUnavailable(
                "Too many active Listen Together rooms; try again later".into(),
            ));
        }
        let hosted = rooms
            .values()
            .filter(|r| r.state.host_user_id == host.id && !r.state.participants.is_empty())
            .count();
        if hosted >= MUSIC_PARTY_MAX_HOSTED_PER_USER {
            return Err(ApiError::TooManyRequests(format!(
                "You can host at most {MUSIC_PARTY_MAX_HOSTED_PER_USER} Listen Together rooms at once"
            )));
        }

        let code = generate_code(&rooms)?;
        let state = MusicPartyRoom {
            code: code.clone(),
            host_user_id: host.id.clone(),
            queue,
            current_index,
            is_paused: true,
            position_ms,
            playback_rate_bps: MUSIC_PARTY_DEFAULT_RATE_BPS,
            shared_controls: req.shared_controls,
            revision: 1,
            updated_at_ms: now_unix_ms(),
            participants: vec![participant_for(host, true)],
        };
        rooms.insert(
            code,
            PartySlot {
                state: state.clone(),
                empty_since: None,
            },
        );
        Ok(state)
    }

    /// Joins (or idempotently reconnects to) a room.
    ///
    /// Returns `(room_state, joined_as_new_member)`. When `joined_as_new_member` is `true`,
    /// `revision` was bumped and the caller should broadcast `room_state` to all participants.
    pub fn join_room(&self, code: &str, user: &UserSummary) -> ApiResult<(MusicPartyRoom, bool)> {
        let code = normalize_party_code(code)
            .ok_or_else(|| ApiError::BadRequest("Invalid Listen Together room code".into()))?;
        let mut rooms = self.lock();
        Self::prune_locked(&mut rooms, Instant::now());
        let slot = rooms
            .get_mut(&code)
            .ok_or_else(|| ApiError::NotFound("Listen Together room not found".into()))?;
        let now_ms = now_unix_ms();

        if let Some(existing) = slot
            .state
            .participants
            .iter_mut()
            .find(|p| p.user_id == user.id)
        {
            let is_host = existing.is_host;
            *existing = participant_for(user, is_host);
            return Ok((slot.snapshot_at(now_ms), false));
        }

        if slot.state.participants.len() >= MUSIC_PARTY_MAX_PARTICIPANTS {
            return Err(ApiError::Conflict(
                "This Listen Together room is full".into(),
            ));
        }

        // An emptied room lingering within its TTL is re-hosted by the first person to return.
        let becomes_host = slot.state.participants.is_empty();
        if becomes_host {
            slot.state.host_user_id = user.id.clone();
        }
        slot.state
            .participants
            .push(participant_for(user, becomes_host));
        slot.empty_since = None;
        slot.commit(now_ms, None);
        Ok((slot.state.clone(), true))
    }

    /// Removes `user_id` from a room, transferring host to the next longest-present member.
    /// An emptied room pauses and lingers for [`MUSIC_PARTY_EMPTY_TTL`].
    pub fn leave_room(&self, code: &str, user_id: &str) -> Option<MusicPartyRoom> {
        let code = normalize_party_code(code)?;
        let mut rooms = self.lock();
        let slot = rooms.get_mut(&code)?;
        let idx = slot
            .state
            .participants
            .iter()
            .position(|p| p.user_id == user_id)?;
        let now_ms = now_unix_ms();
        let left = slot.state.participants.remove(idx);
        if left.is_host {
            if let Some(next) = slot.state.participants.first_mut() {
                next.is_host = true;
                slot.state.host_user_id = next.user_id.clone();
            }
        }
        if slot.state.participants.is_empty() {
            slot.empty_since = Some(Instant::now());
            let pos = slot.projected_position(now_ms);
            slot.state.is_paused = true;
            slot.commit(now_ms, Some(pos));
        } else {
            slot.commit(now_ms, None);
        }
        Some(slot.state.clone())
    }

    /// Removes `user_id` from every active Music Listen Together room (sign-out, ban, WS drop).
    pub fn leave_all_rooms(&self, user_id: &str) -> Vec<MusicPartyRoom> {
        let codes: Vec<String> = self
            .lock()
            .iter()
            .filter(|(_, slot)| slot.is_participant(user_id))
            .map(|(code, _)| code.clone())
            .collect();
        codes
            .iter()
            .filter_map(|code| self.leave_room(code, user_id))
            .collect()
    }

    /// Returns a live-projected snapshot of a single room, or `None` if expired / missing.
    pub fn get_room(&self, code: &str) -> Option<MusicPartyRoom> {
        let code = normalize_party_code(code)?;
        let mut rooms = self.lock();
        Self::prune_locked(&mut rooms, Instant::now());
        let now_ms = now_unix_ms();
        rooms.get(&code).map(|s| s.snapshot_at(now_ms))
    }

    /// Active (non-empty) rooms that `user_id` currently participates in, newest first.
    /// Non-members can never enumerate private room codes.
    pub fn list_rooms_for_user(&self, user_id: &str) -> Vec<MusicPartyRoom> {
        let mut rooms = self.lock();
        Self::prune_locked(&mut rooms, Instant::now());
        let now_ms = now_unix_ms();
        let mut out: Vec<MusicPartyRoom> = rooms
            .values()
            .filter(|s| !s.state.participants.is_empty() && s.is_participant(user_id))
            .map(|s| s.snapshot_at(now_ms))
            .collect();
        out.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| a.code.cmp(&b.code))
        });
        out
    }

    /// Applies a playback or queue control command from a participant, returning
    /// `(room_snapshot, state_changed)`. When `state_changed` is `false` (for example, an
    /// idempotent or too-early `TrackEnded`), `revision` is untouched and the caller should
    /// not broadcast.
    pub fn apply_control_checked(
        &self,
        code: &str,
        user_id: &str,
        req: &MusicPartyControlRequest,
    ) -> ApiResult<(MusicPartyRoom, bool)> {
        let code = normalize_party_code(code)
            .ok_or_else(|| ApiError::BadRequest("Invalid Listen Together room code".into()))?;
        let mut rooms = self.lock();
        Self::prune_locked(&mut rooms, Instant::now());
        let slot = rooms
            .get_mut(&code)
            .ok_or_else(|| ApiError::NotFound("Listen Together room not found".into()))?;
        if !slot.is_participant(user_id) {
            return Err(ApiError::Forbidden(
                "Join the Listen Together room before controlling playback".into(),
            ));
        }
        let is_host = slot.state.host_user_id == user_id;
        let any_participant = req.action == MusicPartyControlAction::TrackEnded;
        let host_only = req.action == MusicPartyControlAction::ToggleSharedControls;
        if !any_participant && !is_host && (host_only || !slot.state.shared_controls) {
            return Err(ApiError::Forbidden(
                "Only the host can control this Listen Together room".into(),
            ));
        }

        let now_ms = now_unix_ms();
        match req.action {
            MusicPartyControlAction::Play => {
                if slot.state.queue.is_empty()
                    || (slot.state.current_index as usize) >= slot.state.queue.len()
                {
                    return Err(ApiError::BadRequest("Cannot play an empty queue".into()));
                }
                let pos = req
                    .position_ms
                    .map(clamp_position)
                    .unwrap_or_else(|| slot.projected_position(now_ms));
                slot.state.is_paused = false;
                slot.commit(now_ms, Some(pos));
            }
            MusicPartyControlAction::Pause => {
                let pos = req
                    .position_ms
                    .map(clamp_position)
                    .unwrap_or_else(|| slot.projected_position(now_ms));
                slot.state.is_paused = true;
                slot.commit(now_ms, Some(pos));
            }
            MusicPartyControlAction::Seek => {
                if slot.state.queue.is_empty() {
                    return Err(ApiError::BadRequest("Cannot seek an empty queue".into()));
                }
                let pos = req.position_ms.map(clamp_position).ok_or_else(|| {
                    ApiError::BadRequest("position_ms is required for seek".into())
                })?;
                slot.commit(now_ms, Some(pos));
            }
            MusicPartyControlAction::Next => {
                if slot.state.queue.is_empty() {
                    return Err(ApiError::BadRequest("Queue is empty".into()));
                }
                if (slot.state.current_index as usize) + 1 < slot.state.queue.len() {
                    slot.state.current_index += 1;
                    slot.commit(now_ms, Some(0));
                } else {
                    let end_pos = slot
                        .state
                        .queue
                        .get(slot.state.current_index as usize)
                        .and_then(|e| e.track.duration_ms)
                        .unwrap_or_else(|| slot.projected_position(now_ms));
                    slot.state.is_paused = true;
                    slot.commit(now_ms, Some(end_pos));
                }
            }
            MusicPartyControlAction::Prev => {
                if slot.state.queue.is_empty() {
                    return Err(ApiError::BadRequest("Queue is empty".into()));
                }
                if slot.state.current_index > 0 {
                    slot.state.current_index -= 1;
                }
                slot.commit(now_ms, Some(0));
            }
            MusicPartyControlAction::Jump => {
                if slot.state.queue.is_empty() {
                    return Err(ApiError::BadRequest("Queue is empty".into()));
                }
                let target_idx = if let Some(idx) = req.index {
                    if (idx as usize) >= slot.state.queue.len() {
                        return Err(ApiError::BadRequest("Queue index out of bounds".into()));
                    }
                    idx
                } else if let Some(eid) = req.entry_id.as_deref().map(str::trim) {
                    slot.state
                        .queue
                        .iter()
                        .position(|e| e.entry_id == eid)
                        .map(|i| i as u32)
                        .ok_or_else(|| ApiError::NotFound("Queue entry not found".into()))?
                } else {
                    return Err(ApiError::BadRequest(
                        "index or entry_id is required for jump".into(),
                    ));
                };
                slot.state.current_index = target_idx;
                let pos = req.position_ms.map(clamp_position).unwrap_or(0);
                slot.commit(now_ms, Some(pos));
            }
            MusicPartyControlAction::QueueAdd => {
                // First, because comparing the entries takes longer the more there are, and every
                // room waits for it.
                let adding = req.entries.len() + usize::from(req.entry.is_some());
                if slot.state.queue.len() + adding > MUSIC_QUEUE_MAX_ITEMS {
                    return Err(ApiError::BadRequest(format!(
                        "Queue cannot exceed {MUSIC_QUEUE_MAX_ITEMS} tracks"
                    )));
                }
                let mut entries: Vec<MusicQueueEntry> = Vec::with_capacity(adding);
                for raw in req.entries.iter().chain(&req.entry) {
                    let entry = sanitize_queue_entry(raw)?;
                    let taken = |e: &MusicQueueEntry| e.entry_id == entry.entry_id;
                    if slot.state.queue.iter().any(taken) || entries.iter().any(taken) {
                        return Err(ApiError::Conflict(
                            "Queue already contains an entry with that entry_id".into(),
                        ));
                    }
                    entries.push(entry);
                }
                if entries.is_empty() {
                    return Err(ApiError::BadRequest(
                        "entry is required for queue_add".into(),
                    ));
                }
                let was_empty = slot.state.queue.is_empty();
                let insert_at = match req.index {
                    Some(idx) if (idx as usize) <= slot.state.queue.len() => idx as usize,
                    Some(_) => {
                        return Err(ApiError::BadRequest("Insert index out of bounds".into()));
                    }
                    None => slot.state.queue.len(),
                };
                // Re-anchor current track before shifting indices.
                let anchor_pos = if was_empty {
                    0
                } else {
                    slot.projected_position(now_ms)
                };
                let added = entries.len();
                slot.state.queue.splice(insert_at..insert_at, entries);
                if was_empty {
                    slot.state.current_index = 0;
                    slot.state.is_paused = true;
                } else if insert_at <= slot.state.current_index as usize {
                    slot.state.current_index += added as u32;
                }
                slot.commit(now_ms, Some(anchor_pos));
            }
            MusicPartyControlAction::QueueRemove => {
                if slot.state.queue.is_empty() {
                    return Err(ApiError::NotFound("Queue is empty".into()));
                }
                let rm_idx = if let Some(eid) = req.entry_id.as_deref().map(str::trim) {
                    slot.state
                        .queue
                        .iter()
                        .position(|e| e.entry_id == eid)
                        .ok_or_else(|| ApiError::NotFound("Queue entry not found".into()))?
                } else if let Some(idx) = req.index {
                    if (idx as usize) >= slot.state.queue.len() {
                        return Err(ApiError::BadRequest("Queue index out of bounds".into()));
                    }
                    idx as usize
                } else {
                    return Err(ApiError::BadRequest(
                        "entry_id or index is required for queue_remove".into(),
                    ));
                };

                let cur_idx = slot.state.current_index as usize;
                let anchor_pos = slot.projected_position(now_ms);
                slot.state.queue.remove(rm_idx);

                if slot.state.queue.is_empty() {
                    slot.state.current_index = 0;
                    slot.state.is_paused = true;
                    slot.commit(now_ms, Some(0));
                } else if rm_idx < cur_idx {
                    slot.state.current_index -= 1;
                    slot.commit(now_ms, Some(anchor_pos));
                } else if rm_idx == cur_idx {
                    if rm_idx >= slot.state.queue.len() {
                        slot.state.current_index = (slot.state.queue.len() - 1) as u32;
                        slot.state.is_paused = true;
                    }
                    slot.commit(now_ms, Some(0));
                } else {
                    slot.commit(now_ms, Some(anchor_pos));
                }
            }
            MusicPartyControlAction::QueueReorder => {
                let ids = req.entry_ids.as_ref().ok_or_else(|| {
                    ApiError::BadRequest("entry_ids is required for queue_reorder".into())
                })?;
                if ids.len() != slot.state.queue.len() {
                    return Err(ApiError::BadRequest(
                        "entry_ids must match the current queue length".into(),
                    ));
                }
                let existing_ids: HashSet<&str> = slot
                    .state
                    .queue
                    .iter()
                    .map(|e| e.entry_id.as_str())
                    .collect();
                let mut seen_req: HashSet<&str> = HashSet::with_capacity(ids.len());
                for id in ids {
                    let trimmed = id.trim();
                    if !existing_ids.contains(trimmed) || !seen_req.insert(trimmed) {
                        return Err(ApiError::BadRequest(
                            "entry_ids must be an exact permutation of the current queue".into(),
                        ));
                    }
                }
                let anchor_pos = slot.projected_position(now_ms);
                let current_entry_id = slot
                    .state
                    .queue
                    .get(slot.state.current_index as usize)
                    .map(|e| e.entry_id.clone());

                let mut by_id: HashMap<String, MusicQueueEntry> = slot
                    .state
                    .queue
                    .drain(..)
                    .map(|e| (e.entry_id.clone(), e))
                    .collect();
                let mut reordered = Vec::with_capacity(ids.len());
                for id in ids {
                    if let Some(entry) = by_id.remove(id.trim()) {
                        reordered.push(entry);
                    }
                }
                slot.state.queue = reordered;
                if let Some(cur_id) = current_entry_id {
                    if let Some(new_idx) =
                        slot.state.queue.iter().position(|e| e.entry_id == cur_id)
                    {
                        slot.state.current_index = new_idx as u32;
                    }
                }
                slot.commit(now_ms, Some(anchor_pos));
            }
            MusicPartyControlAction::SetRate => {
                let rate_bps = req
                    .playback_rate_bps
                    .filter(|r| (MUSIC_PARTY_MIN_RATE_BPS..=MUSIC_PARTY_MAX_RATE_BPS).contains(r))
                    .ok_or_else(|| {
                        ApiError::BadRequest(format!(
                            "playback_rate_bps must be between {MUSIC_PARTY_MIN_RATE_BPS} and {MUSIC_PARTY_MAX_RATE_BPS}"
                        ))
                    })?;
                let pos = slot.projected_position(now_ms);
                slot.state.playback_rate_bps = rate_bps;
                slot.commit(now_ms, Some(pos));
            }
            MusicPartyControlAction::ToggleSharedControls => {
                slot.state.shared_controls =
                    req.shared_controls.unwrap_or(!slot.state.shared_controls);
                slot.commit(now_ms, None);
            }
            MusicPartyControlAction::TrackEnded => {
                let target_entry_id = req
                    .entry_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ApiError::BadRequest("entry_id is required for track_ended".into())
                    })?;

                // Only advance if playing, `entry_id` matches the current entry, and projected
                // position is within 10s of the track's end (or duration is unknown).
                if slot.state.is_paused || slot.state.queue.is_empty() {
                    return Ok((slot.snapshot_at(now_ms), false));
                }
                let cur_idx = slot.state.current_index as usize;
                let Some(cur_entry) = slot.state.queue.get(cur_idx) else {
                    return Ok((slot.snapshot_at(now_ms), false));
                };
                if cur_entry.entry_id != target_entry_id {
                    return Ok((slot.snapshot_at(now_ms), false));
                }
                let projected = slot.projected_position(now_ms);
                if let Some(dur) = cur_entry.track.duration_ms.filter(|&d| d > 0) {
                    if projected.saturating_add(MUSIC_PARTY_TRACK_ENDED_WINDOW_MS) < dur {
                        return Ok((slot.snapshot_at(now_ms), false));
                    }
                }
                if cur_idx + 1 < slot.state.queue.len() {
                    slot.state.current_index += 1;
                    slot.commit(now_ms, Some(0));
                } else {
                    let end_pos = cur_entry
                        .track
                        .duration_ms
                        .filter(|&d| d > 0)
                        .unwrap_or(projected);
                    slot.state.is_paused = true;
                    slot.commit(now_ms, Some(end_pos));
                }
            }
            MusicPartyControlAction::Unknown => {
                return Err(ApiError::BadRequest(
                    "Unknown Listen Together control action".into(),
                ));
            }
        }
        Ok((slot.state.clone(), true))
    }

    /// Applies a playback or queue control command from a participant.
    pub fn apply_control(
        &self,
        code: &str,
        user_id: &str,
        req: &MusicPartyControlRequest,
    ) -> ApiResult<MusicPartyRoom> {
        self.apply_control_checked(code, user_id, req)
            .map(|(room, _)| room)
    }

    /// Sends `WsServerEvent::MusicPartyUpdated` to every current room participant.
    pub fn broadcast_room_state(chat: &ChatHub, room: &MusicPartyRoom) {
        Self::broadcast_room_state_to(chat, room, &[]);
    }

    /// Sends `WsServerEvent::MusicPartyUpdated` to every current participant plus
    /// `extra_user_ids` (e.g., a listener who just left or was disconnected).
    pub fn broadcast_room_state_to(chat: &ChatHub, room: &MusicPartyRoom, extra_user_ids: &[&str]) {
        let room_json = match serde_json::to_string(room) {
            Ok(json) => json,
            Err(err) => {
                tracing::warn!(error = %err, "Failed to serialize music party state");
                return;
            }
        };
        let mut recipients: Vec<&str> = room
            .participants
            .iter()
            .map(|p| p.user_id.as_str())
            .collect();
        for extra in extra_user_ids {
            if !recipients.contains(extra) {
                recipients.push(extra);
            }
        }
        for user_id in recipients {
            chat.send_to_user(
                user_id,
                WsServerEvent::MusicPartyUpdated {
                    code: room.code.clone(),
                    revision: room.revision,
                    room_json: room_json.clone(),
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_user(id: &str) -> UserSummary {
        UserSummary {
            id: id.into(),
            username: format!("{id}-name"),
            display_name: id.to_uppercase(),
            is_admin: false,
            has_avatar: false,
            avatar_url: None,
        }
    }

    fn queue_entry(entry_id: &str, track_ref: &str, title: &str, dur_ms: u64) -> MusicQueueEntry {
        MusicQueueEntry {
            entry_id: entry_id.into(),
            track: MusicTrack {
                track_ref: track_ref.into(),
                title: title.into(),
                duration_ms: Some(dur_ms),
                art: Some(MusicArt {
                    url: "/api/hub/music/demo-art/album/alb_01".into(),
                    thumb_url: Some("/api/hub/music/demo-art/album/alb_01".into()),
                    tint: Some("#1a2b3c".into()),
                }),
                state: MusicTrackState {
                    in_library: true,
                    favorite: true,
                    rating: Some(5),
                    hidden: false,
                    unavailable: false,
                },
                play_count: 99,
                ..Default::default()
            },
            source: "album:alb_01".into(),
        }
    }

    fn create_req() -> MusicPartyCreateRequest {
        MusicPartyCreateRequest {
            queue: vec![
                queue_entry("e1", "trk_demo_001", "Song One\u{0007}", 180_000),
                queue_entry("e2", "trk_demo_002", "Song Two", 210_000),
                queue_entry("e3", "yt:dQw4w9WgXcQ", "Song Three", 240_000),
            ],
            current_index: 0,
            position_ms: 15_000,
            shared_controls: false,
        }
    }

    fn ctrl(action: MusicPartyControlAction) -> MusicPartyControlRequest {
        MusicPartyControlRequest {
            action,
            ..Default::default()
        }
    }

    #[test]
    fn a_list_that_cannot_fit_is_refused_before_its_songs_are_looked_at() {
        let hub = MusicPartyHub::new();
        let room = hub.create_room(&test_user("host"), &create_req()).unwrap();
        // All entries share one id, which would be a conflict if they were compared.
        let same = queue_entry("e1", "trk_demo_001", "Song One", 180_000);
        let mut add = ctrl(MusicPartyControlAction::QueueAdd);
        add.entries = vec![same.clone(); MUSIC_QUEUE_MAX_ITEMS - room.queue.len()];
        assert!(matches!(
            hub.apply_control(&room.code, "host", &add),
            Err(ApiError::Conflict(_))
        ));
        add.entry = Some(same);
        assert!(matches!(
            hub.apply_control(&room.code, "host", &add),
            Err(ApiError::BadRequest(_))
        ));
        assert_eq!(hub.get_room(&room.code).unwrap().queue.len(), 3);
    }

    #[test]
    fn create_join_control_queue_operations_and_sanitization() {
        let hub = MusicPartyHub::new();
        let room = hub.create_room(&test_user("host"), &create_req()).unwrap();
        assert_eq!(room.code.len(), MUSIC_PARTY_CODE_LEN);
        assert!(is_safe_music_party_code(&room.code));
        assert_eq!(room.queue.len(), 3);
        assert_eq!(room.queue[0].track.title, "Song One");
        assert!(room.is_paused);
        assert_eq!(room.position_ms, 15_000);
        assert_eq!(room.playback_rate_bps, 10_000);
        assert_eq!(room.revision, 1);
        // Per-user private overlays must be stripped from shared room tracks.
        assert!(!room.queue[0].track.state.in_library);
        assert!(!room.queue[0].track.state.favorite);
        assert_eq!(room.queue[0].track.state.rating, None);
        assert_eq!(room.queue[0].track.play_count, 0);

        // External art URLs are stripped to comply with strict CSP.
        let mut bad_art_entry = queue_entry("e4", "trk_demo_004", "Evil Art", 120_000);
        bad_art_entry.track.art = Some(MusicArt {
            url: "https://evil.example/track.png".into(),
            thumb_url: None,
            tint: Some("javascript:alert(1)".into()),
        });
        let mut add = ctrl(MusicPartyControlAction::QueueAdd);
        add.entry = Some(bad_art_entry);
        let after_add = hub.apply_control(&room.code, "host", &add).unwrap();
        assert_eq!(after_add.queue.len(), 4);
        assert_eq!(after_add.queue[3].track.art, None);

        // Guest joins and is blocked from controls until shared_controls is enabled.
        let (joined, is_new) = hub
            .join_room(&room.code.to_lowercase(), &test_user("guest"))
            .unwrap();
        assert!(is_new);
        assert_eq!(joined.participants.len(), 2);
        let (rejoined, is_new_rejoin) = hub.join_room(&room.code, &test_user("guest")).unwrap();
        assert!(!is_new_rejoin);
        assert_eq!(rejoined.revision, joined.revision);

        assert!(matches!(
            hub.apply_control(&room.code, "guest", &ctrl(MusicPartyControlAction::Play)),
            Err(ApiError::Forbidden(_))
        ));
        assert!(matches!(
            hub.apply_control(&room.code, "stranger", &ctrl(MusicPartyControlAction::Play)),
            Err(ApiError::Forbidden(_))
        ));

        // Host enables shared controls; guest still cannot toggle shared_controls itself.
        let mut share = ctrl(MusicPartyControlAction::ToggleSharedControls);
        assert!(matches!(
            hub.apply_control(&room.code, "guest", &share),
            Err(ApiError::Forbidden(_))
        ));
        share.shared_controls = Some(true);
        let shared = hub.apply_control(&room.code, "host", &share).unwrap();
        assert!(shared.shared_controls);

        // Guest plays, seeks, sets rate, jumps, reorders, and removes tracks.
        let mut play = ctrl(MusicPartyControlAction::Play);
        play.position_ms = Some(30_000);
        let playing = hub.apply_control(&room.code, "guest", &play).unwrap();
        assert!(!playing.is_paused);
        assert_eq!(playing.position_ms, 30_000);

        let mut rate = ctrl(MusicPartyControlAction::SetRate);
        rate.playback_rate_bps = Some(500); // too slow
        assert!(hub.apply_control(&room.code, "guest", &rate).is_err());
        rate.playback_rate_bps = Some(15_000); // 1.5x
        let rated = hub.apply_control(&room.code, "guest", &rate).unwrap();
        assert_eq!(rated.playback_rate_bps, 15_000);

        // Next & Prev & Jump
        let next = hub
            .apply_control(&room.code, "guest", &ctrl(MusicPartyControlAction::Next))
            .unwrap();
        assert_eq!(next.current_index, 1);
        assert_eq!(next.position_ms, 0);

        let prev = hub
            .apply_control(&room.code, "guest", &ctrl(MusicPartyControlAction::Prev))
            .unwrap();
        assert_eq!(prev.current_index, 0);

        let mut jump = ctrl(MusicPartyControlAction::Jump);
        jump.entry_id = Some("e3".into());
        jump.position_ms = Some(42_000);
        let jumped = hub.apply_control(&room.code, "guest", &jump).unwrap();
        assert_eq!(jumped.current_index, 2);
        assert_eq!(jumped.position_ms, 42_000);

        // Reorder keeps current_index tracking the currently playing entry (`e3`).
        let mut reorder = ctrl(MusicPartyControlAction::QueueReorder);
        reorder.entry_ids = Some(vec!["e3".into(), "e1".into(), "e4".into(), "e2".into()]);
        let reordered = hub.apply_control(&room.code, "guest", &reorder).unwrap();
        assert_eq!(reordered.current_index, 0);
        assert_eq!(reordered.queue[0].entry_id, "e3");

        // Invalid reorder permutation fails without corrupting the queue.
        let mut bad_reorder = ctrl(MusicPartyControlAction::QueueReorder);
        bad_reorder.entry_ids = Some(vec!["e3".into(), "e1".into(), "e1".into(), "e2".into()]);
        assert!(hub
            .apply_control(&room.code, "guest", &bad_reorder)
            .is_err());
        assert_eq!(hub.get_room(&room.code).unwrap().queue.len(), 4);

        // Removing an entry before current_index shifts current_index down cleanly.
        let mut jump2 = ctrl(MusicPartyControlAction::Jump);
        jump2.index = Some(2); // e4
        hub.apply_control(&room.code, "guest", &jump2).unwrap();
        let mut rm = ctrl(MusicPartyControlAction::QueueRemove);
        rm.entry_id = Some("e1".into());
        let after_rm = hub.apply_control(&room.code, "guest", &rm).unwrap();
        assert_eq!(after_rm.queue.len(), 3);
        assert_eq!(after_rm.current_index, 1);
        assert_eq!(after_rm.queue[1].entry_id, "e4");
    }

    #[test]
    fn late_joiner_lands_at_projected_position_and_caps_at_track_duration() {
        let hub = MusicPartyHub::new();
        let room = hub.create_room(&test_user("host"), &create_req()).unwrap();
        let mut play = ctrl(MusicPartyControlAction::Play);
        play.position_ms = Some(10_000);
        hub.apply_control(&room.code, "host", &play).unwrap();

        // Simulate 20 seconds having elapsed at 1.25x speed.
        {
            let mut rooms = hub.lock();
            let slot = rooms.get_mut(&room.code).unwrap();
            slot.state.playback_rate_bps = 12_500;
            slot.state.updated_at_ms -= 20_000;
        }

        let snap = hub.get_room(&room.code).unwrap();
        // 10_000 + 20_000 * 1.25 = 35_000 ms (within a tiny wall-clock margin).
        assert!(
            (34_900..=36_500).contains(&snap.position_ms),
            "expected ~35000ms, got {}",
            snap.position_ms
        );

        let (joined, is_new) = hub.join_room(&room.code, &test_user("late")).unwrap();
        assert!(is_new);
        assert!(
            (34_900..=36_500).contains(&joined.position_ms),
            "late joiner should land in sync, got {}",
            joined.position_ms
        );

        // Simulate long elapsed time past track duration (180_000 ms): must clamp at 180_000 ms.
        {
            let mut rooms = hub.lock();
            let slot = rooms.get_mut(&room.code).unwrap();
            slot.state.updated_at_ms -= 600_000;
        }
        let capped = hub.get_room(&room.code).unwrap();
        assert_eq!(capped.position_ms, 180_000);

        // A paused room keeps its position, but always answers with the present time: a page that
        // comes back sets its clock by it.
        let mut pause = ctrl(MusicPartyControlAction::Pause);
        pause.position_ms = Some(42_000);
        hub.apply_control(&room.code, "host", &pause).unwrap();
        hub.lock().get_mut(&room.code).unwrap().state.updated_at_ms -= 600_000;
        let (back, is_new) = hub.join_room(&room.code, &test_user("late")).unwrap();
        assert!(!is_new);
        assert_eq!(back.position_ms, 42_000);
        assert!((now_unix_ms() - back.updated_at_ms).abs() < 5_000);
    }

    #[test]
    fn host_transfer_empty_room_expiry_and_caps() {
        let hub = MusicPartyHub::new();
        let room = hub.create_room(&test_user("host"), &create_req()).unwrap();
        hub.join_room(&room.code, &test_user("guest")).unwrap();

        let after_host_left = hub.leave_room(&room.code, "host").unwrap();
        assert_eq!(after_host_left.host_user_id, "guest");
        assert!(after_host_left.participants[0].is_host);
        assert!(hub.leave_room(&room.code, "host").is_none());

        let emptied = hub.leave_room(&room.code, "guest").unwrap();
        assert!(emptied.participants.is_empty());
        assert!(emptied.is_paused);
        assert!(hub.list_rooms_for_user("guest").is_empty());
        assert!(hub.get_room(&room.code).is_some());

        // Expire empty room.
        {
            let mut rooms = hub.lock();
            rooms.get_mut(&room.code).unwrap().empty_since =
                Some(Instant::now() - MUSIC_PARTY_EMPTY_TTL - Duration::from_secs(1));
        }
        assert_eq!(hub.prune_expired(), 1);
        assert!(hub.get_room(&room.code).is_none());

        // Per-user hosted limit & leave_all_rooms.
        hub.create_room(&test_user("a"), &create_req()).unwrap();
        hub.create_room(&test_user("a"), &create_req()).unwrap();
        assert!(matches!(
            hub.create_room(&test_user("a"), &create_req()),
            Err(ApiError::TooManyRequests(_))
        ));
        assert_eq!(hub.leave_all_rooms("a").len(), 2);
        assert!(hub.list_rooms_for_user("a").is_empty());
    }

    #[test]
    fn participant_and_global_room_caps_enforced() {
        let hub = MusicPartyHub::new();
        let room = hub.create_room(&test_user("host"), &create_req()).unwrap();
        for i in 1..MUSIC_PARTY_MAX_PARTICIPANTS {
            hub.join_room(&room.code, &test_user(&format!("g{i}")))
                .unwrap();
        }
        assert!(matches!(
            hub.join_room(&room.code, &test_user("overflow")),
            Err(ApiError::Conflict(_))
        ));
        for i in 0..(MUSIC_PARTY_MAX_ROOMS - 1) {
            hub.create_room(&test_user(&format!("h{i}")), &create_req())
                .unwrap();
        }
        assert!(matches!(
            hub.create_room(&test_user("one-more"), &create_req()),
            Err(ApiError::ServiceUnavailable(_))
        ));
    }

    #[test]
    fn track_ended_rules_idempotency_guest_permission_early_reject_last_song_and_unknown_length() {
        let hub = MusicPartyHub::new();
        let mut req = create_req();
        req.shared_controls = false;
        // Song 1: 180s, Song 2: unknown duration (None), Song 3: 240s (last song).
        req.queue[1].track.duration_ms = None;
        let room = hub.create_room(&test_user("host"), &req).unwrap();
        hub.join_room(&room.code, &test_user("guest")).unwrap();

        let ended_req = |eid: &str| MusicPartyControlRequest {
            action: MusicPartyControlAction::TrackEnded,
            entry_id: Some(eid.to_string()),
            ..Default::default()
        };

        // 1. Non-participant is forbidden even for TrackEnded.
        assert!(matches!(
            hub.apply_control_checked(&room.code, "stranger", &ended_req("e1")),
            Err(ApiError::Forbidden(_))
        ));

        // 2. While paused, TrackEnded is a no-op with no revision bump.
        let before_rev = hub.get_room(&room.code).unwrap().revision;
        let (paused_snap, changed) = hub
            .apply_control_checked(&room.code, "guest", &ended_req("e1"))
            .unwrap();
        assert!(!changed);
        assert_eq!(paused_snap.revision, before_rev);
        assert_eq!(paused_snap.current_index, 0);

        // Start playing at 100s (80s remaining — way outside the 10s window).
        let mut play = ctrl(MusicPartyControlAction::Play);
        play.position_ms = Some(100_000);
        let playing = hub.apply_control(&room.code, "host", &play).unwrap();
        assert!(!playing.is_paused);

        // 3. Too early (> 10s remaining) is ignored with unchanged revision.
        let (early_snap, changed) = hub
            .apply_control_checked(&room.code, "host", &ended_req("e1"))
            .unwrap();
        assert!(!changed);
        assert_eq!(early_snap.revision, playing.revision);
        assert_eq!(early_snap.current_index, 0);

        // Move playhead to 172s (8s remaining — within 10s window).
        let mut seek = ctrl(MusicPartyControlAction::Seek);
        seek.position_ms = Some(172_000);
        let near_end = hub.apply_control(&room.code, "host", &seek).unwrap();

        // 4. Guest WITHOUT shared_controls may send TrackEnded and advance the room!
        let (adv1, changed1) = hub
            .apply_control_checked(&room.code, "guest", &ended_req("e1"))
            .unwrap();
        assert!(changed1);
        assert_eq!(adv1.current_index, 1);
        assert_eq!(adv1.position_ms, 0);
        assert!(!adv1.is_paused);
        assert_eq!(adv1.revision, near_end.revision + 1);

        // 5. Second listener (host) sending TrackEnded for the same entry `e1` is a no-op:
        // two listeners sending it advance the room strictly ONCE!
        let (adv2, changed2) = hub
            .apply_control_checked(&room.code, "host", &ended_req("e1"))
            .unwrap();
        assert!(!changed2);
        assert_eq!(adv2.current_index, 1);
        assert_eq!(adv2.revision, adv1.revision);

        // 6. Unknown track length (`e2` has `duration_ms: None`) is accepted immediately.
        let (adv_unknown, changed_u) = hub
            .apply_control_checked(&room.code, "guest", &ended_req("e2"))
            .unwrap();
        assert!(changed_u);
        assert_eq!(adv_unknown.current_index, 2);
        assert_eq!(adv_unknown.position_ms, 0);
        assert!(!adv_unknown.is_paused);

        // 7. Last song (`e3`, 240s): once within 10s of end, TrackEnded pauses at the end.
        let mut seek_last = ctrl(MusicPartyControlAction::Seek);
        seek_last.position_ms = Some(235_000);
        hub.apply_control(&room.code, "host", &seek_last).unwrap();

        let (finished, changed_last) = hub
            .apply_control_checked(&room.code, "guest", &ended_req("e3"))
            .unwrap();
        assert!(changed_last);
        assert_eq!(finished.current_index, 2);
        assert!(finished.is_paused);
        assert_eq!(finished.position_ms, 240_000);

        // Repeated TrackEnded on the paused last song is a no-op.
        let (finished_dup, changed_dup) = hub
            .apply_control_checked(&room.code, "host", &ended_req("e3"))
            .unwrap();
        assert!(!changed_dup);
        assert_eq!(finished_dup.revision, finished.revision);
    }
}
