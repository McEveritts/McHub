//! Accessible "Play on TV" modal sheet and 3-second polling mini remote controller.

use std::sync::atomic::{AtomicU64, Ordering};

use gloo_timers::callback::{Interval, Timeout};
use leptos::portal::Portal;
use leptos::prelude::*;
use mchub_models::text::strip_prefix_ci;
use mchub_models::{
    player_paths, RemoteActionResponse, RemoteCommandRequest, RemotePlayRequest,
    RemoteSessionTarget, RemoteSessionsResponse,
};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{api_post, get_json_cancellable, RequestCanceler};
use crate::components::{Callout, Dot, EmptyState};
use crate::dialog::trap_tab_in_element;
use crate::icons::{Icon, IconName};
use crate::pages::library::friendly_household_error;

use super::{
    compute_progress_pct, compute_seek_target_ticks, dec_open_dialogs, format_ticks_clock,
    inc_open_dialogs, merge_session_update, pick_active_session_id,
};

const REMOTE_POLL_INTERVAL_MS: u32 = 3_000;
const REMOTE_SEEK_STEP_SECS: i64 = 15;
static NEXT_REMOTE_DIALOG_ID: AtomicU64 = AtomicU64::new(1);

fn active_html_element() -> Option<web_sys::HtmlElement> {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element())
        .and_then(|el| el.dyn_into::<web_sys::HtmlElement>().ok())
}

fn active_fullscreen_element() -> Option<web_sys::Element> {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.fullscreen_element())
}

fn clean_tv_app_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = strip_prefix_ci(trimmed, "jellyfin ") {
        let rest = rest.trim();
        if !rest.is_empty() {
            return rest.to_string();
        }
    }
    trimmed.to_string()
}

fn focus_fallback_after_close() {
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        return;
    };
    for selector in ["#mhp-btn-settings", ".mh-player", "main"] {
        if let Ok(Some(el)) = doc.query_selector(selector) {
            if let Some(html) = el.dyn_ref::<web_sys::HtmlElement>() {
                let _ = html.focus();
                return;
            }
        }
    }
}

fn focus_first_in_dialog(container: &web_sys::Element) {
    let mut focusables = Vec::new();
    crate::dialog::collect_focusables(container, &mut focusables);
    if let Some(first) = focusables.first() {
        let _ = first.focus();
    } else if let Some(html) = container.dyn_ref::<web_sys::HtmlElement>() {
        let _ = html.focus();
    }
}

#[component]
pub(super) fn RemoteSheet(
    open: RwSignal<bool>,
    item_id: Signal<String>,
    start_ticks: Signal<Option<i64>>,
    item_title: Signal<Option<String>>,
    on_before_handoff: Option<Callback<()>>,
    on_after_handoff: Option<Callback<()>>,
) -> impl IntoView {
    let dialog_seq = NEXT_REMOTE_DIALOG_ID.fetch_add(1, Ordering::Relaxed);
    let title_id = StoredValue::new(format!("mh-remote-title-{dialog_seq}"));

    let sessions = RwSignal::new(Vec::<RemoteSessionTarget>::new());
    let loading = RwSignal::new(false);
    let loaded_once = RwSignal::new(false);
    let load_error = RwSignal::new(Option::<String>::None);
    let action_error = RwSignal::new(Option::<String>::None);
    let sent_notice = RwSignal::new(Option::<String>::None);
    let selected_sid = RwSignal::new(Option::<String>::None);
    let sending_play_sid = RwSignal::new(Option::<String>::None);
    let cmd_busy = RwSignal::new(false);
    let awaiting_tv_start = RwSignal::new(false);

    let fetch_seq = RwSignal::new(0u64);
    let canceler = StoredValue::new_local(RequestCanceler::new());
    let poll_interval = StoredValue::new_local(Option::<Interval>::None);
    let focus_timer = StoredValue::new_local(Option::<Timeout>::None);
    let trigger_el = StoredValue::new_local(Option::<web_sys::HtmlElement>::None);
    let counted_open = StoredValue::new(false);
    let backdrop_pressed = StoredValue::new(false);
    let dialog_ref = NodeRef::<leptos::html::Div>::new();

    let close_sheet = move || {
        let _ = open.try_set(false);
    };

    let fetch_sessions = move |silent: bool| {
        if silent
            && (cmd_busy.try_get_untracked().unwrap_or(false)
                || sending_play_sid
                    .try_with_untracked(Option::is_some)
                    .unwrap_or(false))
        {
            return;
        }
        let next_seq = fetch_seq.try_get_untracked().unwrap_or(0).wrapping_add(1);
        let _ = fetch_seq.try_set(next_seq);
        if !silent {
            let _ = loading.try_set(true);
            let _ = load_error.try_set(None);
        }
        let Some(req_canceler) = canceler.try_get_value() else {
            return;
        };
        spawn_local(async move {
            let Some(outcome) = get_json_cancellable::<RemoteSessionsResponse>(
                player_paths::remote_sessions(),
                &req_canceler,
            )
            .await
            else {
                return;
            };
            if fetch_seq.try_get_untracked() != Some(next_seq) {
                return;
            }
            match outcome {
                Ok(resp) => {
                    let prev_sel = selected_sid.try_get_untracked().flatten();
                    let next_sel = pick_active_session_id(&resp.sessions, prev_sel.as_deref());
                    let has_playing_selected = next_sel.as_deref().is_some_and(|sid| {
                        resp.sessions
                            .iter()
                            .any(|s| s.session_id == sid && s.now_playing.is_some())
                    });
                    if has_playing_selected {
                        let _ = awaiting_tv_start.try_set(false);
                    }
                    let _ = sessions.try_set(resp.sessions);
                    let _ = selected_sid.try_set(next_sel);
                    let _ = loaded_once.try_set(true);
                    let _ = load_error.try_set(None);
                }
                Err(err) => {
                    if !silent || !loaded_once.try_get_untracked().unwrap_or(false) {
                        let _ = load_error.try_set(Some(friendly_household_error(&err)));
                    }
                }
            }
            if !silent {
                let _ = loading.try_set(false);
            }
        });
    };

    // Open/close lifecycle: focus capture/restore, initial fetch, and open-dialog counter.
    Effect::new(move |prev: Option<bool>| {
        let is_open = open.get();
        if is_open && prev != Some(true) {
            if !counted_open.get_value() {
                inc_open_dialogs();
                counted_open.set_value(true);
            }
            trigger_el.set_value(active_html_element());
            let _ = action_error.try_set(None);
            let _ = sent_notice.try_set(None);
            let _ = awaiting_tv_start.try_set(false);
            fetch_sessions(false);
            let timer = Timeout::new(0, move || {
                if open.try_get_untracked().unwrap_or(false) {
                    if let Some(el) = dialog_ref.try_get_untracked().flatten() {
                        focus_first_in_dialog(el.as_ref());
                    }
                }
            });
            let _ = focus_timer.try_set_value(Some(timer));
        } else if !is_open && prev == Some(true) {
            let _ = poll_interval.try_update_value(|slot| slot.take());
            let _ = focus_timer.try_update_value(|slot| slot.take());
            let _ = canceler.try_with_value(RequestCanceler::abort);
            let _ = fetch_seq.try_update(|s| *s = s.wrapping_add(1));
            if counted_open.get_value() {
                dec_open_dialogs();
                counted_open.set_value(false);
            }
            if let Some(Some(el)) = trigger_el.try_update_value(|slot| slot.take()) {
                if el.is_connected() {
                    let _ = el.focus();
                } else {
                    focus_fallback_after_close();
                }
            } else {
                focus_fallback_after_close();
            }
        }
        is_open
    });

    // Poll every 3 seconds ONLY while the sheet is open AND a TV target is active/selected.
    Effect::new(move |_| {
        let should_poll = open.get()
            && (selected_sid.with(Option::is_some)
                || sessions.with(|list| list.iter().any(|s| s.now_playing.is_some())));
        if should_poll {
            let already_running = poll_interval
                .try_with_value(Option::is_some)
                .unwrap_or(false);
            if !already_running {
                let handle = Interval::new(REMOTE_POLL_INTERVAL_MS, move || {
                    if open.try_get_untracked().unwrap_or(false) {
                        fetch_sessions(true);
                    }
                });
                let _ = poll_interval.try_set_value(Some(handle));
            }
        } else {
            let _ = poll_interval.try_update_value(|slot| slot.take());
        }
    });

    // Global Escape & fallback Tab trap while open so Escape closes Play on TV without leaking
    // and Tab pulls focus back inside if a button became disabled while focused.
    let keydown_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        if !open.try_get_untracked().unwrap_or(false) {
            return;
        }
        if ev.key() == "Escape" {
            ev.prevent_default();
            ev.stop_propagation();
            close_sheet();
            return;
        }
        if ev.key() == "Tab" {
            if let Some(el) = dialog_ref.try_get_untracked().flatten() {
                let dlg_node: &web_sys::Node = el.as_ref();
                let inside = web_sys::window()
                    .and_then(|w| w.document())
                    .and_then(|d| d.active_element())
                    .is_some_and(|act| dlg_node.contains(Some(act.as_ref())));
                if !inside {
                    trap_tab_in_element(&ev, el.as_ref());
                }
            }
        }
    });

    on_cleanup(move || {
        keydown_handle.remove();
        let _ = poll_interval.try_update_value(|slot| slot.take());
        let _ = focus_timer.try_update_value(|slot| slot.take());
        let _ = canceler.try_with_value(RequestCanceler::abort);
        if counted_open.try_get_value().unwrap_or(false) {
            dec_open_dialogs();
            let _ = counted_open.try_set_value(false);
        }
    });

    let send_play = move |sid: String, device_name: String| {
        if sending_play_sid
            .try_with_untracked(Option::is_some)
            .unwrap_or(false)
        {
            return;
        }
        let target_item_id = item_id.try_get_untracked().unwrap_or_default();
        if target_item_id.trim().is_empty() {
            return;
        }
        let ticks = start_ticks.try_get_untracked().flatten().filter(|t| *t > 0);

        if let Some(before) = on_before_handoff {
            before.run(());
        }

        let _ = action_error.try_set(None);
        let _ = sent_notice.try_set(None);
        let _ = sending_play_sid.try_set(Some(sid.clone()));
        let _ = fetch_seq.try_update(|s| *s = s.wrapping_add(1));

        let req = RemotePlayRequest {
            item_id: target_item_id,
            start_position_ticks: ticks,
        };
        let url = player_paths::remote_play(&sid);

        spawn_local(async move {
            let mut needs_refresh = false;
            match api_post::<RemotePlayRequest, RemoteActionResponse>(&url, &req).await {
                Ok(resp) => {
                    let has_np = resp
                        .session
                        .as_ref()
                        .is_some_and(|s| s.now_playing.is_some());
                    if let Some(updated) = resp.session {
                        let _ = sessions.try_update(|list| merge_session_update(list, updated));
                    }
                    if selected_sid.try_set(Some(sid)).is_none() {
                        return;
                    }
                    let _ = awaiting_tv_start.try_set(!has_np);
                    let msg = format!("Playing on {device_name}");
                    let _ = sent_notice.try_set(Some(msg));
                    if let Some(after) = on_after_handoff {
                        let _ = after.try_run(());
                    }
                    needs_refresh = !has_np;
                }
                Err(err) => {
                    let _ = action_error.try_set(Some(friendly_household_error(&err)));
                }
            }
            let _ = sending_play_sid.try_set(None);
            if needs_refresh && open.try_get_untracked().unwrap_or(false) {
                fetch_sessions(true);
            }
        });
    };

    let send_command = move |sid: String, command: RemoteCommandRequest| {
        if cmd_busy.try_get_untracked().unwrap_or(false) {
            return;
        }
        let is_stop = matches!(command, RemoteCommandRequest::Stop);
        let _ = cmd_busy.try_set(true);
        let _ = action_error.try_set(None);
        let _ = fetch_seq.try_update(|s| *s = s.wrapping_add(1));
        let url = player_paths::remote_command(&sid);

        spawn_local(async move {
            let mut needs_refresh = false;
            match api_post::<RemoteCommandRequest, RemoteActionResponse>(&url, &command).await {
                Ok(resp) => {
                    if let Some(updated) = resp.session {
                        let _ = sessions.try_update(|list| merge_session_update(list, updated));
                    } else {
                        needs_refresh = true;
                    }
                    if is_stop {
                        let _ = awaiting_tv_start.try_set(false);
                        let _ = sent_notice.try_set(Some("Playback stopped on TV".to_string()));
                        if let Some(el) = dialog_ref.try_get_untracked().flatten() {
                            focus_first_in_dialog(el.as_ref());
                        }
                    }
                }
                Err(err) => {
                    let _ = action_error.try_set(Some(friendly_household_error(&err)));
                }
            }
            let _ = cmd_busy.try_set(false);
            if needs_refresh && open.try_get_untracked().unwrap_or(false) {
                fetch_sessions(true);
            }
        });
    };

    let active_target = move || {
        let sid = selected_sid.get()?;
        sessions.with(|list| list.iter().find(|s| s.session_id == sid).cloned())
    };

    let active_target_untracked = move || {
        let sid = selected_sid.try_get_untracked().flatten()?;
        sessions
            .try_with_untracked(|list| list.iter().find(|s| s.session_id == sid).cloned())
            .flatten()
    };

    let has_active_deck = move || active_target().is_some();

    let render_dialog = move || {
        let heading_id = title_id.get_value();
        let heading_id_attr = heading_id.clone();

        let dialog_subtitle = move || {
            item_title
                .get()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .map_or_else(
                    || "Choose a TV to control.".to_string(),
                    |t| format!("Choose a TV to play {t}."),
                )
        };

        let is_initial_loading = move || loading.get() && !loaded_once.get();
        let has_fatal_load_error =
            move || load_error.with(Option::is_some) && sessions.with(Vec::is_empty);
        let is_empty_list = move || {
            !is_initial_loading() && !has_fatal_load_error() && sessions.with(Vec::is_empty)
        };
        let has_sessions_list = move || !sessions.with(Vec::is_empty);

        view! {
            <div
                class="mh-backdrop mh-remote-backdrop"
                on:pointerdown=move |ev| {
                    let is_backdrop = ev.target() == ev.current_target();
                    backdrop_pressed.set_value(is_backdrop);
                }
                on:click=move |ev| {
                    if backdrop_pressed.get_value() && ev.target() == ev.current_target() {
                        close_sheet();
                    }
                    backdrop_pressed.set_value(false);
                }
            >
                <div
                    node_ref=dialog_ref
                    class="mh-modal mh-remote-modal"
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby=heading_id_attr
                    tabindex="-1"
                    on:keydown=move |ev| {
                        if ev.is_composing() {
                            return;
                        }
                        if ev.key() == "Escape" {
                            ev.prevent_default();
                            ev.stop_propagation();
                            close_sheet();
                            return;
                        }
                        if let Some(el) = dialog_ref.get_untracked() {
                            trap_tab_in_element(&ev, el.as_ref());
                        }
                    }
                >
                    <div class="mh-dialog-head">
                        <div class="mh-dialog-head-copy">
                            <h2 id=heading_id class="mh-dialog-title mh-remote-title">
                                <Icon name=IconName::Cast class="af-icon--sm" />
                                <span>"Play on TV"</span>
                            </h2>
                            <p class="mh-dialog-sub">{dialog_subtitle}</p>
                        </div>
                        <div class="mh-remote-head-actions">
                            <button
                                type="button"
                                class="af-v2-icon-btn mh-remote-icon-btn"
                                data-variant="ghost"
                                aria-label="Refresh TV list"
                                title="Refresh"
                                aria-disabled=move || loading.get().to_string()
                                on:click=move |_| {
                                    if !loading.try_get_untracked().unwrap_or(false) {
                                        fetch_sessions(false);
                                    }
                                }
                            >
                                <Icon name=IconName::RefreshCw class="af-icon--sm" />
                            </button>
                            <button
                                type="button"
                                class="af-v2-icon-btn mh-remote-icon-btn"
                                data-variant="ghost"
                                aria-label="Close Play on TV"
                                title="Close"
                                on:click=move |_| close_sheet()
                            >
                                <Icon name=IconName::X class="af-icon--sm" />
                            </button>
                        </div>
                    </div>

                    <div class="mh-dialog-body mh-remote-body af-v2-scroll">
                        {move || {
                            action_error.get().map(|err| {
                                view! {
                                    <Callout
                                        tone="bad"
                                        title="Couldn't reach TV"
                                        body=err
                                    />
                                }
                            })
                        }}

                        {move || {
                            sent_notice.get().map(|msg| {
                                view! {
                                    <Callout
                                        tone="ok"
                                        title=msg
                                    />
                                }
                            })
                        }}

                        <Show when=is_initial_loading>
                            <div class="mh-remote-loading" role="status" aria-live="polite">
                                <span class="mh-spinner" aria-hidden="true"></span>
                                <span>"Looking for open TV apps…"</span>
                            </div>
                        </Show>

                        <Show when=has_fatal_load_error>
                            {move || {
                                let err = load_error.get().unwrap_or_default();
                                view! {
                                    <Callout
                                        tone="bad"
                                        title="Couldn't load TV apps"
                                        body=err
                                    >
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm mh-remote-touch-btn"
                                            on:click=move |_| fetch_sessions(false)
                                        >
                                            <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                            <span>"Retry"</span>
                                        </button>
                                    </Callout>
                                }
                            }}
                        </Show>

                        <Show when=is_empty_list>
                            <EmptyState
                                icon=IconName::Tv
                                title="No TVs found"
                                hint="Open the Jellyfin app on your TV, then tap Refresh."
                            >
                                <button
                                    type="button"
                                    class="af-v2-btn-primary mh-remote-touch-btn"
                                    on:click=move |_| fetch_sessions(false)
                                >
                                    <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                    <span>"Refresh"</span>
                                </button>
                            </EmptyState>
                        </Show>

                        <Show when=has_sessions_list>
                            <div class="mh-remote-content">
                                <ul class="mh-remote-list" aria-label="Available TV apps">
                                    <For
                                        each=move || sessions.get()
                                        key=|s| s.session_id.clone()
                                        let:initial
                                    >
                                        {
                                            let sid = StoredValue::new(initial.session_id.clone());
                                            let live_target = move || {
                                                let id = sid.get_value();
                                                sessions.with(|list| {
                                                    list.iter().find(|s| s.session_id == id).cloned()
                                                })
                                            };
                                            let is_selected = move || {
                                                let id = sid.get_value();
                                                selected_sid.with(|cur| cur.as_deref() == Some(id.as_str()))
                                            };
                                            let is_sending = move || {
                                                let id = sid.get_value();
                                                sending_play_sid
                                                    .with(|cur| cur.as_deref() == Some(id.as_str()))
                                            };
                                            let has_item = move || !item_id.get().trim().is_empty();
                                            let has_now_playing = move || {
                                                live_target()
                                                    .is_some_and(|t| t.now_playing.is_some())
                                            };
                                            let is_playing_this_item = move || {
                                                let cur = item_id.get();
                                                let cur = cur.trim();
                                                !cur.is_empty()
                                                    && live_target()
                                                        .and_then(|t| t.now_playing)
                                                        .and_then(|np| np.item_id)
                                                        .is_some_and(|np_id| np_id == cur)
                                            };

                                            view! {
                                                <li
                                                    class=move || {
                                                        if is_selected() {
                                                            "mh-remote-target mh-remote-target--selected"
                                                        } else {
                                                            "mh-remote-target"
                                                        }
                                                    }
                                                >
                                                    <div class="mh-remote-target-info">
                                                        <span class="mh-remote-device-icon" aria-hidden="true">
                                                            <Icon name=IconName::Tv class="af-icon--sm" />
                                                        </span>
                                                        <div class="mh-remote-target-copy">
                                                            <div class="mh-remote-device-name">
                                                                {move || live_target().map(|t| t.device_name).unwrap_or_default()}
                                                            </div>
                                                            <div class="mh-remote-client-name">
                                                                {move || {
                                                                    live_target()
                                                                        .map(|t| clean_tv_app_name(&t.client_name))
                                                                        .unwrap_or_default()
                                                                }}
                                                            </div>
                                                            {move || {
                                                                let np = live_target().and_then(|t| t.now_playing)?;
                                                                let state_tone = if np.is_paused { "warn" } else { "ok" };
                                                                let state_word = if np.is_paused { "Paused" } else { "Playing" };
                                                                let np_label = match np
                                                                    .subtitle
                                                                    .as_deref()
                                                                    .map(str::trim)
                                                                    .filter(|s| !s.is_empty())
                                                                {
                                                                    Some(sub) => format!("{state_word}: {} · {sub}", np.title),
                                                                    None => format!("{state_word}: {}", np.title),
                                                                };
                                                                Some(view! {
                                                                    <div class="mh-remote-now-line">
                                                                        <Dot tone=state_tone />
                                                                        <span class="mh-remote-now-text">{np_label}</span>
                                                                    </div>
                                                                })
                                                            }}
                                                        </div>
                                                    </div>

                                                    <div class="mh-remote-target-actions">
                                                        <Show when=has_item>
                                                            {move || if is_playing_this_item() {
                                                                view! {
                                                                    <span
                                                                        class="af-v2-chip af-v2-chip--sm"
                                                                        data-tone="ok"
                                                                    >
                                                                        <Icon name=IconName::Check class="af-icon--sm" />
                                                                        <span>"Playing here"</span>
                                                                    </span>
                                                                }
                                                                .into_any()
                                                            } else {
                                                                view! {
                                                                    <button
                                                                        type="button"
                                                                        class="af-v2-btn-primary mh-remote-touch-btn"
                                                                        aria-label=move || {
                                                                            let name = live_target()
                                                                                .map(|t| t.device_name)
                                                                                .unwrap_or_else(|| "TV".to_string());
                                                                            format!("Play on this TV ({name})")
                                                                        }
                                                                        aria-disabled=move || {
                                                                            sending_play_sid.with(Option::is_some).to_string()
                                                                        }
                                                                        on:click=move |_| {
                                                                            if sending_play_sid
                                                                                .try_with_untracked(Option::is_some)
                                                                                .unwrap_or(false)
                                                                            {
                                                                                return;
                                                                            }
                                                                            let id = sid.get_value();
                                                                            let name = sessions
                                                                                .with_untracked(|list| {
                                                                                    list.iter()
                                                                                        .find(|s| s.session_id == id)
                                                                                        .map(|s| s.device_name.clone())
                                                                                })
                                                                                .unwrap_or_else(|| "TV".to_string());
                                                                            send_play(id, name);
                                                                        }
                                                                    >
                                                                        <Icon name=IconName::Play class="af-icon--sm" />
                                                                        <span>
                                                                            {move || {
                                                                                if is_sending() {
                                                                                    "Sending…"
                                                                                } else {
                                                                                    "Play on this TV"
                                                                                }
                                                                            }}
                                                                        </span>
                                                                    </button>
                                                                }
                                                                .into_any()
                                                            }}
                                                        </Show>
                                                        <Show when=move || has_now_playing() || is_selected()>
                                                            <button
                                                                type="button"
                                                                class="af-v2-btn mh-remote-touch-btn"
                                                                aria-label=move || {
                                                                    let name = live_target()
                                                                        .map(|t| t.device_name)
                                                                        .unwrap_or_else(|| "TV".to_string());
                                                                    if is_selected() {
                                                                        format!("Hide remote for {name}")
                                                                    } else {
                                                                        format!("Show remote for {name}")
                                                                    }
                                                                }
                                                                on:click=move |_| {
                                                                    let id = sid.get_value();
                                                                    let already = selected_sid.with_untracked(|cur| {
                                                                        cur.as_deref() == Some(id.as_str())
                                                                    });
                                                                    if already {
                                                                        selected_sid.set(None);
                                                                    } else {
                                                                        selected_sid.set(Some(id));
                                                                    }
                                                                }
                                                            >
                                                                <span>{move || if is_selected() { "Hide remote" } else { "Show remote" }}</span>
                                                            </button>
                                                        </Show>
                                                    </div>
                                                </li>
                                            }
                                        }
                                    </For>
                                </ul>

                                <Show when=has_active_deck>
                                    <section class="mh-remote-deck" aria-label="TV remote controls">
                                        <div class="mh-remote-deck-head">
                                            <div class="mh-remote-deck-device">
                                                <Icon name=IconName::Tv class="af-icon--sm" />
                                                <span class="mh-remote-deck-name">
                                                    {move || active_target().map(|t| t.device_name).unwrap_or_default()}
                                                </span>
                                            </div>
                                            <span
                                                class="af-v2-chip af-v2-chip--sm"
                                                data-tone=move || match active_target().and_then(|t| t.now_playing) {
                                                    Some(n) if n.is_paused => "warn",
                                                    Some(_) => "ok",
                                                    None if awaiting_tv_start.get() => "accent",
                                                    None => "idle",
                                                }
                                            >
                                                {move || match active_target().and_then(|t| t.now_playing) {
                                                    Some(n) if n.is_paused => "Paused",
                                                    Some(_) => "Playing",
                                                    None if awaiting_tv_start.get() => "Starting…",
                                                    None => "Nothing playing",
                                                }}
                                            </span>
                                        </div>

                                        {move || match active_target().and_then(|t| t.now_playing) {
                                            Some(playing) => {
                                                let pct = compute_progress_pct(
                                                    playing.position_ticks,
                                                    playing.runtime_ticks,
                                                );
                                                let pos_str = format_ticks_clock(playing.position_ticks);
                                                let dur_str = playing
                                                    .runtime_ticks
                                                    .filter(|r| *r > 0)
                                                    .map(format_ticks_clock);
                                                view! {
                                                    <div class="mh-remote-deck-now">
                                                        <div class="mh-remote-deck-title">{playing.title}</div>
                                                        {playing.subtitle.map(|sub| view! {
                                                            <div class="mh-remote-deck-sub">{sub}</div>
                                                        })}
                                                        {pct.map(|width_pct| view! {
                                                            <div class="mh-remote-progress">
                                                                <div class="mh-remote-progress-track" aria-hidden="true">
                                                                    <span
                                                                        class="mh-remote-progress-fill"
                                                                        style:width=format!("{width_pct:.1}%")
                                                                    ></span>
                                                                </div>
                                                                <div class="mh-remote-progress-times">
                                                                    <span>{pos_str.clone()}</span>
                                                                    {dur_str.clone().map(|d| view! { <span>{d}</span> })}
                                                                </div>
                                                            </div>
                                                        })}
                                                    </div>
                                                }
                                                .into_any()
                                            }
                                            None => view! {
                                                <p class="mh-remote-deck-idle">
                                                    {if awaiting_tv_start.get() {
                                                        "Starting playback on your TV…"
                                                    } else {
                                                        "Nothing is playing on this TV right now."
                                                    }}
                                                </p>
                                            }
                                            .into_any(),
                                        }}

                                        <div class="mh-remote-controls" role="group" aria-label="Playback controls for TV">
                                            <button
                                                type="button"
                                                class="af-v2-btn mh-remote-ctrl-btn"
                                                title="Back 15 seconds"
                                                disabled=move || {
                                                    !active_target()
                                                        .and_then(|t| t.now_playing)
                                                        .is_some_and(|n| n.can_seek)
                                                }
                                                aria-disabled=move || cmd_busy.get().to_string()
                                                on:click=move |_| {
                                                    if cmd_busy.try_get_untracked().unwrap_or(false) {
                                                        return;
                                                    }
                                                    let Some(target) = active_target_untracked() else {
                                                        return;
                                                    };
                                                    let Some(np) = target.now_playing else {
                                                        return;
                                                    };
                                                    let next_pos = compute_seek_target_ticks(
                                                        np.position_ticks,
                                                        -REMOTE_SEEK_STEP_SECS,
                                                        np.runtime_ticks,
                                                    );
                                                    send_command(
                                                        target.session_id,
                                                        RemoteCommandRequest::Seek {
                                                            position_ticks: next_pos,
                                                        },
                                                    );
                                                }
                                            >
                                                <Icon name=IconName::RotateCcw class="af-icon--sm" />
                                                <span>"−15s"</span>
                                                <span class="af-sr-only">" (seek back 15 seconds on TV)"</span>
                                            </button>

                                            <button
                                                type="button"
                                                class="af-v2-btn-primary mh-remote-ctrl-btn"
                                                aria-label=move || {
                                                    if active_target()
                                                        .and_then(|t| t.now_playing)
                                                        .is_some_and(|n| n.is_paused)
                                                    {
                                                        "Resume on TV"
                                                    } else {
                                                        "Pause on TV"
                                                    }
                                                }
                                                title=move || {
                                                    if active_target()
                                                        .and_then(|t| t.now_playing)
                                                        .is_some_and(|n| n.is_paused)
                                                    {
                                                        "Resume"
                                                    } else {
                                                        "Pause"
                                                    }
                                                }
                                                disabled=move || {
                                                    active_target().and_then(|t| t.now_playing).is_none()
                                                }
                                                aria-disabled=move || cmd_busy.get().to_string()
                                                on:click=move |_| {
                                                    if cmd_busy.try_get_untracked().unwrap_or(false) {
                                                        return;
                                                    }
                                                    let Some(target) = active_target_untracked() else {
                                                        return;
                                                    };
                                                    let Some(np) = target.now_playing else {
                                                        return;
                                                    };
                                                    let cmd = if np.is_paused {
                                                        RemoteCommandRequest::Unpause
                                                    } else {
                                                        RemoteCommandRequest::Pause
                                                    };
                                                    send_command(target.session_id, cmd);
                                                }
                                            >
                                                {move || {
                                                    if active_target()
                                                        .and_then(|t| t.now_playing)
                                                        .is_some_and(|n| n.is_paused)
                                                    {
                                                        view! {
                                                            <Icon name=IconName::Play class="af-icon--sm" />
                                                            <span>"Resume"</span>
                                                        }
                                                        .into_any()
                                                    } else {
                                                        view! {
                                                            <Icon name=IconName::Pause class="af-icon--sm" />
                                                            <span>"Pause"</span>
                                                        }
                                                        .into_any()
                                                    }
                                                }}
                                            </button>

                                            <button
                                                type="button"
                                                class="af-v2-btn mh-remote-ctrl-btn"
                                                title="Forward 15 seconds"
                                                disabled=move || {
                                                    !active_target()
                                                        .and_then(|t| t.now_playing)
                                                        .is_some_and(|n| n.can_seek)
                                                }
                                                aria-disabled=move || cmd_busy.get().to_string()
                                                on:click=move |_| {
                                                    if cmd_busy.try_get_untracked().unwrap_or(false) {
                                                        return;
                                                    }
                                                    let Some(target) = active_target_untracked() else {
                                                        return;
                                                    };
                                                    let Some(np) = target.now_playing else {
                                                        return;
                                                    };
                                                    let next_pos = compute_seek_target_ticks(
                                                        np.position_ticks,
                                                        REMOTE_SEEK_STEP_SECS,
                                                        np.runtime_ticks,
                                                    );
                                                    send_command(
                                                        target.session_id,
                                                        RemoteCommandRequest::Seek {
                                                            position_ticks: next_pos,
                                                        },
                                                    );
                                                }
                                            >
                                                <Icon name=IconName::RotateCw class="af-icon--sm" />
                                                <span>"+15s"</span>
                                                <span class="af-sr-only">" (seek forward 15 seconds on TV)"</span>
                                            </button>

                                            <button
                                                type="button"
                                                class="af-v2-btn mh-remote-ctrl-btn mh-remote-ctrl-btn--stop"
                                                aria-label="Stop playback on TV"
                                                title="Stop"
                                                disabled=move || {
                                                    active_target().and_then(|t| t.now_playing).is_none()
                                                }
                                                aria-disabled=move || cmd_busy.get().to_string()
                                                on:click=move |_| {
                                                    if cmd_busy.try_get_untracked().unwrap_or(false) {
                                                        return;
                                                    }
                                                    let Some(target) = active_target_untracked() else {
                                                        return;
                                                    };
                                                    send_command(target.session_id, RemoteCommandRequest::Stop);
                                                }
                                            >
                                                <Icon name=IconName::Square class="af-icon--sm" />
                                                <span>"Stop"</span>
                                            </button>
                                        </div>
                                    </section>
                                </Show>
                            </div>
                        </Show>
                    </div>
                </div>
            </div>
        }
    };

    view! {
        <Show when=move || open.get()>
            {move || match active_fullscreen_element() {
                Some(fs_el) => view! {
                    <Portal mount=fs_el>
                        {render_dialog()}
                    </Portal>
                }
                .into_any(),
                None => view! {
                    <Portal>
                        {render_dialog()}
                    </Portal>
                }
                .into_any(),
            }}
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use super::clean_tv_app_name;

    #[test]
    fn tv_names_lose_only_the_jellyfin_prefix() {
        assert_eq!(clean_tv_app_name("Jellyfin Android TV"), "Android TV");
        assert_eq!(clean_tv_app_name("jellyfin Телевизор"), "Телевизор");
        for name in ["Гостиная ТВ", "リビングのテレビ", "Télé", "Jellyfin"] {
            assert_eq!(clean_tv_app_name(name), name);
        }
    }
}
