//! `/music/search` Catalogue & Library search page with device-only recent searches,
//! browse categories grid, live suggestions, keyboard navigation, pasted-link resolver,
//! and Command Palette music search data helpers.

use std::collections::HashSet;

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    MusicArtistSummary, MusicItem, MusicLibrarySearchResponse, MusicResolveResponse,
    MusicSearchResponse, MusicShelf, MusicShelfPage, MusicShelfStyle, MusicSuggestions, MusicTrack,
};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    api_get, encode_uri_component, event_within, focus_by_id, get_json_cancellable, ApiErr,
    RequestCanceler,
};
use crate::command_palette::{GroupLoadState, PaletteAction, PaletteGroupView, PaletteOption};
use crate::icons::{Icon, IconName};
use crate::music::components::{
    artist_card_line, format_duration_ms, normalize_artist_subtitle, ExplicitBadge, MoodChip,
    MusicArtwork, MusicArtworkShape, MusicEmptyState, TrackMenu,
};
use crate::music::state::music_ctx;
use crate::music::tint::{tile_color_for_hue, CHARTS_TILE_HUE, NEW_TILE_HUE, RADIO_TILE_HUE};
use crate::music::ui::{MusicLoading, MusicLoadingKind, MusicPageHeader, MusicSectionHead};
use crate::pages::music::home::browse::{
    classify_error_message, is_entity_current, is_track_current, open_menu_key, play_entity,
    play_pause_label, render_browse_card_item, use_browse_cache, use_online_signal,
    use_scroll_restoration, BrowseEntity, BrowseEntityMenu, BrowseErrorView, BrowseShelf,
    BrowseTrackWrap, LongPressState, SearchUiState,
};
use crate::pages::tube_views::go;
use crate::{read_storage, remove_storage, save_storage};

const LEGACY_RECENT_SEARCHES_KEY: &str = "mchub.music.recent_searches";
const RECENT_SEARCHES_PREFIX: &str = "mchub.music.recent_searches.";
const MAX_RECENT_SEARCHES: usize = 12;
const SUGGESTIONS_DEBOUNCE_MS: u32 = 180;
pub(crate) const SEARCH_INPUT_ID: &str = "music-search-input";
const SUGGESTIONS_LISTBOX_ID: &str = "music-search-suggestions";

const CATALOG_FILTERS: [(&str, &str); 6] = [
    ("all", "Top Results"),
    ("songs", "Songs"),
    ("albums", "Albums"),
    ("artists", "Artists"),
    ("playlists", "Playlists"),
    ("videos", "Videos"),
];

const LIBRARY_FILTERS: [(&str, &str); 5] = [
    ("all", "Top Results"),
    ("songs", "Songs"),
    ("albums", "Albums"),
    ("artists", "Artists"),
    ("playlists", "Playlists"),
];

// =============================================================================================
// Pasted URL Detection & Device-Only Recent Searches
// =============================================================================================

/// Detects YouTube, YouTube Music, or internal `/music/...` URLs pasted into Search.
pub fn looks_like_music_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains(char::is_whitespace) {
        return false;
    }
    if trimmed.starts_with("/music/") || trimmed == "/music" {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    let without_scheme = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(lower.as_str());
    let host = without_scheme.split('/').next().unwrap_or("");
    let host = host.split('?').next().unwrap_or(host);
    matches!(
        host,
        "music.youtube.com" | "youtube.com" | "www.youtube.com" | "m.youtube.com" | "youtu.be"
    )
}

pub(crate) fn normalize_recent_list(mut items: Vec<String>, new_entry: &str) -> Vec<String> {
    let trimmed = new_entry.trim();
    if trimmed.is_empty() || looks_like_music_url(trimmed) {
        return items;
    }
    let needle = trimmed.to_ascii_lowercase();
    items.retain(|s| s.to_ascii_lowercase() != needle);
    items.insert(0, trimmed.to_string());
    items.truncate(MAX_RECENT_SEARCHES);
    items
}

pub(crate) fn recent_searches_storage_key(user_id: Option<&str>) -> Option<String> {
    let uid = user_id?.trim();
    (!uid.is_empty()).then(|| format!("{RECENT_SEARCHES_PREFIX}{uid}"))
}

fn load_recent_searches(user_id: Option<&str>) -> Vec<String> {
    // Drop the old unscoped key so shared devices never leak another user's search history.
    remove_storage(LEGACY_RECENT_SEARCHES_KEY);
    let Some(key) = recent_searches_storage_key(user_id) else {
        return Vec::new();
    };
    read_storage(&key)
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .map(|mut list| {
            list.retain(|s| !s.trim().is_empty());
            list.truncate(MAX_RECENT_SEARCHES);
            list
        })
        .unwrap_or_default()
}

fn save_recent_searches(user_id: Option<&str>, items: &[String]) {
    remove_storage(LEGACY_RECENT_SEARCHES_KEY);
    let Some(key) = recent_searches_storage_key(user_id) else {
        return;
    };
    if let Ok(json) = serde_json::to_string(items) {
        save_storage(&key, &json);
    }
}

// =============================================================================================
// Command Palette Music Search Data Functions (used by command_palette.rs)
// =============================================================================================

/// Builds the validated `GET /api/hub/music/search` URL for Command Palette music search.
pub fn build_music_palette_search_url(query: &str) -> Option<String> {
    let trimmed = query.trim();
    if trimmed.is_empty() || trimmed.chars().count() > mchub_models::MAX_SEARCH_QUERY_CHARS {
        return None;
    }
    Some(format!(
        "/api/hub/music/search?q={}",
        encode_uri_component(trimmed)
    ))
}

/// Flattens a `MusicSearchResponse` into up to `limit` deduplicated top items for Command Palette.
pub fn music_items_from_search_response(
    resp: &MusicSearchResponse,
    limit: usize,
) -> Vec<MusicItem> {
    let mut out = Vec::with_capacity(limit);
    let mut seen = HashSet::new();

    let mut push_unique = |item: MusicItem| {
        if out.len() >= limit {
            return;
        }
        let key = match &item {
            MusicItem::Track(t) => format!("track:{}", t.track_ref),
            MusicItem::Video(t) => format!("video:{}", t.track_ref),
            MusicItem::Album(a) => format!("album:{}", a.id),
            MusicItem::Artist(a) => format!("artist:{}", a.id),
            MusicItem::Playlist(p) => format!("playlist:{}", p.id),
            MusicItem::Station(s) => format!("station:{}", s.id),
            MusicItem::Mood(m) => format!("mood:{}", m.id),
        };
        if seen.insert(key) {
            out.push(item);
        }
    };

    if let Some(ref top) = resp.top {
        push_unique(top.clone());
    }
    for a in resp.artists.iter().take(2) {
        push_unique(MusicItem::Artist(a.clone()));
    }
    for alb in resp.albums.iter().take(2) {
        push_unique(MusicItem::Album(alb.clone()));
    }
    for trk in resp.songs.iter().take(4) {
        push_unique(MusicItem::Track(trk.clone()));
    }
    for pl in resp.playlists.iter().take(2) {
        push_unique(MusicItem::Playlist(pl.clone()));
    }
    out
}

/// Fetches cancellable Music search results suitable for Command Palette integration.
pub async fn fetch_music_palette_results(
    query: &str,
    canceler: &RequestCanceler,
) -> Option<Result<Vec<MusicItem>, ApiErr>> {
    let url = build_music_palette_search_url(query)?;
    match get_json_cancellable::<MusicSearchResponse>(&url, canceler).await? {
        Ok(resp) => Some(Ok(music_items_from_search_response(&resp, 6))),
        Err(err) => Some(Err(err)),
    }
}

fn music_item_to_palette_option(item: &MusicItem, next_idx: &mut usize) -> PaletteOption {
    let flat_index = *next_idx;
    *next_idx += 1;

    match item {
        MusicItem::Artist(a) => {
            let path = format!("/music/artist/{}", encode_uri_component(&a.id));
            let subtitle = normalize_artist_subtitle(a.subtitle.as_deref())
                .unwrap_or_else(|| "Artist".to_string());
            PaletteOption {
                flat_index,
                title: a.name.clone(),
                subtitle: subtitle.clone(),
                badge: Some(("Artist".to_string(), "idle".to_string())),
                trailing: None,
                icon: IconName::Mic2,
                thumb_url: a
                    .art
                    .as_ref()
                    .and_then(|x| x.thumb_url.clone().or_else(|| Some(x.url.clone()))),
                action: PaletteAction::Navigate {
                    path,
                    label: a.name.clone(),
                    subtitle: Some(subtitle),
                    category: "music".to_string(),
                },
            }
        }
        MusicItem::Album(alb) => {
            let path = format!("/music/album/{}", encode_uri_component(&alb.id));
            let artist_str = alb
                .artists
                .iter()
                .map(|x| x.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let subtitle = if artist_str.is_empty() {
                alb.kind.label().to_string()
            } else {
                artist_str
            };
            PaletteOption {
                flat_index,
                title: alb.title.clone(),
                subtitle: subtitle.clone(),
                badge: Some((alb.kind.label().to_string(), "idle".to_string())),
                trailing: alb.year.map(|y| y.to_string()),
                icon: IconName::Disc3,
                thumb_url: alb
                    .art
                    .as_ref()
                    .and_then(|x| x.thumb_url.clone().or_else(|| Some(x.url.clone()))),
                action: PaletteAction::Navigate {
                    path,
                    label: alb.title.clone(),
                    subtitle: Some(subtitle),
                    category: "music".to_string(),
                },
            }
        }
        MusicItem::Track(t) | MusicItem::Video(t) => {
            let subtitle = match t.album.as_ref() {
                Some(alb) if !alb.name.is_empty() => {
                    format!("{} · {}", t.artist_display(), alb.name)
                }
                _ => t.artist_display(),
            };
            let action = if t.is_video {
                let path = format!("/music/track/{}", encode_uri_component(&t.track_ref));
                PaletteAction::Navigate {
                    path,
                    label: t.title.clone(),
                    subtitle: Some(subtitle.clone()),
                    category: "music".to_string(),
                }
            } else {
                PaletteAction::PlayMusicTrack {
                    track: Box::new(t.clone()),
                }
            };
            PaletteOption {
                flat_index,
                title: t.title.clone(),
                subtitle,
                badge: Some((
                    if t.is_video { "Video" } else { "Song" }.to_string(),
                    "accent".to_string(),
                )),
                trailing: t.duration_ms.map(format_duration_ms),
                icon: if t.is_video {
                    IconName::Video
                } else {
                    IconName::Music
                },
                thumb_url: t
                    .art
                    .as_ref()
                    .and_then(|x| x.thumb_url.clone().or_else(|| Some(x.url.clone()))),
                action,
            }
        }
        MusicItem::Playlist(p) => {
            let path = format!("/music/playlist/{}", encode_uri_component(&p.id));
            let subtitle = format!("{} songs", p.track_count);
            PaletteOption {
                flat_index,
                title: p.title.clone(),
                subtitle: subtitle.clone(),
                badge: Some(("Playlist".to_string(), "idle".to_string())),
                trailing: None,
                icon: IconName::ListMusic,
                thumb_url: p
                    .art
                    .as_ref()
                    .and_then(|x| x.thumb_url.clone().or_else(|| Some(x.url.clone())))
                    .or_else(|| p.cover_arts.first().map(|x| x.url.clone())),
                action: PaletteAction::Navigate {
                    path,
                    label: p.title.clone(),
                    subtitle: Some(subtitle),
                    category: "music".to_string(),
                },
            }
        }
        MusicItem::Station(s) => {
            let path = format!("/music/station/{}", encode_uri_component(&s.id));
            let subtitle = s.subtitle.clone().unwrap_or_else(|| "Station".to_string());
            PaletteOption {
                flat_index,
                title: s.title.clone(),
                subtitle: subtitle.clone(),
                badge: Some(("Radio".to_string(), "idle".to_string())),
                trailing: None,
                icon: IconName::Radio,
                thumb_url: s.art.as_ref().map(|x| x.url.clone()),
                action: PaletteAction::Navigate {
                    path,
                    label: s.title.clone(),
                    subtitle: Some(subtitle),
                    category: "music".to_string(),
                },
            }
        }
        MusicItem::Mood(m) => {
            let path = format!("/music/mood/{}", encode_uri_component(m.token.as_str()));
            PaletteOption {
                flat_index,
                title: m.title.clone(),
                subtitle: "Mood & Genre".to_string(),
                badge: Some(("Mood".to_string(), "idle".to_string())),
                trailing: None,
                icon: IconName::Compass,
                thumb_url: m.art.as_ref().map(|x| x.url.clone()),
                action: PaletteAction::Navigate {
                    path,
                    label: m.title.clone(),
                    subtitle: Some("Mood & Genre".to_string()),
                    category: "music".to_string(),
                },
            }
        }
    }
}

/// Builds a `PaletteGroupView` for Command Palette integration (`id: "music"`, `label: "Music"`).
pub fn build_music_palette_group(
    state: &GroupLoadState<MusicItem>,
    next_idx: &mut usize,
) -> Option<PaletteGroupView> {
    let (loading, error, options) = match state {
        GroupLoadState::Idle => return None,
        GroupLoadState::Loading => (true, None, Vec::new()),
        GroupLoadState::Error(err) => (false, Some(err.clone()), Vec::new()),
        GroupLoadState::Ready(items) => {
            let opts: Vec<PaletteOption> = items
                .iter()
                .take(6)
                .map(|it| music_item_to_palette_option(it, next_idx))
                .collect();
            (false, None, opts)
        }
    };
    if !loading && error.is_none() && options.is_empty() {
        return None;
    }
    Some(PaletteGroupView {
        id: "music",
        label: "Music",
        retry_category: None,
        is_recent: false,
        loading,
        error,
        options,
    })
}

// =============================================================================================
// Search Page Helpers & Sub-Components
// =============================================================================================

#[derive(Clone, Debug)]
enum SuggestionEntry {
    Query(String),
    Item(Box<MusicItem>),
}

fn suggestion_item_name(item: &MusicItem) -> &str {
    match item {
        MusicItem::Artist(a) => &a.name,
        MusicItem::Album(a) => &a.title,
        MusicItem::Track(t) | MusicItem::Video(t) => &t.title,
        MusicItem::Playlist(p) => &p.title,
        MusicItem::Station(s) => &s.title,
        MusicItem::Mood(m) => &m.title,
    }
}

fn normalize_suggestion_key(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn flatten_suggestions(s: &MusicSuggestions) -> Vec<SuggestionEntry> {
    let kept_items: Vec<MusicItem> = s
        .items
        .iter()
        .filter(|it| !matches!(it, MusicItem::Artist(a) if is_user_channel(a)))
        .take(5)
        .cloned()
        .collect();
    let item_names: HashSet<String> = kept_items
        .iter()
        .map(|it| normalize_suggestion_key(suggestion_item_name(it)))
        .filter(|k| !k.is_empty())
        .collect();
    // Cap query rows when result rows are present so the first result rows remain visible
    // without scrolling inside the suggestions listbox.
    let max_queries = if kept_items.is_empty() { 5 } else { 3 };
    let mut seen_queries: HashSet<String> = HashSet::new();
    let mut out = Vec::with_capacity(max_queries + kept_items.len());
    let mut query_count = 0usize;
    for q in &s.queries {
        let trimmed = q.trim();
        if trimmed.is_empty() {
            continue;
        }
        let norm = normalize_suggestion_key(trimmed);
        if item_names.contains(&norm) || !seen_queries.insert(norm) {
            continue;
        }
        out.push(SuggestionEntry::Query(trimmed.to_string()));
        query_count += 1;
        if query_count >= max_queries {
            break;
        }
    }
    for it in kept_items {
        out.push(SuggestionEntry::Item(Box::new(it)));
    }
    out
}

fn library_to_search_response(
    lib: MusicLibrarySearchResponse,
    filter: &str,
) -> MusicSearchResponse {
    let top = lib
        .artists
        .first()
        .cloned()
        .map(MusicItem::Artist)
        .or_else(|| lib.albums.first().cloned().map(MusicItem::Album))
        .or_else(|| lib.songs.first().cloned().map(MusicItem::Track))
        .or_else(|| lib.playlists.first().cloned().map(MusicItem::Playlist));

    let mut resp = MusicSearchResponse {
        query: lib.query,
        top,
        songs: lib.songs,
        albums: lib.albums,
        artists: lib.artists,
        playlists: lib.playlists,
        videos: Vec::new(),
        next_cursor: None,
    };
    match filter {
        "songs" => {
            resp.albums.clear();
            resp.artists.clear();
            resp.playlists.clear();
        }
        "albums" => {
            resp.songs.clear();
            resp.artists.clear();
            resp.playlists.clear();
        }
        "artists" => {
            resp.songs.clear();
            resp.albums.clear();
            resp.playlists.clear();
        }
        "playlists" => {
            resp.songs.clear();
            resp.albums.clear();
            resp.artists.clear();
        }
        _ => {}
    }
    resp
}

/// YouTube returns ordinary users' channels as artists too. They are no artists, so they stay out.
fn is_user_channel(artist: &MusicArtistSummary) -> bool {
    normalize_artist_subtitle(artist.subtitle.as_deref())
        .is_some_and(|line| line.split(" · ").next() == Some("Channel"))
}

fn without_user_channels(mut resp: MusicSearchResponse) -> MusicSearchResponse {
    resp.artists.retain(|a| !is_user_channel(a));
    if matches!(&resp.top, Some(MusicItem::Artist(a)) if is_user_channel(a)) {
        resp.top = None;
    }
    resp
}

/// The best match: cover, name, what it is, and Play.
#[component]
fn TopResultCard(item: MusicItem) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();
    let lp = LongPressState::new(music);

    let mut shape = MusicArtworkShape::Square;
    let mut tiles = Vec::new();
    let mut explicit = false;
    let mut song = None;
    let mut entity = None;
    let (href, title, mut facts, art) = match item {
        MusicItem::Artist(a) => {
            shape = MusicArtworkShape::Circle;
            entity = Some(BrowseEntity::Artist(a.clone()));
            (
                format!("/music/artist/{}", encode_uri_component(&a.id)),
                a.name,
                vec!["Artist".to_string()]
                    .into_iter()
                    .chain(artist_card_line(a.subtitle.as_deref()))
                    .collect::<Vec<_>>(),
                a.art,
            )
        }
        MusicItem::Album(a) => {
            explicit = a.explicit;
            entity = Some(BrowseEntity::Album(a.clone()));
            let artists = a.artists.iter().map(|x| x.name.as_str());
            (
                format!("/music/album/{}", encode_uri_component(&a.id)),
                a.title,
                vec![
                    a.kind.label().to_string(),
                    artists.collect::<Vec<_>>().join(", "),
                ],
                a.art,
            )
        }
        MusicItem::Playlist(p) => {
            tiles = p.cover_arts.clone();
            entity = Some(BrowseEntity::Playlist(p.clone()));
            (
                format!("/music/playlist/{}", encode_uri_component(&p.id)),
                p.title,
                vec!["Playlist".to_string(), format!("{} songs", p.track_count)],
                p.art,
            )
        }
        MusicItem::Track(t) | MusicItem::Video(t) => {
            explicit = t.explicit;
            song = Some(t.clone());
            (
                format!("/music/track/{}", encode_uri_component(&t.track_ref)),
                t.title.clone(),
                vec!["Song".to_string(), t.artist_display()],
                t.art,
            )
        }
        other => return render_browse_card_item(other, "search_top:other".to_string()),
    };
    facts.retain(|part| !part.trim().is_empty());
    let unavailable = song.as_ref().is_some_and(|t| t.state.unavailable);
    let menu_key = format!("search_top:{href}");
    let menu = match (&song, &entity) {
        (Some(track), _) => {
            view! { <TrackMenu track=track.clone() menu_key=menu_key.clone() /> }.into_any()
        }
        (None, Some(entity)) => {
            view! { <BrowseEntityMenu entity=entity.clone() menu_key=menu_key.clone() /> }
                .into_any()
        }
        (None, None) => ().into_any(),
    };
    let is_artist = matches!(entity, Some(BrowseEntity::Artist(_)));
    let target = StoredValue::new((song, entity));
    let is_active = Memo::new(move |_| {
        target.with_value(|(song, entity)| match (song, entity) {
            (Some(t), _) => is_track_current(music, &t.track_ref),
            (None, Some(entity)) => is_entity_current(music, entity),
            (None, None) => false,
        })
    });
    let is_playing = Memo::new(move |_| is_active.get() && music.is_some_and(|m| m.playing.get()));
    let play = move |_| {
        let Some(m) = music else {
            return;
        };
        if is_active.get_untracked() {
            m.toggle();
            return;
        }
        match target.get_value() {
            (Some(track), _) => m.play_now(vec![track], 0, "search:top"),
            (None, Some(entity)) => play_entity(app, m, entity),
            (None, None) => {}
        }
    };
    let mk_ctx = menu_key.clone();

    view! {
        <article
            class="mu-br-top-result"
            class=("mu-br-card--active", move || !is_artist && is_active.get())
            on:contextmenu=move |ev: web_sys::MouseEvent| {
                ev.prevent_default();
                open_menu_key(music, mk_ctx.clone());
            }
            on:pointerdown=move |ev: web_sys::PointerEvent| lp.on_pointer_down(&ev, menu_key.clone())
            on:pointermove=move |ev: web_sys::PointerEvent| lp.on_pointer_move(&ev)
            on:pointerup=move |_| lp.cancel()
            on:pointercancel=move |_| lp.cancel()
            on:click:capture=move |ev: web_sys::MouseEvent| {
                lp.swallow_click_if_triggered(&ev);
            }
        >
            <a class="mu-br-top-result-link" href=href.clone() on:click=go(app, href)>
                <MusicArtwork
                    art=art
                    tiles=tiles
                    alt=title.clone()
                    size=96
                    shape=shape
                    class="mu-br-top-result-art"
                />
                <span class="mu-br-top-result-copy">
                    <span class="mu-br-top-result-title">
                        {title}
                        {explicit.then(|| view! { "\u{a0}" <ExplicitBadge /> })}
                    </span>
                    <span class="mu-card-sub">{facts.join(" · ")}</span>
                </span>
            </a>
            <div class="mu-br-top-result-actions">
                <button type="button" class="af-v2-btn-primary" disabled=unavailable on:click=play>
                    {play_pause_label(is_playing)}
                </button>
                {menu}
            </div>
        </article>
    }
    .into_any()
}

/// Tile that leads to another page, in the same look as the mood tiles beside it.
#[component]
fn CategoryTile(
    href: &'static str,
    icon: IconName,
    title: &'static str,
    hue: f64,
) -> impl IntoView {
    view! {
        <a
            href=href
            class="mu-mood-chip"
            style:--mu-tint=tile_color_for_hue(hue)
            on:click=go(crate::app(), href.to_string())
        >
            <Icon name=icon class="af-icon--lg" />
            <span class="mu-mood-title">{title}</span>
        </a>
    }
}

#[component]
pub fn MusicSearchPage(query: String) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();
    let cache = use_browse_cache();
    let online = use_online_signal();

    let saved_ui = cache.get_search_ui();
    let input = RwSignal::new(query.clone());
    let active_query = RwSignal::new(query.clone());
    let scope_library = RwSignal::new(saved_ui.scope_library);
    let filter = RwSignal::new(if saved_ui.filter.is_empty() {
        "all".to_string()
    } else {
        saved_ui.filter
    });
    let current_user_id = move || {
        app.session
            .with_untracked(|s| s.as_ref().map(|sess| sess.user.id.clone()))
    };
    let recent = RwSignal::new(load_recent_searches(current_user_id().as_deref()));
    let suggestions = RwSignal::new(Vec::<SuggestionEntry>::new());
    let suggestions_open = RwSignal::new(false);
    let highlighted_idx = RwSignal::new(None::<usize>);
    let resolving_link = RwSignal::new(false);
    let resolve_seq = StoredValue::new(0u64);
    let last_resolved_url = RwSignal::new(None::<String>);

    let data = RwSignal::new(None::<Result<MusicSearchResponse, String>>);
    let loading_more = RwSignal::new(false);
    let search_gen = RwSignal::new(0u64);
    let categories = RwSignal::new(cache.get_shelf_page("moods").map(|c| c.value));
    let reload = RwSignal::new(0u64);

    // Reload per-user recent searches whenever the active user changes or signs out.
    Effect::new(move |_| {
        let uid = app
            .session
            .with(|s| s.as_ref().map(|sess| sess.user.id.clone()));
        recent.set(load_recent_searches(uid.as_deref()));
    });

    let search_canceler = StoredValue::new_local(RequestCanceler::new());
    let sugg_canceler = StoredValue::new_local(RequestCanceler::new());
    let more_canceler = StoredValue::new_local(RequestCanceler::new());
    let moods_canceler = StoredValue::new_local(RequestCanceler::new());
    let sugg_seq = RwSignal::new(0u64);

    on_cleanup(move || {
        search_canceler.with_value(RequestCanceler::abort);
        sugg_canceler.with_value(RequestCanceler::abort);
        more_canceler.with_value(RequestCanceler::abort);
        moods_canceler.with_value(RequestCanceler::abort);
    });

    let route_key = if query.trim().is_empty() {
        "/music/search".to_string()
    } else {
        format!("/music/search?q={}", encode_uri_component(query.trim()))
    };
    let ready = Signal::derive(move || {
        active_query.with(|q| q.trim().is_empty()) || data.with(|d| matches!(d, Some(Ok(_))))
    });
    use_scroll_restoration(cache, route_key.clone(), ready);

    // Focus the search field on initial empty Search mount (unless a modal dialog is open)
    // and close suggestions on outside tap.
    let focus_on_mount = query.trim().is_empty();
    Effect::new(move |_| {
        if !focus_on_mount {
            return;
        }
        spawn_local(async move {
            TimeoutFuture::new(16).await;
            let modal_open = web_sys::window()
                .and_then(|w| w.document())
                .and_then(|d| d.query_selector("[aria-modal='true']").ok().flatten())
                .is_some();
            if !modal_open {
                focus_by_id(SEARCH_INPUT_ID);
            }
        });
    });
    let outside_sugg = window_event_listener(leptos::ev::pointerdown, move |ev| {
        if suggestions_open.try_get_untracked().unwrap_or(false)
            && !event_within(&ev, "[data-mu-search-box]")
        {
            let _ = suggestions_open.try_set(false);
        }
    });
    on_cleanup(move || {
        outside_sugg.remove();
    });

    // Load browse categories grid when empty (cache-first).
    Effect::new(move |_| {
        if categories.with_untracked(Option::is_some) {
            return;
        }
        let c = moods_canceler.get_value();
        spawn_local(async move {
            if let Some(Ok(page)) =
                get_json_cancellable::<MusicShelfPage>("/api/hub/music/moods", &c).await
            {
                cache.put_shelf_page("moods".to_string(), page.clone());
                let _ = categories.try_set(Some(page));
            }
        });
    });

    // Persist search UI preferences in session browse store.
    Effect::new(move |_| {
        cache.set_search_ui(SearchUiState {
            scope_library: scope_library.get(),
            filter: filter.get(),
        });
    });

    let resolve_and_open_link = move |raw_url: String| {
        let seq = resolve_seq
            .try_update_value(|n| {
                *n = n.wrapping_add(1);
                *n
            })
            .unwrap_or(1);
        let trimmed = raw_url.trim().to_string();
        if trimmed.starts_with("/music") {
            resolving_link.set(false);
            suggestions_open.set(false);
            app.navigate(&trimmed);
            return;
        }
        resolving_link.set(true);
        suggestions_open.set(false);
        spawn_local(async move {
            let url = format!(
                "/api/hub/music/resolve?url={}",
                encode_uri_component(&trimmed)
            );
            let res = api_get::<MusicResolveResponse>(&url).await;
            if resolve_seq.try_get_value() != Some(seq) || resolving_link.try_set(false).is_some() {
                return;
            }
            match res {
                Ok(resolved) if resolved.path.starts_with("/music") => {
                    app.replace_path(&resolved.path);
                }
                Ok(_) => {
                    app.show_toast("warn", "Could not map that link to a Music page.");
                }
                Err(err) => {
                    app.show_toast("bad", &err.message);
                }
            }
        });
    };

    let run_search_query = move |raw: String| {
        let _ = resolve_seq.try_update_value(|n| *n = n.wrapping_add(1));
        resolving_link.set(false);
        let q = raw.trim().to_string();
        suggestions_open.set(false);
        highlighted_idx.set(None);
        if looks_like_music_url(&q) {
            resolve_and_open_link(q);
            return;
        }
        input.set(q.clone());
        active_query.set(q.clone());
        if !q.is_empty() {
            let next_recent = normalize_recent_list(recent.get_untracked(), &q);
            let uid = current_user_id();
            save_recent_searches(uid.as_deref(), &next_recent);
            recent.set(next_recent);
            app.replace_path(&format!("/music/search?q={}", encode_uri_component(&q)));
        } else {
            app.replace_path("/music/search");
        }
    };

    // On a phone held sideways the list would hang below the window.
    let list_shown =
        Memo::new(move |_| suggestions_open.get() && suggestions.with(|s| !s.is_empty()));
    Effect::new(move |_| {
        if !list_shown.get() {
            return;
        }
        request_animation_frame(move || {
            if let Some(list) = web_sys::window()
                .and_then(|w| w.document())
                .and_then(|d| d.get_element_by_id(SUGGESTIONS_LISTBOX_ID))
            {
                let opts = web_sys::ScrollIntoViewOptions::new();
                opts.set_block(web_sys::ScrollLogicalPosition::Nearest);
                list.scroll_into_view_with_scroll_into_view_options(&opts);
            }
        });
    });

    // Execute search whenever active_query, scope_library, filter, or reload changes.
    Effect::new(move |_| {
        let rev = reload.get();
        let q = active_query.get();
        let in_lib = scope_library.get();
        let flt = filter.get();
        let trimmed = q.trim().to_string();

        // Advance generation and cancel any in-flight "Load More" so stale pages never merge
        // into a newer search, scope, or filter.
        let gen = search_gen.get_untracked().wrapping_add(1);
        search_gen.set(gen);
        more_canceler.with_value(RequestCanceler::abort);
        loading_more.set(false);

        if trimmed.is_empty() {
            search_canceler.with_value(RequestCanceler::abort);
            data.set(None);
            last_resolved_url.set(None);
            return;
        }

        if looks_like_music_url(&trimmed) {
            search_canceler.with_value(RequestCanceler::abort);
            data.set(None);
            if last_resolved_url.get_untracked().as_deref() != Some(trimmed.as_str()) {
                last_resolved_url.set(Some(trimmed.clone()));
                resolve_and_open_link(trimmed);
            }
            return;
        }
        last_resolved_url.set(None);

        let cur_lib_rev = cache.library_rev();
        if in_lib {
            let cache_key = format!("lib:{}", trimmed.to_ascii_lowercase());
            let existing = cache.get_library_search(&cache_key);
            if let Some(ref c) = existing {
                data.set(Some(Ok(library_to_search_response(c.value.clone(), &flt))));
            }
            let must_fetch = rev > 0
                || existing
                    .as_ref()
                    .is_none_or(|c| c.needs_refresh(cur_lib_rev));
            if !must_fetch {
                return;
            }
            if existing.is_none() {
                data.set(None);
            }
            let c = search_canceler.get_value();
            let flt_for_task = flt.clone();
            spawn_local(async move {
                let url = format!(
                    "/api/hub/music/library/search?q={}",
                    encode_uri_component(&trimmed)
                );
                if let Some(res) =
                    get_json_cancellable::<MusicLibrarySearchResponse>(&url, &c).await
                {
                    if search_gen.try_get_untracked() != Some(gen) {
                        return;
                    }
                    match res {
                        Ok(lib_resp) => {
                            cache.put_library_search(cache_key, lib_resp.clone());
                            let _ = data.try_set(Some(Ok(library_to_search_response(
                                lib_resp,
                                &flt_for_task,
                            ))));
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
        } else {
            let cache_key = format!("cat:{}:{}", flt, trimmed.to_ascii_lowercase());
            let existing = cache.get_search_page(&cache_key);
            if let Some(ref c) = existing {
                data.set(Some(Ok(c.value.clone())));
            }
            let must_fetch = rev > 0
                || existing
                    .as_ref()
                    .is_none_or(|c| c.needs_refresh(cur_lib_rev));
            if !must_fetch {
                return;
            }
            if existing.is_none() {
                data.set(None);
            }
            let c = search_canceler.get_value();
            spawn_local(async move {
                let mut url = format!("/api/hub/music/search?q={}", encode_uri_component(&trimmed));
                if flt != "all" {
                    url.push_str("&type=");
                    url.push_str(&encode_uri_component(&flt));
                }
                if let Some(res) = get_json_cancellable::<MusicSearchResponse>(&url, &c).await {
                    if search_gen.try_get_untracked() != Some(gen) {
                        return;
                    }
                    match res {
                        Ok(resp) => {
                            cache.put_search_page(cache_key, resp.clone());
                            let _ = data.try_set(Some(Ok(resp)));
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
        }
    });

    // Debounced live suggestions as the user types.
    let trigger_suggestions = move |val: String| {
        let trimmed = val.trim().to_string();
        highlighted_idx.set(None);
        if trimmed.is_empty() || looks_like_music_url(&trimmed) || scope_library.get_untracked() {
            sugg_canceler.with_value(RequestCanceler::abort);
            suggestions.set(Vec::new());
            suggestions_open.set(false);
            return;
        }
        let next = sugg_seq.get_untracked().wrapping_add(1);
        sugg_seq.set(next);
        let sc = sugg_canceler.get_value();
        spawn_local(async move {
            TimeoutFuture::new(SUGGESTIONS_DEBOUNCE_MS).await;
            if sugg_seq.try_get_untracked() != Some(next) {
                return;
            }
            let url = format!(
                "/api/hub/music/suggestions?q={}",
                encode_uri_component(&trimmed)
            );
            if let Some(Ok(s)) = get_json_cancellable::<MusicSuggestions>(&url, &sc).await {
                let entries = flatten_suggestions(&s);
                let has_any = !entries.is_empty();
                let _ = suggestions.try_set(entries);
                let _ = suggestions_open.try_set(has_any);
            }
        });
    };

    let hover_suggestion = move |idx: usize| {
        if highlighted_idx.get_untracked() != Some(idx) {
            highlighted_idx.set(Some(idx));
        }
    };

    let activate_suggestion = move |entry: SuggestionEntry| {
        suggestions_open.set(false);
        highlighted_idx.set(None);
        match entry {
            SuggestionEntry::Query(q) => run_search_query(q),
            SuggestionEntry::Item(it) => match *it {
                MusicItem::Artist(a) => {
                    app.navigate(&format!("/music/artist/{}", encode_uri_component(&a.id)));
                }
                MusicItem::Album(alb) => {
                    app.navigate(&format!("/music/album/{}", encode_uri_component(&alb.id)));
                }
                MusicItem::Playlist(pl) => {
                    app.navigate(&format!("/music/playlist/{}", encode_uri_component(&pl.id)));
                }
                MusicItem::Station(st) => {
                    app.navigate(&format!("/music/station/{}", encode_uri_component(&st.id)));
                }
                MusicItem::Mood(m) => {
                    app.navigate(&format!(
                        "/music/mood/{}",
                        encode_uri_component(m.token.as_str())
                    ));
                }
                MusicItem::Track(t) | MusicItem::Video(t) => {
                    if t.state.unavailable {
                        app.show_toast("warn", "This song is currently unavailable.");
                    } else if let Some(m) = music {
                        m.play_now(vec![t], 0, "search:suggestion");
                    }
                }
            },
        }
    };

    let on_keydown = move |ev: web_sys::KeyboardEvent| {
        let open = suggestions_open.get_untracked();
        let len = suggestions.with_untracked(Vec::len);
        match ev.key().as_str() {
            "ArrowDown" if open && len > 0 => {
                ev.prevent_default();
                highlighted_idx.update(|cur| {
                    *cur = Some(match *cur {
                        None => 0,
                        Some(i) => (i + 1) % len,
                    });
                });
            }
            "ArrowUp" if open && len > 0 => {
                ev.prevent_default();
                highlighted_idx.update(|cur| {
                    *cur = Some(match *cur {
                        None => len - 1,
                        Some(0) => len - 1,
                        Some(i) => i - 1,
                    });
                });
            }
            "Enter" if open => {
                if let Some(idx) = highlighted_idx.get_untracked() {
                    if let Some(entry) = suggestions.with_untracked(|v| v.get(idx).cloned()) {
                        ev.prevent_default();
                        activate_suggestion(entry);
                    }
                }
            }
            "Escape" => {
                if open {
                    ev.prevent_default();
                    suggestions_open.set(false);
                    highlighted_idx.set(None);
                } else if !input.with_untracked(String::is_empty) {
                    ev.prevent_default();
                    run_search_query(String::new());
                }
            }
            "Tab" if open => {
                suggestions_open.set(false);
                highlighted_idx.set(None);
            }
            _ => {}
        }
    };

    let on_load_more = move |_| {
        let cur_cursor = data.with_untracked(|d| {
            d.as_ref()
                .and_then(|r| r.as_ref().ok())
                .and_then(|resp| resp.next_cursor.clone())
        });
        let Some(cursor) = cur_cursor else {
            return;
        };
        if loading_more.get_untracked() {
            return;
        }
        let gen = search_gen.get_untracked();
        let q = active_query.get_untracked();
        let flt = filter.get_untracked();
        loading_more.set(true);
        let mc = more_canceler.get_value();
        spawn_local(async move {
            let mut url = format!(
                "/api/hub/music/search?q={}&cursor={}",
                encode_uri_component(q.trim()),
                encode_uri_component(&cursor)
            );
            if flt != "all" {
                url.push_str("&type=");
                url.push_str(&encode_uri_component(&flt));
            }
            let outcome = get_json_cancellable::<MusicSearchResponse>(&url, &mc).await;
            if search_gen.try_get_untracked() != Some(gen) {
                return;
            }
            let _ = loading_more.try_set(false);
            if let Some(res) = outcome {
                match res {
                    Ok(more) => {
                        let _ = data.try_update(|slot| {
                            if let Some(Ok(existing)) = slot {
                                existing.songs.extend(more.songs);
                                existing.albums.extend(more.albums);
                                existing.artists.extend(more.artists);
                                existing.playlists.extend(more.playlists);
                                existing.videos.extend(more.videos);
                                existing.next_cursor = more.next_cursor;
                            }
                        });
                    }
                    Err(err) => app.show_toast("bad", &err.message),
                }
            }
        });
    };

    let active_descendant =
        Memo::new(move |_| highlighted_idx.get().map(|i| format!("mu-sugg-opt-{i}")));

    view! {
        <section class="mu-section mu-br-search">
            <MusicPageHeader title="Search">
                <div class="mu-br-scope-switch" role="tablist" aria-label="Search scope">
                    <button
                        type="button"
                        role="tab"
                        class=move || if !scope_library.get() { "mu-br-scope-btn mu-br-scope-btn--active" } else { "mu-br-scope-btn" }
                        aria-selected=move || (!scope_library.get()).to_string()
                        on:click=move |_| {
                            scope_library.set(false);
                        }
                    >
                        "All Music"
                    </button>
                    <button
                        type="button"
                        role="tab"
                        class=move || if scope_library.get() { "mu-br-scope-btn mu-br-scope-btn--active" } else { "mu-br-scope-btn" }
                        aria-selected=move || scope_library.get().to_string()
                        on:click=move |_| {
                            scope_library.set(true);
                            suggestions_open.set(false);
                            if filter.get_untracked() == "videos" {
                                filter.set("all".to_string());
                            }
                        }
                    >
                        "Your Library"
                    </button>
                </div>
            </MusicPageHeader>

            <div class="mu-br-search-box" data-mu-search-box="1">
                <form
                    class="mu-search-form mu-br-search-form"
                    role="search"
                    on:submit=move |ev: leptos::ev::SubmitEvent| {
                        ev.prevent_default();
                        run_search_query(input.get_untracked());
                    }
                >
                    <div class="mu-br-search-field-wrap">
                        <div class="mu-br-search-field">
                            <span class="mu-br-search-icon" aria-hidden="true">
                                <Icon name=IconName::Search class="af-icon--sm" />
                            </span>
                            <input
                                id=SEARCH_INPUT_ID
                                type="search"
                                class="mu-search-input mu-br-search-input"
                                role="combobox"
                                autocomplete="off"
                                aria-label="Search music or paste a YouTube Music link"
                                aria-autocomplete="list"
                                aria-controls=SUGGESTIONS_LISTBOX_ID
                                aria-expanded=move || suggestions_open.get().to_string()
                                aria-activedescendant=move || active_descendant.get()
                                placeholder=move || if scope_library.get() {
                                    "Search your library"
                                } else {
                                    "Search music"
                                }
                                prop:value=move || input.get()
                                on:focus=move |_| {
                                    if !suggestions.with_untracked(Vec::is_empty) && !scope_library.get_untracked() {
                                        suggestions_open.set(true);
                                    }
                                }
                                on:input=move |ev| {
                                    let val = event_target_value(&ev);
                                    input.set(val.clone());
                                    if val.trim().is_empty() {
                                        active_query.set(String::new());
                                        app.replace_path("/music/search");
                                    }
                                    trigger_suggestions(val);
                                }
                                on:paste=move |_| {
                                    let input_sig = input;
                                    spawn_local(async move {
                                        TimeoutFuture::new(16).await;
                                        let val = web_sys::window()
                                            .and_then(|w| w.document())
                                            .and_then(|d| d.get_element_by_id(SEARCH_INPUT_ID))
                                            .and_then(|el| el.dyn_into::<web_sys::HtmlInputElement>().ok())
                                            .map(|el| el.value())
                                            .unwrap_or_else(|| input_sig.try_get_untracked().unwrap_or_default());
                                        if looks_like_music_url(&val) {
                                            resolve_and_open_link(val);
                                        }
                                    });
                                }
                                on:keydown=on_keydown
                            />
                            <Show when=move || !input.with(String::is_empty)>
                                <button
                                    type="button"
                                    class="af-v2-icon-btn mu-br-search-clear"
                                    data-variant="ghost"
                                    aria-label="Clear Search"
                                    on:click=move |_| {
                                        run_search_query(String::new());
                                        focus_by_id(SEARCH_INPUT_ID);
                                    }
                                >
                                    <Icon name=IconName::X class="af-icon--sm" />
                                </button>
                            </Show>
                        </div>

                        <Show when=move || list_shown.get()>
                            <div
                                id=SUGGESTIONS_LISTBOX_ID
                                class="mh-popover mu-br-suggestions"
                                role="listbox"
                                aria-label="Search suggestions"
                            >
                                {move || {
                                    let entries = suggestions.get();
                                    let first_item_idx = entries
                                        .iter()
                                        .position(|e| matches!(e, SuggestionEntry::Item(_)));
                                    let has_queries = entries
                                        .iter()
                                        .any(|e| matches!(e, SuggestionEntry::Query(_)));
                                    entries.into_iter().enumerate().map(|(idx, entry)| {
                                        let show_divider = has_queries && first_item_idx == Some(idx);
                                        // Only the two attributes follow the highlight: rebuilding the rows
                                        // on hover would take the row away under the finger or pointer
                                        // before its click arrives.
                                        let is_hi = move || highlighted_idx.get() == Some(idx);
                                        let opt_id = format!("mu-sugg-opt-{idx}");
                                        let e_click = entry.clone();
                                        match entry {
                                            SuggestionEntry::Query(q) => view! {
                                                <button
                                                    id=opt_id
                                                    type="button"
                                                    role="option"
                                                    aria-selected=move || is_hi().to_string()
                                                    class=move || if is_hi() { "mh-menu-item mu-br-sugg-item mu-br-sugg-item--active" } else { "mh-menu-item mu-br-sugg-item" }
                                                    on:pointerenter=move |_| hover_suggestion(idx)
                                                    on:click=move |_| activate_suggestion(e_click.clone())
                                                >
                                                    <Icon name=IconName::Search class="af-icon--sm" />
                                                    <span class="mu-br-sugg-title">{q}</span>
                                                </button>
                                            }.into_any(),
                                            SuggestionEntry::Item(it) => {
                                                let mut shape = MusicArtworkShape::Square;
                                                let (title, sub, art) = match it.as_ref() {
                                                    MusicItem::Artist(a) => {
                                                        shape = MusicArtworkShape::Circle;
                                                        (a.name.clone(), "Artist".to_string(), a.art.clone())
                                                    }
                                                    MusicItem::Album(a) => {
                                                        let artists = a.artists.iter().map(|x| x.name.as_str());
                                                        (
                                                            a.title.clone(),
                                                            std::iter::once(a.kind.label())
                                                                .chain(artists)
                                                                .collect::<Vec<_>>()
                                                                .join(" · "),
                                                            a.art.clone(),
                                                        )
                                                    }
                                                    MusicItem::Track(t) | MusicItem::Video(t) => (
                                                        t.title.clone(),
                                                        format!(
                                                            "{} · {}",
                                                            if t.is_video { "Video" } else { "Song" },
                                                            t.artist_display(),
                                                        ),
                                                        t.art.clone(),
                                                    ),
                                                    MusicItem::Playlist(p) => (
                                                        p.title.clone(),
                                                        format!("Playlist · {} songs", p.track_count),
                                                        p.art.clone(),
                                                    ),
                                                    MusicItem::Station(s) => {
                                                        (s.title.clone(), "Station".to_string(), s.art.clone())
                                                    }
                                                    MusicItem::Mood(m) => {
                                                        (m.title.clone(), "Mood".to_string(), m.art.clone())
                                                    }
                                                };
                                                let tiles = match it.as_ref() {
                                                    MusicItem::Playlist(p) => p.cover_arts.clone(),
                                                    _ => Vec::new(),
                                                };
                                                view! {
                                                    <>
                                                        {show_divider.then(|| view! {
                                                            <div class="mh-menu-divider mu-br-sugg-divider" role="separator"></div>
                                                        })}
                                                        <button
                                                            id=opt_id
                                                            type="button"
                                                            role="option"
                                                            aria-selected=move || is_hi().to_string()
                                                            class=move || if is_hi() { "mh-menu-item mu-br-sugg-item mu-br-sugg-item--active" } else { "mh-menu-item mu-br-sugg-item" }
                                                            on:pointerenter=move |_| hover_suggestion(idx)
                                                            on:click=move |_| activate_suggestion(e_click.clone())
                                                        >
                                                            <MusicArtwork
                                                                art=art
                                                                tiles=tiles
                                                                alt=title.clone()
                                                                size=36
                                                                shape=shape
                                                                thumb=true
                                                            />
                                                            <span class="mu-br-sugg-copy">
                                                                <span class="mu-br-sugg-title">{title}</span>
                                                                <span class="mu-br-sugg-sub">{sub}</span>
                                                            </span>
                                                        </button>
                                                    </>
                                                }.into_any()
                                            }
                                        }
                                    }).collect_view()
                                }}
                            </div>
                        </Show>
                    </div>
                    <button
                        type="submit"
                        class="af-v2-btn"
                        disabled=move || {
                            // With results open, an empty field and Search lead back to the start.
                            resolving_link.get()
                                || (input.with(|s| s.trim().is_empty())
                                    && active_query.with(|s| s.trim().is_empty()))
                        }
                    >
                        {move || if resolving_link.get() { "Opening…" } else { "Search" }}
                    </button>
                </form>
            </div>

            {move || {
                let q = active_query.get();
                if q.trim().is_empty() {
                    let rec_items = recent.get();
                    let cats = categories.get();
                    return view! {
                        <div class="mu-br-search-empty">
                            {(!rec_items.is_empty()).then(|| view! {
                                <section class="mu-shelf mu-br-shelf" aria-label="Recent searches">
                                    <MusicSectionHead title="Recent Searches">
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            data-variant="ghost"
                                            on:click=move |_| {
                                                recent.set(Vec::new());
                                                let uid = current_user_id();
                                                save_recent_searches(uid.as_deref(), &[]);
                                            }
                                        >
                                            "Clear"
                                        </button>
                                    </MusicSectionHead>
                                    <div class="mu-br-recent-list">
                                        {rec_items.into_iter().map(|term| {
                                            let t_run = term.clone();
                                            let t_del = term.clone();
                                            let t_aria = term.clone();
                                            view! {
                                                <div class="mu-br-recent-pill">
                                                    <button
                                                        type="button"
                                                        class="mu-br-recent-btn"
                                                        on:click=move |_| run_search_query(t_run.clone())
                                                    >
                                                        <Icon name=IconName::History class="af-icon--sm" />
                                                        <span>{term}</span>
                                                    </button>
                                                    <button
                                                        type="button"
                                                        class="af-v2-icon-btn mu-br-recent-rm"
                                                        data-variant="ghost"
                                                        aria-label=format!("Remove {t_aria} from recent searches")
                                                        on:click=move |_| {
                                                            let mut list = recent.get_untracked();
                                                            list.retain(|x| x != &t_del);
                                                            let uid = current_user_id();
                                                            save_recent_searches(uid.as_deref(), &list);
                                                            recent.set(list);
                                                        }
                                                    >
                                                        <Icon name=IconName::X class="af-icon--sm" />
                                                    </button>
                                                </div>
                                            }
                                        }).collect_view()}
                                    </div>
                                </section>
                            })}

                            <section class="mu-shelf mu-br-shelf" aria-label="Browse categories">
                                <MusicSectionHead title="Browse Categories" href="/music/moods" />

                                <div class="mu-br-category-grid">
                                    <CategoryTile href="/music/charts" icon=IconName::BarChart2 title="Charts" hue=CHARTS_TILE_HUE />
                                    <CategoryTile href="/music/new" icon=IconName::Sparkles title="New" hue=NEW_TILE_HUE />
                                    <CategoryTile href="/music/radio" icon=IconName::Radio title="Radio" hue=RADIO_TILE_HUE />

                                    {match cats {
                                        None => (0..9)
                                            .map(|_| view! {
                                                <span
                                                    class="af-v2-skeleton mu-bone mu-bone--tile"
                                                    aria-hidden="true"
                                                ></span>
                                            })
                                            .collect_view()
                                            .into_any(),
                                        Some(page) => {
                                            let mut moods: Vec<_> = page
                                                .shelves
                                                .into_iter()
                                                .flat_map(|s| s.items)
                                                .filter_map(|it| match it {
                                                    MusicItem::Mood(m) => Some(m),
                                                    _ => None,
                                                })
                                                .take(15)
                                                .collect();
                                            // Whole rows with two, three and six columns; the
                                            // heading opens all of them.
                                            if moods.len() > 9 {
                                                moods.truncate((moods.len() + 3) / 6 * 6 - 3);
                                            }
                                            moods
                                                .into_iter()
                                                .enumerate()
                                                .map(|(i, m)| view! { <MoodChip mood=m place=i /> })
                                                .collect_view()
                                                .into_any()
                                        }
                                    }}
                                </div>
                            </section>
                        </div>
                    }.into_any();
                }

                let active_filter = filter.get();
                let in_lib = scope_library.get();
                let filters: &[(&str, &str)] = if in_lib {
                    &LIBRARY_FILTERS
                } else {
                    &CATALOG_FILTERS
                };

                view! {
                    <>
                        <div
                            class="mu-br-filter-bar"
                            role="tablist"
                            aria-label="Result type filter"
                        >
                            <div class="af-v2-seg" role="presentation">
                            {filters.iter().map(|(key, label)| {
                                let k = (*key).to_string();
                                let is_active = active_filter == *key;
                                view! {
                                    <button
                                        type="button"
                                        role="tab"
                                        class="af-v2-seg-btn"
                                        class=("af-v2-seg-btn--active", is_active)
                                        aria-label=*label
                                        aria-selected=is_active.to_string()
                                        on:click=move |_| filter.set(k.clone())
                                    >
                                        // Phones show "Top": all kinds have to fit side by side.
                                        <span>
                                            {label.strip_suffix(" Results").unwrap_or(label)}
                                            {label.ends_with(" Results").then(|| view! {
                                                <span class="mu-br-filter-rest">"\u{a0}Results"</span>
                                            })}
                                        </span>
                                    </button>
                                }
                            }).collect_view()}
                            </div>
                        </div>

                        {match data.get() {
                            None => view! { <MusicLoading kind=MusicLoadingKind::Results /> }.into_any(),
                            Some(Err(msg)) => view! {
                                <BrowseErrorView
                                    message=msg
                                    online=online
                                    entity_kind="search"
                                    on_retry=Callback::new(move |_| reload.update(|v| *v += 1))
                                />
                            }.into_any(),
                            Some(Ok(resp)) => {
                                let resp = without_user_channels(resp);
                                let total_count = resp.songs.len()
                                    + resp.albums.len()
                                    + resp.artists.len()
                                    + resp.playlists.len()
                                    + resp.videos.len();
                                if total_count == 0 && resp.top.is_none() {
                                    return view! {
                                        <MusicEmptyState
                                            icon=IconName::Search
                                            title=format!("Nothing found for \"{}\"", resp.query)
                                            hint=if in_lib {
                                                "It may still be in All Music."
                                            } else {
                                                "Check the spelling or try fewer words."
                                            }
                                        >
                                            {if in_lib {
                                                view! {
                                                    <button
                                                        type="button"
                                                        class="af-v2-btn"
                                                        on:click=move |_| scope_library.set(false)
                                                    >
                                                        "Search All Music"
                                                    </button>
                                                }.into_any()
                                            } else {
                                                view! {
                                                    <button
                                                        type="button"
                                                        class="af-v2-btn"
                                                        on:click=move |_| {
                                                            run_search_query(String::new());
                                                            focus_by_id(SEARCH_INPUT_ID);
                                                        }
                                                    >
                                                        "Clear Search"
                                                    </button>
                                                }.into_any()
                                            }}
                                        </MusicEmptyState>
                                    }.into_any();
                                }

                                let has_more = resp.next_cursor.is_some() && !in_lib;
                                let rk_search = route_key.clone();

                                if active_filter == "all" {
                                    let top_songs: Vec<MusicTrack> = resp.songs.iter().take(4).cloned().collect();
                                    let has_more_songs = resp.songs.len() > 4;
                                    // The best match is not shown a second time right below itself.
                                    let top_artist = match &resp.top {
                                        Some(MusicItem::Artist(a)) => Some(a.id.clone()),
                                        _ => None,
                                    };
                                    let other_artists: Vec<MusicItem> = resp
                                        .artists
                                        .iter()
                                        .filter(|a| Some(&a.id) != top_artist.as_ref())
                                        .cloned()
                                        .map(MusicItem::Artist)
                                        .collect();
                                    let artists_shelf = (!other_artists.is_empty()).then(|| MusicShelf {
                                        id: "search_artists".to_string(),
                                        title: "Artists".to_string(),
                                        subtitle: None,
                                        style: MusicShelfStyle::Circles,
                                        items: other_artists,
                                        see_all: None,
                                    });
                                    let albums_shelf = (!resp.albums.is_empty()).then(|| MusicShelf {
                                        id: "search_albums".to_string(),
                                        title: "Albums".to_string(),
                                        subtitle: None,
                                        style: MusicShelfStyle::Cards,
                                        items: resp.albums.clone().into_iter().map(MusicItem::Album).collect(),
                                        see_all: None,
                                    });
                                    let playlists_shelf = (!resp.playlists.is_empty()).then(|| MusicShelf {
                                        id: "search_playlists".to_string(),
                                        title: "Playlists".to_string(),
                                        subtitle: None,
                                        style: MusicShelfStyle::Cards,
                                        items: resp.playlists.clone().into_iter().map(MusicItem::Playlist).collect(),
                                        see_all: None,
                                    });
                                    let videos_shelf = (!resp.videos.is_empty()).then(|| MusicShelf {
                                        id: "search_videos".to_string(),
                                        title: "Music Videos".to_string(),
                                        subtitle: None,
                                        style: MusicShelfStyle::Cards,
                                        items: resp.videos.clone().into_iter().map(MusicItem::Video).collect(),
                                        see_all: None,
                                    });

                                    view! {
                                        <div class="mu-br-search-results">
                                            <p class="mu-br-sr-live" aria-live="polite">
                                                {format!(
                                                    "{total_count} {} for \"{}\"",
                                                    if total_count == 1 { "result" } else { "results" },
                                                    resp.query
                                                )}
                                            </p>

                                            {(resp.top.is_some() || !top_songs.is_empty()).then(|| view! {
                                                <div class="mu-br-top-stage">
                                                    {resp.top.map(|top_item| view! {
                                                        <section class="mu-shelf mu-br-shelf">
                                                            <MusicSectionHead title="Top Result" />
                                                            <TopResultCard item=top_item />
                                                        </section>
                                                    })}

                                                    {(!top_songs.is_empty()).then(|| view! {
                                                        <section class="mu-shelf mu-br-shelf">
                                                            <MusicSectionHead
                                                                title="Songs"
                                                                on_open=Callback::new(move |()| filter.set("songs".to_string()))
                                                                linked=Signal::derive(move || has_more_songs)
                                                            />
                                                            <div class="mu-track-list">
                                                                {top_songs.into_iter().enumerate().map(|(i, t)| {
                                                                    let mk = format!("search:top_song:{}:{i}", t.track_ref);
                                                                    let single = vec![t.clone()];
                                                                    view! {
                                                                        <BrowseTrackWrap
                                                                            track=t
                                                                            show_art=true
                                                                            show_album=false
                                                                            queue_tracks=single
                                                                            queue_index=0
                                                                            queue_source="search"
                                                                            menu_key=mk
                                                                        />
                                                                    }
                                                                }).collect_view()}
                                                            </div>
                                                        </section>
                                                    })}
                                                </div>
                                            })}

                                            {artists_shelf.map(|s| view! {
                                                <BrowseShelf
                                                    shelf=s
                                                    route_key=rk_search.clone()
                                                    on_see_all=Callback::new(move |_| filter.set("artists".to_string()))
                                                />
                                            })}
                                            {albums_shelf.map(|s| view! {
                                                <BrowseShelf
                                                    shelf=s
                                                    route_key=rk_search.clone()
                                                    on_see_all=Callback::new(move |_| filter.set("albums".to_string()))
                                                />
                                            })}
                                            {playlists_shelf.map(|s| view! {
                                                <BrowseShelf
                                                    shelf=s
                                                    route_key=rk_search.clone()
                                                    on_see_all=Callback::new(move |_| filter.set("playlists".to_string()))
                                                />
                                            })}
                                            {videos_shelf.map(|s| view! {
                                                <BrowseShelf
                                                    shelf=s
                                                    route_key=rk_search.clone()
                                                    on_see_all=Callback::new(move |_| filter.set("videos".to_string()))
                                                />
                                            })}
                                        </div>
                                    }.into_any()
                                } else {
                                    // Dedicated filtered view ("songs", "albums", "artists", "playlists", "videos")
                                    view! {
                                        <div class="mu-br-search-results">
                                            {(!resp.songs.is_empty()).then(|| view! {
                                                <div class="mu-track-list">
                                                    {resp.songs.into_iter().enumerate().map(|(i, t)| {
                                                        let mk = format!("search:flt_song:{}:{i}", t.track_ref);
                                                        let single = vec![t.clone()];
                                                        view! {
                                                            <BrowseTrackWrap
                                                                track=t
                                                                index=i as u32 + 1
                                                                show_art=true
                                                                show_album=true
                                                                queue_tracks=single
                                                                queue_index=0
                                                                queue_source="search"
                                                                menu_key=mk
                                                            />
                                                        }
                                                    }).collect_view()}
                                                </div>
                                            })}
                                            {(!resp.artists.is_empty()).then(|| view! {
                                                <div class="mu-shelf-grid mu-br-grid">
                                                    {resp.artists.into_iter().enumerate().map(|(i, a)| {
                                                        render_browse_card_item(MusicItem::Artist(a), format!("search:flt_art:{i}"))
                                                    }).collect_view()}
                                                </div>
                                            })}
                                            {(!resp.albums.is_empty()).then(|| view! {
                                                <div class="mu-shelf-grid mu-br-grid">
                                                    {resp.albums.into_iter().enumerate().map(|(i, a)| {
                                                        render_browse_card_item(MusicItem::Album(a), format!("search:flt_alb:{i}"))
                                                    }).collect_view()}
                                                </div>
                                            })}
                                            {(!resp.playlists.is_empty()).then(|| view! {
                                                <div class="mu-shelf-grid mu-br-grid">
                                                    {resp.playlists.into_iter().enumerate().map(|(i, p)| {
                                                        render_browse_card_item(MusicItem::Playlist(p), format!("search:flt_pl:{i}"))
                                                    }).collect_view()}
                                                </div>
                                            })}
                                            {(!resp.videos.is_empty()).then(|| view! {
                                                <div class="mu-br-video-grid">
                                                    {resp.videos.into_iter().enumerate().map(|(i, v)| {
                                                        render_browse_card_item(MusicItem::Video(v), format!("search:flt_vid:{i}"))
                                                    }).collect_view()}
                                                </div>
                                            })}
                                            {has_more.then(|| view! {
                                                <div class="mu-br-load-more-row">
                                                    <button
                                                        type="button"
                                                        class="af-v2-btn"
                                                        disabled=move || loading_more.get()
                                                        on:click=on_load_more
                                                    >
                                                        {move || if loading_more.get() { "Loading more…" } else { "Load More" }}
                                                    </button>
                                                </div>
                                            })}
                                        </div>
                                    }.into_any()
                                }
                            }
                        }}
                    </>
                }.into_any()
            }}
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::{MusicAlbumKind, MusicAlbumSummary, MusicPlaylistSummary};

    #[test]
    fn user_channels_are_not_listed_as_artists() {
        let artist = |name: &str, line: &str| MusicArtistSummary {
            id: name.to_string(),
            name: name.to_string(),
            subtitle: Some(line.to_string()),
            ..Default::default()
        };
        let resp = without_user_channels(MusicSearchResponse {
            top: Some(MusicItem::Artist(artist("fan", "@fan-1234"))),
            artists: vec![
                artist("fan", "@fan-1234 · 12 subscribers"),
                artist("band", "Synthwave · 1.4M monthly audience"),
            ],
            ..Default::default()
        });
        assert!(resp.top.is_none());
        assert_eq!(resp.artists.len(), 1);
        assert_eq!(resp.artists[0].name, "band");
    }

    #[test]
    fn detects_pasted_youtube_and_music_urls() {
        assert!(looks_like_music_url(
            "https://music.youtube.com/watch?v=mcdSynth001"
        ));
        assert!(looks_like_music_url("https://youtu.be/mcdSynth001"));
        assert!(looks_like_music_url(
            "https://www.youtube.com/playlist?list=OLAK5uy_abc"
        ));
        assert!(looks_like_music_url("music.youtube.com/browse/MPREb_123"));
        assert!(looks_like_music_url("/music/album/alb_01"));
        assert!(!looks_like_music_url("The Midnight Signal"));
        assert!(!looks_like_music_url("https://example.com/watch?v=123"));
        assert!(!looks_like_music_url(""));
    }

    #[test]
    fn normalizes_and_deduplicates_recent_searches() {
        let list = vec!["Synthwave".to_string(), "Jazz".to_string()];
        let updated = normalize_recent_list(list, "  synthwave  ");
        assert_eq!(updated, vec!["synthwave".to_string(), "Jazz".to_string()]);

        // Pasted URLs are not stored as search history text.
        let unchanged = normalize_recent_list(
            updated.clone(),
            "https://music.youtube.com/watch?v=mcdSynth001",
        );
        assert_eq!(unchanged, updated);
    }

    #[test]
    fn builds_command_palette_music_group_with_safe_routes() {
        let resp = MusicSearchResponse {
            query: "midnight".to_string(),
            top: Some(MusicItem::Artist(MusicArtistSummary {
                id: "art_midnight_signal".to_string(),
                name: "The Midnight Signal".to_string(),
                subtitle: Some("Synthwave".to_string()),
                ..Default::default()
            })),
            albums: vec![MusicAlbumSummary {
                id: "alb_01".to_string(),
                title: "Frequency Atlas".to_string(),
                kind: MusicAlbumKind::Album,
                year: Some(2026),
                ..Default::default()
            }],
            songs: vec![MusicTrack {
                track_ref: "trk_demo_001".to_string(),
                title: "Beacon Over West Pier".to_string(),
                duration_ms: Some(185_000),
                ..Default::default()
            }],
            playlists: vec![MusicPlaylistSummary {
                id: "pl_1".to_string(),
                title: "Late Night".to_string(),
                track_count: 10,
                ..Default::default()
            }],
            ..Default::default()
        };

        let items = music_items_from_search_response(&resp, 6);
        assert_eq!(items.len(), 4);

        let mut next_idx = 3usize;
        let group = build_music_palette_group(&GroupLoadState::Ready(items), &mut next_idx)
            .expect("music group should render");
        assert_eq!(group.id, "music");
        assert_eq!(group.label, "Music");
        assert_eq!(group.options.len(), 4);
        assert_eq!(group.options[0].flat_index, 3);
        assert_eq!(next_idx, 7);
        assert!(matches!(
            &group.options[0].action,
            PaletteAction::Navigate { path, .. } if path == "/music/artist/art_midnight_signal"
        ));
        assert!(matches!(
            &group.options[1].action,
            PaletteAction::Navigate { path, .. } if path == "/music/album/alb_01"
        ));
        assert!(matches!(
            &group.options[2].action,
            PaletteAction::PlayMusicTrack { track } if track.track_ref == "trk_demo_001"
        ));
        assert_eq!(group.options[2].trailing.as_deref(), Some("3:05"));
    }

    #[test]
    fn scopes_recent_searches_storage_key_to_signed_in_user() {
        assert_eq!(
            recent_searches_storage_key(Some("usr_alex")),
            Some("mchub.music.recent_searches.usr_alex".to_string())
        );
        assert_eq!(
            recent_searches_storage_key(Some("  usr_sam  ")),
            Some("mchub.music.recent_searches.usr_sam".to_string())
        );
        assert_eq!(recent_searches_storage_key(Some("   ")), None);
        assert_eq!(recent_searches_storage_key(None), None);
    }

    #[test]
    fn flattens_suggestions_dropping_queries_duplicated_by_result_rows() {
        let artist = MusicItem::Artist(MusicArtistSummary {
            id: "art_1".to_string(),
            name: "The Midnight Signal".to_string(),
            ..Default::default()
        });
        let song = MusicItem::Track(MusicTrack {
            track_ref: "trk_1".to_string(),
            title: "Signal Fire".to_string(),
            ..Default::default()
        });
        let sugg = MusicSuggestions {
            queries: vec![
                "The Midnight Signal".to_string(),
                "  signal   fire ".to_string(),
                "signal wave mix".to_string(),
                "signal wave mix".to_string(),
                "signal acoustic".to_string(),
                "signal live".to_string(),
                "signal fourth unique".to_string(),
            ],
            items: vec![artist, song],
        };
        let entries = flatten_suggestions(&sugg);
        let queries: Vec<&str> = entries
            .iter()
            .filter_map(|e| match e {
                SuggestionEntry::Query(q) => Some(q.as_str()),
                SuggestionEntry::Item(_) => None,
            })
            .collect();
        let item_count = entries
            .iter()
            .filter(|e| matches!(e, SuggestionEntry::Item(_)))
            .count();
        assert_eq!(
            queries,
            vec!["signal wave mix", "signal acoustic", "signal live"]
        );
        assert_eq!(item_count, 2);

        // When all queries duplicate result rows, only result rows remain.
        let all_dup = MusicSuggestions {
            queries: vec!["The Midnight Signal".to_string(), "Signal Fire".to_string()],
            items: sugg.items,
        };
        let entries_dup = flatten_suggestions(&all_dup);
        assert_eq!(entries_dup.len(), 2);
        assert!(entries_dup
            .iter()
            .all(|e| matches!(e, SuggestionEntry::Item(_))));
    }
}
