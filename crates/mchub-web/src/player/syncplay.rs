//! Synchronized Watch Party (SyncPlay) client controller, top-bar trigger, and panel.

use std::cell::RefCell;
use std::panic::AssertUnwindSafe;
use std::rc::Rc;

use gloo_timers::callback::{Interval, Timeout};
use leptos::prelude::*;
use mchub_models::{
    clamp_syncplay_rate, is_safe_media_id, normalize_syncplay_code,
    project_syncplay_position_ticks, secs_to_ticks, ticks_to_secs, CreateSyncPlayRoomRequest,
    LeaveSyncPlayRoomResponse, SyncPlayClientMessage, SyncPlayRoomState, SyncPlayRoomSummary,
    SyncPlayRoomsResponse, SyncPlayServerMessage, SYNCPLAY_CODE_LEN,
};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::{
    CloseEvent, ErrorEvent, KeyboardEvent, MessageEvent, MouseEvent, PointerEvent, SubmitEvent,
    WebSocket,
};

use crate::api::{
    api_post, api_post_empty, clean_display_name, copy_to_clipboard, focus_by_id,
    get_json_cancellable, initials, ws_endpoint, ApiErr, RequestCanceler,
};
use crate::dialog::{collect_focusables, trap_tab_in_element};
use crate::icons::{Icon, IconName};
use crate::player::{PlayerController, PlayerStatus, StartAt};

const DRIFT_THRESHOLD_SECS: f64 = 1.5;
const LOCAL_SEEK_JUMP_SECS: f64 = 1.5;
const REMOTE_MATCH_TOLERANCE_SECS: f64 = 1.2;
const REMOTE_APPLY_GUARD_MS: f64 = 900.0;
const PENDING_REMOTE_SEEK_TTL_MS: f64 = 5_000.0;
const OUTGOING_SEEK_THROTTLE_MS: f64 = 250.0;
const PING_INTERVAL_MS: u32 = 10_000;
const DRIFT_CHECK_INTERVAL_MS: u32 = 2_500;
const MAX_RECONNECT_ATTEMPTS: u32 = 5;
const WS_CLOSE_SESSION_REVOKED_CODE: u16 = 4001;
const WS_CLOSE_LEFT_ROOM_CODE: u16 = 4002;
const WS_CLOSE_ROOM_CLOSED_CODE: u16 = 4003;

#[derive(Clone, Copy)]
pub struct SyncPlayUiHandle {
    pub panel_open: RwSignal<bool>,
    pub room_code: RwSignal<Option<String>>,
    pub participant_count: RwSignal<usize>,
    pub connected: RwSignal<bool>,
}

impl SyncPlayUiHandle {
    pub fn new() -> Self {
        Self {
            panel_open: RwSignal::new(false),
            room_code: RwSignal::new(None),
            participant_count: RwSignal::new(0),
            connected: RwSignal::new(false),
        }
    }
}

impl Default for SyncPlayUiHandle {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConnectionPhase {
    Disconnected,
    Connecting,
    Connected,
    Reconnecting,
}

#[derive(Clone, Debug)]
struct AppliedRemoteSnapshot {
    revision: u64,
    item_id: String,
    is_paused: bool,
    playback_rate: f64,
}

#[derive(Default)]
struct SyncEngineState {
    clock_offset_ms: f64,
    has_pong_sample: bool,
    remote_guard_until_ms: f64,
    last_applied: Option<AppliedRemoteSnapshot>,
    pending_remote_seek: Option<(String, f64, f64)>,
    pending_switch_room: Option<SyncPlayRoomState>,
    last_pos_sample: Option<(f64, f64)>,
    last_seek_sent_ms: f64,
    last_buffering_sent: Option<bool>,
}

impl SyncEngineState {
    fn reset_for_room(&mut self) {
        self.clock_offset_ms = 0.0;
        self.has_pong_sample = false;
        self.remote_guard_until_ms = 0.0;
        self.last_applied = None;
        self.pending_remote_seek = None;
        self.pending_switch_room = None;
        self.last_pos_sample = None;
        self.last_seek_sent_ms = 0.0;
        self.last_buffering_sent = None;
    }

    fn in_remote_guard(&self, now_ms: f64) -> bool {
        now_ms < self.remote_guard_until_ms
    }

    fn arm_remote_guard(&mut self, now_ms: f64) {
        self.remote_guard_until_ms = now_ms + REMOTE_APPLY_GUARD_MS;
    }

    fn arm_pending_remote_seek(&mut self, item_id: &str, now_ms: f64, target_secs: f64) {
        self.pending_remote_seek = Some((
            item_id.to_string(),
            now_ms + PENDING_REMOTE_SEEK_TTL_MS,
            target_secs,
        ));
    }

    fn consume_pending_remote_seek(&mut self, item_id: &str, now_ms: f64, pos_secs: f64) -> bool {
        let Some((ref pending_item, expires_at_ms, target_secs)) = self.pending_remote_seek else {
            return false;
        };
        if now_ms > expires_at_ms || pending_item != item_id {
            self.pending_remote_seek = None;
            return false;
        }
        if (target_secs - pos_secs).abs() <= REMOTE_MATCH_TOLERANCE_SECS {
            self.pending_remote_seek = None;
            return true;
        }
        false
    }

    fn matches_last_applied_pause(&self, item_id: &str, is_paused: bool) -> bool {
        self.last_applied
            .as_ref()
            .is_some_and(|snap| snap.item_id == item_id && snap.is_paused == is_paused)
    }

    fn matches_last_applied_rate(&self, item_id: &str, rate: f64) -> bool {
        self.last_applied.as_ref().is_some_and(|snap| {
            snap.item_id == item_id && (snap.playback_rate - rate).abs() <= 0.01
        })
    }

    fn record_pong(&mut self, client_ms: i64, server_ms: i64, recv_ms: f64) {
        let rtt = (recv_ms - client_ms as f64).max(0.0);
        if rtt > 5_000.0 {
            return;
        }
        let sample = (server_ms as f64) - (client_ms as f64 + rtt * 0.5);
        if !sample.is_finite() {
            return;
        }
        if !self.has_pong_sample {
            self.clock_offset_ms = sample;
            self.has_pong_sample = true;
        } else {
            self.clock_offset_ms = self.clock_offset_ms * 0.7 + sample * 0.3;
        }
    }

    fn seed_offset_from_state(&mut self, server_now_ms: i64, local_now_ms: f64) {
        if !self.has_pong_sample {
            let est = (server_now_ms as f64) - local_now_ms;
            if est.is_finite() {
                self.clock_offset_ms = est;
            }
        }
    }
}

struct SyncPlayWsClosures {
    _onopen: Closure<dyn FnMut()>,
    _onmessage: Closure<dyn FnMut(MessageEvent)>,
    _onerror: Closure<dyn FnMut(ErrorEvent)>,
    _onclose: Closure<dyn FnMut(CloseEvent)>,
}

#[derive(Default)]
struct SyncPlayWsState {
    generation: u64,
    socket: Option<WebSocket>,
    closures: Option<SyncPlayWsClosures>,
    ping_interval: Option<Interval>,
    drift_interval: Option<Interval>,
    reconnect_timeout: Option<Timeout>,
    reconnect_attempt: u32,
    has_received_state: bool,
    target_code: Option<String>,
    from_auto_join: bool,
}

impl SyncPlayWsState {
    fn detach_socket_inner(&mut self, defer_closures: bool) {
        if let Some(ws) = self.socket.take() {
            ws.set_onopen(None);
            ws.set_onmessage(None);
            ws.set_onerror(None);
            ws.set_onclose(None);
            let _ = ws.close();
        }
        let old_closures = self.closures.take();
        if defer_closures {
            if let Some(c) = old_closures {
                spawn_local(async move {
                    drop(c);
                });
            }
        }
        self.ping_interval = None;
        self.drift_interval = None;
        self.reconnect_timeout = None;
    }

    fn detach_socket(&mut self) {
        self.detach_socket_inner(false);
    }

    fn detach_socket_deferred(&mut self) {
        self.detach_socket_inner(true);
    }

    fn disconnect_all(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.target_code = None;
        self.reconnect_attempt = 0;
        self.has_received_state = false;
        self.from_auto_join = false;
        self.detach_socket_inner(false);
    }

    fn disconnect_all_deferred(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.target_code = None;
        self.reconnect_attempt = 0;
        self.has_received_state = false;
        self.from_auto_join = false;
        self.detach_socket_inner(true);
    }

    fn send(&self, msg: &SyncPlayClientMessage) -> bool {
        let Some(ws) = self.socket.as_ref() else {
            return false;
        };
        if ws.ready_state() != WebSocket::OPEN {
            return false;
        }
        let Ok(json) = serde_json::to_string(msg) else {
            return false;
        };
        ws.send_with_str(&json).is_ok()
    }
}

#[derive(Clone, Copy)]
struct SyncPlayClientSignals {
    handle: SyncPlayUiHandle,
    room: RwSignal<Option<SyncPlayRoomState>>,
    phase: RwSignal<ConnectionPhase>,
    activity: RwSignal<Option<String>>,
    error: RwSignal<Option<String>>,
}

/// Extract a validated 6-char room code from `/watch/{id}?sync={code}`.
pub fn extract_sync_code_from_path(path: &str) -> Option<String> {
    let query = path.split_once('?')?.1.split('#').next()?;
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == "sync")
        .and_then(|(_, value)| normalize_syncplay_code(value))
}

/// Remove the `sync` query parameter from a `/watch/...` path while keeping all other params.
pub fn strip_sync_query_param(path: &str) -> String {
    let (before_hash, hash_part) = match path.split_once('#') {
        Some((pre, post)) => (pre, Some(post)),
        None => (path, None),
    };
    let Some((pathname, query)) = before_hash.split_once('?') else {
        return path.to_string();
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| !pair.is_empty() && pair.split_once('=').map(|(k, _)| k) != Some("sync"))
        .collect();
    let mut out = pathname.to_string();
    if !kept.is_empty() {
        out.push('?');
        out.push_str(&kept.join("&"));
    }
    if let Some(hash) = hash_part {
        out.push('#');
        out.push_str(hash);
    }
    out
}

/// Compute the projected remote playback position in seconds using the client's estimated clock offset.
pub(crate) fn projected_remote_secs(
    room: &SyncPlayRoomState,
    local_now_ms: f64,
    clock_offset_ms: f64,
) -> f64 {
    let est_server_now_ms = (local_now_ms + clock_offset_ms).round() as i64;
    let ticks = project_syncplay_position_ticks(room, est_server_now_ms);
    ticks_to_secs(ticks)
}

fn format_rate_short(rate: f64) -> String {
    let r = clamp_syncplay_rate(rate);
    let rounded = (r * 100.0).round() / 100.0;
    if rounded.fract().abs() < 0.005 {
        format!("{rounded:.0}×")
    } else if (rounded * 10.0).fract().abs() < 0.05 {
        format!("{rounded:.1}×")
    } else {
        format!("{rounded:.2}×")
    }
}

fn format_room_status_line(room: &SyncPlayRoomState) -> String {
    let base = if room.is_paused { "Paused" } else { "Playing" };
    if (room.playback_rate - 1.0).abs() > 0.01 {
        format!("{base} · {}", format_rate_short(room.playback_rate))
    } else {
        base.to_string()
    }
}

/// Tone and text of the message after leaving a room. This device is out either way, but only the
/// server can take you off the list the others see. A room it no longer knows (404) has no list.
fn left_room_message(code: &str, failure: Option<&ApiErr>) -> (&'static str, String) {
    match failure {
        Some(err) if err.status != 404 => (
            "bad",
            format!(
                "You left room {code} on this device, but the server didn't confirm it. Others may still see you there for a while."
            ),
        ),
        _ => ("ok", format!("Left room {code}.")),
    }
}

fn friendly_syncplay_error(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return "Something went wrong with Watch Together. Try again in a moment.".to_string();
    }
    if lower.contains("websocket") || lower.contains("endpoint") {
        "We couldn't connect to Watch Together. Refresh the page and try again.".to_string()
    } else if lower.contains("rate limit")
        || lower.contains("too fast")
        || lower.contains("too many commands")
        || lower.contains("slow down")
    {
        "You're skipping around a lot. Give it a second.".to_string()
    } else if lower.contains("too many")
        && (lower.contains("tab") || lower.contains("connection") || lower.contains("socket"))
    {
        "This room is already open in several of your tabs. Close one and try again.".to_string()
    } else if lower.contains("full") || lower.contains("max participants") {
        "This room is full right now.".to_string()
    } else if lower.contains("max rooms")
        || lower.contains("too many rooms")
        || lower.contains("too many watch together rooms")
        || lower.contains("maximum number of active")
        || lower.contains("already host")
        || lower.contains("room limit")
    {
        "Too many rooms are open right now. Join an active room or try again in a bit.".to_string()
    } else if lower.contains("invalid") && (lower.contains("media") || lower.contains("item")) {
        "This video can't be shared in a room.".to_string()
    } else if lower.contains("not found")
        || lower.contains("does not exist")
        || lower.contains("no longer")
        || lower.contains("expired")
    {
        "We couldn't find that room. Check the code or start a new one.".to_string()
    } else if lower.contains("only the host")
        || lower.contains("only the room host")
        || lower.contains("host only")
    {
        "Only the host can control playback right now.".to_string()
    } else if lower.contains("payload")
        || lower.contains("frame")
        || lower.contains("too large")
        || lower.contains("json")
        || lower.contains("decode")
        || lower.contains("malformed")
        || lower.contains("parse")
    {
        "Something went wrong keeping this room in sync. Leave and rejoin to fix it.".to_string()
    } else if lower.contains("401") || lower.contains("unauthorized") || lower.contains("session") {
        "Your sign-in has expired. Refresh the page to sign back in.".to_string()
    } else if lower.contains("network") || lower.contains("fetch") || lower.contains("connect") {
        "Couldn't reach the server. Check your connection and try again.".to_string()
    } else if lower.contains("closed") || lower.contains("ended") || lower.contains("idle") {
        "This room has ended.".to_string()
    } else {
        "Something went wrong with Watch Together. Try again in a moment.".to_string()
    }
}

fn reconnect_backoff_ms(attempt: u32) -> u32 {
    match attempt {
        0 => 1_000,
        1 => 2_000,
        2 => 4_000,
        3 => 8_000,
        _ => 12_000,
    }
}

fn build_invite_url(item_id: &str, code: &str) -> String {
    let path = format!("/watch/{item_id}?sync={code}");
    web_sys::window()
        .and_then(|w| w.location().origin().ok())
        .filter(|origin| !origin.is_empty() && origin != "null")
        .map(|origin| format!("{origin}{path}"))
        .unwrap_or(path)
}

fn resolve_item_title(controller: PlayerController, item_id: &str) -> Option<String> {
    controller.item.try_with_untracked(|opt| {
        let resp = opt.as_ref()?;
        if resp.item.id == item_id {
            return Some(resp.item.title.clone());
        }
        if let Some(next) = resp.next.as_ref().filter(|e| e.id == item_id) {
            return Some(next.title.clone());
        }
        if let Some(prev) = resp.previous.as_ref().filter(|e| e.id == item_id) {
            return Some(prev.title.clone());
        }
        resp.episodes
            .iter()
            .find(|e| e.id == item_id)
            .map(|e| e.title.clone())
    })?
}

fn apply_remote_room_state(
    controller: PlayerController,
    engine: &Rc<RefCell<SyncEngineState>>,
    room: &SyncPlayRoomState,
    force_seek: bool,
) {
    let now_ms = js_sys::Date::now();
    let target_secs = {
        let mut eng = engine.borrow_mut();
        if !force_seek
            && eng
                .last_applied
                .as_ref()
                .is_some_and(|prev| prev.revision > room.revision)
        {
            return;
        }
        let target = projected_remote_secs(room, now_ms, eng.clock_offset_ms);
        eng.arm_remote_guard(now_ms);
        eng.last_applied = Some(AppliedRemoteSnapshot {
            revision: room.revision,
            item_id: room.item_id.clone(),
            is_paused: room.is_paused,
            playback_rate: room.playback_rate,
        });
        eng.last_pos_sample = Some((now_ms, target));
        target
    };

    let current_item_id = controller
        .requested_item_id
        .try_get_untracked()
        .flatten()
        .or_else(|| {
            controller
                .item
                .try_with_untracked(|opt| opt.as_ref().map(|i| i.item.id.clone()))
                .flatten()
        });

    if current_item_id.as_deref() != Some(room.item_id.as_str()) && is_safe_media_id(&room.item_id)
    {
        engine.borrow_mut().pending_switch_room = Some(room.clone());
        controller.play_item(&room.item_id, Some(StartAt::Seconds(target_secs)));
        return;
    }

    let status = controller.status.try_get_untracked().unwrap_or_default();
    if matches!(
        status,
        PlayerStatus::Idle
            | PlayerStatus::LoadingItem
            | PlayerStatus::Negotiating
            | PlayerStatus::Loading
    ) {
        engine.borrow_mut().pending_switch_room = Some(room.clone());
        return;
    }

    if status == PlayerStatus::AwaitingStart {
        if !room.is_paused {
            // Keep `pending_switch_room` armed so playback_rate & final position settle once Playing.
            engine.borrow_mut().pending_switch_room = Some(room.clone());
            // Never programmatically restart when the browser blocked autoplay — wait for user click.
            if controller.autoplay_blocked.try_get_untracked() != Some(true) {
                controller.start(StartAt::Seconds(target_secs));
            }
        } else {
            engine.borrow_mut().pending_switch_room = None;
        }
        return;
    }

    engine.borrow_mut().pending_switch_room = None;

    let desired_rate = clamp_syncplay_rate(room.playback_rate);
    let current_rate = controller.playback_rate.try_get_untracked().unwrap_or(1.0);
    if (current_rate - desired_rate).abs() > 0.01 {
        controller.set_playback_rate(desired_rate);
    }

    if room.is_paused {
        if matches!(status, PlayerStatus::Playing | PlayerStatus::Buffering) {
            controller.pause();
        }
    } else if matches!(status, PlayerStatus::Paused | PlayerStatus::Ended) {
        controller.play();
    }

    let is_live = controller.is_live.try_get_untracked().unwrap_or(false);
    if !is_live
        && matches!(
            status,
            PlayerStatus::Playing | PlayerStatus::Paused | PlayerStatus::Buffering
        )
    {
        let local_pos = controller.position_secs.try_get_untracked().unwrap_or(0.0);
        let drift = (local_pos - target_secs).abs();
        if force_seek || drift > DRIFT_THRESHOLD_SECS {
            {
                let mut eng = engine.borrow_mut();
                eng.arm_pending_remote_seek(&room.item_id, now_ms, target_secs);
                eng.last_pos_sample = Some((now_ms, target_secs));
            }
            controller.seek_to(target_secs);
        }
    }
}

fn clear_room_signals(signals: SyncPlayClientSignals, engine: &Rc<RefCell<SyncEngineState>>) {
    engine.borrow_mut().reset_for_room();
    let _ = signals.room.try_set(None);
    let _ = signals.phase.try_set(ConnectionPhase::Disconnected);
    let _ = signals.activity.try_set(None);
    let _ = signals.handle.room_code.try_set(None);
    let _ = signals.handle.participant_count.try_set(0);
    let _ = signals.handle.connected.try_set(false);
}

fn start_room_timers(
    ws_state: Rc<RefCell<SyncPlayWsState>>,
    engine: Rc<RefCell<SyncEngineState>>,
    controller: PlayerController,
    signals: SyncPlayClientSignals,
    generation: u64,
) {
    let ws_for_ping = AssertUnwindSafe(Rc::clone(&ws_state));
    let ping_interval = Interval::new(PING_INTERVAL_MS, move || {
        let _ = &ws_for_ping;
        let guard = ws_for_ping.0.borrow();
        if guard.generation != generation {
            return;
        }
        let client_ms = js_sys::Date::now().round() as i64;
        let _ = guard.send(&SyncPlayClientMessage::Ping { client_ms });
    });

    let ws_for_drift = AssertUnwindSafe(Rc::clone(&ws_state));
    let eng_for_drift = AssertUnwindSafe(Rc::clone(&engine));
    let drift_interval = Interval::new(DRIFT_CHECK_INTERVAL_MS, move || {
        let _ = (&ws_for_drift, &eng_for_drift);
        if ws_for_drift.0.borrow().generation != generation {
            return;
        }
        let Some(room) = signals.room.try_get_untracked().flatten() else {
            return;
        };
        if room.is_paused {
            return;
        }
        if controller.is_live.try_get_untracked().unwrap_or(false)
            || controller.seeking.try_get_untracked().unwrap_or(false)
            || controller.status.try_get_untracked() != Some(PlayerStatus::Playing)
        {
            return;
        }
        let current_item = controller.requested_item_id.try_get_untracked().flatten();
        if current_item.as_deref() != Some(room.item_id.as_str()) {
            return;
        }
        let now_ms = js_sys::Date::now();
        let target_secs = {
            let eng = eng_for_drift.0.borrow();
            if eng.in_remote_guard(now_ms) {
                return;
            }
            projected_remote_secs(&room, now_ms, eng.clock_offset_ms)
        };
        let desired_rate = clamp_syncplay_rate(room.playback_rate);
        let current_rate = controller.playback_rate.try_get_untracked().unwrap_or(1.0);
        if (current_rate - desired_rate).abs() > 0.01 {
            eng_for_drift.0.borrow_mut().arm_remote_guard(now_ms);
            controller.set_playback_rate(desired_rate);
        }
        let local_pos = controller.position_secs.try_get_untracked().unwrap_or(0.0);
        if (local_pos - target_secs).abs() > DRIFT_THRESHOLD_SECS {
            {
                let mut eng = eng_for_drift.0.borrow_mut();
                eng.arm_remote_guard(now_ms);
                eng.arm_pending_remote_seek(&room.item_id, now_ms, target_secs);
                eng.last_pos_sample = Some((now_ms, target_secs));
            }
            controller.seek_to(target_secs);
        }
    });

    let mut guard = ws_state.borrow_mut();
    if guard.generation == generation {
        guard.ping_interval = Some(ping_interval);
        guard.drift_interval = Some(drift_interval);
    }
}

#[allow(clippy::too_many_arguments)]
fn schedule_reconnect(
    ws_state: Rc<RefCell<SyncPlayWsState>>,
    engine: Rc<RefCell<SyncEngineState>>,
    controller: PlayerController,
    signals: SyncPlayClientSignals,
    ctx: crate::AppContext,
    code: String,
    generation: u64,
    attempt: u32,
) {
    if attempt >= MAX_RECONNECT_ATTEMPTS {
        ws_state.borrow_mut().disconnect_all();
        clear_room_signals(signals, &engine);
        let _ = signals.error.try_set(Some(
            "You lost connection to the room. Rejoin when you're back online.".to_string(),
        ));
        return;
    }

    let _ = signals.phase.try_set(ConnectionPhase::Reconnecting);
    let _ = signals.handle.connected.try_set(false);
    let delay = reconnect_backoff_ms(attempt);

    let ws_ref = AssertUnwindSafe(Rc::clone(&ws_state));
    let eng_ref = AssertUnwindSafe(Rc::clone(&engine));
    let code_retry = code.clone();
    let timer = Timeout::new(delay, move || {
        let _ = (&ws_ref, &eng_ref);
        let still_valid = {
            let guard = ws_ref.0.borrow();
            guard.generation == generation
                && guard.target_code.as_deref() == Some(code_retry.as_str())
        };
        if !still_valid {
            return;
        }
        connect_room_ws_inner(
            Rc::clone(&ws_ref.0),
            Rc::clone(&eng_ref.0),
            controller,
            signals,
            ctx,
            code_retry,
            generation,
            attempt + 1,
        );
    });

    let mut guard = ws_state.borrow_mut();
    if guard.generation == generation {
        guard.reconnect_timeout = Some(timer);
    }
}

fn connect_room_ws(
    ws_state: Rc<RefCell<SyncPlayWsState>>,
    engine: Rc<RefCell<SyncEngineState>>,
    controller: PlayerController,
    signals: SyncPlayClientSignals,
    ctx: crate::AppContext,
    code: String,
    from_auto_join: bool,
) {
    let generation = {
        let mut guard = ws_state.borrow_mut();
        guard.disconnect_all();
        guard.target_code = Some(code.clone());
        guard.from_auto_join = from_auto_join;
        guard.generation
    };
    engine.borrow_mut().reset_for_room();
    let _ = signals.error.try_set(None);
    let _ = signals.phase.try_set(ConnectionPhase::Connecting);
    let _ = signals.handle.room_code.try_set(Some(code.clone()));
    let _ = signals.handle.connected.try_set(false);

    connect_room_ws_inner(
        ws_state, engine, controller, signals, ctx, code, generation, 0,
    );
}

#[allow(clippy::too_many_arguments)]
fn connect_room_ws_inner(
    ws_state: Rc<RefCell<SyncPlayWsState>>,
    engine: Rc<RefCell<SyncEngineState>>,
    controller: PlayerController,
    signals: SyncPlayClientSignals,
    ctx: crate::AppContext,
    code: String,
    generation: u64,
    attempt: u32,
) {
    if ctx.session.try_get_untracked().flatten().is_none() {
        ws_state.borrow_mut().disconnect_all();
        clear_room_signals(signals, &engine);
        return;
    }

    let Some(url) = ws_endpoint(&format!("/api/hub/syncplay/rooms/{code}/ws")) else {
        ws_state.borrow_mut().disconnect_all();
        clear_room_signals(signals, &engine);
        let _ = signals.error.try_set(Some(
            "We couldn't connect to Watch Together. Refresh the page and try again.".to_string(),
        ));
        return;
    };

    let Ok(ws) = WebSocket::new(&url) else {
        schedule_reconnect(
            ws_state, engine, controller, signals, ctx, code, generation, attempt,
        );
        return;
    };

    let ws_open = Rc::clone(&ws_state);
    let eng_open = Rc::clone(&engine);
    let onopen = Closure::<dyn FnMut()>::new(move || {
        {
            let mut guard = ws_open.borrow_mut();
            if guard.generation != generation {
                return;
            }
            guard.reconnect_attempt = 0;
            let client_ms = js_sys::Date::now().round() as i64;
            let _ = guard.send(&SyncPlayClientMessage::Ping { client_ms });
        }
        let _ = signals.phase.try_set(ConnectionPhase::Connected);
        let _ = signals.handle.connected.try_set(true);
        let _ = signals.error.try_set(None);
        start_room_timers(
            Rc::clone(&ws_open),
            Rc::clone(&eng_open),
            controller,
            signals,
            generation,
        );
    });

    let ws_msg = Rc::clone(&ws_state);
    let eng_msg = Rc::clone(&engine);
    let onmessage = Closure::<dyn FnMut(MessageEvent)>::new(move |ev: MessageEvent| {
        if ws_msg.borrow().generation != generation {
            return;
        }
        let Some(text) = ev.data().as_string() else {
            return;
        };
        let Ok(parsed) = serde_json::from_str::<SyncPlayServerMessage>(&text) else {
            return;
        };

        match parsed {
            SyncPlayServerMessage::State {
                room,
                server_now_ms,
                action_summary,
                ..
            } => {
                let first_state = {
                    let mut guard = ws_msg.borrow_mut();
                    let was_first = !guard.has_received_state;
                    guard.has_received_state = true;
                    was_first
                };
                eng_msg
                    .borrow_mut()
                    .seed_offset_from_state(server_now_ms, js_sys::Date::now());

                let count = room.participants.len();
                let _ = signals.handle.room_code.try_set(Some(room.code.clone()));
                let _ = signals.handle.participant_count.try_set(count);
                let _ = signals.handle.connected.try_set(true);
                let _ = signals.phase.try_set(ConnectionPhase::Connected);
                if let Some(summary) = action_summary {
                    let _ = signals.activity.try_set(Some(summary));
                }
                let _ = signals.room.try_set(Some(room.clone()));
                apply_remote_room_state(controller, &eng_msg, &room, first_state);
            }
            SyncPlayServerMessage::Pong {
                client_ms,
                server_ms,
            } => {
                eng_msg
                    .borrow_mut()
                    .record_pong(client_ms, server_ms, js_sys::Date::now());
            }
            SyncPlayServerMessage::Error { message } => {
                let _ = signals
                    .error
                    .try_set(Some(friendly_syncplay_error(&message)));
            }
            SyncPlayServerMessage::RoomClosed { reason, .. } => {
                ws_msg.borrow_mut().disconnect_all_deferred();
                clear_room_signals(signals, &eng_msg);
                let _ = signals
                    .error
                    .try_set(Some(friendly_syncplay_error(&reason)));
            }
        }
    });

    let onerror = Closure::<dyn FnMut(ErrorEvent)>::new(move |_ev: ErrorEvent| {
        // Browsers always transition errored WebSockets into `onclose`.
    });

    let ws_close = Rc::clone(&ws_state);
    let eng_close = Rc::clone(&engine);
    let code_close = code.clone();
    let onclose = Closure::<dyn FnMut(CloseEvent)>::new(move |ev: CloseEvent| {
        let (should_handle, had_state, from_auto, next_attempt) = {
            let mut guard = ws_close.borrow_mut();
            if guard.generation != generation {
                (false, false, false, 0)
            } else {
                let had_state = guard.has_received_state;
                let from_auto = guard.from_auto_join;
                let cur = guard.reconnect_attempt;
                guard.reconnect_attempt = cur.saturating_add(1);
                guard.detach_socket_deferred();
                (true, had_state, from_auto, cur)
            }
        };
        if !should_handle {
            return;
        }

        let close_code = ev.code();
        if close_code == WS_CLOSE_SESSION_REVOKED_CODE {
            ws_close.borrow_mut().disconnect_all_deferred();
            clear_room_signals(signals, &eng_close);
            ctx.refresh_session();
            return;
        }
        if close_code == WS_CLOSE_LEFT_ROOM_CODE {
            ws_close.borrow_mut().disconnect_all_deferred();
            clear_room_signals(signals, &eng_close);
            return;
        }
        if close_code == WS_CLOSE_ROOM_CLOSED_CODE {
            ws_close.borrow_mut().disconnect_all_deferred();
            clear_room_signals(signals, &eng_close);
            if signals
                .error
                .try_with_untracked(Option::is_none)
                .unwrap_or(true)
            {
                let _ = signals
                    .error
                    .try_set(Some("This room has ended.".to_string()));
            }
            if from_auto {
                let _ = signals.handle.panel_open.try_set(true);
            }
            return;
        }

        if !had_state {
            ws_close.borrow_mut().disconnect_all_deferred();
            clear_room_signals(signals, &eng_close);
            if signals
                .error
                .try_with_untracked(Option::is_none)
                .unwrap_or(true)
            {
                let _ = signals.error.try_set(Some(format!(
                    "Couldn't join room {code_close}. Check the code or pick an active room."
                )));
            }
            if from_auto {
                let _ = signals.handle.panel_open.try_set(true);
            }
            return;
        }

        schedule_reconnect(
            Rc::clone(&ws_close),
            Rc::clone(&eng_close),
            controller,
            signals,
            ctx,
            code_close.clone(),
            generation,
            next_attempt,
        );
    });

    ws.set_onopen(Some(onopen.as_ref().unchecked_ref()));
    ws.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));
    ws.set_onerror(Some(onerror.as_ref().unchecked_ref()));
    ws.set_onclose(Some(onclose.as_ref().unchecked_ref()));

    let mut guard = ws_state.borrow_mut();
    if guard.generation != generation {
        ws.set_onopen(None);
        ws.set_onmessage(None);
        ws.set_onerror(None);
        ws.set_onclose(None);
        let _ = ws.close();
        return;
    }
    guard.detach_socket();
    guard.socket = Some(ws);
    guard.closures = Some(SyncPlayWsClosures {
        _onopen: onopen,
        _onmessage: onmessage,
        _onerror: onerror,
        _onclose: onclose,
    });
}

#[component]
pub fn SyncPlayTopButton() -> impl IntoView {
    let handle = use_context::<SyncPlayUiHandle>()?;

    let is_open = move || handle.panel_open.get();
    let room_code = move || handle.room_code.get();
    let count = move || handle.participant_count.get();

    let aria_label = move || match room_code() {
        Some(code) => {
            let n = count();
            if n > 0 {
                format!("Watch Together, room {code}, {n} watching")
            } else {
                format!("Watch Together, room {code}")
            }
        }
        None => "Watch Together".to_string(),
    };

    Some(view! {
        <button
            id="mhp-btn-syncplay"
            type="button"
            class=move || {
                if is_open() {
                    "mh-player-bar-btn mh-player-bar-btn--active"
                } else if room_code().is_some() {
                    "mh-player-bar-btn mh-syncplay-btn--joined"
                } else {
                    "mh-player-bar-btn"
                }
            }
            aria-label=aria_label
            aria-expanded=move || is_open().to_string()
            aria-controls=move || is_open().then_some("mh-syncplay-panel")
            title=aria_label
            on:click=move |_| {
                handle.panel_open.update(|open| *open = !*open);
            }
        >
            <Icon name=IconName::Users />
            <span class="mh-player-btn-text">"Watch Together"</span>
            {move || {
                let n = count();
                (room_code().is_some() && n > 0).then(|| view! {
                    <span class="mh-syncplay-btn-badge" aria-hidden="true">{n}</span>
                })
            }}
        </button>
    })
}

#[component]
pub fn SyncPlayBar(controller: PlayerController) -> impl IntoView {
    let ctx = crate::app();
    let handle = use_context::<SyncPlayUiHandle>().unwrap_or_default();

    let room = RwSignal::new(Option::<SyncPlayRoomState>::None);
    let phase = RwSignal::new(ConnectionPhase::Disconnected);
    let activity = RwSignal::new(Option::<String>::None);
    let error = RwSignal::new(Option::<String>::None);
    let active_rooms = RwSignal::new(Vec::<SyncPlayRoomSummary>::new());
    let rooms_loading = RwSignal::new(false);
    let creating = RwSignal::new(false);
    let leaving = RwSignal::new(false);
    let create_shared = RwSignal::new(false);
    let join_code_input = RwSignal::new(String::new());
    let copied = RwSignal::new(false);

    let signals = SyncPlayClientSignals {
        handle,
        room,
        phase,
        activity,
        error,
    };

    let ws_state = StoredValue::new_local(Rc::new(RefCell::new(SyncPlayWsState::default())));
    let engine = StoredValue::new_local(Rc::new(RefCell::new(SyncEngineState::default())));
    let rooms_canceler = StoredValue::new_local(RequestCanceler::new());
    let focus_timer = StoredValue::new_local(Option::<Timeout>::None);
    let copied_timer = StoredValue::new_local(Option::<Timeout>::None);
    let last_auto_code = StoredValue::new_local(Option::<String>::None);
    let panel_ref = NodeRef::<leptos::html::Div>::new();

    on_cleanup(move || {
        let _ = rooms_canceler.try_with_value(RequestCanceler::abort);
        let _ = focus_timer.try_update_value(|slot| slot.take());
        let _ = copied_timer.try_update_value(|slot| slot.take());
        let _ = ws_state.try_with_value(|ws| ws.borrow_mut().disconnect_all());
        let _ = engine.try_with_value(|eng| eng.borrow_mut().reset_for_room());
        let _ = handle.room_code.try_set(None);
        let _ = handle.participant_count.try_set(0);
        let _ = handle.connected.try_set(false);
        let _ = handle.panel_open.try_set(false);
    });

    let fetch_rooms = move || {
        let Some(canceler) = rooms_canceler.try_with_value(Clone::clone) else {
            return;
        };
        let _ = rooms_loading.try_set(true);
        spawn_local(async move {
            let outcome =
                get_json_cancellable::<SyncPlayRoomsResponse>("/api/hub/syncplay/rooms", &canceler)
                    .await;
            if let Some(res) = outcome {
                let _ = rooms_loading.try_set(false);
                match res {
                    Ok(resp) => {
                        let _ = active_rooms.try_set(resp.rooms);
                    }
                    Err(err) => {
                        let _ = error.try_set(Some(friendly_syncplay_error(&err.message)));
                    }
                }
            }
        });
    };

    let start_join = move |code: String, from_auto_join: bool| {
        let (Some(ws_rc), Some(eng_rc)) = (
            ws_state.try_with_value(Rc::clone),
            engine.try_with_value(Rc::clone),
        ) else {
            return;
        };
        connect_room_ws(
            ws_rc,
            eng_rc,
            controller,
            signals,
            ctx,
            code,
            from_auto_join,
        );
    };

    let close_panel_restore_focus = move || {
        let _ = handle.panel_open.try_set(false);
        focus_by_id("mhp-btn-syncplay");
    };

    // Auto-join `/watch/{id}?sync={code}` links cleanly once per unique code.
    Effect::new(move |_| {
        let path = ctx.path.get();
        let has_session = ctx.session.with(Option::is_some);
        if !has_session {
            return;
        }
        let Some(code) = extract_sync_code_from_path(&path) else {
            return;
        };
        let already_tried = last_auto_code
            .try_with_value(|slot| slot.as_deref() == Some(code.as_str()))
            .unwrap_or(false);
        let already_in_room = handle
            .room_code
            .try_with_untracked(|slot| slot.as_deref() == Some(code.as_str()))
            .unwrap_or(false);
        if already_tried || already_in_room {
            return;
        }
        let _ = last_auto_code.try_set_value(Some(code.clone()));
        start_join(code, true);
    });

    // When the panel opens, refresh active rooms (when not in a room) and move focus inside.
    Effect::new(move |_| {
        if handle.panel_open.get() {
            if room.try_with_untracked(Option::is_none).unwrap_or(true) {
                fetch_rooms();
            }
            let timer = Timeout::new(0, move || {
                if let Some(el) = panel_ref.try_get_untracked().flatten() {
                    let elem: &web_sys::Element = el.as_ref();
                    let mut focusables = Vec::new();
                    collect_focusables(elem, &mut focusables);
                    if let Some(first) = focusables.first() {
                        let _ = first.focus();
                    } else {
                        let _ = el.focus();
                    }
                }
            });
            let _ = focus_timer.try_set_value(Some(timer));
        } else {
            let _ = focus_timer.try_update_value(|slot| slot.take());
        }
    });

    // Disconnect gracefully if the user signs out while watching.
    Effect::new(move |_| {
        if ctx.session.with(Option::is_none) {
            let _ = ws_state.try_with_value(|ws| ws.borrow_mut().disconnect_all());
            if let Some(eng) = engine.try_with_value(Rc::clone) {
                clear_room_signals(signals, &eng);
            }
        }
    });

    let my_user_id = move || {
        ctx.session
            .try_with_untracked(|s| s.as_ref().map(|sess| sess.user.id.clone()))
            .flatten()
    };

    let can_control_room = move |r: &SyncPlayRoomState| -> bool {
        if r.shared_controls {
            return true;
        }
        my_user_id().as_deref() == Some(r.host_user_id.as_str())
    };

    let send_ws_msg = move |msg: SyncPlayClientMessage| {
        let _ = ws_state.try_with_value(|ws| {
            let _ = ws.borrow().send(&msg);
        });
    };

    // Observe local Play/Pause/Buffering transitions and pending item-switch settlement.
    Effect::new(move |prev_status: Option<PlayerStatus>| {
        let status = controller.status.get();
        let Some(eng_rc) = engine.try_with_value(Rc::clone) else {
            return status;
        };

        // Finish applying any pending remote state once a switched item becomes ready.
        // Only auto-start from `AwaitingStart` on the initial load transition when autoplay
        // is not blocked; otherwise keep `pending_switch_room` until playback reaches
        // Playing/Paused/Buffering so blocked autoplay never loops.
        let ready_for_pending = matches!(
            status,
            PlayerStatus::Playing | PlayerStatus::Paused | PlayerStatus::Buffering
        ) || (status == PlayerStatus::AwaitingStart
            && prev_status == Some(PlayerStatus::LoadingItem)
            && controller.autoplay_blocked.try_get_untracked() != Some(true));
        if ready_for_pending {
            let pending = eng_rc.borrow_mut().pending_switch_room.take();
            if let Some(pending_room) = pending {
                apply_remote_room_state(controller, &eng_rc, &pending_room, true);
                return status;
            }
        }

        let Some(current_room) = room.try_get_untracked().flatten() else {
            return status;
        };
        if phase.try_get_untracked() != Some(ConnectionPhase::Connected) {
            return status;
        }

        // Report buffering state changes for every participant (host and guests).
        let is_buffering = status == PlayerStatus::Buffering;
        let buffering_changed = {
            let mut eng = eng_rc.borrow_mut();
            if eng.last_buffering_sent != Some(is_buffering) {
                eng.last_buffering_sent = Some(is_buffering);
                true
            } else {
                false
            }
        };
        if buffering_changed && prev_status.is_some() {
            send_ws_msg(SyncPlayClientMessage::SetBuffering { is_buffering });
        }

        if !can_control_room(&current_room) {
            return status;
        }

        let now_ms = js_sys::Date::now();
        if eng_rc.borrow().in_remote_guard(now_ms) {
            return status;
        }

        let pos_secs = controller.position_secs.try_get_untracked().unwrap_or(0.0);
        let pos_ticks = secs_to_ticks(pos_secs);

        match (prev_status, status) {
            (Some(prev), PlayerStatus::Playing)
                if prev != PlayerStatus::Playing
                    && current_room.is_paused
                    && !eng_rc
                        .borrow()
                        .matches_last_applied_pause(&current_room.item_id, false) =>
            {
                send_ws_msg(SyncPlayClientMessage::Play {
                    position_ticks: pos_ticks,
                });
            }
            (Some(PlayerStatus::Playing | PlayerStatus::Buffering), PlayerStatus::Paused)
                if !current_room.is_paused
                    && !eng_rc
                        .borrow()
                        .matches_last_applied_pause(&current_room.item_id, true) =>
            {
                send_ws_msg(SyncPlayClientMessage::Pause {
                    position_ticks: pos_ticks,
                });
            }
            _ => {}
        }

        status
    });

    // Observe local playback speed changes.
    Effect::new(move |prev_rate: Option<f64>| {
        let rate = clamp_syncplay_rate(controller.playback_rate.get());
        if prev_rate.is_none_or(|p| (p - rate).abs() <= 0.01) {
            return rate;
        }
        let Some(current_room) = room.try_get_untracked().flatten() else {
            return rate;
        };
        if phase.try_get_untracked() != Some(ConnectionPhase::Connected)
            || !can_control_room(&current_room)
        {
            return rate;
        }
        let Some(eng_rc) = engine.try_with_value(Rc::clone) else {
            return rate;
        };
        if eng_rc.borrow().in_remote_guard(js_sys::Date::now())
            || eng_rc
                .borrow()
                .matches_last_applied_rate(&current_room.item_id, rate)
        {
            return rate;
        }
        if (current_room.playback_rate - rate).abs() > 0.01 {
            let pos = controller.position_secs.try_get_untracked().unwrap_or(0.0);
            send_ws_msg(SyncPlayClientMessage::SetRate {
                playback_rate: rate,
                position_ticks: secs_to_ticks(pos),
            });
        }
        rate
    });

    // Observe local item switches (episodes / channels / Up Next).
    Effect::new(move |prev_id: Option<Option<String>>| {
        let next_id = controller.requested_item_id.get();
        if prev_id.is_none() || prev_id.as_ref() == Some(&next_id) {
            return next_id;
        }
        let Some(new_id) = next_id.clone() else {
            return next_id;
        };
        let Some(current_room) = room.try_get_untracked().flatten() else {
            return next_id;
        };
        if phase.try_get_untracked() != Some(ConnectionPhase::Connected)
            || !can_control_room(&current_room)
            || current_room.item_id == new_id
            || !is_safe_media_id(&new_id)
        {
            return next_id;
        }
        let Some(eng_rc) = engine.try_with_value(Rc::clone) else {
            return next_id;
        };
        if eng_rc.borrow().in_remote_guard(js_sys::Date::now()) {
            return next_id;
        }
        let item_title = resolve_item_title(controller, &new_id);
        send_ws_msg(SyncPlayClientMessage::SwitchItem {
            item_id: new_id,
            item_title,
            position_ticks: 0,
        });
        next_id
    });

    // Observe local seeks via both `seeking` completion and discontinuous `position_secs` jumps.
    Effect::new(move |was_seeking: Option<bool>| {
        let seeking = controller.seeking.get();
        let pos = controller.position_secs.get();
        let Some(eng_rc) = engine.try_with_value(Rc::clone) else {
            return seeking;
        };
        let now_ms = js_sys::Date::now();
        let Some(current_room) = room.try_get_untracked().flatten() else {
            eng_rc.borrow_mut().last_pos_sample = Some((now_ms, pos));
            return seeking;
        };
        let current_item = controller.requested_item_id.try_get_untracked().flatten();
        if phase.try_get_untracked() != Some(ConnectionPhase::Connected)
            || controller.is_live.try_get_untracked().unwrap_or(false)
            || current_item.as_deref() != Some(current_room.item_id.as_str())
        {
            eng_rc.borrow_mut().last_pos_sample = Some((now_ms, pos));
            return seeking;
        }

        let seek_finished = was_seeking == Some(true) && !seeking;
        let is_playing = controller.status.try_get_untracked() == Some(PlayerStatus::Playing);
        let rate = controller.playback_rate.try_get_untracked().unwrap_or(1.0);

        let jumped = {
            let mut eng = eng_rc.borrow_mut();
            let did_jump = if let Some((prev_ms, prev_pos)) = eng.last_pos_sample {
                let elapsed_secs = ((now_ms - prev_ms) / 1000.0).max(0.0);
                let expected = if is_playing {
                    prev_pos + elapsed_secs * rate
                } else {
                    prev_pos
                };
                (pos - expected).abs() > LOCAL_SEEK_JUMP_SECS
            } else {
                false
            };
            eng.last_pos_sample = Some((now_ms, pos));
            did_jump
        };

        if (seek_finished || jumped) && !seeking && can_control_room(&current_room) {
            let should_send = {
                let mut eng = eng_rc.borrow_mut();
                if eng.in_remote_guard(now_ms)
                    || now_ms - eng.last_seek_sent_ms < OUTGOING_SEEK_THROTTLE_MS
                    || eng.consume_pending_remote_seek(&current_room.item_id, now_ms, pos)
                {
                    false
                } else {
                    let remote_pos =
                        projected_remote_secs(&current_room, now_ms, eng.clock_offset_ms);
                    if (pos - remote_pos).abs() <= REMOTE_MATCH_TOLERANCE_SECS {
                        false
                    } else {
                        eng.last_seek_sent_ms = now_ms;
                        true
                    }
                }
            };
            if should_send {
                send_ws_msg(SyncPlayClientMessage::Seek {
                    position_ticks: secs_to_ticks(pos),
                });
            }
        }

        seeking
    });

    let on_create_room = move |_| {
        if creating.try_get_untracked().unwrap_or(false) {
            return;
        }
        let item_id = controller
            .requested_item_id
            .try_get_untracked()
            .flatten()
            .or_else(|| {
                controller
                    .item
                    .try_with_untracked(|opt| opt.as_ref().map(|i| i.item.id.clone()))
                    .flatten()
            });
        let Some(item_id) = item_id.filter(|id| is_safe_media_id(id)) else {
            let _ = error.try_set(Some(
                "Start playing something first, then invite people.".to_string(),
            ));
            return;
        };
        let item_title = resolve_item_title(controller, &item_id);
        let position_ticks =
            secs_to_ticks(controller.position_secs.try_get_untracked().unwrap_or(0.0));
        let is_paused = !matches!(
            controller.status.try_get_untracked(),
            Some(PlayerStatus::Playing | PlayerStatus::Buffering)
        );
        let shared_controls = create_shared.try_get_untracked().unwrap_or(false);

        let _ = creating.try_set(true);
        let _ = error.try_set(None);
        spawn_local(async move {
            let req = CreateSyncPlayRoomRequest {
                item_id,
                item_title,
                shared_controls,
                position_ticks,
                is_paused,
            };
            let res = api_post::<_, SyncPlayRoomState>("/api/hub/syncplay/rooms", &req).await;
            let _ = creating.try_set(false);
            match res {
                Ok(created) => {
                    let code = created.code.clone();
                    if room.try_set(Some(created.clone())).is_none() {
                        let _ = handle.room_code.try_set(Some(code.clone()));
                        let _ = handle.participant_count.try_set(created.participants.len());
                        start_join(code.clone(), false);
                        ctx.show_toast("ok", format!("Watch Together room {code} started."));
                    }
                }
                Err(err) => {
                    let _ = error.try_set(Some(friendly_syncplay_error(&err.message)));
                }
            }
        });
    };

    let on_join_submit = move |ev: SubmitEvent| {
        ev.prevent_default();
        let raw = join_code_input.try_get_untracked().unwrap_or_default();
        let Some(code) = normalize_syncplay_code(&raw) else {
            let _ = error.try_set(Some(
                "That code doesn't look right. Room codes are 6 letters and numbers, like K7M2XP."
                    .to_string(),
            ));
            return;
        };
        let _ = join_code_input.try_set(String::new());
        start_join(code, false);
    };

    let on_leave_room = move |_| {
        if leaving.try_get_untracked().unwrap_or(false) {
            return;
        }
        let Some(code) = handle.room_code.try_get_untracked().flatten() else {
            return;
        };
        let _ = leaving.try_set(true);
        let _ = ws_state.try_with_value(|ws| ws.borrow_mut().disconnect_all());
        if let Some(eng) = engine.try_with_value(Rc::clone) {
            clear_room_signals(signals, &eng);
        }
        let current_path = ctx.path.try_get_untracked().unwrap_or_default();
        let stripped = strip_sync_query_param(&current_path);
        if stripped != current_path {
            ctx.replace_path(&stripped);
        }
        spawn_local(async move {
            let res = api_post_empty::<LeaveSyncPlayRoomResponse>(&format!(
                "/api/hub/syncplay/rooms/{code}/leave"
            ))
            .await;
            let _ = leaving.try_set(false);
            fetch_rooms();
            let (tone, message) = left_room_message(&code, res.as_ref().err());
            ctx.show_toast(tone, message);
        });
    };

    let on_sync_now = move |_| {
        let Some(current_room) = room.try_get_untracked().flatten() else {
            return;
        };
        send_ws_msg(SyncPlayClientMessage::Ping {
            client_ms: js_sys::Date::now().round() as i64,
        });
        if let Some(eng_rc) = engine.try_with_value(Rc::clone) {
            apply_remote_room_state(controller, &eng_rc, &current_room, true);
        }
        ctx.show_toast("ok", "You're caught up.");
    };

    let on_toggle_shared = move |_| {
        let Some(current_room) = room.try_get_untracked().flatten() else {
            return;
        };
        if my_user_id().as_deref() != Some(current_room.host_user_id.as_str()) {
            return;
        }
        send_ws_msg(SyncPlayClientMessage::SetSharedControls {
            shared_controls: !current_room.shared_controls,
        });
    };

    let on_copy_invite = move |_| {
        let Some(current_room) = room.try_get_untracked().flatten() else {
            return;
        };
        let link = build_invite_url(&current_room.item_id, &current_room.code);
        spawn_local(async move {
            if copy_to_clipboard(&link).await {
                let _ = copied.try_set(true);
                let timer = Timeout::new(2_000, move || {
                    let _ = copied.try_set(false);
                });
                let _ = copied_timer.try_set_value(Some(timer));
                ctx.show_toast("ok", "Invite link copied.");
            } else {
                ctx.show_toast("warn", "Could not copy invite link.");
            }
        });
    };

    let on_panel_keydown = move |ev: KeyboardEvent| {
        ev.stop_propagation();
        if ev.is_composing() {
            return;
        }
        let key = ev.key();
        if key == "Escape" {
            ev.prevent_default();
            close_panel_restore_focus();
            return;
        }
        if key == "Tab" {
            if let Some(el) = panel_ref.try_get_untracked().flatten() {
                trap_tab_in_element(&ev, el.as_ref());
            }
        }
    };

    // Window-level Escape fallback so Escape always closes the panel even if focus moves outside.
    let escape_handle = window_event_listener(leptos::ev::keydown, move |ev: KeyboardEvent| {
        if ev.key() == "Escape"
            && !ev.is_composing()
            && handle.panel_open.try_get_untracked().unwrap_or(false)
        {
            ev.prevent_default();
            ev.stop_propagation();
            close_panel_restore_focus();
        }
    });
    on_cleanup(move || escape_handle.remove());

    let in_room = Memo::new(move |_| room.with(Option::is_some));
    let my_id_memo = Memo::new(move |_| {
        ctx.session
            .with(|s| s.as_ref().map(|sess| sess.user.id.clone()))
    });
    let is_host_memo = Memo::new(move |_| {
        let my_id = my_id_memo.get();
        room.with(|opt| {
            opt.as_ref()
                .is_some_and(|r| my_id.as_deref() == Some(r.host_user_id.as_str()))
        })
    });
    let shared_enabled_memo =
        Memo::new(move |_| room.with(|opt| opt.as_ref().is_some_and(|r| r.shared_controls)));
    let loaded_title_memo = Memo::new(move |_| {
        controller.item.with(|opt| {
            opt.as_ref()
                .map(|i| i.item.title.clone())
                .unwrap_or_else(|| "Current video".to_string())
        })
    });
    let has_loaded_item_memo = Memo::new(move |_| {
        controller.requested_item_id.with(Option::is_some) || controller.item.with(Option::is_some)
    });
    let is_connecting_memo = Memo::new(move |_| phase.get() == ConnectionPhase::Connecting);

    view! {
        <Show when=move || handle.panel_open.get()>
            <div
                class="mh-syncplay-layer"
                on:pointerdown=move |ev: PointerEvent| ev.stop_propagation()
                on:click=move |ev: MouseEvent| ev.stop_propagation()
                on:keydown=move |ev: KeyboardEvent| ev.stop_propagation()
            >
                <div
                    class="mh-syncplay-backdrop"
                    aria-hidden="true"
                    on:click=move |_| close_panel_restore_focus()
                ></div>
                <div
                    id="mh-syncplay-panel"
                    node_ref=panel_ref
                    class="mh-syncplay-panel"
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby="mh-syncplay-title"
                    tabindex="-1"
                    on:keydown=on_panel_keydown
                >
                    <div class="mh-syncplay-head">
                        <div class="mh-syncplay-head-title">
                            <Icon name=IconName::Users class="af-icon--sm" />
                            <h2 id="mh-syncplay-title" class="mh-syncplay-title">
                                "Watch Together"
                            </h2>
                            <Show when=move || in_room.get()>
                                {move || {
                                    let (label, tone) = match phase.get() {
                                        ConnectionPhase::Connected => ("Connected", "ok"),
                                        ConnectionPhase::Connecting => ("Joining…", "warn"),
                                        ConnectionPhase::Reconnecting => ("Reconnecting…", "warn"),
                                        ConnectionPhase::Disconnected => ("Disconnected", "bad"),
                                    };
                                    view! {
                                        <span class="mh-syncplay-pill" data-tone=tone>
                                            {label}
                                        </span>
                                    }
                                }}
                            </Show>
                        </div>
                        <div class="mh-syncplay-head-actions">
                            <Show when=move || !in_room.get()>
                                <button
                                    type="button"
                                    class="mh-syncplay-icon-btn"
                                    aria-label="Refresh rooms"
                                    title="Refresh rooms"
                                    disabled=move || rooms_loading.get()
                                    on:click=move |_| fetch_rooms()
                                >
                                    <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                </button>
                            </Show>
                            <button
                                type="button"
                                class="mh-syncplay-icon-btn"
                                aria-label="Close Watch Together"
                                title="Close"
                                on:click=move |_| close_panel_restore_focus()
                            >
                                <Icon name=IconName::X class="af-icon--sm" />
                            </button>
                        </div>
                    </div>

                    <div class="af-sr-only" role="status" aria-live="polite" aria-atomic="true">
                        {move || activity.get().unwrap_or_default()}
                    </div>

                    {move || error.get().map(|msg| view! {
                        <div class="mh-syncplay-alert" role="alert">
                            <Icon name=IconName::TriangleAlert class="af-icon--sm" />
                            <span>{msg}</span>
                        </div>
                    })}

                    <div class="mh-syncplay-body af-v2-scroll">
                        <Show
                            when=move || in_room.get()
                            fallback=move || {
                                view! {
                                    <div class="mh-syncplay-section">
                                        <h3 class="mh-syncplay-section-title">"Start a room"</h3>
                                        <p class="mh-syncplay-hint">
                                            {move || format!(
                                                "Invite your household to watch \"{}\" in sync.",
                                                loaded_title_memo.get()
                                            )}
                                        </p>
                                        <button
                                            type="button"
                                            role="switch"
                                            aria-labelledby="mh-syncplay-create-shared-label"
                                            aria-checked=move || create_shared.get().to_string()
                                            class=move || {
                                                if create_shared.get() {
                                                    "mh-syncplay-switch-row mh-syncplay-switch-row--on"
                                                } else {
                                                    "mh-syncplay-switch-row"
                                                }
                                            }
                                            on:click=move |_| create_shared.update(|v| *v = !*v)
                                        >
                                            <span class="mh-syncplay-switch-copy">
                                                <span id="mh-syncplay-create-shared-label" class="mh-syncplay-switch-title">
                                                    "Everyone can control playback"
                                                </span>
                                                <span class="mh-syncplay-switch-hint">
                                                    "Anyone in the room can play, pause, skip around, or pick what's next."
                                                </span>
                                            </span>
                                            <span class="mh-syncplay-switch-track" aria-hidden="true">
                                                <span class="mh-syncplay-switch-thumb"></span>
                                            </span>
                                        </button>
                                        <button
                                            type="button"
                                            class="mh-syncplay-btn mh-syncplay-btn--primary mh-syncplay-btn--full"
                                            disabled=move || {
                                                creating.get()
                                                    || !has_loaded_item_memo.get()
                                                    || is_connecting_memo.get()
                                            }
                                            on:click=on_create_room
                                        >
                                            <Icon name=IconName::Plus class="af-icon--sm" />
                                            <span>
                                                {move || if creating.get() {
                                                    "Starting…"
                                                } else {
                                                    "Start room"
                                                }}
                                            </span>
                                        </button>
                                    </div>

                                    <div class="mh-syncplay-section">
                                        <h3 class="mh-syncplay-section-title">"Join by code"</h3>
                                        <form class="mh-syncplay-join-form" on:submit=on_join_submit>
                                            <label class="af-sr-only" for="mh-syncplay-code-input">
                                                "6-character room code"
                                            </label>
                                            <input
                                                id="mh-syncplay-code-input"
                                                type="text"
                                                class="mh-syncplay-input"
                                                maxlength=SYNCPLAY_CODE_LEN as i64
                                                autocomplete="off"
                                                spellcheck="false"
                                                placeholder="Room code (e.g. K7M2XP)"
                                                prop:value=move || join_code_input.get()
                                                on:input=move |ev| {
                                                    let val = event_target_value(&ev)
                                                        .chars()
                                                        .filter(|c| c.is_ascii_alphanumeric())
                                                        .take(SYNCPLAY_CODE_LEN)
                                                        .collect::<String>()
                                                        .to_ascii_uppercase();
                                                    join_code_input.set(val);
                                                }
                                            />
                                            <button
                                                type="submit"
                                                class="mh-syncplay-btn mh-syncplay-btn--secondary"
                                                disabled=move || {
                                                    creating.get()
                                                        || is_connecting_memo.get()
                                                        || normalize_syncplay_code(&join_code_input.get()).is_none()
                                                }
                                            >
                                                {move || if is_connecting_memo.get() { "Joining…" } else { "Join" }}
                                            </button>
                                        </form>
                                    </div>

                                    <div class="mh-syncplay-section">
                                        <h3 class="mh-syncplay-section-title">"Rooms you can join"</h3>
                                        <Show
                                            when=move || !active_rooms.with(Vec::is_empty)
                                            fallback=move || view! {
                                                <p class="mh-syncplay-empty">
                                                    {move || if rooms_loading.get() {
                                                        "Checking rooms…"
                                                    } else {
                                                        "Nobody's watching together right now. Start a room and invite the family."
                                                    }}
                                                </p>
                                            }
                                        >
                                            <ul class="mh-syncplay-room-list">
                                                <For
                                                    each=move || active_rooms.get()
                                                    key=|summary| summary.code.clone()
                                                    children=move |summary| {
                                                        let code_for_meta = summary.code.clone();
                                                        let join_code = summary.code.clone();
                                                        let host = clean_display_name(&summary.host_name);
                                                        let initial_title = summary.item_title.clone();
                                                        let join_aria = format!("Join {initial_title} hosted by {host}");
                                                        view! {
                                                            <li class="mh-syncplay-room-item">
                                                                <div class="mh-syncplay-room-item-copy">
                                                                    <span class="mh-syncplay-room-item-title">
                                                                        {move || active_rooms.with(|list| {
                                                                            list.iter()
                                                                                .find(|x| x.code == code_for_meta)
                                                                                .map(|x| x.item_title.clone())
                                                                                .unwrap_or_else(|| initial_title.clone())
                                                                        })}
                                                                    </span>
                                                                    <span class="mh-syncplay-room-item-meta">
                                                                        {move || active_rooms.with(|list| {
                                                                            let cur = list
                                                                                .iter()
                                                                                .find(|x| x.code == summary.code)
                                                                                .unwrap_or(&summary);
                                                                            let h = clean_display_name(&cur.host_name);
                                                                            let state_word = if cur.is_paused { "Paused" } else { "Playing" };
                                                                            format!(
                                                                                "Host: {h} · {} watching · {state_word}",
                                                                                cur.participant_count
                                                                            )
                                                                        })}
                                                                    </span>
                                                                </div>
                                                                <button
                                                                    type="button"
                                                                    class="mh-syncplay-btn mh-syncplay-btn--secondary mh-syncplay-btn--sm"
                                                                    aria-label=join_aria
                                                                    disabled=move || creating.get() || is_connecting_memo.get()
                                                                    on:click=move |_| start_join(join_code.clone(), false)
                                                                >
                                                                    "Join"
                                                                </button>
                                                            </li>
                                                        }
                                                    }
                                                />
                                            </ul>
                                        </Show>
                                    </div>
                                }
                            }
                        >
                            <div class="mh-syncplay-room-card">
                                <div class="mh-syncplay-code-row">
                                    <div class="mh-syncplay-code-block">
                                        <span class="mh-syncplay-label">"Room code"</span>
                                        <span class="mh-syncplay-code">
                                            {move || room.with(|opt| opt.as_ref().map(|r| r.code.clone()).unwrap_or_default())}
                                        </span>
                                    </div>
                                    <button
                                        type="button"
                                        class="mh-syncplay-btn mh-syncplay-btn--secondary"
                                        on:click=on_copy_invite
                                    >
                                        {move || if copied.get() {
                                            view! {
                                                <Icon name=IconName::Check class="af-icon--sm" />
                                                <span>"Copied"</span>
                                            }.into_any()
                                        } else {
                                            view! {
                                                <Icon name=IconName::Copy class="af-icon--sm" />
                                                <span>"Copy invite"</span>
                                            }.into_any()
                                        }}
                                    </button>
                                </div>

                                <div class="mh-syncplay-now-meta">
                                    <span class="mh-syncplay-now-title">
                                        {move || room.with(|opt| opt.as_ref().map(|r| r.item_title.clone()).unwrap_or_default())}
                                    </span>
                                    <span class="mh-syncplay-now-state">
                                        {move || room.with(|opt| opt.as_ref().map(format_room_status_line).unwrap_or_default())}
                                    </span>
                                    {move || activity.get().map(|act| view! {
                                        <span class="mh-syncplay-activity" aria-hidden="true">{act}</span>
                                    })}
                                </div>
                            </div>

                            <div class="mh-syncplay-section">
                                <Show
                                    when=move || is_host_memo.get()
                                    fallback=move || view! {
                                        <div class="mh-syncplay-control-note">
                                            <Icon name=IconName::Info class="af-icon--sm" />
                                            <span>
                                                {move || if shared_enabled_memo.get() {
                                                    "Everyone can control playback right now."
                                                } else {
                                                    "Only the host can control playback right now."
                                                }}
                                            </span>
                                        </div>
                                    }
                                >
                                    <button
                                        type="button"
                                        role="switch"
                                        aria-labelledby="mh-syncplay-shared-label"
                                        aria-checked=move || shared_enabled_memo.get().to_string()
                                        class=move || {
                                            if shared_enabled_memo.get() {
                                                "mh-syncplay-switch-row mh-syncplay-switch-row--on"
                                            } else {
                                                "mh-syncplay-switch-row"
                                            }
                                        }
                                        on:click=on_toggle_shared
                                    >
                                        <span class="mh-syncplay-switch-copy">
                                            <span id="mh-syncplay-shared-label" class="mh-syncplay-switch-title">
                                                "Everyone can control playback"
                                            </span>
                                            <span class="mh-syncplay-switch-hint">
                                                "Anyone in the room can play, pause, skip around, or pick what's next."
                                            </span>
                                        </span>
                                        <span class="mh-syncplay-switch-track" aria-hidden="true">
                                            <span class="mh-syncplay-switch-thumb"></span>
                                        </span>
                                    </button>
                                </Show>
                            </div>

                            <div class="mh-syncplay-section">
                                <h3 class="mh-syncplay-section-title">
                                    {move || {
                                        let count = room.with(|opt| opt.as_ref().map_or(0, |r| r.participants.len()));
                                        format!("Watching ({count})")
                                    }}
                                </h3>
                                <ul class="mh-syncplay-members">
                                    <For
                                        each=move || {
                                            room.with(|opt| {
                                                opt.as_ref()
                                                    .map(|r| r.participants.clone())
                                                    .unwrap_or_default()
                                            })
                                        }
                                        key=|p| p.user_id.clone()
                                        children=move |p| {
                                            let uid = p.user_id.clone();
                                            let uid_host = uid.clone();
                                            let uid_buf = uid.clone();
                                            let uid_name = uid.clone();
                                            let initial_name = clean_display_name(&p.display_name);
                                            let abbr = initials(&initial_name);
                                            let avatar = p.avatar_url.clone();
                                            view! {
                                                <li class="mh-syncplay-member">
                                                    <span class="mh-syncplay-avatar" aria-hidden="true">
                                                        {match avatar {
                                                            Some(src) => view! {
                                                                <img class="mh-syncplay-avatar-img" src=src alt="" />
                                                            }.into_any(),
                                                            None => view! { <span>{abbr}</span> }.into_any(),
                                                        }}
                                                    </span>
                                                    <span class="mh-syncplay-member-name">
                                                        {move || {
                                                            let is_me = my_id_memo.get().as_deref() == Some(uid_name.as_str());
                                                            let display = room.with(|opt| {
                                                                opt.as_ref()
                                                                    .and_then(|r| r.participants.iter().find(|x| x.user_id == uid_name))
                                                                    .map(|x| clean_display_name(&x.display_name))
                                                                    .unwrap_or_else(|| initial_name.clone())
                                                            });
                                                            if is_me {
                                                                format!("{display} (you)")
                                                            } else {
                                                                display
                                                            }
                                                        }}
                                                    </span>
                                                    <span class="mh-syncplay-badges">
                                                        {move || {
                                                            let is_h = room.with(|opt| {
                                                                opt.as_ref().is_some_and(|r| {
                                                                    r.participants
                                                                        .iter()
                                                                        .find(|x| x.user_id == uid_host)
                                                                        .is_some_and(|x| x.is_host)
                                                                })
                                                            });
                                                            is_h.then(|| view! {
                                                                <span class="mh-syncplay-badge" data-tone="accent">"Host"</span>
                                                            })
                                                        }}
                                                        {move || {
                                                            let is_b = room.with(|opt| {
                                                                opt.as_ref().is_some_and(|r| {
                                                                    r.participants
                                                                        .iter()
                                                                        .find(|x| x.user_id == uid_buf)
                                                                        .is_some_and(|x| x.is_buffering)
                                                                })
                                                            });
                                                            is_b.then(|| view! {
                                                                <span class="mh-syncplay-badge" data-tone="warn">"Buffering"</span>
                                                            })
                                                        }}
                                                    </span>
                                                </li>
                                            }
                                        }
                                    />
                                </ul>
                            </div>

                            <div class="mh-syncplay-footer">
                                <button
                                    type="button"
                                    class="mh-syncplay-btn mh-syncplay-btn--secondary"
                                    on:click=on_sync_now
                                >
                                    <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                    <span>"Catch up"</span>
                                </button>
                                <button
                                    type="button"
                                    class="mh-syncplay-btn mh-syncplay-btn--danger"
                                    disabled=move || leaving.get()
                                    on:click=on_leave_room
                                >
                                    <Icon name=IconName::LogOut class="af-icon--sm" />
                                    <span>"Leave room"</span>
                                </button>
                            </div>
                        </Show>
                    </div>
                </div>
            </div>
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::TICKS_PER_SECOND;

    #[test]
    fn leaving_a_room_is_only_reported_as_done_when_the_server_agrees() {
        let failure = |status| ApiErr {
            status,
            code: String::new(),
            message: String::new(),
        };
        assert_eq!(
            left_room_message("K7M2XP", None),
            ("ok", "Left room K7M2XP.".to_string())
        );
        // The room is already gone, so there is nothing left to leave.
        assert_eq!(left_room_message("K7M2XP", Some(&failure(404))).0, "ok");
        for status in [0, 403, 500] {
            let (tone, message) = left_room_message("K7M2XP", Some(&failure(status)));
            assert_eq!(tone, "bad");
            assert!(message.contains("didn't confirm"), "{message}");
        }
    }

    #[test]
    fn extracts_and_strips_sync_query_param() {
        assert_eq!(
            extract_sync_code_from_path("/watch/movie-1?sync=k7m2xp"),
            Some("K7M2XP".to_string())
        );
        assert_eq!(
            extract_sync_code_from_path("/watch/movie-1?t=45&sync=AB23CD#top"),
            Some("AB23CD".to_string())
        );
        assert_eq!(
            extract_sync_code_from_path("/watch/movie-1?sync=BAD01"),
            None
        );
        assert_eq!(extract_sync_code_from_path("/watch/movie-1"), None);

        assert_eq!(
            strip_sync_query_param("/watch/movie-1?sync=K7M2XP"),
            "/watch/movie-1"
        );
        assert_eq!(
            strip_sync_query_param("/watch/movie-1?t=30&sync=K7M2XP#hash"),
            "/watch/movie-1?t=30#hash"
        );
    }

    #[test]
    fn projects_remote_position_with_clock_offset() {
        let room = SyncPlayRoomState {
            code: "K7M2XP".into(),
            item_id: "movie-1".into(),
            item_title: "Test".into(),
            host_user_id: "u1".into(),
            shared_controls: false,
            is_paused: false,
            position_ticks: 60 * TICKS_PER_SECOND,
            playback_rate: 2.0,
            updated_at_ms: 10_000,
            revision: 3,
            participants: Vec::new(),
        };
        // Local time 10_500 + clock offset +500 => estimated server time 11_000 (+1.0s elapsed at 2x => 62.0s)
        let projected = projected_remote_secs(&room, 10_500.0, 500.0);
        assert!((projected - 62.0).abs() < 0.01);
    }
}
