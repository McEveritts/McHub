//! Account modals opened from the Account & Display Settings popover:
//! - `NotificationSettingsModal`: per-kind in-app notification toggles that save immediately.
//! - `YourDataModal`: JSON data export download and verified "Delete my McHub data" flow.

use std::pin::pin;

use futures::future::{select, Either};
use gloo_timers::future::TimeoutFuture;
use js_sys::{Array, ArrayBuffer, Function, Object, Promise, Reflect, Uint8Array};
use leptos::prelude::*;
use mchub_models::{
    ApiErrorResponse, DeleteAccountDataRequest, DeleteAccountDataResponse, NotificationKind,
    NotificationPrefsResponse, UpdateNotificationPrefsRequest, WebPushConfigResponse,
    WebPushStatusResponse, WebPushSubscriptionKeys, WebPushSubscriptionRequest,
    WebPushTestResponse, WebPushUnsubscribeRequest,
};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::{spawn_local, JsFuture};
use web_sys::{Headers, Request, RequestCache, RequestCredentials, RequestInit, Response};

use crate::api::{api_get, api_post, api_put, focus_by_id, send_test_push, ApiErr};
use crate::components::{Callout, Chip};
use crate::dialog::trap_tab_in_element;
use crate::icons::{Icon, IconName};

const NOTIF_PREFS_CLOSE_ID: &str = "notif-prefs-modal-close";
const YOUR_DATA_CLOSE_ID: &str = "your-data-modal-close";
const WEB_PUSH_READY_TIMEOUT_MS: u32 = 5_000;
const WEB_PUSH_ACTION_TIMEOUT_MS: u32 = 8_000;

fn decode_base64url(input: &str) -> Option<Vec<u8>> {
    fn decode_byte(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'-' => Some(62),
            b'_' => Some(63),
            _ => None,
        }
    }

    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Some(Vec::new());
    }
    let bytes = if trimmed.contains('=') {
        if !trimmed.len().is_multiple_of(4) {
            return None;
        }
        let stripped = trimmed.trim_end_matches('=');
        let pad_len = trimmed.len() - stripped.len();
        if pad_len > 2 || stripped.contains('=') {
            return None;
        }
        stripped.as_bytes()
    } else {
        trimmed.as_bytes()
    };
    if bytes.len() % 4 == 1 {
        return None;
    }

    let mut out = Vec::with_capacity((bytes.len() * 3) / 4);
    for chunk in bytes.chunks(4) {
        match *chunk {
            [a, b] => {
                let (v0, v1) = (decode_byte(a)?, decode_byte(b)?);
                if (v1 & 0x0f) != 0 {
                    return None;
                }
                out.push((v0 << 2) | (v1 >> 4));
            }
            [a, b, c] => {
                let (v0, v1, v2) = (decode_byte(a)?, decode_byte(b)?, decode_byte(c)?);
                if (v2 & 0x03) != 0 {
                    return None;
                }
                out.push((v0 << 2) | (v1 >> 4));
                out.push((v1 << 4) | (v2 >> 2));
            }
            [a, b, c, d] => {
                let (v0, v1, v2, v3) = (
                    decode_byte(a)?,
                    decode_byte(b)?,
                    decode_byte(c)?,
                    decode_byte(d)?,
                );
                out.push((v0 << 2) | (v1 >> 4));
                out.push((v1 << 4) | (v2 >> 2));
                out.push((v2 << 6) | v3);
            }
            _ => return None,
        }
    }
    Some(out)
}

fn encode_base64url(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        match *chunk {
            [b0, b1, b2] => {
                out.push(TABLE[(b0 >> 2) as usize] as char);
                out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
                out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
                out.push(TABLE[(b2 & 0x3f) as usize] as char);
            }
            [b0, b1] => {
                out.push(TABLE[(b0 >> 2) as usize] as char);
                out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
                out.push(TABLE[((b1 & 0x0f) << 2) as usize] as char);
            }
            [b0] => {
                out.push(TABLE[(b0 >> 2) as usize] as char);
                out.push(TABLE[((b0 & 0x03) << 4) as usize] as char);
            }
            _ => {}
        }
    }
    out
}

fn js_prop(target: &JsValue, key: &str) -> Result<JsValue, String> {
    Reflect::get(target, &JsValue::from_str(key))
        .map_err(|_| format!("Browser push API property `{key}` is unavailable."))
}

fn js_has_defined(target: &JsValue, key: &str) -> bool {
    let key_js = JsValue::from_str(key);
    let present = target
        .dyn_ref::<Object>()
        .and_then(|obj| Reflect::has(obj, &key_js).ok())
        .unwrap_or(false);
    present
        && Reflect::get(target, &key_js)
            .ok()
            .is_some_and(|val| !val.is_undefined() && !val.is_null())
}

fn js_call(target: &JsValue, method: &str, args: &[JsValue]) -> Result<JsValue, String> {
    let func: Function = js_prop(target, method)?
        .dyn_into()
        .map_err(|_| format!("Browser push API method `{method}` is unavailable."))?;
    let arg_list = Array::new();
    for arg in args {
        arg_list.push(arg);
    }
    Reflect::apply(&func, target, &arg_list)
        .map_err(|_| format!("Browser push API call `{method}` failed."))
}

fn js_call_promise(target: &JsValue, method: &str, args: &[JsValue]) -> Result<Promise, String> {
    js_call(target, method, args)?
        .dyn_into()
        .map_err(|_| format!("Browser push API call `{method}` did not return a Promise."))
}

fn web_push_supported() -> bool {
    let Some(window) = web_sys::window() else {
        return false;
    };
    let win_val: &JsValue = window.as_ref();
    if Reflect::get(win_val, &JsValue::from_str("isSecureContext"))
        .ok()
        .and_then(|v| v.as_bool())
        == Some(false)
    {
        return false;
    }
    if !js_has_defined(win_val, "PushManager") || !js_has_defined(win_val, "Notification") {
        return false;
    }
    let Ok(navigator) = js_prop(win_val, "navigator") else {
        return false;
    };
    js_has_defined(&navigator, "serviceWorker")
}

fn notification_permission() -> String {
    let Some(window) = web_sys::window() else {
        return "default".to_string();
    };
    let win_val: &JsValue = window.as_ref();
    js_prop(win_val, "Notification")
        .and_then(|notif| js_prop(&notif, "permission"))
        .ok()
        .and_then(|v| v.as_string())
        .unwrap_or_else(|| "default".to_string())
}

async fn request_notification_permission() -> Result<String, String> {
    let window = web_sys::window().ok_or_else(|| "Browser window unavailable.".to_string())?;
    let win_val: &JsValue = window.as_ref();
    let notif = js_prop(win_val, "Notification")?;
    let promise = js_call_promise(&notif, "requestPermission", &[])?;
    let result = JsFuture::from(promise)
        .await
        .map_err(|_| "Could not request browser notification permission.".to_string())?;
    Ok(result.as_string().unwrap_or_else(notification_permission))
}

async fn push_manager_ready(timeout_ms: u32) -> Result<JsValue, String> {
    let window = web_sys::window().ok_or_else(|| "Browser window unavailable.".to_string())?;
    let win_val: &JsValue = window.as_ref();
    let navigator = js_prop(win_val, "navigator")?;
    let sw = js_prop(&navigator, "serviceWorker")?;
    let ready_promise: Promise = js_prop(&sw, "ready")?
        .dyn_into()
        .map_err(|_| "Service worker API is unavailable.".to_string())?;
    let ready_fut = pin!(JsFuture::from(ready_promise));
    let timeout_fut = pin!(TimeoutFuture::new(timeout_ms));
    let registration = match select(ready_fut, timeout_fut).await {
        Either::Left((res, _)) => {
            res.map_err(|_| "Service worker registration is unavailable.".to_string())?
        }
        Either::Right(_) => {
            return Err("Service worker is not ready. Reload the page and try again.".to_string());
        }
    };
    let push_manager = js_prop(&registration, "pushManager")?;
    if push_manager.is_null() || push_manager.is_undefined() {
        return Err("Browser push manager is unavailable.".to_string());
    }
    Ok(push_manager)
}

async fn get_push_subscription(push_manager: &JsValue) -> Result<Option<JsValue>, String> {
    let promise = js_call_promise(push_manager, "getSubscription", &[])?;
    let sub = JsFuture::from(promise)
        .await
        .map_err(|_| "Could not inspect current browser push subscription.".to_string())?;
    if sub.is_null() || sub.is_undefined() {
        Ok(None)
    } else {
        Ok(Some(sub))
    }
}

async fn unsubscribe_push_object(sub: &JsValue) -> Result<(), String> {
    let promise = js_call_promise(sub, "unsubscribe", &[])?;
    JsFuture::from(promise)
        .await
        .map_err(|_| "Could not unsubscribe this browser from push alerts.".to_string())?;
    Ok(())
}

async fn subscribe_push_object(
    push_manager: &JsValue,
    key_bytes: &[u8],
) -> Result<JsValue, String> {
    let options = Object::new();
    Reflect::set(
        options.as_ref(),
        &JsValue::from_str("userVisibleOnly"),
        &JsValue::TRUE,
    )
    .map_err(|_| "Could not build browser push subscription options.".to_string())?;
    let key_array = Uint8Array::from(key_bytes);
    Reflect::set(
        options.as_ref(),
        &JsValue::from_str("applicationServerKey"),
        key_array.as_ref(),
    )
    .map_err(|_| "Could not set application server key for browser push.".to_string())?;
    let promise = js_call_promise(push_manager, "subscribe", &[options.into()])?;
    JsFuture::from(promise)
        .await
        .map_err(|_| "Could not subscribe this browser to push alerts.".to_string())
}

fn extract_subscription_key(sub: &JsValue, name: &str) -> Result<String, String> {
    let key_val = js_call(sub, "getKey", &[JsValue::from_str(name)])?;
    let buf: ArrayBuffer = key_val
        .dyn_into()
        .map_err(|_| format!("Browser push subscription is missing the {name} key."))?;
    let bytes = Uint8Array::new(buf.as_ref()).to_vec();
    if bytes.is_empty() {
        return Err(format!("Browser push subscription {name} key is empty."));
    }
    Ok(encode_base64url(&bytes))
}

fn extract_subscription_request(sub: &JsValue) -> Result<WebPushSubscriptionRequest, String> {
    let endpoint = js_prop(sub, "endpoint")?
        .as_string()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Browser push subscription is missing an endpoint.".to_string())?;
    let p256dh = extract_subscription_key(sub, "p256dh")?;
    let auth = extract_subscription_key(sub, "auth")?;
    Ok(WebPushSubscriptionRequest {
        endpoint,
        keys: WebPushSubscriptionKeys { p256dh, auth },
    })
}

fn extract_subscription_server_key(sub: &JsValue) -> Option<String> {
    let options = js_prop(sub, "options").ok()?;
    let key_val = js_prop(&options, "applicationServerKey").ok()?;
    if key_val.is_null() || key_val.is_undefined() {
        return None;
    }
    let buf: ArrayBuffer = key_val.dyn_into().ok()?;
    let bytes = Uint8Array::new(buf.as_ref()).to_vec();
    (!bytes.is_empty()).then(|| encode_base64url(&bytes))
}

/// Best-effort browser push cleanup invoked right before `POST /api/hub/auth/logout` so a shared
/// device stops receiving the signed-out user's background notifications.
pub(crate) async fn unsubscribe_current_browser_push() {
    if !web_push_supported() {
        return;
    }
    let Ok(push_manager) = push_manager_ready(1_500).await else {
        return;
    };
    let Ok(Some(sub)) = get_push_subscription(&push_manager).await else {
        return;
    };
    if let Ok(endpoint) = js_prop(&sub, "endpoint").map(|v| v.as_string().unwrap_or_default()) {
        if !endpoint.is_empty() {
            let _ = api_post::<WebPushUnsubscribeRequest, WebPushStatusResponse>(
                "/api/hub/notifications/push/unsubscribe",
                &WebPushUnsubscribeRequest { endpoint },
            )
            .await;
        }
    }
    let _ = unsubscribe_push_object(&sub).await;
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

#[derive(Clone, Debug, PartialEq, Eq)]
enum PushTestState {
    Idle,
    Sending,
    Success(String),
    RateLimited(String),
    Error(String),
}

fn should_show_test_push_button(vapid_enabled: bool, subscribed: bool) -> bool {
    vapid_enabled && subscribed
}

fn format_push_test_outcome(resp: &WebPushTestResponse) -> PushTestState {
    let server_msg = resp
        .message
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if resp.sent > 0 {
        let summary = server_msg.unwrap_or_else(|| {
            if resp.sent == 1 {
                "Sent test notification to 1 device.".to_string()
            } else {
                format!("Sent test notification to {} devices.", resp.sent)
            }
        });
        PushTestState::Success(summary)
    } else if resp.attempted == 0 {
        PushTestState::Error(server_msg.unwrap_or_else(|| {
            "No active push subscriptions found for this account. Enable browser push alerts on a device first."
                .to_string()
        }))
    } else if resp.removed_stale > 0 && resp.failed == 0 {
        PushTestState::Error(server_msg.unwrap_or_else(|| {
            "Removed expired push subscription. Re-enable browser push alerts on this device to receive notifications."
                .to_string()
        }))
    } else {
        PushTestState::Error(server_msg.unwrap_or_else(|| {
            "Could not deliver the test notification. Check browser notification settings and try again."
                .to_string()
        }))
    }
}

fn format_push_test_api_error(err: &ApiErr) -> PushTestState {
    let trimmed = err.message.trim();
    if err.status == 429 {
        let msg = if trimmed.is_empty() {
            "Too many test notifications sent. Wait a moment and try again.".to_string()
        } else {
            trimmed.to_string()
        };
        PushTestState::RateLimited(msg)
    } else {
        let msg = if trimmed.is_empty() {
            "Could not send test notification. Please try again.".to_string()
        } else {
            trimmed.to_string()
        };
        PushTestState::Error(msg)
    }
}

#[component]
pub fn NotificationSettingsModal(open: RwSignal<bool>) -> impl IntoView {
    let ctx = crate::app();

    let loading = RwSignal::new(false);
    let save_state = RwSignal::new(PrefSaveState::Idle);
    let load_error = RwSignal::new(None::<String>);
    let saving_kind = RwSignal::new(None::<NotificationKind>);

    let push_vapid_key = RwSignal::new(None::<String>);
    let push_subscribed = RwSignal::new(false);
    let push_busy = RwSignal::new(false);
    let push_denied = RwSignal::new(false);
    let push_supported = RwSignal::new(false);
    let push_unavailable = RwSignal::new(false);
    let push_toggling = StoredValue::new(false);
    let push_load_gen = StoredValue::new(0u64);
    let push_test_state = RwSignal::new(PushTestState::Idle);
    let push_test_gen = StoredValue::new(0u64);

    let backdrop_pressed = StoredValue::new(false);
    let dialog_ref = NodeRef::<leptos::html::Div>::new();
    let trigger_el = StoredValue::new_local(None::<web_sys::HtmlElement>);

    let load_push_state = move || {
        if push_toggling.try_get_value().unwrap_or(false) {
            return;
        }
        let load_gen = push_load_gen.try_get_value().unwrap_or(0).wrapping_add(1);
        let _ = push_load_gen.try_set_value(load_gen);
        spawn_local(async move {
            let Ok(cfg) =
                api_get::<WebPushConfigResponse>("/api/hub/notifications/push/config").await
            else {
                if push_load_gen.try_get_value() == Some(load_gen) {
                    let _ = push_busy.try_set(false);
                }
                return;
            };
            if push_load_gen.try_get_value() != Some(load_gen) {
                return;
            }
            let vapid_key = cfg
                .enabled
                .then_some(cfg.public_key)
                .flatten()
                .map(|k| k.trim().to_string())
                .filter(|k| !k.is_empty());
            let Some(key) = vapid_key else {
                let _ = push_vapid_key.try_set(None);
                let _ = push_subscribed.try_set(false);
                let _ = push_denied.try_set(false);
                let _ = push_unavailable.try_set(false);
                let _ = push_busy.try_set(false);
                return;
            };

            let supported = web_push_supported();
            let server_key = key.clone();
            let _ = push_vapid_key.try_set(Some(key));
            let _ = push_supported.try_set(supported);
            let _ = push_unavailable.try_set(false);
            if !supported {
                let _ = push_denied.try_set(false);
                let _ = push_subscribed.try_set(false);
                let _ = push_busy.try_set(false);
                return;
            }

            let _ = push_denied.try_set(notification_permission() == "denied");
            let _ = push_busy.try_set(true);
            match push_manager_ready(WEB_PUSH_READY_TIMEOUT_MS).await {
                Ok(push_manager) => {
                    if push_load_gen.try_get_value() != Some(load_gen) {
                        return;
                    }
                    match get_push_subscription(&push_manager).await {
                        Ok(Some(sub)) => {
                            let key_matches = extract_subscription_server_key(&sub)
                                .is_none_or(|cur| cur == server_key);
                            let active = if !key_matches {
                                // Server VAPID key rotated: clear stale local subscription.
                                let _ = unsubscribe_push_object(&sub).await;
                                false
                            } else if let Ok(req) = extract_subscription_request(&sub) {
                                // Idempotent re-sync binds an existing shared-browser subscription
                                // to the currently signed-in account.
                                api_post::<WebPushSubscriptionRequest, WebPushStatusResponse>(
                                    "/api/hub/notifications/push/subscribe",
                                    &req,
                                )
                                .await
                                .is_ok()
                            } else {
                                true
                            };
                            if push_load_gen.try_get_value() != Some(load_gen) {
                                return;
                            }
                            let _ = push_subscribed.try_set(active);
                        }
                        Ok(None) => {
                            if push_load_gen.try_get_value() != Some(load_gen) {
                                return;
                            }
                            let _ = push_subscribed.try_set(false);
                        }
                        Err(_) => {
                            if push_load_gen.try_get_value() != Some(load_gen) {
                                return;
                            }
                            let _ = push_subscribed.try_set(false);
                            let _ = push_unavailable.try_set(true);
                        }
                    }
                }
                Err(_) => {
                    if push_load_gen.try_get_value() != Some(load_gen) {
                        return;
                    }
                    let _ = push_subscribed.try_set(false);
                    let _ = push_unavailable.try_set(true);
                }
            }
            let _ = push_busy.try_set(false);
        });
    };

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
            push_test_state.set(PushTestState::Idle);
            let next_test_gen = push_test_gen.try_get_value().unwrap_or(0).wrapping_add(1);
            let _ = push_test_gen.try_set_value(next_test_gen);
            load_prefs();
            load_push_state();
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

    let toggle_push = move || {
        if push_busy.get_untracked()
            || !push_supported.get_untracked()
            || push_unavailable.get_untracked()
            || push_denied.get_untracked()
        {
            return;
        }
        let Some(vapid_key) = push_vapid_key.get_untracked() else {
            return;
        };
        let currently_subscribed = push_subscribed.get_untracked();
        let next_gen = push_load_gen.try_get_value().unwrap_or(0).wrapping_add(1);
        let _ = push_load_gen.try_set_value(next_gen);
        let next_test_gen = push_test_gen.try_get_value().unwrap_or(0).wrapping_add(1);
        let _ = push_test_gen.try_set_value(next_test_gen);
        push_test_state.set(PushTestState::Idle);
        let _ = push_toggling.try_set_value(true);
        push_busy.set(true);
        if currently_subscribed {
            save_state.set(PrefSaveState::Saving);
        }

        spawn_local(async move {
            let report_error = |msg: String| {
                let _ = save_state.try_set(PrefSaveState::Failed(msg.clone()));
                ctx.show_toast("bad", msg);
            };

            if currently_subscribed {
                match push_manager_ready(WEB_PUSH_ACTION_TIMEOUT_MS).await {
                    Ok(push_manager) => match get_push_subscription(&push_manager).await {
                        Ok(Some(sub)) => {
                            let endpoint = js_prop(&sub, "endpoint")
                                .ok()
                                .and_then(|v| v.as_string())
                                .filter(|e| !e.is_empty());
                            match unsubscribe_push_object(&sub).await {
                                Ok(()) => {
                                    let _ = push_subscribed.try_set(false);
                                    if let Some(endpoint) = endpoint {
                                        let req = WebPushUnsubscribeRequest { endpoint };
                                        match api_post::<
                                            WebPushUnsubscribeRequest,
                                            WebPushStatusResponse,
                                        >(
                                            "/api/hub/notifications/push/unsubscribe", &req
                                        )
                                        .await
                                        {
                                            Ok(_) => {
                                                let _ = save_state.try_set(PrefSaveState::Saved);
                                                ctx.show_toast(
                                                    "ok",
                                                    "Browser push alerts disabled on this device.",
                                                );
                                            }
                                            Err(err) => report_error(err.message),
                                        }
                                    } else {
                                        let _ = save_state.try_set(PrefSaveState::Saved);
                                        ctx.show_toast(
                                            "ok",
                                            "Browser push alerts disabled on this device.",
                                        );
                                    }
                                }
                                Err(msg) => report_error(msg),
                            }
                        }
                        Ok(None) => {
                            let _ = push_subscribed.try_set(false);
                            let _ = save_state.try_set(PrefSaveState::Idle);
                        }
                        Err(msg) => report_error(msg),
                    },
                    Err(msg) => report_error(msg),
                }
            } else {
                let perm = if notification_permission() == "granted" {
                    "granted".to_string()
                } else {
                    request_notification_permission()
                        .await
                        .unwrap_or_else(|_| notification_permission())
                };
                if perm != "granted" {
                    if perm == "denied" {
                        let _ = push_denied.try_set(true);
                        ctx.show_toast(
                            "warn",
                            "Browser notifications are blocked in your browser settings.",
                        );
                    }
                    let _ = save_state.try_set(PrefSaveState::Idle);
                    let _ = push_toggling.try_set_value(false);
                    let _ = push_busy.try_set(false);
                    return;
                }

                let Some(key_bytes) = decode_base64url(&vapid_key).filter(|b| !b.is_empty()) else {
                    report_error("Server push public key is invalid.".to_string());
                    let _ = push_toggling.try_set_value(false);
                    let _ = push_busy.try_set(false);
                    return;
                };

                let _ = save_state.try_set(PrefSaveState::Saving);
                match push_manager_ready(WEB_PUSH_ACTION_TIMEOUT_MS).await {
                    Ok(push_manager) => {
                        match subscribe_push_object(&push_manager, &key_bytes).await {
                            Ok(sub) => match extract_subscription_request(&sub) {
                                Ok(req) => {
                                    match api_post::<
                                        WebPushSubscriptionRequest,
                                        WebPushStatusResponse,
                                    >(
                                        "/api/hub/notifications/push/subscribe", &req
                                    )
                                    .await
                                    {
                                        Ok(_) => {
                                            let _ = push_subscribed.try_set(true);
                                            let _ = save_state.try_set(PrefSaveState::Saved);
                                            ctx.show_toast(
                                                "ok",
                                                "Browser push alerts enabled on this device.",
                                            );
                                        }
                                        Err(err) => {
                                            let _ = unsubscribe_push_object(&sub).await;
                                            let _ = push_subscribed.try_set(false);
                                            report_error(err.message);
                                        }
                                    }
                                }
                                Err(msg) => {
                                    let _ = unsubscribe_push_object(&sub).await;
                                    let _ = push_subscribed.try_set(false);
                                    report_error(msg);
                                }
                            },
                            Err(msg) => report_error(msg),
                        }
                    }
                    Err(msg) => report_error(msg),
                }
            }

            let _ = push_toggling.try_set_value(false);
            let _ = push_busy.try_set(false);
        });
    };

    let on_send_test_push = move || {
        if push_busy.get_untracked()
            || !should_show_test_push_button(
                push_vapid_key.with_untracked(Option::is_some),
                push_subscribed.get_untracked(),
            )
            || matches!(push_test_state.get_untracked(), PushTestState::Sending)
        {
            return;
        }
        let next_gen = push_test_gen.try_get_value().unwrap_or(0).wrapping_add(1);
        let _ = push_test_gen.try_set_value(next_gen);
        push_test_state.set(PushTestState::Sending);

        spawn_local(async move {
            let outcome = match send_test_push().await {
                Ok(resp) => format_push_test_outcome(&resp),
                Err(err) => format_push_test_api_error(&err),
            };
            if push_test_gen.try_get_value() == Some(next_gen) {
                let _ = push_test_state.try_set(outcome);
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
                    aria-describedby="notif-prefs-modal-sub"
                    on:keydown=move |ev| {
                        if let Some(el) = dialog_ref.get_untracked() {
                            trap_tab_in_element(&ev, el.as_ref());
                        }
                    }
                >
                    <div class="mh-dialog-head">
                        <div class="mh-dialog-head-copy">
                            <h2 id="notif-prefs-modal-title" class="mh-dialog-title">
                                "Notification settings"
                            </h2>
                            <p id="notif-prefs-modal-sub" class="mh-dialog-sub">
                                {move || {
                                    if push_vapid_key.with(Option::is_some) {
                                        "Choose which notifications you receive in McHub and on this device."
                                    } else {
                                        "Choose which in-app notifications you receive across your devices."
                                    }
                                }}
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
                                <div class="mh-pref-list" role="group" aria-label="Notification preferences">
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
                                                    aria-busy=move || {
                                                        (saving_kind.get() == Some(kind)).to_string()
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

                                    <Show when=move || push_vapid_key.with(Option::is_some)>
                                        <button
                                            id="notif-pref-web-push"
                                            type="button"
                                            class="mh-pref-row"
                                            role="switch"
                                            aria-labelledby="notif-pref-web-push-title"
                                            aria-describedby="notif-pref-web-push-hint"
                                            aria-checked=move || push_subscribed.get().to_string()
                                            aria-busy=move || push_busy.get().to_string()
                                            aria-disabled=move || {
                                                (push_busy.get()
                                                    || !push_supported.get()
                                                    || push_unavailable.get()
                                                    || push_denied.get())
                                                .to_string()
                                            }
                                            on:click=move |_| toggle_push()
                                        >
                                            <span class="mh-pref-copy">
                                                <span id="notif-pref-web-push-title" class="mh-pref-title">
                                                    "Browser push alerts"
                                                </span>
                                                <span id="notif-pref-web-push-hint" class="mh-pref-hint">
                                                    {move || {
                                                        if !push_supported.get() {
                                                            "Not supported in this browser or context (requires HTTPS)."
                                                        } else if push_unavailable.get() {
                                                            "Service worker unavailable right now; reload to try again."
                                                        } else if push_denied.get() {
                                                            "Blocked in browser notification settings for this site."
                                                        } else if push_subscribed.get() {
                                                            "Enabled on this device when McHub is closed."
                                                        } else {
                                                            "Receive background notifications on this device for enabled alerts above."
                                                        }
                                                    }}
                                                </span>
                                            </span>
                                            <span
                                                class=move || {
                                                    if push_subscribed.get() {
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

                                        <Show when=move || {
                                            should_show_test_push_button(
                                                push_vapid_key.with(Option::is_some),
                                                push_subscribed.get(),
                                            )
                                        }>
                                            <div class="mh-push-test-row">
                                                <div class="mh-push-test-bar">
                                                    <span class="mh-pref-copy">
                                                        <span class="mh-pref-title">
                                                            "Test push delivery"
                                                        </span>
                                                        <span
                                                            id="notif-push-test-hint"
                                                            class="mh-pref-hint"
                                                        >
                                                            "Send a quick test alert to verify notifications reach this device."
                                                        </span>
                                                    </span>
                                                    <button
                                                        id="notif-push-test-btn"
                                                        type="button"
                                                        class="af-v2-btn mh-push-test-btn"
                                                        data-tone="accent"
                                                        aria-describedby="notif-push-test-hint"
                                                        aria-busy=move || {
                                                            matches!(
                                                                push_test_state.get(),
                                                                PushTestState::Sending
                                                            )
                                                            .to_string()
                                                        }
                                                        disabled=move || {
                                                            push_busy.get()
                                                                || matches!(
                                                                    push_test_state.get(),
                                                                    PushTestState::Sending
                                                                )
                                                        }
                                                        on:click=move |_| on_send_test_push()
                                                    >
                                                        <Icon
                                                            name=IconName::BellRing
                                                            class="af-icon--sm"
                                                        />
                                                        <span>
                                                            {move || {
                                                                if matches!(
                                                                    push_test_state.get(),
                                                                    PushTestState::Sending
                                                                ) {
                                                                    "Sending…"
                                                                } else {
                                                                    "Send test notification"
                                                                }
                                                            }}
                                                        </span>
                                                    </button>
                                                </div>
                                                <div
                                                    class="mh-push-test-feedback"
                                                    role="status"
                                                    aria-live="polite"
                                                    aria-atomic="true"
                                                >
                                                    {move || match push_test_state.get() {
                                                        PushTestState::Idle => None,
                                                        PushTestState::Sending => Some(
                                                            view! {
                                                                <span class="mh-pref-status-text">
                                                                    <span>"Sending test notification…"</span>
                                                                </span>
                                                            }
                                                            .into_any(),
                                                        ),
                                                        PushTestState::Success(msg) => Some(
                                                            view! {
                                                                <span class="mh-pref-status-text mh-pref-status-text--ok">
                                                                    <Icon
                                                                        name=IconName::Check
                                                                        class="af-icon--sm"
                                                                    />
                                                                    <span>{msg}</span>
                                                                </span>
                                                            }
                                                            .into_any(),
                                                        ),
                                                        PushTestState::RateLimited(msg) => Some(
                                                            view! {
                                                                <span class="mh-pref-status-text mh-pref-status-text--warn">
                                                                    <Icon
                                                                        name=IconName::Clock
                                                                        class="af-icon--sm"
                                                                    />
                                                                    <span>{msg}</span>
                                                                </span>
                                                            }
                                                            .into_any(),
                                                        ),
                                                        PushTestState::Error(msg) => Some(
                                                            view! {
                                                                <span class="mh-pref-status-text mh-pref-status-text--bad">
                                                                    <Icon
                                                                        name=IconName::CircleAlert
                                                                        class="af-icon--sm"
                                                                    />
                                                                    <span>{msg}</span>
                                                                </span>
                                                            }
                                                            .into_any(),
                                                        ),
                                                    }}
                                                </div>
                                            </div>
                                        </Show>
                                    </Show>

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

                        <crate::push_devices::PushDevicesPanel
                            open=open
                            push_subscribed=push_subscribed
                        />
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
                            trap_tab_in_element(&ev, el.as_ref());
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
    use super::{
        decode_base64url, encode_base64url, extract_disposition_filename,
        format_push_test_api_error, format_push_test_outcome, should_show_test_push_button,
        PushTestState,
    };
    use crate::api::ApiErr;
    use mchub_models::WebPushTestResponse;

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

    #[test]
    fn base64url_round_trip_and_rejection() {
        let samples: &[&[u8]] = &[
            b"",
            b"f",
            b"fo",
            b"foo",
            b"foob",
            b"fooba",
            b"foobar",
            b"\xfb\xff\xfe\x00\x01\x02",
        ];
        for &sample in samples {
            let encoded = encode_base64url(sample);
            assert!(!encoded.contains('='));
            assert!(!encoded.contains('+'));
            assert!(!encoded.contains('/'));
            assert_eq!(decode_base64url(&encoded).as_deref(), Some(sample));
        }
        assert_eq!(encode_base64url(b"\xfb\xff\xfe"), "-__-");
        assert_eq!(decode_base64url("Zg==").as_deref(), Some(b"f".as_slice()));
        assert_eq!(decode_base64url("Zm8=").as_deref(), Some(b"fo".as_slice()));

        // Reject invalid lengths, non-URL alphabet, malformed padding, and non-canonical tail bits.
        for invalid in ["A", "A===", "====", "a=aa", "ab+c", "ab/c", "AB", "Zm9"] {
            assert_eq!(
                decode_base64url(invalid),
                None,
                "expected None for {invalid:?}"
            );
        }
    }

    #[test]
    fn test_push_button_visibility_requires_enabled_and_subscribed() {
        assert!(!should_show_test_push_button(false, false));
        assert!(!should_show_test_push_button(false, true));
        assert!(!should_show_test_push_button(true, false));
        assert!(should_show_test_push_button(true, true));
    }

    #[test]
    fn format_push_test_outcome_handles_success_empty_stale_and_failure() {
        let ok_resp = WebPushTestResponse {
            ok: true,
            attempted: 2,
            sent: 2,
            failed: 0,
            removed_stale: 0,
            skipped: 0,
            remaining_subscriptions: 2,
            message: Some("Sent test notification to 2 devices.".to_string()),
        };
        assert_eq!(
            format_push_test_outcome(&ok_resp),
            PushTestState::Success("Sent test notification to 2 devices.".to_string())
        );

        let ok_fallback = WebPushTestResponse {
            ok: true,
            attempted: 1,
            sent: 1,
            failed: 0,
            removed_stale: 0,
            skipped: 0,
            remaining_subscriptions: 1,
            message: None,
        };
        assert_eq!(
            format_push_test_outcome(&ok_fallback),
            PushTestState::Success("Sent test notification to 1 device.".to_string())
        );

        let empty_resp = WebPushTestResponse {
            ok: false,
            attempted: 0,
            sent: 0,
            failed: 0,
            removed_stale: 0,
            skipped: 0,
            remaining_subscriptions: 0,
            message: None,
        };
        match format_push_test_outcome(&empty_resp) {
            PushTestState::Error(msg) => assert!(msg.contains("No active push subscriptions")),
            other => panic!("expected Error state, got {other:?}"),
        }

        let stale_only = WebPushTestResponse {
            ok: false,
            attempted: 1,
            sent: 0,
            failed: 0,
            removed_stale: 1,
            skipped: 0,
            remaining_subscriptions: 0,
            message: Some("Removed 1 expired push subscription.".to_string()),
        };
        assert_eq!(
            format_push_test_outcome(&stale_only),
            PushTestState::Error("Removed 1 expired push subscription.".to_string())
        );

        let failed_only = WebPushTestResponse {
            ok: false,
            attempted: 1,
            sent: 0,
            failed: 1,
            removed_stale: 0,
            skipped: 0,
            remaining_subscriptions: 1,
            message: None,
        };
        match format_push_test_outcome(&failed_only) {
            PushTestState::Error(msg) => assert!(msg.contains("Could not deliver")),
            other => panic!("expected Error state, got {other:?}"),
        }
    }

    #[test]
    fn format_push_test_api_error_distinguishes_429_rate_limit_from_other_errors() {
        let rate_limited = ApiErr {
            status: 429,
            code: "too_many_requests".to_string(),
            message: "Too many test notifications. Wait 45s and try again.".to_string(),
        };
        assert_eq!(
            format_push_test_api_error(&rate_limited),
            PushTestState::RateLimited(
                "Too many test notifications. Wait 45s and try again.".to_string()
            )
        );

        let rate_limited_empty = ApiErr {
            status: 429,
            code: "too_many_requests".to_string(),
            message: "   ".to_string(),
        };
        match format_push_test_api_error(&rate_limited_empty) {
            PushTestState::RateLimited(msg) => assert!(msg.contains("Too many test notifications")),
            other => panic!("expected RateLimited fallback, got {other:?}"),
        }

        let disabled = ApiErr {
            status: 503,
            code: "service_unavailable".to_string(),
            message: "Web Push notifications are not enabled.".to_string(),
        };
        assert_eq!(
            format_push_test_api_error(&disabled),
            PushTestState::Error("Web Push notifications are not enabled.".to_string())
        );

        let generic_empty = ApiErr {
            status: 500,
            code: "internal_error".to_string(),
            message: String::new(),
        };
        match format_push_test_api_error(&generic_empty) {
            PushTestState::Error(msg) => assert!(msg.contains("Could not send test notification")),
            other => panic!("expected Error fallback, got {other:?}"),
        }
    }
}
