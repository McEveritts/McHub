//! Persistent AetherFlow UI v2 application shell, AuthGuard, resilient WebSocket hub,
//! multi-device sync client, and toast host.

use std::cell::RefCell;
use std::rc::Rc;

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    ChannelsResponse, DeviceFormFactor, NotificationKind, WsClientEvent, WsServerEvent,
};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::{CloseEvent, ErrorEvent, MessageEvent, WebSocket};

use crate::api::{
    clean_display_name, detect_device_profile, encode_uri_component, event_within, replace_url,
    safe_return_to, ws_endpoint,
};
use crate::components::{instance_host_label, Avatar, Chip, Dot};
use crate::icons::{Icon, IconName};
use crate::{modals, pages, AppContext, Route};

const RECONNECT_BACKOFF_MS: [u32; 5] = [1_000, 2_000, 4_000, 8_000, 15_000];
const WS_PING_INTERVAL_MS: u32 = 25_000;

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
    socket: Option<WebSocket>,
    closures: Option<WsClosures>,
}

impl WsManagerState {
    fn new() -> Self {
        Self {
            generation: 0,
            socket_id: 0,
            reconnect_attempt: 0,
            in_seq: 0,
            socket: None,
            closures: None,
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

fn close_active_socket(state: &Rc<RefCell<WsManagerState>>) {
    let (socket, closures) = {
        let mut guard = state.borrow_mut();
        guard.generation = guard.generation.wrapping_add(1);
        guard.socket_id = guard.socket_id.wrapping_add(1);
        guard.reconnect_attempt = 0;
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

fn schedule_reconnect(
    state: Rc<RefCell<WsManagerState>>,
    ctx: AppContext,
    gen: u64,
    attempt: usize,
) {
    let delay = RECONNECT_BACKOFF_MS[attempt.min(RECONNECT_BACKOFF_MS.len() - 1)];
    spawn_local(async move {
        TimeoutFuture::new(delay).await;
        let still_active = {
            let guard = state.borrow();
            guard.generation == gen
        };
        if still_active && ctx.session.get_untracked().is_some() {
            connect_ws(state, ctx, gen, attempt.saturating_add(1));
        }
    });
}

fn start_ping_loop(state: Rc<RefCell<WsManagerState>>, gen: u64, socket_id: u64) {
    spawn_local(async move {
        loop {
            TimeoutFuture::new(WS_PING_INTERVAL_MS).await;
            let ws_opt = {
                let guard = state.borrow();
                if guard.generation != gen || guard.socket_id != socket_id {
                    return;
                }
                guard.socket.clone()
            };
            let Some(ws) = ws_opt else {
                return;
            };
            if ws.ready_state() != WebSocket::OPEN {
                return;
            }
            if let Ok(payload) = serde_json::to_string(&WsClientEvent::Ping) {
                let _ = ws.send_with_str(&payload);
            }
        }
    });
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
        let active_ws = {
            let mut guard = state_open.borrow_mut();
            if guard.generation == gen && guard.socket_id == socket_id {
                guard.reconnect_attempt = 0;
                guard.socket.clone()
            } else {
                None
            }
        };
        let Some(open_ws) = active_ws else {
            return;
        };
        ctx.ws_connected.set(true);

        let hello = WsClientEvent::DeviceHello {
            device_id: ctx.local_device_id(),
            device_label: ctx.device_label.get_untracked(),
            form_factor: ctx.device_form_factor.get_untracked(),
            active_path: ctx.path.get_untracked(),
            active_summary: ctx.route.get_untracked().title().to_string(),
        };
        if open_ws.ready_state() == WebSocket::OPEN {
            if let Ok(payload) = serde_json::to_string(&hello) {
                let _ = open_ws.send_with_str(&payload);
            }
        }

        start_ping_loop(Rc::clone(&state_open), gen, socket_id);
    });

    let state_msg = Rc::clone(&state);
    let onmessage = Closure::<dyn FnMut(MessageEvent)>::new(move |ev: MessageEvent| {
        let seq = {
            let mut guard = state_msg.borrow_mut();
            if guard.generation != gen || guard.socket_id != socket_id {
                return;
            }
            guard.in_seq = guard.in_seq.wrapping_add(1);
            guard.in_seq
        };

        let Some(text) = ev.data().as_string() else {
            return;
        };
        let Ok(parsed) = serde_json::from_str::<WsServerEvent>(&text) else {
            return;
        };

        match &parsed {
            WsServerEvent::Ready { online, .. } | WsServerEvent::Presence { online } => {
                ctx.online_users.set(online.clone());
            }
            WsServerEvent::SyncSnapshot { snapshot } => {
                ctx.apply_sync_snapshot(snapshot.clone(), false);
            }
            WsServerEvent::DevicesUpdated { devices } => {
                ctx.connected_devices.set(devices.clone());
            }
            WsServerEvent::WorkspaceStateSynced {
                state,
                origin_device_id,
                origin_device_label,
            } => {
                ctx.workspace_state.set(state.clone());
                ctx.follow_live_devices.set(state.follow_live_devices);

                if origin_device_id != &ctx.local_device_id() {
                    if !origin_device_label.trim().is_empty() {
                        ctx.last_remote_sync_label
                            .set(Some(origin_device_label.clone()));
                    }
                    ctx.apply_synced_preferences(&state.theme, &state.text_size);

                    let current_path = ctx.path.get_untracked();
                    let remote_path = state.last_path.as_str();
                    if !remote_path.is_empty()
                        && remote_path != current_path
                        && remote_path != "/login"
                        && !remote_path.starts_with("/login?")
                    {
                        if ctx.follow_live_devices.get_untracked() {
                            ctx.continuity_resume.set(None);
                            ctx.navigate_without_sync(remote_path);
                        } else {
                            let summary = if state.last_activity_summary.trim().is_empty() {
                                Route::from_path(remote_path).title().to_string()
                            } else {
                                state.last_activity_summary.clone()
                            };
                            let label = if origin_device_label.trim().is_empty() {
                                "another device".to_string()
                            } else {
                                origin_device_label.clone()
                            };
                            ctx.continuity_resume.set(Some((
                                remote_path.to_string(),
                                summary,
                                label,
                            )));
                        }
                    }
                }
            }
            WsServerEvent::DraftSynced { draft } => {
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
            WsServerEvent::DraftCleared { scope, .. } => {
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
            WsServerEvent::MessageCreated { message } => {
                if message.parent_id.is_none() {
                    let is_self = ctx
                        .session
                        .try_get_untracked()
                        .flatten()
                        .is_some_and(|s| s.user.id == message.author.id);
                    if !is_self && ctx.route.try_get_untracked() != Some(Route::Discuss) {
                        ctx.unread_chat_count.update(|c| *c += 1);
                    }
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
            _ => {}
        }

        ctx.ws_event.set(Some((seq, parsed)));
    });

    let onerror = Closure::<dyn FnMut(ErrorEvent)>::new(move |_ev: ErrorEvent| {
        // Browser transitions errored sockets to `onclose`, which drives reconnect.
    });

    let state_close = Rc::clone(&state);
    let onclose = Closure::<dyn FnMut(CloseEvent)>::new(move |_ev: CloseEvent| {
        let (next_attempt, prev_ws, prev_closures) = {
            let mut guard = state_close.borrow_mut();
            if guard.generation != gen || guard.socket_id != socket_id {
                (None, None, None)
            } else {
                let cur = guard.reconnect_attempt;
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
            ctx.ws_connected.set(false);
            if ctx.session.get_untracked().is_some() {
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

#[component]
fn ToastHost() -> impl IntoView {
    let ctx = crate::app();

    view! {
        <div class="af-toast-host" aria-live="polite" aria-atomic="true">
            {move || {
                ctx.toast.get().map(|(tone, msg)| {
                    let icon = match tone.as_str() {
                        "ok" => IconName::Check,
                        "warn" => IconName::TriangleAlert,
                        "bad" => IconName::CircleAlert,
                        _ => IconName::Info,
                    };
                    view! {
                        <div class="af-toast" data-tone=tone role="status">
                            <span class="af-v2-callout-icon">
                                <Icon name=icon class="af-icon--sm" />
                            </span>
                            <span class="af-toast-msg">{msg}</span>
                            <button
                                type="button"
                                class="af-v2-icon-btn af-v2-icon-btn--sm"
                                aria-label="Dismiss notification"
                                on:click=move |_| ctx.toast.set(None)
                            >
                                <Icon name=IconName::X class="af-icon--sm" />
                            </button>
                        </div>
                    }
                })
            }}
        </div>
    }
}

#[component]
fn AuthenticatedShell() -> impl IntoView {
    let ctx = crate::app();
    let ws_state = StoredValue::new_local(Rc::new(RefCell::new(WsManagerState::new())));
    let ops_drawer_open = RwSignal::new(false);
    let devices_open = RwSignal::new(false);
    let account_open = RwSignal::new(false);

    // Track dual-segment foldables (`data-fold="dual"`) and refresh device profile on resize.
    update_fold_dom_and_profile(ctx);
    let resize_handle = window_event_listener(leptos::ev::resize, move |_| {
        update_fold_dom_and_profile(ctx);
    });
    on_cleanup(move || resize_handle.remove());

    // Close header popovers on Escape or outside pointerdown.
    let keydown_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() == "Escape" {
            if devices_open.try_get_untracked().unwrap_or(false) {
                devices_open.set(false);
            }
            if account_open.try_get_untracked().unwrap_or(false) {
                account_open.set(false);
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
        ws_state.with_value(|st| {
            if user_id.is_some() {
                close_active_socket(st);
                let gen = st.borrow().generation;
                connect_ws(Rc::clone(st), ctx, gen, 0);
            } else {
                close_active_socket(st);
                ctx.ws_connected.set(false);
            }
        });
        if user_id.is_some() {
            ctx.hydrate_hub_chrome();
        }
    });

    // Forward outbound client WS events published via `ctx.send_ws(...)`.
    Effect::new(move |_| {
        let Some((_, evt)) = ctx.ws_outbound.get() else {
            return;
        };
        let ws_opt = ws_state.with_value(|st| st.borrow().socket.clone());
        if let Some(ws) = ws_opt {
            if ws.ready_state() == WebSocket::OPEN {
                if let Ok(json) = serde_json::to_string(&evt) {
                    let _ = ws.send_with_str(&json);
                }
            }
        }
    });

    // Cleanly disconnect when the shell unmounts.
    on_cleanup(move || {
        ws_state.with_value(close_active_socket);
        ctx.ws_connected.set(false);
    });

    let toggle_sidebar = move |_| {
        ctx.sidebar_expanded.update(|v| *v = !*v);
    };

    let instance_host = Memo::new(move |_| {
        ctx.config
            .with(|c| instance_host_label(c.as_ref().map(|cfg| cfg.public_url.as_str())))
    });

    // Sidebar rail row: a flush edge-to-edge button with one 2px selection bar.
    let nav_row = move |target: Route, path: &'static str, icon: IconName, extra: &'static str| {
        let label = target.title();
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
                <span class="af-nav-label">{label}</span>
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
        <div class="af-shell" data-ui="v2">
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
                            <span class="af-logo-sub">{move || instance_host.get()}</span>
                        </span>
                    </button>
                </div>

                <nav class="af-sidebar-nav" aria-label="Primary">
                    {nav_row(Route::Home, "/", IconName::Home, "af-nav-home")}
                    {nav_row(Route::Seerr, "/seerr", IconName::Compass, "af-nav-seerr")}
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
                            <Icon name=IconName::PanelLeft />
                        </span>
                        <span class="af-nav-label">"Collapse"</span>
                    </button>
                    <button
                        type="button"
                        class="af-nav-button"
                        aria-label="Sign out"
                        title="Sign out"
                        on:click=move |_| ctx.logout()
                    >
                        <span class="af-nav-icon">
                            <Icon name=IconName::LogOut />
                        </span>
                        <span class="af-nav-label">"Sign out"</span>
                    </button>
                </div>
            </aside>

            <div class="af-shell-main">
                <header class="af-header">
                    <div class="af-header-heading">
                        <span class="af-header-title">{move || ctx.route.get().title()}</span>
                        {move || {
                            let route = ctx.route.get();
                            route.is_full_bleed().then(|| {
                                view! { <span class="af-header-sub">{route.subtitle()}</span> }
                            })
                        }}
                    </div>

                    <div class="af-header-actions">
                        <div class="mh-pop-wrap af-header-sync-wrap">
                            <button
                                type="button"
                                class="af-header-sync-btn"
                                aria-haspopup="dialog"
                                aria-expanded=move || devices_open.get().to_string()
                                aria-label=move || {
                                    if ctx.ws_connected.get() {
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
                                    if ctx.ws_connected.get() {
                                        "Connected devices and live sync"
                                    } else {
                                        "Reconnecting to live sync"
                                    }
                                }
                                on:click=move |_| {
                                    account_open.set(false);
                                    devices_open.update(|v| *v = !*v);
                                }
                            >
                                {move || {
                                    if ctx.ws_connected.get() {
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
                                            <span class="af-header-btn-label">{label}</span>
                                        }
                                        .into_any()
                                    } else {
                                        view! {
                                            <Dot tone="warn" />
                                            <span class="af-header-btn-label">"Reconnecting"</span>
                                        }
                                        .into_any()
                                    }
                                }}
                            </button>

                            <Show when=move || devices_open.get()>
                                <div
                                    class="mh-popover mh-devices-popover"
                                    role="dialog"
                                    aria-label="Connected devices"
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

                                    <div class="mh-devices-list">
                                        {move || {
                                            let local_id = ctx.local_device_id();
                                            let current_path = ctx.path.get();
                                            let devices = ctx.connected_devices.get();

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

                                            devices
                                                .into_iter()
                                                .map(|dev| {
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
                                                    let status_tone = if dev.online { "ok" } else { "neutral" };
                                                    let status_text = if dev.online {
                                                        summary
                                                    } else {
                                                        format!("Offline · {summary}")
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
                                                                    <span>{status_text}</span>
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
                                                })
                                                .collect_view()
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
                                                "Follow pages as you switch on your other devices"
                                            </span>
                                        </span>
                                        {move || {
                                            if ctx.follow_live_devices.get() {
                                                view! { <Chip tone="ok" xs=true>"On"</Chip> }.into_any()
                                            } else {
                                                view! { <Chip tone="neutral" xs=true>"Off"</Chip> }.into_any()
                                            }
                                        }}
                                    </button>
                                </div>
                            </Show>
                        </div>

                        <button
                            type="button"
                            class="af-header-qc-btn"
                            aria-label="Connect a TV"
                            title="Connect a TV with a 6-digit code"
                            on:click=move |_| {
                                devices_open.set(false);
                                account_open.set(false);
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
                            "Aa"
                        </button>

                        {move || {
                            ctx.session
                                .get()
                                .is_some_and(|s| s.user.is_admin)
                                .then(|| {
                                    view! {
                                        <button
                                            id="header-admin-ops-btn"
                                            type="button"
                                            class="af-header-admin-btn"
                                            aria-label="Admin Operations"
                                            title="Server Operations & Pulse"
                                            on:click=move |_| {
                                                devices_open.set(false);
                                                account_open.set(false);
                                                ops_drawer_open.set(true);
                                            }
                                        >
                                            <Icon name=IconName::Activity class="af-icon--sm" />
                                            <span class="af-header-btn-label">"Admin"</span>
                                        </button>
                                    }
                                })
                        }}

                        <modals::NotificationBell />

                        <div class="mh-pop-wrap af-header-account-wrap">
                            {move || {
                                ctx.session.get().map(|sess| {
                                    let raw_name = if !sess.user.display_name.trim().is_empty() {
                                        sess.user.display_name.clone()
                                    } else {
                                        sess.user.username.clone()
                                    };
                                    let display_name = clean_display_name(&raw_name);
                                    let username = sess.user.username.clone();
                                    let is_admin = sess.user.is_admin;
                                    let menu_name = display_name.clone();

                                    view! {
                                        <button
                                            type="button"
                                            class="af-header-account-btn"
                                            aria-haspopup="menu"
                                            aria-expanded=move || account_open.get().to_string()
                                            aria-label="Account and display settings"
                                            on:click=move |_| {
                                                devices_open.set(false);
                                                account_open.update(|v| *v = !*v);
                                            }
                                        >
                                            <Avatar user=sess.user size="sm" />
                                            <span class="af-user-name">{display_name}</span>
                                            {is_admin.then(|| view! {
                                                <Chip tone="accent" xs=true>"Admin"</Chip>
                                            })}
                                            <Icon name=IconName::ChevronDown class="af-icon--sm" />
                                        </button>

                                        <Show when=move || account_open.get()>
                                            <div
                                                class="mh-popover mh-account-popover"
                                                role="menu"
                                                aria-label="Account and settings"
                                            >
                                                <div class="mh-account-head">
                                                    <span class="mh-account-name">{menu_name.clone()}</span>
                                                    <span class="mh-account-handle">
                                                        {format!("@{}", username)}
                                                    </span>
                                                </div>

                                                <button
                                                    type="button"
                                                    class="mh-menu-item"
                                                    role="menuitem"
                                                    on:click=move |_| ctx.toggle_text_size()
                                                >
                                                    <Icon name=IconName::SlidersHorizontal class="af-icon--sm" />
                                                    <span>
                                                        {move || {
                                                            if ctx.is_large_text() {
                                                                "Text size: Larger"
                                                            } else {
                                                                "Text size: Standard"
                                                            }
                                                        }}
                                                    </span>
                                                </button>

                                                <button
                                                    type="button"
                                                    class="mh-menu-item"
                                                    role="menuitem"
                                                    on:click=move |_| ctx.toggle_theme()
                                                >
                                                    {move || {
                                                        if ctx.is_light() {
                                                            view! {
                                                                <Icon name=IconName::Moon class="af-icon--sm" />
                                                                <span>"Theme: Light"</span>
                                                            }
                                                            .into_any()
                                                        } else {
                                                            view! {
                                                                <Icon name=IconName::Sun class="af-icon--sm" />
                                                                <span>"Theme: Dark"</span>
                                                            }
                                                            .into_any()
                                                        }
                                                    }}
                                                </button>

                                                <button
                                                    type="button"
                                                    class="mh-menu-item"
                                                    role="menuitem"
                                                    on:click=move |_| {
                                                        let next = !ctx.follow_live_devices.get_untracked();
                                                        ctx.set_follow_live_devices(next);
                                                    }
                                                >
                                                    <Icon name=IconName::Smartphone class="af-icon--sm" />
                                                    <span>
                                                        {move || {
                                                            if ctx.follow_live_devices.get() {
                                                                "Live device sync: On"
                                                            } else {
                                                                "Live device sync: Off"
                                                            }
                                                        }}
                                                    </span>
                                                </button>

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
                                                    <span>"Connect a TV"</span>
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

                                                {is_admin.then(|| {
                                                    view! {
                                                        <div class="mh-menu-divider" role="separator"></div>
                                                        <button
                                                            type="button"
                                                            class="mh-menu-item"
                                                            role="menuitem"
                                                            on:click=move |_| {
                                                                account_open.set(false);
                                                                ops_drawer_open.set(true);
                                                            }
                                                        >
                                                            <Icon name=IconName::Activity class="af-icon--sm" />
                                                            <span>"Server Operations & Pulse"</span>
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
                                                    }
                                                })}

                                                <div class="mh-menu-divider" role="separator"></div>

                                                <button
                                                    type="button"
                                                    class="mh-menu-item"
                                                    data-tone="bad"
                                                    role="menuitem"
                                                    on:click=move |_| {
                                                        account_open.set(false);
                                                        ctx.logout();
                                                    }
                                                >
                                                    <Icon name=IconName::LogOut class="af-icon--sm" />
                                                    <span>"Sign out"</span>
                                                </button>
                                            </div>
                                        </Show>
                                    }
                                })
                            }}
                        </div>
                    </div>
                </header>

                <modals::AnnouncementBanner />

                <main
                    id="main-content"
                    tabindex="-1"
                    class=move || {
                        if ctx.route.get().is_full_bleed() {
                            "af-main-scroll af-main-scroll--locked af-v2-scroll"
                        } else {
                            "af-main-scroll af-v2-scroll"
                        }
                    }
                >
                    {move || match ctx.route.get() {
                        Route::Home => view! { <pages::home::HomePage /> }.into_any(),
                        Route::Seerr => view! { <pages::seerr::SeerrPage /> }.into_any(),
                        Route::Discuss => view! { <pages::discuss::DiscussPage /> }.into_any(),
                        Route::Issues => view! { <pages::issues::IssuesPage /> }.into_any(),
                        Route::Guide => view! { <pages::guide::GuidePage /> }.into_any(),
                        Route::Login => view! { <pages::login::LoginPage /> }.into_any(),
                    }}
                </main>
            </div>

            <nav class="af-mobile-nav" aria-label="Mobile navigation">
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

                <button
                    type="button"
                    class=move || {
                        if ctx.route.get() == Route::Seerr {
                            "af-mobile-nav-btn af-mobile-nav-active"
                        } else {
                            "af-mobile-nav-btn"
                        }
                    }
                    aria-current=move || (ctx.route.get() == Route::Seerr).then_some("page")
                    on:click=move |_| ctx.navigate("/seerr")
                >
                    <Icon name=IconName::Compass />
                    <span>{Route::Seerr.short_title()}</span>
                </button>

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

                <button
                    type="button"
                    class=move || {
                        if ctx.route.get() == Route::Guide {
                            "af-mobile-nav-btn af-mobile-nav-active"
                        } else {
                            "af-mobile-nav-btn"
                        }
                    }
                    aria-current=move || (ctx.route.get() == Route::Guide).then_some("page")
                    on:click=move |_| ctx.navigate("/guide")
                >
                    <Icon name=IconName::BookOpen />
                    <span>{Route::Guide.short_title()}</span>
                </button>
            </nav>

            <modals::QuickConnectModal />
            <modals::AnnouncementModal />
            {move || {
                ctx.session
                    .get()
                    .is_some_and(|s| s.user.is_admin)
                    .then(|| view! { <crate::admin_pulse::AdminOpsDrawer open=ops_drawer_open /> })
            }}
        </div>
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AuthGate {
    Login,
    Loading,
    Authenticated,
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
        } else if ctx.session.with(Option::is_some) {
            AuthGate::Authenticated
        } else {
            AuthGate::Redirecting
        }
    });

    view! {
        {move || match gate.get() {
            AuthGate::Login => view! { <pages::login::LoginPage /> }.into_any(),
            AuthGate::Loading => view! {
                <div class="af-login-page" data-ui="v2">
                    <div class="af-v2-empty">
                        <img
                            class="af-logo-mark"
                            src="/icon.svg"
                            alt=""
                            width="32"
                            height="32"
                        />
                        <div class="af-v2-empty-title">"Loading McHub"</div>
                        <p class="af-v2-empty-hint">"Checking your session..."</p>
                    </div>
                </div>
            }
            .into_any(),
            AuthGate::Authenticated => view! { <AuthenticatedShell /> }.into_any(),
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
