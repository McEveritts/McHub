//! Standalone AetherFlow UI v2 ("Softened A") Jellyfin sign-in page.

use leptos::prelude::*;
use mchub_models::{IssueListResponse, LoginRequest, SessionResponse};
use wasm_bindgen_futures::spawn_local;

use crate::api::{api_get, api_post, query_param, safe_return_to};
use crate::components::{instance_host_info, Callout};
use crate::icons::{Icon, IconName};
use crate::Route;

#[component]
pub fn LoginPage() -> impl IntoView {
    let ctx = crate::app();

    let username = RwSignal::new(String::new());
    let password = RwSignal::new(String::new());
    let submitting = RwSignal::new(false);
    let error_msg = RwSignal::new(None::<String>);
    // Capture `returnTo` while on `/login` so setting `ctx.session` cannot race with navigation.
    let return_to = StoredValue::new(
        query_param("returnTo")
            .map(|raw| safe_return_to(&raw))
            .unwrap_or_else(|| "/".to_string()),
    );

    // Redirect immediately if a session is already active.
    Effect::new(move |_| {
        if !ctx.auth_loading.get()
            && ctx.session.get().is_some()
            && ctx.route.get_untracked() == Route::Login
        {
            let target = return_to.get_value();
            ctx.navigate(&target);
        }
    });

    let submit = move |ev: web_sys::SubmitEvent| {
        ev.prevent_default();
        if submitting.get_untracked() {
            return;
        }
        let user = username.get_untracked().trim().to_string();
        let pass = password.get_untracked();
        if user.is_empty() || pass.is_empty() {
            error_msg.set(Some("Enter both your username and password.".to_string()));
            return;
        }

        submitting.set(true);
        error_msg.set(None);

        spawn_local(async move {
            let req = LoginRequest {
                username: user,
                password: pass,
            };
            match api_post::<LoginRequest, SessionResponse>("/api/hub/auth/login", &req).await {
                Ok(sess) => {
                    let _ = password.try_set(String::new());
                    let seerr_warn = sess.seerr.configured && !sess.seerr.connected;
                    let target = return_to.try_get_value().unwrap_or_else(|| "/".to_string());
                    ctx.session_expired_notice.set(None);
                    ctx.account_deleted_notice.set(None);
                    ctx.session.set(Some(sess));
                    crate::announce_sign_in();
                    ctx.auth_loading.set(false);
                    let _ = submitting.try_set(false);

                    // Prime the open-issues badge count in the background.
                    spawn_local(async move {
                        if let Ok(list) =
                            api_get::<IssueListResponse>("/api/hub/issues?limit=1").await
                        {
                            ctx.open_issues_count
                                .set(list.counts.open + list.counts.investigating);
                        }
                    });

                    if ctx.route.get_untracked() == Route::Login {
                        ctx.navigate(&target);
                    }

                    if seerr_warn {
                        ctx.show_toast(
                            "warn",
                            "Signed in. You can connect Requests anytime from the Requests tab.",
                        );
                    }
                }
                Err(err) => {
                    let _ = submitting.try_set(false);
                    let _ = error_msg.try_set(Some(err.message));
                }
            }
        });
    };

    let fill_alex = move |_| {
        username.set("alex".to_string());
        password.set("demo".to_string());
        error_msg.set(None);
    };

    let fill_admin = move |_| {
        username.set("admin".to_string());
        password.set("admin".to_string());
        error_msg.set(None);
    };

    let show_password = RwSignal::new(false);
    let instance_host = Memo::new(move |_| {
        ctx.config
            .with(|c| instance_host_info(c.as_ref().map(|cfg| cfg.public_url.as_str())))
    });

    view! {
        <div class="af-login-page" data-ui="v2">
            <div class="af-public-toolbar">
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
                    <Icon name=IconName::ALargeSmall />
                </button>
                <button
                    type="button"
                    class="af-v2-icon-btn"
                    aria-pressed=move || ctx.is_light().to_string()
                    aria-label="Light theme"
                    title=move || {
                        if ctx.is_light() {
                            "Switch to dark theme"
                        } else {
                            "Switch to light theme"
                        }
                    }
                    on:click=move |_| ctx.toggle_theme()
                >
                    // The icon names the current theme, like the app's sidebar and
                    // account menu; the title says what a press does.
                    {move || {
                        if ctx.is_light() {
                            view! { <Icon name=IconName::Sun /> }.into_any()
                        } else {
                            view! { <Icon name=IconName::Moon /> }.into_any()
                        }
                    }}
                </button>
            </div>

            <main class="af-login-panel">
                <header class="af-login-head">
                    <img
                        class="af-login-mark"
                        src="/icon.svg"
                        alt=""
                        width="36"
                        height="36"
                    />
                    <div class="af-login-head-copy">
                        <h1 class="af-login-title">"Sign in to McHub"</h1>
                        <p class="af-login-lede">
                            "Sign in with your media account."
                        </p>
                    </div>
                </header>

                {move || {
                    if let Some(err) = error_msg.get() {
                        Some(
                            view! {
                                <Callout
                                    tone="bad"
                                    title="Unable to sign in"
                                    body=err
                                />
                            }
                            .into_any(),
                        )
                    } else if let Some(notice) = ctx.account_deleted_notice.get() {
                        Some(
                            view! {
                                <Callout
                                    tone="ok"
                                    title="McHub data deleted"
                                    body=notice
                                />
                            }
                            .into_any(),
                        )
                    } else {
                        ctx.session_expired_notice.get().map(|notice| {
                            view! {
                                <Callout
                                    tone="warn"
                                    title="Session ended"
                                    body=notice
                                />
                            }
                            .into_any()
                        })
                    }
                }}

                <form class="af-login-form" on:submit=submit>
                    <div class="af-v2-field">
                        <label class="af-v2-label" for="login-username">"Username"</label>
                        <input
                            id="login-username"
                            class="af-v2-input"
                            type="text"
                            name="username"
                            autocomplete="username"
                            autocapitalize="none"
                            spellcheck="false"
                            placeholder="Enter your username"
                            required=true
                            autofocus=true
                            prop:value=move || username.get()
                            on:input=move |ev| username.set(event_target_value(&ev))
                        />
                    </div>

                    <div class="af-v2-field">
                        <label class="af-v2-label" for="login-password">"Password"</label>
                        <div class="af-v2-input-wrap">
                            <input
                                id="login-password"
                                class="af-v2-input af-v2-input--affix"
                                type=move || if show_password.get() { "text" } else { "password" }
                                name="password"
                                autocomplete="current-password"
                                autocapitalize="none"
                                spellcheck="false"
                                placeholder="Enter your password"
                                required=true
                                prop:value=move || password.get()
                                on:input=move |ev| password.set(event_target_value(&ev))
                            />
                            <button
                                type="button"
                                class="af-v2-input-affix"
                                aria-controls="login-password"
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

                    <button
                        type="submit"
                        class="af-v2-btn-primary af-v2-btn-primary--block"
                        disabled=move || submitting.get()
                    >
                        {move || if submitting.get() { "Signing in…" } else { "Sign in" }}
                    </button>
                </form>

                {move || {
                    let is_demo = ctx
                        .config
                        .with(|c| c.as_ref().map(|cfg| cfg.demo_mode).unwrap_or(false));
                    is_demo.then(|| {
                        view! {
                            <div class="af-login-demo" role="note">
                                <div class="af-login-demo-copy">
                                    <span class="af-login-demo-title">"Try a demo account"</span>
                                    <span class="af-login-demo-body">
                                        "Fill in a sample account, then sign\u{a0}in."
                                    </span>
                                </div>
                                <div class="af-login-demo-actions">
                                    <button
                                        type="button"
                                        class="af-v2-btn af-v2-btn--sm"
                                        data-variant="ghost"
                                        on:click=fill_alex
                                    >
                                        "Fill Member (alex)"
                                    </button>
                                    <button
                                        type="button"
                                        class="af-v2-btn af-v2-btn--sm"
                                        data-variant="ghost"
                                        on:click=fill_admin
                                    >
                                        "Fill Admin (admin)"
                                    </button>
                                </div>
                            </div>
                        }
                    })
                }}

                <footer class="af-login-foot">
                    <span class=move || {
                        if instance_host.get().1 {
                            "af-login-host af-login-host--mono"
                        } else {
                            "af-login-host"
                        }
                    }>
                        <Icon name=IconName::Globe class="af-icon--sm" />
                        <span>{move || instance_host.get().0}</span>
                    </span>
                    <span class="af-login-assure">
                        <Icon name=IconName::Lock class="af-icon--sm" />
                        <span>"Verified by your media server, never stored."</span>
                    </span>
                </footer>
            </main>
        </div>
    }
}
