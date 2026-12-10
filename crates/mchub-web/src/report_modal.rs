//! Accessible modal for reporting a chat message to household administrators.

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    CreateMessageReportRequest, MessageReportResponse, ReportReason, MAX_REPORT_NOTE_CHARS,
};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{api_post, clean_display_name, encode_uri_component, focus_by_id};
use crate::components::Callout;
use crate::icons::{Icon, IconName};

const REPORT_CLOSE_ID: &str = "report-msg-modal-close";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReportMessageTarget {
    pub message_id: String,
    pub author_name: String,
    pub excerpt: String,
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

fn restore_focus(
    trigger: StoredValue<Option<web_sys::HtmlElement>, LocalStorage>,
    fallback_id: Option<String>,
) {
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
        if let Some(id) = fallback_id {
            focus_by_id(&id);
        }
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

fn shorten_preview(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let head: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{}…", head.trim_end())
}

#[component]
pub fn ReportMessageModal(target: RwSignal<Option<ReportMessageTarget>>) -> impl IntoView {
    let ctx = crate::app();

    let reason = RwSignal::new(ReportReason::Spam);
    let note = RwSignal::new(String::new());
    let submitting = RwSignal::new(false);
    let error_msg = RwSignal::new(None::<String>);

    let backdrop_pressed = StoredValue::new(false);
    let dialog_ref = NodeRef::<leptos::html::Div>::new();
    let trigger_el = StoredValue::new_local(None::<web_sys::HtmlElement>);
    let last_msg_id = StoredValue::new(None::<String>);

    Effect::new(move |prev: Option<bool>| {
        let current = target.get();
        let is_open = current.is_some();
        if let Some(ref info) = current {
            last_msg_id.set_value(Some(info.message_id.clone()));
        }
        if is_open && prev != Some(true) {
            trigger_el.set_value(active_html_element());
            reason.set(ReportReason::Spam);
            note.set(String::new());
            submitting.set(false);
            error_msg.set(None);
            spawn_local(async move {
                TimeoutFuture::new(0).await;
                if target.try_get_untracked().flatten().is_some() {
                    focus_by_id(REPORT_CLOSE_ID);
                }
            });
        } else if !is_open && prev == Some(true) {
            let fallback = last_msg_id
                .try_get_value()
                .flatten()
                .map(|mid| format!("msg-more-{mid}"));
            restore_focus(trigger_el, fallback);
        }
        is_open
    });

    let keydown_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() == "Escape"
            && target.try_get_untracked().flatten().is_some()
            && !submitting.try_get_untracked().unwrap_or(false)
        {
            ev.prevent_default();
            target.set(None);
        }
    });
    on_cleanup(move || keydown_handle.remove());

    let submit_report = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        if submitting.get_untracked() {
            return;
        }
        let Some(info) = target.get_untracked() else {
            return;
        };
        let clean_note = note.get_untracked().trim().to_string();
        if clean_note.chars().count() > MAX_REPORT_NOTE_CHARS {
            error_msg.set(Some(format!(
                "Details must be {MAX_REPORT_NOTE_CHARS} characters or fewer."
            )));
            return;
        }
        let req = CreateMessageReportRequest {
            reason: reason.get_untracked(),
            note: (!clean_note.is_empty()).then_some(clean_note),
        };
        submitting.set(true);
        error_msg.set(None);
        let msg_id = info.message_id.clone();
        spawn_local(async move {
            let url = format!(
                "/api/hub/chat/messages/{}/report",
                encode_uri_component(&msg_id)
            );
            let res =
                api_post::<CreateMessageReportRequest, MessageReportResponse>(&url, &req).await;
            let _ = submitting.try_set(false);
            match res {
                Ok(resp) => {
                    let _ = target.try_set(None);
                    if resp.already_reported {
                        ctx.show_toast(
                            "ok",
                            "You already reported this message — a moderator will review it.",
                        );
                    } else {
                        ctx.show_toast("ok", "Report sent to household admins.");
                    }
                }
                Err(err) => {
                    let _ = error_msg.try_set(Some(err.message));
                }
            }
        });
    };

    view! {
        <Show when=move || target.get().is_some()>
            <div
                class="mh-backdrop"
                on:pointerdown=move |ev| {
                    backdrop_pressed.set_value(ev.target() == ev.current_target());
                }
                on:click=move |ev| {
                    let pressed = backdrop_pressed.get_value();
                    backdrop_pressed.set_value(false);
                    if pressed
                        && ev.target() == ev.current_target()
                        && !submitting.get_untracked()
                    {
                        target.set(None);
                    }
                }
            >
                <div
                    node_ref=dialog_ref
                    class="mh-modal mh-report-modal"
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby="report-msg-title"
                    on:keydown=move |ev| {
                        if let Some(el) = dialog_ref.get_untracked() {
                            trap_dialog_focus(&ev, el.as_ref());
                        }
                    }
                >
                    <div class="mh-dialog-head">
                        <div class="mh-dialog-head-copy">
                            <h2 id="report-msg-title" class="mh-dialog-title">
                                "Report message"
                            </h2>
                            <p class="mh-dialog-sub">
                                "Flag this message privately for an admin to review."
                            </p>
                        </div>
                        <button
                            id=REPORT_CLOSE_ID
                            type="button"
                            class="af-v2-icon-btn af-v2-icon-btn--sm"
                            data-variant="ghost"
                            aria-label="Close Report message dialog"
                            disabled=move || submitting.get()
                            on:click=move |_| target.set(None)
                        >
                            <Icon name=IconName::X class="af-icon--sm" />
                        </button>
                    </div>

                    <form class="mh-dialog-body mh-report-form" on:submit=submit_report>
                        {move || {
                            target.get().map(|info| {
                                let author = clean_display_name(&info.author_name);
                                let preview = shorten_preview(&info.excerpt, 180);
                                view! {
                                    <div class="mh-report-quote">
                                        <span class="mh-report-quote-author">{author}</span>
                                        <p class="mh-report-quote-body">{preview}</p>
                                    </div>
                                }
                            })
                        }}

                        {move || {
                            error_msg.get().map(|err| {
                                view! {
                                    <Callout tone="bad" title="Could not send report" body=err />
                                }
                            })
                        }}

                        <fieldset class="mh-report-reasons">
                            <legend class="af-v2-label">"Why are you reporting this?"</legend>
                            <div class="mh-report-radio-list">
                                {ReportReason::ALL
                                    .into_iter()
                                    .map(|r| {
                                        let radio_id = format!("report-reason-{}", r.as_str());
                                        let label_for = radio_id.clone();
                                        view! {
                                            <label class="mh-report-radio-row" for=label_for>
                                                <input
                                                    id=radio_id
                                                    type="radio"
                                                    name="report_reason"
                                                    value=r.as_str()
                                                    prop:checked=move || reason.get() == r
                                                    on:change=move |_| reason.set(r)
                                                />
                                                <span>{r.label()}</span>
                                            </label>
                                        }
                                    })
                                    .collect_view()}
                            </div>
                        </fieldset>

                        <div class="af-v2-field">
                            <label class="af-v2-label" for="report-msg-note">
                                "Additional details (optional)"
                            </label>
                            <textarea
                                id="report-msg-note"
                                class="af-v2-textarea"
                                rows=3
                                maxlength=MAX_REPORT_NOTE_CHARS as i64
                                placeholder="Share any helpful context for a household admin..."
                                prop:value=move || note.get()
                                on:input=move |ev| note.set(event_target_value(&ev))
                            />
                            <div class="mh-report-char-count">
                                {move || format!("{} / {}", note.with(|n| n.chars().count()), MAX_REPORT_NOTE_CHARS)}
                            </div>
                        </div>

                        <div class="mh-dialog-foot">
                            <button
                                type="button"
                                class="af-v2-btn"
                                data-variant="ghost"
                                disabled=move || submitting.get()
                                on:click=move |_| target.set(None)
                            >
                                "Cancel"
                            </button>
                            <button
                                type="submit"
                                class="af-v2-btn-primary"
                                disabled=move || submitting.get()
                            >
                                <Icon name=IconName::Flag class="af-icon--sm" />
                                <span>
                                    {move || if submitting.get() { "Sending..." } else { "Submit report" }}
                                </span>
                            </button>
                        </div>
                    </form>
                </div>
            </div>
        </Show>
    }
}
