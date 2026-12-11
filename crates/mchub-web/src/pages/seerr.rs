use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{SeerrAuthType, SeerrConnectRequest, SeerrStatus, WsServerEvent};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{api_get, api_post, api_post_empty, copy_to_clipboard, event_within, focus_by_id};
use crate::components::{Callout, Dot};
use crate::icons::{Icon, IconName};

/// What the stage area shows. Memoised so status refreshes (e.g. the
/// `?verify=true` round-trip) never re-create — and thereby reload — the iframe.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Stage {
    Checking,
    Frame,
    SignIn(Option<String>),
    NotSetUp,
}

const MODAL_USER_ID: &str = "seerr-connect-user";
const MODAL_PASS_ID: &str = "seerr-connect-pass";
const MODAL_CLOSE_ID: &str = "seerr-connect-close";
const MODAL_CANCEL_ID: &str = "seerr-connect-cancel";
const MODAL_SUBMIT_ID: &str = "seerr-connect-submit";
const MORE_BTN_ID: &str = "seerr-more-btn";

fn active_element() -> Option<web_sys::Element> {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element())
}

fn active_id() -> String {
    active_element().map(|el| el.id()).unwrap_or_default()
}

#[component]
pub fn SeerrPage() -> impl IntoView {
    let ctx = crate::app();

    let initial_status = ctx.session.get_untracked().map(|s| s.seerr);
    let initial_connected = initial_status.as_ref().is_some_and(|s| s.connected);
    let status = RwSignal::new(initial_status);
    let loading_status = RwSignal::new(true);
    let frame_nonce = RwSignal::new(0u64);
    let iframe_loaded = RwSignal::new(false);
    let frame_slow = RwSignal::new(false);
    let frame_load_seq = RwSignal::new(0u64);
    let frame_ref = NodeRef::<leptos::html::Iframe>::new();
    let more_open = RwSignal::new(false);

    let modal_open = RwSignal::new(false);
    let auth_type = RwSignal::new(SeerrAuthType::Jellyfin);
    let username_input = RwSignal::new(
        ctx.session
            .get_untracked()
            .map(|s| s.user.username)
            .unwrap_or_default(),
    );
    let password_input = RwSignal::new(String::new());
    let show_password = RwSignal::new(false);
    let submitting = RwSignal::new(false);
    let modal_error = RwSignal::new(None::<String>);
    let disconnecting = RwSignal::new(false);
    // Element that opened the dialog, so focus can return to it on close.
    let modal_trigger = StoredValue::new_local(None::<web_sys::HtmlElement>);
    // Backdrop dismiss only when the press *started* on the backdrop, so
    // drag-selecting text out of an input can never close the dialog.
    let backdrop_pressed = StoredValue::new(false);

    let sync_session_status = move |st: &SeerrStatus| {
        let already_equal = ctx
            .session
            .try_with_untracked(|opt| opt.as_ref().is_some_and(|sess| &sess.seerr == st))
            .unwrap_or(false);
        if already_equal {
            return;
        }
        let cloned = st.clone();
        ctx.session.try_update(|opt| {
            if let Some(sess) = opt {
                if sess.seerr != cloned {
                    sess.seerr = cloned;
                }
            }
        });
    };

    let fetch_status = move |show_loading: bool| {
        if show_loading {
            loading_status.set(true);
        }
        spawn_local(async move {
            if let Ok(st) = api_get::<SeerrStatus>("/api/hub/seerr/status?verify=true").await {
                if status.try_set(Some(st.clone())).is_none() {
                    sync_session_status(&st);
                }
            }
            loading_status.try_set(false);
        });
    };

    fetch_status(true);

    // Re-verify Seerr status silently on WebSocket reconnect / 4000 resync without reloading the iframe.
    let initial_resync_epoch = ctx.resync_epoch.get_untracked();
    let last_resync_epoch = RwSignal::new(initial_resync_epoch);
    Effect::new(move |_| {
        let epoch = ctx.resync_epoch.get();
        if epoch == last_resync_epoch.get_untracked() {
            return;
        }
        last_resync_epoch.set(epoch);
        fetch_status(false);
    });

    let current_status = move || status.get().or_else(|| ctx.session.get().map(|s| s.seerr));
    let is_admin = move || ctx.session.get().is_some_and(|s| s.user.is_admin);

    let stage = Memo::new(move |_| {
        let st = current_status();
        if loading_status.get() && !initial_connected {
            return Stage::Checking;
        }
        match st {
            None => Stage::Checking,
            Some(s) if s.connected => Stage::Frame,
            Some(s) if s.configured => Stage::SignIn(s.last_error),
            Some(_) => Stage::NotSetUp,
        }
    });

    // A freshly created iframe has not loaded yet; surface recovery actions if it stalls.
    Effect::new(move |_| {
        let current_stage = stage.get();
        let _nonce = frame_nonce.get();
        let loaded = iframe_loaded.get();
        if current_stage != Stage::Frame {
            iframe_loaded.set(false);
            frame_slow.set(false);
            return;
        }
        if loaded {
            frame_slow.set(false);
            return;
        }
        frame_slow.set(false);
        let seq = frame_load_seq.get_untracked().wrapping_add(1);
        frame_load_seq.set(seq);
        spawn_local(async move {
            TimeoutFuture::new(12_000).await;
            if frame_load_seq.try_get_untracked() == Some(seq)
                && !iframe_loaded.try_get_untracked().unwrap_or(true)
            {
                let _ = frame_slow.try_set(true);
            }
        });
    });

    let open_modal = move || {
        modal_trigger.set_value(active_element().and_then(|el| el.dyn_into().ok()));
        more_open.set(false);
        let current_jf_user = ctx
            .session
            .get_untracked()
            .map(|s| s.user.username)
            .unwrap_or_default();
        if auth_type.get_untracked() == SeerrAuthType::Jellyfin
            && username_input.get_untracked().trim().is_empty()
        {
            username_input.set(current_jf_user);
        }
        password_input.set(String::new());
        show_password.set(false);
        modal_error.set(None);
        modal_open.set(true);
        spawn_local(async move {
            TimeoutFuture::new(0).await;
            if !modal_open.try_get_untracked().unwrap_or(false) {
                return;
            }
            let has_user = username_input
                .try_get_untracked()
                .is_some_and(|u| !u.trim().is_empty());
            focus_by_id(if has_user {
                MODAL_PASS_ID
            } else {
                MODAL_USER_ID
            });
        });
    };

    let close_modal = move || {
        if submitting.try_get_untracked().unwrap_or(false) {
            return;
        }
        modal_open.set(false);
        password_input.set(String::new());
        show_password.set(false);
        modal_error.set(None);
        if let Some(Some(el)) = modal_trigger.try_get_value() {
            if el.is_connected() {
                let _ = el.focus();
            }
        }
        modal_trigger.set_value(None);
    };

    let keydown_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() != "Escape" {
            return;
        }
        if modal_open.try_get_untracked().unwrap_or(false) {
            close_modal();
        } else if more_open.try_get_untracked().unwrap_or(false) {
            more_open.set(false);
            focus_by_id(MORE_BTN_ID);
        }
    });
    on_cleanup(move || keydown_handle.remove());

    let outside_handle = window_event_listener(leptos::ev::pointerdown, move |ev| {
        if !ev.is_primary() || ev.button() != 0 {
            return;
        }
        if more_open.try_get_untracked().unwrap_or(false) && !event_within(&ev, ".mh-seerr-more") {
            more_open.set(false);
        }
    });
    on_cleanup(move || outside_handle.remove());

    // Live cross-device Requests status updates via WebSocket.
    let initial_ws_seq = ctx
        .ws_event
        .get_untracked()
        .map(|(seq, _)| seq)
        .unwrap_or(0);
    let last_ws_seq = RwSignal::new(initial_ws_seq);
    Effect::new(move |_| {
        let Some((seq, ev)) = ctx.ws_event.get() else {
            return;
        };
        if seq <= last_ws_seq.get_untracked() {
            return;
        }
        last_ws_seq.set(seq);
        if let WsServerEvent::SeerrStatusUpdated { seerr } = ev {
            let was_connected = status.get_untracked().map(|s| s.connected).unwrap_or(false);
            let now_connected = seerr.connected;
            if status.get_untracked().as_ref() != Some(&seerr) {
                let _ = status.try_set(Some(seerr.clone()));
            }
            sync_session_status(&seerr);
            let _ = loading_status.try_set(false);
            if !was_connected && now_connected {
                let _ = iframe_loaded.try_set(false);
                frame_nonce.try_update(|n| *n = n.wrapping_add(1));
                if modal_open.try_get_untracked().unwrap_or(false) {
                    close_modal();
                }
            } else if was_connected && !now_connected {
                let _ = iframe_loaded.try_set(false);
            }
        }
    });

    // Keep Tab / Shift+Tab inside the dialog while it is open.
    let trap_focus = move |ev: leptos::ev::KeyboardEvent| {
        if ev.key() != "Tab" {
            return;
        }
        let submit_disabled = submitting.get_untracked()
            || username_input.with_untracked(|u| u.trim().is_empty())
            || password_input.with_untracked(|p| p.is_empty());
        let last = if submit_disabled {
            MODAL_CANCEL_ID
        } else {
            MODAL_SUBMIT_ID
        };
        let current = active_id();
        if ev.shift_key() && current == MODAL_CLOSE_ID {
            ev.prevent_default();
            focus_by_id(last);
        } else if !ev.shift_key() && current == last {
            ev.prevent_default();
            focus_by_id(MODAL_CLOSE_ID);
        }
    };

    let reload_frame = move |_| {
        iframe_loaded.set(false);
        frame_slow.set(false);
        let reloaded = frame_ref
            .get_untracked()
            .and_then(|el| el.content_window())
            .and_then(|win| win.location().reload().ok())
            .is_some();
        if !reloaded {
            frame_nonce.update(|n| *n = n.wrapping_add(1));
        }
    };

    let disconnect_seerr = move || {
        if disconnecting.get_untracked() {
            return;
        }
        more_open.set(false);
        disconnecting.set(true);
        iframe_loaded.set(false);
        spawn_local(async move {
            match api_post_empty::<SeerrStatus>("/api/hub/seerr/disconnect").await {
                Ok(st) => {
                    if status.try_set(Some(st.clone())).is_none() {
                        sync_session_status(&st);
                    }
                    ctx.show_toast("ok", "Disconnected from Requests.");
                }
                Err(err) => {
                    ctx.show_toast("bad", err.message);
                }
            }
            disconnecting.try_set(false);
        });
    };

    let submit_connect = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        if submitting.get_untracked() {
            return;
        }
        let user = username_input.get_untracked().trim().to_string();
        let pass = password_input.get_untracked();
        let mode = auth_type.get_untracked();
        if user.is_empty() || pass.is_empty() {
            let msg = if mode == SeerrAuthType::Jellyfin {
                "Enter your media username and password."
            } else {
                "Enter your request account email and password."
            };
            modal_error.set(Some(msg.to_string()));
            return;
        }

        submitting.set(true);
        modal_error.set(None);
        let req = SeerrConnectRequest {
            username: user,
            password: pass,
            auth_type: mode,
        };

        spawn_local(async move {
            let res =
                api_post::<SeerrConnectRequest, SeerrStatus>("/api/hub/seerr/connect", &req).await;
            password_input.try_set(String::new());
            submitting.try_set(false);

            match res {
                Ok(st) => {
                    let connected = st.connected;
                    let err_hint = st.last_error.clone();
                    if status.try_set(Some(st.clone())).is_some() {
                        return;
                    }
                    sync_session_status(&st);
                    if connected {
                        iframe_loaded.try_set(false);
                        frame_nonce.try_update(|n| *n = n.wrapping_add(1));
                        close_modal();
                        ctx.show_toast("ok", "Requests account connected.");
                    } else {
                        modal_error.try_set(Some(err_hint.unwrap_or_else(|| {
                            "We couldn't sign you in. Check your details and try again.".to_string()
                        })));
                    }
                }
                Err(err) => {
                    modal_error.try_set(Some(err.message));
                }
            }
        });
    };

    // The embedded frame keeps a stable `src` so theme toggles mirror live via
    // the demo's MutationObserver; only the standalone tab gets `?theme=`.
    let iframe_src = move || {
        let base = current_status()
            .map(|s| s.proxy_url)
            .filter(|p| !p.trim().is_empty())
            .unwrap_or_else(|| "/seerr-proxy/".to_string());
        let nonce = frame_nonce.get();
        if nonce == 0 {
            base
        } else if base.contains('?') {
            format!("{base}&_r={nonce}")
        } else {
            format!("{base}?_r={nonce}")
        }
    };

    let open_tab_href = move || {
        let st = current_status();
        let demo_mode = st.as_ref().is_some_and(|s| s.demo_mode);
        let base = st
            .map(|s| s.proxy_url)
            .filter(|u| !u.trim().is_empty())
            .unwrap_or_else(|| "/seerr-proxy/".to_string());
        if demo_mode {
            let theme = if ctx.theme.get() == "light" {
                "light"
            } else {
                "dark"
            };
            let sep = if base.contains('?') { '&' } else { '?' };
            let mut url = format!("{base}{sep}theme={theme}");
            if ctx.is_large_text() {
                url.push_str("&text_size=large");
            }
            url
        } else {
            base
        }
    };

    let status_line = move || {
        if stage.get() == Stage::Checking {
            return ("idle", "Checking connection…".to_string());
        }
        match current_status() {
            Some(s) if s.demo_mode && s.connected => ("accent", "Demo preview".to_string()),
            Some(s) if s.connected => ("ok", "Connected".to_string()),
            Some(s) if s.configured => ("warn", "Sign-in needed".to_string()),
            _ => ("idle", "Not set up".to_string()),
        }
    };

    let signed_in_as = move || {
        let st = current_status()?;
        if !st.connected {
            return None;
        }
        let jf_user = ctx.session.get().map(|s| s.user.username);
        st.username
            .or(st.email)
            .or(jf_user)
            .map(|u| format!("Signed in as {u}"))
    };

    let connected = move || current_status().is_some_and(|s| s.connected);
    let can_manage = move || current_status().is_some_and(|s| s.connected && !s.demo_mode);

    view! {
        <section class="af-page af-page--full mh-seerr" data-ui="v2">
            <h1 class="af-sr-only">"Requests"</h1>
            <div class="mh-seerr-bar">
                <div class="mh-seerr-bar-left" role="status">
                    {move || {
                        let (tone, label) = status_line();
                        view! {
                            <Dot tone=tone />
                            <span class="mh-seerr-status">{label}</span>
                        }
                    }}
                    {move || {
                        signed_in_as().map(|line| view! { <span class="mh-seerr-meta">{line}</span> })
                    }}
                </div>

                <div class="mh-seerr-bar-right">
                    <Show when=connected>
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--sm mh-seerr-action"
                            data-variant="ghost"
                            aria-label="Refresh"
                            title="Refresh"
                            on:click=reload_frame
                        >
                            <Icon name=IconName::RefreshCw class="af-icon--sm" />
                            <span class="mh-seerr-action-label">"Refresh"</span>
                        </button>
                        <a
                            class="af-v2-btn af-v2-btn--sm mh-seerr-action"
                            data-variant="ghost"
                            href=open_tab_href
                            target="_blank"
                            rel="noopener noreferrer"
                            aria-label="Open in new tab"
                            title="Open in new tab"
                        >
                            <Icon name=IconName::ExternalLink class="af-icon--sm" />
                            <span class="mh-seerr-action-label mh-seerr-action-label--open">
                                "Open in new tab"
                            </span>
                        </a>
                    </Show>
                    <Show when=can_manage>
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--sm mh-seerr-secondary"
                            data-variant="ghost"
                            on:click=move |_| open_modal()
                        >
                            <Icon name=IconName::Link class="af-icon--sm" />
                            <span>"Switch account"</span>
                        </button>
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--sm mh-seerr-secondary"
                            data-variant="ghost"
                            data-tone="bad"
                            disabled=move || disconnecting.get()
                            on:click=move |_| disconnect_seerr()
                        >
                            <Icon name=IconName::Unlink class="af-icon--sm" />
                            <span>"Disconnect"</span>
                        </button>
                        <div class="mh-seerr-more mh-menu-wrap">
                            <button
                                id=MORE_BTN_ID
                                type="button"
                                class="af-v2-icon-btn af-v2-icon-btn--sm"
                                data-variant="ghost"
                                aria-label="More"
                                aria-haspopup="menu"
                                aria-expanded=move || more_open.get().to_string()
                                on:click=move |_| more_open.update(|v| *v = !*v)
                            >
                                <Icon name=IconName::MoreHorizontal class="af-icon--sm" />
                            </button>
                            <Show when=move || more_open.get()>
                                <div class="mh-menu" role="menu" aria-label="Account actions">
                                    <button
                                        type="button"
                                        class="mh-menu-item"
                                        role="menuitem"
                                        on:click=move |_| open_modal()
                                    >
                                        <Icon name=IconName::Link class="af-icon--sm" />
                                        <span>"Switch account"</span>
                                    </button>
                                    <button
                                        type="button"
                                        class="mh-menu-item"
                                        role="menuitem"
                                        data-tone="bad"
                                        disabled=move || disconnecting.get()
                                        on:click=move |_| disconnect_seerr()
                                    >
                                        <Icon name=IconName::Unlink class="af-icon--sm" />
                                        <span>"Disconnect"</span>
                                    </button>
                                </div>
                            </Show>
                        </div>
                    </Show>
                </div>
            </div>

            <div class="mh-seerr-stage">
                {move || match stage.get() {
                    Stage::Checking => view! {
                        <div class="mh-seerr-state">
                            <div class="mh-seerr-wait" role="status">
                                <span class="mh-spinner" aria-hidden="true"></span>
                                <span>"Checking connection…"</span>
                            </div>
                        </div>
                    }
                    .into_any(),
                    Stage::Frame => view! {
                        <iframe
                            node_ref=frame_ref
                            class="mh-seerr-frame"
                            src=iframe_src
                            title="Movie and show requests"
                            referrerpolicy="same-origin"
                            on:load=move |_| {
                                iframe_loaded.set(true);
                                frame_slow.set(false);
                            }
                        />
                        <Show when=move || !iframe_loaded.get()>
                            <div class="mh-seerr-frame-loading" role="status">
                                <div class="mh-seerr-loading-row">
                                    <span class="mh-spinner" aria-hidden="true"></span>
                                    <span>
                                        {move || {
                                            if frame_slow.get() {
                                                "Taking longer than usual…"
                                            } else {
                                                "Loading requests…"
                                            }
                                        }}
                                    </span>
                                </div>
                                <Show when=move || frame_slow.get()>
                                    <div class="mh-seerr-loading-slow">
                                        <p class="mh-seerr-loading-hint">
                                            "Your requests server hasn't responded yet. Try refreshing or opening it in a new tab."
                                        </p>
                                        <div class="mh-seerr-setup-actions">
                                            <button
                                                type="button"
                                                class="af-v2-btn af-v2-btn--sm"
                                                on:click=reload_frame
                                            >
                                                <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                                <span>"Refresh"</span>
                                            </button>
                                            <a
                                                class="af-v2-btn af-v2-btn--sm"
                                                data-variant="ghost"
                                                href=open_tab_href
                                                target="_blank"
                                                rel="noopener noreferrer"
                                            >
                                                <Icon name=IconName::ExternalLink class="af-icon--sm" />
                                                <span>"Open in new tab"</span>
                                            </a>
                                        </div>
                                    </div>
                                </Show>
                            </div>
                        </Show>
                    }
                    .into_any(),
                    Stage::SignIn(last_error) => {
                        let tone = if last_error.is_some() { "warn" } else { "accent" };
                        let body = last_error.unwrap_or_else(|| {
                            "Sign in once with your media account. Your session stays connected here so you won't have to sign in again.".to_string()
                        });
                        view! {
                            <div class="mh-seerr-state">
                                <Callout
                                    tone=tone
                                    title="Sign in to request movies & shows"
                                    body=body
                                >
                                    <button
                                        type="button"
                                        class=move || {
                                            if modal_open.get() {
                                                "af-v2-btn"
                                            } else {
                                                "af-v2-btn-primary"
                                            }
                                        }
                                        on:click=move |_| open_modal()
                                    >
                                        <Icon name=IconName::Link class="af-icon--sm" />
                                        <span>"Sign in to request movies & shows"</span>
                                    </button>
                                </Callout>
                            </div>
                        }
                        .into_any()
                    }
                    Stage::NotSetUp => {
                        if is_admin() {
                            const SEERR_ENV_EXAMPLE: &str =
                                "JELLYSEERR_URL=http://localhost:5055";
                            view! {
                                <div class="mh-seerr-state">
                                    <Callout
                                        tone="accent"
                                        title="Requests aren't set up yet"
                                        body="Point McHub at your Jellyseerr or Overseerr address in the server environment, then restart McHub to enable movie and show requests here."
                                    >
                                        <code class="mh-seerr-setup-snippet">{SEERR_ENV_EXAMPLE}</code>
                                        <div class="mh-seerr-setup-actions">
                                            <button
                                                type="button"
                                                class="af-v2-btn af-v2-btn--sm"
                                                on:click=move |_| {
                                                    spawn_local(async move {
                                                        if copy_to_clipboard(SEERR_ENV_EXAMPLE).await {
                                                            ctx.show_toast("ok", "Copied config example.");
                                                        } else {
                                                            ctx.show_toast("bad", "Could not copy config example.");
                                                        }
                                                    });
                                                }
                                            >
                                                <Icon name=IconName::Copy class="af-icon--sm" />
                                                <span>"Copy config example"</span>
                                            </button>
                                            <button
                                                type="button"
                                                class="af-v2-btn af-v2-btn--sm"
                                                data-variant="ghost"
                                                on:click=move |_| {
                                                    if let Some(el) = web_sys::window()
                                                        .and_then(|w| w.document())
                                                        .and_then(|d| {
                                                            d.get_element_by_id("header-admin-ops-btn")
                                                        })
                                                        .and_then(|e| {
                                                            e.dyn_into::<web_sys::HtmlElement>().ok()
                                                        })
                                                    {
                                                        el.click();
                                                    }
                                                }
                                            >
                                                <Icon name=IconName::Activity class="af-icon--sm" />
                                                <span>"Open Server Operations"</span>
                                            </button>
                                        </div>
                                    </Callout>
                                </div>
                            }
                            .into_any()
                        } else {
                            view! {
                                <div class="mh-seerr-state">
                                    <Callout
                                        tone="accent"
                                        title="Requests aren't available yet"
                                        body="Movie and show requests aren't enabled yet. Ask your host to turn them on."
                                    />
                                </div>
                            }
                            .into_any()
                        }
                    }
                }}
            </div>

            <Show when=move || modal_open.get()>
                {move || {
                    let is_jf = move || auth_type.get() == SeerrAuthType::Jellyfin;
                    view! {
                        <div
                            class="mh-backdrop"
                            on:pointerdown=move |ev| {
                                let on_backdrop = ev.target().is_some()
                                    && ev.target() == ev.current_target();
                                backdrop_pressed.set_value(on_backdrop);
                            }
                            on:click=move |ev| {
                                let on_backdrop = ev.target().is_some()
                                    && ev.target() == ev.current_target();
                                let pressed = backdrop_pressed.get_value();
                                backdrop_pressed.set_value(false);
                                if on_backdrop && pressed {
                                    close_modal();
                                }
                            }
                        >
                            <div
                                class="mh-modal"
                                role="dialog"
                                aria-modal="true"
                                aria-labelledby="seerr-connect-title"
                                aria-describedby="seerr-connect-sub"
                                on:keydown=trap_focus
                            >
                                <div class="mh-dialog-head">
                                    <div>
                                        <h2 id="seerr-connect-title" class="mh-dialog-title">
                                            "Sign in to request movies & shows"
                                        </h2>
                                        <p id="seerr-connect-sub" class="mh-dialog-sub">
                                            "Your session stays connected here so you won't have to sign in again."
                                        </p>
                                    </div>
                                    <button
                                        id=MODAL_CLOSE_ID
                                        type="button"
                                        class="af-v2-icon-btn"
                                        data-variant="ghost"
                                        aria-label="Close"
                                        aria-disabled=move || submitting.get().then_some("true")
                                        on:click=move |_| close_modal()
                                    >
                                        <Icon name=IconName::X class="af-icon" />
                                    </button>
                                </div>

                                <form class="mh-drawer-form" on:submit=submit_connect novalidate=true>
                                    <div class="mh-dialog-body">
                                        {move || {
                                            modal_error.get().map(|err| {
                                                view! {
                                                    <Callout
                                                        tone="bad"
                                                        title="Couldn't sign in"
                                                        body=err
                                                    />
                                                }
                                            })
                                        }}

                                        <div class="af-v2-field">
                                            <span class="af-v2-label" id="seerr-connect-mode">
                                                "Sign in with"
                                            </span>
                                            <div
                                                class="af-v2-seg"
                                                role="group"
                                                aria-labelledby="seerr-connect-mode"
                                            >
                                                <button
                                                    type="button"
                                                    class=move || {
                                                        if is_jf() {
                                                            "af-v2-seg-btn af-v2-seg-btn--active"
                                                        } else {
                                                            "af-v2-seg-btn"
                                                        }
                                                    }
                                                    aria-pressed=move || is_jf().to_string()
                                                    on:click=move |_| {
                                                        auth_type.set(SeerrAuthType::Jellyfin);
                                                        modal_error.set(None);
                                                        if let Some(sess) = ctx.session.get_untracked() {
                                                            username_input.set(sess.user.username);
                                                        }
                                                    }
                                                >
                                                    "Media account (recommended)"
                                                </button>
                                                <button
                                                    type="button"
                                                    class=move || {
                                                        if !is_jf() {
                                                            "af-v2-seg-btn af-v2-seg-btn--active"
                                                        } else {
                                                            "af-v2-seg-btn"
                                                        }
                                                    }
                                                    aria-pressed=move || (!is_jf()).to_string()
                                                    on:click=move |_| {
                                                        auth_type.set(SeerrAuthType::Local);
                                                        modal_error.set(None);
                                                        let jf_u = ctx
                                                            .session
                                                            .get_untracked()
                                                            .map(|s| s.user.username)
                                                            .unwrap_or_default();
                                                        if username_input.get_untracked() == jf_u {
                                                            username_input.set(String::new());
                                                        }
                                                    }
                                                >
                                                    "Separate request account"
                                                </button>
                                            </div>
                                        </div>

                                        <div class="af-v2-field">
                                            <label class="af-v2-label" for=MODAL_USER_ID>
                                                {move || {
                                                    if is_jf() {
                                                        "Media username"
                                                    } else {
                                                        "Request account email"
                                                    }
                                                }}
                                            </label>
                                            <input
                                                id=MODAL_USER_ID
                                                type=move || if is_jf() { "text" } else { "email" }
                                                class="af-v2-input"
                                                placeholder=move || {
                                                    if is_jf() {
                                                        "Your media username"
                                                    } else {
                                                        "you@example.com"
                                                    }
                                                }
                                                autocomplete="username"
                                                autocapitalize="none"
                                                spellcheck="false"
                                                required=true
                                                prop:value=move || username_input.get()
                                                on:input=move |ev| {
                                                    username_input.set(event_target_value(&ev));
                                                }
                                            />
                                        </div>

                                        <div class="af-v2-field">
                                            <label class="af-v2-label" for=MODAL_PASS_ID>
                                                "Password"
                                            </label>
                                            <div class="af-v2-input-wrap">
                                                <input
                                                    id=MODAL_PASS_ID
                                                    type=move || {
                                                        if show_password.get() { "text" } else { "password" }
                                                    }
                                                    class="af-v2-input af-v2-input--affix"
                                                    placeholder="Password"
                                                    autocomplete="current-password"
                                                    autocapitalize="none"
                                                    spellcheck="false"
                                                    required=true
                                                    prop:value=move || password_input.get()
                                                    on:input=move |ev| {
                                                        password_input.set(event_target_value(&ev));
                                                    }
                                                />
                                                <button
                                                    type="button"
                                                    class="af-v2-input-affix"
                                                    aria-controls=MODAL_PASS_ID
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
                                    </div>

                                    <div class="mh-dialog-foot">
                                        <button
                                            id=MODAL_CANCEL_ID
                                            type="button"
                                            class="af-v2-btn"
                                            data-variant="ghost"
                                            aria-disabled=move || submitting.get().then_some("true")
                                            on:click=move |_| close_modal()
                                        >
                                            "Cancel"
                                        </button>
                                        <button
                                            id=MODAL_SUBMIT_ID
                                            type="submit"
                                            class="af-v2-btn-primary"
                                            disabled=move || {
                                                submitting.get()
                                                    || username_input.with(|u| u.trim().is_empty())
                                                    || password_input.with(|p| p.is_empty())
                                            }
                                        >
                                            <Icon name=IconName::Lock class="af-icon--sm" />
                                            <span>
                                                {move || {
                                                    if submitting.get() { "Signing in…" } else { "Sign in" }
                                                }}
                                            </span>
                                        </button>
                                    </div>
                                </form>
                            </div>
                        </div>
                    }
                }}
            </Show>
        </section>
    }
}
