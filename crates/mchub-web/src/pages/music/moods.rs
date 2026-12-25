//! `/music/moods` and `/music/mood/{token}` Moods & Genres pages.

use std::collections::HashMap;

use leptos::prelude::*;
use mchub_models::{
    MusicItem, MusicSectionToken, MusicShelf, MusicShelfPage, MusicShelfStyle, MusicTrack,
};
use wasm_bindgen_futures::spawn_local;

use crate::api::{encode_uri_component, get_json_cancellable, RequestCanceler};
use crate::icons::{Icon, IconName};
use crate::music::components::{normalize_music_heading, MoodChip, MusicBackLink, MusicEmptyState};
use crate::music::ui::{MusicLoading, MusicLoadingKind, MusicPageHeader, MusicSectionHead};
use crate::pages::music::home::browse::{
    classify_error_message, play_shuffle_buttons, use_browse_cache, use_online_signal,
    use_scroll_restoration, BrowseErrorView, BrowseSeeAllView, BrowseShelf, SeeAllShelfState,
};

#[component]
pub fn MusicMoodsPage() -> impl IntoView {
    let cache = use_browse_cache();
    let online = use_online_signal();
    let route_key = "/music/moods".to_string();

    let cached = cache.get_shelf_page("moods");
    let data = RwSignal::new(cached.as_ref().map(|c| Ok(c.value.clone())));
    let filter_text = RwSignal::new(String::new());
    let reload = RwSignal::new(0u64);
    let canceler = StoredValue::new_local(RequestCanceler::new());

    on_cleanup(move || canceler.with_value(RequestCanceler::abort));

    let ready = Signal::derive(move || data.with(|d| matches!(d, Some(Ok(_)))));
    use_scroll_restoration(cache, route_key, ready);

    Effect::new(move |_| {
        let rev = reload.get();
        let cur_lib_rev = cache.library_rev();
        let existing = cache.get_shelf_page("moods");
        let must_fetch = rev > 0
            || existing
                .as_ref()
                .is_none_or(|c| c.needs_refresh(cur_lib_rev));

        if let Some(ref c) = existing {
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
                get_json_cancellable::<MusicShelfPage>("/api/hub/music/moods", &c).await
            {
                match res {
                    Ok(page) => {
                        cache.put_shelf_page("moods".to_string(), page.clone());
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

    view! {
        <section class="mu-section mu-br-moods">
            <MusicBackLink fallback_href="/music/new" label="New" />

            <MusicPageHeader title="Moods & Genres" />

            {move || match data.get() {
                None => view! { <MusicLoading kind=MusicLoadingKind::Tiles /> }.into_any(),
                Some(Err(msg)) => view! {
                    <BrowseErrorView
                        message=msg
                        online=online
                        on_retry=Callback::new(move |_| reload.update(|v| *v += 1))
                    />
                }.into_any(),
                Some(Ok(page)) if page.shelves.is_empty() => view! {
                    <MusicEmptyState
                        icon=IconName::Compass
                        title="No moods or genres right now"
                        hint="Come back later, or type a genre into Search."
                    />
                }.into_any(),
                Some(Ok(page)) => {
                    let total_moods: usize = page.shelves.iter().map(|s| s.items.len()).sum();
                    // One group needs no heading: it is the whole page.
                    let several_groups = page.shelves.len() > 1;
                    let needle = filter_text.get().trim().to_ascii_lowercase();
                    // A category keeps its colour while filtering, and has the same one in Search.
                    let places: HashMap<String, usize> = page
                        .shelves
                        .iter()
                        .flat_map(|s| s.items.iter())
                        .filter_map(|it| match it {
                            MusicItem::Mood(m) => Some(m.token.as_str().to_string()),
                            _ => None,
                        })
                        .enumerate()
                        .map(|(place, token)| (token, place))
                        .collect();
                    let filtered_shelves: Vec<MusicShelf> = page
                        .shelves
                        .into_iter()
                        .filter_map(|mut s| {
                            if !needle.is_empty() {
                                s.items.retain(|it| match it {
                                    MusicItem::Mood(m) => m.title.to_ascii_lowercase().contains(&needle),
                                    _ => true,
                                });
                            }
                            (!s.items.is_empty()).then_some(s)
                        })
                        .collect();

                    view! {
                        <>
                            {(total_moods > 12).then(|| view! {
                                <div class="mu-br-mood-filter">
                                    <span class="mu-br-search-icon" aria-hidden="true">
                                        <Icon name=IconName::Search class="af-icon--sm" />
                                    </span>
                                    <input
                                        type="search"
                                        class="mu-search-input mu-br-search-input"
                                        aria-label="Filter moods and genres"
                                        placeholder="Filter moods and genres…"
                                        prop:value=move || filter_text.get()
                                        on:input=move |ev| filter_text.set(event_target_value(&ev))
                                    />
                                </div>
                            })}

                            {if filtered_shelves.is_empty() {
                                view! {
                                    <p class="mu-br-quiet">"No mood or genre with that name."</p>
                                }.into_any()
                            } else {
                                view! {
                                    <>
                                        {filtered_shelves.into_iter().map(|shelf| {
                                            let heading = normalize_music_heading(&shelf.title);
                                            let head = several_groups
                                                .then(|| view! { <MusicSectionHead title=heading /> });
                                            view! {
                                                <section class="mu-shelf mu-br-shelf" data-shelf-id=shelf.id>
                                                    {head}
                                                    <div class="mu-br-category-grid">
                                                        {shelf.items.into_iter().filter_map(|it| match it {
                                                            MusicItem::Mood(m) => Some(m),
                                                            _ => None,
                                                        }).map(|m| {
                                                            let place = places.get(m.token.as_str()).copied().unwrap_or(0);
                                                            view! { <MoodChip mood=m place=place /> }
                                                        }).collect_view()}
                                                    </div>
                                                </section>
                                            }
                                        }).collect_view()}
                                    </>
                                }.into_any()
                            }}
                        </>
                    }.into_any()
                }
            }}
        </section>
    }
}

#[component]
pub fn MusicMoodDetailPage(token: String) -> impl IntoView {
    let cache = use_browse_cache();
    let online = use_online_signal();

    let tok = StoredValue::new(token.clone());
    let cache_key = format!("mood:{token}");
    let route_key = format!("/music/mood/{token}");
    let cached = cache.get_shelf_page(&cache_key);
    let data = RwSignal::new(cached.as_ref().map(|c| Ok(c.value.clone())));
    let see_all_view = RwSignal::new(cache.get_see_all(&route_key));
    let reload = RwSignal::new(0u64);
    let canceler = StoredValue::new_local(RequestCanceler::new());

    on_cleanup(move || canceler.with_value(RequestCanceler::abort));

    let ready = Signal::derive(move || data.with(|d| matches!(d, Some(Ok(_)))));
    use_scroll_restoration(cache, route_key.clone(), ready);

    Effect::new(move |_| {
        let rev = reload.get();
        let t = tok.get_value();
        let ck = format!("mood:{t}");
        let cur_lib_rev = cache.library_rev();
        let existing = cache.get_shelf_page(&ck);
        let must_fetch = rev > 0
            || existing
                .as_ref()
                .is_none_or(|c| c.needs_refresh(cur_lib_rev));

        if let Some(ref c) = existing {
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
            let url = format!("/api/hub/music/moods/{}", encode_uri_component(&t));
            if let Some(res) = get_json_cancellable::<MusicShelfPage>(&url, &c).await {
                match res {
                    Ok(page) => {
                        cache.put_shelf_page(ck, page.clone());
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
        move |(shelf, _): (MusicShelf, Option<MusicSectionToken>)| {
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
                let back = data
                    .with_untracked(|d| {
                        d.as_ref()
                            .and_then(|r| r.as_ref().ok())
                            .and_then(|p| p.title.clone())
                    })
                    .unwrap_or_else(|| "Mood".to_string());
                return view! {
                    <BrowseSeeAllView
                        back_label=back
                        title=sa.title
                        shelf=sa.shelf
                        on_back=close_see_all
                    />
                }.into_any();
            }

            let rk = route_key.clone();
            view! {
                <section class="mu-section mu-br-mood-detail">
                    <MusicBackLink fallback_href="/music/moods" label="Moods & Genres" />

                    {move || match data.get() {
                        None => view! { <MusicLoading kind=MusicLoadingKind::Shelves /> }.into_any(),
                        Some(Err(msg)) => view! {
                            <BrowseErrorView
                                message=msg
                                online=online
                                on_retry=Callback::new(move |_| reload.update(|v| *v += 1))
                            />
                        }.into_any(),
                        Some(Ok(page)) => {
                            let title = normalize_music_heading(
                                page.title.as_deref().unwrap_or("Mood"),
                            );
                            let all_tracks: Vec<MusicTrack> = page
                                .shelves
                                .iter()
                                .flat_map(|s| s.items.iter())
                                .filter_map(|it| match it {
                                    MusicItem::Track(t) if !t.state.unavailable => Some(t.clone()),
                                    _ => None,
                                })
                                .collect();
                            let has_tracks = !all_tracks.is_empty();
                            let single_song_shelf = page
                                .shelves
                                .iter()
                                .filter(|s| s.style == MusicShelfStyle::SongRows)
                                .count()
                                <= 1;
                            let src = format!("mood:{}", tok.get_value());
                            let rk_inner = rk.clone();

                            view! {
                                <>
                                    <MusicPageHeader title=title>
                                        {has_tracks.then(|| play_shuffle_buttons(all_tracks, src))}
                                    </MusicPageHeader>

                                    {if page.shelves.is_empty() {
                                        view! {
                                            <MusicEmptyState
                                                icon=IconName::Music
                                                title="Nothing here yet"
                                                hint="Pick another mood or genre."
                                            />
                                        }.into_any()
                                    } else {
                                        view! {
                                            <>
                                                {page.shelves.into_iter().map(|shelf| {
                                                    let is_two_row = shelf.style == MusicShelfStyle::SquareGrid;
                                                    view! {
                                                        <BrowseShelf
                                                            shelf=shelf
                                                            route_key=rk_inner.clone()
                                                            two_row_grid=is_two_row
                                                            hide_play_controls=has_tracks && single_song_shelf
                                                            on_see_all=open_see_all
                                                        />
                                                    }
                                                }).collect_view()}
                                            </>
                                        }.into_any()
                                    }}
                                </>
                            }.into_any()
                        }
                    }}
                </section>
            }.into_any()
        }}
    }
}
