//! `/music/album/{id}` Album detail page.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use leptos::prelude::*;
use mchub_models::{
    MusicAlbumPage, MusicAlbumSummary, MusicArtistRef, MusicCredits, MusicEntityFavoriteRequest,
    MusicItem, MusicShelf, MusicShelfStyle, MusicTrack,
};
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    api_delete, api_put, encode_uri_component, get_json_cancellable, RequestCanceler,
};
use crate::icons::{Icon, IconName};
use crate::music::components::{
    format_total_duration_ms, FavoriteButton, MusicArtwork, MusicArtworkShape, MusicBackLink,
    MusicEmptyState,
};
use crate::music::music_ctx;
use crate::music::ui::{MusicLoading, MusicLoadingKind};
use crate::pages::music::home::browse::{
    artist_links, classify_error_message, is_album_current, library_label, play_pause_label,
    use_browse_cache, use_online_signal, use_scroll_restoration, BrowseEntity, BrowseEntityMenu,
    BrowseErrorView, BrowseSeeAllView, BrowseShelf, BrowseTrackWrap, DetailHead, SeeAllShelfState,
};

/// Parses display play counts like `"5.4M plays"`, `"820K plays"`, `"12,450 plays"`, or `"1.2B"`.
pub(crate) fn parse_plays_count(raw: &str) -> Option<u64> {
    let token = raw.split_whitespace().next()?.trim().replace(',', "");
    if token.is_empty() {
        return None;
    }
    let last = token.chars().last()?;
    let (num_part, mult) = match last.to_ascii_uppercase() {
        'K' => (&token[..token.len() - 1], 1_000.0),
        'M' => (&token[..token.len() - 1], 1_000_000.0),
        'B' => (&token[..token.len() - 1], 1_000_000_000.0),
        _ => (token.as_str(), 1.0),
    };
    let val: f64 = num_part.parse().ok()?;
    if !val.is_finite() || val <= 0.0 {
        return None;
    }
    Some((val * mult).round() as u64)
}

/// Identifies the top popular tracks on an album (Apple Music popularity mark).
/// Returns refs for up to 3 top tracks when the album has at least 4 tracks and varying play counts.
pub(crate) fn compute_popular_track_refs(tracks: &[MusicTrack]) -> HashSet<String> {
    if tracks.len() < 4 {
        return HashSet::new();
    }
    let mut scored: Vec<(&str, u64)> = tracks
        .iter()
        .filter(|t| !t.state.unavailable)
        .filter_map(|t| {
            let count = t
                .plays_text
                .as_deref()
                .and_then(parse_plays_count)
                .or_else(|| (t.play_count > 0).then_some(t.play_count))?;
            Some((t.track_ref.as_str(), count))
        })
        .collect();
    if scored.len() < 3 {
        return HashSet::new();
    }
    let min_c = scored.iter().map(|(_, c)| *c).min().unwrap_or(0);
    let max_c = scored.iter().map(|(_, c)| *c).max().unwrap_or(0);
    if max_c <= min_c {
        return HashSet::new();
    }
    scored.sort_by_key(|a| std::cmp::Reverse(a.1));
    let cap = (tracks.len() / 4).clamp(1, 3);
    let median = scored[scored.len() / 2].1;
    scored
        .into_iter()
        .take(cap)
        .filter(|(_, c)| *c > median)
        .map(|(r, _)| r.to_string())
        .collect()
}

pub(crate) type DiscGroup = (u16, Vec<(usize, MusicTrack)>);

/// Groups album tracks by disc number while preserving their original index for queue playback.
/// Uses explicit `disc_no` when present; otherwise detects disc breaks when `track_no` resets to 1
/// after a higher track number (common on live catalog two-disc releases).
pub(crate) fn group_tracks_by_disc(tracks: &[MusicTrack]) -> (bool, Vec<DiscGroup>) {
    let has_explicit_disc = tracks.iter().any(|t| t.disc_no.is_some());
    let mut map: BTreeMap<u16, Vec<(usize, MusicTrack)>> = BTreeMap::new();
    if has_explicit_disc {
        for (idx, trk) in tracks.iter().enumerate() {
            let disc = trk.disc_no.unwrap_or(1).max(1);
            map.entry(disc).or_default().push((idx, trk.clone()));
        }
    } else {
        let mut cur_disc: u16 = 1;
        let mut prev_no: Option<u16> = None;
        for (idx, trk) in tracks.iter().enumerate() {
            if let Some(tno) = trk.track_no {
                if prev_no.is_some_and(|p| tno == 1 && p > 1) {
                    cur_disc = cur_disc.saturating_add(1);
                }
                prev_no = Some(tno);
            }
            map.entry(cur_disc).or_default().push((idx, trk.clone()));
        }
    }
    let multi_disc = map.len() > 1;
    (multi_disc, map.into_iter().collect())
}

/// True when a track's artists match the album's own artist list (so album rows can omit the
/// repeated artist line). Always returns `false` on Various Artists compilations.
pub(crate) fn track_matches_album_artists(
    track: &MusicTrack,
    album_artists: &[MusicArtistRef],
) -> bool {
    if track.artists.is_empty() {
        return true;
    }
    if album_artists.is_empty() {
        return false;
    }
    if album_artists
        .iter()
        .any(|a| a.name.trim().eq_ignore_ascii_case("various artists"))
    {
        return false;
    }
    if track.artists.len() != album_artists.len() {
        return false;
    }
    track
        .artists
        .iter()
        .zip(album_artists.iter())
        .all(|(ta, aa)| {
            if let (Some(tid), Some(aid)) = (ta.id.as_deref(), aa.id.as_deref()) {
                if !tid.trim().is_empty() && tid == aid {
                    return true;
                }
            }
            ta.name.trim().eq_ignore_ascii_case(aa.name.trim())
        })
}

#[component]
pub fn MusicAlbumPageView(id: String) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();
    let cache = use_browse_cache();
    let online = use_online_signal();

    let album_id = StoredValue::new(id.clone());
    let route_key = format!("/music/album/{id}");
    let cached = cache.get_album_page(&id);
    let data = RwSignal::new(cached.as_ref().map(|c| Ok(c.value.clone())));
    let credits = RwSignal::new(None::<MusicCredits>);
    let lib_busy = RwSignal::new(false);
    let fav_busy = RwSignal::new(false);
    let see_all_view = RwSignal::new(cache.get_see_all(&route_key));
    let reload = RwSignal::new(0u64);

    let canceler = StoredValue::new_local(RequestCanceler::new());
    let credits_canceler = StoredValue::new_local(RequestCanceler::new());
    on_cleanup(move || {
        canceler.with_value(RequestCanceler::abort);
        credits_canceler.with_value(RequestCanceler::abort);
    });

    let ready = Signal::derive(move || data.with(|d| matches!(d, Some(Ok(_)))));
    use_scroll_restoration(cache, route_key.clone(), ready);

    // Load album page (cache-first + background revalidation)
    Effect::new(move |_| {
        let rev = reload.get();
        let target = album_id.get_value();
        let cur_lib_rev = cache.library_rev();
        let existing = cache.get_album_page(&target);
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
            let url = format!("/api/hub/music/albums/{}", encode_uri_component(&target));
            if let Some(res) = get_json_cancellable::<MusicAlbumPage>(&url, &c).await {
                match res {
                    Ok(page) => {
                        cache.put_album_page(target, page.clone());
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

    // Lazily fetch credits for the album's first playable track for the Apple Music credits footer.
    Effect::new(move |_| {
        let first_ref = data.with(|d| {
            d.as_ref()
                .and_then(|r| r.as_ref().ok())
                .and_then(|p| {
                    p.tracks
                        .iter()
                        .find(|t| !t.state.unavailable)
                        .or_else(|| p.tracks.first())
                })
                .map(|t| t.track_ref.clone())
        });
        let Some(tref) = first_ref else {
            return;
        };
        if let Some(cached_c) = cache.get_credits(&tref) {
            credits.set(Some(cached_c.value));
            return;
        }
        let cc = credits_canceler.get_value();
        spawn_local(async move {
            let url = format!(
                "/api/hub/music/tracks/{}/credits",
                encode_uri_component(&tref)
            );
            if let Some(Ok(cr)) = get_json_cancellable::<MusicCredits>(&url, &cc).await {
                cache.put_credits(tref, cr.clone());
                let _ = credits.try_set(Some(cr));
            }
        });
    });

    let active_album_id = id.clone();
    let is_active_album = Memo::new(move |_| is_album_current(music, &active_album_id));
    let is_playing_album =
        Memo::new(move |_| is_active_album.get() && music.is_some_and(|m| m.playing.get()));

    let open_see_all = Callback::new({
        let rk = route_key.clone();
        move |(shelf, _): (MusicShelf, Option<mchub_models::MusicSectionToken>)| {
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

    let on_track_updated = Callback::new(move |updated: MusicTrack| {
        let target = album_id.get_value();
        data.update(|slot| {
            if let Some(Ok(page)) = slot {
                for t in &mut page.tracks {
                    if t.track_ref == updated.track_ref {
                        t.state = updated.state.clone();
                    }
                }
                let in_lib_count = page.tracks.iter().filter(|t| t.state.in_library).count();
                page.album.in_library = in_lib_count > 0;
                page.album.library_track_count = Some(in_lib_count as u32);
                page.complete_available = in_lib_count > 0 && in_lib_count < page.tracks.len();
                cache.put_album_page(target.clone(), page.clone());
            }
        });
    });

    let on_album_summary_updated = Callback::new(move |updated: MusicAlbumSummary| {
        let target = album_id.get_value();
        data.update(|slot| {
            if let Some(Ok(page)) = slot {
                page.album.in_library = updated.in_library;
                page.album.favorite = updated.favorite;
                if updated.in_library {
                    for t in &mut page.tracks {
                        t.state.in_library = true;
                    }
                    page.album.library_track_count = Some(page.tracks.len() as u32);
                    page.complete_available = false;
                } else {
                    for t in &mut page.tracks {
                        t.state.in_library = false;
                    }
                    page.album.library_track_count = Some(0);
                    page.complete_available = false;
                }
                cache.put_album_page(target.clone(), page.clone());
            }
        });
    });

    view! {
        {move || {
            if let Some(sa) = see_all_view.get() {
                let album_name = data
                    .with_untracked(|d| {
                        d.as_ref()
                            .and_then(|r| r.as_ref().ok())
                            .map(|p| p.album.title.clone())
                    })
                    .unwrap_or_else(|| "Album".to_string());
                return view! {
                    <BrowseSeeAllView
                        back_label=album_name
                        title=sa.title
                        shelf=sa.shelf
                        on_back=close_see_all
                    />
                }.into_any();
            }

            let rk = route_key.clone();
            view! {
                <section class="mu-section mu-br-album">
                    <MusicBackLink />

                    {move || match data.get() {
                        None => view! { <MusicLoading kind=MusicLoadingKind::Album /> }.into_any(),
                        Some(Err(msg)) => view! {
                            <BrowseErrorView
                                message=msg
                                online=online
                                entity_kind="album"
                                on_retry=Callback::new(move |_| reload.update(|v| *v += 1))
                            />
                        }.into_any(),
                        Some(Ok(page)) => {
                            let alb = page.album.clone();
                            let total_count = page.tracks.len();
                            let playable_count = page
                                .tracks
                                .iter()
                                .filter(|t| !t.state.unavailable)
                                .count();
                            let total_ms = page.duration_ms.unwrap_or_else(|| {
                                page.tracks.iter().filter_map(|t| t.duration_ms).sum()
                            });
                            let primary_genre = page
                                .tracks
                                .iter()
                                .find_map(|t| t.genre.clone())
                                .filter(|g| !g.trim().is_empty());

                            let mut facts: Vec<String> = Vec::new();
                            facts.extend(primary_genre);
                            facts.extend(alb.year.map(|y| y.to_string()));
                            facts.push(match (total_count, total_ms) {
                                (1, 0) => "1 song".to_string(),
                                (n, 0) => format!("{n} songs"),
                                (1, ms) => format!("1 song, {}", format_total_duration_ms(ms)),
                                (n, ms) => format!("{n} songs, {}", format_total_duration_ms(ms)),
                            });
                            if page.complete_available {
                                facts.push(format!(
                                    "{} in your library",
                                    alb.library_track_count.unwrap_or(0)
                                ));
                            }
                            let facts = facts.join(" · ");

                            let popular_refs = compute_popular_track_refs(&page.tracks);
                            let has_popular = !popular_refs.is_empty();
                            let (multi_disc, disc_groups) = group_tracks_by_disc(&page.tracks);

                            let tracks_play = page.tracks.clone();
                            let tracks_shuf = page.tracks.clone();
                            let tracks_all = Arc::new(page.tracks.clone());
                            let src = format!("album:{}", alb.id);
                            let src_shuf = src.clone();

                            let in_library = alb.in_library;
                            let complete_available = page.complete_available;
                            let is_fav = alb.favorite;
                            let alb_id_lib = alb.id.clone();
                            let alb_id_fav = alb.id.clone();
                            let alb_title_fav = alb.title.clone();
                            let alb_for_menu = alb.clone();
                            let menu_key = format!("album_head:{}", alb.id);
                            let first_track_ref = page
                                .tracks
                                .iter()
                                .find(|t| !t.state.unavailable)
                                .or_else(|| page.tracks.first())
                                .map(|t| t.track_ref.clone());

                            let about = page.description.clone().unwrap_or_default();
                            let primary_artist_name = alb
                                .artists
                                .first()
                                .map(|a| a.name.clone())
                                .unwrap_or_else(|| "Artist".to_string());
                            let more_shelf = (!page.more_by_artist.is_empty()).then(|| MusicShelf {
                                id: format!("album_{}_more", alb.id),
                                title: format!("More by {primary_artist_name}"),
                                subtitle: None,
                                style: MusicShelfStyle::Cards,
                                items: page
                                    .more_by_artist
                                    .clone()
                                    .into_iter()
                                    .map(MusicItem::Album)
                                    .collect(),
                                see_all: None,
                            });
                            let versions_shelf = (!page.other_versions.is_empty()).then(|| MusicShelf {
                                id: format!("album_{}_versions", alb.id),
                                title: "Other Versions".to_string(),
                                subtitle: None,
                                style: MusicShelfStyle::Cards,
                                items: page
                                    .other_versions
                                    .clone()
                                    .into_iter()
                                    .map(MusicItem::Album)
                                    .collect(),
                                see_all: None,
                            });

                            let by = if alb.artists.is_empty() {
                                "Various Artists".into_any()
                            } else {
                                artist_links(alb.artists.clone())
                            };
                            let cover = view! {
                                <MusicArtwork
                                    art=alb.art.clone()
                                    alt=alb.title.clone()
                                    size=240
                                    shape=MusicArtworkShape::Square
                                    class="mu-br-album-art"
                                />
                            };
                            let rk_more = rk.clone();
                            let rk_ver = rk.clone();

                            view! {
                                <>
                                    <DetailHead
                                        cover=cover.into_any()
                                        title=alb.title.clone()
                                        explicit=alb.explicit
                                        by=by
                                        facts=facts
                                        about=about
                                        class="mu-br-album-head"
                                        actions_class="mu-br-album-actions"
                                    >
                                                <button
                                                    type="button"
                                                    class="af-v2-btn-primary"
                                                    disabled=playable_count == 0
                                                    on:click=move |_| {
                                                        if let Some(m) = music {
                                                            if is_active_album.get_untracked() {
                                                                m.toggle();
                                                            } else {
                                                                m.play_now(tracks_play.clone(), 0, src.clone());
                                                            }
                                                        }
                                                    }
                                                >
                                                    {play_pause_label(is_playing_album)}
                                                </button>

                                                <button
                                                    type="button"
                                                    class="af-v2-btn"
                                                    disabled=playable_count == 0
                                                    on:click=move |_| {
                                                        if let Some(m) = music {
                                                            m.shuffle_play(tracks_shuf.clone(), src_shuf.clone());
                                                        }
                                                    }
                                                >
                                                    <Icon name=IconName::Shuffle class="af-icon--sm" />
                                                    <span>"Shuffle"</span>
                                                </button>

                                                <button
                                                    type="button"
                                                    class="af-v2-btn mu-br-compact-icon-btn"
                                                    disabled=move || lib_busy.get()
                                                    aria-pressed=(in_library && !complete_available).to_string()
                                                    aria-label=if complete_available {
                                                        "Complete album in Library"
                                                    } else if in_library {
                                                        "Remove album from Library"
                                                    } else {
                                                        "Add album to Library"
                                                    }
                                                    title=if complete_available {
                                                        "Complete Album"
                                                    } else if in_library {
                                                        "In Library"
                                                    } else {
                                                        "Add to Library"
                                                    }
                                                    on:click=move |_| {
                                                        let removing = in_library && !complete_available;
                                                        let aid = alb_id_lib.clone();
                                                        lib_busy.set(true);
                                                        spawn_local(async move {
                                                            let url = format!("/api/hub/music/library/albums/{}", encode_uri_component(&aid));
                                                            let res = if removing {
                                                                api_delete::<serde_json::Value>(&url).await.map(|_| None)
                                                            } else {
                                                                api_put::<serde_json::Value, MusicAlbumPage>(&url, &serde_json::json!({}))
                                                                    .await
                                                                    .map(Some)
                                                            };
                                                            let _ = lib_busy.try_set(false);
                                                            match res {
                                                                Ok(Some(updated_page)) => {
                                                                    cache.put_album_page(aid, updated_page.clone());
                                                                    let _ = data.try_set(Some(Ok(updated_page)));
                                                                    app.show_toast("ok", "Added album to Library.");
                                                                }
                                                                Ok(None) => {
                                                                    let _ = data.try_update(|slot| {
                                                                        if let Some(Ok(p)) = slot {
                                                                            p.album.in_library = false;
                                                                            p.album.library_track_count = Some(0);
                                                                            p.complete_available = false;
                                                                            for t in &mut p.tracks {
                                                                                t.state.in_library = false;
                                                                            }
                                                                            cache.put_album_page(aid.clone(), p.clone());
                                                                        }
                                                                    });
                                                                    app.show_toast("ok", "Removed album from Library.");
                                                                }
                                                                Err(err) => app.show_toast("bad", &err.message),
                                                            }
                                                        });
                                                    }
                                                >
                                                    {library_label(in_library, complete_available)}
                                                </button>

                                                <FavoriteButton
                                                    favorite=Signal::derive(move || is_fav)
                                                    label=alb_title_fav
                                                    on_toggle=Callback::new(move |next_fav: bool| {
                                                        if fav_busy.get_untracked() {
                                                            return;
                                                        }
                                                        let aid = alb_id_fav.clone();
                                                        fav_busy.set(true);
                                                        spawn_local(async move {
                                                            let url = format!("/api/hub/music/albums/{}/favorite", encode_uri_component(&aid));
                                                            let res = api_put::<MusicEntityFavoriteRequest, MusicAlbumSummary>(
                                                                &url,
                                                                &MusicEntityFavoriteRequest { favorite: next_fav },
                                                            ).await;
                                                            let _ = fav_busy.try_set(false);
                                                            match res {
                                                                Ok(server_alb) => {
                                                                    let _ = data.try_update(|slot| {
                                                                        if let Some(Ok(p)) = slot {
                                                                            p.album.favorite = server_alb.favorite;
                                                                            p.album.in_library = server_alb.in_library;
                                                                            cache.put_album_page(aid.clone(), p.clone());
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
                                                    entity=BrowseEntity::Album(alb_for_menu)
                                                    menu_key=menu_key
                                                    on_album_updated=on_album_summary_updated
                                                />
                                    </DetailHead>

                                    {if page.tracks.is_empty() {
                                        view! {
                                            <MusicEmptyState
                                                icon=IconName::Disc3
                                                title="No songs listed"
                                                hint="Nothing on this album can be played right now."
                                            />
                                        }.into_any()
                                    } else {
                                        let alb_id_rows = alb.id.clone();
                                        let alb_artists_rows = alb.artists.clone();
                                        view! {
                                            <div class="mu-br-album-tracks">
                                                {disc_groups.into_iter().map(|(disc_no, items)| {
                                                    let tracks_all_disc = tracks_all.clone();
                                                    let pop_clone = popular_refs.clone();
                                                    let aid_row = alb_id_rows.clone();
                                                    let alb_artists_disc = alb_artists_rows.clone();
                                                    view! {
                                                        <div class="mu-br-disc-group">
                                                            {multi_disc.then(|| view! {
                                                                <h2 class="mu-br-disc-header">{format!("Disc {disc_no}")}</h2>
                                                            })}
                                                            <div class="mu-track-list mu-br-album-list">
                                                                {items.into_iter().map(|(orig_idx, t)| {
                                                                    let num = t.track_no.map(u32::from).unwrap_or(orig_idx as u32 + 1);
                                                                    let mk = format!("album:{}:{}:{orig_idx}", aid_row, t.track_ref);
                                                                    let is_pop = pop_clone.contains(&t.track_ref);
                                                                    let show_row_artist = !track_matches_album_artists(&t, &alb_artists_disc);
                                                                    view! {
                                                                        <BrowseTrackWrap
                                                                            track=t
                                                                            index=num
                                                                            show_art=false
                                                                            show_album=false
                                                                            show_artist=show_row_artist
                                                                            show_in_library_mark=complete_available
                                                                            queue_tracks=tracks_all_disc.clone()
                                                                            queue_index=orig_idx
                                                                            queue_source=format!("album:{aid_row}")
                                                                            menu_key=mk
                                                                            popular=is_pop
                                                                            reserve_popular_gutter=has_popular
                                                                            on_state_change=on_track_updated
                                                                        />
                                                                    }
                                                                }).collect_view()}
                                                            </div>
                                                        </div>
                                                    }
                                                }).collect_view()}
                                            </div>
                                        }.into_any()
                                    }}

                                    <footer class="mu-br-album-footer">
                                        {move || credits.get().map(|cr| {
                                            let label = cr.label.clone();
                                            let credits: Vec<String> = cr
                                                .sections
                                                .iter()
                                                .filter(|s| !s.names.is_empty())
                                                .map(|s| format!("{}: {}", s.role, s.names.join(", ")))
                                                .collect();
                                            view! {
                                                <div class="mu-br-footer-credits">
                                                    {label.map(|l| view! {
                                                        <p class="mu-br-footer-label">{format!("℗ {l}")}</p>
                                                    })}
                                                    {(!credits.is_empty()).then(|| view! {
                                                        <p class="mu-br-footer-line">
                                                            {credits.into_iter().map(|c| view! { <span>{c}</span> " " }).collect_view()}
                                                        </p>
                                                    })}
                                                </div>
                                            }
                                        })}
                                        {first_track_ref.map(|tref| {
                                            let track_href = format!("/music/track/{}", encode_uri_component(&tref));
                                            view! {
                                                <a
                                                    href=track_href.clone()
                                                    class="mu-inline-link mu-br-credits-link"
                                                    on:click=crate::pages::tube_views::go(app, track_href)
                                                >
                                                    "Credits and Lyrics"
                                                    <Icon name=IconName::ChevronRight class="af-icon--sm" />
                                                </a>
                                            }
                                        })}
                                    </footer>

                                    {versions_shelf.map(|shelf| view! {
                                        <BrowseShelf
                                            shelf=shelf
                                            route_key=rk_ver.clone()
                                            on_see_all=open_see_all
                                        />
                                    })}

                                    {more_shelf.map(|shelf| view! {
                                        <BrowseShelf
                                            shelf=shelf
                                            years=true
                                            route_key=rk_more.clone()
                                            on_see_all=open_see_all
                                        />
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
    fn parses_play_count_strings_accurately() {
        assert_eq!(parse_plays_count("5.4M plays"), Some(5_400_000));
        assert_eq!(parse_plays_count("820K plays"), Some(820_000));
        assert_eq!(parse_plays_count("12,450 plays"), Some(12_450));
        assert_eq!(parse_plays_count("1.2B"), Some(1_200_000_000));
        assert_eq!(parse_plays_count(""), None);
        assert_eq!(parse_plays_count("not a number"), None);
    }

    #[test]
    fn computes_popularity_marks_for_top_tracks_only() {
        let mk = |id: &str, plays: &str| MusicTrack {
            track_ref: id.to_string(),
            title: id.to_string(),
            plays_text: Some(plays.to_string()),
            ..Default::default()
        };
        let tracks = vec![
            mk("t1", "4.8M plays"),
            mk("t2", "320K plays"),
            mk("t3", "290K plays"),
            mk("t4", "2.9M plays"),
            mk("t5", "180K plays"),
            mk("t6", "210K plays"),
            mk("t7", "150K plays"),
            mk("t8", "190K plays"),
        ];
        let pop = compute_popular_track_refs(&tracks);
        assert!(pop.contains("t1"));
        assert!(pop.contains("t4"));
        assert!(!pop.contains("t7"));
        assert_eq!(pop.len(), 2);
    }

    #[test]
    fn groups_multi_disc_tracks_and_preserves_queue_indices() {
        let mk = |id: &str, disc: u16, no: u16| MusicTrack {
            track_ref: id.to_string(),
            disc_no: Some(disc),
            track_no: Some(no),
            ..Default::default()
        };
        let tracks = vec![mk("a", 1, 1), mk("b", 1, 2), mk("c", 2, 1), mk("d", 2, 2)];
        let (multi, groups) = group_tracks_by_disc(&tracks);
        assert!(multi);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0, 1);
        assert_eq!(groups[1].0, 2);
        assert_eq!(groups[1].1[0].0, 2);
    }

    #[test]
    fn infers_disc_break_when_disc_no_missing_and_track_no_resets() {
        let mk = |id: &str, no: u16| MusicTrack {
            track_ref: id.to_string(),
            disc_no: None,
            track_no: Some(no),
            ..Default::default()
        };
        let tracks = vec![mk("a", 1), mk("b", 2), mk("c", 6), mk("d", 1), mk("e", 2)];
        let (multi, groups) = group_tracks_by_disc(&tracks);
        assert!(multi);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0, 1);
        assert_eq!(groups[0].1.len(), 3);
        assert_eq!(groups[1].0, 2);
        assert_eq!(groups[1].1[0].0, 3);
        assert_eq!(groups[1].1.len(), 2);
    }

    #[test]
    fn hides_album_row_artist_only_when_it_matches_album_artist() {
        let ar = |id: Option<&str>, name: &str| MusicArtistRef {
            id: id.map(str::to_string),
            name: name.to_string(),
        };
        let album_artists = vec![ar(Some("art_1"), "The Midnight Signal")];
        let same = MusicTrack {
            artists: vec![ar(Some("art_1"), "The Midnight Signal")],
            ..Default::default()
        };
        let collab = MusicTrack {
            artists: vec![
                ar(Some("art_1"), "The Midnight Signal"),
                ar(Some("art_2"), "Élan Noir"),
            ],
            ..Default::default()
        };
        let comp = vec![ar(None, "Various Artists")];
        assert!(track_matches_album_artists(&same, &album_artists));
        assert!(!track_matches_album_artists(&collab, &album_artists));
        assert!(!track_matches_album_artists(&same, &comp));
    }
}
