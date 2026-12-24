//! Shell overlays & banners: Quick Connect TV sign-in, admin Announcements, and Notification tray.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    Announcement, AnnouncementTone, CreateAnnouncementRequest, NotificationItem, NotificationKind,
    NotificationReadResponse, NotificationsResponse, QuickConnectAuthorizeRequest,
    QuickConnectAuthorizeResponse, QuickConnectStatus, MAX_ANNOUNCEMENT_BODY_CHARS,
    MAX_ANNOUNCEMENT_TITLE_CHARS,
};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    api_delete, api_get, api_post, api_post_empty, event_within, fmt_relative_time, focus_by_id,
    ApiErr,
};
use crate::components::{Callout, Dot, EmptyState};
use crate::icons::{Icon, IconName};

fn notification_icon(kind: NotificationKind) -> IconName {
    match kind {
        NotificationKind::IssueStatus => IconName::CircleAlert,
        NotificationKind::IssueComment => IconName::MessageSquare,
        NotificationKind::ThreadReply => IconName::CornerDownRight,
        NotificationKind::Mention => IconName::Users,
        NotificationKind::SeerrAvailable => IconName::Sparkles,
        NotificationKind::Moderation => IconName::ShieldCheck,
    }
}

fn announcement_icon(tone: AnnouncementTone) -> IconName {
    match tone {
        AnnouncementTone::Ok => IconName::ShieldCheck,
        AnnouncementTone::Warn => IconName::TriangleAlert,
        AnnouncementTone::Bad => IconName::CircleAlert,
        AnnouncementTone::Info => IconName::Megaphone,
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
    if let Some(Some(el)) = trigger.try_get_value() {
        if el.is_connected() {
            let _ = el.focus();
        }
    }
    let _ = trigger.try_set_value(None);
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
pub fn QuickConnectModal() -> impl IntoView {
    let ctx = crate::app();

    let code = RwSignal::new(String::new());
    let status_info = RwSignal::new(None::<QuickConnectStatus>);
    let status_loading = RwSignal::new(false);
    let submitting = RwSignal::new(false);
    let result_msg = RwSignal::new(None::<(String, String)>);
    let backdrop_pressed = StoredValue::new(false);
    let dialog_ref = NodeRef::<leptos::html::Div>::new();
    let trigger_el = StoredValue::new_local(None::<web_sys::HtmlElement>);

    Effect::new(move |prev: Option<bool>| {
        let open = ctx.quick_connect_open.get();
        if open && prev != Some(true) {
            trigger_el.set_value(active_html_element());
            code.set(String::new());
            result_msg.set(None);
            status_loading.set(true);
            spawn_local(async move {
                if let Ok(st) =
                    api_get::<QuickConnectStatus>("/api/hub/jellyfin/quick-connect/status").await
                {
                    let _ = status_info.try_set(Some(st));
                }
                let _ = status_loading.try_set(false);
            });
            spawn_local(async move {
                TimeoutFuture::new(0).await;
                if ctx.quick_connect_open.try_get_untracked().unwrap_or(false) {
                    focus_by_id("qc-code-input");
                }
            });
        } else if !open && prev == Some(true) {
            restore_focus(trigger_el);
        }
        open
    });

    let keydown_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() == "Escape" && ctx.quick_connect_open.try_get_untracked().unwrap_or(false) {
            ctx.quick_connect_open.set(false);
        }
    });
    on_cleanup(move || keydown_handle.remove());

    let submit = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        if submitting.get_untracked() {
            return;
        }
        let cleaned: String = code
            .get_untracked()
            .chars()
            .filter(|c| c.is_ascii_digit())
            .collect();
        if cleaned.len() != 6 {
            result_msg.set(Some((
                "bad".to_string(),
                "Enter the 6‑digit code displayed on your TV screen.".to_string(),
            )));
            return;
        }
        submitting.set(true);
        result_msg.set(None);
        let req = QuickConnectAuthorizeRequest { code: cleaned };
        spawn_local(async move {
            match api_post::<QuickConnectAuthorizeRequest, QuickConnectAuthorizeResponse>(
                "/api/hub/jellyfin/quick-connect/authorize",
                &req,
            )
            .await
            {
                Ok(res) => {
                    let _ = result_msg.try_set(Some(("ok".to_string(), res.message)));
                    let _ = code.try_set(String::new());
                    ctx.show_toast("ok", "TV connected.");
                }
                Err(err) => {
                    let _ = result_msg.try_set(Some(("bad".to_string(), err.message)));
                }
            }
            let _ = submitting.try_set(false);
        });
    };

    view! {
        <Show when=move || ctx.quick_connect_open.get()>
            <div
                class="mh-backdrop"
                on:pointerdown=move |ev| {
                    let is_backdrop = ev.target() == ev.current_target();
                    backdrop_pressed.set_value(is_backdrop);
                }
                on:click=move |ev| {
                    if backdrop_pressed.get_value() && ev.target() == ev.current_target() {
                        ctx.quick_connect_open.set(false);
                    }
                    backdrop_pressed.set_value(false);
                }
            >
                <div
                    node_ref=dialog_ref
                    class="mh-modal"
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby="qc-modal-title"
                    on:keydown=move |ev| {
                        if let Some(el) = dialog_ref.get_untracked() {
                            trap_dialog_focus(&ev, el.as_ref());
                        }
                    }
                >
                    <div class="mh-dialog-head">
                        <div class="mh-dialog-head-copy">
                            <h2 id="qc-modal-title" class="mh-dialog-title">
                                "Connect a TV"
                            </h2>
                            <p class="mh-dialog-sub">
                                "Enter the 6‑digit code shown on your TV screen."
                            </p>
                        </div>
                        <button
                            type="button"
                            class="af-v2-icon-btn"
                            data-variant="ghost"
                            aria-label="Close Connect a TV"
                            on:click=move |_| ctx.quick_connect_open.set(false)
                        >
                            <Icon name=IconName::X class="af-icon" />
                        </button>
                    </div>

                    <form class="mh-drawer-form" on:submit=submit>
                        <div class="mh-dialog-body">
                            {move || {
                                (!status_loading.get())
                                    .then(|| status_info.get())
                                    .flatten()
                                    .filter(|st| !st.enabled)
                                    .map(|st| {
                                        view! {
                                            <Callout
                                                tone="warn"
                                                title="Quick Connect unavailable"
                                                body=st.message.unwrap_or_else(|| {
                                                    "Quick Connect is disabled on this Jellyfin server."
                                                        .to_string()
                                                })
                                            />
                                        }
                                    })
                            }}

                            {move || {
                                result_msg.get().map(|(tone, msg)| {
                                    let title = if tone == "ok" {
                                        "Device authorized"
                                    } else {
                                        "Could not authorize TV"
                                    };
                                    view! { <Callout tone=tone title=title body=msg /> }
                                })
                            }}

                            <div class="af-v2-field">
                                <label class="af-v2-label" for="qc-code-input">
                                    "TV code"
                                </label>
                                <input
                                    id="qc-code-input"
                                    type="text"
                                    class="af-v2-input mh-qc-input"
                                    inputmode="numeric"
                                    autocomplete="one-time-code"
                                    placeholder="6-digit code"
                                    maxlength="7"
                                    prop:value=move || code.get()
                                    on:input=move |ev| code.set(event_target_value(&ev))
                                />
                                <p class="af-v2-hint">
                                    "On Apple TV, Roku, Fire TV, or Google TV, choose “Use Quick Connect” on the Jellyfin sign-in screen."
                                </p>
                            </div>
                        </div>

                        <div class="mh-dialog-foot">
                            <button
                                type="button"
                                class="af-v2-btn"
                                data-variant="ghost"
                                on:click=move |_| ctx.quick_connect_open.set(false)
                            >
                                "Cancel"
                            </button>
                            // Stays enabled while the code is incomplete: the dialog
                            // keeps a visible primary, and submitting explains what
                            // is missing (see `submit`) instead of a silent grey button.
                            <button
                                type="submit"
                                class="af-v2-btn-primary"
                                disabled=move || {
                                    submitting.get()
                                        || status_info.get().is_some_and(|st| !st.enabled)
                                }
                            >
                                <Icon name=IconName::Tv class="af-icon--sm" />
                                <span>
                                    {move || {
                                        if submitting.get() {
                                            "Connecting…"
                                        } else {
                                            "Connect TV"
                                        }
                                    }}
                                </span>
                            </button>
                        </div>
                    </form>
                </div>
            </div>
        </Show>
    }
}

#[component]
pub fn AnnouncementModal() -> impl IntoView {
    let ctx = crate::app();

    let title = RwSignal::new(String::new());
    let body = RwSignal::new(String::new());
    let tone = RwSignal::new(AnnouncementTone::Warn);
    let expires_hours = RwSignal::new("24".to_string());
    let submitting = RwSignal::new(false);
    let form_error = RwSignal::new(None::<String>);
    let backdrop_pressed = StoredValue::new(false);
    let dialog_ref = NodeRef::<leptos::html::Div>::new();
    let trigger_el = StoredValue::new_local(None::<web_sys::HtmlElement>);

    Effect::new(move |prev: Option<bool>| {
        let open = ctx.announcement_modal_open.get();
        if open && prev != Some(true) {
            trigger_el.set_value(active_html_element());
            form_error.set(None);
            spawn_local(async move {
                TimeoutFuture::new(0).await;
                if ctx
                    .announcement_modal_open
                    .try_get_untracked()
                    .unwrap_or(false)
                {
                    focus_by_id("ann-title-input");
                }
            });
        } else if !open && prev == Some(true) {
            restore_focus(trigger_el);
        }
        open
    });

    let keydown_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() == "Escape"
            && ctx
                .announcement_modal_open
                .try_get_untracked()
                .unwrap_or(false)
        {
            ctx.announcement_modal_open.set(false);
        }
    });
    on_cleanup(move || keydown_handle.remove());

    let publish = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        if submitting.get_untracked() {
            return;
        }
        let clean_title = title.get_untracked().trim().to_string();
        if clean_title.is_empty() {
            form_error.set(Some("Enter an announcement headline.".to_string()));
            return;
        }
        let clean_body = body.get_untracked().trim().to_string();
        let exp = expires_hours.get_untracked().parse::<i64>().ok();
        let req = CreateAnnouncementRequest {
            title: clean_title,
            body: if clean_body.is_empty() {
                None
            } else {
                Some(clean_body)
            },
            tone: tone.get_untracked(),
            expires_in_hours: exp,
        };
        submitting.set(true);
        form_error.set(None);

        spawn_local(async move {
            match api_post::<CreateAnnouncementRequest, Announcement>(
                "/api/hub/announcements",
                &req,
            )
            .await
            {
                Ok(created) => {
                    ctx.announcements.try_update(|list| {
                        if !list.iter().any(|a| a.id == created.id) {
                            list.insert(0, created);
                        }
                    });
                    let _ = title.try_set(String::new());
                    let _ = body.try_set(String::new());
                    ctx.show_toast("ok", "Announcement banner published.");
                }
                Err(err) => {
                    let _ = form_error.try_set(Some(err.message));
                }
            }
            let _ = submitting.try_set(false);
        });
    };

    let clear_announcement = move |id: String| {
        spawn_local(async move {
            let url = format!("/api/hub/announcements/{id}");
            match api_delete::<serde_json::Value>(&url).await {
                Ok(_) => {
                    ctx.announcements
                        .try_update(|list| list.retain(|a| a.id != id));
                    ctx.show_toast("ok", "Announcement cleared.");
                }
                Err(err) => ctx.show_toast("bad", err.message),
            }
        });
    };

    view! {
        <Show when=move || ctx.announcement_modal_open.get()>
            <div
                class="mh-backdrop"
                on:pointerdown=move |ev| {
                    backdrop_pressed.set_value(ev.target() == ev.current_target());
                }
                on:click=move |ev| {
                    if backdrop_pressed.get_value() && ev.target() == ev.current_target() {
                        ctx.announcement_modal_open.set(false);
                    }
                    backdrop_pressed.set_value(false);
                }
            >
                <div
                    node_ref=dialog_ref
                    class="mh-modal"
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby="ann-modal-title"
                    on:keydown=move |ev| {
                        if let Some(el) = dialog_ref.get_untracked() {
                            trap_dialog_focus(&ev, el.as_ref());
                        }
                    }
                >
                    <div class="mh-dialog-head">
                        <div class="mh-dialog-head-copy">
                            <h2 id="ann-modal-title" class="mh-dialog-title">
                                "Announcements & maintenance"
                            </h2>
                            <p class="mh-dialog-sub">
                                "Broadcast a dismissible status banner to all connected users."
                            </p>
                        </div>
                        <button
                            type="button"
                            class="af-v2-icon-btn"
                            data-variant="ghost"
                            aria-label="Close announcements"
                            on:click=move |_| ctx.announcement_modal_open.set(false)
                        >
                            <Icon name=IconName::X class="af-icon" />
                        </button>
                    </div>

                    <form class="mh-drawer-form" on:submit=publish>
                        <div class="mh-dialog-body">
                            {move || {
                                form_error.get().map(|err| {
                                    view! { <Callout tone="bad" title="Unable to publish" body=err /> }
                                })
                            }}

                            <div class="af-v2-field">
                                <label class="af-v2-label" for="ann-title-input">"Headline"</label>
                                <input
                                    id="ann-title-input"
                                    type="text"
                                    class="af-v2-input"
                                    placeholder="e.g. Server reboot tonight 2:00–2:30 AM"
                                    maxlength=MAX_ANNOUNCEMENT_TITLE_CHARS as i64
                                    prop:value=move || title.get()
                                    on:input=move |ev| title.set(event_target_value(&ev))
                                />
                            </div>

                            <div class="af-v2-field">
                                <label class="af-v2-label" for="ann-body-input">
                                    "Details (optional)"
                                </label>
                                <textarea
                                    id="ann-body-input"
                                    class="af-v2-textarea"
                                    rows=2
                                    placeholder="Optional context for family and friends…"
                                    maxlength=MAX_ANNOUNCEMENT_BODY_CHARS as i64
                                    prop:value=move || body.get()
                                    on:input=move |ev| body.set(event_target_value(&ev))
                                />
                            </div>

                            <div class="af-v2-field">
                                <span class="af-v2-label">"Banner tone"</span>
                                <div class="af-v2-seg" role="group" aria-label="Announcement tone">
                                    {AnnouncementTone::ALL
                                        .into_iter()
                                        .map(|t| {
                                            view! {
                                                <button
                                                    type="button"
                                                    class=move || {
                                                        if tone.get() == t {
                                                            "af-v2-seg-btn af-v2-seg-btn--active"
                                                        } else {
                                                            "af-v2-seg-btn"
                                                        }
                                                    }
                                                    aria-pressed=move || (tone.get() == t).to_string()
                                                    on:click=move |_| tone.set(t)
                                                >
                                                    {t.label()}
                                                </button>
                                            }
                                        })
                                        .collect_view()}
                                </div>
                            </div>

                            <div class="af-v2-field">
                                <label class="af-v2-label" for="ann-expire-select">
                                    "Auto-expire"
                                </label>
                                <select
                                    id="ann-expire-select"
                                    class="af-v2-select"
                                    prop:value=move || expires_hours.get()
                                    on:change=move |ev| expires_hours.set(event_target_value(&ev))
                                >
                                    <option value="">"No expiry"</option>
                                    <option value="2">"In 2 hours"</option>
                                    <option value="6">"In 6 hours"</option>
                                    <option value="24">"In 24 hours"</option>
                                    <option value="72">"In 3 days"</option>
                                </select>
                            </div>

                            {move || {
                                let active = ctx.announcements.get();
                                (!active.is_empty()).then(|| {
                                    view! {
                                        <div class="af-v2-field">
                                            <span class="af-v2-label">"Active banners"</span>
                                            <div class="mh-ann-active-list">
                                                {active
                                                    .into_iter()
                                                    .map(|a| {
                                                        let id = a.id.clone();
                                                        let tone_str = a.tone.css_tone().to_string();
                                                        view! {
                                                            <div class="mh-ann-active-row">
                                                                <Dot tone=tone_str />
                                                                <span class="mh-ann-active-title">{a.title}</span>
                                                                <button
                                                                    type="button"
                                                                    class="af-v2-btn af-v2-btn--xs"
                                                                    data-variant="ghost"
                                                                    data-tone="bad"
                                                                    on:click=move |_| clear_announcement(id.clone())
                                                                >
                                                                    "Clear"
                                                                </button>
                                                            </div>
                                                        }
                                                    })
                                                    .collect_view()}
                                            </div>
                                        </div>
                                    }
                                })
                            }}
                        </div>

                        <div class="mh-dialog-foot">
                            <button
                                type="button"
                                class="af-v2-btn"
                                data-variant="ghost"
                                on:click=move |_| ctx.announcement_modal_open.set(false)
                            >
                                "Cancel"
                            </button>
                            <button
                                type="submit"
                                class="af-v2-btn-primary"
                                disabled=move || {
                                    submitting.get() || title.with(|t| t.trim().is_empty())
                                }
                            >
                                <Icon name=IconName::Megaphone class="af-icon--sm" />
                                <span>
                                    {move || if submitting.get() { "Publishing…" } else { "Publish banner" }}
                                </span>
                            </button>
                        </div>
                    </form>
                </div>
            </div>
        </Show>
    }
}

/// What a "mark read" took off the bell before the server confirmed it.
#[derive(Debug, Default, PartialEq, Eq)]
struct ClearedUnread {
    ids: Vec<String>,
    count: i64,
}

/// Marks `only` (or everything) read. The badge can count more than the list holds, so clearing
/// everything takes the whole count and not just the listed rows.
fn clear_unread(
    list: &mut [NotificationItem],
    unread: &mut i64,
    only: Option<&str>,
) -> ClearedUnread {
    let mut ids = Vec::new();
    for n in list.iter_mut() {
        if !n.read && only.is_none_or(|id| n.id == id) {
            n.read = true;
            ids.push(n.id.clone());
        }
    }
    let count = match only {
        Some(_) => (*unread).min(ids.len() as i64),
        None => *unread,
    };
    *unread -= count;
    ClearedUnread { ids, count }
}

impl ClearedUnread {
    /// Undoes `clear_unread`, adding to whatever arrived in the meantime.
    fn restore(&self, list: &mut [NotificationItem], unread: &mut i64) {
        for n in list.iter_mut() {
            if self.ids.contains(&n.id) {
                n.read = false;
            }
        }
        *unread += self.count;
    }
}

impl crate::AppContext {
    /// Takes the server's answer for the bell. A list that has loaded stays up if a refresh fails.
    pub(crate) fn apply_notifications(&self, res: Result<NotificationsResponse, ApiErr>) {
        match res {
            Ok(fresh) => {
                let _ = self.unread_notifications.try_set(fresh.unread_count);
                let _ = self.notifications.try_set(fresh.notifications);
                let _ = self.notifications_load.try_set(Some(Ok(())));
            }
            Err(err) => {
                let _ = self.notifications_load.try_update(|load| {
                    if *load != Some(Ok(())) {
                        *load = Some(Err(err.message));
                    }
                });
            }
        }
    }
}

/// What the bell says besides the notifications it holds.
#[derive(Debug, PartialEq, Eq)]
enum BellNotice {
    Loading,
    Failed(String),
    CaughtUp,
}

/// New notifications can arrive live before the list has loaded, so holding some is no proof
/// that these are all.
fn bell_notice(empty: bool, load: Option<Result<(), String>>) -> Option<BellNotice> {
    match load {
        Some(Err(message)) => Some(BellNotice::Failed(message)),
        None if empty => Some(BellNotice::Loading),
        Some(Ok(())) if empty => Some(BellNotice::CaughtUp),
        _ => None,
    }
}

#[component]
pub fn NotificationBell() -> impl IntoView {
    let ctx = crate::app();
    let open = ctx.notif_popover_open;
    let popover_ref = NodeRef::<leptos::html::Div>::new();

    Effect::new(move |prev: Option<bool>| {
        let is_open = open.get();
        if is_open && prev != Some(true) {
            crate::shell::schedule_popover_focus(open, popover_ref, Some(".mh-notif-item"));
        }
        is_open
    });

    let keydown_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() == "Escape" && open.try_get_untracked().unwrap_or(false) {
            open.set(false);
            focus_by_id("header-notif-bell");
        }
    });
    on_cleanup(move || keydown_handle.remove());

    let outside_handle = window_event_listener(leptos::ev::pointerdown, move |ev| {
        if open.try_get_untracked().unwrap_or(false) && !event_within(&ev, ".mh-bell-wrap") {
            open.set(false);
        }
    });
    on_cleanup(move || outside_handle.remove());

    let user_id = move || {
        ctx.session
            .try_with_untracked(|s| s.as_ref().map(|x| x.user.id.clone()))
            .flatten()
    };

    let retry_load = move |_| {
        ctx.notifications_load.set(None);
        crate::shell::schedule_popover_focus(open, popover_ref, Some(".mh-notif-item"));
        let started_by = user_id();
        spawn_local(async move {
            let res = api_get::<NotificationsResponse>("/api/hub/notifications?limit=30").await;
            if user_id() == started_by {
                ctx.apply_notifications(res);
            }
        });
    };

    // Clears the badge at once, and puts it back if the server didn't take the change.
    let mark_read = move |only: Option<String>| {
        let started_by = user_id();
        let mut unread = ctx.unread_notifications.get_untracked();
        let cleared = ctx
            .notifications
            .try_update(|list| clear_unread(list, &mut unread, only.as_deref()))
            .unwrap_or_default();
        ctx.unread_notifications.set(unread);

        spawn_local(async move {
            let url = match only.as_deref() {
                Some(id) => format!("/api/hub/notifications/{id}/read"),
                None => "/api/hub/notifications/read-all".to_string(),
            };
            let err = match api_post_empty::<NotificationReadResponse>(&url).await {
                Ok(res) => {
                    // "Read all" always answers 0, which would hide one that arrived since.
                    if only.is_some() {
                        ctx.unread_notifications.try_set(res.unread_count);
                    }
                    return;
                }
                Err(err) => err,
            };
            if user_id() != started_by {
                return;
            }
            let Some(mut unread) = ctx.unread_notifications.try_get_untracked() else {
                return;
            };
            let _ = ctx
                .notifications
                .try_update(|list| cleared.restore(list, &mut unread));
            let _ = ctx.unread_notifications.try_set(unread);
            ctx.show_toast(
                "bad",
                format!("Couldn't mark notifications read: {}", err.message),
            );

            // The change may have gone through with only the answer lost, so ask what is unread.
            // Skipped if the bell moved on while asking: this answer would be the older one.
            if let Ok(fresh) =
                api_get::<NotificationsResponse>("/api/hub/notifications?limit=30").await
            {
                if user_id() == started_by
                    && ctx.unread_notifications.try_get_untracked() == Some(unread)
                {
                    ctx.apply_notifications(Ok(fresh));
                }
            }
        });
    };

    let mark_one = move |item: NotificationItem| {
        open.set(false);
        if !item.read {
            mark_read(Some(item.id));
        }
        ctx.navigate(&item.link_path);
    };

    let mark_all = move |_| {
        mark_read(None);
        crate::shell::schedule_popover_focus(open, popover_ref, Some(".mh-notif-item"));
    };

    view! {
        <div class="mh-pop-wrap mh-bell-wrap">
            <button
                id="header-notif-bell"
                type="button"
                class="af-v2-icon-btn mh-bell-btn"
                data-variant="ghost"
                aria-haspopup="dialog"
                aria-expanded=move || open.get().to_string()
                aria-label=move || {
                    let count = ctx.unread_notifications.get();
                    if count > 0 {
                        format!("Notifications, {count} unread")
                    } else {
                        "Notifications".to_string()
                    }
                }
                title="Notifications"
                on:click=move |_| open.update(|v| *v = !*v)
            >
                <span class="mh-bell-icon-wrap">
                    <Icon name=IconName::Bell />
                    {move || {
                        let count = ctx.unread_notifications.get();
                        (count > 0).then(|| {
                            let label = if count > 99 {
                                "99+".to_string()
                            } else {
                                count.to_string()
                            };
                            view! {
                                <span class="mh-bell-badge" aria-hidden="true">{label}</span>
                            }
                        })
                    }}
                </span>
            </button>

            <Show when=move || open.get()>
                <div
                    node_ref=popover_ref
                    tabindex="-1"
                    class="mh-popover mh-notif-popover"
                    role="dialog"
                    aria-label="Notifications"
                    on:keydown=move |ev| {
                        if let Some(el) = popover_ref.get_untracked() {
                            crate::shell::handle_popover_keydown(
                                &ev,
                                el.as_ref(),
                                open,
                                "header-notif-bell",
                            );
                        }
                    }
                >
                    <div class="mh-notif-head">
                        <span class="mh-notif-head-title">"Notifications"</span>
                        {move || {
                            (ctx.unread_notifications.get() > 0).then(|| {
                                view! {
                                    <button
                                        type="button"
                                        class="af-v2-btn af-v2-btn--xs"
                                        data-variant="ghost"
                                        on:click=mark_all
                                    >
                                        "Mark all read"
                                    </button>
                                }
                            })
                        }}
                    </div>

                    <div class="mh-notif-list af-v2-scroll">
                        {move || {
                            let empty = ctx.notifications.with(Vec::is_empty);
                            bell_notice(empty, ctx.notifications_load.get()).map(|notice| match notice {
                                BellNotice::Loading => {
                                    view! { <p class="af-v2-hint">"Loading notifications…"</p> }.into_any()
                                }
                                BellNotice::Failed(err) => view! {
                                    <Callout tone="bad" title="Couldn't load notifications" body=err>
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            data-variant="ghost"
                                            on:click=retry_load
                                        >
                                            <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                            <span>"Retry"</span>
                                        </button>
                                    </Callout>
                                }
                                .into_any(),
                                BellNotice::CaughtUp => view! {
                                    <EmptyState
                                        icon=IconName::Bell
                                        title="All caught up"
                                        hint="Help & Fixes updates, @mentions, and new movie or show alerts appear here."
                                    />
                                }
                                .into_any(),
                            })
                        }}
                        {move || {
                            ctx.notifications
                                .get()
                                .into_iter()
                                .map(|item| {
                                    let icon = notification_icon(item.kind);
                                    let unread = !item.read;
                                    let item_click = item.clone();
                                    let cls = if unread {
                                        "mh-notif-item mh-notif-item--unread"
                                    } else {
                                        "mh-notif-item"
                                    };
                                    view! {
                                        <button
                                            type="button"
                                            class=cls
                                            on:click=move |_| mark_one(item_click.clone())
                                        >
                                            <span class="mh-notif-icon">
                                                <Icon name=icon class="af-icon--sm" />
                                            </span>
                                            <span class="mh-notif-copy">
                                                <span class="mh-notif-title">{item.title}</span>
                                                {(!item.body.is_empty()).then(|| view! {
                                                    <span class="mh-notif-body">{item.body}</span>
                                                })}
                                                <span class="mh-notif-time">
                                                    {fmt_relative_time(&item.created_at)}
                                                </span>
                                            </span>
                                            {unread.then(|| view! { <Dot tone="accent" /> })}
                                        </button>
                                    }
                                })
                                .collect_view()
                        }}
                    </div>
                </div>
            </Show>
        </div>
    }
}

/// The server hears of a dismissal once its Undo has run out, so an answer from before that still
/// lists the announcement as showing. What was hidden here stays hidden.
fn keep_dismissed(current: &[Announcement], fresh: &mut [Announcement]) {
    for a in fresh.iter_mut() {
        a.dismissed |= current.iter().any(|c| c.id == a.id && c.dismissed);
    }
}

impl crate::AppContext {
    pub(crate) fn apply_announcements(&self, mut fresh: Vec<Announcement>) {
        let _ = self.announcements.try_update(|list| {
            keep_dismissed(list, &mut fresh);
            *list = fresh;
        });
    }

    fn set_announcement_dismissed(&self, id: &str, dismissed: bool) {
        let _ = self.announcements.try_update(|list| {
            if let Some(a) = list.iter_mut().find(|a| a.id == id) {
                a.dismissed = dismissed;
            }
        });
    }
}

#[component]
pub fn AnnouncementBanner(
    #[prop(optional)] pinned_only: bool,
    #[prop(optional)] inline_only: bool,
) -> impl IntoView {
    let ctx = crate::app();
    let expanded = RwSignal::new(false);
    let last_ann_id = RwSignal::new(String::new());
    let alerted_ids = RwSignal::new(std::collections::HashSet::<String>::new());
    // With a mouse the scroller reserves a scrollbar gutter, which an inline
    // banner cannot paint: there the banner is pinned above the scroller so
    // its fill runs to the window edge, like the top bar's.
    let fine_pointer = web_sys::window()
        .and_then(|w| {
            w.match_media("(hover: hover) and (pointer: fine)")
                .ok()
                .flatten()
        })
        .is_some_and(|m| m.matches());
    let is_admin = Memo::new(move |_| {
        ctx.session
            .with(|s| s.as_ref().is_some_and(|x| x.user.is_admin))
    });

    // Whatever a click handler creates lives only as long as the view it is in, and dismissing
    // removes that view. Undo and the request that follows it have to belong to the app instead.
    let app_owner =
        StoredValue::new(std::iter::successors(Owner::current(), |owner| owner.parent()).last());

    let user_id = move || {
        ctx.session
            .try_with_untracked(|s| s.as_ref().map(|x| x.user.id.clone()))
            .flatten()
    };

    let dismiss = move |id: String| {
        ctx.set_announcement_dismissed(&id, true);
        let dismissed_by = user_id();
        let url = format!("/api/hub/announcements/{id}/dismiss");

        // Set once the dismissal has been undone or sent, so only one of the three below acts.
        let settled = Arc::new(AtomicBool::new(false));

        // Closing or reloading the page cuts the time to undo short.
        window_event_listener(leptos::ev::pagehide, {
            let (settled, url) = (Arc::clone(&settled), url.clone());
            move |_| {
                if !settled.swap(true, Ordering::SeqCst) {
                    crate::tube::bridge::send_beacon_text(&url, "");
                }
            }
        });

        let undo = {
            let (settled, id) = (Arc::clone(&settled), id.clone());
            move |()| {
                if settled.swap(true, Ordering::SeqCst) {
                    return;
                }
                ctx.set_announcement_dismissed(&id, false);
                ctx.dismiss_toast_after_action();
            }
        };

        let send = move |()| {
            // Signing out clears the messages on screen, which also ends up here.
            if settled.swap(true, Ordering::SeqCst) || user_id() != dismissed_by {
                return;
            }
            let (id, url, dismissed_by) = (id.clone(), url.clone(), dismissed_by.clone());
            spawn_local(async move {
                let Err(err) = api_post_empty::<serde_json::Value>(&url).await else {
                    return;
                };
                // Not found: an admin removed it, so there is nothing left to hide.
                if err.status == 404 || user_id() != dismissed_by {
                    return;
                }
                ctx.set_announcement_dismissed(&id, false);
                ctx.show_toast(
                    "bad",
                    format!("Couldn't hide the announcement: {}", err.message),
                );
            });
        };

        let offer_undo = move || {
            ctx.show_toast_with_action_and_expire(
                "accent",
                "Announcement hidden.",
                "Undo",
                Callback::new(undo),
                Callback::new(send),
                5_000,
            );
        };
        match app_owner.get_value() {
            Some(owner) => owner.with(offer_undo),
            None => offer_undo(),
        }
    };

    view! {
        {move || {
            let route = ctx.route.get();
            let route_full_bleed = route.is_full_bleed();
            let is_tube_watch = route == crate::Route::Tube
                && ctx.path.with(|p| {
                    matches!(
                        crate::tube::routing::parse_tube_view(p),
                        crate::tube::routing::TubeView::Watch { .. }
                    )
                });
            let visible = ctx
                .announcements
                .get()
                .into_iter()
                .find(|a| a.active && !a.dismissed);

            visible.and_then(|ann| {
                let is_critical = ann.tone == AnnouncementTone::Bad;
                let should_pin = is_critical || route_full_bleed || is_tube_watch || fine_pointer;
                if pinned_only && !should_pin {
                    return None;
                }
                if inline_only && should_pin {
                    return None;
                }
                if last_ann_id.get_untracked() != ann.id {
                    last_ann_id.set(ann.id.clone());
                    expanded.set(false);
                }

                let id = ann.id.clone();
                let tone = ann.tone.css_tone().to_string();
                let icon = announcement_icon(ann.tone);
                let has_body = !ann.body.is_empty();
                let body_text = ann.body.clone();
                let title_text = ann.title.clone();
                let first_alert = is_critical
                    && alerted_ids
                        .try_update_untracked(|seen| seen.insert(ann.id.clone()))
                        .unwrap_or(false);
                let role = if first_alert { "alert" } else { "status" };
                let aria_live = if first_alert { "assertive" } else { "polite" };

                Some(view! {
                    <div
                        class=move || {
                            if expanded.get() {
                                "mh-announce-bar mh-announce-bar--expanded"
                            } else {
                                "mh-announce-bar"
                            }
                        }
                        data-tone=tone
                        role=role
                        aria-live=aria_live
                    >
                        <span class="mh-announce-icon">
                            <Icon name=icon class="af-icon--sm" />
                        </span>
                        <button
                            type="button"
                            class="mh-announce-toggle"
                            aria-expanded=move || expanded.get().to_string()
                            on:click=move |_| expanded.update(|v| *v = !*v)
                        >
                            <span class=move || {
                                if expanded.get() {
                                    "mh-announce-copy mh-announce-copy--expanded"
                                } else {
                                    "mh-announce-copy"
                                }
                            }>
                                <strong class="mh-announce-title">{title_text}</strong>
                                {has_body.then(|| view! {
                                    " "
                                    <span class="mh-announce-body">{body_text}</span>
                                })}
                            </span>
                            {has_body.then(|| view! {
                                <span class="mh-announce-more" aria-hidden="true">
                                    {move || if expanded.get() { "Less" } else { "More" }}
                                </span>
                            })}
                        </button>
                        <div class="mh-announce-actions">
                            {move || {
                                is_admin.get().then(|| {
                                    view! {
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--xs mh-announce-manage"
                                            data-variant="ghost"
                                            on:click=move |_| ctx.announcement_modal_open.set(true)
                                        >
                                            "Manage"
                                        </button>
                                    }
                                })
                            }}
                            <button
                                type="button"
                                class="af-v2-icon-btn af-v2-icon-btn--sm mh-announce-dismiss"
                                data-variant="ghost"
                                aria-label="Dismiss announcement"
                                title="Dismiss"
                                on:click=move |_| dismiss(id.clone())
                            >
                                <Icon name=IconName::X class="af-icon--sm" />
                            </button>
                        </div>
                    </div>
                })
            })
        }}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::UserSummary;

    fn notification(id: &str, read: bool) -> NotificationItem {
        NotificationItem {
            id: id.to_string(),
            kind: NotificationKind::Mention,
            title: id.to_string(),
            body: String::new(),
            link_path: "/discuss".to_string(),
            actor: None,
            read,
            created_at: "2026-12-12T18:00:00Z".to_string(),
        }
    }

    fn unread_ids(list: &[NotificationItem]) -> Vec<&str> {
        list.iter()
            .filter(|n| !n.read)
            .map(|n| n.id.as_str())
            .collect()
    }

    #[test]
    fn a_refresh_does_not_bring_back_a_dismissed_announcement() {
        let announcement = |id: &str, dismissed| Announcement {
            id: id.to_string(),
            title: "Maintenance".to_string(),
            body: String::new(),
            tone: AnnouncementTone::Info,
            author: UserSummary {
                id: "admin".to_string(),
                username: "admin".to_string(),
                display_name: "Admin".to_string(),
                is_admin: true,
                has_avatar: false,
                avatar_url: None,
            },
            active: true,
            expires_at: None,
            created_at: "2026-12-12T18:00:00Z".to_string(),
            dismissed,
        };
        let current = [announcement("a", true), announcement("b", false)];
        // The server hasn't been told about "a" yet; "b" was dismissed on another device.
        let mut fresh = [
            announcement("a", false),
            announcement("b", true),
            announcement("c", false),
        ];
        keep_dismissed(&current, &mut fresh);
        assert_eq!(fresh.map(|a| a.dismissed), [true, true, false]);
    }

    #[test]
    fn the_bell_says_all_caught_up_only_once_the_list_has_loaded() {
        let failed = || Some(Err("offline".to_string()));
        assert_eq!(bell_notice(true, None), Some(BellNotice::Loading));
        assert_eq!(
            bell_notice(true, failed()),
            Some(BellNotice::Failed("offline".to_string()))
        );
        assert_eq!(bell_notice(true, Some(Ok(()))), Some(BellNotice::CaughtUp));
        // One that arrived live doesn't mean the rest are here.
        assert_eq!(
            bell_notice(false, failed()),
            Some(BellNotice::Failed("offline".to_string()))
        );
        assert_eq!(bell_notice(false, Some(Ok(()))), None);
    }

    #[test]
    fn failed_mark_all_read_restores_badge_and_markers() {
        // 40 unread on the server, of which the list holds two.
        let before = vec![
            notification("a", false),
            notification("b", true),
            notification("c", false),
        ];
        let mut list = before.clone();
        let mut unread = 40;

        let cleared = clear_unread(&mut list, &mut unread, None);
        assert_eq!(unread, 0);
        assert!(unread_ids(&list).is_empty());

        cleared.restore(&mut list, &mut unread);
        assert_eq!(unread, 40);
        assert_eq!(list, before, "rows read before the click stay read");
    }

    #[test]
    fn failed_mark_all_read_keeps_a_notification_that_arrived_meanwhile() {
        let mut list = vec![notification("a", false), notification("b", false)];
        let mut unread = 2;
        let cleared = clear_unread(&mut list, &mut unread, None);

        list.insert(0, notification("new", false));
        unread += 1;

        cleared.restore(&mut list, &mut unread);
        assert_eq!(unread, 3);
        assert_eq!(unread_ids(&list), ["new", "a", "b"]);
    }

    #[test]
    fn failed_mark_one_read_restores_only_that_notification() {
        let mut list = vec![notification("a", false), notification("b", false)];
        let mut unread = 2;

        let cleared = clear_unread(&mut list, &mut unread, Some("b"));
        assert_eq!(unread, 1);
        assert_eq!(unread_ids(&list), ["a"]);

        cleared.restore(&mut list, &mut unread);
        assert_eq!(unread, 2);
        assert_eq!(unread_ids(&list), ["a", "b"]);

        // Nothing to take off a badge that is already empty.
        let mut none = 0;
        assert_eq!(clear_unread(&mut list, &mut none, Some("a")).count, 0);
        assert_eq!(none, 0);
    }
}
