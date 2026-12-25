use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use axum::{
    body::Bytes,
    extract::{
        ws::{CloseFrame, Message, Utf8Bytes, WebSocket, WebSocketUpgrade},
        Path, Query, State,
    },
    http::{header, HeaderMap, StatusCode},
    response::Response,
    routing::{get, patch, post},
    Json, Router,
};
use chrono::{SecondsFormat, Utc};
use mchub_models::{
    extract_mentions, is_safe_device_id, is_safe_media_id, is_valid_channel_slug,
    is_valid_draft_scope, is_valid_reaction, ChannelMessagesResponse, ChannelsResponse,
    ConnectedDevice, DeviceFormFactor, EditMessageRequest, MarkChannelReadRequest,
    MarkChannelReadResponse, MediaRef, MessageReactionsResponse, NotificationKind,
    PinMessageRequest, SendMessageRequest, SyncSnapshotResponse, ThreadResponse,
    ToggleReactionRequest, UpsertDraftRequest, UserSummary, WsClientEvent, WsServerEvent,
    DEFAULT_CHAT_PAGE_LIMIT, MAX_ACTIVITY_SUMMARY_CHARS, MAX_CHAT_BODY_CHARS, MAX_CHAT_PAGE_LIMIT,
    MAX_DEVICE_LABEL_CHARS, MAX_DRAFT_JSON_CHARS, MAX_MEDIA_DETAIL_CHARS, MAX_MEDIA_TITLE_CHARS,
    MAX_SEARCH_QUERY_CHARS, MAX_SYNC_PATH_CHARS, MAX_THREAD_TITLE_CHARS,
};
use serde::Deserialize;
use tokio::sync::{broadcast, watch};
use tracing::{debug, warn};

use crate::{
    auth::{self, AuthUser},
    db::Db,
    error::{ApiError, ApiResult},
    state::AppState,
};

const MAX_WS_TEXT_BYTES: usize = 24_576;
const MAX_WS_CONNECTIONS_PER_USER: usize = 8;
const MAX_WS_CONNECTIONS_GLOBAL: usize = 512;
const WS_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
const WS_LIVENESS_TIMEOUT: Duration = Duration::from_secs(75);
const WS_SEND_TIMEOUT: Duration = Duration::from_secs(10);
const WS_CLOSE_SEND_TIMEOUT: Duration = Duration::from_secs(2);
const TYPING_THROTTLE_WINDOW: Duration = Duration::from_secs(2);
const WS_SUBSCRIBE_MAX_EVENTS: usize = 20;
const WS_SUBSCRIBE_WINDOW: Duration = Duration::from_secs(5);
const WS_DEVICE_HELLO_MAX_EVENTS: usize = 6;
const WS_DEVICE_HELLO_WINDOW: Duration = Duration::from_secs(30);
const WS_SYNC_WORKSPACE_MAX_EVENTS: usize = 30;
const WS_SYNC_WORKSPACE_WINDOW: Duration = Duration::from_secs(10);
const WS_DRAFT_MAX_EVENTS: usize = 40;
const WS_DRAFT_WINDOW: Duration = Duration::from_secs(10);
const WS_PING_MAX_EVENTS: usize = 30;
const WS_PING_WINDOW: Duration = Duration::from_secs(10);
const THREAD_REPLY_LIMIT: i64 = 250;
const GLOBAL_BROADCAST_CAPACITY: usize = 512;
const USER_CHANNEL_CAPACITY: usize = 128;
const WS_CLOSE_SERVICE_RESTART_CODE: u16 = 1012;
const WS_CLOSE_RESYNC_CODE: u16 = 4000;
const WS_CLOSE_SESSION_REVOKED_CODE: u16 = 4001;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WsLimitError {
    PerUser,
    Global,
}

#[derive(Debug)]
struct ConnectionSlots {
    total: usize,
    per_user: HashMap<String, usize>,
    max_per_user: usize,
    max_global: usize,
}

#[derive(Debug)]
pub struct WsConnectionPermit {
    user_id: String,
    slots: Arc<Mutex<ConnectionSlots>>,
}

impl Drop for WsConnectionPermit {
    fn drop(&mut self) {
        let mut guard = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = guard.per_user.get_mut(&self.user_id) {
            if *count > 1 {
                *count -= 1;
            } else {
                guard.per_user.remove(&self.user_id);
            }
            guard.total = guard.total.saturating_sub(1);
        }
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

struct UserConnEntry {
    session_hash: String,
    is_admin: bool,
    tx: broadcast::Sender<Utf8Bytes>,
    close_tx: watch::Sender<bool>,
}

#[derive(Clone)]
pub struct ChatHub {
    tx: broadcast::Sender<Utf8Bytes>,
    user_conns: Arc<Mutex<HashMap<String, HashMap<u64, UserConnEntry>>>>,
    conn_slots: Arc<Mutex<ConnectionSlots>>,
    presence: Arc<Mutex<HashMap<String, (usize, UserSummary)>>>,
    devices: Arc<Mutex<HashMap<String, HashMap<u64, ConnectedDevice>>>>,
    next_conn_id: Arc<AtomicU64>,
    shutdown_tx: watch::Sender<bool>,
}

impl Default for ChatHub {
    fn default() -> Self {
        Self::new()
    }
}

impl ChatHub {
    pub fn new() -> Self {
        Self::with_limits(MAX_WS_CONNECTIONS_PER_USER, MAX_WS_CONNECTIONS_GLOBAL)
    }

    #[cfg(test)]
    fn with_connection_limits(max_per_user: usize, max_global: usize) -> Self {
        Self::with_limits(max_per_user, max_global)
    }

    fn with_limits(max_per_user: usize, max_global: usize) -> Self {
        let (tx, _) = broadcast::channel(GLOBAL_BROADCAST_CAPACITY);
        let (shutdown_tx, _) = watch::channel(false);
        Self {
            tx,
            user_conns: Arc::new(Mutex::new(HashMap::new())),
            conn_slots: Arc::new(Mutex::new(ConnectionSlots {
                total: 0,
                per_user: HashMap::new(),
                max_per_user,
                max_global,
            })),
            presence: Arc::new(Mutex::new(HashMap::new())),
            devices: Arc::new(Mutex::new(HashMap::new())),
            next_conn_id: Arc::new(AtomicU64::new(1)),
            shutdown_tx,
        }
    }

    pub fn try_acquire_connection_slot(
        &self,
        user_id: &str,
    ) -> Result<WsConnectionPermit, WsLimitError> {
        let mut guard = self.conn_slots.lock().unwrap_or_else(|e| e.into_inner());
        let current_user = guard.per_user.get(user_id).copied().unwrap_or(0);
        if current_user >= guard.max_per_user {
            return Err(WsLimitError::PerUser);
        }
        if guard.total >= guard.max_global {
            return Err(WsLimitError::Global);
        }
        guard.per_user.insert(user_id.to_string(), current_user + 1);
        guard.total += 1;
        Ok(WsConnectionPermit {
            user_id: user_id.to_string(),
            slots: Arc::clone(&self.conn_slots),
        })
    }

    pub fn active_connection_count(&self) -> usize {
        self.conn_slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .total
    }

    /// Signals every active WebSocket session to close gracefully with RFC 6455 code 1012
    /// (`service_restart`) so clients reconnect smoothly across server updates.
    pub fn close_all_for_restart(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    pub fn next_connection_id(&self) -> u64 {
        self.next_conn_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn register_device_connection(&self, user_id: &str, conn_id: u64, device: ConnectedDevice) {
        let mut guard = self.devices.lock().unwrap_or_else(|e| e.into_inner());
        let user_map = guard.entry(user_id.to_string()).or_default();
        user_map.insert(conn_id, device);
    }

    /// Updates this connection's live device entry. Returns `true` when a field other
    /// devices can see changed (anything but `last_seen_at`), or the entry is new.
    #[allow(clippy::too_many_arguments)]
    pub fn update_device_connection(
        &self,
        user_id: &str,
        conn_id: u64,
        device_id: &str,
        device_label: &str,
        form_factor: DeviceFormFactor,
        active_path: &str,
        active_summary: &str,
        last_seen_at: &str,
        update_activity: bool,
    ) -> bool {
        let mut guard = self.devices.lock().unwrap_or_else(|e| e.into_inner());
        let user_map = guard.entry(user_id.to_string()).or_default();
        let existing = user_map.get(&conn_id);
        let resolved_form_factor = if form_factor == DeviceFormFactor::Unknown {
            existing
                .map(|d| d.form_factor)
                .unwrap_or(DeviceFormFactor::Unknown)
        } else {
            form_factor
        };
        let (resolved_path, resolved_summary) = if update_activity {
            (active_path.to_string(), active_summary.to_string())
        } else if let Some(prev) = existing {
            (prev.active_path.clone(), prev.active_summary.clone())
        } else {
            (active_path.to_string(), active_summary.to_string())
        };
        let next = ConnectedDevice {
            device_id: device_id.to_string(),
            device_label: device_label.to_string(),
            form_factor: resolved_form_factor,
            active_path: resolved_path,
            active_summary: resolved_summary,
            online: true,
            last_seen_at: last_seen_at.to_string(),
        };
        let visible_change = existing.is_none_or(|prev| {
            prev.device_id != next.device_id
                || prev.device_label != next.device_label
                || prev.form_factor != next.form_factor
                || prev.active_path != next.active_path
                || prev.active_summary != next.active_summary
                || !prev.online
        });
        user_map.insert(conn_id, next);
        visible_change
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_live_device_by_id(
        &self,
        user_id: &str,
        device_id: &str,
        device_label: &str,
        form_factor: DeviceFormFactor,
        active_path: &str,
        active_summary: &str,
        last_seen_at: &str,
    ) {
        let mut guard = self.devices.lock().unwrap_or_else(|e| e.into_inner());
        let Some(user_map) = guard.get_mut(user_id) else {
            return;
        };
        for dev in user_map.values_mut() {
            if dev.device_id == device_id {
                dev.device_label = device_label.to_string();
                if form_factor != DeviceFormFactor::Unknown {
                    dev.form_factor = form_factor;
                }
                dev.active_path = active_path.to_string();
                dev.active_summary = active_summary.to_string();
                dev.last_seen_at = last_seen_at.to_string();
                dev.online = true;
            }
        }
    }

    pub fn unregister_device_connection(&self, user_id: &str, conn_id: u64) -> bool {
        let mut guard = self.devices.lock().unwrap_or_else(|e| e.into_inner());
        let Some(user_map) = guard.get_mut(user_id) else {
            return false;
        };
        let removed = user_map.remove(&conn_id).is_some();
        if user_map.is_empty() {
            guard.remove(user_id);
        }
        removed
    }

    pub fn merged_devices(&self, db: &Db, user_id: &str) -> ApiResult<Vec<ConnectedDevice>> {
        let mut by_id: HashMap<String, ConnectedDevice> = db
            .list_user_devices(user_id)?
            .into_iter()
            .map(|d| (d.device_id.clone(), d))
            .collect();

        let mut unpersisted_live: Vec<ConnectedDevice> = Vec::new();
        {
            let guard = self.devices.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(live_map) = guard.get(user_id) {
                for live in live_map.values() {
                    match by_id.get_mut(&live.device_id) {
                        Some(existing) => {
                            let should_overwrite =
                                !existing.online || live.last_seen_at >= existing.last_seen_at;
                            existing.online = true;
                            if should_overwrite {
                                existing.device_label = live.device_label.clone();
                                if live.form_factor != DeviceFormFactor::Unknown {
                                    existing.form_factor = live.form_factor;
                                }
                                if live.last_seen_at > existing.last_seen_at {
                                    existing.last_seen_at = live.last_seen_at.clone();
                                }
                            }
                        }
                        None => {
                            let mut cloned = live.clone();
                            cloned.online = true;
                            unpersisted_live.push(cloned);
                        }
                    }
                }
            }
        }

        // Heal any live-only devices (e.g., >20-device overflow) outside the mutex lock.
        for mut cloned in unpersisted_live {
            db.heal_device_path_and_summary(&mut cloned.active_path, &mut cloned.active_summary)?;
            match by_id.get_mut(&cloned.device_id) {
                Some(existing) => {
                    if cloned.last_seen_at >= existing.last_seen_at {
                        *existing = cloned;
                    }
                }
                None => {
                    by_id.insert(cloned.device_id.clone(), cloned);
                }
            }
        }

        let mut list: Vec<ConnectedDevice> = by_id.into_values().collect();
        list.sort_by(|a, b| {
            b.online
                .cmp(&a.online)
                .then_with(|| b.last_seen_at.cmp(&a.last_seen_at))
                .then_with(|| a.device_id.cmp(&b.device_id))
        });
        Ok(list)
    }

    pub fn online_users(&self) -> Vec<UserSummary> {
        let guard = self.presence.lock().unwrap_or_else(|e| e.into_inner());
        sorted_presence_snapshot(&guard)
    }

    pub fn online_count(&self) -> u64 {
        let guard = self.presence.lock().unwrap_or_else(|e| e.into_inner());
        guard.len() as u64
    }

    pub fn broadcast(&self, event: WsServerEvent) {
        let Some(frame) = serialize_ws_event(&event) else {
            return;
        };
        let _ = self.tx.send(frame);
    }

    pub fn send_to_user(&self, user_id: &str, event: WsServerEvent) {
        let senders: Vec<broadcast::Sender<Utf8Bytes>> = {
            let guard = self.user_conns.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .get(user_id)
                .map(|conns| conns.values().map(|entry| entry.tx.clone()).collect())
                .unwrap_or_default()
        };
        if senders.is_empty() {
            return;
        }
        let Some(frame) = serialize_ws_event(&event) else {
            return;
        };
        for tx in senders {
            let _ = tx.send(frame.clone());
        }
    }

    pub fn send_to_session(&self, user_id: &str, session_hash: &str, event: WsServerEvent) {
        let senders: Vec<broadcast::Sender<Utf8Bytes>> = {
            let guard = self.user_conns.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .get(user_id)
                .map(|conns| {
                    conns
                        .values()
                        .filter(|entry| entry.session_hash == session_hash)
                        .map(|entry| entry.tx.clone())
                        .collect()
                })
                .unwrap_or_default()
        };
        if senders.is_empty() {
            return;
        }
        let Some(frame) = serialize_ws_event(&event) else {
            return;
        };
        for tx in senders {
            let _ = tx.send(frame.clone());
        }
    }

    pub fn disconnect_session(&self, user_id: &str, session_hash: &str) {
        let closers: Vec<watch::Sender<bool>> = {
            let guard = self.user_conns.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .get(user_id)
                .map(|conns| {
                    conns
                        .values()
                        .filter(|entry| entry.session_hash == session_hash)
                        .map(|entry| entry.close_tx.clone())
                        .collect()
                })
                .unwrap_or_default()
        };
        for tx in closers {
            let _ = tx.send(true);
        }
    }

    pub fn disconnect_other_sessions(&self, user_id: &str, keep_session_hash: &str) {
        let closers: Vec<watch::Sender<bool>> = {
            let guard = self.user_conns.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .get(user_id)
                .map(|conns| {
                    conns
                        .values()
                        .filter(|entry| entry.session_hash != keep_session_hash)
                        .map(|entry| entry.close_tx.clone())
                        .collect()
                })
                .unwrap_or_default()
        };
        for tx in closers {
            let _ = tx.send(true);
        }
    }

    /// Returns `true` when `user_id` still has at least one active WebSocket connection.
    pub fn has_user_connections(&self, user_id: &str) -> bool {
        let guard = self.user_conns.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(user_id).is_some_and(|conns| !conns.is_empty())
    }

    /// Returns `true` when `user_id` has an active WebSocket connection on any session other
    /// than `exclude_session_hash`.
    pub fn has_other_session_connections(&self, user_id: &str, exclude_session_hash: &str) -> bool {
        let guard = self.user_conns.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(user_id).is_some_and(|conns| {
            conns
                .values()
                .any(|entry| entry.session_hash != exclude_session_hash)
        })
    }

    /// Immediately disconnects every WebSocket connection belonging to `user_id`
    /// with close code 4001 (used on account suspension and McHub data deletion).
    pub fn disconnect_user_sessions(&self, user_id: &str) {
        let closers: Vec<watch::Sender<bool>> = {
            let guard = self.user_conns.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .get(user_id)
                .map(|conns| conns.values().map(|entry| entry.close_tx.clone()).collect())
                .unwrap_or_default()
        };
        for tx in closers {
            let _ = tx.send(true);
        }
    }

    /// Sends a real-time event exclusively to currently connected administrator sockets.
    pub fn send_to_admins(&self, event: WsServerEvent) {
        let senders: Vec<broadcast::Sender<Utf8Bytes>> = {
            let guard = self.user_conns.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .values()
                .flat_map(|conns| conns.values())
                .filter(|entry| entry.is_admin)
                .map(|entry| entry.tx.clone())
                .collect()
        };
        if senders.is_empty() {
            return;
        }
        let Some(frame) = serialize_ws_event(&event) else {
            return;
        };
        for tx in senders {
            let _ = tx.send(frame.clone());
        }
    }

    /// Updates the cached administrator flag on all live WebSocket connections for `user_id`
    /// so role demotions or promotions immediately gate `send_to_admins` broadcasts.
    pub fn sync_user_admin_flag(&self, user_id: &str, is_admin: bool) {
        {
            let mut guard = self.user_conns.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(conns) = guard.get_mut(user_id) {
                for entry in conns.values_mut() {
                    entry.is_admin = is_admin;
                }
            }
        }
        let mut presence = self.presence.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, summary)) = presence.get_mut(user_id) {
            summary.is_admin = is_admin;
        }
    }

    fn register_user_channel(
        &self,
        user_id: &str,
        conn_id: u64,
        session_hash: String,
        is_admin: bool,
    ) -> (
        UserConnGuard,
        broadcast::Receiver<Utf8Bytes>,
        watch::Receiver<bool>,
    ) {
        let (tx, rx) = broadcast::channel(USER_CHANNEL_CAPACITY);
        let (close_tx, close_rx) = watch::channel(false);
        {
            let mut guard = self.user_conns.lock().unwrap_or_else(|e| e.into_inner());
            guard.entry(user_id.to_string()).or_default().insert(
                conn_id,
                UserConnEntry {
                    session_hash,
                    is_admin,
                    tx,
                    close_tx,
                },
            );
        }
        (
            UserConnGuard {
                user_id: user_id.to_string(),
                conn_id,
                hub: self.clone(),
            },
            rx,
            close_rx,
        )
    }

    fn register_connection(&self, user: UserSummary) -> (PresenceGuard, Vec<UserSummary>) {
        let user_id = user.id.clone();
        let (changed, snapshot) = {
            let mut guard = self.presence.lock().unwrap_or_else(|e| e.into_inner());
            let changed = match guard.get_mut(&user_id) {
                Some((count, existing_user)) => {
                    *count += 1;
                    *existing_user = user;
                    false
                }
                None => {
                    guard.insert(user_id.clone(), (1, user));
                    true
                }
            };
            (changed, sorted_presence_snapshot(&guard))
        };

        if changed {
            self.broadcast(WsServerEvent::Presence {
                online: snapshot.clone(),
            });
        }

        (
            PresenceGuard {
                user_id,
                hub: self.clone(),
            },
            snapshot,
        )
    }
}

fn serialize_ws_event(event: &WsServerEvent) -> Option<Utf8Bytes> {
    match serde_json::to_string(event) {
        Ok(json) => Some(Utf8Bytes::from(json)),
        Err(err) => {
            warn!(error = %err, "Failed to serialize WebSocket server event");
            None
        }
    }
}

fn sorted_presence_snapshot(map: &HashMap<String, (usize, UserSummary)>) -> Vec<UserSummary> {
    let mut list: Vec<UserSummary> = map.values().map(|(_, user)| user.clone()).collect();
    list.sort_by(|a, b| {
        a.display_name
            .to_ascii_lowercase()
            .cmp(&b.display_name.to_ascii_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    list
}

struct PresenceGuard {
    user_id: String,
    hub: ChatHub,
}

impl Drop for PresenceGuard {
    fn drop(&mut self) {
        let changed_snapshot = {
            let mut guard = self.hub.presence.lock().unwrap_or_else(|e| e.into_inner());
            let mut changed = false;
            if let Some((count, _)) = guard.get_mut(&self.user_id) {
                if *count > 1 {
                    *count -= 1;
                } else {
                    guard.remove(&self.user_id);
                    changed = true;
                }
            }
            if changed {
                Some(sorted_presence_snapshot(&guard))
            } else {
                None
            }
        };

        if let Some(online) = changed_snapshot {
            self.hub.broadcast(WsServerEvent::Presence { online });
        }
    }
}

struct UserConnGuard {
    user_id: String,
    conn_id: u64,
    hub: ChatHub,
}

impl Drop for UserConnGuard {
    fn drop(&mut self) {
        let mut guard = self
            .hub
            .user_conns
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(conns) = guard.get_mut(&self.user_id) {
            conns.remove(&self.conn_id);
            if conns.is_empty() {
                guard.remove(&self.user_id);
            }
        }
    }
}

struct DevicePresenceGuard {
    user_id: String,
    conn_id: u64,
    hub: ChatHub,
    db: Db,
}

impl Drop for DevicePresenceGuard {
    fn drop(&mut self) {
        if self
            .hub
            .unregister_device_connection(&self.user_id, self.conn_id)
        {
            let hub = self.hub.clone();
            let db = self.db.clone();
            let user_id = self.user_id.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(move || {
                    if let Ok(devices) = hub.merged_devices(&db, &user_id) {
                        hub.send_to_user(&user_id, WsServerEvent::DevicesUpdated { devices });
                    }
                });
            } else if let Ok(devices) = hub.merged_devices(&db, &user_id) {
                hub.send_to_user(&user_id, WsServerEvent::DevicesUpdated { devices });
            }
        }
    }
}

fn sanitize_ws_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "Browser".to_string()
    } else {
        trimmed.chars().take(MAX_DEVICE_LABEL_CHARS).collect()
    }
}

fn sanitize_ws_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || !trimmed.starts_with('/')
        || trimmed.starts_with("//")
        || trimmed.starts_with("/\\")
        || trimmed.chars().any(char::is_control)
    {
        "/".to_string()
    } else {
        trimmed.chars().take(MAX_SYNC_PATH_CHARS).collect()
    }
}

fn sanitize_ws_summary(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "Home".to_string()
    } else {
        trimmed.chars().take(MAX_ACTIVITY_SUMMARY_CHARS).collect()
    }
}

#[derive(Debug, Deserialize)]
struct MessagesQuery {
    before: Option<String>,
    before_id: Option<String>,
    q: Option<String>,
    limit: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct ThreadQuery {
    limit: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct SearchMessagesQuery {
    q: String,
    channel: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

pub fn api_router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/users", get(list_chat_users))
        .route("/channels", get(list_channels))
        .route("/search", get(search_messages))
        .route(
            "/channels/{slug}/messages",
            get(list_channel_messages).post(send_message),
        )
        .route("/channels/{slug}/read", post(mark_channel_read))
        .route("/messages/{id}/thread", get(get_thread))
        .route("/messages/{id}", patch(edit_message).delete(delete_message))
        .route("/messages/{id}/pin", patch(pin_message))
        .route("/messages/{id}/reactions", post(toggle_reaction))
        .route(
            "/messages/{id}/report",
            post(crate::moderation::report_message),
        )
}

async fn list_chat_users(
    State(state): State<Arc<AppState>>,
    _auth: AuthUser,
) -> ApiResult<Json<Vec<UserSummary>>> {
    let db = state.db.clone();
    let users = tokio::task::spawn_blocking(move || db.list_users())
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    Ok(Json(users))
}

async fn list_channels(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
) -> ApiResult<Json<ChannelsResponse>> {
    let db = state.db.clone();
    let uid = auth.session.user.id.clone();
    let channels = tokio::task::spawn_blocking(move || db.list_channels_for_user(&uid))
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    let online = state.chat.online_users();
    Ok(Json(ChannelsResponse { channels, online }))
}

async fn search_messages(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Query(params): Query<SearchMessagesQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    if let Err(retry_secs) = state.search_limiter.check_and_record(&auth.session.user.id) {
        return Err(ApiError::TooManyRequests(format!(
            "Too many search requests. Wait {retry_secs}s and try again."
        )));
    }
    let trimmed = params.q.trim().to_string();
    if trimmed.is_empty() {
        return Err(ApiError::BadRequest(
            "Search query must not be empty.".into(),
        ));
    }
    if trimmed.chars().count() > MAX_SEARCH_QUERY_CHARS {
        return Err(ApiError::BadRequest(format!(
            "Search query exceeds {MAX_SEARCH_QUERY_CHARS} characters."
        )));
    }

    let channel = match params
        .channel
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(slug) => {
            if !is_valid_channel_slug(slug) {
                return Err(ApiError::BadRequest("Invalid channel slug".into()));
            }
            Some(slug.to_string())
        }
        None => None,
    };

    let limit = params.limit.unwrap_or(DEFAULT_CHAT_PAGE_LIMIT);
    let offset = params.offset.unwrap_or(0);

    let db = state.db.clone();
    let uid = auth.session.user.id.clone();
    let query_for_db = trimmed.clone();
    let (messages, has_more) = tokio::task::spawn_blocking(move || -> ApiResult<_> {
        if let Some(ref slug) = channel {
            db.get_channel(slug)?
                .ok_or_else(|| ApiError::NotFound(format!("Channel '{slug}' not found")))?;
        }
        db.search_chat_messages(&query_for_db, channel.as_deref(), limit, offset, &uid)
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    Ok(Json(serde_json::json!({
        "query": trimmed,
        "messages": messages,
        "has_more": has_more,
    })))
}

async fn list_channel_messages(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(slug): Path<String>,
    Query(params): Query<MessagesQuery>,
) -> ApiResult<Json<ChannelMessagesResponse>> {
    if !is_valid_channel_slug(&slug) {
        return Err(ApiError::NotFound(format!("Unknown channel '{slug}'")));
    }

    let limit = params
        .limit
        .unwrap_or(DEFAULT_CHAT_PAGE_LIMIT)
        .clamp(1, MAX_CHAT_PAGE_LIMIT);

    let before_ts = params
        .before
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let before_id = params
        .before_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let before: Option<String> = match (before_ts, before_id) {
        (Some(ts), Some(bid)) if !ts.contains('|') => Some(format!("{ts}|{bid}")),
        (Some(ts), _) => Some(ts.to_string()),
        (None, _) => None,
    };

    let query = match params.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(q) => {
            if let Err(retry_secs) = state.search_limiter.check_and_record(&auth.session.user.id) {
                return Err(ApiError::TooManyRequests(format!(
                    "Too many search requests. Wait {retry_secs}s and try again."
                )));
            }
            if q.chars().count() > MAX_SEARCH_QUERY_CHARS {
                return Err(ApiError::BadRequest(format!(
                    "Search query exceeds {MAX_SEARCH_QUERY_CHARS} characters."
                )));
            }
            Some(q.to_string())
        }
        None => None,
    };

    let db = state.db.clone();
    let uid = auth.session.user.id.clone();
    let slug_owned = slug.clone();
    let (channel, messages, pinned, has_more, read_state) =
        tokio::task::spawn_blocking(move || -> ApiResult<_> {
            let channel = db
                .get_channel_for_user(&slug_owned, &uid)?
                .ok_or_else(|| ApiError::NotFound(format!("Channel '{slug_owned}' not found")))?;
            let (messages, pinned, has_more) = db.list_channel_messages_for_user(
                &slug_owned,
                before.as_deref(),
                query.as_deref(),
                limit,
                &uid,
            )?;
            let read_state = db.get_channel_read_state(&uid, &slug_owned)?;
            Ok((channel, messages, pinned, has_more, read_state))
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    let next_before = if has_more {
        messages
            .first()
            .map(|oldest| format!("{}|{}", oldest.created_at, oldest.id))
    } else {
        None
    };

    let (last_read_message_id, last_read_at) = match read_state {
        Some((mid, ts)) => (mid, Some(ts)),
        None => (None, None),
    };

    Ok(Json(ChannelMessagesResponse {
        channel,
        messages,
        pinned,
        has_more,
        next_before,
        last_read_message_id,
        last_read_at,
    }))
}

async fn mark_channel_read(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    auth: AuthUser,
    Path(slug): Path<String>,
    Json(req): Json<MarkChannelReadRequest>,
) -> ApiResult<Json<MarkChannelReadResponse>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;

    if !is_valid_channel_slug(&slug) {
        return Err(ApiError::NotFound(format!("Unknown channel '{slug}'")));
    }

    let db = state.db.clone();
    let uid = auth.session.user.id.clone();
    let last_read_message_id = req.last_read_message_id;
    let res = tokio::task::spawn_blocking(move || {
        db.mark_channel_read(&uid, &slug, last_read_message_id.as_deref())
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    state.chat.send_to_user(
        &auth.session.user.id,
        WsServerEvent::ChannelReadUpdated {
            channel_slug: res.channel_slug.clone(),
            last_read_message_id: res.last_read_message_id.clone(),
            unread_count: res.unread_count,
        },
    );

    Ok(Json(res))
}

async fn send_message(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    auth: AuthUser,
    Path(slug): Path<String>,
    Json(req): Json<SendMessageRequest>,
) -> ApiResult<(StatusCode, Json<mchub_models::ChatMessage>)> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;

    if !is_valid_channel_slug(&slug) {
        return Err(ApiError::NotFound(format!("Unknown channel '{slug}'")));
    }

    let db = state.db.clone();
    let slug_check = slug.clone();
    let channel = tokio::task::spawn_blocking(move || db.get_channel(&slug_check))
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??
        .ok_or_else(|| ApiError::NotFound(format!("Unknown channel '{slug}'")))?;
    if channel.is_archived() {
        return Err(ApiError::Conflict(
            "This channel is archived and read-only.".into(),
        ));
    }

    crate::moderation::ensure_not_muted(&state, &auth.session.user).await?;

    if !auth.session.user.is_admin {
        if let Err(wait_secs) = state.chat_limiter.check_and_record(&auth.session.user.id) {
            return Err(ApiError::TooManyRequests(format!(
                "Slow down — wait {wait_secs}s before sending another message."
            )));
        }
    }

    let body = req.body.trim().to_string();
    if body.is_empty() {
        return Err(ApiError::BadRequest(
            "Message body cannot be empty.".to_string(),
        ));
    }
    if body.chars().count() > MAX_CHAT_BODY_CHARS {
        return Err(ApiError::BadRequest(format!(
            "Message body exceeds {MAX_CHAT_BODY_CHARS} characters."
        )));
    }

    let parent_id = req
        .parent_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let thread_title = req
        .thread_title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if thread_title.is_some() && parent_id.is_some() {
        return Err(ApiError::BadRequest(
            "Thread replies cannot set a thread title.".to_string(),
        ));
    }
    if let Some(ref title) = thread_title {
        if title.chars().count() > MAX_THREAD_TITLE_CHARS {
            return Err(ApiError::BadRequest(format!(
                "Thread title exceeds {MAX_THREAD_TITLE_CHARS} characters."
            )));
        }
    }

    let normalized_media = match req.media_ref {
        Some(m) => Some(validate_media_ref(m)?),
        None => None,
    };

    let db = state.db.clone();
    let slug_insert = slug.clone();
    let parent_id_insert = parent_id.clone();
    let author_id = auth.session.user.id.clone();
    let body_insert = body.clone();
    let msg = tokio::task::spawn_blocking(move || -> ApiResult<_> {
        if let Some(ref pid) = parent_id_insert {
            let parent = db
                .get_message(pid)?
                .ok_or_else(|| ApiError::NotFound("Parent message not found.".to_string()))?;
            if parent.channel_slug != slug_insert {
                return Err(ApiError::BadRequest(
                    "Parent message belongs to a different channel.".to_string(),
                ));
            }
            if parent.parent_id.is_some() {
                return Err(ApiError::BadRequest(
                    "Replies cannot be nested inside another reply.".to_string(),
                ));
            }
        }
        db.insert_message(
            &slug_insert,
            parent_id_insert.as_deref(),
            thread_title.as_deref(),
            &author_id,
            &body_insert,
            normalized_media.as_ref(),
        )
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    state.chat.broadcast(WsServerEvent::MessageCreated {
        message: msg.clone(),
    });

    let mentions = extract_mentions(&body);
    if !mentions.is_empty() || parent_id.is_some() {
        let state_notify = Arc::clone(&state);
        let chan_label = channel.name;
        let link_path = match parent_id.as_deref() {
            Some(pid) => format!("/discuss?channel={slug}&thread={pid}"),
            None => format!("/discuss?channel={slug}"),
        };
        let actor_id = auth.session.user.id;
        let actor_display_name = auth.session.user.display_name;
        tokio::task::spawn_blocking(move || -> ApiResult<()> {
            let mut notified: HashSet<String> = HashSet::new();
            notified.insert(actor_id.clone());

            if !mentions.is_empty() {
                let mentioned_users = state_notify.db.find_users_by_usernames(&mentions)?;
                let title = format!("{actor_display_name} mentioned you in {chan_label}");
                for target in mentioned_users {
                    if notified.insert(target.id.clone()) {
                        crate::notifications::notify_user(
                            &state_notify,
                            &target.id,
                            NotificationKind::Mention,
                            &title,
                            &body,
                            &link_path,
                            Some(&actor_id),
                        );
                    }
                }
            }

            if let Some(pid) = parent_id.as_deref() {
                let participants = state_notify.db.thread_participant_ids(pid)?;
                let title = format!("{actor_display_name} replied in {chan_label}");
                for uid in participants {
                    if notified.insert(uid.clone()) {
                        crate::notifications::notify_user(
                            &state_notify,
                            &uid,
                            NotificationKind::ThreadReply,
                            &title,
                            &body,
                            &link_path,
                            Some(&actor_id),
                        );
                    }
                }
            }

            Ok(())
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    }

    Ok((StatusCode::CREATED, Json(msg)))
}

fn validate_media_ref(media: MediaRef) -> ApiResult<MediaRef> {
    let title = media.title.trim().to_string();
    if title.is_empty() {
        return Err(ApiError::BadRequest(
            "Attached media title cannot be empty.".to_string(),
        ));
    }
    if title.chars().count() > MAX_MEDIA_TITLE_CHARS {
        return Err(ApiError::BadRequest(format!(
            "Attached media title exceeds {MAX_MEDIA_TITLE_CHARS} characters."
        )));
    }

    let item_id = match media
        .item_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(id) => {
            if !is_safe_media_id(id) {
                return Err(ApiError::BadRequest(
                    "Attached media item_id contains invalid characters.".to_string(),
                ));
            }
            Some(id.to_string())
        }
        None => None,
    };

    let subtitle = match media
        .subtitle
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(sub) => {
            if sub.chars().count() > MAX_MEDIA_DETAIL_CHARS {
                return Err(ApiError::BadRequest(format!(
                    "Attached media subtitle exceeds {MAX_MEDIA_DETAIL_CHARS} characters."
                )));
            }
            Some(sub.to_string())
        }
        None => None,
    };

    Ok(MediaRef {
        item_id,
        title,
        kind: media.kind,
        subtitle,
        year: media.year,
        tmdb_id: media.tmdb_id.filter(|id| *id > 0),
    })
}

async fn get_thread(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(id): Path<String>,
    Query(params): Query<ThreadQuery>,
) -> ApiResult<Json<ThreadResponse>> {
    let limit = params
        .limit
        .unwrap_or(THREAD_REPLY_LIMIT)
        .clamp(1, THREAD_REPLY_LIMIT);
    let db = state.db.clone();
    let uid = auth.session.user.id.clone();
    let (root, replies, has_more) = tokio::task::spawn_blocking(move || -> ApiResult<_> {
        let root = db
            .get_message_for_user(&id, &uid)?
            .ok_or_else(|| ApiError::NotFound("Message not found.".to_string()))?;

        if root.parent_id.is_some() {
            return Err(ApiError::BadRequest(
                "Message is a reply, not a thread root.".to_string(),
            ));
        }

        let (replies, has_more) = db.list_thread_replies_for_user(&id, limit, &uid)?;
        Ok((root, replies, has_more))
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    Ok(Json(ThreadResponse {
        root,
        replies,
        has_more,
    }))
}

async fn edit_message(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    auth: AuthUser,
    Path(id): Path<String>,
    Json(req): Json<EditMessageRequest>,
) -> ApiResult<Json<mchub_models::ChatMessage>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;

    crate::moderation::ensure_not_muted(&state, &auth.session.user).await?;

    if !auth.session.user.is_admin {
        if let Err(wait_secs) = state.chat_limiter.check_and_record(&auth.session.user.id) {
            return Err(ApiError::TooManyRequests(format!(
                "Slow down — wait {wait_secs}s before editing another message."
            )));
        }
    }

    let db = state.db.clone();
    let chat = state.chat.clone();
    let uid = auth.session.user.id;
    let raw_body = req.body;
    let caller_updated = tokio::task::spawn_blocking(move || -> ApiResult<_> {
        let existing = db
            .get_message(&id)?
            .ok_or_else(|| ApiError::NotFound("Message not found.".to_string()))?;

        if existing.author.id != uid {
            return Err(ApiError::Forbidden(
                "You can only edit your own messages.".to_string(),
            ));
        }

        let body = raw_body.trim();
        if body.is_empty() {
            return Err(ApiError::BadRequest(
                "Message body cannot be empty.".to_string(),
            ));
        }
        if body.chars().count() > MAX_CHAT_BODY_CHARS {
            return Err(ApiError::BadRequest(format!(
                "Message body exceeds {MAX_CHAT_BODY_CHARS} characters."
            )));
        }

        let broadcast_updated = db
            .edit_message(&id, body)?
            .ok_or_else(|| ApiError::NotFound("Message not found.".to_string()))?;

        chat.broadcast(WsServerEvent::MessageUpdated {
            message: broadcast_updated.clone(),
        });

        let caller_updated = db
            .get_message_for_user(&id, &uid)?
            .unwrap_or(broadcast_updated);
        Ok(caller_updated)
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    Ok(Json(caller_updated))
}

async fn pin_message(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    mut auth: AuthUser,
    Path(id): Path<String>,
    Json(req): Json<PinMessageRequest>,
) -> ApiResult<Json<mchub_models::ChatMessage>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    crate::admin::require_admin_revalidated(&state, &mut auth).await?;

    let db = state.db.clone();
    let chat = state.chat.clone();
    let actor = auth.session.user;
    let pinned = req.pinned;
    let caller_updated = tokio::task::spawn_blocking(move || -> ApiResult<_> {
        let existing = db
            .get_message(&id)?
            .ok_or_else(|| ApiError::NotFound("Message not found.".to_string()))?;

        if existing.parent_id.is_some() {
            return Err(ApiError::BadRequest(
                "Only top-level messages can be pinned.".to_string(),
            ));
        }

        let broadcast_updated = db
            .set_message_pinned(&id, pinned)?
            .ok_or_else(|| ApiError::NotFound("Message not found.".to_string()))?;

        chat.broadcast(WsServerEvent::MessageUpdated {
            message: broadcast_updated.clone(),
        });

        let _ = db.record_audit(
            Some(&actor),
            if pinned {
                "message_pinned"
            } else {
                "message_unpinned"
            },
            "chat_message",
            &id,
            &format!(
                "{} message in #{} by {}",
                if pinned { "Pinned" } else { "Unpinned" },
                existing.channel_slug,
                existing.author.display_name
            ),
            None,
        );

        let caller_updated = db
            .get_message_for_user(&id, &actor.id)?
            .unwrap_or(broadcast_updated);
        Ok(caller_updated)
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    Ok(Json(caller_updated))
}

async fn toggle_reaction(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    auth: AuthUser,
    Path(id): Path<String>,
    Json(req): Json<ToggleReactionRequest>,
) -> ApiResult<Json<MessageReactionsResponse>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    crate::moderation::ensure_not_muted(&state, &auth.session.user).await?;

    let reaction = req.reaction.trim().to_string();
    if !is_valid_reaction(&reaction) {
        return Err(ApiError::BadRequest(format!(
            "Unsupported reaction '{reaction}'."
        )));
    }

    let db = state.db.clone();
    let uid = auth.session.user.id.clone();
    let reaction_for_db = reaction.clone();
    let (resp, added, count) =
        tokio::task::spawn_blocking(move || db.toggle_reaction(&id, &uid, &reaction_for_db))
            .await
            .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    state.chat.broadcast(WsServerEvent::MessageReactionUpdated {
        message_id: resp.message_id.clone(),
        channel_slug: resp.channel_slug.clone(),
        parent_id: resp.parent_id.clone(),
        reaction,
        count,
        actor_id: auth.session.user.id,
        added,
    });

    Ok(Json(resp))
}

async fn delete_message(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    mut auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;

    let db = state.db.clone();
    let id_lookup = id.clone();
    let existing = tokio::task::spawn_blocking(move || db.get_message(&id_lookup))
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??
        .ok_or_else(|| ApiError::NotFound("Message not found.".to_string()))?;

    if existing.author.id != auth.session.user.id {
        crate::admin::require_admin_revalidated(&state, &mut auth).await?;
    }

    let db = state.db.clone();
    let actor = auth.session.user;
    let existing_id = existing.id.clone();
    let channel_slug = existing.channel_slug.clone();
    let author_display_name = existing.author.display_name;
    let deleted = tokio::task::spawn_blocking(move || -> ApiResult<bool> {
        if !db.delete_message(&id)? {
            return Ok(false);
        }
        if actor.is_admin {
            let _ = db.record_audit(
                Some(&actor),
                "message_deleted",
                "chat_message",
                &existing_id,
                &format!("Deleted message by {author_display_name} in #{channel_slug}"),
                None,
            );
        }
        Ok(true)
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    if !deleted {
        return Err(ApiError::NotFound("Message not found.".to_string()));
    }

    state.chat.broadcast(WsServerEvent::MessageDeleted {
        id: existing.id,
        channel_slug: existing.channel_slug,
        parent_id: existing.parent_id,
    });

    Ok(Json(serde_json::json!({ "ok": true })))
}

pub async fn ws_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    ws: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    if headers.get(header::ORIGIN).is_none() {
        return Err(ApiError::Forbidden(
            "WebSocket upgrade requires a valid same-origin Origin header.".to_string(),
        ));
    }
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    let state_for_auth = Arc::clone(&state);
    let mut auth =
        tokio::task::spawn_blocking(move || auth::load_auth_user(&state_for_auth, &headers))
            .await
            .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;

    let permit = state
        .chat
        .try_acquire_connection_slot(&auth.session.user.id)
        .map_err(|err| match err {
            WsLimitError::PerUser => ApiError::TooManyRequests(
                "Too many active real-time connections for your account.".into(),
            ),
            WsLimitError::Global => ApiError::ServiceUnavailable(
                "Real-time connection limit reached. Please try again shortly.".into(),
            ),
        })?;

    Ok(ws
        .max_message_size(MAX_WS_TEXT_BYTES * 2)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            handle_ws(state, auth, socket).await;
        }))
}

/// Grace period before removing a disconnected user from Music Listen Together rooms so a
/// brief mobile signal drop does not cost the host role or pause a solo room.
pub const MUSIC_PARTY_DISCONNECT_GRACE: Duration = Duration::from_secs(60);

/// Waits `grace` and removes `user_id` from Music Listen Together rooms only if this timer was
/// not superseded/cancelled by a reconnect and the user still has no active hub WebSocket
/// connection. Sign-out, bans, and access removal stay immediate.
pub(crate) fn schedule_music_party_disconnect_leave(
    state: Arc<AppState>,
    user_id: String,
    grace: Duration,
) -> Option<tokio::task::JoinHandle<()>> {
    let handle = tokio::runtime::Handle::try_current().ok()?;
    let gen = state.music.party.begin_disconnect_leave(&user_id);
    let state_for_task = Arc::clone(&state);
    let uid_for_task = user_id.clone();
    let join_handle = handle.spawn(async move {
        tokio::time::sleep(grace).await;
        if state_for_task
            .music
            .party
            .finish_disconnect_leave(&uid_for_task, gen)
            && !state_for_task.chat.has_user_connections(&uid_for_task)
        {
            state_for_task
                .music
                .leave_all_parties_and_broadcast(&state_for_task.chat, &uid_for_task);
        }
    });
    state
        .music
        .party
        .attach_disconnect_abort_handle(&user_id, gen, join_handle.abort_handle());
    Some(join_handle)
}

/// Removes a disconnected user from all Tube watch parties once their final WebSocket closes
/// (must be declared BEFORE `_user_conn_guard` so reverse drop order runs this after the
/// connection is removed from `ChatHub::user_conns`).
/// Music rooms follow after [`MUSIC_PARTY_DISCONNECT_GRACE`], cancelling any prior pending timer
/// on reconnect.
struct TubePartyDisconnectGuard {
    user_id: String,
    state: Arc<AppState>,
}

impl TubePartyDisconnectGuard {
    fn new(user_id: String, state: Arc<AppState>) -> Self {
        state.music.party.cancel_disconnect_leave(&user_id);
        Self { user_id, state }
    }
}

impl Drop for TubePartyDisconnectGuard {
    fn drop(&mut self) {
        if !self.state.chat.has_user_connections(&self.user_id) {
            self.state
                .tube
                .leave_all_parties_and_broadcast(&self.state.chat, &self.user_id);
            let _ = schedule_music_party_disconnect_leave(
                Arc::clone(&self.state),
                self.user_id.clone(),
                MUSIC_PARTY_DISCONNECT_GRACE,
            );
        }
    }
}

async fn handle_ws(state: Arc<AppState>, mut auth: AuthUser, mut socket: WebSocket) {
    let uid = auth.session.user.id.clone();
    let conn_id = state.chat.next_connection_id();
    let _tube_party_guard = TubePartyDisconnectGuard::new(uid.clone(), Arc::clone(&state));
    let (_presence_guard, online) = state.chat.register_connection(auth.session.user.clone());
    let (_user_conn_guard, mut user_rx, mut close_rx) = state.chat.register_user_channel(
        &uid,
        conn_id,
        auth.session.token_hash.clone(),
        auth.session.user.is_admin,
    );
    let _device_guard = DevicePresenceGuard {
        user_id: uid.clone(),
        conn_id,
        hub: state.chat.clone(),
        db: state.db.clone(),
    };
    let mut rx = state.chat.tx.subscribe();
    let mut shutdown_rx = state.chat.shutdown_tx.subscribe();

    let ready = WsServerEvent::Ready {
        user: auth.session.user.clone(),
        online,
    };
    if send_ws_event(&mut socket, &ready).await.is_err() {
        return;
    }

    let mut last_typing: Option<Instant> = None;
    let mut subscribe_throttle = WsEventThrottle::new(WS_SUBSCRIBE_MAX_EVENTS, WS_SUBSCRIBE_WINDOW);
    let mut device_hello_throttle =
        WsEventThrottle::new(WS_DEVICE_HELLO_MAX_EVENTS, WS_DEVICE_HELLO_WINDOW);
    let mut sync_workspace_throttle =
        WsEventThrottle::new(WS_SYNC_WORKSPACE_MAX_EVENTS, WS_SYNC_WORKSPACE_WINDOW);
    let mut draft_throttle = WsEventThrottle::new(WS_DRAFT_MAX_EVENTS, WS_DRAFT_WINDOW);
    let mut clear_draft_throttle = WsEventThrottle::new(WS_DRAFT_MAX_EVENTS, WS_DRAFT_WINDOW);
    let mut ping_throttle = WsEventThrottle::new(WS_PING_MAX_EVENTS, WS_PING_WINDOW);
    let mut last_inbound = Instant::now();
    let mut keepalive = tokio::time::interval(WS_KEEPALIVE_INTERVAL);
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Consume the immediate initial tick so the first keepalive fires after 30s.
    keepalive.tick().await;

    loop {
        tokio::select! {
            inbound = socket.recv() => {
                if matches!(inbound, Some(Ok(_))) {
                    last_inbound = Instant::now();
                }
                match inbound {
                    Some(Ok(Message::Text(text))) => {
                        if text.len() > MAX_WS_TEXT_BYTES {
                            if send_ws_event(
                                &mut socket,
                                &WsServerEvent::Error {
                                    message: "WebSocket frame exceeds size limit.".to_string(),
                                },
                            )
                            .await
                            .is_err()
                            {
                                break;
                            }
                            continue;
                        }
                        match serde_json::from_str::<WsClientEvent>(&text) {
                            Ok(WsClientEvent::Ping) => {
                                if !ping_throttle.allow(Instant::now()) {
                                    continue;
                                }
                                if send_ws_event(&mut socket, &WsServerEvent::Pong)
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Ok(WsClientEvent::Subscribe { channel }) => {
                                if !subscribe_throttle.allow(Instant::now()) {
                                    continue;
                                }
                                let valid = if is_valid_channel_slug(&channel) {
                                    let db = state.db.clone();
                                    let ch = channel.clone();
                                    match tokio::task::spawn_blocking(move || db.get_channel(&ch))
                                        .await
                                    {
                                        Ok(Ok(chan)) => chan.is_some(),
                                        Ok(Err(err)) => {
                                            warn!(
                                                error = %err,
                                                user_id = %uid,
                                                "Failed validating Subscribe channel"
                                            );
                                            false
                                        }
                                        Err(err) => {
                                            warn!(
                                                error = %err,
                                                user_id = %uid,
                                                "Blocking task failed validating Subscribe channel"
                                            );
                                            false
                                        }
                                    }
                                } else {
                                    false
                                };
                                if !valid
                                    && send_ws_event(
                                        &mut socket,
                                        &WsServerEvent::Error {
                                            message: "Invalid channel slug.".to_string(),
                                        },
                                    )
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Ok(WsClientEvent::Typing { channel, parent_id }) => {
                                let now = Instant::now();
                                if last_typing.is_some_and(|prev| {
                                    now.saturating_duration_since(prev) < TYPING_THROTTLE_WINDOW
                                }) {
                                    continue;
                                }
                                last_typing = Some(now);
                                if crate::moderation::ensure_not_muted(&state, &auth.session.user)
                                    .await
                                    .is_err()
                                {
                                    continue;
                                }
                                let chan_opt = if is_valid_channel_slug(&channel) {
                                    let db = state.db.clone();
                                    let ch = channel.clone();
                                    match tokio::task::spawn_blocking(move || db.get_channel(&ch))
                                        .await
                                    {
                                        Ok(Ok(chan)) => chan,
                                        Ok(Err(err)) => {
                                            warn!(
                                                error = %err,
                                                user_id = %uid,
                                                "Failed loading Typing channel"
                                            );
                                            continue;
                                        }
                                        Err(err) => {
                                            warn!(
                                                error = %err,
                                                user_id = %uid,
                                                "Blocking task failed loading Typing channel"
                                            );
                                            continue;
                                        }
                                    }
                                } else {
                                    None
                                };
                                let Some(chan_meta) = chan_opt else {
                                    if send_ws_event(
                                        &mut socket,
                                        &WsServerEvent::Error {
                                            message: "Invalid channel slug.".to_string(),
                                        },
                                    )
                                    .await
                                    .is_err()
                                    {
                                        break;
                                    }
                                    continue;
                                };
                                if chan_meta.is_archived() {
                                    continue;
                                }
                                state.chat.broadcast(WsServerEvent::Typing {
                                    channel,
                                    parent_id,
                                    user: auth.session.user.clone(),
                                });
                            }
                            Ok(WsClientEvent::DeviceHello {
                                device_id,
                                device_label,
                                form_factor,
                                active_path,
                                active_summary,
                            }) => {
                                if !device_hello_throttle.allow(Instant::now()) {
                                    continue;
                                }
                                let device_id = device_id.trim().to_string();
                                if !is_safe_device_id(&device_id) {
                                    if send_ws_event(
                                        &mut socket,
                                        &WsServerEvent::Error {
                                            message: "Invalid device_id.".to_string(),
                                        },
                                    )
                                    .await
                                    .is_err()
                                    {
                                        break;
                                    }
                                    continue;
                                }
                                let device_label = sanitize_ws_label(&device_label);
                                let active_path = sanitize_ws_path(&active_path);
                                let active_summary = sanitize_ws_summary(&active_summary);
                                let db = state.db.clone();
                                let uid_c = uid.clone();
                                let did_c = device_id.clone();
                                let dlabel_c = device_label.clone();
                                let apath_c = active_path.clone();
                                let asum_c = active_summary.clone();
                                let upsert_res = tokio::task::spawn_blocking(move || {
                                    db.upsert_device_presence(
                                        &uid_c,
                                        &did_c,
                                        &dlabel_c,
                                        form_factor,
                                        &apath_c,
                                        &asum_c,
                                    )
                                })
                                .await;
                                if !matches!(upsert_res, Ok(Ok(()))) {
                                    warn!(user_id = %uid, "Failed persisting DeviceHello");
                                    if send_ws_event(
                                        &mut socket,
                                        &WsServerEvent::Error {
                                            message: "Failed to register device.".to_string(),
                                        },
                                    )
                                    .await
                                    .is_err()
                                    {
                                        break;
                                    }
                                    continue;
                                }
                                let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
                                state.chat.register_device_connection(
                                    &uid,
                                    conn_id,
                                    ConnectedDevice {
                                        device_id,
                                        device_label,
                                        form_factor,
                                        active_path,
                                        active_summary,
                                        online: true,
                                        last_seen_at: now,
                                    },
                                );
                                let db = state.db.clone();
                                let chat = state.chat.clone();
                                let uid_c = uid.clone();
                                let snap_res = tokio::task::spawn_blocking(move || {
                                    let ws_state = db.get_workspace_state(&uid_c)?;
                                    let drafts = db.list_user_drafts(&uid_c)?;
                                    let devices = chat.merged_devices(&db, &uid_c)?;
                                    ApiResult::Ok((ws_state, drafts, devices))
                                })
                                .await;
                                match snap_res {
                                    Ok(Ok((ws_state, drafts, devices))) => {
                                        let snapshot = SyncSnapshotResponse {
                                            state: ws_state,
                                            drafts,
                                            devices: devices.clone(),
                                        };
                                        state
                                            .chat
                                            .send_to_user(&uid, WsServerEvent::DevicesUpdated { devices });
                                        if send_ws_event(
                                            &mut socket,
                                            &WsServerEvent::SyncSnapshot { snapshot },
                                        )
                                        .await
                                        .is_err()
                                        {
                                            break;
                                        }
                                    }
                                    _ => {
                                        warn!(user_id = %uid, "Failed loading sync snapshot over WS");
                                        if send_ws_event(
                                            &mut socket,
                                            &WsServerEvent::Error {
                                                message: "Failed to load sync snapshot.".to_string(),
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
                            Ok(WsClientEvent::SyncWorkspace { patch }) => {
                                if !sync_workspace_throttle.allow(Instant::now()) {
                                    if send_ws_event(
                                        &mut socket,
                                        &WsServerEvent::Error {
                                            message: "Sync rate limit exceeded; retry shortly."
                                                .to_string(),
                                        },
                                    )
                                    .await
                                    .is_err()
                                    {
                                        break;
                                    }
                                    continue;
                                }
                                if !is_safe_device_id(patch.device_id.trim()) {
                                    if send_ws_event(
                                        &mut socket,
                                        &WsServerEvent::Error {
                                            message: "Invalid device_id.".to_string(),
                                        },
                                    )
                                    .await
                                    .is_err()
                                    {
                                        break;
                                    }
                                    continue;
                                }
                                let db = state.db.clone();
                                let chat = state.chat.clone();
                                let uid_c = uid.clone();
                                let patch_form_factor = patch.form_factor;
                                let update_live_activity = patch.last_path.is_some()
                                    || patch.last_activity_summary.is_some();
                                let client_seq = patch.client_seq;
                                let sync_res = tokio::task::spawn_blocking(move || -> ApiResult<_> {
                                    let outcome = db.update_workspace_state_tracked(&uid_c, &patch)?;
                                    let ws_state = outcome.state;
                                    let live_changed = chat.update_device_connection(
                                        &uid_c,
                                        conn_id,
                                        &ws_state.last_device_id,
                                        &ws_state.last_device_label,
                                        patch_form_factor,
                                        &ws_state.last_path,
                                        &ws_state.last_activity_summary,
                                        &ws_state.updated_at,
                                        update_live_activity,
                                    );
                                    // Preference-only patches (theme, player prefs, search
                                    // text on the same page) do not change what other
                                    // devices show, so skip the device-list fan-out.
                                    let devices = (outcome.device_presence_changed || live_changed)
                                        .then(|| chat.merged_devices(&db, &uid_c).ok())
                                        .flatten();
                                    Ok((ws_state, devices))
                                })
                                .await;
                                match sync_res {
                                    Ok(Ok((ws_state, devices))) => {
                                        let origin_device_id = ws_state.last_device_id.clone();
                                        let origin_device_label = ws_state.last_device_label.clone();
                                        state.chat.send_to_user(
                                            &uid,
                                            WsServerEvent::WorkspaceStateSynced {
                                                state: ws_state,
                                                origin_device_id,
                                                origin_device_label,
                                                origin_client_seq: client_seq,
                                            },
                                        );
                                        if let Some(devices) = devices {
                                            state.chat.send_to_user(
                                                &uid,
                                                WsServerEvent::DevicesUpdated { devices },
                                            );
                                        }
                                    }
                                    _ => {
                                        warn!(user_id = %uid, "Failed updating workspace state over WS");
                                        if send_ws_event(
                                            &mut socket,
                                            &WsServerEvent::Error {
                                                message: "Failed to sync workspace state.".to_string(),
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
                            Ok(WsClientEvent::SyncDraft {
                                scope,
                                payload_json,
                                device_id,
                                device_label,
                            }) => {
                                if !draft_throttle.allow(Instant::now()) {
                                    if send_ws_event(
                                        &mut socket,
                                        &WsServerEvent::Error {
                                            message: "Draft sync rate limit exceeded; retry shortly."
                                                .to_string(),
                                        },
                                    )
                                    .await
                                    .is_err()
                                    {
                                        break;
                                    }
                                    continue;
                                }
                                let scope = scope.trim().to_string();
                                let device_id = device_id.trim().to_string();
                                if !is_valid_draft_scope(&scope)
                                    || !is_safe_device_id(&device_id)
                                    || payload_json.chars().count() > MAX_DRAFT_JSON_CHARS
                                {
                                    if send_ws_event(
                                        &mut socket,
                                        &WsServerEvent::Error {
                                            message: "Invalid draft sync payload.".to_string(),
                                        },
                                    )
                                    .await
                                    .is_err()
                                    {
                                        break;
                                    }
                                    continue;
                                }
                                let device_label = sanitize_ws_label(&device_label);
                                if payload_json.trim().is_empty() {
                                    let db = state.db.clone();
                                    let uid_c = uid.clone();
                                    let scope_c = scope.clone();
                                    let del_res = tokio::task::spawn_blocking(move || {
                                        db.delete_user_draft(&uid_c, &scope_c)
                                    })
                                    .await;
                                    match del_res {
                                        Ok(Ok(revision)) => {
                                            state.chat.send_to_user(
                                                &uid,
                                                WsServerEvent::DraftCleared {
                                                    scope,
                                                    origin_device_id: device_id,
                                                    origin_device_label: device_label,
                                                    revision,
                                                },
                                            );
                                        }
                                        _ => {
                                            warn!(user_id = %uid, "Failed clearing draft over WS");
                                            if send_ws_event(
                                                &mut socket,
                                                &WsServerEvent::Error {
                                                    message: "Failed to clear draft.".to_string(),
                                                },
                                            )
                                            .await
                                            .is_err()
                                            {
                                                break;
                                            }
                                        }
                                    }
                                } else {
                                    let req = UpsertDraftRequest {
                                        scope,
                                        payload_json,
                                        device_id,
                                        device_label,
                                    };
                                    let db = state.db.clone();
                                    let uid_c = uid.clone();
                                    let upsert_res = tokio::task::spawn_blocking(move || {
                                        db.upsert_user_draft(&uid_c, &req)
                                    })
                                    .await;
                                    match upsert_res {
                                        Ok(Ok(draft)) => {
                                            state
                                                .chat
                                                .send_to_user(&uid, WsServerEvent::DraftSynced { draft });
                                        }
                                        _ => {
                                            warn!(user_id = %uid, "Failed syncing draft over WS");
                                            if send_ws_event(
                                                &mut socket,
                                                &WsServerEvent::Error {
                                                    message: "Failed to sync draft.".to_string(),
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
                            }
                            Ok(WsClientEvent::ClearDraft {
                                scope,
                                device_id,
                                device_label,
                            }) => {
                                if !clear_draft_throttle.allow(Instant::now()) {
                                    if send_ws_event(
                                        &mut socket,
                                        &WsServerEvent::Error {
                                            message: "Draft sync rate limit exceeded; retry shortly."
                                                .to_string(),
                                        },
                                    )
                                    .await
                                    .is_err()
                                    {
                                        break;
                                    }
                                    continue;
                                }
                                let scope = scope.trim().to_string();
                                let device_id = device_id.trim().to_string();
                                if !is_valid_draft_scope(&scope) || !is_safe_device_id(&device_id) {
                                    if send_ws_event(
                                        &mut socket,
                                        &WsServerEvent::Error {
                                            message: "Invalid clear draft payload.".to_string(),
                                        },
                                    )
                                    .await
                                    .is_err()
                                    {
                                        break;
                                    }
                                    continue;
                                }
                                let device_label = sanitize_ws_label(&device_label);
                                let db = state.db.clone();
                                let uid_c = uid.clone();
                                let scope_c = scope.clone();
                                let del_res = tokio::task::spawn_blocking(move || {
                                    db.delete_user_draft(&uid_c, &scope_c)
                                })
                                .await;
                                match del_res {
                                    Ok(Ok(revision)) => {
                                        state.chat.send_to_user(
                                            &uid,
                                            WsServerEvent::DraftCleared {
                                                scope,
                                                origin_device_id: device_id,
                                                origin_device_label: device_label,
                                                revision,
                                            },
                                        );
                                    }
                                    _ => {
                                        warn!(user_id = %uid, "Failed clearing draft over WS");
                                        if send_ws_event(
                                            &mut socket,
                                            &WsServerEvent::Error {
                                                message: "Failed to clear draft.".to_string(),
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
                            Ok(WsClientEvent::TubeProgress {
                                video_id,
                                position_secs,
                                duration_secs,
                                title,
                                channel_id,
                                channel_name,
                                device_id,
                            }) => {
                                if state.config.tube.enabled
                                    && mchub_models::is_valid_yt_video_id(&video_id)
                                {
                                    let valid_channel_id = channel_id
                                        .map(|c| c.trim().to_string())
                                        .filter(|c| mchub_models::is_valid_yt_channel_id(c));
                                    let req = mchub_models::TubeProgressRequest {
                                        video_id: video_id.clone(),
                                        position_secs: position_secs.max(0) as f64,
                                        duration_secs: duration_secs.max(0) as f64,
                                        completed: None,
                                        title,
                                        channel_id: valid_channel_id,
                                        channel_name,
                                        device_id: Some(device_id),
                                    };
                                    let st = Arc::clone(&state);
                                    let uid_c = uid.clone();
                                    let saved = tokio::task::spawn_blocking(move || {
                                        if !st.db.is_user_tube_enabled(&uid_c)? {
                                            return Ok(None);
                                        }
                                        st.tube.account.record_progress(&uid_c, &req)
                                    })
                                    .await;
                                    if let Ok(Ok(Some(item))) = saved {
                                        state.chat.send_to_user(
                                            &uid,
                                            WsServerEvent::TubeProgressUpdated {
                                                video_id: item.video_id,
                                                position_secs: item.position_secs.round() as i64,
                                                duration_secs: item.duration_secs.round() as i64,
                                                completed: item.completed,
                                                origin_device_id: item.updated_by_device_id,
                                            },
                                        );
                                    }
                                }
                            }
                            Err(_) => {
                                if send_ws_event(
                                    &mut socket,
                                    &WsServerEvent::Error {
                                        message: "Invalid WebSocket event payload.".to_string(),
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
                        if send_ws_event(
                            &mut socket,
                            &WsServerEvent::Error {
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
                        warn!(error = %err, user_id = %auth.session.user.id, "WebSocket receive error");
                        break;
                    }
                }
            }
            ev = rx.recv() => {
                match ev {
                    Ok(frame) => {
                        if send_ws_message(
                            &mut socket,
                            Message::Text(frame),
                            WS_SEND_TIMEOUT,
                        )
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
                            "WebSocket global broadcast consumer lagged; closing for resync"
                        );
                        send_ws_close(&mut socket, WS_CLOSE_RESYNC_CODE, "resync").await;
                        break;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            user_ev = user_rx.recv() => {
                match user_ev {
                    Ok(frame) => {
                        if send_ws_message(
                            &mut socket,
                            Message::Text(frame),
                            WS_SEND_TIMEOUT,
                        )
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
                            "WebSocket user event consumer lagged; closing for resync"
                        );
                        send_ws_close(&mut socket, WS_CLOSE_RESYNC_CODE, "resync").await;
                        break;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            revoked = close_rx.changed() => {
                if revoked.is_err() || *close_rx.borrow() {
                    send_ws_close(&mut socket, WS_CLOSE_SESSION_REVOKED_CODE, "session_revoked").await;
                    break;
                }
            }
            restarting = shutdown_rx.changed() => {
                if restarting.is_ok() && *shutdown_rx.borrow() {
                    send_ws_close(&mut socket, WS_CLOSE_SERVICE_RESTART_CODE, "service_restart").await;
                    break;
                }
            }
            _ = keepalive.tick() => {
                if last_inbound.elapsed() >= WS_LIVENESS_TIMEOUT {
                    tracing::debug!(
                        user_id = %uid,
                        "Closing stale WebSocket after missing keepalive liveness deadline"
                    );
                    send_ws_close(&mut socket, WS_CLOSE_RESYNC_CODE, "keepalive_timeout").await;
                    break;
                }
                enum KeepaliveStatus {
                    Valid { is_admin: bool },
                    SessionMissing,
                    Banned,
                    Error,
                }
                let db = state.db.clone();
                let token_hash = auth.session.token_hash.clone();
                let uid_check = uid.clone();
                let status =
                    match tokio::task::spawn_blocking(move || -> ApiResult<KeepaliveStatus> {
                        let Some(session) = db.get_session(&token_hash)? else {
                            return Ok(KeepaliveStatus::SessionMissing);
                        };
                        if db.get_active_ban(&uid_check)?.is_some() {
                            let _ = db.delete_session(&token_hash);
                            return Ok(KeepaliveStatus::Banned);
                        }
                        Ok(KeepaliveStatus::Valid {
                            is_admin: session.user.is_admin,
                        })
                    })
                    .await
                    {
                        Ok(Ok(status)) => status,
                        Ok(Err(err)) => {
                            warn!(
                                error = %err,
                                user_id = %uid,
                                "Failed checking WebSocket session during keepalive"
                            );
                            KeepaliveStatus::Error
                        }
                        Err(err) => {
                            warn!(
                                error = %err,
                                user_id = %uid,
                                "Blocking task failed checking WebSocket session during keepalive"
                            );
                            KeepaliveStatus::Error
                        }
                    };
                match status {
                    KeepaliveStatus::Valid { is_admin } => {
                        if is_admin != auth.session.user.is_admin {
                            auth.session.user.is_admin = is_admin;
                            state.chat.sync_user_admin_flag(&uid, is_admin);
                        }
                        if let Err(ApiError::Unauthorized(_) | ApiError::Forbidden(_)) =
                            crate::jellyfin::revalidate_session(&state, &mut auth, false).await
                        {
                            let drained = state.player.drain_session(&auth.session.token_hash);
                            crate::player::spawn_teardown(&state, drained);
                            send_ws_close(&mut socket, WS_CLOSE_SESSION_REVOKED_CODE, "session_revoked").await;
                            break;
                        }
                    }
                    KeepaliveStatus::Banned => {
                        state
                            .session_validation_cache
                            .invalidate(&auth.session.token_hash);
                        state
                            .session_last_seen_throttle
                            .invalidate(&auth.session.token_hash);
                        let mut drained = state.player.drain_user(&uid);
                        drained.extend(state.player.drain_session(&auth.session.token_hash));
                        crate::player::spawn_teardown(&state, drained);
                        send_ws_close(&mut socket, WS_CLOSE_SESSION_REVOKED_CODE, "session_revoked").await;
                        break;
                    }
                    KeepaliveStatus::SessionMissing => {
                        let drained = state.player.drain_session(&auth.session.token_hash);
                        crate::player::spawn_teardown(&state, drained);
                        send_ws_close(&mut socket, WS_CLOSE_SESSION_REVOKED_CODE, "session_revoked").await;
                        break;
                    }
                    KeepaliveStatus::Error => {
                        send_ws_close(&mut socket, WS_CLOSE_SESSION_REVOKED_CODE, "session_revoked").await;
                        break;
                    }
                }
                if send_ws_message(&mut socket, Message::Ping(Bytes::new()), WS_SEND_TIMEOUT)
                    .await
                    .is_err()
                {
                    break;
                }
            }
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
        Ok(Err(err)) => {
            debug!(error = %err, "WebSocket send failed");
            Err(())
        }
        Err(_) => {
            debug!(timeout_secs = timeout.as_secs(), "WebSocket send timed out");
            Err(())
        }
    }
}

async fn send_ws_event(socket: &mut WebSocket, event: &WsServerEvent) -> Result<(), ()> {
    let Ok(payload) = serde_json::to_string(event) else {
        debug!("Failed to serialize outbound WebSocket event");
        return Err(());
    };
    send_ws_message(socket, Message::Text(payload.into()), WS_SEND_TIMEOUT).await
}

async fn send_ws_close(socket: &mut WebSocket, code: u16, reason: &'static str) {
    let frame = Message::Close(Some(CloseFrame {
        code,
        reason: Utf8Bytes::from_static(reason),
    }));
    let _ = send_ws_message(socket, frame, WS_CLOSE_SEND_TIMEOUT).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_slots_enforce_per_user_and_global_caps_and_release_on_drop() {
        let hub = ChatHub::with_connection_limits(2, 3);

        let alice_1 = hub
            .try_acquire_connection_slot("alice")
            .expect("first slot for alice should succeed");
        let alice_2 = hub
            .try_acquire_connection_slot("alice")
            .expect("second slot for alice should succeed");
        assert_eq!(
            hub.try_acquire_connection_slot("alice").unwrap_err(),
            WsLimitError::PerUser
        );

        let bob_1 = hub
            .try_acquire_connection_slot("bob")
            .expect("other user should be isolated from alice per-user cap");
        assert_eq!(
            hub.try_acquire_connection_slot("bob").unwrap_err(),
            WsLimitError::Global
        );
        assert_eq!(
            hub.try_acquire_connection_slot("carol").unwrap_err(),
            WsLimitError::Global
        );

        drop(alice_1);
        let alice_3 = hub
            .try_acquire_connection_slot("alice")
            .expect("dropping permit should release alice slot");
        assert_eq!(
            hub.try_acquire_connection_slot("carol").unwrap_err(),
            WsLimitError::Global
        );

        drop(alice_2);
        drop(alice_3);
        {
            let slots = hub.conn_slots.lock().expect("slots mutex not poisoned");
            assert!(!slots.per_user.contains_key("alice"));
            assert_eq!(slots.per_user.get("bob"), Some(&1));
            assert_eq!(slots.total, 1);
        }

        drop(bob_1);
        {
            let slots = hub.conn_slots.lock().expect("slots mutex not poisoned");
            assert!(slots.per_user.is_empty());
            assert_eq!(slots.total, 0);
        }

        let _carol_1 = hub
            .try_acquire_connection_slot("carol")
            .expect("slots should be reusable once all permits drop");
    }

    #[test]
    fn ws_event_throttle_enforces_sliding_window_and_recovers_after_expiry() {
        let window = Duration::from_secs(5);
        let mut throttle = WsEventThrottle::new(3, window);
        let start = Instant::now();

        assert!(throttle.allow(start));
        assert!(throttle.allow(start + Duration::from_secs(1)));
        assert!(throttle.allow(start + Duration::from_secs(2)));
        assert!(!throttle.allow(start + Duration::from_secs(2)));
        assert!(!throttle.allow(start + Duration::from_secs(4)));

        assert!(throttle.allow(start + Duration::from_secs(5)));
        assert!(!throttle.allow(start + Duration::from_secs(5)));

        let after_reset = start + Duration::from_secs(10);
        assert!(throttle.allow(after_reset));
        assert!(throttle.allow(after_reset));
        assert!(throttle.allow(after_reset));
        assert!(!throttle.allow(after_reset));

        let mut zero_throttle = WsEventThrottle::new(0, window);
        assert!(!zero_throttle.allow(start));
    }

    #[test]
    fn broadcast_emits_preserialized_json_frame_to_subscribers() {
        let hub = ChatHub::new();
        let mut rx_a = hub.tx.subscribe();
        let mut rx_b = hub.tx.subscribe();

        let event = WsServerEvent::MessageDeleted {
            id: "msg-42".to_string(),
            channel_slug: "general".to_string(),
            parent_id: None,
        };
        let expected = serde_json::to_string(&event).expect("serialize ws event");

        hub.broadcast(event);

        let frame_a = rx_a.try_recv().expect("subscriber A should receive frame");
        let frame_b = rx_b.try_recv().expect("subscriber B should receive frame");
        assert_eq!(frame_a.as_ref(), expected);
        assert_eq!(frame_b.as_ref(), expected);
        assert!(std::ptr::eq(frame_a.as_ptr(), frame_b.as_ptr()));
    }
}
