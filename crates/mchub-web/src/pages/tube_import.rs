//! Subscription import review (`/youtube/import`): pick which channels from an import file to
//! subscribe to, while the server checks in the background which ones are official artists.
//! The review lives on the server; ticks are optimistic and sent in order.

use std::cell::RefCell;
use std::rc::Rc;

use gloo_timers::callback::Timeout;
use leptos::prelude::*;
use mchub_models::{
    TubeImportKind, TubeImportReview, TubeImportReviewCommitRequest, TubeImportReviewCommitResult,
    TubeImportReviewResponse, TubeImportReviewSelectionRequest, TubeImportReviewStatus,
    TubeImportSelection,
};
use wasm_bindgen_futures::spawn_local;

use crate::api::{api_delete, api_get, api_post, ApiErr};
use crate::components::{Callout, EmptyState};
use crate::icons::{Icon, IconName};
use crate::pages::tube_views::{go, ConfirmDialog};
use crate::tube::import_review::{
    apply_commit, apply_selection, check_finished, group_toggle, header_line, imported_message,
    normalize_query, pending_line, progress_announcement, progress_line, search_keys,
    section_description, section_index, section_title, selected_channel_ids, summarize,
    ReviewSummary, SelectionJournal, Slots, TriState, SECTION_COUNT, SECTION_ORDER,
};
use crate::tube::routing::TubeView;
use crate::tube::state::{provide_tube_context, tube_ctx, TubeUiContext};
use crate::tube::subscriptions::{format_thousands, RENDER_PAGE_STEP};
use crate::AppContext;

const API: &str = "/api/hub/tube/import/review";
const SEARCH_DEBOUNCE_MS: u32 = 120;
const REFRESH_DEBOUNCE_MS: u32 = 300;
const SKELETON_ROW_COUNT: usize = 6;

fn tube() -> TubeUiContext {
    tube_ctx().unwrap_or_else(provide_tube_context)
}

/// Explains the errors that mean this page is looking at a review that is gone.
fn gone_message(err: &ApiErr) -> Option<&'static str> {
    match err.code.as_str() {
        "import_review_replaced" => {
            Some("A newer file replaced this import. Showing the current one.")
        }
        "import_review_missing" => Some("This import is no longer open."),
        _ => None,
    }
}

/// Runs `refresh` shortly after any of the tracked revisions change. Changes that arrive while
/// one is already scheduled ride along, so a steady stream can't postpone it forever.
fn refresh_on_change(track: impl Fn() + 'static, refresh: impl Fn() + Copy + 'static) {
    let timer = StoredValue::new_local(None::<Timeout>);
    let scheduled = StoredValue::new(false);
    Effect::new(move |seen: Option<()>| {
        track();
        if seen.is_none() || scheduled.get_value() {
            return;
        }
        scheduled.set_value(true);
        timer.set_value(Some(Timeout::new(REFRESH_DEBOUNCE_MS, move || {
            if scheduled.try_set_value(false).is_none() {
                refresh();
            }
        })));
    });
    on_cleanup(move || timer.set_value(None));
}

// ---------------------------------------------------------------------------
// "Review in progress" notice (Channels page and Settings)
// ---------------------------------------------------------------------------

#[component]
pub(crate) fn PendingImportNotice(#[prop(optional)] replace_hint: bool) -> impl IntoView {
    let app = crate::app();
    let tube = tube();
    let status = RwSignal::new(None::<TubeImportReviewStatus>);
    let seq = StoredValue::new(0u64);

    let fetch = move || {
        let Some(next) = seq.try_get_value().map(|s| s.wrapping_add(1)) else {
            return;
        };
        seq.set_value(next);
        spawn_local(async move {
            let result = api_get::<TubeImportReviewStatus>(&format!("{API}/status")).await;
            if seq.try_get_value() != Some(next) {
                return;
            }
            // A failed check keeps what was shown; the page works without this line.
            if let Ok(s) = result {
                let _ = status.try_set(s.active.then_some(s));
            }
        });
    };
    fetch();
    refresh_on_change(move || tube.import_review_revision.track(), fetch);

    let line = Memo::new(move |_| status.with(|s| s.as_ref().map(pending_line)));
    let href = TubeView::ImportReview.to_href();
    view! {
        <Show when=move || line.with(Option::is_some)>
            <div class="mh-tube-import-pending">
                <span class="mh-tube-import-pending-text">
                    {move || line.get()}
                    {replace_hint.then_some(" Choosing another file replaces it.")}
                </span>
                <a
                    class="af-v2-btn af-v2-btn--sm"
                    href=href.clone()
                    on:click=go(app, href.clone())
                >
                    "Continue review"
                </a>
            </div>
        </Show>
    }
}

// ---------------------------------------------------------------------------
// Review state and requests
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Outbox {
    journal: SelectionJournal,
    /// Import waiting for the selection requests ahead of it.
    commit: Option<TubeImportReviewCommitRequest>,
    sending: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LoadState {
    Loading,
    Error(String),
    Loaded,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PageState {
    Loading,
    Error,
    Empty,
    Ready,
}

#[derive(Clone, Copy)]
struct Store {
    app: AppContext,
    tube: TubeUiContext,
    review: RwSignal<Option<TubeImportReview>>,
    load: RwSignal<LoadState>,
    seq: StoredValue<u64>,
    /// Shared with the send loop, which outlives the page so no tick is lost on navigation.
    outbox: StoredValue<Rc<RefCell<Outbox>>, LocalStorage>,
    committing: RwSignal<bool>,
    discarding: RwSignal<bool>,
    confirm_discard: RwSignal<bool>,
}

impl Store {
    fn fetch(self) {
        let (Some(next), Some(outbox)) = (
            self.seq.try_get_value().map(|s| s.wrapping_add(1)),
            self.outbox.try_get_value(),
        ) else {
            return;
        };
        self.seq.set_value(next);
        let mark = outbox.borrow().journal.mark();
        spawn_local(async move {
            let result = api_get::<TubeImportReviewResponse>(API).await;
            if self.seq.try_get_value() != Some(next) {
                return;
            }
            match result {
                Ok(response) => {
                    let mut fetched = response.review;
                    if let Some(review) = fetched.as_mut() {
                        outbox.borrow_mut().journal.reconcile(review, mark);
                    }
                    if self.review.try_with_untracked(|r| *r != fetched) == Some(true) {
                        let _ = self.review.try_set(fetched);
                    }
                    let _ = self.load.try_set(LoadState::Loaded);
                }
                Err(err) => {
                    if self.load.try_get_untracked() == Some(LoadState::Loaded) {
                        self.tube.toast(
                            "bad",
                            format!("Couldn't refresh the import: {}", err.message),
                        );
                    } else {
                        let _ = self.load.try_set(LoadState::Error(err.message));
                    }
                }
            }
        });
    }

    /// Drops everything queued, for a review that is gone.
    fn reset_outbox(outbox: &Rc<RefCell<Outbox>>) {
        let mut outbox = outbox.borrow_mut();
        outbox.journal.clear();
        outbox.commit = None;
    }

    fn select(self, selection: TubeImportSelection) {
        if self.committing.get_untracked() {
            return;
        }
        let Some(review_id) = self
            .review
            .with_untracked(|r| r.as_ref().map(|r| r.review_id.clone()))
        else {
            return;
        };
        self.review.update(|r| {
            if let Some(r) = r {
                apply_selection(r, &selection);
            }
        });
        self.outbox
            .get_value()
            .borrow_mut()
            .journal
            .push(TubeImportReviewSelectionRequest {
                review_id,
                selection,
            });
        self.send();
    }

    fn import_selected(self) {
        if self.committing.get_untracked() {
            return;
        }
        let Some(request) = self.review.with_untracked(|r| {
            r.as_ref().map(|r| TubeImportReviewCommitRequest {
                review_id: r.review_id.clone(),
                channel_ids: selected_channel_ids(r),
            })
        }) else {
            return;
        };
        self.committing.set(true);
        self.outbox.get_value().borrow_mut().commit = Some(request);
        self.send();
    }

    /// Sends queued selections one at a time, then the import if one is waiting.
    fn send(self) {
        let outbox = self.outbox.get_value();
        if std::mem::replace(&mut outbox.borrow_mut().sending, true) {
            return;
        }
        spawn_local(async move {
            loop {
                let (next, epoch) = {
                    let o = outbox.borrow();
                    (o.journal.next_unsent().cloned(), o.journal.epoch())
                };
                if let Some(request) = next {
                    let result =
                        api_post::<_, serde_json::Value>(&format!("{API}/selection"), &request)
                            .await;
                    if outbox.borrow().journal.epoch() != epoch {
                        continue;
                    }
                    match result {
                        Ok(_) => outbox.borrow_mut().journal.acknowledge(),
                        Err(err) => {
                            if let Some(message) = gone_message(&err) {
                                Self::reset_outbox(&outbox);
                                self.tube.toast("warn", message);
                            } else {
                                let mut o = outbox.borrow_mut();
                                o.journal.reject();
                                // What the user saw ticked no longer holds.
                                o.commit = None;
                                drop(o);
                                self.tube.toast(
                                    "bad",
                                    format!("Couldn't save your selection: {}", err.message),
                                );
                            }
                            let _ = self.committing.try_set(false);
                            self.fetch();
                        }
                    }
                    continue;
                }
                let Some(request) = outbox.borrow_mut().commit.take() else {
                    break;
                };
                self.commit(&outbox, request).await;
            }
            outbox.borrow_mut().sending = false;
        });
    }

    async fn commit(self, outbox: &Rc<RefCell<Outbox>>, request: TubeImportReviewCommitRequest) {
        let result =
            api_post::<_, TubeImportReviewCommitResult>(&format!("{API}/commit"), &request).await;
        let mounted = self.seq.try_get_value();
        match result {
            Ok(done) => {
                self.tube.toast(
                    "ok",
                    imported_message(
                        done.imported,
                        if done.finished {
                            0
                        } else {
                            done.still_checking
                        },
                    ),
                );
                let Some(seq) = mounted else {
                    return;
                };
                if done.finished {
                    self.app.navigate(&TubeView::Subscriptions.to_href());
                    return;
                }
                // Fetches already in flight still list what was just imported.
                self.seq.set_value(seq.wrapping_add(1));
                self.review.update(|r| {
                    if let Some(r) = r {
                        apply_commit(r, &request.channel_ids, done.subscribed_total);
                    }
                });
                self.fetch();
            }
            Err(err) => {
                if let Some(message) = gone_message(&err) {
                    Self::reset_outbox(outbox);
                    self.tube.toast("warn", message);
                } else {
                    self.tube
                        .toast("bad", format!("Couldn't import: {}", err.message));
                }
                self.fetch();
            }
        }
        let _ = self.committing.try_set(false);
    }

    fn discard(self) {
        if self.discarding.get_untracked() {
            return;
        }
        self.discarding.set(true);
        Self::reset_outbox(&self.outbox.get_value());
        spawn_local(async move {
            let result = api_delete::<serde_json::Value>(API).await;
            let _ = self.discarding.try_set(false);
            let _ = self.confirm_discard.try_set(false);
            match result {
                Ok(_) => {
                    self.tube.toast("ok", "Import discarded");
                    if let Some(seq) = self.seq.try_get_value() {
                        self.seq.set_value(seq.wrapping_add(1));
                        self.review.set(None);
                    }
                }
                Err(err) => {
                    self.tube
                        .toast("bad", format!("Couldn't discard: {}", err.message));
                    self.fetch();
                }
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Page
// ---------------------------------------------------------------------------

/// Which sections are open and how far each has rendered. Held by the page so refetches and
/// regrouping never close or rewind them.
#[derive(Clone, Copy)]
struct Sections {
    expanded: RwSignal<[bool; SECTION_COUNT]>,
    limits: RwSignal<[usize; SECTION_COUNT]>,
    query: RwSignal<String>,
    summary: Memo<ReviewSummary>,
}

#[component]
pub(crate) fn ImportReviewView() -> impl IntoView {
    let tube = tube();
    let store = Store {
        app: crate::app(),
        tube,
        review: RwSignal::new(None),
        load: RwSignal::new(LoadState::Loading),
        seq: StoredValue::new(0),
        outbox: StoredValue::new_local(Rc::default()),
        committing: RwSignal::new(false),
        discarding: RwSignal::new(false),
        confirm_discard: RwSignal::new(false),
    };
    store.fetch();
    refresh_on_change(
        move || {
            tube.import_review_revision.track();
            tube.subscriptions_revision.track();
        },
        move || store.fetch(),
    );

    let search_input = RwSignal::new(String::new());
    let query = RwSignal::new(String::new());
    let search_timer = StoredValue::new_local(None::<Timeout>);
    on_cleanup(move || search_timer.set_value(None));

    let keys = Memo::new(move |_| {
        store
            .review
            .with(|r| r.as_ref().map(search_keys).unwrap_or_default())
    });
    let summary = Memo::new(move |_| {
        query.with(|q| {
            keys.with(|keys| {
                store.review.with(|r| {
                    r.as_ref()
                        .map(|r| summarize(r, keys, q))
                        .unwrap_or_default()
                })
            })
        })
    });
    let sections = Sections {
        expanded: RwSignal::new(std::array::from_fn(|i| {
            i == section_index(TubeImportKind::Other)
        })),
        limits: RwSignal::new([RENDER_PAGE_STEP; SECTION_COUNT]),
        query,
        summary,
    };
    Effect::new(move |_| {
        query.track();
        sections.limits.set([RENDER_PAGE_STEP; SECTION_COUNT]);
    });

    let state = Memo::new(move |_| {
        let has_review = store.review.with(Option::is_some);
        store.load.with(|load| match load {
            LoadState::Loading => PageState::Loading,
            LoadState::Error(_) => PageState::Error,
            LoadState::Loaded if has_review => PageState::Ready,
            LoadState::Loaded => PageState::Empty,
        })
    });
    let header = Memo::new(move |_| {
        store.review.with(|r| {
            r.as_ref()
                .map(|r| header_line(r.items.len(), r.already_subscribed))
        })
    });
    let status = Memo::new(move |_| {
        store
            .review
            .with(|r| r.as_ref().map(|r| r.status.clone()).unwrap_or_default())
    });
    let nothing_listed = Memo::new(move |_| {
        store
            .review
            .with(|r| r.as_ref().is_some_and(|r| r.items.is_empty()))
    });
    let no_matches = Memo::new(move |_| {
        !nothing_listed.get() && summary.with(|s| s.sections.iter().all(|s| s.matching.is_empty()))
    });

    let on_search = move |ev: web_sys::Event| {
        let value = event_target_value(&ev);
        search_input.set(value.clone());
        search_timer.set_value(Some(Timeout::new(SEARCH_DEBOUNCE_MS, move || {
            let _ = query.try_set(normalize_query(&value));
        })));
    };

    view! {
        <div class="mh-tube-import-page">
            <header class="af-v2-page-head">
                <div class="af-v2-page-head-copy">
                    <h1 class="af-v2-page-title">"Import subscriptions"</h1>
                    <p class="mh-tube-import-sub">{move || header.get()}</p>
                </div>
            </header>

            {move || match state.get() {
                PageState::Loading => view! { <ReviewSkeleton /> }.into_any(),
                PageState::Error => {
                    let message = match store.load.get_untracked() {
                        LoadState::Error(message) => message,
                        _ => String::new(),
                    };
                    view! {
                        <Callout tone="bad" title="Couldn't load the import" body=message>
                            <button
                                type="button"
                                class="af-v2-btn af-v2-btn--sm"
                                on:click=move |_| {
                                    store.load.set(LoadState::Loading);
                                    store.fetch();
                                }
                            >
                                <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                "Retry"
                            </button>
                        </Callout>
                    }
                        .into_any()
                }
                PageState::Empty => {
                    let href = TubeView::Settings.to_href();
                    view! {
                        <EmptyState
                            icon=IconName::ArrowUp
                            title="No import to review"
                            hint="Choose a subscriptions file in Settings to start one."
                        >
                            <a
                                class="af-v2-btn af-v2-btn--sm af-v2-btn-primary"
                                href=href.clone()
                                on:click=go(store.app, href.clone())
                            >
                                "Open Settings"
                            </a>
                        </EmptyState>
                    }
                        .into_any()
                }
                PageState::Ready => {
                    view! {
                        <CheckProgress status=status />
                        <div class="mh-tube-import-search">
                            <label class="af-sr-only" for="mh-tube-import-search-input">
                                "Search channels in this import"
                            </label>
                            <input
                                id="mh-tube-import-search-input"
                                class="af-v2-input"
                                type="search"
                                placeholder="Search by name or handle"
                                autocomplete="off"
                                prop:value=move || search_input.get()
                                on:input=on_search
                            />
                        </div>
                        <Show when=move || nothing_listed.get()>
                            <Callout
                                tone="ok"
                                title="Nothing left to import"
                                body="You're subscribed to every channel listed. Discard the import to close it."
                            />
                        </Show>
                        <Show when=move || no_matches.get()>
                            <p class="af-v2-hint" role="status">"No channels match your search."</p>
                        </Show>
                        {SECTION_ORDER
                            .into_iter()
                            .map(|kind| {
                                view! {
                                    <ReviewSection
                                        kind=kind
                                        store=store
                                        sections=sections
                                        status=status
                                    />
                                }
                            })
                            .collect_view()}
                        <ReviewFooter store=store summary=summary />
                    }
                        .into_any()
                }
            }}

            <Show when=move || store.confirm_discard.get()>
                <ConfirmDialog
                    title="Discard this import?"
                    title_id="mh-tube-import-discard-title"
                    body="The list and your ticks are removed. Channels you already imported stay subscribed."
                    confirm_label="Discard"
                    busy=store.discarding
                    on_confirm=Callback::new(move |()| store.discard())
                    on_close=Callback::new(move |()| store.confirm_discard.set(false))
                />
            </Show>
        </div>
    }
}

#[component]
fn CheckProgress(status: Memo<TubeImportReviewStatus>) -> impl IntoView {
    let running = Memo::new(move |_| status.with(|s| !check_finished(s)));
    let paused = Memo::new(move |_| status.with(|s| s.check_paused));
    let announcement = Memo::new(move |_| status.with(progress_announcement));
    view! {
        <p class="af-sr-only" role="status">{move || announcement.get()}</p>
        <Show when=move || running.get()>
            <section class="mh-tube-import-progress" aria-label="Artist check">
                <span class="mh-tube-import-progress-line">
                    {move || status.with(progress_line)}
                </span>
                <progress
                    class="mh-tube-import-bar"
                    aria-label="Channels checked"
                    max=move || status.with(|s| s.to_check.to_string())
                    value=move || status.with(|s| s.checked.to_string())
                ></progress>
                <span class="af-v2-hint">
                    {move || {
                        if paused.get() {
                            "YouTube is limiting requests. The check will continue by itself."
                        } else {
                            "McHub is looking for official artists. Other channels appear under Channels, already selected, as they are checked. A big file can take a few hours. It runs in the background, so you can close this page."
                        }
                    }}
                </span>
            </section>
        </Show>
    }
}

/// The fields a row renders. Keying rows on them keeps focus and the DOM across refetches.
#[derive(Clone, PartialEq, Eq, Hash)]
struct RowData {
    channel_id: String,
    name: String,
    handle: Option<String>,
}

#[component]
fn ReviewSection(
    kind: TubeImportKind,
    store: Store,
    sections: Sections,
    status: Memo<TubeImportReviewStatus>,
) -> impl IntoView {
    let index = section_index(kind);
    let Sections {
        expanded,
        limits,
        query,
        summary,
    } = sections;
    let selectable = kind != TubeImportKind::Unavailable;

    let counts = Memo::new(move |_| {
        summary.with(|s| {
            let s = &s.sections[index];
            (s.total, s.selected, s.matching.len(), s.matching_selected)
        })
    });
    let searching = Memo::new(move |_| query.with(|q| !q.is_empty()));
    let shown = Memo::new(move |_| {
        let (total, _, matching, _) = counts.get();
        total > 0 && (!searching.get() || matching > 0)
    });
    let open = Memo::new(move |_| searching.get() || expanded.with(|e| e[index]));
    let tri = Memo::new(move |_| {
        let (total, selected, matching, matching_selected) = counts.get();
        if searching.get() {
            TriState::of(matching_selected, matching)
        } else {
            TriState::of(selected, total)
        }
    });
    let finished = Memo::new(move |_| status.with(check_finished));
    let title = move || section_title(kind, finished.get());

    let visible = Memo::new(move |_| {
        if !open.get() {
            return Vec::new();
        }
        let limit = limits.with(|l| l[index]);
        summary.with(|s| {
            store.review.with(|r| {
                let Some(r) = r else {
                    return Vec::new();
                };
                s.sections[index]
                    .matching
                    .iter()
                    .take(limit)
                    .filter_map(|&i| r.items.get(i))
                    .map(|item| RowData {
                        channel_id: item.channel_id.clone(),
                        name: item.name.clone(),
                        handle: item.handle.clone(),
                    })
                    .collect::<Vec<_>>()
            })
        })
    });
    let remaining = Memo::new(move |_| counts.get().2.saturating_sub(visible.with(Vec::len)));

    let toggle_group = move |_| {
        let selection = store.review.with_untracked(|r| {
            r.as_ref().and_then(|r| {
                summary.with_untracked(|s| group_toggle(r, s, kind, searching.get_untracked()))
            })
        });
        if let Some(selection) = selection {
            store.select(selection);
        }
    };

    let title_id = format!("mh-tube-import-title-{index}");
    let list_id = format!("mh-tube-import-list-{index}");
    let controls = list_id.clone();

    view! {
        <Show when=move || shown.get()>
            <section class="mh-tube-import-section" aria-labelledby=title_id.clone()>
                <div class="mh-tube-import-section-head">
                    {if selectable {
                        view! {
                            <label class="mh-tube-import-check">
                                <input
                                    type="checkbox"
                                    class="mh-tube-subs-check"
                                    aria-label=move || {
                                        if searching.get() {
                                            format!(
                                                "Select the {} matching in {}",
                                                format_thousands(counts.get().2),
                                                title()
                                            )
                                        } else {
                                            format!("Select all in {}", title())
                                        }
                                    }
                                    prop:checked=move || tri.get() == TriState::All
                                    prop:indeterminate=move || tri.get() == TriState::Some
                                    disabled=move || store.committing.get()
                                    on:change=toggle_group
                                />
                            </label>
                        }
                            .into_any()
                    } else {
                        view! { <span class="mh-tube-import-check"></span> }.into_any()
                    }}
                    <div class="mh-tube-import-section-copy">
                        <h2 id=title_id.clone() class="mh-tube-import-section-title">
                            {title}
                        </h2>
                        <span class="mh-tube-import-count">
                            {move || {
                                let (total, selected, matching, _) = counts.get();
                                if !selectable {
                                    format_thousands(total)
                                } else if searching.get() {
                                    format!(
                                        "{} of {} selected · checkbox applies to the {} matching",
                                        format_thousands(selected),
                                        format_thousands(total),
                                        format_thousands(matching)
                                    )
                                } else {
                                    format!(
                                        "{} of {} selected",
                                        format_thousands(selected),
                                        format_thousands(total)
                                    )
                                }
                            }}
                        </span>
                        <span class="af-v2-hint">
                            {move || section_description(kind, finished.get())}
                        </span>
                    </div>
                    <button
                        type="button"
                        class="af-v2-btn af-v2-btn--sm"
                        data-variant="ghost"
                        aria-expanded=move || open.get().to_string()
                        aria-controls=controls.clone()
                        aria-label=move || {
                            format!("{} {}", if open.get() { "Hide" } else { "Show" }, title())
                        }
                        disabled=move || searching.get()
                        on:click=move |_| expanded.update(|e| e[index] = !e[index])
                    >
                        {move || if open.get() { "Hide" } else { "Show" }}
                    </button>
                </div>
                <div id=list_id.clone()>
                    <Show when=move || open.get()>
                        <ul class="mh-tube-import-list">
                            <For
                                each=move || visible.get()
                                key=|row| row.clone()
                                children=move |row| {
                                    view! {
                                        <ReviewRow
                                            row=row
                                            store=store
                                            summary=summary
                                            selectable=selectable
                                        />
                                    }
                                }
                            />
                        </ul>
                        <Show when=move || remaining.get().gt(&0)>
                            <div class="mh-tube-import-more">
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm"
                                    on:click=move |_| {
                                        limits.update(|l| l[index] += RENDER_PAGE_STEP)
                                    }
                                >
                                    {move || {
                                        format!("Show more ({})", format_thousands(remaining.get()))
                                    }}
                                </button>
                            </div>
                        </Show>
                    </Show>
                </div>
            </section>
        </Show>
    }
}

#[component]
fn ReviewRow(
    row: RowData,
    store: Store,
    summary: Memo<ReviewSummary>,
    selectable: bool,
) -> impl IntoView {
    let RowData {
        channel_id,
        name,
        handle,
    } = row;
    let handle = handle.filter(|h| !h.trim().is_empty());
    let label = [Some(name.as_str()), handle.as_deref()]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or(&channel_id)
        .to_string();
    let second = handle.filter(|h| *h != label);
    let href = format!("https://www.youtube.com/channel/{channel_id}");

    let checked_id = channel_id.clone();
    let checked = Memo::new(move |_| summary.with(|s| s.selected_ids.contains(&checked_id)));
    let toggle = move |_| {
        store.select(TubeImportSelection::Channels {
            channel_ids: vec![channel_id.clone()],
            selected: !checked.get_untracked(),
        });
    };

    view! {
        <li class="mh-tube-import-row">
            <label class="mh-tube-import-row-pick">
                <span class="mh-tube-import-check">
                    <input
                        type="checkbox"
                        class="mh-tube-subs-check"
                        prop:checked=move || checked.get()
                        disabled=move || !selectable || store.committing.get()
                        on:change=toggle
                    />
                </span>
                <span class="mh-tube-import-row-copy">
                    <span class="mh-tube-import-name">{label.clone()}</span>
                    {second.map(|h| view! { <span class="mh-tube-import-handle">{h}</span> })}
                </span>
            </label>
            <a
                class="af-v2-btn af-v2-btn--sm"
                data-variant="ghost"
                href=href
                target="_blank"
                rel="noopener noreferrer"
                aria-label=format!("Open {label} on YouTube (new tab)")
            >
                "YouTube"
            </a>
        </li>
    }
}

#[component]
fn ReviewFooter(store: Store, summary: Memo<ReviewSummary>) -> impl IntoView {
    let slots = Memo::new(move |_| {
        let selected = summary.with(|s| s.selected_ids.len());
        store.review.with(|r| {
            r.as_ref()
                .map(|r| Slots::new(selected, r.subscribed_total, r.limit))
                .unwrap_or_else(|| Slots::new(0, 0, 0))
        })
    });
    view! {
        <div class="mh-tube-import-footer">
            <Show when=move || slots.get().over.gt(&0)>
                <p class="mh-tube-import-warning" role="alert">
                    {move || slots.get().warning()}
                </p>
            </Show>
            <div class="mh-tube-import-footer-row">
                <span class="mh-tube-import-slots">{move || slots.get().summary()}</span>
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm"
                    disabled=move || store.committing.get()
                    on:click=move |_| store.confirm_discard.set(true)
                >
                    "Discard"
                </button>
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm af-v2-btn-primary"
                    disabled=move || store.committing.get() || !slots.get().can_import()
                    on:click=move |_| store.import_selected()
                >
                    {move || {
                        if store.committing.get() {
                            "Importing…".to_string()
                        } else {
                            slots.get().button_label()
                        }
                    }}
                </button>
            </div>
        </div>
    }
}

#[component]
fn ReviewSkeleton() -> impl IntoView {
    view! {
        <div class="mh-tube-import-skel" aria-busy="true" aria-label="Loading the import">
            {(0..SKELETON_ROW_COUNT)
                .map(|_| view! { <span class="af-v2-skeleton mh-tube-import-skel-row"></span> })
                .collect_view()}
        </div>
    }
}
