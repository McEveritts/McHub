//! Library Browse view (`/library/{movies,shows,collections,favorites}`).

use std::collections::HashSet;

use leptos::prelude::*;
use mchub_models::{
    library_paths, LibraryFilter, LibraryGenre, LibraryGenresResponse, LibraryItem,
    LibraryItemsResponse, LibraryKind, LibraryOrder, LibrarySort, LibraryView,
    LibraryViewsResponse, DEFAULT_LIBRARY_PAGE_LIMIT,
};
use wasm_bindgen_futures::spawn_local;

use super::cards::{LibraryGridSkeleton, LibraryPosterCard};
use super::{
    collection_type_for_kind, count_noun, friendly_household_error, is_plain_primary_click,
    load_saved_density, save_density, BrowseQuery, LibraryDensity,
};
use crate::api::{get_json_cancellable, RequestCanceler};
use crate::components::{Callout, EmptyState};
use crate::icons::{Icon, IconName};

fn tab_icon(kind: LibraryKind) -> IconName {
    match kind {
        LibraryKind::Movies => IconName::Film,
        LibraryKind::Shows => IconName::Tv,
        LibraryKind::Collections => IconName::LayoutGrid,
        LibraryKind::Favorites => IconName::Heart,
    }
}

#[component]
pub fn LibraryBrowseView(kind: Signal<LibraryKind>, query: Signal<BrowseQuery>) -> impl IntoView {
    let ctx = crate::app();

    let density = RwSignal::new(load_saved_density());
    let views = RwSignal::new(Vec::<LibraryView>::new());
    let genres = RwSignal::new(Vec::<LibraryGenre>::new());

    let items = RwSignal::new(Vec::<LibraryItem>::new());
    let total_count = RwSignal::new(0usize);
    let has_more = RwSignal::new(false);
    let next_start_index = RwSignal::new(0usize);
    let loading = RwSignal::new(true);
    let loading_more = RwSignal::new(false);
    let load_error = RwSignal::new(None::<String>);
    let more_error = RwSignal::new(None::<String>);

    // Monotonic sequence counters & cancellable fetches so stale responses never clobber fresh state.
    let views_seq = RwSignal::new(0u64);
    let genres_seq = RwSignal::new(0u64);
    let items_seq = RwSignal::new(0u64);

    let views_canceler = StoredValue::new_local(RequestCanceler::new());
    let genres_canceler = StoredValue::new_local(RequestCanceler::new());
    let items_canceler = StoredValue::new_local(RequestCanceler::new());
    let more_canceler = StoredValue::new_local(RequestCanceler::new());

    on_cleanup(move || {
        let _ = views_canceler.try_with_value(RequestCanceler::abort);
        let _ = genres_canceler.try_with_value(RequestCanceler::abort);
        let _ = items_canceler.try_with_value(RequestCanceler::abort);
        let _ = more_canceler.try_with_value(RequestCanceler::abort);
    });

    let fetch_views = move || {
        let Some(prev) = views_seq.try_get_untracked() else {
            return;
        };
        let seq = prev.wrapping_add(1);
        let _ = views_seq.try_set(seq);
        let Some(canceler) = views_canceler.try_get_value() else {
            return;
        };
        spawn_local(async move {
            let outcome =
                get_json_cancellable::<LibraryViewsResponse>(library_paths::views(), &canceler)
                    .await;
            if views_seq.try_get_untracked() != Some(seq) {
                return;
            }
            if let Some(Ok(resp)) = outcome {
                let _ = views.try_set(resp.views);
            }
        });
    };

    let fetch_genres = move |active_kind: LibraryKind, active_query: BrowseQuery| {
        let Some(prev) = genres_seq.try_get_untracked() else {
            return;
        };
        let seq = prev.wrapping_add(1);
        let _ = genres_seq.try_set(seq);
        let Some(canceler) = genres_canceler.try_get_value() else {
            return;
        };
        let url = active_query.to_genres_api_url(active_kind);
        spawn_local(async move {
            let outcome = get_json_cancellable::<LibraryGenresResponse>(&url, &canceler).await;
            if genres_seq.try_get_untracked() != Some(seq) {
                return;
            }
            match outcome {
                Some(Ok(resp)) => {
                    let _ = genres.try_set(resp.genres);
                }
                Some(Err(_)) => {
                    let _ = genres.try_set(Vec::new());
                }
                None => {}
            }
        });
    };

    let fetch_first_page = move |active_kind: LibraryKind, active_query: BrowseQuery| {
        let Some(prev) = items_seq.try_get_untracked() else {
            return;
        };
        let seq = prev.wrapping_add(1);
        let _ = items_seq.try_set(seq);
        let _ = more_canceler.try_with_value(RequestCanceler::abort);
        let _ = loading.try_set(true);
        let _ = loading_more.try_set(false);
        let _ = next_start_index.try_set(0);
        let _ = load_error.try_set(None);
        let _ = more_error.try_set(None);

        let Some(canceler) = items_canceler.try_get_value() else {
            return;
        };
        let url = active_query.to_items_api_url(active_kind, 0, DEFAULT_LIBRARY_PAGE_LIMIT);
        spawn_local(async move {
            let outcome = get_json_cancellable::<LibraryItemsResponse>(&url, &canceler).await;
            if items_seq.try_get_untracked() != Some(seq) {
                return;
            }
            match outcome {
                Some(Ok(resp)) => {
                    let page_len = resp.items.len();
                    let next_offset = resp.start_index.saturating_add(page_len.max(resp.limit));
                    let _ = total_count.try_set(resp.total_count);
                    let _ = has_more.try_set(resp.has_more && page_len > 0);
                    let _ = next_start_index.try_set(next_offset);
                    let _ = items.try_set(resp.items);
                    let _ = load_error.try_set(None);
                    let _ = loading.try_set(false);
                }
                Some(Err(err)) => {
                    let _ = load_error.try_set(Some(friendly_household_error(&err)));
                    let _ = items.try_set(Vec::new());
                    let _ = total_count.try_set(0);
                    let _ = has_more.try_set(false);
                    let _ = next_start_index.try_set(0);
                    let _ = loading.try_set(false);
                }
                None => {}
            }
        });
    };

    let fetch_more = move || {
        if loading.try_get_untracked().unwrap_or(true)
            || loading_more.try_get_untracked().unwrap_or(true)
            || !has_more.try_get_untracked().unwrap_or(false)
        {
            return;
        }
        let Some(seq) = items_seq.try_get_untracked() else {
            return;
        };
        let Some(canceler) = more_canceler.try_get_value() else {
            return;
        };
        let active_kind = kind.get_untracked();
        let active_query = query.get_untracked();
        let start_index = next_start_index
            .try_get_untracked()
            .unwrap_or_else(|| items.try_with_untracked(Vec::len).unwrap_or(0));
        let url =
            active_query.to_items_api_url(active_kind, start_index, DEFAULT_LIBRARY_PAGE_LIMIT);

        let _ = loading_more.try_set(true);
        let _ = more_error.try_set(None);

        spawn_local(async move {
            let outcome = get_json_cancellable::<LibraryItemsResponse>(&url, &canceler).await;
            if items_seq.try_get_untracked() != Some(seq) {
                return;
            }
            match outcome {
                Some(Ok(resp)) => {
                    let page_len = resp.items.len();
                    let next_offset = resp.start_index.saturating_add(page_len.max(resp.limit));
                    let _ = total_count.try_set(resp.total_count);
                    let _ = has_more.try_set(resp.has_more && page_len > 0);
                    let _ = next_start_index.try_set(next_offset);
                    let _ = items.try_update(|existing| {
                        let seen: HashSet<String> = existing.iter().map(|i| i.id.clone()).collect();
                        for item in resp.items {
                            if !seen.contains(&item.id) {
                                existing.push(item);
                            }
                        }
                    });
                    let _ = loading_more.try_set(false);
                }
                Some(Err(err)) => {
                    let _ = more_error.try_set(Some(friendly_household_error(&err)));
                    let _ = loading_more.try_set(false);
                }
                None => {
                    let _ = loading_more.try_set(false);
                }
            }
        });
    };

    // Initial views fetch.
    fetch_views();

    // Fetch genres whenever (kind, view) changes.
    let genre_scope = Memo::new(move |_| (kind.get(), query.get().view));
    Effect::new(move |_| {
        let (k, _) = genre_scope.get();
        let q = query.get_untracked();
        fetch_genres(k, q);
    });

    // Fetch first page whenever (kind, query) changes.
    let browse_key = Memo::new(move |_| (kind.get(), query.get()));
    Effect::new(move |_| {
        let (k, q) = browse_key.get();
        fetch_first_page(k, q);
    });

    // Refresh after WebSocket reconnect / lag resync.
    let initial_resync = ctx.resync_epoch.get_untracked();
    let last_resync = RwSignal::new(initial_resync);
    Effect::new(move |_| {
        let epoch = ctx.resync_epoch.get();
        if epoch == last_resync.get_untracked() {
            return;
        }
        last_resync.set(epoch);
        fetch_views();
        let k = kind.get_untracked();
        let q = query.get_untracked();
        fetch_genres(k, q.clone());
        fetch_first_page(k, q);
    });

    let matching_views = Memo::new(move |_| {
        let Some(ctype) = collection_type_for_kind(kind.get()) else {
            return Vec::<LibraryView>::new();
        };
        views.with(|all| {
            all.iter()
                .filter(|v| v.collection_type.eq_ignore_ascii_case(ctype))
                .cloned()
                .collect::<Vec<_>>()
        })
    });

    let update_query = move |mutate: Box<dyn FnOnce(&mut BrowseQuery)>| {
        let k = kind.get_untracked();
        let mut q = query.get_untracked();
        mutate(&mut q);
        ctx.replace_path(&q.to_browser_url(k));
    };

    let set_density = move |next: LibraryDensity| {
        density.set(next);
        save_density(next);
    };

    // Phones fold the sort and filter controls (and the poster-size toggle) behind a
    // Filters toggle on the result-count row. Its badge counts the settings that are
    // off their defaults; a sort and its direction count as one.
    let filters_open = RwSignal::new(false);
    let changed_filter_count = Memo::new(move |_| {
        let k = kind.get();
        query.with(|q| {
            let watch_filter_set = q.filter != LibraryFilter::All
                && !(k == LibraryKind::Favorites && q.filter == LibraryFilter::Favorites);
            usize::from(q.view.is_some())
                + usize::from(q.genre.is_some())
                + usize::from(q.sort != LibrarySort::Name || q.order != q.sort.default_order())
                + usize::from(watch_filter_set)
        })
    });

    let refresh_now = move |_| {
        if loading.try_get_untracked().unwrap_or(false) {
            return;
        }
        let k = kind.get_untracked();
        let q = query.get_untracked();
        fetch_views();
        fetch_genres(k, q.clone());
        fetch_first_page(k, q);
    };

    // The poster-size toggle sits in the page header; on phones it moves into the
    // folded sort and filter panel, so the H1 line keeps only Refresh, as on the other
    // pages. CSS shows one placement at a time.
    let density_toggle = move |placement: &'static str| {
        view! {
            <div
                class=format!("af-v2-seg mh-lib-density-seg mh-lib-density-seg--{placement}")
                role="group"
                aria-label="Poster size"
            >
                <button
                    type="button"
                    class=move || {
                        if !density.get().is_compact() {
                            "af-v2-seg-btn af-v2-seg-btn--active"
                        } else {
                            "af-v2-seg-btn"
                        }
                    }
                    aria-pressed=move || (!density.get().is_compact()).to_string()
                    on:click=move |_| set_density(LibraryDensity::Comfortable)
                >
                    "Standard"
                </button>
                <button
                    type="button"
                    class=move || {
                        if density.get().is_compact() {
                            "af-v2-seg-btn af-v2-seg-btn--active"
                        } else {
                            "af-v2-seg-btn"
                        }
                    }
                    aria-pressed=move || density.get().is_compact().to_string()
                    on:click=move |_| set_density(LibraryDensity::Compact)
                >
                    "Compact"
                </button>
            </div>
        }
    };

    view! {
        <section class="af-page mh-library-page" data-ui="v2" aria-label="Library">
            <header class="af-v2-page-head mh-lib-head">
                <div class="af-v2-page-head-copy">
                    <h1 class="af-v2-page-title">"Library"</h1>
                    <p class="af-v2-lede">
                        "Browse movies, TV shows, collections, and your favorites."
                    </p>
                </div>
                // Refresh leads the actions, as on every other page head.
                <div class="af-v2-page-actions">
                    <button
                        type="button"
                        class="af-v2-btn af-v2-page-refresh mh-lib-refresh-btn"
                        data-variant="ghost"
                        title="Refresh"
                        aria-disabled=move || loading.get().to_string()
                        on:click=refresh_now
                    >
                        <span class=move || if loading.get() { "mh-icon-spin" } else { "" }>
                            <Icon name=IconName::RefreshCw class="af-icon--sm" />
                        </span>
                        <span class="af-v2-page-refresh-label">"Refresh"</span>
                    </button>
                    {density_toggle("head")}
                </div>
            </header>

            <nav class="mh-lib-tabs" aria-label="Library categories">
                {LibraryKind::ALL
                    .into_iter()
                    .map(|tab| {
                        let href = tab.path();
                        let label = tab.label();
                        let icon = tab_icon(tab);
                        view! {
                            <a
                                href=href
                                class=move || {
                                    if kind.get() == tab {
                                        "mh-lib-tab mh-lib-tab--active"
                                    } else {
                                        "mh-lib-tab"
                                    }
                                }
                                aria-current=move || (kind.get() == tab).then_some("page")
                                on:click=move |ev| {
                                    if is_plain_primary_click(&ev) {
                                        ev.prevent_default();
                                        if kind.get_untracked() != tab
                                            || query.get_untracked().is_non_default(tab)
                                        {
                                            ctx.navigate(href);
                                        }
                                    }
                                }
                            >
                                <Icon name=icon class="af-icon--sm" />
                                <span>{label}</span>
                            </a>
                        }
                    })
                    .collect_view()}
            </nav>

            <div class="mh-lib-summary-row">
                <div class="mh-lib-summary" aria-live="polite">
                    {move || {
                        let active_kind = kind.get();
                        if loading.get() {
                            let noun = count_noun(active_kind, 2);
                            format!("Loading {noun}…")
                        } else if load_error.with(Option::is_some) {
                            String::new()
                        } else {
                            let shown = items.with(Vec::len);
                            let total = total_count.get().max(shown);
                            let noun = count_noun(active_kind, total);
                            if shown < total && shown > 0 {
                                format!("Showing {shown} of {total} {noun}")
                            } else {
                                format!("{total} {noun}")
                            }
                        }
                    }}
                </div>
                // Phone only (hidden by CSS elsewhere): opens the sort and filter panel below.
                <button
                    type="button"
                    class="af-v2-btn mh-lib-filters-btn"
                    aria-expanded=move || filters_open.get().to_string()
                    aria-controls="lib-filter-panel"
                    aria-label=move || match changed_filter_count.get() {
                        0 => "Filters".to_string(),
                        n => format!("Filters, {n} set"),
                    }
                    on:click=move |_| filters_open.update(|v| *v = !*v)
                >
                    <Icon name=IconName::SlidersHorizontal class="af-icon--sm" />
                    <span>"Filters"</span>
                    {move || {
                        let n = changed_filter_count.get();
                        (n > 0).then(|| view! { <span class="mh-issue-filters-count">{n}</span> })
                    }}
                    <Icon name=IconName::ChevronDown class="af-icon--sm mh-issue-filters-chevron" />
                </button>
            </div>

            <div
                id="lib-filter-panel"
                class=move || {
                    if filters_open.get() {
                        "af-v2-panel af-v2-panel--toolbar mh-lib-toolbar mh-lib-toolbar--open"
                    } else {
                        "af-v2-panel af-v2-panel--toolbar mh-lib-toolbar"
                    }
                }
                role="region"
                aria-label="Sort and filter library"
            >
                <div class="mh-lib-controls-row">
                    {move || {
                        let list = matching_views.get();
                        (list.len() > 1).then(|| {
                            view! {
                                <label class="mh-lib-select-wrap">
                                    <span class="af-sr-only">"Library folder"</span>
                                    <select
                                        class="af-v2-select mh-lib-select"
                                        aria-label="Library folder"
                                        prop:value=move || query.get().view.unwrap_or_default()
                                        on:change=move |ev| {
                                            let val = event_target_value(&ev);
                                            update_query(Box::new(move |q| {
                                                q.view = (!val.trim().is_empty()).then_some(val);
                                                q.genre = None;
                                            }));
                                        }
                                    >
                                        <option value="">"All folders"</option>
                                        {list
                                            .into_iter()
                                            .map(|v| {
                                                let vid = v.id.clone();
                                                view! { <option value=vid>{v.name}</option> }
                                            })
                                            .collect_view()}
                                    </select>
                                </label>
                            }
                        })
                    }}

                    {move || {
                        let genre_list = genres.get();
                        let show_genre =
                            !genre_list.is_empty() || query.with_untracked(|q| q.genre.is_some());
                        show_genre.then(|| {
                            view! {
                                <label class="mh-lib-select-wrap">
                                    <span class="af-sr-only">"Genre"</span>
                                    <select
                                        class="af-v2-select mh-lib-select"
                                        aria-label="Filter by genre"
                                        prop:value=move || query.get().genre.unwrap_or_default()
                                        on:change=move |ev| {
                                            let val = event_target_value(&ev);
                                            update_query(Box::new(move |q| {
                                                q.genre = (!val.trim().is_empty()).then_some(val);
                                            }));
                                        }
                                    >
                                        <option value="">"All genres"</option>
                                        {genre_list
                                            .into_iter()
                                            .map(|g| {
                                                let gid = g.id.clone();
                                                view! { <option value=gid>{g.name}</option> }
                                            })
                                            .collect_view()}
                                    </select>
                                </label>
                            }
                        })
                    }}

                    <div class="mh-lib-sort-group">
                        <label class="mh-lib-select-wrap">
                            <span class="af-sr-only">"Sort by"</span>
                            <select
                                class="af-v2-select mh-lib-select"
                                aria-label="Sort by"
                                prop:value=move || query.get().sort.as_str().to_string()
                                on:change=move |ev| {
                                    let val = event_target_value(&ev);
                                    if let Some(next_sort) = LibrarySort::parse(&val) {
                                        update_query(Box::new(move |q| {
                                            q.sort = next_sort;
                                            q.order = next_sort.default_order();
                                        }));
                                    }
                                }
                            >
                                {LibrarySort::ALL
                                    .into_iter()
                                    .map(|s| {
                                        view! { <option value=s.as_str()>{s.label()}</option> }
                                    })
                                    .collect_view()}
                            </select>
                        </label>
                        <button
                            type="button"
                            class="af-v2-icon-btn mh-lib-order-btn"
                            aria-label=move || match query.get().order {
                                LibraryOrder::Asc => "Sorted A to Z. Switch to Z to A.",
                                LibraryOrder::Desc => "Sorted Z to A. Switch to A to Z.",
                            }
                            title=move || match query.get().order {
                                LibraryOrder::Asc => "A to Z / oldest or lowest first",
                                LibraryOrder::Desc => "Z to A / newest or highest first",
                            }
                            on:click=move |_| {
                                update_query(Box::new(|q| {
                                    q.order = match q.order {
                                        LibraryOrder::Asc => LibraryOrder::Desc,
                                        LibraryOrder::Desc => LibraryOrder::Asc,
                                    };
                                }));
                            }
                        >
                            {move || match query.get().order {
                                LibraryOrder::Asc => {
                                    view! { <Icon name=IconName::ArrowUp class="af-icon--sm" /> }
                                        .into_any()
                                }
                                LibraryOrder::Desc => {
                                    view! { <Icon name=IconName::ArrowDown class="af-icon--sm" /> }
                                        .into_any()
                                }
                            }}
                        </button>
                    </div>
                </div>

                {move || {
                    let active_kind = kind.get();
                    let show_watch_filter = active_kind != LibraryKind::Collections;
                    let show_reset = query.get().is_non_default(active_kind);
                    (show_watch_filter || show_reset).then(|| {
                        view! {
                            <div class="mh-lib-filters-row">
                                {show_watch_filter.then(|| {
                                    view! {
                                        <div
                                            class="af-v2-seg mh-lib-filter-seg"
                                            role="group"
                                            aria-label="Filter by watch status"
                                        >
                                            {LibraryFilter::ALL
                                                .into_iter()
                                                .filter(|f| {
                                                    !(active_kind == LibraryKind::Favorites
                                                        && *f == LibraryFilter::Favorites)
                                                })
                                                .map(|f| {
                                                    view! {
                                                        <button
                                                            type="button"
                                                            class=move || {
                                                                if query.get().filter == f {
                                                                    "af-v2-seg-btn af-v2-seg-btn--active"
                                                                } else {
                                                                    "af-v2-seg-btn"
                                                                }
                                                            }
                                                            aria-pressed=move || {
                                                                (query.get().filter == f).to_string()
                                                            }
                                                            on:click=move |_| {
                                                                update_query(Box::new(move |q| {
                                                                    q.filter = f;
                                                                }));
                                                            }
                                                        >
                                                            {f.label()}
                                                        </button>
                                                    }
                                                })
                                                .collect_view()}
                                        </div>
                                        // Phones swap the five-segment control for this select.
                                        <select
                                            class="af-v2-select mh-lib-filter-select"
                                            aria-label="Filter by watch status"
                                            prop:value=move || query.get().filter.as_str()
                                            on:change=move |ev| {
                                                if let Some(f) = LibraryFilter::parse(&event_target_value(&ev)) {
                                                    update_query(Box::new(move |q| {
                                                        q.filter = f;
                                                    }));
                                                }
                                            }
                                        >
                                            {LibraryFilter::ALL
                                                .into_iter()
                                                .filter(|f| {
                                                    !(active_kind == LibraryKind::Favorites
                                                        && *f == LibraryFilter::Favorites)
                                                })
                                                .map(|f| {
                                                    let text = if f == LibraryFilter::All { "All titles" } else { f.label() };
                                                    view! { <option value=f.as_str()>{text}</option> }
                                                })
                                                .collect_view()}
                                        </select>
                                    }
                                })}

                                {show_reset.then(|| {
                                    view! {
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm mh-lib-reset-btn"
                                            data-variant="ghost"
                                            on:click=move |_| {
                                                ctx.replace_path(kind.get_untracked().path());
                                            }
                                        >
                                            <Icon name=IconName::X class="af-icon--sm" />
                                            <span>"Reset filters"</span>
                                        </button>
                                    }
                                })}
                            </div>
                        }
                    })
                }}

                {density_toggle("inline")}
            </div>

            {move || {
                let is_compact = density.get().is_compact();
                if let Some(err) = load_error.get() {
                    return view! {
                        <Callout
                            tone="bad"
                            title="Couldn't load your library"
                            body=err
                        >
                            <button
                                type="button"
                                class="af-v2-btn af-v2-btn--sm"
                                on:click=move |_| {
                                    let k = kind.get_untracked();
                                    let q = query.get_untracked();
                                    fetch_first_page(k, q);
                                }
                            >
                                "Retry"
                            </button>
                        </Callout>
                    }
                    .into_any();
                }

                if loading.get() {
                    return view! {
                        <LibraryGridSkeleton count=12 compact=is_compact />
                    }
                    .into_any();
                }

                let list = items.get();
                if list.is_empty() {
                    let active_kind = kind.get();
                    let filtered = query.get().is_non_default(active_kind);
                    if filtered {
                        return view! {
                            <EmptyState
                                icon=IconName::Filter
                                title="Nothing matches these filters"
                                hint="Try clearing a filter or picking another genre to see more titles."
                            >
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm"
                                    on:click=move |_| {
                                        ctx.replace_path(kind.get_untracked().path());
                                    }
                                >
                                    "Reset filters"
                                </button>
                            </EmptyState>
                        }
                        .into_any();
                    }
                    return match active_kind {
                        LibraryKind::Favorites => view! {
                            <EmptyState
                                icon=IconName::Heart
                                title="No favorites yet"
                                hint="Tap Favorite on any movie or show to keep it handy here."
                            >
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm"
                                    on:click=move |_| ctx.navigate(LibraryKind::Movies.path())
                                >
                                    "Browse movies"
                                </button>
                            </EmptyState>
                        }
                        .into_any(),
                        LibraryKind::Collections => view! {
                            <EmptyState
                                icon=IconName::LayoutGrid
                                title="No collections yet"
                                hint="Collections and movie sets will appear here."
                            />
                        }
                        .into_any(),
                        LibraryKind::Shows => view! {
                            <EmptyState
                                icon=IconName::Tv
                                title="No TV shows found"
                                hint="Series in your library will appear here, or you can ask for something new in Requests."
                            >
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm"
                                    data-tone="accent"
                                    on:click=move |_| ctx.navigate("/seerr")
                                >
                                    "Request a title"
                                </button>
                            </EmptyState>
                        }
                        .into_any(),
                        LibraryKind::Movies => view! {
                            <EmptyState
                                icon=IconName::Film
                                title="No movies found"
                                hint="Movies in your library will appear here, or you can ask for something new in Requests."
                            >
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm"
                                    data-tone="accent"
                                    on:click=move |_| ctx.navigate("/seerr")
                                >
                                    "Request a title"
                                </button>
                            </EmptyState>
                        }
                        .into_any(),
                    };
                }

                let grid_cls = if is_compact {
                    "mh-lib-grid mh-lib-grid--compact"
                } else {
                    "mh-lib-grid"
                };

                view! {
                    <>
                        <h2 class="af-sr-only">{move || kind.get().label()}</h2>
                        <div class=grid_cls>
                            {list
                                .into_iter()
                                .map(|item| {
                                    view! { <LibraryPosterCard item=item compact=is_compact /> }
                                })
                                .collect_view()}
                        </div>

                        {move || {
                            more_error.get().map(|err| {
                                view! {
                                    <div class="mh-lib-more-error">
                                        <Callout
                                            tone="warn"
                                            title="Couldn't load more titles"
                                            body=err
                                        >
                                            <button
                                                type="button"
                                                class="af-v2-btn af-v2-btn--sm"
                                                on:click=move |_| fetch_more()
                                            >
                                                "Retry"
                                            </button>
                                        </Callout>
                                    </div>
                                }
                            })
                        }}

                        {move || {
                            has_more.get().then(|| {
                                let is_busy = loading_more.get();
                                let shown = items.with(Vec::len);
                                let total = total_count.get();
                                let remaining = total.saturating_sub(shown);
                                let btn_label = if is_busy {
                                    "Loading more…".to_string()
                                } else if remaining > 0 {
                                    format!("Load more ({remaining} left)")
                                } else {
                                    "Load more".to_string()
                                };
                                view! {
                                    <div class="mh-lib-pagination">
                                        <button
                                            type="button"
                                            class="af-v2-btn mh-lib-load-more"
                                            aria-disabled=is_busy.to_string()
                                            on:click=move |_| fetch_more()
                                        >
                                            {btn_label}
                                        </button>
                                    </div>
                                }
                            })
                        }}
                    </>
                }
                .into_any()
            }}
        </section>
    }
}
