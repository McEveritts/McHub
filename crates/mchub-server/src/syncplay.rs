//! Synchronized Watch Party (SyncPlay Rooms) REST + WebSocket engine (`/api/hub/syncplay/*`).

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use axum::{
    extract::{
        ws::{CloseFrame, Message, Utf8Bytes, WebSocket, WebSocketUpgrade},
        Path, State,
    },
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use chrono::Utc;
use mchub_models::{
    clamp_syncplay_position_ticks, clamp_syncplay_rate, is_safe_media_id, normalize_syncplay_code,
    project_syncplay_position_ticks, CreateSyncPlayRoomRequest, LeaveSyncPlayRoomResponse,
    SyncPlayClientMessage, SyncPlayParticipant, SyncPlayRoomState, SyncPlayRoomSummary,
    SyncPlayRoomsResponse, SyncPlayServerMessage, UserSummary, MAX_MEDIA_TITLE_CHARS,
    SYNCPLAY_CODE_ALPHABET, SYNCPLAY_CODE_LEN, SYNCPLAY_MAX_PARTICIPANTS_PER_ROOM,
    SYNCPLAY_MAX_ROOMS, SYNCPLAY_MAX_WS_BYTES, TICKS_PER_SECOND,
};
use rand::rngs::SysRng;
use rand::TryRng;
use tokio::sync::{broadcast, watch};
use tracing::{debug, warn};

use crate::{
    auth::{self, AuthUser},
    error::{ApiError, ApiResult},
    state::{AppState, LoginRateLimiter},
};

const SYNCPLAY_IDLE_ROOM_TTL: Duration = Duration::from_secs(5 * 60);
const ROOM_BROADCAST_CAPACITY: usize = 128;
const MAX_HOSTED_ROOMS_PER_USER: usize = 4;
const MAX_CONNS_PER_USER_PER_ROOM: usize = 6;
const MAX_CONNS_PER_USER_TOTAL: usize = 12;
const MAX_TOTAL_WS_CONNS: usize = 512;
const ROOM_CREATE_RATE_LIMIT_MAX: usize = 12;
const ROOM_CREATE_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);
const WS_CONTROL_MAX_EVENTS: usize = 20;
const WS_CONTROL_WINDOW: Duration = Duration::from_secs(5);
const WS_PING_MAX_EVENTS: usize = 30;
const WS_PING_WINDOW: Duration = Duration::from_secs(10);
const WS_MAX_THROTTLE_STRIKES: u8 = 5;
const WS_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
const WS_LIVENESS_TIMEOUT: Duration = Duration::from_secs(75);
const WS_SEND_TIMEOUT: Duration = Duration::from_secs(10);
const WS_CLOSE_SEND_TIMEOUT: Duration = Duration::from_secs(2);
const WS_CLOSE_POLICY_VIOLATION_CODE: u16 = 1008;
const WS_CLOSE_SERVICE_RESTART_CODE: u16 = 1012;
const WS_CLOSE_RESYNC_CODE: u16 = 4000;
const WS_CLOSE_SESSION_REVOKED_CODE: u16 = 4001;
const WS_CLOSE_LEFT_ROOM_CODE: u16 = 4002;
const WS_CLOSE_ROOM_CLOSED_CODE: u16 = 4003;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CloseReason {
    SessionRevoked,
    LeftRoom,
    ServiceRestart,
}

#[derive(Debug)]
struct RoomConn {
    session_hash: String,
    close_tx: watch::Sender<Option<CloseReason>>,
}

#[derive(Debug)]
struct ParticipantRecord {
    user_id: String,
    username: String,
    display_name: String,
    avatar_url: Option<String>,
    is_buffering: bool,
    joined_at_ms: i64,
    join_seq: u64,
    conns: HashMap<u64, RoomConn>,
}

struct RoomRecord {
    code: String,
    item_id: String,
    item_title: String,
    host_user_id: String,
    host_name: String,
    shared_controls: bool,
    is_paused: bool,
    position_ticks: i64,
    playback_rate: f64,
    updated_at_ms: i64,
    revision: u64,
    next_join_seq: u64,
    empty_since: Option<Instant>,
    participants: HashMap<String, ParticipantRecord>,
    tx: broadcast::Sender<Utf8Bytes>,
}

impl RoomRecord {
    fn total_ws_conns(&self) -> usize {
        self.participants.values().map(|p| p.conns.len()).sum()
    }

    fn snapshot(&self) -> SyncPlayRoomState {
        let mut participants: Vec<SyncPlayParticipant> = self
            .participants
            .values()
            .map(|p| SyncPlayParticipant {
                user_id: p.user_id.clone(),
                username: p.username.clone(),
                display_name: p.display_name.clone(),
                avatar_url: p.avatar_url.clone(),
                is_host: p.user_id == self.host_user_id,
                is_buffering: p.is_buffering,
                joined_at_ms: p.joined_at_ms,
            })
            .collect();
        participants.sort_by(|a, b| {
            b.is_host
                .cmp(&a.is_host)
                .then_with(|| a.joined_at_ms.cmp(&b.joined_at_ms))
                .then_with(|| a.user_id.cmp(&b.user_id))
        });

        SyncPlayRoomState {
            code: self.code.clone(),
            item_id: self.item_id.clone(),
            item_title: self.item_title.clone(),
            host_user_id: self.host_user_id.clone(),
            shared_controls: self.shared_controls,
            is_paused: self.is_paused,
            position_ticks: clamp_syncplay_position_ticks(self.position_ticks),
            playback_rate: clamp_syncplay_rate(self.playback_rate),
            updated_at_ms: self.updated_at_ms,
            revision: self.revision,
            participants,
        }
    }

    fn projected_snapshot(&self, now_ms: i64) -> SyncPlayRoomState {
        let mut snap = self.snapshot();
        snap.position_ticks = project_syncplay_position_ticks(&snap, now_ms);
        snap.updated_at_ms = now_ms;
        snap
    }

    fn sync_position_to(&mut self, now_ms: i64) {
        let snap = self.snapshot();
        self.position_ticks = project_syncplay_position_ticks(&snap, now_ms);
        self.updated_at_ms = now_ms;
    }

    fn summary(&self) -> SyncPlayRoomSummary {
        let host_name = self
            .participants
            .get(&self.host_user_id)
            .map(|p| p.display_name.clone())
            .unwrap_or_else(|| self.host_name.clone());
        SyncPlayRoomSummary {
            code: self.code.clone(),
            item_id: self.item_id.clone(),
            item_title: self.item_title.clone(),
            host_user_id: self.host_user_id.clone(),
            host_name,
            participant_count: self.participants.len(),
            shared_controls: self.shared_controls,
            is_paused: self.is_paused,
        }
    }

    fn promote_next_host(&mut self) -> Option<String> {
        let next_host_id = self
            .participants
            .values()
            .min_by(|a, b| {
                let a_connected = !a.conns.is_empty();
                let b_connected = !b.conns.is_empty();
                b_connected
                    .cmp(&a_connected)
                    .then_with(|| a.join_seq.cmp(&b.join_seq))
                    .then_with(|| a.user_id.cmp(&b.user_id))
            })
            .map(|p| p.user_id.clone())?;
        self.host_user_id = next_host_id.clone();
        if let Some(host) = self.participants.get(&next_host_id) {
            self.host_name = host.display_name.clone();
            Some(host.display_name.clone())
        } else {
            None
        }
    }

    fn broadcast_state(
        &self,
        server_now_ms: i64,
        actor_name: Option<String>,
        action_summary: Option<String>,
    ) {
        let msg = SyncPlayServerMessage::State {
            room: self.snapshot(),
            server_now_ms,
            actor_name,
            action_summary,
        };
        if let Some(frame) = serialize_server_msg(&msg) {
            let _ = self.tx.send(frame);
        }
    }

    fn collect_all_closers(&self) -> Vec<watch::Sender<Option<CloseReason>>> {
        self.participants
            .values()
            .flat_map(|p| p.conns.values().map(|c| c.close_tx.clone()))
            .collect()
    }
}

#[derive(Default)]
struct SyncPlayInner {
    rooms: HashMap<String, RoomRecord>,
    total_ws_conns: usize,
    per_user_ws: HashMap<String, usize>,
}

impl SyncPlayInner {
    fn reap_idle_rooms_locked(&mut self, now: Instant, max_idle: Duration) -> usize {
        let to_remove: Vec<String> = self
            .rooms
            .iter()
            .filter(|(_, room)| {
                room.total_ws_conns() == 0
                    && room
                        .empty_since
                        .is_some_and(|since| now.saturating_duration_since(since) >= max_idle)
            })
            .map(|(code, _)| code.clone())
            .collect();
        let count = to_remove.len();
        for code in to_remove {
            self.rooms.remove(&code);
        }
        count
    }
}

struct WsEventThrottle {
    max_events: usize,
    window: Duration,
    timestamps: VecDeque<Instant>,
}

impl WsEventThrottle {
    fn new(max_events: usize, window: Duration) -> Self {
        Self {
            max_events,
            window,
            timestamps: VecDeque::with_capacity(max_events),
        }
    }

    fn allow(&mut self, now: Instant) -> bool {
        if self.max_events == 0 {
            return false;
        }
        while let Some(&oldest) = self.timestamps.front() {
            if now.saturating_duration_since(oldest) >= self.window {
                self.timestamps.pop_front();
            } else {
                break;
            }
        }
        if self.timestamps.len() >= self.max_events {
            return false;
        }
        self.timestamps.push_back(now);
        true
    }
}

struct WsGlobalConnPermit {
    syncplay: Arc<SyncPlayState>,
    user_id: String,
}

impl Drop for WsGlobalConnPermit {
    fn drop(&mut self) {
        let mut inner = self
            .syncplay
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        inner.total_ws_conns = inner.total_ws_conns.saturating_sub(1);
        if let Some(count) = inner.per_user_ws.get_mut(&self.user_id) {
            if *count <= 1 {
                inner.per_user_ws.remove(&self.user_id);
            } else {
                *count -= 1;
            }
        }
    }
}

struct WsRoomConnGuard {
    syncplay: Arc<SyncPlayState>,
    code: String,
    user_id: String,
    display_name: String,
    conn_id: u64,
}

impl Drop for WsRoomConnGuard {
    fn drop(&mut self) {
        self.syncplay.unregister_ws_connection(
            &self.code,
            &self.user_id,
            &self.display_name,
            self.conn_id,
        );
    }
}

enum JoinRoomError {
    NotFound,
    RoomFull,
    TooManyTabs,
}

struct JoinedWsContext {
    rx: broadcast::Receiver<Utf8Bytes>,
    close_rx: watch::Receiver<Option<CloseReason>>,
    initial_state: Option<SyncPlayServerMessage>,
}

pub struct SyncPlayState {
    inner: Mutex<SyncPlayInner>,
    next_conn_id: AtomicU64,
    create_limiter: LoginRateLimiter,
    shutdown_tx: watch::Sender<bool>,
}

impl Default for SyncPlayState {
    fn default() -> Self {
        Self::new()
    }
}

impl SyncPlayState {
    pub fn new() -> Self {
        let (shutdown_tx, _) = watch::channel(false);
        Self {
            inner: Mutex::new(SyncPlayInner::default()),
            next_conn_id: AtomicU64::new(1),
            create_limiter: LoginRateLimiter::new(
                ROOM_CREATE_RATE_LIMIT_MAX,
                ROOM_CREATE_RATE_LIMIT_WINDOW,
            ),
            shutdown_tx,
        }
    }

    pub fn disconnect_session(&self, user_id: &str, session_hash: &str) {
        let closers: Vec<watch::Sender<Option<CloseReason>>> = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner
                .rooms
                .values()
                .filter_map(|room| room.participants.get(user_id))
                .flat_map(|p| p.conns.values())
                .filter(|c| c.session_hash == session_hash)
                .map(|c| c.close_tx.clone())
                .collect()
        };
        for tx in closers {
            let _ = tx.send(Some(CloseReason::SessionRevoked));
        }
    }

    pub fn disconnect_other_sessions(&self, user_id: &str, keep_session_hash: &str) {
        let closers: Vec<watch::Sender<Option<CloseReason>>> = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner
                .rooms
                .values()
                .filter_map(|room| room.participants.get(user_id))
                .flat_map(|p| p.conns.values())
                .filter(|c| c.session_hash != keep_session_hash)
                .map(|c| c.close_tx.clone())
                .collect()
        };
        for tx in closers {
            let _ = tx.send(Some(CloseReason::SessionRevoked));
        }
    }

    pub fn disconnect_user(&self, user_id: &str) {
        let now_ms = current_unix_ms();
        let now_inst = Instant::now();
        let closers: Vec<watch::Sender<Option<CloseReason>>> = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut all_closers = Vec::new();
            for room in inner.rooms.values_mut() {
                let has_conns = room
                    .participants
                    .get(user_id)
                    .is_some_and(|p| !p.conns.is_empty());
                if has_conns {
                    if let Some(p) = room.participants.get(user_id) {
                        all_closers.extend(p.conns.values().map(|c| c.close_tx.clone()));
                    }
                } else if let Some(removed) = room.participants.remove(user_id) {
                    // Evict 0-connection participants (e.g. room creator who never attached a WS)
                    // immediately so banned/deleted accounts cannot stay stuck as ghost host.
                    if room.total_ws_conns() == 0 {
                        room.empty_since = Some(now_inst);
                    }
                    if !room.participants.is_empty() {
                        let summary = if room.host_user_id == user_id {
                            if let Some(new_host) = room.promote_next_host() {
                                format!(
                                    "{} disconnected · {new_host} is now host",
                                    removed.display_name
                                )
                            } else {
                                format!("{} disconnected", removed.display_name)
                            }
                        } else {
                            format!("{} disconnected", removed.display_name)
                        };
                        room.sync_position_to(now_ms);
                        room.revision = room.revision.saturating_add(1);
                        room.broadcast_state(now_ms, Some(removed.display_name), Some(summary));
                    }
                }
            }
            all_closers
        };
        for tx in closers {
            let _ = tx.send(Some(CloseReason::SessionRevoked));
        }
    }

    pub fn reap_idle_rooms(&self) -> usize {
        self.reap_idle_rooms_with_ttl(SYNCPLAY_IDLE_ROOM_TTL)
    }

    pub fn reap_idle_rooms_with_ttl(&self, max_idle: Duration) -> usize {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.reap_idle_rooms_locked(Instant::now(), max_idle)
    }

    pub fn close_all(&self) {
        let _ = self.shutdown_tx.send(true);
        let closers: Vec<watch::Sender<Option<CloseReason>>> = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut all = Vec::new();
            for room in inner.rooms.values() {
                all.extend(room.collect_all_closers());
            }
            inner.rooms.clear();
            all
        };
        for tx in closers {
            let _ = tx.send(Some(CloseReason::ServiceRestart));
        }
    }

    pub fn room_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rooms
            .len()
    }

    fn list_rooms(&self) -> Vec<SyncPlayRoomSummary> {
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.reap_idle_rooms_locked(now, SYNCPLAY_IDLE_ROOM_TTL);
        let mut rooms: Vec<(i64, SyncPlayRoomSummary)> = inner
            .rooms
            .values()
            .filter(|r| !r.participants.is_empty())
            .map(|r| (r.updated_at_ms, r.summary()))
            .collect();
        rooms.sort_by(|(a_ts, a), (b_ts, b)| {
            b.participant_count
                .cmp(&a.participant_count)
                .then_with(|| b_ts.cmp(a_ts))
                .then_with(|| a.code.cmp(&b.code))
        });
        rooms.into_iter().map(|(_, summary)| summary).collect()
    }

    fn create_room(
        &self,
        user: &UserSummary,
        req: &CreateSyncPlayRoomRequest,
    ) -> ApiResult<SyncPlayRoomState> {
        let item_id = req.item_id.trim();
        if !is_safe_media_id(item_id) {
            return Err(ApiError::BadRequest("Invalid media item ID.".into()));
        }
        let item_title = sanitize_item_title(req.item_title.as_deref());
        let position_ticks = clamp_syncplay_position_ticks(req.position_ticks);
        let now_ms = current_unix_ms();
        let now_inst = Instant::now();

        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.reap_idle_rooms_locked(now_inst, SYNCPLAY_IDLE_ROOM_TTL);
        if inner
            .rooms
            .values()
            .filter(|r| r.host_user_id == user.id)
            .count()
            >= MAX_HOSTED_ROOMS_PER_USER
        {
            return Err(ApiError::TooManyRequests(
                "You already host the maximum number of Watch Together rooms.".into(),
            ));
        }
        if inner.rooms.len() >= SYNCPLAY_MAX_ROOMS {
            return Err(ApiError::ServiceUnavailable(
                "Maximum number of active Watch Together rooms reached. Try again shortly.".into(),
            ));
        }

        let code = generate_unique_code(&inner.rooms)?;
        let (tx, _) = broadcast::channel(ROOM_BROADCAST_CAPACITY);
        let mut participants = HashMap::new();
        participants.insert(
            user.id.clone(),
            ParticipantRecord {
                user_id: user.id.clone(),
                username: user.username.clone(),
                display_name: user.display_name.clone(),
                avatar_url: user.avatar_url.clone(),
                is_buffering: false,
                joined_at_ms: now_ms,
                join_seq: 1,
                conns: HashMap::new(),
            },
        );

        let room = RoomRecord {
            code: code.clone(),
            item_id: item_id.to_string(),
            item_title,
            host_user_id: user.id.clone(),
            host_name: user.display_name.clone(),
            shared_controls: req.shared_controls,
            is_paused: req.is_paused,
            position_ticks,
            playback_rate: 1.0,
            updated_at_ms: now_ms,
            revision: 1,
            next_join_seq: 2,
            empty_since: Some(now_inst),
            participants,
            tx,
        };
        let snapshot = room.snapshot();
        inner.rooms.insert(code, room);
        Ok(snapshot)
    }

    fn leave_room(&self, code: &str, user: &UserSummary) -> ApiResult<LeaveSyncPlayRoomResponse> {
        let now_ms = current_unix_ms();
        let now_inst = Instant::now();
        let closers: Vec<watch::Sender<Option<CloseReason>>> = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(room) = inner.rooms.get_mut(code) else {
                return Err(ApiError::NotFound("Watch Together room not found.".into()));
            };

            let removed = room.participants.remove(&user.id);
            let closers = match removed {
                Some(participant) => {
                    let closers: Vec<watch::Sender<Option<CloseReason>>> = participant
                        .conns
                        .into_values()
                        .map(|c| c.close_tx)
                        .collect();

                    if room.total_ws_conns() == 0 {
                        room.empty_since = Some(now_inst);
                    }

                    if !room.participants.is_empty() {
                        let summary = if room.host_user_id == user.id {
                            if let Some(new_host) = room.promote_next_host() {
                                format!(
                                    "{} left · {new_host} is now host",
                                    participant.display_name
                                )
                            } else {
                                format!("{} left the room", participant.display_name)
                            }
                        } else {
                            format!("{} left the room", participant.display_name)
                        };
                        room.sync_position_to(now_ms);
                        room.revision = room.revision.saturating_add(1);
                        room.broadcast_state(now_ms, Some(participant.display_name), Some(summary));
                    }
                    closers
                }
                None => Vec::new(),
            };
            closers
        };

        for tx in closers {
            let _ = tx.send(Some(CloseReason::LeftRoom));
        }

        Ok(LeaveSyncPlayRoomResponse {
            ok: true,
            code: code.to_string(),
        })
    }

    fn preflight_ws_join(
        self: &Arc<Self>,
        code: &str,
        user_id: &str,
    ) -> ApiResult<WsGlobalConnPermit> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.reap_idle_rooms_locked(Instant::now(), SYNCPLAY_IDLE_ROOM_TTL);
        let Some(room) = inner.rooms.get(code) else {
            return Err(ApiError::NotFound("Watch Together room not found.".into()));
        };
        if let Some(existing) = room.participants.get(user_id) {
            if existing.conns.len() >= MAX_CONNS_PER_USER_PER_ROOM {
                return Err(ApiError::TooManyRequests(
                    "Too many active tabs connected to this Watch Together room.".into(),
                ));
            }
        } else if room.participants.len() >= SYNCPLAY_MAX_PARTICIPANTS_PER_ROOM {
            return Err(ApiError::Conflict("Watch Together room is full.".into()));
        }
        let user_total_conns = inner.per_user_ws.get(user_id).copied().unwrap_or(0);
        if user_total_conns >= MAX_CONNS_PER_USER_TOTAL {
            return Err(ApiError::TooManyRequests(
                "Too many Watch Together connections open for your account.".into(),
            ));
        }
        if inner.total_ws_conns >= MAX_TOTAL_WS_CONNS {
            return Err(ApiError::ServiceUnavailable(
                "Watch Together connection limit reached. Please try again shortly.".into(),
            ));
        }
        inner.total_ws_conns += 1;
        *inner.per_user_ws.entry(user_id.to_string()).or_insert(0) += 1;
        Ok(WsGlobalConnPermit {
            syncplay: Arc::clone(self),
            user_id: user_id.to_string(),
        })
    }

    fn register_ws_connection(
        &self,
        code: &str,
        user: &UserSummary,
        session_hash: String,
        conn_id: u64,
    ) -> Result<JoinedWsContext, JoinRoomError> {
        let now_ms = current_unix_ms();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(room) = inner.rooms.get_mut(code) else {
            return Err(JoinRoomError::NotFound);
        };

        let (close_tx, close_rx) = watch::channel(None);
        let is_new_participant = if let Some(existing) = room.participants.get_mut(&user.id) {
            if existing.conns.len() >= MAX_CONNS_PER_USER_PER_ROOM {
                return Err(JoinRoomError::TooManyTabs);
            }
            existing.username = user.username.clone();
            existing.display_name = user.display_name.clone();
            existing.avatar_url = user.avatar_url.clone();
            existing.conns.insert(
                conn_id,
                RoomConn {
                    session_hash,
                    close_tx,
                },
            );
            false
        } else {
            if room.participants.len() >= SYNCPLAY_MAX_PARTICIPANTS_PER_ROOM {
                return Err(JoinRoomError::RoomFull);
            }
            let seq = room.next_join_seq;
            room.next_join_seq = room.next_join_seq.saturating_add(1);
            let mut conns = HashMap::new();
            conns.insert(
                conn_id,
                RoomConn {
                    session_hash,
                    close_tx,
                },
            );
            room.participants.insert(
                user.id.clone(),
                ParticipantRecord {
                    user_id: user.id.clone(),
                    username: user.username.clone(),
                    display_name: user.display_name.clone(),
                    avatar_url: user.avatar_url.clone(),
                    is_buffering: false,
                    joined_at_ms: now_ms,
                    join_seq: seq,
                    conns,
                },
            );
            if !room.participants.contains_key(&room.host_user_id) {
                room.host_user_id = user.id.clone();
                room.host_name = user.display_name.clone();
            }
            true
        };

        room.empty_since = None;
        let rx = room.tx.subscribe();

        let initial_state = if is_new_participant {
            room.sync_position_to(now_ms);
            room.revision = room.revision.saturating_add(1);
            let summary = format!("{} joined", user.display_name);
            room.broadcast_state(now_ms, Some(user.display_name.clone()), Some(summary));
            None
        } else {
            Some(SyncPlayServerMessage::State {
                room: room.projected_snapshot(now_ms),
                server_now_ms: now_ms,
                actor_name: None,
                action_summary: None,
            })
        };

        Ok(JoinedWsContext {
            rx,
            close_rx,
            initial_state,
        })
    }

    fn unregister_ws_connection(
        &self,
        code: &str,
        user_id: &str,
        display_name: &str,
        conn_id: u64,
    ) {
        let now_ms = current_unix_ms();
        let now_inst = Instant::now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(room) = inner.rooms.get_mut(code) else {
            return;
        };

        let removed_participant = match room.participants.get_mut(user_id) {
            Some(participant) => {
                if participant.conns.remove(&conn_id).is_some() && participant.conns.is_empty() {
                    room.participants.remove(user_id)
                } else {
                    None
                }
            }
            None => None,
        };

        if room.total_ws_conns() == 0 && room.empty_since.is_none() {
            room.empty_since = Some(now_inst);
        }

        if let Some(left) = removed_participant {
            if !room.participants.is_empty() {
                let actor_name = if left.display_name.trim().is_empty() {
                    display_name.to_string()
                } else {
                    left.display_name
                };
                let summary = if room.host_user_id == user_id {
                    if let Some(new_host) = room.promote_next_host() {
                        format!("{actor_name} left · {new_host} is now host")
                    } else {
                        format!("{actor_name} left the room")
                    }
                } else {
                    format!("{actor_name} left the room")
                };
                room.sync_position_to(now_ms);
                room.revision = room.revision.saturating_add(1);
                room.broadcast_state(now_ms, Some(actor_name), Some(summary));
            }
        }
    }

    fn apply_client_message(
        &self,
        code: &str,
        user: &UserSummary,
        msg: SyncPlayClientMessage,
    ) -> Result<(), String> {
        let now_ms = current_unix_ms();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(room) = inner.rooms.get_mut(code) else {
            return Err("Watch Together room no longer exists.".to_string());
        };
        if !room.participants.contains_key(&user.id) {
            return Err("You are no longer in this Watch Together room.".to_string());
        }

        let is_host = room.host_user_id == user.id;
        let can_control = is_host || room.shared_controls;
        let actor_name = user.display_name.clone();

        match msg {
            SyncPlayClientMessage::Play { position_ticks } => {
                if !can_control {
                    return Err("Only the room host can control playback right now.".to_string());
                }
                room.is_paused = false;
                room.position_ticks = clamp_syncplay_position_ticks(position_ticks);
                room.updated_at_ms = now_ms;
                room.revision = room.revision.saturating_add(1);
                let summary = format!("{actor_name} resumed playback");
                room.broadcast_state(now_ms, Some(actor_name), Some(summary));
                Ok(())
            }
            SyncPlayClientMessage::Pause { position_ticks } => {
                if !can_control {
                    return Err("Only the room host can control playback right now.".to_string());
                }
                room.is_paused = true;
                room.position_ticks = clamp_syncplay_position_ticks(position_ticks);
                room.updated_at_ms = now_ms;
                room.revision = room.revision.saturating_add(1);
                let summary = format!("{actor_name} paused playback");
                room.broadcast_state(now_ms, Some(actor_name), Some(summary));
                Ok(())
            }
            SyncPlayClientMessage::Seek { position_ticks } => {
                if !can_control {
                    return Err("Only the room host can control playback right now.".to_string());
                }
                room.position_ticks = clamp_syncplay_position_ticks(position_ticks);
                room.updated_at_ms = now_ms;
                room.revision = room.revision.saturating_add(1);
                let summary = format!(
                    "{actor_name} jumped to {}",
                    format_ticks_clock(room.position_ticks)
                );
                room.broadcast_state(now_ms, Some(actor_name), Some(summary));
                Ok(())
            }
            SyncPlayClientMessage::SetRate {
                playback_rate,
                position_ticks,
            } => {
                if !can_control {
                    return Err("Only the room host can control playback right now.".to_string());
                }
                room.playback_rate = clamp_syncplay_rate(playback_rate);
                room.position_ticks = clamp_syncplay_position_ticks(position_ticks);
                room.updated_at_ms = now_ms;
                room.revision = room.revision.saturating_add(1);
                let summary = format!(
                    "{actor_name} set speed to {}",
                    format_rate_label(room.playback_rate)
                );
                room.broadcast_state(now_ms, Some(actor_name), Some(summary));
                Ok(())
            }
            SyncPlayClientMessage::SwitchItem {
                item_id,
                item_title,
                position_ticks,
            } => {
                if !can_control {
                    return Err("Only the room host can control playback right now.".to_string());
                }
                let clean_id = item_id.trim();
                if !is_safe_media_id(clean_id) {
                    return Err("Invalid media item ID.".to_string());
                }
                room.item_id = clean_id.to_string();
                room.item_title = sanitize_item_title(item_title.as_deref());
                room.position_ticks = clamp_syncplay_position_ticks(position_ticks);
                room.updated_at_ms = now_ms;
                room.revision = room.revision.saturating_add(1);
                for participant in room.participants.values_mut() {
                    participant.is_buffering = false;
                }
                let summary = format!("{actor_name} switched to {}", room.item_title);
                room.broadcast_state(now_ms, Some(actor_name), Some(summary));
                Ok(())
            }
            SyncPlayClientMessage::SetBuffering { is_buffering } => {
                let changed = room.participants.get_mut(&user.id).is_some_and(|p| {
                    if p.is_buffering != is_buffering {
                        p.is_buffering = is_buffering;
                        true
                    } else {
                        false
                    }
                });
                if changed {
                    room.sync_position_to(now_ms);
                    room.revision = room.revision.saturating_add(1);
                    let summary = if is_buffering {
                        format!("{actor_name} is buffering")
                    } else {
                        format!("{actor_name} is ready")
                    };
                    room.broadcast_state(now_ms, Some(actor_name), Some(summary));
                }
                Ok(())
            }
            SyncPlayClientMessage::SetSharedControls { shared_controls } => {
                if !is_host {
                    return Err("Only the room host can change shared controls.".to_string());
                }
                room.shared_controls = shared_controls;
                room.sync_position_to(now_ms);
                room.revision = room.revision.saturating_add(1);
                let summary = if shared_controls {
                    format!("{actor_name} enabled shared controls")
                } else {
                    format!("{actor_name} limited controls to host")
                };
                room.broadcast_state(now_ms, Some(actor_name), Some(summary));
                Ok(())
            }
            SyncPlayClientMessage::Ping { .. } => Ok(()),
        }
    }
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/rooms", get(list_rooms).post(create_room))
        .route("/rooms/{code}/leave", post(leave_room))
        .route("/rooms/{code}/ws", get(ws_handler))
}

fn no_store_json<T: serde::Serialize>(status: StatusCode, payload: T) -> Response {
    let mut resp = (status, Json(payload)).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

async fn list_rooms(State(state): State<Arc<AppState>>, mut auth: AuthUser) -> ApiResult<Response> {
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;
    let rooms = state.syncplay.list_rooms();
    Ok(no_store_json(
        StatusCode::OK,
        SyncPlayRoomsResponse { rooms },
    ))
}

async fn create_room(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    mut auth: AuthUser,
    Json(req): Json<CreateSyncPlayRoomRequest>,
) -> ApiResult<Response> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;

    if let Err(retry_secs) = state
        .syncplay
        .create_limiter
        .check_and_record(&auth.session.user.id)
    {
        return Err(ApiError::TooManyRequests(format!(
            "Too many Watch Together rooms created. Please wait {retry_secs}s and try again."
        )));
    }

    let created = state.syncplay.create_room(&auth.session.user, &req)?;
    Ok(no_store_json(StatusCode::CREATED, created))
}

async fn leave_room(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    mut auth: AuthUser,
    Path(raw_code): Path<String>,
) -> ApiResult<Response> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;

    let code = normalize_syncplay_code(&raw_code)
        .ok_or_else(|| ApiError::NotFound("Watch Together room not found.".into()))?;
    let resp = state.syncplay.leave_room(&code, &auth.session.user)?;
    Ok(no_store_json(StatusCode::OK, resp))
}

async fn ws_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    Path(raw_code): Path<String>,
    ws: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    if headers.get(header::ORIGIN).is_none() {
        return Err(ApiError::Forbidden(
            "WebSocket upgrade requires a valid same-origin Origin header.".into(),
        ));
    }
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;

    let state_for_auth = Arc::clone(&state);
    let mut auth =
        tokio::task::spawn_blocking(move || auth::load_auth_user(&state_for_auth, &headers))
            .await
            .map_err(|e| ApiError::Internal(format!("Auth lookup task failed: {e}")))??;
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;

    let code = normalize_syncplay_code(&raw_code)
        .ok_or_else(|| ApiError::NotFound("Watch Together room not found.".into()))?;
    let permit = state
        .syncplay
        .preflight_ws_join(&code, &auth.session.user.id)?;

    Ok(ws
        .max_message_size(SYNCPLAY_MAX_WS_BYTES * 2)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            handle_ws(state, auth, code, socket).await;
        }))
}

async fn handle_ws(state: Arc<AppState>, auth: AuthUser, code: String, mut socket: WebSocket) {
    let conn_id = state.syncplay.next_conn_id.fetch_add(1, Ordering::Relaxed);
    let joined = match state.syncplay.register_ws_connection(
        &code,
        &auth.session.user,
        auth.session.token_hash.clone(),
        conn_id,
    ) {
        Ok(joined) => joined,
        Err(JoinRoomError::NotFound) => {
            let _ = send_server_msg(
                &mut socket,
                &SyncPlayServerMessage::RoomClosed {
                    code,
                    reason: "Watch Together room not found.".to_string(),
                },
            )
            .await;
            send_ws_close(&mut socket, WS_CLOSE_ROOM_CLOSED_CODE, "room_not_found").await;
            return;
        }
        Err(JoinRoomError::RoomFull) => {
            let _ = send_server_msg(
                &mut socket,
                &SyncPlayServerMessage::Error {
                    message: "Watch Together room is full.".to_string(),
                },
            )
            .await;
            send_ws_close(&mut socket, WS_CLOSE_ROOM_CLOSED_CODE, "room_full").await;
            return;
        }
        Err(JoinRoomError::TooManyTabs) => {
            let _ = send_server_msg(
                &mut socket,
                &SyncPlayServerMessage::Error {
                    message: "Too many active tabs connected to this room.".to_string(),
                },
            )
            .await;
            send_ws_close(&mut socket, WS_CLOSE_RESYNC_CODE, "too_many_tabs").await;
            return;
        }
    };

    let _room_guard = WsRoomConnGuard {
        syncplay: Arc::clone(&state.syncplay),
        code: code.clone(),
        user_id: auth.session.user.id.clone(),
        display_name: auth.session.user.display_name.clone(),
        conn_id,
    };

    let mut room_rx = joined.rx;
    let mut close_rx = joined.close_rx;
    let mut shutdown_rx = state.syncplay.shutdown_tx.subscribe();

    if let Some(initial) = joined.initial_state {
        if send_server_msg(&mut socket, &initial).await.is_err() {
            return;
        }
    }

    let mut control_throttle = WsEventThrottle::new(WS_CONTROL_MAX_EVENTS, WS_CONTROL_WINDOW);
    let mut ping_throttle = WsEventThrottle::new(WS_PING_MAX_EVENTS, WS_PING_WINDOW);
    let mut throttle_strikes: u8 = 0;
    let mut last_inbound = Instant::now();
    let mut keepalive = tokio::time::interval(WS_KEEPALIVE_INTERVAL);
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    keepalive.tick().await;

    loop {
        tokio::select! {
            inbound = socket.recv() => {
                if matches!(inbound, Some(Ok(_))) {
                    last_inbound = Instant::now();
                }
                match inbound {
                    Some(Ok(Message::Text(text))) => {
                        if text.len() > SYNCPLAY_MAX_WS_BYTES {
                            if !control_throttle.allow(Instant::now()) {
                                throttle_strikes = throttle_strikes.saturating_add(1);
                                if throttle_strikes >= WS_MAX_THROTTLE_STRIKES {
                                    send_ws_close(&mut socket, WS_CLOSE_POLICY_VIOLATION_CODE, "rate_limited").await;
                                    break;
                                }
                            }
                            if send_server_msg(
                                &mut socket,
                                &SyncPlayServerMessage::Error {
                                    message: "WebSocket message exceeds 8 KB size limit.".to_string(),
                                },
                            )
                            .await
                            .is_err()
                            {
                                break;
                            }
                            continue;
                        }

                        match serde_json::from_str::<SyncPlayClientMessage>(&text) {
                            Ok(SyncPlayClientMessage::Ping { client_ms }) => {
                                if !ping_throttle.allow(Instant::now()) {
                                    throttle_strikes = throttle_strikes.saturating_add(1);
                                    if throttle_strikes >= WS_MAX_THROTTLE_STRIKES {
                                        send_ws_close(&mut socket, WS_CLOSE_POLICY_VIOLATION_CODE, "rate_limited").await;
                                        break;
                                    }
                                    if send_server_msg(
                                        &mut socket,
                                        &SyncPlayServerMessage::Error {
                                            message: "SyncPlay ping rate limit exceeded; slow down.".to_string(),
                                        },
                                    )
                                    .await
                                    .is_err()
                                    {
                                        break;
                                    }
                                    continue;
                                }
                                throttle_strikes = 0;
                                let pong = SyncPlayServerMessage::Pong {
                                    client_ms,
                                    server_ms: current_unix_ms(),
                                };
                                if send_server_msg(&mut socket, &pong).await.is_err() {
                                    break;
                                }
                            }
                            Ok(msg) => {
                                if !control_throttle.allow(Instant::now()) {
                                    throttle_strikes = throttle_strikes.saturating_add(1);
                                    if throttle_strikes >= WS_MAX_THROTTLE_STRIKES {
                                        send_ws_close(&mut socket, WS_CLOSE_POLICY_VIOLATION_CODE, "rate_limited").await;
                                        break;
                                    }
                                    if send_server_msg(
                                        &mut socket,
                                        &SyncPlayServerMessage::Error {
                                            message: "SyncPlay rate limit exceeded; please slow down.".to_string(),
                                        },
                                    )
                                    .await
                                    .is_err()
                                    {
                                        break;
                                    }
                                    continue;
                                }
                                throttle_strikes = 0;
                                if let Err(message) = state
                                    .syncplay
                                    .apply_client_message(&code, &auth.session.user, msg)
                                {
                                    if send_server_msg(
                                        &mut socket,
                                        &SyncPlayServerMessage::Error { message },
                                    )
                                    .await
                                    .is_err()
                                    {
                                        break;
                                    }
                                }
                            }
                            Err(_) => {
                                if !control_throttle.allow(Instant::now()) {
                                    throttle_strikes = throttle_strikes.saturating_add(1);
                                    if throttle_strikes >= WS_MAX_THROTTLE_STRIKES {
                                        send_ws_close(&mut socket, WS_CLOSE_POLICY_VIOLATION_CODE, "rate_limited").await;
                                        break;
                                    }
                                }
                                if send_server_msg(
                                    &mut socket,
                                    &SyncPlayServerMessage::Error {
                                        message: "Invalid SyncPlay message payload.".to_string(),
                                    },
                                )
                                .await
                                .is_err()
                                {
                                    break;
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if send_ws_message(&mut socket, Message::Pong(payload), WS_SEND_TIMEOUT)
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Binary(_))) => {
                        if !control_throttle.allow(Instant::now()) {
                            throttle_strikes = throttle_strikes.saturating_add(1);
                            if throttle_strikes >= WS_MAX_THROTTLE_STRIKES {
                                send_ws_close(&mut socket, WS_CLOSE_POLICY_VIOLATION_CODE, "rate_limited").await;
                                break;
                            }
                        }
                        if send_server_msg(
                            &mut socket,
                            &SyncPlayServerMessage::Error {
                                message: "Binary WebSocket frames are not supported.".to_string(),
                            },
                        )
                        .await
                        .is_err()
                        {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Err(err)) => {
                        debug!(
                            error = %err,
                            user_id = %auth.session.user.id,
                            room_code = %code,
                            "SyncPlay WebSocket receive error"
                        );
                        break;
                    }
                }
            }
            broadcast_msg = room_rx.recv() => {
                match broadcast_msg {
                    Ok(frame) => {
                        if send_ws_message(&mut socket, Message::Text(frame), WS_SEND_TIMEOUT)
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(
                            skipped,
                            user_id = %auth.session.user.id,
                            room_code = %code,
                            "SyncPlay WebSocket consumer lagged; closing for resync"
                        );
                        send_ws_close(&mut socket, WS_CLOSE_RESYNC_CODE, "resync").await;
                        break;
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        let _ = send_server_msg(
                            &mut socket,
                            &SyncPlayServerMessage::RoomClosed {
                                code: code.clone(),
                                reason: "Watch Together room closed.".to_string(),
                            },
                        )
                        .await;
                        send_ws_close(&mut socket, WS_CLOSE_ROOM_CLOSED_CODE, "room_closed").await;
                        break;
                    }
                }
            }
            close_changed = close_rx.changed() => {
                let reason = if close_changed.is_err() {
                    Some(CloseReason::SessionRevoked)
                } else {
                    *close_rx.borrow()
                };
                if let Some(reason) = reason {
                    match reason {
                        CloseReason::SessionRevoked => {
                            send_ws_close(
                                &mut socket,
                                WS_CLOSE_SESSION_REVOKED_CODE,
                                "session_revoked",
                            )
                            .await;
                        }
                        CloseReason::LeftRoom => {
                            send_ws_close(&mut socket, WS_CLOSE_LEFT_ROOM_CODE, "left_room").await;
                        }
                        CloseReason::ServiceRestart => {
                            send_ws_close(
                                &mut socket,
                                WS_CLOSE_SERVICE_RESTART_CODE,
                                "service_restart",
                            )
                            .await;
                        }
                    }
                    break;
                }
            }
            restarting = shutdown_rx.changed() => {
                if restarting.is_ok() && *shutdown_rx.borrow() {
                    send_ws_close(
                        &mut socket,
                        WS_CLOSE_SERVICE_RESTART_CODE,
                        "service_restart",
                    )
                    .await;
                    break;
                }
            }
            _ = keepalive.tick() => {
                if last_inbound.elapsed() >= WS_LIVENESS_TIMEOUT {
                    send_ws_close(&mut socket, WS_CLOSE_RESYNC_CODE, "keepalive_timeout").await;
                    break;
                }
                let db = state.db.clone();
                let token_hash = auth.session.token_hash.clone();
                let uid = auth.session.user.id.clone();
                let session_ok = tokio::task::spawn_blocking(move || -> ApiResult<bool> {
                    if db.get_session(&token_hash)?.is_none() {
                        return Ok(false);
                    }
                    if db.get_active_ban(&uid)?.is_some() {
                        let _ = db.delete_session(&token_hash);
                        return Ok(false);
                    }
                    Ok(true)
                })
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or(true);
                if !session_ok {
                    send_ws_close(
                        &mut socket,
                        WS_CLOSE_SESSION_REVOKED_CODE,
                        "session_revoked",
                    )
                    .await;
                    break;
                }
                if send_ws_message(
                    &mut socket,
                    Message::Ping(axum::body::Bytes::from_static(b"syncplay")),
                    WS_SEND_TIMEOUT,
                )
                .await
                .is_err()
                {
                    break;
                }
            }
        }
    }
}

fn current_unix_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn generate_unique_code(existing: &HashMap<String, RoomRecord>) -> ApiResult<String> {
    let mut bytes = [0u8; SYNCPLAY_CODE_LEN];
    for _ in 0..64 {
        SysRng
            .try_fill_bytes(&mut bytes)
            .map_err(|e| ApiError::Internal(format!("OS RNG failure generating room code: {e}")))?;
        let mut code = String::with_capacity(SYNCPLAY_CODE_LEN);
        for b in bytes {
            let idx = (b & 0x1f) as usize;
            code.push(SYNCPLAY_CODE_ALPHABET[idx] as char);
        }
        if !existing.contains_key(&code) {
            return Ok(code);
        }
    }
    Err(ApiError::Internal(
        "Failed to allocate a unique Watch Together room code.".into(),
    ))
}

fn sanitize_item_title(raw: Option<&str>) -> String {
    let cleaned: String = raw
        .unwrap_or_default()
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_MEDIA_TITLE_CHARS)
        .collect();
    if cleaned.is_empty() {
        "Now playing".to_string()
    } else {
        cleaned
    }
}

fn format_ticks_clock(ticks: i64) -> String {
    let total_secs = (ticks.max(0) / TICKS_PER_SECOND) as u64;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        format!("{mins}:{secs:02}")
    }
}

fn format_rate_label(rate: f64) -> String {
    let rounded = (rate * 100.0).round() / 100.0;
    if rounded.fract().abs() < 0.005 {
        format!("{rounded:.0}x")
    } else if (rounded * 10.0).fract().abs() < 0.05 {
        format!("{rounded:.1}x")
    } else {
        format!("{rounded:.2}x")
    }
}

fn serialize_server_msg(msg: &SyncPlayServerMessage) -> Option<Utf8Bytes> {
    match serde_json::to_string(msg) {
        Ok(json) => Some(Utf8Bytes::from(json)),
        Err(err) => {
            warn!(error = %err, "Failed to serialize SyncPlay server message");
            None
        }
    }
}

async fn send_ws_message(
    socket: &mut WebSocket,
    msg: Message,
    timeout: Duration,
) -> Result<(), ()> {
    match tokio::time::timeout(timeout, socket.send(msg)).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(()),
    }
}

async fn send_server_msg(socket: &mut WebSocket, msg: &SyncPlayServerMessage) -> Result<(), ()> {
    let Some(frame) = serialize_server_msg(msg) else {
        return Ok(());
    };
    send_ws_message(socket, Message::Text(frame), WS_SEND_TIMEOUT).await
}

async fn send_ws_close(socket: &mut WebSocket, code: u16, reason: &'static str) {
    let _ = send_ws_message(
        socket,
        Message::Close(Some(CloseFrame {
            code,
            reason: Utf8Bytes::from_static(reason),
        })),
        WS_CLOSE_SEND_TIMEOUT,
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_user(id: &str, name: &str) -> UserSummary {
        UserSummary {
            id: id.to_string(),
            username: id.to_string(),
            display_name: name.to_string(),
            is_admin: false,
            has_avatar: false,
            avatar_url: None,
        }
    }

    #[test]
    fn sanitize_item_title_strips_controls_and_truncates() {
        assert_eq!(sanitize_item_title(None), "Now playing");
        assert_eq!(sanitize_item_title(Some("   \n\t  ")), "Now playing");
        assert_eq!(
            sanitize_item_title(Some("  Dune:\n\tPart   Two\u{0007} ")),
            "Dune: Part Two"
        );
        let huge = "a".repeat(MAX_MEDIA_TITLE_CHARS + 50);
        assert_eq!(
            sanitize_item_title(Some(&huge)).chars().count(),
            MAX_MEDIA_TITLE_CHARS
        );
    }

    #[test]
    fn reap_idle_rooms_respects_five_minute_threshold() {
        let state = SyncPlayState::new();
        let host = test_user("u1", "Host");
        let created = state
            .create_room(
                &host,
                &CreateSyncPlayRoomRequest {
                    item_id: "movie-1".into(),
                    item_title: Some("Movie One".into()),
                    shared_controls: false,
                    position_ticks: 0,
                    is_paused: true,
                },
            )
            .expect("create room");

        // Fresh room is not reaped under 5-minute TTL.
        assert_eq!(state.reap_idle_rooms(), 0);
        assert_eq!(state.room_count(), 1);

        // Backdate `empty_since` to 4 minutes ago -> still kept.
        {
            let mut inner = state.inner.lock().unwrap();
            let room = inner.rooms.get_mut(&created.code).unwrap();
            room.empty_since = Instant::now().checked_sub(Duration::from_secs(4 * 60));
        }
        assert_eq!(state.reap_idle_rooms(), 0);
        assert_eq!(state.room_count(), 1);

        // Backdate `empty_since` to 5m 1s ago -> reaped!
        {
            let mut inner = state.inner.lock().unwrap();
            let room = inner.rooms.get_mut(&created.code).unwrap();
            room.empty_since = Instant::now().checked_sub(Duration::from_secs(5 * 60 + 1));
        }
        assert_eq!(state.reap_idle_rooms(), 1);
        assert_eq!(state.room_count(), 0);
    }

    #[test]
    fn enforces_max_rooms_cap() {
        let state = SyncPlayState::new();
        // First verify the per-user hosted room cap does not allow one user to fill the global table.
        let single_host = test_user("u-single", "SingleHost");
        for idx in 0..MAX_HOSTED_ROOMS_PER_USER {
            state
                .create_room(
                    &single_host,
                    &CreateSyncPlayRoomRequest {
                        item_id: format!("single-{idx}"),
                        item_title: Some(format!("Single {idx}")),
                        shared_controls: false,
                        position_ticks: 0,
                        is_paused: true,
                    },
                )
                .expect("create room within per-user cap");
        }
        let per_user_err = state
            .create_room(
                &single_host,
                &CreateSyncPlayRoomRequest {
                    item_id: "single-overflow".into(),
                    item_title: Some("Single Overflow".into()),
                    shared_controls: false,
                    position_ticks: 0,
                    is_paused: true,
                },
            )
            .unwrap_err();
        assert_eq!(per_user_err.status_code(), StatusCode::TOO_MANY_REQUESTS);

        // Fill remaining global slots using distinct hosts.
        for idx in MAX_HOSTED_ROOMS_PER_USER..SYNCPLAY_MAX_ROOMS {
            let host = test_user(&format!("u-{idx}"), &format!("Host {idx}"));
            state
                .create_room(
                    &host,
                    &CreateSyncPlayRoomRequest {
                        item_id: format!("movie-{idx}"),
                        item_title: Some(format!("Movie {idx}")),
                        shared_controls: false,
                        position_ticks: 0,
                        is_paused: true,
                    },
                )
                .expect("create room within global cap");
        }
        let extra_host = test_user("u-overflow", "OverflowHost");
        let err = state
            .create_room(
                &extra_host,
                &CreateSyncPlayRoomRequest {
                    item_id: "movie-overflow".into(),
                    item_title: Some("Overflow".into()),
                    shared_controls: false,
                    position_ticks: 0,
                    is_paused: true,
                },
            )
            .unwrap_err();
        assert_eq!(err.status_code(), StatusCode::SERVICE_UNAVAILABLE);
    }
}
