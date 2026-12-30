//! `/music/*` sub-route parser, dispatcher, and page modules.

pub mod album;
pub mod artist;
pub mod charts;
pub mod folders;
pub mod for_you;
pub mod friends;
pub mod get_info;
pub mod history;
pub mod home;
pub mod import;
pub mod join;
pub mod library;
pub mod library_detail;
pub mod members;
pub mod mix;
pub mod moods;
pub mod new;
pub mod onboarding;
pub mod playlist;
pub mod radio;
pub mod replay;
pub mod search;
pub mod smart_editor;
pub mod station;
pub mod track;

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::focus_by_id;
use crate::music::components::MusicNavContext;

/// True when `raw` targets the Music SPA (`/music` or `/music/*`, ignoring query/hash).
pub fn is_music_path(raw: &str) -> bool {
    let pathname = raw.split(['?', '#']).next().unwrap_or("/");
    let trimmed = pathname.trim_end_matches('/');
    trimmed == "/music" || trimmed.starts_with("/music/")
}

/// Every canonical Music sub-route.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MusicRoute {
    Home,
    New,
    Radio,
    Search { query: String },
    Library { section: String },
    LibraryArtist { id: String },
    LibraryAlbum { id: String },
    Artist { id: String },
    Album { id: String },
    Playlist { id: String },
    Charts { country: Option<String> },
    Moods,
    Mood { token: String },
    Mix { slug: String },
    Station { id: String },
    Replay { period: Option<String> },
    History,
    Friends,
    Join { code: String },
    Track { track_ref: String },
}

impl MusicRoute {
    /// Active top-level navigation section key for `<MusicSubNav/>`.
    pub fn nav_section(&self) -> &'static str {
        match self {
            Self::Home
            | Self::Mix { .. }
            | Self::History
            | Self::Replay { .. }
            | Self::Friends
            | Self::Join { .. } => "home",
            Self::New | Self::Charts { .. } | Self::Moods | Self::Mood { .. } => "new",
            Self::Radio | Self::Station { .. } => "radio",
            Self::Library { .. } | Self::LibraryArtist { .. } | Self::LibraryAlbum { .. } => {
                "library"
            }
            Self::Playlist { id } => {
                if playlist::is_local_playlist_id(id) {
                    "library"
                } else {
                    "browse"
                }
            }
            Self::Search { .. } => "search",
            Self::Artist { .. } | Self::Album { .. } | Self::Track { .. } => "browse",
        }
    }
}

fn decode_percent(raw: &str, plus_as_space: bool) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'+' if plus_as_space => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                // `get` is `None` past the end and in the middle of a character.
                let val = raw
                    .get(i + 1..i + 3)
                    .and_then(|hex| u8::from_str_radix(hex, 16).ok());
                out.push(val.unwrap_or(b'%'));
                i += if val.is_some() { 3 } else { 1 };
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_value(query: &str, key: &str) -> Option<String> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| decode_percent(v, true))
        .filter(|v| !v.is_empty())
}

/// Parses any `/music` or `/music/*` URL (with optional `?query` and `#hash`) into a [`MusicRoute`].
pub fn parse_music_route(raw: &str) -> MusicRoute {
    let no_hash = raw.split('#').next().unwrap_or("/");
    let (pathname, query) = no_hash.split_once('?').unwrap_or((no_hash, ""));
    let trimmed = pathname.trim_end_matches('/');
    let rest = match trimmed.strip_prefix("/music") {
        Some(r) => r.trim_start_matches('/'),
        None => return MusicRoute::Home,
    };
    if rest.is_empty() {
        return MusicRoute::Home;
    }

    let segs: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
    match segs.as_slice() {
        [] => MusicRoute::Home,
        ["new"] => MusicRoute::New,
        ["radio"] => MusicRoute::Radio,
        ["search"] => MusicRoute::Search {
            query: query_value(query, "q").unwrap_or_default(),
        },
        ["library"] => MusicRoute::Library {
            section: "recent".to_string(),
        },
        ["library", "artist", id] => MusicRoute::LibraryArtist {
            id: decode_percent(id, false),
        },
        ["library", "album", id] => MusicRoute::LibraryAlbum {
            id: decode_percent(id, false),
        },
        ["library", section] => MusicRoute::Library {
            section: decode_percent(section, false),
        },
        ["artist", id] => MusicRoute::Artist {
            id: decode_percent(id, false),
        },
        ["album", id] => MusicRoute::Album {
            id: decode_percent(id, false),
        },
        ["playlist", id] => MusicRoute::Playlist {
            id: decode_percent(id, false),
        },
        ["charts"] => MusicRoute::Charts {
            country: query_value(query, "country"),
        },
        ["moods"] => MusicRoute::Moods,
        ["mood", token] => MusicRoute::Mood {
            token: decode_percent(token, false),
        },
        ["mix", slug] => MusicRoute::Mix {
            slug: decode_percent(slug, false),
        },
        ["station", id] => MusicRoute::Station {
            id: decode_percent(id, false),
        },
        ["replay"] => MusicRoute::Replay {
            period: query_value(query, "period"),
        },
        ["history"] => MusicRoute::History,
        ["friends"] => MusicRoute::Friends,
        ["join", code] => MusicRoute::Join {
            code: decode_percent(code, false),
        },
        ["track", id] => MusicRoute::Track {
            track_ref: decode_percent(id, false),
        },
        _ => MusicRoute::Home,
    }
}

fn normalized_music_pathname(raw: &str) -> &str {
    let p = raw
        .split(['?', '#'])
        .next()
        .unwrap_or(raw)
        .trim_end_matches('/');
    if p.is_empty() {
        "/"
    } else {
        p
    }
}

/// Updates the in-session Music path stack on SPA navigation or browser Back.
pub(crate) fn update_music_history_stack(stack: &mut Vec<String>, next: &str) {
    if !is_music_path(next) {
        return;
    }
    if stack.last().map(String::as_str) == Some(next) {
        return;
    }
    if stack.len() >= 2 && stack[stack.len() - 2] == next {
        stack.pop();
        return;
    }
    if let Some(last) = stack.last_mut() {
        if normalized_music_pathname(last) == normalized_music_pathname(next) {
            *last = next.to_string();
            return;
        }
    }
    stack.push(next.to_string());
    if stack.len() > 64 {
        let excess = stack.len() - 64;
        stack.drain(0..excess);
    }
}

#[component]
pub fn MusicPage() -> impl IntoView {
    let ctx = crate::app();

    let music_allowed = Memo::new(move |_| {
        ctx.session
            .with(|s| s.as_ref().is_some_and(|sess| sess.music.allowed))
    });

    // Never expose Music UI when disabled or user access is revoked (e.g. manifest shortcut when Music is off).
    let redirected_off = StoredValue::new(false);
    Effect::new(move |_| {
        let status = ctx.session.with(|s| {
            s.as_ref()
                .map(|sess| (sess.music.enabled, sess.music.allowed))
        });
        if let Some((enabled, allowed)) = status {
            if !allowed && !redirected_off.get_value() {
                redirected_off.set_value(true);
                let msg = if !enabled {
                    "Music is turned off on this server."
                } else {
                    "Music isn't enabled for your account."
                };
                ctx.show_toast("info", msg);
                ctx.replace_path("/");
            }
        }
    });

    let route = Memo::new(move |_| ctx.path.with(|p| parse_music_route(p)));
    let initial_path = ctx.path.get_untracked();
    let initial_tab = {
        let sec = parse_music_route(&initial_path).nav_section();
        if sec == "browse" {
            "home"
        } else {
            sec
        }
    };
    let initial_stack = if is_music_path(&initial_path) {
        vec![initial_path.clone()]
    } else {
        Vec::new()
    };
    let nav_ctx = MusicNavContext {
        last_tab: RwSignal::new(initial_tab),
        history_stack: RwSignal::new(initial_stack),
    };
    provide_context(nav_ctx);

    let last_cur_path = StoredValue::new(initial_path);

    Effect::new(move |_| {
        let cur = ctx.path.get();
        let prev = last_cur_path.get_value();
        if prev != cur {
            if is_music_path(&cur) {
                let cur_sec = parse_music_route(&cur).nav_section();
                if cur_sec != "browse" {
                    nav_ctx.last_tab.set(cur_sec);
                }
                nav_ctx.history_stack.update(|stack| {
                    update_music_history_stack(stack, &cur);
                });
            }
            last_cur_path.set_value(cur);
        }
    });

    let active_nav = Signal::derive(move || {
        route.with(|r| {
            let sec = r.nav_section();
            if sec == "browse" {
                nav_ctx.last_tab.get()
            } else {
                sec
            }
        })
    });

    // Global "/" shortcut on any Music page navigates to Search and focuses the field.
    // Registered in the capture phase so it runs before shell.rs's bubble-phase "/" handler
    // (which otherwise opens the Command Palette when no search input is mounted yet).
    let slash_cb = StoredValue::new_local(
        None::<wasm_bindgen::closure::Closure<dyn FnMut(web_sys::KeyboardEvent)>>,
    );
    if let Some(win) = web_sys::window() {
        let cb = wasm_bindgen::closure::Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(
            move |ev: web_sys::KeyboardEvent| {
                if ev.key() != "/"
                    || ev.ctrl_key()
                    || ev.meta_key()
                    || ev.alt_key()
                    || ev.is_composing()
                    || !music_allowed.try_get_untracked().unwrap_or(false)
                {
                    return;
                }
                let blocked = ev
                    .target()
                    .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
                    .is_some_and(|el| {
                        let tag = el.tag_name().to_ascii_uppercase();
                        if matches!(tag.as_str(), "INPUT" | "TEXTAREA" | "SELECT") {
                            return true;
                        }
                        if el
                            .dyn_ref::<web_sys::HtmlElement>()
                            .is_some_and(|h| h.is_content_editable())
                        {
                            return true;
                        }
                        el.closest("[aria-modal='true']").ok().flatten().is_some()
                    });
                let modal_open = web_sys::window()
                    .and_then(|w| w.document())
                    .and_then(|d| d.query_selector("[aria-modal='true']").ok().flatten())
                    .is_some();
                if blocked || modal_open {
                    return;
                }
                ev.prevent_default();
                ev.stop_propagation();
                ev.stop_immediate_propagation();
                let on_search = ctx
                    .path
                    .try_with_untracked(|p| {
                        matches!(parse_music_route(p), MusicRoute::Search { .. })
                    })
                    .unwrap_or(false);
                if !on_search {
                    ctx.navigate("/music/search");
                }
                focus_by_id(search::SEARCH_INPUT_ID);
                spawn_local(async move {
                    TimeoutFuture::new(24).await;
                    focus_by_id(search::SEARCH_INPUT_ID);
                });
            },
        );
        let _ = win.add_event_listener_with_callback_and_bool(
            "keydown",
            cb.as_ref().unchecked_ref(),
            true,
        );
        slash_cb.set_value(Some(cb));
    }
    on_cleanup(move || {
        slash_cb.try_update_value(|slot| {
            if let Some(cb) = slot.take() {
                if let Some(win) = web_sys::window() {
                    let _ = win.remove_event_listener_with_callback_and_bool(
                        "keydown",
                        cb.as_ref().unchecked_ref(),
                        true,
                    );
                }
            }
        });
    });

    Effect::new(move |_| {
        if music_allowed.get() {
            crate::music::player_host::ensure_music_stylesheet();
        }
    });

    view! {
        <Show when=move || music_allowed.get() && crate::music::player_host::music_stylesheet_ready()>
            <div class="af-page mu-page">
                <crate::music::components::MusicSubNav active=active_nav />
                {move || match route.get() {
                    MusicRoute::Home => view! { <home::MusicHomePage /> }.into_any(),
                    MusicRoute::New => view! { <new::MusicNewPage /> }.into_any(),
                    MusicRoute::Radio => view! { <radio::MusicRadioPage /> }.into_any(),
                    MusicRoute::Search { query } => view! { <search::MusicSearchPage query=query /> }.into_any(),
                    MusicRoute::Library { section } => view! { <library::MusicLibraryPageView section=section /> }.into_any(),
                    MusicRoute::LibraryArtist { id } => view! { <library_detail::MusicLibraryArtistPage id=id /> }.into_any(),
                    MusicRoute::LibraryAlbum { id } => view! { <library_detail::MusicLibraryAlbumPage id=id /> }.into_any(),
                    MusicRoute::Artist { id } => view! { <artist::MusicArtistPageView id=id /> }.into_any(),
                    MusicRoute::Album { id } => view! { <album::MusicAlbumPageView id=id /> }.into_any(),
                    MusicRoute::Playlist { id } => view! {
                        <playlist::MusicPlaylistPageView
                            id=id
                            back_path=Signal::derive(move || nav_ctx.prev_path())
                        />
                    }.into_any(),
                    MusicRoute::Charts { country } => view! { <charts::MusicChartsPageView country=country /> }.into_any(),
                    MusicRoute::Moods => view! { <moods::MusicMoodsPage /> }.into_any(),
                    MusicRoute::Mood { token } => view! { <moods::MusicMoodDetailPage token=token /> }.into_any(),
                    MusicRoute::Mix { slug } => view! { <mix::MusicMixPage slug=slug /> }.into_any(),
                    MusicRoute::Station { id } => view! { <station::MusicStationPage id=id /> }.into_any(),
                    MusicRoute::Replay { period } => view! { <replay::MusicReplayPage period=period /> }.into_any(),
                    MusicRoute::History => view! { <history::MusicHistoryPage /> }.into_any(),
                    MusicRoute::Friends => view! { <friends::MusicFriendsPage /> }.into_any(),
                    MusicRoute::Join { code } => view! { <join::MusicJoinPage code=code /> }.into_any(),
                    MusicRoute::Track { track_ref } => view! { <track::MusicTrackPage track_ref=track_ref /> }.into_any(),
                }}
            </div>
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_music_path_matches_prefix_only() {
        assert!(is_music_path("/music"));
        assert!(is_music_path("/music/"));
        assert!(is_music_path("/music/album/alb_01"));
        assert!(is_music_path("/music/search?q=synth+garden"));
        assert!(is_music_path("/music/artist/art.with.dots#top"));
        assert!(!is_music_path("/"));
        assert!(!is_music_path("/musician"));
        assert!(!is_music_path("/library"));
        assert!(!is_music_path("/watch?v=mcdSynth001"));
    }

    #[test]
    fn parses_all_twenty_contract_music_routes() {
        assert_eq!(parse_music_route("/music"), MusicRoute::Home);
        assert_eq!(parse_music_route("/music/"), MusicRoute::Home);
        assert_eq!(parse_music_route("/music/new"), MusicRoute::New);
        assert_eq!(parse_music_route("/music/radio"), MusicRoute::Radio);
        assert_eq!(
            parse_music_route("/music/search?q=midnight+signal"),
            MusicRoute::Search {
                query: "midnight signal".to_string()
            }
        );
        assert_eq!(
            parse_music_route("/music/library"),
            MusicRoute::Library {
                section: "recent".to_string()
            }
        );
        assert_eq!(
            parse_music_route("/music/library/songs"),
            MusicRoute::Library {
                section: "songs".to_string()
            }
        );
        assert_eq!(
            parse_music_route("/music/library/artist/art_01"),
            MusicRoute::LibraryArtist {
                id: "art_01".to_string()
            }
        );
        assert_eq!(
            parse_music_route("/music/library/album/alb_03"),
            MusicRoute::LibraryAlbum {
                id: "alb_03".to_string()
            }
        );
        assert_eq!(
            parse_music_route("/music/artist/art.dotted.1"),
            MusicRoute::Artist {
                id: "art.dotted.1".to_string()
            }
        );
        assert_eq!(
            parse_music_route("/music/album/alb_01"),
            MusicRoute::Album {
                id: "alb_01".to_string()
            }
        );
        assert_eq!(
            parse_music_route("/music/playlist/pl_demo_collab"),
            MusicRoute::Playlist {
                id: "pl_demo_collab".to_string()
            }
        );
        assert_eq!(
            parse_music_route("/music/charts?country=JP"),
            MusicRoute::Charts {
                country: Some("JP".to_string())
            }
        );
        assert_eq!(parse_music_route("/music/moods"), MusicRoute::Moods);
        assert_eq!(
            parse_music_route("/music/mood/mood_focus"),
            MusicRoute::Mood {
                token: "mood_focus".to_string()
            }
        );
        assert_eq!(
            parse_music_route("/music/mix/favorites"),
            MusicRoute::Mix {
                slug: "favorites".to_string()
            }
        );
        assert_eq!(
            parse_music_route("/music/station/stn_01"),
            MusicRoute::Station {
                id: "stn_01".to_string()
            }
        );
        assert_eq!(
            parse_music_route("/music/replay?period=2026"),
            MusicRoute::Replay {
                period: Some("2026".to_string())
            }
        );
        assert_eq!(parse_music_route("/music/history"), MusicRoute::History);
        assert_eq!(parse_music_route("/music/friends"), MusicRoute::Friends);
        assert_eq!(
            parse_music_route("/music/join/ROAD26"),
            MusicRoute::Join {
                code: "ROAD26".to_string()
            }
        );
        assert_eq!(
            parse_music_route("/music/track/yt%3AmcdSynth001"),
            MusicRoute::Track {
                track_ref: "yt:mcdSynth001".to_string()
            }
        );
        assert_eq!(
            parse_music_route("/music/playlist/pl_demo_collab").nav_section(),
            "library"
        );
        assert_eq!(
            parse_music_route("/music/playlist/favorites").nav_section(),
            "library"
        );
        assert_eq!(
            parse_music_route("/music/playlist/PLdemo_midnight_01").nav_section(),
            "browse"
        );
        assert_eq!(
            parse_music_route("/music/playlist/RDCLAK5uy_abc123").nav_section(),
            "browse"
        );
    }

    #[test]
    fn nav_section_maps_subroutes_to_five_tabs() {
        assert_eq!(MusicRoute::Home.nav_section(), "home");
        assert_eq!(
            MusicRoute::Mix {
                slug: "favorites".into()
            }
            .nav_section(),
            "home"
        );
        assert_eq!(MusicRoute::History.nav_section(), "home");
        assert_eq!(MusicRoute::Replay { period: None }.nav_section(), "home");
        assert_eq!(MusicRoute::Friends.nav_section(), "home");

        assert_eq!(MusicRoute::New.nav_section(), "new");
        assert_eq!(MusicRoute::Charts { country: None }.nav_section(), "new");
        assert_eq!(MusicRoute::Moods.nav_section(), "new");
        assert_eq!(
            MusicRoute::Mood {
                token: "focus".into()
            }
            .nav_section(),
            "new"
        );

        assert_eq!(MusicRoute::Radio.nav_section(), "radio");
        assert_eq!(
            MusicRoute::Station {
                id: "stn_01".into()
            }
            .nav_section(),
            "radio"
        );

        assert_eq!(
            MusicRoute::Library {
                section: "songs".into()
            }
            .nav_section(),
            "library"
        );
        assert_eq!(
            MusicRoute::Playlist { id: "pl_1".into() }.nav_section(),
            "library"
        );
        assert_eq!(
            MusicRoute::Join {
                code: "ROAD26".into()
            }
            .nav_section(),
            "home"
        );
        assert_eq!(
            MusicRoute::Search {
                query: "synth".into()
            }
            .nav_section(),
            "search"
        );
    }

    #[test]
    fn music_history_stack_tracks_forward_back_and_query_updates() {
        let mut stack = vec!["/music".to_string()];
        update_music_history_stack(&mut stack, "/music/charts?country=US");
        assert_eq!(stack, vec!["/music", "/music/charts?country=US"]);
        // Query-only change replaces the top entry without pushing a duplicate Back step.
        update_music_history_stack(&mut stack, "/music/charts?country=JP");
        assert_eq!(stack, vec!["/music", "/music/charts?country=JP"]);
        // Navigating into a detail page pushes normally.
        update_music_history_stack(&mut stack, "/music/album/alb_01");
        assert_eq!(
            stack,
            vec!["/music", "/music/charts?country=JP", "/music/album/alb_01"]
        );
        // Going back to the previous Music page pops the stack.
        update_music_history_stack(&mut stack, "/music/charts?country=JP");
        assert_eq!(stack, vec!["/music", "/music/charts?country=JP"]);
        update_music_history_stack(&mut stack, "/music");
        assert_eq!(stack, vec!["/music"]);
    }
}
