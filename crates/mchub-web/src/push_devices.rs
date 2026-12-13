//! Account Notification Settings → Registered Web Push devices panel.

use std::pin::pin;

use futures::future::{select, Either};
use gloo_timers::future::TimeoutFuture;
use js_sys::{Array, ArrayBuffer, Function, Object, Promise, Reflect, Uint8Array};
use leptos::prelude::*;
use mchub_models::{
    ApiErrorResponse, PushDeviceSummary, PushDevicesResponse, RevokePushDeviceResponse,
};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::{spawn_local, JsFuture};
use web_sys::{Headers, Request, RequestCache, RequestCredentials, RequestInit, Response};

use crate::api::{
    api_delete, encode_uri_component, fmt_date_time, fmt_relative_time, focus_by_id,
    get_json_cancellable, ApiErr, RequestCanceler,
};
use crate::components::{Callout, Chip};
use crate::icons::{Icon, IconName};

const CURRENT_PUSH_ENDPOINT_HASH_HEADER: &str = "X-McHub-Push-Endpoint-Hash";
const PUSH_INSPECT_TIMEOUT_MS: u32 = 1_500;
const PUSH_DEVICES_REFRESH_BTN_ID: &str = "push-devices-refresh-btn";
const FRIENDLY_LOAD_ERR: &str =
    "We couldn't load your devices. Check your connection and try again.";

fn push_device_icon(device_label: &str) -> IconName {
    let lower = device_label.to_ascii_lowercase();
    if lower.contains("iphone") || lower.contains("android") || lower.contains("ipad") {
        IconName::Smartphone
    } else if lower.contains("macos")
        || lower.contains("windows")
        || lower.contains("linux")
        || lower.contains("chromeos")
    {
        IconName::Laptop
    } else if lower.contains("tv") {
        IconName::Tv
    } else if lower.contains("browser") {
        IconName::Globe
    } else {
        IconName::Monitor
    }
}

fn device_count_label(count: usize) -> String {
    if count == 1 {
        "1 device".to_string()
    } else {
        format!("{count} devices")
    }
}

fn format_device_timestamps(created_at: &str, last_used_at: Option<&str>) -> (String, String) {
    let added_rel = fmt_relative_time(created_at);
    let added_copy = if added_rel == "—" {
        "Added recently".to_string()
    } else {
        format!("Added {added_rel}")
    };

    let last_used_copy = match last_used_at {
        Some(ts) => {
            let rel = fmt_relative_time(ts);
            if rel == "—" {
                "Not used yet".to_string()
            } else {
                format!("Last used {rel}")
            }
        }
        None => "Not used yet".to_string(),
    };

    let line = format!("{added_copy} · {last_used_copy}");
    let title = match last_used_at {
        Some(ts) => format!(
            "Added {} · Last used {}",
            fmt_date_time(created_at),
            fmt_date_time(ts)
        ),
        None => format!("Added {}", fmt_date_time(created_at)),
    };
    (line, title)
}

fn js_prop(target: &JsValue, key: &str) -> Result<JsValue, ()> {
    Reflect::get(target, &JsValue::from_str(key)).map_err(|_| ())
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

fn js_call_promise(target: &JsValue, method: &str, args: &[JsValue]) -> Result<Promise, ()> {
    let func: Function = js_prop(target, method)?.dyn_into().map_err(|_| ())?;
    let arg_list = Array::new();
    for arg in args {
        arg_list.push(arg);
    }
    Reflect::apply(&func, target, &arg_list)
        .map_err(|_| ())?
        .dyn_into()
        .map_err(|_| ())
}

fn browser_push_available() -> bool {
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

async fn current_browser_push_subscription(timeout_ms: u32) -> Option<JsValue> {
    if !browser_push_available() {
        return None;
    }
    let window = web_sys::window()?;
    let win_val: &JsValue = window.as_ref();
    let navigator = js_prop(win_val, "navigator").ok()?;
    let sw = js_prop(&navigator, "serviceWorker").ok()?;
    let ready_promise: Promise = js_prop(&sw, "ready").ok()?.dyn_into().ok()?;
    let ready_fut = pin!(JsFuture::from(ready_promise));
    let timeout_fut = pin!(TimeoutFuture::new(timeout_ms));
    let registration = match select(ready_fut, timeout_fut).await {
        Either::Left((Ok(reg), _)) => reg,
        _ => return None,
    };
    let push_manager = js_prop(&registration, "pushManager").ok()?;
    if push_manager.is_null() || push_manager.is_undefined() {
        return None;
    }
    let get_sub_promise = js_call_promise(&push_manager, "getSubscription", &[]).ok()?;
    let sub = JsFuture::from(get_sub_promise).await.ok()?;
    if sub.is_null() || sub.is_undefined() {
        None
    } else {
        Some(sub)
    }
}

async fn sha256_hex_browser(input: &str) -> Option<String> {
    let window = web_sys::window()?;
    let win_val: &JsValue = window.as_ref();
    let crypto = js_prop(win_val, "crypto").ok()?;
    let subtle = js_prop(&crypto, "subtle").ok()?;
    if subtle.is_null() || subtle.is_undefined() {
        return None;
    }
    let bytes = Uint8Array::from(input.as_bytes());
    let promise = js_call_promise(
        &subtle,
        "digest",
        &[JsValue::from_str("SHA-256"), bytes.into()],
    )
    .ok()?;
    let buf: ArrayBuffer = JsFuture::from(promise).await.ok()?.dyn_into().ok()?;
    let digest = Uint8Array::new(buf.as_ref()).to_vec();
    if digest.len() != 32 {
        return None;
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    Some(out)
}

async fn current_browser_endpoint_hash() -> Option<String> {
    let sub = current_browser_push_subscription(PUSH_INSPECT_TIMEOUT_MS).await?;
    let endpoint = js_prop(&sub, "endpoint")
        .ok()
        .and_then(|v| v.as_string())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())?;
    sha256_hex_browser(&endpoint).await
}

async fn unsubscribe_local_browser_push() {
    let Some(sub) = current_browser_push_subscription(PUSH_INSPECT_TIMEOUT_MS).await else {
        return;
    };
    if let Ok(promise) = js_call_promise(&sub, "unsubscribe", &[]) {
        let _ = JsFuture::from(promise).await;
    }
}

async fn fetch_push_devices_with_current_hash(
    current_hash: &str,
) -> Result<PushDevicesResponse, ApiErr> {
    let Some(window) = web_sys::window() else {
        return Err(ApiErr {
            status: 0,
            code: "network_error".to_string(),
            message: FRIENDLY_LOAD_ERR.to_string(),
        });
    };

    let init = RequestInit::new();
    init.set_method("GET");
    init.set_credentials(RequestCredentials::Include);
    init.set_cache(RequestCache::NoStore);

    let headers = Headers::new().map_err(|_| ApiErr {
        status: 0,
        code: "network_error".to_string(),
        message: FRIENDLY_LOAD_ERR.to_string(),
    })?;
    let _ = headers.set("Accept", "application/json");
    let _ = headers.set(CURRENT_PUSH_ENDPOINT_HASH_HEADER, current_hash);
    init.set_headers(&headers);

    let request =
        Request::new_with_str_and_init("/api/hub/push-devices", &init).map_err(|_| ApiErr {
            status: 0,
            code: "network_error".to_string(),
            message: FRIENDLY_LOAD_ERR.to_string(),
        })?;

    let resp_val = JsFuture::from(window.fetch_with_request(&request))
        .await
        .map_err(|_| ApiErr {
            status: 0,
            code: "network_error".to_string(),
            message: FRIENDLY_LOAD_ERR.to_string(),
        })?;
    let resp: Response = resp_val.dyn_into().map_err(|_| ApiErr {
        status: 0,
        code: "network_error".to_string(),
        message: FRIENDLY_LOAD_ERR.to_string(),
    })?;

    let status = resp.status();
    let text_promise = resp.text().map_err(|_| ApiErr {
        status,
        code: "network_error".to_string(),
        message: FRIENDLY_LOAD_ERR.to_string(),
    })?;
    let text = JsFuture::from(text_promise)
        .await
        .ok()
        .and_then(|v| v.as_string())
        .unwrap_or_default();

    if !resp.ok() {
        let err = if let Ok(parsed) = serde_json::from_str::<ApiErrorResponse>(&text) {
            ApiErr {
                status,
                code: parsed.code,
                message: parsed.error,
            }
        } else {
            ApiErr {
                status,
                code: format!("http_{status}"),
                message: FRIENDLY_LOAD_ERR.to_string(),
            }
        };
        return Err(err);
    }

    serde_json::from_str::<PushDevicesResponse>(&text).map_err(|_| ApiErr {
        status,
        code: "decode_error".to_string(),
        message: FRIENDLY_LOAD_ERR.to_string(),
    })
}

#[component]
pub fn PushDevicesPanel(open: RwSignal<bool>, push_subscribed: RwSignal<bool>) -> impl IntoView {
    let ctx = crate::app();

    let devices = RwSignal::new(Vec::<PushDeviceSummary>::new());
    let server_enabled = RwSignal::new(false);
    let loaded_once = RwSignal::new(false);
    let loading = RwSignal::new(false);
    let error_msg = RwSignal::new(None::<String>);
    let confirm_remove_id = RwSignal::new(None::<String>);
    let removing_id = RwSignal::new(None::<String>);

    let load_gen = StoredValue::new(0u64);
    let canceler = StoredValue::new_local(RequestCanceler::new());

    let load_devices_with_delay = move |delay_ms: u32| {
        let req_gen = load_gen.try_get_value().unwrap_or(0).wrapping_add(1);
        let _ = load_gen.try_set_value(req_gen);
        let _ = canceler.try_with_value(RequestCanceler::abort);
        let _ = loading.try_set(true);
        let _ = error_msg.try_set(None);

        spawn_local(async move {
            if delay_ms > 0 {
                TimeoutFuture::new(delay_ms).await;
                if load_gen.try_get_value() != Some(req_gen) {
                    return;
                }
            }
            let current_hash = current_browser_endpoint_hash().await;
            if load_gen.try_get_value() != Some(req_gen) {
                return;
            }

            let outcome = match current_hash {
                Some(ref hash) => {
                    let res = fetch_push_devices_with_current_hash(hash).await;
                    if load_gen.try_get_value() != Some(req_gen) {
                        return;
                    }
                    if let Err(ref err) = res {
                        if err.status == 401 {
                            ctx.handle_session_expired();
                        }
                    }
                    Some(res)
                }
                None => {
                    let Some(active_canceler) = canceler.try_get_value() else {
                        return;
                    };
                    get_json_cancellable::<PushDevicesResponse>(
                        "/api/hub/push-devices",
                        &active_canceler,
                    )
                    .await
                }
            };

            if load_gen.try_get_value() != Some(req_gen) {
                return;
            }

            if let Some(result) = outcome {
                match result {
                    Ok(resp) => {
                        let _ = server_enabled.try_set(resp.enabled);
                        let _ = devices.try_set(resp.devices);
                        let _ = loaded_once.try_set(true);
                        let _ = error_msg.try_set(None);
                    }
                    Err(_) => {
                        let _ = error_msg.try_set(Some(FRIENDLY_LOAD_ERR.to_string()));
                    }
                }
            }
            let _ = loading.try_set(false);
        });
    };

    let load_devices = move || load_devices_with_delay(0);

    Effect::new(move |prev: Option<(bool, bool)>| {
        let is_open = open.get();
        let is_sub = push_subscribed.get();
        if is_open {
            let delay_ms = match prev {
                None => Some(0),
                Some((false, _)) => Some(0),
                // When toggling Browser push alerts OFF, account.rs flips `push_subscribed` before
                // POST /unsubscribe settles on the server; wait briefly so SQLite DELETE commits first.
                Some((true, true)) if !is_sub => Some(350),
                Some((true, false)) if is_sub => Some(0),
                _ => None,
            };
            if let Some(ms) = delay_ms {
                let _ = confirm_remove_id.try_set(None);
                load_devices_with_delay(ms);
            }
        } else if prev.is_some_and(|(was_open, _)| was_open) {
            let next_gen = load_gen.try_get_value().unwrap_or(0).wrapping_add(1);
            let _ = load_gen.try_set_value(next_gen);
            let _ = canceler.try_with_value(RequestCanceler::abort);
            let _ = confirm_remove_id.try_set(None);
            let _ = error_msg.try_set(None);
        }
        (is_open, is_sub)
    });

    on_cleanup(move || {
        let next_gen = load_gen.try_get_value().unwrap_or(0).wrapping_add(1);
        let _ = load_gen.try_set_value(next_gen);
        let _ = canceler.try_with_value(RequestCanceler::abort);
    });

    let revoke_device = move |id: String| {
        if removing_id.try_get_untracked().flatten().is_some() {
            return;
        }
        // Cancel any in-flight list refresh so stale results cannot resurrect the revoked device.
        let next_gen = load_gen.try_get_value().unwrap_or(0).wrapping_add(1);
        let _ = load_gen.try_set_value(next_gen);
        let _ = canceler.try_with_value(RequestCanceler::abort);
        let _ = loading.try_set(false);

        let (label, is_current) = devices
            .try_with_untracked(|list| {
                list.iter()
                    .find(|d| d.id == id)
                    .map(|d| (d.device_label.clone(), d.is_current))
            })
            .flatten()
            .unwrap_or_else(|| ("This device".to_string(), false));

        let _ = removing_id.try_set(Some(id.clone()));
        let _ = error_msg.try_set(None);

        let next_focus_id = devices
            .try_with_untracked(|list| {
                let idx = list.iter().position(|d| d.id == id);
                let remaining: Vec<&PushDeviceSummary> =
                    list.iter().filter(|d| d.id != id).collect();
                if remaining.is_empty() {
                    PUSH_DEVICES_REFRESH_BTN_ID.to_string()
                } else {
                    let target_idx = idx.unwrap_or(0).min(remaining.len() - 1);
                    format!("push-dev-remove-{}", remaining[target_idx].id)
                }
            })
            .unwrap_or_else(|| PUSH_DEVICES_REFRESH_BTN_ID.to_string());

        spawn_local(async move {
            let url = format!("/api/hub/push-devices/{}", encode_uri_component(&id));
            let mut should_restore_focus = false;
            match api_delete::<RevokePushDeviceResponse>(&url).await {
                Ok(res) => {
                    let _ = devices.try_update(|list| list.retain(|d| d.id != id));
                    let _ = confirm_remove_id.try_set(None);
                    ctx.show_toast("ok", format!("{label} won't get alerts anymore."));

                    let was_subscribed = push_subscribed.try_get_untracked().unwrap_or(false);
                    let removed_this_browser =
                        is_current || (res.remaining_count == 0 && was_subscribed);
                    if removed_this_browser {
                        unsubscribe_local_browser_push().await;
                        let _ = push_subscribed.try_set(false);
                    }
                    if open.try_get_untracked().unwrap_or(false)
                        && !(removed_this_browser && was_subscribed)
                    {
                        load_devices();
                    }
                    should_restore_focus = true;
                }
                Err(err) => {
                    let _ = confirm_remove_id.try_set(None);
                    if err.status == 404 {
                        let _ = devices.try_update(|list| list.retain(|d| d.id != id));
                        ctx.show_toast("info", format!("{label} was already removed."));
                        if open.try_get_untracked().unwrap_or(false) {
                            load_devices();
                        }
                        should_restore_focus = true;
                    } else {
                        let _ = error_msg.try_set(Some(
                            "We couldn't remove that device just now. Try again in a moment."
                                .to_string(),
                        ));
                    }
                }
            }
            let _ = removing_id.try_set(None);
            if should_restore_focus {
                TimeoutFuture::new(0).await;
                if open.try_get_untracked().unwrap_or(false) {
                    focus_by_id(&next_focus_id);
                }
            }
        });
    };

    let device_count = Memo::new(move |_| devices.with(Vec::len));
    let has_devices = Memo::new(move |_| device_count.get() > 0);

    view! {
        <section class="mh-push-devices" aria-labelledby="push-devices-heading">
            <div class="mh-push-devices-head">
                <div class="mh-push-devices-head-copy">
                    <div class="mh-push-devices-title-row">
                        <h3 id="push-devices-heading" class="mh-push-devices-title">
                            "Devices that get alerts"
                        </h3>
                        {move || {
                            let count = device_count.get();
                            (loaded_once.get() && count > 0).then(|| {
                                view! {
                                    <span class="mh-push-devices-count">
                                        {format!("· {}", device_count_label(count))}
                                    </span>
                                }
                            })
                        }}
                    </div>
                    <p class="mh-push-devices-sub">
                        "Phones and browsers that can alert you when McHub is closed."
                    </p>
                </div>
                <button
                    id=PUSH_DEVICES_REFRESH_BTN_ID
                    type="button"
                    class="af-v2-icon-btn af-v2-icon-btn--sm mh-push-devices-refresh"
                    data-variant="ghost"
                    aria-label="Refresh devices"
                    title="Refresh devices"
                    disabled=move || loading.get() || removing_id.get().is_some()
                    on:click=move |_| {
                        let _ = confirm_remove_id.try_set(None);
                        load_devices();
                    }
                >
                    <Icon name=IconName::RefreshCw class="af-icon--sm" />
                </button>
            </div>

            {move || {
                error_msg.get().map(|err| {
                    view! {
                        <Callout
                            tone="bad"
                            title="Couldn't load your devices"
                            body=err
                        />
                    }
                })
            }}

            <Show when=move || loading.get() && !has_devices.get()>
                <div
                    class="mh-push-devices-list"
                    role="status"
                    aria-busy="true"
                >
                    <span class="af-sr-only">"Loading your devices…"</span>
                    <div class="af-v2-skeleton mh-skeleton--row" aria-hidden="true" />
                    <div class="af-v2-skeleton mh-skeleton--row" aria-hidden="true" />
                </div>
            </Show>

            <Show when=move || !has_devices.get() && loaded_once.get() && !loading.get()>
                {move || {
                    if !server_enabled.get() {
                        view! {
                            <div class="mh-push-devices-state" role="status">
                                <span class="mh-push-devices-state-icon" aria-hidden="true">
                                    <Icon name=IconName::Bell class="af-icon--sm" />
                                </span>
                                <div class="mh-push-devices-state-copy">
                                    <div class="mh-push-devices-state-title">
                                        "Alerts on your devices aren't available yet"
                                    </div>
                                    <p class="mh-push-devices-state-hint">
                                        "You'll still see alerts while McHub is open. Ask your household admin to turn on device alerts."
                                    </p>
                                </div>
                            </div>
                        }
                        .into_any()
                    } else {
                        view! {
                            <div class="mh-push-devices-state" role="status">
                                <span class="mh-push-devices-state-icon" aria-hidden="true">
                                    <Icon name=IconName::BellRing class="af-icon--sm" />
                                </span>
                                <div class="mh-push-devices-state-copy">
                                    <div class="mh-push-devices-state-title">
                                        "No devices set up yet"
                                    </div>
                                    <p class="mh-push-devices-state-hint">
                                        "Turn on Browser push alerts above to get alerts on this device even when McHub is closed."
                                    </p>
                                </div>
                            </div>
                        }
                        .into_any()
                    }
                }}
            </Show>

            <Show when=move || has_devices.get()>
                <div class="mh-push-devices-body">
                    <Show when=move || !server_enabled.get()>
                        <p class="mh-push-devices-note" role="status">
                            "Device alerts are switched off for now. You can still remove devices you no longer use."
                        </p>
                    </Show>
                    <div
                        class="mh-push-devices-list"
                        role="list"
                        aria-label="Devices that get alerts"
                    >
                        <For
                            each=move || devices.get()
                            key=|dev| dev.id.clone()
                            children=move |dev| {
                                let dev_id = dev.id.clone();
                                let dev_id_cls = dev_id.clone();
                                let dev_id_icon = dev_id.clone();
                                let dev_id_label = dev_id.clone();
                                let dev_id_cur = dev_id.clone();
                                let dev_id_meta = dev_id.clone();
                                let dev_id_title = dev_id.clone();
                                let dev_id_for_check = dev_id.clone();
                                let dev_id_for_arm = dev_id.clone();
                                let dev_id_for_confirm = dev_id.clone();
                                let dev_id_for_busy = dev_id.clone();
                                let initial_label = dev.device_label.clone();
                                let initial_created = dev.created_at.clone();
                                let initial_last_used = dev.last_used_at.clone();
                                let initial_is_current = dev.is_current;
                                let remove_btn_id = format!("push-dev-remove-{dev_id}");
                                let cancel_btn_id = format!("push-dev-cancel-{dev_id}");

                                let live_label = move || {
                                    devices.with(|list| {
                                        list.iter()
                                            .find(|d| d.id == dev_id_label)
                                            .map(|d| d.device_label.clone())
                                            .unwrap_or_else(|| initial_label.clone())
                                    })
                                };

                                view! {
                                    <div
                                        class=move || {
                                            let is_cur = devices.with(|list| {
                                                list.iter()
                                                    .find(|d| d.id == dev_id_cls)
                                                    .map(|d| d.is_current)
                                                    .unwrap_or(initial_is_current)
                                            });
                                            if is_cur {
                                                "mh-push-device-row mh-push-device-row--current"
                                            } else {
                                                "mh-push-device-row"
                                            }
                                        }
                                        role="listitem"
                                    >
                                        <div class="mh-push-device-main">
                                            <span class="mh-push-device-icon" aria-hidden="true">
                                                {move || {
                                                    let lbl = devices.with(|list| {
                                                        list.iter()
                                                            .find(|d| d.id == dev_id_icon)
                                                            .map(|d| d.device_label.clone())
                                                            .unwrap_or_else(|| dev.device_label.clone())
                                                    });
                                                    view! { <Icon name=push_device_icon(&lbl) class="af-icon--sm" /> }
                                                }}
                                            </span>
                                            <div class="mh-push-device-copy">
                                                <div class="mh-push-device-title-row">
                                                    <span class="mh-push-device-label">
                                                        {live_label.clone()}
                                                    </span>
                                                    {move || {
                                                        let is_cur = devices.with(|list| {
                                                            list.iter()
                                                                .find(|d| d.id == dev_id_cur)
                                                                .map(|d| d.is_current)
                                                                .unwrap_or(initial_is_current)
                                                        });
                                                        is_cur.then(|| view! {
                                                            <Chip tone="accent" xs=true>
                                                                "This device"
                                                            </Chip>
                                                        })
                                                    }}
                                                </div>
                                                <div
                                                    class="mh-push-device-meta"
                                                    title=move || {
                                                        devices.with(|list| {
                                                            match list.iter().find(|d| d.id == dev_id_title) {
                                                                Some(d) => format_device_timestamps(&d.created_at, d.last_used_at.as_deref()).1,
                                                                None => format_device_timestamps(&initial_created, initial_last_used.as_deref()).1,
                                                            }
                                                        })
                                                    }
                                                >
                                                    {move || {
                                                        devices.with(|list| {
                                                            match list.iter().find(|d| d.id == dev_id_meta) {
                                                                Some(d) => format_device_timestamps(&d.created_at, d.last_used_at.as_deref()).0,
                                                                None => format_device_timestamps(&dev.created_at, dev.last_used_at.as_deref()).0,
                                                            }
                                                        })
                                                    }}
                                                </div>
                                            </div>
                                        </div>
                                        <div class="mh-push-device-actions">
                                            {move || {
                                                let is_armed = confirm_remove_id
                                                    .get()
                                                    .as_deref()
                                                    == Some(dev_id_for_check.as_str());
                                                let cur_label = live_label();
                                                if is_armed {
                                                    let id_confirm = dev_id_for_confirm.clone();
                                                    let id_busy = dev_id_for_busy.clone();
                                                    let group_label = format!("Confirm removing {cur_label}");
                                                    let btn_aria = format!("Remove {cur_label}");
                                                    let cancel_id = cancel_btn_id.clone();
                                                    let restore_remove_id = remove_btn_id.clone();
                                                    view! {
                                                        <div
                                                            class="mh-push-device-confirm"
                                                            role="group"
                                                            aria-label=group_label
                                                        >
                                                            <button
                                                                id=cancel_id
                                                                type="button"
                                                                class="af-v2-btn af-v2-btn--sm mh-push-device-action-btn"
                                                                data-variant="ghost"
                                                                disabled=move || {
                                                                    removing_id.get().is_some()
                                                                }
                                                                on:click=move |_| {
                                                                    let _ = confirm_remove_id
                                                                        .try_set(None);
                                                                    let target_id = restore_remove_id.clone();
                                                                    spawn_local(async move {
                                                                        TimeoutFuture::new(0).await;
                                                                        focus_by_id(&target_id);
                                                                    });
                                                                }
                                                            >
                                                                "Cancel"
                                                            </button>
                                                            <button
                                                                type="button"
                                                                class="af-v2-btn af-v2-btn--sm mh-push-device-action-btn"
                                                                data-tone="bad"
                                                                aria-label=btn_aria
                                                                disabled=move || {
                                                                    removing_id.get().is_some()
                                                                }
                                                                on:click=move |_| {
                                                                    revoke_device(id_confirm.clone());
                                                                }
                                                            >
                                                                {move || {
                                                                    if removing_id
                                                                        .get()
                                                                        .as_deref()
                                                                        == Some(id_busy.as_str())
                                                                    {
                                                                        "Removing…"
                                                                    } else {
                                                                        "Remove"
                                                                    }
                                                                }}
                                                            </button>
                                                        </div>
                                                    }
                                                    .into_any()
                                                } else {
                                                    let id_arm = dev_id_for_arm.clone();
                                                    let aria = format!("Remove {cur_label}");
                                                    let rm_id = remove_btn_id.clone();
                                                    let target_cancel_id = cancel_btn_id.clone();
                                                    view! {
                                                        <button
                                                            id=rm_id
                                                            type="button"
                                                            class="af-v2-btn af-v2-btn--sm mh-push-device-action-btn mh-push-device-remove-btn"
                                                            data-variant="ghost"
                                                            aria-label=aria
                                                            disabled=move || {
                                                                removing_id.get().is_some()
                                                            }
                                                            on:click=move |_| {
                                                                let _ = error_msg.try_set(None);
                                                                let _ = confirm_remove_id
                                                                    .try_set(Some(
                                                                        id_arm.clone(),
                                                                    ));
                                                                let target_id = target_cancel_id.clone();
                                                                spawn_local(async move {
                                                                    TimeoutFuture::new(0).await;
                                                                    focus_by_id(&target_id);
                                                                });
                                                            }
                                                        >
                                                            <Icon
                                                                name=IconName::Trash2
                                                                class="af-icon--sm"
                                                            />
                                                            <span>"Remove"</span>
                                                        </button>
                                                    }
                                                    .into_any()
                                                }
                                            }}
                                        </div>
                                    </div>
                                }
                            }
                        />
                    </div>
                </div>
            </Show>
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infers_platform_icons_from_humanized_labels() {
        assert_eq!(push_device_icon("Safari on iPhone"), IconName::Smartphone);
        assert_eq!(push_device_icon("Chrome on Android"), IconName::Smartphone);
        assert_eq!(push_device_icon("Safari on iPad"), IconName::Smartphone);
        assert_eq!(push_device_icon("Firefox on Linux"), IconName::Laptop);
        assert_eq!(push_device_icon("Chrome on macOS"), IconName::Laptop);
        assert_eq!(push_device_icon("Edge on Windows"), IconName::Laptop);
        assert_eq!(push_device_icon("Chrome on ChromeOS"), IconName::Laptop);
        assert_eq!(push_device_icon("Living Room TV"), IconName::Tv);
        assert_eq!(push_device_icon("Web browser"), IconName::Globe);
        assert_eq!(push_device_icon("Chrome"), IconName::Monitor);
    }

    #[test]
    fn formats_singular_and_plural_device_counts() {
        assert_eq!(device_count_label(1), "1 device");
        assert_eq!(device_count_label(2), "2 devices");
        assert_eq!(device_count_label(5), "5 devices");
    }
}
