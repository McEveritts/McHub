//! Admin Operations → YouTube Engine: the YouTube account McHub plays every video with.

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    TubeAccountRequest, TubeAccountState, TubeAccountStatus, TubeAdminHealthResponse,
};
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    api_delete, api_post_empty, api_put, fmt_date_time, fmt_relative_time, focus_by_id, ApiErr,
};
use crate::components::{Callout, Chip};
use crate::icons::{Icon, IconName};

const ACCOUNT_URL: &str = "/api/hub/admin/tube/account";
const KEEPER_ACCOUNT_URL: &str = "/api/hub/admin/tube/account/keeper";
const TITLE_ID: &str = "ops-tube-account-title";
const COOKIES_ID: &str = "ops-tube-account-cookies";
const HINT_ID: &str = "ops-tube-account-hint";
const ERROR_ID: &str = "ops-tube-account-error";
const REPLACE_ID: &str = "ops-tube-account-replace";
const REMOVE_ID: &str = "ops-tube-account-remove";
const CONFIRM_ID: &str = "ops-tube-account-confirm";
const KEEPER_ID: &str = "ops-tube-account-keeper";
const KEEPER_CONFIRM_ID: &str = "ops-tube-account-keeper-confirm";
const KEEPER_ERROR_ID: &str = "ops-tube-account-keeper-error";

fn focus_soon(id: &'static str) {
    spawn_local(async move {
        TimeoutFuture::new(0).await;
        focus_by_id(id);
    });
}

fn needs_sign_in(state: TubeAccountState) -> bool {
    matches!(
        state,
        TubeAccountState::Missing | TubeAccountState::SignedOut
    )
}

fn state_chip(state: TubeAccountState) -> (&'static str, &'static str) {
    match state {
        TubeAccountState::Missing => ("bad", "Not signed in"),
        TubeAccountState::Unchecked => ("neutral", "Not checked yet"),
        TubeAccountState::SignedIn => ("ok", "Signed in"),
        TubeAccountState::SignedOut => ("bad", "Signed out by YouTube"),
    }
}

fn premium_chip(account: &TubeAccountStatus) -> Option<(&'static str, &'static str)> {
    if needs_sign_in(account.state) {
        return None;
    }
    account.premium.map(|premium| {
        if premium {
            ("accent", "Premium")
        } else {
            ("neutral", "No Premium")
        }
    })
}

fn device_bound_chip(account: &TubeAccountStatus) -> Option<(&'static str, &'static str)> {
    if needs_sign_in(account.state) {
        return None;
    }
    (account.device_bound == Some(true)).then_some(("warn", "Device-bound"))
}

/// What keeps videos from playing: a title and what to do about it.
fn problem(state: TubeAccountState) -> Option<(&'static str, &'static str)> {
    match state {
        TubeAccountState::Missing => Some((
            "McHub isn't signed in to YouTube",
            "New videos and music from YouTube won't play until you sign McHub in below.",
        )),
        TubeAccountState::SignedOut => Some((
            "YouTube signed this account out",
            "New videos and music from YouTube won't play until you sign McHub in again below.",
        )),
        TubeAccountState::Unchecked | TubeAccountState::SignedIn => None,
    }
}

fn signed_in_toast(account: Option<&TubeAccountStatus>) -> &'static str {
    match account.and_then(|a| a.premium) {
        Some(false) => "McHub is signed in to YouTube. This account doesn't have Premium.",
        _ => "McHub is signed in to YouTube.",
    }
}

fn history(account: &TubeAccountStatus) -> Option<String> {
    let added = account
        .added_at
        .as_deref()
        .map(|at| format!("Added {}", fmt_date_time(at)));
    let checked = account
        .checked_at
        .as_deref()
        .map(|at| format!("checked {}", fmt_relative_time(at)));
    let parts: Vec<String> = added.into_iter().chain(checked).collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// Shows nothing for a server that doesn't sign in. `health` gets the server's answer to every
/// change made here.
#[component]
pub fn AdminTubeAccount(health: RwSignal<Option<TubeAdminHealthResponse>>) -> impl IntoView {
    let ctx = crate::app();

    // Memos, so that the regular refresh of `health` leaves a half-filled form alone.
    let account = Memo::new(move |_| {
        health.with(|h| {
            h.as_ref()
                .filter(|h| h.enabled)
                .and_then(|h| h.account.clone())
        })
    });
    let shown = Memo::new(move |_| account.with(Option::is_some));
    let keeper_configured = Memo::new(move |_| {
        health.with(|h| {
            h.as_ref()
                .is_some_and(|h| h.enabled && h.account_keeper_configured)
        })
    });
    let keeper_error = Memo::new(move |_| {
        health.with(|h| {
            h.as_ref()
                .filter(|h| h.enabled)
                .and_then(|h| h.account_keeper_error.clone())
        })
    });
    let state = Memo::new(move |_| account.with(|a| a.as_ref().map(|a| a.state)));
    let needed = Memo::new(move |_| state.get().is_some_and(needs_sign_in));

    let cookies = RwSignal::new(String::new());
    let replacing = RwSignal::new(false);
    let confirming = RwSignal::new(false);
    let confirming_keeper = RwSignal::new(false);
    let signing_in = RwSignal::new(false);
    let using_keeper = RwSignal::new(false);
    let removing = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let keeper_action_error = RwSignal::new(None::<String>);
    let busy = Memo::new(move |_| signing_in.get() || using_keeper.get() || removing.get());
    let form_shown = Memo::new(move |_| needed.get() || replacing.get());

    let close_form = move || {
        cookies.set(String::new());
        error.set(None);
        keeper_action_error.set(None);
        confirming_keeper.set(false);
        replacing.set(false);
        focus_soon(REPLACE_ID);
    };

    let sign_in = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        if busy.get_untracked() {
            return;
        }
        let pasted = cookies.get_untracked();
        if pasted.trim().is_empty() {
            error.set(Some("Paste the cookies first.".to_string()));
            focus_by_id(COOKIES_ID);
            return;
        }
        error.set(None);
        keeper_action_error.set(None);
        confirming.set(false);
        confirming_keeper.set(false);
        signing_in.set(true);
        spawn_local(async move {
            let request = TubeAccountRequest { cookies: pasted };
            let res: Result<TubeAdminHealthResponse, ApiErr> = api_put(ACCOUNT_URL, &request).await;
            let _ = signing_in.try_set(false);
            match res {
                Ok(saved) => {
                    ctx.show_toast("ok", signed_in_toast(saved.account.as_ref()));
                    let _ = cookies.try_set(String::new());
                    let _ = replacing.try_set(false);
                    let _ = health.try_set(Some(saved));
                    focus_soon(REPLACE_ID);
                }
                Err(err) => {
                    let _ = error.try_set(Some(err.message));
                }
            }
        });
    };

    let remove = move || {
        if busy.get_untracked() {
            return;
        }
        error.set(None);
        removing.set(true);
        spawn_local(async move {
            let res: Result<TubeAdminHealthResponse, ApiErr> = api_delete(ACCOUNT_URL).await;
            let _ = removing.try_set(false);
            let _ = confirming.try_set(false);
            match res {
                Ok(saved) => {
                    ctx.show_toast("ok", "YouTube account removed from McHub.");
                    let _ = replacing.try_set(false);
                    let _ = health.try_set(Some(saved));
                    focus_soon(COOKIES_ID);
                }
                Err(err) => {
                    let _ = error.try_set(Some(err.message));
                    focus_soon(REMOVE_ID);
                }
            }
        });
    };

    let use_keeper = move || {
        if busy.get_untracked() {
            return;
        }
        error.set(None);
        keeper_action_error.set(None);
        confirming.set(false);
        confirming_keeper.set(false);
        using_keeper.set(true);
        spawn_local(async move {
            let res: Result<TubeAdminHealthResponse, ApiErr> =
                api_post_empty(KEEPER_ACCOUNT_URL).await;
            let _ = using_keeper.try_set(false);
            match res {
                Ok(saved) => {
                    ctx.show_toast("ok", signed_in_toast(saved.account.as_ref()));
                    let _ = cookies.try_set(String::new());
                    let _ = replacing.try_set(false);
                    let _ = health.try_set(Some(saved));
                    focus_soon(REPLACE_ID);
                }
                Err(err) => {
                    let _ = keeper_action_error.try_set(Some(err.message));
                    focus_soon(KEEPER_ID);
                }
            }
        });
    };

    let status_chips = move || {
        account.with(|a| {
            a.as_ref().map(|a| {
                let (tone, label) = state_chip(a.state);
                view! {
                    <Chip tone=tone xs=true>{label}</Chip>
                    {premium_chip(a).map(|(tone, label)| view! {
                        <Chip tone=tone xs=true>{label}</Chip>
                    })}
                    {device_bound_chip(a).map(|(tone, label)| view! {
                        <Chip tone=tone xs=true>{label}</Chip>
                    })}
                }
            })
        })
    };

    let status_text = move || {
        account.with(|a| {
            let a = a.as_ref()?;
            let history =
                history(a).map(|text| view! { <p class="mh-tube-account-meta">{text}</p> });
            let detail = a.detail.as_ref().map(|why| {
                let text = format!("The last check didn't work: {why}");
                view! { <p class="mh-tube-account-meta">{text}</p> }
            });
            let dbsc_hint = (device_bound_chip(a).is_some()).then(|| {
                view! {
                    <p class="mh-tube-account-meta">
                        "Device-bound browser sessions (such as Chrome on Windows) can expire sooner than usual when copied to a server."
                    </p>
                }
            });
            let keeper_err = keeper_error.get().map(|why| {
                let text = format!("Keeper: {why}");
                view! { <p class="mh-tube-account-meta">{text}</p> }
            });
            Some(view! {
                {history}
                {dbsc_hint}
                {detail}
                {keeper_err}
            })
        })
    };

    let actions = move || {
        let has_account = state
            .get()
            .is_some_and(|state| state != TubeAccountState::Missing);
        has_account.then(|| {
            view! {
                <div class="mh-tube-engine-actions">
                    {move || (keeper_configured.get() && !form_shown.get()).then(|| view! {
                        <button
                            id=KEEPER_ID
                            type="button"
                            class="af-v2-btn af-v2-btn--sm"
                            aria-expanded=move || confirming_keeper.get().to_string()
                            aria-busy=move || using_keeper.get().to_string()
                            disabled=move || busy.get()
                            on:click=move |_| {
                                confirming.set(false);
                                keeper_action_error.set(None);
                                confirming_keeper.set(true);
                                focus_soon(KEEPER_CONFIRM_ID);
                            }
                        >
                            <Icon name=IconName::ShieldCheck class="af-icon--sm" />
                            <span>{move || if using_keeper.get() { "Reading keeper…" } else { "Use keeper's account" }}</span>
                        </button>
                    })}
                    {move || (!form_shown.get()).then(|| view! {
                        <button
                            id=REPLACE_ID
                            type="button"
                            class="af-v2-btn af-v2-btn--sm"
                            disabled=move || busy.get()
                            on:click=move |_| {
                                confirming.set(false);
                                confirming_keeper.set(false);
                                error.set(None);
                                keeper_action_error.set(None);
                                replacing.set(true);
                                focus_soon(COOKIES_ID);
                            }
                        >
                            <Icon name=IconName::RefreshCw class="af-icon--sm" />
                            <span>"Replace"</span>
                        </button>
                    })}
                    <button
                        id=REMOVE_ID
                        type="button"
                        class="af-v2-btn af-v2-btn--sm"
                        data-variant="ghost"
                        data-tone="bad"
                        aria-expanded=move || confirming.get().to_string()
                        disabled=move || busy.get()
                        on:click=move |_| {
                            confirming_keeper.set(false);
                            confirming.set(true);
                            focus_soon(CONFIRM_ID);
                        }
                    >
                        <Icon name=IconName::Trash2 class="af-icon--sm" />
                        <span>"Remove"</span>
                    </button>
                </div>
            }
        })
    };

    let confirmation = move || {
        confirming.get().then(|| {
            view! {
                <div class="mh-admin-chan-confirm" role="alert">
                    <span class="mh-admin-chan-confirm-copy">
                        "Remove this account? New videos and music from YouTube won't play until McHub is signed in again."
                    </span>
                    <div class="mh-admin-chan-confirm-btns">
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--sm"
                            data-variant="ghost"
                            disabled=move || busy.get()
                            on:click=move |_| {
                                confirming.set(false);
                                focus_soon(REMOVE_ID);
                            }
                        >
                            "Cancel"
                        </button>
                        <button
                            id=CONFIRM_ID
                            type="button"
                            class="af-v2-btn af-v2-btn--sm"
                            data-tone="bad"
                            aria-busy=move || removing.get().to_string()
                            disabled=move || busy.get()
                            on:click=move |_| remove()
                        >
                            {move || if removing.get() { "Removing…" } else { "Remove account" }}
                        </button>
                    </div>
                </div>
            }
        })
    };

    let keeper_confirmation = move || {
        confirming_keeper.get().then(|| {
            view! {
                <div class="mh-admin-chan-confirm" role="alert">
                    <span class="mh-admin-chan-confirm-copy">
                        "Replace the current YouTube account with the one signed in to the keeper browser?"
                    </span>
                    <div class="mh-admin-chan-confirm-btns">
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--sm"
                            data-variant="ghost"
                            disabled=move || busy.get()
                            on:click=move |_| {
                                confirming_keeper.set(false);
                                focus_soon(KEEPER_ID);
                            }
                        >
                            "Cancel"
                        </button>
                        <button
                            id=KEEPER_CONFIRM_ID
                            type="button"
                            class="af-v2-btn-primary af-v2-btn-primary--sm"
                            aria-busy=move || using_keeper.get().to_string()
                            disabled=move || busy.get()
                            on:click=move |_| use_keeper()
                        >
                            {move || if using_keeper.get() { "Reading keeper…" } else { "Use keeper's account" }}
                        </button>
                    </div>
                </div>
            }
        })
    };

    let form = move || {
        form_shown.get().then(|| {
            view! {
                <form class="mh-tube-account-form" on:submit=sign_in>
                    <details class="mh-ops-details" open=move || needed.get()>
                        <summary class="mh-ops-details-summary">"How to get the cookies"</summary>
                        <ol class="mh-tube-account-steps">
                            <li>"Open a private window and sign in to youtube.com with the account McHub should use."</li>
                            <li>"In the same window, open youtube.com/robots.txt."</li>
                            <li>"Press F12, choose Network and reload the page."</li>
                            <li>"Click robots.txt in the list and copy the whole value of Cookie under Request Headers."</li>
                            <li>"Paste it below, then close the private window without signing out."</li>
                        </ol>
                    </details>
                    <div class="af-v2-field">
                        <label class="af-v2-label" for=COOKIES_ID>"Cookies"</label>
                        <textarea
                            id=COOKIES_ID
                            class="af-v2-textarea mh-tube-account-cookies"
                            rows="4"
                            autocomplete="off"
                            autocapitalize="none"
                            spellcheck="false"
                            aria-describedby=HINT_ID
                            aria-invalid=move || error.with(Option::is_some).then_some("true")
                            aria-errormessage=ERROR_ID
                            prop:value=move || cookies.get()
                            on:input=move |ev| cookies.set(event_target_value(&ev))
                        ></textarea>
                        <p id=HINT_ID class="af-v2-hint">
                            "The contents of a cookies.txt file work too. Treat them like a password: whoever has them can use the account."
                        </p>
                    </div>
                    <p class="af-v2-hint">
                        "Don't use your main account: YouTube can suspend accounts that are used this way. Everyone on this McHub can watch whatever this account can, including its private videos."
                    </p>
                    <div class="mh-tube-engine-actions">
                        <button
                            type="submit"
                            class="af-v2-btn-primary af-v2-btn-primary--sm"
                            aria-busy=move || signing_in.get().to_string()
                            disabled=move || busy.get()
                        >
                            {move || if signing_in.get() { "Checking with YouTube…" } else { "Sign McHub in" }}
                        </button>
                        {move || keeper_configured.get().then(|| view! {
                            <button
                                id=KEEPER_ID
                                type="button"
                                class="af-v2-btn af-v2-btn--sm"
                                aria-busy=move || using_keeper.get().to_string()
                                disabled=move || busy.get()
                                on:click=move |_| use_keeper()
                            >
                                <Icon name=IconName::ShieldCheck class="af-icon--sm" />
                                <span>{move || if using_keeper.get() { "Reading keeper…" } else { "Use keeper's account" }}</span>
                            </button>
                        })}
                        {move || (!needed.get()).then(|| view! {
                            <button
                                type="button"
                                class="af-v2-btn af-v2-btn--sm"
                                data-variant="ghost"
                                disabled=move || busy.get()
                                on:click=move |_| close_form()
                            >
                                "Cancel"
                            </button>
                        })}
                    </div>
                </form>
            }
        })
    };

    move || {
        shown.get().then(|| {
            view! {
                <div class="mh-tube-account" role="group" aria-labelledby=TITLE_ID>
                    <div class="mh-tube-account-head">
                        <div class="mh-tube-account-copy">
                            <div class="mh-s3-title-row">
                                <h4 id=TITLE_ID class="mh-tube-account-title">"YouTube account"</h4>
                                {status_chips}
                            </div>
                            {status_text}
                        </div>
                        {actions}
                    </div>
                    {confirmation}
                    {keeper_confirmation}
                    {move || state.get().and_then(problem).map(|(title, body)| view! {
                        <Callout tone="bad" title=title body=body />
                    })}
                    {form}
                    {move || error.get().map(|message| view! {
                        <p id=ERROR_ID class="af-v2-hint mh-field-error" role="alert">{message}</p>
                    })}
                    {move || keeper_action_error.get().map(|message| view! {
                        <p id=KEEPER_ERROR_ID class="af-v2-hint mh-field-error" role="alert">{message}</p>
                    })}
                    {move || (!form_shown.get()).then(|| view! {
                        <p class="af-v2-hint">
                            "McHub plays every YouTube video and song with this account. Removing it here doesn't end its session at Google; do that under Your devices in the Google account."
                        </p>
                    })}
                </div>
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(state: TubeAccountState, premium: Option<bool>) -> TubeAccountStatus {
        TubeAccountStatus {
            state,
            premium,
            ..Default::default()
        }
    }

    #[test]
    fn the_form_and_the_warning_appear_together() {
        for state in [
            TubeAccountState::Missing,
            TubeAccountState::Unchecked,
            TubeAccountState::SignedIn,
            TubeAccountState::SignedOut,
        ] {
            assert_eq!(needs_sign_in(state), problem(state).is_some(), "{state:?}");
            assert_eq!(
                needs_sign_in(state),
                state_chip(state).0 == "bad",
                "{state:?}"
            );
        }
    }

    #[test]
    fn premium_is_shown_only_for_an_account_in_use() {
        let chip = |state, premium| premium_chip(&account(state, premium)).map(|(_, label)| label);
        assert_eq!(
            chip(TubeAccountState::SignedIn, Some(true)),
            Some("Premium")
        );
        assert_eq!(
            chip(TubeAccountState::SignedIn, Some(false)),
            Some("No Premium")
        );
        assert_eq!(chip(TubeAccountState::Unchecked, None), None);
        assert_eq!(chip(TubeAccountState::SignedOut, Some(true)), None);
    }

    #[test]
    fn signing_in_without_premium_says_so() {
        let toast = |premium| {
            signed_in_toast(Some(&account(TubeAccountState::SignedIn, premium))).contains("Premium")
        };
        assert!(toast(Some(false)));
        assert!(!toast(Some(true)));
        assert!(!toast(None));
    }

    #[test]
    fn device_bound_chip_only_appears_for_active_device_bound_sessions() {
        let chip = |state, device_bound| {
            device_bound_chip(&TubeAccountStatus {
                state,
                device_bound,
                ..Default::default()
            })
            .map(|(_, label)| label)
        };
        assert_eq!(
            chip(TubeAccountState::SignedIn, Some(true)),
            Some("Device-bound")
        );
        assert_eq!(chip(TubeAccountState::SignedIn, Some(false)), None);
        assert_eq!(chip(TubeAccountState::SignedIn, None), None);
        assert_eq!(chip(TubeAccountState::SignedOut, Some(true)), None);
        assert_eq!(chip(TubeAccountState::Missing, Some(true)), None);
    }
}
