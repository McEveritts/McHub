//! `/music/library[/section]` Library pages:
//! - Phone Library home (search, pins on top, editable category list, Recently Added)
//! - Desktop Apple-Music-Mac-app sidebar (pins, editable categories, nested playlist folders)
//! - Dense sortable virtualised Songs table (20,000+ songs smooth scroll, column chooser,
//!   Shift/Ctrl multi-select, keyboard navigation, bulk actions, inline 5-star ratings)
//! - Albums & Compilations (Grid/List, persisted via `music.update_prefs`)
//! - Artists list with desktop master-detail pane
//! - Playlists & Folders browser, Genres & Composers with drilldown, A–Z jump bar.
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use gloo_events::EventListener;
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    MusicAlbumPage, MusicAlbumSummary, MusicArtistPage, MusicArtistSummary, MusicComposerSummary,
    MusicEntityFavoriteRequest, MusicGenreSummary, MusicItem, MusicLibraryPage,
    MusicLibrarySearchResponse, MusicLibraryViewMode, MusicPin, MusicPinKind, MusicPlaylistFolder,
    MusicPlaylistKind, MusicPlaylistSummary, MusicSectionPref, MusicShelfPage, MusicSort,
    MusicTrack, MusicTrackFavoriteRequest, MusicTrackRatingRequest, SortDir,
};
use serde::de::DeserializeOwned;
use wasm_bindgen_futures::spawn_local;

use crate::api::{api_delete, api_get, api_put, encode_uri_component, fmt_relative_time};
use crate::icons::{Icon, IconName};
use crate::music::components::{
    format_duration_ms, format_total_duration_ms, menu_placement, AlbumCard, ArtistCard,
    ExplicitBadge, FavoriteButton, MenuPlacement, MenuSheetPortal, MusicArtwork, MusicArtworkShape,
    MusicBackLink, MusicEmptyState, PlaylistCard, TrackMenu, TrackRow,
};
use crate::music::library_side::library_side;
use crate::music::music_ctx;
use crate::music::state::MusicStationSeed;
use crate::music::ui::{
    MusicLoadFailed, MusicLoading, MusicLoadingKind, MusicOffline, MusicPageHeader,
    MusicSectionHead, NowPlayingBars,
};

use super::folders::{
    filter_available_categories, flatten_folder_tree, move_category_in_order, pin_href,
    pin_is_current, toggle_category_in_order, toggle_music_pin, CreatePlaylistModal,
    DeleteFolderModal, FolderModal, FolderModalMode, HeaderOverflowMenu, LibraryCategory,
    LibraryDesktopSidebar, ManagePinsModal, PinPlayingMark,
};
use super::get_info::{FindReplacementModal, GetInfoModal, StarRatingControl};
use super::home::browse::use_online_signal;
use super::import::{ImportExportModal, ImportExportTab};
use super::smart_editor::{SmartEditorTarget, SmartPlaylistModal};

const STORAGE_KEY_CATEGORIES: &str = "mchub.music.library.categories";
const STORAGE_KEY_SONG_COLUMNS: &str = "mchub.music.library.song_columns";

const SONGS_PAGE_LIMIT: u32 = 200;
/// Height of `.mu-songs-row`, the same on every screen.
const SONGS_ROW_HEIGHT_PX: f64 = 56.0;
/// The A–Z bar only appears in lists that are too long to scan by eye.
const AZ_BAR_MIN_ITEMS: u32 = 60;
/// Holds the line of facts below a title while the number is still loading.
const FACTS_PENDING: &str = "\u{a0}";
const SONGS_OVERSCAN_ROWS: usize = 10;
const REVISION_COALESCE_MS: u32 = 500;

/// "1 song", "57 songs".
pub(crate) fn count_label(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

// =============================================================================================
// Pure UI state helpers (100% unit-tested)
// =============================================================================================

/// Visible slice and padding heights for a fixed-row-height virtualised list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VirtualWindow {
    pub start: usize,
    pub end: usize,
    pub top_pad_px: usize,
    pub bottom_pad_px: usize,
}

/// Computes the rendered `[start, end)` window and vertical spacers for up to 20,000+ songs.
pub fn compute_virtual_window(
    total_rows: usize,
    scroll_top: f64,
    viewport_h: f64,
    row_h: f64,
    overscan: usize,
) -> VirtualWindow {
    if total_rows == 0 || row_h <= 0.0 {
        return VirtualWindow {
            start: 0,
            end: 0,
            top_pad_px: 0,
            bottom_pad_px: 0,
        };
    }
    let safe_scroll = scroll_top.max(0.0);
    let safe_vp = viewport_h.max(row_h * 6.0);
    let first_visible = (safe_scroll / row_h).floor() as usize;
    let visible_count = (safe_vp / row_h).ceil() as usize + 1;
    let start = first_visible.saturating_sub(overscan).min(total_rows);
    let end = (first_visible + visible_count + overscan).min(total_rows);
    let top_pad_px = ((start as f64) * row_h).round() as usize;
    let bottom_pad_px = (((total_rows.saturating_sub(end)) as f64) * row_h).round() as usize;
    VirtualWindow {
        start,
        end,
        top_pad_px,
        bottom_pad_px,
    }
}

/// Multi-select state machine supporting plain click, Ctrl/Cmd toggle, Shift range, and keyboard.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SelectionState {
    pub selected: BTreeSet<usize>,
    pub anchor: Option<usize>,
    pub active: Option<usize>,
}

impl SelectionState {
    pub fn click_row(&mut self, index: usize, shift: bool, ctrl_or_meta: bool) {
        if shift {
            let anchor = self.anchor.unwrap_or(index);
            if !ctrl_or_meta {
                self.selected.clear();
            }
            let (lo, hi) = if anchor <= index {
                (anchor, index)
            } else {
                (index, anchor)
            };
            for i in lo..=hi {
                self.selected.insert(i);
            }
            self.active = Some(index);
        } else if ctrl_or_meta {
            if !self.selected.remove(&index) {
                self.selected.insert(index);
            }
            self.anchor = Some(index);
            self.active = Some(index);
        } else {
            self.selected.clear();
            self.selected.insert(index);
            self.anchor = Some(index);
            self.active = Some(index);
        }
    }

    pub fn move_focus(&mut self, delta: i32, shift: bool, total: usize) -> Option<usize> {
        if total == 0 {
            self.clear();
            return None;
        }
        let next = match self.active {
            Some(cur) => (cur as i32 + delta).clamp(0, total.saturating_sub(1) as i32) as usize,
            None => {
                if delta >= 0 {
                    0
                } else {
                    total - 1
                }
            }
        };
        if shift {
            let anchor = self.anchor.unwrap_or(self.active.unwrap_or(next));
            self.anchor = Some(anchor);
            self.selected.clear();
            let (lo, hi) = if anchor <= next {
                (anchor, next)
            } else {
                (next, anchor)
            };
            for i in lo..=hi {
                self.selected.insert(i);
            }
        } else {
            self.anchor = Some(next);
        }
        self.active = Some(next);
        Some(next)
    }

    pub fn toggle_active(&mut self) {
        if let Some(idx) = self.active {
            if !self.selected.remove(&idx) {
                self.selected.insert(idx);
            }
            self.anchor = Some(idx);
        }
    }

    pub fn select_all(&mut self, total: usize) {
        self.selected = (0..total).collect();
        if total > 0 && self.anchor.is_none() {
            self.anchor = Some(0);
        }
    }

    pub fn clear(&mut self) {
        self.selected.clear();
        self.anchor = None;
        self.active = None;
    }

    pub fn is_selected(&self, idx: usize) -> bool {
        self.selected.contains(&idx)
    }

    /// Preserves selection, anchor, and active row across a quiet refresh by matching stable
    /// track keys (`track_ref`) rather than dropping selection or letting indices drift.
    pub fn remap_by_keys(&self, old_keys: &[String], new_keys: &[String]) -> Self {
        if self.selected.is_empty() && self.active.is_none() && self.anchor.is_none() {
            return Self::default();
        }
        let new_pos: HashMap<&str, usize> = new_keys
            .iter()
            .enumerate()
            .map(|(i, k)| (k.as_str(), i))
            .collect();
        let mut next = Self::default();
        for &old_idx in &self.selected {
            if let Some(k) = old_keys.get(old_idx) {
                if let Some(&ni) = new_pos.get(k.as_str()) {
                    next.selected.insert(ni);
                }
            }
        }
        next.anchor = self
            .anchor
            .and_then(|i| old_keys.get(i))
            .and_then(|k| new_pos.get(k.as_str()).copied());
        next.active = self
            .active
            .and_then(|i| old_keys.get(i))
            .and_then(|k| new_pos.get(k.as_str()).copied());
        next
    }
}

/// Decision produced when a WebSocket `library_revision` bump arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RevisionAction {
    /// Ignore: stale, already applied by a local mutation, or initial baseline.
    Skip,
    /// Defer until in-flight local mutations complete.
    DeferWhileInFlight,
    /// Schedule a coalesced (~500 ms) quiet refresh preserving scroll, selection, and loaded rows.
    ScheduleQuietRefresh,
}

/// Tracks applied vs WebSocket `library_revision` so lists stay fresh without jumping scroll
/// or dropping selection:
/// - No unversioned local credits: a local mutation whose reply carries no revision updates
///   optimistically and lets the WS revision schedule one 500 ms coalesced quiet refresh.
/// - A partial reply carrying a revision without the full list counts as applied ONLY when
///   `applied_rev > 0 && rev == applied_rev + 1` (contiguous). Any gap schedules a quiet refresh.
/// - A full-list load/refresh counts as applied up to the WS revision observed when it began.
/// - Starting a local mutation bumps `fetch_gen` (cancelling any in-flight quiet refresh so it
///   cannot overwrite the user's change) and reschedules the refresh once the local mutation ends.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LibraryRevisionGate {
    pub applied_rev: i64,
    pub latest_ws_rev: i64,
    pub in_flight: usize,
    pub refresh_in_flight: bool,
    pub reschedule_after_local: bool,
    /// Newest revision known when the running refresh started; its result contains all of it.
    pub refresh_covers_rev: i64,
}

impl LibraryRevisionGate {
    pub fn new(initial_ws_rev: i64) -> Self {
        let rev = initial_ws_rev.max(0);
        Self {
            applied_rev: rev,
            latest_ws_rev: rev,
            in_flight: 0,
            refresh_in_flight: false,
            reschedule_after_local: false,
            refresh_covers_rev: rev,
        }
    }

    pub fn on_refresh_started(&mut self) {
        self.refresh_in_flight = true;
        self.refresh_covers_rev = self.latest_ws_rev;
    }

    pub fn on_refresh_failed(&mut self) {
        self.refresh_in_flight = false;
    }

    /// Marks a full-list load or quiet refresh applied up to `started_at_ws_rev`, or up to the
    /// newest revision a reply told us about before it started. The WebSocket may be down or
    /// behind that reply; waiting for it would refetch the list forever.
    /// Returns `true` when a newer revision arrived while the fetch was in flight.
    pub fn on_full_refresh_completed(&mut self, started_at_ws_rev: i64) -> bool {
        self.refresh_in_flight = false;
        self.reschedule_after_local = false;
        self.applied_rev = self
            .applied_rev
            .max(started_at_ws_rev)
            .max(self.refresh_covers_rev);
        self.should_execute_coalesced_refresh()
    }

    /// Starts a local mutation. Callers MUST also bump `fetch_gen` so any in-flight quiet refresh
    /// is discarded and cannot overwrite the user's local change.
    pub fn begin_local_mutation(&mut self) {
        self.in_flight += 1;
        if self.refresh_in_flight {
            self.refresh_in_flight = false;
            self.reschedule_after_local = true;
        }
    }

    /// Called when an external child control (e.g. `<TrackMenu>`) applies a local row update.
    /// Callers MUST bump `fetch_gen` so any in-flight quiet refresh cannot overwrite the row;
    /// if a refresh was cancelled, returns `true` so it is rescheduled cleanly.
    pub fn cancel_in_flight_refresh_for_local_update(&mut self) -> bool {
        if self.refresh_in_flight {
            self.refresh_in_flight = false;
            self.reschedule_after_local = true;
        }
        self.should_execute_coalesced_refresh()
    }

    /// Records a partial reply's revision (without a full list).
    /// Counts as applied ONLY when strictly contiguous (`applied_rev > 0 && rev == applied_rev + 1`).
    /// Any gap (`rev > applied_rev + 1`) records `latest_ws_rev` so a coalesced quiet refresh runs.
    /// Replies without a revision (`None`) leave `applied_rev` untouched so WS schedules the refresh.
    pub fn record_partial_revision(&mut self, partial_rev: Option<i64>) {
        let Some(r) = partial_rev.filter(|&v| v > 0) else {
            return;
        };
        if self.applied_rev > 0 && r == self.applied_rev + 1 {
            self.applied_rev = r;
            self.latest_ws_rev = self.latest_ws_rev.max(r);
        } else if r > self.applied_rev {
            self.latest_ws_rev = self.latest_ws_rev.max(r);
        }
    }

    /// Finishes one local mutation (`in_flight -= 1`), applying `partial_rev` only if contiguous.
    /// Returns `true` when a coalesced quiet refresh should now be scheduled.
    pub fn finish_local_partial_mutation(&mut self, partial_rev: Option<i64>) -> bool {
        self.in_flight = self.in_flight.saturating_sub(1);
        self.record_partial_revision(partial_rev);
        self.should_execute_coalesced_refresh()
    }

    /// Ends a batched local mutation (`in_flight -= 1`) whose per-item revisions (if any) were
    /// already passed to `record_partial_revision`. Returns `true` when a refresh should be scheduled.
    pub fn end_in_flight_batch(&mut self) -> bool {
        self.in_flight = self.in_flight.saturating_sub(1);
        self.should_execute_coalesced_refresh()
    }

    /// Evaluates an incoming WebSocket `library_revision` value.
    pub fn on_ws_revision(&mut self, rev: i64) -> RevisionAction {
        if rev <= 0 || rev <= self.latest_ws_rev {
            return RevisionAction::Skip;
        }
        self.latest_ws_rev = rev;
        if rev <= self.applied_rev {
            return RevisionAction::Skip;
        }
        if self.in_flight > 0 {
            return RevisionAction::DeferWhileInFlight;
        }
        RevisionAction::ScheduleQuietRefresh
    }

    /// True when a coalesced refresh timer fires and a refresh is still needed.
    pub fn should_execute_coalesced_refresh(&self) -> bool {
        self.in_flight == 0
            && (self.reschedule_after_local || self.latest_ws_rev > self.applied_rev)
    }
}

/// Fetches enough keyset pages to preserve at least `min_loaded` rows on quiet refresh.
#[allow(clippy::too_many_arguments)]
async fn fetch_library_pages_preserving_count<T>(
    endpoint: &str,
    sort: MusicSort,
    dir: SortDir,
    q: &str,
    favorite: bool,
    genre: Option<&str>,
    composer: Option<&str>,
    bucket: Option<&str>,
    page_limit: u32,
    min_loaded: usize,
) -> Result<MusicLibraryPage<T>, String>
where
    MusicLibraryPage<T>: DeserializeOwned,
{
    let first_url = build_library_query_url(
        endpoint, sort, dir, q, favorite, genre, composer, bucket, None, page_limit,
    );
    let mut page = api_get::<MusicLibraryPage<T>>(&first_url)
        .await
        .map_err(|e| e.message)?;
    let target = min_loaded.max(page_limit as usize);
    let mut seen_cursors = HashSet::new();
    while page.items.len() < target {
        let Some(cur) = page.next_cursor.clone() else {
            break;
        };
        if cur.is_empty() || !seen_cursors.insert(cur.clone()) {
            break;
        }
        let next_url = build_library_query_url(
            endpoint,
            sort,
            dir,
            q,
            favorite,
            genre,
            composer,
            bucket,
            Some(&cur),
            page_limit,
        );
        let next = api_get::<MusicLibraryPage<T>>(&next_url)
            .await
            .map_err(|e| e.message)?;
        page.total = next.total;
        page.items.extend(next.items);
        page.next_cursor = next.next_cursor;
    }
    Ok(page)
}

/// Optional columns in the desktop Songs table (Title is always visible).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SongColumns {
    pub artist: bool,
    pub album: bool,
    pub genre: bool,
    pub time: bool,
    pub plays: bool,
    pub added: bool,
    pub favorite: bool,
    pub rating: bool,
}

impl Default for SongColumns {
    fn default() -> Self {
        Self {
            artist: true,
            album: true,
            genre: false,
            time: true,
            plays: false,
            added: false,
            favorite: true,
            rating: false,
        }
    }
}

impl SongColumns {
    fn to_storage_str(self) -> String {
        let mut parts = Vec::new();
        if self.artist {
            parts.push("artist");
        }
        if self.album {
            parts.push("album");
        }
        if self.genre {
            parts.push("genre");
        }
        if self.time {
            parts.push("time");
        }
        if self.plays {
            parts.push("plays");
        }
        if self.added {
            parts.push("added");
        }
        if self.favorite {
            parts.push("favorite");
        }
        if self.rating {
            parts.push("rating");
        }
        parts.join(",")
    }

    fn from_storage_str(raw: &str) -> Self {
        let set: HashSet<&str> = raw.split(',').map(str::trim).collect();
        Self {
            artist: set.contains("artist"),
            album: set.contains("album"),
            genre: set.contains("genre"),
            time: set.contains("time"),
            plays: set.contains("plays"),
            added: set.contains("added"),
            favorite: set.contains("favorite"),
            rating: set.contains("rating"),
        }
    }
}

fn read_storage(key: &str) -> Option<String> {
    web_sys::window()?
        .local_storage()
        .ok()
        .flatten()?
        .get_item(key)
        .ok()
        .flatten()
}

fn write_storage(key: &str, val: &str) {
    if let Some(st) = web_sys::window()
        .and_then(|w| w.local_storage().ok())
        .flatten()
    {
        let _ = st.set_item(key, val);
    }
}

pub fn load_saved_categories() -> Vec<(LibraryCategory, bool)> {
    let default: Vec<(LibraryCategory, bool)> = LibraryCategory::DEFAULT_ORDER
        .into_iter()
        .map(|c| (c, true))
        .collect();
    let Some(raw) = read_storage(STORAGE_KEY_CATEGORIES) else {
        return default;
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for entry in raw.split(',') {
        let Some((k, flag)) = entry.split_once(':') else {
            continue;
        };
        if let Some(cat) = LibraryCategory::parse(k) {
            if seen.insert(cat) {
                out.push((cat, flag != "0"));
            }
        }
    }
    for cat in LibraryCategory::DEFAULT_ORDER {
        if seen.insert(cat) {
            out.push((cat, true));
        }
    }
    if out.iter().all(|(_, v)| !*v) {
        return default;
    }
    out
}

pub fn save_categories(list: &[(LibraryCategory, bool)]) {
    let encoded: Vec<String> = list
        .iter()
        .map(|(cat, vis)| format!("{}:{}", cat.key(), if *vis { "1" } else { "0" }))
        .collect();
    write_storage(STORAGE_KEY_CATEGORIES, &encoded.join(","));
}

fn load_song_columns() -> SongColumns {
    read_storage(STORAGE_KEY_SONG_COLUMNS)
        .map(|raw| SongColumns::from_storage_str(&raw))
        .unwrap_or_default()
}

fn save_song_columns(cols: SongColumns) {
    write_storage(STORAGE_KEY_SONG_COLUMNS, &cols.to_storage_str());
}

/// The element that scrolls the page.
fn page_scroller() -> Option<web_sys::Element> {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id("main-content"))
}

/// How far the top of `el` has moved up out of the visible part of the page.
fn px_scrolled_past(el: &web_sys::Element) -> f64 {
    let visible_top = page_scroller()
        .map(|page| page.get_bounding_client_rect().top())
        .unwrap_or(0.0)
        .max(0.0);
    (visible_top - el.get_bounding_client_rect().top()).max(0.0)
}

/// Builds a validated query URL for `/api/hub/music/library/{endpoint}`.
#[allow(clippy::too_many_arguments)]
pub fn build_library_query_url(
    endpoint: &str,
    sort: MusicSort,
    dir: SortDir,
    q: &str,
    favorite_only: bool,
    genre: Option<&str>,
    composer: Option<&str>,
    bucket: Option<&str>,
    cursor: Option<&str>,
    limit: u32,
) -> String {
    let mut url = format!(
        "/api/hub/music/library/{endpoint}?sort={}&dir={}&limit={limit}",
        sort.as_str(),
        dir.as_str()
    );
    let q_trim = q.trim();
    if !q_trim.is_empty() {
        url.push_str("&q=");
        url.push_str(&encode_uri_component(q_trim));
    }
    if favorite_only {
        url.push_str("&favorite=1");
    }
    if let Some(g) = genre.map(str::trim).filter(|s| !s.is_empty()) {
        url.push_str("&genre=");
        url.push_str(&encode_uri_component(g));
    }
    if let Some(c) = composer.map(str::trim).filter(|s| !s.is_empty()) {
        url.push_str("&composer=");
        url.push_str(&encode_uri_component(c));
    }
    if let Some(b) = bucket.map(str::trim).filter(|s| !s.is_empty()) {
        url.push_str("&bucket=");
        url.push_str(&encode_uri_component(b));
    }
    if let Some(cur) = cursor.filter(|s| !s.is_empty()) {
        url.push_str("&cursor=");
        url.push_str(&encode_uri_component(cur));
    }
    url
}

/// Builds the full-library queue URL (`/api/hub/music/library/songs/queue`) used by Songs
/// Play and Shuffle so queues pull from the entire filtered library (up to 1,000 tracks)
/// instead of only the currently loaded page.
#[allow(clippy::too_many_arguments)]
pub fn build_library_songs_queue_url(
    sort: MusicSort,
    dir: SortDir,
    q: &str,
    favorite_only: bool,
    genre: Option<&str>,
    composer: Option<&str>,
    bucket: Option<&str>,
    shuffle: bool,
    limit: u32,
) -> String {
    let mut url = format!(
        "/api/hub/music/library/songs/queue?sort={}&dir={}&limit={limit}",
        sort.as_str(),
        dir.as_str()
    );
    if shuffle {
        url.push_str("&shuffle=1");
    }
    let q_trim = q.trim();
    if !q_trim.is_empty() {
        url.push_str("&q=");
        url.push_str(&encode_uri_component(q_trim));
    }
    if favorite_only {
        url.push_str("&favorite=1");
    }
    if let Some(g) = genre.map(str::trim).filter(|s| !s.is_empty()) {
        url.push_str("&genre=");
        url.push_str(&encode_uri_component(g));
    }
    if let Some(c) = composer.map(str::trim).filter(|s| !s.is_empty()) {
        url.push_str("&composer=");
        url.push_str(&encode_uri_component(c));
    }
    if let Some(b) = bucket.map(str::trim).filter(|s| !s.is_empty()) {
        url.push_str("&bucket=");
        url.push_str(&encode_uri_component(b));
    }
    url
}

fn read_section_pref(
    section_key: &str,
    default_sort: MusicSort,
    default_dir: SortDir,
) -> MusicSectionPref {
    music_ctx()
        .and_then(|m| {
            m.prefs
                .with_untracked(|env| env.prefs.section_prefs.get(section_key).cloned())
        })
        .unwrap_or(MusicSectionPref {
            view: MusicLibraryViewMode::Grid,
            sort: default_sort,
            dir: default_dir,
        })
}

fn persist_section_pref(
    section_key: &'static str,
    view: MusicLibraryViewMode,
    sort: MusicSort,
    dir: SortDir,
) {
    if let Some(m) = music_ctx() {
        m.update_prefs(|p| {
            p.section_prefs.insert(
                section_key.to_string(),
                MusicSectionPref { view, sort, dir },
            );
        });
    }
}

// =============================================================================================
// A–Z Jump Index Bar
// =============================================================================================

const AZ_LETTERS: [&str; 27] = [
    "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P", "Q", "R", "S",
    "T", "U", "V", "W", "X", "Y", "Z", "#",
];

/// Why a page did not load, in one plain sentence.
fn load_failed_text(err: &str) -> &'static str {
    if err.to_ascii_lowercase().contains("not found") {
        "It was deleted, or you no longer have access to it."
    } else {
        "McHub did not answer. Please try again in a moment."
    }
}

/// What a page of the Library shows when its content did not arrive: the offline notice without a
/// network, otherwise what is missing and "Try again".
#[component]
pub(crate) fn LibraryLoadFailed(
    #[prop(into)] what: String,
    /// The server's answer, to tell a deleted page from a failed one.
    #[prop(default = String::new(), into)]
    err: String,
    on_retry: Callback<()>,
) -> impl IntoView {
    let online = use_online_signal();
    let what = StoredValue::new(what);
    let message = load_failed_text(&err);
    view! {
        <Show when=move || online.get() fallback=|| view! { <MusicOffline /> }>
            <MusicLoadFailed
                what=what.get_value()
                message=message
                on_retry=on_retry
            />
        </Show>
    }
}

/// Letters to jump to in a long list. Hidden on phones and in lists of up to 60 entries.
#[component]
fn AzJumpBar(
    buckets: Signal<Vec<(String, u32)>>,
    active: RwSignal<Option<String>>,
) -> impl IntoView {
    let needed = Memo::new(move |_| {
        active.with(Option::is_some)
            || buckets.with(|list| list.iter().map(|(_, n)| n).sum::<u32>()) > AZ_BAR_MIN_ITEMS
    });
    view! {
        <Show when=move || needed.get()>
        <div
            class="mu-az-bar"
            role="navigation"
            aria-label="Jump by letter"
        >
            <button
                type="button"
                class=move || {
                    if active.with(Option::is_none) {
                        "mu-az-btn mu-az-btn--active"
                    } else {
                        "mu-az-btn"
                    }
                }
                aria-pressed=move || active.with(Option::is_none).to_string()
                on:click=move |_| active.set(None)
            >
                "All"
            </button>
            {move || {
                let map: HashMap<String, u32> = buckets.get().into_iter().collect();
                let cur = active.get();
                AZ_LETTERS
                    .into_iter()
                    .map(|letter| {
                        let cnt = map.get(letter).copied().unwrap_or(0);
                        let is_active = cur.as_deref() == Some(letter);
                        let l_owned = letter.to_string();
                        let cls = if is_active {
                            "mu-az-btn mu-az-btn--active"
                        } else if cnt == 0 {
                            "mu-az-btn mu-az-btn--empty"
                        } else {
                            "mu-az-btn"
                        };
                        view! {
                            <button
                                type="button"
                                class=cls
                                disabled=cnt == 0 && !is_active
                                title=format!("{letter} ({cnt})")
                                aria-label=format!("Filter by {letter}, {cnt} items")
                                aria-pressed=is_active.to_string()
                                on:click=move |_| {
                                    active.update(|slot| {
                                        if slot.as_deref() == Some(l_owned.as_str()) {
                                            *slot = None;
                                        } else {
                                            *slot = Some(l_owned.clone());
                                        }
                                    });
                                }
                            >
                                {letter}
                            </button>
                        }
                    })
                    .collect_view()
            }}
        </div>
        </Show>
    }
}

/// Phone-only Filters & Sort toggle button mirroring McHub's own Library (`mh-lib-filters-btn`).
/// Hidden on desktop (`>= 720px`), where the filter/sort toolbar stays visible inline.
#[component]
pub fn LibraryFiltersToggle(
    open: RwSignal<bool>,
    active_count: Signal<usize>,
    panel_id: &'static str,
) -> impl IntoView {
    view! {
        <button
            type="button"
            class="af-v2-btn mu-lib-filters-btn"
            aria-expanded=move || open.get().to_string()
            aria-controls=panel_id
            aria-label=move || match active_count.get() {
                0 => "Filters and sorting".to_string(),
                n => format!("Filters and sorting, {n} active"),
            }
            on:click=move |_| open.update(|v| *v = !*v)
        >
            <Icon name=IconName::SlidersHorizontal class="af-icon--sm" />
            <span>"Filters"</span>
            {move || {
                let n = active_count.get();
                (n > 0).then(|| view! { <span class="mu-lib-filters-count">{n}</span> })
            }}
            <Icon name=IconName::ChevronDown class="af-icon--sm mu-lib-filters-chevron" />
        </button>
    }
}

/// The field that narrows a list, with the sign that every other search field has.
#[component]
pub fn LibraryFilterField(
    #[prop(into)] placeholder: String,
    #[prop(into)] label: String,
    value: RwSignal<String>,
) -> impl IntoView {
    view! {
        <span class="mu-lib-filter-input">
            <Icon name=IconName::Search class="af-icon--sm" />
            <input
                type="search"
                class="af-v2-input"
                placeholder=placeholder
                aria-label=label
                prop:value=move || value.get()
                on:input=move |ev| value.set(event_target_value(&ev))
            />
        </span>
    }
}

// =============================================================================================
// Main Library Route Container (`/music/library[/section]`)
// =============================================================================================

#[component]
pub fn MusicLibraryPageView(section: String) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();
    let sec = StoredValue::new(if section.trim().is_empty() {
        "recent".to_string()
    } else {
        section
    });

    // Shared sidebar & Library chrome state
    let categories = RwSignal::new(load_saved_categories());
    let editing_categories = RwSignal::new(false);
    let side = library_side();
    let (pins, folders, playlists) = (side.pins, side.folders, side.playlists);
    let playlists_loading = RwSignal::new(!side.playlists_loaded.get_untracked());
    let playlists_err = RwSignal::new(None::<String>);
    let (has_genres, has_composers) = (side.has_genres, side.has_composers);
    let chrome_reload = RwSignal::new(0u64);
    let view_reload = RwSignal::new(0u64);

    // Modals shared across all Library sections
    let new_pl_open = RwSignal::new(false);
    let new_pl_folder = RwSignal::new(None::<String>);
    let smart_target = RwSignal::new(None::<SmartEditorTarget>);
    let folder_modal = RwSignal::new(None::<FolderModalMode>);
    let delete_folder_target = RwSignal::new(None::<MusicPlaylistFolder>);
    let pins_modal_open = RwSignal::new(false);
    let import_modal_open = RwSignal::new(false);

    let get_info_tracks = RwSignal::new(Vec::<MusicTrack>::new());
    let replace_track = RwSignal::new(None::<MusicTrack>);

    // Load pins, folders, and playlists for sidebar & views
    Effect::new(move |_| {
        chrome_reload.track();
        if let Some(m) = music {
            let _ = m.library_revision.get();
            let _ = m.playlist_revision.get();
        }
        if !side.playlists_loaded.get_untracked() {
            playlists_loading.set(true);
            playlists_err.set(None);
        }
        side.load_kinds();
        spawn_local(async move {
            if let Ok(p) = api_get::<Vec<MusicPin>>("/api/hub/music/pins").await {
                let _ = pins.try_set(p);
            }
            if let Ok(f) = api_get::<Vec<MusicPlaylistFolder>>("/api/hub/music/folders").await {
                let _ = folders.try_set(f);
            }
            match api_get::<Vec<MusicPlaylistSummary>>("/api/hub/music/playlists").await {
                Ok(pl) => {
                    side.set_playlists(pl);
                    let _ = playlists_err.try_set(None);
                    let _ = playlists_loading.try_set(false);
                }
                Err(e) => {
                    if side.playlists_loaded.try_get_untracked() == Some(false) {
                        let _ = playlists_err.try_set(Some(e.message));
                    }
                    let _ = side.playlists_settled.try_set(true);
                    let _ = playlists_loading.try_set(false);
                }
            }
        });
    });

    let toggle_cat = Callback::new(move |cat: LibraryCategory| {
        let cur_sec = sec.get_value();
        let hg = has_genres.get_untracked();
        let hc = has_composers.get_untracked();
        categories.update(|list| {
            if toggle_category_in_order(list, cat, hg, hc, &cur_sec) {
                save_categories(list);
            }
        });
    });

    let move_cat = Callback::new(move |(cat, delta): (LibraryCategory, i32)| {
        let cur_sec = sec.get_value();
        let hg = has_genres.get_untracked();
        let hc = has_composers.get_untracked();
        categories.update(|list| {
            if move_category_in_order(list, cat, delta, hg, hc, &cur_sec) {
                save_categories(list);
            }
        });
    });

    let current_sec = sec.get_value();
    let is_home = current_sec == "recent";

    view! {
        <div class="mu-lib-shell">
            <LibraryDesktopSidebar
                active_section=Signal::derive(move || sec.get_value())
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
                // Mobile back-to-Library-home link on sub-sections
                {(!is_home).then(|| view! {
                    <MusicBackLink
                        label="Library"
                        class="mu-lib-mobile-back"
                        on_click=Callback::new(move |()| app.navigate("/music/library"))
                    />
                })}

                {match current_sec.as_str() {
                    "songs" => view! {
                        <SongsLibraryView
                            reload_trigger=Signal::derive(move || view_reload.get())
                            on_get_info=Callback::new(move |list| get_info_tracks.set(list))
                            on_replace=Callback::new(move |t| replace_track.set(Some(t)))
                            on_mutated=Callback::new(move |_| {
                                chrome_reload.update(|v| *v += 1);
                                view_reload.update(|v| *v += 1);
                            })
                        />
                    }.into_any(),
                    "albums" => view! {
                        <AlbumsLibraryView
                            compilations_only=false
                            pins=Signal::derive(move || pins.get())
                            reload_trigger=Signal::derive(move || view_reload.get())
                            on_pins_changed=Callback::new(move |p| pins.set(p))
                        />
                    }.into_any(),
                    "compilations" => view! {
                        <AlbumsLibraryView
                            compilations_only=true
                            pins=Signal::derive(move || pins.get())
                            reload_trigger=Signal::derive(move || view_reload.get())
                            on_pins_changed=Callback::new(move |p| pins.set(p))
                        />
                    }.into_any(),
                    "artists" => view! {
                        <ArtistsLibraryView
                            pins=Signal::derive(move || pins.get())
                            reload_trigger=Signal::derive(move || view_reload.get())
                            on_pins_changed=Callback::new(move |p| pins.set(p))
                            on_get_info=Callback::new(move |list| get_info_tracks.set(list))
                            on_replace=Callback::new(move |t| replace_track.set(Some(t)))
                        />
                    }.into_any(),
                    "playlists" => view! {
                        <PlaylistsLibraryView
                            folders=Signal::derive(move || folders.get())
                            playlists=Signal::derive(move || playlists.get())
                            loading=Signal::derive(move || playlists_loading.get())
                            err_msg=Signal::derive(move || playlists_err.get())
                            on_retry=Callback::new(move |_| chrome_reload.update(|v| *v += 1))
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
                    }.into_any(),
                    "genres" => view! {
                        <GenresOrComposersView
                            is_composers=false
                            reload_trigger=Signal::derive(move || view_reload.get())
                            on_get_info=Callback::new(move |list| get_info_tracks.set(list))
                            on_replace=Callback::new(move |t| replace_track.set(Some(t)))
                        />
                    }.into_any(),
                    "composers" => view! {
                        <GenresOrComposersView
                            is_composers=true
                            reload_trigger=Signal::derive(move || view_reload.get())
                            on_get_info=Callback::new(move |list| get_info_tracks.set(list))
                            on_replace=Callback::new(move |t| replace_track.set(Some(t)))
                        />
                    }.into_any(),
                    _ => view! {
                        <LibraryHomeRecentView
                            categories=Signal::derive(move || categories.get())
                            has_genres=Signal::derive(move || has_genres.get())
                            has_composers=Signal::derive(move || has_composers.get())
                            editing_categories=editing_categories
                            on_toggle_category=toggle_cat
                            on_move_category=move_cat
                            pins=Signal::derive(move || pins.get())
                            playlists=Signal::derive(move || playlists.get())
                            reload_trigger=Signal::derive(move || view_reload.get())
                            on_manage_pins=Callback::new(move |_| pins_modal_open.set(true))
                            on_new_playlist=Callback::new(move |_| {
                                new_pl_folder.set(None);
                                new_pl_open.set(true);
                            })
                            on_new_smart=Callback::new(move |_| {
                                smart_target.set(Some(SmartEditorTarget::Create { default_folder_id: None }));
                            })
                            on_new_folder=Callback::new(move |_| {
                                folder_modal.set(Some(FolderModalMode::Create { parent_id: None }));
                            })
                            on_open_import=Callback::new(move |_| {
                                import_modal_open.set(true);
                            })
                            on_get_info=Callback::new(move |list| get_info_tracks.set(list))
                            on_replace=Callback::new(move |t| replace_track.set(Some(t)))
                        />
                    }.into_any(),
                }}
            </div>

            // Shared Library Modals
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
            <ManagePinsModal
                open=pins_modal_open
                pins=pins
                playlists=Signal::derive(move || playlists.get())
                on_updated=Callback::new(move |_| chrome_reload.update(|v| *v += 1))
            />
            <ImportExportModal
                open=import_modal_open
                initial_tab=Signal::derive(|| ImportExportTab::Import)
                folders=Signal::derive(move || folders.get())
                on_imported=Callback::new(move |_| {
                    chrome_reload.update(|v| *v += 1);
                    view_reload.update(|v| *v += 1);
                })
            />
            <GetInfoModal
                tracks=get_info_tracks
                on_saved=Callback::new(move |_| view_reload.update(|v| *v += 1))
                on_request_replace=Callback::new(move |t| replace_track.set(Some(t)))
            />
            <FindReplacementModal
                track=replace_track
                on_replaced=Callback::new(move |_| view_reload.update(|v| *v += 1))
            />
        </div>
    }
}

// =============================================================================================
// 1. Library Home & Recently Added (Phone home + Desktop overview)
// =============================================================================================

#[component]
#[allow(clippy::too_many_arguments)]
fn LibraryHomeRecentView(
    categories: Signal<Vec<(LibraryCategory, bool)>>,
    has_genres: Signal<bool>,
    has_composers: Signal<bool>,
    editing_categories: RwSignal<bool>,
    on_toggle_category: Callback<LibraryCategory>,
    on_move_category: Callback<(LibraryCategory, i32)>,
    pins: Signal<Vec<MusicPin>>,
    playlists: Signal<Vec<MusicPlaylistSummary>>,
    reload_trigger: Signal<u64>,
    on_manage_pins: Callback<()>,
    on_new_playlist: Callback<()>,
    on_new_smart: Callback<()>,
    on_new_folder: Callback<()>,
    on_open_import: Callback<()>,
    on_get_info: Callback<Vec<MusicTrack>>,
    on_replace: Callback<MusicTrack>,
) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();

    let recent = RwSignal::new(None::<Result<MusicShelfPage, String>>);
    let local_reload = RwSignal::new(0u64);
    let search_q = RwSignal::new(String::new());
    let search_res = RwSignal::new(None::<Result<MusicLibrarySearchResponse, String>>);
    let searching = RwSignal::new(false);
    let search_seq = StoredValue::new(0u64);
    let prefs_menu_open = RwSignal::new(false);

    let recent_seq = StoredValue::new(0u64);
    let recent_fetch_gen = StoredValue::new(0u64);
    let recent_coalesce_trig = RwSignal::new(0u64);
    let recent_rev_gate = StoredValue::new(LibraryRevisionGate::new(
        music
            .map(|m| m.library_revision.get_untracked())
            .unwrap_or(0),
    ));

    let fetch_recent = move || {
        let ws_rev = music
            .map(|m| m.library_revision.get_untracked())
            .unwrap_or(0);
        let gen = recent_fetch_gen
            .try_update_value(|v| {
                *v = v.wrapping_add(1);
                *v
            })
            .unwrap_or(1);
        let _ = recent_rev_gate.try_update_value(LibraryRevisionGate::on_refresh_started);
        spawn_local(async move {
            let res = api_get::<MusicShelfPage>("/api/hub/music/library/recent")
                .await
                .map_err(|e| e.message);
            if recent_fetch_gen.try_get_value() != Some(gen) {
                return;
            }
            if res.is_ok() {
                let follow_up = recent_rev_gate
                    .try_update_value(|g| g.on_full_refresh_completed(ws_rev))
                    .unwrap_or(false);
                if follow_up {
                    let _ = recent_coalesce_trig.try_update(|v| *v = v.wrapping_add(1));
                }
            } else {
                let _ = recent_rev_gate.try_update_value(LibraryRevisionGate::on_refresh_failed);
            }
            let _ = recent.try_set(Some(res));
        });
    };

    let schedule_recent_refresh = move || {
        let seq = recent_seq
            .try_update_value(|s| {
                *s = s.wrapping_add(1);
                *s
            })
            .unwrap_or(1);
        spawn_local(async move {
            TimeoutFuture::new(REVISION_COALESCE_MS).await;
            if recent_seq.try_get_value() == Some(seq)
                && recent_rev_gate
                    .try_with_value(LibraryRevisionGate::should_execute_coalesced_refresh)
                    .unwrap_or(false)
            {
                fetch_recent();
            }
        });
    };

    Effect::new(move |_| {
        reload_trigger.track();
        local_reload.track();
        fetch_recent();
    });

    Effect::new(move |_| {
        if recent_coalesce_trig.get() == 0 {
            return;
        }
        schedule_recent_refresh();
    });

    Effect::new(move |_| {
        let Some(m) = music else {
            return;
        };
        let rev = m.library_revision.get();
        let action = recent_rev_gate
            .try_update_value(|g| g.on_ws_revision(rev))
            .unwrap_or(RevisionAction::Skip);
        if action == RevisionAction::ScheduleQuietRefresh {
            schedule_recent_refresh();
        }
    });

    // Debounced live library search
    Effect::new(move |_| {
        let q = search_q.get();
        let trimmed = q.trim().to_string();
        let seq = search_seq
            .try_update_value(|s| {
                *s = s.wrapping_add(1);
                *s
            })
            .unwrap_or(1);
        if trimmed.is_empty() {
            searching.set(false);
            search_res.set(None);
            return;
        }
        searching.set(true);
        spawn_local(async move {
            TimeoutFuture::new(220).await;
            if search_seq.try_get_value() != Some(seq) {
                return;
            }
            let url = format!(
                "/api/hub/music/library/search?q={}",
                encode_uri_component(&trimmed)
            );
            let res = api_get::<MusicLibrarySearchResponse>(&url)
                .await
                .map_err(|e| e.message);
            if search_seq.try_get_value() == Some(seq) {
                let _ = searching.try_set(false);
                let _ = search_res.try_set(Some(res));
            }
        });
    });

    let prefs_btn_ref = NodeRef::<leptos::html::Button>::new();
    let prefs_placement = RwSignal::new(MenuPlacement::default());
    Effect::new(move |prev: Option<bool>| {
        let is_open = prefs_menu_open.get();
        if is_open && prev != Some(true) {
            if let Some(btn) = prefs_btn_ref.get_untracked() {
                prefs_placement.set(menu_placement(&btn));
            }
        }
        is_open
    });

    let add_favs_to_lib = Memo::new(move |_| {
        music.is_none_or(|m| m.prefs.with(|env| env.prefs.add_favorites_to_library))
    });

    view! {
        <section class="mu-lib-view mu-lib-home-section">
            <MusicPageHeader title="Your Library">
                <div class="mu-lib-head-actions">
                    <button
                        type="button"
                        class="af-v2-btn-primary"
                        on:click=move |_| on_new_playlist.run(())
                    >
                        <Icon name=IconName::Plus class="af-icon--sm" />
                        <span>"New Playlist"</span>
                    </button>
                    <div class="mu-menu-wrap" data-mu-lib-prefs="1" data-mu-track-menu="1">
                        <button
                            node_ref=prefs_btn_ref
                            type="button"
                            class="af-v2-icon-btn"
                            data-variant="ghost"
                            aria-haspopup="menu"
                            aria-expanded=move || prefs_menu_open.get().to_string()
                            aria-label="Library actions and settings"
                            on:click=move |ev| {
                                ev.stop_propagation();
                                prefs_menu_open.update(|v| *v = !*v);
                            }
                            on:keydown=move |ev| {
                                if matches!(ev.key().as_str(), "ArrowDown" | "ArrowUp")
                                    && !prefs_menu_open.get_untracked()
                                {
                                    ev.prevent_default();
                                    ev.stop_propagation();
                                    prefs_menu_open.set(true);
                                }
                            }
                        >
                            <Icon name=IconName::MoreHorizontal class="af-icon--sm" />
                        </button>
                        <Show when=move || prefs_menu_open.get()>
                            <MenuSheetPortal
                                placement=prefs_placement.into()
                                trigger_ref=prefs_btn_ref
                                title="Library"
                                aria_label="Library actions and settings"
                                menu_class="mu-head-menu"
                                on_close=Callback::new(move |()| {
                                    let _ = prefs_menu_open.try_set(false);
                                })
                            >
                                <button
                                    type="button"
                                    class="mh-menu-item"
                                    role="menuitem"
                                    on:click=move |_| {
                                        prefs_menu_open.set(false);
                                        on_new_smart.run(());
                                    }
                                >
                                    <Icon name=IconName::Sparkles class="af-icon--sm" />
                                    <span>"New Smart Playlist"</span>
                                </button>
                                <button
                                    type="button"
                                    class="mh-menu-item"
                                    role="menuitem"
                                    on:click=move |_| {
                                        prefs_menu_open.set(false);
                                        on_new_folder.run(());
                                    }
                                >
                                    <Icon name=IconName::FolderPlus class="af-icon--sm" />
                                    <span>"New Playlist Folder"</span>
                                </button>
                                <button
                                    type="button"
                                    class="mh-menu-item"
                                    role="menuitem"
                                    on:click=move |_| {
                                        prefs_menu_open.set(false);
                                        on_manage_pins.run(());
                                    }
                                >
                                    <Icon name=IconName::Pin class="af-icon--sm" />
                                    <span>"Manage Pins"</span>
                                </button>
                                <button
                                    type="button"
                                    class="mh-menu-item"
                                    role="menuitem"
                                    on:click=move |_| {
                                        prefs_menu_open.set(false);
                                        on_open_import.run(());
                                    }
                                >
                                    <Icon name=IconName::Upload class="af-icon--sm" />
                                    <span>"Import / Export Library"</span>
                                </button>
                                <div class="mh-menu-divider" role="separator"></div>
                                <button
                                    type="button"
                                    class="mh-menu-item"
                                    role="menuitemcheckbox"
                                    aria-checked=move || add_favs_to_lib.get().to_string()
                                    on:click=move |_| {
                                        let next = !add_favs_to_lib.get_untracked();
                                        if let Some(m) = music {
                                            m.update_prefs(|p| p.add_favorites_to_library = next);
                                        }
                                        prefs_menu_open.set(false);
                                        app.show_toast(
                                            "ok",
                                            if next {
                                                "Favoriting songs will also add them to Library."
                                            } else {
                                                "Favoriting songs will no longer auto-add to Library."
                                            },
                                        );
                                    }
                                >
                                    <Icon name=IconName::Heart class="af-icon--sm" />
                                    <span class="mu-lib-menu-grow">"Add Favorites to Library"</span>
                                    <span
                                        class="mh-switch"
                                        class:mh-switch--on=move || add_favs_to_lib.get()
                                        aria-hidden="true"
                                    >
                                        <span class="mh-switch-thumb"></span>
                                    </span>
                                </button>
                            </MenuSheetPortal>
                        </Show>
                    </div>
                </div>
            </MusicPageHeader>

            // Quick Search inside Library
                <div class="mu-lib-search-wrap">
                    <Icon name=IconName::Search class="af-icon--sm mu-lib-search-icon" />
                    <input
                        type="search"
                        class="af-v2-input mu-lib-search-input"
                        placeholder="Find in Library"
                        aria-label="Search your library"
                        prop:value=move || search_q.get()
                        on:input=move |ev| search_q.set(event_target_value(&ev))
                    />
                    <Show when=move || !search_q.with(|s| s.trim().is_empty())>
                        <button
                            type="button"
                            class="af-v2-icon-btn af-v2-icon-btn--sm mu-lib-search-clear"
                            data-variant="ghost"
                            aria-label="Clear library search"
                            on:click=move |_| search_q.set(String::new())
                        >
                            <Icon name=IconName::X class="af-icon--sm" />
                        </button>
                    </Show>
                </div>

            // Search results override normal home when query is non-empty
            {move || {
                if search_q.with(|s| !s.trim().is_empty()) {
                    if searching.get() {
                        return view! { <MusicLoading kind=MusicLoadingKind::Rows /> }.into_any();
                    }
                    return match search_res.get() {
                        None => view! { <MusicLoading kind=MusicLoadingKind::Rows /> }.into_any(),
                        Some(Err(_)) => view! {
                            <LibraryLoadFailed
                                what="your library"
                                on_retry=Callback::new(move |()| search_q.update(|_| ()))
                            />
                        }.into_any(),
                        Some(Ok(resp)) => {
                            let empty = resp.songs.is_empty()
                                && resp.albums.is_empty()
                                && resp.artists.is_empty()
                                && resp.playlists.is_empty();
                            if empty {
                                return view! {
                                    <MusicEmptyState
                                        icon=IconName::Search
                                        title="No matches in your Library"
                                        hint=format!("Nothing in your library is called \"{}\".", resp.query)
                                    >
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            on:click=move |_| {
                                                let q = search_q.get_untracked();
                                                app.navigate(&format!(
                                                    "/music/search?q={}",
                                                    encode_uri_component(&q)
                                                ));
                                            }
                                        >
                                            "Search all of Music"
                                        </button>
                                    </MusicEmptyState>
                                }.into_any();
                            }
                            let all_songs = Arc::new(resp.songs.clone());
                            view! {
                                <div class="mu-lib-sections">
                                    {(!resp.artists.is_empty()).then(|| view! {
                                        <section class="mu-shelf">
                                            <MusicSectionHead title="Artists" />
                                            <div class="mu-shelf-circles">
                                                {resp.artists.into_iter().map(|a| view! {
                                                    <ArtistCard artist=a in_library_route=true />
                                                }).collect_view()}
                                            </div>
                                        </section>
                                    })}
                                    {(!resp.albums.is_empty()).then(|| view! {
                                        <section class="mu-shelf">
                                            <MusicSectionHead title="Albums" />
                                            <div class="mu-shelf-grid">
                                                {resp.albums.into_iter().map(|a| view! {
                                                    <AlbumCard album=a in_library_route=true />
                                                }).collect_view()}
                                            </div>
                                        </section>
                                    })}
                                    {(!resp.playlists.is_empty()).then(|| view! {
                                        <section class="mu-shelf">
                                            <MusicSectionHead title="Playlists" />
                                            <div class="mu-shelf-grid">
                                                {resp.playlists.into_iter().map(|p| view! {
                                                    <PlaylistCard playlist=p />
                                                }).collect_view()}
                                            </div>
                                        </section>
                                    })}
                                    {(!resp.songs.is_empty()).then(|| view! {
                                        <section class="mu-shelf">
                                            <MusicSectionHead title="Songs" />
                                            <div class="mu-track-list">
                                                {resp.songs.into_iter().enumerate().map(|(i, t)| {
                                                    let mk = format!("lib-search:{}:{i}", t.track_ref);
                                                    view! {
                                                        <TrackRow
                                                            track=t
                                                            queue_tracks=all_songs.clone()
                                                            queue_index=i
                                                            queue_source="library:search"
                                                            menu_key=mk
                                                            on_get_info=Callback::new(move |tr| on_get_info.run(vec![tr]))
                                                            on_replace=on_replace
                                                            on_state_change=Callback::new(move |_| local_reload.update(|v| *v += 1))
                                                        />
                                                    }
                                                }).collect_view()}
                                            </div>
                                        </section>
                                    })}
                                </div>
                            }.into_any()
                        }
                    };
                }

                // Normal Library Home view: Pins + Mobile Editable Category List + Recently Added
                let pin_list = pins.get();
                let pls = playlists.get();

                view! {
                    <div class="mu-lib-sections">
                        // Pinned strip on top (phone/tablet only; desktop shows pins once in the sidebar)
                        {(!pin_list.is_empty()).then(|| view! {
                            <section class="mu-shelf mu-lib-home-pins" aria-label="Pinned items">
                                <MusicSectionHead title="Pinned" />
                                <div class="mu-pins-strip">
                                    {pin_list.into_iter().map(|pin| {
                                        let href = pin_href(&pin);
                                        let shape = if pin.kind == MusicPinKind::Artist {
                                            MusicArtworkShape::Circle
                                        } else {
                                            MusicArtworkShape::Square
                                        };
                                        let tiles = if pin.kind == MusicPinKind::Playlist {
                                            pls.iter()
                                                .find(|p| p.id == pin.target_id)
                                                .map(|p| p.cover_arts.clone())
                                                .unwrap_or_default()
                                        } else {
                                            Vec::new()
                                        };
                                        let kind_lbl = match pin.kind {
                                            MusicPinKind::Playlist => "Playlist",
                                            MusicPinKind::Album => "Album",
                                            MusicPinKind::Artist => "Artist",
                                            MusicPinKind::Track => "Song",
                                        };
                                        let current = pin_is_current(&pin);
                                        view! {
                                            <button
                                                type="button"
                                                class="mu-pin-card"
                                                class=("mu-br-card--active", move || current.get())
                                                on:click=move |_| app.navigate(&href)
                                            >
                                                <MusicArtwork
                                                    art=pin.art.clone()
                                                    tiles=tiles
                                                    alt=pin.title.clone()
                                                    size=38
                                                    shape=shape
                                                    thumb=true
                                                />
                                                <span class="mu-pin-copy">
                                                    <span class="mu-card-title">{pin.title}</span>
                                                    <span class="mu-card-sub">
                                                        {pin.subtitle.unwrap_or_else(|| kind_lbl.to_string())}
                                                    </span>
                                                </span>
                                                <PinPlayingMark current=current disc=true />
                                            </button>
                                        }
                                    }).collect_view()}
                                </div>
                            </section>
                        })}

                        // Phone-first Apple Music iOS Library Home category list (editable!)
                        <section class="mu-lib-mobile-home" aria-label="Library categories">
                            <MusicSectionHead title="Browse Library">
                                <button
                                    type="button"
                                    class="mu-lib-side-action"
                                    on:click=move |_| editing_categories.update(|v| *v = !*v)
                                >
                                    {move || if editing_categories.get() { "Done" } else { "Edit" }}
                                </button>
                            </MusicSectionHead>
                            <div class="mu-lib-mobile-list">
                                {move || {
                                    let edit_mode = editing_categories.get();
                                    let raw_list = categories.get();
                                    let available = filter_available_categories(
                                        &raw_list,
                                        has_genres.get(),
                                        has_composers.get(),
                                        "recent",
                                    );
                                    let filtered: Vec<_> = available
                                        .into_iter()
                                        .filter(|(c, vis)| *c != LibraryCategory::Recent && (edit_mode || *vis))
                                        .collect();
                                    let total = filtered.len();
                                    filtered.into_iter().enumerate().map(|(idx, (cat, visible))| {
                                        if edit_mode {
                                            view! {
                                                <div class="mu-lib-mobile-row mu-lib-mobile-row--edit">
                                                    <label class="mu-checkbox-label mu-lib-side-edit-check">
                                                        <input
                                                            type="checkbox"
                                                            prop:checked=visible
                                                            on:change=move |_| on_toggle_category.run(cat)
                                                        />
                                                        <Icon name=cat.icon() class="af-icon--sm mu-lib-cat-icon" />
                                                        <span>{cat.label()}</span>
                                                    </label>
                                                    <span class="mu-lib-side-edit-arrows">
                                                        <button
                                                            type="button"
                                                            class="af-v2-icon-btn"
                                                            data-variant="ghost"
                                                            aria-label=format!("Move {} up", cat.label())
                                                            disabled=idx == 0
                                                            on:click=move |_| on_move_category.run((cat, -1))
                                                        >
                                                            <Icon name=IconName::ArrowUp class="af-icon--sm" />
                                                        </button>
                                                        <button
                                                            type="button"
                                                            class="af-v2-icon-btn"
                                                            data-variant="ghost"
                                                            aria-label=format!("Move {} down", cat.label())
                                                            disabled={idx + 1 >= total}
                                                            on:click=move |_| on_move_category.run((cat, 1))
                                                        >
                                                            <Icon name=IconName::ArrowDown class="af-icon--sm" />
                                                        </button>
                                                    </span>
                                                </div>
                                            }.into_any()
                                        } else {
                                            view! {
                                                <button
                                                    type="button"
                                                    class="mu-lib-mobile-row"
                                                    on:click=move |_| app.navigate(cat.path())
                                                >
                                                    <Icon name=cat.icon() class="af-icon--sm mu-lib-cat-icon" />
                                                    <span class="mu-lib-mobile-row-label">{cat.label()}</span>
                                                    <Icon name=IconName::ChevronRight class="af-icon--sm mu-lib-mobile-chev" />
                                                </button>
                                            }.into_any()
                                        }
                                    }).collect_view()
                                }}
                            </div>
                        </section>

                        // Recently Added shelves
                        {match recent.get() {
                            None => view! { <MusicLoading kind=MusicLoadingKind::Grid /> }.into_any(),
                            Some(Err(_)) => view! {
                                <LibraryLoadFailed
                                    what="your library"
                                    on_retry=Callback::new(move |_| local_reload.update(|v| *v += 1))
                                />
                            }.into_any(),
                            Some(Ok(page)) => {
                                let mut recent_albums = Vec::new();
                                let mut recent_songs = Vec::new();
                                let mut recent_pls = Vec::new();
                                for shelf in page.shelves {
                                    for item in shelf.items {
                                        match item {
                                            MusicItem::Album(a) => recent_albums.push(a),
                                            MusicItem::Track(t) | MusicItem::Video(t) => recent_songs.push(t),
                                            MusicItem::Playlist(p) => recent_pls.push(p),
                                            _ => {}
                                        }
                                    }
                                }
                                if recent_albums.is_empty() && recent_songs.is_empty() && recent_pls.is_empty() {
                                    return view! {
                                        <MusicEmptyState
                                            icon=IconName::Music
                                            title="Your library is empty"
                                            hint="Songs, albums and playlists you add are kept here."
                                        >
                                            <button
                                                type="button"
                                                class="af-v2-btn-primary"
                                                on:click=move |_| app.navigate("/music/search")
                                            >
                                                "Find Music"
                                            </button>
                                        </MusicEmptyState>
                                    }.into_any();
                                }
                                let all_recent_songs = Arc::new(recent_songs.clone());
                                view! {
                                    <>
                                        {(!recent_albums.is_empty()).then(|| view! {
                                            <section class="mu-shelf">
                                                <MusicSectionHead title="Recently Added" href="/music/library/albums" />
                                                <div class="mu-shelf-grid mu-shelf-grid--rows-2">
                                                    {recent_albums.into_iter().take(12).map(|a| view! {
                                                        <AlbumCard album=a in_library_route=true />
                                                    }).collect_view()}
                                                </div>
                                            </section>
                                        })}

                                        {(!recent_pls.is_empty()).then(|| view! {
                                            <section class="mu-shelf">
                                                <MusicSectionHead title="Recently Updated Playlists" href="/music/library/playlists" />
                                                <div class="mu-shelf-grid mu-shelf-grid--rows-1">
                                                    {recent_pls.into_iter().take(6).map(|p| view! {
                                                        <PlaylistCard playlist=p />
                                                    }).collect_view()}
                                                </div>
                                            </section>
                                        })}

                                        {(!recent_songs.is_empty()).then(|| view! {
                                            <section class="mu-shelf">
                                                <MusicSectionHead title="Recently Added Songs" href="/music/library/songs" />
                                                <div class="mu-track-list">
                                                    {recent_songs.into_iter().take(10).enumerate().map(|(i, t)| {
                                                        let mk = format!("lib-rec:{}:{i}", t.track_ref);
                                                        view! {
                                                            <TrackRow
                                                                track=t
                                                                queue_tracks=all_recent_songs.clone()
                                                                queue_index=i
                                                                queue_source="library:recent"
                                                                menu_key=mk
                                                                on_get_info=Callback::new(move |tr| on_get_info.run(vec![tr]))
                                                                on_replace=on_replace
                                                                on_state_change=Callback::new(move |_| local_reload.update(|v| *v += 1))
                                                            />
                                                        }
                                                    }).collect_view()}
                                                </div>
                                            </section>
                                        })}
                                    </>
                                }.into_any()
                            }
                        }}
                    </div>
                }.into_any()
            }}
        </section>
    }
}

// =============================================================================================
// 2. Virtualised Dense Sortable Songs Table (Desktop) + Rows (Phone)
// =============================================================================================

#[component]
fn SongsLibraryView(
    reload_trigger: Signal<u64>,
    on_get_info: Callback<Vec<MusicTrack>>,
    on_replace: Callback<MusicTrack>,
    on_mutated: Callback<()>,
) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();

    let saved = read_section_pref("songs", MusicSort::Title, SortDir::Asc);
    let sort = RwSignal::new(saved.sort);
    let dir = RwSignal::new(saved.dir);
    let prefs_hydrated = StoredValue::new(music.is_some_and(|m| m.prefs_loaded.get_untracked()));
    Effect::new(move |_| {
        let Some(m) = music else {
            return;
        };
        if !m.prefs_loaded.get() || prefs_hydrated.try_get_value().unwrap_or(true) {
            return;
        }
        let _ = prefs_hydrated.try_set_value(true);
        let p = read_section_pref("songs", MusicSort::Title, SortDir::Asc);
        if sort.try_get_untracked() != Some(p.sort) {
            let _ = sort.try_set(p.sort);
        }
        if dir.try_get_untracked() != Some(p.dir) {
            let _ = dir.try_set(p.dir);
        }
    });
    let filter_q = RwSignal::new(String::new());
    let debounced_q = RwSignal::new(String::new());
    let favorite_only = RwSignal::new(false);
    let active_genre = RwSignal::new(None::<String>);
    let active_bucket = RwSignal::new(None::<String>);
    let cols = RwSignal::new(load_song_columns());
    let col_menu_open = RwSignal::new(false);
    let filters_open = RwSignal::new(false);
    let active_filter_count = Signal::derive(move || {
        usize::from(filter_q.with(|q| !q.trim().is_empty()))
            + usize::from(favorite_only.get())
            + usize::from(active_genre.with(Option::is_some))
            + usize::from(sort.get() != MusicSort::Title || dir.get() != SortDir::Asc)
    });

    // Virtualised list state
    let items = RwSignal::new(Vec::<MusicTrack>::new());
    let total_count = RwSignal::new(0u64);
    let buckets = RwSignal::new(Vec::<(String, u32)>::new());
    let next_cursor = RwSignal::new(None::<String>);
    let loading = RwSignal::new(true);
    let loading_more = RwSignal::new(false);
    let err_msg = RwSignal::new(None::<String>);
    let fetch_gen = StoredValue::new(0u64);
    let rev_gate = StoredValue::new(LibraryRevisionGate::new(
        music
            .map(|m| m.library_revision.get_untracked())
            .unwrap_or(0),
    ));
    let coalesce_seq = StoredValue::new(0u64);
    let coalesce_trig = RwSignal::new(0u64);
    let last_reload_trigger = StoredValue::new(reload_trigger.get_untracked());

    // The table is as long as the list and scrolls with the page; only rows near the screen exist.
    let table_ref = NodeRef::<leptos::html::Div>::new();
    let scroll_top = RwSignal::new(0.0f64);
    let viewport_h = RwSignal::new(900.0f64);
    let measure_scroll = move || {
        let Some(el) = table_ref.try_get_untracked().flatten() else {
            return;
        };
        let _ = scroll_top.try_set(px_scrolled_past(&el));
        if let Some(h) = web_sys::window()
            .and_then(|w| w.inner_height().ok())
            .and_then(|v| v.as_f64())
        {
            if (viewport_h.try_get_untracked().unwrap_or(h) - h).abs() > 4.0 {
                let _ = viewport_h.try_set(h);
            }
        }
    };

    // Multi-select state
    let selection = RwSignal::new(SelectionState::default());
    let bulk_busy = RwSignal::new(false);
    let queue_busy = RwSignal::new(false);

    // Play or Shuffle over the WHOLE filtered library (up to 1,000 tracks) via server queue query.
    let play_full_library = move |shuffle: bool| {
        let Some(m) = music else {
            return;
        };
        if queue_busy.try_get_untracked().unwrap_or(false) {
            return;
        }
        let s = sort.get_untracked();
        let d = dir.get_untracked();
        let q = debounced_q.get_untracked();
        let fav = favorite_only.get_untracked();
        let g = active_genre.get_untracked();
        let b = active_bucket.get_untracked();
        let url = build_library_songs_queue_url(
            s,
            d,
            &q,
            fav,
            g.as_deref(),
            None,
            b.as_deref(),
            shuffle,
            mchub_models::MUSIC_QUEUE_MAX_ITEMS as u32,
        );
        queue_busy.set(true);
        let ticket = m.unlock_for_upcoming_play();
        spawn_local(async move {
            let res = api_get::<Vec<MusicTrack>>(&url).await;
            let _ = queue_busy.try_set(false);
            if !m.is_play_wanted(ticket) {
                return;
            }
            match res {
                Ok(tracks) => {
                    if shuffle {
                        m.shuffle_play(tracks, "library:songs");
                    } else {
                        m.play_now(tracks, 0, "library:songs");
                    }
                }
                Err(e) => app.show_toast("bad", &e.message),
            }
        });
    };

    // Start of any local change bumps fetch_gen so an in-flight quiet refresh cannot overwrite it.
    let start_local_mutation = move || {
        let _ = fetch_gen.try_update_value(|v| *v = v.wrapping_add(1));
        let _ = rev_gate.try_update_value(LibraryRevisionGate::begin_local_mutation);
    };

    // Debounce search filter input
    let q_seq = StoredValue::new(0u64);
    Effect::new(move |_| {
        let q = filter_q.get();
        let seq = q_seq
            .try_update_value(|s| {
                *s = s.wrapping_add(1);
                *s
            })
            .unwrap_or(1);
        spawn_local(async move {
            TimeoutFuture::new(220).await;
            if q_seq.try_get_value() == Some(seq)
                && debounced_q
                    .try_with_untracked(|cur| cur != &q)
                    .unwrap_or(false)
            {
                let _ = debounced_q.try_set(q);
            }
        });
    });

    // Quiet refresh: preserves scroll position, selection (remapped by track_ref), and loaded row count.
    let run_quiet_refresh = move || {
        let Some(s) = sort.try_get_untracked() else {
            return;
        };
        let Some(d) = dir.try_get_untracked() else {
            return;
        };
        let Some(q) = debounced_q.try_get_untracked() else {
            return;
        };
        let Some(fav) = favorite_only.try_get_untracked() else {
            return;
        };
        let Some(g) = active_genre.try_get_untracked() else {
            return;
        };
        let Some(b) = active_bucket.try_get_untracked() else {
            return;
        };
        let prev_loaded = items.try_with_untracked(Vec::len).unwrap_or(0);
        let ws_rev = music
            .and_then(|m| m.library_revision.try_get_untracked())
            .unwrap_or(0);
        let gen = fetch_gen
            .try_update_value(|v| {
                *v = v.wrapping_add(1);
                *v
            })
            .unwrap_or(1);
        let _ = rev_gate.try_update_value(LibraryRevisionGate::on_refresh_started);

        spawn_local(async move {
            match fetch_library_pages_preserving_count::<MusicTrack>(
                "songs",
                s,
                d,
                &q,
                fav,
                g.as_deref(),
                None,
                b.as_deref(),
                SONGS_PAGE_LIMIT,
                prev_loaded,
            )
            .await
            {
                Ok(page) => {
                    if fetch_gen.try_get_value() != Some(gen) {
                        return;
                    }
                    let old_refs: Vec<String> = items
                        .try_with_untracked(|l| l.iter().map(|t| t.track_ref.clone()).collect())
                        .unwrap_or_default();
                    let new_refs: Vec<String> =
                        page.items.iter().map(|t| t.track_ref.clone()).collect();
                    let _ = selection.try_update(|sel| {
                        *sel = sel.remap_by_keys(&old_refs, &new_refs);
                    });
                    let _ = total_count.try_set(page.total);
                    let _ = buckets.try_set(page.buckets);
                    let _ = next_cursor.try_set(page.next_cursor);
                    let _ = items.try_set(page.items);
                    let _ = err_msg.try_set(None);
                    let _ = loading.try_set(false);
                    let follow_up = rev_gate
                        .try_update_value(|gate| gate.on_full_refresh_completed(ws_rev))
                        .unwrap_or(false);
                    if follow_up {
                        let _ = coalesce_trig.try_update(|v| *v = v.wrapping_add(1));
                    }
                }
                Err(msg) => {
                    if fetch_gen.try_get_value() != Some(gen) {
                        return;
                    }
                    let _ = rev_gate.try_update_value(LibraryRevisionGate::on_refresh_failed);
                    if items.try_with_untracked(Vec::is_empty).unwrap_or(false) {
                        let _ = err_msg.try_set(Some(msg));
                    }
                    let _ = loading.try_set(false);
                }
            }
        });
    };

    let schedule_coalesced_refresh = move || {
        let seq = coalesce_seq
            .try_update_value(|s| {
                *s = s.wrapping_add(1);
                *s
            })
            .unwrap_or(1);
        spawn_local(async move {
            TimeoutFuture::new(REVISION_COALESCE_MS).await;
            if coalesce_seq.try_get_value() == Some(seq)
                && rev_gate
                    .try_with_value(LibraryRevisionGate::should_execute_coalesced_refresh)
                    .unwrap_or(false)
            {
                run_quiet_refresh();
            }
        });
    };

    Effect::new(move |_| {
        if coalesce_trig.get() == 0 {
            return;
        }
        schedule_coalesced_refresh();
    });

    // 1. Query-change effect: ONLY query parameters reset scroll & selection and fetch page 1.
    Effect::new(move |_| {
        let s = sort.get();
        let d = dir.get();
        let q = debounced_q.get();
        let fav = favorite_only.get();
        let g = active_genre.get();
        let b = active_bucket.get();
        let ws_rev = music
            .map(|m| m.library_revision.get_untracked())
            .unwrap_or(0);

        let gen = fetch_gen
            .try_update_value(|v| {
                *v = v.wrapping_add(1);
                *v
            })
            .unwrap_or(1);
        let _ = rev_gate.try_update_value(LibraryRevisionGate::on_refresh_started);

        loading.set(true);
        err_msg.set(None);
        selection.update(SelectionState::clear);
        if let Some(el) = table_ref.get_untracked() {
            let past = px_scrolled_past(&el);
            if past > 0.0 {
                if let Some(page) = page_scroller() {
                    page.set_scroll_top(page.scroll_top() - past.ceil() as i32);
                }
            }
        }
        scroll_top.set(0.0);

        let url = build_library_query_url(
            "songs",
            s,
            d,
            &q,
            fav,
            g.as_deref(),
            None,
            b.as_deref(),
            None,
            SONGS_PAGE_LIMIT,
        );
        spawn_local(async move {
            match api_get::<MusicLibraryPage<MusicTrack>>(&url).await {
                Ok(page) => {
                    if fetch_gen.try_get_value() != Some(gen) {
                        return;
                    }
                    let _ = total_count.try_set(page.total);
                    let _ = buckets.try_set(page.buckets);
                    let _ = next_cursor.try_set(page.next_cursor);
                    let _ = items.try_set(page.items);
                    let _ = loading.try_set(false);
                    let follow_up = rev_gate
                        .try_update_value(|gate| gate.on_full_refresh_completed(ws_rev))
                        .unwrap_or(false);
                    if follow_up {
                        let _ = coalesce_trig.try_update(|v| *v = v.wrapping_add(1));
                    }
                }
                Err(e) => {
                    if fetch_gen.try_get_value() != Some(gen) {
                        return;
                    }
                    let _ = rev_gate.try_update_value(LibraryRevisionGate::on_refresh_failed);
                    let _ = err_msg.try_set(Some(e.message));
                    let _ = loading.try_set(false);
                }
            }
        });
    });

    // 2. Modal reload trigger (Get Info, Find Replacement, Import): quiet refresh preserving scroll/selection.
    Effect::new(move |_| {
        let trig = reload_trigger.get();
        let prev = last_reload_trigger.try_get_value().unwrap_or(0);
        if trig == prev {
            return;
        }
        let _ = last_reload_trigger.try_set_value(trig);
        run_quiet_refresh();
    });

    // 3. WebSocket library_revision effect: defers during in-flight local edits, coalesces bursts (~500ms).
    Effect::new(move |_| {
        let Some(m) = music else {
            return;
        };
        let rev = m.library_revision.get();
        let action = rev_gate
            .try_update_value(|gate| gate.on_ws_revision(rev))
            .unwrap_or(RevisionAction::Skip);
        if action == RevisionAction::ScheduleQuietRefresh {
            schedule_coalesced_refresh();
        }
    });

    // Fetch next keyset page when scrolling near bottom of loaded items
    let fetch_more = move || {
        if loading.get_untracked() || loading_more.get_untracked() {
            return;
        }
        let Some(cur) = next_cursor.get_untracked() else {
            return;
        };
        let gen = fetch_gen.try_get_value().unwrap_or(0);
        loading_more.set(true);
        let url = build_library_query_url(
            "songs",
            sort.get_untracked(),
            dir.get_untracked(),
            &debounced_q.get_untracked(),
            favorite_only.get_untracked(),
            active_genre.get_untracked().as_deref(),
            None,
            active_bucket.get_untracked().as_deref(),
            Some(&cur),
            SONGS_PAGE_LIMIT,
        );
        spawn_local(async move {
            match api_get::<MusicLibraryPage<MusicTrack>>(&url).await {
                Ok(page) => {
                    let _ = loading_more.try_set(false);
                    if fetch_gen.try_get_value() != Some(gen) {
                        return;
                    }
                    let _ = next_cursor.try_set(page.next_cursor);
                    let _ = items.try_update(|list| list.extend(page.items));
                }
                Err(_) => {
                    let _ = loading_more.try_set(false);
                }
            }
        });
    };

    crate::dialog::use_debounced_resize(120, measure_scroll);
    let page_scroll = StoredValue::new_local(None::<EventListener>);
    Effect::new(move |_| {
        // Runs when the table appears, too: the page may already be scrolled then.
        if table_ref.get().is_some() {
            measure_scroll();
        }
        if page_scroll.with_value(Option::is_none) {
            if let Some(page) = page_scroller() {
                page_scroll.set_value(Some(EventListener::new(&page, "scroll", move |_| {
                    measure_scroll();
                })));
            }
        }
    });
    on_cleanup(move || {
        let _ = page_scroll.try_set_value(None);
    });

    let col_btn_ref = NodeRef::<leptos::html::Button>::new();
    let col_placement = RwSignal::new(MenuPlacement::default());
    Effect::new(move |prev: Option<bool>| {
        let is_open = col_menu_open.get();
        if is_open && prev != Some(true) {
            if let Some(btn) = col_btn_ref.get_untracked() {
                col_placement.set(menu_placement(&btn));
            }
        }
        is_open
    });

    let toggle_sort = move |target: MusicSort| {
        let cur_s = sort.get_untracked();
        let next_dir = if cur_s == target {
            if dir.get_untracked() == SortDir::Asc {
                SortDir::Desc
            } else {
                SortDir::Asc
            }
        } else if matches!(
            target,
            MusicSort::RecentlyAdded
                | MusicSort::RecentlyPlayed
                | MusicSort::Plays
                | MusicSort::Rating
        ) {
            SortDir::Desc
        } else {
            SortDir::Asc
        };
        sort.set(target);
        dir.set(next_dir);
        persist_section_pref("songs", MusicLibraryViewMode::List, target, next_dir);
    };

    let selected_tracks = move || -> Vec<MusicTrack> {
        let list = items.get_untracked();
        selection.with_untracked(|sel| {
            sel.selected
                .iter()
                .filter_map(|&idx| list.get(idx).cloned())
                .collect()
        })
    };

    let win = Memo::new(move |_| {
        let total_loaded = items.with(Vec::len);
        compute_virtual_window(
            total_loaded,
            scroll_top.get(),
            viewport_h.get(),
            SONGS_ROW_HEIGHT_PX,
            SONGS_OVERSCAN_ROWS,
        )
    });

    // Auto-prefetch next keyset page when virtual window approaches end of loaded rows
    Effect::new(move |_| {
        let w = win.get();
        let loaded = items.with(Vec::len);
        if loaded > 0 && w.end + 35 >= loaded && next_cursor.with_untracked(Option::is_some) {
            fetch_more();
        }
    });

    let update_row_in_place = move |updated: MusicTrack| {
        let Some(fav_filter) = favorite_only.try_get_untracked() else {
            return;
        };
        let _ = items.try_update(|list| {
            if let Some(slot) = list.iter_mut().find(|x| x.track_ref == updated.track_ref) {
                if !updated.state.in_library || (fav_filter && !updated.state.favorite) {
                    let old_refs: Vec<String> = list.iter().map(|t| t.track_ref.clone()).collect();
                    list.retain(|x| x.track_ref != updated.track_ref);
                    let new_refs: Vec<String> = list.iter().map(|t| t.track_ref.clone()).collect();
                    let _ =
                        selection.try_update(|sel| *sel = sel.remap_by_keys(&old_refs, &new_refs));
                    let _ = total_count.try_update(|t| *t = t.saturating_sub(1));
                } else {
                    *slot = updated;
                }
            }
        });
    };

    let bulk_remove_from_library = move |_| {
        let chosen = selected_tracks();
        if chosen.is_empty() || bulk_busy.get_untracked() {
            return;
        }
        bulk_busy.set(true);
        let n = chosen.len();
        start_local_mutation();
        spawn_local(async move {
            let mut ok_cnt = 0usize;
            let mut first_err: Option<String> = None;
            let mut removed_refs = HashSet::new();
            for t in chosen {
                let url = format!(
                    "/api/hub/music/library/tracks/{}",
                    encode_uri_component(&t.track_ref)
                );
                match api_delete::<serde_json::Value>(&url).await {
                    Ok(val) => {
                        ok_cnt += 1;
                        removed_refs.insert(t.track_ref.clone());
                        let rev = val.get("revision").and_then(serde_json::Value::as_i64);
                        let _ = rev_gate.try_update_value(|g| g.record_partial_revision(rev));
                    }
                    Err(err) => {
                        if first_err.is_none() {
                            first_err = Some(err.message);
                        }
                    }
                }
            }
            if !removed_refs.is_empty() {
                let _ = items.try_update(|list| {
                    list.retain(|x| !removed_refs.contains(&x.track_ref));
                });
                let _ = total_count.try_update(|tot| *tot = tot.saturating_sub(ok_cnt as u64));
            }
            let needs_refresh = rev_gate
                .try_update_value(LibraryRevisionGate::end_in_flight_batch)
                .unwrap_or(false);
            let _ = bulk_busy.try_set(false);
            if ok_cnt > 0 {
                let _ = selection.try_update(SelectionState::clear);
            }
            if ok_cnt == n {
                app.show_toast(
                    "ok",
                    format!(
                        "Removed {ok_cnt} {} from Library.",
                        if n == 1 { "song" } else { "songs" }
                    ),
                );
            } else if ok_cnt > 0 {
                let detail = first_err.unwrap_or_else(|| "Some removals failed.".to_string());
                app.show_toast(
                    "warn",
                    format!(
                        "Removed {ok_cnt} of {n} {} from Library. {detail}",
                        if n == 1 { "song" } else { "songs" }
                    ),
                );
            } else {
                app.show_toast(
                    "bad",
                    first_err.unwrap_or_else(|| "Could not remove songs from Library.".to_string()),
                );
            }
            if needs_refresh {
                schedule_coalesced_refresh();
            }
        });
    };

    let bulk_favorite = move |_| {
        let chosen = selected_tracks();
        if chosen.is_empty() || bulk_busy.get_untracked() {
            return;
        }
        let all_fav = chosen.iter().all(|t| t.state.favorite);
        let next_fav = !all_fav;
        bulk_busy.set(true);
        start_local_mutation();
        spawn_local(async move {
            let mut failed = None;
            for t in chosen {
                let url = format!(
                    "/api/hub/music/tracks/{}/favorite",
                    encode_uri_component(&t.track_ref)
                );
                match api_put::<MusicTrackFavoriteRequest, MusicTrack>(
                    &url,
                    &MusicTrackFavoriteRequest { favorite: next_fav },
                )
                .await
                {
                    Ok(updated) => update_row_in_place(updated),
                    Err(err) => failed = Some(err),
                }
            }
            let needs_refresh = rev_gate
                .try_update_value(LibraryRevisionGate::end_in_flight_batch)
                .unwrap_or(false);
            let _ = bulk_busy.try_set(false);
            if needs_refresh {
                schedule_coalesced_refresh();
            }
            if let Some(err) = failed {
                app.show_toast(
                    "bad",
                    format!("Some songs could not be changed. {}", err.message),
                );
                return;
            }
            app.show_toast(
                "ok",
                if next_fav {
                    "Marked selected songs as favorites."
                } else {
                    "Removed selected songs from favorites."
                },
            );
        });
    };

    let render_sort_btn = move |target: MusicSort, label: &'static str, numeric: bool| {
        let cls = if numeric {
            "mu-songs-th-btn mu-songs-th-btn--num"
        } else {
            "mu-songs-th-btn"
        };
        view! {
            <button
                type="button"
                class=cls
                aria-sort=move || {
                    if sort.get() == target {
                        if dir.get() == SortDir::Asc {
                            "ascending"
                        } else {
                            "descending"
                        }
                    } else {
                        "none"
                    }
                }
                on:click=move |_| toggle_sort(target)
            >
                <span>{label}</span>
                {move || (sort.get() == target).then(|| view! {
                    <Icon
                        name=if dir.get() == SortDir::Asc { IconName::ArrowUp } else { IconName::ArrowDown }
                        class="af-icon--sm mu-sort-arrow"
                    />
                })}
            </button>
        }
    };

    let surface_state = Memo::new(move |_| {
        if err_msg.with(Option::is_some) {
            0u8
        } else if loading.get() && items.with(Vec::is_empty) {
            1u8
        } else if items.with(Vec::is_empty) {
            2u8
        } else {
            3u8
        }
    });

    let list_ready = Memo::new(move |_| {
        err_msg.with(Option::is_none) && !(loading.get() && items.with(Vec::is_empty))
    });

    view! {
        <section class="mu-lib-view mu-songs-section">
            <MusicPageHeader
                title="Songs"
                facts=Signal::derive(move || {
                    if list_ready.get() {
                        count_label(total_count.get(), "song", "songs")
                    } else {
                        FACTS_PENDING.to_string()
                    }
                })
            >
                <Show when=move || list_ready.get()>
                    <div class="mu-lib-head-actions mu-lib-head-actions--fill">
                        <button
                            type="button"
                            class="af-v2-btn-primary"
                            disabled=move || items.with(Vec::is_empty) || queue_busy.get()
                            on:click=move |_| play_full_library(false)
                        >
                            <Icon name=IconName::Play class="af-icon--sm" />
                            <span>"Play"</span>
                        </button>
                        <button
                            type="button"
                            class="af-v2-btn"
                            disabled=move || items.with(Vec::is_empty) || queue_busy.get()
                            on:click=move |_| play_full_library(true)
                        >
                            <Icon name=IconName::Shuffle class="af-icon--sm" />
                            <span>"Shuffle"</span>
                        </button>
                        <LibraryFiltersToggle
                            open=filters_open
                            active_count=active_filter_count
                            panel_id="mu-songs-filters"
                        />
                    </div>
                </Show>
            </MusicPageHeader>

            // Toolbar: Search, Favorites, Genre filter chip, Mobile Sort, Desktop Column Chooser
            <Show when=move || list_ready.get()>
            <div
                id="mu-songs-filters"
                class=move || {
                    if filters_open.get() {
                        "mu-lib-toolbar mu-lib-toolbar--open"
                    } else {
                        "mu-lib-toolbar"
                    }
                }
            >
                <div class="mu-lib-toolbar-group">
                    <LibraryFilterField placeholder="Filter songs" label="Filter songs" value=filter_q />
                    <button
                        type="button"
                        class="af-v2-btn"
                        data-tone=move || favorite_only.get().then_some("accent")
                        aria-pressed=move || favorite_only.get().to_string()
                        on:click=move |_| favorite_only.update(|v| *v = !*v)
                    >
                        <Icon name=IconName::Heart class="af-icon--sm" />
                        <span>"Favorites"</span>
                    </button>
                    {move || active_genre.get().map(|g| view! {
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--sm"
                            data-tone="accent"
                            on:click=move |_| active_genre.set(None)
                        >
                            <span>{format!("Genre: {g}")}</span>
                            <Icon name=IconName::X class="af-icon--sm" />
                        </button>
                    })}
                </div>

                <div class="mu-lib-toolbar-group">
                    <select
                        class="af-v2-select mu-lib-compact-select mu-songs-sort"
                        aria-label="Sort songs by"
                        prop:value=move || sort.get().as_str()
                        on:change=move |ev| {
                            let next = MusicSort::parse(&event_target_value(&ev));
                            let d = dir.get_untracked();
                            sort.set(next);
                            persist_section_pref("songs", MusicLibraryViewMode::List, next, d);
                        }
                    >
                        <option value="title">"Title"</option>
                        <option value="artist">"Artist"</option>
                        <option value="album">"Album"</option>
                        <option value="recently_added">"Date Added"</option>
                        <option value="plays">"Plays"</option>
                        <option value="rating">"Rating"</option>
                        <option value="duration">"Duration"</option>
                        <option value="year">"Year"</option>
                        <option value="recently_played">"Recently Played"</option>
                    </select>
                    <button
                        type="button"
                        class="af-v2-icon-btn mu-songs-sort"
                        aria-label="Toggle sort direction"
                        on:click=move |_| {
                            let next_d = if dir.get_untracked() == SortDir::Asc {
                                SortDir::Desc
                            } else {
                                SortDir::Asc
                            };
                            dir.set(next_d);
                            persist_section_pref("songs", MusicLibraryViewMode::List, sort.get_untracked(), next_d);
                        }
                    >
                        {move || if dir.get() == SortDir::Asc {
                            view! { <Icon name=IconName::ArrowUp class="af-icon--sm" /> }.into_any()
                        } else {
                            view! { <Icon name=IconName::ArrowDown class="af-icon--sm" /> }.into_any()
                        }}
                    </button>

                    // Column Chooser menu (desktop)
                    <div class="mu-menu-wrap mu-desktop-only" data-mu-col-chooser="1" data-mu-track-menu="1">
                        <button
                            node_ref=col_btn_ref
                            type="button"
                            class="af-v2-btn"
                            aria-haspopup="menu"
                            aria-expanded=move || col_menu_open.get().to_string()
                            on:click=move |ev| {
                                ev.stop_propagation();
                                col_menu_open.update(|v| *v = !*v);
                            }
                            on:keydown=move |ev| {
                                if matches!(ev.key().as_str(), "ArrowDown" | "ArrowUp")
                                    && !col_menu_open.get_untracked()
                                {
                                    ev.prevent_default();
                                    ev.stop_propagation();
                                    col_menu_open.set(true);
                                }
                            }
                        >
                            <Icon name=IconName::SlidersHorizontal class="af-icon--sm" />
                            <span>"Columns"</span>
                        </button>
                        <Show when=move || col_menu_open.get()>
                            <MenuSheetPortal
                                placement=col_placement.into()
                                trigger_ref=col_btn_ref
                                title="Columns"
                                aria_label="Toggle table columns"
                                menu_class="mu-head-menu"
                                on_close=Callback::new(move |()| {
                                    let _ = col_menu_open.try_set(false);
                                })
                            >
                                {[
                                    ("Artist", "artist"),
                                    ("Album", "album"),
                                    ("Genre", "genre"),
                                    ("Added", "added"),
                                    ("Plays", "plays"),
                                    ("Rating", "rating"),
                                    ("Favorite", "favorite"),
                                    ("Time", "time"),
                                ]
                                .into_iter()
                                .map(|(lbl, key)| {
                                    let is_checked = move || {
                                        let c = cols.get();
                                        match key {
                                            "artist" => c.artist,
                                            "album" => c.album,
                                            "genre" => c.genre,
                                            "time" => c.time,
                                            "plays" => c.plays,
                                            "added" => c.added,
                                            "favorite" => c.favorite,
                                            _ => c.rating,
                                        }
                                    };
                                    view! {
                                        <label class="mu-col-check-row" data-col=key>
                                            <input
                                                type="checkbox"
                                                prop:checked=is_checked
                                                on:change=move |_| {
                                                    cols.update(|c| {
                                                        match key {
                                                            "artist" => c.artist = !c.artist,
                                                            "album" => c.album = !c.album,
                                                            "genre" => c.genre = !c.genre,
                                                            "time" => c.time = !c.time,
                                                            "plays" => c.plays = !c.plays,
                                                            "added" => c.added = !c.added,
                                                            "favorite" => c.favorite = !c.favorite,
                                                            _ => c.rating = !c.rating,
                                                        }
                                                        save_song_columns(*c);
                                                    });
                                                }
                                            />
                                            <span>{lbl}</span>
                                        </label>
                                    }
                                })
                                .collect_view()}
                            </MenuSheetPortal>
                        </Show>
                    </div>
                </div>
            </div>

            // A–Z Jump Index Bar
            <AzJumpBar
                buckets=Signal::derive(move || buckets.get())
                active=active_bucket
            />
            </Show>

            // Bulk Multi-Select Action Bar
            <Show when=move || selection.with(|s| !s.selected.is_empty())>
                <div class="mu-bulk-bar" role="region" aria-label="Selected songs actions">
                    <span class="mu-bulk-count">
                        {move || {
                            let n = selection.with(|s| s.selected.len());
                            format!("{n} {} selected", if n == 1 { "song" } else { "songs" })
                        }}
                    </span>
                    <div class="mu-pill-bar">
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--xs"
                            data-tone="accent"
                            on:click=move |_| {
                                if let Some(m) = music {
                                    m.play_now(selected_tracks(), 0, "library:selection");
                                }
                            }
                        >
                            <Icon name=IconName::Play class="af-icon--sm" />
                            <span>"Play"</span>
                        </button>
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--xs"
                            on:click=move |_| {
                                if let Some(m) = music {
                                    m.play_next(selected_tracks());
                                }
                            }
                        >
                            <Icon name=IconName::ListStart class="af-icon--sm" />
                            <span>"Play Next"</span>
                        </button>
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--xs"
                            on:click=move |_| {
                                if let Some(m) = music {
                                    m.open_add_to_playlist(selected_tracks());
                                }
                            }
                        >
                            <Icon name=IconName::ListPlus class="af-icon--sm" />
                            <span>"Add to Playlist"</span>
                        </button>
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--xs"
                            on:click=move |_| on_get_info.run(selected_tracks())
                        >
                            <Icon name=IconName::Pencil class="af-icon--sm" />
                            <span>"Get Info"</span>
                        </button>
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--xs"
                            disabled=move || bulk_busy.get()
                            on:click=bulk_favorite
                        >
                            <Icon name=IconName::Heart class="af-icon--sm" />
                            <span>"Favorite"</span>
                        </button>
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--xs"
                            data-tone="bad"
                            disabled=move || bulk_busy.get()
                            on:click=bulk_remove_from_library
                        >
                            <Icon name=IconName::Trash2 class="af-icon--sm" />
                            <span>"Remove"</span>
                        </button>
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--xs"
                            data-variant="ghost"
                            on:click=move |_| selection.update(SelectionState::clear)
                        >
                            "Clear"
                        </button>
                    </div>
                </div>
            </Show>

            // Table / Rows Content — outer state gate ONLY switches on Error / Loading / Empty / Ready
            // so the table stays mounted across scrolling, paging, row changes and quiet refreshes.
            {move || match surface_state.get() {
                    0 => {
                        view! {
                            <LibraryLoadFailed
                                what="your songs"
                                on_retry=Callback::new(move |_| on_mutated.run(()))
                            />
                        }.into_any()
                    }
                    1 => view! { <MusicLoading kind=MusicLoadingKind::Songs /> }.into_any(),
                    2 => {
                        let filtered = active_filter_count.get_untracked() > 0
                            || active_bucket.with_untracked(Option::is_some);
                        if filtered {
                            view! {
                                <MusicEmptyState
                                    icon=IconName::Search
                                    title="No songs found"
                                    hint="None of your songs match the filters."
                                >
                                    <button
                                        type="button"
                                        class="af-v2-btn"
                                        on:click=move |_| {
                                            filter_q.set(String::new());
                                            favorite_only.set(false);
                                            active_genre.set(None);
                                            active_bucket.set(None);
                                        }
                                    >
                                        "Clear Filters"
                                    </button>
                                </MusicEmptyState>
                            }.into_any()
                        } else {
                            view! {
                                <MusicEmptyState
                                    icon=IconName::Music
                                    title="No songs yet"
                                    hint="Songs you add to your library are listed here."
                                >
                                    <button
                                        type="button"
                                        class="af-v2-btn-primary"
                                        on:click=move |_| app.navigate("/music/search")
                                    >
                                        "Find Music"
                                    </button>
                                </MusicEmptyState>
                            }.into_any()
                        }
                    }
                    _ => view! {
                        <div
                            node_ref=table_ref
                            class="mu-songs-surface"
                            tabindex="0"
                            role="grid"
                            aria-label="Library songs"
                            aria-multiselectable="true"
                            on:keydown=move |ev| {
                                let total = items.with_untracked(Vec::len);
                                let key = ev.key();
                                if (ev.ctrl_key() || ev.meta_key()) && key.eq_ignore_ascii_case("a") {
                                    ev.prevent_default();
                                    selection.update(|s| s.select_all(total));
                                } else if key == "Escape" {
                                    selection.update(SelectionState::clear);
                                } else if key == "ArrowDown" {
                                    ev.prevent_default();
                                    selection.update(|s| {
                                        s.move_focus(1, ev.shift_key(), total);
                                    });
                                } else if key == "ArrowUp" {
                                    ev.prevent_default();
                                    selection.update(|s| {
                                        s.move_focus(-1, ev.shift_key(), total);
                                    });
                                } else if key == " " {
                                    ev.prevent_default();
                                    selection.update(SelectionState::toggle_active);
                                } else if key == "Enter" {
                                    if let Some(idx) = selection.with_untracked(|s| s.active) {
                                        ev.prevent_default();
                                        let list = items.get_untracked();
                                        if let Some(t) = list.get(idx) {
                                            if t.state.unavailable {
                                                on_replace.run(t.clone());
                                            } else if let Some(m) = music {
                                                m.play_now(list, idx, "library:songs");
                                            }
                                        }
                                    }
                                } else if key.eq_ignore_ascii_case("i") && (ev.ctrl_key() || ev.meta_key() || !selection.with_untracked(|s| s.selected.is_empty())) {
                                    let chosen = selected_tracks();
                                    if !chosen.is_empty() {
                                        ev.prevent_default();
                                        on_get_info.run(chosen);
                                    }
                                }
                            }
                        >
                            // Sticky Desktop Table Header
                            <div class="mu-songs-thead" role="row">
                                {move || {
                                    let c = cols.get();
                                    view! {
                                        <>
                                            <div class="mu-songs-cell mu-songs-cell--play" role="columnheader" aria-label="Play"></div>
                                            <div class="mu-songs-cell mu-songs-cell--title" role="columnheader">
                                                {render_sort_btn(MusicSort::Title, "Title", false)}
                                            </div>
                                            {c.artist.then(|| view! {
                                                <div class="mu-songs-cell mu-songs-cell--artist" role="columnheader">
                                                    {render_sort_btn(MusicSort::Artist, "Artist", false)}
                                                </div>
                                            })}
                                            {c.album.then(|| view! {
                                                <div class="mu-songs-cell mu-songs-cell--album" role="columnheader">
                                                    {render_sort_btn(MusicSort::Album, "Album", false)}
                                                </div>
                                            })}
                                            {c.genre.then(|| view! {
                                                <div class="mu-songs-cell mu-songs-cell--genre" role="columnheader">"Genre"</div>
                                            })}
                                            {c.added.then(|| view! {
                                                <div class="mu-songs-cell mu-songs-cell--added" role="columnheader">
                                                    {render_sort_btn(MusicSort::RecentlyAdded, "Added", false)}
                                                </div>
                                            })}
                                            {c.plays.then(|| view! {
                                                <div class="mu-songs-cell mu-songs-cell--plays" role="columnheader">
                                                    {render_sort_btn(MusicSort::Plays, "Plays", true)}
                                                </div>
                                            })}
                                            {c.rating.then(|| view! {
                                                <div class="mu-songs-cell mu-songs-cell--rating" role="columnheader">
                                                    {render_sort_btn(MusicSort::Rating, "Rating", false)}
                                                </div>
                                            })}
                                            <div class="mu-track-actions">
                                                {c.favorite.then(|| view! {
                                                    <div class="mu-songs-cell mu-songs-cell--fav" role="columnheader" aria-label="Favorite"></div>
                                                })}
                                                {c.time.then(|| view! {
                                                    <div class="mu-songs-cell mu-songs-cell--time" role="columnheader">
                                                        {render_sort_btn(MusicSort::Duration, "Time", true)}
                                                    </div>
                                                })}
                                                <div class="mu-songs-cell mu-songs-cell--menu" role="columnheader" aria-label="Actions"></div>
                                            </div>
                                        </>
                                    }
                                }}
                            </div>

                            // Top virtual spacer
                            <div
                                class="mu-virt-spacer"
                                style:height=move || format!("{}px", win.with(|w| w.top_pad_px))
                                aria-hidden="true"
                            ></div>

                            // Visible virtualised rows (only this inner slice updates on scroll/refresh!)
                            {move || {
                                let c = cols.get();
                                let w = win.get();
                                let all_loaded = items.get();
                                let slice: Vec<(usize, MusicTrack)> = all_loaded
                                    .iter()
                                    .enumerate()
                                    .skip(w.start)
                                    .take(w.end.saturating_sub(w.start))
                                    .map(|(i, t)| (i, t.clone()))
                                    .collect();
                                slice.into_iter().map(|(idx, trk)| {
                            let tref = trk.track_ref.clone();
                            let tref_cur = tref.clone();
                            let tref_fav = tref.clone();
                            let tref_rate = tref.clone();
                            let unavailable = trk.state.unavailable;
                            let hidden = trk.state.hidden;
                            let fav_sig = RwSignal::new(trk.state.favorite);
                            let rate_sig = RwSignal::new(trk.state.rating);
                            let dur_s = trk.duration_ms.map(format_duration_ms).unwrap_or_default();
                            let added_s = trk.added_at.as_deref().map(fmt_relative_time).unwrap_or_default();
                            let genre_s = trk.genre.clone().unwrap_or_default();
                            let genre_click = genre_s.clone();
                            let artist_disp = trk.artist_display();
                            let primary_artist_id = trk.artists.first().and_then(|a| a.id.clone());
                            let alb_info = trk.album.clone();
                            let title_s = trk.title.clone();
                            let trk_rep = StoredValue::new(trk.clone());
                            let trk_rep_inline = trk.clone();
                            let trk_menu = trk.clone();
                            let mk = format!("lib-song-tbl:{tref}:{idx}");

                            let is_current = Memo::new(move |_| {
                                music.is_some_and(|m| {
                                    m.queue.with(|q| {
                                        q.current
                                            .and_then(|cur| q.items.get(cur as usize))
                                            .is_some_and(|e| e.track.track_ref == tref_cur)
                                    })
                                })
                            });
                            let is_playing_here = Memo::new(move |_| {
                                is_current.get() && music.is_some_and(|m| m.playing.get())
                            });

                            let play_this = move || {
                                if unavailable {
                                    on_replace.run(trk_rep.get_value());
                                    return;
                                }
                                if let Some(m) = music {
                                    if is_current.get_untracked() {
                                        m.toggle();
                                    } else {
                                        m.play_now(items.get_untracked(), idx, "library:songs");
                                    }
                                }
                            };

                            view! {
                                <div
                                    class=move || {
                                        let mut cls = String::from("mu-songs-row");
                                        if selection.with(|s| s.is_selected(idx)) {
                                            cls.push_str(" mu-songs-row--selected");
                                        }
                                        if selection.with(|s| s.active == Some(idx)) {
                                            cls.push_str(" mu-songs-row--focused");
                                        }
                                        if is_current.get() {
                                            cls.push_str(" mu-songs-row--playing mu-track-row--active");
                                        }
                                        if unavailable {
                                            cls.push_str(" mu-track-row--unavailable");
                                        }
                                        cls
                                    }
                                    role="row"
                                    aria-selected=move || selection.with(|s| s.is_selected(idx)).to_string()
                                    on:click=move |ev| {
                                        selection.update(|s| {
                                            s.click_row(idx, ev.shift_key(), ev.ctrl_key() || ev.meta_key());
                                        });
                                    }
                                    on:dblclick=move |_| play_this()
                                >
                                    <div class="mu-songs-cell mu-songs-cell--play" role="gridcell">
                                        <button
                                            type="button"
                                            class="mu-track-play"
                                            aria-label=move || {
                                                if is_playing_here.get() {
                                                    format!("Pause {title_s}")
                                                } else {
                                                    format!("Play {title_s}")
                                                }
                                            }
                                            on:click=move |ev| {
                                                ev.stop_propagation();
                                                play_this();
                                            }
                                        >
                                            <span class="mu-track-art-wrap">
                                                <MusicArtwork art=trk.art.clone() alt=trk.title.clone() size=40 thumb=true />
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
                                    </div>

                                    <div class="mu-songs-cell mu-songs-cell--title" role="gridcell">
                                        <div class="mu-songs-title-stack">
                                            <div class="mu-track-title-line">
                                                <span class="mu-track-title">{trk.title.clone()}</span>
                                                {trk.explicit.then(|| view! { <ExplicitBadge /> })}
                                                {hidden.then(|| view! {
                                                    <span class="mu-hidden-cue" title="Suggest less (hidden from mixes)">
                                                        <Icon name=IconName::EyeOff class="af-icon--sm" />
                                                    </span>
                                                })}
                                            </div>
                                            // Second line: the artist where no column shows it, and what is wrong with the song.
                                            <div class="mu-songs-sub" data-unavailable=unavailable.then_some("true")>
                                                <span class="mu-songs-sub-artist">{artist_disp.clone()}</span>
                                                {unavailable.then(|| {
                                                    let tr_r = trk_rep_inline.clone();
                                                    view! {
                                                        <span class="mu-songs-unavailable">"Unavailable"</span>
                                                        <button
                                                            type="button"
                                                            class="mu-inline-link mu-replace-link"
                                                            on:click=move |ev| {
                                                                ev.stop_propagation();
                                                                on_replace.run(tr_r.clone());
                                                            }
                                                        >
                                                            "Find replacement"
                                                        </button>
                                                    }
                                                })}
                                            </div>
                                        </div>
                                    </div>

                                    {c.artist.then(|| {
                                        let aid_opt = primary_artist_id.clone();
                                        let adisp = artist_disp.clone();
                                        view! {
                                            <div class="mu-songs-cell mu-songs-cell--artist" role="gridcell">
                                                {match aid_opt {
                                                    Some(aid) => view! {
                                                        <button
                                                            type="button"
                                                            class="mu-inline-link mu-cell-trunc"
                                                            on:click=move |ev| {
                                                                ev.stop_propagation();
                                                                app.navigate(&format!("/music/library/artist/{}", encode_uri_component(&aid)));
                                                            }
                                                        >
                                                            {adisp}
                                                        </button>
                                                    }.into_any(),
                                                    None => view! { <span class="mu-cell-trunc">{adisp}</span> }.into_any(),
                                                }}
                                            </div>
                                        }
                                    })}

                                    {c.album.then(|| {
                                        let ainfo = alb_info.clone();
                                        view! {
                                            <div class="mu-songs-cell mu-songs-cell--album" role="gridcell">
                                                {match ainfo {
                                                    Some(alb) => match alb.id {
                                                        Some(aid) => view! {
                                                            <button
                                                                type="button"
                                                                class="mu-inline-link mu-cell-trunc"
                                                                on:click=move |ev| {
                                                                    ev.stop_propagation();
                                                                    app.navigate(&format!("/music/library/album/{}", encode_uri_component(&aid)));
                                                                }
                                                            >
                                                                {alb.name}
                                                            </button>
                                                        }.into_any(),
                                                        None => view! { <span class="mu-cell-trunc">{alb.name}</span> }.into_any(),
                                                    },
                                                    None => view! { <span class="mu-cell-muted">""</span> }.into_any(),
                                                }}
                                            </div>
                                        }
                                    })}

                                    {c.genre.then(|| {
                                        let gs = genre_s.clone();
                                        let gc = genre_click.clone();
                                        view! {
                                            <div class="mu-songs-cell mu-songs-cell--genre" role="gridcell">
                                                {if gs.is_empty() {
                                                    view! { <span class="mu-cell-muted">""</span> }.into_any()
                                                } else {
                                                    view! {
                                                        <button
                                                            type="button"
                                                            class="mu-inline-link mu-cell-trunc"
                                                            on:click=move |ev| {
                                                                ev.stop_propagation();
                                                                active_genre.set(Some(gc.clone()));
                                                            }
                                                        >
                                                            {gs}
                                                        </button>
                                                    }.into_any()
                                                }}
                                            </div>
                                        }
                                    })}

                                    {c.added.then(|| view! {
                                        <div class="mu-songs-cell mu-songs-cell--added" role="gridcell">
                                            {added_s}
                                        </div>
                                    })}

                                    {c.plays.then(|| view! {
                                        <div class="mu-songs-cell mu-songs-cell--plays" role="gridcell">
                                            {trk.play_count}
                                        </div>
                                    })}

                                    {c.rating.then(|| view! {
                                        <div class="mu-songs-cell mu-songs-cell--rating" role="gridcell">
                                            <StarRatingControl
                                                rating=Signal::derive(move || rate_sig.get())
                                                label=trk.title.clone()
                                                compact=true
                                                on_change=Callback::new(move |next_r| {
                                                    let url = format!(
                                                        "/api/hub/music/tracks/{}/rating",
                                                        encode_uri_component(&tref_rate)
                                                    );
                                                    start_local_mutation();
                                                    spawn_local(async move {
                                                        match api_put::<MusicTrackRatingRequest, MusicTrack>(
                                                            &url,
                                                            &MusicTrackRatingRequest { rating: next_r },
                                                        ).await {
                                                            Ok(updated) => {
                                                                let _ = rate_sig.try_set(updated.state.rating);
                                                                update_row_in_place(updated);
                                                                let needs_refresh = rev_gate
                                                                    .try_update_value(|g| g.finish_local_partial_mutation(None))
                                                                    .unwrap_or(false);
                                                                if needs_refresh {
                                                                    schedule_coalesced_refresh();
                                                                }
                                                            }
                                                            Err(e) => {
                                                                let needs_refresh = rev_gate
                                                                    .try_update_value(|g| g.finish_local_partial_mutation(None))
                                                                    .unwrap_or(false);
                                                                if needs_refresh {
                                                                    schedule_coalesced_refresh();
                                                                }
                                                                app.show_toast("bad", &e.message);
                                                            }
                                                        }
                                                    });
                                                })
                                            />
                                        </div>
                                    })}

                                    <div class="mu-track-actions">
                                        {c.favorite.then(|| view! {
                                            <div class="mu-songs-cell mu-songs-cell--fav" role="gridcell">
                                                <FavoriteButton
                                                    favorite=Signal::derive(move || fav_sig.get())
                                                    label=trk.title.clone()
                                                    compact=true
                                                    on_toggle=Callback::new(move |next_fav| {
                                                        let url = format!(
                                                            "/api/hub/music/tracks/{}/favorite",
                                                            encode_uri_component(&tref_fav)
                                                        );
                                                        start_local_mutation();
                                                        spawn_local(async move {
                                                            match api_put::<MusicTrackFavoriteRequest, MusicTrack>(
                                                                &url,
                                                                &MusicTrackFavoriteRequest { favorite: next_fav },
                                                            ).await {
                                                                Ok(updated) => {
                                                                    let _ = fav_sig.try_set(updated.state.favorite);
                                                                    update_row_in_place(updated);
                                                                    let needs_refresh = rev_gate
                                                                        .try_update_value(|g| g.finish_local_partial_mutation(None))
                                                                        .unwrap_or(false);
                                                                    if needs_refresh {
                                                                        schedule_coalesced_refresh();
                                                                    }
                                                                }
                                                                Err(e) => {
                                                                    let needs_refresh = rev_gate
                                                                        .try_update_value(|g| g.finish_local_partial_mutation(None))
                                                                        .unwrap_or(false);
                                                                    if needs_refresh {
                                                                        schedule_coalesced_refresh();
                                                                    }
                                                                    app.show_toast("bad", &e.message);
                                                                }
                                                            }
                                                        });
                                                    })
                                                />
                                            </div>
                                        })}

                                        {c.time.then(|| view! {
                                            <div class="mu-songs-cell mu-songs-cell--time" role="gridcell">
                                                {dur_s}
                                            </div>
                                        })}

                                        <div class="mu-songs-cell mu-songs-cell--menu" role="gridcell" on:click=move |ev| ev.stop_propagation()>
                                            <TrackMenu
                                                track=trk_menu
                                                menu_key=mk
                                                on_get_info=Callback::new(move |t| on_get_info.run(vec![t]))
                                                on_replace=on_replace
                                                on_state_change=Callback::new(move |updated: MusicTrack| {
                                                    let _ = fetch_gen.try_update_value(|v| *v = v.wrapping_add(1));
                                                    let needs_refresh = rev_gate
                                                        .try_update_value(LibraryRevisionGate::cancel_in_flight_refresh_for_local_update)
                                                        .unwrap_or(false);
                                                    update_row_in_place(updated);
                                                    if needs_refresh {
                                                        schedule_coalesced_refresh();
                                                    }
                                                })
                                            />
                                        </div>
                                    </div>
                                </div>
                            }
                            }).collect_view()
                            }}

                            // Bottom virtual spacer
                            <div
                                class="mu-virt-spacer"
                                style:height=move || format!("{}px", win.with(|w| w.bottom_pad_px))
                                aria-hidden="true"
                            ></div>

                            {move || loading_more.get().then(|| view! {
                                <div class="mu-virt-loading-more">"Loading more songs…"</div>
                            })}
                        </div>
                    }.into_any(),
                }
            }
        </section>
    }
}

// =============================================================================================
// 3. Albums & Compilations View (Grid + List, persisted via music.update_prefs)
// =============================================================================================

#[component]
fn AlbumsLibraryView(
    compilations_only: bool,
    pins: Signal<Vec<MusicPin>>,
    reload_trigger: Signal<u64>,
    on_pins_changed: Callback<Vec<MusicPin>>,
) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();
    let pref_key = if compilations_only {
        "compilations"
    } else {
        "albums"
    };
    let endpoint = if compilations_only {
        "compilations"
    } else {
        "albums"
    };
    let saved = read_section_pref(pref_key, MusicSort::Title, SortDir::Asc);

    let view_mode = RwSignal::new(saved.view);
    let sort = RwSignal::new(saved.sort);
    let dir = RwSignal::new(saved.dir);
    let prefs_hydrated = StoredValue::new(music.is_some_and(|m| m.prefs_loaded.get_untracked()));
    Effect::new(move |_| {
        let Some(m) = music else {
            return;
        };
        if !m.prefs_loaded.get() || prefs_hydrated.try_get_value().unwrap_or(true) {
            return;
        }
        let _ = prefs_hydrated.try_set_value(true);
        let p = read_section_pref(pref_key, MusicSort::Title, SortDir::Asc);
        if view_mode.try_get_untracked() != Some(p.view) {
            let _ = view_mode.try_set(p.view);
        }
        if sort.try_get_untracked() != Some(p.sort) {
            let _ = sort.try_set(p.sort);
        }
        if dir.try_get_untracked() != Some(p.dir) {
            let _ = dir.try_set(p.dir);
        }
    });
    let filter_q = RwSignal::new(String::new());
    let debounced_q = RwSignal::new(String::new());
    let favorite_only = RwSignal::new(false);
    let active_bucket = RwSignal::new(None::<String>);
    let filters_open = RwSignal::new(false);
    let active_filter_count = Signal::derive(move || {
        usize::from(filter_q.with(|q| !q.trim().is_empty()))
            + usize::from(favorite_only.get())
            + usize::from(sort.get() != MusicSort::Title || dir.get() != SortDir::Asc)
    });

    let items = RwSignal::new(Vec::<MusicAlbumSummary>::new());
    let total_count = RwSignal::new(0u64);
    let buckets = RwSignal::new(Vec::<(String, u32)>::new());
    let next_cursor = RwSignal::new(None::<String>);
    let loading = RwSignal::new(true);
    let loading_more = RwSignal::new(false);
    let err_msg = RwSignal::new(None::<String>);
    let local_reload = RwSignal::new(0u64);
    let fetch_gen = StoredValue::new(0u64);
    let rev_gate = StoredValue::new(LibraryRevisionGate::new(
        music
            .map(|m| m.library_revision.get_untracked())
            .unwrap_or(0),
    ));
    let coalesce_seq = StoredValue::new(0u64);
    let coalesce_trig = RwSignal::new(0u64);
    let last_reload_trigger = StoredValue::new(reload_trigger.get_untracked());
    let last_local_reload = StoredValue::new(0u64);

    let start_local_mutation = move || {
        let _ = fetch_gen.try_update_value(|v| *v = v.wrapping_add(1));
        let _ = rev_gate.try_update_value(LibraryRevisionGate::begin_local_mutation);
    };

    let q_seq = StoredValue::new(0u64);
    Effect::new(move |_| {
        let q = filter_q.get();
        let seq = q_seq
            .try_update_value(|s| {
                *s = s.wrapping_add(1);
                *s
            })
            .unwrap_or(1);
        spawn_local(async move {
            TimeoutFuture::new(220).await;
            if q_seq.try_get_value() == Some(seq)
                && debounced_q
                    .try_with_untracked(|cur| cur != &q)
                    .unwrap_or(false)
            {
                let _ = debounced_q.try_set(q);
            }
        });
    });

    let run_quiet_refresh = move || {
        let Some(s) = sort.try_get_untracked() else {
            return;
        };
        let Some(d) = dir.try_get_untracked() else {
            return;
        };
        let Some(q) = debounced_q.try_get_untracked() else {
            return;
        };
        let Some(fav) = favorite_only.try_get_untracked() else {
            return;
        };
        let Some(b) = active_bucket.try_get_untracked() else {
            return;
        };
        let prev_loaded = items.try_with_untracked(Vec::len).unwrap_or(0);
        let ws_rev = music
            .and_then(|m| m.library_revision.try_get_untracked())
            .unwrap_or(0);
        let gen = fetch_gen
            .try_update_value(|v| {
                *v = v.wrapping_add(1);
                *v
            })
            .unwrap_or(1);
        let _ = rev_gate.try_update_value(LibraryRevisionGate::on_refresh_started);
        spawn_local(async move {
            match fetch_library_pages_preserving_count::<MusicAlbumSummary>(
                endpoint,
                s,
                d,
                &q,
                fav,
                None,
                None,
                b.as_deref(),
                100,
                prev_loaded,
            )
            .await
            {
                Ok(page) => {
                    if fetch_gen.try_get_value() != Some(gen) {
                        return;
                    }
                    let _ = total_count.try_set(page.total);
                    let _ = buckets.try_set(page.buckets);
                    let _ = next_cursor.try_set(page.next_cursor);
                    let _ = items.try_set(page.items);
                    let _ = err_msg.try_set(None);
                    let _ = loading.try_set(false);
                    let follow_up = rev_gate
                        .try_update_value(|g| g.on_full_refresh_completed(ws_rev))
                        .unwrap_or(false);
                    if follow_up {
                        let _ = coalesce_trig.try_update(|v| *v = v.wrapping_add(1));
                    }
                }
                Err(e) => {
                    if fetch_gen.try_get_value() != Some(gen) {
                        return;
                    }
                    let _ = rev_gate.try_update_value(LibraryRevisionGate::on_refresh_failed);
                    if items.try_with_untracked(Vec::is_empty).unwrap_or(false) {
                        let _ = err_msg.try_set(Some(e));
                    }
                    let _ = loading.try_set(false);
                }
            }
        });
    };

    let schedule_coalesced_refresh = move || {
        let seq = coalesce_seq
            .try_update_value(|s| {
                *s = s.wrapping_add(1);
                *s
            })
            .unwrap_or(1);
        spawn_local(async move {
            TimeoutFuture::new(REVISION_COALESCE_MS).await;
            if coalesce_seq.try_get_value() == Some(seq)
                && rev_gate
                    .try_with_value(LibraryRevisionGate::should_execute_coalesced_refresh)
                    .unwrap_or(false)
            {
                run_quiet_refresh();
            }
        });
    };

    Effect::new(move |_| {
        if coalesce_trig.get() == 0 {
            return;
        }
        schedule_coalesced_refresh();
    });

    // Query-change effect: resets to page 1 only when query params change.
    Effect::new(move |_| {
        let s = sort.get();
        let d = dir.get();
        let q = debounced_q.get();
        let fav = favorite_only.get();
        let b = active_bucket.get();
        let ws_rev = music
            .map(|m| m.library_revision.get_untracked())
            .unwrap_or(0);
        let gen = fetch_gen
            .try_update_value(|v| {
                *v = v.wrapping_add(1);
                *v
            })
            .unwrap_or(1);
        let _ = rev_gate.try_update_value(LibraryRevisionGate::on_refresh_started);
        let url =
            build_library_query_url(endpoint, s, d, &q, fav, None, None, b.as_deref(), None, 100);
        loading.set(true);
        loading_more.set(false);
        next_cursor.set(None);
        err_msg.set(None);
        spawn_local(async move {
            match api_get::<MusicLibraryPage<MusicAlbumSummary>>(&url).await {
                Ok(page) => {
                    if fetch_gen.try_get_value() != Some(gen) {
                        return;
                    }
                    let _ = total_count.try_set(page.total);
                    let _ = buckets.try_set(page.buckets);
                    let _ = next_cursor.try_set(page.next_cursor);
                    let _ = items.try_set(page.items);
                    let _ = loading.try_set(false);
                    let follow_up = rev_gate
                        .try_update_value(|g| g.on_full_refresh_completed(ws_rev))
                        .unwrap_or(false);
                    if follow_up {
                        let _ = coalesce_trig.try_update(|v| *v = v.wrapping_add(1));
                    }
                }
                Err(e) => {
                    if fetch_gen.try_get_value() != Some(gen) {
                        return;
                    }
                    let _ = rev_gate.try_update_value(LibraryRevisionGate::on_refresh_failed);
                    let _ = err_msg.try_set(Some(e.message));
                    let _ = loading.try_set(false);
                }
            }
        });
    });

    // External modal reload or retry trigger: quiet refresh preserving loaded rows.
    Effect::new(move |_| {
        let trig = reload_trigger.get();
        let loc = local_reload.get();
        let prev_t = last_reload_trigger.try_get_value().unwrap_or(0);
        let prev_l = last_local_reload.try_get_value().unwrap_or(0);
        if trig == prev_t && loc == prev_l {
            return;
        }
        let _ = last_reload_trigger.try_set_value(trig);
        let _ = last_local_reload.try_set_value(loc);
        run_quiet_refresh();
    });

    // Coalesced WS library_revision effect.
    Effect::new(move |_| {
        let Some(m) = music else {
            return;
        };
        let rev = m.library_revision.get();
        let action = rev_gate
            .try_update_value(|g| g.on_ws_revision(rev))
            .unwrap_or(RevisionAction::Skip);
        if action == RevisionAction::ScheduleQuietRefresh {
            schedule_coalesced_refresh();
        }
    });

    let load_more = move |_| {
        if loading.get_untracked() || loading_more.get_untracked() {
            return;
        }
        let Some(cur) = next_cursor.get_untracked() else {
            return;
        };
        let gen = fetch_gen.try_get_value().unwrap_or(0);
        loading_more.set(true);
        let url = build_library_query_url(
            endpoint,
            sort.get_untracked(),
            dir.get_untracked(),
            &debounced_q.get_untracked(),
            favorite_only.get_untracked(),
            None,
            None,
            active_bucket.get_untracked().as_deref(),
            Some(&cur),
            100,
        );
        spawn_local(async move {
            match api_get::<MusicLibraryPage<MusicAlbumSummary>>(&url).await {
                Ok(page) => {
                    let _ = loading_more.try_set(false);
                    if fetch_gen.try_get_value() != Some(gen) {
                        return;
                    }
                    let _ = total_count.try_set(page.total);
                    let _ = next_cursor.try_set(page.next_cursor);
                    let _ = items.try_update(|l| l.extend(page.items));
                }
                Err(e) => {
                    let _ = loading_more.try_set(false);
                    if fetch_gen.try_get_value() != Some(gen) {
                        return;
                    }
                    app.show_toast("bad", &e.message);
                }
            }
        });
    };

    let heading = if compilations_only {
        "Compilations"
    } else {
        "Albums"
    };
    let list_ready = Memo::new(move |_| {
        err_msg.with(Option::is_none) && !(loading.get() && items.with(Vec::is_empty))
    });

    view! {
        <section class="mu-lib-view">
            <MusicPageHeader
                title=heading
                facts=Signal::derive(move || {
                    let n = total_count.get();
                    if !list_ready.get() {
                        FACTS_PENDING.to_string()
                    } else if compilations_only {
                        count_label(n, "compilation", "compilations")
                    } else {
                        count_label(n, "album", "albums")
                    }
                })
            >
                <Show when=move || list_ready.get()>
                    <div class="mu-lib-head-actions">
                        <div class="af-v2-seg" role="group" aria-label="View layout">
                            <button
                                type="button"
                                class=move || {
                                    if view_mode.get() == MusicLibraryViewMode::Grid {
                                        "af-v2-seg-btn af-v2-seg-btn--active"
                                    } else {
                                        "af-v2-seg-btn"
                                    }
                                }
                                aria-pressed=move || (view_mode.get() == MusicLibraryViewMode::Grid).to_string()
                                on:click=move |_| {
                                    view_mode.set(MusicLibraryViewMode::Grid);
                                    persist_section_pref(pref_key, MusicLibraryViewMode::Grid, sort.get_untracked(), dir.get_untracked());
                                }
                            >
                                "Grid"
                            </button>
                            <button
                                type="button"
                                class=move || {
                                    if view_mode.get() == MusicLibraryViewMode::List {
                                        "af-v2-seg-btn af-v2-seg-btn--active"
                                    } else {
                                        "af-v2-seg-btn"
                                    }
                                }
                                aria-pressed=move || (view_mode.get() == MusicLibraryViewMode::List).to_string()
                                on:click=move |_| {
                                    view_mode.set(MusicLibraryViewMode::List);
                                    persist_section_pref(pref_key, MusicLibraryViewMode::List, sort.get_untracked(), dir.get_untracked());
                                }
                            >
                                "List"
                            </button>
                        </div>
                        <LibraryFiltersToggle
                            open=filters_open
                            active_count=active_filter_count
                            panel_id="mu-albums-filters"
                        />
                    </div>
                </Show>
            </MusicPageHeader>

            <Show when=move || list_ready.get()>
            <div
                id="mu-albums-filters"
                class=move || {
                    if filters_open.get() {
                        "mu-lib-toolbar mu-lib-toolbar--open"
                    } else {
                        "mu-lib-toolbar"
                    }
                }
            >
                <div class="mu-lib-toolbar-group">
                    <LibraryFilterField placeholder=format!("Filter {}", heading.to_ascii_lowercase()) label=format!("Filter {heading}") value=filter_q />
                    <button
                        type="button"
                        class="af-v2-btn"
                        data-tone=move || favorite_only.get().then_some("accent")
                        aria-pressed=move || favorite_only.get().to_string()
                        on:click=move |_| favorite_only.update(|v| *v = !*v)
                    >
                        <Icon name=IconName::Heart class="af-icon--sm" />
                        <span>"Favorites"</span>
                    </button>
                </div>
                <div class="mu-lib-toolbar-group">
                    <select
                        class="af-v2-select mu-lib-compact-select"
                        aria-label="Sort albums"
                        prop:value=move || sort.get().as_str()
                        on:change=move |ev| {
                            let next = MusicSort::parse(&event_target_value(&ev));
                            let d = dir.get_untracked();
                            sort.set(next);
                            persist_section_pref(pref_key, view_mode.get_untracked(), next, d);
                        }
                    >
                        <option value="title">"Title"</option>
                        <option value="artist">"Artist"</option>
                        <option value="recently_added">"Recently Added"</option>
                        <option value="year">"Year"</option>
                        <option value="plays">"Most Played"</option>
                        <option value="rating">"Rating"</option>
                        <option value="recently_played">"Recently Played"</option>
                    </select>
                    <button
                        type="button"
                        class="af-v2-icon-btn"
                        aria-label="Toggle sort direction"
                        on:click=move |_| {
                            let next_d = if dir.get_untracked() == SortDir::Asc {
                                SortDir::Desc
                            } else {
                                SortDir::Asc
                            };
                            dir.set(next_d);
                            persist_section_pref(pref_key, view_mode.get_untracked(), sort.get_untracked(), next_d);
                        }
                    >
                        {move || if dir.get() == SortDir::Asc {
                            view! { <Icon name=IconName::ArrowUp class="af-icon--sm" /> }.into_any()
                        } else {
                            view! { <Icon name=IconName::ArrowDown class="af-icon--sm" /> }.into_any()
                        }}
                    </button>
                </div>
            </div>

            <AzJumpBar
                buckets=Signal::derive(move || buckets.get())
                active=active_bucket
            />
            </Show>

            {move || {
                if err_msg.with(Option::is_some) {
                    return view! {
                        <LibraryLoadFailed
                            what=format!("your {}", heading.to_ascii_lowercase())
                            on_retry=Callback::new(move |_| local_reload.update(|v| *v += 1))
                        />
                    }.into_any();
                }
                if loading.get() && items.with(Vec::is_empty) {
                    return view! { <MusicLoading kind=MusicLoadingKind::FilteredGrid /> }.into_any();
                }
                let list = items.get();
                if list.is_empty() {
                    if active_filter_count.get_untracked() > 0
                        || active_bucket.with_untracked(Option::is_some)
                    {
                        return view! {
                            <MusicEmptyState
                                icon=IconName::Search
                                title=format!("No {} found", heading.to_ascii_lowercase())
                                hint=format!("None of your {} match the filters.", heading.to_ascii_lowercase())
                            >
                                <button
                                    type="button"
                                    class="af-v2-btn"
                                    on:click=move |_| {
                                        filter_q.set(String::new());
                                        favorite_only.set(false);
                                        active_bucket.set(None);
                                    }
                                >
                                    "Clear Filters"
                                </button>
                            </MusicEmptyState>
                        }.into_any();
                    }
                    return view! {
                        <MusicEmptyState
                            icon=IconName::Disc3
                            title=format!("No {} yet", heading.to_ascii_lowercase())
                            hint="Albums you add to your library are kept here."
                        >
                            <button
                                type="button"
                                class="af-v2-btn-primary"
                                on:click=move |_| app.navigate("/music/new")
                            >
                                "Find New Albums"
                            </button>
                        </MusicEmptyState>
                    }.into_any();
                }

                match view_mode.get() {
                    MusicLibraryViewMode::Grid => view! {
                        <div class="mu-shelf-grid">
                            {list.into_iter().map(|a| view! {
                                <AlbumCard album=a in_library_route=true />
                            }).collect_view()}
                        </div>
                    }.into_any(),
                    MusicLibraryViewMode::List => {
                        let pin_list = pins.get();
                        view! {
                            <div class="mu-lib-list">
                                {list.into_iter().map(|alb| {
                                    let aid = alb.id.clone();
                                    let href = format!("/music/library/album/{}", encode_uri_component(&aid));
                                    let artist_str = alb.artists.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", ");
                                    let songs = match (alb.library_track_count, alb.track_count) {
                                        (Some(l), Some(t)) if l > 0 && l < t => format!("{l} of {t} songs"),
                                        (_, Some(t)) => count_label(u64::from(t), "song", "songs"),
                                        (Some(l), None) => count_label(u64::from(l), "song", "songs"),
                                        (None, None) => String::new(),
                                    };
                                    let fav_sig = RwSignal::new(alb.favorite);
                                    let pinned_here = pin_list.iter().any(|p| p.kind == MusicPinKind::Album && p.target_id == aid);
                                    let aid_play = StoredValue::new(aid.clone());
                                    let aid_fav = aid.clone();
                                    let menu_open = RwSignal::new(false);
                                    let menu_ref = NodeRef::<leptos::html::Button>::new();
                                    view! {
                                        <div class="mu-lib-list-row">
                                            <button
                                                type="button"
                                                class="mu-lib-list-main"
                                                on:click=move |_| app.navigate(&href)
                                            >
                                                <MusicArtwork art=alb.art.clone() alt=alb.title.clone() size=40 thumb=true />
                                                <span class="mu-lib-list-copy">
                                                    <span class="mu-track-title-line">
                                                        <span class="mu-track-title">{alb.title.clone()}</span>
                                                        {alb.explicit.then(|| view! { <ExplicitBadge /> })}
                                                    </span>
                                                    <span class="mu-lib-list-sub">{artist_str}</span>
                                                </span>
                                            </button>
                                            <span class="mu-lib-list-fact">
                                                {alb.year.map(|y| y.to_string()).unwrap_or_default()}
                                            </span>
                                            <span class="mu-lib-list-fact mu-lib-list-fact--wide">{songs}</span>
                                            <div class="mu-track-actions">
                                                <FavoriteButton
                                                    favorite=Signal::derive(move || fav_sig.get())
                                                    label=alb.title.clone()
                                                    compact=true
                                                    on_toggle=Callback::new(move |next| {
                                                        let u = format!("/api/hub/music/albums/{}/favorite", encode_uri_component(&aid_fav));
                                                        let id_upd = aid_fav.clone();
                                                        start_local_mutation();
                                                        spawn_local(async move {
                                                            match api_put::<MusicEntityFavoriteRequest, serde_json::Value>(
                                                                &u,
                                                                &MusicEntityFavoriteRequest { favorite: next },
                                                            ).await {
                                                                Ok(val) => {
                                                                    let rev = val.get("revision").and_then(serde_json::Value::as_i64);
                                                                    let needs_refresh = rev_gate
                                                                        .try_update_value(|g| g.finish_local_partial_mutation(rev))
                                                                        .unwrap_or(false);
                                                                    let _ = fav_sig.try_set(next);
                                                                    let fav_filter = favorite_only.try_get_untracked().unwrap_or(false);
                                                                    let _ = items.try_update(|list| {
                                                                        if fav_filter && !next {
                                                                            list.retain(|a| a.id != id_upd);
                                                                            total_count.update(|t| *t = t.saturating_sub(1));
                                                                        } else if let Some(slot) = list.iter_mut().find(|a| a.id == id_upd) {
                                                                            slot.favorite = next;
                                                                        }
                                                                    });
                                                                    if needs_refresh {
                                                                        schedule_coalesced_refresh();
                                                                    }
                                                                }
                                                                Err(e) => {
                                                                    let needs_refresh = rev_gate
                                                                        .try_update_value(|g| g.finish_local_partial_mutation(None))
                                                                        .unwrap_or(false);
                                                                    if needs_refresh {
                                                                        schedule_coalesced_refresh();
                                                                    }
                                                                    app.show_toast("bad", &e.message);
                                                                }
                                                            }
                                                        });
                                                    })
                                                />
                                                <HeaderOverflowMenu
                                                    open=menu_open
                                                    trigger_ref=menu_ref
                                                    title=alb.title.clone()
                                                    menu_label="Album actions"
                                                >
                                                    <button
                                                        type="button"
                                                        class="mh-menu-item"
                                                        role="menuitem"
                                                    on:click=move |_| {
                                                        menu_open.set(false);
                                                        let id = aid_play.get_value();
                                                        let u = format!("/api/hub/music/library/albums/{}", encode_uri_component(&id));
                                                        let ticket = music.map(|m| m.unlock_for_upcoming_play());
                                                        spawn_local(async move {
                                                            let res = api_get::<MusicAlbumPage>(&u).await;
                                                            if let (Some(m), Some(t)) = (music, ticket) {
                                                                if !m.is_play_wanted(t) {
                                                                    return;
                                                                }
                                                            }
                                                            match res {
                                                                Ok(page) => {
                                                                    if let Some(m) = music {
                                                                        m.play_now(page.tracks, 0, format!("library:album:{id}"));
                                                                    }
                                                                }
                                                                Err(e) => app.show_toast("bad", &e.message),
                                                            }
                                                        });
                                                    }
                                                    >
                                                        <Icon name=IconName::Play class="af-icon--sm" />
                                                        <span>"Play"</span>
                                                    </button>
                                                    <button
                                                        type="button"
                                                        class="mh-menu-item"
                                                        role="menuitem"
                                                    on:click=move |_| {
                                                        menu_open.set(false);
                                                        let id = aid_play.get_value();
                                                        let u = format!("/api/hub/music/library/albums/{}", encode_uri_component(&id));
                                                        spawn_local(async move {
                                                            match api_get::<MusicAlbumPage>(&u).await {
                                                                Ok(page) if page.tracks.is_empty() => {
                                                                    app.show_toast("warn", "No songs to add from this album.");
                                                                }
                                                                Ok(page) => {
                                                                    if let Some(m) = music {
                                                                        m.open_add_to_playlist(page.tracks);
                                                                    }
                                                                }
                                                                Err(e) => app.show_toast("bad", &e.message),
                                                            }
                                                        });
                                                    }
                                                    >
                                                        <Icon name=IconName::ListPlus class="af-icon--sm" />
                                                        <span>"Add to Playlist"</span>
                                                    </button>
                                                    <button
                                                        type="button"
                                                        class="mh-menu-item"
                                                        role="menuitem"
                                                    on:click=move |_| {
                                                        menu_open.set(false);
                                                        let id = aid_play.get_value();
                                                        spawn_local(async move {
                                                            match toggle_music_pin(MusicPinKind::Album, &id).await {
                                                                Ok((pinned, updated)) => {
                                                                    let _ = on_pins_changed.try_run(updated);
                                                                    app.show_toast("ok", if pinned { "Pinned album." } else { "Unpinned album." });
                                                                }
                                                                Err(e) => app.show_toast("warn", &e),
                                                            }
                                                        });
                                                    }
                                                    >
                                                        <Icon name=if pinned_here { IconName::PinOff } else { IconName::Pin } class="af-icon--sm" />
                                                        <span>{if pinned_here { "Unpin" } else { "Pin to Library" }}</span>
                                                    </button>
                                                </HeaderOverflowMenu>
                                            </div>
                                        </div>
                                    }
                                }).collect_view()}
                            </div>
                        }.into_any()
                    }
                }
            }}

            <Show when=move || next_cursor.with(Option::is_some)>
                <div class="mu-load-more-wrap">
                    <button
                        type="button"
                        class="af-v2-btn"
                        disabled=move || loading_more.get()
                        on:click=load_more
                    >
                        {move || if loading_more.get() { "Loading…" } else { "Load More" }}
                    </button>
                </div>
            </Show>
        </section>
    }
}

// =============================================================================================
// 4. Artists Master-Detail Pane (Desktop) + List (Phone)
// =============================================================================================

#[component]
fn ArtistsLibraryView(
    pins: Signal<Vec<MusicPin>>,
    reload_trigger: Signal<u64>,
    on_pins_changed: Callback<Vec<MusicPin>>,
    on_get_info: Callback<Vec<MusicTrack>>,
    on_replace: Callback<MusicTrack>,
) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();

    let filter_q = RwSignal::new(String::new());
    let debounced_q = RwSignal::new(String::new());
    let favorite_only = RwSignal::new(false);
    let active_bucket = RwSignal::new(None::<String>);
    let filters_open = RwSignal::new(false);
    let active_filter_count = Signal::derive(move || {
        usize::from(filter_q.with(|q| !q.trim().is_empty())) + usize::from(favorite_only.get())
    });

    let artists = RwSignal::new(Vec::<MusicArtistSummary>::new());
    let total_count = RwSignal::new(0u64);
    let buckets = RwSignal::new(Vec::<(String, u32)>::new());
    let next_cursor = RwSignal::new(None::<String>);
    let loading = RwSignal::new(true);
    let loading_more = RwSignal::new(false);
    let err_msg = RwSignal::new(None::<String>);
    let local_reload = RwSignal::new(0u64);
    let fetch_gen = StoredValue::new(0u64);
    let rev_gate = StoredValue::new(LibraryRevisionGate::new(
        music
            .map(|m| m.library_revision.get_untracked())
            .unwrap_or(0),
    ));
    let coalesce_seq = StoredValue::new(0u64);
    let coalesce_trig = RwSignal::new(0u64);
    let last_reload_trigger = StoredValue::new(reload_trigger.get_untracked());
    let last_local_reload = StoredValue::new(0u64);

    // Selected artist for desktop detail pane
    let selected_id = RwSignal::new(None::<String>);
    let detail = RwSignal::new(None::<Result<MusicArtistPage, String>>);
    let detail_loading = RwSignal::new(false);

    let start_local_mutation = move || {
        let _ = fetch_gen.try_update_value(|v| *v = v.wrapping_add(1));
        let _ = rev_gate.try_update_value(LibraryRevisionGate::begin_local_mutation);
    };

    let q_seq = StoredValue::new(0u64);
    Effect::new(move |_| {
        let q = filter_q.get();
        let seq = q_seq
            .try_update_value(|s| {
                *s = s.wrapping_add(1);
                *s
            })
            .unwrap_or(1);
        spawn_local(async move {
            TimeoutFuture::new(220).await;
            if q_seq.try_get_value() == Some(seq)
                && debounced_q
                    .try_with_untracked(|cur| cur != &q)
                    .unwrap_or(false)
            {
                let _ = debounced_q.try_set(q);
            }
        });
    });

    let refresh_selected_detail_quietly = move || {
        let Some(aid) = selected_id.try_get_untracked().flatten() else {
            return;
        };
        spawn_local(async move {
            let url = format!(
                "/api/hub/music/library/artists/{}",
                encode_uri_component(&aid)
            );
            if let Ok(page) = api_get::<MusicArtistPage>(&url).await {
                if selected_id.try_get_untracked().flatten().as_deref() == Some(aid.as_str()) {
                    let _ = detail.try_set(Some(Ok(page)));
                }
            }
        });
    };

    let run_quiet_refresh = move || {
        let Some(q) = debounced_q.try_get_untracked() else {
            return;
        };
        let Some(fav) = favorite_only.try_get_untracked() else {
            return;
        };
        let Some(b) = active_bucket.try_get_untracked() else {
            return;
        };
        let prev_loaded = artists.try_with_untracked(Vec::len).unwrap_or(0);
        let ws_rev = music
            .and_then(|m| m.library_revision.try_get_untracked())
            .unwrap_or(0);
        let gen = fetch_gen
            .try_update_value(|v| {
                *v = v.wrapping_add(1);
                *v
            })
            .unwrap_or(1);
        let _ = rev_gate.try_update_value(LibraryRevisionGate::on_refresh_started);
        spawn_local(async move {
            match fetch_library_pages_preserving_count::<MusicArtistSummary>(
                "artists",
                MusicSort::Title,
                SortDir::Asc,
                &q,
                fav,
                None,
                None,
                b.as_deref(),
                200,
                prev_loaded,
            )
            .await
            {
                Ok(page) => {
                    if fetch_gen.try_get_value() != Some(gen) {
                        return;
                    }
                    let first_id = page.items.first().map(|a| a.id.clone());
                    let has_detail_pane = web_sys::window()
                        .and_then(|w| w.inner_width().ok())
                        .and_then(|v| v.as_f64())
                        .is_none_or(|w| w >= 960.0);
                    let cur = selected_id.try_get_untracked().flatten();
                    let keep_cur = has_detail_pane
                        && cur
                            .as_deref()
                            .is_some_and(|cid| page.items.iter().any(|a| a.id == cid));
                    if !keep_cur {
                        let _ = selected_id.try_set(if has_detail_pane { first_id } else { None });
                    }
                    let _ = total_count.try_set(page.total);
                    let _ = buckets.try_set(page.buckets);
                    let _ = next_cursor.try_set(page.next_cursor);
                    let _ = artists.try_set(page.items);
                    let _ = err_msg.try_set(None);
                    let _ = loading.try_set(false);
                    let _ = loading_more.try_set(false);
                    let follow_up = rev_gate
                        .try_update_value(|g| g.on_full_refresh_completed(ws_rev))
                        .unwrap_or(false);
                    if follow_up {
                        let _ = coalesce_trig.try_update(|v| *v = v.wrapping_add(1));
                    }
                    if keep_cur {
                        refresh_selected_detail_quietly();
                    }
                }
                Err(e) => {
                    if fetch_gen.try_get_value() != Some(gen) {
                        return;
                    }
                    let _ = rev_gate.try_update_value(LibraryRevisionGate::on_refresh_failed);
                    if artists.try_with_untracked(Vec::is_empty).unwrap_or(false) {
                        let _ = err_msg.try_set(Some(e));
                    }
                    let _ = loading.try_set(false);
                }
            }
        });
    };

    let schedule_coalesced_refresh = move || {
        let seq = coalesce_seq
            .try_update_value(|s| {
                *s = s.wrapping_add(1);
                *s
            })
            .unwrap_or(1);
        spawn_local(async move {
            TimeoutFuture::new(REVISION_COALESCE_MS).await;
            if coalesce_seq.try_get_value() == Some(seq)
                && rev_gate
                    .try_with_value(LibraryRevisionGate::should_execute_coalesced_refresh)
                    .unwrap_or(false)
            {
                run_quiet_refresh();
            }
        });
    };

    Effect::new(move |_| {
        if coalesce_trig.get() == 0 {
            return;
        }
        schedule_coalesced_refresh();
    });

    // Query-change effect: resets page 1 only when query params change.
    Effect::new(move |_| {
        let q = debounced_q.get();
        let fav = favorite_only.get();
        let b = active_bucket.get();
        let ws_rev = music
            .map(|m| m.library_revision.get_untracked())
            .unwrap_or(0);
        let gen = fetch_gen
            .try_update_value(|v| {
                *v = v.wrapping_add(1);
                *v
            })
            .unwrap_or(1);
        let _ = rev_gate.try_update_value(LibraryRevisionGate::on_refresh_started);
        let url = build_library_query_url(
            "artists",
            MusicSort::Title,
            SortDir::Asc,
            &q,
            fav,
            None,
            None,
            b.as_deref(),
            None,
            200,
        );
        loading.set(true);
        loading_more.set(false);
        next_cursor.set(None);
        err_msg.set(None);
        spawn_local(async move {
            match api_get::<MusicLibraryPage<MusicArtistSummary>>(&url).await {
                Ok(page) => {
                    if fetch_gen.try_get_value() != Some(gen) {
                        return;
                    }
                    let first_id = page.items.first().map(|a| a.id.clone());
                    let has_detail_pane = web_sys::window()
                        .and_then(|w| w.inner_width().ok())
                        .and_then(|v| v.as_f64())
                        .is_none_or(|w| w >= 960.0);
                    let cur = selected_id.try_get_untracked().flatten();
                    let keep_cur = has_detail_pane
                        && cur
                            .as_deref()
                            .is_some_and(|cid| page.items.iter().any(|a| a.id == cid));
                    if !keep_cur {
                        let _ = selected_id.try_set(if has_detail_pane { first_id } else { None });
                    }
                    let _ = total_count.try_set(page.total);
                    let _ = buckets.try_set(page.buckets);
                    let _ = next_cursor.try_set(page.next_cursor);
                    let _ = artists.try_set(page.items);
                    let _ = loading.try_set(false);
                    let follow_up = rev_gate
                        .try_update_value(|g| g.on_full_refresh_completed(ws_rev))
                        .unwrap_or(false);
                    if follow_up {
                        let _ = coalesce_trig.try_update(|v| *v = v.wrapping_add(1));
                    }
                }
                Err(e) => {
                    if fetch_gen.try_get_value() != Some(gen) {
                        return;
                    }
                    let _ = rev_gate.try_update_value(LibraryRevisionGate::on_refresh_failed);
                    let _ = err_msg.try_set(Some(e.message));
                    let _ = loading.try_set(false);
                }
            }
        });
    });

    // External reload trigger: quiet refresh preserving selected artist & scroll.
    Effect::new(move |_| {
        let trig = reload_trigger.get();
        let loc = local_reload.get();
        let prev_t = last_reload_trigger.try_get_value().unwrap_or(0);
        let prev_l = last_local_reload.try_get_value().unwrap_or(0);
        if trig == prev_t && loc == prev_l {
            return;
        }
        let _ = last_reload_trigger.try_set_value(trig);
        let _ = last_local_reload.try_set_value(loc);
        run_quiet_refresh();
    });

    // Coalesced WS library_revision effect.
    Effect::new(move |_| {
        let Some(m) = music else {
            return;
        };
        let rev = m.library_revision.get();
        let action = rev_gate
            .try_update_value(|g| g.on_ws_revision(rev))
            .unwrap_or(RevisionAction::Skip);
        if action == RevisionAction::ScheduleQuietRefresh {
            schedule_coalesced_refresh();
        }
    });

    // Fetch selected artist's library detail pane when selected_id changes
    Effect::new(move |_| {
        let Some(aid) = selected_id.get() else {
            detail.set(None);
            return;
        };
        detail_loading.set(true);
        spawn_local(async move {
            let url = format!(
                "/api/hub/music/library/artists/{}",
                encode_uri_component(&aid)
            );
            let res = api_get::<MusicArtistPage>(&url)
                .await
                .map_err(|e| e.message);
            if selected_id.try_get_untracked().flatten().as_deref() == Some(aid.as_str()) {
                let _ = detail.try_set(Some(res));
                let _ = detail_loading.try_set(false);
            }
        });
    });

    let load_more_artists = move |_| {
        if loading.get_untracked() || loading_more.get_untracked() {
            return;
        }
        let Some(cur) = next_cursor.get_untracked() else {
            return;
        };
        let gen = fetch_gen.try_get_value().unwrap_or(0);
        loading_more.set(true);
        let url = build_library_query_url(
            "artists",
            MusicSort::Title,
            SortDir::Asc,
            &debounced_q.get_untracked(),
            favorite_only.get_untracked(),
            None,
            None,
            active_bucket.get_untracked().as_deref(),
            Some(&cur),
            200,
        );
        spawn_local(async move {
            match api_get::<MusicLibraryPage<MusicArtistSummary>>(&url).await {
                Ok(page) => {
                    let _ = loading_more.try_set(false);
                    if fetch_gen.try_get_value() != Some(gen) {
                        return;
                    }
                    let _ = total_count.try_set(page.total);
                    let _ = next_cursor.try_set(page.next_cursor);
                    let _ = artists.try_update(|l| l.extend(page.items));
                }
                Err(e) => {
                    let _ = loading_more.try_set(false);
                    if fetch_gen.try_get_value() != Some(gen) {
                        return;
                    }
                    app.show_toast("bad", &e.message);
                }
            }
        });
    };

    let list_ready = Memo::new(move |_| {
        err_msg.with(Option::is_none) && !(loading.get() && artists.with(Vec::is_empty))
    });

    view! {
        <section class="mu-lib-view">
            <MusicPageHeader
                title="Artists"
                facts=Signal::derive(move || {
                    if list_ready.get() {
                        count_label(total_count.get(), "artist", "artists")
                    } else {
                        FACTS_PENDING.to_string()
                    }
                })
            >
                <Show when=move || list_ready.get()>
                    <div class="mu-lib-head-actions">
                        <LibraryFiltersToggle
                            open=filters_open
                            active_count=active_filter_count
                            panel_id="mu-artists-filters"
                        />
                    </div>
                </Show>
            </MusicPageHeader>

            <Show when=move || list_ready.get()>
            <div
                id="mu-artists-filters"
                class=move || {
                    if filters_open.get() {
                        "mu-lib-toolbar mu-lib-toolbar--open"
                    } else {
                        "mu-lib-toolbar"
                    }
                }
            >
                <div class="mu-lib-toolbar-group">
                    <LibraryFilterField placeholder="Filter artists" label="Filter artists" value=filter_q />
                    <button
                        type="button"
                        class="af-v2-btn"
                        data-tone=move || favorite_only.get().then_some("accent")
                        aria-pressed=move || favorite_only.get().to_string()
                        aria-label="Favorites"
                        title="Favorites"
                        on:click=move |_| favorite_only.update(|v| *v = !*v)
                    >
                        <Icon name=IconName::Heart class="af-icon--sm" />
                        <span>"Favorites"</span>
                    </button>
                </div>
            </div>

            <AzJumpBar
                buckets=Signal::derive(move || buckets.get())
                active=active_bucket
            />
            </Show>

            {move || {
                if err_msg.with(Option::is_some) {
                    return view! {
                        <LibraryLoadFailed
                            what="your artists"
                            on_retry=Callback::new(move |_| local_reload.update(|v| *v += 1))
                        />
                    }.into_any();
                }
                if loading.get() && artists.with(Vec::is_empty) {
                    return view! { <MusicLoading kind=MusicLoadingKind::FilteredRows /> }.into_any();
                }
                let list = artists.get();
                if list.is_empty() {
                    return view! {
                        <MusicEmptyState
                            icon=IconName::Mic2
                            title="No artists found"
                            hint="The artists of the songs and albums in your library are listed here."
                        />
                    }.into_any();
                }

                view! {
                    <div class="mu-artists-split">
                        <div class="mu-artists-master" role="listbox" aria-label="Library artists">
                            {list.into_iter().map(|art| {
                                let aid = art.id.clone();
                                let aid_sel = aid.clone();
                                let aid_chk = aid.clone();
                                let href = format!("/music/library/artist/{}", encode_uri_component(&aid));
                                view! {
                                    <button
                                        type="button"
                                        class=move || {
                                            if selected_id.with(|cur| cur.as_deref() == Some(aid_chk.as_str())) {
                                                "mu-artist-list-row mu-artist-list-row--active"
                                            } else {
                                                "mu-artist-list-row"
                                            }
                                        }
                                        role="option"
                                        aria-selected=move || {
                                            selected_id.with(|cur| cur.as_deref() == Some(aid.as_str())).to_string()
                                        }
                                        on:click=move |_| {
                                            let is_mobile = web_sys::window()
                                                .and_then(|w| w.inner_width().ok())
                                                .and_then(|v| v.as_f64())
                                                .is_some_and(|w| w < 960.0);
                                            if is_mobile {
                                                app.navigate(&href);
                                            } else {
                                                selected_id.set(Some(aid_sel.clone()));
                                            }
                                        }
                                    >
                                        <MusicArtwork
                                            art=art.art.clone()
                                            alt=art.name.clone()
                                            size=42
                                            shape=MusicArtworkShape::Circle
                                            thumb=true
                                        />
                                        <span class="mu-artist-list-copy">
                                            <span class="mu-card-title">{art.name}</span>
                                            {art.subtitle.map(|sub| view! {
                                                <span class="mu-card-meta">{sub}</span>
                                            })}
                                        </span>
                                        {art.favorite.then(|| view! {
                                            <Icon name=IconName::Heart class="af-icon--sm mu-artist-fav-dot" />
                                        })}
                                        <Icon name=IconName::ChevronRight class="af-icon--sm mu-artist-row-chevron" />
                                    </button>
                                }
                            }).collect_view()}
                            <Show when=move || next_cursor.with(Option::is_some)>
                                <div class="mu-load-more-wrap">
                                    <button
                                        type="button"
                                        class="af-v2-btn af-v2-btn--sm"
                                        disabled=move || loading_more.get()
                                        on:click=load_more_artists
                                    >
                                        {move || {
                                            if loading_more.get() {
                                                "Loading…".to_string()
                                            } else {
                                                let loaded = artists.with(Vec::len);
                                                let total = total_count.get();
                                                if total > loaded as u64 {
                                                    format!("Load More Artists ({loaded} of {total})")
                                                } else {
                                                    "Load More Artists".to_string()
                                                }
                                            }
                                        }}
                                    </button>
                                </div>
                            </Show>
                        </div>

                        <div class="mu-artists-detail" aria-label="Selected artist library details">
                            {move || {
                                if detail_loading.get() && detail.with(Option::is_none) {
                                    return view! { <MusicLoading kind=MusicLoadingKind::Detail /> }.into_any();
                                }
                                match detail.get() {
                                    None => view! {
                                        <MusicEmptyState
                                            icon=IconName::Mic2
                                            title="Pick an artist"
                                            hint="Their albums and songs in your library show here."
                                        />
                                    }.into_any(),
                                    Some(Err(_)) => view! {
                                        <LibraryLoadFailed
                                            what="this artist"
                                            on_retry=Callback::new(move |_| local_reload.update(|v| *v += 1))
                                        />
                                    }.into_any(),
                                    Some(Ok(page)) => {
                                        let a = page.artist.clone();
                                        let aid = a.id.clone();
                                        let cat_href = format!("/music/artist/{}", encode_uri_component(&aid));
                                        let mut lib_albums = Vec::new();
                                        let mut lib_tracks = Vec::new();
                                        for shelf in &page.shelves {
                                            for item in &shelf.items {
                                                match item {
                                                    MusicItem::Album(al) => lib_albums.push(al.clone()),
                                                    MusicItem::Track(tr) | MusicItem::Video(tr) => lib_tracks.push(tr.clone()),
                                                    _ => {}
                                                }
                                            }
                                        }
                                        let play_tracks = lib_tracks.clone();
                                        let shuf_tracks = lib_tracks.clone();
                                        let all_tracks = Arc::new(lib_tracks.clone());
                                        let aid_play = aid.clone();
                                        let aid_shuf = aid.clone();
                                        let aid_stn = aid.clone();
                                        let aid_fav = aid.clone();
                                        let aid_pin = aid.clone();
                                        let aid_src = aid.clone();
                                        let fav_sig = RwSignal::new(a.favorite);
                                        let pinned_here = pins.with(|l| l.iter().any(|p| p.kind == MusicPinKind::Artist && p.target_id == aid));

                                        view! {
                                            <div class="mu-lib-sections">
                                                <header class="mu-lib-pane-head">
                                                    <MusicArtwork
                                                        art=a.art.clone()
                                                        alt=a.name.clone()
                                                        size=80
                                                        shape=MusicArtworkShape::Circle
                                                    />
                                                    <div class="mu-lib-pane-copy">
                                                        <h2 class="mu-lib-pane-title">
                                                            {
                                                                let cat_href_click = cat_href.clone();
                                                                view! {
                                                                    <a
                                                                        class="mu-lib-pane-link"
                                                                        href=cat_href
                                                                        title="Open the full artist page"
                                                                        on:click=move |ev| {
                                                                            if ev.meta_key() || ev.ctrl_key() || ev.shift_key() || ev.alt_key() {
                                                                                return;
                                                                            }
                                                                            ev.prevent_default();
                                                                            app.navigate(&cat_href_click);
                                                                        }
                                                                    >
                                                                        <span>{a.name.clone()}</span>
                                                                        <Icon name=IconName::ChevronRight class="af-icon--sm" />
                                                                    </a>
                                                                }
                                                            }
                                                        </h2>
                                                        <p class="mu-lib-pane-facts">
                                                            {format!(
                                                                "{} · {}",
                                                                count_label(lib_albums.len() as u64, "album", "albums"),
                                                                count_label(lib_tracks.len() as u64, "song", "songs"),
                                                            )}
                                                        </p>
                                                        <div class="mu-lib-head-actions mu-lib-pane-actions">
                                                            <button
                                                                type="button"
                                                                class="af-v2-btn-primary"
                                                                disabled=play_tracks.is_empty()
                                                                on:click=move |_| {
                                                                    if let Some(m) = music {
                                                                        m.play_now(play_tracks.clone(), 0, format!("library:artist:{aid_play}"));
                                                                    }
                                                                }
                                                            >
                                                                <Icon name=IconName::Play class="af-icon--sm" />
                                                                <span>"Play"</span>
                                                            </button>
                                                            <button
                                                                type="button"
                                                                class="af-v2-btn"
                                                                disabled=shuf_tracks.is_empty()
                                                                on:click=move |_| {
                                                                    if let Some(m) = music {
                                                                        m.shuffle_play(shuf_tracks.clone(), format!("library:artist:{aid_shuf}"));
                                                                    }
                                                                }
                                                            >
                                                                <Icon name=IconName::Shuffle class="af-icon--sm" />
                                                                <span>"Shuffle"</span>
                                                            </button>
                                                            <button
                                                                type="button"
                                                                class="af-v2-btn"
                                                                on:click=move |_| {
                                                                    if let Some(m) = music {
                                                                        m.start_station(MusicStationSeed::Artist(aid_stn.clone()));
                                                                    }
                                                                }
                                                            >
                                                                <Icon name=IconName::Radio class="af-icon--sm" />
                                                                <span>"Station"</span>
                                                            </button>
                                                            <FavoriteButton
                                                                favorite=Signal::derive(move || fav_sig.get())
                                                                label=a.name.clone()
                                                                compact=true
                                                                on_toggle=Callback::new(move |next| {
                                                                    let u = format!("/api/hub/music/artists/{}/favorite", encode_uri_component(&aid_fav));
                                                                    let id_upd = aid_fav.clone();
                                                                    start_local_mutation();
                                                                    spawn_local(async move {
                                                                        match api_put::<MusicEntityFavoriteRequest, serde_json::Value>(
                                                                            &u,
                                                                            &MusicEntityFavoriteRequest { favorite: next },
                                                                        ).await {
                                                                            Ok(val) => {
                                                                                let rev = val.get("revision").and_then(serde_json::Value::as_i64);
                                                                                let needs_refresh = rev_gate
                                                                                    .try_update_value(|g| g.finish_local_partial_mutation(rev))
                                                                                    .unwrap_or(false);
                                                                                let _ = fav_sig.try_set(next);
                                                                                let fav_filter = favorite_only.try_get_untracked().unwrap_or(false);
                                                                                let _ = artists.try_update(|list| {
                                                                                    if fav_filter && !next {
                                                                                        list.retain(|a| a.id != id_upd);
                                                                                        total_count.update(|t| *t = t.saturating_sub(1));
                                                                                    } else if let Some(slot) = list.iter_mut().find(|a| a.id == id_upd) {
                                                                                        slot.favorite = next;
                                                                                    }
                                                                                });
                                                                                if needs_refresh {
                                                                                    schedule_coalesced_refresh();
                                                                                }
                                                                            }
                                                                            Err(e) => {
                                                                                let needs_refresh = rev_gate
                                                                                    .try_update_value(|g| g.finish_local_partial_mutation(None))
                                                                                    .unwrap_or(false);
                                                                                if needs_refresh {
                                                                                    schedule_coalesced_refresh();
                                                                                }
                                                                                app.show_toast("bad", &e.message);
                                                                            }
                                                                        }
                                                                    });
                                                                })
                                                            />
                                                            <button
                                                                type="button"
                                                                class="af-v2-icon-btn"
                                                                data-variant="ghost"
                                                                data-tone=pinned_here.then_some("accent")
                                                                aria-label=if pinned_here {
                                                                    format!("Unpin {}", a.name)
                                                                } else {
                                                                    format!("Pin {} to Library", a.name)
                                                                }
                                                                aria-pressed=pinned_here.to_string()
                                                                title=if pinned_here { "Unpin" } else { "Pin to Library" }
                                                                on:click=move |_| {
                                                                    let id_p = aid_pin.clone();
                                                                    spawn_local(async move {
                                                                        match toggle_music_pin(MusicPinKind::Artist, &id_p).await {
                                                                            Ok((pinned, updated)) => {
                                                                                let _ = on_pins_changed.try_run(updated);
                                                                                app.show_toast("ok", if pinned { "Pinned artist." } else { "Unpinned." });
                                                                            }
                                                                            Err(e) => app.show_toast("warn", &e),
                                                                        }
                                                                    });
                                                                }
                                                            >
                                                                <Icon name=if pinned_here { IconName::PinOff } else { IconName::Pin } class="af-icon--sm" />
                                                            </button>
                                                        </div>
                                                    </div>
                                                </header>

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

                                                {(!lib_tracks.is_empty()).then(|| view! {
                                                    <section class="mu-shelf">
                                                        <MusicSectionHead title="Songs" />
                                                        <div class="mu-track-list">
                                                            {lib_tracks.into_iter().enumerate().map(|(i, t)| {
                                                                let mk = format!("art-pane:{aid_src}:{}:{i}", t.track_ref);
                                                                view! {
                                                                    <TrackRow
                                                                        track=t
                                                                        index=i as u32 + 1
                                                                        queue_tracks=all_tracks.clone()
                                                                        queue_index=i
                                                                        queue_source=format!("library:artist:{aid_src}")
                                                                        menu_key=mk
                                                                        on_get_info=Callback::new(move |tr| on_get_info.run(vec![tr]))
                                                                        on_replace=on_replace
                                                                        on_state_change=Callback::new(move |_| local_reload.update(|v| *v += 1))
                                                                    />
                                                                }
                                                            }).collect_view()}
                                                        </div>
                                                    </section>
                                                })}
                                            </div>
                                        }.into_any()
                                    }
                                }
                            }}
                        </div>
                    </div>
                }.into_any()
            }}
        </section>
    }
}

// =============================================================================================
// 5. Playlists & Folders Browser View (`/music/library/playlists`)
// =============================================================================================

#[component]
fn FolderCardOverflowMenu(
    folder: MusicPlaylistFolder,
    on_edit_folder: Callback<MusicPlaylistFolder>,
    on_delete_folder: Callback<MusicPlaylistFolder>,
) -> impl IntoView {
    let open = RwSignal::new(false);
    let trigger_ref = NodeRef::<leptos::html::Button>::new();
    let placement = RwSignal::new(MenuPlacement::default());
    let title = StoredValue::new(folder.title.clone());
    let folder_sv = StoredValue::new(folder);

    Effect::new(move |prev: Option<bool>| {
        let is_open = open.get();
        if is_open && prev != Some(true) {
            if let Some(btn) = trigger_ref.get_untracked() {
                placement.set(menu_placement(&btn));
            }
        }
        is_open
    });

    view! {
        <div class="mu-menu-wrap" data-mu-track-menu="1">
            <button
                node_ref=trigger_ref
                type="button"
                class="af-v2-icon-btn mu-touch-btn"
                data-variant="ghost"
                aria-haspopup="menu"
                aria-expanded=move || open.get().to_string()
                aria-label=format!("More actions for folder {}", title.get_value())
                on:click=move |ev| {
                    ev.stop_propagation();
                    open.update(|v| *v = !*v);
                }
                on:keydown=move |ev| {
                    if matches!(ev.key().as_str(), "ArrowDown" | "ArrowUp") && !open.get_untracked() {
                        ev.prevent_default();
                        ev.stop_propagation();
                        open.set(true);
                    }
                }
            >
                <Icon name=IconName::MoreHorizontal class="af-icon--sm" />
            </button>
            <Show when=move || open.get()>
                <MenuSheetPortal
                    placement=placement.into()
                    trigger_ref=trigger_ref
                    title=title.get_value()
                    aria_label="Folder actions"
                    menu_class="mu-head-menu"
                    on_close=Callback::new(move |()| {
                        let _ = open.try_set(false);
                    })
                >
                    <button
                        type="button"
                        class="mh-menu-item"
                        role="menuitem"
                        on:click=move |_| {
                            open.set(false);
                            on_edit_folder.run(folder_sv.get_value());
                        }
                    >
                        <Icon name=IconName::Pencil class="af-icon--sm" />
                        <span>"Rename / Move"</span>
                    </button>
                    <button
                        type="button"
                        class="mh-menu-item"
                        data-tone="bad"
                        role="menuitem"
                        on:click=move |_| {
                            open.set(false);
                            on_delete_folder.run(folder_sv.get_value());
                        }
                    >
                        <Icon name=IconName::Trash2 class="af-icon--sm" />
                        <span>"Delete Folder"</span>
                    </button>
                </MenuSheetPortal>
            </Show>
        </div>
    }
}

/// Whether a playlist belongs in the list for the open folder, the type filter and the typed text.
/// Outside of folders the ones in a folder are found in it; only a filter looks through all of them.
fn playlist_is_listed(
    p: &MusicPlaylistSummary,
    folders: &[MusicPlaylistFolder],
    folder_id: Option<&str>,
    kind_filter: &str,
    needle: &str,
) -> bool {
    let own_folder = p
        .folder_id
        .as_deref()
        .filter(|id| folders.iter().any(|f| f.id == *id));
    let narrowed = kind_filter != "all" || !needle.is_empty();
    if own_folder != folder_id && (folder_id.is_some() || !narrowed) {
        return false;
    }
    let kind_fits = match kind_filter {
        "user" => p.kind == MusicPlaylistKind::User,
        "smart" => p.kind == MusicPlaylistKind::Smart,
        "collab" => p.collaborative,
        _ => true,
    };
    kind_fits
        && (needle.is_empty()
            || p.title.to_ascii_lowercase().contains(needle)
            || p.description.to_ascii_lowercase().contains(needle))
}

#[component]
#[allow(clippy::too_many_arguments)]
fn PlaylistsLibraryView(
    folders: Signal<Vec<MusicPlaylistFolder>>,
    playlists: Signal<Vec<MusicPlaylistSummary>>,
    loading: Signal<bool>,
    err_msg: Signal<Option<String>>,
    on_retry: Callback<()>,
    on_new_playlist: Callback<Option<String>>,
    on_new_smart: Callback<Option<String>>,
    on_new_folder: Callback<Option<String>>,
    on_edit_folder: Callback<MusicPlaylistFolder>,
    on_delete_folder: Callback<MusicPlaylistFolder>,
) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();
    let saved = read_section_pref("playlists", MusicSort::RecentlyAdded, SortDir::Desc);
    let view_mode = RwSignal::new(saved.view);
    let prefs_hydrated = StoredValue::new(music.is_some_and(|m| m.prefs_loaded.get_untracked()));
    Effect::new(move |_| {
        let Some(m) = music else {
            return;
        };
        if !m.prefs_loaded.get() || prefs_hydrated.try_get_value().unwrap_or(true) {
            return;
        }
        let _ = prefs_hydrated.try_set_value(true);
        let p = read_section_pref("playlists", MusicSort::RecentlyAdded, SortDir::Desc);
        if view_mode.try_get_untracked() != Some(p.view) {
            let _ = view_mode.try_set(p.view);
        }
    });
    let kind_filter = RwSignal::new("all");
    let active_folder_id = RwSignal::new(None::<String>);
    let filter_q = RwSignal::new(String::new());
    let filters_open = RwSignal::new(false);
    let active_filter_count = Signal::derive(move || {
        usize::from(filter_q.with(|q| !q.trim().is_empty()))
            + usize::from(kind_filter.get() != "all")
    });
    let phone_more_open = RwSignal::new(false);
    let phone_more_ref = NodeRef::<leptos::html::Button>::new();
    let phone_more_placement = RwSignal::new(MenuPlacement::default());
    Effect::new(move |prev: Option<bool>| {
        let is_open = phone_more_open.get();
        if is_open && prev != Some(true) {
            if let Some(btn) = phone_more_ref.get_untracked() {
                phone_more_placement.set(menu_placement(&btn));
            }
        }
        is_open
    });

    let list_ready = Memo::new(move |_| {
        err_msg.with(Option::is_none) && !(loading.get() && playlists.with(Vec::is_empty))
    });

    view! {
        <section class="mu-lib-view">
            {move || active_folder_id.get().map(|cur_fid| {
                let all_f = folders.get();
                let parent_id = all_f
                    .iter()
                    .find(|x| x.id == cur_fid)
                    .and_then(|x| x.parent_id.clone());
                let back_label = parent_id
                    .as_ref()
                    .and_then(|pid| all_f.iter().find(|x| &x.id == pid))
                    .map(|f| f.title.clone())
                    .unwrap_or_else(|| "Playlists".to_string());
                let target_parent = parent_id;
                view! {
                    <MusicBackLink
                        label=back_label
                        on_click=Callback::new(move |()| active_folder_id.set(target_parent.clone()))
                    />
                }
            })}

            <MusicPageHeader
                title=Signal::derive(move || {
                    active_folder_id
                        .get()
                        .and_then(|cur_fid| {
                            folders.with(|list| {
                                list.iter()
                                    .find(|f| f.id == cur_fid)
                                    .map(|f| f.title.clone())
                            })
                        })
                        .unwrap_or_else(|| "Playlists".to_string())
                })
                facts=Signal::derive(move || {
                    if !list_ready.get() {
                        return FACTS_PENDING.to_string();
                    }
                    let q = filter_q.get().trim().to_ascii_lowercase();
                    let kf = kind_filter.get();
                    let cur_f = active_folder_id.get();
                    let all_f = folders.get();
                    // At the top everything counts, also what lies in folders, like in the list
                    // beside the page.
                    if cur_f.is_none() && q.is_empty() && kf == "all" && !all_f.is_empty() {
                        let all_n = playlists.with(Vec::len);
                        return format!(
                            "{} · {}",
                            count_label(all_n as u64, "playlist", "playlists"),
                            count_label(all_f.len() as u64, "folder", "folders"),
                        );
                    }
                    let pl_n = playlists.with(|list| {
                        list.iter()
                            .filter(|p| playlist_is_listed(p, &all_f, cur_f.as_deref(), kf, &q))
                            .count()
                    });
                    let fld_n = if q.is_empty() && kf == "all" {
                        folders.with(|list| list.iter().filter(|f| f.parent_id == cur_f).count())
                    } else {
                        0
                    };
                    let songs = count_label(pl_n as u64, "playlist", "playlists");
                    if fld_n > 0 {
                        format!("{songs} · {}", count_label(fld_n as u64, "folder", "folders"))
                    } else {
                        songs
                    }
                })
            >
                <Show when=move || list_ready.get()>
                <div class="mu-lib-head-actions">
                    <button
                        type="button"
                        class="af-v2-btn-primary"
                        on:click=move |_| on_new_playlist.run(active_folder_id.get_untracked())
                    >
                        <Icon name=IconName::Plus class="af-icon--sm" />
                        <span>"New Playlist"</span>
                    </button>
                    <button
                        type="button"
                        class="af-v2-btn mu-desktop-only"
                        on:click=move |_| on_new_smart.run(active_folder_id.get_untracked())
                    >
                        <Icon name=IconName::Sparkles class="af-icon--sm" />
                        <span>"Smart Playlist"</span>
                    </button>
                    <button
                        type="button"
                        class="af-v2-btn mu-desktop-only"
                        on:click=move |_| on_new_folder.run(active_folder_id.get_untracked())
                    >
                        <Icon name=IconName::FolderPlus class="af-icon--sm" />
                        <span>"New Folder"</span>
                    </button>
                    <div class="mu-menu-wrap mu-pl-phone-more" data-mu-track-menu="1">
                        <button
                            node_ref=phone_more_ref
                            type="button"
                            class="af-v2-icon-btn mu-touch-btn"
                            data-variant="ghost"
                            aria-haspopup="menu"
                            aria-expanded=move || phone_more_open.get().to_string()
                            aria-label="More playlist actions"
                            on:click=move |ev| {
                                ev.stop_propagation();
                                phone_more_open.update(|v| *v = !*v);
                            }
                            on:keydown=move |ev| {
                                if matches!(ev.key().as_str(), "ArrowDown" | "ArrowUp")
                                    && !phone_more_open.get_untracked()
                                {
                                    ev.prevent_default();
                                    ev.stop_propagation();
                                    phone_more_open.set(true);
                                }
                            }
                        >
                            <Icon name=IconName::MoreHorizontal class="af-icon--sm" />
                        </button>
                        <Show when=move || phone_more_open.get()>
                            <MenuSheetPortal
                                placement=phone_more_placement.into()
                                trigger_ref=phone_more_ref
                                title="Playlists"
                                aria_label="More playlist actions"
                                menu_class="mu-head-menu"
                                on_close=Callback::new(move |()| {
                                    let _ = phone_more_open.try_set(false);
                                })
                            >
                                <button
                                    type="button"
                                    class="mh-menu-item"
                                    role="menuitem"
                                    on:click=move |_| {
                                        phone_more_open.set(false);
                                        on_new_smart.run(active_folder_id.get_untracked());
                                    }
                                >
                                    <Icon name=IconName::Sparkles class="af-icon--sm" />
                                    <span>"Smart Playlist"</span>
                                </button>
                                <button
                                    type="button"
                                    class="mh-menu-item"
                                    role="menuitem"
                                    on:click=move |_| {
                                        phone_more_open.set(false);
                                        on_new_folder.run(active_folder_id.get_untracked());
                                    }
                                >
                                    <Icon name=IconName::FolderPlus class="af-icon--sm" />
                                    <span>"New Folder"</span>
                                </button>
                            </MenuSheetPortal>
                        </Show>
                    </div>
                    <LibraryFiltersToggle
                        open=filters_open
                        active_count=active_filter_count
                        panel_id="mu-playlists-filters"
                    />
                </div>
                </Show>
            </MusicPageHeader>

            <Show when=move || list_ready.get()>
            <div
                id="mu-playlists-filters"
                class=move || {
                    if filters_open.get() {
                        "mu-lib-toolbar mu-lib-toolbar--open"
                    } else {
                        "mu-lib-toolbar"
                    }
                }
            >
                <div class="mu-lib-toolbar-group">
                    <LibraryFilterField placeholder="Filter playlists" label="Filter playlists" value=filter_q />
                    <div class="af-v2-seg" role="group" aria-label="Filter playlists by type">
                        {[("all", "All"), ("user", "Standard"), ("smart", "Smart"), ("collab", "Collaborative")]
                            .into_iter()
                            .map(|(k, lbl)| view! {
                                <button
                                    type="button"
                                    class=move || {
                                        if kind_filter.get() == k {
                                            "af-v2-seg-btn af-v2-seg-btn--active"
                                        } else {
                                            "af-v2-seg-btn"
                                        }
                                    }
                                    aria-pressed=move || (kind_filter.get() == k).to_string()
                                    on:click=move |_| kind_filter.set(k)
                                >
                                    {lbl}
                                </button>
                            })
                            .collect_view()}
                    </div>
                </div>

                <div class="af-v2-seg" role="group" aria-label="Playlists layout">
                    <button
                        type="button"
                        class=move || {
                            if view_mode.get() == MusicLibraryViewMode::Grid {
                                "af-v2-seg-btn af-v2-seg-btn--active"
                            } else {
                                "af-v2-seg-btn"
                            }
                        }
                        aria-pressed=move || (view_mode.get() == MusicLibraryViewMode::Grid).to_string()
                        on:click=move |_| {
                            view_mode.set(MusicLibraryViewMode::Grid);
                            persist_section_pref("playlists", MusicLibraryViewMode::Grid, MusicSort::RecentlyAdded, SortDir::Desc);
                        }
                    >
                        "Grid"
                    </button>
                    <button
                        type="button"
                        class=move || {
                            if view_mode.get() == MusicLibraryViewMode::List {
                                "af-v2-seg-btn af-v2-seg-btn--active"
                            } else {
                                "af-v2-seg-btn"
                            }
                        }
                        aria-pressed=move || (view_mode.get() == MusicLibraryViewMode::List).to_string()
                        on:click=move |_| {
                            view_mode.set(MusicLibraryViewMode::List);
                            persist_section_pref("playlists", MusicLibraryViewMode::List, MusicSort::RecentlyAdded, SortDir::Desc);
                        }
                    >
                        "List"
                    </button>
                </div>
            </div>
            </Show>

            // Folder breadcrumb when viewing inside a folder
            {move || active_folder_id.get().map(|cur_fid| {
                let all_f = folders.get();
                let mut trail = Vec::new();
                let mut walk_id = Some(cur_fid);
                let mut guard = 0;
                while let Some(id) = walk_id {
                    if guard > 12 { break; }
                    if let Some(f) = all_f.iter().find(|x| x.id == id) {
                        trail.push(f.clone());
                        walk_id = f.parent_id.clone();
                    } else {
                        break;
                    }
                    guard += 1;
                }
                trail.reverse();
                (trail.len() > 1).then(|| view! {
                    <nav class="mu-fld-crumbs" aria-label="Folder path">
                        <button
                            type="button"
                            class="mu-inline-link"
                            on:click=move |_| active_folder_id.set(None)
                        >
                            "All Playlists"
                        </button>
                        {trail.into_iter().map(|f| {
                            let fid = f.id.clone();
                            view! {
                                <Icon name=IconName::ChevronRight class="af-icon--sm" />
                                <button
                                    type="button"
                                    class="mu-inline-link"
                                    on:click=move |_| active_folder_id.set(Some(fid.clone()))
                                >
                                    {f.title}
                                </button>
                            }
                        }).collect_view()}
                    </nav>
                })
            })}

            <div class="mu-lib-sections">
            // Folders shelf (child folders of active folder, or root folders)
            {move || {
                if !list_ready.get() {
                    return ().into_any();
                }
                let all_f = folders.get();
                let all_p = playlists.get();
                let cur_f = active_folder_id.get();
                let q = filter_q.get().trim().to_ascii_lowercase();
                if !q.is_empty() || kind_filter.get() != "all" {
                    return ().into_any();
                }
                let flat = flatten_folder_tree(&all_f, &all_p);
                let visible_folders: Vec<_> = flat
                    .into_iter()
                    .filter(|row| row.folder.parent_id == cur_f)
                    .collect();
                if visible_folders.is_empty() {
                    return ().into_any();
                }
                view! {
                    <section class="mu-shelf">
                        <MusicSectionHead title="Folders" />
                        <div class="mu-fld-grid">
                            {visible_folders.into_iter().map(|row| {
                                let f = row.folder.clone();
                                let fid = f.id.clone();
                                view! {
                                    <div class="mu-fld-card">
                                        <button
                                            type="button"
                                            class="mu-fld-card-open"
                                            on:click=move |_| active_folder_id.set(Some(fid.clone()))
                                        >
                                            <span class="mu-fld-card-icon">
                                                <Icon name=IconName::Folder class="af-icon--lg" />
                                            </span>
                                            <span class="mu-fld-card-copy">
                                                <span class="mu-card-title">{f.title.clone()}</span>
                                                <span class="mu-card-meta">
                                                    {count_label(row.total_playlist_count as u64, "playlist", "playlists")}
                                                </span>
                                            </span>
                                        </button>
                                        <div class="mu-fld-card-actions">
                                            <FolderCardOverflowMenu
                                                folder=f
                                                on_edit_folder=on_edit_folder
                                                on_delete_folder=on_delete_folder
                                            />
                                        </div>
                                    </div>
                                }
                            }).collect_view()}
                        </div>
                    </section>
                }.into_any()
            }}

            // Playlists Grid / List
            {move || {
                if err_msg.with(Option::is_some) {
                    return view! {
                        <LibraryLoadFailed what="your playlists" on_retry=on_retry />
                    }.into_any();
                }
                if loading.get() && playlists.with(Vec::is_empty) {
                    let kind = if folders.with(Vec::is_empty) {
                        MusicLoadingKind::FilteredGrid
                    } else {
                        MusicLoadingKind::FolderedGrid
                    };
                    return view! { <MusicLoading kind=kind /> }.into_any();
                }
                let q = filter_q.get().trim().to_ascii_lowercase();
                let kf = kind_filter.get();
                let cur_f = active_folder_id.get();

                let all_f = folders.get();
                let filtered: Vec<MusicPlaylistSummary> = playlists
                    .get()
                    .into_iter()
                    .filter(|p| playlist_is_listed(p, &all_f, cur_f.as_deref(), kf, &q))
                    .collect();

                if filtered.is_empty() {
                    let narrowed = !q.is_empty() || kf != "all";
                    if !narrowed && all_f.iter().any(|f| f.parent_id == cur_f) {
                        // Everything here is in the folders above.
                        return ().into_any();
                    }
                    return view! {
                        <MusicEmptyState
                            icon=IconName::ListMusic
                            title=if narrowed { "No playlists found" } else { "No playlists yet" }
                            hint=if narrowed {
                                "None of your playlists match the filters."
                            } else {
                                "Playlists you make are kept here."
                            }
                        >
                            {if narrowed {
                                view! {
                                    <button
                                        type="button"
                                        class="af-v2-btn"
                                        on:click=move |_| {
                                            filter_q.set(String::new());
                                            kind_filter.set("all");
                                        }
                                    >
                                        "Clear Filters"
                                    </button>
                                }.into_any()
                            } else {
                                view! {
                                    <button
                                        type="button"
                                        class="af-v2-btn-primary"
                                        on:click=move |_| on_new_playlist.run(active_folder_id.get_untracked())
                                    >
                                        "New Playlist"
                                    </button>
                                }.into_any()
                            }}
                        </MusicEmptyState>
                    }.into_any();
                }
                // With folders above, the playlists need a heading of their own.
                let headed = q.is_empty()
                    && kf == "all"
                    && folders.with(|list| list.iter().any(|f| f.parent_id == cur_f));

                let list = match view_mode.get() {
                    MusicLibraryViewMode::Grid => view! {
                        <div class="mu-shelf-grid">
                            {filtered.into_iter().map(|p| view! {
                                <PlaylistCard playlist=p />
                            }).collect_view()}
                        </div>
                    }.into_any(),
                    MusicLibraryViewMode::List => view! {
                        <div class="mu-lib-list">
                            {filtered.into_iter().map(|pl| {
                                let href = format!("/music/playlist/{}", encode_uri_component(&pl.id));
                                let dur = pl.duration_ms.filter(|&ms| ms > 0).map(format_total_duration_ms).unwrap_or_default();
                                let badge = if pl.collaborative {
                                    Some("Collaborative")
                                } else {
                                    match pl.kind {
                                        MusicPlaylistKind::Smart => Some("Smart"),
                                        MusicPlaylistKind::Favorites => Some("Favorites"),
                                        MusicPlaylistKind::Mix => Some("Mix"),
                                        MusicPlaylistKind::User => None,
                                    }
                                };
                                view! {
                                    <button
                                        type="button"
                                        class="mu-lib-list-row mu-lib-list-row--btn"
                                        on:click=move |_| app.navigate(&href)
                                    >
                                        <MusicArtwork
                                            art=pl.art.clone()
                                            tiles=pl.cover_arts.clone()
                                            alt=pl.title.clone()
                                            size=40
                                            shape=MusicArtworkShape::Square
                                        />
                                        <span class="mu-lib-list-copy">
                                            <span class="mu-track-title-line">
                                                <span class="mu-track-title">{pl.title}</span>
                                                {pl.pinned.then(|| view! { <Icon name=IconName::Pin class="af-icon--sm mu-lib-pin-mark" /> })}
                                            </span>
                                            <span class="mu-lib-list-sub">
                                                {[
                                                    badge.map(str::to_string),
                                                    pl.owner.clone(),
                                                    Some(count_label(u64::from(pl.track_count), "song", "songs")),
                                                ]
                                                    .into_iter()
                                                    .flatten()
                                                    .collect::<Vec<_>>()
                                                    .join(" · ")}
                                            </span>
                                        </span>
                                        <span class="mu-lib-list-fact mu-lib-list-fact--wide">{dur}</span>
                                        <Icon name=IconName::ChevronRight class="af-icon--sm mu-lib-mobile-chev" />
                                    </button>
                                }
                            }).collect_view()}
                        </div>
                    }.into_any(),
                };
                view! {
                    <section class="mu-shelf">
                        {headed.then(|| view! { <MusicSectionHead title="Playlists" /> })}
                        {list}
                    </section>
                }.into_any()
            }}
            </div>
        </section>
    }
}

// =============================================================================================
// 6. Genres & Composers View with In-Place Drilldown
// =============================================================================================

#[component]
fn GenresOrComposersView(
    is_composers: bool,
    reload_trigger: Signal<u64>,
    on_get_info: Callback<Vec<MusicTrack>>,
    on_replace: Callback<MusicTrack>,
) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();
    let heading = if is_composers { "Composers" } else { "Genres" };
    let endpoint = if is_composers { "composers" } else { "genres" };

    let filter_q = RwSignal::new(String::new());
    let debounced_q = RwSignal::new(String::new());
    let favorite_only = RwSignal::new(false);
    let sort = RwSignal::new(MusicSort::Title);
    let dir = RwSignal::new(SortDir::Asc);
    let active_bucket = RwSignal::new(None::<String>);
    let filters_open = RwSignal::new(false);
    let active_filter_count = Signal::derive(move || {
        usize::from(filter_q.with(|q| !q.trim().is_empty()))
            + usize::from(favorite_only.get())
            + usize::from(sort.get() != MusicSort::Title || dir.get() != SortDir::Asc)
    });
    let local_reload = RwSignal::new(0u64);

    let genres = RwSignal::new(Vec::<MusicGenreSummary>::new());
    let composers = RwSignal::new(Vec::<MusicComposerSummary>::new());
    let buckets = RwSignal::new(Vec::<(String, u32)>::new());
    let total_count = RwSignal::new(0u64);
    let next_cursor = RwSignal::new(None::<String>);
    let loading = RwSignal::new(true);
    let loading_more = RwSignal::new(false);
    let err_msg = RwSignal::new(None::<String>);
    let fetch_gen = StoredValue::new(0u64);
    let rev_gate = StoredValue::new(LibraryRevisionGate::new(
        music
            .map(|m| m.library_revision.get_untracked())
            .unwrap_or(0),
    ));
    let coalesce_seq = StoredValue::new(0u64);
    let coalesce_trig = RwSignal::new(0u64);
    let last_reload_trigger = StoredValue::new(reload_trigger.get_untracked());
    let last_local_reload = StoredValue::new(0u64);

    // Selected drilldown state
    let selected_name = RwSignal::new(None::<String>);
    let drill_songs = RwSignal::new(Vec::<MusicTrack>::new());
    let drill_songs_total = RwSignal::new(0u64);
    let drill_songs_cursor = RwSignal::new(None::<String>);
    let drill_songs_loading_more = RwSignal::new(false);
    let drill_albums = RwSignal::new(Vec::<MusicAlbumSummary>::new());
    let drill_albums_total = RwSignal::new(0u64);
    let drill_albums_cursor = RwSignal::new(None::<String>);
    let drill_albums_loading_more = RwSignal::new(false);
    let drill_loading = RwSignal::new(false);
    let drill_queue_busy = RwSignal::new(false);
    let drill_gen = StoredValue::new(0u64);

    let q_seq = StoredValue::new(0u64);
    Effect::new(move |_| {
        let q = filter_q.get();
        let seq = q_seq
            .try_update_value(|s| {
                *s = s.wrapping_add(1);
                *s
            })
            .unwrap_or(1);
        spawn_local(async move {
            TimeoutFuture::new(220).await;
            if q_seq.try_get_value() == Some(seq)
                && debounced_q
                    .try_with_untracked(|cur| cur != &q)
                    .unwrap_or(false)
            {
                let _ = debounced_q.try_set(q);
            }
        });
    });

    let refresh_drilldown_quietly = move || {
        let Some(name) = selected_name.try_get_untracked().flatten() else {
            return;
        };
        let Some(fav) = favorite_only.try_get_untracked() else {
            return;
        };
        let prev_songs = drill_songs.try_with_untracked(Vec::len).unwrap_or(0);
        let prev_albums = drill_albums.try_with_untracked(Vec::len).unwrap_or(0);
        let dgen = drill_gen
            .try_update_value(|v| {
                *v = v.wrapping_add(1);
                *v
            })
            .unwrap_or(1);
        spawn_local(async move {
            if let Ok(page) = fetch_library_pages_preserving_count::<MusicTrack>(
                "songs",
                MusicSort::Title,
                SortDir::Asc,
                "",
                fav,
                (!is_composers).then_some(name.as_str()),
                is_composers.then_some(name.as_str()),
                None,
                200,
                prev_songs,
            )
            .await
            {
                if drill_gen.try_get_value() == Some(dgen)
                    && selected_name.try_get_untracked().flatten().as_deref() == Some(name.as_str())
                {
                    let _ = drill_songs_total.try_set(page.total);
                    let _ = drill_songs_cursor.try_set(page.next_cursor);
                    let _ = drill_songs.try_set(page.items);
                }
            }
            if !is_composers {
                if let Ok(page) = fetch_library_pages_preserving_count::<MusicAlbumSummary>(
                    "albums",
                    MusicSort::Title,
                    SortDir::Asc,
                    "",
                    fav,
                    Some(name.as_str()),
                    None,
                    None,
                    60,
                    prev_albums,
                )
                .await
                {
                    if drill_gen.try_get_value() == Some(dgen)
                        && selected_name.try_get_untracked().flatten().as_deref()
                            == Some(name.as_str())
                    {
                        let _ = drill_albums_total.try_set(page.total);
                        let _ = drill_albums_cursor.try_set(page.next_cursor);
                        let _ = drill_albums.try_set(page.items);
                    }
                }
            }
        });
    };

    let run_quiet_refresh = move || {
        let Some(s) = sort.try_get_untracked() else {
            return;
        };
        let Some(d) = dir.try_get_untracked() else {
            return;
        };
        let Some(q) = debounced_q.try_get_untracked() else {
            return;
        };
        let Some(fav) = favorite_only.try_get_untracked() else {
            return;
        };
        let Some(b) = active_bucket.try_get_untracked() else {
            return;
        };
        let ws_rev = music
            .and_then(|m| m.library_revision.try_get_untracked())
            .unwrap_or(0);
        let gen = fetch_gen
            .try_update_value(|v| {
                *v = v.wrapping_add(1);
                *v
            })
            .unwrap_or(1);
        let _ = rev_gate.try_update_value(LibraryRevisionGate::on_refresh_started);
        let prev_loaded = if is_composers {
            composers.with_untracked(Vec::len)
        } else {
            genres.with_untracked(Vec::len)
        };
        spawn_local(async move {
            if is_composers {
                match fetch_library_pages_preserving_count::<MusicComposerSummary>(
                    endpoint,
                    s,
                    d,
                    &q,
                    fav,
                    None,
                    None,
                    b.as_deref(),
                    200,
                    prev_loaded,
                )
                .await
                {
                    Ok(page) => {
                        if fetch_gen.try_get_value() != Some(gen) {
                            return;
                        }
                        let _ = total_count.try_set(page.total);
                        let _ = buckets.try_set(page.buckets);
                        let _ = next_cursor.try_set(page.next_cursor);
                        let _ = composers.try_set(page.items);
                        let _ = err_msg.try_set(None);
                        let _ = loading.try_set(false);
                        let _ = loading_more.try_set(false);
                        let follow_up = rev_gate
                            .try_update_value(|g| g.on_full_refresh_completed(ws_rev))
                            .unwrap_or(false);
                        if follow_up {
                            let _ = coalesce_trig.try_update(|v| *v = v.wrapping_add(1));
                        }
                    }
                    Err(e) => {
                        if fetch_gen.try_get_value() != Some(gen) {
                            return;
                        }
                        let _ = rev_gate.try_update_value(LibraryRevisionGate::on_refresh_failed);
                        if composers.try_with_untracked(Vec::is_empty).unwrap_or(false) {
                            let _ = err_msg.try_set(Some(e));
                        }
                        let _ = loading.try_set(false);
                    }
                }
            } else {
                match fetch_library_pages_preserving_count::<MusicGenreSummary>(
                    endpoint,
                    s,
                    d,
                    &q,
                    fav,
                    None,
                    None,
                    b.as_deref(),
                    200,
                    prev_loaded,
                )
                .await
                {
                    Ok(page) => {
                        if fetch_gen.try_get_value() != Some(gen) {
                            return;
                        }
                        let _ = total_count.try_set(page.total);
                        let _ = buckets.try_set(page.buckets);
                        let _ = next_cursor.try_set(page.next_cursor);
                        let _ = genres.try_set(page.items);
                        let _ = err_msg.try_set(None);
                        let _ = loading.try_set(false);
                        let _ = loading_more.try_set(false);
                        let follow_up = rev_gate
                            .try_update_value(|g| g.on_full_refresh_completed(ws_rev))
                            .unwrap_or(false);
                        if follow_up {
                            let _ = coalesce_trig.try_update(|v| *v = v.wrapping_add(1));
                        }
                    }
                    Err(e) => {
                        if fetch_gen.try_get_value() != Some(gen) {
                            return;
                        }
                        let _ = rev_gate.try_update_value(LibraryRevisionGate::on_refresh_failed);
                        if genres.try_with_untracked(Vec::is_empty).unwrap_or(false) {
                            let _ = err_msg.try_set(Some(e));
                        }
                        let _ = loading.try_set(false);
                    }
                }
            }
            refresh_drilldown_quietly();
        });
    };

    let schedule_coalesced_refresh = move || {
        let seq = coalesce_seq
            .try_update_value(|s| {
                *s = s.wrapping_add(1);
                *s
            })
            .unwrap_or(1);
        spawn_local(async move {
            TimeoutFuture::new(REVISION_COALESCE_MS).await;
            if coalesce_seq.try_get_value() == Some(seq)
                && rev_gate
                    .try_with_value(LibraryRevisionGate::should_execute_coalesced_refresh)
                    .unwrap_or(false)
            {
                run_quiet_refresh();
            }
        });
    };

    Effect::new(move |_| {
        if coalesce_trig.get() == 0 {
            return;
        }
        schedule_coalesced_refresh();
    });

    // Query-change effect: resets page 1 only when query params change.
    Effect::new(move |_| {
        let s = sort.get();
        let d = dir.get();
        let q = debounced_q.get();
        let fav = favorite_only.get();
        let b = active_bucket.get();
        let ws_rev = music
            .map(|m| m.library_revision.get_untracked())
            .unwrap_or(0);
        let gen = fetch_gen
            .try_update_value(|v| {
                *v = v.wrapping_add(1);
                *v
            })
            .unwrap_or(1);
        let _ = rev_gate.try_update_value(LibraryRevisionGate::on_refresh_started);
        let url =
            build_library_query_url(endpoint, s, d, &q, fav, None, None, b.as_deref(), None, 200);
        loading.set(true);
        loading_more.set(false);
        next_cursor.set(None);
        err_msg.set(None);
        spawn_local(async move {
            if is_composers {
                match api_get::<MusicLibraryPage<MusicComposerSummary>>(&url).await {
                    Ok(page) => {
                        if fetch_gen.try_get_value() != Some(gen) {
                            return;
                        }
                        let _ = total_count.try_set(page.total);
                        let _ = buckets.try_set(page.buckets);
                        let _ = next_cursor.try_set(page.next_cursor);
                        let _ = composers.try_set(page.items);
                        let _ = loading.try_set(false);
                        let follow_up = rev_gate
                            .try_update_value(|g| g.on_full_refresh_completed(ws_rev))
                            .unwrap_or(false);
                        if follow_up {
                            let _ = coalesce_trig.try_update(|v| *v = v.wrapping_add(1));
                        }
                    }
                    Err(e) => {
                        if fetch_gen.try_get_value() != Some(gen) {
                            return;
                        }
                        let _ = rev_gate.try_update_value(LibraryRevisionGate::on_refresh_failed);
                        let _ = err_msg.try_set(Some(e.message));
                        let _ = loading.try_set(false);
                    }
                }
            } else {
                match api_get::<MusicLibraryPage<MusicGenreSummary>>(&url).await {
                    Ok(page) => {
                        if fetch_gen.try_get_value() != Some(gen) {
                            return;
                        }
                        let _ = total_count.try_set(page.total);
                        let _ = buckets.try_set(page.buckets);
                        let _ = next_cursor.try_set(page.next_cursor);
                        let _ = genres.try_set(page.items);
                        let _ = loading.try_set(false);
                        let follow_up = rev_gate
                            .try_update_value(|g| g.on_full_refresh_completed(ws_rev))
                            .unwrap_or(false);
                        if follow_up {
                            let _ = coalesce_trig.try_update(|v| *v = v.wrapping_add(1));
                        }
                    }
                    Err(e) => {
                        if fetch_gen.try_get_value() != Some(gen) {
                            return;
                        }
                        let _ = rev_gate.try_update_value(LibraryRevisionGate::on_refresh_failed);
                        let _ = err_msg.try_set(Some(e.message));
                        let _ = loading.try_set(false);
                    }
                }
            }
        });
    });

    // External modal reload or retry trigger: quiet refresh preserving active drilldown & scroll.
    Effect::new(move |_| {
        let trig = reload_trigger.get();
        let loc = local_reload.get();
        let prev_t = last_reload_trigger.try_get_value().unwrap_or(0);
        let prev_l = last_local_reload.try_get_value().unwrap_or(0);
        if trig == prev_t && loc == prev_l {
            return;
        }
        let _ = last_reload_trigger.try_set_value(trig);
        let _ = last_local_reload.try_set_value(loc);
        run_quiet_refresh();
    });

    // Coalesced WS library_revision effect.
    Effect::new(move |_| {
        let Some(m) = music else {
            return;
        };
        let rev = m.library_revision.get();
        let action = rev_gate
            .try_update_value(|g| g.on_ws_revision(rev))
            .unwrap_or(RevisionAction::Skip);
        if action == RevisionAction::ScheduleQuietRefresh {
            schedule_coalesced_refresh();
        }
    });

    // Load drilldown tracks (and albums for genres) when selected_name changes
    Effect::new(move |_| {
        let Some(name) = selected_name.get() else {
            return;
        };
        let fav = favorite_only.get();
        let dgen = drill_gen
            .try_update_value(|v| {
                *v = v.wrapping_add(1);
                *v
            })
            .unwrap_or(1);
        drill_loading.set(true);
        drill_songs.set(Vec::new());
        drill_songs_total.set(0);
        drill_songs_cursor.set(None);
        drill_songs_loading_more.set(false);
        drill_albums.set(Vec::new());
        drill_albums_total.set(0);
        drill_albums_cursor.set(None);
        drill_albums_loading_more.set(false);
        let songs_url = build_library_query_url(
            "songs",
            MusicSort::Title,
            SortDir::Asc,
            "",
            fav,
            (!is_composers).then_some(name.as_str()),
            is_composers.then_some(name.as_str()),
            None,
            None,
            200,
        );
        let albums_url = (!is_composers).then(|| {
            build_library_query_url(
                "albums",
                MusicSort::Title,
                SortDir::Asc,
                "",
                fav,
                Some(name.as_str()),
                None,
                None,
                None,
                60,
            )
        });
        spawn_local(async move {
            if let Ok(page) = api_get::<MusicLibraryPage<MusicTrack>>(&songs_url).await {
                if drill_gen.try_get_value() == Some(dgen)
                    && selected_name.try_get_untracked().flatten().as_deref() == Some(name.as_str())
                {
                    let _ = drill_songs_total.try_set(page.total);
                    let _ = drill_songs_cursor.try_set(page.next_cursor);
                    let _ = drill_songs.try_set(page.items);
                }
            }
            if let Some(au) = albums_url {
                if let Ok(page) = api_get::<MusicLibraryPage<MusicAlbumSummary>>(&au).await {
                    if drill_gen.try_get_value() == Some(dgen)
                        && selected_name.try_get_untracked().flatten().as_deref()
                            == Some(name.as_str())
                    {
                        let _ = drill_albums_total.try_set(page.total);
                        let _ = drill_albums_cursor.try_set(page.next_cursor);
                        let _ = drill_albums.try_set(page.items);
                    }
                }
            }
            if drill_gen.try_get_value() == Some(dgen) {
                let _ = drill_loading.try_set(false);
            }
        });
    });

    let load_more_taxonomy = move |_| {
        if loading.get_untracked() || loading_more.get_untracked() {
            return;
        }
        let Some(cur) = next_cursor.get_untracked() else {
            return;
        };
        let gen = fetch_gen.try_get_value().unwrap_or(0);
        loading_more.set(true);
        let url = build_library_query_url(
            endpoint,
            sort.get_untracked(),
            dir.get_untracked(),
            &debounced_q.get_untracked(),
            favorite_only.get_untracked(),
            None,
            None,
            active_bucket.get_untracked().as_deref(),
            Some(&cur),
            200,
        );
        spawn_local(async move {
            if is_composers {
                match api_get::<MusicLibraryPage<MusicComposerSummary>>(&url).await {
                    Ok(page) => {
                        let _ = loading_more.try_set(false);
                        if fetch_gen.try_get_value() != Some(gen) {
                            return;
                        }
                        let _ = total_count.try_set(page.total);
                        let _ = next_cursor.try_set(page.next_cursor);
                        let _ = composers.try_update(|l| l.extend(page.items));
                    }
                    Err(e) => {
                        let _ = loading_more.try_set(false);
                        if fetch_gen.try_get_value() != Some(gen) {
                            return;
                        }
                        app.show_toast("bad", &e.message);
                    }
                }
            } else {
                match api_get::<MusicLibraryPage<MusicGenreSummary>>(&url).await {
                    Ok(page) => {
                        let _ = loading_more.try_set(false);
                        if fetch_gen.try_get_value() != Some(gen) {
                            return;
                        }
                        let _ = total_count.try_set(page.total);
                        let _ = next_cursor.try_set(page.next_cursor);
                        let _ = genres.try_update(|l| l.extend(page.items));
                    }
                    Err(e) => {
                        let _ = loading_more.try_set(false);
                        if fetch_gen.try_get_value() != Some(gen) {
                            return;
                        }
                        app.show_toast("bad", &e.message);
                    }
                }
            }
        });
    };

    let load_more_drill_songs = move |_| {
        if drill_loading.get_untracked() || drill_songs_loading_more.get_untracked() {
            return;
        }
        let Some(name) = selected_name.get_untracked() else {
            return;
        };
        let Some(cur) = drill_songs_cursor.get_untracked() else {
            return;
        };
        let dgen = drill_gen.try_get_value().unwrap_or(0);
        drill_songs_loading_more.set(true);
        let url = build_library_query_url(
            "songs",
            MusicSort::Title,
            SortDir::Asc,
            "",
            favorite_only.get_untracked(),
            (!is_composers).then_some(name.as_str()),
            is_composers.then_some(name.as_str()),
            None,
            Some(&cur),
            200,
        );
        spawn_local(async move {
            match api_get::<MusicLibraryPage<MusicTrack>>(&url).await {
                Ok(page) => {
                    let _ = drill_songs_loading_more.try_set(false);
                    if drill_gen.try_get_value() != Some(dgen) {
                        return;
                    }
                    let _ = drill_songs_total.try_set(page.total);
                    let _ = drill_songs_cursor.try_set(page.next_cursor);
                    let _ = drill_songs.try_update(|l| l.extend(page.items));
                }
                Err(e) => {
                    let _ = drill_songs_loading_more.try_set(false);
                    if drill_gen.try_get_value() != Some(dgen) {
                        return;
                    }
                    app.show_toast("bad", &e.message);
                }
            }
        });
    };

    let load_more_drill_albums = move |_| {
        if is_composers
            || drill_loading.get_untracked()
            || drill_albums_loading_more.get_untracked()
        {
            return;
        }
        let Some(name) = selected_name.get_untracked() else {
            return;
        };
        let Some(cur) = drill_albums_cursor.get_untracked() else {
            return;
        };
        let dgen = drill_gen.try_get_value().unwrap_or(0);
        drill_albums_loading_more.set(true);
        let url = build_library_query_url(
            "albums",
            MusicSort::Title,
            SortDir::Asc,
            "",
            favorite_only.get_untracked(),
            Some(name.as_str()),
            None,
            None,
            Some(&cur),
            60,
        );
        spawn_local(async move {
            match api_get::<MusicLibraryPage<MusicAlbumSummary>>(&url).await {
                Ok(page) => {
                    let _ = drill_albums_loading_more.try_set(false);
                    if drill_gen.try_get_value() != Some(dgen) {
                        return;
                    }
                    let _ = drill_albums_total.try_set(page.total);
                    let _ = drill_albums_cursor.try_set(page.next_cursor);
                    let _ = drill_albums.try_update(|l| l.extend(page.items));
                }
                Err(e) => {
                    let _ = drill_albums_loading_more.try_set(false);
                    if drill_gen.try_get_value() != Some(dgen) {
                        return;
                    }
                    app.show_toast("bad", &e.message);
                }
            }
        });
    };

    let play_drilldown = move |shuffle: bool| {
        let Some(m) = music else {
            return;
        };
        if drill_queue_busy.try_get_untracked().unwrap_or(false) {
            return;
        }
        let Some(name) = selected_name.get_untracked() else {
            return;
        };
        let src = format!("library:{endpoint}:{name}");
        let url = build_library_songs_queue_url(
            MusicSort::Title,
            SortDir::Asc,
            "",
            favorite_only.get_untracked(),
            (!is_composers).then_some(name.as_str()),
            is_composers.then_some(name.as_str()),
            None,
            shuffle,
            mchub_models::MUSIC_QUEUE_MAX_ITEMS as u32,
        );
        drill_queue_busy.set(true);
        let ticket = m.unlock_for_upcoming_play();
        spawn_local(async move {
            let res = api_get::<Vec<MusicTrack>>(&url).await;
            let _ = drill_queue_busy.try_set(false);
            if !m.is_play_wanted(ticket) {
                return;
            }
            match res {
                Ok(tracks) => {
                    if tracks.is_empty() {
                        app.show_toast("info", "No songs to play.");
                    } else if shuffle {
                        m.shuffle_play(tracks, src);
                    } else {
                        m.play_now(tracks, 0, src);
                    }
                }
                Err(e) => app.show_toast("bad", &e.message),
            }
        });
    };

    let list_ready = Memo::new(move |_| {
        let has_rows = if is_composers {
            composers.with(|v| !v.is_empty())
        } else {
            genres.with(|v| !v.is_empty())
        };
        err_msg.with(Option::is_none) && !(loading.get() && !has_rows)
    });

    view! {
        <section class="mu-lib-view">
            {move || match selected_name.get() {
                Some(sel) => {
                    let songs = drill_songs.get();
                    let albums = drill_albums.get();
                    let total_songs = drill_songs_total.get().max(songs.len() as u64);
                    let total_albums = drill_albums_total.get().max(albums.len() as u64);
                    let all_songs = Arc::new(songs.clone());
                    let src_rows = format!("library:{endpoint}:{sel}");
                    let has_songs = total_songs > 0 || !songs.is_empty();
                    view! {
                        <>
                            <MusicBackLink
                                label=format!("All {heading}")
                                on_click=Callback::new(move |()| selected_name.set(None))
                            />
                            <MusicPageHeader
                                title=sel
                                facts=if drill_loading.get() && total_songs == 0 {
                                    FACTS_PENDING.to_string()
                                } else {
                                    count_label(total_songs, "song", "songs")
                                }
                            >
                                <div class="mu-lib-head-actions mu-lib-head-actions--fill">
                                    <button
                                        type="button"
                                        class="af-v2-btn-primary"
                                        disabled=move || !has_songs || drill_queue_busy.get()
                                        on:click=move |_| play_drilldown(false)
                                    >
                                        <Icon name=IconName::Play class="af-icon--sm" />
                                        <span>"Play"</span>
                                    </button>
                                    <button
                                        type="button"
                                        class="af-v2-btn"
                                        disabled=move || !has_songs || drill_queue_busy.get()
                                        on:click=move |_| play_drilldown(true)
                                    >
                                        <Icon name=IconName::Shuffle class="af-icon--sm" />
                                        <span>"Shuffle"</span>
                                    </button>
                                </div>
                            </MusicPageHeader>

                            {if drill_loading.get() && songs.is_empty() {
                                view! { <MusicLoading kind=MusicLoadingKind::Rows /> }.into_any()
                            } else {
                                let loaded_albums = albums.len();
                                let loaded_songs = songs.len();
                                view! {
                                    <div class="mu-lib-sections">
                                        {(!albums.is_empty()).then(|| view! {
                                            <section class="mu-shelf">
                                                <MusicSectionHead title="Albums">
                                                    <Show when=move || drill_albums_cursor.with(Option::is_some)>
                                                        <button
                                                            type="button"
                                                            class="mu-lib-side-action"
                                                            disabled=move || drill_albums_loading_more.get()
                                                            on:click=load_more_drill_albums
                                                        >
                                                            {move || {
                                                                if drill_albums_loading_more.get() {
                                                                    "Loading…".to_string()
                                                                } else {
                                                                    format!("Load more ({loaded_albums} of {total_albums})")
                                                                }
                                                            }}
                                                        </button>
                                                    </Show>
                                                </MusicSectionHead>
                                                <div class="mu-shelf-rail">
                                                    {albums.into_iter().map(|a| view! {
                                                        <AlbumCard album=a in_library_route=true />
                                                    }).collect_view()}
                                                </div>
                                            </section>
                                        })}
                                        <section class="mu-shelf">
                                            <MusicSectionHead title="Songs" />
                                            <div class="mu-track-list">
                                                {songs.into_iter().enumerate().map(|(i, t)| {
                                                    let mk = format!("drill:{}:{i}", t.track_ref);
                                                    view! {
                                                        <TrackRow
                                                            track=t
                                                            queue_tracks=all_songs.clone()
                                                            queue_index=i
                                                            queue_source=src_rows.clone()
                                                            menu_key=mk
                                                            on_get_info=Callback::new(move |tr| on_get_info.run(vec![tr]))
                                                            on_replace=on_replace
                                                            on_state_change=Callback::new(move |_| local_reload.update(|v| *v += 1))
                                                        />
                                                    }
                                                }).collect_view()}
                                            </div>
                                            <Show when=move || drill_songs_cursor.with(Option::is_some)>
                                                <div class="mu-load-more-wrap">
                                                    <button
                                                        type="button"
                                                        class="af-v2-btn"
                                                        disabled=move || drill_songs_loading_more.get()
                                                        on:click=load_more_drill_songs
                                                    >
                                                        {move || {
                                                            if drill_songs_loading_more.get() {
                                                                "Loading more songs…".to_string()
                                                            } else {
                                                                format!("Load More Songs ({loaded_songs} of {total_songs})")
                                                            }
                                                        }}
                                                    </button>
                                                </div>
                                            </Show>
                                        </section>
                                    </div>
                                }.into_any()
                            }}
                        </>
                    }.into_any()
                }
                None => view! {
                    <>
                        <MusicPageHeader
                            title=heading
                            facts=Signal::derive(move || {
                                let n = total_count.get();
                                if !list_ready.get() {
                                    FACTS_PENDING.to_string()
                                } else if is_composers {
                                    count_label(n, "composer", "composers")
                                } else {
                                    count_label(n, "genre", "genres")
                                }
                            })
                        >
                            <Show when=move || list_ready.get()>
                                <div class="mu-lib-head-actions">
                                    <LibraryFiltersToggle
                                        open=filters_open
                                        active_count=active_filter_count
                                        panel_id="mu-taxonomy-filters"
                                    />
                                </div>
                            </Show>
                        </MusicPageHeader>

                        <Show when=move || list_ready.get()>
                        <div
                            id="mu-taxonomy-filters"
                            class=move || {
                                if filters_open.get() {
                                    "mu-lib-toolbar mu-lib-toolbar--open"
                                } else {
                                    "mu-lib-toolbar"
                                }
                            }
                        >
                            <div class="mu-lib-toolbar-group">
                                <LibraryFilterField placeholder=format!("Filter {}", heading.to_ascii_lowercase()) label=format!("Filter {heading}") value=filter_q />
                                <button
                                    type="button"
                                    class="af-v2-btn"
                                    data-tone=move || favorite_only.get().then_some("accent")
                                    aria-pressed=move || favorite_only.get().to_string()
                                    on:click=move |_| favorite_only.update(|v| *v = !*v)
                                >
                                    <Icon name=IconName::Heart class="af-icon--sm" />
                                    <span>"Favorites"</span>
                                </button>
                            </div>
                            <div class="mu-lib-toolbar-group">
                                <select
                                    class="af-v2-select mu-lib-compact-select"
                                    aria-label=format!("Sort {}", heading.to_ascii_lowercase())
                                    prop:value=move || sort.get().as_str()
                                    on:change=move |ev| {
                                        let next = MusicSort::parse(&event_target_value(&ev));
                                        sort.set(next);
                                        dir.set(if next == MusicSort::Plays {
                                            SortDir::Desc
                                        } else {
                                            SortDir::Asc
                                        });
                                    }
                                >
                                    <option value="title">"Name"</option>
                                    <option value="plays">"Plays"</option>
                                </select>
                                <button
                                    type="button"
                                    class="af-v2-icon-btn"
                                    aria-label="Toggle sort direction"
                                    on:click=move |_| {
                                        let next_d = if dir.get_untracked() == SortDir::Asc {
                                            SortDir::Desc
                                        } else {
                                            SortDir::Asc
                                        };
                                        dir.set(next_d);
                                    }
                                >
                                    {move || if dir.get() == SortDir::Asc {
                                        view! { <Icon name=IconName::ArrowUp class="af-icon--sm" /> }.into_any()
                                    } else {
                                        view! { <Icon name=IconName::ArrowDown class="af-icon--sm" /> }.into_any()
                                    }}
                                </button>
                            </div>
                        </div>

                        <AzJumpBar
                            buckets=Signal::derive(move || buckets.get())
                            active=active_bucket
                        />
                        </Show>

                        {move || {
                            if err_msg.with(Option::is_some) {
                                return view! {
                                    <LibraryLoadFailed
                                        what=format!("your {}", heading.to_ascii_lowercase())
                                        on_retry=Callback::new(move |_| local_reload.update(|v| *v += 1))
                                    />
                                }.into_any();
                            }
                            if loading.get() {
                                return view! { <MusicLoading kind=MusicLoadingKind::Rows /> }.into_any();
                            }
                            if is_composers {
                                let list = composers.get();
                                if list.is_empty() {
                                    return view! {
                                        <MusicEmptyState
                                            icon=IconName::Piano
                                            title="No composers found"
                                            hint="Composers you enter under Get Info of a song are listed here."
                                        />
                                    }.into_any();
                                }
                                view! {
                                    <div class="mu-taxonomy-grid">
                                        {list.into_iter().map(|c| {
                                            let cname = c.name.clone();
                                            view! {
                                                <button
                                                    type="button"
                                                    class="mu-taxonomy-card"
                                                    on:click=move |_| selected_name.set(Some(cname.clone()))
                                                >
                                                    <MusicArtwork art=c.art alt=c.name.clone() size=48 thumb=true />
                                                    <span class="mu-taxonomy-copy">
                                                        <span class="mu-card-title">{c.name}</span>
                                                        <span class="mu-card-meta">
                                                            {count_label(u64::from(c.track_count), "song", "songs")}
                                                        </span>
                                                    </span>
                                                    <Icon name=IconName::ChevronRight class="af-icon--sm mu-lib-mobile-chev" />
                                                </button>
                                            }
                                        }).collect_view()}
                                    </div>
                                    <Show when=move || next_cursor.with(Option::is_some)>
                                        <div class="mu-load-more-wrap">
                                            <button
                                                type="button"
                                                class="af-v2-btn"
                                                disabled=move || loading_more.get()
                                                on:click=load_more_taxonomy
                                            >
                                                {move || {
                                                    if loading_more.get() {
                                                        "Loading…".to_string()
                                                    } else {
                                                        let loaded = composers.with(Vec::len);
                                                        let total = total_count.get();
                                                        if total > loaded as u64 {
                                                            format!("Load More Composers ({loaded} of {total})")
                                                        } else {
                                                            "Load More Composers".to_string()
                                                        }
                                                    }
                                                }}
                                            </button>
                                        </div>
                                    </Show>
                                }.into_any()
                            } else {
                                let list = genres.get();
                                let no_filter = debounced_q.with_untracked(|q| q.trim().is_empty())
                                    && active_bucket.with_untracked(Option::is_none);
                                let only_synthetic_other = no_filter
                                    && list.len() == 1
                                    && list[0].name.trim().eq_ignore_ascii_case("other");
                                if list.is_empty() || only_synthetic_other {
                                    return view! {
                                        <MusicEmptyState
                                            icon=IconName::Tag
                                            title="No genres found"
                                            hint="Genres you enter under Get Info of a song are listed here."
                                        />
                                    }.into_any();
                                }
                                view! {
                                    <div class="mu-taxonomy-grid">
                                        {list.into_iter().map(|g| {
                                            let gname = g.name.clone();
                                            view! {
                                                <button
                                                    type="button"
                                                    class="mu-taxonomy-card"
                                                    on:click=move |_| selected_name.set(Some(gname.clone()))
                                                >
                                                    <MusicArtwork art=g.art alt=g.name.clone() size=48 thumb=true />
                                                    <span class="mu-taxonomy-copy">
                                                        <span class="mu-card-title">{g.name}</span>
                                                        <span class="mu-card-meta">
                                                            {format!(
                                                                "{} · {}",
                                                                count_label(u64::from(g.album_count), "album", "albums"),
                                                                count_label(u64::from(g.track_count), "song", "songs"),
                                                            )}
                                                        </span>
                                                    </span>
                                                    <Icon name=IconName::ChevronRight class="af-icon--sm mu-lib-mobile-chev" />
                                                </button>
                                            }
                                        }).collect_view()}
                                    </div>
                                    <Show when=move || next_cursor.with(Option::is_some)>
                                        <div class="mu-load-more-wrap">
                                            <button
                                                type="button"
                                                class="af-v2-btn"
                                                disabled=move || loading_more.get()
                                                on:click=load_more_taxonomy
                                            >
                                                {move || {
                                                    if loading_more.get() {
                                                        "Loading…".to_string()
                                                    } else {
                                                        let loaded = genres.with(Vec::len);
                                                        let total = total_count.get();
                                                        if total > loaded as u64 {
                                                            format!("Load More Genres ({loaded} of {total})")
                                                        } else {
                                                            "Load More Genres".to_string()
                                                        }
                                                    }
                                                }}
                                            </button>
                                        </div>
                                    </Show>
                                }.into_any()
                            }
                        }}
                    </>
                }.into_any(),
            }}
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_window_scales_to_20000_songs_with_bounded_dom_rows() {
        // Middle of a 20,000-song library at 46px per row
        let win = compute_virtual_window(20_000, 460_000.0, 690.0, 46.0, 10);
        assert_eq!(win.start, 9_990);
        assert_eq!(win.end, 10_026);
        assert!(
            win.end - win.start <= 40,
            "DOM rows must remain strictly bounded"
        );
        assert_eq!(win.top_pad_px, 9_990 * 46);
        assert_eq!(win.bottom_pad_px, (20_000 - 10_026) * 46);

        // Top and bottom bounds clamp cleanly
        let top = compute_virtual_window(20_000, 0.0, 600.0, 46.0, 10);
        assert_eq!(top.start, 0);
        assert_eq!(top.top_pad_px, 0);

        let end = compute_virtual_window(20_000, 999_999.0, 600.0, 46.0, 10);
        assert_eq!(end.end, 20_000);
        assert_eq!(end.bottom_pad_px, 0);
    }

    #[test]
    fn selection_state_supports_single_ctrl_shift_and_keyboard_navigation() {
        let mut sel = SelectionState::default();
        sel.click_row(2, false, false);
        assert_eq!(sel.selected.iter().copied().collect::<Vec<_>>(), vec![2]);

        // Shift+click selects contiguous range 2..=5
        sel.click_row(5, true, false);
        assert_eq!(
            sel.selected.iter().copied().collect::<Vec<_>>(),
            vec![2, 3, 4, 5]
        );

        // Ctrl+click toggles row 3 off and row 8 on
        sel.click_row(3, false, true);
        sel.click_row(8, false, true);
        assert!(!sel.is_selected(3));
        assert!(sel.is_selected(8));

        // Keyboard Shift+ArrowUp extends selection from anchor 8 -> 7
        sel.move_focus(-1, true, 20);
        assert_eq!(sel.selected.iter().copied().collect::<Vec<_>>(), vec![7, 8]);

        sel.select_all(4);
        assert_eq!(sel.selected.len(), 4);

        sel.clear();
        assert!(sel.selected.is_empty());
    }

    #[test]
    fn song_columns_storage_roundtrip() {
        let cols = SongColumns {
            artist: true,
            album: false,
            genre: true,
            time: true,
            plays: false,
            added: true,
            favorite: true,
            rating: false,
        };
        let encoded = cols.to_storage_str();
        assert_eq!(SongColumns::from_storage_str(&encoded), cols);
    }

    #[test]
    fn build_library_query_url_encodes_all_params() {
        let url = build_library_query_url(
            "songs",
            MusicSort::RecentlyAdded,
            SortDir::Desc,
            "Élan Noir",
            true,
            Some("Neo-Soul"),
            None,
            Some("E"),
            Some("cur_abc"),
            200,
        );
        assert!(
            url.starts_with("/api/hub/music/library/songs?sort=recently_added&dir=desc&limit=200")
        );
        assert!(url.contains("&favorite=1"));
        assert!(url.contains("&genre=Neo-Soul"));
        assert!(url.contains("&bucket=E"));
        assert!(url.contains("&cursor=cur_abc"));

        let q_url = build_library_songs_queue_url(
            MusicSort::Artist,
            SortDir::Desc,
            "Midnight",
            true,
            Some("Synthwave"),
            None,
            Some("M"),
            true,
            1000,
        );
        assert!(q_url.starts_with(
            "/api/hub/music/library/songs/queue?sort=artist&dir=desc&limit=1000&shuffle=1"
        ));
        assert!(q_url.contains("&q=Midnight"));
        assert!(q_url.contains("&favorite=1"));
        assert!(q_url.contains("&genre=Synthwave"));
        assert!(q_url.contains("&bucket=M"));
    }

    #[test]
    fn library_revision_gate_noop_never_swallows_next_remote_change() {
        // Case 1: Local mutation whose reply has no revision (or server no-op that does NOT bump rev)
        // must NEVER leave a credit behind to swallow the next real remote change.
        let mut gate = LibraryRevisionGate::new(10);
        gate.begin_local_mutation();
        assert!(!gate.finish_local_partial_mutation(None)); // server no-op: no WS bump arrives
        assert_eq!(gate.applied_rev, 10);
        // Next real change from another device (rev 11) MUST schedule a quiet refresh!
        assert_eq!(
            gate.on_ws_revision(11),
            RevisionAction::ScheduleQuietRefresh
        );
        assert!(gate.should_execute_coalesced_refresh());

        // Same when a local reply returns the unchanged revision (10 == applied_rev):
        let mut gate2 = LibraryRevisionGate::new(10);
        gate2.begin_local_mutation();
        assert!(!gate2.finish_local_partial_mutation(Some(10)));
        assert_eq!(gate2.applied_rev, 10);
        assert_eq!(
            gate2.on_ws_revision(11),
            RevisionAction::ScheduleQuietRefresh
        );
    }

    #[test]
    fn library_revision_gate_reschedules_cancelled_in_flight_refresh_after_local_change() {
        // Case 2: A quiet refresh is already in flight when the user modifies a row.
        // Starting the local change bumps fetch_gen (discarding the stale refresh) and sets
        // reschedule_after_local so the refresh runs cleanly once the local change ends.
        let mut gate = LibraryRevisionGate::new(20);
        gate.on_refresh_started();
        gate.begin_local_mutation();
        assert!(!gate.refresh_in_flight);
        assert!(gate.reschedule_after_local);
        // WS bumps arriving while local mutation is in flight are deferred:
        assert_eq!(gate.on_ws_revision(21), RevisionAction::DeferWhileInFlight);
        // Even if the local reply had no revision (or a contiguous revision), the cancelled refresh reschedules!
        assert!(gate.finish_local_partial_mutation(None));
        assert!(gate.should_execute_coalesced_refresh());

        // Full refresh started at ws_rev=21 finishes cleanly; if rev 22 arrived mid-fetch, it asks for a follow-up!
        gate.on_refresh_started();
        assert_eq!(
            gate.on_ws_revision(22),
            RevisionAction::ScheduleQuietRefresh
        );
        assert!(gate.on_full_refresh_completed(21));
        assert_eq!(gate.applied_rev, 21);
        assert!(gate.should_execute_coalesced_refresh());

        gate.on_refresh_started();
        assert!(!gate.on_full_refresh_completed(22));
        assert_eq!(gate.applied_rev, 22);
        assert!(!gate.should_execute_coalesced_refresh());

        // Child control (<TrackMenu>) cancelling an in-flight quiet refresh also reschedules cleanly:
        gate.on_refresh_started();
        assert!(gate.cancel_in_flight_refresh_for_local_update());
        assert!(gate.should_execute_coalesced_refresh());
    }

    #[test]
    fn library_revision_gate_refreshes_once_while_the_websocket_is_silent() {
        // The socket is down at rev 10. Our delete answers rev 12: someone else's change is in between.
        let mut gate = LibraryRevisionGate::new(10);
        gate.begin_local_mutation();
        assert!(gate.finish_local_partial_mutation(Some(12)));
        gate.on_refresh_started();
        // The socket still says 10 when the refresh returns. One refresh is enough.
        assert!(!gate.on_full_refresh_completed(10));
        assert_eq!(gate.applied_rev, 12);
        // The late WebSocket event for the same change is not news.
        assert_eq!(gate.on_ws_revision(12), RevisionAction::Skip);

        // Same on a fresh page that has not heard any revision yet.
        let mut fresh = LibraryRevisionGate::new(0);
        fresh.begin_local_mutation();
        assert!(fresh.finish_local_partial_mutation(Some(7)));
        fresh.on_refresh_started();
        assert!(!fresh.on_full_refresh_completed(0));
        assert_eq!(
            fresh.on_ws_revision(8),
            RevisionAction::ScheduleQuietRefresh
        );
    }

    #[test]
    fn library_revision_gate_enforces_contiguous_partial_revs_and_defers_bursts() {
        // Case 3a: Partial reply with contiguous rev (11 == applied 10 + 1) counts as applied; WS 11 is skipped.
        let mut gate = LibraryRevisionGate::new(10);
        gate.begin_local_mutation();
        assert_eq!(gate.on_ws_revision(11), RevisionAction::DeferWhileInFlight);
        assert!(!gate.finish_local_partial_mutation(Some(11)));
        assert_eq!(gate.applied_rev, 11);
        assert!(!gate.should_execute_coalesced_refresh());

        // Case 3b: Partial reply with a GAP (remote edit at 12, our DELETE answers 13):
        // 13 != 11 + 1, so rev 13 must NOT be marked applied and MUST schedule a quiet refresh!
        gate.begin_local_mutation();
        assert!(gate.finish_local_partial_mutation(Some(13)));
        assert_eq!(gate.applied_rev, 11);
        assert_eq!(gate.latest_ws_rev, 13);
        assert!(gate.should_execute_coalesced_refresh());

        // Full refresh started at 13 applies up to 13 cleanly.
        gate.on_refresh_started();
        assert!(!gate.on_full_refresh_completed(13));
        assert_eq!(gate.applied_rev, 13);

        // Case 3c: 20-song bulk favorite burst defers all mid-burst WS bumps and triggers ONE coalesced refresh at the end.
        gate.begin_local_mutation();
        for i in 1..=20 {
            assert_eq!(
                gate.on_ws_revision(13 + i),
                RevisionAction::DeferWhileInFlight
            );
        }
        assert!(gate.end_in_flight_batch());
        assert!(gate.should_execute_coalesced_refresh());
        gate.on_refresh_started();
        assert!(!gate.on_full_refresh_completed(33));
        assert_eq!(gate.applied_rev, 33);
    }

    #[test]
    fn selection_state_remaps_stable_keys_across_quiet_refresh() {
        let old_keys = vec![
            "trk_a".to_string(),
            "trk_b".to_string(),
            "trk_c".to_string(),
            "trk_d".to_string(),
        ];
        // Quiet refresh inserted a new song at index 0 and removed trk_b.
        let new_keys = vec![
            "trk_new".to_string(),
            "trk_a".to_string(),
            "trk_c".to_string(),
            "trk_d".to_string(),
        ];
        let mut sel = SelectionState::default();
        sel.click_row(1, false, false); // trk_b
        sel.click_row(3, true, false); // trk_b, trk_c, trk_d (anchor=1, active=3)

        let remapped = sel.remap_by_keys(&old_keys, &new_keys);
        // trk_c moved 2->2, trk_d moved 3->3, removed trk_b dropped cleanly.
        assert_eq!(
            remapped.selected.iter().copied().collect::<Vec<_>>(),
            vec![2, 3]
        );
        assert_eq!(remapped.active, Some(3));
        assert_eq!(remapped.anchor, None);
    }
}
