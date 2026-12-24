//! Start-up: the first session check, its automatic retries, and the screen shown until the
//! server answers.
//!
//! Only an answer from McHub itself may send someone to the sign-in page. Anything else (a
//! gateway error, a timeout, no network) keeps the page they opened and asks again.

use std::pin::pin;

use futures::channel::oneshot;
use futures::future::{join, select, Either};
use gloo_events::EventListener;
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{PublicConfig, SessionResponse};
use serde::de::DeserializeOwned;
use wasm_bindgen_futures::spawn_local;

use crate::api::{self, ApiErr, RequestCanceler};
use crate::icons::{Icon, IconName};
use crate::AppContext;

/// Longer than the 15 s the server itself may wait for Jellyfin while checking a session, so a
/// slow media server is not reported as an unreachable McHub.
const REQUEST_TIMEOUT_MS: u32 = 20_000;
const RETRY_DELAYS_MS: [u32; 5] = [2_000, 4_000, 8_000, 15_000, 30_000];
/// Keeps "Retrying…" readable when the server refuses at once.
const RETRYING_LABEL_MS: u32 = 500;

#[derive(Debug)]
enum Answer {
    SignedIn(Box<SessionResponse>),
    SignedOut,
}

/// What McHub said about the session, or `None` when no usable answer came back.
fn read_answer(result: Result<SessionResponse, ApiErr>) -> Option<Answer> {
    match result {
        Ok(session) => Some(Answer::SignedIn(Box::new(session))),
        Err(err) if err.status == 401 => Some(Answer::SignedOut),
        // A banned account. A proxy's own 403 page does not carry McHub's error code.
        Err(err) if err.status == 403 && err.code == "forbidden" => Some(Answer::SignedOut),
        Err(_) => None,
    }
}

/// Calls `ask` until it has an answer. `wait` pauses between tries and returns `true` when it
/// was cut short (Retry pressed, network back), which starts the delays over.
async fn ask_until_answered<T>(
    mut ask: impl AsyncFnMut() -> Option<T>,
    mut wait: impl AsyncFnMut(u32) -> bool,
) -> T {
    let mut step = 0;
    loop {
        if let Some(answer) = ask().await {
            return answer;
        }
        let cut_short = wait(RETRY_DELAYS_MS[step]).await;
        step = if cut_short {
            0
        } else {
            (step + 1).min(RETRY_DELAYS_MS.len() - 1)
        };
    }
}

async fn get_in_time<T: DeserializeOwned>(path: &str) -> Result<T, ApiErr> {
    let canceler = RequestCanceler::new();
    let request = pin!(api::get_json_cancellable(path, &canceler));
    match select(request, TimeoutFuture::new(REQUEST_TIMEOUT_MS)).await {
        Either::Left((Some(result), _)) => result,
        _ => {
            canceler.abort();
            Err(ApiErr {
                status: 0,
                code: "timeout".to_string(),
                message: "The server took too long to answer.".to_string(),
            })
        }
    }
}

async fn ask_server(ctx: AppContext) -> Option<Answer> {
    let (config, session) = join(
        get_in_time::<PublicConfig>("/api/hub/config"),
        get_in_time::<SessionResponse>("/api/hub/auth/me"),
    )
    .await;
    if let Ok(cfg) = config {
        if let Some(bid) = cfg.build_id.as_ref().filter(|s| !s.trim().is_empty()) {
            ctx.boot_build_id.set(Some(bid.clone()));
        }
        ctx.config.set(Some(cfg));
    }
    read_answer(session)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Contact {
    /// The first try is still running.
    FirstTry,
    Lost,
    Retrying,
}

#[derive(Clone, Copy)]
struct Startup {
    contact: RwSignal<Contact>,
    retry_now: StoredValue<Option<oneshot::Sender<()>>>,
}

impl Startup {
    async fn wait(&self, delay_ms: u32) -> bool {
        if self.contact.get_untracked() == Contact::Retrying {
            TimeoutFuture::new(RETRYING_LABEL_MS).await;
        }
        let (sender, cut_short) = oneshot::channel();
        self.retry_now.set_value(Some(sender));
        self.contact.set(Contact::Lost);
        let woken = matches!(
            select(TimeoutFuture::new(delay_ms), cut_short).await,
            Either::Right(_)
        );
        self.contact.set(Contact::Retrying);
        woken
    }

    /// Ends the current pause between tries, if there is one.
    fn retry(&self) {
        if let Some(sender) = self.retry_now.try_update_value(Option::take).flatten() {
            let _ = sender.send(());
        }
    }

    /// Retry as soon as the network returns or the app is brought back to the foreground,
    /// where a phone may have frozen the timers.
    fn retry_on_wake_up(self) -> Vec<EventListener> {
        let Some(window) = web_sys::window() else {
            return Vec::new();
        };
        let mut listeners = vec![EventListener::new(&window, "online", move |_| self.retry())];
        if let Some(document) = window.document() {
            let doc = document.clone();
            listeners.push(EventListener::new(
                &document,
                "visibilitychange",
                move |_| {
                    if !doc.hidden() {
                        self.retry();
                    }
                },
            ));
        }
        listeners
    }
}

/// Loads the public config and the session, then opens the page or the sign-in form.
pub(crate) fn begin(ctx: AppContext) {
    let startup = Startup {
        contact: RwSignal::new(Contact::FirstTry),
        retry_now: StoredValue::new(None),
    };
    provide_context(startup);

    spawn_local(async move {
        let _listeners = startup.retry_on_wake_up();
        let answer = ask_until_answered(
            async || ask_server(ctx).await,
            async |delay_ms| startup.wait(delay_ms).await,
        )
        .await;
        // The sign-in form may have opened a session in the meantime; that one is newer.
        if let Answer::SignedIn(session) = answer {
            if ctx.session.with_untracked(Option::is_none) {
                ctx.session.set(Some(*session));
            }
        }
        ctx.auth_loading.set(false);
        ctx.hydrate_hub_chrome();
    });
}

/// Shown while the session is unknown: a loading note during the first try, then a message and
/// Retry until the server answers.
#[component]
pub(crate) fn StartupScreen() -> impl IntoView {
    let startup = expect_context::<Startup>();
    let retrying = move || startup.contact.get() == Contact::Retrying;
    let hint = move || {
        startup.contact.track();
        if web_sys::window().is_some_and(|w| !w.navigator().on_line()) {
            "This device is offline. McHub opens this page as soon as the connection is back."
        } else {
            "McHub keeps trying and opens this page as soon as the server answers."
        }
    };

    view! {
        <Show
            when=move || startup.contact.get() != Contact::FirstTry
            fallback=|| {
                view! {
                    <div class="af-login-page" data-ui="v2">
                        <div class="af-v2-empty">
                            <img
                                class="af-logo-mark"
                                src="/icon.svg"
                                alt=""
                                width="32"
                                height="32"
                            />
                            <div class="af-v2-empty-title">"Loading McHub"</div>
                            <p class="af-v2-empty-hint mh-auth-loading-row">
                                <span class="mh-spinner" aria-hidden="true"></span>
                                <span>"Checking your session…"</span>
                            </p>
                        </div>
                    </div>
                }
            }
        >
            <div class="af-login-page" data-ui="v2">
                <div class="af-v2-empty">
                    <div class="af-v2-empty-icon">
                        <Icon name=IconName::Unlink class="af-icon--lg" />
                    </div>
                    <div class="af-v2-empty-title" role="alert">"Can't reach the server"</div>
                    <p class="af-v2-empty-hint">{hint}</p>
                    <button
                        type="button"
                        class="af-v2-btn-primary"
                        aria-disabled=move || retrying().then_some("true")
                        on:click=move |_| startup.retry()
                    >
                        {move || if retrying() { "Retrying…" } else { "Retry" }}
                    </button>
                </div>
            </div>
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use futures::executor::block_on;

    use super::*;

    fn failure(status: u16, code: &str) -> Result<SessionResponse, ApiErr> {
        Err(ApiErr {
            status,
            code: code.to_string(),
            message: String::new(),
        })
    }

    #[test]
    fn only_an_answer_from_mchub_counts_as_signed_out() {
        for (status, code) in [(401, "unauthorized"), (403, "forbidden")] {
            assert!(
                matches!(read_answer(failure(status, code)), Some(Answer::SignedOut)),
                "{status} {code}"
            );
        }
        for (status, code) in [
            (0, "network_error"),
            (0, "timeout"),
            (200, "decode_error"),
            (403, "http_403"),
            (429, "too_many_requests"),
            (500, "internal_error"),
            (502, "http_502"),
            (503, "service_unavailable"),
            (504, "http_504"),
        ] {
            assert!(
                read_answer(failure(status, code)).is_none(),
                "{status} {code} must be asked again, not treated as signed out"
            );
        }
    }

    /// Runs the loop against `failures` failed tries and returns the pauses it asked for.
    /// `cut_short` names the pauses (counted from 0) that end early.
    fn pauses(failures: usize, cut_short: &[usize]) -> Vec<u32> {
        let mut tries = 0;
        let waited = RefCell::new(Vec::new());
        block_on(ask_until_answered(
            async || {
                tries += 1;
                (tries > failures).then_some(())
            },
            async |delay_ms| {
                waited.borrow_mut().push(delay_ms);
                cut_short.contains(&(waited.borrow().len() - 1))
            },
        ));
        waited.into_inner()
    }

    #[test]
    fn retries_back_off_until_the_server_answers() {
        assert!(pauses(0, &[]).is_empty(), "a first answer needs no retry");
        assert_eq!(
            pauses(7, &[]),
            [2_000, 4_000, 8_000, 15_000, 30_000, 30_000, 30_000]
        );
    }

    #[test]
    fn a_wake_up_starts_the_delays_over() {
        assert_eq!(pauses(5, &[2]), [2_000, 4_000, 8_000, 2_000, 4_000]);
    }
}
