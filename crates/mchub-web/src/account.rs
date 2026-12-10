//! Account modals opened from the Account & Display Settings popover:
//! - `NotificationSettingsModal`: per-kind in-app notification toggles that save immediately.
//! - `YourDataModal`: JSON data export download and verified "Delete my McHub data" flow.

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    ApiErrorResponse, DeleteAccountDataRequest, DeleteAccountDataResponse, NotificationKind,
    NotificationPrefsResponse, UpdateNotificationPrefsRequest,
};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::{spawn_local, JsFuture};
use web_sys::{Headers, Request, RequestCache, RequestCredentials, RequestInit, Response};

use crate::api::{api_get, api_post, api_put, focus_by_id};
use crate::components::{Callout, Chip};
use crate::icons::{Icon, IconName};

const NOTIF_PREFS_CLOSE_ID: &str = "notif-prefs-modal-close";
const YOUR_DATA_CLOSE_ID: &str = "your-data-modal-close";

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

fn notif_kind_copy(kind: NotificationKind) -> (&'static str, &'static str) {
    match kind {
        NotificationKind::Mention => (
            "@mentions",
            "When someone mentions your name in Chat or Help & Fixes",
        ),
        NotificationKind::ThreadReply => (
            "Thread replies",
            "Replies in chat threads you started or joined",
        ),
        NotificationKind::IssueStatus => (
            "Status updates on problems",
            "When an admin updates a problem you reported or follow",
        ),
        NotificationKind::IssueComment => (
            "New comments on problems",
            "New replies on problems you reported or follow",
        ),
        NotificationKind::SeerrAvailable => (
            "Requests: your title is available",
            "When a movie or show you asked for is ready to watch",
        ),
        NotificationKind::Moderation => (
            "Moderation updates",
            "When a moderator reviews something you reported (always on)",
        ),
    }
}

#[derive(Clone, PartialEq, Eq)]
enum PrefSaveState {
    Idle,
    Saving,
    Saved,
    Failed(String),
}

#[component]
pub fn NotificationSettingsModal(open: RwSignal<bool>) -> impl IntoView {
    let ctx = crate::app();

    let loading = RwSignal::new(false);
    let save_state = RwSignal::new(PrefSaveState::Idle);
    let load_error = RwSignal::new(None::<String>);
    let saving_kind = RwSignal::new(None::<NotificationKind>);

    let backdrop_pressed = StoredValue::new(false);
    let dialog_ref = NodeRef::<leptos::html::Div>::new();
    let trigger_el = StoredValue::new_local(None::<web_sys::HtmlElement>);

    let load_prefs = move || {
        loading.set(true);
        load_error.set(None);
        spawn_local(async move {
            match api_get::<NotificationPrefsResponse>("/api/hub/notifications/prefs").await {
                Ok(resp) => {
                    let _ = ctx.notification_prefs.try_set(resp.prefs);
                }
                Err(err) => {
                    let _ = load_error.try_set(Some(err.message));
                }
            }
            let _ = loading.try_set(false);
        });
    };

    Effect::new(move |prev: Option<bool>| {
        let is_open = open.get();
        if is_open && prev != Some(true) {
            trigger_el.set_value(active_html_element());
            save_state.set(PrefSaveState::Idle);
            load_error.set(None);
            saving_kind.set(None);
            load_prefs();
            spawn_local(async move {
                TimeoutFuture::new(0).await;
                if open.try_get_untracked().unwrap_or(false) {
                    focus_by_id(NOTIF_PREFS_CLOSE_ID);
                }
            });
        } else if !is_open && prev == Some(true) {
            restore_focus(trigger_el);
        }
        is_open
    });

    let keydown_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() == "Escape" && open.try_get_untracked().unwrap_or(false) {
            open.set(false);
        }
    });
    on_cleanup(move || keydown_handle.remove());

    let toggle_kind = move |kind: NotificationKind| {
        if saving_kind.get_untracked().is_some() {
            return;
        }
        let previous = ctx.notification_prefs.get_untracked();
        let next_enabled = !previous.is_enabled(kind);
        let mut optimistic = previous;
        optimistic.set_kind(kind, next_enabled);
        ctx.notification_prefs.set(optimistic);
        saving_kind.set(Some(kind));
        save_state.set(PrefSaveState::Saving);

        let mut req = UpdateNotificationPrefsRequest::default();
        match kind {
            NotificationKind::Mention => req.mention = Some(next_enabled),
            NotificationKind::ThreadReply => req.thread_reply = Some(next_enabled),
            NotificationKind::IssueStatus => req.issue_status = Some(next_enabled),
            NotificationKind::IssueComment => req.issue_comment = Some(next_enabled),
            NotificationKind::SeerrAvailable => req.seerr_available = Some(next_enabled),
            // Moderation notices are always delivered and have no toggle.
            NotificationKind::Moderation => {}
        }

        spawn_local(async move {
            match api_put::<UpdateNotificationPrefsRequest, NotificationPrefsResponse>(
                "/api/hub/notifications/prefs",
                &req,
            )
            .await
            {
                Ok(resp) => {
                    let _ = ctx.notification_prefs.try_set(resp.prefs);
                    let _ = save_state.try_set(PrefSaveState::Saved);
                }
                Err(err) => {
                    let _ = ctx.notification_prefs.try_set(previous);
                    let _ = save_state.try_set(PrefSaveState::Failed(err.message));
                }
            }
            let _ = saving_kind.try_set(None);
        });
    };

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
                    class="mh-modal mh-account-modal"
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby="notif-prefs-modal-title"
                    on:keydown=move |ev| {
                        if let Some(el) = dialog_ref.get_untracked() {
                            trap_dialog_focus(&ev, el.as_ref());
                        }
                    }
                >
                    <div class="mh-dialog-head">
                        <div class="mh-dialog-head-copy">
                            <h2 id="notif-prefs-modal-title" class="mh-dialog-title">
                                "Notification settings"
                            </h2>
                            <p class="mh-dialog-sub">
                                "Choose which in-app notifications you receive across your devices."
                            </p>
                        </div>
                        <button
                            id=NOTIF_PREFS_CLOSE_ID
                            type="button"
                            class="af-v2-icon-btn af-v2-icon-btn--sm"
                            data-variant="ghost"
                            aria-label="Close Notification settings"
                            on:click=move |_| open.set(false)
                        >
                            <Icon name=IconName::X class="af-icon--sm" />
                        </button>
                    </div>

                    <div class="mh-dialog-body">
                        {move || {
                            load_error.get().map(|err| {
                                view! {
                                    <Callout
                                        tone="bad"
                                        title="Could not load notification settings"
                                        body=err
                                    />
                                }
                            })
                        }}

                        {move || {
                            if let PrefSaveState::Failed(err) = save_state.get() {
                                Some(view! {
                                    <Callout
                                        tone="bad"
                                        title="Could not save change"
                                        body=err
                                    />
                                })
                            } else {
                                None
                            }
                        }}

                        {move || {
                            if loading.get() {
                                return view! {
                                    <div
                                        class="mh-pref-list"
                                        aria-busy="true"
                                        aria-label="Loading notification settings"
                                    >
                                        <div class="af-v2-skeleton mh-skeleton--row" />
                                        <div class="af-v2-skeleton mh-skeleton--row" />
                                        <div class="af-v2-skeleton mh-skeleton--row" />
                                    </div>
                                }
                                .into_any();
                            }

                            view! {
                                <div class="mh-pref-list" role="group" aria-label="In-app notification toggles">
                                    {NotificationKind::ALL
                                        .into_iter()
                                        .map(|kind| {
                                            let (title, hint) = notif_kind_copy(kind);
                                            let row_id = format!("notif-pref-{}", kind.as_str());
                                            view! {
                                                <button
                                                    id=row_id
                                                    type="button"
                                                    class="mh-pref-row"
                                                    role="switch"
                                                    aria-checked=move || {
                                                        ctx.notification_prefs
                                                            .with(|p| p.is_enabled(kind))
                                                            .to_string()
                                                    }
                                                    disabled=move || saving_kind.get().is_some()
                                                    on:click=move |_| toggle_kind(kind)
                                                >
                                                    <span class="mh-pref-copy">
                                                        <span class="mh-pref-title">{title}</span>
                                                        <span class="mh-pref-hint">{hint}</span>
                                                    </span>
                                                    <span
                                                        class=move || {
                                                            if ctx.notification_prefs.with(|p| p.is_enabled(kind)) {
                                                                "mh-switch mh-switch--on"
                                                            } else {
                                                                "mh-switch"
                                                            }
                                                        }
                                                        aria-hidden="true"
                                                    >
                                                        <span class="mh-switch-thumb"></span>
                                                    </span>
                                                </button>
                                            }
                                        })
                                        .collect_view()}

                                    <div class="mh-pref-row mh-pref-row--locked">
                                        <span class="mh-pref-copy">
                                            <span class="mh-pref-title">"Announcements"</span>
                                            <span class="mh-pref-hint">
                                                "Household notices from your server admin always stay on"
                                            </span>
                                        </span>
                                        <Chip tone="accent" xs=true>"Always on"</Chip>
                                    </div>
                                </div>
                            }
                            .into_any()
                        }}
                    </div>

                    <div class="mh-dialog-foot mh-account-foot">
                        <div class="mh-pref-status" role="status" aria-live="polite">
                            {move || match save_state.get() {
                                PrefSaveState::Idle => view! {
                                    <span class="mh-pref-status-text">"Changes save automatically."</span>
                                }
                                .into_any(),
                                PrefSaveState::Saving => view! {
                                    <span class="mh-pref-status-text">"Saving…"</span>
                                }
                                .into_any(),
                                PrefSaveState::Saved => view! {
                                    <span class="mh-pref-status-text mh-pref-status-text--ok">
                                        <Icon name=IconName::Check class="af-icon--sm" />
                                        <span>"Saved"</span>
                                    </span>
                                }
                                .into_any(),
                                PrefSaveState::Failed(_) => view! {
                                    <span class="mh-pref-status-text mh-pref-status-text--bad">
                                        <Icon name=IconName::CircleAlert class="af-icon--sm" />
                                        <span>"Save failed"</span>
                                    </span>
                                }
                                .into_any(),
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

fn extract_disposition_filename(header_val: Option<String>, fallback: &str) -> String {
    if let Some(raw) = header_val {
        for part in raw.split(';') {
            let trimmed = part.trim();
            if let Some(rest) = trimmed
                .strip_prefix("filename=")
                .or_else(|| trimmed.strip_prefix("FILENAME="))
            {
                let clean = rest.trim().trim_matches('"').trim();
                if !clean.is_empty() && !clean.contains('/') && !clean.contains('\\') {
                    return clean.to_string();
                }
            }
        }
    }
    fallback.to_string()
}

fn trigger_blob_download(blob: &web_sys::Blob, filename: &str) -> Result<(), String> {
    let global = js_sys::global();
    let url_ctor = js_sys::Reflect::get(&global, &wasm_bindgen::JsValue::from_str("URL"))
        .map_err(|_| "Browser download API unavailable.".to_string())?;
    let create_fn = js_sys::Reflect::get(
        &url_ctor,
        &wasm_bindgen::JsValue::from_str("createObjectURL"),
    )
    .map_err(|_| "Browser download API unavailable.".to_string())?
    .dyn_into::<js_sys::Function>()
    .map_err(|_| "Browser download API unavailable.".to_string())?;

    let blob_url = create_fn
        .call1(&url_ctor, blob.as_ref())
        .ok()
        .and_then(|v| v.as_string())
        .ok_or_else(|| "Failed to prepare download file.".to_string())?;

    let doc = web_sys::window()
        .and_then(|w| w.document())
        .ok_or_else(|| "Browser document unavailable.".to_string())?;
    let body = doc
        .body()
        .ok_or_else(|| "Browser document unavailable.".to_string())?;
    let anchor = doc
        .create_element("a")
        .map_err(|_| "Failed to create download link.".to_string())?;
    let _ = anchor.set_attribute("href", &blob_url);
    let _ = anchor.set_attribute("download", filename);
    let _ = anchor.set_attribute("class", "af-sr-only");
    let _ = body.append_child(&anchor);
    if let Ok(html_el) = anchor.clone().dyn_into::<web_sys::HtmlElement>() {
        html_el.click();
    }
    anchor.remove();

    let revoke_url_ctor = url_ctor;
    let revoke_blob_url = blob_url;
    spawn_local(async move {
        TimeoutFuture::new(30_000).await;
        if let Ok(revoke_fn_val) = js_sys::Reflect::get(
            &revoke_url_ctor,
            &wasm_bindgen::JsValue::from_str("revokeObjectURL"),
        ) {
            if let Ok(revoke_fn) = revoke_fn_val.dyn_into::<js_sys::Function>() {
                let _ = revoke_fn.call1(
                    &revoke_url_ctor,
                    &wasm_bindgen::JsValue::from_str(&revoke_blob_url),
                );
            }
        }
    });

    Ok(())
}

async fn download_account_export(fallback_username: &str) -> Result<String, String> {
    let window = web_sys::window().ok_or_else(|| "Browser window unavailable.".to_string())?;
    let init = RequestInit::new();
    init.set_method("GET");
    init.set_credentials(RequestCredentials::Include);
    init.set_cache(RequestCache::NoStore);

    let headers = Headers::new().map_err(|_| "Failed to prepare download headers.".to_string())?;
    let _ = headers.set("Accept", "application/json");
    init.set_headers(&headers);

    let request = Request::new_with_str_and_init("/api/hub/account/export", &init)
        .map_err(|_| "Failed to create download request.".to_string())?;
    let resp_val = JsFuture::from(window.fetch_with_request(&request))
        .await
        .map_err(|_| "Network request failed. Check your connection.".to_string())?;
    let resp: Response = resp_val
        .dyn_into()
        .map_err(|_| "Invalid server response.".to_string())?;

    let status = resp.status();
    if !resp.ok() {
        let text = match resp.text() {
            Ok(p) => JsFuture::from(p)
                .await
                .ok()
                .and_then(|v| v.as_string())
                .unwrap_or_default(),
            Err(_) => String::new(),
        };
        if let Ok(parsed) = serde_json::from_str::<ApiErrorResponse>(&text) {
            return Err(parsed.error);
        }
        return Err(format!(
            "Could not download your data ({status}). Try again."
        ));
    }

    let fallback_name = format!("mchub-export-{fallback_username}.json");
    let disp = resp.headers().get("content-disposition").ok().flatten();
    let filename = extract_disposition_filename(disp, &fallback_name);

    let blob_promise = resp
        .blob()
        .map_err(|_| "Failed to read export file.".to_string())?;
    let blob_val = JsFuture::from(blob_promise)
        .await
        .map_err(|_| "Failed to decode export file.".to_string())?;
    let blob: web_sys::Blob = blob_val
        .dyn_into()
        .map_err(|_| "Invalid export file blob.".to_string())?;

    trigger_blob_download(&blob, &filename)?;
    Ok(filename)
}

#[component]
pub fn YourDataModal(open: RwSignal<bool>) -> impl IntoView {
    let ctx = crate::app();

    let exporting = RwSignal::new(false);
    let export_error = RwSignal::new(None::<String>);
    let export_done = RwSignal::new(None::<String>);

    let confirm_username = RwSignal::new(String::new());
    let password = RwSignal::new(String::new());
    let show_password = RwSignal::new(false);
    let deleting = RwSignal::new(false);
    let delete_error = RwSignal::new(None::<String>);

    let backdrop_pressed = StoredValue::new(false);
    let dialog_ref = NodeRef::<leptos::html::Div>::new();
    let trigger_el = StoredValue::new_local(None::<web_sys::HtmlElement>);

    let expected_username = Memo::new(move |_| {
        ctx.session.with(|s| {
            s.as_ref()
                .map(|x| x.user.username.clone())
                .unwrap_or_default()
        })
    });

    Effect::new(move |prev: Option<bool>| {
        let is_open = open.get();
        if is_open && prev != Some(true) {
            trigger_el.set_value(active_html_element());
            export_error.set(None);
            export_done.set(None);
            confirm_username.set(String::new());
            password.set(String::new());
            show_password.set(false);
            delete_error.set(None);
            deleting.set(false);
            spawn_local(async move {
                TimeoutFuture::new(0).await;
                if open.try_get_untracked().unwrap_or(false) {
                    focus_by_id(YOUR_DATA_CLOSE_ID);
                }
            });
        } else if !is_open && prev == Some(true) {
            password.set(String::new());
            restore_focus(trigger_el);
        }
        is_open
    });

    let keydown_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() == "Escape"
            && open.try_get_untracked().unwrap_or(false)
            && !deleting.try_get_untracked().unwrap_or(false)
        {
            open.set(false);
        }
    });
    on_cleanup(move || keydown_handle.remove());

    let on_export = move |_| {
        if exporting.get_untracked() {
            return;
        }
        let uname = expected_username.get_untracked();
        exporting.set(true);
        export_error.set(None);
        export_done.set(None);
        spawn_local(async move {
            match download_account_export(&uname).await {
                Ok(filename) => {
                    let _ = export_done.try_set(Some(format!("Downloaded {filename}")));
                    ctx.show_toast("ok", "Your McHub data export has been downloaded.");
                }
                Err(err) => {
                    let _ = export_error.try_set(Some(err));
                }
            }
            let _ = exporting.try_set(false);
        });
    };

    let can_submit_delete = Memo::new(move |_| {
        let expected = expected_username.get();
        let typed = confirm_username.get();
        let pass = password.get();
        !deleting.get()
            && !expected.is_empty()
            && typed.trim().eq_ignore_ascii_case(&expected)
            && !pass.is_empty()
    });

    let on_delete_submit = move |ev: web_sys::SubmitEvent| {
        ev.prevent_default();
        if deleting.get_untracked() {
            return;
        }
        let expected = expected_username.get_untracked();
        let typed = confirm_username.get_untracked().trim().to_string();
        let pass = password.get_untracked();

        if !typed.eq_ignore_ascii_case(&expected) {
            delete_error.set(Some(format!("Type your username ({expected}) to confirm.")));
            return;
        }
        if pass.is_empty() {
            delete_error.set(Some(
                "Enter your media account password to confirm.".to_string(),
            ));
            return;
        }

        deleting.set(true);
        delete_error.set(None);

        spawn_local(async move {
            let req = DeleteAccountDataRequest {
                confirm_username: typed,
                password: pass,
            };
            match api_post::<DeleteAccountDataRequest, DeleteAccountDataResponse>(
                "/api/hub/account/delete",
                &req,
            )
            .await
            {
                Ok(_) => {
                    let _ = password.try_set(String::new());
                    let _ = confirm_username.try_set(String::new());
                    let _ = deleting.try_set(false);
                    let _ = open.try_set(false);
                    ctx.finish_account_deleted();
                }
                Err(err) => {
                    let _ = deleting.try_set(false);
                    let _ = delete_error.try_set(Some(err.message));
                }
            }
        });
    };

    view! {
        <Show when=move || open.get()>
            <div
                class="mh-backdrop"
                on:pointerdown=move |ev| {
                    backdrop_pressed.set_value(ev.target() == ev.current_target());
                }
                on:click=move |ev| {
                    if backdrop_pressed.get_value()
                        && ev.target() == ev.current_target()
                        && !deleting.get_untracked()
                    {
                        open.set(false);
                    }
                    backdrop_pressed.set_value(false);
                }
            >
                <div
                    node_ref=dialog_ref
                    class="mh-modal mh-account-modal"
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby="your-data-modal-title"
                    on:keydown=move |ev| {
                        if let Some(el) = dialog_ref.get_untracked() {
                            trap_dialog_focus(&ev, el.as_ref());
                        }
                    }
                >
                    <div class="mh-dialog-head">
                        <div class="mh-dialog-head-copy">
                            <h2 id="your-data-modal-title" class="mh-dialog-title">
                                "Your data"
                            </h2>
                            <p class="mh-dialog-sub">
                                "Download a copy of your McHub activity or remove your McHub data."
                            </p>
                        </div>
                        <button
                            id=YOUR_DATA_CLOSE_ID
                            type="button"
                            class="af-v2-icon-btn af-v2-icon-btn--sm"
                            data-variant="ghost"
                            aria-label="Close Your data"
                            disabled=move || deleting.get()
                            on:click=move |_| open.set(false)
                        >
                            <Icon name=IconName::X class="af-icon--sm" />
                        </button>
                    </div>

                    <div class="mh-dialog-body">
                        <section class="mh-data-section" aria-labelledby="your-data-export-heading">
                            <div class="mh-data-section-head">
                                <h3 id="your-data-export-heading" class="mh-data-section-title">
                                    "Download your data"
                                </h3>
                                <p class="mh-data-section-copy">
                                    "Save a JSON copy of your profile, signed-in sessions, devices, saved drafts, chat messages, reactions, problem reports, comments, votes, notifications, and notification settings."
                                </p>
                            </div>

                            {move || {
                                export_error.get().map(|err| {
                                    view! {
                                        <Callout
                                            tone="bad"
                                            title="Could not download data"
                                            body=err
                                        />
                                    }
                                })
                            }}

                            <div class="mh-data-export-actions">
                                <button
                                    id="account-download-data-btn"
                                    type="button"
                                    class="af-v2-btn"
                                    disabled=move || exporting.get() || deleting.get()
                                    on:click=on_export
                                >
                                    <Icon name=IconName::Download class="af-icon--sm" />
                                    <span>
                                        {move || {
                                            if exporting.get() {
                                                "Preparing download…"
                                            } else {
                                                "Download my data"
                                            }
                                        }}
                                    </span>
                                </button>
                                {move || {
                                    export_done.get().map(|msg| {
                                        view! {
                                            <span class="mh-pref-status-text mh-pref-status-text--ok" role="status">
                                                <Icon name=IconName::Check class="af-icon--sm" />
                                                <span>{msg}</span>
                                            </span>
                                        }
                                    })
                                }}
                            </div>
                        </section>

                        <section
                            class="mh-data-section mh-data-section--danger"
                            aria-labelledby="your-data-delete-heading"
                        >
                            <div class="mh-data-section-head">
                                <h3 id="your-data-delete-heading" class="mh-data-section-title mh-data-section-title--bad">
                                    "Delete my McHub data"
                                </h3>
                                <p class="mh-data-section-copy">
                                    "This removes your McHub data. Your media account stays; signing in again starts fresh."
                                </p>
                                <p class="mh-data-section-note">
                                    "Your sessions, drafts, devices, notifications, settings, reactions, and votes are removed. Your chat messages and problem comments are replaced with a \"Message removed\" notice, and problems you reported stay for the household under \"Former member\"."
                                </p>
                            </div>

                            {move || {
                                delete_error.get().map(|err| {
                                    view! {
                                        <Callout
                                            tone="bad"
                                            title="Could not delete McHub data"
                                            body=err
                                        />
                                    }
                                })
                            }}

                            <form class="mh-delete-form" on:submit=on_delete_submit>
                                <div class="af-v2-field">
                                    <label class="af-v2-label" for="delete-account-username">
                                        {move || {
                                            let u = expected_username.get();
                                            format!("Type your username ({u}) to confirm")
                                        }}
                                    </label>
                                    <input
                                        id="delete-account-username"
                                        class="af-v2-input"
                                        type="text"
                                        autocomplete="off"
                                        autocapitalize="none"
                                        spellcheck="false"
                                        placeholder=move || expected_username.get()
                                        disabled=move || deleting.get()
                                        prop:value=move || confirm_username.get()
                                        on:input=move |ev| confirm_username.set(event_target_value(&ev))
                                    />
                                </div>

                                <div class="af-v2-field">
                                    <label class="af-v2-label" for="delete-account-password">
                                        "Media account password"
                                    </label>
                                    <div class="af-v2-input-wrap">
                                        <input
                                            id="delete-account-password"
                                            class="af-v2-input af-v2-input--affix"
                                            type=move || if show_password.get() { "text" } else { "password" }
                                            autocomplete="current-password"
                                            autocapitalize="none"
                                            spellcheck="false"
                                            placeholder="Enter your password"
                                            disabled=move || deleting.get()
                                            prop:value=move || password.get()
                                            on:input=move |ev| password.set(event_target_value(&ev))
                                        />
                                        <button
                                            type="button"
                                            class="af-v2-input-affix"
                                            aria-controls="delete-account-password"
                                            aria-pressed=move || show_password.get().to_string()
                                            aria-label="Show password"
                                            title=move || {
                                                if show_password.get() {
                                                    "Hide password"
                                                } else {
                                                    "Show password"
                                                }
                                            }
                                            on:click=move |_| show_password.update(|v| *v = !*v)
                                        >
                                            {move || {
                                                if show_password.get() {
                                                    view! { <Icon name=IconName::EyeOff class="af-icon--sm" /> }
                                                        .into_any()
                                                } else {
                                                    view! { <Icon name=IconName::Eye class="af-icon--sm" /> }
                                                        .into_any()
                                                }
                                            }}
                                        </button>
                                    </div>
                                </div>

                                <div class="mh-delete-actions">
                                    <button
                                        id="delete-account-submit-btn"
                                        type="submit"
                                        class="af-v2-btn"
                                        data-tone="bad"
                                        disabled=move || !can_submit_delete.get()
                                    >
                                        <Icon name=IconName::Trash2 class="af-icon--sm" />
                                        <span>
                                            {move || {
                                                if deleting.get() {
                                                    "Deleting McHub data…"
                                                } else {
                                                    "Delete my McHub data"
                                                }
                                            }}
                                        </span>
                                    </button>
                                </div>
                            </form>
                        </section>
                    </div>

                    <div class="mh-dialog-foot">
                        <button
                            type="button"
                            class="af-v2-btn"
                            disabled=move || deleting.get()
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

#[cfg(test)]
mod tests {
    use super::extract_disposition_filename;

    #[test]
    fn extracts_quoted_and_unquoted_export_filenames() {
        assert_eq!(
            extract_disposition_filename(
                Some("attachment; filename=\"mchub-export-alex-2026-12-10.json\"".to_string()),
                "fallback.json"
            ),
            "mchub-export-alex-2026-12-10.json"
        );
        assert_eq!(
            extract_disposition_filename(
                Some("attachment; filename=mchub-export-sam-2026-12-10.json".to_string()),
                "fallback.json"
            ),
            "mchub-export-sam-2026-12-10.json"
        );
        assert_eq!(
            extract_disposition_filename(
                Some("attachment; filename=\"../evil.json\"".to_string()),
                "fallback.json"
            ),
            "fallback.json"
        );
        assert_eq!(
            extract_disposition_filename(None, "fallback.json"),
            "fallback.json"
        );
    }
}
