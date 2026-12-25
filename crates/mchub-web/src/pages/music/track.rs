//! `/music/track/{id}` Track detail page (hero, live synced lyrics with tap-to-seek,
//! song credits, share to chat, and related music shelves).

use futures::future::join3;
use leptos::prelude::*;
use mchub_models::{
    music_chat_media_id, MediaKind, MediaRef, MusicCredits, MusicLyricLine, MusicLyrics,
    MusicSectionToken, MusicShelf, MusicShelfPage, MusicTrack, MusicTrackFavoriteRequest,
};
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    api_delete, api_put, encode_uri_component, get_json_cancellable, RequestCanceler,
};
use crate::icons::{Icon, IconName};
use crate::music::components::{
    format_duration_ms, FavoriteButton, MusicArtwork, MusicArtworkShape, MusicBackLink, TrackMenu,
};
use crate::music::state::{music_ctx, MusicStationSeed, MusicUiContext};
use crate::music::ui::{MusicLoading, MusicLoadingKind, MusicSectionHead};
use crate::pages::music::get_info::FindReplacementModal;
use crate::pages::music::home::browse::{
    artist_links, classify_error_message, is_track_current, library_label, play_pause_label,
    use_browse_cache, use_online_signal, use_scroll_restoration, BrowseCache, BrowseErrorView,
    BrowseSeeAllView, BrowseShelf, DetailHead, SeeAllShelfState,
};

/// Finds the currently active lyric line index for a synced track given playback position in ms.
pub(crate) fn active_lyric_index(lines: &[MusicLyricLine], position_ms: u64) -> Option<usize> {
    let mut best: Option<usize> = None;
    for (i, line) in lines.iter().enumerate() {
        if let Some(start) = line.start_ms {
            if position_ms >= start {
                if let Some(end) = line.end_ms {
                    if position_ms <= end {
                        return Some(i);
                    }
                }
                best = Some(i);
            } else {
                break;
            }
        }
    }
    best
}

fn resolve_known_track(
    music: Option<MusicUiContext>,
    cache: BrowseCache,
    track_ref: &str,
) -> Option<MusicTrack> {
    if let Some(m) = music {
        if let Some(t) = m
            .credits_track
            .with(|ct| ct.as_ref().filter(|t| t.track_ref == track_ref).cloned())
        {
            return Some(t);
        }
        if let Some(t) = m.queue.with(|q| {
            q.items
                .iter()
                .find(|e| {
                    e.track.track_ref == track_ref
                        || e.track
                            .video_id
                            .as_deref()
                            .is_some_and(|v| format!("yt:{v}") == track_ref)
                })
                .map(|e| e.track.clone())
        }) {
            return Some(t);
        }
    }
    cache.lookup_cached_track(track_ref)
}

fn build_lyrics_share_body(title: &str, artist: &str, lines: &[MusicLyricLine]) -> String {
    let excerpt: String = lines
        .iter()
        .take(4)
        .map(|l| format!("> {}", l.text.trim()))
        .collect::<Vec<_>>()
        .join("\n");
    if artist.is_empty() {
        format!("{excerpt}\n— {title}")
    } else {
        format!("{excerpt}\n— {title}, {artist}")
    }
}

/// One line for a part of the page that did not load; the rest of the page stays.
fn quiet_retry(text: &'static str, reload: RwSignal<u64>) -> impl IntoView {
    view! {
        <p class="mu-br-quiet">
            {text}
            " "
            <button
                type="button"
                class="mu-inline-link mu-br-more-btn"
                on:click=move |_| reload.update(|v| *v += 1)
            >
                "Try Again"
            </button>
        </p>
    }
}

#[component]
pub fn MusicTrackPage(track_ref: String) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();
    let cache = use_browse_cache();
    let online = use_online_signal();

    let tref = StoredValue::new(track_ref.clone());
    let route_key = format!("/music/track/{track_ref}");
    let rel_cache_key = format!("track_rel:{track_ref}");

    let track_meta = RwSignal::new(resolve_known_track(music, cache, &track_ref));
    let lyrics = RwSignal::new(cache.get_lyrics(&track_ref).map(|c| Ok(c.value)));
    let credits = RwSignal::new(cache.get_credits(&track_ref).map(|c| Ok(c.value)));
    let related = RwSignal::new(cache.get_shelf_page(&rel_cache_key).map(|c| Ok(c.value)));
    let see_all_view = RwSignal::new(cache.get_see_all(&route_key));
    let lib_busy = RwSignal::new(false);
    let fav_busy = RwSignal::new(false);
    let reload = RwSignal::new(0u64);

    // Upgrade track metadata reactively once async queue or credits_track hydrates on cold load.
    Effect::new(move |_| {
        let r = tref.get_value();
        let found = resolve_known_track(music, cache, &r);
        if track_meta.with_untracked(Option::is_none) {
            if let Some(t) = found {
                cache.index_track(&t);
                track_meta.set(Some(t));
            }
        }
    });

    // Opened from a shared link or a pasted address: nothing on this device knows the song yet.
    let meta_error = RwSignal::new(None::<String>);
    let m_canceler = StoredValue::new_local(RequestCanceler::new());
    Effect::new(move |_| {
        reload.track();
        if track_meta.with_untracked(Option::is_some) {
            return;
        }
        meta_error.set(None);
        let url = format!(
            "/api/hub/music/tracks/{}",
            encode_uri_component(&tref.get_value())
        );
        let canceler = m_canceler.get_value();
        spawn_local(async move {
            let Some(res) = get_json_cancellable::<MusicTrack>(&url, &canceler).await else {
                return;
            };
            match res {
                Ok(t) => {
                    // The queue may have answered first; its copy is the one already on screen.
                    if track_meta.try_with_untracked(Option::is_none) == Some(true) {
                        cache.index_track(&t);
                        track_meta.set(Some(t));
                    }
                }
                Err(err) => {
                    let is_on = online.try_get_untracked().unwrap_or(true);
                    let _ = meta_error.try_set(Some(classify_error_message(&err, is_on)));
                }
            }
        });
    });

    let l_canceler = StoredValue::new_local(RequestCanceler::new());
    let c_canceler = StoredValue::new_local(RequestCanceler::new());
    let r_canceler = StoredValue::new_local(RequestCanceler::new());
    on_cleanup(move || {
        m_canceler.with_value(RequestCanceler::abort);
        l_canceler.with_value(RequestCanceler::abort);
        c_canceler.with_value(RequestCanceler::abort);
        r_canceler.with_value(RequestCanceler::abort);
    });

    let tube_allowed = Memo::new(move |_| {
        app.session
            .with(|s| s.as_ref().is_some_and(|sess| sess.tube.allowed))
    });

    let ready = Signal::derive(move || {
        lyrics.with(Option::is_some)
            || credits.with(Option::is_some)
            || related.with(Option::is_some)
    });
    use_scroll_restoration(cache, route_key.clone(), ready);

    // Fetch lyrics, credits, and related shelves in parallel without swallowing errors.
    Effect::new(move |_| {
        let rev = reload.get();
        let r = tref.get_value();
        let rck = format!("track_rel:{r}");
        let need_lyrics = rev > 0 || cache.get_lyrics(&r).is_none();
        let need_credits = rev > 0 || cache.get_credits(&r).is_none();
        let need_related = rev > 0 || cache.get_shelf_page(&rck).is_none();

        if !need_lyrics && !need_credits && !need_related {
            return;
        }
        let lc = l_canceler.get_value();
        let cc = c_canceler.get_value();
        let rc = r_canceler.get_value();

        spawn_local(async move {
            let enc = encode_uri_component(&r);
            let l_url = format!("/api/hub/music/tracks/{enc}/lyrics");
            let c_url = format!("/api/hub/music/tracks/{enc}/credits");
            let r_url = format!("/api/hub/music/tracks/{enc}/related");

            let f_l = async {
                if need_lyrics {
                    get_json_cancellable::<MusicLyrics>(&l_url, &lc).await
                } else {
                    None
                }
            };
            let f_c = async {
                if need_credits {
                    get_json_cancellable::<MusicCredits>(&c_url, &cc).await
                } else {
                    None
                }
            };
            let f_r = async {
                if need_related {
                    get_json_cancellable::<MusicShelfPage>(&r_url, &rc).await
                } else {
                    None
                }
            };

            let (l_res, c_res, r_res) = join3(f_l, f_c, f_r).await;
            let is_on = online.try_get_untracked().unwrap_or(true);

            if let Some(res) = l_res {
                match res {
                    Ok(val) => {
                        cache.put_lyrics(r.clone(), val.clone());
                        let _ = lyrics.try_set(Some(Ok(val)));
                    }
                    Err(err) => {
                        let _ = lyrics.try_set(Some(Err(classify_error_message(&err, is_on))));
                    }
                }
            }
            if let Some(res) = c_res {
                match res {
                    Ok(val) => {
                        cache.put_credits(r.clone(), val.clone());
                        let _ = credits.try_set(Some(Ok(val)));
                    }
                    Err(err) => {
                        let _ = credits.try_set(Some(Err(classify_error_message(&err, is_on))));
                    }
                }
            }
            if let Some(res) = r_res {
                match res {
                    Ok(val) => {
                        cache.put_shelf_page(rck, val.clone());
                        let _ = related.try_set(Some(Ok(val)));
                    }
                    Err(err) => {
                        let _ = related.try_set(Some(Err(classify_error_message(&err, is_on))));
                    }
                }
            }
        });
    });

    let active_ref = track_ref.clone();
    let is_active_track = Memo::new(move |_| is_track_current(music, &active_ref));
    let is_playing_track =
        Memo::new(move |_| is_active_track.get() && music.is_some_and(|m| m.playing.get()));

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

    let on_track_state_change = Callback::new(move |updated: MusicTrack| {
        cache.index_track(&updated);
        track_meta.set(Some(updated));
    });

    let replace_track = RwSignal::new(None::<MusicTrack>);
    let on_replaced = Callback::new(move |updated: MusicTrack| {
        let same_song = tref.with_value(|t| *t == updated.track_ref);
        let href = format!("/music/track/{}", encode_uri_component(&updated.track_ref));
        on_track_state_change.run(updated);
        if !same_song {
            app.navigate(&href);
        }
    });

    view! {
        <FindReplacementModal track=replace_track on_replaced=on_replaced />
        {move || {
            if let Some(sa) = see_all_view.get() {
                return view! {
                    <BrowseSeeAllView
                        back_label=track_meta
                            .get_untracked()
                            .map_or_else(|| "Song".to_string(), |t| t.title)
                        title=sa.title
                        shelf=sa.shelf
                        on_back=close_see_all
                    />
                }.into_any();
            }

            let rk = route_key.clone();
            let trk_opt = track_meta.get();
            let cr_opt = credits.get().and_then(|r| r.ok());
            if trk_opt.is_none() {
                return view! {
                    <section class="mu-section mu-br-track">
                        <MusicBackLink />
                        {move || match meta_error.get() {
                            None => view! { <MusicLoading kind=MusicLoadingKind::Detail /> }.into_any(),
                            Some(msg) => view! {
                                <BrowseErrorView
                                    message=msg
                                    online=online
                                    entity_kind="song"
                                    on_retry=Callback::new(move |_| reload.update(|v| *v += 1))
                                />
                            }.into_any(),
                        }}
                    </section>
                }.into_any();
            }

            let display_title = trk_opt.as_ref().map(|t| t.title.clone()).unwrap_or_default();
            let fallback_performer = cr_opt.as_ref().and_then(|c| {
                c.sections
                    .iter()
                    .find(|s| s.role.to_ascii_lowercase().contains("perform"))
                    .and_then(|s| (!s.names.is_empty()).then(|| s.names.join(", ")))
            });
            let art = trk_opt.as_ref().and_then(|t| t.art.clone());
            let explicit = trk_opt.as_ref().is_some_and(|t| t.explicit);
            let unavailable = trk_opt.as_ref().is_some_and(|t| t.state.unavailable);
            let in_library = trk_opt.as_ref().is_some_and(|t| t.state.in_library);
            let is_fav = trk_opt.as_ref().is_some_and(|t| t.state.favorite);
            let mv_id = trk_opt.as_ref().and_then(|t| t.music_video_id.clone());
            let artists = trk_opt
                .as_ref()
                .map(|t| t.artists.clone())
                .unwrap_or_default();
            let album_ref = trk_opt.as_ref().and_then(|t| t.album.clone());

            let facts = {
                let mut parts: Vec<String> = Vec::new();
                if let Some(ref t) = trk_opt {
                    if let Some(ref g) = t.genre {
                        if !g.trim().is_empty() {
                            parts.push(g.clone());
                        }
                    }
                    if let Some(y) = t.year {
                        parts.push(y.to_string());
                    }
                    if let Some(ms) = t.duration_ms {
                        parts.push(format_duration_ms(ms));
                    }
                    if let Some(ref plays) = t.plays_text {
                        if !plays.trim().is_empty() {
                            parts.push(plays.clone());
                        }
                    }
                }
                parts.join(" · ")
            };

            let playable_track = trk_opt.clone().unwrap_or_else(|| MusicTrack {
                track_ref: tref.get_value(),
                title: display_title.clone(),
                ..Default::default()
            });
            let trk_for_play = playable_track.clone();
            let trk_for_menu = playable_track.clone();
            let trk_for_share = playable_track.clone();
            let trk_for_lib = playable_track.clone();
            let trk_for_fav = playable_track.clone();
            let station_ref = tref.get_value();
            let share_title = display_title.clone();
            let share_artist = trk_opt
                .as_ref()
                .map(MusicTrack::artist_display)
                .or(fallback_performer.clone())
                .unwrap_or_default();

            let by_names = if !artists.is_empty() {
                Some(artist_links(artists))
            } else {
                fallback_performer.map(|name| name.into_any())
            };
            let from_album = album_ref.map(|alb| {
                let name = match alb.id {
                    Some(id) => {
                        let href = format!("/music/album/{}", encode_uri_component(&id));
                        view! {
                            <a
                                href=href.clone()
                                class="mu-inline-link"
                                on:click=crate::pages::tube_views::go(app, href)
                            >
                                {alb.name}
                            </a>
                        }
                        .into_any()
                    }
                    None => alb.name.into_any(),
                };
                view! { <p class="mu-detail-from">"From " {name}</p> }
            });
            let by = view! { {by_names} {from_album} }.into_any();

            view! {
                <section class="mu-section mu-br-track">
                    <MusicBackLink />

                    <DetailHead
                        cover=view! {
                            <MusicArtwork
                                art=art
                                alt=display_title.clone()
                                size=240
                                shape=MusicArtworkShape::Square
                                class="mu-br-track-art"
                            />
                        }.into_any()
                        title=display_title.clone()
                        explicit=explicit
                        by=by
                        facts=facts
                        class="mu-br-track-head"
                    >
                                <button
                                    type="button"
                                    class="af-v2-btn-primary"
                                    disabled=unavailable
                                    on:click=move |_| {
                                        if let Some(m) = music {
                                            if is_active_track.get_untracked() {
                                                m.toggle();
                                            } else {
                                                m.play_now(vec![trk_for_play.clone()], 0, "track:detail");
                                            }
                                        }
                                    }
                                >
                                    {play_pause_label(is_playing_track)}
                                </button>

                                <button
                                    type="button"
                                    class="af-v2-btn"
                                    on:click=move |_| {
                                        if let Some(m) = music {
                                            m.start_station(MusicStationSeed::Track(station_ref.clone()));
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
                                        "Remove song from Library"
                                    } else {
                                        "Add song to Library"
                                    }
                                    title=if in_library {
                                        "In Library"
                                    } else {
                                        "Add to Library"
                                    }
                                    on:click=move |_| {
                                        let removing = in_library;
                                        let mut updated = trk_for_lib.clone();
                                        let url = format!(
                                            "/api/hub/music/library/tracks/{}",
                                            encode_uri_component(&updated.track_ref)
                                        );
                                        lib_busy.set(true);
                                        spawn_local(async move {
                                            let res = if removing {
                                                api_delete::<serde_json::Value>(&url).await
                                            } else {
                                                api_put::<serde_json::Value, serde_json::Value>(&url, &serde_json::json!({})).await
                                            };
                                            let _ = lib_busy.try_set(false);
                                            match res {
                                                Ok(_) => {
                                                    updated.state.in_library = !removing;
                                                    cache.index_track(&updated);
                                                    let _ = track_meta.try_set(Some(updated));
                                                    app.show_toast(
                                                        "ok",
                                                        if removing { "Removed from Library." } else { "Added to Library." },
                                                    );
                                                }
                                                Err(e) => app.show_toast("bad", &e.message),
                                            }
                                        });
                                    }
                                >
                                    {library_label(in_library, false)}
                                </button>

                                {move || tube_allowed.get().then(|| mv_id.clone().map(|vid| {
                                    let watch_href = format!("/watch?v={}", encode_uri_component(&vid));
                                    view! {
                                        <a
                                            href=watch_href.clone()
                                            class="af-v2-icon-btn mu-track-video-btn"
                                            data-variant="ghost"
                                            aria-label="Watch Music Video"
                                            title="Music Video"
                                            on:click=crate::pages::tube_views::go(app, watch_href)
                                        >
                                            <Icon name=IconName::Video class="af-icon--sm" />
                                        </a>
                                    }
                                }))}

                                <FavoriteButton
                                    favorite=Signal::derive(move || is_fav)
                                    label=display_title.clone()
                                    on_toggle=Callback::new(move |next_fav: bool| {
                                        if fav_busy.get_untracked() {
                                            return;
                                        }
                                        let mut updated = trk_for_fav.clone();
                                        let url = format!(
                                            "/api/hub/music/tracks/{}/favorite",
                                            encode_uri_component(&updated.track_ref)
                                        );
                                        fav_busy.set(true);
                                        spawn_local(async move {
                                            let res = api_put::<MusicTrackFavoriteRequest, serde_json::Value>(
                                                &url,
                                                &MusicTrackFavoriteRequest { favorite: next_fav },
                                            ).await;
                                            let _ = fav_busy.try_set(false);
                                            match res {
                                                Ok(_) => {
                                                    updated.state.favorite = next_fav;
                                                    cache.index_track(&updated);
                                                    let _ = track_meta.try_set(Some(updated));
                                                    app.show_toast(
                                                        "ok",
                                                        if next_fav { "Added to Favorites." } else { "Removed from Favorites." },
                                                    );
                                                }
                                                Err(e) => app.show_toast("bad", &e.message),
                                            }
                                        });
                                    })
                                />

                                <TrackMenu
                                    track=trk_for_menu
                                    menu_key=format!("track_page:{}", tref.get_value())
                                    on_state_change=on_track_state_change
                                    on_replace=Callback::new(move |t| replace_track.set(Some(t)))
                                />
                    </DetailHead>

                    {unavailable.then(|| {
                        let song = trk_opt.clone();
                        view! {
                            <div class="mu-br-unavailable">
                                <span>"This song is not available right now."</span>
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm"
                                    on:click=move |_| replace_track.set(song.clone())
                                >
                                    <Icon name=IconName::Search class="af-icon--sm" />
                                    <span>"Find Replacement"</span>
                                </button>
                            </div>
                        }
                    })}

                    <div class="mu-br-track-columns">
                        <section class="mu-shelf mu-br-lyrics-panel" aria-label="Lyrics">
                            <MusicSectionHead title="Lyrics">
                                {move || {
                                    let lines_opt = lyrics.with(|l| {
                                        l.as_ref()
                                            .and_then(|r| r.as_ref().ok())
                                            .filter(|x| !x.lines.is_empty())
                                            .map(|x| x.lines.clone())
                                    });
                                    let st = share_title.clone();
                                    let sa = share_artist.clone();
                                    let ts = trk_for_share.clone();
                                    lines_opt.map(|lines| view! {
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            on:click=move |_| {
                                                let body = build_lyrics_share_body(&st, &sa, &lines);
                                                let media_ref = MediaRef {
                                                    item_id: music_chat_media_id("track", &ts.track_ref),
                                                    title: ts.title.clone(),
                                                    kind: MediaKind::Music,
                                                    subtitle: (!sa.is_empty()).then_some(sa.clone()),
                                                    year: ts.year.map(u32::from),
                                                    tmdb_id: None,
                                                };
                                                app.open_discuss_with_media_ref_and_body(media_ref, Some(body));
                                            }
                                        >
                                            <Icon name=IconName::Share2 class="af-icon--sm" />
                                            <span>"Share Lyrics"</span>
                                        </button>
                                    })
                                }}
                            </MusicSectionHead>

                            {move || match lyrics.get() {
                                None => view! { <p class="mu-br-quiet">"Loading lyrics…"</p> }.into_any(),
                                Some(Err(_)) => quiet_retry("Could not load the lyrics.", reload).into_any(),
                                Some(Ok(l)) if l.lines.is_empty() => view! {
                                    <p class="mu-br-quiet">"No lyrics for this song."</p>
                                }.into_any(),
                                Some(Ok(l)) => {
                                    let synced = l.synced;
                                    let lines_for_idx = StoredValue::new(l.lines.clone());
                                    let trk_seek = playable_track.clone();
                                    let active_idx = Memo::new(move |_| {
                                        if !synced || !is_active_track.get() {
                                            return None;
                                        }
                                        let pos = music.map(|m| m.position_ms.get()).unwrap_or(0);
                                        lines_for_idx.with_value(|ls| active_lyric_index(ls, pos))
                                    });

                                    view! {
                                        <div class="mu-br-lyrics-card">
                                            {l.lines.into_iter().enumerate().map(|(i, line)| {
                                                let start_ms = line.start_ms;
                                                let ts = trk_seek.clone();
                                                if synced && start_ms.is_some() {
                                                    let ms = start_ms.unwrap_or(0);
                                                    view! {
                                                        <button
                                                            type="button"
                                                            class=move || {
                                                                if active_idx.get() == Some(i) {
                                                                    "mu-br-lyric-line mu-br-lyric-line--synced mu-br-lyric-line--active"
                                                                } else {
                                                                    "mu-br-lyric-line mu-br-lyric-line--synced"
                                                                }
                                                            }
                                                            aria-current=move || (active_idx.get() == Some(i)).then_some("true")
                                                            on:click=move |_| {
                                                                if let Some(m) = music {
                                                                    // Seeking right after `play_now` would move the song before.
                                                                    if is_active_track.get_untracked() {
                                                                        m.seek_ms(ms);
                                                                    } else if !unavailable {
                                                                        m.play_now(vec![ts.clone()], 0, "track:lyrics");
                                                                    }
                                                                }
                                                            }
                                                        >
                                                            <span class="mu-br-lyric-time">{format_duration_ms(ms)}</span>
                                                            <span class="mu-br-lyric-text">{line.text}</span>
                                                        </button>
                                                    }.into_any()
                                                } else {
                                                    view! {
                                                        <p class="mu-br-lyric-line">{line.text}</p>
                                                    }.into_any()
                                                }
                                            }).collect_view()}
                                        </div>
                                    }.into_any()
                                }
                            }}
                        </section>

                        <section class="mu-shelf mu-br-credits-panel" aria-label="Song credits">
                            <MusicSectionHead title="Credits" />

                            {move || match credits.get() {
                                None => view! { <p class="mu-br-quiet">"Loading credits…"</p> }.into_any(),
                                Some(Err(_)) => quiet_retry("Could not load the credits.", reload).into_any(),
                                Some(Ok(c)) if c.sections.is_empty() && c.label.is_none() => view! {
                                    <p class="mu-br-quiet">"No credits for this song."</p>
                                }.into_any(),
                                Some(Ok(c)) => view! {
                                    <div class="mu-br-credits-card">
                                        <dl class="mu-br-credits-list">
                                            {c.sections.into_iter().map(|sec| view! {
                                                <div class="mu-br-credit-row">
                                                    <dt class="mu-br-credit-role">{sec.role}</dt>
                                                    <dd class="mu-br-credit-val">{sec.names.join(", ")}</dd>
                                                </div>
                                            }).collect_view()}
                                        </dl>
                                        {c.label.map(|lbl| view! {
                                            <p class="mu-br-footer-label">{format!("℗ {lbl}")}</p>
                                        })}
                                    </div>
                                }.into_any(),
                            }}
                        </section>
                    </div>

                    {move || match related.get() {
                        None => view! { <MusicLoading kind=MusicLoadingKind::Shelves /> }.into_any(),
                        Some(Err(_)) => quiet_retry("Could not load related music.", reload).into_any(),
                        Some(Ok(rel)) => {
                            let rk_rel = rk.clone();
                            view! {
                                <>
                                    {rel.shelves.into_iter().map(|s| view! {
                                        <BrowseShelf
                                            shelf=s
                                            route_key=rk_rel.clone()
                                            on_see_all=open_see_all
                                        />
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

    #[test]
    fn finds_active_synced_lyric_line_by_position() {
        let lines = vec![
            MusicLyricLine {
                start_ms: Some(0),
                end_ms: Some(3_500),
                text: "First line".to_string(),
            },
            MusicLyricLine {
                start_ms: Some(3_500),
                end_ms: Some(7_000),
                text: "Second line".to_string(),
            },
            MusicLyricLine {
                start_ms: Some(7_000),
                end_ms: Some(10_500),
                text: "Third line".to_string(),
            },
        ];
        assert_eq!(active_lyric_index(&lines, 0), Some(0));
        assert_eq!(active_lyric_index(&lines, 3_400), Some(0));
        assert_eq!(active_lyric_index(&lines, 3_600), Some(1));
        assert_eq!(active_lyric_index(&lines, 9_000), Some(2));
        assert_eq!(active_lyric_index(&lines, 20_000), Some(2));
    }

    #[test]
    fn formats_lyric_share_excerpt_concisely() {
        let lines = vec![
            MusicLyricLine {
                start_ms: None,
                end_ms: None,
                text: "City lights hum low".to_string(),
            },
            MusicLyricLine {
                start_ms: None,
                end_ms: None,
                text: "Hold the frequency steady".to_string(),
            },
        ];
        let body = build_lyrics_share_body("Beacon Over West Pier", "The Midnight Signal", &lines);
        assert!(body.contains("> City lights hum low"));
        assert!(body.contains("— Beacon Over West Pier, The Midnight Signal"));
    }
}
