//! Shared Music components in McHub's flat design language: artwork, cards, song rows, menus.
//! Pages reuse these instead of writing their own.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

use gloo_events::{EventListener, EventListenerOptions};
use gloo_timers::future::TimeoutFuture;
use leptos::portal::Portal;
use leptos::prelude::*;
use mchub_models::{
    music_chat_media_id, MediaKind, MediaRef, MusicAlbumKind, MusicAlbumPage, MusicAlbumRef,
    MusicAlbumSummary, MusicArt, MusicArtistSummary, MusicItem, MusicMood, MusicPlaylistPage,
    MusicPlaylistSource, MusicPlaylistSummary, MusicStation, MusicTrack, MusicTrackFavoriteRequest,
    MusicTrackHiddenRequest,
};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    api_delete, api_get, api_put, current_pathname, current_search, encode_uri_component,
    event_within,
};
use crate::components::{Callout, EmptyState};
use crate::icons::{Icon, IconName};
use crate::music::state::{music_ctx, MusicStationSeed, MusicUiContext};
use crate::music::ui::NowPlayingBars;
use crate::pages::music::{parse_music_route, MusicRoute};
use crate::pages::tube_views::go;
use crate::AppContext;

/// Where an open row menu sits on the screen, in px from the window's edges. The menu is placed
/// against the window because the shelves it opens from scroll sideways and would cut it off.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MenuPlacement {
    /// Distance from the top edge when the menu opens downwards.
    top: Option<f64>,
    /// Distance from the bottom edge when it opens upwards.
    bottom: Option<f64>,
    right: f64,
    max_height: f64,
}

impl MenuPlacement {
    pub fn css_top(&self) -> String {
        css_px_or_auto(self.top)
    }
    pub fn css_bottom(&self) -> String {
        css_px_or_auto(self.bottom)
    }
    pub fn css_right(&self) -> String {
        css_px_or_auto(Some(self.right))
    }
    pub fn css_max_height(&self) -> String {
        css_px_or_auto(Some(self.max_height))
    }
}

fn css_px_or_auto(value: Option<f64>) -> String {
    value.map_or_else(|| "auto".to_string(), |v| format!("{v:.1}px"))
}

/// The part of the window a menu may use, and the window's own size.
struct MenuArea {
    top: f64,
    bottom: f64,
    window_width: f64,
    window_height: f64,
}

/// Default natural height estimate used before measuring the rendered menu's actual scrollHeight.
const DEFAULT_MENU_HEIGHT: f64 = 560.0;

/// Places a menu of `desired_height` against a button that spans `top..bottom` and ends at
/// `right`. Prefers opening directly below or above the button when the full menu fits there;
/// otherwise shifts inside the full free window height (below the app bar, above the mini player
/// and phone tab bar) so all items show without scrolling whenever the window height can hold
/// them. Only when the menu still exceeds the free window height does it cap and scroll.
fn place_menu_for_height(
    top: f64,
    bottom: f64,
    right: f64,
    desired_height: f64,
    area: &MenuArea,
) -> MenuPlacement {
    const GAP: f64 = 4.0;
    const EDGE: f64 = 12.0;
    const WIDTH: f64 = 248.0;
    const LEAST_HEIGHT: f64 = 144.0;
    let safe_top = area.top.max(EDGE - GAP) + GAP;
    let safe_bottom = (area.bottom - GAP).min(area.window_height - EDGE);
    let avail_total = (safe_bottom - safe_top).max(LEAST_HEIGHT);
    let desired = desired_height.max(LEAST_HEIGHT);
    let below = safe_bottom - (bottom + GAP);
    let above = (top - GAP) - safe_top;
    let farthest_right = (area.window_width - WIDTH - EDGE).max(EDGE);
    let menu_right = (area.window_width - right).clamp(EDGE, farthest_right);

    if below >= desired {
        MenuPlacement {
            top: Some(bottom + GAP),
            bottom: None,
            right: menu_right,
            max_height: below.max(LEAST_HEIGHT),
        }
    } else if above >= desired {
        MenuPlacement {
            top: None,
            bottom: Some(area.window_height - top + GAP),
            right: menu_right,
            max_height: above.max(LEAST_HEIGHT),
        }
    } else if desired <= avail_total {
        let shifted_top = if below >= above {
            (safe_bottom - desired).max(safe_top)
        } else {
            safe_top
        };
        MenuPlacement {
            top: Some(shifted_top),
            bottom: None,
            right: menu_right,
            max_height: (safe_bottom - shifted_top).max(LEAST_HEIGHT),
        }
    } else {
        MenuPlacement {
            top: Some(safe_top),
            bottom: None,
            right: menu_right,
            max_height: avail_total,
        }
    }
}

/// Places a menu against a button that spans `top..bottom` and ends at `right` using the default
/// full-menu height estimate.
#[cfg(test)]
fn place_menu(top: f64, bottom: f64, right: f64, area: &MenuArea) -> MenuPlacement {
    place_menu_for_height(top, bottom, right, DEFAULT_MENU_HEIGHT, area)
}

/// Places the menu of `button` clear of the top bar, the mini player and the phone tab bar,
/// targeting `desired_height` pixels before scrolling.
pub fn menu_placement_for_height(button: &web_sys::Element, desired_height: f64) -> MenuPlacement {
    let window = web_sys::window();
    let window_px = |read: fn(&web_sys::Window) -> Option<wasm_bindgen::JsValue>, or: f64| {
        window
            .as_ref()
            .and_then(read)
            .and_then(|v| v.as_f64())
            .unwrap_or(or)
    };
    let window_height = window_px(|w| w.inner_height().ok(), 800.0);
    let mut area = MenuArea {
        top: 0.0,
        bottom: window_height,
        window_width: window_px(|w| w.inner_width().ok(), 390.0),
        window_height,
    };
    let page = button.closest("#main-content").ok().flatten();
    if let (Some(page), Some(doc)) = (page, window.as_ref().and_then(web_sys::Window::document)) {
        let page = page.get_bounding_client_rect();
        area.top = page.top().max(0.0);
        area.bottom = area.bottom.min(page.bottom());
        for bar in [".mu-mini-player", ".af-mobile-nav"] {
            if let Some(el) = doc.query_selector(bar).ok().flatten() {
                let rect = el.get_bounding_client_rect();
                if rect.height() > 0.0 {
                    area.bottom = area.bottom.min(rect.top());
                }
            }
        }
    }
    let rect = button.get_bounding_client_rect();
    place_menu_for_height(
        rect.top(),
        rect.bottom(),
        rect.right(),
        desired_height,
        &area,
    )
}

/// Places the menu of `button` clear of the top bar, the mini player and the phone tab bar.
pub fn menu_placement(button: &web_sys::Element) -> MenuPlacement {
    menu_placement_for_height(button, DEFAULT_MENU_HEIGHT)
}

/// Formats milliseconds as `M:SS` or `H:MM:SS`.
pub fn format_duration_ms(ms: u64) -> String {
    let total_secs = ms / 1000;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        format!("{mins}:{secs:02}")
    }
}

/// Formats total collection duration as `"42 min"` or `"1 hr 18 min"`.
pub fn format_total_duration_ms(ms: u64) -> String {
    let total_mins = (ms / 60_000).max(1);
    let hours = total_mins / 60;
    let mins = total_mins % 60;
    if hours > 0 && mins > 0 {
        format!("{hours} hr {mins} min")
    } else if hours > 0 {
        format!("{hours} hr")
    } else {
        format!("{mins} min")
    }
}

const HEADING_MINOR_WORDS: &[&str] = &[
    "a", "an", "and", "as", "at", "by", "for", "from", "in", "nor", "of", "on", "or", "per", "the",
    "to", "vs", "with",
];

fn capitalize_word_segment(seg: &str) -> String {
    if seg.is_empty() || seg.chars().any(char::is_uppercase) {
        return seg.to_string();
    }
    let mut chars = seg.chars();
    let mut out = String::with_capacity(seg.len());
    while let Some(c) = chars.next() {
        if c.is_alphabetic() {
            for up in c.to_uppercase() {
                out.push(up);
            }
            out.push_str(chars.as_str());
            return out;
        }
        out.push(c);
    }
    out
}

/// Normalizes section and mood headings from upstream sentence case into Title Case
/// (`"Top songs"` -> `"Top Songs"`, `"Moods & moments"` -> `"Moods & Moments"`),
/// preserving acronyms, mixed-case brand/artist names, and minor middle words.
pub fn normalize_music_heading(raw: &str) -> String {
    let words: Vec<&str> = raw.split_whitespace().collect();
    if words.is_empty() {
        return String::new();
    }
    let last = words.len() - 1;
    let mut out = Vec::with_capacity(words.len());
    let mut after_break = true;
    for (idx, word) in words.iter().enumerate() {
        let is_edge = idx == 0 || idx == last || after_break;
        let transformed = if word.contains('-') {
            word.split('-')
                .map(capitalize_word_segment)
                .collect::<Vec<_>>()
                .join("-")
        } else if word.chars().any(char::is_uppercase)
            || (!is_edge
                && HEADING_MINOR_WORDS.contains(&word.trim_matches(|c: char| !c.is_alphanumeric())))
        {
            (*word).to_string()
        } else {
            capitalize_word_segment(word)
        };
        after_break = word.ends_with(':') || matches!(*word, ":" | "/" | "-" | "–" | "—");
        out.push(transformed);
    }
    out.join(" ")
}

/// Replaces upstream `"monthly audience"` wording with consistent `"monthly listeners"`.
pub fn normalize_listeners_text(raw: &str) -> String {
    const NEEDLE: &str = "monthly audience";
    let lower = raw.to_ascii_lowercase();
    if !lower.contains(NEEDLE) {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len() + 4);
    let mut cursor = 0usize;
    while let Some(rel) = lower[cursor..].find(NEEDLE) {
        let start = cursor + rel;
        out.push_str(&raw[cursor..start]);
        out.push_str("monthly listeners");
        cursor = start + NEEDLE.len();
    }
    out.push_str(&raw[cursor..]);
    out
}

fn is_raw_youtube_handle(part: &str) -> bool {
    let trimmed = part.trim();
    trimmed.len() >= 2 && trimmed.starts_with('@') && !trimmed.chars().any(char::is_whitespace)
}

/// Cleans artist/channel subtitles by replacing raw YouTube `@handle` strings with `"Channel"`
/// and unifying `"monthly audience"` -> `"monthly listeners"`.
pub fn normalize_artist_subtitle(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    for seg in trimmed.split(['·', '•']) {
        let s = seg.trim();
        if s.is_empty() {
            continue;
        }
        let cleaned = if is_raw_youtube_handle(s) {
            "Channel".to_string()
        } else {
            normalize_listeners_text(s)
        };
        if !parts
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&cleaned))
        {
            parts.push(cleaned);
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · "))
    }
}

/// The one line under an artist card: "5.8M listeners", else whatever short label there is.
pub fn artist_card_line(raw: Option<&str>) -> Option<String> {
    let full = normalize_artist_subtitle(raw)?;
    full.split(" · ")
        .find(|part| part.to_lowercase().contains("listener"))
        .or_else(|| full.split(" · ").next())
        .map(|part| part.replace("monthly ", ""))
}

/// Collects up to `cap` unique non-empty cover images from a slice/iterator of `MusicItem`s
/// (used for 2x2 personal-station collage artwork without extra API requests).
pub fn collect_unique_music_arts<'a>(
    items: impl IntoIterator<Item = &'a MusicItem>,
    cap: usize,
) -> Vec<MusicArt> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<MusicArt> = Vec::with_capacity(cap);
    for item in items {
        if out.len() >= cap {
            break;
        }
        let art = match item {
            MusicItem::Track(t) | MusicItem::Video(t) => t.art.as_ref(),
            MusicItem::Album(a) => a.art.as_ref(),
            MusicItem::Artist(a) => a.art.as_ref(),
            MusicItem::Playlist(p) => p.art.as_ref().or_else(|| p.cover_arts.first()),
            MusicItem::Station(s) => s.art.as_ref(),
            MusicItem::Mood(m) => m.art.as_ref(),
        };
        if let Some(a) = art {
            let key = a.url.trim();
            if !key.is_empty() && seen.insert(key.to_string()) {
                out.push(a.clone());
            }
        }
    }
    out
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MusicArtworkShape {
    #[default]
    Square,
    Circle,
    Hero,
}

/// The images a playlist cover is drawn from. Apple Music's rule: four different albums make a
/// 2x2 grid, fewer show the first album alone, and a playlist with its own artwork uses that.
pub fn playlist_cover_tiles(cover_arts: &[MusicArt]) -> Vec<String> {
    let urls: Vec<String> = cover_arts
        .iter()
        .map(|a| {
            a.thumb_url
                .as_deref()
                .filter(|u| !u.trim().is_empty())
                .unwrap_or(&a.url)
                .to_string()
        })
        .filter(|u| !u.trim().is_empty())
        .take(4)
        .collect();
    match urls.len() {
        4 => urls,
        0 => Vec::new(),
        _ => vec![cover_arts
            .iter()
            .map(|a| a.url.clone())
            .find(|u| !u.trim().is_empty())
            .unwrap_or_else(|| urls[0].clone())],
    }
}

/// Artwork tile with graceful missing/error fallback and optional sanitized `#rrggbb` tint.
/// Pass a playlist's `cover_arts` as `tiles` to draw its cover from real album artwork.
#[component]
pub fn MusicArtwork(
    art: Option<MusicArt>,
    #[prop(optional)] tiles: Vec<MusicArt>,
    #[prop(into)] alt: String,
    #[prop(default = 56)] size: u32,
    #[prop(default = MusicArtworkShape::Square)] shape: MusicArtworkShape,
    #[prop(optional)] thumb: bool,
    #[prop(optional, into)] class: String,
) -> impl IntoView {
    let failed = RwSignal::new(false);
    let url = art.as_ref().and_then(|a| {
        if thumb {
            a.thumb_url
                .as_deref()
                .filter(|u| !u.trim().is_empty())
                .or(Some(a.url.as_str()))
        } else {
            Some(a.url.as_str())
        }
        .filter(|u| !u.trim().is_empty())
        .map(str::to_string)
    });
    let tint = art
        .as_ref()
        .and_then(|a| a.tint.as_deref())
        .and_then(crate::music::tint::sanitize_hex_tint);
    let shape_cls = match shape {
        MusicArtworkShape::Square => "mu-art mu-art--square",
        MusicArtworkShape::Circle => "mu-art mu-art--circle",
        MusicArtworkShape::Hero => "mu-art mu-art--hero",
    };
    let cls = if class.is_empty() {
        shape_cls.to_string()
    } else {
        format!("{shape_cls} {class}")
    };
    let icon_cls = if size >= 120 {
        "af-icon--lg"
    } else {
        "af-icon--sm"
    };
    // Any album image that fails to load drops back to the single cover.
    let tiles = playlist_cover_tiles(&tiles);
    let tiles_failed = RwSignal::new(false);
    // Video thumbnails stand in for some covers. Large ones are shown whole on the flat tint: a
    // square cut through them would cut through their lettering. In a row nobody can read that,
    // and a filled square keeps the column of covers even.
    let wide = RwSignal::new(false);
    let square = shape == MusicArtworkShape::Square && size > 64;
    let note_shape = move |ev: web_sys::Event| {
        if let Some(img) = ev
            .target()
            .and_then(|t| t.dyn_into::<web_sys::HtmlImageElement>().ok())
        {
            let (w, h) = (img.natural_width(), img.natural_height());
            let _ = wide.try_set(square && h > 0 && w * 4 > h * 5);
        }
    };
    view! {
        <span
            class=cls
            class=("mu-art--wide", move || wide.get())
            style:--mu-art-size=format!("{size}px")
            style:--mu-tint=tint
        >
            {move || match (&url, failed.get()) {
                _ if !tiles.is_empty() && !tiles_failed.get() => {
                    let single = tiles.len() == 1;
                    let label = alt.clone();
                    view! {
                        <span
                            class=if single { "mu-art-tiles mu-art-tiles--one" } else { "mu-art-tiles" }
                            role="img"
                            aria-label=label
                        >
                            {tiles
                                .iter()
                                .cloned()
                                .map(|src| view! {
                                    <img
                                        class="mu-art-img"
                                        src=src
                                        alt=""
                                        loading="lazy"
                                        on:error=move |_| tiles_failed.set(true)
                                    />
                                })
                                .collect_view()}
                        </span>
                    }.into_any()
                }
                (Some(src), false) => view! {
                    <img
                        class="mu-art-img"
                        src=src.clone()
                        alt=alt.clone()
                        loading="lazy"
                        on:load=note_shape
                        on:error=move |_| failed.set(true)
                    />
                }.into_any(),
                _ => view! {
                    <span class="mu-art-fallback" aria-hidden="true">
                        <Icon name=IconName::Music class=icon_cls />
                    </span>
                }.into_any(),
            }}
        </span>
    }
}

/// Compact accessible Explicit ("E") content badge.
#[component]
pub fn ExplicitBadge() -> impl IntoView {
    view! {
        <span class="mu-explicit-badge" title="Explicit" aria-label="Explicit">"E"</span>
    }
}

/// Accessible 44px favorite toggle button for tracks, albums, and artists.
#[component]
pub fn FavoriteButton(
    #[prop(into)] favorite: Signal<bool>,
    on_toggle: Callback<bool>,
    #[prop(optional, into)] label: String,
    #[prop(optional)] compact: bool,
) -> impl IntoView {
    let base_label = if label.is_empty() {
        "Favorite".to_string()
    } else {
        label
    };
    let cls = if compact {
        "af-v2-icon-btn mu-fav-btn mu-fav-btn--compact"
    } else {
        "af-v2-icon-btn mu-fav-btn"
    };
    view! {
        <button
            type="button"
            class=cls
            data-variant="ghost"
            data-active=move || favorite.get().to_string()
            aria-pressed=move || favorite.get().to_string()
            aria-label=move || {
                if favorite.get() {
                    format!("Unfavorite {base_label}")
                } else {
                    format!("Favorite {base_label}")
                }
            }
            on:click=move |ev| {
                ev.stop_propagation();
                on_toggle.run(!favorite.get_untracked());
            }
        >
            <Icon name=IconName::Heart class="af-icon--sm" />
        </button>
    }
}

/// History state prefix pushed by every Music overlay sheet (phone menus, Now Playing,
/// Credits, Add to Playlist, Playback) via the shared Music sheet back-stack.
pub(crate) const SHEET_HISTORY_PREFIX: &str = "mchub:sheet:";

fn sheet_token(id: u64) -> String {
    format!("{SHEET_HISTORY_PREFIX}{id}")
}

fn parse_sheet_token(state: Option<&str>) -> Option<u64> {
    state?
        .strip_prefix(SHEET_HISTORY_PREFIX)?
        .parse::<u64>()
        .ok()
}

/// Pure history transition decided when a Music sheet opens.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SheetOpenOp {
    Push { token: String },
    Replace { token: String },
}

/// Pure history transition decided when an in-sheet action navigates to a URL.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SheetNavigateOp {
    /// Target equals current path: close all sheets and unwind `pop_count` synthetic entries.
    CloseOnly { pop_count: usize },
    /// Exactly 1 synthetic entry owns the top of history: replace it in place right now.
    ReplaceNow,
    /// `extra_back` (>= 1) synthetic entries sit above the bottom synthetic entry: step back
    /// `extra_back` entries and replace the remaining synthetic entry when that `popstate` lands.
    UnwindThenReplace { extra_back: usize },
    /// No synthetic sheet entry owns the top of history: push `target` normally.
    PushNow,
}

/// Pure state machine driving the shared browser-Back stack for all Music overlays.
#[derive(Default)]
struct SheetStackCore {
    next_id: u64,
    active_ids: Vec<u64>,
    history_tokens: Vec<u64>,
    unwind_gen: u64,
}

impl SheetStackCore {
    fn open(&mut self, current_state: Option<&str>) -> (u64, SheetOpenOp) {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let id = self.next_id;
        self.unwind_gen = self.unwind_gen.wrapping_add(1);
        let top_is_orphan = self.history_tokens.last().copied().is_some_and(|top_id| {
            !self.active_ids.contains(&top_id) && parse_sheet_token(current_state) == Some(top_id)
        });
        if top_is_orphan {
            if let Some(last) = self.history_tokens.last_mut() {
                *last = id;
            }
            self.active_ids.push(id);
            (
                id,
                SheetOpenOp::Replace {
                    token: sheet_token(id),
                },
            )
        } else {
            if !self.history_tokens.is_empty()
                && parse_sheet_token(current_state) != self.history_tokens.last().copied()
            {
                self.history_tokens.clear();
            }
            self.history_tokens.push(id);
            self.active_ids.push(id);
            (
                id,
                SheetOpenOp::Push {
                    token: sheet_token(id),
                },
            )
        }
    }

    fn close(&mut self, id: u64) -> Option<u64> {
        let pos = self.active_ids.iter().position(|&x| x == id)?;
        self.active_ids.remove(pos);
        if self.history_tokens.contains(&id) {
            self.unwind_gen = self.unwind_gen.wrapping_add(1);
            Some(self.unwind_gen)
        } else {
            None
        }
    }

    fn take_deferred_unwind(&mut self, generation: u64, current_state: Option<&str>) -> usize {
        if self.unwind_gen != generation {
            return 0;
        }
        if parse_sheet_token(current_state) != self.history_tokens.last().copied() {
            return 0;
        }
        let mut count = 0usize;
        while let Some(&top) = self.history_tokens.last() {
            if self.active_ids.contains(&top) {
                break;
            }
            self.history_tokens.pop();
            count += 1;
        }
        count
    }

    fn on_popstate(&mut self, current_state: Option<&str>) -> Vec<u64> {
        let cur_id = parse_sheet_token(current_state);
        let keep_len = match cur_id {
            Some(cid) => self
                .history_tokens
                .iter()
                .position(|&x| x == cid)
                .map_or(0, |idx| idx + 1),
            None => 0,
        };
        let popped: Vec<u64> = self.history_tokens.drain(keep_len..).collect();
        if popped.is_empty() {
            return Vec::new();
        }
        self.unwind_gen = self.unwind_gen.wrapping_add(1);
        let mut to_close = Vec::new();
        for id in popped.into_iter().rev() {
            if let Some(pos) = self.active_ids.iter().position(|&x| x == id) {
                self.active_ids.remove(pos);
                to_close.push(id);
            }
        }
        to_close
    }

    fn plan_navigate(
        &mut self,
        current_path: &str,
        target_path: &str,
        current_state: Option<&str>,
    ) -> (Vec<u64>, SheetNavigateOp) {
        let cur = if current_path.is_empty() {
            "/"
        } else {
            current_path
        };
        let dst = if target_path.is_empty() {
            "/"
        } else {
            target_path
        };
        self.unwind_gen = self.unwind_gen.wrapping_add(1);
        let to_close: Vec<u64> = self.active_ids.drain(..).rev().collect();
        let owns_top = !self.history_tokens.is_empty()
            && parse_sheet_token(current_state) == self.history_tokens.last().copied();
        if !owns_top {
            self.history_tokens.clear();
            let op = if cur == dst {
                SheetNavigateOp::CloseOnly { pop_count: 0 }
            } else {
                SheetNavigateOp::PushNow
            };
            return (to_close, op);
        }
        let depth = self.history_tokens.len();
        if cur == dst {
            self.history_tokens.clear();
            (to_close, SheetNavigateOp::CloseOnly { pop_count: depth })
        } else if depth == 1 {
            self.history_tokens.clear();
            (to_close, SheetNavigateOp::ReplaceNow)
        } else {
            self.history_tokens.truncate(1);
            (
                to_close,
                SheetNavigateOp::UnwindThenReplace {
                    extra_back: depth - 1,
                },
            )
        }
    }
}

type SheetCloseFn = Rc<dyn Fn(bool)>;

#[derive(Default)]
struct SheetBackRegistry {
    core: SheetStackCore,
    closers: Vec<(u64, SheetCloseFn)>,
    pending_nav: Option<Box<dyn FnOnce()>>,
    listener: Option<EventListener>,
}

thread_local! {
    static MUSIC_SHEET_STACK: RefCell<SheetBackRegistry> = RefCell::new(SheetBackRegistry::default());
}

fn current_window_history_state() -> Option<String> {
    web_sys::window()
        .and_then(|w| w.history().ok())
        .and_then(|h| h.state().ok())
        .and_then(|v| v.as_string())
}

fn current_window_url() -> String {
    let url = format!("{}{}", current_pathname(), current_search());
    if url.is_empty() {
        "/".to_string()
    } else {
        url
    }
}

fn history_go_back_steps(steps: usize) {
    if steps == 0 {
        return;
    }
    if let Some(history) = web_sys::window().and_then(|w| w.history().ok()) {
        if steps == 1 {
            let _ = history.back();
        } else {
            let _ = history.go_with_delta(-(steps as i32));
        }
    }
}

fn ensure_sheet_popstate_listener() {
    MUSIC_SHEET_STACK.with(|cell| {
        let mut reg = cell.borrow_mut();
        if reg.listener.is_some() {
            return;
        }
        let Some(win) = web_sys::window() else {
            return;
        };
        let listener = EventListener::new(&win, "popstate", move |_| {
            let cur = current_window_history_state();
            let (pending_nav, close_fns) = MUSIC_SHEET_STACK.with(|c| {
                let mut r = c.borrow_mut();
                if let Some(nav) = r.pending_nav.take() {
                    r.core.history_tokens.clear();
                    return (Some(nav), Vec::new());
                }
                let popped_ids = r.core.on_popstate(cur.as_deref());
                let mut fns = Vec::with_capacity(popped_ids.len());
                for id in popped_ids {
                    if let Some(pos) = r.closers.iter().position(|(cid, _)| *cid == id) {
                        let (_, f) = r.closers.remove(pos);
                        fns.push(f);
                    }
                }
                (None, fns)
            });
            if let Some(nav) = pending_nav {
                nav();
                return;
            }
            for f in close_fns {
                f(false);
            }
        });
        reg.listener = Some(listener);
    });
}

/// Registers an open Music overlay sheet on the shared browser-Back stack and pushes (or recycles)
/// a synthetic history entry at the current URL. `on_close(navigating_away)` is invoked when Back
/// or an in-sheet navigation dismisses this sheet.
pub(crate) fn open_music_sheet_history(on_close: impl Fn(bool) + 'static) -> Option<u64> {
    let win = web_sys::window()?;
    let history = win.history().ok()?;
    ensure_sheet_popstate_listener();
    let cur_state = current_window_history_state();
    let target_url = current_window_url();
    let (id, op) = MUSIC_SHEET_STACK.with(|cell| {
        let mut reg = cell.borrow_mut();
        reg.pending_nav = None;
        let (id, op) = reg.core.open(cur_state.as_deref());
        reg.closers.push((id, Rc::new(on_close)));
        (id, op)
    });
    let ok = match op {
        SheetOpenOp::Push { token } => history
            .push_state_with_url(
                &wasm_bindgen::JsValue::from_str(&token),
                "",
                Some(&target_url),
            )
            .is_ok(),
        SheetOpenOp::Replace { token } => history
            .replace_state_with_url(
                &wasm_bindgen::JsValue::from_str(&token),
                "",
                Some(&target_url),
            )
            .is_ok(),
    };
    if ok {
        Some(id)
    } else {
        MUSIC_SHEET_STACK.with(|cell| {
            let mut reg = cell.borrow_mut();
            reg.core.active_ids.retain(|&x| x != id);
            reg.core.history_tokens.retain(|&x| x != id);
            reg.closers.retain(|(cid, _)| *cid != id);
        });
        None
    }
}

/// Unregisters a manually closed Music overlay sheet and unwinds its synthetic history entry on
/// the next tick unless another sheet opens immediately and recycles it or navigation consumes it.
pub(crate) fn close_music_sheet_history(id: u64) {
    let unwind_gen = MUSIC_SHEET_STACK.with(|cell| {
        let mut reg = cell.borrow_mut();
        reg.closers.retain(|(cid, _)| *cid != id);
        reg.core.close(id)
    });
    if let Some(generation) = unwind_gen {
        spawn_local(async move {
            TimeoutFuture::new(0).await;
            let cur_state = current_window_history_state();
            let steps = MUSIC_SHEET_STACK.with(|cell| {
                cell.borrow_mut()
                    .core
                    .take_deferred_unwind(generation, cur_state.as_deref())
            });
            history_go_back_steps(steps);
        });
    }
}

/// Closes every open Music sheet and navigates to `href`, replacing the synthetic sheet history
/// entry in place (and unwinding any extra stacked entries) so one browser Back press lands
/// directly on the originating page.
pub(crate) fn navigate_from_music_sheet(app: &AppContext, href: &str) {
    navigate_from_music_sheet_with_action(app, href, None);
}

pub(crate) fn navigate_from_music_sheet_with_action(
    app: &AppContext,
    href: &str,
    before_nav: Option<Box<dyn FnOnce()>>,
) {
    let cur_path = app.path.get_untracked();
    let dst = if href.is_empty() { "/" } else { href }.to_string();
    let cur_state = current_window_history_state();
    let app_copy = *app;

    let (close_fns, op) = MUSIC_SHEET_STACK.with(|cell| {
        let mut reg = cell.borrow_mut();
        let (ids, op) = reg
            .core
            .plan_navigate(&cur_path, &dst, cur_state.as_deref());
        let mut fns = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(pos) = reg.closers.iter().position(|(cid, _)| *cid == id) {
                let (_, f) = reg.closers.remove(pos);
                fns.push(f);
            }
        }
        (fns, op)
    });

    let navigating_away = !matches!(op, SheetNavigateOp::CloseOnly { .. });
    for f in close_fns {
        f(navigating_away);
    }

    match op {
        SheetNavigateOp::CloseOnly { pop_count } => {
            if let Some(pre) = before_nav {
                pre();
            }
            history_go_back_steps(pop_count);
        }
        SheetNavigateOp::ReplaceNow => {
            if let Some(pre) = before_nav {
                pre();
            }
            app_copy.replace_path(&dst);
        }
        SheetNavigateOp::UnwindThenReplace { extra_back } => {
            ensure_sheet_popstate_listener();
            MUSIC_SHEET_STACK.with(|cell| {
                cell.borrow_mut().pending_nav = Some(Box::new(move || {
                    if let Some(pre) = before_nav {
                        pre();
                    }
                    app_copy.replace_path(&dst);
                }));
            });
            history_go_back_steps(extra_back);
        }
        SheetNavigateOp::PushNow => {
            if let Some(pre) = before_nav {
                pre();
            }
            app_copy.navigate(&dst);
        }
    }
}

const MENU_SHEET_QUERY: &str = "(max-width: 599px), (orientation: landscape) and (max-height: 520px), (pointer: coarse) and (max-width: 1100px)";

/// True when `.mu-track-menu` is a sheet from the bottom of the screen: on phones, and on tablets
/// used with a finger. The same media query stands in the stylesheet.
pub(crate) fn is_menu_sheet_viewport() -> bool {
    web_sys::window()
        .and_then(|w| w.match_media(MENU_SHEET_QUERY).ok().flatten())
        .is_some_and(|mql| mql.matches())
}

/// Navigates from an item inside `TrackMenu` or `BrowseEntityMenu`, replacing any synthetic
/// sheet history entry in-place so browser Back lands directly on the originating page.
pub(crate) fn navigate_from_menu(app: &crate::AppContext, href: &str) {
    navigate_from_music_sheet(app, href);
}

/// True when `path` is already the album detail page (browse or library) for `album_id`.
pub fn is_on_album_page(path: &str, album_id: &str) -> bool {
    matches!(
        parse_music_route(path),
        MusicRoute::Album { id } | MusicRoute::LibraryAlbum { id } if id == album_id
    )
}

/// True when `path` is already the artist detail page (browse or library) for `artist_id`.
pub fn is_on_artist_page(path: &str, artist_id: &str) -> bool {
    matches!(
        parse_music_route(path),
        MusicRoute::Artist { id } | MusicRoute::LibraryArtist { id } if id == artist_id
    )
}

/// Computes the next focused menuitem index for WAI-ARIA vertical menu keyboard navigation.
pub fn next_menu_item_index(current: Option<usize>, len: usize, key: &str) -> Option<usize> {
    if len == 0 {
        return None;
    }
    match key {
        "ArrowDown" => Some(current.map(|i| (i + 1) % len).unwrap_or(0)),
        "ArrowUp" => Some(
            current
                .map(|i| if i == 0 { len - 1 } else { i - 1 })
                .unwrap_or(len - 1),
        ),
        "Home" => Some(0),
        "End" => Some(len - 1),
        _ => None,
    }
}

fn collect_menu_items(menu: &web_sys::Element) -> Vec<web_sys::HtmlElement> {
    let Ok(list) = menu.query_selector_all(
        "[role='menuitem']:not([disabled]), [role='menuitemradio']:not([disabled])",
    ) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(list.length() as usize);
    for idx in 0..list.length() {
        if let Some(el) = list
            .item(idx)
            .and_then(|n| n.dyn_into::<web_sys::HtmlElement>().ok())
        {
            // Some entries only show on phones; a hidden one cannot take the focus.
            if el.offset_width() > 0 {
                out.push(el);
            }
        }
    }
    out
}

/// Moves keyboard focus into the first enabled `[role="menuitem"]` inside `menu`.
pub(crate) fn focus_first_menu_item(menu: &web_sys::Element) {
    if let Some(first) = collect_menu_items(menu).into_iter().next() {
        let _ = first.focus();
    }
}

/// Handles `Escape`, `Tab`, `ArrowDown`, `ArrowUp`, `Home`, and `End` inside a Music menu.
pub(crate) fn handle_menu_keydown(
    ev: &web_sys::KeyboardEvent,
    menu: &web_sys::Element,
    on_escape: impl FnOnce(),
    on_tab: impl FnOnce(),
) {
    let key = ev.key();
    if key == "Escape" {
        ev.prevent_default();
        ev.stop_propagation();
        on_escape();
        return;
    }
    if key == "Tab" {
        on_tab();
        return;
    }
    let items = collect_menu_items(menu);
    let active = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element());
    let cur_idx = active.as_ref().and_then(|act| {
        items.iter().position(|it| {
            let elem: &web_sys::Element = it.as_ref();
            elem == act
        })
    });
    if let Some(next_idx) = next_menu_item_index(cur_idx, items.len(), &key) {
        ev.prevent_default();
        ev.stop_propagation();
        if let Some(target) = items.get(next_idx) {
            let _ = target.focus();
        }
    }
}

/// Title and Close button above a menu; visible only when it opens as a phone sheet.
#[component]
pub(crate) fn MenuSheetHead(
    #[prop(into)] title: String,
    #[prop(optional, into)] subtitle: String,
    on_close: Callback<()>,
) -> impl IntoView {
    view! {
        <div class="mu-track-menu-sheet-head">
            <div class="mu-track-menu-sheet-head-row">
                <div class="mu-track-menu-sheet-copy">
                    <span class="mu-track-menu-sheet-title">{title}</span>
                    {(!subtitle.is_empty()).then(|| view! {
                        <span class="mu-track-menu-sheet-artist">{subtitle}</span>
                    })}
                </div>
                <button
                    type="button"
                    class="af-v2-icon-btn mu-track-menu-sheet-close"
                    data-variant="ghost"
                    aria-label="Close menu"
                    on:click=move |ev| {
                        ev.stop_propagation();
                        on_close.run(());
                    }
                >
                    <Icon name=IconName::X class="af-icon--sm" />
                </button>
            </div>
        </div>
    }
}

/// Shared portal overlay for all three Music menus (`TrackMenu`, `BrowseEntityMenu`, and
/// `HeaderOverflowMenu`). Mount only while the menu is open (`<Show when=...>`) so:
/// - the menu portals to `document.body`, escaping card/header stacking contexts to sit cleanly
///   above `.mu-mini-player` and `.af-mobile-nav`,
/// - keyboard focus enters the first enabled item, arrow/Home/End keys navigate, Escape closes
///   and restores focus to `trigger_ref`,
/// - activating any `[role="menuitem"]` synchronously returns focus to `trigger_ref` in capture
///   phase so any modal sheet opened from the menu restores focus back to the `"…"` trigger,
/// - on phone viewports one synthetic history entry is pushed so browser Back closes the sheet
///   without leaving the page, and popped cleanly on manual close with zero dead steps.
#[component]
pub(crate) fn MenuSheetPortal(
    placement: Signal<MenuPlacement>,
    trigger_ref: NodeRef<leptos::html::Button>,
    #[prop(into)] title: String,
    #[prop(optional, into)] subtitle: String,
    #[prop(into)] aria_label: String,
    #[prop(optional, into)] menu_class: String,
    on_close: Callback<()>,
    children: ChildrenFn,
) -> impl IntoView {
    let menu_ref = NodeRef::<leptos::html::Div>::new();
    let refined_placement = RwSignal::new(None::<MenuPlacement>);
    let effective_placement =
        Memo::new(move |_| refined_placement.get().unwrap_or_else(|| placement.get()));
    let title_sv = StoredValue::new(title);
    let subtitle_sv = StoredValue::new(subtitle);
    let aria_sv = StoredValue::new(aria_label);
    let full_menu_class = if menu_class.is_empty() {
        "mh-popover mu-track-menu".to_string()
    } else {
        format!("mh-popover mu-track-menu {menu_class}")
    };
    let menu_class_sv = StoredValue::new(full_menu_class);
    let children_sv = StoredValue::new(children);
    // Holding a song opens the menu under the finger. Letting go must not count as a tap on the
    // backdrop or on a menu item, so clicks only count once a press has started in here.
    let pressed_here = StoredValue::new(false);

    let restore_trigger_focus = move || {
        if let Some(btn) = trigger_ref.try_get_untracked().flatten() {
            let _ = btn.focus();
        }
    };
    let close_and_focus_trigger = move || {
        on_close.run(());
        restore_trigger_focus();
    };

    // Measure actual menu height to avoid unnecessary scrolling, move focus to the first enabled
    // menuitem.
    spawn_local(async move {
        TimeoutFuture::new(0).await;
        if let Some(menu) = menu_ref.try_get_untracked().flatten() {
            let menu_el: &web_sys::Element = menu.as_ref();
            if !is_menu_sheet_viewport() {
                if let Some(btn) = trigger_ref.try_get_untracked().flatten() {
                    let measured = f64::from(menu_el.scroll_height()) + 4.0;
                    let _ =
                        refined_placement.try_set(Some(menu_placement_for_height(&btn, measured)));
                }
            }
            focus_first_menu_item(menu_el);
        }
    });

    // Capture-phase click listener on the menu element returns focus to the still-mounted
    // trigger button before any menuitem click handler runs, so sheets opened from the menu
    // record the trigger button as their opener and return focus there when closed.
    let capture_click = StoredValue::new_local(None::<EventListener>);
    Effect::new(move |_| {
        if let Some(menu) = menu_ref.get() {
            let target: &web_sys::EventTarget = menu.as_ref();
            let listener = EventListener::new_with_options(
                target,
                "click",
                EventListenerOptions::run_in_capture_phase(),
                move |ev| {
                    if event_within(ev, "[role='menuitem'], [role='menuitemradio']") {
                        restore_trigger_focus();
                    }
                },
            );
            capture_click.set_value(Some(listener));
        } else {
            capture_click.set_value(None);
        }
    });

    // The bottom sheet registers on the shared Music sheet back-stack so browser Back closes
    // the sheet without leaving the page.
    let sheet_history_id = StoredValue::new(None::<u64>);
    if is_menu_sheet_viewport() {
        if let Some(id) = open_music_sheet_history(move |_| on_close.run(())) {
            let _ = sheet_history_id.try_set_value(Some(id));
        }
    }

    let outside_handle = window_event_listener(leptos::ev::pointerdown, move |ev| {
        if !event_within(&ev, "[data-mu-track-menu]") {
            on_close.run(());
        }
    });
    let esc_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() == "Escape" {
            ev.prevent_default();
            ev.stop_propagation();
            close_and_focus_trigger();
        }
    });

    let resize_scroll_listeners = StoredValue::new_local(Vec::<EventListener>::new());
    if let Some(win) = web_sys::window() {
        let mut listeners = Vec::with_capacity(2);
        // The sheet stands on its own; only the menu beside a button closes with the page.
        listeners.push(EventListener::new(&win, "resize", move |_| {
            if !is_menu_sheet_viewport() {
                on_close.run(());
            }
        }));
        if let Some(doc) = win.document().filter(|_| !is_menu_sheet_viewport()) {
            // Scroll events arrive a frame late, so one from before the menu opened can still come.
            // Only a scroll that moved the button away from the menu closes it.
            let button_spot = move || {
                trigger_ref.try_get_untracked().flatten().map(|btn| {
                    let rect = btn.get_bounding_client_rect();
                    (rect.left(), rect.top())
                })
            };
            let opened_at = button_spot();
            listeners.push(EventListener::new_with_options(
                &doc,
                "scroll",
                EventListenerOptions::run_in_capture_phase(),
                move |ev| {
                    let stayed = opened_at.zip(button_spot()).is_some_and(|(then, now)| {
                        (then.0 - now.0).abs() < 1.0 && (then.1 - now.1).abs() < 1.0
                    });
                    if !stayed && !event_within(ev, ".mu-track-menu") {
                        on_close.run(());
                    }
                },
            ));
        }
        resize_scroll_listeners.set_value(listeners);
    }

    on_cleanup(move || {
        capture_click.set_value(None);
        outside_handle.remove();
        esc_handle.remove();
        resize_scroll_listeners.set_value(Vec::new());
        if let Some(id) = sheet_history_id.try_get_value().flatten() {
            let _ = sheet_history_id.try_set_value(None);
            close_music_sheet_history(id);
        }
    });

    view! {
        <Portal>
            <div
                class="mu-menu-portal"
                data-mu-track-menu="1"
                on:pointerdown:capture=move |_| pressed_here.set_value(true)
                on:click:capture=move |ev: web_sys::MouseEvent| {
                    // `detail` is 0 for clicks made with the keyboard.
                    if ev.detail() != 0 && !pressed_here.get_value() {
                        ev.prevent_default();
                        ev.stop_propagation();
                        ev.stop_immediate_propagation();
                    }
                }
                style:--mu-menu-top=move || effective_placement.get().css_top()
                style:--mu-menu-bottom=move || effective_placement.get().css_bottom()
                style:--mu-menu-right=move || effective_placement.get().css_right()
                style:--mu-menu-max=move || effective_placement.get().css_max_height()
            >
                <div
                    class="mu-track-menu-backdrop"
                    aria-hidden="true"
                    on:click=move |ev| {
                        ev.stop_propagation();
                        close_and_focus_trigger();
                    }
                ></div>
                <div
                    node_ref=menu_ref
                    tabindex="-1"
                    class=menu_class_sv.get_value()
                    role="menu"
                    aria-label=aria_sv.get_value()
                    on:keydown=move |ev: web_sys::KeyboardEvent| {
                        if let Some(menu) = menu_ref.get_untracked() {
                            handle_menu_keydown(
                                &ev,
                                menu.as_ref(),
                                close_and_focus_trigger,
                                move || on_close.run(()),
                            );
                        }
                    }
                >
                    <MenuSheetHead
                        title=title_sv.get_value()
                        subtitle=subtitle_sv.get_value()
                        on_close=Callback::new(move |()| close_and_focus_trigger())
                    />
                    {children_sv.with_value(|c| c())}
                </div>
            </div>
        </Portal>
    }
}

/// Apple-Music-style track action menu popover (and phone bottom sheet) wired to
/// `MusicUiContext`, `AppContext`, and API.
#[component]
pub fn TrackMenu(
    track: MusicTrack,
    #[prop(optional, into)] menu_key: String,
    #[prop(optional)] on_add_to_playlist: Option<Callback<MusicTrack>>,
    #[prop(optional)] on_get_info: Option<Callback<MusicTrack>>,
    #[prop(optional)] on_replace: Option<Callback<MusicTrack>>,
    #[prop(optional)] on_state_change: Option<Callback<MusicTrack>>,
    /// Last item of the menu for pages that can take the row away: its words and what it does.
    #[prop(optional)]
    on_remove: Option<(&'static str, Callback<()>)>,
) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();
    let key = if menu_key.is_empty() {
        track.track_ref.clone()
    } else {
        menu_key
    };
    let is_open = {
        let key_cmp = key.clone();
        Memo::new(move |_| {
            music.is_some_and(|m| {
                m.open_track_menu
                    .with(|cur| cur.as_deref() == Some(key_cmp.as_str()))
            })
        })
    };

    let in_library = RwSignal::new(track.state.in_library);
    let favorite = RwSignal::new(track.state.favorite);
    let hidden = RwSignal::new(track.state.hidden);
    let busy = RwSignal::new(false);
    let placement = RwSignal::new(MenuPlacement::default());
    let trigger_ref = NodeRef::<leptos::html::Button>::new();

    let tube_allowed = Memo::new(move |_| {
        app.session
            .with(|s| s.as_ref().is_some_and(|sess| sess.tube.allowed))
    });

    let close_menu = move || {
        if let Some(m) = music {
            let _ = m.open_track_menu.try_set(None);
        }
    };

    // Place the menu against the viewport on wider screens when opened.
    Effect::new(move |prev: Option<bool>| {
        let open = is_open.get();
        if open && prev != Some(true) {
            if let Some(btn) = trigger_ref.get_untracked() {
                placement.set(menu_placement(&btn));
            }
        }
        open
    });

    let key_toggle = key.clone();
    let key_keydown = key.clone();
    let title_for_aria = track.title.clone();
    let track_for_menu = StoredValue::new(track);

    view! {
        <div
            class="mu-menu-wrap"
            data-mu-track-menu="1"
        >
            <button
                node_ref=trigger_ref
                type="button"
                class="af-v2-icon-btn mu-row-menu-btn"
                data-variant="ghost"
                aria-haspopup="menu"
                aria-expanded=move || is_open.get().to_string()
                aria-label=format!("More actions for {title_for_aria}")
                on:click=move |ev| {
                    ev.stop_propagation();
                    if let Some(m) = music {
                        let k = key_toggle.clone();
                        m.open_track_menu.update(|cur| {
                            if cur.as_deref() == Some(k.as_str()) {
                                *cur = None;
                            } else {
                                *cur = Some(k);
                            }
                        });
                    }
                }
                on:keydown=move |ev: web_sys::KeyboardEvent| {
                    if matches!(ev.key().as_str(), "ArrowDown" | "ArrowUp")
                        && !is_open.get_untracked()
                    {
                        ev.prevent_default();
                        ev.stop_propagation();
                        if let Some(m) = music {
                            m.open_track_menu.set(Some(key_keydown.clone()));
                        }
                    }
                }
            >
                <Icon name=IconName::MoreHorizontal class="af-icon--sm" />
            </button>

            <Show when=move || is_open.get()>
                {move || {
                    let t0 = track_for_menu.get_value();
                    let sheet_title = t0.title.clone();
                    let sheet_artist = t0.artist_display();
                    view! {
                        <MenuSheetPortal
                            placement=placement.into()
                            trigger_ref=trigger_ref
                            title=sheet_title
                            subtitle=sheet_artist
                            aria_label="Track actions"
                            on_close=Callback::new(move |()| close_menu())
                        >
                            {move || {
                                let t = track_for_menu.get_value();
                                let cur_path = app.path.get();
                                let album_id = t
                                    .album
                                    .as_ref()
                                    .and_then(|a| a.id.clone())
                                    .filter(|aid| !is_on_album_page(&cur_path, aid));
                                let primary_artist_id = t
                                    .artists
                                    .first()
                                    .and_then(|a| a.id.clone())
                                    .filter(|art_id| !is_on_artist_page(&cur_path, art_id));
                                let mv_id = t.music_video_id.clone();
                                let unavailable = t.state.unavailable;

                                let t_next = t.clone();
                                let t_last = t.clone();
                                let t_lib = t.clone();
                                let t_fav = t.clone();
                                let t_pl = t.clone();
                                let t_station = t.clone();
                                let t_credits = t.clone();
                                let t_share = t.clone();
                                let t_hide = t.clone();
                                let t_info = t.clone();
                                let t_replace = t.clone();

                                view! {
                                    <>
                            {(!unavailable).then(|| view! {
                                <button
                                    type="button"
                                    class="mh-menu-item"
                                    role="menuitem"
                                    on:click=move |ev| {
                                        ev.stop_propagation();
                                        close_menu();
                                        if let Some(m) = music {
                                            m.play_next(vec![t_next.clone()]);
                                        }
                                    }
                                >
                                    <Icon name=IconName::ListStart class="af-icon--sm" />
                                    <span>"Play Next"</span>
                                </button>

                                <button
                                    type="button"
                                    class="mh-menu-item"
                                    role="menuitem"
                                    on:click=move |ev| {
                                        ev.stop_propagation();
                                        close_menu();
                                        if let Some(m) = music {
                                            m.play_last(vec![t_last.clone()]);
                                        }
                                    }
                                >
                                    <Icon name=IconName::ListEnd class="af-icon--sm" />
                                    <span>"Play Last"</span>
                                </button>

                                <div class="mh-menu-divider" role="separator"></div>
                            })}

                            <button
                                type="button"
                                class="mh-menu-item"
                                role="menuitem"
                                disabled=move || busy.get()
                                on:click=move |ev| {
                                    ev.stop_propagation();
                                    close_menu();
                                    let removing = in_library.get_untracked();
                                    let mut updated = t_lib.clone();
                                    let url = format!(
                                        "/api/hub/music/library/tracks/{}",
                                        encode_uri_component(&updated.track_ref)
                                    );
                                    busy.set(true);
                                    spawn_local(async move {
                                        let res = if removing {
                                            api_delete::<serde_json::Value>(&url).await
                                        } else {
                                            api_put::<serde_json::Value, serde_json::Value>(
                                                &url,
                                                &serde_json::json!({}),
                                            )
                                            .await
                                        };
                                        let _ = busy.try_set(false);
                                        match res {
                                            Ok(_) => {
                                                let _ = in_library.try_set(!removing);
                                                updated.state.in_library = !removing;
                                                if let Some(cb) = on_state_change {
                                                    let _ = cb.try_run(updated);
                                                }
                                                app.show_toast(
                                                    "ok",
                                                    if removing {
                                                        "Removed from Library."
                                                    } else {
                                                        "Added to Library."
                                                    },
                                                );
                                            }
                                            Err(err) => app.show_toast("bad", &err.message),
                                        }
                                    });
                                }
                            >
                                {move || if in_library.get() {
                                    view! { <Icon name=IconName::Trash2 class="af-icon--sm" /> }.into_any()
                                } else {
                                    view! { <Icon name=IconName::Plus class="af-icon--sm" /> }.into_any()
                                }}
                                <span>
                                    {move || if in_library.get() { "Remove from Library" } else { "Add to Library" }}
                                </span>
                            </button>

                            <button
                                type="button"
                                class="mh-menu-item"
                                role="menuitem"
                                disabled=move || busy.get()
                                on:click=move |ev| {
                                    ev.stop_propagation();
                                    close_menu();
                                    let next_fav = !favorite.get_untracked();
                                    let mut updated = t_fav.clone();
                                    let url = format!(
                                        "/api/hub/music/tracks/{}/favorite",
                                        encode_uri_component(&updated.track_ref)
                                    );
                                    busy.set(true);
                                    spawn_local(async move {
                                        let res = api_put::<MusicTrackFavoriteRequest, serde_json::Value>(
                                            &url,
                                            &MusicTrackFavoriteRequest { favorite: next_fav },
                                        )
                                        .await;
                                        let _ = busy.try_set(false);
                                        match res {
                                            Ok(_) => {
                                                let _ = favorite.try_set(next_fav);
                                                updated.state.favorite = next_fav;
                                                if let Some(cb) = on_state_change {
                                                    let _ = cb.try_run(updated);
                                                }
                                                app.show_toast(
                                                    "ok",
                                                    if next_fav { "Added to Favorites." } else { "Removed from Favorites." },
                                                );
                                            }
                                            Err(err) => app.show_toast("bad", &err.message),
                                        }
                                    });
                                }
                            >
                                {move || {
                                    let name = if favorite.get() { IconName::HeartOff } else { IconName::Heart };
                                    view! { <Icon name=name class="af-icon--sm" /> }
                                }}
                                <span>
                                    {move || if favorite.get() { "Undo Favorite" } else { "Favorite" }}
                                </span>
                            </button>

                            <button
                                type="button"
                                class="mh-menu-item"
                                role="menuitem"
                                on:click=move |ev| {
                                    ev.stop_propagation();
                                    close_menu();
                                    if let Some(cb) = on_add_to_playlist {
                                        cb.run(t_pl.clone());
                                    } else if let Some(m) = music {
                                        m.open_add_to_playlist(vec![t_pl.clone()]);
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
                                on:click=move |ev| {
                                    ev.stop_propagation();
                                    close_menu();
                                    if let Some(m) = music {
                                        m.start_station(MusicStationSeed::Track(
                                            t_station.track_ref.clone(),
                                        ));
                                    }
                                }
                            >
                                <Icon name=IconName::Radio class="af-icon--sm" />
                                <span>"Start Station"</span>
                            </button>

                            <div class="mh-menu-divider" role="separator"></div>

                            {album_id.map(|aid| {
                                view! {
                                    <button
                                        type="button"
                                        class="mh-menu-item"
                                        role="menuitem"
                                        on:click=move |ev| {
                                            ev.stop_propagation();
                                            close_menu();
                                            navigate_from_menu(
                                                &app,
                                                &format!(
                                                    "/music/album/{}",
                                                    encode_uri_component(&aid)
                                                ),
                                            );
                                        }
                                    >
                                        <Icon name=IconName::Disc3 class="af-icon--sm" />
                                        <span>"Go to Album"</span>
                                    </button>
                                }
                            })}

                            {primary_artist_id.map(|art_id| {
                                view! {
                                    <button
                                        type="button"
                                        class="mh-menu-item"
                                        role="menuitem"
                                        on:click=move |ev| {
                                            ev.stop_propagation();
                                            close_menu();
                                            navigate_from_menu(
                                                &app,
                                                &format!(
                                                    "/music/artist/{}",
                                                    encode_uri_component(&art_id)
                                                ),
                                            );
                                        }
                                    >
                                        <Icon name=IconName::Mic2 class="af-icon--sm" />
                                        <span>"Go to Artist"</span>
                                    </button>
                                }
                            })}

                            <button
                                type="button"
                                class="mh-menu-item"
                                role="menuitem"
                                on:click=move |ev| {
                                    ev.stop_propagation();
                                    close_menu();
                                    if let Some(m) = music {
                                        m.credits_track.set(Some(t_credits.clone()));
                                    }
                                }
                            >
                                <Icon name=IconName::Users class="af-icon--sm" />
                                <span>"View Credits"</span>
                            </button>

                            {move || {
                                (tube_allowed.get()).then(|| {
                                    mv_id.clone().map(|vid| {
                                        view! {
                                            <button
                                                type="button"
                                                class="mh-menu-item"
                                                role="menuitem"
                                                on:click=move |ev| {
                                                    ev.stop_propagation();
                                                    close_menu();
                                                    navigate_from_menu(
                                                        &app,
                                                        &format!(
                                                            "/watch?v={}",
                                                            encode_uri_component(&vid)
                                                        ),
                                                    );
                                                }
                                            >
                                                <Icon name=IconName::Video class="af-icon--sm" />
                                                <span>"Switch to Music Video"</span>
                                            </button>
                                        }
                                    })
                                })
                            }}

                            <button
                                type="button"
                                class="mh-menu-item"
                                role="menuitem"
                                on:click=move |ev| {
                                    ev.stop_propagation();
                                    close_menu();
                                    let media_ref = MediaRef {
                                        item_id: music_chat_media_id("track", &t_share.track_ref),
                                        title: t_share.title.clone(),
                                        kind: MediaKind::Music,
                                        subtitle: Some(t_share.artist_display()),
                                        year: t_share.year.map(u32::from),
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
                                role="menuitem"
                                disabled=move || busy.get()
                                on:click=move |ev| {
                                    ev.stop_propagation();
                                    close_menu();
                                    let next_hidden = !hidden.get_untracked();
                                    let mut updated = t_hide.clone();
                                    let url = format!(
                                        "/api/hub/music/tracks/{}/hidden",
                                        encode_uri_component(&updated.track_ref)
                                    );
                                    busy.set(true);
                                    spawn_local(async move {
                                        let res = api_put::<MusicTrackHiddenRequest, serde_json::Value>(
                                            &url,
                                            &MusicTrackHiddenRequest { hidden: next_hidden },
                                        )
                                        .await;
                                        let _ = busy.try_set(false);
                                        match res {
                                            Ok(_) => {
                                                let _ = hidden.try_set(next_hidden);
                                                updated.state.hidden = next_hidden;
                                                if let Some(cb) = on_state_change {
                                                    let _ = cb.try_run(updated);
                                                }
                                                app.show_toast(
                                                    "ok",
                                                    if next_hidden { "Song hidden." } else { "Song shown again." },
                                                );
                                            }
                                            Err(err) => app.show_toast("bad", &err.message),
                                        }
                                    });
                                }
                            >
                                <Icon name=IconName::ThumbsDown class="af-icon--sm" />
                                <span>
                                    {move || if hidden.get() { "Show Song Again" } else { "Suggest Less" }}
                                </span>
                            </button>

                            <button
                                type="button"
                                class="mh-menu-item"
                                role="menuitem"
                                on:click=move |ev| {
                                    ev.stop_propagation();
                                    close_menu();
                                    if let Some(cb) = on_get_info {
                                        cb.run(t_info.clone());
                                    } else {
                                        navigate_from_menu(
                                            &app,
                                            &format!(
                                                "/music/track/{}",
                                                encode_uri_component(&t_info.track_ref)
                                            ),
                                        );
                                    }
                                }
                            >
                                <Icon name=IconName::Info class="af-icon--sm" />
                                <span>"Get Info"</span>
                            </button>

                            {on_remove.map(|(label, remove)| view! {
                                <button
                                    type="button"
                                    class="mh-menu-item"
                                    role="menuitem"
                                    data-tone="bad"
                                    on:click=move |ev| {
                                        ev.stop_propagation();
                                        close_menu();
                                        remove.run(());
                                    }
                                >
                                    <Icon name=IconName::Trash2 class="af-icon--sm" />
                                    <span>{label}</span>
                                </button>
                            })}

                            {unavailable.then(|| view! {
                                <button
                                    type="button"
                                    class="mh-menu-item"
                                    role="menuitem"
                                    on:click=move |ev| {
                                        ev.stop_propagation();
                                        close_menu();
                                        if let Some(cb) = on_replace {
                                            cb.run(t_replace.clone());
                                        } else {
                                            let q = format!("{} {}", t_replace.title, t_replace.artist_display());
                                            navigate_from_menu(
                                                &app,
                                                &format!("/music/search?q={}", encode_uri_component(&q)),
                                            );
                                        }
                                    }
                                >
                                    <Icon name=IconName::Search class="af-icon--sm" />
                                    <span>"Find Replacement"</span>
                                </button>
                            })}
                                    </>
                                }
                            }}
                        </MenuSheetPortal>
                    }
                }}
            </Show>
        </div>
    }
}

/// Whether tapping a song row pauses/resumes the current song instead of starting the row's list.
///
/// A song left paused by another list (yesterday's queue, a search) starts the list the user is
/// looking at, so the songs after it are the ones on screen. In a Listen Together room the row
/// only ever pauses or resumes: starting a list would ask to leave the room.
pub(crate) fn row_click_toggles(
    is_current: bool,
    playing: bool,
    same_list: bool,
    in_party: bool,
) -> bool {
    is_current && (playing || same_list || in_party)
}

/// The album's name in a song row, as a link when its page is known.
fn track_album_name(
    app: AppContext,
    album: MusicAlbumRef,
    link_class: &'static str,
    text_class: &'static str,
) -> AnyView {
    let Some(id) = album.id else {
        return view! { <span class=text_class>{album.name}</span> }.into_any();
    };
    let href = format!("/music/album/{}", encode_uri_component(&id));
    let follow = go(app, href.clone());
    view! {
        <a
            class=link_class
            href=href
            on:click=move |ev| {
                ev.stop_propagation();
                follow(ev);
            }
        >
            {album.name}
        </a>
    }
    .into_any()
}

/// Song row with fixed columns: artwork or number, title and artist, album, heart, time, `TrackMenu`.
/// The song that plays shows the bars in place of its number or on its artwork.
#[component]
pub fn TrackRow(
    track: MusicTrack,
    #[prop(optional)] index: Option<u32>,
    #[prop(default = true)] show_art: bool,
    #[prop(default = true)] show_album: bool,
    #[prop(default = true)] show_artist: bool,
    /// The album in place of the artist, where the artist is known from the page.
    #[prop(optional)]
    album_line: bool,
    /// Off for what others played: the row then does not look as if they listened right now.
    #[prop(default = true)]
    mark_current: bool,
    /// Numbers in place of the song's length, such as its plays: the main one, then one that only
    /// wide rows show.
    #[prop(optional)]
    stat: Option<(String, String)>,
    #[prop(optional)] show_in_library_mark: bool,
    #[prop(optional)] show_radio_btn: bool,
    /// The whole list. Rows of one list share it: a copy per row takes hundreds of megabytes.
    #[prop(optional, into)]
    queue_tracks: Option<Arc<Vec<MusicTrack>>>,
    #[prop(default = 0)] queue_index: usize,
    #[prop(default = "track".to_string(), into)] queue_source: String,
    #[prop(optional, into)] menu_key: String,
    #[prop(optional)] on_add_to_playlist: Option<Callback<MusicTrack>>,
    #[prop(optional)] on_get_info: Option<Callback<MusicTrack>>,
    #[prop(optional)] on_replace: Option<Callback<MusicTrack>>,
    #[prop(optional)] on_state_change: Option<Callback<MusicTrack>>,
) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();
    let track_ref = track.track_ref.clone();
    let unavailable = track.state.unavailable;
    let render_artists = show_artist || unavailable;
    let second_line_album = track.album.clone().filter(|_| album_line);
    let favorite_sig = RwSignal::new(track.state.favorite);
    let in_library_sig = RwSignal::new(track.state.in_library);

    let is_current = {
        let tref = track_ref.clone();
        Memo::new(move |_| {
            music.is_some_and(|m| {
                m.queue.with(|q| {
                    q.current
                        .and_then(|c| q.items.get(c as usize))
                        .is_some_and(|e| e.track.track_ref == tref)
                })
            })
        })
    };

    let is_marked = Memo::new(move |_| mark_current && is_current.get());
    let is_playing_here =
        Memo::new(move |_| is_current.get() && music.is_some_and(|m| m.playing.get()));

    let tracks_to_play = queue_tracks.unwrap_or_else(|| Arc::new(vec![track.clone()]));
    let play_source = StoredValue::new(queue_source);
    let play_list = StoredValue::new(tracks_to_play);
    // This row paused the song, so its next tap resumes even if the song came from another list.
    let paused_here = StoredValue::new(false);
    let play_click = move || {
        if unavailable {
            app.show_toast("warn", "This song is currently unavailable.");
            return;
        }
        if let Some(m) = music {
            // Counts a song that is still loading, so a second tap pauses it.
            let playing = m.is_effectively_playing();
            let same_list = m.queue.with_untracked(|q| {
                q.current
                    .and_then(|c| q.items.get(c as usize))
                    .is_some_and(|e| e.source == play_source.get_value())
            });
            if row_click_toggles(
                is_current.get_untracked(),
                playing,
                same_list || paused_here.get_value(),
                m.in_party(),
            ) {
                paused_here.set_value(playing);
                m.toggle();
            } else {
                paused_here.set_value(false);
                m.play_now(
                    play_list.with_value(|list| list.to_vec()),
                    queue_index,
                    play_source.get_value(),
                );
            }
        }
    };

    let track_for_fav = track.clone();
    let on_toggle_fav = Callback::new(move |next_fav: bool| {
        let mut updated = track_for_fav.clone();
        let url = format!(
            "/api/hub/music/tracks/{}/favorite",
            encode_uri_component(&updated.track_ref)
        );
        spawn_local(async move {
            match api_put::<MusicTrackFavoriteRequest, serde_json::Value>(
                &url,
                &MusicTrackFavoriteRequest { favorite: next_fav },
            )
            .await
            {
                Ok(_) => {
                    let _ = favorite_sig.try_set(next_fav);
                    updated.state.favorite = next_fav;
                    if let Some(cb) = on_state_change {
                        let _ = cb.try_run(updated);
                    }
                }
                Err(err) => app.show_toast("bad", &err.message),
            }
        });
    });

    let title = track.title.clone();
    let explicit = track.explicit;
    let art = track.art.clone();
    let artists = track.artists.clone();
    let album = track.album.clone();
    // Many YouTube Music lists come without song lengths; an empty cell reads better than a dash.
    let duration_label = track
        .duration_ms
        .map(format_duration_ms)
        .unwrap_or_default();
    let fav_label = track.title.clone();
    let radio_ref = track.track_ref.clone();
    let radio_title = track.title.clone();
    let menu_track = track.clone();
    let replace_query = format!("{} {}", track.title, track.artist_display());
    let menu_state_change = Callback::new(move |updated: MusicTrack| {
        let _ = favorite_sig.try_set(updated.state.favorite);
        let _ = in_library_sig.try_set(updated.state.in_library);
        if let Some(cb) = on_state_change {
            let _ = cb.try_run(updated);
        }
    });

    view! {
        <div
            class=move || {
                let mut c = String::from("mu-track-row");
                if is_marked.get() {
                    c.push_str(" mu-track-row--active");
                }
                if unavailable {
                    c.push_str(" mu-track-row--unavailable");
                }
                if !show_album {
                    c.push_str(" mu-track-row--compact");
                }
                if !show_art {
                    c.push_str(" mu-track-row--numbered");
                }
                c
            }
        >
            <button
                type="button"
                class="mu-track-play"
                disabled=unavailable
                aria-label=move || {
                    if is_playing_here.get() {
                        format!("Pause {title}")
                    } else {
                        format!("Play {title}")
                    }
                }
                on:click=move |_| play_click()
            >
                {
                    let bars = move || {
                        is_marked
                            .get()
                            .then(|| view! { <NowPlayingBars playing=is_playing_here /> })
                    };
                    let icon = move || {
                        let name = if is_playing_here.get() { IconName::Pause } else { IconName::Play };
                        view! { <Icon name=name class="af-icon--sm" /> }
                    };
                    if show_art {
                        view! {
                            <span class="mu-track-art-wrap">
                                <MusicArtwork
                                    art=art.clone()
                                    alt=track.title.clone()
                                    size=40
                                    shape=MusicArtworkShape::Square
                                    thumb=true
                                />
                                <span class="mu-track-play-badge" aria-hidden="true">
                                    {bars}
                                    {icon}
                                </span>
                            </span>
                        }.into_any()
                    } else {
                        let num = index.map(|n| n.to_string()).unwrap_or_else(|| "•".to_string());
                        view! {
                            <span class="mu-track-num">
                                {move || (!is_marked.get()).then(|| view! { <span>{num.clone()}</span> })}
                                {bars}
                                {icon}
                            </span>
                        }.into_any()
                    }
                }
            </button>

            <div class="mu-track-main">
                <div class="mu-track-title-line">
                    <button
                        type="button"
                        class="mu-track-title-btn"
                        disabled=unavailable
                        on:click=move |_| play_click()
                    >
                        <span class="mu-track-title">{track.title.clone()}</span>
                    </button>
                    {explicit.then(|| view! { <ExplicitBadge /> })}
                </div>
                {render_artists.then(|| view! {
                    <div class="mu-track-artists">
                        <span class="mu-artist-line">
                        {if let Some(alb) = second_line_album {
                            track_album_name(app, alb, "mu-inline-link", "mu-track-artist-plain")
                        } else if artists.is_empty() {
                            view! { <span class="mu-track-artist-plain">"Unknown Artist"</span> }.into_any()
                        } else {
                            let count = artists.len();
                            artists
                                .into_iter()
                                .enumerate()
                                .map(|(i, artist)| {
                                    let sep = (i + 1 < count).then_some(", ");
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
                        {unavailable.then(|| {
                            let q = replace_query.clone();
                            view! {
                                <span class="mu-track-unavailable">"Unavailable"</span>
                                <button
                                    type="button"
                                    class="mu-inline-link mu-replace-link"
                                    on:click=move |ev| {
                                        ev.stop_propagation();
                                        app.navigate(&format!("/music/search?q={}", encode_uri_component(&q)));
                                    }
                                >
                                    "Find replacement"
                                </button>
                            }
                        })}
                    </div>
                })}
            </div>

            {show_album.then(|| {
                view! {
                    <div class="mu-track-album">
                        {match album {
                            Some(alb) => track_album_name(
                                app,
                                alb,
                                "mu-inline-link mu-track-album-link",
                                "mu-track-album-text",
                            ),
                            None => view! { <span class="mu-track-album-text">""</span> }.into_any(),
                        }}
                    </div>
                }
            })}

            <div class="mu-track-actions">
                {show_in_library_mark.then(|| view! {
                    <span class="mu-track-in-lib-mark">
                        {move || in_library_sig.get().then(|| view! {
                            <span role="img" title="In Library" aria-label="In Library">
                                <Icon name=IconName::Check class="mu-track-in-lib-icon" />
                            </span>
                        })}
                    </span>
                })}
                {(!show_radio_btn).then(|| view! {
                    <>
                        <FavoriteButton
                            favorite=Signal::derive(move || favorite_sig.get())
                            on_toggle=on_toggle_fav
                            label=fav_label.clone()
                            compact=true
                        />
                        {match stat.clone() {
                            Some((main, wide)) => view! {
                                <span class="mu-track-stat">
                                    {main}
                                    <span class="mu-track-stat-wide">{format!(" · {wide}")}</span>
                                </span>
                            }.into_any(),
                            None => view! {
                                <span class="mu-track-duration">{duration_label.clone()}</span>
                            }.into_any(),
                        }}
                    </>
                })}
                {show_radio_btn.then(|| {
                    let rref = radio_ref.clone();
                    let rtitle = radio_title.clone();
                    view! {
                        <button
                            type="button"
                            class="af-v2-icon-btn mu-br-song-radio-btn"
                            data-variant="ghost"
                            title=format!("Start station from {rtitle}")
                            aria-label=format!("Start station from {rtitle}")
                            on:click=move |ev| {
                                ev.stop_propagation();
                                if let Some(m) = music {
                                    m.start_station(MusicStationSeed::Track(rref.clone()));
                                }
                            }
                        >
                            <Icon name=IconName::Radio class="af-icon--sm" />
                        </button>
                    }
                })}
                {TrackMenu(TrackMenuProps {
                    track: menu_track,
                    menu_key,
                    on_add_to_playlist,
                    on_get_info,
                    on_replace,
                    on_state_change: Some(menu_state_change),
                    on_remove: None,
                })}
            </div>
        </div>
    }
}

/// Card title of up to two lines; the "E" stays with the last word.
#[component]
pub fn CardTitle(#[prop(into)] title: String, #[prop(optional)] explicit: bool) -> impl IntoView {
    if !explicit {
        return view! { <span class="mu-card-title">{title}</span> }.into_any();
    }
    let split = title.trim_end().rfind(' ').map_or(0, |i| i + 1);
    view! {
        <span class="mu-card-title">
            {title[..split].to_string()}
            <span class="mu-sec-end">
                {title[split..].trim_end().to_string()}
                "\u{a0}"
                <ExplicitBadge />
            </span>
        </span>
    }
    .into_any()
}

/// Whether the current song is from this album.
pub(crate) fn is_album_current(music: Option<MusicUiContext>, album_id: &str) -> bool {
    let Some(m) = music else {
        return false;
    };
    let src_prefix = format!("album:{album_id}");
    m.queue.with(|q| {
        q.current
            .and_then(|c| q.items.get(c as usize))
            .is_some_and(|e| {
                e.source == src_prefix
                    || e.track.album.as_ref().and_then(|a| a.id.as_deref()) == Some(album_id)
            })
    })
}

/// Bars in a dark disc in the middle of the cover of whatever is playing.
#[component]
pub(crate) fn CardPlayingMark(active: Memo<bool>) -> impl IntoView {
    let music = music_ctx();
    let playing = Memo::new(move |_| active.get() && music.is_some_and(|m| m.playing.get()));
    view! {
        <Show when=move || active.get()>
            <span
                class="mu-card-now"
                role="img"
                aria-label=move || if playing.get() { "Now playing" } else { "Paused" }
            >
                <span
                    class="mu-bars mu-bars--disc"
                    data-playing=move || playing.get().to_string()
                    aria-hidden="true"
                >
                    <span></span>
                    <span></span>
                    <span></span>
                </span>
            </span>
        </Show>
    }
}

/// Album card: the cover with the title and one line below it, the artist or (with `show_year`, on
/// an artist's own page) the year.
#[component]
pub fn AlbumCard(
    album: MusicAlbumSummary,
    #[prop(optional)] in_library_route: bool,
    #[prop(optional)] show_year: bool,
    /// Names a single or EP before the artist, for rows that mix albums and songs. Songs carry
    /// their own word there, so an album needs none.
    #[prop(optional)]
    show_kind: bool,
) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();
    let href = if in_library_route {
        format!("/music/library/album/{}", encode_uri_component(&album.id))
    } else {
        format!("/music/album/{}", encode_uri_component(&album.id))
    };
    let kind = album.kind.label();
    let sub = match album.year {
        Some(year) if show_year && album.kind == MusicAlbumKind::Album => year.to_string(),
        Some(year) if show_year => format!("{kind} · {year}"),
        None if show_year => kind.to_string(),
        Some(year) if album.artists.is_empty() => format!("{kind} · {year}"),
        None if album.artists.is_empty() => kind.to_string(),
        _ => album
            .artists
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>()
            .join(", "),
    };
    let named_kind = matches!(album.kind, MusicAlbumKind::Single | MusicAlbumKind::Ep);
    let sub = if show_kind && named_kind && !album.artists.is_empty() {
        format!("{kind} · {sub}")
    } else {
        sub
    };
    let play_id = album.id.clone();
    let play_title = album.title.clone();
    let active_id = album.id.clone();
    let active = Memo::new(move |_| is_album_current(music, &active_id));

    view! {
        <article
            class="mu-card mu-album-card"
            class=("mu-br-card--active", move || active.get())
        >
            <div class="mu-card-media">
                // The text below is the same link; one Tab stop is enough.
                <a
                    class="mu-card-art-btn"
                    href=href.clone()
                    tabindex="-1"
                    aria-hidden="true"
                    on:click=go(app, href.clone())
                >
                    <MusicArtwork
                        art=album.art.clone()
                        alt=album.title.clone()
                        size=180
                        shape=MusicArtworkShape::Square
                        class="mu-card-art"
                    />
                </a>
                <button
                    type="button"
                    class="af-v2-icon-btn mu-card-play-btn"
                    aria-label=format!("Play {play_title}")
                    on:click=move |ev| {
                        ev.stop_propagation();
                        let Some(m) = music else {
                            return;
                        };
                        let id = play_id.clone();
                        let url = format!("/api/hub/music/albums/{}", encode_uri_component(&id));
                        let ticket = m.unlock_for_upcoming_play();
                        spawn_local(async move {
                            let res = api_get::<MusicAlbumPage>(&url).await;
                            if !m.is_play_wanted(ticket) {
                                return;
                            }
                            match res {
                                Ok(page) => {
                                    m.play_now(page.tracks, 0, format!("album:{id}"));
                                }
                                Err(err) => {
                                    app.show_toast("bad", &err.message);
                                }
                            }
                        });
                    }
                >
                    <Icon name=IconName::Play class="af-icon--sm" />
                </button>
                <CardPlayingMark active=active />
            </div>
            <a class="mu-card-body-btn" href=href.clone() on:click=go(app, href)>
                <CardTitle title=album.title explicit=album.explicit />
                <span class="mu-card-sub">{sub}</span>
            </a>
        </article>
    }
}

/// Artist card: round picture, name, and how many people listen.
#[component]
pub fn ArtistCard(
    artist: MusicArtistSummary,
    #[prop(optional)] in_library_route: bool,
) -> impl IntoView {
    let app = crate::app();
    let href = if in_library_route {
        format!("/music/library/artist/{}", encode_uri_component(&artist.id))
    } else {
        format!("/music/artist/{}", encode_uri_component(&artist.id))
    };
    let subtitle = artist_card_line(artist.subtitle.as_deref());
    view! {
        <a class="mu-card mu-artist-card" href=href.clone() on:click=go(app, href)>
            <MusicArtwork
                art=artist.art.clone()
                alt=artist.name.clone()
                size=180
                shape=MusicArtworkShape::Circle
                class="mu-artist-art"
            />
            <span class="mu-card-title mu-artist-name">{artist.name}</span>
            {subtitle.map(|sub| view! {
                <span class="mu-card-sub mu-artist-sub">{sub}</span>
            })}
        </a>
    }
}

/// Playlist card: cover, title, and who made it or how many songs it has.
#[component]
pub fn PlaylistCard(playlist: MusicPlaylistSummary) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();
    let href = format!("/music/playlist/{}", encode_uri_component(&playlist.id));
    let count = match playlist.track_count {
        1 => "1 song".to_string(),
        n => format!("{n} songs"),
    };
    let sub = match (playlist.source, playlist.owner.as_deref().map(str::trim)) {
        (MusicPlaylistSource::Ytm, Some(owner)) if !owner.is_empty() => owner.to_string(),
        _ if playlist.collaborative => format!("Shared · {count}"),
        _ => count,
    };
    let play_id = playlist.id.clone();
    let play_source = playlist.source;
    let play_title = playlist.title.clone();

    view! {
        <article class="mu-card mu-playlist-card">
            <div class="mu-card-media">
                // The text below is the same link; one Tab stop is enough.
                <a
                    class="mu-card-art-btn"
                    href=href.clone()
                    tabindex="-1"
                    aria-hidden="true"
                    on:click=go(app, href.clone())
                >
                    <MusicArtwork
                        art=playlist.art.clone()
                        tiles=playlist.cover_arts.clone()
                        alt=playlist.title.clone()
                        size=180
                        shape=MusicArtworkShape::Square
                        class="mu-card-art"
                    />
                </a>
                <button
                    type="button"
                    class="af-v2-icon-btn mu-card-play-btn"
                    aria-label=format!("Play {play_title}")
                    on:click=move |ev| {
                        ev.stop_propagation();
                        let id = play_id.clone();
                        let enc = encode_uri_component(&id);
                        let url = match play_source {
                            MusicPlaylistSource::Ytm => {
                                format!("/api/hub/music/playlists/ytm/{enc}")
                            }
                            MusicPlaylistSource::Local => {
                                format!("/api/hub/music/playlists/{enc}?limit=1000")
                            }
                        };
                        let ticket = music.map(|m| m.unlock_for_upcoming_play());
                        spawn_local(async move {
                            let res = api_get::<MusicPlaylistPage>(&url).await;
                            if let (Some(m), Some(t)) = (music, ticket) {
                                if !m.is_play_wanted(t) {
                                    return;
                                }
                            }
                            match res {
                                Ok(page) => {
                                    let tracks: Vec<MusicTrack> =
                                        page.items.into_iter().map(|i| i.track).collect();
                                    if tracks.is_empty() {
                                        app.show_toast("info", "This playlist has no songs yet.");
                                    } else if let Some(m) = music {
                                        m.play_now(tracks, 0, format!("playlist:{id}"));
                                    }
                                }
                                Err(err) => app.show_toast("bad", &err.message),
                            }
                        });
                    }
                >
                    <Icon name=IconName::Play class="af-icon--sm" />
                </button>
            </div>
            <a class="mu-card-body-btn" href=href.clone() on:click=go(app, href)>
                <CardTitle title=playlist.title />
                <span class="mu-card-sub">{sub}</span>
            </a>
        </article>
    }
}

/// Id and name of the station made from everything the person listens to.
pub const PERSONAL_STATION_ID: &str = "personal";

/// Drawn cover: a name and a sign on a flat colour, like the covers of the mixes.
#[component]
pub fn SignCover(
    title: &'static str,
    icon: IconName,
    hue: f64,
    #[prop(optional)] class: &'static str,
) -> impl IntoView {
    view! {
        <span
            class=format!("mu-art mu-art--square mu-art-mix {class}")
            style:--mu-tint=crate::music::tint::tile_color_for_hue(hue)
            aria-hidden="true"
        >
            <span class="mu-art-mix-name">{title}</span>
            <span class="mu-art-mix-mark"><Icon name=icon /></span>
        </span>
    }
}

/// Cover of the personal station, the same on Home, on Radio and on the station's page.
#[component]
pub fn PersonalStationCover(#[prop(optional)] class: &'static str) -> impl IntoView {
    view! { <SignCover title="Your Station" icon=IconName::Radio hue=205.0 class=class /> }
}

/// Radio station card: starts station playback or navigates to station detail.
#[component]
pub fn StationCard(
    station: MusicStation,
    #[prop(optional)] fallback_tiles: Vec<MusicArt>,
) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();
    let st_id = station.id.clone();
    let nav_href = format!("/music/station/{}", encode_uri_component(&station.id));
    let play_title = station.title.clone();
    // The personal station and the emblem show the sign already.
    let marked =
        station.id != PERSONAL_STATION_ID && (station.art.is_some() || !fallback_tiles.is_empty());

    view! {
        <article class="mu-card mu-station-card">
            <div class="mu-card-media">
                <a
                    class="mu-card-art-btn"
                    href=nav_href.clone()
                    aria-label=format!("Open station {}", station.title)
                    on:click=go(app, nav_href)
                >
                    {match station.art.clone() {
                        _ if station.id == PERSONAL_STATION_ID => view! {
                            <PersonalStationCover class="mu-card-art" />
                        }.into_any(),
                        Some(art) => view! {
                            <MusicArtwork
                                art=Some(art)
                                alt=station.title.clone()
                                size=180
                                shape=MusicArtworkShape::Square
                                class="mu-card-art"
                            />
                        }.into_any(),
                        // Use real cover tiles from the page when available; fall back to the emblem.
                        None if !fallback_tiles.is_empty() => view! {
                            <MusicArtwork
                                art=None
                                tiles=fallback_tiles
                                alt=station.title.clone()
                                size=180
                                shape=MusicArtworkShape::Square
                                class="mu-card-art"
                            />
                        }.into_any(),
                        None => view! {
                            <span class="mu-art mu-art--square mu-card-art mu-station-emblem" aria-hidden="true">
                                <Icon name=IconName::Radio class="af-icon--lg" />
                            </span>
                        }.into_any(),
                    }}
                    {marked.then(|| view! {
                        <span class="mu-station-mark" aria-hidden="true">
                            <Icon name=IconName::Radio class="af-icon--sm" />
                        </span>
                    })}
                </a>
                <button
                    type="button"
                    class="af-v2-icon-btn mu-card-play-btn"
                    aria-label=format!("Play {play_title}")
                    on:click=move |ev| {
                        ev.stop_propagation();
                        if let Some(m) = music {
                            m.start_station(MusicStationSeed::Station(st_id.clone()));
                        }
                    }
                >
                    <Icon name=IconName::Play class="af-icon--sm" />
                </button>
            </div>
            <div class="mu-card-body">
                <CardTitle title=station.title />
                {station.subtitle.map(|sub| view! {
                    <span class="mu-card-sub mu-card-sub--two">{sub}</span>
                })}
            </div>
        </article>
    }
}

/// Icon of a mood or genre tile, found by a word in its name. Unknown names get the plain note.
pub fn mood_icon(title: &str) -> IconName {
    const WORDS: [(&[&str], IconName); 18] = [
        (&["lo-fi", "lofi", "study beats"], IconName::Headphones),
        (
            &["chill", "relax", "lounge", "ambient", "coffee"],
            IconName::Coffee,
        ),
        (&["focus", "study", "concentrat"], IconName::Target),
        (&["sleep", "night"], IconName::Moon),
        (&["workout", "gym", "fitness", "sport"], IconName::Dumbbell),
        (&["energ", "power", "motivat"], IconName::Zap),
        (
            &["commute", "road", "drive", "driving", "travel"],
            IconName::Car,
        ),
        (
            &["sad", "rain", "melanchol", "heartbreak"],
            IconName::CloudRain,
        ),
        (&["roman", "love", "heart", "valentine"], IconName::Heart),
        (
            &["feel good", "good mood", "happy", "summer", "sun"],
            IconName::Sun,
        ),
        (&["family", "kids", "children"], IconName::Users),
        (
            &["hip-hop", "hip hop", "rap", "r&b", "soul", "karaoke"],
            IconName::Mic2,
        ),
        (
            &["classical", "jazz", "piano", "soundtrack", "instrumental"],
            IconName::Piano,
        ),
        (
            &[
                "funk", "groove", "afro", "africa", "latin", "reggae", "disco",
            ],
            IconName::Drum,
        ),
        (
            &["electro", "dance", "techno", "house", "edm", "synth"],
            IconName::AudioLines,
        ),
        (
            &[
                "indie",
                "rock",
                "metal",
                "punk",
                "alternative",
                "folk",
                "country",
                "acoustic",
                "americana",
                "blues",
            ],
            IconName::Guitar,
        ),
        (&["party", "pop"], IconName::Star),
        (
            &[
                "world",
                "arab",
                "bollywood",
                "desi",
                "mandopop",
                "europe",
                "asia",
            ],
            IconName::Globe,
        ),
    ];
    let name = title.to_lowercase();
    WORDS
        .iter()
        .find(|(words, _)| words.iter().any(|word| name.contains(word)))
        .map_or(IconName::Music, |(_, icon)| *icon)
}

/// Mood or genre tile in a flat colour. `place` is its position among its neighbours, so that no
/// two tiles side by side look the same.
#[component]
pub fn MoodChip(mood: MusicMood, place: usize) -> impl IntoView {
    let app = crate::app();
    let color = crate::music::tint::tile_color_for_place(place);
    let href = format!("/music/mood/{}", encode_uri_component(mood.token.as_str()));

    view! {
        <a
            class="mu-mood-chip"
            href=href.clone()
            style:--mu-tint=color
            on:click=go(app, href)
        >
            <Icon name=mood_icon(&mood.title) class="af-icon--lg" />
            <span class="mu-mood-title">{normalize_music_heading(&mood.title)}</span>
        </a>
    }
}

/// Top-level Music section navigation strip shared across all `/music/*` sub-routes.
#[component]
pub fn MusicSubNav(#[prop(into)] active: Signal<&'static str>) -> impl IntoView {
    let app = crate::app();
    let nav_ref = NodeRef::<leptos::html::Nav>::new();
    let tabs: [(&'static str, &'static str, &'static str, IconName); 5] = [
        ("home", "Listen Now", "/music", IconName::CirclePlay),
        ("new", "New", "/music/new", IconName::Sparkles),
        ("radio", "Radio", "/music/radio", IconName::Radio),
        (
            "library",
            "Library",
            "/music/library",
            IconName::SquareLibrary,
        ),
        ("search", "Search", "/music/search", IconName::Search),
    ];

    // Keep the active tab scrolled into view whenever horizontal overflow occurs (e.g. narrow screens).
    Effect::new(move |_| {
        let _cur = active.get();
        let Some(nav_el) = nav_ref.get() else {
            return;
        };
        let nav: &web_sys::Element = nav_el.as_ref();
        if nav.scroll_width() <= nav.client_width() {
            return;
        }
        if let Ok(Some(tab)) = nav.query_selector(".mu-subnav-tab--active") {
            let nav_rect = nav.get_bounding_client_rect();
            let tab_rect = tab.get_bounding_client_rect();
            let cur_scroll = f64::from(nav.scroll_left());
            let pad = 8.0;
            if tab_rect.left() < nav_rect.left() + pad {
                let delta = tab_rect.left() - (nav_rect.left() + pad);
                nav.set_scroll_left((cur_scroll + delta).max(0.0).round() as i32);
            } else if tab_rect.right() > nav_rect.right() - pad {
                let delta = tab_rect.right() - (nav_rect.right() - pad);
                let max_scroll = f64::from((nav.scroll_width() - nav.client_width()).max(0));
                nav.set_scroll_left((cur_scroll + delta).clamp(0.0, max_scroll).round() as i32);
            }
        }
    });

    view! {
        <nav node_ref=nav_ref class="mu-subnav" aria-label="Music sections">
            {tabs
                .into_iter()
                .map(|(key, label, path, icon)| {
                    view! {
                        <a
                            href=path
                            class=move || {
                                if active.get() == key {
                                    "mu-subnav-tab mu-subnav-tab--active"
                                } else {
                                    "mu-subnav-tab"
                                }
                            }
                            aria-current=move || (active.get() == key).then_some("page")
                            on:click=crate::pages::tube_views::go(app, path.to_string())
                        >
                            <Icon name=icon class="af-icon--sm mu-subnav-icon" />
                            <span>{label}</span>
                        </a>
                    }
                })
                .collect_view()}
        </nav>
    }
}

/// Shared Music navigation state provided by `MusicPage` so `<MusicBackLink/>` and tabs stay
/// aligned across every Music sub-page.
#[derive(Clone, Copy)]
pub struct MusicNavContext {
    /// Active parent top-level tab (`"home" | "new" | "radio" | "library" | "search"`).
    pub last_tab: RwSignal<&'static str>,
    /// Visited Music paths in this session; more than one entry means browser Back stays in Music.
    pub history_stack: RwSignal<Vec<String>>,
}

impl MusicNavContext {
    pub fn prev_path(&self) -> Option<String> {
        self.history_stack.with(|stack| {
            if stack.len() >= 2 {
                Some(stack[stack.len() - 2].clone())
            } else {
                None
            }
        })
    }

    pub fn can_go_back(&self) -> bool {
        self.history_stack.with(|stack| stack.len() >= 2)
    }

    pub fn parent_tab(&self) -> (&'static str, &'static str) {
        music_tab_parent(self.last_tab.get())
    }
}

/// Maps a top-level Music tab key to its canonical path and display label.
pub fn music_tab_parent(tab: &str) -> (&'static str, &'static str) {
    match tab {
        "new" => ("/music/new", "New"),
        "radio" => ("/music/radio", "Radio"),
        "library" => ("/music/library", "Library"),
        "search" => ("/music/search", "Search"),
        _ => ("/music", "Listen Now"),
    }
}

/// Short parent label for any `/music/*` path shown in `<MusicBackLink/>`.
pub fn music_path_back_label(path: &str) -> &'static str {
    match parse_music_route(path) {
        MusicRoute::Home | MusicRoute::Mix { .. } => "Listen Now",
        MusicRoute::New => "New",
        MusicRoute::Radio | MusicRoute::Station { .. } => "Radio",
        MusicRoute::Search { .. } => "Search",
        MusicRoute::Charts { .. } => "Charts",
        MusicRoute::Moods | MusicRoute::Mood { .. } => "Moods & Genres",
        MusicRoute::Replay { .. } => "Replay",
        MusicRoute::History => "History",
        MusicRoute::Friends | MusicRoute::Join { .. } => "Friends",
        MusicRoute::Artist { .. } => "Artist",
        MusicRoute::Album { .. } => "Album",
        MusicRoute::Track { .. } => "Song",
        MusicRoute::Library { section } => match section.as_str() {
            "playlists" => "Playlists",
            "albums" => "Albums",
            "artists" => "Artists",
            "songs" => "Songs",
            "genres" => "Genres",
            "compilations" => "Compilations",
            "composers" => "Composers",
            _ => "Library",
        },
        MusicRoute::LibraryArtist { .. } => "Artists",
        MusicRoute::LibraryAlbum { .. } => "Albums",
        MusicRoute::Playlist { id } => {
            if crate::pages::music::playlist::is_local_playlist_id(&id) {
                "Playlists"
            } else {
                "Playlist"
            }
        }
    }
}

fn normalized_pathname(raw: &str) -> &str {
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

/// Computes `(href, label, use_history_back)` for `<MusicBackLink/>`.
pub fn resolve_back_target(
    prev_path: Option<&str>,
    last_tab: &str,
    fallback_href: Option<&str>,
    fallback_label: Option<&str>,
) -> (String, String, bool) {
    // An invite page only leads into the room, so nobody wants to go back to it.
    let prev_path = prev_path
        .map(str::trim)
        .filter(|p| !p.is_empty() && !matches!(parse_music_route(p), MusicRoute::Join { .. }));
    if let Some(prev) = prev_path {
        let label = match (fallback_href, fallback_label) {
            (Some(fb_href), Some(fb_label))
                if !fb_label.trim().is_empty()
                    && normalized_pathname(fb_href) == normalized_pathname(prev) =>
            {
                fb_label.to_string()
            }
            _ => music_path_back_label(prev).to_string(),
        };
        return (prev.to_string(), label, true);
    }

    let (tab_href, tab_label) = music_tab_parent(last_tab);
    let href = fallback_href
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(tab_href)
        .to_string();
    let label = fallback_label
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(tab_label)
        .to_string();
    (href, label, false)
}

/// Shared back link shown above the title or hero of every Music sub-page.
///
/// Uses browser history Back when the previous page was inside Music, otherwise navigates to
/// `fallback_href` (or the active parent tab when omitted). Pass `on_click` for in-page drilldowns
/// such as "See All" views so every back control shares one arrow style.
#[component]
pub fn MusicBackLink(
    #[prop(optional, into)] fallback_href: Option<String>,
    #[prop(optional, into)] label: Option<String>,
    #[prop(optional, into)] class: String,
    #[prop(optional)] on_click: Option<Callback<()>>,
) -> impl IntoView {
    let app = crate::app();
    let nav = use_context::<MusicNavContext>();
    let bar_class = if class.is_empty() {
        "mu-back-bar".to_string()
    } else {
        format!("mu-back-bar {class}")
    };

    if let Some(cb) = on_click {
        let text = label
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Back".to_string());
        return view! {
            <div class=bar_class>
                <button
                    type="button"
                    class="mu-back-link"
                    on:click=move |_| cb.run(())
                >
                    <Icon name=IconName::ArrowLeft class="af-icon--sm" />
                    <span>{text}</span>
                </button>
            </div>
        }
        .into_any();
    }

    let fb_href = StoredValue::new(fallback_href);
    let fb_label = StoredValue::new(label);
    let target = Signal::derive(move || {
        let prev = nav.and_then(|n| n.prev_path());
        let tab = nav.map(|n| n.last_tab.get()).unwrap_or("home");
        fb_href.with_value(|fh| {
            fb_label.with_value(|fl| {
                resolve_back_target(prev.as_deref(), tab, fh.as_deref(), fl.as_deref())
            })
        })
    });

    view! {
        <div class=bar_class>
            <a
                href=move || target.with(|(h, _, _)| h.clone())
                class="mu-back-link"
                on:click=move |ev: web_sys::MouseEvent| {
                    if ev.button() != 0
                        || ev.ctrl_key()
                        || ev.meta_key()
                        || ev.shift_key()
                        || ev.alt_key()
                    {
                        return;
                    }
                    ev.prevent_default();
                    let (href, _, use_history) = target.get_untracked();
                    if use_history {
                        if let Some(history) = web_sys::window().and_then(|w| w.history().ok()) {
                            if history.back().is_ok() {
                                return;
                            }
                        }
                    }
                    app.navigate(&href);
                }
            >
                <Icon name=IconName::ArrowLeft class="af-icon--sm" />
                <span>{move || target.with(|(_, l, _)| l.clone())}</span>
            </a>
        </div>
    }
    .into_any()
}

/// Shared horizontal rail pager state for Home and Browse shelves: tracks overflow and hides
/// scroll arrows whenever every item is already visible.
#[derive(Clone, Copy)]
pub struct RailPager {
    rail_ref: NodeRef<leptos::html::Div>,
    pub has_overflow: RwSignal<bool>,
    pub can_prev: RwSignal<bool>,
    pub can_next: RwSignal<bool>,
    on_scroll_pos: Option<Callback<f64>>,
}

impl RailPager {
    pub fn sync(&self) {
        let Some(el) = self.rail_ref.try_get_untracked().flatten() else {
            return;
        };
        let dom: &web_sys::Element = el.as_ref();
        let left = f64::from(dom.scroll_left());
        let max_left = f64::from(dom.scroll_width() - dom.client_width());
        let overflows = max_left > 4.0;
        let _ = self.has_overflow.try_set(overflows);
        let _ = self.can_prev.try_set(overflows && left > 4.0);
        let _ = self.can_next.try_set(overflows && left < max_left - 4.0);
    }

    pub fn sync_soon(&self) {
        let this = *self;
        spawn_local(async move {
            TimeoutFuture::new(32).await;
            this.sync();
        });
    }

    pub fn page(&self, dir: i32) {
        let Some(el) = self.rail_ref.try_get_untracked().flatten() else {
            return;
        };
        let dom: &web_sys::Element = el.as_ref();
        let step = page_step(dom);
        let cur = f64::from(dom.scroll_left());
        let max_left = f64::from((dom.scroll_width() - dom.client_width()).max(0));
        let target = (cur + step * f64::from(dir)).clamp(0.0, max_left);
        dom.set_scroll_left(target.round() as i32);
        if let Some(cb) = self.on_scroll_pos {
            let _ = cb.try_run(target);
        }
        self.sync();
    }
}

/// How far one press of a shelf arrow scrolls: as many whole columns as are visible.
fn page_step(rail: &web_sys::Element) -> f64 {
    let visible = f64::from(rail.client_width());
    let cards = rail.children();
    let left = |i: u32| cards.item(i).map(|c| c.get_bounding_client_rect().left());
    let column = left(0).and_then(|first| {
        (1..cards.length())
            .filter_map(left)
            .map(|x| x - first)
            .find(|d| *d > 1.0)
    });
    match column {
        Some(column) => (visible / column).floor().max(1.0) * column,
        None => visible,
    }
}

/// Binds live overflow detection (`ResizeObserver` + window resize + initial settle) to a
/// horizontally scrolling shelf rail.
pub fn use_rail_pager(
    rail_ref: NodeRef<leptos::html::Div>,
    on_scroll_pos: Option<Callback<f64>>,
) -> RailPager {
    let pager = RailPager {
        rail_ref,
        has_overflow: RwSignal::new(false),
        can_prev: RwSignal::new(false),
        can_next: RwSignal::new(false),
        on_scroll_pos,
    };

    #[cfg(target_arch = "wasm32")]
    {
        type ResizeGuard = (
            web_sys::ResizeObserver,
            wasm_bindgen::closure::Closure<dyn FnMut(js_sys::Array)>,
        );
        let resize_obs: StoredValue<Option<ResizeGuard>, LocalStorage> =
            StoredValue::new_local(None);
        let win_listener = StoredValue::new_local(None::<EventListener>);

        Effect::new(move |_| {
            let _ = resize_obs.try_update_value(|slot| {
                if let Some((obs, _)) = slot.take() {
                    obs.disconnect();
                }
            });
            let _ = win_listener.try_set_value(None);
            let Some(el) = rail_ref.get() else {
                return;
            };
            let elem: &web_sys::Element = el.as_ref();
            pager.sync();
            let cb = wasm_bindgen::closure::Closure::<dyn FnMut(js_sys::Array)>::new(
                move |_entries: js_sys::Array| {
                    pager.sync();
                },
            );
            if let Ok(obs) = web_sys::ResizeObserver::new(cb.as_ref().unchecked_ref()) {
                obs.observe(elem);
                let _ = resize_obs.try_set_value(Some((obs, cb)));
            }
            if let Some(win) = web_sys::window() {
                let _ = win_listener.try_set_value(Some(EventListener::new(
                    &win,
                    "resize",
                    move |_| {
                        pager.sync();
                    },
                )));
            }
            pager.sync_soon();
        });

        on_cleanup(move || {
            let _ = win_listener.try_set_value(None);
            let _ = resize_obs.try_update_value(|slot| {
                if let Some((obs, _)) = slot.take() {
                    obs.disconnect();
                }
            });
        });
    }

    pager
}

/// Shared `< >` horizontal paging arrow pair for Home and Browse shelves.
/// Automatically hides itself whenever every item in the rail already fits on screen.
#[component]
pub fn ShelfPagerButtons(pager: RailPager, #[prop(into)] label: String) -> impl IntoView {
    let group_aria = StoredValue::new(format!("Page {label}"));
    let prev_aria = StoredValue::new(format!("Scroll {label} left"));
    let next_aria = StoredValue::new(format!("Scroll {label} right"));

    view! {
        <Show when=move || pager.has_overflow.get()>
            <div class="mu-br-pager-group" role="group" aria-label=group_aria.get_value()>
                <button
                    type="button"
                    class="af-v2-icon-btn mh-rail-btn"
                    data-variant="ghost"
                    disabled=move || !pager.can_prev.get()
                    aria-label=prev_aria.get_value()
                    on:click=move |_| pager.page(-1)
                >
                    <Icon name=IconName::ChevronLeft class="af-icon--sm" />
                </button>
                <button
                    type="button"
                    class="af-v2-icon-btn mh-rail-btn"
                    data-variant="ghost"
                    disabled=move || !pager.can_next.get()
                    aria-label=next_aria.get_value()
                    on:click=move |_| pager.page(1)
                >
                    <Icon name=IconName::ChevronRight class="af-icon--sm" />
                </button>
            </div>
        </Show>
    }
}

/// Loading skeleton for song lists.
#[component]
pub fn MusicSkeletonRows(#[prop(default = 6)] count: usize) -> impl IntoView {
    view! {
        <div class="mu-skel-rows" aria-busy="true" aria-label="Loading songs">
            {(0..count)
                .map(|_| view! {
                    <div class="mu-skel-row">
                        <span class="af-v2-skeleton mu-skel-art"></span>
                        <span class="mu-skel-copy">
                            <span class="af-v2-skeleton mu-skel-line mu-skel-line--wide"></span>
                            <span class="af-v2-skeleton mu-skel-line mu-skel-line--short"></span>
                        </span>
                        <span class="af-v2-skeleton mu-skel-dur"></span>
                    </div>
                })
                .collect_view()}
        </div>
    }
}

/// Loading skeleton for album/artist/playlist card grids.
#[component]
pub fn MusicSkeletonGrid(#[prop(default = 6)] count: usize) -> impl IntoView {
    view! {
        <div class="mu-skel-grid" aria-busy="true" aria-label="Loading music">
            {(0..count)
                .map(|_| view! {
                    <div class="mu-skel-card">
                        <span class="af-v2-skeleton mu-skel-square"></span>
                        <span class="af-v2-skeleton mu-skel-line mu-skel-line--wide"></span>
                        <span class="af-v2-skeleton mu-skel-line mu-skel-line--short"></span>
                    </div>
                })
                .collect_view()}
        </div>
    }
}

/// Shared Music empty state wrapping McHub's `<EmptyState/>`.
#[component]
pub fn MusicEmptyState(
    #[prop(default = IconName::Music)] icon: IconName,
    #[prop(into)] title: String,
    #[prop(into)] hint: String,
    #[prop(optional)] children: Option<Children>,
) -> impl IntoView {
    match children {
        Some(c) => view! {
            <EmptyState icon=icon title=title hint=hint>
                {c()}
            </EmptyState>
        }
        .into_any(),
        None => view! {
            <EmptyState icon=icon title=title hint=hint />
        }
        .into_any(),
    }
}

/// Shared Music error banner wrapping McHub's `<Callout tone="bad"/>` with optional Retry action.
#[component]
pub fn MusicErrorState(
    #[prop(into)] message: String,
    #[prop(optional)] on_retry: Option<Callback<()>>,
) -> impl IntoView {
    match on_retry {
        Some(cb) => view! {
            <Callout tone="bad" title="Could not load music" body=message>
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm"
                    on:click=move |_| cb.run(())
                >
                    "Try Again"
                </button>
            </Callout>
        }
        .into_any(),
        None => view! {
            <Callout tone="bad" title="Could not load music" body=message />
        }
        .into_any(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tapping_a_row_starts_its_list_unless_the_song_is_already_going() {
        // Another song is current: always start this list.
        assert!(!row_click_toggles(false, true, true, false));
        assert!(!row_click_toggles(false, false, true, true));
        // The song is playing: the row shows Pause and pauses it, whatever list it came from.
        assert!(row_click_toggles(true, true, false, false));
        // Paused, same list (or paused by this very row): resume in place.
        assert!(row_click_toggles(true, false, true, false));
        // Paused, left over from another list: start the list on screen.
        assert!(!row_click_toggles(true, false, false, false));
        // In a room the row never starts a list for a song that is already current.
        assert!(row_click_toggles(true, false, false, true));
    }

    #[test]
    fn playlist_cover_uses_a_grid_only_for_four_albums() {
        let art = |n: u32| MusicArt {
            url: format!("/art/{n}"),
            thumb_url: Some(format!("/thumb/{n}")),
            tint: None,
        };
        assert!(playlist_cover_tiles(&[]).is_empty());
        assert_eq!(playlist_cover_tiles(&[art(1)]), ["/art/1"]);
        assert_eq!(playlist_cover_tiles(&[art(1), art(2), art(3)]), ["/art/1"]);
        assert_eq!(
            playlist_cover_tiles(&[art(1), art(2), art(3), art(4), art(5)]),
            ["/thumb/1", "/thumb/2", "/thumb/3", "/thumb/4"]
        );
    }

    #[test]
    fn duration_formatters_cover_short_long_and_collections() {
        assert_eq!(format_duration_ms(0), "0:00");
        assert_eq!(format_duration_ms(185_000), "3:05");
        assert_eq!(format_duration_ms(3_661_000), "1:01:01");
        assert_eq!(format_total_duration_ms(45_000), "1 min");
        assert_eq!(format_total_duration_ms(2_520_000), "42 min");
        assert_eq!(format_total_duration_ms(4_680_000), "1 hr 18 min");
        assert_eq!(format_total_duration_ms(7_200_000), "2 hr");
    }

    #[test]
    fn row_menus_open_where_they_fit() {
        let desktop = MenuArea {
            top: 56.0,
            bottom: 828.0,
            window_width: 1440.0,
            window_height: 900.0,
        };
        // Full 12-item song menu fits directly below a top-half button with no 380px cap.
        let p = place_menu_for_height(140.0, 184.0, 1410.0, 480.0, &desktop);
        assert_eq!((p.top, p.bottom), (Some(188.0), None));
        assert!(p.max_height >= 480.0);

        // Near bottom: opens upward directly above the button at full height.
        let p = place_menu_for_height(700.0, 744.0, 1410.0, 480.0, &desktop);
        assert_eq!((p.top, p.bottom), (None, Some(204.0)));
        assert!(p.max_height >= 480.0);
        assert_eq!(p.css_top(), "auto");
        assert_eq!(p.css_bottom(), "204.0px");

        // 1024x768 middle row: neither side alone fits 480px, but the free window height does ->
        // shifts cleanly inside [safe_top, safe_bottom] so every item shows without scrolling.
        let tablet = MenuArea {
            top: 56.0,
            bottom: 696.0,
            window_width: 1024.0,
            window_height: 768.0,
        };
        let p = place_menu_for_height(350.0, 394.0, 990.0, 480.0, &tablet);
        assert_eq!(p.bottom, None);
        let top = p.top.expect("shifted menu has explicit top");
        assert!(top >= 60.0);
        assert!(top + 480.0 <= 692.0);
        assert!(p.max_height >= 480.0);

        // Button near left edge stays onscreen.
        let phone = MenuArea {
            top: 56.0,
            bottom: 718.0,
            window_width: 390.0,
            window_height: 844.0,
        };
        assert_eq!(place_menu(200.0, 244.0, 90.0, &phone).right, 130.0);

        // Short screen where the menu genuinely exceeds the free window height -> uses the entire
        // free area between app bar and mini player and scrolls internally.
        let short = MenuArea {
            top: 56.0,
            bottom: 420.0,
            window_width: 1024.0,
            window_height: 500.0,
        };
        let p = place_menu_for_height(220.0, 264.0, 990.0, 520.0, &short);
        assert_eq!((p.top, p.bottom, p.max_height), (Some(60.0), None, 356.0));
    }

    #[test]
    fn track_menu_self_page_and_keyboard_helpers_behave_cleanly() {
        assert!(is_on_album_page("/music/album/alb_01", "alb_01"));
        assert!(is_on_album_page(
            "/music/library/album/alb_01?src=lib",
            "alb_01"
        ));
        assert!(!is_on_album_page("/music/album/alb_02", "alb_01"));
        assert!(!is_on_album_page("/music/artist/alb_01", "alb_01"));

        assert!(is_on_artist_page("/music/artist/art_01", "art_01"));
        assert!(is_on_artist_page("/music/library/artist/art_01/", "art_01"));
        assert!(!is_on_artist_page("/music/artist/art_02", "art_01"));
        assert!(!is_on_artist_page("/music/album/art_01", "art_01"));

        assert_eq!(next_menu_item_index(None, 5, "ArrowDown"), Some(0));
        assert_eq!(next_menu_item_index(Some(4), 5, "ArrowDown"), Some(0));
        assert_eq!(next_menu_item_index(Some(0), 5, "ArrowUp"), Some(4));
        assert_eq!(next_menu_item_index(Some(2), 5, "Home"), Some(0));
        assert_eq!(next_menu_item_index(Some(2), 5, "End"), Some(4));
        assert_eq!(next_menu_item_index(Some(2), 0, "ArrowDown"), None);
        assert_eq!(next_menu_item_index(Some(2), 5, "Enter"), None);
    }

    #[test]
    fn shared_sheet_back_stack_handles_single_stacked_recycled_and_navigation() {
        let mut st = SheetStackCore::default();

        // 1. Single sheet open -> browser Back pops it and reports it to close.
        let (id1, op1) = st.open(None);
        assert_eq!(
            op1,
            SheetOpenOp::Push {
                token: sheet_token(id1)
            }
        );
        assert_eq!(st.on_popstate(None), vec![id1]);
        assert!(st.active_ids.is_empty());
        assert!(st.history_tokens.is_empty());

        // 2. Manual close schedules deferred unwind; if another sheet opens immediately
        // (e.g. phone TrackMenu -> Credits), it recycles the orphan slot via Replace!
        let (menu_id, _) = st.open(None);
        let menu_tok = sheet_token(menu_id);
        let generation = st.close(menu_id).expect("schedules unwind");
        let (cred_id, op_cred) = st.open(Some(&menu_tok));
        assert_eq!(
            op_cred,
            SheetOpenOp::Replace {
                token: sheet_token(cred_id)
            }
        );
        // Stale unwind gen from menu close is canceled.
        assert_eq!(
            st.take_deferred_unwind(generation, Some(&sheet_token(cred_id))),
            0
        );
        // Manual close of Credits unwinds exactly 1 entry.
        let cred_gen = st.close(cred_id).expect("schedules unwind");
        assert_eq!(
            st.take_deferred_unwind(cred_gen, Some(&sheet_token(cred_id))),
            1
        );

        // 3. Stacked sheets (Now Playing + Playback): first Back closes only Playback,
        // second Back closes Now Playing.
        let (np_id, _) = st.open(None);
        let np_tok = sheet_token(np_id);
        let (pb_id, op_pb) = st.open(Some(&np_tok));
        assert_eq!(
            op_pb,
            SheetOpenOp::Push {
                token: sheet_token(pb_id)
            }
        );
        assert_eq!(st.on_popstate(Some(&np_tok)), vec![pb_id]);
        assert_eq!(st.active_ids, vec![np_id]);
        assert_eq!(st.on_popstate(None), vec![np_id]);
        assert!(st.active_ids.is_empty());

        // 4. Sharing lyrics from Now Playing (depth 1 -> different URL /discuss?channel=music):
        // closes Now Playing and replaces the synthetic history entry in place (zero extra Back).
        let (np2, _) = st.open(None);
        let np2_tok = sheet_token(np2);
        let (closed, nav_op) = st.plan_navigate(
            "/music/album/alb_01",
            "/discuss?channel=music",
            Some(&np2_tok),
        );
        assert_eq!(closed, vec![np2]);
        assert_eq!(nav_op, SheetNavigateOp::ReplaceNow);
        assert!(st.history_tokens.is_empty());

        // 5. Stacked sheets navigating to another page unwind extra depth first, then replace.
        let (np3, _) = st.open(None);
        let (cr3, _) = st.open(Some(&sheet_token(np3)));
        let (closed, nav_op) = st.plan_navigate(
            "/music/album/alb_01",
            "/music/artist/art_01",
            Some(&sheet_token(cr3)),
        );
        assert_eq!(closed, vec![cr3, np3]);
        assert_eq!(nav_op, SheetNavigateOp::UnwindThenReplace { extra_back: 1 });
        assert_eq!(st.history_tokens, vec![np3]);
        st.history_tokens.clear();

        // 6. Stacked sheets navigating to the same page just close and unwind both entries.
        let (np4, _) = st.open(None);
        let (cr4, _) = st.open(Some(&sheet_token(np4)));
        let (closed, nav_op) = st.plan_navigate(
            "/music/album/alb_01",
            "/music/album/alb_01",
            Some(&sheet_token(cr4)),
        );
        assert_eq!(closed, vec![cr4, np4]);
        assert_eq!(nav_op, SheetNavigateOp::CloseOnly { pop_count: 2 });

        // 7. Phone menu item calls close_menu() right before navigate_from_menu():
        // plan_navigate still sees the orphaned top synthetic entry, cancels the deferred unwind,
        // and replaces it in place.
        let (m5, _) = st.open(None);
        let m5_tok = sheet_token(m5);
        let m5_gen = st.close(m5).expect("schedules unwind");
        let (closed, nav_op) =
            st.plan_navigate("/music/album/alb_01", "/music/artist/art_01", Some(&m5_tok));
        assert!(closed.is_empty());
        assert_eq!(nav_op, SheetNavigateOp::ReplaceNow);
        assert_eq!(st.take_deferred_unwind(m5_gen, Some(&m5_tok)), 0);
    }

    #[test]
    fn back_link_resolves_parent_labels_and_history_fallback() {
        // Came from Search into Album: uses history Back and names Search.
        assert_eq!(
            resolve_back_target(Some("/music/search?q=signal"), "search", None, None),
            ("/music/search?q=signal".into(), "Search".into(), true)
        );
        // Came from New into Charts: matches explicit fallback and uses history Back.
        assert_eq!(
            resolve_back_target(Some("/music/new"), "new", Some("/music/new"), Some("New")),
            ("/music/new".into(), "New".into(), true)
        );
        // Came from Search into Charts: names Search so label matches history Back destination.
        assert_eq!(
            resolve_back_target(
                Some("/music/search"),
                "search",
                Some("/music/new"),
                Some("New")
            ),
            ("/music/search".into(), "Search".into(), true)
        );
        // Came from Library Albums into Library Album: preserves explicit label when path matches.
        assert_eq!(
            resolve_back_target(
                Some("/music/library/albums"),
                "library",
                Some("/music/library/albums"),
                Some("Library Albums")
            ),
            (
                "/music/library/albums".into(),
                "Library Albums".into(),
                true
            )
        );
        // Direct URL load onto Charts: no history Back, navigates to fallback parent.
        assert_eq!(
            resolve_back_target(None, "new", Some("/music/new"), Some("New")),
            ("/music/new".into(), "New".into(), false)
        );
        // Came into the room from an invite.
        assert_eq!(
            resolve_back_target(
                Some("/music/join/ABC234"),
                "home",
                Some("/music"),
                Some("Listen Now")
            ),
            ("/music".into(), "Listen Now".into(), false)
        );
        // Direct URL load onto Album: falls back to Home tab.
        assert_eq!(
            resolve_back_target(None, "home", None, None),
            ("/music".into(), "Listen Now".into(), false)
        );
        // Direct URL load with remembered Radio parent tab.
        assert_eq!(
            resolve_back_target(None, "radio", None, None),
            ("/music/radio".into(), "Radio".into(), false)
        );
    }

    #[test]
    fn normalizes_youtube_headings_and_artist_subtitles() {
        assert_eq!(normalize_music_heading("Top songs"), "Top Songs");
        assert_eq!(
            normalize_music_heading("Moods & moments"),
            "Moods & Moments"
        );
        assert_eq!(normalize_music_heading("Video charts"), "Video Charts");
        assert_eq!(normalize_music_heading("Singles & EPs"), "Singles & EPs");
        assert_eq!(
            normalize_music_heading("Top Picks for You"),
            "Top Picks for You"
        );
        assert_eq!(
            normalize_music_heading("Songs of the summer"),
            "Songs of the Summer"
        );
        assert_eq!(normalize_music_heading("Lo-fi beats"), "Lo-Fi Beats");
        assert_eq!(normalize_music_heading("R&B & soul"), "R&B & Soul");
        assert_eq!(normalize_music_heading("   "), "");

        assert_eq!(
            normalize_listeners_text("269M monthly audience"),
            "269M monthly listeners"
        );
        assert_eq!(
            normalize_listeners_text("1.4M Monthly Audience"),
            "1.4M monthly listeners"
        );
        assert_eq!(
            normalize_artist_subtitle(Some("@NgaireDimer-u6h5c")),
            Some("Channel".into())
        );
        assert_eq!(
            normalize_artist_subtitle(Some("@NgaireDimer-u6h5c · 12K subscribers")),
            Some("Channel · 12K subscribers".into())
        );
        assert_eq!(
            normalize_artist_subtitle(Some("Synthwave · 1.4M monthly audience")),
            Some("Synthwave · 1.4M monthly listeners".into())
        );
        assert_eq!(
            normalize_artist_subtitle(Some("Channel · @NgaireDimer-u6h5c")),
            Some("Channel".into())
        );
        assert_eq!(normalize_artist_subtitle(Some("   ")), None);
        assert_eq!(normalize_artist_subtitle(None), None);
    }

    #[test]
    fn collects_unique_cover_arts_up_to_cap() {
        let art = |u: &str| MusicArt {
            url: u.to_string(),
            thumb_url: None,
            tint: None,
        };
        let items = vec![
            MusicItem::Track(MusicTrack {
                art: Some(art("/a.jpg")),
                ..Default::default()
            }),
            MusicItem::Album(MusicAlbumSummary {
                art: Some(art("/a.jpg")),
                ..Default::default()
            }),
            MusicItem::Album(MusicAlbumSummary {
                art: Some(art("/b.jpg")),
                ..Default::default()
            }),
            MusicItem::Artist(MusicArtistSummary {
                art: Some(art("/c.jpg")),
                ..Default::default()
            }),
            MusicItem::Track(MusicTrack {
                art: Some(art("/d.jpg")),
                ..Default::default()
            }),
            MusicItem::Track(MusicTrack {
                art: Some(art("/e.jpg")),
                ..Default::default()
            }),
        ];
        let urls: Vec<String> = collect_unique_music_arts(&items, 4)
            .into_iter()
            .map(|a| a.url)
            .collect();
        assert_eq!(urls, vec!["/a.jpg", "/b.jpg", "/c.jpg", "/d.jpg"]);
    }
}
