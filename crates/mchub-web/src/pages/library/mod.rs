//! Native Library browse (`/library/{movies,shows,collections,favorites}`) and
//! Title Detail (`/library/title/{id}`) pages.

pub mod browse;
pub mod cards;
pub mod detail;

use std::cell::RefCell;

use leptos::prelude::*;
use mchub_models::{
    is_safe_media_id, LibraryFilter, LibraryItem, LibraryKind, LibraryOrder, LibrarySort,
};

use crate::api::{encode_uri_component, format_runtime, ApiErr};
use crate::components::Callout;
use crate::{read_storage, save_storage};

/// Map raw HTTP/server errors into plain-language household messages (no HTTP codes or server jargon).
pub(crate) fn friendly_household_error(err: &ApiErr) -> String {
    match err.status {
        0 => "Can't connect right now. Check your internet and try again.".to_string(),
        401 => "Your session expired. Refresh the page and sign in again.".to_string(),
        403 => "Your account can't do this. Ask whoever runs McHub.".to_string(),
        404 => "We couldn't find that. It may have been removed.".to_string(),
        429 => "Too many tries. Wait a moment, then try again.".to_string(),
        502..=504 => "The library isn't responding. Try again in a minute.".to_string(),
        _ => "Something went wrong. Try again.".to_string(),
    }
}

pub const LIBRARY_TAB_STORAGE_KEY: &str = "mchub_library_tab";
pub const LIBRARY_DENSITY_STORAGE_KEY: &str = "mchub_library_density";

const MAX_ORIGIN_STACK: usize = 16;

thread_local! {
    static TITLE_ORIGIN_STACK: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// Record an in-app origin path before navigating to `/library/title/{id}` so the Title Detail
/// Back button can safely step back in history without ever leaving McHub.
pub fn remember_title_origin(origin_path: &str) {
    let trimmed = origin_path.trim();
    if trimmed.is_empty() || !trimmed.starts_with('/') {
        return;
    }
    TITLE_ORIGIN_STACK.with(|stack| {
        let mut s = stack.borrow_mut();
        if s.len() >= MAX_ORIGIN_STACK {
            s.remove(0);
        }
        s.push(trimmed.to_string());
    });
}

/// Peek at the most recent in-app origin recorded before entering Title Detail.
pub(crate) fn peek_title_origin() -> Option<String> {
    TITLE_ORIGIN_STACK.with(|stack| stack.borrow().last().cloned())
}

/// Pop the most recent in-app origin when stepping back from Title Detail.
pub(crate) fn pop_title_origin() -> Option<String> {
    TITLE_ORIGIN_STACK.with(|stack| stack.borrow_mut().pop())
}

/// Clear recorded title origins when landing back on a top-level Library Browse route.
pub(crate) fn clear_title_origins() {
    TITLE_ORIGIN_STACK.with(|stack| stack.borrow_mut().clear());
}

/// Display density preference stored strictly in localStorage (`mchub_library_density`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LibraryDensity {
    #[default]
    Comfortable,
    Compact,
}

impl LibraryDensity {
    pub fn as_str(self) -> &'static str {
        match self {
            LibraryDensity::Comfortable => "comfortable",
            LibraryDensity::Compact => "compact",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "compact" => LibraryDensity::Compact,
            _ => LibraryDensity::Comfortable,
        }
    }

    pub fn is_compact(self) -> bool {
        matches!(self, LibraryDensity::Compact)
    }
}

pub(crate) fn load_saved_library_kind() -> LibraryKind {
    let Some(raw) = read_storage(LIBRARY_TAB_STORAGE_KEY) else {
        return LibraryKind::Movies;
    };
    parse_stored_library_kind(&raw).unwrap_or(LibraryKind::Movies)
}

pub(crate) fn parse_stored_library_kind(raw: &str) -> Option<LibraryKind> {
    let trimmed = raw.trim().trim_end_matches('/');
    let slug = trimmed.strip_prefix("/library/").unwrap_or(trimmed);
    LibraryKind::parse(slug)
}

pub(crate) fn save_library_kind(kind: LibraryKind) {
    save_storage(LIBRARY_TAB_STORAGE_KEY, kind.path());
}

pub(crate) fn load_saved_density() -> LibraryDensity {
    read_storage(LIBRARY_DENSITY_STORAGE_KEY)
        .map(|v| LibraryDensity::parse(&v))
        .unwrap_or_default()
}

pub(crate) fn save_density(density: LibraryDensity) {
    save_storage(LIBRARY_DENSITY_STORAGE_KEY, density.as_str());
}

/// Query-string-driven filters for `/library/{kind}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowseQuery {
    pub view: Option<String>,
    pub genre: Option<String>,
    pub sort: LibrarySort,
    pub order: LibraryOrder,
    pub filter: LibraryFilter,
}

impl Default for BrowseQuery {
    fn default() -> Self {
        Self {
            view: None,
            genre: None,
            sort: LibrarySort::Name,
            order: LibrarySort::Name.default_order(),
            filter: LibraryFilter::All,
        }
    }
}

impl BrowseQuery {
    pub fn parse(query: &str, kind: LibraryKind) -> Self {
        let mut view: Option<String> = None;
        let mut genre: Option<String> = None;
        let mut sort = LibrarySort::Name;
        let mut explicit_order: Option<LibraryOrder> = None;
        let mut filter = LibraryFilter::All;

        for (k, v) in parse_query_pairs(query) {
            match k.as_str() {
                "view" => {
                    if is_safe_media_id(&v) {
                        view = Some(v);
                    }
                }
                "genre" => {
                    if is_safe_media_id(&v) {
                        genre = Some(v);
                    }
                }
                "sort" => {
                    if let Some(parsed) = LibrarySort::parse(&v) {
                        sort = parsed;
                    }
                }
                "order" => {
                    if let Some(parsed) = LibraryOrder::parse(&v) {
                        explicit_order = Some(parsed);
                    }
                }
                "filter" => {
                    if let Some(parsed) = LibraryFilter::parse(&v) {
                        filter = parsed;
                    }
                }
                _ => {}
            }
        }

        if kind == LibraryKind::Favorites && filter == LibraryFilter::Favorites {
            filter = LibraryFilter::All;
        }

        let order = explicit_order.unwrap_or_else(|| sort.default_order());
        Self {
            view,
            genre,
            sort,
            order,
            filter,
        }
    }

    pub fn is_non_default(&self, kind: LibraryKind) -> bool {
        let effective_filter =
            if kind == LibraryKind::Favorites && self.filter == LibraryFilter::Favorites {
                LibraryFilter::All
            } else {
                self.filter
            };
        self.view.is_some()
            || self.genre.is_some()
            || self.sort != LibrarySort::Name
            || self.order != self.sort.default_order()
            || effective_filter != LibraryFilter::All
    }

    /// Canonical browser URL for this tab + filter state (omits default values for clean URLs).
    pub fn to_browser_url(&self, kind: LibraryKind) -> String {
        let mut params: Vec<String> = Vec::new();
        if let Some(ref view) = self.view {
            if is_safe_media_id(view) {
                params.push(format!("view={}", encode_uri_component(view)));
            }
        }
        if let Some(ref genre) = self.genre {
            if is_safe_media_id(genre) {
                params.push(format!("genre={}", encode_uri_component(genre)));
            }
        }
        if self.sort != LibrarySort::Name {
            params.push(format!("sort={}", self.sort.as_str()));
        }
        if self.order != self.sort.default_order() {
            params.push(format!("order={}", self.order.as_str()));
        }
        let include_filter = self.filter != LibraryFilter::All
            && !(kind == LibraryKind::Favorites && self.filter == LibraryFilter::Favorites);
        if include_filter {
            params.push(format!("filter={}", self.filter.as_str()));
        }

        if params.is_empty() {
            kind.path().to_string()
        } else {
            format!("{}?{}", kind.path(), params.join("&"))
        }
    }

    /// Build `GET /api/hub/library/items?...` request URL for a given page window.
    pub fn to_items_api_url(&self, kind: LibraryKind, start_index: usize, limit: usize) -> String {
        let mut params = vec![
            format!("kind={}", kind.as_str()),
            format!("sort={}", self.sort.as_str()),
            format!("order={}", self.order.as_str()),
            format!("start_index={start_index}"),
            format!("limit={limit}"),
        ];
        if let Some(ref view) = self.view {
            if is_safe_media_id(view) {
                params.push(format!("view={}", encode_uri_component(view)));
            }
        }
        if let Some(ref genre) = self.genre {
            if is_safe_media_id(genre) {
                params.push(format!("genre={}", encode_uri_component(genre)));
            }
        }
        let filter = if kind == LibraryKind::Favorites && self.filter == LibraryFilter::Favorites {
            LibraryFilter::All
        } else {
            self.filter
        };
        if filter != LibraryFilter::All {
            params.push(format!("filter={}", filter.as_str()));
        }
        format!(
            "{}?{}",
            mchub_models::library_paths::items(),
            params.join("&")
        )
    }

    /// Build `GET /api/hub/library/genres?...` request URL for the active tab & optional folder view.
    pub fn to_genres_api_url(&self, kind: LibraryKind) -> String {
        let mut params = vec![format!("kind={}", kind.as_str())];
        if let Some(ref view) = self.view {
            if is_safe_media_id(view) {
                params.push(format!("view={}", encode_uri_component(view)));
            }
        }
        format!(
            "{}?{}",
            mchub_models::library_paths::genres(),
            params.join("&")
        )
    }
}

/// Parsed sub-route under `/library`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LibrarySubRoute {
    /// `/library` or `/library/` — redirects to last-used tab.
    Index,
    /// `/library/{movies|shows|collections|favorites}[?view=&genre=&sort=&order=&filter=]`
    Browse {
        kind: LibraryKind,
        query: BrowseQuery,
    },
    /// `/library/title/{id}[?season={sid}]` where `id` is validated by `is_safe_media_id`.
    Title { id: String, season: Option<String> },
    /// `/library/title/{invalid}` or malformed title link.
    InvalidTitle,
}

/// Parse `ctx.path` into a typed [`LibrarySubRoute`].
pub fn parse_library_route(raw_path: &str) -> LibrarySubRoute {
    let without_hash = raw_path.split('#').next().unwrap_or(raw_path);
    let (pathname, query) = match without_hash.split_once('?') {
        Some((p, q)) => (p, q),
        None => (without_hash, ""),
    };
    let trimmed = pathname.trim_end_matches('/');
    if trimmed == "/library" || trimmed.is_empty() {
        return LibrarySubRoute::Index;
    }

    let Some(rest) = trimmed.strip_prefix("/library/") else {
        return LibrarySubRoute::Index;
    };

    if rest == "title" {
        return LibrarySubRoute::InvalidTitle;
    }

    if let Some(raw_id) = rest.strip_prefix("title/") {
        let id = raw_id.trim();
        if is_safe_media_id(id) {
            let season = parse_query_pairs(query)
                .into_iter()
                .find(|(k, _)| k == "season")
                .map(|(_, v)| v)
                .filter(|s| is_safe_media_id(s));
            return LibrarySubRoute::Title {
                id: id.to_string(),
                season,
            };
        }
        return LibrarySubRoute::InvalidTitle;
    }

    if let Some(kind) = LibraryKind::parse(rest) {
        return LibrarySubRoute::Browse {
            kind,
            query: BrowseQuery::parse(query, kind),
        };
    }

    LibrarySubRoute::Index
}

/// Pure-Rust query string parser (works identically in WASM and native `cargo test`).
pub(crate) fn parse_query_pairs(query: &str) -> Vec<(String, String)> {
    let q = query.trim().trim_start_matches('?');
    if q.is_empty() {
        return Vec::new();
    }
    q.split('&')
        .filter(|part| !part.is_empty())
        .filter_map(|part| {
            let (k, v) = part.split_once('=')?;
            Some((decode_query_component(k), decode_query_component(v)))
        })
        .collect()
}

fn decode_query_component(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Preserve native browser behavior for modified or non-primary clicks on SPA links.
pub(crate) fn is_plain_primary_click(ev: &leptos::ev::MouseEvent) -> bool {
    ev.button() == 0 && !ev.meta_key() && !ev.ctrl_key() && !ev.shift_key() && !ev.alt_key()
}

/// Build `/library/title/{id}` link target.
pub fn title_href(item_id: &str) -> String {
    format!("/library/title/{item_id}")
}

/// Build `/watch/{id}` (or `?start=resume` when `resume_ticks > 0`).
pub(crate) fn watch_href(item_id: &str, resume_ticks: i64) -> String {
    if resume_ticks > 0 {
        format!("/watch/{item_id}?start=resume")
    } else {
        format!("/watch/{item_id}")
    }
}

/// Compute remaining runtime minutes given total runtime and optional resume position ticks.
/// Jellyfin uses 10,000,000 ticks per second (600,000,000 ticks per minute).
pub(crate) fn remaining_runtime_minutes(
    runtime_minutes: Option<u32>,
    runtime_ticks: Option<i64>,
    resume_ticks: i64,
) -> Option<u32> {
    let total_mins = runtime_minutes.filter(|&m| m > 0)?;
    if resume_ticks > 0 {
        let total_ticks = runtime_ticks
            .filter(|&t| t > 0)
            .unwrap_or_else(|| i64::from(total_mins) * 600_000_000);
        if total_ticks > resume_ticks {
            let rem_ticks = total_ticks - resume_ticks;
            let rem_mins = ((rem_ticks as f64) / 600_000_000.0).ceil().max(1.0) as u32;
            return Some(rem_mins.min(total_mins));
        }
    }
    Some(total_mins)
}

#[cfg(target_arch = "wasm32")]
fn format_locale_clock(epoch_ms: f64) -> String {
    use wasm_bindgen::{JsCast, JsValue};

    let date = js_sys::Date::new(&JsValue::from_f64(epoch_ms));
    let opts = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&opts, &"hour".into(), &"numeric".into());
    let _ = js_sys::Reflect::set(&opts, &"minute".into(), &"2-digit".into());
    if let Ok(fn_val) = js_sys::Reflect::get(&date, &"toLocaleTimeString".into()) {
        if let Ok(func) = fn_val.dyn_into::<js_sys::Function>() {
            let args = js_sys::Array::of2(&JsValue::UNDEFINED, &opts.into());
            if let Ok(res) = func.apply(&date, &args) {
                if let Some(text) = res.as_string() {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        return trimmed.to_string();
                    }
                }
            }
        }
    }
    format!("{:02}:{:02}", date.get_hours(), date.get_minutes())
}

#[cfg(not(target_arch = "wasm32"))]
fn format_locale_clock(epoch_ms: f64) -> String {
    let total_mins = ((epoch_ms / 60_000.0).floor() as i64).rem_euclid(24 * 60);
    let hours = total_mins / 60;
    let mins = total_mins % 60;
    format!("{hours:02}:{mins:02}")
}

/// Compute local `"Ends at 9:45 PM"` / `"Ends at 21:45"` text from current time + `minutes`.
pub(crate) fn format_ends_at(minutes: u32) -> Option<String> {
    if minutes == 0 {
        return None;
    }
    let end_ms = js_sys::Date::now() + f64::from(minutes) * 60_000.0;
    Some(format!("Ends at {}", format_locale_clock(end_ms)))
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Format an ISO date (`YYYY-MM-DD` or full ISO-8601) as `May 12, 2024`.
pub(crate) fn format_air_date(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() < 10 {
        return None;
    }
    let date_part = &trimmed[..10];
    let mut parts = date_part.split('-');
    let year: u32 = parts.next()?.parse().ok()?;
    let month: usize = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let month_name = MONTHS[month - 1];
    Some(format!("{month_name} {day}, {year}"))
}

/// Concise plain-language metadata line under a library poster card.
pub(crate) fn library_item_meta(item: &LibraryItem) -> String {
    if item.is_collection || item.item_type.eq_ignore_ascii_case("boxset") {
        if let Some(count) = item.child_count {
            let noun = if count == 1 { "title" } else { "titles" };
            return format!("{count} {noun}");
        }
        return "Collection".to_string();
    }

    let is_series = item.kind == mchub_models::MediaKind::Series
        || item.item_type.eq_ignore_ascii_case("series");
    let mut parts: Vec<String> = Vec::new();
    if let Some(year) = item.year {
        parts.push(year.to_string());
    }
    if !is_series {
        if let Some(mins) = item.runtime_minutes.filter(|&m| m > 0) {
            let rt = format_runtime(mins);
            if !rt.is_empty() {
                parts.push(rt);
            }
        }
    }
    if let Some(rating) = item
        .official_rating
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if parts.len() < 2 {
            parts.push(rating.to_string());
        }
    }

    if parts.is_empty() {
        if let Some(sub) = item
            .subtitle
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return sub.to_string();
        }
        item.kind.label().to_string()
    } else {
        parts.join(" · ")
    }
}

/// Format an item's played percentage for progress bar rendering (only when partially watched).
pub(crate) fn partial_progress_pct(
    played: bool,
    played_percentage: Option<f32>,
    resume_ticks: i64,
    runtime_ticks: Option<i64>,
) -> Option<f32> {
    if played {
        return None;
    }
    if let Some(pct) = played_percentage {
        if pct.is_finite() && pct > 0.5 && pct < 99.5 {
            return Some(pct.clamp(1.0, 99.0));
        }
    }
    if resume_ticks > 0 {
        if let Some(total) = runtime_ticks.filter(|&t| t > 0) {
            let pct = ((resume_ticks as f64) / (total as f64) * 100.0) as f32;
            if pct.is_finite() && pct > 0.5 && pct < 99.5 {
                return Some(pct.clamp(1.0, 99.0));
            }
        }
    }
    None
}

/// Matching Jellyfin `CollectionType` string for a top-level [`LibraryKind`].
pub(crate) fn collection_type_for_kind(kind: LibraryKind) -> Option<&'static str> {
    match kind {
        LibraryKind::Movies => Some("movies"),
        LibraryKind::Shows => Some("tvshows"),
        LibraryKind::Collections => Some("boxsets"),
        LibraryKind::Favorites => None,
    }
}

/// Plain-language plural/singular noun for the item count summary bar.
pub(crate) fn count_noun(kind: LibraryKind, count: usize) -> &'static str {
    match (kind, count == 1) {
        (LibraryKind::Movies, true) => "movie",
        (LibraryKind::Movies, false) => "movies",
        (LibraryKind::Shows, true) => "TV show",
        (LibraryKind::Shows, false) => "TV shows",
        (LibraryKind::Collections, true) => "collection",
        (LibraryKind::Collections, false) => "collections",
        (LibraryKind::Favorites, true) => "favorite",
        (LibraryKind::Favorites, false) => "favorites",
    }
}

#[component]
pub fn LibraryPage() -> impl IntoView {
    let ctx = crate::app();

    let sub_route = Memo::new(move |_| ctx.path.with(|p| parse_library_route(p)));

    // Redirect `/library` -> last-used tab in localStorage (default `/library/movies`),
    // and remember active browse tab whenever browsing.
    // Guard on `Route::Library` and a `/library` path prefix so navigating AWAY from Library
    // (e.g., Play -> `/watch/{id}` or sidebar -> `/`) never gets hijacked before unmount.
    Effect::new(move |_| {
        if ctx.route.get() != crate::Route::Library {
            return;
        }
        let is_library_path = ctx.path.with_untracked(|p| {
            let pathname = p.split(['?', '#']).next().unwrap_or(p);
            pathname == "/library" || pathname.starts_with("/library/")
        });
        if !is_library_path {
            return;
        }
        match sub_route.get() {
            LibrarySubRoute::Index => {
                let saved = load_saved_library_kind();
                ctx.replace_path(saved.path());
            }
            LibrarySubRoute::Browse { kind, .. } => {
                save_library_kind(kind);
                clear_title_origins();
            }
            LibrarySubRoute::Title { .. } | LibrarySubRoute::InvalidTitle => {}
        }
    });

    let browse_kind = Signal::derive(move || match sub_route.get() {
        LibrarySubRoute::Browse { kind, .. } => kind,
        _ => load_saved_library_kind(),
    });
    let browse_query = Signal::derive(move || match sub_route.get() {
        LibrarySubRoute::Browse { query, .. } => query,
        _ => BrowseQuery::default(),
    });

    let title_id = Signal::derive(move || match sub_route.get() {
        LibrarySubRoute::Title { id, .. } => id,
        _ => String::new(),
    });
    let title_season = Signal::derive(move || match sub_route.get() {
        LibrarySubRoute::Title { season, .. } => season,
        _ => None,
    });

    let mode = Memo::new(move |_| match sub_route.get() {
        LibrarySubRoute::Index => 0u8,
        LibrarySubRoute::Browse { .. } => 1u8,
        LibrarySubRoute::Title { .. } => 2u8,
        LibrarySubRoute::InvalidTitle => 3u8,
    });

    view! {
        {move || match mode.get() {
            1 => view! {
                <browse::LibraryBrowseView kind=browse_kind query=browse_query />
            }
            .into_any(),
            2 => view! {
                <detail::TitleDetailView item_id=title_id season_param=title_season />
            }
            .into_any(),
            3 => {
                let back_path = load_saved_library_kind().path();
                view! {
                    <section class="af-page mh-library-page" data-ui="v2" aria-label="Library">
                        <Callout
                            tone="bad"
                            title="Title not found"
                            body="This link doesn't point to a valid movie, show, or collection."
                        >
                            <button
                                type="button"
                                class="af-v2-btn af-v2-btn--sm"
                                on:click=move |_| ctx.navigate(back_path)
                            >
                                "Back to Library"
                            </button>
                        </Callout>
                    </section>
                }
                .into_any()
            }
            _ => view! {
                <section
                    class="af-page mh-library-page"
                    data-ui="v2"
                    aria-label="Library"
                    aria-busy="true"
                ></section>
            }
            .into_any(),
        }}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_library_subroutes_and_validates_title_ids() {
        assert_eq!(parse_library_route("/library"), LibrarySubRoute::Index);
        assert_eq!(parse_library_route("/library/"), LibrarySubRoute::Index);
        assert_eq!(
            parse_library_route("/library/movies"),
            LibrarySubRoute::Browse {
                kind: LibraryKind::Movies,
                query: BrowseQuery::default(),
            }
        );
        assert_eq!(
            parse_library_route("/library/shows?sort=added"),
            LibrarySubRoute::Browse {
                kind: LibraryKind::Shows,
                query: BrowseQuery {
                    view: None,
                    genre: None,
                    sort: LibrarySort::Added,
                    order: LibraryOrder::Desc,
                    filter: LibraryFilter::All,
                },
            }
        );
        assert_eq!(
            parse_library_route(
                "/library/movies?view=lib_1&genre=g_sci&sort=rating&order=asc&filter=unplayed"
            ),
            LibrarySubRoute::Browse {
                kind: LibraryKind::Movies,
                query: BrowseQuery {
                    view: Some("lib_1".into()),
                    genre: Some("g_sci".into()),
                    sort: LibrarySort::Rating,
                    order: LibraryOrder::Asc,
                    filter: LibraryFilter::Unplayed,
                },
            }
        );
        assert_eq!(
            parse_library_route("/library/favorites?filter=favorites"),
            LibrarySubRoute::Browse {
                kind: LibraryKind::Favorites,
                query: BrowseQuery::default(),
            }
        );
        assert_eq!(
            parse_library_route("/library/title/abc123?season=s2"),
            LibrarySubRoute::Title {
                id: "abc123".into(),
                season: Some("s2".into()),
            }
        );
        assert_eq!(
            parse_library_route("/library/title/"),
            LibrarySubRoute::InvalidTitle
        );
        assert_eq!(
            parse_library_route("/library/title/../etc"),
            LibrarySubRoute::InvalidTitle
        );
        assert_eq!(
            parse_library_route("/library/title/bad%20id"),
            LibrarySubRoute::InvalidTitle
        );
    }

    #[test]
    fn browse_query_urls_omit_defaults_and_round_trip() {
        let def = BrowseQuery::default();
        assert_eq!(def.to_browser_url(LibraryKind::Movies), "/library/movies");
        assert!(!def.is_non_default(LibraryKind::Movies));

        let added = BrowseQuery {
            sort: LibrarySort::Added,
            order: LibraryOrder::Desc,
            ..BrowseQuery::default()
        };
        assert_eq!(
            added.to_browser_url(LibraryKind::Movies),
            "/library/movies?sort=added"
        );
        assert!(added.is_non_default(LibraryKind::Movies));
        assert_eq!(
            parse_library_route(&added.to_browser_url(LibraryKind::Movies)),
            LibrarySubRoute::Browse {
                kind: LibraryKind::Movies,
                query: added.clone(),
            }
        );

        let complex = BrowseQuery {
            view: Some("v1".into()),
            genre: Some("g42".into()),
            sort: LibrarySort::Rating,
            order: LibraryOrder::Asc,
            filter: LibraryFilter::Resumable,
        };
        let url = complex.to_browser_url(LibraryKind::Shows);
        assert_eq!(
            url,
            "/library/shows?view=v1&genre=g42&sort=rating&order=asc&filter=resumable"
        );
        assert_eq!(
            parse_library_route(&url),
            LibrarySubRoute::Browse {
                kind: LibraryKind::Shows,
                query: complex,
            }
        );
    }

    #[test]
    fn stored_library_tab_parser_accepts_paths_and_slugs() {
        assert_eq!(
            parse_stored_library_kind("/library/shows"),
            Some(LibraryKind::Shows)
        );
        assert_eq!(
            parse_stored_library_kind("collections"),
            Some(LibraryKind::Collections)
        );
        assert_eq!(
            parse_stored_library_kind("/library/favorites/"),
            Some(LibraryKind::Favorites)
        );
        assert_eq!(parse_stored_library_kind("invalid"), None);
    }

    #[test]
    fn air_date_and_remaining_minutes_format_cleanly() {
        assert_eq!(
            format_air_date("2024-05-12T00:00:00Z"),
            Some("May 12, 2024".into())
        );
        assert_eq!(format_air_date("2025-11-03"), Some("Nov 3, 2025".into()));
        assert_eq!(format_air_date("bad"), None);

        // 100 min movie with 40 min watched -> 60 min remaining
        assert_eq!(
            remaining_runtime_minutes(Some(100), Some(100 * 600_000_000), 40 * 600_000_000),
            Some(60)
        );
        assert_eq!(remaining_runtime_minutes(Some(90), None, 0), Some(90));
        assert_eq!(remaining_runtime_minutes(Some(0), None, 0), None);
    }
}
