//! `/music/artist/{id}` Artist detail page with the artist's photo, smart discography
//! sections, YouTube music videos, About card, and paginated See All drill-down.

use std::collections::HashSet;

use leptos::prelude::*;
use mchub_models::{
    MusicAlbumKind, MusicAlbumSummary, MusicArtistPage, MusicArtistSummary,
    MusicEntityFavoriteRequest, MusicItem, MusicSectionToken, MusicShelf, MusicShelfPage,
    MusicShelfStyle, MusicTrack,
};
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    api_delete, api_put, encode_uri_component, get_json_cancellable, RequestCanceler,
};
use crate::icons::{Icon, IconName};
use crate::music::components::{
    normalize_artist_subtitle, CardTitle, FavoriteButton, MusicArtwork, MusicArtworkShape,
    MusicBackLink, MusicEmptyState,
};
use crate::music::ui::{MusicLoading, MusicLoadingKind, MusicSectionHead};
use crate::music::{music_ctx, MusicStationSeed};
use crate::pages::music::home::browse::{
    classify_error_message, extract_artist_top_tracks, is_album_current, is_artist_current,
    library_label, play_pause_label, use_browse_cache, use_online_signal, use_scroll_restoration,
    BrowseEntity, BrowseEntityMenu, BrowseErrorView, BrowseSeeAllView, BrowseShelf,
    CardPlayingMark, MoreText, SeeAllShelfState,
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct OrganizedArtistShelves {
    pub latest_album: Option<MusicAlbumSummary>,
    pub shelves: Vec<MusicShelf>,
}

/// Organizes upstream or demo artist shelves into Apple Music's signature hierarchy:
/// Top Songs -> Latest Album spotlight -> Albums -> Singles & EPs ->
/// Music Videos (open in YouTube) -> Featured On -> Playlists -> Similar Artists.
pub(crate) fn organize_artist_shelves(
    page: &MusicArtistPage,
    tube_allowed: bool,
) -> OrganizedArtistShelves {
    let mut top_songs_shelves = Vec::new();
    let mut albums_shelves = Vec::new();
    let mut singles_shelves = Vec::new();
    let mut videos_shelves = Vec::new();
    let mut featured_shelves = Vec::new();
    let mut playlist_shelves = Vec::new();
    let mut similar_shelves = Vec::new();
    let mut other_shelves = Vec::new();

    let mut all_albums: Vec<MusicAlbumSummary> = Vec::new();
    let mut video_tracks_from_songs: Vec<MusicTrack> = Vec::new();
    let mut seen_video_ids: HashSet<String> = HashSet::new();

    for shelf in &page.shelves {
        let lower = shelf.title.to_ascii_lowercase();
        let all_are_albums =
            !shelf.items.is_empty() && shelf.items.iter().all(|i| matches!(i, MusicItem::Album(_)));
        let all_are_tracks =
            !shelf.items.is_empty() && shelf.items.iter().all(|i| matches!(i, MusicItem::Track(_)));
        let all_are_videos =
            !shelf.items.is_empty() && shelf.items.iter().all(|i| matches!(i, MusicItem::Video(_)));
        let all_are_artists = !shelf.items.is_empty()
            && shelf
                .items
                .iter()
                .all(|i| matches!(i, MusicItem::Artist(_)));
        let all_are_playlists = !shelf.items.is_empty()
            && shelf
                .items
                .iter()
                .all(|i| matches!(i, MusicItem::Playlist(_)));

        if all_are_tracks || lower.contains("song") {
            for item in &shelf.items {
                if let MusicItem::Track(t) = item {
                    if let Some(ref mv) = t.music_video_id {
                        if seen_video_ids.insert(mv.clone()) {
                            let mut vt = t.clone();
                            vt.is_video = true;
                            video_tracks_from_songs.push(vt);
                        }
                    }
                }
            }
            top_songs_shelves.push(shelf.clone());
        } else if all_are_videos || lower.contains("video") || lower.contains("live performance") {
            if tube_allowed {
                let mut vs = shelf.clone();
                vs.style = MusicShelfStyle::Cards;
                vs.items = vs
                    .items
                    .into_iter()
                    .map(|it| match it {
                        MusicItem::Track(mut t) => {
                            t.is_video = true;
                            MusicItem::Video(t)
                        }
                        other => other,
                    })
                    .collect();
                videos_shelves.push(vs);
            }
        } else if lower.contains("featured on") {
            featured_shelves.push(shelf.clone());
        } else if all_are_playlists || lower.contains("playlist") {
            playlist_shelves.push(shelf.clone());
        } else if all_are_artists || lower.contains("similar") || lower.contains("fans might") {
            let mut s = shelf.clone();
            s.style = MusicShelfStyle::Circles;
            similar_shelves.push(s);
        } else if lower.contains("single") || lower.contains("ep") {
            for it in &shelf.items {
                if let MusicItem::Album(a) = it {
                    all_albums.push(a.clone());
                }
            }
            singles_shelves.push(shelf.clone());
        } else if all_are_albums || lower.contains("album") || lower.contains("release") {
            let mut full_albums = Vec::new();
            let mut eps_singles = Vec::new();
            for it in &shelf.items {
                if let MusicItem::Album(a) = it {
                    all_albums.push(a.clone());
                    match a.kind {
                        MusicAlbumKind::Single | MusicAlbumKind::Ep => {
                            eps_singles.push(MusicItem::Album(a.clone()));
                        }
                        MusicAlbumKind::Album | MusicAlbumKind::Compilation => {
                            full_albums.push(MusicItem::Album(a.clone()));
                        }
                    }
                }
            }
            if !full_albums.is_empty() && !eps_singles.is_empty() {
                // Split combined "Albums & Releases" into distinct Apple Music shelves.
                albums_shelves.push(MusicShelf {
                    id: format!("{}_albums", shelf.id),
                    title: "Albums".to_string(),
                    subtitle: None,
                    style: MusicShelfStyle::Cards,
                    items: full_albums,
                    see_all: shelf.see_all.clone(),
                });
                singles_shelves.push(MusicShelf {
                    id: format!("{}_singles", shelf.id),
                    title: "Singles & EPs".to_string(),
                    subtitle: None,
                    style: MusicShelfStyle::Cards,
                    items: eps_singles,
                    see_all: shelf.see_all.clone(),
                });
            } else if !eps_singles.is_empty() && full_albums.is_empty() {
                let mut s = shelf.clone();
                s.title = "Singles & EPs".to_string();
                singles_shelves.push(s);
            } else {
                let mut s = shelf.clone();
                if lower == "albums & releases" {
                    s.title = "Albums".to_string();
                }
                albums_shelves.push(s);
            }
        } else {
            other_shelves.push(shelf.clone());
        }
    }

    // Synthesize a Music Videos shelf if the artist's songs include real music video IDs
    // and upstream didn't send a separate Videos shelf.
    if videos_shelves.is_empty() && tube_allowed && !video_tracks_from_songs.is_empty() {
        videos_shelves.push(MusicShelf {
            id: format!("artist_{}_videos", page.artist.id),
            title: "Music Videos".to_string(),
            subtitle: None,
            style: MusicShelfStyle::Cards,
            items: video_tracks_from_songs
                .into_iter()
                .map(MusicItem::Video)
                .collect(),
            see_all: None,
        });
    }

    // Highlight the Latest Album (prefer newest full Album when the artist has multiple releases).
    let latest_album = if all_albums.len() >= 2 {
        all_albums
            .iter()
            .filter(|a| a.kind == MusicAlbumKind::Album)
            .max_by_key(|a| a.year.unwrap_or(0))
            .or_else(|| all_albums.iter().max_by_key(|a| a.year.unwrap_or(0)))
            .cloned()
    } else {
        None
    };

    let mut shelves = Vec::new();
    shelves.extend(top_songs_shelves);
    shelves.extend(albums_shelves);
    shelves.extend(singles_shelves);
    shelves.extend(videos_shelves);
    shelves.extend(featured_shelves);
    shelves.extend(playlist_shelves);
    shelves.extend(other_shelves);
    shelves.extend(similar_shelves);

    OrganizedArtistShelves {
        latest_album,
        shelves,
    }
}

#[derive(Clone)]
struct ArtistSeeAllState {
    base: SeeAllShelfState,
    next_cursor: Option<String>,
    loading_more: bool,
}

#[component]
pub fn MusicArtistPageView(id: String) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();
    let cache = use_browse_cache();
    let online = use_online_signal();

    let artist_id = StoredValue::new(id.clone());
    let route_key = format!("/music/artist/{id}");
    let cached = cache.get_artist_page(&id);
    let data = RwSignal::new(cached.as_ref().map(|c| Ok(c.value.clone())));
    let lib_busy = RwSignal::new(false);
    let fav_busy = RwSignal::new(false);
    let see_all_state =
        RwSignal::new(cache.get_see_all(&route_key).map(|base| ArtistSeeAllState {
            base,
            next_cursor: None,
            loading_more: false,
        }));
    let reload = RwSignal::new(0u64);

    let canceler = StoredValue::new_local(RequestCanceler::new());
    let section_canceler = StoredValue::new_local(RequestCanceler::new());
    on_cleanup(move || {
        canceler.with_value(RequestCanceler::abort);
        section_canceler.with_value(RequestCanceler::abort);
    });

    let tube_allowed = Memo::new(move |_| {
        app.session
            .with(|s| s.as_ref().is_some_and(|sess| sess.tube.allowed))
    });

    let ready = Signal::derive(move || data.with(|d| matches!(d, Some(Ok(_)))));
    use_scroll_restoration(cache, route_key.clone(), ready);

    Effect::new(move |_| {
        let rev = reload.get();
        let target = artist_id.get_value();
        let cur_lib_rev = cache.library_rev();
        let existing = cache.get_artist_page(&target);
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
            let url = format!("/api/hub/music/artists/{}", encode_uri_component(&target));
            if let Some(res) = get_json_cancellable::<MusicArtistPage>(&url, &c).await {
                match res {
                    Ok(page) => {
                        cache.put_artist_page(target, page.clone());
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

    let active_artist_id = id.clone();
    let is_active_artist = Memo::new(move |_| is_artist_current(music, &active_artist_id));
    let is_playing_artist =
        Memo::new(move |_| is_active_artist.get() && music.is_some_and(|m| m.playing.get()));

    let open_see_all = Callback::new({
        let rk = route_key.clone();
        move |(shelf, token): (MusicShelf, Option<MusicSectionToken>)| {
            let initial_base = SeeAllShelfState {
                title: shelf.title.clone(),
                shelf: shelf.clone(),
            };
            cache.set_see_all(rk.clone(), Some(initial_base.clone()));
            let has_tok = token.is_some();
            see_all_state.set(Some(ArtistSeeAllState {
                base: initial_base,
                next_cursor: None,
                loading_more: has_tok,
            }));

            if let Some(tok) = token {
                let target = artist_id.get_value();
                let sc = section_canceler.get_value();
                let rk_done = rk.clone();
                spawn_local(async move {
                    let url = format!(
                        "/api/hub/music/artists/{}/section?token={}",
                        encode_uri_component(&target),
                        encode_uri_component(tok.as_str())
                    );
                    if let Some(res) = get_json_cancellable::<MusicShelfPage>(&url, &sc).await {
                        match res {
                            Ok(sec_page) => {
                                let merged_shelf =
                                    sec_page.shelves.into_iter().next().unwrap_or(shelf);
                                let next_base = SeeAllShelfState {
                                    title: if merged_shelf.title.is_empty() {
                                        sec_page.title.unwrap_or_else(|| "All".to_string())
                                    } else {
                                        merged_shelf.title.clone()
                                    },
                                    shelf: merged_shelf,
                                };
                                cache.set_see_all(rk_done, Some(next_base.clone()));
                                let _ = see_all_state.try_set(Some(ArtistSeeAllState {
                                    base: next_base,
                                    next_cursor: sec_page.next_cursor,
                                    loading_more: false,
                                }));
                            }
                            Err(err) => {
                                let _ = see_all_state.try_update(|slot| {
                                    if let Some(st) = slot {
                                        st.loading_more = false;
                                    }
                                });
                                app.show_toast("bad", &err.message);
                            }
                        }
                    }
                });
            }
        }
    });

    let load_more_see_all = Callback::new({
        let rk = route_key.clone();
        move |_| {
            let Some(cur) = see_all_state.get_untracked() else {
                return;
            };
            let Some(cursor) = cur.next_cursor.clone() else {
                return;
            };
            if cur.loading_more {
                return;
            }
            see_all_state.update(|slot| {
                if let Some(st) = slot {
                    st.loading_more = true;
                }
            });
            let target = artist_id.get_value();
            let sc = section_canceler.get_value();
            let rk_done = rk.clone();
            spawn_local(async move {
                let url = format!(
                    "/api/hub/music/artists/{}/section?cursor={}",
                    encode_uri_component(&target),
                    encode_uri_component(&cursor)
                );
                if let Some(res) = get_json_cancellable::<MusicShelfPage>(&url, &sc).await {
                    match res {
                        Ok(more) => {
                            let new_items: Vec<MusicItem> =
                                more.shelves.into_iter().flat_map(|s| s.items).collect();
                            let _ = see_all_state.try_update(|slot| {
                                if let Some(st) = slot {
                                    st.base.shelf.items.extend(new_items);
                                    st.next_cursor = more.next_cursor;
                                    st.loading_more = false;
                                    cache.set_see_all(rk_done.clone(), Some(st.base.clone()));
                                }
                            });
                        }
                        Err(err) => {
                            let _ = see_all_state.try_update(|slot| {
                                if let Some(st) = slot {
                                    st.loading_more = false;
                                }
                            });
                            app.show_toast("bad", &err.message);
                        }
                    }
                }
            });
        }
    });

    let close_see_all = Callback::new({
        let rk = route_key.clone();
        move |_| {
            section_canceler.with_value(RequestCanceler::abort);
            cache.set_see_all(rk.clone(), None);
            see_all_state.set(None);
        }
    });

    let on_artist_summary_updated = Callback::new(move |updated: MusicArtistSummary| {
        let target = artist_id.get_value();
        data.update(|slot| {
            if let Some(Ok(p)) = slot {
                p.artist.in_library = updated.in_library;
                p.artist.favorite = updated.favorite;
                cache.put_artist_page(target.clone(), p.clone());
            }
        });
    });

    view! {
        {move || {
            if let Some(sa) = see_all_state.get() {
                let artist_name = data
                    .with_untracked(|d| {
                        d.as_ref()
                            .and_then(|r| r.as_ref().ok())
                            .map(|p| p.artist.name.clone())
                    })
                    .unwrap_or_else(|| "Artist".to_string());
                let loading_sig = Signal::derive(move || {
                    see_all_state.with(|s| s.as_ref().is_some_and(|st| st.loading_more))
                });
                let has_more_sig = Signal::derive(move || {
                    see_all_state.with(|s| s.as_ref().is_some_and(|st| st.next_cursor.is_some()))
                });
                return view! {
                    <BrowseSeeAllView
                        back_label=artist_name
                        title=sa.base.title
                        shelf=sa.base.shelf
                        years=true
                        loading_more=loading_sig
                        has_more=has_more_sig
                        on_load_more=load_more_see_all
                        on_back=close_see_all
                    />
                }.into_any();
            }

            let rk = route_key.clone();
            view! {
                <section class="mu-section mu-br-artist">
                    <MusicBackLink />

                    {move || match data.get() {
                        None => view! { <MusicLoading kind=MusicLoadingKind::Artist /> }.into_any(),
                        Some(Err(msg)) => view! {
                            <BrowseErrorView
                                message=msg
                                online=online
                                entity_kind="artist"
                                on_retry=Callback::new(move |_| reload.update(|v| *v += 1))
                            />
                        }.into_any(),
                        Some(Ok(page)) => {
                            let artist = page.artist.clone();
                            let portrait = artist.art.clone().or_else(|| page.banner.clone());

                            let top_tracks = extract_artist_top_tracks(&page);
                            let organized = organize_artist_shelves(&page, tube_allowed.get());

                            let station_id = artist.id.clone();
                            let play_artist_id = artist.id.clone();
                            let lib_artist_id = artist.id.clone();
                            let fav_artist_id = artist.id.clone();
                            let in_library = artist.in_library;
                            let is_fav = artist.favorite;
                            let fav_label = artist.name.clone();
                            let artist_for_menu = artist.clone();
                            let menu_key = format!("artist_head:{}", artist.id);

                            let listeners = normalize_artist_subtitle(
                                page.listeners_text
                                    .as_deref()
                                    .or(artist.subtitle.as_deref()),
                            );
                            let bio = page.bio.clone().filter(|b| !b.trim().is_empty());

                            let latest_album = organized.latest_album;
                            let mut shelves = organized.shelves;
                            let spotlight_top_songs = if latest_album.is_some()
                                && shelves
                                    .first()
                                    .is_some_and(|s| s.style == MusicShelfStyle::SongRows)
                            {
                                Some(shelves.remove(0))
                            } else {
                                None
                            };
                            let has_spotlight_songs = spotlight_top_songs.is_some();
                            let rk_inner = rk.clone();

                            view! {
                                <>
                                    <header class="mu-detail-head mu-br-artist-hero-body">
                                        // The round portrait artists have everywhere, also when
                                        // YouTube only has a wide photo.
                                        <MusicArtwork
                                            art=portrait
                                            alt=artist.name.clone()
                                            size=240
                                            shape=MusicArtworkShape::Circle
                                        />
                                            <div class="mu-detail-meta">
                                                <h1 class="mu-page-title mu-detail-title mu-br-artist-name">{artist.name.clone()}</h1>
                                                {listeners.map(|sub| view! {
                                                    <p class="mu-detail-facts">{sub}</p>
                                                })}

                                                <div class="mu-detail-actions">
                                                    <button
                                                        type="button"
                                                        class="af-v2-btn-primary"
                                                        on:click=move |_| {
                                                            if let Some(m) = music {
                                                                if is_active_artist.get_untracked() {
                                                                    m.toggle();
                                                                } else if !top_tracks.is_empty() {
                                                                    m.play_now(
                                                                        top_tracks.clone(),
                                                                        0,
                                                                        format!("artist:{play_artist_id}"),
                                                                    );
                                                                } else {
                                                                    m.start_station(MusicStationSeed::Artist(
                                                                        play_artist_id.clone(),
                                                                    ));
                                                                }
                                                            }
                                                        }
                                                    >
                                                        {play_pause_label(is_playing_artist)}
                                                    </button>

                                                    <button
                                                        type="button"
                                                        class="af-v2-btn"
                                                        on:click=move |_| {
                                                            if let Some(m) = music {
                                                                m.start_station(MusicStationSeed::Artist(
                                                                    station_id.clone(),
                                                                ));
                                                            }
                                                        }
                                                    >
                                                        <Icon name=IconName::Radio class="af-icon--sm" />
                                                        <span>"Station"</span>
                                                    </button>

                                                    <button
                                                        type="button"
                                                        class="af-v2-btn mu-br-compact-icon-btn"
                                                        disabled=move || lib_busy.get()
                                                        aria-pressed=in_library.to_string()
                                                        aria-label=if in_library {
                                                            "Remove artist from Library"
                                                        } else {
                                                            "Add artist to Library"
                                                        }
                                                        title=if in_library {
                                                            "In Library"
                                                        } else {
                                                            "Add to Library"
                                                        }
                                                        on:click=move |_| {
                                                            let removing = in_library;
                                                            let aid = lib_artist_id.clone();
                                                            lib_busy.set(true);
                                                            spawn_local(async move {
                                                                let url = format!("/api/hub/music/library/artists/{}", encode_uri_component(&aid));
                                                                let res = if removing {
                                                                    api_delete::<serde_json::Value>(&url).await.map(|_| false)
                                                                } else {
                                                                    api_put::<serde_json::Value, MusicArtistSummary>(&url, &serde_json::json!({}))
                                                                        .await
                                                                        .map(|a| a.in_library)
                                                                };
                                                                let _ = lib_busy.try_set(false);
                                                                match res {
                                                                    Ok(next_in_lib) => {
                                                                        let _ = data.try_update(|slot| {
                                                                            if let Some(Ok(p)) = slot {
                                                                                p.artist.in_library = next_in_lib;
                                                                                cache.put_artist_page(aid.clone(), p.clone());
                                                                            }
                                                                        });
                                                                        app.show_toast(
                                                                            "ok",
                                                                            if next_in_lib { "Added artist to Library." } else { "Removed artist from Library." },
                                                                        );
                                                                    }
                                                                    Err(err) => app.show_toast("bad", &err.message),
                                                                }
                                                            });
                                                        }
                                                    >
                                                        {library_label(in_library, false)}
                                                    </button>

                                                    <FavoriteButton
                                                        favorite=Signal::derive(move || is_fav)
                                                        label=fav_label
                                                        on_toggle=Callback::new(move |next_fav: bool| {
                                                            if fav_busy.get_untracked() {
                                                                return;
                                                            }
                                                            let aid = fav_artist_id.clone();
                                                            fav_busy.set(true);
                                                            spawn_local(async move {
                                                                let url = format!("/api/hub/music/artists/{}/favorite", encode_uri_component(&aid));
                                                                let res = api_put::<MusicEntityFavoriteRequest, MusicArtistSummary>(
                                                                    &url,
                                                                    &MusicEntityFavoriteRequest { favorite: next_fav },
                                                                ).await;
                                                                let _ = fav_busy.try_set(false);
                                                                match res {
                                                                    Ok(server_art) => {
                                                                        let _ = data.try_update(|slot| {
                                                                            if let Some(Ok(p)) = slot {
                                                                                p.artist.favorite = server_art.favorite;
                                                                                p.artist.in_library = server_art.in_library;
                                                                                cache.put_artist_page(aid.clone(), p.clone());
                                                                            }
                                                                        });
                                                                        app.show_toast(
                                                                            "ok",
                                                                            if next_fav { "Added to Favorites." } else { "Removed from Favorites." },
                                                                        );
                                                                    }
                                                                    Err(err) => app.show_toast("bad", &err.message),
                                                                }
                                                            });
                                                        })
                                                    />

                                                    <BrowseEntityMenu
                                                        entity=BrowseEntity::Artist(artist_for_menu)
                                                        menu_key=menu_key
                                                        on_artist_updated=on_artist_summary_updated
                                                    />
                                                </div>
                                            </div>
                                    </header>

                                    {latest_album.map(|latest| {
                                        let ess_href = format!("/music/album/{}", encode_uri_component(&latest.id));
                                        let ess_meta = match latest.year {
                                            Some(y) => format!("{} · {y}", latest.kind.label()),
                                            None => latest.kind.label().to_string(),
                                        };
                                        let latest_id = latest.id.clone();
                                        let latest_active = Memo::new(move |_| is_album_current(music, &latest_id));
                                        let latest_section = view! {
                                            <section class="mu-shelf mu-br-shelf" data-shelf-id="artist_latest">
                                                <MusicSectionHead title="Latest Release" />
                                                <a
                                                    href=ess_href.clone()
                                                    class="mu-br-essential-card"
                                                    class=("mu-br-card--active", move || latest_active.get())
                                                    on:click=crate::pages::tube_views::go(app, ess_href)
                                                >
                                                    <span class="mu-br-essential-cover">
                                                        <MusicArtwork
                                                            art=latest.art.clone()
                                                            alt=latest.title.clone()
                                                            size=120
                                                            shape=MusicArtworkShape::Square
                                                        />
                                                        <CardPlayingMark active=latest_active />
                                                    </span>
                                                    <span class="mu-br-essential-copy">
                                                        <CardTitle title=latest.title explicit=latest.explicit />
                                                        <span class="mu-card-sub">{ess_meta}</span>
                                                    </span>
                                                </a>
                                            </section>
                                        };
                                        if let Some(top_songs) = spotlight_top_songs {
                                            let rk_top = rk_inner.clone();
                                            view! {
                                                <div class="mu-br-artist-spotlight">
                                                    {latest_section}
                                                    <BrowseShelf
                                                        shelf=top_songs
                                                        route_key=rk_top
                                                        songs_by_album=true
                                                        on_see_all=open_see_all
                                                    />
                                                </div>
                                            }.into_any()
                                        } else {
                                            latest_section.into_any()
                                        }
                                    })}

                                    {if shelves.is_empty() && !has_spotlight_songs {
                                        view! {
                                            <MusicEmptyState
                                                icon=IconName::Mic2
                                                title="No releases yet"
                                                hint="Search for songs by this artist, or start their station."
                                            />
                                        }.into_any()
                                    } else {
                                        view! {
                                            <>
                                                {shelves.into_iter().map(|shelf| view! {
                                                    <BrowseShelf
                                                        shelf=shelf
                                                        route_key=rk_inner.clone()
                                                        years=true
                                                        songs_by_album=true
                                                        on_see_all=open_see_all
                                                    />
                                                }).collect_view()}
                                            </>
                                        }.into_any()
                                    }}

                                    {bio.map(|bio_text| view! {
                                        <section class="mu-shelf mu-br-about" aria-label=format!("About {}", artist.name)>
                                            <MusicSectionHead title=format!("About {}", artist.name) />
                                            <MoreText text=bio_text long=true />
                                        </section>
                                    })}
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

    #[test]
    fn splits_combined_albums_and_singles_and_extracts_music_videos() {
        let page = MusicArtistPage {
            artist: MusicArtistSummary {
                id: "art_01".to_string(),
                name: "The Midnight Signal".to_string(),
                ..Default::default()
            },
            shelves: vec![
                MusicShelf {
                    id: "top".to_string(),
                    title: "Top Songs".to_string(),
                    style: MusicShelfStyle::SongRows,
                    items: vec![MusicItem::Track(MusicTrack {
                        track_ref: "trk_1".to_string(),
                        title: "Beacon".to_string(),
                        music_video_id: Some("mcdAurora01".to_string()),
                        ..Default::default()
                    })],
                    ..Default::default()
                },
                MusicShelf {
                    id: "rel".to_string(),
                    title: "Albums & Releases".to_string(),
                    style: MusicShelfStyle::Cards,
                    items: vec![
                        MusicItem::Album(MusicAlbumSummary {
                            id: "a1".to_string(),
                            title: "Frequency Atlas".to_string(),
                            kind: MusicAlbumKind::Album,
                            year: Some(2026),
                            ..Default::default()
                        }),
                        MusicItem::Album(MusicAlbumSummary {
                            id: "a2".to_string(),
                            title: "Blue Hour Static".to_string(),
                            kind: MusicAlbumKind::Single,
                            year: Some(2026),
                            ..Default::default()
                        }),
                    ],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let org = organize_artist_shelves(&page, true);
        assert_eq!(org.latest_album.as_ref().map(|a| a.id.as_str()), Some("a1"));
        let titles: Vec<&str> = org.shelves.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(
            titles,
            vec!["Top Songs", "Albums", "Singles & EPs", "Music Videos"]
        );

        let org_no_tube = organize_artist_shelves(&page, false);
        let titles_no_tube: Vec<&str> = org_no_tube
            .shelves
            .iter()
            .map(|s| s.title.as_str())
            .collect();
        assert_eq!(titles_no_tube, vec!["Top Songs", "Albums", "Singles & EPs"]);
    }
}
