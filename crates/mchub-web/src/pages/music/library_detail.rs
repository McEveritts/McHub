//! `/music/library/artist/{id}` and `/music/library/album/{id}` detail pages
//! showing only what is in the user's library, with "Show Complete Album",
//! multi-disc grouping, favorite/pin toggles, and Get Info / Replacement modals.

use std::collections::BTreeMap;
use std::sync::Arc;

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    music_chat_media_id, MediaKind, MediaRef, MusicAlbumPage, MusicAlbumSummary, MusicArtistPage,
    MusicArtistRef, MusicEntityFavoriteRequest, MusicItem, MusicPin, MusicPinKind,
    MusicPlaylistFolder, MusicPlaylistSummary, MusicTrack,
};
use wasm_bindgen_futures::spawn_local;

use crate::api::{api_delete, api_get, api_put, encode_uri_component};
use crate::components::Callout;
use crate::icons::{Icon, IconName};
use crate::music::components::{
    format_total_duration_ms, navigate_from_menu, AlbumCard, ExplicitBadge, FavoriteButton,
    MusicArtwork, MusicArtworkShape, MusicBackLink, MusicEmptyState, TrackRow,
};
use crate::music::library_side::library_side;
use crate::music::music_ctx;
use crate::music::state::MusicStationSeed;
use crate::music::ui::{MusicLoading, MusicLoadingKind, MusicSectionHead};

use super::folders::{
    move_category_in_order, toggle_category_in_order, toggle_music_pin, CreatePlaylistModal,
    DeleteFolderModal, FolderModal, FolderModalMode, HeaderOverflowMenu, LibraryCategory,
    LibraryDesktopSidebar,
};
use super::get_info::{FindReplacementModal, GetInfoModal};
use super::library::{count_label, load_saved_categories, save_categories, LibraryLoadFailed};
use super::smart_editor::{SmartEditorTarget, SmartPlaylistModal};

/// "Name, Name" for a list of artists.
fn artist_names(artists: &[MusicArtistRef]) -> String {
    artists
        .iter()
        .map(|a| a.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Groups album tracks by `disc_no` (defaulting to disc 1).
pub fn group_tracks_by_disc(tracks: &[MusicTrack]) -> Vec<(u16, Vec<(usize, MusicTrack)>)> {
    let mut map: BTreeMap<u16, Vec<(usize, MusicTrack)>> = BTreeMap::new();
    for (idx, trk) in tracks.iter().enumerate() {
        let disc = trk.disc_no.unwrap_or(1).max(1);
        map.entry(disc).or_default().push((idx, trk.clone()));
    }
    map.into_iter().collect()
}

/// Shared sidebar wrapper for Library detail pages so desktop users keep the Apple-Music-style
/// sidebar while phone users get a focused detail view with a back button.
#[component]
fn LibraryDetailShell(active_section: &'static str, children: Children) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();

    let categories = RwSignal::new(load_saved_categories());
    let editing_categories = RwSignal::new(false);
    let side = library_side();
    let (pins, folders, playlists) = (side.pins, side.folders, side.playlists);
    let (has_genres, has_composers) = (side.has_genres, side.has_composers);
    let chrome_reload = RwSignal::new(0u64);

    let new_pl_open = RwSignal::new(false);
    let new_pl_folder = RwSignal::new(None::<String>);
    let smart_target = RwSignal::new(None::<SmartEditorTarget>);
    let folder_modal = RwSignal::new(None::<FolderModalMode>);
    let delete_folder_target = RwSignal::new(None::<MusicPlaylistFolder>);

    Effect::new(move |_| {
        chrome_reload.track();
        if let Some(m) = music {
            let _ = m.library_revision.get();
            let _ = m.playlist_revision.get();
        }
        side.load_kinds();
        spawn_local(async move {
            if let Ok(p) = api_get::<Vec<MusicPin>>("/api/hub/music/pins").await {
                let _ = pins.try_set(p);
            }
            if let Ok(f) = api_get::<Vec<MusicPlaylistFolder>>("/api/hub/music/folders").await {
                let _ = folders.try_set(f);
            }
            if let Ok(pl) = api_get::<Vec<MusicPlaylistSummary>>("/api/hub/music/playlists").await {
                side.set_playlists(pl);
            }
            let _ = side.playlists_settled.try_set(true);
        });
    });

    let toggle_cat = Callback::new(move |cat: LibraryCategory| {
        let hg = has_genres.get_untracked();
        let hc = has_composers.get_untracked();
        categories.update(|list| {
            if toggle_category_in_order(list, cat, hg, hc, active_section) {
                save_categories(list);
            }
        });
    });
    let move_cat = Callback::new(move |(cat, delta): (LibraryCategory, i32)| {
        let hg = has_genres.get_untracked();
        let hc = has_composers.get_untracked();
        categories.update(|list| {
            if move_category_in_order(list, cat, delta, hg, hc, active_section) {
                save_categories(list);
            }
        });
    });

    view! {
        <div class="mu-lib-shell">
            <LibraryDesktopSidebar
                active_section=Signal::derive(move || active_section.to_string())
                active_playlist_id=Signal::derive(|| None)
                categories=Signal::derive(move || categories.get())
                has_genres=Signal::derive(move || has_genres.get())
                has_composers=Signal::derive(move || has_composers.get())
                editing_categories=editing_categories
                on_toggle_category=toggle_cat
                on_move_category=move_cat
                pins=Signal::derive(move || pins.get())
                folders=Signal::derive(move || folders.get())
                playlists=Signal::derive(move || playlists.get())
                on_new_playlist=Callback::new(move |fid| {
                    new_pl_folder.set(fid);
                    new_pl_open.set(true);
                })
                on_new_smart=Callback::new(move |fid| {
                    smart_target.set(Some(SmartEditorTarget::Create { default_folder_id: fid }));
                })
                on_new_folder=Callback::new(move |pid| {
                    folder_modal.set(Some(FolderModalMode::Create { parent_id: pid }));
                })
                on_edit_folder=Callback::new(move |f| {
                    folder_modal.set(Some(FolderModalMode::Edit(f)));
                })
                on_delete_folder=Callback::new(move |f| {
                    delete_folder_target.set(Some(f));
                })
            />

            <div class="mu-lib-main">
                {children()}
            </div>

            <CreatePlaylistModal
                open=new_pl_open
                default_folder_id=Signal::derive(move || new_pl_folder.get())
                folders=Signal::derive(move || folders.get())
                on_created=Callback::new(move |pl: MusicPlaylistSummary| {
                    chrome_reload.update(|v| *v += 1);
                    app.navigate(&format!("/music/playlist/{}", encode_uri_component(&pl.id)));
                })
            />
            <SmartPlaylistModal
                target=smart_target
                folders=Signal::derive(move || folders.get())
                playlists=Signal::derive(move || playlists.get())
                on_saved=Callback::new(move |pl: MusicPlaylistSummary| {
                    chrome_reload.update(|v| *v += 1);
                    app.navigate(&format!("/music/playlist/{}", encode_uri_component(&pl.id)));
                })
            />
            <FolderModal
                mode=folder_modal
                folders=Signal::derive(move || folders.get())
                on_saved=Callback::new(move |_| chrome_reload.update(|v| *v += 1))
            />
            <DeleteFolderModal
                target=delete_folder_target
                folders=Signal::derive(move || folders.get())
                playlists=Signal::derive(move || playlists.get())
                on_deleted=Callback::new(move |_| chrome_reload.update(|v| *v += 1))
            />
        </div>
    }
}

#[component]
pub fn MusicLibraryArtistPage(id: String) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();
    let target_id = StoredValue::new(id);
    let data = RwSignal::new(None::<Result<MusicArtistPage, String>>);
    let reload = RwSignal::new(0u64);
    let is_pinned = RwSignal::new(false);
    let fav_busy = RwSignal::new(false);
    let pin_busy = RwSignal::new(false);
    let remove_confirm = RwSignal::new(false);
    let removing = RwSignal::new(false);
    let more_menu_open = RwSignal::new(false);
    let more_trigger_ref = NodeRef::<leptos::html::Button>::new();
    let return_focus_to_more = RwSignal::new(false);
    let sheet_was_open = StoredValue::new(false);

    Effect::new(move |_| {
        let now_open = remove_confirm.get();
        let prev = sheet_was_open.get_value();
        sheet_was_open.set_value(now_open);
        if prev && !now_open && return_focus_to_more.get_untracked() {
            return_focus_to_more.set(false);
            spawn_local(async move {
                TimeoutFuture::new(0).await;
                if let Some(btn) = more_trigger_ref.try_get_untracked().flatten() {
                    let _ = btn.focus();
                }
            });
        }
    });

    // Track action modals
    let get_info_tracks = RwSignal::new(Vec::<MusicTrack>::new());
    let replace_track = RwSignal::new(None::<MusicTrack>);

    Effect::new(move |_| {
        reload.track();
        if let Some(m) = music {
            let _ = m.library_revision.get();
        }
        let aid = target_id.get_value();
        spawn_local(async move {
            let url = format!(
                "/api/hub/music/library/artists/{}",
                encode_uri_component(&aid)
            );
            let res = api_get::<MusicArtistPage>(&url)
                .await
                .map_err(|e| e.message);
            let _ = data.try_set(Some(res));
            if let Ok(pins) = api_get::<Vec<MusicPin>>("/api/hub/music/pins").await {
                let _ = is_pinned.try_set(
                    pins.iter()
                        .any(|p| p.kind == MusicPinKind::Artist && p.target_id == aid),
                );
            }
        });
    });

    view! {
        <LibraryDetailShell active_section="artists">
            <section class="mu-lib-view">
                <MusicBackLink
                    fallback_href="/music/library/artists"
                    label="Artists"
                />

                {move || match data.get() {
                    None => view! { <MusicLoading kind=MusicLoadingKind::Detail /> }.into_any(),
                    Some(Err(err)) => view! {
                        <LibraryLoadFailed
                            what="this artist"
                            err=err
                            on_retry=Callback::new(move |_| reload.update(|v| *v += 1))
                        />
                    }.into_any(),
                    Some(Ok(page)) => {
                        let artist = page.artist.clone();
                        let aid = artist.id.clone();
                        let aname = artist.name.clone();
                        let cat_href = format!("/music/artist/{}", encode_uri_component(&aid));
                        let cat_href_empty = cat_href.clone();
                        let fav_sig = RwSignal::new(artist.favorite);

                        let mut lib_albums: Vec<MusicAlbumSummary> = Vec::new();
                        let mut lib_tracks: Vec<MusicTrack> = Vec::new();
                        for shelf in &page.shelves {
                            for item in &shelf.items {
                                match item {
                                    MusicItem::Album(a) => lib_albums.push(a.clone()),
                                    MusicItem::Track(t) | MusicItem::Video(t) => lib_tracks.push(t.clone()),
                                    _ => {}
                                }
                            }
                        }

                        let play_tracks = lib_tracks.clone();
                        let shuf_tracks = lib_tracks.clone();
                        let all_tracks = Arc::new(lib_tracks.clone());
                        let total_dur: u64 = lib_tracks.iter().filter_map(|t| t.duration_ms).sum();
                        let meta_line = format!(
                            "{} · {}{}",
                            count_label(lib_albums.len() as u64, "album", "albums"),
                            count_label(lib_tracks.len() as u64, "song", "songs"),
                            if total_dur > 0 {
                                format!(", {}", format_total_duration_ms(total_dur))
                            } else {
                                String::new()
                            }
                        );

                        let aid_play = aid.clone();
                        let aid_shuf = aid.clone();
                        let aid_stn = aid.clone();
                        let aid_fav = aid.clone();
                        let aid_pin = aid.clone();
                        let aid_share = aid.clone();
                        let aname_share = aname.clone();
                        let aid_rm = StoredValue::new(aid.clone());
                        let aname_rm = StoredValue::new(aname.clone());
                        let aid_src = aid.clone();

                        view! {
                            <div class="mu-lib-sections">
                                <header class="mu-detail-head mu-lib-artist-head">
                                    <div class="mu-detail-cover">
                                        <MusicArtwork
                                            art=artist.art.clone()
                                            alt=artist.name.clone()
                                            size=160
                                            shape=MusicArtworkShape::Circle
                                        />
                                    </div>
                                    <div class="mu-detail-meta">
                                        <h1 class="mu-page-title mu-detail-title">{artist.name.clone()}</h1>
                                        <p class="mu-detail-facts">{meta_line}</p>
                                        <div class="mu-detail-actions">
                                            {(!play_tracks.is_empty()).then(|| {
                                                let pt = play_tracks.clone();
                                                let st = shuf_tracks.clone();
                                                let src_p = format!("library:artist:{aid_play}");
                                                let src_s = format!("library:artist:{aid_shuf}");
                                                view! {
                                                    <button
                                                        type="button"
                                                        class="af-v2-btn-primary"
                                                        on:click=move |_| {
                                                            if let Some(m) = music {
                                                                m.play_now(pt.clone(), 0, src_p.clone());
                                                            }
                                                        }
                                                    >
                                                        <Icon name=IconName::Play class="af-icon--sm" />
                                                        <span>"Play"</span>
                                                    </button>
                                                    <button
                                                        type="button"
                                                        class="af-v2-btn"
                                                        on:click=move |_| {
                                                            if let Some(m) = music {
                                                                m.shuffle_play(st.clone(), src_s.clone());
                                                            }
                                                        }
                                                    >
                                                        <Icon name=IconName::Shuffle class="af-icon--sm" />
                                                        <span>"Shuffle"</span>
                                                    </button>
                                                }
                                            })}

                                            <FavoriteButton
                                                favorite=Signal::derive(move || fav_sig.get())
                                                label=artist.name.clone()
                                                on_toggle=Callback::new(move |next| {
                                                    if fav_busy.get_untracked() {
                                                        return;
                                                    }
                                                    fav_busy.set(true);
                                                    let url = format!(
                                                        "/api/hub/music/artists/{}/favorite",
                                                        encode_uri_component(&aid_fav)
                                                    );
                                                    spawn_local(async move {
                                                        let res = api_put::<MusicEntityFavoriteRequest, serde_json::Value>(
                                                            &url,
                                                            &MusicEntityFavoriteRequest { favorite: next },
                                                        )
                                                        .await;
                                                        let _ = fav_busy.try_set(false);
                                                        match res {
                                                            Ok(_) => {
                                                                let _ = fav_sig.try_set(next);
                                                                app.show_toast(
                                                                    "ok",
                                                                    if next { "Favorited artist." } else { "Removed artist from favorites." },
                                                                );
                                                            }
                                                            Err(e) => app.show_toast("bad", &e.message),
                                                        }
                                                    });
                                                })
                                            />

                                            {
                                                let aname_menu = artist.name.clone();
                                                let aid_stn_m = StoredValue::new(aid_stn.clone());
                                                let cat_href_m = StoredValue::new(cat_href.clone());
                                                let aid_pin_m = StoredValue::new(aid_pin.clone());
                                                let aid_share_m = StoredValue::new(aid_share.clone());
                                                let aname_share_m = StoredValue::new(aname_share.clone());
                                                view! {
                                                    <HeaderOverflowMenu
                                                        open=more_menu_open
                                                        trigger_ref=more_trigger_ref
                                                        title=aname_menu
                                                        menu_label="Artist actions"
                                                        busy=Signal::derive(move || pin_busy.get())
                                                    >
                                                        <button
                                                            type="button"
                                                            class="mh-menu-item"
                                                            role="menuitem"
                                                            on:click=move |_| {
                                                                more_menu_open.set(false);
                                                                if let Some(m) = music {
                                                                    m.start_station(MusicStationSeed::Artist(aid_stn_m.get_value()));
                                                                }
                                                            }
                                                        >
                                                            <Icon name=IconName::Radio class="af-icon--sm" />
                                                            <span>"Start Station"</span>
                                                        </button>

                                                        <button
                                                            type="button"
                                                            class="mh-menu-item"
                                                            role="menuitem"
                                                            on:click=move |_| {
                                                                more_menu_open.set(false);
                                                                navigate_from_menu(&app, &cat_href_m.get_value());
                                                            }
                                                        >
                                                            <Icon name=IconName::ExternalLink class="af-icon--sm" />
                                                            <span>"Full Artist Page"</span>
                                                        </button>

                                                        <button
                                                            type="button"
                                                            class="mh-menu-item"
                                                            role="menuitem"
                                                            disabled=move || pin_busy.get()
                                                            on:click=move |_| {
                                                                more_menu_open.set(false);
                                                                pin_busy.set(true);
                                                                let id_p = aid_pin_m.get_value();
                                                                spawn_local(async move {
                                                                    let res = toggle_music_pin(MusicPinKind::Artist, &id_p).await;
                                                                    let _ = pin_busy.try_set(false);
                                                                    match res {
                                                                        Ok((pinned, _)) => {
                                                                            let _ = is_pinned.try_set(pinned);
                                                                            app.show_toast("ok", if pinned { "Pinned to Library." } else { "Unpinned." });
                                                                        }
                                                                        Err(e) => app.show_toast("warn", &e),
                                                                    }
                                                                    if let Some(btn) = more_trigger_ref.try_get_untracked().flatten() {
                                                                        let _ = btn.focus();
                                                                    }
                                                                });
                                                            }
                                                        >
                                                            {move || if is_pinned.get() {
                                                                view! { <Icon name=IconName::PinOff class="af-icon--sm" /> }.into_any()
                                                            } else {
                                                                view! { <Icon name=IconName::Pin class="af-icon--sm" /> }.into_any()
                                                            }}
                                                            <span>{move || if is_pinned.get() { "Unpin" } else { "Pin" }}</span>
                                                        </button>

                                                        <button
                                                            type="button"
                                                            class="mh-menu-item"
                                                            role="menuitem"
                                                            on:click=move |_| {
                                                                more_menu_open.set(false);
                                                                let media_ref = MediaRef {
                                                                    item_id: music_chat_media_id("artist", &aid_share_m.get_value()),
                                                                    title: aname_share_m.get_value(),
                                                                    kind: MediaKind::Music,
                                                                    subtitle: Some("Artist".to_string()),
                                                                    year: None,
                                                                    tmdb_id: None,
                                                                };
                                                                app.open_discuss_with_media_ref_and_body(media_ref, None);
                                                            }
                                                        >
                                                            <Icon name=IconName::Share2 class="af-icon--sm" />
                                                            <span>"Share to Chat"</span>
                                                        </button>

                                                        <div class="mh-menu-divider" role="separator"></div>
                                                        <button
                                                            type="button"
                                                            class="mh-menu-item"
                                                                    data-tone="bad"
                                                            role="menuitem"
                                                            on:click=move |_| {
                                                                more_menu_open.set(false);
                                                                return_focus_to_more.set(true);
                                                                remove_confirm.set(true);
                                                            }
                                                        >
                                                            <Icon name=IconName::Trash2 class="af-icon--sm" />
                                                            <span>"Remove from Library"</span>
                                                        </button>
                                                    </HeaderOverflowMenu>
                                                }
                                            }
                                        </div>
                                    </div>
                                </header>

                                <Show when=move || remove_confirm.get()>
                                    <Callout
                                        tone="warn"
                                        title=format!("Remove {} from Library Artists?", aname_rm.get_value())
                                        body="This removes the artist entry from your Artists list. Individual songs stay in your library until removed."
                                    >
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            data-tone="bad"
                                            disabled=move || removing.get()
                                            on:click=move |_| {
                                                let id_del = aid_rm.get_value();
                                                removing.set(true);
                                                spawn_local(async move {
                                                    let url = format!(
                                                        "/api/hub/music/library/artists/{}",
                                                        encode_uri_component(&id_del)
                                                    );
                                                    let res = api_delete::<serde_json::Value>(&url).await;
                                                    let _ = removing.try_set(false);
                                                    match res {
                                                        Ok(_) => {
                                                            app.show_toast("ok", "Removed artist from Library.");
                                                            app.navigate("/music/library/artists");
                                                        }
                                                        Err(e) => app.show_toast("bad", &e.message),
                                                    }
                                                });
                                            }
                                        >
                                            {move || if removing.get() { "Removing…" } else { "Remove Artist" }}
                                        </button>
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            on:click=move |_| remove_confirm.set(false)
                                        >
                                            "Cancel"
                                        </button>
                                    </Callout>
                                </Show>

                                {(!lib_albums.is_empty()).then(|| view! {
                                    <section class="mu-shelf">
                                        <MusicSectionHead title="Albums" />
                                        <div class="mu-shelf-grid">
                                            {lib_albums.into_iter().map(|alb| view! {
                                                <AlbumCard album=alb in_library_route=true />
                                            }).collect_view()}
                                        </div>
                                    </section>
                                })}

                                {if lib_tracks.is_empty() {
                                    view! {
                                        <MusicEmptyState
                                            icon=IconName::Music
                                            title="No songs yet"
                                            hint="Songs by this artist that you add to your library show here."
                                        >
                                            <button
                                                type="button"
                                                class="af-v2-btn-primary"
                                                on:click=move |_| app.navigate(&cat_href_empty)
                                            >
                                                "Open Artist Page"
                                            </button>
                                        </MusicEmptyState>
                                    }.into_any()
                                } else {
                                    view! {
                                        <section class="mu-shelf">
                                            <MusicSectionHead title="Songs" />
                                            <div class="mu-track-list">
                                                {lib_tracks.into_iter().enumerate().map(|(i, t)| {
                                                    let mk = format!("lib-art:{}:{}:{i}", aid_src, t.track_ref);
                                                    view! {
                                                        <TrackRow
                                                            track=t
                                                            index=i as u32 + 1
                                                            queue_tracks=all_tracks.clone()
                                                            queue_index=i
                                                            queue_source=format!("library:artist:{aid_src}")
                                                            menu_key=mk
                                                            on_get_info=Callback::new(move |tr| get_info_tracks.set(vec![tr]))
                                                            on_replace=Callback::new(move |tr| replace_track.set(Some(tr)))
                                                            on_state_change=Callback::new(move |_| reload.update(|v| *v += 1))
                                                        />
                                                    }
                                                }).collect_view()}
                                            </div>
                                        </section>
                                    }.into_any()
                                }}
                            </div>
                        }.into_any()
                    }
                }}
            </section>

            <GetInfoModal
                tracks=get_info_tracks
                on_saved=Callback::new(move |_| reload.update(|v| *v += 1))
                on_request_replace=Callback::new(move |t| replace_track.set(Some(t)))
            />
            <FindReplacementModal
                track=replace_track
                on_replaced=Callback::new(move |_| reload.update(|v| *v += 1))
            />
        </LibraryDetailShell>
    }
}

#[component]
pub fn MusicLibraryAlbumPage(id: String) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();
    let target_id = StoredValue::new(id);
    let data = RwSignal::new(None::<Result<MusicAlbumPage, String>>);
    let reload = RwSignal::new(0u64);
    let is_pinned = RwSignal::new(false);
    let fav_busy = RwSignal::new(false);
    let pin_busy = RwSignal::new(false);
    let adding_complete = RwSignal::new(false);
    let remove_confirm = RwSignal::new(false);
    let removing = RwSignal::new(false);
    let more_menu_open = RwSignal::new(false);
    let more_trigger_ref = NodeRef::<leptos::html::Button>::new();
    let return_focus_to_more = RwSignal::new(false);
    let sheet_was_open = StoredValue::new(false);

    Effect::new(move |_| {
        let now_open =
            remove_confirm.get() || music.is_some_and(|m| m.add_to_playlist.with(Option::is_some));
        let prev = sheet_was_open.get_value();
        sheet_was_open.set_value(now_open);
        if prev && !now_open && return_focus_to_more.get_untracked() {
            return_focus_to_more.set(false);
            spawn_local(async move {
                TimeoutFuture::new(0).await;
                if let Some(btn) = more_trigger_ref.try_get_untracked().flatten() {
                    let _ = btn.focus();
                }
            });
        }
    });

    let get_info_tracks = RwSignal::new(Vec::<MusicTrack>::new());
    let replace_track = RwSignal::new(None::<MusicTrack>);

    Effect::new(move |_| {
        reload.track();
        if let Some(m) = music {
            let _ = m.library_revision.get();
        }
        let aid = target_id.get_value();
        spawn_local(async move {
            let url = format!(
                "/api/hub/music/library/albums/{}",
                encode_uri_component(&aid)
            );
            let res = api_get::<MusicAlbumPage>(&url).await.map_err(|e| e.message);
            let _ = data.try_set(Some(res));
            if let Ok(pins) = api_get::<Vec<MusicPin>>("/api/hub/music/pins").await {
                let _ = is_pinned.try_set(
                    pins.iter()
                        .any(|p| p.kind == MusicPinKind::Album && p.target_id == aid),
                );
            }
        });
    });

    view! {
        <LibraryDetailShell active_section="albums">
            <section class="mu-lib-view">
                <MusicBackLink
                    fallback_href="/music/library/albums"
                    label="Albums"
                />

                {move || match data.get() {
                    None => view! { <MusicLoading kind=MusicLoadingKind::Album /> }.into_any(),
                    Some(Err(err)) => view! {
                        <LibraryLoadFailed
                            what="this album"
                            err=err
                            on_retry=Callback::new(move |_| reload.update(|v| *v += 1))
                        />
                    }.into_any(),
                    Some(Ok(page)) => {
                        let alb = page.album.clone();
                        // Only compilations of others: the artist appears there, the album is not theirs.
                        let more_title = if page.more_by_artist.iter().any(|other| {
                            other
                                .artists
                                .iter()
                                .any(|a| alb.artists.iter().any(|own| own.name == a.name))
                        }) {
                            "More by This Artist"
                        } else {
                            "Appears On"
                        };
                        let aid = alb.id.clone();
                        let atitle = alb.title.clone();
                        let cat_href = format!("/music/album/{}", encode_uri_component(&aid));
                        let cat_href_foot = cat_href.clone();
                        let fav_sig = RwSignal::new(alb.favorite);

                        let lib_count = page.tracks.len();
                        let total_known = alb.track_count.unwrap_or(lib_count as u32) as usize;
                        let dur_str = page
                            .duration_ms
                            .filter(|&ms| ms > 0)
                            .map(|ms| format!(", {}", format_total_duration_ms(ms)))
                            .unwrap_or_default();
                        let songs = if page.complete_available && lib_count < total_known {
                            format!("{lib_count} of {total_known} songs{dur_str}")
                        } else {
                            format!("{}{dur_str}", count_label(lib_count as u64, "song", "songs"))
                        };
                        let facts = [
                            Some(alb.kind.label().to_string()),
                            page.tracks
                                .iter()
                                .find_map(|t| t.genre.clone().filter(|g| !g.trim().is_empty())),
                            alb.year.map(|y| y.to_string()),
                            Some(songs),
                        ]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(" · ");
                        // A track names its artist only where it is not the album's own.
                        let album_artists = StoredValue::new(artist_names(&alb.artists));
                        let all = Arc::new(page.tracks.clone());
                        let play_tracks = page.tracks.clone();
                        let shuf_tracks = page.tracks.clone();
                        let add_pl_tracks = page.tracks.clone();
                        let disc_groups = group_tracks_by_disc(&page.tracks);
                        let multi_disc = disc_groups.len() > 1;
                        let src_play = format!("library:album:{aid}");
                        let src_shuf = src_play.clone();
                        let src_rows = src_play.clone();

                        let aid_fav = aid.clone();
                        let aid_pin = aid.clone();
                        let aid_add_foot = aid.clone();
                        let aid_rm = StoredValue::new(aid.clone());
                        let atitle_rm = StoredValue::new(atitle.clone());
                        let aid_share = aid.clone();
                        let atitle_share = atitle.clone();
                        let artist_line = artist_names(&alb.artists);
                        let alb_year = alb.year;

                        let add_remaining = move |id_add: String| {
                            if adding_complete.get_untracked() {
                                return;
                            }
                            adding_complete.set(true);
                            spawn_local(async move {
                                let url = format!(
                                    "/api/hub/music/library/albums/{}",
                                    encode_uri_component(&id_add)
                                );
                                let res = api_put::<serde_json::Value, MusicAlbumPage>(
                                    &url,
                                    &serde_json::json!({}),
                                )
                                .await;
                                let _ = adding_complete.try_set(false);
                                match res {
                                    Ok(updated) => {
                                        let _ = data.try_set(Some(Ok(updated)));
                                        app.show_toast("ok", "Added complete album to Library.");
                                    }
                                    Err(e) => app.show_toast("bad", &e.message),
                                }
                            });
                        };

                        view! {
                            <div class="mu-lib-sections">
                                <header class="mu-detail-head mu-lib-album-head">
                                    <div class="mu-detail-cover">
                                        <MusicArtwork
                                            art=alb.art.clone()
                                            alt=alb.title.clone()
                                            size=240
                                        />
                                    </div>
                                    <div class="mu-detail-meta">
                                        <h1 class="mu-page-title mu-detail-title">
                                            {alb.title.clone()}
                                            {alb.explicit.then(|| view! { "\u{a0}" <ExplicitBadge /> })}
                                        </h1>
                                        <div class="mu-detail-by">
                                            {alb.artists.iter().enumerate().map(|(idx, artist)| {
                                                let sep = (idx + 1 < alb.artists.len()).then_some(", ");
                                                match artist.id.clone() {
                                                    Some(art_id) if art_id != "art_various" => {
                                                        let href = format!("/music/library/artist/{}", encode_uri_component(&art_id));
                                                        view! {
                                                            <span>
                                                                <button
                                                                    type="button"
                                                                    class="mu-inline-link mu-detail-artist-link"
                                                                    on:click=move |_| app.navigate(&href)
                                                                >
                                                                    {artist.name.clone()}
                                                                </button>
                                                                {sep}
                                                            </span>
                                                        }.into_any()
                                                    }
                                                    _ => view! { <span>{artist.name.clone()}{sep}</span> }.into_any(),
                                                }
                                            }).collect_view()}
                                        </div>
                                        <p class="mu-detail-facts">{facts}</p>
                                        <div class="mu-detail-actions">
                                            <button
                                                type="button"
                                                class="af-v2-btn-primary"
                                                on:click=move |_| {
                                                    if let Some(m) = music {
                                                        m.play_now(play_tracks.clone(), 0, src_play.clone());
                                                    }
                                                }
                                            >
                                                <Icon name=IconName::Play class="af-icon--sm" />
                                                <span>"Play"</span>
                                            </button>
                                            <button
                                                type="button"
                                                class="af-v2-btn"
                                                on:click=move |_| {
                                                    if let Some(m) = music {
                                                        m.shuffle_play(shuf_tracks.clone(), src_shuf.clone());
                                                    }
                                                }
                                            >
                                                <Icon name=IconName::Shuffle class="af-icon--sm" />
                                                <span>"Shuffle"</span>
                                            </button>

                                            <FavoriteButton
                                                favorite=Signal::derive(move || fav_sig.get())
                                                label=alb.title.clone()
                                                on_toggle=Callback::new(move |next| {
                                                    if fav_busy.get_untracked() {
                                                        return;
                                                    }
                                                    fav_busy.set(true);
                                                    let url = format!(
                                                        "/api/hub/music/albums/{}/favorite",
                                                        encode_uri_component(&aid_fav)
                                                    );
                                                    spawn_local(async move {
                                                        let res = api_put::<MusicEntityFavoriteRequest, serde_json::Value>(
                                                            &url,
                                                            &MusicEntityFavoriteRequest { favorite: next },
                                                        )
                                                        .await;
                                                        let _ = fav_busy.try_set(false);
                                                        match res {
                                                            Ok(_) => {
                                                                let _ = fav_sig.try_set(next);
                                                                app.show_toast(
                                                                    "ok",
                                                                    if next { "Favorited album." } else { "Removed album from favorites." },
                                                                );
                                                            }
                                                            Err(e) => app.show_toast("bad", &e.message),
                                                        }
                                                    });
                                                })
                                            />

                                            {
                                                let atitle_menu = alb.title.clone();
                                                let add_pl_m = StoredValue::new(add_pl_tracks.clone());
                                                let cat_href_m = StoredValue::new(cat_href.clone());
                                                let aid_pin_m = StoredValue::new(aid_pin.clone());
                                                let aid_share_m = StoredValue::new(aid_share.clone());
                                                let atitle_share_m = StoredValue::new(atitle_share.clone());
                                                let artist_line_m = StoredValue::new(artist_line.clone());
                                                let partial_m = page.complete_available;
                                                view! {
                                                    <HeaderOverflowMenu
                                                        open=more_menu_open
                                                        trigger_ref=more_trigger_ref
                                                        title=atitle_menu
                                                        menu_label="Album actions"
                                                        busy=Signal::derive(move || pin_busy.get())
                                                    >
                                                        <button
                                                            type="button"
                                                            class="mh-menu-item"
                                                            role="menuitem"
                                                            on:click=move |_| {
                                                                more_menu_open.set(false);
                                                                navigate_from_menu(&app, &cat_href_m.get_value());
                                                            }
                                                        >
                                                            <Icon
                                                                name=if partial_m { IconName::Disc3 } else { IconName::ExternalLink }
                                                                class="af-icon--sm"
                                                            />
                                                            <span>"Show Complete Album"</span>
                                                        </button>

                                                        <button
                                                            type="button"
                                                            class="mh-menu-item"
                                                            role="menuitem"
                                                            disabled=add_pl_m.with_value(Vec::is_empty)
                                                            on:click=move |_| {
                                                                more_menu_open.set(false);
                                                                return_focus_to_more.set(true);
                                                                if let Some(m) = music {
                                                                    m.open_add_to_playlist(add_pl_m.get_value());
                                                                }
                                                            }
                                                        >
                                                            <Icon name=IconName::ListPlus class="af-icon--sm" />
                                                            <span>"Add to Playlist"</span>
                                                        </button>

                                                        <button
                                                            type="button"
                                                            class="mh-menu-item"
                                                            role="menuitem"
                                                            disabled=move || pin_busy.get()
                                                            on:click=move |_| {
                                                                more_menu_open.set(false);
                                                                pin_busy.set(true);
                                                                let id_p = aid_pin_m.get_value();
                                                                spawn_local(async move {
                                                                    let res = toggle_music_pin(MusicPinKind::Album, &id_p).await;
                                                                    let _ = pin_busy.try_set(false);
                                                                    match res {
                                                                        Ok((pinned, _)) => {
                                                                            let _ = is_pinned.try_set(pinned);
                                                                            app.show_toast("ok", if pinned { "Pinned album to Library." } else { "Unpinned." });
                                                                        }
                                                                        Err(e) => app.show_toast("warn", &e),
                                                                    }
                                                                    if let Some(btn) = more_trigger_ref.try_get_untracked().flatten() {
                                                                        let _ = btn.focus();
                                                                    }
                                                                });
                                                            }
                                                        >
                                                            {move || if is_pinned.get() {
                                                                view! { <Icon name=IconName::PinOff class="af-icon--sm" /> }.into_any()
                                                            } else {
                                                                view! { <Icon name=IconName::Pin class="af-icon--sm" /> }.into_any()
                                                            }}
                                                            <span>{move || if is_pinned.get() { "Unpin" } else { "Pin" }}</span>
                                                        </button>

                                                        <button
                                                            type="button"
                                                            class="mh-menu-item"
                                                            role="menuitem"
                                                            on:click=move |_| {
                                                                more_menu_open.set(false);
                                                                let media_ref = MediaRef {
                                                                    item_id: music_chat_media_id("album", &aid_share_m.get_value()),
                                                                    title: atitle_share_m.get_value(),
                                                                    kind: MediaKind::Music,
                                                                    subtitle: Some(artist_line_m.get_value()),
                                                                    year: alb_year.map(u32::from),
                                                                    tmdb_id: None,
                                                                };
                                                                app.open_discuss_with_media_ref_and_body(media_ref, None);
                                                            }
                                                        >
                                                            <Icon name=IconName::Share2 class="af-icon--sm" />
                                                            <span>"Share to Chat"</span>
                                                        </button>

                                                        <div class="mh-menu-divider" role="separator"></div>
                                                        <button
                                                            type="button"
                                                            class="mh-menu-item"
                                                                    data-tone="bad"
                                                            role="menuitem"
                                                            on:click=move |_| {
                                                                more_menu_open.set(false);
                                                                return_focus_to_more.set(true);
                                                                remove_confirm.set(true);
                                                            }
                                                        >
                                                            <Icon name=IconName::Trash2 class="af-icon--sm" />
                                                            <span>"Remove from Library"</span>
                                                        </button>
                                                    </HeaderOverflowMenu>
                                                }
                                            }
                                        </div>
                                    </div>
                                </header>

                                <Show when=move || remove_confirm.get()>
                                    <Callout
                                        tone="warn"
                                        title=format!("Remove \"{}\" from Library?", atitle_rm.get_value())
                                        body="Removes this album and its songs from your library. Playlists keep their songs."
                                    >
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            data-tone="bad"
                                            disabled=move || removing.get()
                                            on:click=move |_| {
                                                let id_del = aid_rm.get_value();
                                                removing.set(true);
                                                spawn_local(async move {
                                                    let url = format!(
                                                        "/api/hub/music/library/albums/{}",
                                                        encode_uri_component(&id_del)
                                                    );
                                                    let res = api_delete::<serde_json::Value>(&url).await;
                                                    let _ = removing.try_set(false);
                                                    match res {
                                                        Ok(_) => {
                                                            app.show_toast("ok", "Removed album from Library.");
                                                            app.navigate("/music/library/albums");
                                                        }
                                                        Err(e) => app.show_toast("bad", &e.message),
                                                    }
                                                });
                                            }
                                        >
                                            {move || if removing.get() { "Removing…" } else { "Remove Album" }}
                                        </button>
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            on:click=move |_| remove_confirm.set(false)
                                        >
                                            "Cancel"
                                        </button>
                                    </Callout>
                                </Show>

                                <div class="mu-disc-groups">
                                    {disc_groups.into_iter().map(|(disc_no, items)| {
                                        let all_ref = all.clone();
                                        let src_ref = src_rows.clone();
                                        let aid_ref = aid.clone();
                                        view! {
                                            <div class="mu-disc-group">
                                                {multi_disc.then(|| view! {
                                                    <h2 class="mu-disc-heading">{format!("Disc {disc_no}")}</h2>
                                                })}
                                                <div class="mu-track-list">
                                                    {items.into_iter().map(|(queue_idx, t)| {
                                                        let own_artist = !album_artists.with_value(|names| *names == artist_names(&t.artists));
                                                        let num = t.track_no.map(u32::from).unwrap_or(queue_idx as u32 + 1);
                                                        let mk = format!("lib-alb:{aid_ref}:{}:{queue_idx}", t.track_ref);
                                                        view! {
                                                            <TrackRow
                                                                track=t
                                                                index=num
                                                                show_art=false
                                                                show_album=false
                                                                show_artist=own_artist
                                                                queue_tracks=all_ref.clone()
                                                                queue_index=queue_idx
                                                                queue_source=src_ref.clone()
                                                                menu_key=mk
                                                                on_get_info=Callback::new(move |tr| get_info_tracks.set(vec![tr]))
                                                                on_replace=Callback::new(move |tr| replace_track.set(Some(tr)))
                                                                on_state_change=Callback::new(move |_| reload.update(|v| *v += 1))
                                                            />
                                                        }
                                                    }).collect_view()}
                                                </div>
                                            </div>
                                        }
                                    }).collect_view()}
                                </div>

                                {page.complete_available.then(|| {
                                    let href_f = cat_href_foot.clone();
                                    let id_add = aid_add_foot.clone();
                                    let remaining = total_known.saturating_sub(lib_count);
                                    let foot_heading = if remaining > 0 {
                                        format!(
                                            "{remaining} more {} on the full album",
                                            if remaining == 1 { "song" } else { "songs" }
                                        )
                                    } else {
                                        "There is more on the full album".to_string()
                                    };
                                    view! {
                                        <div class="mu-partial-album-foot">
                                            <span>{foot_heading}</span>
                                            <div class="mu-lib-head-actions">
                                                <button
                                                    type="button"
                                                    class="af-v2-btn"
                                                    on:click=move |_| app.navigate(&href_f)
                                                >
                                                    <Icon name=IconName::Disc3 class="af-icon--sm" />
                                                    <span>"Show Complete Album"</span>
                                                </button>
                                                <button
                                                    type="button"
                                                    class="af-v2-btn"
                                                    disabled=move || adding_complete.get()
                                                    on:click=move |_| add_remaining(id_add.clone())
                                                >
                                                    <Icon name=IconName::Plus class="af-icon--sm" />
                                                    <span>{move || if adding_complete.get() { "Adding…" } else { "Add Remaining Songs" }}</span>
                                                </button>
                                            </div>
                                        </div>
                                    }
                                })}

                                {(!page.more_by_artist.is_empty()).then(|| view! {
                                    <section class="mu-shelf">
                                        <MusicSectionHead title=more_title />
                                        <div class="mu-shelf-rail">
                                            {page.more_by_artist.into_iter().map(|a| view! {
                                                <AlbumCard album=a in_library_route=true />
                                            }).collect_view()}
                                        </div>
                                    </section>
                                })}
                            </div>
                        }.into_any()
                    }
                }}
            </section>

            <GetInfoModal
                tracks=get_info_tracks
                on_saved=Callback::new(move |_| reload.update(|v| *v += 1))
                on_request_replace=Callback::new(move |t| replace_track.set(Some(t)))
            />
            <FindReplacementModal
                track=replace_track
                on_replaced=Callback::new(move |_| reload.update(|v| *v += 1))
            />
        </LibraryDetailShell>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_tracks_by_disc_orders_discs_and_preserves_queue_indices() {
        let mk = |id: &str, disc: Option<u16>, track: u16| MusicTrack {
            track_ref: id.to_string(),
            title: id.to_string(),
            disc_no: disc,
            track_no: Some(track),
            ..Default::default()
        };
        let tracks = vec![
            mk("trk_001", Some(1), 1),
            mk("trk_002", Some(1), 2),
            mk("trk_003", Some(2), 1),
            mk("trk_004", None, 3),
        ];
        let groups = group_tracks_by_disc(&tracks);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0, 1);
        assert_eq!(groups[0].1.len(), 3);
        assert_eq!(groups[0].1[2].0, 3);
        assert_eq!(groups[1].0, 2);
        assert_eq!(groups[1].1[0].0, 2);
    }
}
