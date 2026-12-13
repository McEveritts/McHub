//! Accessible Seerr Connect / Switch Account dialog supporting Jellyfin and local credentials.

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{SeerrAuthType, SeerrConnectRequest, SeerrStatus};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{api_post, focus_by_id};
use crate::components::Callout;
use crate::dialog::trap_tab_in_id;
use crate::icons::{Icon, IconName};

const CONNECT_MODAL_ID: &str = "requests-connect-modal";
const CONNECT_USER_ID: &str = "requests-connect-user";
const CONNECT_PASS_ID: &str = "requests-connect-pass";
const CONNECT_CLOSE_ID: &str = "requests-connect-close";
const CONNECT_CANCEL_ID: &str = "requests-connect-cancel";
const CONNECT_SUBMIT_ID: &str = "requests-connect-submit";

fn active_html_element() -> Option<web_sys::HtmlElement> {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element())
        .and_then(|el| el.dyn_into().ok())
}

#[component]
pub fn ConnectModal(open: RwSignal<bool>, on_connected: Callback<SeerrStatus>) -> impl IntoView {
    let ctx = crate::app();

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

    // Element that opened the dialog, so keyboard focus returns to it on close.
    let modal_trigger = StoredValue::new_local(None::<web_sys::HtmlElement>);
    // Backdrop dismiss only when pointer press started directly on the backdrop.
    let backdrop_pressed = StoredValue::new(false);
    let was_open = RwSignal::new(false);

    let close_modal = move || {
        if submitting.try_get_untracked().unwrap_or(false) {
            return;
        }
        let _ = open.try_set(false);
        let _ = password_input.try_set(String::new());
        let _ = show_password.try_set(false);
        let _ = modal_error.try_set(None);
        if let Some(Some(el)) = modal_trigger.try_get_value() {
            if el.is_connected() {
                let _ = el.focus();
            }
        }
        let _ = modal_trigger.try_set_value(None);
    };

    // Prepare form fields and move keyboard focus when the modal opens.
    Effect::new(move |_| {
        let is_open = open.get();
        let prev = was_open.get_untracked();
        was_open.set(is_open);
        if is_open && !prev {
            let _ = modal_trigger.try_set_value(active_html_element());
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
            spawn_local(async move {
                TimeoutFuture::new(0).await;
                if !open.try_get_untracked().unwrap_or(false) {
                    return;
                }
                let has_user = username_input
                    .try_get_untracked()
                    .is_some_and(|u| !u.trim().is_empty());
                focus_by_id(if has_user {
                    CONNECT_PASS_ID
                } else {
                    CONNECT_USER_ID
                });
            });
        }
    });

    let keydown_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() == "Escape" && open.try_get_untracked().unwrap_or(false) {
            ev.prevent_default();
            close_modal();
        }
    });
    on_cleanup(move || keydown_handle.remove());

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
            let _ = password_input.try_set(String::new());
            let _ = submitting.try_set(false);

            match res {
                Ok(st) => {
                    if st.connected {
                        close_modal();
                        ctx.show_toast("ok", "Requests account connected.");
                        let _ = on_connected.try_run(st);
                    } else {
                        let _ = modal_error.try_set(Some(st.last_error.unwrap_or_else(|| {
                            "We couldn't sign you in. Check your details and try again.".to_string()
                        })));
                    }
                }
                Err(err) => {
                    let _ = modal_error.try_set(Some(err.message));
                }
            }
        });
    };

    view! {
        <Show when=move || open.get()>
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
                            id=CONNECT_MODAL_ID
                            class="mh-modal"
                            role="dialog"
                            aria-modal="true"
                            aria-labelledby="requests-connect-title"
                            aria-describedby="requests-connect-sub"
                            on:keydown=move |ev| trap_tab_in_id(&ev, CONNECT_MODAL_ID)
                        >
                            <div class="mh-dialog-head">
                                <div>
                                    <h2 id="requests-connect-title" class="mh-dialog-title">
                                        "Sign in to request movies & shows"
                                    </h2>
                                    <p id="requests-connect-sub" class="mh-dialog-sub">
                                        "Your session stays connected here so you won't have to sign in again."
                                    </p>
                                </div>
                                <button
                                    id=CONNECT_CLOSE_ID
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
                                        <span class="af-v2-label" id="requests-connect-mode">
                                            "Sign in with"
                                        </span>
                                        <div
                                            class="af-v2-seg"
                                            role="group"
                                            aria-labelledby="requests-connect-mode"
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
                                        <label class="af-v2-label" for=CONNECT_USER_ID>
                                            {move || {
                                                if is_jf() {
                                                    "Media username"
                                                } else {
                                                    "Request account email"
                                                }
                                            }}
                                        </label>
                                        <input
                                            id=CONNECT_USER_ID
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
                                        <label class="af-v2-label" for=CONNECT_PASS_ID>
                                            "Password"
                                        </label>
                                        <div class="af-v2-input-wrap">
                                            <input
                                                id=CONNECT_PASS_ID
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
                                                aria-controls=CONNECT_PASS_ID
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
                                        id=CONNECT_CANCEL_ID
                                        type="button"
                                        class="af-v2-btn"
                                        data-variant="ghost"
                                        aria-disabled=move || submitting.get().then_some("true")
                                        on:click=move |_| close_modal()
                                    >
                                        "Cancel"
                                    </button>
                                    <button
                                        id=CONNECT_SUBMIT_ID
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
    }
}
