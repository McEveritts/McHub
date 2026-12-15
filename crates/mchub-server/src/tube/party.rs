//! Real-time YouTube watch parties: an in-memory room manager whose state is fanned out to
//! every participant over the shared hub WebSocket (`WsServerEvent::TubePartyUpdated`).
//!
//! `position_secs` in a room state is the anchor position at `updated_at_ms`; while playing,
//! clients project `position_secs + (now_ms - updated_at_ms) / 1000 * playback_rate`. Every
//! mutation re-anchors at the server's projected position and bumps `revision`.

use super::{clean_text, now_unix_ms};
use crate::chat::ChatHub;
use crate::error::{ApiError, ApiResult};
use mchub_models::{
    TubePartyControlAction, TubePartyControlRequest, TubePartyCreateRequest, TubePartyParticipant,
    TubePartyRoomState, UserSummary, WsServerEvent, TUBE_PARTY_CODE_LEN,
};
use rand::rngs::SysRng;
use rand::TryRng;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const TUBE_PARTY_MAX_ROOMS: usize = 64;
pub const TUBE_PARTY_MAX_PARTICIPANTS: usize = 24;
pub const TUBE_PARTY_EMPTY_TTL: Duration = Duration::from_secs(5 * 60);
pub const TUBE_PARTY_MAX_HOSTED_PER_USER: usize = 2;
pub const TUBE_PARTY_MIN_RATE: f64 = 0.25;
pub const TUBE_PARTY_MAX_RATE: f64 = 4.0;
const CODE_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const MAX_TITLE_CHARS: usize = 200;
const MAX_POSITION_SECS: f64 = 7.0 * 86_400.0;

struct PartyRoom {
    state: TubePartyRoomState,
    empty_since: Option<Instant>,
}

impl PartyRoom {
    fn projected_position(&self, now_ms: i64) -> f64 {
        let s = &self.state;
        if s.is_paused {
            return s.position_secs;
        }
        let elapsed = (now_ms - s.updated_at_ms).max(0) as f64 / 1000.0;
        (s.position_secs + elapsed * s.playback_rate).min(MAX_POSITION_SECS)
    }

    /// Re-anchors at the projected position and bumps the revision.
    fn commit(&mut self, now_ms: i64, position: Option<f64>) {
        let pos = position.unwrap_or_else(|| self.projected_position(now_ms));
        self.state.position_secs = clamp_position(pos);
        self.state.updated_at_ms = now_ms;
        self.state.revision += 1;
    }

    fn is_participant(&self, user_id: &str) -> bool {
        self.state.participants.iter().any(|p| p.user_id == user_id)
    }

    fn expired(&self, now: Instant) -> bool {
        self.empty_since
            .is_some_and(|since| now.duration_since(since) >= TUBE_PARTY_EMPTY_TTL)
    }
}

fn clamp_position(pos: f64) -> f64 {
    if pos.is_finite() {
        pos.clamp(0.0, MAX_POSITION_SECS)
    } else {
        0.0
    }
}

fn require_position(raw: Option<f64>) -> ApiResult<f64> {
    match raw {
        Some(p) if p.is_finite() && p >= 0.0 => Ok(p.min(MAX_POSITION_SECS)),
        _ => Err(ApiError::BadRequest(
            "position_secs must be a non-negative number".into(),
        )),
    }
}

fn participant_for(user: &UserSummary, is_host: bool) -> TubePartyParticipant {
    TubePartyParticipant {
        user_id: user.id.clone(),
        username: user.username.clone(),
        display_name: user.display_name.clone(),
        avatar_url: user.avatar_url.clone(),
        is_host,
    }
}

/// Uppercases and validates a user-supplied room code.
pub fn normalize_party_code(raw: &str) -> Option<String> {
    let code = raw.trim().to_ascii_uppercase();
    mchub_models::is_safe_tube_party_code(&code).then_some(code)
}

fn generate_code(existing: &HashMap<String, PartyRoom>) -> ApiResult<String> {
    let mut bytes = [0u8; TUBE_PARTY_CODE_LEN];
    for _ in 0..64 {
        SysRng.try_fill_bytes(&mut bytes).map_err(|e| {
            ApiError::Internal(format!("OS RNG failure generating party code: {e}"))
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
        "Failed to allocate a unique watch party code".into(),
    ))
}

#[derive(Default)]
pub struct TubePartyHub {
    rooms: Mutex<HashMap<String, PartyRoom>>,
}

impl TubePartyHub {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, PartyRoom>> {
        self.rooms.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn prune_locked(rooms: &mut HashMap<String, PartyRoom>, now: Instant) -> usize {
        let before = rooms.len();
        rooms.retain(|_, room| !room.expired(now));
        before - rooms.len()
    }

    /// Removes rooms that have been empty for longer than the TTL.
    pub fn prune_expired(&self) -> usize {
        Self::prune_locked(&mut self.lock(), Instant::now())
    }

    pub fn create_room(
        &self,
        host: &UserSummary,
        req: &TubePartyCreateRequest,
    ) -> ApiResult<TubePartyRoomState> {
        let video_id = req.video_id.trim();
        if !mchub_models::is_valid_yt_video_id(video_id) {
            return Err(ApiError::BadRequest("Invalid YouTube video id".into()));
        }
        let mut rooms = self.lock();
        Self::prune_locked(&mut rooms, Instant::now());
        // Reclaim any empty rooms this user previously left before checking caps,
        // so starting → leaving → starting a fresh party never self-locks during the rejoin TTL.
        rooms.retain(|_, r| !(r.state.host_user_id == host.id && r.state.participants.is_empty()));
        if rooms.len() >= TUBE_PARTY_MAX_ROOMS {
            return Err(ApiError::ServiceUnavailable(
                "Too many active watch parties; try again later".into(),
            ));
        }
        let hosted = rooms
            .values()
            .filter(|r| r.state.host_user_id == host.id && !r.state.participants.is_empty())
            .count();
        if hosted >= TUBE_PARTY_MAX_HOSTED_PER_USER {
            return Err(ApiError::TooManyRequests(format!(
                "You can host at most {TUBE_PARTY_MAX_HOSTED_PER_USER} watch parties at once"
            )));
        }
        let code = generate_code(&rooms)?;
        let state = TubePartyRoomState {
            code: code.clone(),
            host_user_id: host.id.clone(),
            video_id: video_id.to_string(),
            video_title: req
                .video_title
                .as_deref()
                .map(|t| clean_text(t, MAX_TITLE_CHARS))
                .unwrap_or_default(),
            channel_name: req
                .channel_name
                .as_deref()
                .map(|t| clean_text(t, MAX_TITLE_CHARS))
                .unwrap_or_default(),
            is_paused: true,
            position_secs: clamp_position(req.position_secs.unwrap_or(0.0)),
            playback_rate: 1.0,
            shared_controls: req.shared_controls.unwrap_or(false),
            revision: 1,
            updated_at_ms: now_unix_ms(),
            participants: vec![participant_for(host, true)],
        };
        rooms.insert(
            code,
            PartyRoom {
                state: state.clone(),
                empty_since: None,
            },
        );
        Ok(state)
    }

    /// Joins (or re-joins) a room. Re-joining refreshes the participant's profile.
    pub fn join_room(&self, code: &str, user: &UserSummary) -> ApiResult<TubePartyRoomState> {
        let code = normalize_party_code(code)
            .ok_or_else(|| ApiError::BadRequest("Invalid watch party code".into()))?;
        let mut rooms = self.lock();
        let now = Instant::now();
        Self::prune_locked(&mut rooms, now);
        let room = rooms
            .get_mut(&code)
            .ok_or_else(|| ApiError::NotFound("Watch party not found".into()))?;
        let now_ms = now_unix_ms();
        if let Some(existing) = room
            .state
            .participants
            .iter_mut()
            .find(|p| p.user_id == user.id)
        {
            let is_host = existing.is_host;
            *existing = participant_for(user, is_host);
            return Ok(room.state.clone());
        }
        if room.state.participants.len() >= TUBE_PARTY_MAX_PARTICIPANTS {
            return Err(ApiError::Conflict("This watch party is full".into()));
        }
        // An emptied room is re-hosted by whoever arrives first.
        let becomes_host = room.state.participants.is_empty();
        if becomes_host {
            room.state.host_user_id = user.id.clone();
        }
        room.state
            .participants
            .push(participant_for(user, becomes_host));
        room.empty_since = None;
        room.commit(now_ms, None);
        Ok(room.state.clone())
    }

    /// Removes `user_id`; hosting passes to the longest-present participant. An emptied room
    /// lingers for the TTL so it can be re-joined. Returns the updated state, or `None` when
    /// the room or participant does not exist.
    pub fn leave_room(&self, code: &str, user_id: &str) -> Option<TubePartyRoomState> {
        let code = normalize_party_code(code)?;
        let mut rooms = self.lock();
        let room = rooms.get_mut(&code)?;
        let idx = room
            .state
            .participants
            .iter()
            .position(|p| p.user_id == user_id)?;
        let now_ms = now_unix_ms();
        let left = room.state.participants.remove(idx);
        if left.is_host {
            if let Some(next) = room.state.participants.first_mut() {
                next.is_host = true;
                room.state.host_user_id = next.user_id.clone();
            }
        }
        if room.state.participants.is_empty() {
            room.empty_since = Some(Instant::now());
            let pos = room.projected_position(now_ms);
            room.state.is_paused = true;
            room.commit(now_ms, Some(pos));
        } else {
            room.commit(now_ms, None);
        }
        Some(room.state.clone())
    }

    /// Removes `user_id` from every room (e.g. on sign-out); returns the affected states.
    pub fn leave_all_rooms(&self, user_id: &str) -> Vec<TubePartyRoomState> {
        let codes: Vec<String> = self
            .lock()
            .iter()
            .filter(|(_, room)| room.is_participant(user_id))
            .map(|(code, _)| code.clone())
            .collect();
        codes
            .iter()
            .filter_map(|code| self.leave_room(code, user_id))
            .collect()
    }

    pub fn get_room(&self, code: &str) -> Option<TubePartyRoomState> {
        let code = normalize_party_code(code)?;
        let mut rooms = self.lock();
        Self::prune_locked(&mut rooms, Instant::now());
        rooms.get(&code).map(|r| r.state.clone())
    }

    /// Active (non-empty) rooms, most recently updated first.
    pub fn list_rooms(&self) -> Vec<TubePartyRoomState> {
        let mut rooms = self.lock();
        Self::prune_locked(&mut rooms, Instant::now());
        let mut out: Vec<TubePartyRoomState> = rooms
            .values()
            .filter(|r| !r.state.participants.is_empty())
            .map(|r| r.state.clone())
            .collect();
        out.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| a.code.cmp(&b.code))
        });
        out
    }

    /// Active (non-empty) rooms that `user_id` is currently a participant in (so private
    /// invite codes of other rooms are never enumerated to non-members).
    pub fn list_rooms_for_user(&self, user_id: &str) -> Vec<TubePartyRoomState> {
        self.list_rooms()
            .into_iter()
            .filter(|r| r.participants.iter().any(|p| p.user_id == user_id))
            .collect()
    }

    /// Rooms that `user_id` currently participates in.
    pub fn rooms_for_user(&self, user_id: &str) -> Vec<TubePartyRoomState> {
        self.lock()
            .values()
            .filter(|r| r.is_participant(user_id))
            .map(|r| r.state.clone())
            .collect()
    }

    /// Applies a playback control from a participant (host, or anyone when `shared_controls`).
    pub fn apply_control(
        &self,
        code: &str,
        user_id: &str,
        req: &TubePartyControlRequest,
    ) -> ApiResult<TubePartyRoomState> {
        let code = normalize_party_code(code)
            .ok_or_else(|| ApiError::BadRequest("Invalid watch party code".into()))?;
        let mut rooms = self.lock();
        let room = rooms
            .get_mut(&code)
            .ok_or_else(|| ApiError::NotFound("Watch party not found".into()))?;
        if !room.is_participant(user_id) {
            return Err(ApiError::Forbidden(
                "Join the watch party before controlling playback".into(),
            ));
        }
        let is_host = room.state.host_user_id == user_id;
        let host_only = req.action == TubePartyControlAction::ToggleSharedControls;
        if !is_host && (host_only || !room.state.shared_controls) {
            return Err(ApiError::Forbidden(
                "Only the host can control this watch party".into(),
            ));
        }
        let now_ms = now_unix_ms();
        match req.action {
            TubePartyControlAction::Play => {
                let pos = match req.position_secs {
                    Some(_) => require_position(req.position_secs)?,
                    None => room.projected_position(now_ms),
                };
                room.state.is_paused = false;
                room.commit(now_ms, Some(pos));
            }
            TubePartyControlAction::Pause => {
                let pos = match req.position_secs {
                    Some(_) => require_position(req.position_secs)?,
                    None => room.projected_position(now_ms),
                };
                room.state.is_paused = true;
                room.commit(now_ms, Some(pos));
            }
            TubePartyControlAction::Seek => {
                let pos = require_position(req.position_secs)?;
                room.commit(now_ms, Some(pos));
            }
            TubePartyControlAction::ChangeVideo => {
                let video_id = req.video_id.as_deref().map(str::trim).unwrap_or_default();
                if !mchub_models::is_valid_yt_video_id(video_id) {
                    return Err(ApiError::BadRequest("Invalid YouTube video id".into()));
                }
                let pos = match req.position_secs {
                    Some(_) => require_position(req.position_secs)?,
                    None => 0.0,
                };
                room.state.video_id = video_id.to_string();
                room.state.video_title = req
                    .video_title
                    .as_deref()
                    .map(|t| clean_text(t, MAX_TITLE_CHARS))
                    .unwrap_or_default();
                room.state.channel_name = req
                    .channel_name
                    .as_deref()
                    .map(|t| clean_text(t, MAX_TITLE_CHARS))
                    .unwrap_or_default();
                room.commit(now_ms, Some(pos));
            }
            TubePartyControlAction::SetRate => {
                let rate = req
                    .playback_rate
                    .filter(|r| {
                        r.is_finite() && (TUBE_PARTY_MIN_RATE..=TUBE_PARTY_MAX_RATE).contains(r)
                    })
                    .ok_or_else(|| {
                        ApiError::BadRequest("playback_rate must be between 0.25 and 4".into())
                    })?;
                let pos = room.projected_position(now_ms);
                room.state.playback_rate = rate;
                room.commit(now_ms, Some(pos));
            }
            TubePartyControlAction::ToggleSharedControls => {
                room.state.shared_controls =
                    req.shared_controls.unwrap_or(!room.state.shared_controls);
                room.commit(now_ms, None);
            }
            TubePartyControlAction::Unknown => {
                return Err(ApiError::BadRequest("Unknown watch party action".into()));
            }
        }
        Ok(room.state.clone())
    }

    /// Sends `WsServerEvent::TubePartyUpdated` with the full room JSON to every participant.
    pub fn broadcast_room_state(chat: &ChatHub, room: &TubePartyRoomState) {
        Self::broadcast_room_state_to(chat, room, &[]);
    }

    /// Like [`Self::broadcast_room_state`], additionally notifying `extra_user_ids` (e.g. a
    /// participant who just left, so their client can tear down the party UI).
    pub fn broadcast_room_state_to(
        chat: &ChatHub,
        room: &TubePartyRoomState,
        extra_user_ids: &[&str],
    ) {
        let room_json = match serde_json::to_string(room) {
            Ok(json) => json,
            Err(err) => {
                tracing::warn!(error = %err, "Failed to serialize watch party state");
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
                WsServerEvent::TubePartyUpdated {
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

    fn user(id: &str) -> UserSummary {
        UserSummary {
            id: id.into(),
            username: format!("{id}-name"),
            display_name: id.to_uppercase(),
            is_admin: false,
            has_avatar: false,
            avatar_url: None,
        }
    }

    fn create_req() -> TubePartyCreateRequest {
        TubePartyCreateRequest {
            video_id: "dQw4w9WgXcQ".into(),
            video_title: Some("Title\u{0007}".into()),
            channel_name: Some("Channel".into()),
            position_secs: Some(12.0),
            shared_controls: None,
        }
    }

    fn control(action: TubePartyControlAction) -> TubePartyControlRequest {
        TubePartyControlRequest {
            action,
            position_secs: None,
            playback_rate: None,
            video_id: None,
            video_title: None,
            channel_name: None,
            shared_controls: None,
        }
    }

    #[test]
    fn create_join_control_and_permissions() {
        let hub = TubePartyHub::new();
        let room = hub.create_room(&user("host"), &create_req()).unwrap();
        assert_eq!(room.code.len(), TUBE_PARTY_CODE_LEN);
        assert!(mchub_models::is_safe_tube_party_code(&room.code));
        assert_eq!(room.video_title, "Title");
        assert!(room.is_paused);
        assert_eq!(room.revision, 1);

        let joined = hub
            .join_room(&room.code.to_lowercase(), &user("guest"))
            .unwrap();
        assert_eq!(joined.participants.len(), 2);
        assert_eq!(joined.revision, 2);
        assert_eq!(
            hub.join_room(&room.code, &user("guest")).unwrap().revision,
            2,
            "re-join is idempotent"
        );
        assert!(matches!(
            hub.apply_control(&room.code, "guest", &control(TubePartyControlAction::Play)),
            Err(ApiError::Forbidden(_))
        ));
        assert!(matches!(
            hub.apply_control(
                &room.code,
                "stranger",
                &control(TubePartyControlAction::Play)
            ),
            Err(ApiError::Forbidden(_))
        ));

        let mut play = control(TubePartyControlAction::Play);
        play.position_secs = Some(30.0);
        let playing = hub.apply_control(&room.code, "host", &play).unwrap();
        assert!(!playing.is_paused);
        assert_eq!(playing.position_secs, 30.0);
        assert_eq!(playing.revision, 3);

        let mut rate = control(TubePartyControlAction::SetRate);
        rate.playback_rate = Some(8.0);
        assert!(hub.apply_control(&room.code, "host", &rate).is_err());
        rate.playback_rate = Some(1.5);
        let rated = hub.apply_control(&room.code, "host", &rate).unwrap();
        assert_eq!(rated.playback_rate, 1.5);
        assert!(rated.position_secs >= 30.0);

        let mut share = control(TubePartyControlAction::ToggleSharedControls);
        assert!(hub.apply_control(&room.code, "guest", &share).is_err());
        share.shared_controls = Some(true);
        assert!(
            hub.apply_control(&room.code, "host", &share)
                .unwrap()
                .shared_controls
        );

        let mut seek = control(TubePartyControlAction::Seek);
        assert!(hub.apply_control(&room.code, "guest", &seek).is_err());
        seek.position_secs = Some(100.0);
        let sought = hub.apply_control(&room.code, "guest", &seek).unwrap();
        assert!((100.0..101.0).contains(&sought.position_secs));

        let mut change = control(TubePartyControlAction::ChangeVideo);
        change.video_id = Some("bad".into());
        assert!(hub.apply_control(&room.code, "guest", &change).is_err());
        change.video_id = Some("aaaaaaaaaaa".into());
        change.video_title = Some("Next".into());
        let changed = hub.apply_control(&room.code, "guest", &change).unwrap();
        assert_eq!(changed.video_id, "aaaaaaaaaaa");
        assert_eq!(changed.position_secs, 0.0);

        let mut pause = control(TubePartyControlAction::Pause);
        pause.position_secs = Some(5.0);
        let paused = hub.apply_control(&room.code, "host", &pause).unwrap();
        assert!(paused.is_paused);
        assert_eq!(paused.position_secs, 5.0);
        assert!(hub
            .apply_control(
                &room.code,
                "host",
                &control(TubePartyControlAction::Unknown)
            )
            .is_err());
    }

    #[test]
    fn host_transfer_empty_rooms_limits_and_listing() {
        let hub = TubePartyHub::new();
        let room = hub.create_room(&user("host"), &create_req()).unwrap();
        hub.join_room(&room.code, &user("guest")).unwrap();
        let after = hub.leave_room(&room.code, "host").unwrap();
        assert_eq!(after.host_user_id, "guest");
        assert!(after.participants[0].is_host);
        assert!(hub.leave_room(&room.code, "host").is_none());

        let emptied = hub.leave_room(&room.code, "guest").unwrap();
        assert!(emptied.participants.is_empty());
        assert!(emptied.is_paused);
        assert!(hub.get_room(&room.code).is_some(), "empty room lingers");
        assert!(hub.list_rooms().is_empty(), "empty rooms are not listed");
        let rejoined = hub.join_room(&room.code, &user("late")).unwrap();
        assert_eq!(rejoined.host_user_id, "late");

        // Expire an empty room.
        hub.leave_room(&room.code, "late").unwrap();
        {
            let mut rooms = hub.lock();
            let r = rooms.get_mut(&room.code).unwrap();
            r.empty_since = Some(Instant::now() - TUBE_PARTY_EMPTY_TTL - Duration::from_secs(1));
        }
        assert_eq!(hub.prune_expired(), 1);
        assert!(hub.get_room(&room.code).is_none());
        assert!(matches!(
            hub.join_room(&room.code, &user("x")),
            Err(ApiError::NotFound(_))
        ));

        hub.create_room(&user("a"), &create_req()).unwrap();
        hub.create_room(&user("a"), &create_req()).unwrap();
        assert!(matches!(
            hub.create_room(&user("a"), &create_req()),
            Err(ApiError::TooManyRequests(_))
        ));
        assert_eq!(hub.list_rooms().len(), 2);
        assert_eq!(hub.rooms_for_user("a").len(), 2);
        assert_eq!(hub.leave_all_rooms("a").len(), 2);
        assert!(hub.rooms_for_user("a").is_empty());
        assert!(hub.join_room("bad!", &user("x")).is_err());

        let mut bad = create_req();
        bad.video_id = "nope".into();
        assert!(hub.create_room(&user("b"), &bad).is_err());
    }

    #[test]
    fn room_and_participant_caps() {
        let hub = TubePartyHub::new();
        let room = hub.create_room(&user("host"), &create_req()).unwrap();
        for i in 1..TUBE_PARTY_MAX_PARTICIPANTS {
            hub.join_room(&room.code, &user(&format!("g{i}"))).unwrap();
        }
        assert!(matches!(
            hub.join_room(&room.code, &user("overflow")),
            Err(ApiError::Conflict(_))
        ));
        for i in 0..(TUBE_PARTY_MAX_ROOMS - 1) {
            hub.create_room(&user(&format!("h{i}")), &create_req())
                .unwrap();
        }
        assert!(matches!(
            hub.create_room(&user("one-more"), &create_req()),
            Err(ApiError::ServiceUnavailable(_))
        ));
    }

    #[test]
    fn create_and_leave_three_times_succeeds() {
        let hub = TubePartyHub::new();
        for _ in 0..3 {
            let room = hub
                .create_room(&user("host"), &create_req())
                .expect("starting a new party after leaving previous empty rooms must succeed");
            assert!(hub.leave_room(&room.code, "host").is_some());
        }
    }

    #[test]
    fn broadcast_serializes_room_for_each_participant() {
        let hub = TubePartyHub::new();
        let chat = ChatHub::new();
        let room = hub.create_room(&user("host"), &create_req()).unwrap();
        // No connected sockets: must be a silent no-op.
        TubePartyHub::broadcast_room_state(&chat, &room);
        TubePartyHub::broadcast_room_state_to(&chat, &room, &["left-user"]);
    }
}
