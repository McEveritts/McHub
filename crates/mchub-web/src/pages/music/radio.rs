//! `/music/radio` Radio hub page.

use leptos::prelude::*;
use mchub_models::{MusicSectionToken, MusicShelf, MusicShelfPage, MusicShelfStyle};
use wasm_bindgen_futures::spawn_local;

use crate::api::{get_json_cancellable, RequestCanceler};
use crate::icons::{Icon, IconName};
use crate::music::components::{MusicEmptyState, PersonalStationCover, SignCover};
use crate::music::state::{music_ctx, MusicStationSeed};
use crate::music::ui::{MusicLoading, MusicLoadingKind, MusicPageHeader};
use crate::pages::music::home::browse::{
    classify_error_message, is_station_current, play_pause_label, resolve_known_see_all_route,
    use_browse_cache, use_online_signal, use_scroll_restoration, BrowseErrorView, BrowseSeeAllView,
    BrowseShelf, SeeAllShelfState,
};

#[component]
pub fn MusicRadioPage() -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();
    let cache = use_browse_cache();
    let online = use_online_signal();
    let route_key = "/music/radio".to_string();

    let cached = cache.get_shelf_page("radio");
    let data = RwSignal::new(cached.as_ref().map(|c| Ok(c.value.clone())));
    let see_all_view = RwSignal::new(cache.get_see_all(&route_key));
    let reload = RwSignal::new(0u64);
    let canceler = StoredValue::new_local(RequestCanceler::new());

    on_cleanup(move || canceler.with_value(RequestCanceler::abort));

    let ready = Signal::derive(move || data.with(|d| matches!(d, Some(Ok(_)))));
    use_scroll_restoration(cache, route_key.clone(), ready);

    Effect::new(move |_| {
        let rev = reload.get();
        let cur_lib_rev = cache.library_rev();
        let existing = cache.get_shelf_page("radio");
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
                get_json_cancellable::<MusicShelfPage>("/api/hub/music/radio", &c).await
            {
                match res {
                    Ok(page) => {
                        cache.put_shelf_page("radio".to_string(), page.clone());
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

    let personal_active = Memo::new(move |_| is_station_current(music, "personal"));
    let personal_playing =
        Memo::new(move |_| personal_active.get() && music.is_some_and(|m| m.playing.get()));

    view! {
        {move || {
            if let Some(sa) = see_all_view.get() {
                return view! {
                    <BrowseSeeAllView
                        back_label="Radio"
                        title=sa.title
                        shelf=sa.shelf
                        on_back=close_see_all
                    />
                }.into_any();
            }

            let rk = route_key.clone();
            view! {
                <section class="mu-section mu-br-radio">
                    <MusicPageHeader title="Radio">
                        <a
                            href="/music/moods"
                            class="af-v2-btn mu-br-radio-moods-btn"
                            on:click=crate::pages::tube_views::go(app, "/music/moods".to_string())
                        >
                            <Icon name=IconName::Compass class="af-icon--sm" />
                            <span>"Moods & Genres"</span>
                        </a>
                    </MusicPageHeader>

                    <div class="mu-br-radio-heroes">
                    <article
                        class="mu-hero-card mu-br-personal-station"
                        class=("mu-br-card--active", move || personal_active.get())
                    >
                        <a
                            class="mu-hero-cover"
                            href="/music/station/personal"
                            tabindex="-1"
                            aria-hidden="true"
                            on:click=crate::pages::tube_views::go(app, "/music/station/personal".to_string())
                        >
                            <PersonalStationCover class="mu-hero-art" />
                        </a>
                        <div class="mu-hero-copy">
                            <a
                                href="/music/station/personal"
                                class="mu-br-hero-title-btn mu-hero-title"
                                on:click=crate::pages::tube_views::go(app, "/music/station/personal".to_string())
                            >
                                "Your Station"
                            </a>
                            <p class="mu-hero-sub">
                                "Your favorites and songs like them."
                            </p>
                            <div class="mu-hero-actions">
                                <button
                                    type="button"
                                    class="af-v2-btn-primary"
                                    aria-label=move || {
                                        if personal_playing.get() {
                                            "Pause Your Station"
                                        } else {
                                            "Play Your Station"
                                        }
                                    }
                                    on:click=move |_| {
                                        if let Some(m) = music {
                                            if personal_active.get_untracked() {
                                                m.toggle();
                                            } else {
                                                m.start_station(MusicStationSeed::Station("personal".to_string()));
                                            }
                                        }
                                    }
                                >
                                    {play_pause_label(personal_playing)}
                                </button>
                            </div>
                        </div>
                    </article>
                    <article class="mu-hero-card mu-br-radio-moods">
                        <a
                            class="mu-hero-cover"
                            href="/music/moods"
                            tabindex="-1"
                            aria-hidden="true"
                            on:click=crate::pages::tube_views::go(app, "/music/moods".to_string())
                        >
                            <SignCover title="Moods & Genres" icon=IconName::Compass hue=325.0 class="mu-hero-art" />
                        </a>
                        <div class="mu-hero-copy">
                            <a
                                href="/music/moods"
                                class="mu-br-hero-title-btn mu-hero-title"
                                on:click=crate::pages::tube_views::go(app, "/music/moods".to_string())
                            >
                                "Moods & Genres"
                            </a>
                            <p class="mu-hero-sub">"Playlists for every mood and every genre."</p>
                            <div class="mu-hero-actions">
                                <a
                                    href="/music/moods"
                                    class="af-v2-btn"
                                    on:click=crate::pages::tube_views::go(app, "/music/moods".to_string())
                                >
                                    "Browse"
                                </a>
                            </div>
                        </div>
                    </article>
                    </div>

                    {move || match data.get() {
                        None => view! { <MusicLoading kind=MusicLoadingKind::Shelves /> }.into_any(),
                        Some(Err(msg)) => view! {
                            <BrowseErrorView
                                message=msg
                                online=online
                                on_retry=Callback::new(move |_| reload.update(|v| *v += 1))
                            />
                        }.into_any(),
                        Some(Ok(page)) if page.shelves.is_empty() => view! {
                            <MusicEmptyState
                                icon=IconName::Radio
                                title="No stations yet"
                                hint="Start one from the menu of any song or artist."
                            />
                        }.into_any(),
                        Some(Ok(page)) => {
                            let rk_inner = rk.clone();
                            view! {
                                <>
                                    {page.shelves.into_iter().map(|shelf| {
                                        let is_song_seed = shelf.style == MusicShelfStyle::SongRows;
                                        view! {
                                            <BrowseShelf
                                                shelf=shelf
                                                route_key=rk_inner.clone()
                                                show_song_radio=is_song_seed
                                                on_see_all=open_see_all
                                            />
                                        }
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
