use std::{
    collections::{HashMap, HashSet},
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
use tracing::warn;

use crate::{
    auth::{self, AuthUser},
    db::Db,
    error::{ApiError, ApiResult},
    state::AppState,
};

const MAX_WS_TEXT_BYTES: usize = 24_576;
const WS_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
const TYPING_THROTTLE_WINDOW: Duration = Duration::from_secs(2);
const THREAD_REPLY_LIMIT: i64 = 250;
const GLOBAL_BROADCAST_CAPACITY: usize = 512;
const USER_CHANNEL_CAPACITY: usize = 128;
const WS_CLOSE_SERVICE_RESTART_CODE: u16 = 1012;
const WS_CLOSE_RESYNC_CODE: u16 = 4000;
const WS_CLOSE_SESSION_REVOKED_CODE: u16 = 4001;

struct UserConnEntry {
    session_hash: String,
    is_admin: bool,
    tx: broadcast::Sender<WsServerEvent>,
    close_tx: watch::Sender<bool>,
}

#[derive(Clone)]
pub struct ChatHub {
    tx: broadcast::Sender<WsServerEvent>,
    user_conns: Arc<Mutex<HashMap<String, HashMap<u64, UserConnEntry>>>>,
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
        let (tx, _) = broadcast::channel(GLOBAL_BROADCAST_CAPACITY);
        let (shutdown_tx, _) = watch::channel(false);
        Self {
            tx,
            user_conns: Arc::new(Mutex::new(HashMap::new())),
            presence: Arc::new(Mutex::new(HashMap::new())),
            devices: Arc::new(Mutex::new(HashMap::new())),
            next_conn_id: Arc::new(AtomicU64::new(1)),
            shutdown_tx,
        }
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
    ) {
        let mut guard = self.devices.lock().unwrap_or_else(|e| e.into_inner());
        let user_map = guard.entry(user_id.to_string()).or_default();
        let resolved_form_factor = if form_factor == DeviceFormFactor::Unknown {
            user_map
                .get(&conn_id)
                .map(|existing| existing.form_factor)
                .unwrap_or(DeviceFormFactor::Unknown)
        } else {
            form_factor
        };
        user_map.insert(
            conn_id,
            ConnectedDevice {
                device_id: device_id.to_string(),
                device_label: device_label.to_string(),
                form_factor: resolved_form_factor,
                active_path: active_path.to_string(),
                active_summary: active_summary.to_string(),
                online: true,
                last_seen_at: last_seen_at.to_string(),
            },
        );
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
                                existing.active_path = live.active_path.clone();
                                existing.active_summary = live.active_summary.clone();
                                if live.last_seen_at > existing.last_seen_at {
                                    existing.last_seen_at = live.last_seen_at.clone();
                                }
                            }
                        }
                        None => {
                            let mut cloned = live.clone();
                            cloned.online = true;
                            by_id.insert(cloned.device_id.clone(), cloned);
                        }
                    }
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
        let _ = self.tx.send(event);
    }

    pub fn send_to_user(&self, user_id: &str, event: WsServerEvent) {
        let senders: Vec<broadcast::Sender<WsServerEvent>> = {
            let guard = self.user_conns.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .get(user_id)
                .map(|conns| conns.values().map(|entry| entry.tx.clone()).collect())
                .unwrap_or_default()
        };
        for tx in senders {
            let _ = tx.send(event.clone());
        }
    }

    pub fn send_to_session(&self, user_id: &str, session_hash: &str, event: WsServerEvent) {
        let senders: Vec<broadcast::Sender<WsServerEvent>> = {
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
        for tx in senders {
            let _ = tx.send(event.clone());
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
        let senders: Vec<broadcast::Sender<WsServerEvent>> = {
            let guard = self.user_conns.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .values()
                .flat_map(|conns| conns.values())
                .filter(|entry| entry.is_admin)
                .map(|entry| entry.tx.clone())
                .collect()
        };
        for tx in senders {
            let _ = tx.send(event.clone());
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
        broadcast::Receiver<WsServerEvent>,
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
    if trimmed.is_empty() || !trimmed.starts_with('/') {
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

pub fn api_router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/users", get(list_chat_users))
        .route("/channels", get(list_channels))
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
    let users = state.db.list_users()?;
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

    let res = state.db.mark_channel_read(
        &auth.session.user.id,
        &slug,
        req.last_read_message_id.as_deref(),
    )?;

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

    let channel = state
        .db
        .get_channel(&slug)?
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

    let body = req.body.trim();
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
        .filter(|s| !s.is_empty());

    if let Some(pid) = parent_id {
        let parent = state
            .db
            .get_message(pid)?
            .ok_or_else(|| ApiError::NotFound("Parent message not found.".to_string()))?;
        if parent.channel_slug != slug {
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

    let thread_title = req
        .thread_title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if thread_title.is_some() && parent_id.is_some() {
        return Err(ApiError::BadRequest(
            "Thread replies cannot set a thread title.".to_string(),
        ));
    }
    if let Some(title) = thread_title {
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

    let msg = state.db.insert_message(
        &slug,
        parent_id,
        thread_title,
        &auth.session.user.id,
        body,
        normalized_media.as_ref(),
    )?;

    state.chat.broadcast(WsServerEvent::MessageCreated {
        message: msg.clone(),
    });

    let chan_label = channel.name.as_str();
    let link_path = match parent_id {
        Some(pid) => format!("/discuss?channel={slug}&thread={pid}"),
        None => format!("/discuss?channel={slug}"),
    };

    let mut notified: HashSet<String> = HashSet::new();
    notified.insert(auth.session.user.id.clone());

    let mentions = extract_mentions(body);
    if !mentions.is_empty() {
        let mentioned_users = state.db.find_users_by_usernames(&mentions)?;
        let title = format!(
            "{} mentioned you in {chan_label}",
            auth.session.user.display_name
        );
        for target in mentioned_users {
            if notified.insert(target.id.clone()) {
                crate::notifications::notify_user(
                    &state,
                    &target.id,
                    NotificationKind::Mention,
                    &title,
                    body,
                    &link_path,
                    Some(&auth.session.user.id),
                );
            }
        }
    }

    if let Some(pid) = parent_id {
        let participants = state.db.thread_participant_ids(pid)?;
        let title = format!("{} replied in {chan_label}", auth.session.user.display_name);
        for uid in participants {
            if notified.insert(uid.clone()) {
                crate::notifications::notify_user(
                    &state,
                    &uid,
                    NotificationKind::ThreadReply,
                    &title,
                    body,
                    &link_path,
                    Some(&auth.session.user.id),
                );
            }
        }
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

    let existing = state
        .db
        .get_message(&id)?
        .ok_or_else(|| ApiError::NotFound("Message not found.".to_string()))?;

    if existing.author.id != auth.session.user.id {
        return Err(ApiError::Forbidden(
            "You can only edit your own messages.".to_string(),
        ));
    }

    let body = req.body.trim();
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

    let broadcast_updated = state
        .db
        .edit_message(&id, body)?
        .ok_or_else(|| ApiError::NotFound("Message not found.".to_string()))?;

    state.chat.broadcast(WsServerEvent::MessageUpdated {
        message: broadcast_updated.clone(),
    });

    let caller_updated = state
        .db
        .get_message_for_user(&id, &auth.session.user.id)?
        .unwrap_or(broadcast_updated);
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

    let existing = state
        .db
        .get_message(&id)?
        .ok_or_else(|| ApiError::NotFound("Message not found.".to_string()))?;

    if existing.parent_id.is_some() {
        return Err(ApiError::BadRequest(
            "Only top-level messages can be pinned.".to_string(),
        ));
    }

    let broadcast_updated = state
        .db
        .set_message_pinned(&id, req.pinned)?
        .ok_or_else(|| ApiError::NotFound("Message not found.".to_string()))?;

    state.chat.broadcast(WsServerEvent::MessageUpdated {
        message: broadcast_updated.clone(),
    });

    let _ = state.db.record_audit(
        Some(&auth.session.user),
        if req.pinned {
            "message_pinned"
        } else {
            "message_unpinned"
        },
        "chat_message",
        &id,
        &format!(
            "{} message in #{} by {}",
            if req.pinned { "Pinned" } else { "Unpinned" },
            existing.channel_slug,
            existing.author.display_name
        ),
        None,
    );

    let caller_updated = state
        .db
        .get_message_for_user(&id, &auth.session.user.id)?
        .unwrap_or(broadcast_updated);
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

    let reaction = req.reaction.trim();
    if !is_valid_reaction(reaction) {
        return Err(ApiError::BadRequest(format!(
            "Unsupported reaction '{reaction}'."
        )));
    }

    let (resp, added, count) = state
        .db
        .toggle_reaction(&id, &auth.session.user.id, reaction)?;

    state.chat.broadcast(WsServerEvent::MessageReactionUpdated {
        message_id: resp.message_id.clone(),
        channel_slug: resp.channel_slug.clone(),
        parent_id: resp.parent_id.clone(),
        reaction: reaction.to_string(),
        count,
        actor_id: auth.session.user.id.clone(),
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

    let existing = state
        .db
        .get_message(&id)?
        .ok_or_else(|| ApiError::NotFound("Message not found.".to_string()))?;

    if existing.author.id != auth.session.user.id {
        crate::admin::require_admin_revalidated(&state, &mut auth).await?;
    }

    if !state.db.delete_message(&id)? {
        return Err(ApiError::NotFound("Message not found.".to_string()));
    }

    if auth.session.user.is_admin {
        let _ = state.db.record_audit(
            Some(&auth.session.user),
            "message_deleted",
            "chat_message",
            &existing.id,
            &format!(
                "Deleted message by {} in #{}",
                existing.author.display_name, existing.channel_slug
            ),
            None,
        );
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

    Ok(ws
        .max_message_size(MAX_WS_TEXT_BYTES * 2)
        .on_upgrade(move |socket| handle_ws(state, auth, socket)))
}

async fn handle_ws(state: Arc<AppState>, mut auth: AuthUser, mut socket: WebSocket) {
    let uid = auth.session.user.id.clone();
    let conn_id = state.chat.next_connection_id();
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
    let mut keepalive = tokio::time::interval(WS_KEEPALIVE_INTERVAL);
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Consume the immediate initial tick so the first keepalive fires after 30s.
    keepalive.tick().await;

    loop {
        tokio::select! {
            inbound = socket.recv() => {
                match inbound {
                    Some(Ok(Message::Text(text))) => {
                        if text.len() > MAX_WS_TEXT_BYTES {
                            let _ = send_ws_event(
                                &mut socket,
                                &WsServerEvent::Error {
                                    message: "WebSocket frame exceeds size limit.".to_string(),
                                },
                            ).await;
                            continue;
                        }
                        match serde_json::from_str::<WsClientEvent>(&text) {
                            Ok(WsClientEvent::Ping) => {
                                if send_ws_event(&mut socket, &WsServerEvent::Pong).await.is_err() {
                                    break;
                                }
                            }
                            Ok(WsClientEvent::Subscribe { channel }) => {
                                let valid = if is_valid_channel_slug(&channel) {
                                    let db = state.db.clone();
                                    let ch = channel.clone();
                                    tokio::task::spawn_blocking(move || db.get_channel(&ch))
                                        .await
                                        .ok()
                                        .and_then(Result::ok)
                                        .flatten()
                                        .is_some()
                                } else {
                                    false
                                };
                                if !valid {
                                    let _ = send_ws_event(
                                        &mut socket,
                                        &WsServerEvent::Error {
                                            message: "Invalid channel slug.".to_string(),
                                        },
                                    ).await;
                                }
                            }
                            Ok(WsClientEvent::Typing { channel, parent_id }) => {
                                let chan_opt = if is_valid_channel_slug(&channel) {
                                    let db = state.db.clone();
                                    let ch = channel.clone();
                                    tokio::task::spawn_blocking(move || db.get_channel(&ch))
                                        .await
                                        .ok()
                                        .and_then(Result::ok)
                                        .flatten()
                                } else {
                                    None
                                };
                                let Some(chan_meta) = chan_opt else {
                                    let _ = send_ws_event(
                                        &mut socket,
                                        &WsServerEvent::Error {
                                            message: "Invalid channel slug.".to_string(),
                                        },
                                    ).await;
                                    continue;
                                };
                                if chan_meta.is_archived() {
                                    continue;
                                }
                                let allowed = last_typing
                                    .is_none_or(|prev| prev.elapsed() >= TYPING_THROTTLE_WINDOW);
                                if allowed {
                                    last_typing = Some(Instant::now());
                                    state.chat.broadcast(WsServerEvent::Typing {
                                        channel,
                                        parent_id,
                                        user: auth.session.user.clone(),
                                    });
                                }
                            }
                            Ok(WsClientEvent::DeviceHello {
                                device_id,
                                device_label,
                                form_factor,
                                active_path,
                                active_summary,
                            }) => {
                                let device_id = device_id.trim().to_string();
                                if !is_safe_device_id(&device_id) {
                                    let _ = send_ws_event(
                                        &mut socket,
                                        &WsServerEvent::Error {
                                            message: "Invalid device_id.".to_string(),
                                        },
                                    )
                                    .await;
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
                                    let _ = send_ws_event(
                                        &mut socket,
                                        &WsServerEvent::Error {
                                            message: "Failed to register device.".to_string(),
                                        },
                                    )
                                    .await;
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
                                        if send_ws_event(
                                            &mut socket,
                                            &WsServerEvent::SyncSnapshot { snapshot },
                                        )
                                        .await
                                        .is_err()
                                        {
                                            break;
                                        }
                                        state
                                            .chat
                                            .send_to_user(&uid, WsServerEvent::DevicesUpdated { devices });
                                    }
                                    _ => {
                                        let _ = send_ws_event(
                                            &mut socket,
                                            &WsServerEvent::Error {
                                                message: "Failed to load sync snapshot.".to_string(),
                                            },
                                        )
                                        .await;
                                    }
                                }
                            }
                            Ok(WsClientEvent::SyncWorkspace { patch }) => {
                                if !is_safe_device_id(patch.device_id.trim()) {
                                    let _ = send_ws_event(
                                        &mut socket,
                                        &WsServerEvent::Error {
                                            message: "Invalid device_id.".to_string(),
                                        },
                                    )
                                    .await;
                                    continue;
                                }
                                let db = state.db.clone();
                                let chat = state.chat.clone();
                                let uid_c = uid.clone();
                                let patch_form_factor = patch.form_factor;
                                let sync_res = tokio::task::spawn_blocking(move || -> ApiResult<_> {
                                    let ws_state = db.update_workspace_state(&uid_c, &patch)?;
                                    chat.update_device_connection(
                                        &uid_c,
                                        conn_id,
                                        &ws_state.last_device_id,
                                        &ws_state.last_device_label,
                                        patch_form_factor,
                                        &ws_state.last_path,
                                        &ws_state.last_activity_summary,
                                        &ws_state.updated_at,
                                    );
                                    let devices = chat.merged_devices(&db, &uid_c).ok();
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
                                        let _ = send_ws_event(
                                            &mut socket,
                                            &WsServerEvent::Error {
                                                message: "Failed to sync workspace state.".to_string(),
                                            },
                                        )
                                        .await;
                                    }
                                }
                            }
                            Ok(WsClientEvent::SyncDraft {
                                scope,
                                payload_json,
                                device_id,
                                device_label,
                            }) => {
                                let scope = scope.trim().to_string();
                                let device_id = device_id.trim().to_string();
                                if !is_valid_draft_scope(&scope)
                                    || !is_safe_device_id(&device_id)
                                    || payload_json.chars().count() > MAX_DRAFT_JSON_CHARS
                                {
                                    let _ = send_ws_event(
                                        &mut socket,
                                        &WsServerEvent::Error {
                                            message: "Invalid draft sync payload.".to_string(),
                                        },
                                    )
                                    .await;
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
                                            let _ = send_ws_event(
                                                &mut socket,
                                                &WsServerEvent::Error {
                                                    message: "Failed to clear draft.".to_string(),
                                                },
                                            )
                                            .await;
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
                                            let _ = send_ws_event(
                                                &mut socket,
                                                &WsServerEvent::Error {
                                                    message: "Failed to sync draft.".to_string(),
                                                },
                                            )
                                            .await;
                                        }
                                    }
                                }
                            }
                            Ok(WsClientEvent::ClearDraft {
                                scope,
                                device_id,
                                device_label,
                            }) => {
                                let scope = scope.trim().to_string();
                                let device_id = device_id.trim().to_string();
                                if !is_valid_draft_scope(&scope) || !is_safe_device_id(&device_id) {
                                    let _ = send_ws_event(
                                        &mut socket,
                                        &WsServerEvent::Error {
                                            message: "Invalid clear draft payload.".to_string(),
                                        },
                                    )
                                    .await;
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
                                        let _ = send_ws_event(
                                            &mut socket,
                                            &WsServerEvent::Error {
                                                message: "Failed to clear draft.".to_string(),
                                            },
                                        )
                                        .await;
                                    }
                                }
                            }
                            Err(_) => {
                                let _ = send_ws_event(
                                    &mut socket,
                                    &WsServerEvent::Error {
                                        message: "Invalid WebSocket event payload.".to_string(),
                                    },
                                ).await;
                            }
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if socket.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Binary(_))) => {
                        let _ = send_ws_event(
                            &mut socket,
                            &WsServerEvent::Error {
                                message: "Binary WebSocket frames are not supported.".to_string(),
                            },
                        ).await;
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
                    Ok(event) => {
                        if send_ws_event(&mut socket, &event).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(
                            skipped,
                            user_id = %auth.session.user.id,
                            "WebSocket global broadcast consumer lagged; closing for resync"
                        );
                        let _ = socket
                            .send(Message::Close(Some(CloseFrame {
                                code: WS_CLOSE_RESYNC_CODE,
                                reason: Utf8Bytes::from_static("resync"),
                            })))
                            .await;
                        break;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            user_ev = user_rx.recv() => {
                match user_ev {
                    Ok(event) => {
                        if send_ws_event(&mut socket, &event).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(
                            skipped,
                            user_id = %auth.session.user.id,
                            "WebSocket user event consumer lagged; closing for resync"
                        );
                        let _ = socket
                            .send(Message::Close(Some(CloseFrame {
                                code: WS_CLOSE_RESYNC_CODE,
                                reason: Utf8Bytes::from_static("resync"),
                            })))
                            .await;
                        break;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            revoked = close_rx.changed() => {
                if revoked.is_err() || *close_rx.borrow() {
                    let _ = socket
                        .send(Message::Close(Some(CloseFrame {
                            code: WS_CLOSE_SESSION_REVOKED_CODE,
                            reason: Utf8Bytes::from_static("session_revoked"),
                        })))
                        .await;
                    break;
                }
            }
            restarting = shutdown_rx.changed() => {
                if restarting.is_ok() && *shutdown_rx.borrow() {
                    let _ = socket
                        .send(Message::Close(Some(CloseFrame {
                            code: WS_CLOSE_SERVICE_RESTART_CODE,
                            reason: Utf8Bytes::from_static("service_restart"),
                        })))
                        .await;
                    break;
                }
            }
            _ = keepalive.tick() => {
                let db = state.db.clone();
                let token_hash = auth.session.token_hash.clone();
                let uid_check = uid.clone();
                let session_is_admin =
                    tokio::task::spawn_blocking(move || -> ApiResult<Option<bool>> {
                        let Some(session) = db.get_session(&token_hash)? else {
                            return Ok(None);
                        };
                        if db.get_active_ban(&uid_check)?.is_some() {
                            let _ = db.delete_session(&token_hash);
                            return Ok(None);
                        }
                        Ok(Some(session.user.is_admin))
                    })
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .flatten();
                let Some(is_admin) = session_is_admin else {
                    let _ = socket
                        .send(Message::Close(Some(CloseFrame {
                            code: WS_CLOSE_SESSION_REVOKED_CODE,
                            reason: Utf8Bytes::from_static("session_revoked"),
                        })))
                        .await;
                    break;
                };
                if is_admin != auth.session.user.is_admin {
                    auth.session.user.is_admin = is_admin;
                    state.chat.sync_user_admin_flag(&uid, is_admin);
                }
                if let Err(ApiError::Unauthorized(_) | ApiError::Forbidden(_)) =
                    crate::jellyfin::revalidate_session(&state, &mut auth, false).await
                {
                    let _ = socket
                        .send(Message::Close(Some(CloseFrame {
                            code: WS_CLOSE_SESSION_REVOKED_CODE,
                            reason: Utf8Bytes::from_static("session_revoked"),
                        })))
                        .await;
                    break;
                }
                if socket.send(Message::Ping(Bytes::new())).await.is_err() {
                    break;
                }
            }
        }
    }
}

async fn send_ws_event(socket: &mut WebSocket, event: &WsServerEvent) -> Result<(), ()> {
    let Ok(payload) = serde_json::to_string(event) else {
        return Err(());
    };
    socket
        .send(Message::Text(payload.into()))
        .await
        .map_err(|_| ())
}
