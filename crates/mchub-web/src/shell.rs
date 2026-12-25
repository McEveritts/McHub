//! Persistent AetherFlow UI v2 application shell, AuthGuard, resilient WebSocket hub,
//! multi-device sync client, and toast host.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    ChannelsResponse, ConnectedDevice, DeviceFormFactor, NotificationItem, NotificationKind,
    SessionResponse, UserWorkspaceState, WsClientEvent, WsServerEvent,
};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::{CloseEvent, ErrorEvent, MessageEvent, WebSocket};

use crate::api::{
    clean_display_name, detect_device_profile, encode_uri_component, event_within,
    fmt_relative_time, focus_by_id, replace_url, safe_return_to, ws_endpoint,
};
use crate::components::{instance_host_info, Avatar, Chip, Dot};
use crate::icons::{Icon, IconName};
use crate::music::{MusicPlayerMode, MusicUiContext};
use crate::tube::{TubePlayerMode, TubeUiContext};
use crate::{modals, pages, read_storage, save_storage, AppContext, Route};

const RECONNECT_BACKOFF_MS: [u32; 5] = [1_000, 2_000, 4_000, 8_000, 15_000];
const WS_PING_INTERVAL_MS: u32 = 25_000;
/// How long after a ping the socket gets to show it is alive (any inbound frame counts).
const WS_PONG_TIMEOUT_MS: u32 = 10_000;
/// Shorter check used when the tab comes back to the foreground or the network returns.
const WS_WAKE_PROBE_TIMEOUT_MS: u32 = 5_000;
// Each ping's answer check finishes before the next ping is due.
const _: () = assert!(WS_PONG_TIMEOUT_MS < WS_PING_INTERVAL_MS);
const WS_CLOSE_RESYNC_CODE: u16 = 4000;
const PRUNED_DEVICES_STORAGE_KEY: &str = "mchub_pruned_devices";

/// Whether the socket answered a ping sent at `ping_sent_ms`: anything received since then
/// counts. The check runs on its own timer after each ping, never against the previous
/// ping's reply, so a background tab whose timers fire once a minute is not mistaken for a
/// dead socket.
fn ping_answered(last_inbound_ms: f64, ping_sent_ms: f64) -> bool {
    last_inbound_ms >= ping_sent_ms
}

/// Monotonic milliseconds for keepalive bookkeeping (immune to wall-clock adjustments).
fn monotonic_ms() -> f64 {
    web_sys::window()
        .and_then(|w| w.performance())
        .map_or_else(js_sys::Date::now, |p| p.now())
}

fn load_pruned_devices() -> HashMap<String, String> {
    read_storage(PRUNED_DEVICES_STORAGE_KEY)
        .and_then(|raw| serde_json::from_str::<HashMap<String, String>>(&raw).ok())
        .unwrap_or_default()
}

fn save_pruned_devices(map: &HashMap<String, String>) {
    if let Ok(json) = serde_json::to_string(map) {
        save_storage(PRUNED_DEVICES_STORAGE_KEY, &json);
    }
}

fn is_text_input_focused() -> bool {
    let Some(active) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element())
    else {
        return false;
    };
    let tag = active.tag_name().to_ascii_uppercase();
    if matches!(tag.as_str(), "INPUT" | "TEXTAREA" | "SELECT") {
        return true;
    }
    active
        .get_attribute("contenteditable")
        .is_some_and(|v| v != "false")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RemoteNavDecision {
    Ignore,
    AutoNavigate(String),
    OfferContinuity {
        path: String,
        summary: String,
        device_label: String,
    },
    /// Another device is on a YouTube page: offer "Continue here" through the YouTube
    /// player context instead of navigating (and never start playback on this device).
    TubeHandoff {
        path: String,
        device_label: String,
    },
    /// Another device is on a Music page: offer "Continue here" through the Music
    /// player context instead of navigating (and never start playback on this device).
    MusicHandoff {
        path: String,
        device_label: String,
    },
}

/// Ordered tab slots in the 5-tab phone bottom dock (`.af-mobile-nav`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MobileNavTab {
    Home,
    Library,
    Music,
    Tube,
    Requests,
    Discuss,
    Issues,
}

/// Pure layout rule for the 5-tab phone bottom dock:
/// - Music + YouTube: `Home, Library, Music, YouTube, Requests` (Chat moves to Account menu).
/// - YouTube without Music: `Home, Library, YouTube, Requests, Chat` (unchanged).
/// - Neither: `Home, Library, Requests, Chat, Help & Fixes` (unchanged).
pub(crate) fn mobile_nav_tabs(tube_allowed: bool, music_allowed: bool) -> [MobileNavTab; 5] {
    match (tube_allowed, music_allowed) {
        (true, true) => [
            MobileNavTab::Home,
            MobileNavTab::Library,
            MobileNavTab::Music,
            MobileNavTab::Tube,
            MobileNavTab::Requests,
        ],
        (true, false) => [
            MobileNavTab::Home,
            MobileNavTab::Library,
            MobileNavTab::Tube,
            MobileNavTab::Requests,
            MobileNavTab::Discuss,
        ],
        (false, true) => [
            MobileNavTab::Home,
            MobileNavTab::Library,
            MobileNavTab::Music,
            MobileNavTab::Requests,
            MobileNavTab::Issues,
        ],
        (false, false) => [
            MobileNavTab::Home,
            MobileNavTab::Library,
            MobileNavTab::Requests,
            MobileNavTab::Discuss,
            MobileNavTab::Issues,
        ],
    }
}

/// Chat badge displayed on the phone account avatar and Account-menu Chat row when Music is enabled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChatBadge {
    None,
    /// Unread chat messages exist, with zero unread `@mention` notifications.
    Dot,
    /// Exact count of unread `NotificationKind::Mention` notifications.
    Mentions(u32),
}

pub(crate) fn compute_chat_badge(
    notifications: &[NotificationItem],
    unread_chat_count: i64,
) -> ChatBadge {
    let mentions = notifications
        .iter()
        .filter(|n| !n.read && n.kind == NotificationKind::Mention)
        .count() as u32;
    if mentions > 0 {
        ChatBadge::Mentions(mentions)
    } else if unread_chat_count > 0 {
        ChatBadge::Dot
    } else {
        ChatBadge::None
    }
}

/// `.af-shell` classes for the immersive flag and the persistent YouTube & Music players' modes.
pub(crate) fn shell_class(
    immersive: bool,
    tube_mode: TubePlayerMode,
    music_mode: MusicPlayerMode,
) -> String {
    let mut cls = String::from("af-shell");
    if immersive {
        cls.push_str(" af-shell--immersive");
    }
    match tube_mode {
        TubePlayerMode::Off => {}
        TubePlayerMode::Theater => cls.push_str(" af-shell--tube-theater"),
        TubePlayerMode::Mini => cls.push_str(" af-shell--tube-mini"),
    }
    match music_mode {
        MusicPlayerMode::Off => {}
        MusicPlayerMode::Mini => cls.push_str(" af-shell--music-mini"),
        MusicPlayerMode::Full => cls.push_str(" af-shell--music-full"),
    }
    cls
}

/// The YouTube video id `path` plays, if it is a YouTube watch or Shorts path.
fn tube_video_id(path: &str) -> Option<String> {
    if !crate::tube::is_youtube_path(path) {
        return None;
    }
    match crate::tube::parse_tube_view(path) {
        crate::tube::TubeView::Watch { video_id, .. } => Some(video_id),
        _ => None,
    }
}

pub(crate) fn is_watch_path(path: &str) -> bool {
    let pathname = path.split(['?', '#']).next().unwrap_or("/");
    let trimmed = pathname.trim_end_matches('/');
    trimmed == "/watch" || trimmed.starts_with("/watch/")
}

fn is_login_path(path: &str) -> bool {
    let pathname = path.split(['?', '#']).next().unwrap_or("/");
    let trimmed = pathname.trim_end_matches('/');
    trimmed == "/login" || trimmed.starts_with("/login/")
}

fn is_safe_internal_sync_path(path: &str) -> bool {
    !path.is_empty()
        && path.starts_with('/')
        && !path.starts_with("//")
        && !path.starts_with("/\\")
        && !path.chars().any(char::is_control)
}

/// Decide how this device should react to a remote `WorkspaceStateSynced` update.
///
/// Hardening invariants:
/// - Active `/watch/*` playback on this device is ALWAYS exempt from remote auto-navigation
///   so browsing on another device never kicks a viewer out of playback.
/// - Starting `/watch/*` on another device NEVER hijacks mirrored devices into auto-navigating
///   to `/watch/{id}` and spawning duplicate streams; it offers a non-disruptive Continue banner.
/// - Non-navigation preference updates (`route_activity_changed == false`, e.g. synced player
///   prefs or theme changes) never trigger navigation or re-open a dismissed continuity offer.
/// - A YouTube page on another device NEVER navigates (or auto-plays) here: it becomes a
///   [`RemoteNavDecision::TubeHandoff`] "Continue here" offer.
/// - While YouTube plays on this device (`playing_tube_locally`, theater or mini player),
///   mirroring never navigates away; it offers Continue instead.
#[allow(clippy::too_many_arguments)]
pub(crate) fn decide_remote_navigation(
    current_path: &str,
    remote_path: &str,
    remote_summary: &str,
    origin_device_label: &str,
    follow_live_devices: bool,
    editing_form_or_modal: bool,
    route_activity_changed: bool,
    playing_tube_locally: bool,
    playing_music_locally: bool,
) -> RemoteNavDecision {
    if !route_activity_changed
        || !is_safe_internal_sync_path(remote_path)
        || remote_path == current_path
        || is_login_path(remote_path)
    {
        return RemoteNavDecision::Ignore;
    }

    if let (Some(cur_id), Some(rem_id)) = (
        pages::watch::watch_item_id(current_path),
        pages::watch::watch_item_id(remote_path),
    ) {
        if cur_id == rem_id {
            return RemoteNavDecision::Ignore;
        }
    }

    let device_label = if origin_device_label.trim().is_empty() {
        "another device".to_string()
    } else {
        origin_device_label.trim().to_string()
    };

    if crate::tube::is_youtube_path(remote_path) {
        let remote_video = tube_video_id(remote_path);
        if remote_video.is_some() && remote_video == tube_video_id(current_path) {
            return RemoteNavDecision::Ignore;
        }
        return RemoteNavDecision::TubeHandoff {
            path: remote_path.to_string(),
            device_label,
        };
    }

    if crate::music::is_music_path(remote_path) {
        return RemoteNavDecision::MusicHandoff {
            path: remote_path.to_string(),
            device_label,
        };
    }

    let involves_watch = is_watch_path(current_path) || is_watch_path(remote_path);
    if follow_live_devices
        && !editing_form_or_modal
        && !involves_watch
        && !playing_tube_locally
        && !playing_music_locally
    {
        return RemoteNavDecision::AutoNavigate(remote_path.to_string());
    }

    let summary = if remote_summary.trim().is_empty() {
        Route::from_path(remote_path).title().to_string()
    } else {
        remote_summary.trim().to_string()
    };
    RemoteNavDecision::OfferContinuity {
        path: remote_path.to_string(),
        summary,
        device_label,
    }
}

/// Resolve the active summary sent on WebSocket `DeviceHello` so reconnects during `/watch/{id}`
/// preserve the rich `Watching · <Title>` summary instead of regressing to generic `"Watching"`.
pub(crate) fn current_device_activity_summary(
    active_path: &str,
    route: Route,
    ws: &UserWorkspaceState,
) -> String {
    if route == Route::Watch {
        let active_id = pages::watch::watch_item_id(active_path);
        let synced_id = pages::watch::watch_item_id(&ws.last_path);
        let summary = ws.last_activity_summary.trim();
        if active_id.is_some()
            && active_id == synced_id
            && !summary.is_empty()
            && summary != Route::Watch.title()
        {
            return summary.to_string();
        }
    }
    route.title().to_string()
}

fn is_editing_form_or_modal(ctx: AppContext) -> bool {
    if ctx.route.get_untracked() == Route::Watch {
        return true;
    }
    let path = ctx.path.get_untracked();
    if is_watch_path(&path) || path.contains("new=1") {
        return true;
    }
    if is_text_input_focused() {
        return true;
    }
    if ctx.quick_connect_open.get_untracked() || ctx.announcement_modal_open.get_untracked() {
        return true;
    }
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.query_selector(".mh-backdrop, .mh-drawer").ok().flatten())
        .is_some()
}

/// Focuses the page's own search field and reports whether focus landed on it. A
/// field the layout hides (Home's at rest from 760px, where the top bar's palette
/// search stands in for it) cannot take focus, so the caller opens the palette.
fn focus_page_search(route: Route) -> bool {
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        return false;
    };
    let focus = |el: web_sys::Element| -> bool {
        let Ok(html) = el.dyn_into::<web_sys::HtmlElement>() else {
            return false;
        };
        let _ = html.focus();
        let node: &web_sys::Node = html.as_ref();
        doc.active_element()
            .is_some_and(|active| active.is_same_node(Some(node)))
    };
    let preferred_id = match route {
        Route::Home => Some("home-library-search"),
        Route::Requests => Some("requests-search-input"),
        Route::Music => Some("music-search-input"),
        _ => None,
    };
    if let Some(el) = preferred_id.and_then(|id| doc.get_element_by_id(id)) {
        return focus(el);
    }
    if let Some(el) = doc.get_element_by_id("home-library-search") {
        return focus(el);
    }
    if let Ok(Some(el)) = doc.query_selector("main input[type='search'], main .af-v2-search input")
    {
        return focus(el);
    }
    false
}

static POPOVER_FOCUS_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Defer keyboard focus to an optional preferred selector (falling back to the first visible
/// focusable descendant, or the popover itself) using a monotonic sequence counter so rapid
/// close/reopen cycles cannot yank focus backward.
pub(crate) fn schedule_popover_focus(
    open: RwSignal<bool>,
    popover_ref: NodeRef<leptos::html::Div>,
    preferred_selector: Option<&'static str>,
) {
    let seq = POPOVER_FOCUS_SEQ
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        .wrapping_add(1);
    spawn_local(async move {
        TimeoutFuture::new(0).await;
        if POPOVER_FOCUS_SEQ.load(std::sync::atomic::Ordering::Relaxed) != seq {
            return;
        }
        if !open.try_get_untracked().unwrap_or(false) {
            return;
        }
        let Some(pop) = popover_ref.try_get_untracked().flatten() else {
            return;
        };
        let pop_el: &web_sys::Element = pop.as_ref();
        let pop_node: &web_sys::Node = pop_el.as_ref();
        let already_inside = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.active_element())
            .is_some_and(|act| {
                let act_node: &web_sys::Node = act.as_ref();
                pop_node.contains(Some(act_node))
            });
        if already_inside {
            return;
        }
        if let Some(selector) = preferred_selector {
            if let Ok(Some(preferred)) = pop_el.query_selector(selector) {
                if let Ok(html_el) = preferred.dyn_into::<web_sys::HtmlElement>() {
                    let _ = html_el.focus();
                    return;
                }
            }
        }
        let mut focusables = Vec::new();
        crate::dialog::collect_focusables(pop_el, &mut focusables);
        if let Some(first) = focusables.first() {
            let _ = first.focus();
        } else {
            let _ = pop.focus();
        }
    });
}

fn is_editable_target(ev: &web_sys::KeyboardEvent) -> bool {
    ev.target()
        .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
        .is_some_and(|el| {
            let tag = el.tag_name();
            matches!(tag.as_str(), "INPUT" | "TEXTAREA" | "SELECT")
                || el
                    .get_attribute("contenteditable")
                    .is_some_and(|v| v != "false")
        })
}

/// Roving vertical arrow (`ArrowDown` / `ArrowUp`), `Home` / `End`, and `Escape` keyboard
/// handler shared by header popovers.
pub(crate) fn handle_popover_keydown(
    ev: &web_sys::KeyboardEvent,
    container: &web_sys::Element,
    open: RwSignal<bool>,
    trigger_id: &str,
) {
    if ev.is_composing() {
        return;
    }
    let key = ev.key();
    if key == "Escape" {
        ev.prevent_default();
        ev.stop_propagation();
        let _ = open.try_set(false);
        focus_by_id(trigger_id);
        return;
    }
    if key == "Tab" {
        match container.get_attribute("role").as_deref() {
            Some("dialog") => crate::dialog::trap_tab_in_element(ev, container),
            Some("menu") => {
                let _ = open.try_set(false);
            }
            _ => {}
        }
        return;
    }
    if ev.alt_key()
        || ev.ctrl_key()
        || ev.meta_key()
        || ev.shift_key()
        || is_editable_target(ev)
        || !matches!(key.as_str(), "ArrowDown" | "ArrowUp" | "Home" | "End")
    {
        return;
    }
    let mut focusables = Vec::new();
    crate::dialog::collect_focusables(container, &mut focusables);
    if focusables.len() <= 1 {
        return;
    }
    ev.prevent_default();
    let active = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element());
    let active_idx = active.as_ref().and_then(|act| {
        let act_node: &web_sys::Node = act.as_ref();
        focusables.iter().position(|el| {
            let el_node: &web_sys::Node = el.as_ref();
            el_node == act_node
        })
    });
    let len = focusables.len();
    let next_idx = match key.as_str() {
        "ArrowDown" => active_idx.map_or(0, |idx| (idx + 1) % len),
        "ArrowUp" => active_idx.map_or(len - 1, |idx| if idx == 0 { len - 1 } else { idx - 1 }),
        "Home" => 0,
        "End" => len - 1,
        _ => return,
    };
    if let Some(target) = focusables.get(next_idx) {
        let _ = target.focus();
    }
}

struct WsClosures {
    _onopen: Closure<dyn FnMut()>,
    _onmessage: Closure<dyn FnMut(MessageEvent)>,
    _onerror: Closure<dyn FnMut(ErrorEvent)>,
    _onclose: Closure<dyn FnMut(CloseEvent)>,
}

struct WsManagerState {
    generation: u64,
    socket_id: u64,
    reconnect_attempt: usize,
    in_seq: u64,
    has_connected_once: bool,
    /// When the active socket last delivered any frame ([`monotonic_ms`]).
    last_inbound_ms: f64,
    session_probe_in_flight: bool,
    socket: Option<WebSocket>,
    closures: Option<WsClosures>,
    /// The shell's YouTube player context: receives `Tube*` events and remote handoffs.
    tube_ui: Option<TubeUiContext>,
    /// The shell's Music player context: receives `Music*` events and remote handoffs.
    music_ui: Option<MusicUiContext>,
}

impl WsManagerState {
    fn new(tube_ui: Option<TubeUiContext>, music_ui: Option<MusicUiContext>) -> Self {
        Self {
            generation: 0,
            socket_id: 0,
            reconnect_attempt: 0,
            in_seq: 0,
            has_connected_once: false,
            last_inbound_ms: 0.0,
            session_probe_in_flight: false,
            socket: None,
            closures: None,
            tube_ui,
            music_ui,
        }
    }
}

fn device_icon(form_factor: DeviceFormFactor) -> IconName {
    match form_factor {
        DeviceFormFactor::Desktop => IconName::Monitor,
        DeviceFormFactor::Tablet => IconName::Laptop,
        DeviceFormFactor::Foldable | DeviceFormFactor::Phone => IconName::Smartphone,
        DeviceFormFactor::Tv => IconName::Tv,
        DeviceFormFactor::Unknown => IconName::Globe,
    }
}

fn update_fold_dom_and_profile(ctx: AppContext) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let dual = window
        .match_media("(horizontal-viewport-segments: 2)")
        .ok()
        .flatten()
        .map(|m| m.matches())
        .unwrap_or(false);

    if let Some(root) = window.document().and_then(|d| d.document_element()) {
        if dual {
            let _ = root.set_attribute("data-fold", "dual");
        } else {
            let _ = root.remove_attribute("data-fold");
        }
    }

    let (ff, label) = detect_device_profile();
    if ctx.device_form_factor.try_get_untracked() != Some(ff) {
        let _ = ctx.device_form_factor.try_set(ff);
    }
    if ctx.device_label.try_get_untracked().as_deref() != Some(label.as_str()) {
        let _ = ctx.device_label.try_set(label);
    }
}

fn close_active_socket(state: &Rc<RefCell<WsManagerState>>, reset_session_history: bool) {
    let (socket, closures) = {
        let mut guard = state.borrow_mut();
        guard.generation = guard.generation.wrapping_add(1);
        guard.socket_id = guard.socket_id.wrapping_add(1);
        guard.reconnect_attempt = 0;
        if reset_session_history {
            guard.has_connected_once = false;
            guard.session_probe_in_flight = false;
        }
        (guard.socket.take(), guard.closures.take())
    };
    if let Some(ws) = socket {
        ws.set_onopen(None);
        ws.set_onmessage(None);
        ws.set_onerror(None);
        ws.set_onclose(None);
        let _ = ws.close();
    }
    drop(closures);
}

fn probe_session_on_ws_close(state: Rc<RefCell<WsManagerState>>, ctx: AppContext, gen: u64) {
    let should_probe = {
        let mut guard = state.borrow_mut();
        if guard.generation != gen || guard.session_probe_in_flight {
            false
        } else {
            guard.session_probe_in_flight = true;
            true
        }
    };
    if !should_probe {
        return;
    }

    spawn_local(async move {
        let res = crate::api::api_get::<SessionResponse>("/api/hub/auth/me").await;
        {
            let mut guard = state.borrow_mut();
            guard.session_probe_in_flight = false;
        }
        match res {
            Ok(sess) => {
                if state.borrow().generation == gen
                    && ctx.session.try_get_untracked().flatten().is_some()
                {
                    ctx.replace_session(sess);
                }
            }
            Err(err) if err.status == 401 => {
                close_active_socket(&state, true);
                ctx.handle_session_expired();
            }
            Err(_) => {}
        }
    });
}

fn schedule_reconnect(
    state: Rc<RefCell<WsManagerState>>,
    ctx: AppContext,
    gen: u64,
    attempt: usize,
) {
    let delay = RECONNECT_BACKOFF_MS[attempt.min(RECONNECT_BACKOFF_MS.len() - 1)];
    spawn_local(async move {
        TimeoutFuture::new(delay).await;
        // A wake-up (tab shown, network back) may already have reconnected.
        let still_active = {
            let guard = state.borrow();
            guard.generation == gen && guard.socket.is_none()
        };
        if still_active && ctx.session.try_get_untracked().flatten().is_some() {
            connect_ws(state, ctx, gen, attempt.saturating_add(1));
        }
    });
}

fn force_dead_socket_reconnect(
    state: Rc<RefCell<WsManagerState>>,
    ctx: AppContext,
    gen: u64,
    socket_id: u64,
) {
    let (prev_ws, prev_closures, next_attempt) = {
        let mut guard = state.borrow_mut();
        if guard.generation != gen || guard.socket_id != socket_id {
            return;
        }
        guard.socket_id = guard.socket_id.wrapping_add(1);
        let cur = guard.reconnect_attempt;
        guard.reconnect_attempt = cur.saturating_add(1);
        (guard.socket.take(), guard.closures.take(), cur)
    };
    if let Some(sock) = prev_ws {
        sock.set_onopen(None);
        sock.set_onmessage(None);
        sock.set_onerror(None);
        sock.set_onclose(None);
        let _ = sock.close();
    }
    drop(prev_closures);

    let _ = ctx.ws_connected.try_set(false);
    if ctx.session.try_get_untracked().flatten().is_some() {
        probe_session_on_ws_close(Rc::clone(&state), ctx, gen);
        schedule_reconnect(state, ctx, gen, next_attempt);
    }
}

/// The socket this loop belongs to, if it is still the active, open one.
fn active_open_socket(
    state: &Rc<RefCell<WsManagerState>>,
    gen: u64,
    socket_id: u64,
) -> Option<WebSocket> {
    let guard = state.borrow();
    if guard.generation != gen || guard.socket_id != socket_id {
        return None;
    }
    guard
        .socket
        .clone()
        .filter(|ws| ws.ready_state() == WebSocket::OPEN)
}

/// Send a ping and give the socket `timeout_ms` to show it is alive; reconnect if it stays
/// silent. Returns `false` when the socket is gone or was declared dead.
async fn ping_and_check(
    state: &Rc<RefCell<WsManagerState>>,
    ctx: AppContext,
    gen: u64,
    socket_id: u64,
    timeout_ms: u32,
) -> bool {
    let Some(ws) = active_open_socket(state, gen, socket_id) else {
        return false;
    };
    let sent_at = monotonic_ms();
    let sent = serde_json::to_string(&WsClientEvent::Ping)
        .is_ok_and(|payload| ws.send_with_str(&payload).is_ok());
    if !sent {
        force_dead_socket_reconnect(Rc::clone(state), ctx, gen, socket_id);
        return false;
    }
    TimeoutFuture::new(timeout_ms).await;
    let answered = {
        let guard = state.borrow();
        if guard.generation != gen || guard.socket_id != socket_id {
            return false;
        }
        ping_answered(guard.last_inbound_ms, sent_at)
    };
    if !answered {
        force_dead_socket_reconnect(Rc::clone(state), ctx, gen, socket_id);
    }
    answered
}

fn start_ping_loop(state: Rc<RefCell<WsManagerState>>, ctx: AppContext, gen: u64, socket_id: u64) {
    spawn_local(async move {
        loop {
            TimeoutFuture::new(WS_PING_INTERVAL_MS).await;
            if !ping_and_check(&state, ctx, gen, socket_id, WS_PONG_TIMEOUT_MS).await {
                return;
            }
        }
    });
}

/// The tab came back to the foreground, was restored from the back/forward cache, or the
/// network returned: reconnect at once if the socket is gone (instead of waiting out a
/// backoff timer the browser may have throttled), or check quickly that an open one still
/// answers.
fn wake_ws(state: &Rc<RefCell<WsManagerState>>, ctx: AppContext) {
    if ctx.session.try_get_untracked().flatten().is_none() {
        return;
    }
    let (gen, socket_id, socket) = {
        let guard = state.borrow();
        (guard.generation, guard.socket_id, guard.socket.clone())
    };
    match socket.map(|ws| ws.ready_state()) {
        Some(WebSocket::OPEN) => {
            let state = Rc::clone(state);
            spawn_local(async move {
                ping_and_check(&state, ctx, gen, socket_id, WS_WAKE_PROBE_TIMEOUT_MS).await;
            });
        }
        Some(WebSocket::CONNECTING) => {}
        _ => connect_ws(Rc::clone(state), ctx, gen, 0),
    }
}

fn connect_ws(state: Rc<RefCell<WsManagerState>>, ctx: AppContext, gen: u64, attempt: usize) {
    let Some(socket_id) = ({
        let mut guard = state.borrow_mut();
        if guard.generation != gen {
            None
        } else {
            if attempt == 0 {
                guard.reconnect_attempt = 0;
            }
            guard.socket_id = guard.socket_id.wrapping_add(1);
            Some(guard.socket_id)
        }
    }) else {
        return;
    };
    if ctx.session.get_untracked().is_none() {
        return;
    }

    let Some(url) = ws_endpoint("/api/hub/ws") else {
        return;
    };

    let Ok(ws) = WebSocket::new(&url) else {
        ctx.ws_connected.set(false);
        let next_attempt = {
            let mut guard = state.borrow_mut();
            let cur = guard.reconnect_attempt;
            guard.reconnect_attempt = cur.saturating_add(1);
            cur
        };
        schedule_reconnect(state, ctx, gen, next_attempt);
        return;
    };

    let state_open = Rc::clone(&state);
    let onopen = Closure::<dyn FnMut()>::new(move || {
        let (active_ws, is_reconnect) = {
            let mut guard = state_open.borrow_mut();
            if guard.generation == gen && guard.socket_id == socket_id {
                let reconnect = guard.has_connected_once || attempt > 0;
                guard.has_connected_once = true;
                guard.reconnect_attempt = 0;
                guard.last_inbound_ms = monotonic_ms();
                (guard.socket.clone(), reconnect)
            } else {
                (None, false)
            }
        };
        let Some(open_ws) = active_ws else {
            return;
        };
        ctx.ws_connected.set(true);

        let raw_path = ctx.path.get_untracked();
        let route = ctx.route.get_untracked();
        let active_path = crate::canonical_sync_path(&raw_path, route);
        let active_summary =
            current_device_activity_summary(&raw_path, route, &ctx.workspace_state.get_untracked());
        let hello = WsClientEvent::DeviceHello {
            device_id: ctx.local_device_id(),
            device_label: ctx.device_label.get_untracked(),
            form_factor: ctx.device_form_factor.get_untracked(),
            active_path,
            active_summary,
        };
        if open_ws.ready_state() == WebSocket::OPEN {
            if let Ok(payload) = serde_json::to_string(&hello) {
                let _ = open_ws.send_with_str(&payload);
            }
            // Replay any unacknowledged workspace patches or drafts that may have been
            // written to a half-open or disconnected socket.
            for evt in ctx.pending_sync_events() {
                if let Ok(payload) = serde_json::to_string(&evt) {
                    let _ = open_ws.send_with_str(&payload);
                }
            }
            for evt in ctx.take_ws_outbound() {
                if let Ok(payload) = serde_json::to_string(&evt) {
                    let _ = open_ws.send_with_str(&payload);
                }
            }
        }

        if is_reconnect {
            ctx.bump_resync_epoch();
        }

        start_ping_loop(Rc::clone(&state_open), ctx, gen, socket_id);
    });

    let state_msg = Rc::clone(&state);
    let onmessage = Closure::<dyn FnMut(MessageEvent)>::new(move |ev: MessageEvent| {
        let (seq, tube_ui, music_ui) = {
            let mut guard = state_msg.borrow_mut();
            if guard.generation != gen || guard.socket_id != socket_id {
                return;
            }
            guard.last_inbound_ms = monotonic_ms();
            guard.in_seq = guard.in_seq.wrapping_add(1);
            (guard.in_seq, guard.tube_ui, guard.music_ui)
        };

        let Some(text) = ev.data().as_string() else {
            return;
        };
        let Ok(parsed) = serde_json::from_str::<WsServerEvent>(&text) else {
            return;
        };

        match &parsed {
            // Keepalive only (`last_inbound_ms` is already updated); pages never see it.
            WsServerEvent::Pong => return,
            WsServerEvent::Ready { online, .. } | WsServerEvent::Presence { online } => {
                ctx.online_users.set(online.clone());
            }
            WsServerEvent::SyncSnapshot { snapshot } => {
                ctx.apply_sync_snapshot(snapshot.clone());
            }
            WsServerEvent::DevicesUpdated { devices } => {
                if ctx.connected_devices.with_untracked(|cur| cur != devices) {
                    ctx.connected_devices.set(devices.clone());
                }
            }
            WsServerEvent::WorkspaceStateSynced {
                state,
                origin_device_id,
                origin_device_label,
                origin_client_seq,
            } => {
                let prev_state = ctx.workspace_state.get_untracked();
                ctx.ack_workspace_synced(state, origin_device_id, *origin_client_seq);
                ctx.workspace_state.set(state.clone());
                // `follow_live_devices` in the shared state is ignored: the mirror switch is
                // per device (see `AppContext::set_follow_live_devices`).

                if origin_device_id != &ctx.local_device_id() {
                    if !origin_device_label.trim().is_empty() {
                        ctx.last_remote_sync_label
                            .set(Some(origin_device_label.clone()));
                    }
                    ctx.apply_synced_preferences(&state.theme, &state.text_size);
                    if let Some(prefs) = state.player_prefs {
                        if !ctx.has_pending_player_prefs()
                            && !crate::player::has_pending_player_prefs_sync()
                        {
                            crate::player::apply_synced_player_prefs_to_local_storage(&prefs);
                        }
                    }

                    let route_activity_changed = prev_state.revision == 0
                        || prev_state.last_path != state.last_path
                        || prev_state.last_activity_summary != state.last_activity_summary;
                    let current_path = ctx.path.get_untracked();
                    let follow = ctx.follow_live_devices.get_untracked();
                    // The DOM probe only matters when this device would follow.
                    let editing = follow && route_activity_changed && is_editing_form_or_modal(ctx);
                    let playing_tube_locally =
                        tube_ui.is_some_and(|tube| tube.is_playing_locally());
                    let playing_music_locally =
                        music_ui.is_some_and(|music| music.is_playing_locally());
                    match decide_remote_navigation(
                        &current_path,
                        state.last_path.as_str(),
                        state.last_activity_summary.as_str(),
                        origin_device_label.as_str(),
                        follow,
                        editing,
                        route_activity_changed,
                        playing_tube_locally,
                        playing_music_locally,
                    ) {
                        RemoteNavDecision::Ignore => {}
                        RemoteNavDecision::AutoNavigate(target) => {
                            if ctx.continuity_resume.with_untracked(Option::is_some) {
                                ctx.continuity_resume.set(None);
                            }
                            ctx.navigate_without_sync(&target);
                        }
                        RemoteNavDecision::OfferContinuity {
                            path,
                            summary,
                            device_label,
                        } => {
                            ctx.offer_continuity(path, summary, device_label);
                        }
                        RemoteNavDecision::TubeHandoff { path, device_label } => {
                            if let Some(tube) = tube_ui {
                                tube.handle_remote_tube_path(&path, &device_label);
                            }
                        }
                        RemoteNavDecision::MusicHandoff { path, device_label } => {
                            if let Some(music) = music_ui {
                                music.handle_remote_music_path(&path, &device_label);
                            }
                        }
                    }
                }
            }
            WsServerEvent::DraftSynced { draft } => {
                ctx.ack_draft_synced(draft);
                let d = draft.clone();
                let is_remote = d.updated_by_device_id != ctx.local_device_id();
                let label = d.updated_by_device_label.clone();
                ctx.synced_drafts.update(|map| {
                    map.insert(d.scope.clone(), d);
                });
                if is_remote && !label.trim().is_empty() {
                    ctx.last_remote_sync_label.set(Some(label));
                }
            }
            WsServerEvent::DraftCleared {
                scope,
                origin_device_id,
                ..
            } => {
                ctx.ack_draft_cleared(scope, origin_device_id);
                let target = scope.clone();
                ctx.synced_drafts.update(|map| {
                    map.remove(&target);
                });
            }
            WsServerEvent::AnnouncementCreated { announcement } => {
                let item = announcement.clone();
                ctx.announcements.update(|list| {
                    if !list.iter().any(|a| a.id == item.id) {
                        list.insert(0, item);
                    }
                });
            }
            WsServerEvent::AnnouncementRemoved { id } => {
                let target = id.clone();
                ctx.announcements
                    .update(|list| list.retain(|a| a.id != target));
            }
            WsServerEvent::AnnouncementDismissed { id } => {
                let target = id.clone();
                ctx.announcements.update(|list| {
                    for a in list.iter_mut() {
                        if a.id == target {
                            a.dismissed = true;
                        }
                    }
                });
            }
            WsServerEvent::SeerrStatusUpdated { seerr } => {
                let changed = ctx
                    .session
                    .with_untracked(|s| s.as_ref().is_some_and(|sess| sess.seerr != *seerr));
                if changed {
                    let updated = seerr.clone();
                    ctx.session.update(|s| {
                        if let Some(sess) = s.as_mut() {
                            sess.seerr = updated;
                        }
                    });
                }
            }
            WsServerEvent::RequestsUpdated { .. } => {
                // Delivered to `RequestsPage` via `ctx.ws_event` below.
            }
            WsServerEvent::IssueCreated { counts, .. }
            | WsServerEvent::IssueUpdated { counts, .. }
            | WsServerEvent::IssueDeleted { counts, .. }
            | WsServerEvent::IssueVoted { counts, .. }
            | WsServerEvent::IssueMerged { counts, .. } => {
                ctx.open_issues_count
                    .set(counts.open + counts.investigating);
            }
            WsServerEvent::NotificationCreated { notification } => {
                let item = notification.clone();
                let mut inserted = false;
                ctx.notifications.update(|list| {
                    if !list.iter().any(|n| n.id == item.id) {
                        list.insert(0, item.clone());
                        inserted = true;
                    }
                });
                if inserted {
                    ctx.unread_notifications.update(|c| *c += 1);
                    if matches!(
                        item.kind,
                        NotificationKind::SeerrAvailable | NotificationKind::Mention
                    ) {
                        ctx.show_toast("accent", item.title.clone());
                    }
                }
            }
            WsServerEvent::NotificationsRead { id, unread_count } => {
                let target = id.clone();
                ctx.notifications.update(|list| {
                    for n in list.iter_mut() {
                        if target.as_deref().is_none_or(|tid| n.id == tid) {
                            n.read = true;
                        }
                    }
                });
                ctx.unread_notifications.set(*unread_count);
            }
            WsServerEvent::NotificationPrefsUpdated { prefs } => {
                ctx.notification_prefs.set(*prefs);
            }
            WsServerEvent::MessageCreated { message } if message.parent_id.is_none() => {
                let is_self = ctx
                    .session
                    .try_get_untracked()
                    .flatten()
                    .is_some_and(|s| s.user.id == message.author.id);
                if !is_self && ctx.route.try_get_untracked() != Some(Route::Discuss) {
                    ctx.unread_chat_count.update(|c| *c += 1);
                }
            }
            WsServerEvent::ChannelReadUpdated { .. }
                if ctx.route.try_get_untracked() != Some(Route::Discuss) =>
            {
                spawn_local(async move {
                    if let Ok(resp) =
                        crate::api::api_get::<ChannelsResponse>("/api/hub/chat/channels").await
                    {
                        let total: i64 = resp.channels.iter().map(|c| c.unread_count.max(0)).sum();
                        let _ = ctx.unread_chat_count.try_set(total);
                    }
                });
            }
            WsServerEvent::ModerationReportsUpdated { open_count } => {
                ctx.open_reports_count.set(*open_count);
            }
            WsServerEvent::ChannelsUpdated { .. } => {
                spawn_local(async move {
                    if let Ok(resp) =
                        crate::api::api_get::<ChannelsResponse>("/api/hub/chat/channels").await
                    {
                        let total: i64 = resp.channels.iter().map(|c| c.unread_count.max(0)).sum();
                        let _ = ctx.unread_chat_count.try_set(total);
                    }
                });
            }
            WsServerEvent::TubeStatusUpdated { tube } => {
                let changed = ctx
                    .session
                    .with_untracked(|s| s.as_ref().is_some_and(|sess| sess.tube != *tube));
                if changed {
                    let updated = tube.clone();
                    ctx.session.update(|s| {
                        if let Some(sess) = s.as_mut() {
                            sess.tube = updated;
                        }
                    });
                }
                if let Some(tube_ui) = tube_ui {
                    tube_ui.handle_ws_event(&parsed);
                }
            }
            WsServerEvent::TubeProgressUpdated { .. }
            | WsServerEvent::TubePrefsSynced { .. }
            | WsServerEvent::TubeImportProgress { .. }
            | WsServerEvent::TubeSubscriptionsChanged
            | WsServerEvent::TubeImportReviewChanged
            | WsServerEvent::TubePartyUpdated { .. } => {
                if let Some(tube_ui) = tube_ui {
                    tube_ui.handle_ws_event(&parsed);
                }
            }
            WsServerEvent::MusicStatusUpdated { music } => {
                let changed = ctx
                    .session
                    .with_untracked(|s| s.as_ref().is_some_and(|sess| sess.music != *music));
                if changed {
                    let updated = music.clone();
                    ctx.session.update(|s| {
                        if let Some(sess) = s.as_mut() {
                            sess.music = updated;
                        }
                    });
                }
                if let Some(music_ui) = music_ui {
                    music_ui.handle_ws_event(&parsed);
                }
            }
            WsServerEvent::MusicLibraryChanged { .. }
            | WsServerEvent::MusicPlaylistChanged { .. }
            | WsServerEvent::MusicPrefsSynced { .. }
            | WsServerEvent::MusicQueueChanged { .. }
            | WsServerEvent::MusicPartyUpdated { .. }
            | WsServerEvent::MusicActivityChanged => {
                if let Some(music_ui) = music_ui {
                    music_ui.handle_ws_event(&parsed);
                }
            }
            _ => {}
        }

        ctx.ws_event.set(Some((seq, parsed)));
    });

    let onerror = Closure::<dyn FnMut(ErrorEvent)>::new(move |_ev: ErrorEvent| {
        // Browser transitions errored sockets to `onclose`, which drives reconnect.
    });

    let state_close = Rc::clone(&state);
    let onclose = Closure::<dyn FnMut(CloseEvent)>::new(move |ev: CloseEvent| {
        let is_resync_close = ev.code() == WS_CLOSE_RESYNC_CODE;
        let (next_attempt, prev_ws, prev_closures) = {
            let mut guard = state_close.borrow_mut();
            if guard.generation != gen || guard.socket_id != socket_id {
                (None, None, None)
            } else {
                let cur = if is_resync_close {
                    0
                } else {
                    guard.reconnect_attempt
                };
                guard.reconnect_attempt = cur.saturating_add(1);
                (Some(cur), guard.socket.take(), guard.closures.take())
            }
        };
        if let Some(sock) = prev_ws {
            sock.set_onopen(None);
            sock.set_onmessage(None);
            sock.set_onerror(None);
            sock.set_onclose(None);
        }
        drop(prev_closures);

        if let Some(backoff_attempt) = next_attempt {
            let _ = ctx.ws_connected.try_set(false);
            if ctx.session.try_get_untracked().flatten().is_some() {
                // A resync close (4000) needs no session probe, and the reconnect's `onopen`
                // bumps the resync epoch, so pages refetch once rather than twice.
                if !is_resync_close {
                    probe_session_on_ws_close(Rc::clone(&state_close), ctx, gen);
                }
                schedule_reconnect(Rc::clone(&state_close), ctx, gen, backoff_attempt);
            }
        }
    });

    ws.set_onopen(Some(onopen.as_ref().unchecked_ref()));
    ws.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));
    ws.set_onerror(Some(onerror.as_ref().unchecked_ref()));
    ws.set_onclose(Some(onclose.as_ref().unchecked_ref()));

    let (old_socket, old_closures) = {
        let mut guard = state.borrow_mut();
        if guard.generation != gen || guard.socket_id != socket_id {
            (
                Some(ws),
                Some(WsClosures {
                    _onopen: onopen,
                    _onmessage: onmessage,
                    _onerror: onerror,
                    _onclose: onclose,
                }),
            )
        } else {
            let old_s = guard.socket.replace(ws);
            let old_c = guard.closures.replace(WsClosures {
                _onopen: onopen,
                _onmessage: onmessage,
                _onerror: onerror,
                _onclose: onclose,
            });
            (old_s, old_c)
        }
    };

    if let Some(old_ws) = old_socket {
        old_ws.set_onopen(None);
        old_ws.set_onmessage(None);
        old_ws.set_onerror(None);
        old_ws.set_onclose(None);
        let _ = old_ws.close();
    }
    drop(old_closures);
}

fn render_toast_card(ctx: crate::AppContext, item: crate::ToastItem) -> impl IntoView {
    let icon = match item.tone.as_str() {
        "ok" => IconName::Check,
        "warn" => IconName::TriangleAlert,
        "bad" => IconName::CircleAlert,
        _ => IconName::Info,
    };
    let action = item.action_label.zip(item.on_action);
    view! {
        <div
            class="af-toast"
            data-tone=item.tone
            on:mouseenter=move |_| ctx.set_toast_hover_paused(true)
            on:mouseleave=move |_| ctx.set_toast_hover_paused(false)
            on:focusin=move |_| ctx.set_toast_focus_paused(true)
            on:focusout=move |ev| {
                let still_inside = ev
                    .current_target()
                    .and_then(|ct| ct.dyn_into::<web_sys::Node>().ok())
                    .zip(
                        ev.related_target()
                            .and_then(|rt| rt.dyn_into::<web_sys::Node>().ok()),
                    )
                    .is_some_and(|(current, related)| current.contains(Some(&related)));
                if !still_inside {
                    ctx.set_toast_focus_paused(false);
                }
            }
        >
            <span class="af-v2-callout-icon">
                <Icon name=icon class="af-icon--sm" />
            </span>
            <span class="af-toast-msg">{item.message}</span>
            {action.map(|(label, cb)| {
                view! {
                    <button
                        type="button"
                        class="af-v2-btn af-v2-btn--xs"
                        data-tone="accent"
                        on:click=move |_| {
                            let _ = cb.try_run(());
                        }
                    >
                        {label}
                    </button>
                }
            })}
            <button
                type="button"
                class="af-v2-icon-btn af-v2-icon-btn--sm"
                aria-label="Dismiss notification"
                on:click=move |_| ctx.dismiss_toast()
            >
                <Icon name=IconName::X class="af-icon--sm" />
            </button>
        </div>
    }
}

#[component]
fn ToastHost() -> impl IntoView {
    let ctx = crate::app();

    view! {
        <div class="af-toast-host">
            <div role="status" aria-live="polite" aria-atomic="true">
                {move || {
                    ctx.toast
                        .get()
                        .filter(|item| item.tone != "bad")
                        .map(|item| render_toast_card(ctx, item))
                }}
            </div>
            <div role="alert" aria-live="assertive" aria-atomic="true">
                {move || {
                    ctx.toast
                        .get()
                        .filter(|item| item.tone == "bad")
                        .map(|item| render_toast_card(ctx, item))
                }}
            </div>
        </div>
    }
}

/// Return from `/watch` to the previous McHub page when the current history entry came from
/// an in-app non-watch, non-login page, or navigate straight to `/` otherwise.
pub fn navigate_back_from_watch(ctx: AppContext) {
    let has_in_app_previous = ctx
        .can_history_back_from_watch
        .try_get_untracked()
        .unwrap_or(false);
    if has_in_app_previous {
        if let Some(history) = web_sys::window().and_then(|w| w.history().ok()) {
            if history.length().unwrap_or(0) > 1 && history.back().is_ok() {
                return;
            }
        }
    }
    ctx.navigate("/");
}

#[component]
fn AuthenticatedShell() -> impl IntoView {
    let ctx = crate::app();
    // Shared 3-player exclusivity & Media Session lease coordinator.
    let _playback_arbiter = crate::playback_arbiter::provide_playback_arbiter();
    // One YouTube and one Music player context per signed-in shell.
    let tube_ui = crate::tube::provide_tube_context();
    let music_ui = crate::music::provide_music_context();
    crate::music::library_side::provide_library_side();
    ctx.set_music_ui(Some(music_ui));
    on_cleanup(move || ctx.set_music_ui(None));
    let is_immersive = Memo::new(move |_| ctx.route.get().is_immersive());
    let ws_state = StoredValue::new_local(Rc::new(RefCell::new(WsManagerState::new(
        Some(tube_ui),
        Some(music_ui),
    ))));
    let ops_drawer_open = RwSignal::new(false);
    let ops_initial_tab = RwSignal::new(None::<crate::admin_pulse::OpsTab>);
    let sessions_modal_open = RwSignal::new(false);
    let notif_settings_open = RwSignal::new(false);
    let your_data_open = RwSignal::new(false);
    let command_palette_open = RwSignal::new(false);
    let devices_open = RwSignal::new(false);
    let online = RwSignal::new(
        web_sys::window()
            .map(|w| w.navigator().on_line())
            .unwrap_or(true),
    );
    let online_handle = window_event_listener(leptos::ev::online, move |_| {
        let _ = online.try_set(true);
    });
    let offline_handle = window_event_listener(leptos::ev::offline, move |_| {
        let _ = online.try_set(false);
    });
    on_cleanup(move || {
        online_handle.remove();
        offline_handle.remove();
    });
    let account_open = RwSignal::new(false);
    let devices_popover_ref = NodeRef::<leptos::html::Div>::new();
    let account_popover_ref = NodeRef::<leptos::html::Div>::new();
    let signout_confirm = RwSignal::new(false);
    let pruned_devices = RwSignal::new(load_pruned_devices());
    let show_offline_strip = RwSignal::new(false);
    let offline_timer_seq = RwSignal::new(0u64);
    // Phone top bar: set once the page's own H1 has scrolled out of view. Until
    // then CSS shows the brand mark in place of the title, which would repeat
    // the H1 a line below. A new route starts back at the top.
    let past_page_title = RwSignal::new(false);
    Effect::new(move |_| {
        ctx.route.track();
        past_page_title.set(false);
    });

    // Fine-grained session memos so Seerr status updates never remount Account menu or AdminOpsDrawer (P-12).
    let is_admin_memo = Memo::new(move |_| {
        ctx.session
            .with(|s| s.as_ref().is_some_and(|x| x.user.is_admin))
    });
    let session_user_memo =
        Memo::new(move |_| ctx.session.with(|s| s.as_ref().map(|x| x.user.clone())));
    // Server-wide YouTube and Music switches + user access.
    let tube_allowed = Memo::new(move |_| {
        ctx.session
            .with(|s| s.as_ref().is_some_and(|x| x.tube.allowed))
    });
    let music_allowed = Memo::new(move |_| {
        ctx.session
            .with(|s| s.as_ref().is_some_and(|x| x.music.allowed))
    });
    let tube_mode = Memo::new(move |_| tube_ui.mode.get());
    let music_mode = Memo::new(move |_| music_ui.mode.get());
    let chat_badge = Memo::new(move |_| {
        let unread = ctx.unread_chat_count.get();
        ctx.notifications
            .with(|notifs| compute_chat_badge(notifs, unread))
    });

    // Track dual-segment foldables (`data-fold="dual"`) and refresh device profile on resize.
    update_fold_dom_and_profile(ctx);
    crate::dialog::use_debounced_resize(100, move || {
        update_fold_dom_and_profile(ctx);
    });

    // Dismiss shell popovers when entering `/watch`.
    Effect::new(move |_| {
        if is_immersive.get() {
            devices_open.set(false);
            account_open.set(false);
            signout_confirm.set(false);
            command_palette_open.set(false);
            ctx.notif_popover_open.set(false);
        }
    });

    // Keep all three header popovers mutually exclusive even under keyboard activation (V-NEON-30).
    Effect::new(move |_| {
        if ctx.notif_popover_open.get() {
            devices_open.set(false);
            account_open.set(false);
            signout_confirm.set(false);
        }
    });

    // Move focus into the connected devices popover when it opens.
    Effect::new(move |prev: Option<bool>| {
        let is_open = devices_open.get();
        if is_open && prev != Some(true) {
            schedule_popover_focus(devices_open, devices_popover_ref, None);
        }
        is_open
    });

    // Move focus into the account menu on open and reset sign-out confirmation on close.
    Effect::new(move |prev: Option<bool>| {
        let is_open = account_open.get();
        if is_open && prev != Some(true) {
            schedule_popover_focus(account_open, account_popover_ref, None);
        } else if !is_open {
            signout_confirm.set(false);
        }
        is_open
    });

    // Show slim offline/reconnecting strip if WS remains disconnected for > 3s (V-NEON-36).
    Effect::new(move |_| {
        let connected = ctx.ws_connected.get();
        let seq = offline_timer_seq.get_untracked().wrapping_add(1);
        offline_timer_seq.set(seq);
        if connected {
            let was_showing = show_offline_strip.get_untracked();
            show_offline_strip.set(false);
            let suppress_toast = ctx.server_updated_version.with_untracked(Option::is_some)
                || crate::read_storage("mchub-active-update-op")
                    .is_some_and(|s| !s.trim().is_empty())
                || ctx.toast.with_untracked(|t| {
                    t.as_ref()
                        .is_some_and(|item| item.action_label.is_some() || item.tone != "ok")
                });
            if was_showing && !suppress_toast {
                ctx.show_toast("ok", "Back online.");
            }
        } else {
            spawn_local(async move {
                TimeoutFuture::new(3_000).await;
                if offline_timer_seq.try_get_untracked() == Some(seq)
                    && !ctx.ws_connected.try_get_untracked().unwrap_or(true)
                    && ctx.session.try_get_untracked().flatten().is_some()
                {
                    let _ = show_offline_strip.try_set(true);
                }
            });
        }
    });

    // Close header popovers on Escape (restoring trigger focus) + global quick-search shortcuts (V-NEON-30, V-NEON-34).
    let keydown_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        let key = ev.key();
        if key == "Escape" {
            if devices_open.try_get_untracked().unwrap_or(false) {
                devices_open.set(false);
                focus_by_id("header-sync-btn");
                return;
            }
            if account_open.try_get_untracked().unwrap_or(false) {
                account_open.set(false);
                focus_by_id("header-account-btn");
                return;
            }
            return;
        }

        if (ev.meta_key() || ev.ctrl_key())
            && !ev.alt_key()
            && !ev.is_composing()
            && key.eq_ignore_ascii_case("k")
            && !ctx.route.get_untracked().is_immersive()
        {
            let palette_already_open = command_palette_open.try_get_untracked().unwrap_or(false);
            let other_modal_open = !palette_already_open
                && web_sys::window()
                    .and_then(|w| w.document())
                    .and_then(|d| {
                        d.query_selector(r#"[aria-modal="true"]:not(.mh-palette-dialog)"#)
                            .ok()
                    })
                    .flatten()
                    .is_some();
            if other_modal_open {
                return;
            }
            ev.prevent_default();
            devices_open.set(false);
            account_open.set(false);
            ctx.notif_popover_open.set(false);
            command_palette_open.update(|v| *v = !*v);
            return;
        }

        if key == "/"
            && !ev.meta_key()
            && !ev.ctrl_key()
            && !ev.alt_key()
            && !ctx.route.get_untracked().is_immersive()
            && !command_palette_open.try_get_untracked().unwrap_or(false)
            && !is_text_input_focused()
        {
            ev.prevent_default();
            if !focus_page_search(ctx.route.get_untracked()) {
                devices_open.set(false);
                account_open.set(false);
                ctx.notif_popover_open.set(false);
                command_palette_open.set(true);
            }
        }
    });
    on_cleanup(move || keydown_handle.remove());

    let outside_handle = window_event_listener(leptos::ev::pointerdown, move |ev| {
        if devices_open.try_get_untracked().unwrap_or(false)
            && !event_within(&ev, ".af-header-sync-wrap")
        {
            devices_open.set(false);
        }
        if account_open.try_get_untracked().unwrap_or(false)
            && !event_within(&ev, ".af-header-account-wrap")
        {
            account_open.set(false);
        }
    });
    on_cleanup(move || outside_handle.remove());

    // Maintain one WebSocket lifecycle bound to the authenticated user session.
    let active_user_id =
        Memo::new(move |_| ctx.session.with(|s| s.as_ref().map(|x| x.user.id.clone())));
    Effect::new(move |_| {
        let user_id = active_user_id.get();
        crate::player::clear_pending_player_prefs_sync();
        ws_state.with_value(|st| {
            if user_id.is_some() {
                close_active_socket(st, true);
                let gen = st.borrow().generation;
                connect_ws(Rc::clone(st), ctx, gen, 0);
            } else {
                close_active_socket(st, true);
                ctx.ws_connected.set(false);
            }
        });
        if user_id.is_some() {
            ctx.hydrate_hub_chrome();
        }
    });

    // Reconnect (or re-check the socket) as soon as the tab is shown again, restored from the
    // back/forward cache, or back online, instead of waiting out a timer the browser throttled.
    let wake_listeners = StoredValue::new_local(Vec::<gloo_events::EventListener>::new());
    if let Some(window) = web_sys::window() {
        let mut listeners = Vec::with_capacity(3);
        if let Some(document) = window.document() {
            let doc = document.clone();
            listeners.push(gloo_events::EventListener::new(
                &document,
                "visibilitychange",
                move |_| {
                    if doc.visibility_state() == web_sys::VisibilityState::Visible {
                        ws_state.with_value(|st| wake_ws(st, ctx));
                    }
                },
            ));
        }
        for event in ["online", "pageshow"] {
            listeners.push(gloo_events::EventListener::new(&window, event, move |_| {
                ws_state.with_value(|st| wake_ws(st, ctx));
            }));
        }
        wake_listeners.set_value(listeners);
    }
    on_cleanup(move || wake_listeners.set_value(Vec::new()));

    // Keep localStorage player-prefs cache hydrated from server snapshots/updates without
    // overriding pending local edits or device-local hardware settings. The memo keeps
    // unrelated workspace changes (route, search, filters) from rewriting storage.
    let synced_player_prefs = Memo::new(move |_| ctx.workspace_state.with(|ws| ws.player_prefs));
    Effect::new(move |_| {
        if let Some(prefs) = synced_player_prefs.get() {
            if !ctx.has_pending_player_prefs() && !crate::player::has_pending_player_prefs_sync() {
                crate::player::apply_synced_player_prefs_to_local_storage(&prefs);
            }
        }
    });

    // Re-hydrate notifications, announcements, unread counts, and session/Seerr status on WS resync.
    let initial_resync_epoch = ctx.resync_epoch.get_untracked();
    let last_resync_epoch = RwSignal::new(initial_resync_epoch);
    Effect::new(move |_| {
        let epoch = ctx.resync_epoch.get();
        if epoch == last_resync_epoch.get_untracked() {
            return;
        }
        last_resync_epoch.set(epoch);
        if ctx.session.get_untracked().is_some() {
            ctx.refresh_session();
            ctx.resync_hub_chrome();
        }
    });

    // Forward queued outbound client WS events published via `ctx.send_ws(...)`.
    Effect::new(move |_| {
        let _ = ctx.ws_out_seq().get();
        let events = ctx.take_ws_outbound();
        if events.is_empty() {
            return;
        }
        let ws_opt = ws_state.with_value(|st| st.borrow().socket.clone());
        if let Some(ws) = ws_opt {
            if ws.ready_state() == WebSocket::OPEN {
                for evt in events {
                    if let Ok(json) = serde_json::to_string(&evt) {
                        if ws.send_with_str(&json).is_err() {
                            break;
                        }
                    }
                }
            }
        }
    });

    // Cleanly disconnect when the shell unmounts.
    on_cleanup(move || {
        ws_state.with_value(|st| close_active_socket(st, true));
        ctx.ws_connected.set(false);
    });

    let toggle_sidebar = move |_| {
        ctx.sidebar_expanded.update(|v| *v = !*v);
    };

    let instance_host = Memo::new(move |_| {
        ctx.config
            .with(|c| instance_host_info(c.as_ref().map(|cfg| cfg.public_url.as_str())))
    });

    let app_version_label = Memo::new(move |_| {
        let raw = ctx
            .config
            .with(|c| {
                c.as_ref()
                    .and_then(|cfg| cfg.version.clone())
                    .filter(|v| !v.trim().is_empty())
            })
            .unwrap_or_else(|| crate::WEB_VERSION.to_string());
        let trimmed = raw.trim();
        let stripped = trimmed.strip_prefix('v').unwrap_or(trimmed);
        format!("v{stripped}")
    });

    let retry_ws_reconnect = move |_| {
        ws_state.with_value(|st| {
            close_active_socket(st, false);
            let gen = st.borrow().generation;
            connect_ws(Rc::clone(st), ctx, gen, 0);
        });
    };

    // Sidebar rail row: flush edge-to-edge button with accent selection bar.
    let nav_row = move |target: Route, path: &'static str, icon: IconName, extra: &'static str| {
        let label = target.title();
        let short_label = target.short_title();
        view! {
            <button
                type="button"
                class=move || {
                    if ctx.route.get() == target {
                        format!("af-nav-button {extra} af-nav-active")
                    } else {
                        format!("af-nav-button {extra}")
                    }
                }
                aria-current=move || (ctx.route.get() == target).then_some("page")
                aria-label=move || {
                    let count = ctx.open_issues_count.get();
                    let chat_unread = ctx.unread_chat_count.get();
                    if target == Route::Issues && count > 0 {
                        format!("{label}, {count} open")
                    } else if target == Route::Discuss && chat_unread > 0 {
                        format!("{label}, {chat_unread} unread")
                    } else {
                        label.to_string()
                    }
                }
                title=label
                on:click=move |_| ctx.navigate(path)
            >
                <span class="af-nav-icon">
                    <Icon name=icon />
                </span>
                <span class="af-nav-label af-nav-label--full">{label}</span>
                <span class="af-nav-label af-nav-label--short" aria-hidden="true">{short_label}</span>
                {(target == Route::Discuss).then(|| {
                    view! {
                        {move || {
                            (ctx.unread_chat_count.get() > 0).then(|| {
                                view! {
                                    <span class="af-nav-dot" aria-hidden="true"></span>
                                }
                            })
                        }}
                    }
                })}
                {(target == Route::Issues).then(|| {
                    view! {
                        {move || {
                            let count = ctx.open_issues_count.get();
                            (count > 0).then(|| {
                                let text = if count > 99 {
                                    "99+".to_string()
                                } else {
                                    count.to_string()
                                };
                                view! {
                                    <span class="af-nav-count" aria-hidden="true">{text}</span>
                                }
                            })
                        }}
                    }
                })}
            </button>
        }
    };

    view! {
        <div class=move || shell_class(is_immersive.get(), tube_mode.get(), music_mode.get()) data-ui="v2">
            <Show when=move || !is_immersive.get()>
            <a class="af-skip-link" href="#main-content">"Skip to content"</a>
            <aside
                class=move || {
                    if ctx.sidebar_expanded.get() {
                        "af-sidebar af-sidebar-expanded"
                    } else {
                        "af-sidebar"
                    }
                }
                aria-label="Workspace navigation"
            >
                <div class="af-sidebar-logo">
                    <button
                        type="button"
                        class="af-logo-button"
                        title="McHub home"
                        aria-label="McHub home"
                        on:click=move |_| ctx.navigate("/")
                    >
                        <img
                            class="af-logo-mark"
                            src="/icon.svg"
                            alt=""
                            width="28"
                            height="28"
                        />
                        <span class="af-logo-copy">
                            <span class="af-logo-title">"McHub"</span>
                            <span class=move || {
                                if instance_host.get().1 {
                                    "af-logo-sub af-logo-sub--mono"
                                } else {
                                    "af-logo-sub"
                                }
                            }>
                                {move || instance_host.get().0}
                            </span>
                        </span>
                    </button>
                </div>

                <nav class="af-sidebar-nav" aria-label="Primary">
                    {nav_row(Route::Home, "/", IconName::Home, "af-nav-home")}
                    {nav_row(Route::Library, "/library", IconName::Library, "af-nav-library")}
                    {move || {
                        music_allowed.get().then(|| {
                            nav_row(Route::Music, "/music", IconName::Music, "af-nav-music")
                        })
                    }}
                    {move || {
                        tube_allowed.get().then(|| {
                            nav_row(Route::Tube, "/feed/subscriptions", IconName::Play, "af-nav-tube")
                        })
                    }}
                    {nav_row(Route::Epg, "/epg", IconName::Calendar, "af-nav-epg")}
                    {nav_row(Route::Requests, "/requests", IconName::Compass, "af-nav-seerr")}
                    {nav_row(Route::Discuss, "/discuss", IconName::MessageSquare, "af-nav-discuss")}
                    {nav_row(Route::Issues, "/issues", IconName::CircleAlert, "af-nav-issues")}
                    {nav_row(Route::Guide, "/guide", IconName::BookOpen, "af-nav-guide")}
                </nav>

                <div class="af-sidebar-footer">
                    <button
                        type="button"
                        class="af-nav-button af-nav-collapse"
                        aria-label=move || {
                            if ctx.sidebar_expanded.get() {
                                "Collapse sidebar"
                            } else {
                                "Expand sidebar"
                            }
                        }
                        aria-expanded=move || ctx.sidebar_expanded.get().to_string()
                        title=move || {
                            if ctx.sidebar_expanded.get() {
                                "Collapse sidebar"
                            } else {
                                "Expand sidebar"
                            }
                        }
                        on:click=toggle_sidebar
                    >
                        <span class="af-nav-icon">
                            {move || {
                                // The panel glyph with its arrow, at the rail icons' size: a bare
                                // chevron read smaller than its neighbours in the collapsed rail.
                                if ctx.sidebar_expanded.get() {
                                    view! { <Icon name=IconName::PanelLeftClose /> }.into_any()
                                } else {
                                    view! { <Icon name=IconName::PanelLeftOpen /> }.into_any()
                                }
                            }}
                        </span>
                        <span class="af-nav-label">
                            {move || if ctx.sidebar_expanded.get() { "Collapse" } else { "Expand" }}
                        </span>
                    </button>
                    <button
                        type="button"
                        class="af-nav-button"
                        aria-pressed=move || ctx.is_light().to_string()
                        aria-label=move || {
                            if ctx.is_light() {
                                "Switch to dark mode"
                            } else {
                                "Switch to light mode"
                            }
                        }
                        title=move || {
                            if ctx.is_light() {
                                "Switch to dark mode"
                            } else {
                                "Switch to light mode"
                            }
                        }
                        on:click=move |_| ctx.toggle_theme()
                    >
                        <span class="af-nav-icon">
                            {move || {
                                if ctx.is_light() {
                                    view! { <Icon name=IconName::Sun /> }.into_any()
                                } else {
                                    view! { <Icon name=IconName::Moon /> }.into_any()
                                }
                            }}
                        </span>
                        <span class="af-nav-label af-nav-label--full">
                            {move || if ctx.is_light() { "Light mode" } else { "Dark mode" }}
                        </span>
                        <span class="af-nav-label af-nav-label--short" aria-hidden="true">
                            {move || if ctx.is_light() { "Light" } else { "Dark" }}
                        </span>
                    </button>
                    {move || {
                        if is_admin_memo.get() {
                            view! {
                                <button
                                    type="button"
                                    class="af-sidebar-version af-sidebar-version--btn"
                                    aria-label=move || match ctx.update_available_tag.get() {
                                        Some(tag) => format!(
                                            "McHub {}, update {tag} available. Open updates.",
                                            app_version_label.get()
                                        ),
                                        None => format!(
                                            "McHub {}. Open system updates.",
                                            app_version_label.get()
                                        ),
                                    }
                                    title=move || match ctx.update_available_tag.get() {
                                        Some(tag) => format!("Update {tag} available"),
                                        None => "System updates".to_string(),
                                    }
                                    on:click=move |_| {
                                        devices_open.set(false);
                                        account_open.set(false);
                                        ctx.notif_popover_open.set(false);
                                        ops_initial_tab
                                            .set(Some(crate::admin_pulse::OpsTab::Updates));
                                        ops_drawer_open.set(true);
                                    }
                                >
                                    <span>{move || app_version_label.get()}</span>
                                    {move || {
                                        ctx.update_available_tag.with(Option::is_some).then(|| {
                                            view! { <span class="mh-ops-update-dot" aria-hidden="true"></span> }
                                        })
                                    }}
                                </button>
                            }
                            .into_any()
                        } else {
                            view! {
                                <span class="af-sidebar-version">
                                    {move || app_version_label.get()}
                                </span>
                            }
                            .into_any()
                        }
                    }}
                </div>
            </aside>
            </Show>

            <div class=move || {
                if past_page_title.get() {
                    "af-shell-main af-shell-main--past-title"
                } else {
                    "af-shell-main"
                }
            }>
                <Show when=move || !is_immersive.get()>
                <header class="af-header">
                    // On phones the brand (mark and name) stands in for the section name
                    // while the page's own H1 is in view, so the two never repeat each
                    // other (see past_page_title and the .af-header-mark rules).
                    <div class="af-header-heading">
                        <img
                            class="af-header-mark"
                            src="/icon.svg"
                            alt=""
                            width="24"
                            height="24"
                        />
                        <span class="af-header-brand" aria-hidden="true">"McHub"</span>
                        <span class="af-header-title">{move || ctx.route.get().title()}</span>
                    </div>

                    <div class="af-header-actions">
                        <crate::command_palette::CommandPaletteTrigger open=command_palette_open />
                        <div class="mh-pop-wrap af-header-sync-wrap">
                            <button
                                id="header-sync-btn"
                                type="button"
                                class="af-header-sync-btn"
                                aria-haspopup="dialog"
                                aria-expanded=move || devices_open.get().to_string()
                                aria-label=move || {
                                    if !online.get() {
                                        "Connected devices: offline".to_string()
                                    } else if ctx.ws_connected.get() {
                                        let online_count = ctx
                                            .connected_devices
                                            .with(|list| list.iter().filter(|d| d.online).count());
                                        if online_count > 1 {
                                            format!("Connected devices: synced, {online_count} online")
                                        } else {
                                            "Connected devices: synced".to_string()
                                        }
                                    } else {
                                        "Connected devices: reconnecting".to_string()
                                    }
                                }
                                title=move || {
                                    if !online.get() {
                                        "This device is offline"
                                    } else if ctx.ws_connected.get() {
                                        "Connected devices and live sync"
                                    } else {
                                        "Reconnecting to live sync"
                                    }
                                }
                                on:click=move |_| {
                                    account_open.set(false);
                                    ctx.notif_popover_open.set(false);
                                    devices_open.update(|v| *v = !*v);
                                }
                            >
                                {move || {
                                    if !online.get() {
                                        // The connection may take a minute to notice.
                                        view! {
                                            <Dot tone="neutral" />
                                            <Icon name=IconName::Smartphone class="af-icon--sm af-header-sync-icon" />
                                            <span class="af-header-btn-label">"Offline"</span>
                                        }
                                        .into_any()
                                    } else if ctx.ws_connected.get() {
                                        let online_count = ctx
                                            .connected_devices
                                            .with(|list| list.iter().filter(|d| d.online).count());
                                        let label = if online_count > 1 {
                                            format!("{online_count} devices")
                                        } else {
                                            "Synced".to_string()
                                        };
                                        view! {
                                            <Dot tone="ok" />
                                            <Icon name=IconName::Smartphone class="af-icon--sm af-header-sync-icon" />
                                            <span class="af-header-btn-label">{label}</span>
                                        }
                                        .into_any()
                                    } else {
                                        view! {
                                            <Dot tone="warn" />
                                            <Icon name=IconName::Smartphone class="af-icon--sm af-header-sync-icon" />
                                            <span class="af-header-btn-label">"Reconnecting"</span>
                                        }
                                        .into_any()
                                    }
                                }}
                            </button>

                            <Show when=move || devices_open.get()>
                                <div
                                    node_ref=devices_popover_ref
                                    tabindex="-1"
                                    class="mh-popover mh-devices-popover"
                                    role="dialog"
                                    aria-label="Connected devices"
                                    on:keydown=move |ev| {
                                        if let Some(el) = devices_popover_ref.get_untracked() {
                                            handle_popover_keydown(
                                                &ev,
                                                el.as_ref(),
                                                devices_open,
                                                "header-sync-btn",
                                            );
                                        }
                                    }
                                >
                                    <div class="mh-devices-head">
                                        <span class="mh-devices-title">"Your devices"</span>
                                        {move || {
                                            ctx.last_remote_sync_label.get().map(|from| {
                                                view! {
                                                    <span class="mh-devices-sub">
                                                        {format!("Synced with {from}")}
                                                    </span>
                                                }
                                            })
                                        }}
                                    </div>

                                    <div class="mh-devices-list af-v2-scroll">
                                        {move || {
                                            let local_id = ctx.local_device_id();
                                            let current_path = ctx.path.get();
                                            let devices = ctx.connected_devices.get();
                                            let pruned = pruned_devices.get();

                                            if devices.is_empty() {
                                                let my_label = ctx.device_label.get();
                                                let my_icon = device_icon(ctx.device_form_factor.get());
                                                let my_route = ctx.route.get().title();
                                                return view! {
                                                    <div class="mh-device-row mh-device-row--self">
                                                        <span class="mh-device-icon">
                                                            <Icon name=my_icon class="af-icon--sm" />
                                                        </span>
                                                        <div class="mh-device-copy">
                                                            <div class="mh-device-name">
                                                                <span>{my_label}</span>
                                                                <Chip tone="accent" xs=true>"This device"</Chip>
                                                            </div>
                                                            <div class="mh-device-meta">
                                                                <Dot tone="ok" />
                                                                <span>{my_route}</span>
                                                            </div>
                                                        </div>
                                                    </div>
                                                }
                                                .into_any();
                                            }

                                            let mut online_list: Vec<ConnectedDevice> = Vec::new();
                                            let mut offline_list: Vec<ConnectedDevice> = Vec::new();
                                            for dev in devices {
                                                let is_self = dev.device_id == local_id;
                                                if dev.online || is_self {
                                                    online_list.push(dev);
                                                } else if pruned.get(&dev.device_id)
                                                    != Some(&dev.last_seen_at)
                                                {
                                                    offline_list.push(dev);
                                                }
                                            }
                                            online_list.sort_by(|a, b| {
                                                let a_self = a.device_id == local_id;
                                                let b_self = b.device_id == local_id;
                                                b_self
                                                    .cmp(&a_self)
                                                    .then_with(|| b.last_seen_at.cmp(&a.last_seen_at))
                                            });
                                            offline_list.sort_by(|a, b| {
                                                b.last_seen_at.cmp(&a.last_seen_at)
                                            });

                                            let render_online_row = |dev: ConnectedDevice| {
                                                let is_self = dev.device_id == local_id;
                                                let row_cls = if is_self {
                                                    "mh-device-row mh-device-row--self"
                                                } else {
                                                    "mh-device-row"
                                                };
                                                let icon = device_icon(dev.form_factor);
                                                let summary = if dev.active_summary.trim().is_empty() {
                                                    Route::from_path(&dev.active_path).title().to_string()
                                                } else {
                                                    dev.active_summary.clone()
                                                };
                                                let jump_path = (!is_self
                                                    && !dev.active_path.is_empty()
                                                    && dev.active_path != current_path
                                                    && dev.active_path != "/login")
                                                    .then(|| dev.active_path.clone());
                                                let status_tone = if dev.online || is_self {
                                                    "ok"
                                                } else {
                                                    "neutral"
                                                };

                                                view! {
                                                    <div class=row_cls>
                                                        <span class="mh-device-icon">
                                                            <Icon name=icon class="af-icon--sm" />
                                                        </span>
                                                        <div class="mh-device-copy">
                                                            <div class="mh-device-name">
                                                                <span>{dev.device_label}</span>
                                                                {is_self.then(|| view! {
                                                                    <Chip tone="accent" xs=true>"This device"</Chip>
                                                                })}
                                                            </div>
                                                            <div class="mh-device-meta">
                                                                <Dot tone=status_tone />
                                                                <span>{summary}</span>
                                                            </div>
                                                        </div>
                                                        {jump_path.map(|target| {
                                                            view! {
                                                                <button
                                                                    type="button"
                                                                    class="af-v2-btn af-v2-btn--xs"
                                                                    on:click=move |_| {
                                                                        devices_open.set(false);
                                                                        ctx.navigate(&target);
                                                                    }
                                                                >
                                                                    "Jump here"
                                                                </button>
                                                            }
                                                        })}
                                                    </div>
                                                }
                                            };

                                            let offline_count = offline_list.len();
                                            let offline_ids_for_clear: Vec<(String, String)> =
                                                offline_list
                                                    .iter()
                                                    .map(|d| (d.device_id.clone(), d.last_seen_at.clone()))
                                                    .collect();
                                            let latest_jumpable_offline_id = offline_list
                                                .iter()
                                                .find(|d| {
                                                    !d.active_path.is_empty()
                                                        && d.active_path != "/"
                                                        && d.active_path != current_path
                                                        && d.active_path != "/login"
                                                })
                                                .map(|d| d.device_id.clone());

                                            view! {
                                                <>
                                                    {online_list
                                                        .into_iter()
                                                        .map(render_online_row)
                                                        .collect_view()}
                                                    {(offline_count > 0).then(|| {
                                                        let clear_entries = offline_ids_for_clear.clone();
                                                        view! {
                                                            <details class="mh-devices-offline">
                                                                <summary class="mh-devices-offline-summary">
                                                                    <Icon name=IconName::ChevronRight class="af-icon--sm mh-devices-offline-chev" />
                                                                    <span>{format!("Offline sessions ({offline_count})")}</span>
                                                                </summary>
                                                                <div class="mh-devices-offline-body">
                                                                    <div class="mh-devices-offline-bar">
                                                                        <span class="mh-devices-sub">"Previous browser sessions"</span>
                                                                        <button
                                                                            type="button"
                                                                            class="af-v2-btn af-v2-btn--xs"
                                                                            data-variant="ghost"
                                                                            on:click=move |_| {
                                                                                pruned_devices.update(|map| {
                                                                                    for (id, seen) in &clear_entries {
                                                                                        map.insert(id.clone(), seen.clone());
                                                                                    }
                                                                                    save_pruned_devices(map);
                                                                                });
                                                                                schedule_popover_focus(
                                                                                    devices_open,
                                                                                    devices_popover_ref,
                                                                                    None,
                                                                                );
                                                                            }
                                                                        >
                                                                            "Clear offline"
                                                                        </button>
                                                                    </div>
                                                                    {offline_list
                                                                        .into_iter()
                                                                        .map(|dev| {
                                                                            let icon = device_icon(dev.form_factor);
                                                                            let summary = if dev.active_summary.trim().is_empty() {
                                                                                Route::from_path(&dev.active_path).title().to_string()
                                                                            } else {
                                                                                dev.active_summary.clone()
                                                                            };
                                                                            let rel = fmt_relative_time(&dev.last_seen_at);
                                                                            let status_text = if rel == "—" {
                                                                                format!("Offline · {summary}")
                                                                            } else {
                                                                                format!("Offline · {rel} · {summary}")
                                                                            };
                                                                            let jump_path = (latest_jumpable_offline_id
                                                                                .as_deref()
                                                                                == Some(dev.device_id.as_str()))
                                                                                .then(|| dev.active_path.clone());
                                                                            let remove_id = dev.device_id.clone();
                                                                            let remove_seen = dev.last_seen_at.clone();
                                                                            let remove_aria = format!("Remove {}", dev.device_label);

                                                                            view! {
                                                                                <div class="mh-device-row">
                                                                                    <span class="mh-device-icon">
                                                                                        <Icon name=icon class="af-icon--sm" />
                                                                                    </span>
                                                                                    <div class="mh-device-copy">
                                                                                        <div class="mh-device-name">
                                                                                            <span>{dev.device_label}</span>
                                                                                        </div>
                                                                                        <div class="mh-device-meta">
                                                                                            <Dot tone="neutral" />
                                                                                            <span>{status_text}</span>
                                                                                        </div>
                                                                                    </div>
                                                                                    <div class="mh-device-row-actions">
                                                                                        {jump_path.map(|target| {
                                                                                            view! {
                                                                                                <button
                                                                                                    type="button"
                                                                                                    class="af-v2-btn af-v2-btn--xs"
                                                                                                    on:click=move |_| {
                                                                                                        devices_open.set(false);
                                                                                                        ctx.navigate(&target);
                                                                                                    }
                                                                                                >
                                                                                                    "Jump here"
                                                                                                </button>
                                                                                            }
                                                                                        })}
                                                                                        <button
                                                                                            type="button"
                                                                                            class="af-v2-icon-btn af-v2-icon-btn--sm"
                                                                                            data-variant="ghost"
                                                                                            aria-label=remove_aria
                                                                                            title="Remove offline session"
                                                                                            on:click=move |_| {
                                                                                                pruned_devices.update(|map| {
                                                                                                    map.insert(remove_id.clone(), remove_seen.clone());
                                                                                                    save_pruned_devices(map);
                                                                                                });
                                                                                                schedule_popover_focus(
                                                                                                    devices_open,
                                                                                                    devices_popover_ref,
                                                                                                    None,
                                                                                                );
                                                                                            }
                                                                                        >
                                                                                            <Icon name=IconName::X class="af-icon--sm" />
                                                                                        </button>
                                                                                    </div>
                                                                                </div>
                                                                            }
                                                                        })
                                                                        .collect_view()}
                                                                </div>
                                                            </details>
                                                        }
                                                    })}
                                                </>
                                            }
                                            .into_any()
                                        }}
                                    </div>

                                    <button
                                        type="button"
                                        class="mh-device-toggle-row"
                                        aria-pressed=move || ctx.follow_live_devices.get().to_string()
                                        on:click=move |_| {
                                            let next = !ctx.follow_live_devices.get_untracked();
                                            ctx.set_follow_live_devices(next);
                                        }
                                    >
                                        <span class="mh-device-toggle-copy">
                                            <span class="mh-device-toggle-title">"Live device mirror"</span>
                                            <span class="mh-device-toggle-hint">
                                                "This device follows the pages you open on your other devices"
                                            </span>
                                        </span>
                                        <span
                                            class=move || {
                                                if ctx.follow_live_devices.get() {
                                                    "mh-switch mh-switch--sm mh-switch--on"
                                                } else {
                                                    "mh-switch mh-switch--sm"
                                                }
                                            }
                                            aria-hidden="true"
                                        >
                                            <span class="mh-switch-thumb"></span>
                                        </span>
                                    </button>
                                </div>
                            </Show>
                        </div>

                        <button
                            type="button"
                            class="af-header-qc-btn"
                            aria-label="Connect TV"
                            title="Connect TV with a 6-digit code"
                            on:click=move |_| {
                                devices_open.set(false);
                                account_open.set(false);
                                ctx.notif_popover_open.set(false);
                                ctx.quick_connect_open.set(true);
                            }
                        >
                            <Icon name=IconName::Tv class="af-icon--sm" />
                            <span class="af-header-btn-label">"Connect TV"</span>
                        </button>

                        <button
                            type="button"
                            class=move || {
                                if ctx.is_large_text() {
                                    "af-header-text-btn af-header-text-btn--active"
                                } else {
                                    "af-header-text-btn"
                                }
                            }
                            aria-label="Larger text"
                            aria-pressed=move || ctx.is_large_text().to_string()
                            title=move || {
                                if ctx.is_large_text() {
                                    "Switch to standard text size"
                                } else {
                                    "Switch to larger text size"
                                }
                            }
                            on:click=move |_| ctx.toggle_text_size()
                        >
                            <Icon name=IconName::ALargeSmall class="af-icon--sm" />
                            <span class="af-header-btn-label">"Text size"</span>
                        </button>

                        {move || {
                            is_admin_memo.get().then(|| {
                                view! {
                                    <button
                                        id="header-admin-ops-btn"
                                        type="button"
                                        class="af-header-admin-btn"
                                        aria-label=move || {
                                            let reports = ctx.open_reports_count.get();
                                            let upd = ctx.update_available_tag.get();
                                            match (reports > 0, upd) {
                                                (true, Some(tag)) => format!(
                                                    "Admin Operations, {reports} open reports, update {tag} available"
                                                ),
                                                (true, None) => format!(
                                                    "Admin Operations, {reports} open reports"
                                                ),
                                                (false, Some(tag)) => format!(
                                                    "Admin Operations, update {tag} available"
                                                ),
                                                (false, None) => "Admin Operations".to_string(),
                                            }
                                        }
                                        title="Admin Operations"
                                        on:click=move |_| {
                                            devices_open.set(false);
                                            account_open.set(false);
                                            ctx.notif_popover_open.set(false);
                                            if ctx.open_reports_count.get_untracked() == 0
                                                && ctx.update_available_tag.with_untracked(Option::is_some)
                                            {
                                                ops_initial_tab.set(Some(crate::admin_pulse::OpsTab::Updates));
                                            }
                                            ops_drawer_open.set(true);
                                        }
                                    >
                                        <Icon name=IconName::Activity class="af-icon--sm" />
                                        <span class="af-header-btn-label">"Operations"</span>
                                        {move || {
                                            let count = ctx.open_reports_count.get();
                                            if count > 0 {
                                                view! {
                                                    <span
                                                        class="mh-ops-header-badge"
                                                        aria-hidden="true"
                                                    >
                                                        {if count > 99 { "99+".to_string() } else { count.to_string() }}
                                                    </span>
                                                }
                                                .into_any()
                                            } else if ctx.update_available_tag.with(Option::is_some) {
                                                view! {
                                                    <span class="mh-ops-update-dot" aria-hidden="true"></span>
                                                }
                                                .into_any()
                                            } else {
                                                ().into_any()
                                            }
                                        }}
                                    </button>
                                }
                            })
                        }}

                        <modals::NotificationBell />

                        <div class="mh-pop-wrap af-header-account-wrap">
                            {move || {
                                session_user_memo.get().map(|user| {
                                    let raw_name = if !user.display_name.trim().is_empty() {
                                        user.display_name.clone()
                                    } else {
                                        user.username.clone()
                                    };
                                    let display_name = clean_display_name(&raw_name);
                                    let username = user.username.clone();
                                    let is_admin = user.is_admin;
                                    let menu_name = display_name.clone();

                                    view! {
                                        <button
                                            id="header-account-btn"
                                            type="button"
                                            class="af-header-account-btn"
                                            aria-haspopup="menu"
                                            aria-expanded=move || account_open.get().to_string()
                                            aria-label=move || {
                                                if music_allowed.get() {
                                                    match chat_badge.get() {
                                                        ChatBadge::Mentions(n) => format!(
                                                            "Account and display settings, {n} unread chat mentions"
                                                        ),
                                                        ChatBadge::Dot => {
                                                            "Account and display settings, unread chat messages"
                                                                .to_string()
                                                        }
                                                        ChatBadge::None => {
                                                            "Account and display settings".to_string()
                                                        }
                                                    }
                                                } else {
                                                    "Account and display settings".to_string()
                                                }
                                            }
                                            on:click=move |_| {
                                                devices_open.set(false);
                                                ctx.notif_popover_open.set(false);
                                                account_open.update(|v| *v = !*v);
                                            }
                                        >
                                            <span class="mu-avatar-badge-wrap">
                                                <Avatar user=user size="sm" />
                                                {move || {
                                                    if !music_allowed.get() {
                                                        return ().into_any();
                                                    }
                                                    match chat_badge.get() {
                                                        // The Chat row in the menu has the number; on the small
                                                        // picture it would hide the initials.
                                                        ChatBadge::Mentions(_) | ChatBadge::Dot => view! {
                                                            <span
                                                                class="mu-avatar-badge mu-avatar-badge--dot"
                                                                aria-hidden="true"
                                                            ></span>
                                                        }
                                                        .into_any(),
                                                        ChatBadge::None => ().into_any(),
                                                    }
                                                }}
                                            </span>
                                            <span class="af-user-name">{display_name}</span>
                                            {is_admin.then(|| view! {
                                                <Chip tone="accent" xs=true>"Admin"</Chip>
                                            })}
                                            <Icon name=IconName::ChevronDown class="af-icon--sm" />
                                        </button>

                                        <Show when=move || account_open.get()>
                                            <div
                                                node_ref=account_popover_ref
                                                tabindex="-1"
                                                class="mh-popover mh-account-popover"
                                                role="menu"
                                                aria-label="Account and settings"
                                                on:keydown=move |ev| {
                                                    if let Some(el) = account_popover_ref.get_untracked() {
                                                        handle_popover_keydown(
                                                            &ev,
                                                            el.as_ref(),
                                                            account_open,
                                                            "header-account-btn",
                                                        );
                                                    }
                                                }
                                            >
                                                <div class="mh-account-head">
                                                    <span class="mh-account-name">{menu_name.clone()}</span>
                                                    <span class="mh-account-meta">
                                                        <span class="mh-account-handle">
                                                            {format!("@{}", username)}
                                                        </span>
                                                        <span class="mh-account-version">
                                                            {move || app_version_label.get()}
                                                        </span>
                                                    </span>
                                                    // Phones show the menu as a near screen-tall sheet, so it
                                                    // carries its own close (hidden on wider layouts).
                                                    <button
                                                        type="button"
                                                        class="af-v2-icon-btn af-v2-icon-btn--sm mh-account-close"
                                                        data-variant="ghost"
                                                        role="menuitem"
                                                        aria-label="Close account menu"
                                                        on:click=move |_| {
                                                            account_open.set(false);
                                                            focus_by_id("header-account-btn");
                                                        }
                                                    >
                                                        <Icon name=IconName::X class="af-icon--sm" />
                                                    </button>
                                                </div>

                                                {is_admin.then(|| {
                                                    view! {
                                                        <button
                                                            type="button"
                                                            class="mh-menu-item"
                                                            role="menuitem"
                                                            aria-label=move || {
                                                                let reports =
                                                                    ctx.open_reports_count.get();
                                                                let upd = ctx
                                                                    .update_available_tag
                                                                    .get();
                                                                let noun = if reports == 1 {
                                                                    "report"
                                                                } else {
                                                                    "reports"
                                                                };
                                                                match (reports > 0, upd) {
                                                                    (true, Some(tag)) => format!(
                                                                        "Admin Operations, \
                                                                         {reports} open {noun}, \
                                                                         update {tag} available"
                                                                    ),
                                                                    (true, None) => format!(
                                                                        "Admin Operations, \
                                                                         {reports} open {noun}"
                                                                    ),
                                                                    (false, Some(tag)) => format!(
                                                                        "Admin Operations, \
                                                                         update {tag} available"
                                                                    ),
                                                                    (false, None) => {
                                                                        "Admin Operations"
                                                                            .to_string()
                                                                    }
                                                                }
                                                            }
                                                            on:click=move |_| {
                                                                account_open.set(false);
                                                                if ctx.open_reports_count.get_untracked() == 0
                                                                    && ctx.update_available_tag.with_untracked(Option::is_some)
                                                                {
                                                                    ops_initial_tab.set(Some(crate::admin_pulse::OpsTab::Updates));
                                                                }
                                                                ops_drawer_open.set(true);
                                                            }
                                                        >
                                                            <Icon name=IconName::Activity class="af-icon--sm" />
                                                            <span>"Admin Operations"</span>
                                                            {move || {
                                                                let count = ctx.open_reports_count.get();
                                                                if count > 0 {
                                                                    view! {
                                                                        <span class="mh-ops-tab-badge mh-menu-value" aria-hidden="true">
                                                                            {if count > 99 { "99+".to_string() } else { count.to_string() }}
                                                                        </span>
                                                                    }
                                                                    .into_any()
                                                                } else if ctx.update_available_tag.with(Option::is_some) {
                                                                    view! {
                                                                        <span class="mh-ops-update-dot mh-menu-value" aria-hidden="true"></span>
                                                                    }
                                                                    .into_any()
                                                                } else {
                                                                    ().into_any()
                                                                }
                                                            }}
                                                        </button>
                                                        <button
                                                            type="button"
                                                            class="mh-menu-item"
                                                            role="menuitem"
                                                            on:click=move |_| {
                                                                account_open.set(false);
                                                                ctx.announcement_modal_open.set(true);
                                                            }
                                                        >
                                                            <Icon name=IconName::Megaphone class="af-icon--sm" />
                                                            <span>"Announcements"</span>
                                                        </button>
                                                        <div class="mh-menu-divider" role="separator"></div>
                                                    }
                                                })}

                                                <button
                                                    type="button"
                                                    class="mh-menu-item"
                                                    role="menuitemcheckbox"
                                                    aria-checked=move || ctx.is_large_text().to_string()
                                                    on:click=move |_| ctx.toggle_text_size()
                                                >
                                                    <Icon name=IconName::ALargeSmall class="af-icon--sm" />
                                                    <span>"Text size"</span>
                                                    {move || {
                                                        if ctx.is_large_text() {
                                                            view! {
                                                                <Chip tone="accent" xs=true class="mh-menu-value">"Larger"</Chip>
                                                            }.into_any()
                                                        } else {
                                                            view! {
                                                                <Chip xs=true class="mh-menu-value">"Standard"</Chip>
                                                            }.into_any()
                                                        }
                                                    }}
                                                </button>

                                                <button
                                                    type="button"
                                                    class="mh-menu-item"
                                                    role="menuitemcheckbox"
                                                    aria-checked=move || ctx.is_light().to_string()
                                                    on:click=move |_| ctx.toggle_theme()
                                                >
                                                    {move || {
                                                        if ctx.is_light() {
                                                            view! {
                                                                <Icon name=IconName::Sun class="af-icon--sm" />
                                                                <span>"Theme"</span>
                                                                <Chip xs=true class="mh-menu-value">"Light"</Chip>
                                                            }
                                                            .into_any()
                                                        } else {
                                                            view! {
                                                                <Icon name=IconName::Moon class="af-icon--sm" />
                                                                <span>"Theme"</span>
                                                                <Chip xs=true class="mh-menu-value">"Dark"</Chip>
                                                            }
                                                            .into_any()
                                                        }
                                                    }}
                                                </button>

                                                <button
                                                    type="button"
                                                    class="mh-menu-item"
                                                    role="menuitemcheckbox"
                                                    aria-checked=move || ctx.follow_live_devices.get().to_string()
                                                    on:click=move |_| {
                                                        let next = !ctx.follow_live_devices.get_untracked();
                                                        ctx.set_follow_live_devices(next);
                                                    }
                                                >
                                                    <Icon name=IconName::Smartphone class="af-icon--sm" />
                                                    <span>"Live device mirror"</span>
                                                    // The same switch as the devices popover's toggle, compact.
                                                    <span
                                                        class=move || {
                                                            if ctx.follow_live_devices.get() {
                                                                "mh-switch mh-switch--sm mh-switch--on mh-menu-value"
                                                            } else {
                                                                "mh-switch mh-switch--sm mh-menu-value"
                                                            }
                                                        }
                                                        aria-hidden="true"
                                                    >
                                                        <span class="mh-switch-thumb"></span>
                                                    </span>
                                                </button>

                                                <div class="mh-menu-divider" role="separator"></div>

                                                <button
                                                    type="button"
                                                    class="mh-menu-item"
                                                    role="menuitem"
                                                    on:click=move |_| {
                                                        account_open.set(false);
                                                        ctx.quick_connect_open.set(true);
                                                    }
                                                >
                                                    <Icon name=IconName::Tv class="af-icon--sm" />
                                                    <span>"Connect TV"</span>
                                                </button>

                                                <Show when=move || music_allowed.get()>
                                                    <button
                                                        id="account-chat-btn"
                                                        type="button"
                                                        class="mh-menu-item"
                                                        role="menuitem"
                                                        aria-label=move || match chat_badge.get() {
                                                            ChatBadge::Mentions(n) => {
                                                                format!("Chat, {n} unread mentions")
                                                            }
                                                            ChatBadge::Dot => {
                                                                "Chat, unread messages".to_string()
                                                            }
                                                            ChatBadge::None => "Chat".to_string(),
                                                        }
                                                        on:click=move |_| {
                                                            account_open.set(false);
                                                            ctx.navigate("/discuss");
                                                        }
                                                    >
                                                        <Icon name=IconName::MessageSquare class="af-icon--sm" />
                                                        <span>"Chat"</span>
                                                        {move || match chat_badge.get() {
                                                            ChatBadge::Mentions(n) => {
                                                                let text = if n > 99 {
                                                                    "99+".to_string()
                                                                } else {
                                                                    n.to_string()
                                                                };
                                                                view! {
                                                                    <Chip tone="accent" xs=true class="mh-menu-value">{text}</Chip>
                                                                }
                                                                .into_any()
                                                            }
                                                            ChatBadge::Dot => view! {
                                                                <span class="mu-menu-chat-dot mh-menu-value" aria-hidden="true"></span>
                                                            }
                                                            .into_any(),
                                                            ChatBadge::None => ().into_any(),
                                                        }}
                                                    </button>
                                                </Show>

                                                <button
                                                    type="button"
                                                    class="mh-menu-item"
                                                    role="menuitem"
                                                    on:click=move |_| {
                                                        account_open.set(false);
                                                        ctx.navigate("/epg");
                                                    }
                                                >
                                                    <Icon name=IconName::Calendar class="af-icon--sm" />
                                                    <span>"TV Guide"</span>
                                                </button>

                                                <button
                                                    type="button"
                                                    class="mh-menu-item"
                                                    role="menuitem"
                                                    on:click=move |_| {
                                                        account_open.set(false);
                                                        ctx.navigate("/issues");
                                                    }
                                                >
                                                    <Icon name=IconName::CircleAlert class="af-icon--sm" />
                                                    <span>"Help & Fixes"</span>
                                                    {move || {
                                                        let c = ctx.open_issues_count.get();
                                                        (c > 0).then(|| {
                                                            let text = if c > 99 { "99+".to_string() } else { format!("{c} open") };
                                                            view! { <Chip tone="warn" xs=true class="mh-menu-value">{text}</Chip> }
                                                        })
                                                    }}
                                                </button>

                                                <button
                                                    type="button"
                                                    class="mh-menu-item"
                                                    role="menuitem"
                                                    on:click=move |_| {
                                                        account_open.set(false);
                                                        ctx.navigate("/guide");
                                                    }
                                                >
                                                    <Icon name=IconName::BookOpen class="af-icon--sm" />
                                                    <span>"TV & App Setup"</span>
                                                </button>

                                                <button
                                                    id="account-sessions-btn"
                                                    type="button"
                                                    class="mh-menu-item"
                                                    role="menuitem"
                                                    on:click=move |_| {
                                                        account_open.set(false);
                                                        sessions_modal_open.set(true);
                                                    }
                                                >
                                                    <Icon name=IconName::ShieldCheck class="af-icon--sm" />
                                                    <span>"Signed-in sessions"</span>
                                                </button>

                                                <button
                                                    id="account-notif-settings-btn"
                                                    type="button"
                                                    class="mh-menu-item"
                                                    role="menuitem"
                                                    on:click=move |_| {
                                                        account_open.set(false);
                                                        notif_settings_open.set(true);
                                                    }
                                                >
                                                    <Icon name=IconName::BellRing class="af-icon--sm" />
                                                    <span>"Notification settings"</span>
                                                </button>

                                                <button
                                                    id="account-your-data-btn"
                                                    type="button"
                                                    class="mh-menu-item"
                                                    role="menuitem"
                                                    on:click=move |_| {
                                                        account_open.set(false);
                                                        your_data_open.set(true);
                                                    }
                                                >
                                                    <Icon name=IconName::Database class="af-icon--sm" />
                                                    <span>"Your data"</span>
                                                </button>

                                                <div class="mh-menu-divider" role="separator"></div>

                                                <button
                                                    type="button"
                                                    class="mh-menu-item"
                                                    data-tone="bad"
                                                    role="menuitem"
                                                    on:click=move |_| {
                                                        if signout_confirm.get_untracked() {
                                                            signout_confirm.set(false);
                                                            account_open.set(false);
                                                            ctx.logout();
                                                        } else {
                                                            signout_confirm.set(true);
                                                        }
                                                    }
                                                >
                                                    <Icon name=IconName::LogOut class="af-icon--sm" />
                                                    <span>
                                                        {move || {
                                                            if signout_confirm.get() {
                                                                "Tap again to sign out"
                                                            } else {
                                                                "Sign out"
                                                            }
                                                        }}
                                                    </span>
                                                </button>
                                            </div>
                                        </Show>
                                    }
                                })
                            }}
                        </div>
                    </div>
                </header>
                </Show>

                <Show when=move || {
                    !is_immersive.get()
                        && (devices_open.get()
                            || account_open.get()
                            || ctx.notif_popover_open.get())
                }>
                    <div
                        class="mh-pop-scrim"
                        aria-hidden="true"
                        on:click=move |_| {
                            devices_open.set(false);
                            account_open.set(false);
                            ctx.notif_popover_open.set(false);
                        }
                    ></div>
                </Show>

                <Show when=move || !is_immersive.get() && show_offline_strip.get()>
                    <div class="mh-offline-strip" role="status" aria-live="polite">
                        <span class="mh-offline-strip-copy">
                            <Dot tone="warn" />
                            <span>"Reconnecting to live updates…"</span>
                        </span>
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--xs"
                            data-variant="ghost"
                            on:click=retry_ws_reconnect
                        >
                            "Retry"
                        </button>
                    </div>
                </Show>

                <Show when=move || {
                    !is_immersive.get()
                        && !show_offline_strip.get()
                        && ctx.server_updated_version.with(Option::is_some)
                        && !ctx.server_update_dismissed.get()
                }>
                    <div class="mh-update-strip" role="status" aria-live="polite">
                        <span class="mh-update-strip-copy">
                            <Dot tone="accent" />
                            <span>
                                {move || {
                                    let raw = ctx.server_updated_version.get().unwrap_or_default();
                                    let trimmed = raw.trim();
                                    let ver = trimmed.strip_prefix('v').unwrap_or(trimmed);
                                    format!("McHub updated to v{ver} — reload for the latest interface.")
                                }}
                            </span>
                        </span>
                        <div class="mh-update-strip-actions">
                            <button
                                type="button"
                                class="af-v2-btn af-v2-btn--xs"
                                data-tone="accent"
                                on:click=move |_| {
                                    if let Some(window) = web_sys::window() {
                                        let _ = window.location().reload();
                                    }
                                }
                            >
                                "Reload"
                            </button>
                            <button
                                type="button"
                                class="af-v2-icon-btn af-v2-icon-btn--sm"
                                data-variant="ghost"
                                aria-label="Dismiss update notice"
                                on:click=move |_| ctx.server_update_dismissed.set(true)
                            >
                                <Icon name=IconName::X class="af-icon--sm" />
                            </button>
                        </div>
                    </div>
                </Show>

                <Show when=move || !is_immersive.get()>
                    <modals::AnnouncementBanner pinned_only=true />
                </Show>

                // Persistent YouTube & Music players: siblings of <main>, so media elements
                // never leave the DOM when routes change.
                <crate::tube::player_host::TubePlayerHost />
                <crate::music::player_host::MusicPlayerHost />

                <main
                    id="main-content"
                    tabindex="-1"
                    on:scroll=move |ev| {
                        let Some(main) = ev
                            .target()
                            .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
                        else {
                            return;
                        };
                        let past = main
                            .query_selector("h1")
                            .ok()
                            .flatten()
                            .is_some_and(|h1| {
                                let title = h1.get_bounding_client_rect();
                                // A title only for screen readers is a single pixel at the top.
                                if title.height() <= 1.0 {
                                    main.scroll_top() > 48
                                } else {
                                    title.bottom() <= main.get_bounding_client_rect().top()
                                }
                            });
                        if past_page_title.get_untracked() != past {
                            past_page_title.set(past);
                        }
                    }
                    class=move || {
                        let route = ctx.route.get();
                        if route.is_immersive() {
                            "af-main-scroll af-main-scroll--locked af-main-scroll--immersive"
                        } else if route.is_full_bleed() {
                            "af-main-scroll af-main-scroll--locked af-v2-scroll"
                        } else {
                            "af-main-scroll af-v2-scroll"
                        }
                    }
                >
                    <Show when=move || !is_immersive.get()>
                        <modals::AnnouncementBanner inline_only=true />
                    </Show>
                    {move || match ctx.route.get() {
                        Route::Home => view! { <pages::home::HomePage /> }.into_any(),
                        Route::Requests => view! { <pages::requests::RequestsPage /> }.into_any(),
                        Route::Library => view! { <pages::library::LibraryPage /> }.into_any(),
                        Route::Epg => view! { <pages::epg::EpgPage /> }.into_any(),
                        Route::Discuss => view! { <pages::discuss::DiscussPage /> }.into_any(),
                        Route::Issues => view! { <pages::issues::IssuesPage /> }.into_any(),
                        Route::Guide => view! { <pages::guide::GuidePage /> }.into_any(),
                        Route::Login => view! { <pages::login::LoginPage /> }.into_any(),
                        Route::Watch => view! { <pages::watch::WatchPage /> }.into_any(),
                        Route::Tube => view! { <pages::tube::TubePage /> }.into_any(),
                        Route::Music => view! { <pages::music::MusicPage /> }.into_any(),
                    }}
                </main>
            </div>

            <Show when=move || !is_immersive.get()>
            <nav class="af-mobile-nav" aria-label="Mobile navigation">
                {move || {
                    mobile_nav_tabs(tube_allowed.get(), music_allowed.get())
                        .into_iter()
                        .map(|tab| match tab {
                            MobileNavTab::Home => view! {
                                <button
                                    type="button"
                                    class=move || {
                                        if ctx.route.get() == Route::Home {
                                            "af-mobile-nav-btn af-mobile-nav-active"
                                        } else {
                                            "af-mobile-nav-btn"
                                        }
                                    }
                                    aria-current=move || (ctx.route.get() == Route::Home).then_some("page")
                                    on:click=move |_| ctx.navigate("/")
                                >
                                    <Icon name=IconName::Home />
                                    <span>{Route::Home.short_title()}</span>
                                </button>
                            }
                            .into_any(),
                            MobileNavTab::Library => view! {
                                <button
                                    type="button"
                                    class=move || {
                                        if ctx.route.get() == Route::Library {
                                            "af-mobile-nav-btn af-mobile-nav-active"
                                        } else {
                                            "af-mobile-nav-btn"
                                        }
                                    }
                                    aria-current=move || (ctx.route.get() == Route::Library).then_some("page")
                                    on:click=move |_| ctx.navigate("/library")
                                >
                                    <Icon name=IconName::Library />
                                    <span>{Route::Library.short_title()}</span>
                                </button>
                            }
                            .into_any(),
                            MobileNavTab::Music => view! {
                                <button
                                    type="button"
                                    class=move || {
                                        if ctx.route.get() == Route::Music {
                                            "af-mobile-nav-btn af-nav-music af-mobile-nav-active"
                                        } else {
                                            "af-mobile-nav-btn af-nav-music"
                                        }
                                    }
                                    aria-current=move || (ctx.route.get() == Route::Music).then_some("page")
                                    on:click=move |_| ctx.navigate("/music")
                                >
                                    <Icon name=IconName::Music />
                                    <span>{Route::Music.short_title()}</span>
                                </button>
                            }
                            .into_any(),
                            MobileNavTab::Tube => view! {
                                <button
                                    type="button"
                                    class=move || {
                                        if ctx.route.get() == Route::Tube {
                                            "af-mobile-nav-btn af-nav-tube af-mobile-nav-active"
                                        } else {
                                            "af-mobile-nav-btn af-nav-tube"
                                        }
                                    }
                                    aria-current=move || (ctx.route.get() == Route::Tube).then_some("page")
                                    on:click=move |_| ctx.navigate("/feed/subscriptions")
                                >
                                    <Icon name=IconName::Play />
                                    <span>{Route::Tube.short_title()}</span>
                                </button>
                            }
                            .into_any(),
                            MobileNavTab::Requests => view! {
                                <button
                                    type="button"
                                    class=move || {
                                        if ctx.route.get() == Route::Requests {
                                            "af-mobile-nav-btn af-mobile-nav-active"
                                        } else {
                                            "af-mobile-nav-btn"
                                        }
                                    }
                                    aria-current=move || (ctx.route.get() == Route::Requests).then_some("page")
                                    on:click=move |_| ctx.navigate("/requests")
                                >
                                    <Icon name=IconName::Compass />
                                    <span>{Route::Requests.short_title()}</span>
                                </button>
                            }
                            .into_any(),
                            MobileNavTab::Discuss => view! {
                                <button
                                    type="button"
                                    class=move || {
                                        if ctx.route.get() == Route::Discuss {
                                            "af-mobile-nav-btn af-mobile-nav-active"
                                        } else {
                                            "af-mobile-nav-btn"
                                        }
                                    }
                                    aria-current=move || (ctx.route.get() == Route::Discuss).then_some("page")
                                    aria-label=move || {
                                        let c = ctx.unread_chat_count.get();
                                        if c > 0 {
                                            format!("Chat, {c} unread")
                                        } else {
                                            "Chat".to_string()
                                        }
                                    }
                                    on:click=move |_| ctx.navigate("/discuss")
                                >
                                    <span class="af-mobile-nav-icon">
                                        <Icon name=IconName::MessageSquare />
                                        {move || {
                                            (ctx.unread_chat_count.get() > 0).then(|| {
                                                view! { <span class="af-mobile-nav-dot" aria-hidden="true"></span> }
                                            })
                                        }}
                                    </span>
                                    <span>{Route::Discuss.short_title()}</span>
                                </button>
                            }
                            .into_any(),
                            MobileNavTab::Issues => view! {
                                <button
                                    type="button"
                                    class=move || {
                                        if ctx.route.get() == Route::Issues {
                                            "af-mobile-nav-btn af-mobile-nav-active"
                                        } else {
                                            "af-mobile-nav-btn"
                                        }
                                    }
                                    aria-current=move || (ctx.route.get() == Route::Issues).then_some("page")
                                    aria-label=move || {
                                        let c = ctx.open_issues_count.get();
                                        if c > 0 {
                                            format!("Help & Fixes, {c} open")
                                        } else {
                                            "Help & Fixes".to_string()
                                        }
                                    }
                                    on:click=move |_| ctx.navigate("/issues")
                                >
                                    <span class="af-mobile-nav-icon">
                                        <Icon name=IconName::CircleAlert />
                                        {move || {
                                            let c = ctx.open_issues_count.get();
                                            (c > 0).then(|| {
                                                let text = if c > 99 { "99+".to_string() } else { c.to_string() };
                                                view! {
                                                    <span class="af-mobile-nav-count" aria-hidden="true">{text}</span>
                                                }
                                            })
                                        }}
                                    </span>
                                    <span>{Route::Issues.short_title()}</span>
                                </button>
                            }
                            .into_any(),
                        })
                        .collect_view()
                }}
            </nav>
            </Show>

            <modals::QuickConnectModal />
            <modals::AnnouncementModal />
            <crate::command_palette::CommandPalette open=command_palette_open />
            <crate::sessions::SessionsModal open=sessions_modal_open />
            <crate::account::NotificationSettingsModal open=notif_settings_open />
            <crate::account::YourDataModal open=your_data_open />
            {move || {
                is_admin_memo.get().then(|| {
                    view! {
                        <crate::admin_pulse::AdminOpsDrawer
                            open=ops_drawer_open
                            initial_tab=ops_initial_tab
                        />
                    }
                })
            }}
        </div>
    }
}

#[derive(Clone, PartialEq, Eq)]
enum AuthGate {
    Login,
    Loading,
    /// Carries the user id: another account gets a fresh shell with none of the old state.
    Authenticated(String),
    Redirecting,
}

#[component]
fn AuthGuard() -> impl IntoView {
    let ctx = crate::app();

    // Redirect unauthenticated visitors on protected routes to `/login?returnTo=...`.
    Effect::new(move |_| {
        let route = ctx.route.get();
        let loading = ctx.auth_loading.get();
        let has_session = ctx.session.with(Option::is_some);

        if route != Route::Login && !loading && !has_session {
            let current = ctx.path.get_untracked();
            let safe_target = safe_return_to(&current);
            let login_url = if safe_target == "/" {
                "/login".to_string()
            } else {
                format!("/login?returnTo={}", encode_uri_component(&safe_target))
            };
            replace_url(&login_url);
            ctx.path.set(login_url);
            ctx.route.set(Route::Login);
        }
    });

    // Memoize the coarse gate so `<AuthenticatedShell />` mounts once per login
    // and never tears down on route navigation or in-place session updates.
    let gate = Memo::new(move |_| {
        if ctx.route.get() == Route::Login {
            AuthGate::Login
        } else if ctx.auth_loading.get() {
            AuthGate::Loading
        } else if let Some(id) = ctx
            .session
            .with(|s| s.as_ref().map(|sess| sess.user.id.clone()))
        {
            AuthGate::Authenticated(id)
        } else {
            AuthGate::Redirecting
        }
    });

    view! {
        {move || match gate.get() {
            AuthGate::Login => view! { <pages::login::LoginPage /> }.into_any(),
            AuthGate::Loading => view! { <crate::startup::StartupScreen /> }.into_any(),
            AuthGate::Authenticated(_) => view! { <AuthenticatedShell /> }.into_any(),
            AuthGate::Redirecting => view! {
                <div class="af-login-page" data-ui="v2">
                    <div class="af-v2-empty">
                        <div class="af-v2-empty-title">"Redirecting to sign in"</div>
                        <p class="af-v2-empty-hint">"Please sign in with your media account."</p>
                    </div>
                </div>
            }
            .into_any(),
        }}
    }
}

#[component]
pub fn AppShell() -> impl IntoView {
    view! {
        <AuthGuard />
        <ToastHost />
    }
}

#[cfg(test)]
mod tests {
    use super::{
        compute_chat_badge, current_device_activity_summary, decide_remote_navigation,
        is_watch_path, mobile_nav_tabs, ping_answered, shell_class, ChatBadge, MobileNavTab,
        RemoteNavDecision,
    };
    use crate::music::MusicPlayerMode;
    use crate::tube::TubePlayerMode;
    use crate::Route;
    use mchub_models::{NotificationItem, NotificationKind, UserWorkspaceState};

    #[test]
    fn ping_is_answered_by_any_frame_received_after_it() {
        let sent = 1_000_000.0;
        assert!(ping_answered(sent, sent));
        assert!(ping_answered(sent + 30.0, sent));
        // A frame from before this ping says nothing about the socket now.
        assert!(!ping_answered(sent - 1.0, sent));
    }

    #[test]
    fn throttled_background_tab_is_not_declared_dead() {
        // Hidden tabs may run timers about once a minute. The old check compared the time
        // since the previous pong with a 50 s deadline before sending the next ping, so a
        // minute-long timer gap looked like a dead socket and forced a reconnect every minute.
        // Now only this ping's reply matters, however late the check itself runs.
        let previous_reply = 1_000_000.0;
        let ping_sent = previous_reply + 60_000.0;
        let reply = ping_sent + 40.0;
        assert!(ping_answered(reply, ping_sent));
        assert!(!ping_answered(previous_reply, ping_sent));
    }

    #[test]
    fn is_watch_path_recognizes_watch_routes_and_queries() {
        assert!(is_watch_path("/watch"));
        assert!(is_watch_path("/watch/"));
        assert!(is_watch_path("/watch/movie-1"));
        assert!(is_watch_path("/watch/movie-1?t=120"));
        assert!(is_watch_path("/watch/movie-1?start=resume#top"));
        assert!(!is_watch_path("/"));
        assert!(!is_watch_path("/watcher"));
        assert!(!is_watch_path("/discuss?channel=tv"));
    }

    #[test]
    fn remote_navigation_exempts_active_watch_and_remote_watch_both_ways() {
        // 1. Active `/watch/{id}` viewer is NEVER kicked out when another device browses,
        //    even when Live Device Mirror (`follow_live_devices`) is enabled.
        assert_eq!(
            decide_remote_navigation(
                "/watch/movie-42",
                "/discuss?channel=movies",
                "Chat · Movies",
                "Phone",
                true,
                false,
                true,
                false,
                false,
            ),
            RemoteNavDecision::OfferContinuity {
                path: "/discuss?channel=movies".to_string(),
                summary: "Chat · Movies".to_string(),
                device_label: "Phone".to_string(),
            }
        );

        // 2. Starting `/watch/{id}` on one device NEVER hijacks another mirrored device into
        //    auto-navigating to `/watch/{id}` and spawning duplicate streams; preserves Continue offer.
        assert_eq!(
            decide_remote_navigation(
                "/",
                "/watch/movie-42",
                "Watching · Dune: Part Two",
                "Living Room TV",
                true,
                false,
                true,
                false,
                false,
            ),
            RemoteNavDecision::OfferContinuity {
                path: "/watch/movie-42".to_string(),
                summary: "Watching · Dune: Part Two".to_string(),
                device_label: "Living Room TV".to_string(),
            }
        );

        // 3. Same watch item with different `?t=` / `?start=resume` query is ignored cleanly.
        assert_eq!(
            decide_remote_navigation(
                "/watch/movie-42?start=resume",
                "/watch/movie-42",
                "Watching · Dune: Part Two",
                "Living Room TV",
                true,
                false,
                true,
                false,
                false,
            ),
            RemoteNavDecision::Ignore
        );

        // 4. Switching to a different watch item on another device still offers Continue without hijacking.
        assert_eq!(
            decide_remote_navigation(
                "/watch/ep-1",
                "/watch/ep-2",
                "Watching · Severance · S02E02",
                "Tablet",
                true,
                false,
                true,
                false,
                false,
            ),
            RemoteNavDecision::OfferContinuity {
                path: "/watch/ep-2".to_string(),
                summary: "Watching · Severance · S02E02".to_string(),
                device_label: "Tablet".to_string(),
            }
        );

        // 5. Normal non-watch browsing still mirrors automatically when enabled and not editing.
        assert_eq!(
            decide_remote_navigation(
                "/",
                "/issues?status=open",
                "Help & Fixes",
                "Laptop",
                true,
                false,
                true,
                false,
                false,
            ),
            RemoteNavDecision::AutoNavigate("/issues?status=open".to_string())
        );

        // 6. Editing form/modal blocks auto-navigation and offers Continue instead.
        assert_eq!(
            decide_remote_navigation(
                "/issues?new=1",
                "/discuss?channel=tv",
                "Chat · TV",
                "Laptop",
                true,
                true,
                true,
                false,
                false,
            ),
            RemoteNavDecision::OfferContinuity {
                path: "/discuss?channel=tv".to_string(),
                summary: "Chat · TV".to_string(),
                device_label: "Laptop".to_string(),
            }
        );

        // 7. Prefs-only updates (`route_activity_changed == false`) never navigate or re-pop banner.
        assert_eq!(
            decide_remote_navigation(
                "/",
                "/issues",
                "Help & Fixes",
                "Laptop",
                true,
                false,
                false,
                false,
                false,
            ),
            RemoteNavDecision::Ignore
        );

        // 8. Login and unsafe open-redirect paths are always ignored.
        for bad in [
            "",
            "/login",
            "/login?returnTo=/",
            "//evil.example/watch/1",
            "/\\evil.example",
            "https://evil.example",
            "/issues\r\nInject",
        ] {
            assert_eq!(
                decide_remote_navigation(
                    "/", bad, "Evil", "Other", true, false, true, false, false
                ),
                RemoteNavDecision::Ignore,
                "path {bad:?} must be ignored"
            );
        }
    }

    #[test]
    fn remote_youtube_paths_offer_handoff_and_never_navigate_or_autoplay() {
        // A YouTube video on another device never auto-plays here, even with the mirror on.
        assert_eq!(
            decide_remote_navigation(
                "/",
                "/watch?v=dQw4w9WgXcQ",
                "YouTube",
                "Phone",
                true,
                false,
                true,
                false,
                false,
            ),
            RemoteNavDecision::TubeHandoff {
                path: "/watch?v=dQw4w9WgXcQ".to_string(),
                device_label: "Phone".to_string(),
            }
        );
        // Browsing YouTube elsewhere is offered too, never mirrored.
        assert_eq!(
            decide_remote_navigation(
                "/library",
                "/feed/subscriptions",
                "",
                "  ",
                true,
                false,
                true,
                false,
                false,
            ),
            RemoteNavDecision::TubeHandoff {
                path: "/feed/subscriptions".to_string(),
                device_label: "another device".to_string(),
            }
        );
        // The same video already open here (another offset) is ignored.
        assert_eq!(
            decide_remote_navigation(
                "/watch?v=dQw4w9WgXcQ&t=30",
                "/youtube/watch?v=dQw4w9WgXcQ",
                "YouTube",
                "Phone",
                true,
                false,
                true,
                true,
                false,
            ),
            RemoteNavDecision::Ignore
        );
        // Jellyfin `/watch/{id}` is not a YouTube path and keeps its own Continue offer.
        assert_eq!(
            decide_remote_navigation(
                "/",
                "/watch/movie-42",
                "Watching · Dune",
                "TV",
                true,
                false,
                true,
                false,
                false,
            ),
            RemoteNavDecision::OfferContinuity {
                path: "/watch/movie-42".to_string(),
                summary: "Watching · Dune".to_string(),
                device_label: "TV".to_string(),
            }
        );
        // Prefs-only updates never raise a handoff.
        assert_eq!(
            decide_remote_navigation(
                "/",
                "/watch?v=dQw4w9WgXcQ",
                "YouTube",
                "Phone",
                true,
                false,
                false,
                false,
                false,
            ),
            RemoteNavDecision::Ignore
        );
    }

    #[test]
    fn local_youtube_playback_is_never_force_navigated_by_the_mirror() {
        // Mini player running on Library: a mirrored move offers Continue instead.
        assert_eq!(
            decide_remote_navigation(
                "/library",
                "/issues?status=open",
                "Help & Fixes",
                "Laptop",
                true,
                false,
                true,
                true,
                false,
            ),
            RemoteNavDecision::OfferContinuity {
                path: "/issues?status=open".to_string(),
                summary: "Help & Fixes".to_string(),
                device_label: "Laptop".to_string(),
            }
        );
        // Theater on a YouTube watch page is exempt like Jellyfin `/watch/{id}`.
        assert!(matches!(
            decide_remote_navigation(
                "/watch?v=dQw4w9WgXcQ",
                "/discuss",
                "Chat",
                "Laptop",
                true,
                false,
                true,
                false,
                false,
            ),
            RemoteNavDecision::OfferContinuity { .. }
        ));
        // Without local playback the mirror still follows.
        assert_eq!(
            decide_remote_navigation(
                "/library",
                "/issues?status=open",
                "Help & Fixes",
                "Laptop",
                true,
                false,
                true,
                false,
                false,
            ),
            RemoteNavDecision::AutoNavigate("/issues?status=open".to_string())
        );
    }

    #[test]
    fn remote_music_paths_offer_handoff_and_local_music_blocks_mirror_navigation() {
        assert_eq!(
            decide_remote_navigation(
                "/",
                "/music/album/alb_01",
                "Music",
                "Phone",
                true,
                false,
                true,
                false,
                false,
            ),
            RemoteNavDecision::MusicHandoff {
                path: "/music/album/alb_01".to_string(),
                device_label: "Phone".to_string(),
            }
        );
        assert_eq!(
            decide_remote_navigation(
                "/library",
                "/issues?status=open",
                "Help & Fixes",
                "Laptop",
                true,
                false,
                true,
                false,
                true,
            ),
            RemoteNavDecision::OfferContinuity {
                path: "/issues?status=open".to_string(),
                summary: "Help & Fixes".to_string(),
                device_label: "Laptop".to_string(),
            }
        );
    }

    #[test]
    fn shell_class_tracks_immersive_tube_and_music_player_modes() {
        assert_eq!(
            shell_class(false, TubePlayerMode::Off, MusicPlayerMode::Off),
            "af-shell"
        );
        assert_eq!(
            shell_class(false, TubePlayerMode::Mini, MusicPlayerMode::Off),
            "af-shell af-shell--tube-mini"
        );
        assert_eq!(
            shell_class(false, TubePlayerMode::Theater, MusicPlayerMode::Off),
            "af-shell af-shell--tube-theater"
        );
        assert_eq!(
            shell_class(true, TubePlayerMode::Off, MusicPlayerMode::Off),
            "af-shell af-shell--immersive"
        );
        assert!(
            shell_class(true, TubePlayerMode::Mini, MusicPlayerMode::Off)
                .contains("af-shell--tube-mini")
        );
        assert!(
            shell_class(true, TubePlayerMode::Theater, MusicPlayerMode::Off)
                .contains("af-shell--immersive")
        );
        assert_eq!(
            shell_class(false, TubePlayerMode::Off, MusicPlayerMode::Mini),
            "af-shell af-shell--music-mini"
        );
        assert_eq!(
            shell_class(false, TubePlayerMode::Off, MusicPlayerMode::Full),
            "af-shell af-shell--music-full"
        );
    }

    #[test]
    fn mobile_nav_tabs_swaps_chat_for_music_only_when_music_allowed() {
        assert_eq!(
            mobile_nav_tabs(true, true),
            [
                MobileNavTab::Home,
                MobileNavTab::Library,
                MobileNavTab::Music,
                MobileNavTab::Tube,
                MobileNavTab::Requests,
            ]
        );
        assert_eq!(
            mobile_nav_tabs(true, false),
            [
                MobileNavTab::Home,
                MobileNavTab::Library,
                MobileNavTab::Tube,
                MobileNavTab::Requests,
                MobileNavTab::Discuss,
            ]
        );
        assert_eq!(
            mobile_nav_tabs(false, false),
            [
                MobileNavTab::Home,
                MobileNavTab::Library,
                MobileNavTab::Requests,
                MobileNavTab::Discuss,
                MobileNavTab::Issues,
            ]
        );
    }

    #[test]
    fn chat_badge_distinguishes_mentions_unread_dot_and_none() {
        let make = |kind: NotificationKind, read: bool| NotificationItem {
            id: "n1".into(),
            kind,
            title: "t".into(),
            body: "b".into(),
            link_path: "/discuss".into(),
            actor: None,
            read,
            created_at: "2026-01-01T00:00:00Z".into(),
        };

        // Nothing unread.
        assert_eq!(compute_chat_badge(&[], 0), ChatBadge::None);

        // Read mention and unread non-mention do not trigger mention count.
        let non_mentions = vec![
            make(NotificationKind::Mention, true),
            make(NotificationKind::IssueComment, false),
        ];
        assert_eq!(compute_chat_badge(&non_mentions, 0), ChatBadge::None);
        assert_eq!(compute_chat_badge(&non_mentions, 3), ChatBadge::Dot);

        // Unread Mention notifications take precedence with exact count.
        let with_mentions = vec![
            make(NotificationKind::Mention, false),
            make(NotificationKind::Mention, false),
            make(NotificationKind::Mention, true),
            make(NotificationKind::ThreadReply, false),
        ];
        assert_eq!(
            compute_chat_badge(&with_mentions, 5),
            ChatBadge::Mentions(2)
        );
    }

    #[test]
    fn device_hello_preserves_rich_watch_summary_for_same_item() {
        let ws = UserWorkspaceState {
            last_path: "/watch/movie-42".to_string(),
            last_activity_summary: "Watching · Dune: Part Two".to_string(),
            ..Default::default()
        };
        assert_eq!(
            current_device_activity_summary("/watch/movie-42?t=120", Route::Watch, &ws),
            "Watching · Dune: Part Two"
        );
        // Different item falls back to generic "Watching" until new title loads.
        assert_eq!(
            current_device_activity_summary("/watch/other-item", Route::Watch, &ws),
            "Watching"
        );
        // Non-watch routes use their own route title.
        assert_eq!(
            current_device_activity_summary("/discuss", Route::Discuss, &ws),
            "Chat"
        );
    }
}
