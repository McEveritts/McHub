//! `/music/new` New Releases page.

use leptos::prelude::*;
use mchub_models::{
    MusicAlbumKind, MusicItem, MusicSectionToken, MusicShelf, MusicShelfPage, MusicShelfStyle,
};
use wasm_bindgen_futures::spawn_local;

use crate::api::{get_json_cancellable, RequestCanceler};
use crate::icons::{Icon, IconName};
use crate::music::components::{normalize_music_heading, MusicEmptyState};
use crate::music::ui::{MusicLoading, MusicLoadingKind, MusicPageHeader, MusicSectionHead};
use crate::pages::music::home::browse::{
    classify_error_message, resolve_known_see_all_route, use_browse_cache, use_online_signal,
    use_scroll_restoration, BrowseErrorView, BrowseSeeAllView, BrowseShelf, SeeAllShelfState,
};

const NEW_KIND_FILTERS: [(&str, &str); 4] = [
    ("all", "All"),
    ("album", "Albums"),
    ("single_ep", "Singles & EPs"),
    ("compilation", "Compilations"),
];

pub(crate) fn filter_release_shelf(shelf: &MusicShelf, kind_filter: &str) -> MusicShelf {
    if kind_filter.is_empty() || kind_filter == "all" {
        return shelf.clone();
    }
    let has_albums = shelf
        .items
        .iter()
        .any(|it| matches!(it, MusicItem::Album(_)));
    if !has_albums {
        return shelf.clone();
    }
    let items: Vec<MusicItem> = shelf
        .items
        .iter()
        .filter(|it| match it {
            MusicItem::Album(alb) => match kind_filter {
                "album" => alb.kind == MusicAlbumKind::Album,
                "single_ep" => matches!(alb.kind, MusicAlbumKind::Single | MusicAlbumKind::Ep),
                "compilation" => alb.kind == MusicAlbumKind::Compilation,
                _ => true,
            },
            _ => true,
        })
        .cloned()
        .collect();
    let mut out = shelf.clone();
    out.items = items;
    out
}

#[component]
pub fn MusicNewPage() -> impl IntoView {
    let app = crate::app();
    let cache = use_browse_cache();
    let online = use_online_signal();
    let route_key = "/music/new".to_string();

    let cached = cache.get_shelf_page("new");
    let data = RwSignal::new(cached.as_ref().map(|c| Ok(c.value.clone())));
    let saved_filter = cache.get_new_kind_filter();
    let kind_filter = RwSignal::new(if saved_filter.is_empty() {
        "all".to_string()
    } else {
        saved_filter
    });
    let see_all_view = RwSignal::new(cache.get_see_all(&route_key));
    let reload = RwSignal::new(0u64);
    let canceler = StoredValue::new_local(RequestCanceler::new());

    on_cleanup(move || canceler.with_value(RequestCanceler::abort));

    let ready = Signal::derive(move || data.with(|d| matches!(d, Some(Ok(_)))));
    use_scroll_restoration(cache, route_key.clone(), ready);

    Effect::new(move |_| {
        let rev = reload.get();
        let cur_lib_rev = cache.library_rev();
        let existing = cache.get_shelf_page("new");
        let must_fetch = rev > 0
            || existing
                .as_ref()
                .is_none_or(|c| c.needs_refresh(cur_lib_rev));

        if let Some(c) = existing.as_ref() {
            if data.with_untracked(Option::is_none) {
                data.set(Some(Ok(c.value.clone())));
            }
        }
        if !must_fetch {
            return;
        }
        if existing.is_none() {
            data.set(None);
        }
        let c = canceler.get_value();
        spawn_local(async move {
            if let Some(res) =
                get_json_cancellable::<MusicShelfPage>("/api/hub/music/new", &c).await
            {
                match res {
                    Ok(page) => {
                        cache.put_shelf_page("new".to_string(), page.clone());
                        let _ = data.try_set(Some(Ok(page)));
                    }
                    Err(err) => {
                        if data
                            .try_with_untracked(|d| !matches!(d, Some(Ok(_))))
                            .unwrap_or(false)
                        {
                            let msg = classify_error_message(
                                &err,
                                online.try_get_untracked().unwrap_or(true),
                            );
                            let _ = data.try_set(Some(Err(msg)));
                        }
                    }
                }
            }
        });
    });

    let open_see_all = Callback::new({
        let rk = route_key.clone();
        move |(shelf, token): (MusicShelf, Option<MusicSectionToken>)| {
            if let Some(path) = resolve_known_see_all_route(token.as_ref()) {
                app.navigate(path);
                return;
            }
            let st = SeeAllShelfState {
                title: shelf.title.clone(),
                shelf,
            };
            cache.set_see_all(rk.clone(), Some(st.clone()));
            see_all_view.set(Some(st));
        }
    });

    let close_see_all = Callback::new({
        let rk = route_key.clone();
        move |_| {
            cache.set_see_all(rk.clone(), None);
            see_all_view.set(None);
        }
    });

    view! {
        {move || {
            if let Some(sa) = see_all_view.get() {
                return view! {
                    <BrowseSeeAllView
                        back_label="New"
                        title=sa.title
                        shelf=sa.shelf
                        on_back=close_see_all
                    />
                }.into_any();
            }

            let rk = route_key.clone();
            view! {
                <section class="mu-section mu-br-new">
                    <MusicPageHeader title="New">
                        <a
                            href="/music/charts"
                            class="af-v2-btn"
                            on:click=crate::pages::tube_views::go(app, "/music/charts".to_string())
                        >
                            <Icon name=IconName::BarChart2 class="af-icon--sm" />
                            <span>"Charts"</span>
                        </a>
                        <a
                            href="/music/moods"
                            class="af-v2-btn"
                            on:click=crate::pages::tube_views::go(app, "/music/moods".to_string())
                        >
                            <Icon name=IconName::Compass class="af-icon--sm" />
                            <span>"Moods & Genres"</span>
                        </a>
                    </MusicPageHeader>

                    {move || match data.get() {
                        None => view! { <MusicLoading kind=MusicLoadingKind::Releases /> }.into_any(),
                        Some(Err(msg)) => view! {
                            <BrowseErrorView
                                message=msg
                                online=online
                                on_retry=Callback::new(move |_| reload.update(|v| *v += 1))
                            />
                        }.into_any(),
                        Some(Ok(page)) if page.shelves.is_empty() => view! {
                            <MusicEmptyState
                                title="No new releases"
                                hint="Come back later for new albums and songs."
                            />
                        }.into_any(),
                        Some(Ok(page)) => {
                            let has_album_grid = page.shelves.iter().any(|s| {
                                matches!(s.style, MusicShelfStyle::SquareGrid | MusicShelfStyle::Cards)
                                    && s.items.iter().any(|i| matches!(i, MusicItem::Album(_)))
                            });
                            let active_filter = kind_filter.get();
                            let rk_inner = rk.clone();

                            view! {
                                <>
                                    {has_album_grid.then(|| {
                                        view! {
                                            <div
                                                class="mu-br-filter-bar"
                                                role="group"
                                                aria-label="Filter release format"
                                            >
                                                <div class="af-v2-seg">
                                                {NEW_KIND_FILTERS.into_iter().map(|(key, label)| {
                                                    let k = key.to_string();
                                                    let is_active = active_filter == key;
                                                    view! {
                                                        <button
                                                            type="button"
                                                            class="af-v2-seg-btn"
                                                            class=("af-v2-seg-btn--active", is_active)
                                                            aria-pressed=is_active.to_string()
                                                            on:click=move |_| {
                                                                kind_filter.set(k.clone());
                                                                cache.set_new_kind_filter(k.clone());
                                                            }
                                                        >
                                                            {label}
                                                        </button>
                                                    }
                                                }).collect_view()}
                                                </div>
                                            </div>
                                        }
                                    })}

                                    {page.shelves.into_iter().map(|shelf| {
                                        let filtered = if matches!(shelf.style, MusicShelfStyle::SquareGrid | MusicShelfStyle::Cards) {
                                            filter_release_shelf(&shelf, &active_filter)
                                        } else {
                                            shelf
                                        };
                                        let is_two_row = filtered.style == MusicShelfStyle::SquareGrid;
                                        if filtered.items.is_empty() {
                                            let heading = normalize_music_heading(&filtered.title);
                                            return view! {
                                                <section class="mu-shelf mu-br-shelf">
                                                    <MusicSectionHead title=heading />
                                                    <p class="mu-br-quiet">"Nothing new of this kind right now."</p>
                                                </section>
                                            }.into_any();
                                        }
                                        view! {
                                            <BrowseShelf
                                                shelf=filtered
                                                route_key=rk_inner.clone()
                                                two_row_grid=is_two_row
                                                on_see_all=open_see_all
                                            />
                                        }.into_any()
                                    }).collect_view()}
                                </>
                            }.into_any()
                        }
                    }}
                </section>
            }.into_any()
        }}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::MusicAlbumSummary;

    #[test]
    fn filters_new_releases_by_album_kind() {
        let shelf = MusicShelf {
            id: "new_all".to_string(),
            title: "Recent Albums & Singles".to_string(),
            subtitle: None,
            style: MusicShelfStyle::SquareGrid,
            items: vec![
                MusicItem::Album(MusicAlbumSummary {
                    id: "a1".to_string(),
                    title: "Full LP".to_string(),
                    kind: MusicAlbumKind::Album,
                    ..Default::default()
                }),
                MusicItem::Album(MusicAlbumSummary {
                    id: "a2".to_string(),
                    title: "Single Drop".to_string(),
                    kind: MusicAlbumKind::Single,
                    ..Default::default()
                }),
                MusicItem::Album(MusicAlbumSummary {
                    id: "a3".to_string(),
                    title: "Five Track EP".to_string(),
                    kind: MusicAlbumKind::Ep,
                    ..Default::default()
                }),
                MusicItem::Album(MusicAlbumSummary {
                    id: "a4".to_string(),
                    title: "Various Vol 1".to_string(),
                    kind: MusicAlbumKind::Compilation,
                    ..Default::default()
                }),
            ],
            see_all: None,
        };

        assert_eq!(filter_release_shelf(&shelf, "all").items.len(), 4);
        assert_eq!(filter_release_shelf(&shelf, "album").items.len(), 1);
        assert_eq!(filter_release_shelf(&shelf, "single_ep").items.len(), 2);
        assert_eq!(filter_release_shelf(&shelf, "compilation").items.len(), 1);
    }
}
