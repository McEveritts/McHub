//! `/music/friends` Friends listening activity, opt-in privacy toggle, Listen Together room,
//! weekly Friends Mix, and collaborative playlists manager.
use std::sync::Arc;

use leptos::prelude::*;
use mchub_models::{
    MusicArt, MusicFriendActivity, MusicPlaylistPage, MusicPlaylistSummary, MusicTrack,
    MusicTrackFavoriteRequest,
};
use wasm_bindgen_futures::spawn_local;

use crate::api::{api_get, api_put, encode_uri_component, fmt_relative_time};
use crate::components::{Avatar, Dot};
use crate::icons::{Icon, IconName};
use crate::music::components::{
    format_duration_ms, format_total_duration_ms, ExplicitBadge, FavoriteButton, MusicArtwork,
    MusicArtworkShape, MusicBackLink, MusicEmptyState, TrackMenu, TrackRow,
};
use crate::music::social::{
    extract_invite_code_from_input, leave_party, share_to_chat, ListenTogetherPanel,
};
use crate::music::state::music_ctx;
use crate::music::ui::{
    MusicLoading, MusicLoadingKind, MusicPageHeader, MusicSectionHead, NowPlayingBars,
};
use crate::pages::music::for_you::MixCover;
use crate::pages::music::library::{count_label, LibraryLoadFailed};
use crate::pages::music::members::PlaylistMembersDialog;
use crate::pages::tube_views::go;

#[component]
pub fn MusicFriendsPage() -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();

    let activity = RwSignal::new(None::<Result<Vec<MusicFriendActivity>, String>>);
    let playlist = RwSignal::new(None::<MusicPlaylistPage>);
    let collab_playlists = RwSignal::new(None::<Result<Vec<MusicPlaylistSummary>, String>>);
    let reload = RwSignal::new(0u64);

    // Collaborative playlist members dialog state (usable directly from Friends).
    let members_open = RwSignal::new(false);
    let members_pl_id = RwSignal::new(String::new());
    let members_pl_title = RwSignal::new(String::new());

    // Quick join-by-invite input for collaborative playlists.
    let invite_input = RwSignal::new(String::new());
    let invite_input_err = RwSignal::new(None::<String>);

    // Ensure prefs are hydrated so the opt-in toggle reads real saved state.
    Effect::new(move |_| {
        if let Some(m) = music {
            if !m.prefs_loaded.get() {
                m.ensure_hydrated();
            }
        }
    });

    let prefs_loaded = Memo::new(move |_| music.is_some_and(|m| m.prefs_loaded.get()));
    let sharing_on =
        Memo::new(move |_| music.is_some_and(|m| m.prefs.with(|env| env.prefs.share_listening)));

    let activity_seq = StoredValue::new(0u64);
    let collab_seq = StoredValue::new(0u64);

    // Load Friends activity & weekly Friends Mix; automatically refresh on live WS activity_revision.
    Effect::new(move |_| {
        reload.track();
        if let Some(m) = music {
            m.activity_revision.track();
        }
        let seq = activity_seq
            .try_update_value(|n| {
                *n = n.wrapping_add(1);
                *n
            })
            .unwrap_or(1);
        spawn_local(async move {
            let res = api_get::<Vec<MusicFriendActivity>>("/api/hub/music/friends/activity")
                .await
                .map_err(|e| e.message);
            if activity_seq.try_get_value() != Some(seq) {
                return;
            }
            let _ = activity.try_set(Some(res));

            if let Ok(pl) = api_get::<MusicPlaylistPage>("/api/hub/music/friends/playlist").await {
                if activity_seq.try_get_value() == Some(seq) {
                    let _ = playlist.try_set(Some(pl));
                }
            }
        });
    });

    // Load collaborative playlists; automatically refresh on playlist/library WS updates.
    Effect::new(move |_| {
        reload.track();
        if let Some(m) = music {
            m.playlist_revision.track();
            m.library_revision.track();
        }
        let seq = collab_seq
            .try_update_value(|n| {
                *n = n.wrapping_add(1);
                *n
            })
            .unwrap_or(1);
        spawn_local(async move {
            match api_get::<Vec<MusicPlaylistSummary>>("/api/hub/music/playlists").await {
                Ok(list) => {
                    if collab_seq.try_get_value() != Some(seq) {
                        return;
                    }
                    let collabs = list.into_iter().filter(|p| p.collaborative).collect();
                    let _ = collab_playlists.try_set(Some(Ok(collabs)));
                }
                // A list that is already on the page stays there.
                Err(e) => {
                    if collab_seq.try_get_value() != Some(seq) {
                        return;
                    }
                    let _ = collab_playlists.try_update(|cur| {
                        if !matches!(cur, Some(Ok(_))) {
                            *cur = Some(Err(e.message));
                        }
                    });
                }
            }
        });
    });

    let on_toggle_sharing = move |_| {
        let Some(m) = music else {
            return;
        };
        if !m.prefs_loaded.get_untracked() {
            m.ensure_hydrated();
            return;
        }
        let next = !m.prefs.with_untracked(|env| env.prefs.share_listening);
        // Sole writer for MusicPrefs: never PUT directly.
        m.update_prefs(|p| p.share_listening = next);
        app.show_toast(
            "ok",
            if next {
                "Listening sharing turned on."
            } else {
                "Listening sharing turned off. Hidden immediately."
            },
        );
    };

    let on_open_invite_code = move |ev: web_sys::SubmitEvent| {
        ev.prevent_default();
        let raw = invite_input.get_untracked();
        if let Some(code) = extract_invite_code_from_input(&raw) {
            invite_input_err.set(None);
            invite_input.set(String::new());
            app.navigate(&format!("/music/join/{}", encode_uri_component(&code)));
        } else {
            invite_input_err.set(Some(
                "Enter an invite code (6–32 characters) or paste a /music/join/ link.".to_string(),
            ));
        }
    };

    let in_room = Memo::new(move |_| music.is_some_and(|m| m.party.with(Option::is_some)));
    let page_title = Signal::derive(move || {
        if in_room.get() {
            "Listen Together"
        } else {
            "Friends"
        }
        .to_string()
    });

    view! {
        <section class="mu-section mu-friends-page">
            <MusicBackLink fallback_href="/music" label="Listen Now" />
            <MusicPageHeader title=page_title>
                <div class="mu-lib-head-actions">
                    <Show when=move || in_room.get()>
                        <button
                            type="button"
                            class="af-v2-btn"
                            on:click=move |_| {
                                if let Some(m) = music {
                                    leave_party(m);
                                }
                            }
                        >
                            <Icon name=IconName::LogOut class="af-icon--sm" />
                            <span>"Leave"</span>
                        </button>
                    </Show>
                    <button
                        type="button"
                        class="af-v2-icon-btn"
                        data-variant="ghost"
                        aria-label="Refresh friends activity"
                        on:click=move |_| reload.update(|v| *v += 1)
                    >
                        <Icon name=IconName::RefreshCw class="af-icon--sm" />
                    </button>
                </div>
            </MusicPageHeader>

            // Listen Together room panel (start, join by code, live sync & controls).
            <ListenTogetherPanel />

            // Friends listening now & recently.
            <section class="mu-shelf" aria-label="Friends listening now and recently">
                <MusicSectionHead title="Listening Now and Recently" />

                {move || match activity.get() {
                    None => view! { <MusicLoading kind=MusicLoadingKind::Friends /> }.into_any(),
                    Some(Err(msg)) => view! {
                        <LibraryLoadFailed
                            what="listening activity"
                            err=msg
                            on_retry=Callback::new(move |_| reload.update(|v| *v += 1))
                        />
                    }
                    .into_any(),
                    Some(Ok(list)) if list.is_empty() => view! {
                        <MusicEmptyState
                            icon=IconName::Headphones
                            title="Quiet right now"
                            hint="Songs show up here when people in your home share what they play."
                        />
                    }
                    .into_any(),
                    Some(Ok(list)) => {
                        let tracks: Vec<MusicTrack> = list.iter().map(|a| a.track.clone()).collect();
                        let tracks = Arc::new(tracks);
                        view! {
                            <div class="mu-friend-grid">
                                {list
                                    .into_iter()
                                    .enumerate()
                                    .map(|(i, act)| {
                                        let when = fmt_relative_time(&act.played_at);
                                        let mk = format!("friend:{}:{i}", act.user.id);
                                        view! {
                                            <article class="mu-friend-card">
                                                <div class="mu-friend-card-head">
                                                    <Avatar user=act.user.clone() size="sm" />
                                                    <span class="mu-friend-name">{act.user.display_name}</span>
                                                    <span class="mu-friend-status">
                                                        {if act.listening_now {
                                                            view! {
                                                                <Dot tone="ok" />
                                                                <span>"Listening now"</span>
                                                            }
                                                            .into_any()
                                                        } else {
                                                            view! { <span>{when}</span> }.into_any()
                                                        }}
                                                    </span>
                                                </div>
                                                <div class="mu-track-list">
                                                    <TrackRow
                                                        track=act.track
                                                        show_album=false
                                                        mark_current=false
                                                        queue_tracks=tracks.clone()
                                                        queue_index=i
                                                        queue_source="friends"
                                                        menu_key=mk
                                                    />
                                                </div>
                                            </article>
                                        }
                                    })
                                    .collect_view()}
                            </div>
                        }
                        .into_any()
                    }
                }}
            </section>

            // Weekly Friends Mix playlist.
            {move || playlist.get().map(|pl| {
                let all_tracks: Vec<MusicTrack> = pl.items.iter().map(|i| i.track.clone()).collect();
                let play_tracks = all_tracks.clone();
                let shuf_tracks = all_tracks.clone();
                let mix_title = pl.playlist.title.clone();
                let mix_desc = pl.playlist.description.clone();
                let first_track = all_tracks.first().cloned();
                // Drawn from the first four different covers in the mix.
                let mut cover_tiles: Vec<MusicArt> = Vec::new();
                for art in all_tracks.iter().filter_map(|t| t.art.clone()) {
                    if cover_tiles.len() < 4 && cover_tiles.iter().all(|c| c.url != art.url) {
                        cover_tiles.push(art);
                    }
                }
                let dur_text = pl
                    .playlist
                    .duration_ms
                    .filter(|&ms| ms > 0)
                    .map(|ms| format!(", {}", format_total_duration_ms(ms)))
                    .unwrap_or_default();
                let facts = format!("{}{dur_text}", count_label(pl.items.len() as u64, "song", "songs"));

                view! {
                    <section class="mu-shelf" aria-label="Friends Mix">
                        <header class="mu-mix-head">
                            {if cover_tiles.is_empty() {
                                view! {
                                    <MixCover slug="friends" title=mix_title.clone() art=pl.playlist.art.clone() />
                                }
                                .into_any()
                            } else {
                                view! {
                                    <MusicArtwork art=None tiles=cover_tiles alt=mix_title.clone() size=140 />
                                }
                                .into_any()
                            }}
                            <div class="mu-detail-meta">
                                <h2 class="mu-sec-title">{mix_title.clone()}</h2>
                                <p class="mu-detail-facts">{facts}</p>
                                {(!mix_desc.trim().is_empty()).then(|| view! {
                                    <p class="mu-mix-desc">{mix_desc}</p>
                                })}
                                {(!all_tracks.is_empty()).then(|| view! {
                                    <div class="mu-detail-actions">
                                        <button
                                            type="button"
                                            class="af-v2-btn-primary"
                                            on:click=move |_| {
                                                if let Some(m) = music {
                                                    m.play_now(play_tracks.clone(), 0, "friends:mix");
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
                                                    m.shuffle_play(shuf_tracks.clone(), "friends:mix");
                                                }
                                            }
                                        >
                                            <Icon name=IconName::Shuffle class="af-icon--sm" />
                                            <span>"Shuffle"</span>
                                        </button>
                                        {first_track.map(|trk| {
                                            let title_share = mix_title.clone();
                                            view! {
                                                <button
                                                    type="button"
                                                    class="af-v2-icon-btn"
                                                    data-variant="ghost"
                                                    aria-label="Share to Chat"
                                                    title="Share to Chat"
                                                    on:click=move |_| {
                                                        share_to_chat(
                                                            app,
                                                            "track",
                                                            &trk.track_ref,
                                                            &trk.title,
                                                            Some(trk.artist_display()),
                                                            trk.year,
                                                            Some(format!("Listening to {title_share} in McHub Music")),
                                                        );
                                                    }
                                                >
                                                    <Icon name=IconName::Share2 class="af-icon--sm" />
                                                </button>
                                            }
                                        })}
                                    </div>
                                })}
                            </div>
                        </header>

                        {if pl.items.is_empty() {
                            view! {
                                <MusicEmptyState
                                    icon=IconName::ListMusic
                                    title="No songs in this mix yet"
                                    hint="It fills with what people in your home play, once they share it."
                                />
                            }
                            .into_any()
                        } else {
                            view! {
                                <div class="mu-pl-list">
                                    {pl.items
                                        .into_iter()
                                        .enumerate()
                                        .map(|(i, item)| {
                                            let mk = format!("friends-mix:{}", item.item_id);
                                            let added_by = item.added_by.clone();
                                            let track = item.track;
                                            let unavailable = track.state.unavailable;
                                            let explicit = track.explicit;
                                            let title = track.title.clone();
                                            let title_aria = title.clone();
                                            let art = track.art.clone();
                                            let artists = track.artists.clone();
                                            let album = track.album.clone();
                                            let duration_label = track
                                                .duration_ms
                                                .map(format_duration_ms)
                                                .unwrap_or_default();
                                            let fav_sig = RwSignal::new(track.state.favorite);
                                            let fav_tref = track.track_ref.clone();
                                            let fav_label = track.title.clone();
                                            let menu_track = track.clone();
                                            let tref_cur = track.track_ref.clone();
                                            let play_list = StoredValue::new(all_tracks.clone());

                                            let is_current = Memo::new(move |_| {
                                                music.is_some_and(|m| {
                                                    m.queue.with(|q| {
                                                        q.current
                                                            .and_then(|c| q.items.get(c as usize))
                                                            .is_some_and(|e| e.track.track_ref == tref_cur)
                                                    })
                                                })
                                            });
                                            let is_playing_here = Memo::new(move |_| {
                                                is_current.get() && music.is_some_and(|m| m.playing.get())
                                            });

                                            let play_row = move || {
                                                if unavailable {
                                                    app.show_toast("warn", "This song is currently unavailable.");
                                                    return;
                                                }
                                                if let Some(m) = music {
                                                    if is_current.get_untracked() {
                                                        m.toggle();
                                                    } else {
                                                        m.play_now(play_list.get_value(), i, "friends:mix");
                                                    }
                                                }
                                            };

                                            view! {
                                                <div
                                                    class=move || {
                                                        let mut cls = String::from("mu-pl-row mu-friends-mix-row");
                                                        if is_current.get() {
                                                            cls.push_str(" mu-track-row--active");
                                                        }
                                                        if unavailable {
                                                            cls.push_str(" mu-track-row--unavailable");
                                                        }
                                                        cls
                                                    }
                                                >
                                                    <button
                                                        type="button"
                                                        class="mu-track-play"
                                                        disabled=unavailable
                                                        aria-label=move || {
                                                            if is_playing_here.get() {
                                                                format!("Pause {title_aria}")
                                                            } else {
                                                                format!("Play {title_aria}")
                                                            }
                                                        }
                                                        on:click=move |_| play_row()
                                                    >
                                                        <span class="mu-track-art-wrap">
                                                            <MusicArtwork
                                                                art=art.clone()
                                                                alt=title.clone()
                                                                size=40
                                                                thumb=true
                                                            />
                                                            <span class="mu-track-play-badge" aria-hidden="true">
                                                                {move || is_current.get().then(|| view! {
                                                                    <NowPlayingBars playing=is_playing_here />
                                                                })}
                                                                {move || {
                                                                    let name = if is_playing_here.get() { IconName::Pause } else { IconName::Play };
                                                                    view! { <Icon name=name class="af-icon--sm" /> }
                                                                }}
                                                            </span>
                                                        </span>
                                                    </button>

                                                    <div class="mu-track-main mu-pl-track-main">
                                                        <div class="mu-track-title-line">
                                                            <button
                                                                type="button"
                                                                class="mu-track-title-btn"
                                                                disabled=unavailable
                                                                on:click=move |_| play_row()
                                                            >
                                                                <span class="mu-track-title">{title}</span>
                                                            </button>
                                                            {explicit.then(|| view! { <ExplicitBadge /> })}
                                                        </div>
                                                        <div class="mu-track-artists">
                                                            <span class="mu-artist-line">
                                                                {if artists.is_empty() {
                                                                    view! { <span class="mu-track-artist-plain">"Unknown Artist"</span> }.into_any()
                                                                } else {
                                                                    let count = artists.len();
                                                                    artists
                                                                        .into_iter()
                                                                        .enumerate()
                                                                        .map(|(ai, artist)| {
                                                                            let sep = (ai + 1 < count).then_some(", ");
                                                                            match artist.id {
                                                                                Some(aid) => {
                                                                                    let href = format!("/music/artist/{}", encode_uri_component(&aid));
                                                                                    let follow = go(app, href.clone());
                                                                                    view! {
                                                                                        <span class="mu-artist-link-wrap">
                                                                                            <a
                                                                                                class="mu-inline-link"
                                                                                                href=href
                                                                                                on:click=move |ev| {
                                                                                                    ev.stop_propagation();
                                                                                                    follow(ev);
                                                                                                }
                                                                                            >
                                                                                                {artist.name}
                                                                                            </a>
                                                                                            {sep}
                                                                                        </span>
                                                                                    }.into_any()
                                                                                }
                                                                                None => view! {
                                                                                    <span class="mu-track-artist-plain">
                                                                                        {artist.name}{sep}
                                                                                    </span>
                                                                                }.into_any(),
                                                                            }
                                                                        })
                                                                        .collect_view()
                                                                        .into_any()
                                                                }}
                                                            </span>
                                                            {unavailable.then(|| view! {
                                                                <span class="mu-track-unavailable">"Unavailable"</span>
                                                            })}
                                                        </div>
                                                    </div>

                                                    <div class="mu-track-album">
                                                        {match album {
                                                            Some(alb) => match alb.id {
                                                                Some(aid) => {
                                                                    let href = format!("/music/album/{}", encode_uri_component(&aid));
                                                                    let follow = go(app, href.clone());
                                                                    view! {
                                                                        <a
                                                                            class="mu-inline-link mu-track-album-link"
                                                                            href=href
                                                                            on:click=move |ev| {
                                                                                ev.stop_propagation();
                                                                                follow(ev);
                                                                            }
                                                                        >
                                                                            {alb.name}
                                                                        </a>
                                                                    }.into_any()
                                                                }
                                                                None => view! { <span class="mu-track-album-text">{alb.name}</span> }.into_any(),
                                                            },
                                                            None => view! { <span class="mu-track-album-text">""</span> }.into_any(),
                                                        }}
                                                    </div>

                                                    {match added_by {
                                                        Some(user) => {
                                                            let uname = if !user.display_name.trim().is_empty() {
                                                                user.display_name.clone()
                                                            } else {
                                                                user.username.clone()
                                                            };
                                                            let chip_title = format!("Played by {uname}");
                                                            view! {
                                                                <div class="mu-pl-added-by" title=chip_title>
                                                                    <Avatar user=user size="sm" />
                                                                    <span class="mu-pl-adder-name">{uname}</span>
                                                                </div>
                                                            }.into_any()
                                                        }
                                                        None => view! {
                                                            <div class="mu-pl-added-by mu-pl-added-by--empty" aria-hidden="true"></div>
                                                        }.into_any(),
                                                    }}

                                                    <div class="mu-track-actions">
                                                        <FavoriteButton
                                                            favorite=Signal::derive(move || fav_sig.get())
                                                            label=fav_label
                                                            compact=true
                                                            on_toggle=Callback::new(move |next_fav| {
                                                                let url = format!(
                                                                    "/api/hub/music/tracks/{}/favorite",
                                                                    encode_uri_component(&fav_tref)
                                                                );
                                                                spawn_local(async move {
                                                                    match api_put::<MusicTrackFavoriteRequest, serde_json::Value>(
                                                                        &url,
                                                                        &MusicTrackFavoriteRequest { favorite: next_fav },
                                                                    )
                                                                    .await
                                                                    {
                                                                        Ok(_) => {
                                                                            let _ = fav_sig.try_set(next_fav);
                                                                        }
                                                                        Err(err) => app.show_toast("bad", &err.message),
                                                                    }
                                                                });
                                                            })
                                                        />
                                                        <span class="mu-track-duration">{duration_label}</span>
                                                        <TrackMenu
                                                            track=menu_track
                                                            menu_key=mk
                                                        />
                                                    </div>
                                                </div>
                                            }
                                        })
                                        .collect_view()}
                                </div>
                            }
                            .into_any()
                        }}
                    </section>
                }
            })}

            // Collaborative Playlists & Join by Invite Code.
            <section class="mu-shelf" aria-label="Collaborative playlists">
                <MusicSectionHead title="Collaborative Playlists" />

                {move || {
                    let list = match collab_playlists.get() {
                        None => return view! { <MusicLoading kind=MusicLoadingKind::Rows /> }.into_any(),
                        Some(Err(msg)) => return view! {
                            <LibraryLoadFailed
                                what="your collaborative playlists"
                                err=msg
                                on_retry=Callback::new(move |_| {
                                    collab_playlists.set(None);
                                    reload.update(|v| *v += 1);
                                })
                            />
                        }
                        .into_any(),
                        Some(Ok(list)) => list,
                    };
                    if list.is_empty() {
                        view! {
                            <MusicEmptyState
                                icon=IconName::Users
                                title="No collaborative playlists yet"
                                hint="Open one of your playlists to invite people to it, or join one with a code below."
                            />
                        }
                        .into_any()
                    } else {
                        view! {
                            <div class="mu-collab-list">
                                {list
                                    .into_iter()
                                    .map(|pl| {
                                        let id_open = pl.id.clone();
                                        let id_members = pl.id.clone();
                                        let title_members = pl.title.clone();
                                        let people = if pl.is_owner { "Members & Invite" } else { "Members" };
                                        let sub = pl
                                            .owner
                                            .clone()
                                            .into_iter()
                                            .chain([count_label(u64::from(pl.track_count), "song", "songs")])
                                            .collect::<Vec<_>>()
                                            .join(" · ");

                                        view! {
                                            <div class="mu-collab-row">
                                                <button
                                                    type="button"
                                                    class="mu-collab-open"
                                                    on:click=move |_| {
                                                        app.navigate(&format!(
                                                            "/music/playlist/{}",
                                                            encode_uri_component(&id_open)
                                                        ));
                                                    }
                                                >
                                                    <MusicArtwork
                                                        art=pl.art.clone()
                                                        tiles=pl.cover_arts.clone()
                                                        alt=pl.title.clone()
                                                        size=48
                                                        shape=MusicArtworkShape::Square
                                                        thumb=true
                                                    />
                                                    <span class="mu-collab-copy">
                                                        <span class="mu-card-title">{pl.title}</span>
                                                        <span class="mu-card-meta">{sub}</span>
                                                    </span>
                                                </button>
                                                <button
                                                    type="button"
                                                    class="af-v2-btn"
                                                    aria-label=people
                                                    on:click=move |_| {
                                                        members_pl_id.set(id_members.clone());
                                                        members_pl_title.set(title_members.clone());
                                                        members_open.set(true);
                                                    }
                                                >
                                                    <Icon name=IconName::Users class="af-icon--sm" />
                                                    <span>{people}</span>
                                                </button>
                                            </div>
                                        }
                                    })
                                    .collect_view()}
                            </div>
                        }
                        .into_any()
                    }
                }}

                <form class="mu-collab-join-bar" on:submit=on_open_invite_code>
                    <label class="mu-party-note" for="mu-collab-invite-input">
                        "Got an invite to a playlist?"
                    </label>
                    <div class="mu-party-join-row">
                        <input
                            id="mu-collab-invite-input"
                            type="text"
                            class="af-v2-input mu-party-code-input"
                            placeholder="Invite code or link"
                            maxlength="128"
                            autocomplete="off"
                            prop:value=move || invite_input.get()
                            on:input=move |ev| {
                                invite_input.set(event_target_value(&ev));
                                if invite_input_err.with_untracked(Option::is_some) {
                                    invite_input_err.set(None);
                                }
                            }
                        />
                        <button type="submit" class="af-v2-btn">
                            "Open Invite"
                        </button>
                    </div>
                    {move || invite_input_err.get().map(|err| view! {
                        <p class="mu-inline-error" role="alert">{err}</p>
                    })}
                </form>
            </section>

            // Opt-in privacy switch (share_listening defaults to false).
            <button
                type="button"
                class="mh-pref-row mu-share-switch-row"
                role="switch"
                data-testid="share-listening-switch"
                aria-checked=move || sharing_on.get().to_string()
                disabled=move || !prefs_loaded.get()
                on:click=on_toggle_sharing
            >
                <span class="mh-pref-copy">
                    <span class="mh-pref-title">"Share my listening activity"</span>
                    <span class="mh-pref-hint">
                        {move || if sharing_on.get() {
                            "Others here see what you play now and what you played in the last 30 days."
                        } else {
                            "Off. When on, others here see what you play now and what you played in the last 30 days."
                        }}
                    </span>
                </span>
                <span
                    class=move || if sharing_on.get() { "mh-switch mh-switch--on" } else { "mh-switch" }
                    aria-hidden="true"
                >
                    <span class="mh-switch-thumb"></span>
                </span>
            </button>

            <PlaylistMembersDialog
                playlist_id=members_pl_id
                playlist_title=members_pl_title
                open=members_open
                on_changed=Callback::new(move |_| reload.update(|v| *v += 1))
            />
        </section>
    }
}
