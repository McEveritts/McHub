//! Discover shelves, paginated section browsing, and search results for Native Requests.

use std::collections::HashSet;

use leptos::prelude::*;
use mchub_models::{
    requests_paths, DiscoverSection, RequestMediaKind, RequestableTitle, RequestsDiscoverHome,
    RequestsPagedTitles,
};
use wasm_bindgen_futures::spawn_local;

use crate::api::{encode_uri_component, get_json_cancellable, RequestCanceler};
use crate::components::{Callout, EmptyState};
use crate::icons::{Icon, IconName};

use super::cards::{RequestPosterCard, ShelfSkeleton};
use super::{is_seerr_reconnect_err, scroll_rail_by};

fn dedup_titles(items: Vec<RequestableTitle>) -> Vec<RequestableTitle> {
    let mut seen = HashSet::with_capacity(items.len());
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if seen.insert((item.media_type, item.tmdb_id)) {
            out.push(item);
        }
    }
    out
}

fn append_unique_titles(target: &mut Vec<RequestableTitle>, incoming: Vec<RequestableTitle>) {
    let mut seen: HashSet<(RequestMediaKind, u64)> =
        target.iter().map(|t| (t.media_type, t.tmdb_id)).collect();
    for item in incoming {
        if seen.insert((item.media_type, item.tmdb_id)) {
            target.push(item);
        }
    }
}

/// Curated horizontal shelf with left/right scroll buttons and a "See all" action.
#[component]
fn DiscoverShelf(
    section: DiscoverSection,
    rail_id: &'static str,
    items: Vec<RequestableTitle>,
) -> impl IntoView {
    let ctx = crate::app();
    let title = section.title();
    let browse_path = format!("/requests/browse/{}", section.as_str());
    let prev_aria = format!("Scroll {title} left");
    let next_aria = format!("Scroll {title} right");
    let deduped = dedup_titles(items);
    // As on Home: arrows only exist while the rail overflows, and the direction
    // with nothing left to reveal is disabled.
    let can_prev = RwSignal::new(false);
    let can_next = RwSignal::new(false);
    crate::pages::home::watch_rail_overflow(rail_id, can_prev, can_next);

    view! {
        <section class="mh-req-section">
            <div class="mh-req-shelf-head">
                <h2 class="mh-req-shelf-title">{title}</h2>
                <div class="mh-req-shelf-actions">
                    <Show when=move || can_prev.get() || can_next.get()>
                        <div class="mh-rail-nav">
                            <button
                                type="button"
                                class="af-v2-icon-btn af-v2-icon-btn--sm mh-rail-btn"
                                data-variant="ghost"
                                aria-label=prev_aria.clone()
                                disabled=move || !can_prev.get()
                                on:click=move |_| scroll_rail_by(rail_id, -1.0)
                            >
                                <Icon name=IconName::ChevronLeft class="af-icon--sm" />
                            </button>
                            <button
                                type="button"
                                class="af-v2-icon-btn af-v2-icon-btn--sm mh-rail-btn"
                                data-variant="ghost"
                                aria-label=next_aria.clone()
                                disabled=move || !can_next.get()
                                on:click=move |_| scroll_rail_by(rail_id, 1.0)
                            >
                                <Icon name=IconName::ChevronRight class="af-icon--sm" />
                            </button>
                        </div>
                    </Show>
                    <button
                        type="button"
                        class="af-v2-btn af-v2-btn--sm"
                        data-variant="ghost"
                        on:click=move |_| ctx.navigate(&browse_path)
                    >
                        <span>"See all"</span>
                        <Icon name=IconName::ChevronRight class="af-icon--sm" />
                    </button>
                </div>
            </div>
            <div id=rail_id class="mh-req-rail">
                {deduped
                    .into_iter()
                    .map(|item| view! { <RequestPosterCard title=item /> })
                    .collect_view()}
            </div>
        </section>
    }
}

/// Home view showing all 5 curated horizontal Discover shelves.
#[component]
pub fn DiscoverHomeView(
    refresh_nonce: RwSignal<u64>,
    on_reconnect_needed: Callback<()>,
) -> impl IntoView {
    let data = RwSignal::new(None::<RequestsDiscoverHome>);
    let loading = RwSignal::new(true);
    let error = RwSignal::new(None::<String>);
    let canceler = StoredValue::new_local(RequestCanceler::new());

    on_cleanup(move || {
        let _ = canceler.try_with_value(RequestCanceler::abort);
    });

    let load_discover = move || {
        let has_existing = data.try_with_untracked(Option::is_some).unwrap_or(false);
        if !has_existing {
            let _ = loading.try_set(true);
        }
        let _ = error.try_set(None);
        let Some(c) = canceler.try_get_value() else {
            return;
        };
        spawn_local(async move {
            let Some(res) =
                get_json_cancellable::<RequestsDiscoverHome>(requests_paths::discover_home(), &c)
                    .await
            else {
                return;
            };
            let _ = loading.try_set(false);
            match res {
                Ok(home) => {
                    let _ = data.try_set(Some(home));
                }
                Err(err) => {
                    if is_seerr_reconnect_err(&err) {
                        let _ = on_reconnect_needed.try_run(());
                    } else {
                        let _ = error.try_set(Some(err.message));
                    }
                }
            }
        });
    };

    Effect::new(move |_| {
        let _nonce = refresh_nonce.get();
        load_discover();
    });

    view! {
        {move || {
            if loading.get() && data.with(Option::is_none) {
                return view! {
                    <section class="mh-req-section">
                        <div class="mh-req-shelf-head">
                            <h2 class="mh-req-shelf-title">"Trending now"</h2>
                        </div>
                        <ShelfSkeleton count=6 />
                    </section>
                    <section class="mh-req-section">
                        <div class="mh-req-shelf-head">
                            <h2 class="mh-req-shelf-title">"Popular movies"</h2>
                        </div>
                        <ShelfSkeleton count=6 />
                    </section>
                    <section class="mh-req-section">
                        <div class="mh-req-shelf-head">
                            <h2 class="mh-req-shelf-title">"Popular TV shows"</h2>
                        </div>
                        <ShelfSkeleton count=6 />
                    </section>
                }
                .into_any();
            }

            if let Some(err_msg) = error.get() {
                if data.with(Option::is_none) {
                    return view! {
                        <div class="mh-req-state">
                            <Callout
                                tone="warn"
                                title="Couldn't load Discover"
                                body=err_msg
                            >
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm"
                                    on:click=move |_| load_discover()
                                >
                                    <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                    <span>"Try again"</span>
                                </button>
                            </Callout>
                        </div>
                    }
                    .into_any();
                }
            }

            let Some(home) = data.get() else {
                return ().into_any();
            };

            let shelves: Vec<(DiscoverSection, &'static str, Vec<RequestableTitle>)> = vec![
                (DiscoverSection::Trending, "mh-req-rail-trending", home.trending),
                (
                    DiscoverSection::PopularMovies,
                    "mh-req-rail-popular-movies",
                    home.popular_movies,
                ),
                (
                    DiscoverSection::PopularTv,
                    "mh-req-rail-popular-tv",
                    home.popular_tv,
                ),
                (
                    DiscoverSection::UpcomingMovies,
                    "mh-req-rail-upcoming-movies",
                    home.upcoming_movies,
                ),
                (
                    DiscoverSection::UpcomingTv,
                    "mh-req-rail-upcoming-tv",
                    home.upcoming_tv,
                ),
            ]
            .into_iter()
            .filter(|(_, _, items)| !items.is_empty())
            .collect();

            if shelves.is_empty() {
                return view! {
                    <EmptyState
                        icon=IconName::Compass
                        title="Nothing to discover yet"
                        hint="Use the search bar above to find a specific movie or TV show."
                    />
                }
                .into_any();
            }

            view! {
                {error.get().map(|err_msg| view! {
                    <Callout tone="warn" title="Couldn't refresh Discover" body=err_msg />
                })}
                {shelves
                    .into_iter()
                    .map(|(section, rail_id, items)| {
                        view! { <DiscoverShelf section=section rail_id=rail_id items=items /> }
                    })
                    .collect_view()}
            }
            .into_any()
        }}
    }
}

/// Paginated poster grid for a single Discover section (`/requests/browse/{section}`).
#[component]
pub fn BrowseSectionView(
    section: Signal<DiscoverSection>,
    refresh_nonce: RwSignal<u64>,
    on_reconnect_needed: Callback<()>,
) -> impl IntoView {
    let ctx = crate::app();
    let items = RwSignal::new(Vec::<RequestableTitle>::new());
    let page = RwSignal::new(1u32);
    let total_pages = RwSignal::new(1u32);
    let total_results = RwSignal::new(0u64);
    let loading = RwSignal::new(true);
    let loading_more = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let canceler = StoredValue::new_local(RequestCanceler::new());

    on_cleanup(move || {
        let _ = canceler.try_with_value(RequestCanceler::abort);
    });

    let fetch_page = move |sec: DiscoverSection, target_page: u32, append: bool| {
        if append {
            let _ = loading_more.try_set(true);
        } else {
            let _ = loading_more.try_set(false);
            if items.try_with_untracked(Vec::is_empty).unwrap_or(true) {
                let _ = loading.try_set(true);
            }
        }
        let _ = error.try_set(None);
        let Some(c) = canceler.try_get_value() else {
            return;
        };
        let url = requests_paths::discover_section(sec, target_page);
        spawn_local(async move {
            let Some(res) = get_json_cancellable::<RequestsPagedTitles>(&url, &c).await else {
                return;
            };
            let _ = loading.try_set(false);
            let _ = loading_more.try_set(false);
            match res {
                Ok(paged) => {
                    let _ = page.try_set(paged.page.max(1));
                    let _ = total_pages.try_set(paged.total_pages.max(1));
                    let _ = total_results.try_set(paged.total_results);
                    if append {
                        let _ = items.try_update(|list| append_unique_titles(list, paged.results));
                    } else {
                        let _ = items.try_set(dedup_titles(paged.results));
                    }
                }
                Err(err) => {
                    if is_seerr_reconnect_err(&err) {
                        let _ = on_reconnect_needed.try_run(());
                    } else {
                        let _ = error.try_set(Some(err.message));
                    }
                }
            }
        });
    };

    let refresh_pages = move |sec: DiscoverSection, max_page: u32| {
        let target_pages = max_page.clamp(1, 10);
        if target_pages <= 1 {
            fetch_page(sec, 1, false);
            return;
        }
        let _ = loading_more.try_set(false);
        if items.try_with_untracked(Vec::is_empty).unwrap_or(true) {
            let _ = loading.try_set(true);
        }
        let _ = error.try_set(None);
        let Some(c) = canceler.try_get_value() else {
            return;
        };
        spawn_local(async move {
            let mut acc: Vec<RequestableTitle> = Vec::new();
            let mut final_page = 1u32;
            let mut final_total_pages = 1u32;
            let mut final_total_results = 0u64;
            for p in 1..=target_pages {
                let url = requests_paths::discover_section(sec, p);
                let Some(res) = get_json_cancellable::<RequestsPagedTitles>(&url, &c).await else {
                    return;
                };
                match res {
                    Ok(paged) => {
                        final_page = paged.page.max(1);
                        final_total_pages = paged.total_pages.max(1);
                        final_total_results = paged.total_results;
                        let empty_page = paged.results.is_empty();
                        append_unique_titles(&mut acc, paged.results);
                        if empty_page || final_page >= final_total_pages {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = loading.try_set(false);
                        if is_seerr_reconnect_err(&err) {
                            let _ = on_reconnect_needed.try_run(());
                        } else {
                            let _ = error.try_set(Some(err.message));
                        }
                        return;
                    }
                }
            }
            let _ = loading.try_set(false);
            let _ = page.try_set(final_page);
            let _ = total_pages.try_set(final_total_pages);
            let _ = total_results.try_set(final_total_results);
            let _ = items.try_set(acc);
        });
    };

    let last_section = RwSignal::new(None::<DiscoverSection>);
    Effect::new(move |_| {
        let sec = section.get();
        let _nonce = refresh_nonce.get();
        let changed = last_section.get_untracked() != Some(sec);
        last_section.set(Some(sec));
        if changed {
            items.set(Vec::new());
            page.set(1);
            total_pages.set(1);
            total_results.set(0);
            fetch_page(sec, 1, false);
        } else {
            refresh_pages(sec, page.get_untracked());
        }
    });

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum BrowseState {
        Skeleton,
        Failed,
        Empty,
        Rows,
    }

    let view_state = Memo::new(move |_| {
        let empty = items.with(Vec::is_empty);
        if loading.get() && empty {
            BrowseState::Skeleton
        } else if error.with(Option::is_some) && empty {
            BrowseState::Failed
        } else if empty {
            BrowseState::Empty
        } else {
            BrowseState::Rows
        }
    });

    let has_more = move || page.get() < total_pages.get();

    view! {
        <section class="mh-req-section">
            <div class="mh-req-back-row">
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm"
                    data-variant="ghost"
                    on:click=move |_| ctx.navigate("/requests")
                >
                    <Icon name=IconName::ArrowLeft class="af-icon--sm" />
                    <span>"Back to Discover"</span>
                </button>
            </div>

            <div class="mh-req-shelf-head">
                <h2 class="mh-req-shelf-title">
                    {move || section.get().title()}
                    {move || {
                        let total = total_results.get();
                        (total > 0).then(|| view! {
                            <span class="af-v2-section-count">{total}</span>
                        })
                    }}
                </h2>
            </div>

            {move || match view_state.get() {
                BrowseState::Skeleton => view! { <ShelfSkeleton count=12 grid=true /> }.into_any(),
                BrowseState::Failed => {
                    let err_msg = error.get().unwrap_or_default();
                    view! {
                        <div class="mh-req-state">
                            <Callout
                                tone="warn"
                                title="Couldn't load titles"
                                body=err_msg
                            >
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm"
                                    on:click=move |_| fetch_page(section.get_untracked(), 1, false)
                                >
                                    <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                    <span>"Try again"</span>
                                </button>
                            </Callout>
                        </div>
                    }
                    .into_any()
                }
                BrowseState::Empty => view! {
                    <EmptyState
                        icon=IconName::Film
                        title="No titles found"
                        hint="Check back soon or try another Discover shelf."
                    />
                }
                .into_any(),
                BrowseState::Rows => view! {
                    {move || {
                        error.get().map(|err_msg| view! {
                            <Callout tone="warn" title="Couldn't load more titles" body=err_msg />
                        })
                    }}
                    <div class="mh-req-grid">
                        <For
                            each=move || items.get()
                            key=|item| {
                                (
                                    item.media_type,
                                    item.tmdb_id,
                                    item.availability,
                                    item.availability_4k,
                                )
                            }
                            children=move |item| view! { <RequestPosterCard title=item /> }
                        />
                    </div>
                    <Show when=has_more>
                        <div class="mh-req-load-more">
                            <button
                                type="button"
                                class="af-v2-btn"
                                disabled=move || loading_more.get()
                                on:click=move |_| {
                                    let next = page.get_untracked().saturating_add(1);
                                    fetch_page(section.get_untracked(), next, true);
                                }
                            >
                                {move || if loading_more.get() { "Loading more…" } else { "Load more" }}
                            </button>
                        </div>
                    </Show>
                }
                .into_any(),
            }}
        </section>
    }
}

/// Paginated search view (`/requests/search?q=...`) with All / Movies / TV filter chips.
#[component]
pub fn SearchResultsView(
    query: Signal<String>,
    refresh_nonce: RwSignal<u64>,
    on_reconnect_needed: Callback<()>,
) -> impl IntoView {
    let items = RwSignal::new(Vec::<RequestableTitle>::new());
    let page = RwSignal::new(1u32);
    let total_pages = RwSignal::new(1u32);
    let total_results = RwSignal::new(0u64);
    let loading = RwSignal::new(false);
    let loading_more = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let kind_filter = RwSignal::new(None::<RequestMediaKind>);
    let canceler = StoredValue::new_local(RequestCanceler::new());

    on_cleanup(move || {
        let _ = canceler.try_with_value(RequestCanceler::abort);
    });

    let fetch_search = move |q: String, target_page: u32, append: bool| {
        let trimmed = q.trim().to_string();
        if trimmed.is_empty() {
            let _ = canceler.try_with_value(RequestCanceler::abort);
            let _ = items.try_set(Vec::new());
            let _ = page.try_set(1);
            let _ = total_pages.try_set(1);
            let _ = total_results.try_set(0);
            let _ = loading.try_set(false);
            let _ = loading_more.try_set(false);
            let _ = error.try_set(None);
            return;
        }
        if append {
            let _ = loading_more.try_set(true);
        } else {
            let _ = loading_more.try_set(false);
            if items.try_with_untracked(Vec::is_empty).unwrap_or(true) {
                let _ = loading.try_set(true);
            }
        }
        let _ = error.try_set(None);
        let Some(c) = canceler.try_get_value() else {
            return;
        };
        let encoded = encode_uri_component(&trimmed);
        let url = requests_paths::search(&encoded, target_page);
        spawn_local(async move {
            let Some(res) = get_json_cancellable::<RequestsPagedTitles>(&url, &c).await else {
                return;
            };
            let _ = loading.try_set(false);
            let _ = loading_more.try_set(false);
            match res {
                Ok(paged) => {
                    let _ = page.try_set(paged.page.max(1));
                    let _ = total_pages.try_set(paged.total_pages.max(1));
                    let _ = total_results.try_set(paged.total_results);
                    if append {
                        let _ = items.try_update(|list| append_unique_titles(list, paged.results));
                    } else {
                        let _ = items.try_set(dedup_titles(paged.results));
                    }
                }
                Err(err) => {
                    if is_seerr_reconnect_err(&err) {
                        let _ = on_reconnect_needed.try_run(());
                    } else {
                        let _ = error.try_set(Some(err.message));
                    }
                }
            }
        });
    };

    let refresh_search_pages = move |q: String, max_page: u32| {
        let trimmed = q.trim().to_string();
        let target_pages = max_page.clamp(1, 10);
        if trimmed.is_empty() || target_pages <= 1 {
            fetch_search(q, 1, false);
            return;
        }
        let _ = loading_more.try_set(false);
        if items.try_with_untracked(Vec::is_empty).unwrap_or(true) {
            let _ = loading.try_set(true);
        }
        let _ = error.try_set(None);
        let Some(c) = canceler.try_get_value() else {
            return;
        };
        let encoded = encode_uri_component(&trimmed);
        spawn_local(async move {
            let mut acc: Vec<RequestableTitle> = Vec::new();
            let mut final_page = 1u32;
            let mut final_total_pages = 1u32;
            let mut final_total_results = 0u64;
            for p in 1..=target_pages {
                let url = requests_paths::search(&encoded, p);
                let Some(res) = get_json_cancellable::<RequestsPagedTitles>(&url, &c).await else {
                    return;
                };
                match res {
                    Ok(paged) => {
                        final_page = paged.page.max(1);
                        final_total_pages = paged.total_pages.max(1);
                        final_total_results = paged.total_results;
                        let empty_page = paged.results.is_empty();
                        append_unique_titles(&mut acc, paged.results);
                        if empty_page || final_page >= final_total_pages {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = loading.try_set(false);
                        if is_seerr_reconnect_err(&err) {
                            let _ = on_reconnect_needed.try_run(());
                        } else {
                            let _ = error.try_set(Some(err.message));
                        }
                        return;
                    }
                }
            }
            let _ = loading.try_set(false);
            let _ = page.try_set(final_page);
            let _ = total_pages.try_set(final_total_pages);
            let _ = total_results.try_set(final_total_results);
            let _ = items.try_set(acc);
        });
    };

    let last_query = RwSignal::new(None::<String>);
    Effect::new(move |_| {
        let q = query.get();
        let _nonce = refresh_nonce.get();
        let trimmed = q.trim().to_string();
        let changed = last_query.get_untracked().as_deref() != Some(trimmed.as_str());
        last_query.set(Some(trimmed));
        if changed {
            items.set(Vec::new());
            page.set(1);
            total_pages.set(1);
            total_results.set(0);
            fetch_search(q, 1, false);
        } else {
            refresh_search_pages(q, page.get_untracked());
        }
    });

    let filtered_items = Memo::new(move |_| {
        let filter = kind_filter.get();
        items.with(|list| match filter {
            None => list.clone(),
            Some(kind) => list
                .iter()
                .filter(|t| t.media_type == kind)
                .cloned()
                .collect(),
        })
    });

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum SearchState {
        Prompt,
        Skeleton,
        Failed,
        EmptyFiltered,
        Empty,
        Rows,
    }

    let search_state = Memo::new(move |_| {
        if query.with(|q| q.trim().is_empty()) {
            return SearchState::Prompt;
        }
        let all_empty = items.with(Vec::is_empty);
        if loading.get() && all_empty {
            SearchState::Skeleton
        } else if error.with(Option::is_some) && all_empty {
            SearchState::Failed
        } else if filtered_items.with(Vec::is_empty) {
            if kind_filter.get().is_some() && !all_empty {
                SearchState::EmptyFiltered
            } else {
                SearchState::Empty
            }
        } else {
            SearchState::Rows
        }
    });

    let has_more = move || page.get() < total_pages.get();
    let has_query = move || query.with(|q| !q.trim().is_empty());
    let filter_choices: [(Option<RequestMediaKind>, &'static str); 3] = [
        (None, "All"),
        (Some(RequestMediaKind::Movie), "Movies"),
        (Some(RequestMediaKind::Tv), "TV"),
    ];

    view! {
        <section class="mh-req-section">
            <Show when=has_query>
                <div class="mh-req-shelf-head">
                    <h2 class="mh-req-shelf-title">
                        {move || format!("Results for “{}”", query.get().trim())}
                        {move || {
                            if loading.get() {
                                return None;
                            }
                            let filtered = kind_filter.get().is_some();
                            let count = if filtered {
                                filtered_items.with(Vec::len) as u64
                            } else {
                                total_results.get()
                            };
                            (count > 0 || (filtered && total_results.get() > 0)).then(|| view! {
                                <span class="af-v2-section-count">{count}</span>
                            })
                        }}
                    </h2>
                    <div class="mh-req-filters">
                        <div class="af-v2-seg" role="group" aria-label="Filter search results by type">
                            {filter_choices
                                .into_iter()
                                .map(|(choice, label)| {
                                    view! {
                                        <button
                                            type="button"
                                            class=move || {
                                                if kind_filter.get() == choice {
                                                    "af-v2-seg-btn af-v2-seg-btn--active"
                                                } else {
                                                    "af-v2-seg-btn"
                                                }
                                            }
                                            aria-pressed=move || (kind_filter.get() == choice).to_string()
                                            on:click=move |_| kind_filter.set(choice)
                                        >
                                            {label}
                                        </button>
                                    }
                                })
                                .collect_view()}
                        </div>
                    </div>
                </div>
            </Show>

            {move || match search_state.get() {
                SearchState::Prompt => view! {
                    <EmptyState
                        icon=IconName::Search
                        title="Search movies & TV shows"
                        hint="Type a title in the search box above to find movies and series to request."
                    />
                }
                .into_any(),
                SearchState::Skeleton => view! { <ShelfSkeleton count=12 grid=true /> }.into_any(),
                SearchState::Failed => {
                    let err_msg = error.get().unwrap_or_default();
                    view! {
                        <div class="mh-req-state">
                            <Callout
                                tone="warn"
                                title="Couldn't search titles"
                                body=err_msg
                            >
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm"
                                    on:click=move |_| {
                                        fetch_search(query.get_untracked(), 1, false)
                                    }
                                >
                                    <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                    <span>"Try again"</span>
                                </button>
                            </Callout>
                        </div>
                    }
                    .into_any()
                }
                SearchState::EmptyFiltered => view! {
                    <EmptyState
                        icon=IconName::Filter
                        title="No matching titles in this filter"
                        hint="Try switching back to All to see every match."
                    >
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--sm"
                            on:click=move |_| kind_filter.set(None)
                        >
                            "Show all results"
                        </button>
                    </EmptyState>
                }
                .into_any(),
                SearchState::Empty => view! {
                    <EmptyState
                        icon=IconName::Search
                        title="No titles found"
                        hint="Check the spelling or try a different title."
                    />
                }
                .into_any(),
                SearchState::Rows => view! {
                    {move || {
                        error.get().map(|err_msg| view! {
                            <Callout tone="warn" title="Couldn't load more results" body=err_msg />
                        })
                    }}
                    <div class="mh-req-grid">
                        <For
                            each=move || filtered_items.get()
                            key=|item| {
                                (
                                    item.media_type,
                                    item.tmdb_id,
                                    item.availability,
                                    item.availability_4k,
                                )
                            }
                            children=move |item| view! { <RequestPosterCard title=item /> }
                        />
                    </div>
                    <Show when=has_more>
                        <div class="mh-req-load-more">
                            <button
                                type="button"
                                class="af-v2-btn"
                                disabled=move || loading_more.get()
                                on:click=move |_| {
                                    let next = page.get_untracked().saturating_add(1);
                                    fetch_search(query.get_untracked(), next, true);
                                }
                            >
                                {move || if loading_more.get() { "Loading more…" } else { "Load more" }}
                            </button>
                        </div>
                    </Show>
                }
                .into_any(),
            }}
        </section>
    }
}
