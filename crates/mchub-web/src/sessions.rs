//! Signed-in sessions modal: view active McHub sessions, revoke an individual
//! session, or sign out all other sessions with inline confirmation.

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    AuthSessionInfo, AuthSessionsResponse, RevokeOtherSessionsResponse, RevokeSessionResponse,
};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    api_delete, api_get, api_post_empty, encode_uri_component, fmt_date_time, fmt_relative_time,
    focus_by_id,
};
use crate::components::{Callout, Chip, EmptyState};
use crate::icons::{Icon, IconName};

const SESSIONS_CLOSE_ID: &str = "sessions-modal-close";

fn session_device_icon(device_label: &str) -> IconName {
    let lower = device_label.to_ascii_lowercase();
    if lower.contains("iphone") || lower.contains("android") || lower.contains("ipad") {
        IconName::Smartphone
    } else if lower.contains("macos")
        || lower.contains("windows")
        || lower.contains("linux")
        || lower.contains("chromeos")
    {
        IconName::Laptop
    } else {
        IconName::Monitor
    }
}

fn is_focusable(el: &web_sys::Element) -> bool {
    if el.get_attribute("disabled").is_some()
        || el.get_attribute("aria-hidden").as_deref() == Some("true")
    {
        return false;
    }
    if let Some(ti) = el.get_attribute("tabindex") {
        return ti.trim() != "-1";
    }
    let tag = el.tag_name();
    tag.eq_ignore_ascii_case("button")
        || tag.eq_ignore_ascii_case("input")
        || tag.eq_ignore_ascii_case("select")
        || tag.eq_ignore_ascii_case("textarea")
        || (tag.eq_ignore_ascii_case("a") && el.get_attribute("href").is_some())
}

fn collect_focusables(root: &web_sys::Element, out: &mut Vec<web_sys::HtmlElement>) {
    let mut child = root.first_element_child();
    while let Some(el) = child {
        if is_focusable(&el) {
            if let Ok(html_el) = el.clone().dyn_into::<web_sys::HtmlElement>() {
                if html_el.offset_parent().is_some()
                    || html_el.get_bounding_client_rect().width() > 0.0
                {
                    out.push(html_el);
                }
            }
        }
        collect_focusables(&el, out);
        child = el.next_element_sibling();
    }
}

fn active_html_element() -> Option<web_sys::HtmlElement> {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element())
        .and_then(|el| el.dyn_into::<web_sys::HtmlElement>().ok())
}

fn restore_focus(trigger: StoredValue<Option<web_sys::HtmlElement>, LocalStorage>) {
    let restored = if let Some(Some(el)) = trigger.try_get_value() {
        if el.is_connected() {
            let _ = el.focus();
            true
        } else {
            false
        }
    } else {
        false
    };
    let _ = trigger.try_set_value(None);
    if !restored {
        focus_by_id("header-account-btn");
    }
}

fn trap_dialog_focus(ev: &leptos::ev::KeyboardEvent, dialog: &web_sys::Element) {
    if ev.key() != "Tab" {
        return;
    }
    let mut focusables = Vec::new();
    collect_focusables(dialog, &mut focusables);
    let (Some(first), Some(last)) = (focusables.first(), focusables.last()) else {
        return;
    };
    let active = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element());
    let active_in_dialog = active
        .as_ref()
        .is_some_and(|el| dialog.contains(Some(el.as_ref())));

    if !active_in_dialog {
        ev.prevent_default();
        let target = if ev.shift_key() { last } else { first };
        let _ = target.focus();
        return;
    }

    if ev.shift_key() {
        if active.as_deref() == Some(first.as_ref()) {
            ev.prevent_default();
            let _ = last.focus();
        }
    } else if active.as_deref() == Some(last.as_ref()) {
        ev.prevent_default();
        let _ = first.focus();
    }
}

#[component]
pub fn SessionsModal(open: RwSignal<bool>) -> impl IntoView {
    let ctx = crate::app();

    let sessions = RwSignal::new(Vec::<AuthSessionInfo>::new());
    let loading = RwSignal::new(false);
    let error_msg = RwSignal::new(None::<String>);
    let revoking_id = RwSignal::new(None::<String>);
    let confirm_revoke_others = RwSignal::new(false);
    let revoking_others = RwSignal::new(false);

    let backdrop_pressed = StoredValue::new(false);
    let dialog_ref = NodeRef::<leptos::html::Div>::new();
    let trigger_el = StoredValue::new_local(None::<web_sys::HtmlElement>);

    let load_sessions = move || {
        loading.set(true);
        error_msg.set(None);
        spawn_local(async move {
            match api_get::<AuthSessionsResponse>("/api/hub/auth/sessions").await {
                Ok(resp) => {
                    let _ = sessions.try_set(resp.sessions);
                }
                Err(err) => {
                    let _ = error_msg.try_set(Some(err.message));
                }
            }
            let _ = loading.try_set(false);
        });
    };

    Effect::new(move |prev: Option<bool>| {
        let is_open = open.get();
        if is_open && prev != Some(true) {
            trigger_el.set_value(active_html_element());
            confirm_revoke_others.set(false);
            revoking_id.set(None);
            load_sessions();
            spawn_local(async move {
                TimeoutFuture::new(0).await;
                if open.try_get_untracked().unwrap_or(false) {
                    focus_by_id(SESSIONS_CLOSE_ID);
                }
            });
        } else if !is_open && prev == Some(true) {
            confirm_revoke_others.set(false);
            restore_focus(trigger_el);
        }
        is_open
    });

    let keydown_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() == "Escape" && open.try_get_untracked().unwrap_or(false) {
            if confirm_revoke_others.try_get_untracked().unwrap_or(false) {
                confirm_revoke_others.set(false);
            } else {
                open.set(false);
            }
        }
    });
    on_cleanup(move || keydown_handle.remove());

    let revoke_one = move |id: String, label: String| {
        if revoking_id.get_untracked().is_some() || revoking_others.get_untracked() {
            return;
        }
        revoking_id.set(Some(id.clone()));
        error_msg.set(None);
        spawn_local(async move {
            let url = format!("/api/hub/auth/sessions/{}", encode_uri_component(&id));
            match api_delete::<RevokeSessionResponse>(&url).await {
                Ok(_) => {
                    sessions.try_update(|list| list.retain(|s| s.id != id));
                    ctx.show_toast("ok", format!("Signed out {label}."));
                }
                Err(err) => {
                    let _ = error_msg.try_set(Some(err.message));
                }
            }
            let _ = revoking_id.try_set(None);
        });
    };

    let revoke_others = move |_| {
        if revoking_others.get_untracked() {
            return;
        }
        revoking_others.set(true);
        error_msg.set(None);
        spawn_local(async move {
            match api_post_empty::<RevokeOtherSessionsResponse>(
                "/api/hub/auth/sessions/revoke-others",
            )
            .await
            {
                Ok(res) => {
                    sessions.try_update(|list| list.retain(|s| s.is_current));
                    let _ = confirm_revoke_others.try_set(false);
                    let msg = match res.revoked_count {
                        0 => "No other active sessions to sign out.".to_string(),
                        1 => "Signed out 1 other session.".to_string(),
                        n => format!("Signed out {n} other sessions."),
                    };
                    ctx.show_toast("ok", msg);
                }
                Err(err) => {
                    let _ = error_msg.try_set(Some(err.message));
                }
            }
            let _ = revoking_others.try_set(false);
        });
    };

    let other_count =
        Memo::new(move |_| sessions.with(|list| list.iter().filter(|s| !s.is_current).count()));

    view! {
        <Show when=move || open.get()>
            <div
                class="mh-backdrop"
                on:pointerdown=move |ev| {
                    backdrop_pressed.set_value(ev.target() == ev.current_target());
                }
                on:click=move |ev| {
                    if backdrop_pressed.get_value() && ev.target() == ev.current_target() {
                        open.set(false);
                    }
                    backdrop_pressed.set_value(false);
                }
            >
                <div
                    node_ref=dialog_ref
                    class="mh-modal mh-sessions-modal"
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby="sessions-modal-title"
                    on:keydown=move |ev| {
                        if let Some(el) = dialog_ref.get_untracked() {
                            trap_dialog_focus(&ev, el.as_ref());
                        }
                    }
                >
                    <div class="mh-dialog-head">
                        <div class="mh-dialog-head-copy">
                            <h2 id="sessions-modal-title" class="mh-dialog-title">
                                "Signed-in sessions"
                            </h2>
                            <p class="mh-dialog-sub">
                                "Browsers and devices currently signed in to your McHub account."
                            </p>
                        </div>
                        <div class="mh-sessions-head-actions">
                            <button
                                type="button"
                                class="af-v2-icon-btn af-v2-icon-btn--sm"
                                data-variant="ghost"
                                aria-label="Refresh sessions"
                                title="Refresh sessions"
                                disabled=move || loading.get()
                                on:click=move |_| load_sessions()
                            >
                                <Icon name=IconName::RefreshCw class="af-icon--sm" />
                            </button>
                            <button
                                id=SESSIONS_CLOSE_ID
                                type="button"
                                class="af-v2-icon-btn af-v2-icon-btn--sm"
                                data-variant="ghost"
                                aria-label="Close Signed-in sessions"
                                on:click=move |_| open.set(false)
                            >
                                <Icon name=IconName::X class="af-icon--sm" />
                            </button>
                        </div>
                    </div>

                    <div class="mh-dialog-body">
                        {move || {
                            error_msg.get().map(|err| {
                                view! {
                                    <Callout
                                        tone="bad"
                                        title="Could not update sessions"
                                        body=err
                                    />
                                }
                            })
                        }}

                        {move || {
                            let list = sessions.get();
                            if loading.get() && list.is_empty() {
                                return view! {
                                    <div
                                        class="mh-sessions-list"
                                        aria-busy="true"
                                        aria-label="Loading signed-in sessions"
                                    >
                                        <div class="af-v2-skeleton mh-skeleton--row" />
                                        <div class="af-v2-skeleton mh-skeleton--row" />
                                    </div>
                                }
                                .into_any();
                            }

                            if list.is_empty() {
                                return view! {
                                    <EmptyState
                                        icon=IconName::ShieldCheck
                                        title="No active sessions found"
                                        hint="Refresh to check your current sign-in status."
                                    />
                                }
                                .into_any();
                            }

                            view! {
                                <div class="mh-sessions-list">
                                    {list
                                        .into_iter()
                                        .map(|s| {
                                            let row_cls = if s.is_current {
                                                "mh-session-row mh-session-row--current"
                                            } else {
                                                "mh-session-row"
                                            };
                                            let icon = session_device_icon(&s.device_label);
                                            let last_seen_rel = fmt_relative_time(&s.last_seen_at);
                                            let active_copy = if last_seen_rel == "—" {
                                                "Active recently".to_string()
                                            } else {
                                                format!("Last active {last_seen_rel}")
                                            };
                                            let activity_line = match s.ip_prefix.as_deref() {
                                                Some(prefix) if !prefix.is_empty() => {
                                                    format!("{active_copy} · {prefix}")
                                                }
                                                _ => active_copy,
                                            };
                                            let dates_line = format!(
                                                "Signed in {} · Expires {}",
                                                fmt_date_time(&s.created_at),
                                                fmt_date_time(&s.expires_at),
                                            );
                                            let sess_id = s.id.clone();
                                            let sess_id_for_busy = s.id.clone();
                                            let label_for_revoke = s.device_label.clone();
                                            let revoke_aria = format!("Sign out {}", s.device_label);

                                            view! {
                                                <div class=row_cls>
                                                    <div class="mh-session-head">
                                                        <span class="mh-session-icon" aria-hidden="true">
                                                            <Icon name=icon class="af-icon--sm" />
                                                        </span>
                                                        <div class="mh-session-title-row">
                                                            <span class="mh-session-label">{s.device_label}</span>
                                                            {s.is_current.then(|| view! {
                                                                <Chip tone="accent" xs=true>"This device"</Chip>
                                                            })}
                                                        </div>
                                                        {(!s.is_current).then(|| {
                                                            view! {
                                                                <div class="mh-session-actions">
                                                                    <button
                                                                        type="button"
                                                                        class="af-v2-btn af-v2-btn--sm mh-session-revoke-btn"
                                                                        data-variant="ghost"
                                                                        data-tone="bad"
                                                                        aria-label=revoke_aria
                                                                        disabled=move || {
                                                                            revoking_others.get()
                                                                                || revoking_id.get().is_some()
                                                                        }
                                                                        on:click=move |_| {
                                                                            revoke_one(
                                                                                sess_id.clone(),
                                                                                label_for_revoke.clone(),
                                                                            );
                                                                        }
                                                                    >
                                                                        <Icon name=IconName::LogOut class="af-icon--sm" />
                                                                        <span>
                                                                            {move || {
                                                                                if revoking_id.get().as_deref()
                                                                                    == Some(sess_id_for_busy.as_str())
                                                                                {
                                                                                    "Signing out…"
                                                                                } else {
                                                                                    "Sign out"
                                                                                }
                                                                            }}
                                                                        </span>
                                                                    </button>
                                                                </div>
                                                            }
                                                        })}
                                                    </div>
                                                    <div class="mh-session-details">
                                                        <div class="mh-session-meta">{activity_line}</div>
                                                        <div class="mh-session-dates">{dates_line}</div>
                                                    </div>
                                                </div>
                                            }
                                        })
                                        .collect_view()}
                                </div>
                            }
                            .into_any()
                        }}
                    </div>

                    <div class="mh-dialog-foot mh-sessions-foot">
                        <div class="mh-sessions-foot-left">
                            {move || {
                                let count = other_count.get();
                                if count == 0 {
                                    return None;
                                }
                                if confirm_revoke_others.get() {
                                    let prompt = if count == 1 {
                                        "Sign out 1 other session?".to_string()
                                    } else {
                                        format!("Sign out {count} other sessions?")
                                    };
                                    Some(
                                        view! {
                                            <div class="mh-sessions-confirm" role="group" aria-label="Confirm signing out other sessions">
                                                <span class="mh-sessions-confirm-copy">{prompt}</span>
                                                <div class="mh-sessions-confirm-btns">
                                                    <button
                                                        type="button"
                                                        class="af-v2-btn af-v2-btn--sm"
                                                        data-variant="ghost"
                                                        disabled=move || revoking_others.get()
                                                        on:click=move |_| confirm_revoke_others.set(false)
                                                    >
                                                        "Cancel"
                                                    </button>
                                                    <button
                                                        type="button"
                                                        class="af-v2-btn af-v2-btn--sm"
                                                        data-tone="bad"
                                                        disabled=move || revoking_others.get()
                                                        on:click=revoke_others
                                                    >
                                                        {move || {
                                                            if revoking_others.get() {
                                                                "Signing out…"
                                                            } else {
                                                                "Sign out all"
                                                            }
                                                        }}
                                                    </button>
                                                </div>
                                            </div>
                                        }
                                        .into_any(),
                                    )
                                } else {
                                    Some(
                                        view! {
                                            <button
                                                type="button"
                                                class="af-v2-btn"
                                                data-variant="ghost"
                                                data-tone="bad"
                                                disabled=move || revoking_id.get().is_some()
                                                on:click=move |_| confirm_revoke_others.set(true)
                                            >
                                                <Icon name=IconName::LogOut class="af-icon--sm" />
                                                <span>"Sign out all other sessions"</span>
                                            </button>
                                        }
                                        .into_any(),
                                    )
                                }
                            }}
                        </div>

                        <button
                            type="button"
                            class="af-v2-btn"
                            on:click=move |_| open.set(false)
                        >
                            "Done"
                        </button>
                    </div>
                </div>
            </div>
        </Show>
    }
}
