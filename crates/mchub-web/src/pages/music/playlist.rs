//! `/music/playlist/{id}` Playlist detail page: 2×2 artwork covers (`tiles=cover_arts`),
//! description, Play/Shuffle, add songs by search (Library + Catalogue), pointer-drag and
//! keyboard reorder, sort + save order, duplicate detection & cleanup, undo after removal,
//! HTTP 409 conflict refresh-and-reapply, collaborative attribution, and Together members
//! mount point.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use gloo_events::EventListener;
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    cmp_music_sort_keys, music_chat_media_id, music_sort_key, MediaKind, MediaRef,
    MusicLibrarySearchResponse, MusicPin, MusicPinKind, MusicPlaylistAddItemsRequest,
    MusicPlaylistFolder, MusicPlaylistImportJob, MusicPlaylistImportRequest,
    MusicPlaylistImportStatus, MusicPlaylistItem, MusicPlaylistKind, MusicPlaylistMember,
    MusicPlaylistPage, MusicPlaylistReorderRequest, MusicPlaylistSource, MusicPlaylistSummary,
    MusicQueueEntry, MusicSearchResponse, MusicTrack, MusicUpdatePlaylistRequest, SortDir,
    MUSIC_QUEUE_MAX_ITEMS,
};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    api_delete, api_get, api_patch, api_post, encode_uri_component, fmt_relative_time,
};
use crate::components::{Avatar, Callout};
use crate::dialog::trap_tab_in_element;
use crate::icons::{Icon, IconName};
use crate::music::components::{
    format_duration_ms, format_total_duration_ms, row_click_toggles, ExplicitBadge, FavoriteButton,
    MusicArtwork, MusicBackLink, MusicEmptyState, TrackMenu,
};
use crate::music::library_side::library_side;
use crate::music::music_ctx;
use crate::music::ui::{MusicLoading, MusicLoadingKind, NowPlayingBars};

use super::folders::{
    flatten_folder_tree, move_category_in_order, toggle_category_in_order, toggle_music_pin,
    CreatePlaylistModal, DeleteFolderModal, FolderModal, FolderModalMode, HeaderOverflowMenu,
    LibraryCategory, LibraryDesktopSidebar,
};
use super::get_info::{FindReplacementModal, GetInfoModal};
use super::library::{
    count_label, load_saved_categories, save_categories, LibraryFilterField, LibraryFiltersToggle,
    LibraryLoadFailed, LibraryRevisionGate, RevisionAction,
};
use super::members::PlaylistMembersDialog;
use super::smart_editor::{SmartEditorTarget, SmartPlaylistModal};

const PLAYLIST_PAGE_LIMIT: usize = 200;
const PLAYLIST_REMOVE_BATCH_MAX: usize = 500;
const PLAYLIST_REVISION_COALESCE_MS: u32 = 500;
const PLAYLIST_DESCRIPTION_CLAMP_CHARS: usize = 140;

#[derive(Clone, Debug, serde::Serialize)]
struct BulkRemovePlaylistItemsRequest {
    item_ids: Vec<String>,
}

#[derive(Clone, Debug, serde::Deserialize)]
struct BulkRemovePlaylistItemsResponse {
    removed: usize,
    revision: i64,
}

/// Scrolls to a part of the page that just opened, when it opened in the lower third or below.
/// Waits until the menu it was opened from has given the focus back.
fn bring_into_view(el: web_sys::Element) {
    spawn_local(async move {
        TimeoutFuture::new(120).await;
        let height = web_sys::window()
            .and_then(|w| w.inner_height().ok())
            .and_then(|h| h.as_f64())
            .unwrap_or_default();
        if el.is_connected() && el.get_bounding_client_rect().top() > height * 0.66 {
            let opts = web_sys::ScrollIntoViewOptions::new();
            opts.set_block(web_sys::ScrollLogicalPosition::Start);
            el.scroll_into_view_with_scroll_into_view_options(&opts);
        }
    });
}

/// Returns `true` for McHub's own library playlists (`pl_...` and `favorites`).
/// Any other id (such as `RDCLAK5uy_...`, `PL...`, `OLAK5uy_...`) is served from YouTube Music.
pub fn is_local_playlist_id(id: &str) -> bool {
    let trimmed = id.trim();
    trimmed == "favorites" || trimmed.starts_with("pl_")
}

/// Normalizes a YouTube Music playlist id so `VLPL...` and `PL...` match the same imported source.
pub fn normalize_ytm_playlist_id(raw: &str) -> String {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix("VL")
        .filter(|rest| !rest.is_empty())
        .unwrap_or(trimmed)
        .to_string()
}

/// Computes the back-button target `(href, label)` for the playlist header breadcrumb.
/// McHub playlists always return to Library Playlists; YouTube Music playlists return to
/// where the user navigated from (Search, Home, Artist, New, Radio, Charts, etc.).
pub fn playlist_back_target(
    is_local: bool,
    prev_music_path: Option<&str>,
) -> (String, &'static str) {
    if is_local {
        return ("/music/library/playlists".to_string(), "Playlists");
    }
    let Some(prev) = prev_music_path
        .map(str::trim)
        .filter(|p| !p.is_empty() && !p.starts_with("/music/playlist/"))
    else {
        return ("/music".to_string(), "Listen Now");
    };
    let pathname = prev
        .split(['?', '#'])
        .next()
        .unwrap_or(prev)
        .trim_end_matches('/');
    let label = if pathname == "/music" {
        "Listen Now"
    } else if pathname == "/music/search" {
        "Search"
    } else if pathname == "/music/new" {
        "New"
    } else if pathname == "/music/radio" || pathname.starts_with("/music/station/") {
        "Radio"
    } else if pathname == "/music/charts" {
        "Charts"
    } else if pathname == "/music/moods" || pathname.starts_with("/music/mood/") {
        "Moods"
    } else if pathname.starts_with("/music/artist/") {
        "Artist"
    } else if pathname.starts_with("/music/album/") {
        "Album"
    } else if pathname.starts_with("/music/library") {
        "Library"
    } else {
        "Back"
    };
    (prev.to_string(), label)
}

/// Returns `true` when a playlist description is long enough to be cut to two lines with "More".
pub fn description_needs_clamp(desc: &str) -> bool {
    let trimmed = desc.trim();
    trimmed.chars().count() > PLAYLIST_DESCRIPTION_CLAMP_CHARS || trimmed.lines().count() > 2
}

/// Merges a follow-up playlist page (`cursor=...`) into `cur` while preserving first-page metadata
/// (title, description, owner, cover, mosaic tiles, source) and stopping immediately when a
/// follow-up page returns zero items (e.g. YouTube Music ending early with 244 of 248 songs).
pub fn merge_playlist_followup_page(cur: &mut MusicPlaylistPage, next: MusicPlaylistPage) {
    let prev = cur.playlist.clone();
    let mut merged = next.playlist;
    if merged.title.trim().is_empty() {
        merged.title = prev.title;
    }
    if merged.description.trim().is_empty() {
        merged.description = prev.description;
    }
    if merged.owner.as_deref().is_none_or(|s| s.trim().is_empty()) {
        merged.owner = prev.owner;
    }
    if merged.art.is_none() {
        merged.art = prev.art;
    }
    if merged.cover_arts.is_empty() {
        merged.cover_arts = prev.cover_arts;
    }
    if merged.duration_ms.is_none() {
        merged.duration_ms = prev.duration_ms;
    }
    if merged.track_count == 0 {
        merged.track_count = prev.track_count;
    }
    if prev.source == MusicPlaylistSource::Ytm {
        merged.source = MusicPlaylistSource::Ytm;
    }
    cur.playlist = merged;

    let got_items = !next.items.is_empty();
    if got_items {
        let mut seen_ids: HashSet<String> = cur.items.iter().map(|i| i.item_id.clone()).collect();
        for item in next.items {
            if seen_ids.insert(item.item_id.clone()) {
                cur.items.push(item);
            }
        }
    }
    // Follow-up pages can end early with fewer songs than announced; an empty follow-up page
    // or absent cursor ends paging immediately without waiting for `playlist.track_count`.
    cur.next_cursor = if got_items {
        next.next_cursor.filter(|c| !c.trim().is_empty())
    } else {
        None
    };
}

/// Returns `true` when multi-page fetching (Play/Shuffle) should request another page.
/// Never waits for the announced `playlist.track_count`; stops on missing/repeated cursor,
/// an empty follow-up page, or reaching `max_items` (`1,000`).
pub fn should_continue_playlist_paging(
    current_count: usize,
    next_cursor: Option<&str>,
    last_batch_len: usize,
    seen_cursors: &HashSet<String>,
    max_items: usize,
) -> bool {
    if current_count >= max_items || last_batch_len == 0 {
        return false;
    }
    let Some(cur) = next_cursor.map(str::trim).filter(|c| !c.is_empty()) else {
        return false;
    };
    !seen_cursors.contains(cur)
}

/// Collects tracks from playlist items capped to `max_items` (queue limit 1,000).
pub fn collect_playlist_tracks_capped(
    items: &[MusicPlaylistItem],
    max_items: usize,
) -> Vec<MusicTrack> {
    items
        .iter()
        .take(max_items)
        .map(|i| i.track.clone())
        .collect()
}

/// Song count to display in the playlist header. Once a YouTube Music playlist finishes paging
/// (`next_cursor.is_none()`), prefer the delivered count so an early-ending list (248 announced,
/// 244 delivered) reports the real delivered total cleanly.
pub fn display_playlist_song_count(page: &MusicPlaylistPage) -> usize {
    if page.playlist.source == MusicPlaylistSource::Ytm
        && page.next_cursor.is_none()
        && !page.items.is_empty()
    {
        page.items.len()
    } else {
        (page.playlist.track_count as usize).max(page.items.len())
    }
}

/// Import state for a YouTube Music playlist on `/music/playlist/{id}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum YtmImportState {
    NotImported,
    InProgress(MusicPlaylistImportJob),
    AlreadyImported {
        playlist_id: String,
        title: String,
        imported_tracks: u32,
    },
    Failed(String),
}

/// Determines whether this user already imported `ytm_playlist_id` (or has an active import),
/// verifying completed imports against `library_playlists` once loaded so deleted copies can
/// be re-imported cleanly.
pub fn resolve_ytm_import_state(
    ytm_playlist_id: &str,
    jobs: &[MusicPlaylistImportJob],
    library_playlists: &[MusicPlaylistSummary],
    library_playlists_loaded: bool,
) -> YtmImportState {
    let target = normalize_ytm_playlist_id(ytm_playlist_id);
    if target.is_empty() {
        return YtmImportState::NotImported;
    }
    let live_by_id: HashMap<&str, &MusicPlaylistSummary> = library_playlists
        .iter()
        .map(|p| (p.id.as_str(), p))
        .collect();

    let matching: Vec<&MusicPlaylistImportJob> = jobs
        .iter()
        .filter(|j| normalize_ytm_playlist_id(&j.source_playlist_id) == target)
        .collect();

    // 1. Active import job takes priority so live progress stays visible.
    if let Some(active) = matching.iter().find(|j| {
        matches!(
            j.status,
            MusicPlaylistImportStatus::Queued | MusicPlaylistImportStatus::Running
        )
    }) {
        return YtmImportState::InProgress((*active).clone());
    }

    // 2. Existing completed import whose local playlist still exists in Library.
    for job in &matching {
        if job.status == MusicPlaylistImportStatus::Completed {
            if let Some(pid) = job.playlist_id.as_deref() {
                if let Some(live) = live_by_id.get(pid) {
                    return YtmImportState::AlreadyImported {
                        playlist_id: pid.to_string(),
                        title: live.title.clone(),
                        imported_tracks: live.track_count.max(job.imported_tracks),
                    };
                }
                if !library_playlists_loaded {
                    return YtmImportState::AlreadyImported {
                        playlist_id: pid.to_string(),
                        title: job.title.clone(),
                        imported_tracks: job.imported_tracks,
                    };
                }
            }
        }
    }

    // 3. Most recent failed attempt (user can retry).
    if let Some(failed) = matching
        .iter()
        .find(|j| j.status == MusicPlaylistImportStatus::Failed)
    {
        return YtmImportState::Failed(
            failed
                .error
                .clone()
                .unwrap_or_else(|| "Import did not finish.".to_string()),
        );
    }

    YtmImportState::NotImported
}

fn ytm_import_progress_pct(job: &MusicPlaylistImportJob) -> u32 {
    match job.status {
        MusicPlaylistImportStatus::Completed | MusicPlaylistImportStatus::Failed => 100,
        MusicPlaylistImportStatus::Queued => 8,
        MusicPlaylistImportStatus::Running => match job.total_tracks {
            Some(tot) if tot > 0 => {
                (((job.imported_tracks as u64) * 100) / (tot as u64)).clamp(8, 98) as u32
            }
            _ => 45,
        },
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlaylistSortField {
    #[default]
    Custom,
    Title,
    Artist,
    Album,
    Added,
    Duration,
    Rating,
    Plays,
}

impl PlaylistSortField {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Custom => "custom",
            Self::Title => "title",
            Self::Artist => "artist",
            Self::Album => "album",
            Self::Added => "added",
            Self::Duration => "duration",
            Self::Rating => "rating",
            Self::Plays => "plays",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "title" => Self::Title,
            "artist" => Self::Artist,
            "album" => Self::Album,
            "added" => Self::Added,
            "duration" => Self::Duration,
            "rating" => Self::Rating,
            "plays" => Self::Plays,
            _ => Self::Custom,
        }
    }
}

/// For every item: which copy of its song it is (from 0), and how many copies the list has.
fn copy_places(items: &[MusicPlaylistItem]) -> Vec<(usize, usize)> {
    let mut seen: HashMap<&str, usize> = HashMap::new();
    let places: Vec<usize> = items
        .iter()
        .map(|it| {
            let n = seen.entry(it.track.track_ref.as_str()).or_insert(0);
            *n += 1;
            *n - 1
        })
        .collect();
    items
        .iter()
        .zip(places)
        .map(|(it, place)| (place, seen[it.track.track_ref.as_str()]))
        .collect()
}

/// Identifies all `item_id`s belonging to tracks that appear more than once in `items`.
/// Also returns the count of *extra* duplicate entries (total - unique).
pub fn find_duplicate_items(items: &[MusicPlaylistItem]) -> (HashSet<String>, Vec<String>) {
    let mut seen_refs: HashMap<&str, usize> = HashMap::new();
    for it in items {
        *seen_refs.entry(it.track.track_ref.as_str()).or_insert(0) += 1;
    }
    let mut all_dup_item_ids = HashSet::new();
    let mut extra_item_ids = Vec::new();
    let mut kept_first: HashSet<&str> = HashSet::new();
    for it in items {
        let tref = it.track.track_ref.as_str();
        if seen_refs.get(tref).copied().unwrap_or(0) > 1 {
            all_dup_item_ids.insert(it.item_id.clone());
            if !kept_first.insert(tref) {
                extra_item_ids.push(it.item_id.clone());
            }
        }
    }
    (all_dup_item_ids, extra_item_ids)
}

/// Sorts playlist items in memory according to `field` and `dir` (using Apple-Music sort keys).
pub fn sort_playlist_items(
    items: &[MusicPlaylistItem],
    field: PlaylistSortField,
    dir: SortDir,
) -> Vec<MusicPlaylistItem> {
    let mut out = items.to_vec();
    if field == PlaylistSortField::Custom {
        if dir == SortDir::Desc {
            out.reverse();
        }
        return out;
    }
    out.sort_by(|a, b| {
        let ord = match field {
            PlaylistSortField::Title => cmp_music_sort_keys(
                &music_sort_key(&a.track.title),
                &music_sort_key(&b.track.title),
            ),
            PlaylistSortField::Artist => cmp_music_sort_keys(
                &music_sort_key(&a.track.artist_display()),
                &music_sort_key(&b.track.artist_display()),
            )
            .then_with(|| {
                cmp_music_sort_keys(
                    &music_sort_key(&a.track.title),
                    &music_sort_key(&b.track.title),
                )
            }),
            PlaylistSortField::Album => {
                let aa = a
                    .track
                    .album
                    .as_ref()
                    .map(|x| music_sort_key(&x.name))
                    .unwrap_or_default();
                let ba = b
                    .track
                    .album
                    .as_ref()
                    .map(|x| music_sort_key(&x.name))
                    .unwrap_or_default();
                cmp_music_sort_keys(&aa, &ba).then_with(|| {
                    cmp_music_sort_keys(
                        &music_sort_key(&a.track.title),
                        &music_sort_key(&b.track.title),
                    )
                })
            }
            PlaylistSortField::Added => a.added_at.cmp(&b.added_at),
            PlaylistSortField::Duration => a
                .track
                .duration_ms
                .unwrap_or(0)
                .cmp(&b.track.duration_ms.unwrap_or(0)),
            PlaylistSortField::Rating => a
                .track
                .state
                .rating
                .unwrap_or(0)
                .cmp(&b.track.state.rating.unwrap_or(0)),
            PlaylistSortField::Plays => a.track.play_count.cmp(&b.track.play_count),
            PlaylistSortField::Custom => Ordering::Equal,
        }
        .then_with(|| a.item_id.cmp(&b.item_id));
        if dir == SortDir::Desc {
            ord.reverse()
        } else {
            ord
        }
    });
    out
}

/// Pure reorder operation so HTTP 409 conflicts can refresh the latest server items
/// and deterministically reapply the user's exact intent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReorderIntent {
    /// Move `item_id` to `target_index` (clamped to current list bounds).
    MoveItem {
        item_id: String,
        target_index: usize,
    },
    /// Commit a deterministic sort order across all current playlist items.
    CommitSort {
        field: PlaylistSortField,
        dir: SortDir,
    },
}

/// Applies `intent` to `latest_items`, returning the new ordered `item_ids` vector (or `None`
/// if a moved item was deleted remotely).
pub fn apply_reorder_intent(
    latest_items: &[MusicPlaylistItem],
    intent: &ReorderIntent,
) -> Option<Vec<String>> {
    match intent {
        ReorderIntent::MoveItem {
            item_id,
            target_index,
        } => {
            let mut ids: Vec<String> = latest_items.iter().map(|i| i.item_id.clone()).collect();
            let from = ids.iter().position(|id| id == item_id)?;
            let moved = ids.remove(from);
            let clamped = (*target_index).min(ids.len());
            ids.insert(clamped, moved);
            Some(ids)
        }
        ReorderIntent::CommitSort { field, dir } => {
            let sorted = sort_playlist_items(latest_items, *field, *dir);
            Some(sorted.into_iter().map(|i| i.item_id).collect())
        }
    }
}

/// Yields the playlist revision ONLY when the WebSocket event targets `target_id`.
/// Used inside a `Memo` so mutations on other playlists never reload or drop pages on this one.
pub fn matching_playlist_revision(event: Option<&(String, i64)>, target_id: &str) -> Option<i64> {
    event.and_then(|(pid, rev)| (pid == target_id).then_some(*rev))
}

/// Computes the number of rows to keep loaded after a playlist mutation or quiet refresh
/// so rows loaded beyond the default 200-item server page are never silently dropped.
pub fn playlist_target_loaded(prev_loaded: usize, delta: isize) -> usize {
    let adjusted = (prev_loaded as isize + delta).max(0) as usize;
    adjusted.max(PLAYLIST_PAGE_LIMIT)
}

/// Locates the newly inserted item after `POST /playlists/{id}/items` by comparing complete
/// item IDs before and after the add (works accurately past the 200-song page boundary and
/// even when the restored track already exists as a duplicate elsewhere in the playlist).
pub fn find_newly_added_item_id(
    before_ids: &HashSet<String>,
    after_items: &[MusicPlaylistItem],
    expected_track_ref: &str,
) -> Option<String> {
    after_items
        .iter()
        .rev()
        .find(|it| !before_ids.contains(&it.item_id) && it.track.track_ref == expected_track_ref)
        .or_else(|| {
            after_items
                .iter()
                .rev()
                .find(|it| !before_ids.contains(&it.item_id))
        })
        .map(|it| it.item_id.clone())
}

/// Exact server-revision gate for a single playlist page.
///
/// Rules:
/// - Full-list replies (`GET`, extended `POST /items`, extended `POST /reorder`, Undo) advance
///   `applied_rev` up to their revision.
/// - Partial replies carrying a revision without the full list (`DELETE /items/{id}`, `PATCH`)
///   count as applied ONLY when `applied_rev > 0 && rev == applied_rev + 1` (contiguous). Any
///   revision gap (`rev > applied_rev + 1`) means another collaborator's edit sits in the gap,
///   so `applied_rev` stays behind and a coalesced quiet refresh is scheduled.
/// - Starting a local mutation bumps `fetch_gen` (cancelling any in-flight quiet refresh so it
///   cannot overwrite the user's change) and flags `reschedule_after_local` so the refresh runs
///   cleanly once all local mutations complete.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlaylistRevisionGate {
    pub applied_rev: i64,
    pub latest_ws_rev: i64,
    pub in_flight: usize,
    pub refresh_in_flight: bool,
    pub reschedule_after_local: bool,
}

impl PlaylistRevisionGate {
    pub fn on_refresh_started(&mut self) {
        self.refresh_in_flight = true;
    }

    pub fn on_refresh_failed(&mut self) {
        self.refresh_in_flight = false;
    }

    /// Marks a full-list load or refresh applied up to `rev`. Returns `true` when a newer WS
    /// revision arrived mid-fetch and a follow-up refresh is needed.
    pub fn on_full_page_revision(&mut self, rev: i64) -> bool {
        self.refresh_in_flight = false;
        self.reschedule_after_local = false;
        self.applied_rev = self.applied_rev.max(rev);
        self.should_execute_coalesced_refresh()
    }

    /// Starts a local mutation. Callers MUST also bump `fetch_gen` so any in-flight quiet refresh
    /// is discarded and cannot overwrite the local update.
    pub fn begin_local_mutation(&mut self) {
        self.in_flight += 1;
        if self.refresh_in_flight {
            self.refresh_in_flight = false;
            self.reschedule_after_local = true;
        }
    }

    /// Records a partial reply's revision (`DELETE /items/{id}`, `PATCH`): applied ONLY when
    /// strictly contiguous (`applied_rev > 0 && rev == applied_rev + 1`). Gaps schedule a refresh.
    pub fn record_partial_revision(&mut self, rev: Option<i64>) {
        let Some(r) = rev.filter(|&v| v > 0) else {
            return;
        };
        if self.applied_rev > 0 && r == self.applied_rev + 1 {
            self.applied_rev = r;
            self.latest_ws_rev = self.latest_ws_rev.max(r);
        } else if r > self.applied_rev {
            self.latest_ws_rev = self.latest_ws_rev.max(r);
        }
    }

    /// Finishes a local partial mutation (`DELETE`, `PATCH`, or failed request).
    pub fn finish_local_partial_mutation(&mut self, partial_rev: Option<i64>) -> bool {
        self.in_flight = self.in_flight.saturating_sub(1);
        self.record_partial_revision(partial_rev);
        self.should_execute_coalesced_refresh()
    }

    /// Finishes a local mutation whose response carries the full loaded list at `full_page_rev`.
    pub fn finish_local_full_mutation(&mut self, full_page_rev: i64) -> bool {
        self.in_flight = self.in_flight.saturating_sub(1);
        self.applied_rev = self.applied_rev.max(full_page_rev);
        self.reschedule_after_local = false;
        self.should_execute_coalesced_refresh()
    }

    pub fn on_matching_ws_revision(&mut self, ws_rev: Option<i64>) -> RevisionAction {
        let Some(rev) = ws_rev else {
            return RevisionAction::Skip;
        };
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

    pub fn should_execute_coalesced_refresh(&self) -> bool {
        self.in_flight == 0
            && (self.reschedule_after_local || self.latest_ws_rev > self.applied_rev)
    }
}

/// Extends a single-page server reply (`POST /items`, `POST /reorder`, etc.) up to at least
/// `min_loaded` rows using keyset pagination so rows beyond 200 are never dropped.
async fn extend_playlist_page_to_loaded(
    playlist_id: &str,
    mut page: MusicPlaylistPage,
    min_loaded: usize,
) -> Result<MusicPlaylistPage, String> {
    let target = min_loaded.max(PLAYLIST_PAGE_LIMIT);
    let mut seen_cursors = HashSet::new();
    while page.items.len() < target {
        let Some(cur) = page.next_cursor.clone() else {
            break;
        };
        if cur.is_empty() || !seen_cursors.insert(cur.clone()) {
            break;
        }
        let remaining = (target - page.items.len()).clamp(1, 1000);
        let next_url = format!(
            "/api/hub/music/playlists/{}?limit={remaining}&cursor={}",
            encode_uri_component(playlist_id),
            encode_uri_component(&cur)
        );
        let next = api_get::<MusicPlaylistPage>(&next_url)
            .await
            .map_err(|e| e.message)?;
        let batch_len = next.items.len();
        merge_playlist_followup_page(&mut page, next);
        if batch_len == 0 {
            break;
        }
    }
    Ok(page)
}

/// Fetches a playlist keeping at least `min_loaded` rows loaded.
async fn fetch_playlist_keeping_loaded(
    playlist_id: &str,
    min_loaded: usize,
) -> Result<MusicPlaylistPage, String> {
    let first_limit = min_loaded.clamp(PLAYLIST_PAGE_LIMIT, 1000);
    let url = format!(
        "/api/hub/music/playlists/{}?limit={first_limit}",
        encode_uri_component(playlist_id)
    );
    let first = api_get::<MusicPlaylistPage>(&url)
        .await
        .map_err(|e| e.message)?;
    if first.playlist.source == MusicPlaylistSource::Ytm {
        // YTM playlists deliver ~100 tracks per upstream page; keep the initial fast page
        // unless the user already loaded more rows prior to refresh.
        if min_loaded <= first.items.len() {
            return Ok(first);
        }
    }
    extend_playlist_page_to_loaded(playlist_id, first, min_loaded).await
}

/// Fetches remaining playlist pages starting from `page` up to `max_items` (`1,000`),
/// preserving first-page metadata and stopping immediately on missing/repeated cursors
/// or empty follow-up pages (never waiting for the announced `track_count`).
async fn fetch_remaining_playlist_pages_capped(
    playlist_id: &str,
    mut page: MusicPlaylistPage,
    max_items: usize,
) -> MusicPlaylistPage {
    let mut seen_cursors = HashSet::new();
    let mut last_batch_len = page.items.len().max(1);
    while should_continue_playlist_paging(
        page.items.len(),
        page.next_cursor.as_deref(),
        last_batch_len,
        &seen_cursors,
        max_items,
    ) {
        let Some(cur) = page.next_cursor.clone() else {
            break;
        };
        seen_cursors.insert(cur.clone());
        let remaining = max_items.saturating_sub(page.items.len()).clamp(1, 1000);
        let next_url = format!(
            "/api/hub/music/playlists/{}?limit={remaining}&cursor={}",
            encode_uri_component(playlist_id),
            encode_uri_component(&cur)
        );
        match api_get::<MusicPlaylistPage>(&next_url).await {
            Ok(next) => {
                last_batch_len = next.items.len();
                merge_playlist_followup_page(&mut page, next);
            }
            Err(_) => break,
        }
    }
    page
}

/// Fetches every page of `playlist_id` so reorder operations always include the complete
/// item set required by `POST /api/hub/music/playlists/{id}/reorder`.
async fn fetch_complete_playlist(playlist_id: &str) -> Result<MusicPlaylistPage, String> {
    let base = format!(
        "/api/hub/music/playlists/{}?limit=1000",
        encode_uri_component(playlist_id)
    );
    let mut page = api_get::<MusicPlaylistPage>(&base)
        .await
        .map_err(|e| e.message)?;
    let mut seen_cursors = HashSet::new();
    while let Some(cur) = page.next_cursor.clone() {
        if cur.is_empty() || !seen_cursors.insert(cur.clone()) {
            break;
        }
        let next_url = format!("{base}&cursor={}", encode_uri_component(&cur));
        let next = api_get::<MusicPlaylistPage>(&next_url)
            .await
            .map_err(|e| e.message)?;
        let batch_len = next.items.len();
        merge_playlist_followup_page(&mut page, next);
        if batch_len == 0 {
            break;
        }
    }
    Ok(page)
}

/// Executes a playlist reorder with automatic HTTP 409 (`revision_conflict`) refresh and reapply.
/// Returns `(updated_page, conflicted_and_reapplied)`.
async fn reorder_with_conflict_retry(
    playlist_id: &str,
    initial_page: &MusicPlaylistPage,
    intent: &ReorderIntent,
) -> Result<(MusicPlaylistPage, bool), String> {
    let mut current = if initial_page.next_cursor.is_some() {
        fetch_complete_playlist(playlist_id).await?
    } else {
        initial_page.clone()
    };
    let mut had_conflict = false;
    let url = format!(
        "/api/hub/music/playlists/{}/reorder",
        encode_uri_component(playlist_id)
    );

    for attempt in 0..3 {
        let Some(item_ids) = apply_reorder_intent(&current.items, intent) else {
            return Err("That song was removed from the playlist in another session.".to_string());
        };
        let req = MusicPlaylistReorderRequest {
            item_ids,
            revision: current.playlist.revision,
        };
        match api_post::<MusicPlaylistReorderRequest, MusicPlaylistPage>(&url, &req).await {
            Ok(updated) => return Ok((updated, had_conflict)),
            Err(err) if (err.status == 409 || err.code == "revision_conflict") && attempt < 2 => {
                had_conflict = true;
                current = fetch_complete_playlist(playlist_id).await?;
            }
            Err(err) => return Err(err.message),
        }
    }
    Err("Could not save playlist order after concurrent updates. Please try again.".to_string())
}

#[component]
pub fn MusicPlaylistPageView(
    id: String,
    #[prop(optional)] back_path: Option<Signal<Option<String>>>,
) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();
    let pl_id = StoredValue::new(id.clone());
    let is_local_route = is_local_playlist_id(&id);

    // Sidebar chrome state (only fetched/rendered for McHub's own library playlists)
    let categories = RwSignal::new(load_saved_categories());
    let editing_categories = RwSignal::new(false);
    let side = library_side();
    let (pins, folders, all_playlists) = (side.pins, side.folders, side.playlists);
    let all_playlists_loaded = side.playlists_loaded;
    let (has_genres, has_composers) = (side.has_genres, side.has_composers);
    let chrome_reload = RwSignal::new(0u64);

    // YouTube Music import state (Add to Library + inline progress + already-imported detection)
    let ytm_import_jobs = RwSignal::new(Vec::<MusicPlaylistImportJob>::new());
    let import_starting = RwSignal::new(false);
    let import_poll_gen = StoredValue::new(0u64);
    let desc_expanded = RwSignal::new(false);

    // Playlist page state
    let page_data = RwSignal::new(None::<Result<MusicPlaylistPage, String>>);
    let members = RwSignal::new(Vec::<MusicPlaylistMember>::new());
    let reload = RwSignal::new(0u64);
    let loading_more = RwSignal::new(false);
    let auto_load_halted = RwSignal::new(false);
    let queue_busy = RwSignal::new(false);
    let add_pl_loading = RwSignal::new(false);
    let play_seq = StoredValue::new(0u64);
    let pl_rev_gate = StoredValue::new(PlaylistRevisionGate::default());
    let pl_coalesce_seq = StoredValue::new(0u64);
    let pl_coalesce_trig = RwSignal::new(0u64);
    let smart_lib_gate = StoredValue::new(LibraryRevisionGate::new(
        music
            .map(|m| m.library_revision.get_untracked())
            .unwrap_or(0),
    ));
    let smart_coalesce_seq = StoredValue::new(0u64);
    let fetch_gen = StoredValue::new(0u64);
    let sort_field = RwSignal::new(PlaylistSortField::Custom);
    let sort_dir = RwSignal::new(SortDir::Asc);
    let filter_q = RwSignal::new(String::new());
    let dups_only = RwSignal::new(false);
    let filter_adder = RwSignal::new(String::new());
    let reordering = RwSignal::new(false);
    let edit_mode = RwSignal::new(false);
    let filters_open = RwSignal::new(false);
    let active_filter_count = Signal::derive(move || {
        usize::from(filter_q.with(|q| !q.trim().is_empty()))
            + usize::from(dups_only.get())
            + usize::from(filter_adder.with(|a| !a.trim().is_empty()))
            + usize::from(
                sort_field.get() != PlaylistSortField::Custom || sort_dir.get() != SortDir::Asc,
            )
    });
    let live_announcement = RwSignal::new(String::new());

    // Pointer-drag reorder state
    let drag_item_id = RwSignal::new(None::<String>);
    let drag_from_idx = RwSignal::new(None::<usize>);
    let drag_over_idx = RwSignal::new(None::<usize>);
    let list_ref = NodeRef::<leptos::html::Div>::new();

    // Inline panels & modals
    let add_panel_open = RwSignal::new(false);
    let add_source_tab = RwSignal::new("library");
    let add_search_q = RwSignal::new(String::new());
    let add_search_results = RwSignal::new(Vec::<MusicTrack>::new());
    let add_search_err = RwSignal::new(None::<String>);
    let add_searching = RwSignal::new(false);
    let add_search_seq = StoredValue::new(0u64);
    let adding_track_ref = RwSignal::new(None::<String>);

    let edit_details_open = RwSignal::new(false);
    let members_open = RwSignal::new(false);
    let delete_confirm_open = RwSignal::new(false);
    let deleting = RwSignal::new(false);
    let pin_busy = RwSignal::new(false);
    let is_pinned = RwSignal::new(false);
    let more_menu_open = RwSignal::new(false);
    let more_trigger_ref = NodeRef::<leptos::html::Button>::new();
    let return_focus_to_more = RwSignal::new(false);
    let any_sheet_was_open = StoredValue::new(false);

    // Shared library modals
    let new_pl_open = RwSignal::new(false);
    let new_pl_folder = RwSignal::new(None::<String>);
    let smart_target = RwSignal::new(None::<SmartEditorTarget>);
    let folder_modal = RwSignal::new(None::<FolderModalMode>);
    let delete_folder_target = RwSignal::new(None::<MusicPlaylistFolder>);

    // Return focus to the header "…" trigger once any modal/sheet opened from it closes.
    Effect::new(move |_| {
        let now_open = edit_details_open.get()
            || members_open.get()
            || smart_target.with(Option::is_some)
            || delete_confirm_open.get()
            || music.is_some_and(|m| m.add_to_playlist.with(Option::is_some));
        let prev = any_sheet_was_open.get_value();
        any_sheet_was_open.set_value(now_open);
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

    // Poll an active YTM playlist import job until Completed or Failed.
    let start_import_poll = move || {
        let gen_id = import_poll_gen
            .try_update_value(|g| {
                *g = g.wrapping_add(1);
                *g
            })
            .unwrap_or(1);
        spawn_local(async move {
            loop {
                TimeoutFuture::new(800).await;
                if import_poll_gen.try_get_value() != Some(gen_id) {
                    break;
                }
                let target_pid = pl_id.try_get_value().unwrap_or_default();
                let active_job_id: Option<String> = ytm_import_jobs
                    .try_with_untracked(|list| {
                        let norm = normalize_ytm_playlist_id(&target_pid);
                        list.iter()
                            .find(|j| {
                                normalize_ytm_playlist_id(&j.source_playlist_id) == norm
                                    && matches!(
                                        j.status,
                                        MusicPlaylistImportStatus::Queued
                                            | MusicPlaylistImportStatus::Running
                                    )
                            })
                            .map(|j| j.job_id.clone())
                    })
                    .flatten();
                let Some(jid) = active_job_id else {
                    break;
                };
                let url = format!(
                    "/api/hub/music/playlists/import/{}",
                    encode_uri_component(&jid)
                );
                if let Ok(updated) = api_get::<MusicPlaylistImportJob>(&url).await {
                    let finished = !matches!(
                        updated.status,
                        MusicPlaylistImportStatus::Queued | MusicPlaylistImportStatus::Running
                    );
                    let completed = updated.status == MusicPlaylistImportStatus::Completed;
                    let _ = ytm_import_jobs.try_update(|list| {
                        if let Some(slot) = list.iter_mut().find(|x| x.job_id == updated.job_id) {
                            *slot = updated;
                        } else {
                            list.insert(0, updated);
                        }
                    });
                    if finished {
                        if completed {
                            if let Ok(pl) =
                                api_get::<Vec<MusicPlaylistSummary>>("/api/hub/music/playlists")
                                    .await
                            {
                                side.set_playlists(pl);
                            }
                            app.show_toast("ok", "Playlist added to your Library.");
                        }
                        break;
                    }
                }
            }
        });
    };

    on_cleanup(move || {
        let _ = import_poll_gen.try_update_value(|g| *g = g.wrapping_add(1));
    });

    // Load sidebar chrome (local playlists) OR import status (YouTube Music playlists)
    Effect::new(move |_| {
        chrome_reload.track();
        if let Some(m) = music {
            let _ = m.library_revision.get();
            let _ = m.playlist_revision.get();
        }
        let target_pid = pl_id.get_value();
        if is_local_route {
            side.load_kinds();
        }
        spawn_local(async move {
            if is_local_route {
                if let Ok(p) = api_get::<Vec<MusicPin>>("/api/hub/music/pins").await {
                    let pinned = p
                        .iter()
                        .any(|x| x.kind == MusicPinKind::Playlist && x.target_id == target_pid);
                    let _ = is_pinned.try_set(pinned);
                    let _ = pins.try_set(p);
                }
                if let Ok(f) = api_get::<Vec<MusicPlaylistFolder>>("/api/hub/music/folders").await {
                    let _ = folders.try_set(f);
                }
                if let Ok(pl) =
                    api_get::<Vec<MusicPlaylistSummary>>("/api/hub/music/playlists").await
                {
                    side.set_playlists(pl);
                }
                let _ = side.playlists_settled.try_set(true);
            } else {
                if let Ok(pl) =
                    api_get::<Vec<MusicPlaylistSummary>>("/api/hub/music/playlists").await
                {
                    side.set_playlists(pl);
                }
                if let Ok(jobs) =
                    api_get::<Vec<MusicPlaylistImportJob>>("/api/hub/music/playlists/imports").await
                {
                    let norm = normalize_ytm_playlist_id(&target_pid);
                    let has_active = jobs.iter().any(|j| {
                        normalize_ytm_playlist_id(&j.source_playlist_id) == norm
                            && matches!(
                                j.status,
                                MusicPlaylistImportStatus::Queued
                                    | MusicPlaylistImportStatus::Running
                            )
                    });
                    let _ = ytm_import_jobs.try_set(jobs);
                    if has_active {
                        start_import_poll();
                    }
                }
            }
        });
    });

    let start_ytm_import = move |title_hint: String| {
        if import_starting.get_untracked() {
            return;
        }
        let pid = pl_id.get_value();
        let cur_state = resolve_ytm_import_state(
            &pid,
            &ytm_import_jobs.get_untracked(),
            &all_playlists.get_untracked(),
            all_playlists_loaded.get_untracked(),
        );
        if matches!(
            cur_state,
            YtmImportState::InProgress(_) | YtmImportState::AlreadyImported { .. }
        ) {
            return;
        }
        import_starting.set(true);
        let title_opt = (!title_hint.trim().is_empty()).then_some(title_hint);
        spawn_local(async move {
            let res = api_post::<MusicPlaylistImportRequest, MusicPlaylistImportJob>(
                "/api/hub/music/playlists/import",
                &MusicPlaylistImportRequest {
                    url_or_id: pid,
                    title: title_opt,
                    folder_id: None,
                },
            )
            .await;
            let _ = import_starting.try_set(false);
            match res {
                Ok(job) => {
                    let _ = ytm_import_jobs.try_update(|list| {
                        list.retain(|x| x.job_id != job.job_id);
                        list.insert(0, job);
                    });
                    start_import_poll();
                }
                Err(e) => app.show_toast("bad", &e.message),
            }
        });
    };

    let current_loaded_count = move || -> usize {
        page_data
            .try_with_untracked(|slot| {
                slot.as_ref()
                    .and_then(|res| res.as_ref().ok())
                    .map(|p| p.items.len())
                    .unwrap_or(0)
            })
            .unwrap_or(0)
    };

    let start_local_mutation = move || {
        let _ = fetch_gen.try_update_value(|g| *g = g.wrapping_add(1));
        let _ = pl_rev_gate.try_update_value(PlaylistRevisionGate::begin_local_mutation);
    };

    let fetch_playlist_quietly = move || {
        let Some(pid) = pl_id.try_get_value() else {
            return;
        };
        let prev_loaded = current_loaded_count();
        let ws_lib_rev = music
            .and_then(|m| m.library_revision.try_get_untracked())
            .unwrap_or(0);
        let gen = fetch_gen
            .try_update_value(|g| {
                *g = g.wrapping_add(1);
                *g
            })
            .unwrap_or(1);
        let _ = pl_rev_gate.try_update_value(PlaylistRevisionGate::on_refresh_started);
        let _ = smart_lib_gate.try_update_value(LibraryRevisionGate::on_refresh_started);
        spawn_local(async move {
            match fetch_playlist_keeping_loaded(&pid, prev_loaded).await {
                Ok(page) => {
                    if fetch_gen.try_get_value() != Some(gen) {
                        return;
                    }
                    let is_collab = page.playlist.collaborative;
                    let follow_up_pl = pl_rev_gate
                        .try_update_value(|g| g.on_full_page_revision(page.playlist.revision))
                        .unwrap_or(false);
                    let _ = smart_lib_gate
                        .try_update_value(|g| g.on_full_refresh_completed(ws_lib_rev));
                    let _ = is_pinned.try_set(page.playlist.pinned);
                    let _ = page_data.try_set(Some(Ok(page)));
                    if is_collab {
                        let m_url = format!(
                            "/api/hub/music/playlists/{}/members",
                            encode_uri_component(&pid)
                        );
                        if let Ok(list) = api_get::<Vec<MusicPlaylistMember>>(&m_url).await {
                            let _ = members.try_set(list);
                        }
                    } else {
                        let _ = members.try_set(Vec::new());
                    }
                    if follow_up_pl {
                        let _ = pl_coalesce_trig.try_update(|v| *v = v.wrapping_add(1));
                    }
                }
                Err(msg) => {
                    if fetch_gen.try_get_value() != Some(gen) {
                        return;
                    }
                    let _ = pl_rev_gate.try_update_value(PlaylistRevisionGate::on_refresh_failed);
                    let _ = smart_lib_gate.try_update_value(LibraryRevisionGate::on_refresh_failed);
                    if page_data
                        .try_with_untracked(|s| s.is_none())
                        .unwrap_or(false)
                    {
                        let _ = page_data.try_set(Some(Err(msg)));
                    }
                }
            }
        });
    };

    let schedule_playlist_coalesced_refresh = move || {
        let seq = pl_coalesce_seq
            .try_update_value(|s| {
                *s = s.wrapping_add(1);
                *s
            })
            .unwrap_or(1);
        spawn_local(async move {
            TimeoutFuture::new(PLAYLIST_REVISION_COALESCE_MS).await;
            if pl_coalesce_seq.try_get_value() == Some(seq)
                && pl_rev_gate
                    .try_with_value(PlaylistRevisionGate::should_execute_coalesced_refresh)
                    .unwrap_or(false)
            {
                fetch_playlist_quietly();
            }
        });
    };

    // Initial load and explicit modal/retry reloads (always preserves loaded row count > 200).
    Effect::new(move |_| {
        reload.track();
        fetch_playlist_quietly();
    });

    Effect::new(move |_| {
        if pl_coalesce_trig.get() == 0 {
            return;
        }
        schedule_playlist_coalesced_refresh();
    });

    // Memo yielding a WS revision ONLY for THIS playlist_id (skip for YouTube Music playlists).
    let matching_ws_rev = Memo::new(move |_| {
        if !is_local_route {
            return None;
        }
        let target = pl_id.get_value();
        music.and_then(|m| {
            m.playlist_revision
                .with(|ev| matching_playlist_revision(ev.as_ref(), &target))
        })
    });

    Effect::new(move |_| {
        let ws_rev = matching_ws_rev.get();
        let action = pl_rev_gate
            .try_update_value(|g| g.on_matching_ws_revision(ws_rev))
            .unwrap_or(RevisionAction::Skip);
        if action == RevisionAction::ScheduleQuietRefresh {
            schedule_playlist_coalesced_refresh();
        }
    });

    // Smart playlists can change membership when the user's library changes: coalesce over 500ms.
    Effect::new(move |_| {
        let Some(m) = music else {
            return;
        };
        let rev = m.library_revision.get();
        let is_smart_pl = page_data.with_untracked(|slot| {
            slot.as_ref()
                .and_then(|r| r.as_ref().ok())
                .is_some_and(|p| p.playlist.kind == MusicPlaylistKind::Smart)
        });
        if !is_smart_pl {
            let _ = smart_lib_gate.try_update_value(|g| g.on_full_refresh_completed(rev));
            return;
        }
        let action = smart_lib_gate
            .try_update_value(|g| g.on_ws_revision(rev))
            .unwrap_or(RevisionAction::Skip);
        if action == RevisionAction::ScheduleQuietRefresh {
            let seq = smart_coalesce_seq
                .try_update_value(|s| {
                    *s = s.wrapping_add(1);
                    *s
                })
                .unwrap_or(1);
            spawn_local(async move {
                TimeoutFuture::new(PLAYLIST_REVISION_COALESCE_MS).await;
                if smart_coalesce_seq.try_get_value() == Some(seq)
                    && smart_lib_gate
                        .try_with_value(LibraryRevisionGate::should_execute_coalesced_refresh)
                        .unwrap_or(false)
                {
                    fetch_playlist_quietly();
                }
            });
        }
    });

    // On a phone both open below the first screen.
    let add_panel_ref = NodeRef::<leptos::html::Section>::new();
    let delete_ref = NodeRef::<leptos::html::Div>::new();
    Effect::new(move |_| {
        if let Some(el) = add_panel_ref.get() {
            bring_into_view(el.into());
        }
    });
    Effect::new(move |_| {
        if let Some(el) = delete_ref.get() {
            bring_into_view(el.into());
        }
    });

    // Debounced Add Songs search
    Effect::new(move |_| {
        if !add_panel_open.get() {
            return;
        }
        let query = add_search_q.get();
        let source = add_source_tab.get();
        let seq = add_search_seq
            .try_update_value(|s| {
                *s = s.wrapping_add(1);
                *s
            })
            .unwrap_or(1);
        let trimmed = query.trim().to_string();
        if trimmed.is_empty() && source == "catalogue" {
            add_searching.set(false);
            add_search_err.set(None);
            add_search_results.set(Vec::new());
            return;
        }
        add_searching.set(true);
        add_search_err.set(None);
        spawn_local(async move {
            TimeoutFuture::new(220).await;
            if add_search_seq.try_get_value() != Some(seq) {
                return;
            }
            let res: Result<Vec<MusicTrack>, String> = if source == "catalogue" {
                let url = format!(
                    "/api/hub/music/search?q={}&type=songs",
                    encode_uri_component(&trimmed)
                );
                api_get::<MusicSearchResponse>(&url)
                    .await
                    .map(|r| r.songs)
                    .map_err(|e| e.message)
            } else {
                let url = format!(
                    "/api/hub/music/library/search?q={}",
                    encode_uri_component(&trimmed)
                );
                api_get::<MusicLibrarySearchResponse>(&url)
                    .await
                    .map(|r| r.songs)
                    .map_err(|e| e.message)
            };
            if add_search_seq.try_get_value() == Some(seq) {
                let _ = add_searching.try_set(false);
                match res {
                    Ok(list) => {
                        let _ = add_search_err.try_set(None);
                        let _ = add_search_results.try_set(list);
                    }
                    Err(msg) => {
                        let _ = add_search_err.try_set(Some(msg));
                        let _ = add_search_results.try_set(Vec::new());
                    }
                }
            }
        });
    });

    let focus_playlist_row = move |target_item_id: String| {
        spawn_local(async move {
            TimeoutFuture::new(0).await;
            let Some(container) = list_ref.try_get_untracked().flatten() else {
                return;
            };
            let Ok(rows) = container.query_selector_all(".mu-pl-row") else {
                return;
            };
            for i in 0..rows.length() {
                let Some(node) = rows.item(i) else {
                    continue;
                };
                if let Ok(el) = node.dyn_into::<web_sys::HtmlElement>() {
                    if el.get_attribute("data-pl-item-id").as_deref()
                        == Some(target_item_id.as_str())
                    {
                        let _ = el.focus();
                        break;
                    }
                }
            }
        });
    };

    // Commit reorder helper (with automatic 409 refresh & reapply)
    let commit_reorder = move |intent: ReorderIntent,
                               announcement: Option<String>,
                               focus_item_id: Option<String>| {
        if reordering.get_untracked() {
            return;
        }
        let Some(Ok(cur_page)) = page_data.get_untracked() else {
            return;
        };
        let pid = pl_id.get_value();
        let desired_loaded = playlist_target_loaded(cur_page.items.len(), 0);
        // Optimistically update local order immediately for crisp feel.
        if let Some(new_ids) = apply_reorder_intent(&cur_page.items, &intent) {
            let map: HashMap<String, MusicPlaylistItem> = cur_page
                .items
                .iter()
                .cloned()
                .map(|i| (i.item_id.clone(), i))
                .collect();
            let reordered: Vec<MusicPlaylistItem> = new_ids
                .iter()
                .filter_map(|id| map.get(id).cloned())
                .collect();
            page_data.update(|slot| {
                if let Some(Ok(p)) = slot {
                    p.items = reordered;
                }
            });
            if let Some(ref fid) = focus_item_id {
                focus_playlist_row(fid.clone());
            }
        }
        reordering.set(true);
        start_local_mutation();
        spawn_local(async move {
            match reorder_with_conflict_retry(&pid, &cur_page, &intent).await {
                Ok((updated, conflicted)) => {
                    let full =
                        extend_playlist_page_to_loaded(&pid, updated.clone(), desired_loaded)
                            .await
                            .unwrap_or(updated);
                    let new_rev = full.playlist.revision;
                    let _ = reordering.try_set(false);
                    let _ = page_data.try_set(Some(Ok(full)));
                    if let Some(fid) = focus_item_id {
                        focus_playlist_row(fid);
                    }
                    let needs_refresh = pl_rev_gate
                        .try_update_value(|g| g.finish_local_full_mutation(new_rev))
                        .unwrap_or(false);
                    let _ = chrome_reload.try_update(|v| *v += 1);
                    if needs_refresh {
                        schedule_playlist_coalesced_refresh();
                    }
                    if let Some(msg) = announcement {
                        let _ = live_announcement.try_set(msg);
                    }
                    if conflicted {
                        app.show_toast(
                            "ok",
                            "Playlist changed in another session. Refreshed and reapplied your order.",
                        );
                    } else if matches!(intent, ReorderIntent::CommitSort { .. }) {
                        let _ = sort_field.try_set(PlaylistSortField::Custom);
                        let _ = sort_dir.try_set(SortDir::Asc);
                        app.show_toast("ok", "Saved new playlist order.");
                    }
                }
                Err(msg) => {
                    let _ = reordering.try_set(false);
                    let _ = pl_rev_gate.try_update_value(|g| g.finish_local_partial_mutation(None));
                    app.show_toast("bad", &msg);
                    let _ = reload.try_update(|v| *v += 1);
                }
            }
        });
    };

    // Window pointermove & pointerup listeners for smooth drag-and-drop reorder
    let move_handle = window_event_listener(leptos::ev::pointermove, move |ev| {
        if drag_item_id.with_untracked(Option::is_none) {
            return;
        }
        let Some(container) = list_ref.get_untracked() else {
            return;
        };
        let y = f64::from(ev.client_y());
        let rows = container.children();
        let len = rows.length();
        if len == 0 {
            return;
        }
        let mut target = len.saturating_sub(1) as usize;
        for i in 0..len {
            if let Some(el) = rows.item(i) {
                let rect = el.get_bounding_client_rect();
                if y < rect.top() + rect.height() * 0.5 {
                    target = i as usize;
                    break;
                }
            }
        }
        drag_over_idx.set(Some(target));
    });

    let end_drag = move || {
        let Some(item_id) = drag_item_id.get_untracked() else {
            return;
        };
        let from = drag_from_idx.get_untracked();
        let to = drag_over_idx.get_untracked();
        drag_item_id.set(None);
        drag_from_idx.set(None);
        drag_over_idx.set(None);
        if let (Some(f), Some(t)) = (from, to) {
            if f != t {
                commit_reorder(
                    ReorderIntent::MoveItem {
                        item_id,
                        target_index: t,
                    },
                    Some(format!("Moved song to position {}.", t + 1)),
                    None,
                );
            }
        }
    };
    let up_handle = window_event_listener(leptos::ev::pointerup, move |_| end_drag());
    let cancel_handle = window_event_listener(leptos::ev::pointercancel, move |_| {
        drag_item_id.set(None);
        drag_from_idx.set(None);
        drag_over_idx.set(None);
    });
    on_cleanup(move || {
        move_handle.remove();
        up_handle.remove();
        cancel_handle.remove();
    });

    // Remove item with Undo toast (restores exact position!)
    let remove_item_with_undo = move |item: MusicPlaylistItem, orig_index: usize| {
        let pid = pl_id.get_value();
        let item_id = item.item_id.clone();
        let title = item.track.title.clone();
        let track_ref = item.track.track_ref.clone();
        let is_favorites = pid == "favorites";

        // Optimistic UI removal (preserves all loaded rows > 200)
        start_local_mutation();
        page_data.update(|slot| {
            if let Some(Ok(p)) = slot {
                p.items.retain(|x| x.item_id != item_id);
                p.playlist.track_count = p.playlist.track_count.saturating_sub(1);
            }
        });

        spawn_local(async move {
            let url = format!(
                "/api/hub/music/playlists/{}/items/{}",
                encode_uri_component(&pid),
                encode_uri_component(&item_id)
            );
            match api_delete::<serde_json::Value>(&url).await {
                Ok(val) => {
                    let new_rev = val.get("revision").and_then(serde_json::Value::as_i64);
                    let needs_refresh = pl_rev_gate
                        .try_update_value(|g| g.finish_local_partial_mutation(new_rev))
                        .unwrap_or(false);
                    if !needs_refresh {
                        if let Some(r) = new_rev {
                            let _ = page_data.try_update(|slot| {
                                if let Some(Ok(p)) = slot {
                                    p.playlist.revision = r;
                                }
                            });
                        }
                    }
                    let _ = chrome_reload.try_update(|v| *v += 1);
                    if needs_refresh {
                        schedule_playlist_coalesced_refresh();
                    }
                    let pid_undo = pid.clone();
                    let tref_undo = track_ref.clone();
                    let title_undo = title.clone();
                    let on_undo = Callback::new(move |()| {
                        let pid_u = pid_undo.clone();
                        let tref_u = tref_undo.clone();
                        let title_u = title_undo.clone();
                        let desired_loaded = playlist_target_loaded(current_loaded_count(), 1);
                        start_local_mutation();
                        spawn_local(async move {
                            // Snapshot all item_ids across the COMPLETE playlist before re-adding
                            // so Undo identifies the newly appended row even past song 200.
                            let before_ids: Option<HashSet<String>> = if !is_favorites {
                                fetch_complete_playlist(&pid_u)
                                    .await
                                    .ok()
                                    .map(|p| p.items.into_iter().map(|it| it.item_id).collect())
                            } else {
                                None
                            };

                            let add_url = format!(
                                "/api/hub/music/playlists/{}/items",
                                encode_uri_component(&pid_u)
                            );
                            match api_post::<MusicPlaylistAddItemsRequest, MusicPlaylistPage>(
                                &add_url,
                                &MusicPlaylistAddItemsRequest {
                                    track_refs: vec![tref_u.clone()],
                                },
                            )
                            .await
                            {
                                Ok(after_add) => {
                                    let mut final_page = after_add;
                                    // Restore exact original position for standard user playlists.
                                    if !is_favorites
                                        && final_page.playlist.kind == MusicPlaylistKind::User
                                    {
                                        if let Ok(complete_after) =
                                            fetch_complete_playlist(&pid_u).await
                                        {
                                            let new_id = match before_ids {
                                                Some(ref before) => find_newly_added_item_id(
                                                    before,
                                                    &complete_after.items,
                                                    &tref_u,
                                                ),
                                                None => complete_after
                                                    .items
                                                    .iter()
                                                    .rev()
                                                    .find(|it| it.track.track_ref == tref_u)
                                                    .map(|it| it.item_id.clone()),
                                            };
                                            if let Some(restored_id) = new_id {
                                                let intent = ReorderIntent::MoveItem {
                                                    item_id: restored_id,
                                                    target_index: orig_index,
                                                };
                                                if let Ok((reordered, _)) =
                                                    reorder_with_conflict_retry(
                                                        &pid_u,
                                                        &complete_after,
                                                        &intent,
                                                    )
                                                    .await
                                                {
                                                    final_page = reordered;
                                                } else {
                                                    final_page = complete_after;
                                                }
                                            } else {
                                                final_page = complete_after;
                                            }
                                        }
                                    }

                                    let extended = extend_playlist_page_to_loaded(
                                        &pid_u,
                                        final_page.clone(),
                                        desired_loaded,
                                    )
                                    .await
                                    .unwrap_or(final_page);
                                    let final_rev = extended.playlist.revision;
                                    let _ = page_data.try_set(Some(Ok(extended)));
                                    let needs_ref = pl_rev_gate
                                        .try_update_value(|g| {
                                            g.finish_local_full_mutation(final_rev)
                                        })
                                        .unwrap_or(false);
                                    let _ = chrome_reload.try_update(|v| *v += 1);
                                    if needs_ref {
                                        schedule_playlist_coalesced_refresh();
                                    }
                                    app.show_toast("ok", format!("Restored \"{title_u}\"."));
                                }
                                Err(e) => {
                                    let needs_ref = pl_rev_gate
                                        .try_update_value(|g| g.finish_local_partial_mutation(None))
                                        .unwrap_or(false);
                                    if needs_ref {
                                        schedule_playlist_coalesced_refresh();
                                    }
                                    app.show_toast("bad", &e.message);
                                }
                            }
                        });
                    });
                    app.show_toast_with_action(
                        "ok",
                        format!("Removed \"{title}\" from playlist."),
                        "Undo",
                        on_undo,
                        8_000,
                    );
                }
                Err(e) => {
                    let _ = pl_rev_gate.try_update_value(|g| g.finish_local_partial_mutation(None));
                    app.show_toast("bad", &e.message);
                    let _ = reload.try_update(|v| *v += 1);
                }
            }
        });
    };

    // Add single track from inline search panel (preserves all loaded rows > 200)
    let add_track_to_this_playlist = move |track: MusicTrack| {
        let pid = pl_id.get_value();
        let tref = track.track_ref.clone();
        let title = track.title.clone();
        let desired_loaded = playlist_target_loaded(current_loaded_count(), 1);
        adding_track_ref.set(Some(tref.clone()));
        start_local_mutation();
        spawn_local(async move {
            let url = format!(
                "/api/hub/music/playlists/{}/items",
                encode_uri_component(&pid)
            );
            match api_post::<MusicPlaylistAddItemsRequest, MusicPlaylistPage>(
                &url,
                &MusicPlaylistAddItemsRequest {
                    track_refs: vec![tref],
                },
            )
            .await
            {
                Ok(updated) => {
                    let full =
                        extend_playlist_page_to_loaded(&pid, updated.clone(), desired_loaded)
                            .await
                            .unwrap_or(updated);
                    let new_rev = full.playlist.revision;
                    let _ = adding_track_ref.try_set(None);
                    let _ = page_data.try_set(Some(Ok(full)));
                    let needs_refresh = pl_rev_gate
                        .try_update_value(|g| g.finish_local_full_mutation(new_rev))
                        .unwrap_or(false);
                    let _ = chrome_reload.try_update(|v| *v += 1);
                    if needs_refresh {
                        schedule_playlist_coalesced_refresh();
                    }
                    app.show_toast("ok", format!("Added \"{title}\" to playlist."));
                }
                Err(e) => {
                    let _ = adding_track_ref.try_set(None);
                    let needs_refresh = pl_rev_gate
                        .try_update_value(|g| g.finish_local_partial_mutation(None))
                        .unwrap_or(false);
                    if needs_refresh {
                        schedule_playlist_coalesced_refresh();
                    }
                    app.show_toast("bad", &e.message);
                }
            }
        });
    };

    // Play whole playlist: start immediately with loaded page 1, then quietly fetch remaining
    // pages up to 1,000 tracks and append them if this playlist is still playing.
    let play_whole_playlist = move || {
        let Some(m) = music else {
            return;
        };
        let Some(page) =
            page_data.with_untracked(|slot| slot.as_ref().and_then(|r| r.as_ref().ok()).cloned())
        else {
            return;
        };
        let initial_tracks = collect_playlist_tracks_capped(&page.items, MUSIC_QUEUE_MAX_ITEMS);
        if initial_tracks.is_empty() {
            return;
        }
        let pid = page.playlist.id.clone();
        let src = format!("playlist:{pid}");
        let initial_len = initial_tracks.len();
        let seq = play_seq
            .try_update_value(|s| {
                *s = s.wrapping_add(1);
                *s
            })
            .unwrap_or(1);
        m.play_now(initial_tracks, 0, src.clone());

        if page.next_cursor.is_some() && initial_len < MUSIC_QUEUE_MAX_ITEMS {
            spawn_local(async move {
                let full =
                    fetch_remaining_playlist_pages_capped(&pid, page, MUSIC_QUEUE_MAX_ITEMS).await;
                // `None`: the page was left, but the playlist still plays and wants its other songs.
                if play_seq.try_get_value().is_some_and(|now| now != seq) {
                    return;
                }
                let extra: Vec<MusicTrack> =
                    collect_playlist_tracks_capped(&full.items, MUSIC_QUEUE_MAX_ITEMS)
                        .into_iter()
                        .skip(initial_len)
                        .collect();
                let _ = page_data.try_set(Some(Ok(full)));
                m.extend_playing_list(extra, &src);
            });
        }
    };

    // Shuffle whole playlist: load remaining pages first (up to 1,000 tracks) so Shuffle samples
    // across the entire playlist rather than only the first page.
    let shuffle_whole_playlist = move || {
        let Some(m) = music else {
            return;
        };
        if queue_busy.get_untracked() {
            return;
        }
        let Some(page) =
            page_data.with_untracked(|slot| slot.as_ref().and_then(|r| r.as_ref().ok()).cloned())
        else {
            return;
        };
        let pid = page.playlist.id.clone();
        let src = format!("playlist:{pid}");
        if page.next_cursor.is_none() || page.items.len() >= MUSIC_QUEUE_MAX_ITEMS {
            let tracks = collect_playlist_tracks_capped(&page.items, MUSIC_QUEUE_MAX_ITEMS);
            if !tracks.is_empty() {
                m.shuffle_play(tracks, src);
            }
            return;
        }
        let seq = play_seq
            .try_update_value(|s| {
                *s = s.wrapping_add(1);
                *s
            })
            .unwrap_or(1);
        queue_busy.set(true);
        let ticket = m.unlock_for_upcoming_play();
        spawn_local(async move {
            let full =
                fetch_remaining_playlist_pages_capped(&pid, page, MUSIC_QUEUE_MAX_ITEMS).await;
            let _ = queue_busy.try_set(false);
            if play_seq.try_get_value() != Some(seq) || !m.is_play_wanted(ticket) {
                return;
            }
            let tracks = collect_playlist_tracks_capped(&full.items, MUSIC_QUEUE_MAX_ITEMS);
            let _ = page_data.try_set(Some(Ok(full)));
            if !tracks.is_empty() {
                m.shuffle_play(tracks, src);
            }
        });
    };

    let trigger_load_more = move |from_scroll: bool| {
        if loading_more.try_get_untracked().unwrap_or(true) {
            return;
        }
        if from_scroll && auto_load_halted.try_get_untracked().unwrap_or(false) {
            return;
        }
        let cursor = page_data
            .try_with_untracked(|slot| {
                slot.as_ref()
                    .and_then(|r| r.as_ref().ok())
                    .and_then(|p| p.next_cursor.clone())
            })
            .flatten();
        let Some(cur) = cursor else {
            return;
        };
        let Some(pid) = pl_id.try_get_value() else {
            return;
        };
        if !from_scroll {
            let _ = auto_load_halted.try_set(false);
        }
        let gen = fetch_gen.try_get_value();
        let _ = loading_more.try_set(true);
        spawn_local(async move {
            let url = format!(
                "/api/hub/music/playlists/{}?cursor={}",
                encode_uri_component(&pid),
                encode_uri_component(&cur)
            );
            let res = api_get::<MusicPlaylistPage>(&url).await;
            if fetch_gen.try_get_value() != gen {
                let _ = loading_more.try_set(false);
                return;
            }
            match res {
                Ok(next) => {
                    let is_local_reply =
                        next.playlist.source != MusicPlaylistSource::Ytm && is_local_route;
                    // If a local playlist page 2 belongs to a newer revision than page 1, schedule
                    // a coalesced quiet refresh so earlier pages stay consistent too.
                    let needs_sync = if is_local_reply {
                        pl_rev_gate
                            .try_update_value(|g| {
                                if next.playlist.revision > g.applied_rev {
                                    g.latest_ws_rev = g.latest_ws_rev.max(next.playlist.revision);
                                }
                                g.should_execute_coalesced_refresh()
                            })
                            .unwrap_or(false)
                    } else {
                        false
                    };
                    let _ = page_data.try_update(|slot| {
                        if let Some(Ok(p)) = slot {
                            merge_playlist_followup_page(p, next);
                        }
                    });
                    if needs_sync {
                        schedule_playlist_coalesced_refresh();
                    }
                }
                Err(e) => {
                    if from_scroll {
                        let _ = auto_load_halted.try_set(true);
                    } else {
                        app.show_toast("bad", &e.message);
                    }
                }
            }
            let _ = loading_more.try_set(false);
        });
    };

    let load_more_items = move |_| trigger_load_more(false);

    // Automatically load the next playlist page when scrolling near the bottom of `#main-content`
    // (or `window` as fallback), preserving title, cover, and all first-page metadata.
    let check_scroll_load_more = move || {
        let Some(win) = web_sys::window() else {
            return;
        };
        let Some(doc) = win.document() else {
            return;
        };
        if let Some(main) = doc.get_element_by_id("main-content") {
            let sh = f64::from(main.scroll_height());
            let ch = f64::from(main.client_height());
            if sh > ch + 4.0 {
                let st = f64::from(main.scroll_top());
                if st + ch + 360.0 >= sh {
                    trigger_load_more(true);
                }
                return;
            }
        }
        if let Some(el) = doc.document_element() {
            let scroll_y = win.scroll_y().unwrap_or(0.0);
            let inner_h = win
                .inner_height()
                .ok()
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let doc_h = f64::from(el.scroll_height());
            if doc_h > 0.0 && scroll_y + inner_h + 360.0 >= doc_h {
                trigger_load_more(true);
            }
        }
    };
    let main_scroll_listener = StoredValue::new_local(None::<EventListener>);
    Effect::new(move |_| {
        if let Some(main) = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.get_element_by_id("main-content"))
        {
            let target: &web_sys::EventTarget = main.as_ref();
            let listener = EventListener::new(target, "scroll", move |_| {
                check_scroll_load_more();
            });
            main_scroll_listener.set_value(Some(listener));
        }
    });
    let scroll_handle = window_event_listener(leptos::ev::scroll, move |_| {
        check_scroll_load_more();
    });
    on_cleanup(move || {
        let _ = main_scroll_listener.try_set_value(None);
        scroll_handle.remove();
    });

    let toggle_cat = Callback::new(move |cat: LibraryCategory| {
        let hg = has_genres.get_untracked();
        let hc = has_composers.get_untracked();
        categories.update(|list| {
            if toggle_category_in_order(list, cat, hg, hc, "playlists") {
                save_categories(list);
            }
        });
    });
    let move_cat = Callback::new(move |(cat, delta): (LibraryCategory, i32)| {
        let hg = has_genres.get_untracked();
        let hc = has_composers.get_untracked();
        categories.update(|list| {
            if move_category_in_order(list, cat, delta, hg, hc, "playlists") {
                save_categories(list);
            }
        });
    });

    let active_pl_sig = Signal::derive(move || Some(pl_id.get_value()));
    let pid_for_mount = id;
    let _ = back_path;

    view! {
        <div class=if is_local_route { "mu-lib-shell" } else { "mu-pl-standalone" }>
            {is_local_route.then(|| view! {
                <LibraryDesktopSidebar
                    active_section=Signal::derive(|| "playlists".to_string())
                    active_playlist_id=active_pl_sig
                    categories=Signal::derive(move || categories.get())
                    has_genres=Signal::derive(move || has_genres.get())
                    has_composers=Signal::derive(move || has_composers.get())
                    editing_categories=editing_categories
                    on_toggle_category=toggle_cat
                    on_move_category=move_cat
                    pins=Signal::derive(move || pins.get())
                    folders=Signal::derive(move || folders.get())
                    playlists=Signal::derive(move || all_playlists.get())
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
            })}

            <div class="mu-lib-main">
                <section class="mu-lib-view">
                    {if is_local_route {
                        view! {
                            <MusicBackLink
                                fallback_href="/music/library/playlists"
                                label="Playlists"
                            />
                        }
                        .into_any()
                    } else {
                        view! {
                            <MusicBackLink
                                fallback_href="/music"
                                label="Listen Now"
                            />
                        }
                        .into_any()
                    }}

                    <div class="mu-sr-only" aria-live="polite" aria-atomic="true">
                        {move || live_announcement.get()}
                    </div>

                    {move || match page_data.get() {
                        None => view! { <MusicLoading kind=MusicLoadingKind::Playlist /> }.into_any(),
                        Some(Err(err)) => view! {
                            <LibraryLoadFailed
                                what="this playlist"
                                err=err
                                on_retry=Callback::new(move |_| reload.update(|v| *v += 1))
                            />
                        }.into_any(),
                        Some(Ok(page)) => {
                            let pl = page.playlist.clone();
                            let pid = pl.id.clone();
                            let is_ytm = !is_local_route || pl.source == MusicPlaylistSource::Ytm;
                            let is_favorites = !is_ytm
                                && (pid == "favorites" || pl.kind == MusicPlaylistKind::Favorites);
                            let is_smart = !is_ytm && pl.kind == MusicPlaylistKind::Smart;
                            let is_user = !is_ytm && pl.kind == MusicPlaylistKind::User;
                            let can_reorder = !is_ytm && is_user && pl.can_edit;
                            let can_add_songs = !is_ytm && ((is_user && pl.can_edit) || is_favorites);
                            let can_edit_rows = !is_favorites && (can_reorder || can_add_songs);
                            let can_edit_meta = !is_ytm
                                && !is_favorites
                                && pl.is_owner
                                && matches!(pl.kind, MusicPlaylistKind::User | MusicPlaylistKind::Smart);
                            let shown_song_count = display_playlist_song_count(&page);
                            let desc_clamped = description_needs_clamp(&pl.description);

                            let dur = pl
                                .duration_ms
                                .filter(|&ms| ms > 0)
                                .map(|ms| format!(", {}", format_total_duration_ms(ms)))
                                .unwrap_or_default();
                            // Whose playlist it is says something only where it is not your own.
                            let owner_line = pl
                                .owner
                                .clone()
                                .filter(|o| (is_ytm || pl.collaborative) && !o.trim().is_empty());
                            let facts = [
                                is_smart.then(|| {
                                    if page.rules.as_ref().is_none_or(|r| r.live) {
                                        "Smart playlist".to_string()
                                    } else {
                                        "Smart playlist, not updating".to_string()
                                    }
                                }),
                                Some(format!(
                                    "{}{dur}",
                                    count_label(shown_song_count as u64, "song", "songs")
                                )),
                                pl.updated_at
                                    .as_deref()
                                    .map(|ts| format!("Updated {}", fmt_relative_time(ts))),
                            ]
                            .into_iter()
                            .flatten()
                            .collect::<Vec<_>>()
                            .join(" · ");

                            let (dup_item_ids, extra_dup_ids) = find_duplicate_items(&page.items);
                            let extra_dup_count = extra_dup_ids.len();

                            let existing_ref_counts = StoredValue::new({
                                let mut m = HashMap::new();
                                for it in &page.items {
                                    *m.entry(it.track.track_ref.clone()).or_insert(0) += 1;
                                }
                                m
                            });
                            let pl_title_del = StoredValue::new(pl.title.clone());

                            // Filter & sort visible items
                            let cur_sort = sort_field.get();
                            let cur_dir = sort_dir.get();
                            let q_needle = filter_q.get().trim().to_lowercase();
                            let only_dups = dups_only.get();
                            let adder_filter = filter_adder.get();

                            let sorted_all = sort_playlist_items(&page.items, cur_sort, cur_dir);
                            let visible_items: Vec<MusicPlaylistItem> = sorted_all
                                .into_iter()
                                .filter(|it| {
                                    if only_dups && !dup_item_ids.contains(&it.item_id) {
                                        return false;
                                    }
                                    if !adder_filter.is_empty()
                                        && it.added_by.as_ref().map(|u| u.id.as_str()) != Some(adder_filter.as_str())
                                    {
                                        return false;
                                    }
                                    if !q_needle.is_empty() {
                                        let title_m = it.track.title.to_lowercase().contains(&q_needle);
                                        let art_m = it.track.artist_display().to_lowercase().contains(&q_needle);
                                        let alb_m = it
                                            .track
                                            .album
                                            .as_ref()
                                            .is_some_and(|a| a.name.to_lowercase().contains(&q_needle));
                                        if !title_m && !art_m && !alb_m {
                                            return false;
                                        }
                                    }
                                    true
                                })
                                .collect();

                            let in_native_drag_mode = can_reorder
                                && cur_sort == PlaylistSortField::Custom
                                && cur_dir == SortDir::Asc
                                && q_needle.is_empty()
                                && !only_dups
                                && adder_filter.is_empty();

                            let visible_tracks: Vec<MusicTrack> =
                                visible_items.iter().map(|i| i.track.clone()).collect();
                            let has_any_tracks = !page.items.is_empty();
                            let all_tracks_add_pl: Vec<MusicTrack> =
                                page.items.iter().map(|i| i.track.clone()).collect();
                            let has_more_for_add_pl = page.next_cursor.is_some();
                            let pid_add_pl = pid.clone();

                            let pid_pin = pid.clone();
                            let pid_share = pid.clone();
                            let pl_title_share = pl.title.clone();
                            let pl_title_import = pl.title.clone();
                            let pl_owner_share = pl.owner.clone();
                            let pl_for_smart = pl.clone();
                            let rules_for_smart = page.rules.clone().unwrap_or_default();
                            let pid_dedup = pid.clone();
                            let ytm_pid_state = pid.clone();

                            // Distinct collaborators who added tracks
                            let adders: Vec<(String, String)> = {
                                let mut seen = HashSet::new();
                                let mut list = Vec::new();
                                for it in &page.items {
                                    if let Some(ref u) = it.added_by {
                                        if seen.insert(u.id.clone()) {
                                            let lbl = if !u.display_name.trim().is_empty() {
                                                u.display_name.clone()
                                            } else {
                                                u.username.clone()
                                            };
                                            list.push((u.id.clone(), lbl));
                                        }
                                    }
                                }
                                list
                            };

                            view! {
                                <>
                                    <header class="mu-detail-head mu-pl-head">
                                        <div class="mu-detail-cover">
                                            <MusicArtwork
                                                art=pl.art.clone()
                                                tiles=pl.cover_arts.clone()
                                                alt=pl.title.clone()
                                                size=240
                                            />
                                        </div>
                                        <div class="mu-detail-meta">
                                            <h1 class="mu-page-title mu-detail-title">{pl.title.clone()}</h1>
                                            {owner_line.map(|owner| view! { <div class="mu-detail-by">{owner}</div> })}
                                            <p class="mu-detail-facts">{facts}</p>

                                            {(!pl.description.trim().is_empty()).then(|| view! {
                                                <>
                                                    <p class=move || {
                                                        if desc_clamped && !desc_expanded.get() {
                                                            "mu-pl-desc mu-pl-desc--clamped"
                                                        } else {
                                                            "mu-pl-desc"
                                                        }
                                                    }>
                                                        {pl.description.clone()}
                                                    </p>
                                                    {desc_clamped.then(|| view! {
                                                        <button
                                                            type="button"
                                                            class="mu-inline-link mu-pl-desc-toggle"
                                                            aria-expanded=move || desc_expanded.get().to_string()
                                                            on:click=move |_| desc_expanded.update(|v| *v = !*v)
                                                        >
                                                            {move || if desc_expanded.get() { "Less" } else { "More" }}
                                                        </button>
                                                    })}
                                                </>
                                            })}

                                            // Collaborative member strip (local collaborative playlists only)
                                            {(!is_ytm && pl.collaborative).then(|| {
                                                let mem_list = members.get();
                                                (!mem_list.is_empty()).then(|| view! {
                                                    <button
                                                        type="button"
                                                        class="mu-pl-collab-strip"
                                                        aria-label="Manage playlist members and invites"
                                                        on:click=move |_| members_open.set(true)
                                                    >
                                                        <span class="mu-pl-collab-avatars">
                                                            {mem_list.iter().take(5).map(|m| view! {
                                                                <Avatar user=m.user.clone() size="sm" />
                                                            }).collect_view()}
                                                        </span>
                                                        <span>{count_label(mem_list.len() as u64, "member", "members")}</span>
                                                    </button>
                                                })
                                            })}

                                            <div class="mu-detail-actions">
                                                <button
                                                    type="button"
                                                    class="af-v2-btn-primary"
                                                    disabled=!has_any_tracks
                                                    on:click=move |_| play_whole_playlist()
                                                >
                                                    <Icon name=IconName::Play class="af-icon--sm" />
                                                    <span>"Play"</span>
                                                </button>
                                                <button
                                                    type="button"
                                                    class="af-v2-btn"
                                                    disabled=move || !has_any_tracks || queue_busy.get()
                                                    on:click=move |_| shuffle_whole_playlist()
                                                >
                                                    <Icon name=IconName::Shuffle class="af-icon--sm" />
                                                    <span>{move || if queue_busy.get() { "Loading…" } else { "Shuffle" }}</span>
                                                </button>

                                                // YouTube Music playlist primary extra action: Add to Library / Open in Library
                                                {is_ytm.then(|| {
                                                    let ytm_id_btn = ytm_pid_state.clone();
                                                    let title_for_imp = pl_title_import.clone();
                                                    move || {
                                                        let state = resolve_ytm_import_state(
                                                            &ytm_id_btn,
                                                            &ytm_import_jobs.get(),
                                                            &all_playlists.get(),
                                                            all_playlists_loaded.get(),
                                                        );
                                                        match state {
                                                            YtmImportState::AlreadyImported { playlist_id, .. } => {
                                                                let open_href = format!(
                                                                    "/music/playlist/{}",
                                                                    encode_uri_component(&playlist_id)
                                                                );
                                                                view! {
                                                                    <button
                                                                        type="button"
                                                                        class="af-v2-btn mu-pl-word-btn"
                                                                        aria-label="Open in Library"
                                                                        on:click=move |_| app.navigate(&open_href)
                                                                    >
                                                                        <Icon name=IconName::Check class="af-icon--sm" />
                                                                        <span>"Open in Library"</span>
                                                                    </button>
                                                                }.into_any()
                                                            }
                                                            YtmImportState::InProgress(_) => view! {
                                                                <button
                                                                    type="button"
                                                                    class="af-v2-btn mu-pl-word-btn"
                                                                    aria-label="Adding to Library"
                                                                    disabled=true
                                                                >
                                                                    <Icon name=IconName::ListPlus class="af-icon--sm" />
                                                                    <span>"Adding to Library…"</span>
                                                                </button>
                                                            }.into_any(),
                                                            YtmImportState::NotImported | YtmImportState::Failed(_) => {
                                                                let t_imp = title_for_imp.clone();
                                                                view! {
                                                                    <button
                                                                        type="button"
                                                                        class="af-v2-btn mu-pl-word-btn"
                                                                        aria-label="Add to Library"
                                                                        disabled=move || import_starting.get()
                                                                        on:click=move |_| start_ytm_import(t_imp.clone())
                                                                    >
                                                                        <Icon name=IconName::Plus class="af-icon--sm" />
                                                                        <span>{move || if import_starting.get() { "Starting…" } else { "Add to Library" }}</span>
                                                                    </button>
                                                                }.into_any()
                                                            }
                                                        }
                                                    }
                                                })}

                                                {can_add_songs.then(|| view! {
                                                    <button
                                                        type="button"
                                                        class="af-v2-btn mu-pl-word-btn"
                                                        data-tone=move || add_panel_open.get().then_some("accent")
                                                        aria-label="Add Songs"
                                                        aria-expanded=move || add_panel_open.get().to_string()
                                                        on:click=move |_| add_panel_open.update(|v| *v = !*v)
                                                    >
                                                        <Icon name=IconName::Plus class="af-icon--sm" />
                                                        <span>"Add Songs"</span>
                                                    </button>
                                                })}

                                                // Everything else in one Apple-Music "…" menu (phone bottom sheet & desktop popover)
                                                {
                                                    let menu_title = pl.title.clone();
                                                    let pl_s_menu = StoredValue::new(pl_for_smart.clone());
                                                    let r_s_menu = StoredValue::new(rules_for_smart.clone());
                                                    let add_tracks_menu = StoredValue::new(all_tracks_add_pl.clone());
                                                    let pid_add_menu = StoredValue::new(pid_add_pl.clone());
                                                    let pid_pin_menu = StoredValue::new(pid_pin.clone());
                                                    let pid_share_menu = StoredValue::new(pid_share.clone());
                                                    let title_share_menu = StoredValue::new(pl_title_share.clone());
                                                    let owner_share_menu = StoredValue::new(pl_owner_share.clone());
                                                    let pid_members_menu = StoredValue::new(pid_for_mount.clone());
                                                    let show_members_item =
                                                        !is_ytm && (pl.kind == MusicPlaylistKind::User || pl.collaborative);
                                                    let is_collab_pl = pl.collaborative;
                                                    let can_edit_pl = pl.can_edit;
                                                    let show_smart_item = is_smart && pl.can_edit;
                                                    let has_songs_menu = !add_tracks_menu.with_value(Vec::is_empty);
                                                    view! {
                                                        <HeaderOverflowMenu
                                                            open=more_menu_open
                                                            trigger_ref=more_trigger_ref
                                                            title=menu_title
                                                            menu_label="Playlist actions"
                                                            busy=Signal::derive(move || add_pl_loading.get() || pin_busy.get())
                                                        >
                                                            {has_songs_menu.then(|| view! {
                                                                <button
                                                                    type="button"
                                                                    class="mh-menu-item mu-phone-only"
                                                                    role="menuitem"
                                                                    on:click=move |_| {
                                                                        more_menu_open.set(false);
                                                                        filters_open.set(true);
                                                                    }
                                                                >
                                                                    <Icon name=IconName::SlidersHorizontal class="af-icon--sm" />
                                                                    <span>"Filter and Sort"</span>
                                                                </button>
                                                                {can_edit_rows.then(|| view! {
                                                                    <button
                                                                        type="button"
                                                                        class="mh-menu-item mu-phone-only"
                                                                        role="menuitem"
                                                                        on:click=move |_| {
                                                                            more_menu_open.set(false);
                                                                            edit_mode.set(true);
                                                                        }
                                                                    >
                                                                        <Icon name=IconName::ListOrdered class="af-icon--sm" />
                                                                        <span>"Edit Songs"</span>
                                                                    </button>
                                                                })}
                                                            })}

                                                            {can_edit_meta.then(|| view! {
                                                                <button
                                                                    type="button"
                                                                    class="mh-menu-item"
                                                                    role="menuitem"
                                                                    on:click=move |_| {
                                                                        more_menu_open.set(false);
                                                                        return_focus_to_more.set(true);
                                                                        edit_details_open.set(true);
                                                                    }
                                                                >
                                                                    <Icon name=IconName::Pencil class="af-icon--sm" />
                                                                    <span>"Edit Details"</span>
                                                                </button>
                                                            })}

                                                            {show_smart_item.then(|| view! {
                                                                <button
                                                                    type="button"
                                                                    class="mh-menu-item"
                                                                    role="menuitem"
                                                                    on:click=move |_| {
                                                                        more_menu_open.set(false);
                                                                        return_focus_to_more.set(true);
                                                                        smart_target.set(Some(SmartEditorTarget::Edit {
                                                                            playlist: Box::new(pl_s_menu.get_value()),
                                                                            rules: r_s_menu.get_value(),
                                                                        }));
                                                                    }
                                                                >
                                                                    <Icon name=IconName::SlidersHorizontal class="af-icon--sm" />
                                                                    <span>"Edit Smart Rules"</span>
                                                                </button>
                                                            })}

                                                            <button
                                                                type="button"
                                                                class="mh-menu-item"
                                                                role="menuitem"
                                                                disabled=move || !has_any_tracks || add_pl_loading.get()
                                                                on:click=move |_| {
                                                                    more_menu_open.set(false);
                                                                    return_focus_to_more.set(true);
                                                                    if !has_more_for_add_pl {
                                                                        if let Some(m) = music {
                                                                            m.open_add_to_playlist(add_tracks_menu.get_value());
                                                                        }
                                                                        return;
                                                                    }
                                                                    let pid_f = pid_add_menu.get_value();
                                                                    add_pl_loading.set(true);
                                                                    spawn_local(async move {
                                                                        let loaded = fetch_complete_playlist(&pid_f).await;
                                                                        // Gone when the page was left meanwhile: open nothing then.
                                                                        if add_pl_loading.try_set(false).is_some() {
                                                                            return;
                                                                        }
                                                                        match loaded {
                                                                            Ok(full) => {
                                                                                if let Some(m) = music {
                                                                                    m.open_add_to_playlist(
                                                                                        full.items.into_iter().map(|i| i.track).collect(),
                                                                                    );
                                                                                }
                                                                            }
                                                                            Err(msg) => {
                                                                                let _ = return_focus_to_more.try_set(false);
                                                                                app.show_toast("bad", &msg);
                                                                            }
                                                                        }
                                                                    });
                                                                }
                                                            >
                                                                <Icon name=IconName::ListPlus class="af-icon--sm" />
                                                                <span>{move || if add_pl_loading.get() { "Loading songs…" } else { "Add to Playlist" }}</span>
                                                            </button>

                                                            {(!is_ytm).then(|| view! {
                                                                <button
                                                                    type="button"
                                                                    class="mh-menu-item"
                                                                    role="menuitem"
                                                                    disabled=move || pin_busy.get()
                                                                    on:click=move |_| {
                                                                        more_menu_open.set(false);
                                                                        pin_busy.set(true);
                                                                        let id_p = pid_pin_menu.get_value();
                                                                        spawn_local(async move {
                                                                            let res = toggle_music_pin(MusicPinKind::Playlist, &id_p).await;
                                                                            let _ = pin_busy.try_set(false);
                                                                            match res {
                                                                                Ok((pinned, _)) => {
                                                                                    let _ = is_pinned.try_set(pinned);
                                                                                    let _ = chrome_reload.try_update(|v| *v += 1);
                                                                                    app.show_toast("ok", if pinned { "Pinned playlist." } else { "Unpinned playlist." });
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
                                                            })}

                                                            <button
                                                                type="button"
                                                                class="mh-menu-item"
                                                                role="menuitem"
                                                                on:click=move |_| {
                                                                    more_menu_open.set(false);
                                                                    let media_ref = MediaRef {
                                                                        item_id: music_chat_media_id("playlist", &pid_share_menu.get_value()),
                                                                        title: title_share_menu.get_value(),
                                                                        kind: MediaKind::Music,
                                                                        subtitle: owner_share_menu.get_value().or_else(|| Some("Playlist".to_string())),
                                                                        year: None,
                                                                        tmdb_id: None,
                                                                    };
                                                                    app.open_discuss_with_media_ref_and_body(media_ref, None);
                                                                }
                                                            >
                                                                <Icon name=IconName::Share2 class="af-icon--sm" />
                                                                <span>"Share to Chat"</span>
                                                            </button>

                                                            {show_members_item.then(|| view! {
                                                                <button
                                                                    type="button"
                                                                    class="mh-menu-item"
                                                                    role="menuitem"
                                                                    data-mu-playlist-members-mount=pid_members_menu.get_value()
                                                                    data-collaborative=is_collab_pl.to_string()
                                                                    data-can-edit=can_edit_pl.to_string()
                                                                    on:click=move |_| {
                                                                        more_menu_open.set(false);
                                                                        return_focus_to_more.set(true);
                                                                        members_open.set(true);
                                                                    }
                                                                >
                                                                    <Icon name=IconName::Users class="af-icon--sm" />
                                                                    <span>
                                                                        {move || {
                                                                            let mem_count = members.with(Vec::len);
                                                                            if is_collab_pl && mem_count > 0 {
                                                                                format!("Members ({mem_count})")
                                                                            } else {
                                                                                "Members".to_string()
                                                                            }
                                                                        }}
                                                                    </span>
                                                                </button>
                                                            })}

                                                            {(extra_dup_count > 0).then(|| view! {
                                                                <button
                                                                    type="button"
                                                                    class="mh-menu-item"
                                                                    role="menuitem"
                                                                    on:click=move |_| {
                                                                        more_menu_open.set(false);
                                                                        return_focus_to_more.set(true);
                                                                        filters_open.set(true);
                                                                        dups_only.set(true);
                                                                    }
                                                                >
                                                                    <Icon name=IconName::Copy class="af-icon--sm" />
                                                                    <span>
                                                                        {if extra_dup_count == 1 {
                                                                            "Show 1 Duplicate".to_string()
                                                                        } else {
                                                                            format!("Show {extra_dup_count} Duplicates")
                                                                        }}
                                                                    </span>
                                                                </button>
                                                            })}

                                                            {can_edit_meta.then(|| view! {
                                                                <div class="mh-menu-divider" role="separator"></div>
                                                                <button
                                                                    type="button"
                                                                    class="mh-menu-item"
                                                                    data-tone="bad"
                                                                    role="menuitem"
                                                                    on:click=move |_| {
                                                                        more_menu_open.set(false);
                                                                        return_focus_to_more.set(true);
                                                                        delete_confirm_open.set(true);
                                                                    }
                                                                >
                                                                    <Icon name=IconName::Trash2 class="af-icon--sm" />
                                                                    <span>"Delete Playlist"</span>
                                                                </button>
                                                            })}
                                                        </HeaderOverflowMenu>
                                                    }
                                                }
                                            </div>
                                        </div>
                                    </header>

                                    // YouTube Music inline import status / progress banner
                                    {is_ytm.then(|| {
                                        let ytm_id_bar = ytm_pid_state.clone();
                                        let title_retry = pl_title_import.clone();
                                        move || {
                                            let state = resolve_ytm_import_state(
                                                &ytm_id_bar,
                                                &ytm_import_jobs.get(),
                                                &all_playlists.get(),
                                                all_playlists_loaded.get(),
                                            );
                                            match state {
                                                YtmImportState::InProgress(job) => {
                                                    let pct = ytm_import_progress_pct(&job);
                                                    let copy = match job.total_tracks {
                                                        Some(tot) if tot > 0 => format!(
                                                            "Adding to your Library… {} of {} songs",
                                                            job.imported_tracks, tot
                                                        ),
                                                        _ if job.imported_tracks > 0 => format!(
                                                            "Adding to your Library… {} songs imported",
                                                            job.imported_tracks
                                                        ),
                                                        _ => "Adding playlist to your Library…".to_string(),
                                                    };
                                                    view! {
                                                        <div class="mu-pl-import-banner" role="status" aria-live="polite">
                                                            <div class="mu-pl-import-head">
                                                                <span class="mu-pl-import-status">{copy}</span>
                                                            </div>
                                                            <div
                                                                class="mu-imp-progress-track"
                                                                role="progressbar"
                                                                aria-valuenow=pct.to_string()
                                                                aria-valuemin="0"
                                                                aria-valuemax="100"
                                                            >
                                                                <span
                                                                    class="mu-imp-progress-fill"
                                                                    style:width=format!("{pct}%")
                                                                ></span>
                                                            </div>
                                                        </div>
                                                    }.into_any()
                                                }
                                                YtmImportState::AlreadyImported { playlist_id, title, imported_tracks } => {
                                                    let open_href = format!(
                                                        "/music/playlist/{}",
                                                        encode_uri_component(&playlist_id)
                                                    );
                                                    let detail = if imported_tracks > 0 {
                                                        format!(
                                                            "Saved in your Library as \"{title}\" ({imported_tracks} {}).",
                                                            if imported_tracks == 1 { "song" } else { "songs" }
                                                        )
                                                    } else {
                                                        format!("Saved in your Library as \"{title}\".")
                                                    };
                                                    view! {
                                                        <div class="mu-pl-import-banner" role="status">
                                                            <div class="mu-pl-import-head">
                                                                <span class="mu-pl-import-status">{detail}</span>
                                                                <button
                                                                    type="button"
                                                                    class="af-v2-btn"
                                                                    on:click=move |_| app.navigate(&open_href)
                                                                >
                                                                    "Open in Library"
                                                                </button>
                                                            </div>
                                                        </div>
                                                    }.into_any()
                                                }
                                                YtmImportState::Failed(err) => {
                                                    let t_r = title_retry.clone();
                                                    view! {
                                                        <Callout tone="warn" title="Could not add playlist to Library" body=err>
                                                            <button
                                                                type="button"
                                                                class="af-v2-btn af-v2-btn--sm"
                                                                on:click=move |_| start_ytm_import(t_r.clone())
                                                            >
                                                                "Try Again"
                                                            </button>
                                                        </Callout>
                                                    }.into_any()
                                                }
                                                YtmImportState::NotImported => ().into_any(),
                                            }
                                        }
                                    })}

                                    // Inline Delete confirmation
                                    <Show when=move || delete_confirm_open.get()>
                                        <div class="mu-pl-delete" node_ref=delete_ref>
                                        <Callout
                                            tone="bad"
                                            title=format!("Delete playlist \"{}\"?", pl_title_del.get_value())
                                            body="This permanently deletes the playlist. Songs in your library are not affected."
                                        >
                                            <button
                                                type="button"
                                                class="af-v2-btn af-v2-btn--sm"
                                                data-tone="bad"
                                                disabled=move || deleting.get()
                                                on:click=move |_| {
                                                    let id_d = pl_id.get_value();
                                                    deleting.set(true);
                                                    spawn_local(async move {
                                                        let url = format!(
                                                            "/api/hub/music/playlists/{}",
                                                            encode_uri_component(&id_d)
                                                        );
                                                        let res = api_delete::<serde_json::Value>(&url).await;
                                                        let _ = deleting.try_set(false);
                                                        match res {
                                                            Ok(_) => {
                                                                app.show_toast("ok", "Playlist deleted.");
                                                                app.navigate("/music/library/playlists");
                                                            }
                                                            Err(e) => app.show_toast("bad", &e.message),
                                                        }
                                                    });
                                                }
                                            >
                                                {move || if deleting.get() { "Deleting…" } else { "Delete Playlist" }}
                                            </button>
                                            <button
                                                type="button"
                                                class="af-v2-btn af-v2-btn--sm"
                                                on:click=move |_| delete_confirm_open.set(false)
                                            >
                                                "Cancel"
                                            </button>
                                        </Callout>
                                        </div>
                                    </Show>

                                    // Add Songs by Search panel (Library + Catalogue)
                                    <Show when=move || add_panel_open.get()>
                                        <section
                                            node_ref=add_panel_ref
                                            class="mu-pl-add-panel"
                                            aria-label="Add songs to playlist"
                                        >
                                            <div class="mu-pl-add-head">
                                                <div class="af-v2-seg" role="tablist" aria-label="Search source">
                                                    <button
                                                        type="button"
                                                        class=move || {
                                                            if add_source_tab.get() == "library" {
                                                                "af-v2-seg-btn af-v2-seg-btn--active"
                                                            } else {
                                                                "af-v2-seg-btn"
                                                            }
                                                        }
                                                        role="tab"
                                                        aria-selected=move || (add_source_tab.get() == "library").to_string()
                                                        aria-pressed=move || (add_source_tab.get() == "library").to_string()
                                                        on:click=move |_| add_source_tab.set("library")
                                                    >
                                                        "Your Library"
                                                    </button>
                                                    <button
                                                        type="button"
                                                        class=move || {
                                                            if add_source_tab.get() == "catalogue" {
                                                                "af-v2-seg-btn af-v2-seg-btn--active"
                                                            } else {
                                                                "af-v2-seg-btn"
                                                            }
                                                        }
                                                        role="tab"
                                                        aria-selected=move || (add_source_tab.get() == "catalogue").to_string()
                                                        aria-pressed=move || (add_source_tab.get() == "catalogue").to_string()
                                                        on:click=move |_| add_source_tab.set("catalogue")
                                                    >
                                                        "YouTube Music"
                                                    </button>
                                                </div>
                                                <input
                                                    type="search"
                                                    class="af-v2-input mu-pl-add-input"
                                                    placeholder="Search songs by title, artist, or album…"
                                                    aria-label="Search songs to add"
                                                    prop:value=move || add_search_q.get()
                                                    on:input=move |ev| add_search_q.set(event_target_value(&ev))
                                                />
                                                <button
                                                    type="button"
                                                    class="af-v2-icon-btn"
                                                    data-variant="ghost"
                                                    aria-label="Close Add Songs"
                                                    on:click=move |_| add_panel_open.set(false)
                                                >
                                                    <Icon name=IconName::X class="af-icon--sm" />
                                                </button>
                                            </div>

                                            <div class="mu-pl-add-results">
                                                {move || {
                                                    if add_searching.get() {
                                                        return view! { <p class="mu-subtitle">"Searching…"</p> }.into_any();
                                                    }
                                                    if let Some(err) = add_search_err.get() {
                                                        return view! { <p class="mu-subtitle" role="alert">{err}</p> }.into_any();
                                                    }
                                                    let list = add_search_results.get();
                                                    if list.is_empty() {
                                                        return view! {
                                                            <p class="mu-subtitle">
                                                                {if add_source_tab.get() == "catalogue" && add_search_q.with(|s| s.trim().is_empty()) {
                                                                    "Type a song or artist name to search YouTube Music."
                                                                } else {
                                                                    "No matching songs found."
                                                                }}
                                                            </p>
                                                        }.into_any();
                                                    }
                                                    let counts = existing_ref_counts.get_value();
                                                    view! {
                                                        <div class="mu-pl-add-list">
                                                            {list.into_iter().take(15).map(|trk| {
                                                                let existing_cnt = counts.get(&trk.track_ref).copied().unwrap_or(0);
                                                                let trk_add = trk.clone();
                                                                let tref_cmp = trk.track_ref.clone();
                                                                let dur_s = trk.duration_ms.map(format_duration_ms).unwrap_or_default();
                                                                let in_list = match existing_cnt {
                                                                    0 => String::new(),
                                                                    1 => "Already in this playlist".to_string(),
                                                                    n => format!("Already in this playlist {n} times"),
                                                                };
                                                                let artist_sub = [trk.artist_display(), dur_s, in_list]
                                                                    .into_iter()
                                                                    .filter(|part| !part.is_empty())
                                                                    .collect::<Vec<_>>()
                                                                    .join(" · ");
                                                                view! {
                                                                    <div class="mu-pl-add-row">
                                                                        <MusicArtwork art=trk.art.clone() alt=trk.title.clone() size=40 thumb=true />
                                                                        <div class="mu-pl-add-copy">
                                                                            <span class="mu-replace-title-line">
                                                                                <span class="mu-track-title">{trk.title.clone()}</span>
                                                                                {trk.explicit.then(|| view! { <ExplicitBadge /> })}
                                                                            </span>
                                                                            <span class="mu-card-sub">
                                                                                {artist_sub}
                                                                            </span>
                                                                        </div>
                                                                        <button
                                                                            type="button"
                                                                            class="af-v2-btn"
                                                                            disabled=move || adding_track_ref.with(|cur| cur.as_deref() == Some(tref_cmp.as_str()))
                                                                            on:click=move |_| add_track_to_this_playlist(trk_add.clone())
                                                                        >
                                                                            <Icon name=IconName::Plus class="af-icon--sm" />
                                                                            <span>{if existing_cnt > 0 { "Add Again" } else { "Add" }}</span>
                                                                        </button>
                                                                    </div>
                                                                }
                                                            }).collect_view()}
                                                        </div>
                                                    }.into_any()
                                                }}
                                            </div>
                                        </section>
                                    </Show>

                                    // Playlist Toolbar (Filter, Sort, Save Order, Duplicate handling, Collaborator filter)
                                    {(!page.items.is_empty()).then(|| {
                                        let extra_ids_rm = extra_dup_ids.clone();
                                        view! {
                                            <div
                                                class="mu-pl-mobile-bar"
                                                data-open=move || {
                                                    (filters_open.get()
                                                        || edit_mode.get()
                                                        || active_filter_count.get() > 0)
                                                        .to_string()
                                                }
                                            >
                                                <Show when=move || {
                                                    filters_open.get() || active_filter_count.get() > 0
                                                }>
                                                    <LibraryFiltersToggle
                                                        open=filters_open
                                                        active_count=active_filter_count
                                                        panel_id="mu-pl-filters"
                                                    />
                                                </Show>
                                                {can_edit_rows.then(|| view! {
                                                    <button
                                                        type="button"
                                                        class="af-v2-btn mu-pl-edit-toggle"
                                                        data-tone=move || edit_mode.get().then_some("accent")
                                                        aria-pressed=move || edit_mode.get().to_string()
                                                        on:click=move |_| edit_mode.update(|v| *v = !*v)
                                                    >
                                                        {move || if edit_mode.get() {
                                                            view! {
                                                                <Icon name=IconName::Check class="af-icon--sm" />
                                                                <span>"Done"</span>
                                                            }.into_any()
                                                        } else {
                                                            view! {
                                                                <Icon name=IconName::Pencil class="af-icon--sm" />
                                                                <span>"Edit"</span>
                                                            }.into_any()
                                                        }}
                                                    </button>
                                                })}
                                            </div>
                                            <div
                                                id="mu-pl-filters"
                                                class=move || {
                                                    if filters_open.get() {
                                                        "mu-pl-toolbar mu-pl-toolbar--open"
                                                    } else {
                                                        "mu-pl-toolbar"
                                                    }
                                                }
                                            >
                                                <div class="mu-pl-toolbar-left">
                                                    <LibraryFilterField placeholder="Filter songs" label="Filter songs in playlist" value=filter_q />

                                                    {(pl.collaborative && !adders.is_empty()).then(|| view! {
                                                        <select
                                                            class="af-v2-select mu-lib-compact-select"
                                                            aria-label="Filter by collaborator"
                                                            prop:value=move || filter_adder.get()
                                                            on:change=move |ev| filter_adder.set(event_target_value(&ev))
                                                        >
                                                            <option value="">"All contributors"</option>
                                                            {adders.into_iter().map(|(uid, lbl)| view! {
                                                                <option value=uid>{format!("Added by {lbl}")}</option>
                                                            }).collect_view()}
                                                        </select>
                                                    })}

                                                    {only_dups.then(|| view! {
                                                        <div class="mu-pl-dup-controls">
                                                            <button
                                                                type="button"
                                                                class="af-v2-btn"
                                                                data-tone="accent"
                                                                aria-label="Show all songs again"
                                                                on:click=move |_| dups_only.set(false)
                                                            >
                                                                <span>"Duplicates"</span>
                                                                <Icon name=IconName::X class="af-icon--sm" />
                                                            </button>
                                                            {can_reorder.then(|| {
                                                                let to_drop = extra_ids_rm.clone();
                                                                let pid_d = pid_dedup.clone();
                                                                view! {
                                                                    <button
                                                                        type="button"
                                                                        class="af-v2-btn"
                                                                        on:click=move |_| {
                                                                            let ids = to_drop.clone();
                                                                            let pid_r = pid_d.clone();
                                                                            start_local_mutation();
                                                                            spawn_local(async move {
                                                                                let url = format!(
                                                                                    "/api/hub/music/playlists/{}/items/remove",
                                                                                    encode_uri_component(&pid_r),
                                                                                );
                                                                                let mut removed = 0usize;
                                                                                let mut removed_ids = HashSet::new();
                                                                                let mut last_rev: Option<i64> = None;
                                                                                let mut first_err: Option<String> = None;
                                                                                for chunk in ids.chunks(PLAYLIST_REMOVE_BATCH_MAX) {
                                                                                    let req = BulkRemovePlaylistItemsRequest {
                                                                                        item_ids: chunk.to_vec(),
                                                                                    };
                                                                                    match api_post::<
                                                                                        BulkRemovePlaylistItemsRequest,
                                                                                        BulkRemovePlaylistItemsResponse,
                                                                                    >(&url, &req)
                                                                                    .await
                                                                                    {
                                                                                        Ok(resp) => {
                                                                                            removed += resp.removed;
                                                                                            last_rev = Some(resp.revision);
                                                                                            for id in chunk {
                                                                                                removed_ids.insert(id.clone());
                                                                                            }
                                                                                            let _ = pl_rev_gate.try_update_value(|g| {
                                                                                                g.record_partial_revision(Some(resp.revision));
                                                                                            });
                                                                                        }
                                                                                        Err(e) => {
                                                                                            first_err = Some(e.message);
                                                                                            break;
                                                                                        }
                                                                                    }
                                                                                }
                                                                                if !removed_ids.is_empty() {
                                                                                    let _ = dups_only.try_set(false);
                                                                                    let _ = page_data.try_update(|slot| {
                                                                                        if let Some(Ok(p)) = slot {
                                                                                            p.items.retain(|it| !removed_ids.contains(&it.item_id));
                                                                                            p.playlist.track_count = p
                                                                                                .playlist
                                                                                                .track_count
                                                                                                .saturating_sub(removed as u32);
                                                                                            if let Some(r) = last_rev {
                                                                                                p.playlist.revision = r;
                                                                                            }
                                                                                        }
                                                                                    });
                                                                                }
                                                                                let needs_refresh = pl_rev_gate
                                                                                    .try_update_value(|g| g.finish_local_partial_mutation(None))
                                                                                    .unwrap_or(false);
                                                                                if removed > 0 {
                                                                                    let _ = chrome_reload.try_update(|v| *v += 1);
                                                                                    fetch_playlist_quietly();
                                                                                    if let Some(err) = first_err {
                                                                                        app.show_toast(
                                                                                            "warn",
                                                                                            format!(
                                                                                                "Removed {removed} duplicate {} before an error occurred: {err}",
                                                                                                if removed == 1 { "entry" } else { "entries" }
                                                                                            ),
                                                                                        );
                                                                                    } else {
                                                                                        app.show_toast(
                                                                                            "ok",
                                                                                            format!(
                                                                                                "Removed {removed} duplicate {}.",
                                                                                                if removed == 1 { "entry" } else { "entries" }
                                                                                            ),
                                                                                        );
                                                                                    }
                                                                                } else {
                                                                                    if needs_refresh {
                                                                                        schedule_playlist_coalesced_refresh();
                                                                                    }
                                                                                    if let Some(err) = first_err {
                                                                                        app.show_toast("bad", &err);
                                                                                    } else {
                                                                                        fetch_playlist_quietly();
                                                                                    }
                                                                                }
                                                                            });
                                                                        }
                                                                    >
                                                                        "Remove Duplicates"
                                                                    </button>
                                                                }
                                                            })}
                                                        </div>
                                                    })}
                                                </div>

                                                <div class="mu-pl-toolbar-right">
                                                    <select
                                                        class="af-v2-select mu-lib-compact-select"
                                                        aria-label="Sort playlist"
                                                        prop:value=move || sort_field.get().as_str()
                                                        on:change=move |ev| {
                                                            let next = PlaylistSortField::parse(&event_target_value(&ev));
                                                            sort_field.set(next);
                                                            if matches!(next, PlaylistSortField::Added | PlaylistSortField::Rating | PlaylistSortField::Plays) {
                                                                sort_dir.set(SortDir::Desc);
                                                            } else {
                                                                sort_dir.set(SortDir::Asc);
                                                            }
                                                        }
                                                    >
                                                        <option value="custom">"Playlist Order"</option>
                                                        <option value="title">"Title"</option>
                                                        <option value="artist">"Artist"</option>
                                                        <option value="album">"Album"</option>
                                                        <option value="added">"Date Added"</option>
                                                        <option value="duration">"Duration"</option>
                                                        <option value="rating">"Rating"</option>
                                                        <option value="plays">"Plays"</option>
                                                    </select>

                                                    <button
                                                        type="button"
                                                        class="af-v2-icon-btn"
                                                        class=("mu-hidden", move || sort_field.get() == PlaylistSortField::Custom)
                                                        aria-label=move || {
                                                            if sort_dir.get() == SortDir::Asc {
                                                                "Ascending order (switch to descending)"
                                                            } else {
                                                                "Descending order (switch to ascending)"
                                                            }
                                                        }
                                                        on:click=move |_| {
                                                            sort_dir.update(|d| {
                                                                *d = if *d == SortDir::Asc {
                                                                    SortDir::Desc
                                                                } else {
                                                                    SortDir::Asc
                                                                };
                                                            });
                                                        }
                                                    >
                                                        {move || if sort_dir.get() == SortDir::Asc {
                                                            view! { <Icon name=IconName::ArrowUp class="af-icon--sm" /> }.into_any()
                                                        } else {
                                                            view! { <Icon name=IconName::ArrowDown class="af-icon--sm" /> }.into_any()
                                                        }}
                                                    </button>

                                                    {(can_reorder && (cur_sort != PlaylistSortField::Custom || cur_dir != SortDir::Asc)).then(|| view! {
                                                        <button
                                                            type="button"
                                                            class="af-v2-btn-primary"
                                                            disabled=move || reordering.get()
                                                            on:click=move |_| {
                                                                commit_reorder(
                                                                    ReorderIntent::CommitSort {
                                                                        field: sort_field.get_untracked(),
                                                                        dir: sort_dir.get_untracked(),
                                                                    },
                                                                    Some("Saved sorted playlist order.".to_string()),
                                                                    None,
                                                                );
                                                            }
                                                        >
                                                            <span>{move || if reordering.get() { "Saving…" } else { "Save Order" }}</span>
                                                        </button>
                                                    })}

                                                    {can_edit_rows.then(|| view! {
                                                        <button
                                                            type="button"
                                                            class="af-v2-btn mu-desktop-only mu-pl-edit-toggle"
                                                            data-tone=move || edit_mode.get().then_some("accent")
                                                            aria-pressed=move || edit_mode.get().to_string()
                                                            on:click=move |_| edit_mode.update(|v| *v = !*v)
                                                        >
                                                            {move || if edit_mode.get() {
                                                                view! {
                                                                    <Icon name=IconName::Check class="af-icon--sm" />
                                                                    <span>"Done"</span>
                                                                }.into_any()
                                                            } else {
                                                                view! {
                                                                    <Icon name=IconName::Pencil class="af-icon--sm" />
                                                                    <span>"Edit"</span>
                                                                }.into_any()
                                                            }}
                                                        </button>
                                                    })}
                                                </div>
                                            </div>
                                        }
                                    })}

                                    // Reorder hint (Edit mode only)
                                    {(in_native_drag_mode && page.items.len() > 1).then(|| view! {
                                        <Show when=move || edit_mode.get()>
                                            <p class="mu-pl-reorder-hint">
                                                "Drag a song by its handle, or press Alt+Up and Alt+Down on it, to move it."
                                            </p>
                                        </Show>
                                    })}

                                    // Track list
                                    {if visible_items.is_empty() {
                                        let (empty_t, empty_h) = if page.items.is_empty() {
                                            if is_favorites {
                                                ("No favorites yet", "Songs you mark with the heart are kept here.")
                                            } else if is_smart {
                                                ("No songs fit the rules", "Songs from your library that fit the rules show here.")
                                            } else {
                                                ("This playlist is empty", "Add songs from your library or from YouTube Music.")
                                            }
                                        } else {
                                            ("No songs found", "None of the songs in this playlist match the filters.")
                                        };
                                        let filtered_out = !page.items.is_empty();
                                        view! {
                                            <MusicEmptyState icon=IconName::ListMusic title=empty_t hint=empty_h>
                                                {(page.items.is_empty() && can_add_songs).then(|| view! {
                                                    <button
                                                        type="button"
                                                        class="af-v2-btn-primary"
                                                        on:click=move |_| add_panel_open.set(true)
                                                    >
                                                        <Icon name=IconName::Plus class="af-icon--sm" />
                                                        <span>"Add Songs"</span>
                                                    </button>
                                                })}
                                                {filtered_out.then(|| view! {
                                                    <button
                                                        type="button"
                                                        class="af-v2-btn"
                                                        on:click=move |_| {
                                                            filter_q.set(String::new());
                                                            filter_adder.set(String::new());
                                                            dups_only.set(false);
                                                        }
                                                    >
                                                        "Clear Filters"
                                                    </button>
                                                })}
                                            </MusicEmptyState>
                                        }.into_any()
                                    } else {
                                        let total_vis = visible_items.len();
                                        // Videos have no album; a column for a few names looks like a mistake.
                                        let with_album = visible_items
                                            .iter()
                                            .filter(|i| i.track.album.is_some())
                                            .count();
                                        let list_class = if with_album * 2 >= total_vis {
                                            "mu-track-list mu-pl-list"
                                        } else {
                                            "mu-track-list mu-pl-list mu-pl-list--no-album"
                                        };
                                        let src_list = format!("playlist:{pid}");
                                        // Shared by all rows: a copy per row takes hundreds of megabytes.
                                        let queue_all = StoredValue::new(visible_tracks);
                                        let copies = StoredValue::new(copy_places(&visible_items));
                                        view! {
                                            <div
                                                node_ref=list_ref
                                                class=list_class
                                                class=("mu-pl-list--editing", move || edit_mode.get())
                                                role="list"
                                                aria-label="Playlist tracks"
                                            >
                                                {visible_items.into_iter().enumerate().map(|(idx, item)| {
                                                    let iid = item.item_id.clone();
                                                    let iid_drag = iid.clone();
                                                    let iid_cls = iid.clone();
                                                    let iid_kb = iid.clone();
                                                    let iid_up = iid.clone();
                                                    let iid_dn = iid.clone();
                                                    let trk = item.track.clone();
                                                    let is_dup = dup_item_ids.contains(&iid);
                                                    let unavailable = trk.state.unavailable;
                                                    let title_str = trk.title.clone();
                                                    let title_kb = title_str.clone();
                                                    let title_up = title_str.clone();
                                                    let title_dn = title_str.clone();
                                                    let dur_str = trk.duration_ms.map(format_duration_ms).unwrap_or_default();
                                                    let fav_sig = RwSignal::new(trk.state.favorite);
                                                    let trk_ref = trk.track_ref.clone();
                                                    let trk_ref_play = trk_ref.clone();
                                                    let trk_for_fav = trk.clone();
                                                    let trk_for_rep = StoredValue::new(trk.clone());
                                                    let trk_for_menu = trk.clone();
                                                    let item_for_rm = item.clone();
                                                    let src_row = StoredValue::new(src_list.clone());
                                                    let paused_here = StoredValue::new(false);
                                                    let mk = format!("pl:{pid}:{iid}");

                                                    let (copy, copies) = copies.with_value(|c| c[idx]);
                                                    let is_current = Memo::new(move |_| {
                                                        music.is_some_and(|m| {
                                                            m.queue.with(|q| {
                                                                let Some(cur) = q.current.map(|c| c as usize) else {
                                                                    return false;
                                                                };
                                                                let same = |e: &MusicQueueEntry| {
                                                                    e.track.track_ref == trk_ref_play
                                                                };
                                                                if !q.items.get(cur).is_some_and(same) {
                                                                    return false;
                                                                }
                                                                // Only the copy that plays is marked.
                                                                copies == 1
                                                                    || q.items[..cur]
                                                                        .iter()
                                                                        .filter(|e| same(e))
                                                                        .count()
                                                                        % copies
                                                                        == copy
                                                            })
                                                        })
                                                    });
                                                    let is_playing_here = Memo::new(move |_| {
                                                        is_current.get() && music.is_some_and(|m| m.playing.get())
                                                    });

                                                    let play_row = move || {
                                                        if unavailable {
                                                            replace_track.set(Some(trk_for_rep.get_value()));
                                                            return;
                                                        }
                                                        if let Some(m) = music {
                                                            let playing = m.is_effectively_playing();
                                                            let same_list = m.queue.with_untracked(|q| {
                                                                q.current
                                                                    .and_then(|c| q.items.get(c as usize))
                                                                    .is_some_and(|e| e.source == src_row.get_value())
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
                                                                m.play_now(queue_all.get_value(), idx, src_row.get_value());
                                                            }
                                                        }
                                                    };

                                                    let orig_idx = page
                                                        .items
                                                        .iter()
                                                        .position(|x| x.item_id == iid)
                                                        .unwrap_or(idx);

                                                    view! {
                                                        <div
                                                            class=move || {
                                                                let mut c = String::from("mu-pl-row");
                                                                if is_current.get() {
                                                                    c.push_str(" mu-track-row--active");
                                                                }
                                                                if unavailable {
                                                                    c.push_str(" mu-track-row--unavailable");
                                                                }
                                                                if drag_item_id.with(|d| d.as_deref() == Some(iid_cls.as_str())) {
                                                                    c.push_str(" mu-pl-row--dragging");
                                                                } else if drag_over_idx.get() == Some(idx)
                                                                    && drag_item_id.with(Option::is_some)
                                                                {
                                                                    c.push_str(" mu-pl-row--drop-target");
                                                                }
                                                                c
                                                            }
                                                            data-pl-item-id=iid.clone()
                                                            role="listitem"
                                                            tabindex="0"
                                                            on:keydown=move |ev| {
                                                                if in_native_drag_mode && ev.alt_key() {
                                                                    if ev.key() == "ArrowUp" && idx > 0 {
                                                                        ev.prevent_default();
                                                                        commit_reorder(
                                                                            ReorderIntent::MoveItem {
                                                                                item_id: iid_kb.clone(),
                                                                                target_index: idx - 1,
                                                                            },
                                                                            Some(format!("Moved {title_kb} to position {}.", idx)),
                                                                            Some(iid_kb.clone()),
                                                                        );
                                                                    } else if ev.key() == "ArrowDown" && idx + 1 < total_vis {
                                                                        ev.prevent_default();
                                                                        commit_reorder(
                                                                            ReorderIntent::MoveItem {
                                                                                item_id: iid_kb.clone(),
                                                                                target_index: idx + 1,
                                                                            },
                                                                            Some(format!("Moved {title_kb} to position {}.", idx + 2)),
                                                                            Some(iid_kb.clone()),
                                                                        );
                                                                    }
                                                                }
                                                            }
                                                        >
                                                            {in_native_drag_mode.then(|| view! {
                                                                <button
                                                                    type="button"
                                                                    class="mu-pl-drag-handle"
                                                                    aria-label=format!("Drag to reorder {}", title_str)
                                                                    on:pointerdown=move |ev| {
                                                                        ev.prevent_default();
                                                                        drag_item_id.set(Some(iid_drag.clone()));
                                                                        drag_from_idx.set(Some(idx));
                                                                        drag_over_idx.set(Some(idx));
                                                                    }
                                                                >
                                                                    <Icon name=IconName::GripVertical class="af-icon--sm" />
                                                                </button>
                                                            })}

                                                            <button
                                                                type="button"
                                                                class="mu-track-play"
                                                                aria-label=move || {
                                                                    if is_playing_here.get() {
                                                                        format!("Pause {title_str}")
                                                                    } else {
                                                                        format!("Play {title_str}")
                                                                    }
                                                                }
                                                                on:click=move |_| play_row()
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

                                                            <div class="mu-track-main mu-pl-track-main">
                                                                <div class="mu-track-title-line">
                                                                    <button
                                                                        type="button"
                                                                        class="mu-track-title-btn"
                                                                        on:click=move |_| play_row()
                                                                    >
                                                                        <span class="mu-track-title">{trk.title.clone()}</span>
                                                                    </button>
                                                                    {trk.explicit.then(|| view! { <ExplicitBadge /> })}
                                                                </div>
                                                                <div class="mu-track-artists">
                                                                    <span class="mu-artist-line">
                                                                        <span class="mu-track-artist-plain">{trk.artist_display()}</span>
                                                                    </span>
                                                                    {is_dup.then(|| view! { <span class="mu-pl-dup-mark">"Duplicate"</span> })}
                                                                    {unavailable.then(|| {
                                                                        let tr_rep = trk.clone();
                                                                        view! {
                                                                            <span class="mu-track-unavailable">"Unavailable"</span>
                                                                            <button
                                                                                type="button"
                                                                                class="mu-inline-link mu-replace-link"
                                                                                on:click=move |ev| {
                                                                                    ev.stop_propagation();
                                                                                    replace_track.set(Some(tr_rep.clone()));
                                                                                }
                                                                            >
                                                                                "Find replacement"
                                                                            </button>
                                                                        }
                                                                    })}
                                                                </div>
                                                            </div>

                                                            <div class="mu-track-album">
                                                                <span class="mu-track-album-text">
                                                                    {trk.album.as_ref().map(|alb| alb.name.clone()).unwrap_or_default()}
                                                                </span>
                                                            </div>

                                                            // Who added it, in a column of its own so rows line up
                                                            {(pl.collaborative).then(|| {
                                                                match item.added_by.clone() {
                                                                    Some(user) => {
                                                                        let uname = if !user.display_name.trim().is_empty() {
                                                                            user.display_name.clone()
                                                                        } else {
                                                                            user.username.clone()
                                                                        };
                                                                        let adder_title = format!("Added by {uname}");
                                                                        view! {
                                                                            <div class="mu-pl-added-by" title=adder_title>
                                                                                <Avatar user=user size="sm" />
                                                                                <span class="mu-pl-adder-name">{uname}</span>
                                                                            </div>
                                                                        }.into_any()
                                                                    }
                                                                    None => view! {
                                                                        <div class="mu-pl-added-by mu-pl-added-by--empty" aria-hidden="true"></div>
                                                                    }.into_any(),
                                                                }
                                                            })}

                                                            <div class="mu-track-actions">
                                                                {in_native_drag_mode.then(|| view! {
                                                                    <span class="mu-pl-kb-arrows">
                                                                        <button
                                                                            type="button"
                                                                            class="af-v2-icon-btn af-v2-icon-btn--sm"
                                                                            data-variant="ghost"
                                                                            aria-label=format!("Move {title_up} up")
                                                                            disabled=move || idx == 0 || reordering.get()
                                                                            on:click=move |_| {
                                                                                commit_reorder(
                                                                                    ReorderIntent::MoveItem {
                                                                                        item_id: iid_up.clone(),
                                                                                        target_index: idx.saturating_sub(1),
                                                                                    },
                                                                                    Some(format!("Moved {title_up} up.")),
                                                                                    Some(iid_up.clone()),
                                                                                );
                                                                            }
                                                                        >
                                                                            <Icon name=IconName::ArrowUp class="af-icon--sm" />
                                                                        </button>
                                                                        <button
                                                                            type="button"
                                                                            class="af-v2-icon-btn af-v2-icon-btn--sm"
                                                                            data-variant="ghost"
                                                                            aria-label=format!("Move {title_dn} down")
                                                                            disabled=move || { idx + 1 >= total_vis || reordering.get() }
                                                                            on:click=move |_| {
                                                                                commit_reorder(
                                                                                    ReorderIntent::MoveItem {
                                                                                        item_id: iid_dn.clone(),
                                                                                        target_index: idx + 1,
                                                                                    },
                                                                                    Some(format!("Moved {title_dn} down.")),
                                                                                    Some(iid_dn.clone()),
                                                                                );
                                                                            }
                                                                        >
                                                                            <Icon name=IconName::ArrowDown class="af-icon--sm" />
                                                                        </button>
                                                                    </span>
                                                                })}

                                                                <FavoriteButton
                                                                    favorite=Signal::derive(move || fav_sig.get())
                                                                    label=trk.title.clone()
                                                                    compact=true
                                                                    on_toggle=Callback::new(move |next_fav| {
                                                                        let url = format!(
                                                                            "/api/hub/music/tracks/{}/favorite",
                                                                            encode_uri_component(&trk_for_fav.track_ref)
                                                                        );
                                                                        spawn_local(async move {
                                                                            match crate::api::api_put::<mchub_models::MusicTrackFavoriteRequest, serde_json::Value>(
                                                                                &url,
                                                                                &mchub_models::MusicTrackFavoriteRequest { favorite: next_fav },
                                                                            ).await {
                                                                                Ok(_) => {
                                                                                    let _ = fav_sig.try_set(next_fav);
                                                                                    if is_favorites && !next_fav {
                                                                                        let _ = reload.try_update(|v| *v += 1);
                                                                                    }
                                                                                }
                                                                                Err(e) => app.show_toast("bad", &e.message),
                                                                            }
                                                                        });
                                                                    })
                                                                />

                                                                <span class="mu-track-duration">{dur_str}</span>

                                                                {(!is_favorites && can_add_songs).then(|| {
                                                                    let it_rm = item_for_rm.clone();
                                                                    view! {
                                                                        <button
                                                                            type="button"
                                                                            class="af-v2-icon-btn mu-pl-remove-btn"
                                                                            data-variant="ghost"
                                                                            aria-label=format!("Remove {} from playlist", it_rm.track.title)
                                                                            on:click=move |ev| {
                                                                                ev.stop_propagation();
                                                                                remove_item_with_undo(it_rm.clone(), orig_idx);
                                                                            }
                                                                        >
                                                                            <Icon name=IconName::Trash2 class="af-icon--sm" />
                                                                        </button>
                                                                    }
                                                                })}

                                                                <TrackMenu
                                                                    track=trk_for_menu
                                                                    menu_key=mk
                                                                    on_get_info=Callback::new(move |t| get_info_tracks.set(vec![t]))
                                                                    on_replace=Callback::new(move |t| replace_track.set(Some(t)))
                                                                    on_state_change=Callback::new(move |_| reload.update(|v| *v += 1))
                                                                />
                                                            </div>
                                                        </div>
                                                    }
                                                }).collect_view()}
                                            </div>
                                        }.into_any()
                                    }}

                                    {page.next_cursor.is_some().then(|| view! {
                                        <div class="mu-load-more-wrap">
                                            <button
                                                type="button"
                                                class="af-v2-btn"
                                                disabled=move || loading_more.get()
                                                on:click=load_more_items
                                            >
                                                {move || if loading_more.get() { "Loading more songs…" } else { "Load More Songs" }}
                                            </button>
                                        </div>
                                    })}
                                </>
                            }.into_any()
                        }
                    }}
                </section>
            </div>

            // Modals (mounted outside `page_data` reactive block so live refreshes never wipe typed form state)
            {is_local_route.then(|| view! {
                <EditPlaylistDetailsModal
                    open=edit_details_open
                    playlist=Signal::derive(move || {
                        page_data.with(|opt| {
                            opt.as_ref()
                                .and_then(|res| res.as_ref().ok())
                                .map(|p| p.playlist.clone())
                        })
                    })
                    folders=Signal::derive(move || folders.get())
                    on_saved=Callback::new(move |_| {
                        reload.update(|v| *v += 1);
                        chrome_reload.update(|v| *v += 1);
                    })
                />
            })}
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
                playlists=Signal::derive(move || all_playlists.get())
                on_saved=Callback::new(move |pl: MusicPlaylistSummary| {
                    chrome_reload.update(|v| *v += 1);
                    if pl.id == pl_id.get_value() {
                        reload.update(|v| *v += 1);
                    } else {
                        app.navigate(&format!("/music/playlist/{}", encode_uri_component(&pl.id)));
                    }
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
                playlists=Signal::derive(move || all_playlists.get())
                on_deleted=Callback::new(move |_| chrome_reload.update(|v| *v += 1))
            />
            <GetInfoModal
                tracks=get_info_tracks
                on_saved=Callback::new(move |_| reload.update(|v| *v += 1))
                on_request_replace=Callback::new(move |t| replace_track.set(Some(t)))
            />
            <FindReplacementModal
                track=replace_track
                on_replaced=Callback::new(move |_| reload.update(|v| *v += 1))
            />
            {is_local_route.then(|| view! {
                <PlaylistMembersDialog
                    playlist_id=Signal::derive(move || pl_id.get_value())
                    playlist_title=Signal::derive(move || {
                        page_data.with(|opt| {
                            opt.as_ref()
                                .and_then(|res| res.as_ref().ok())
                                .map(|p| p.playlist.title.clone())
                                .unwrap_or_else(|| "Playlist".to_string())
                        })
                    })
                    open=members_open
                    on_changed=Callback::new(move |()| {
                        reload.update(|v| *v += 1);
                        chrome_reload.update(|v| *v += 1);
                    })
                />
            })}
        </div>
    }
}

#[component]
fn EditPlaylistDetailsModal(
    open: RwSignal<bool>,
    playlist: Signal<Option<MusicPlaylistSummary>>,
    folders: Signal<Vec<MusicPlaylistFolder>>,
    on_saved: Callback<MusicPlaylistSummary>,
) -> impl IntoView {
    let app = crate::app();
    let dialog_ref = NodeRef::<leptos::html::Div>::new();
    let backdrop_pressed = StoredValue::new(false);
    let snapshot = RwSignal::new(None::<MusicPlaylistSummary>);

    let title = RwSignal::new(String::new());
    let description = RwSignal::new(String::new());
    let folder_id = RwSignal::new(String::new());
    let collaborative = RwSignal::new(false);
    let saving = RwSignal::new(false);
    let err_msg = RwSignal::new(None::<String>);

    // Seed form fields ONLY when the modal opens (rising edge), never on background refreshes.
    Effect::new(move |prev: Option<bool>| {
        let is_open = open.get();
        if is_open && prev != Some(true) {
            if let Some(p) = playlist.get_untracked() {
                title.set(p.title.clone());
                description.set(p.description.clone());
                folder_id.set(p.folder_id.clone().unwrap_or_default());
                collaborative.set(p.collaborative);
                snapshot.set(Some(p));
                err_msg.set(None);
            }
        }
        is_open
    });

    let close = move || {
        if !saving.get_untracked() {
            open.set(false);
        }
    };

    let esc_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() == "Escape" && open.try_get_untracked().unwrap_or(false) {
            close();
        }
    });
    on_cleanup(move || esc_handle.remove());

    let submit = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        if saving.get_untracked() {
            return;
        }
        let clean_title = title.get_untracked().trim().to_string();
        if clean_title.is_empty() {
            err_msg.set(Some("Playlist title cannot be empty.".to_string()));
            return;
        }
        let Some(p) = snapshot.get_untracked() else {
            return;
        };
        let fld = {
            let f = folder_id.get_untracked().trim().to_string();
            (!f.is_empty()).then_some(f)
        };
        let now_collab = collaborative.get_untracked();
        let turned_off_collab = p.kind == MusicPlaylistKind::User && p.collaborative && !now_collab;
        let collab_opt = (p.kind == MusicPlaylistKind::User).then_some(now_collab);
        let desc = description.get_untracked().trim().to_string();
        let pid = p.id;
        saving.set(true);
        err_msg.set(None);
        spawn_local(async move {
            let url = format!("/api/hub/music/playlists/{}", encode_uri_component(&pid));
            match api_patch::<MusicUpdatePlaylistRequest, MusicPlaylistSummary>(
                &url,
                &MusicUpdatePlaylistRequest {
                    title: Some(clean_title),
                    description: Some(desc),
                    folder_id: Some(fld),
                    collaborative: collab_opt,
                    rules: None,
                },
            )
            .await
            {
                Ok(saved) => {
                    let _ = saving.try_set(false);
                    app.show_toast(
                        "ok",
                        if turned_off_collab {
                            "Playlist details saved. Only you can open it now."
                        } else {
                            "Playlist details saved."
                        },
                    );
                    let _ = on_saved.try_run(saved);
                    let _ = open.try_set(false);
                }
                Err(e) => {
                    let _ = saving.try_set(false);
                    let _ = err_msg.try_set(Some(e.message));
                }
            }
        });
    };

    let is_user_pl = Memo::new(move |_| {
        snapshot.with(|p| {
            p.as_ref()
                .is_some_and(|x| x.kind == MusicPlaylistKind::User)
        })
    });

    view! {
        <Show when=move || open.get()>
            <div
                class="mh-backdrop"
                on:pointerdown=move |ev| {
                    backdrop_pressed.set_value(ev.target() == ev.current_target());
                }
                on:click=move |ev| {
                    if backdrop_pressed.get_value() && ev.target() == ev.current_target() {
                        close();
                    }
                    backdrop_pressed.set_value(false);
                }
            >
                <div
                    node_ref=dialog_ref
                    class="mh-modal mu-dlg"
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby="mu-edit-pl-title"
                    on:keydown=move |ev| {
                        if let Some(el) = dialog_ref.get_untracked() {
                            trap_tab_in_element(&ev, el.as_ref());
                        }
                    }
                >
                    <div class="mh-dialog-head">
                        <div class="mh-dialog-head-copy">
                            <h2 id="mu-edit-pl-title" class="mh-dialog-title">"Edit Playlist Details"</h2>
                        </div>
                        <button
                            type="button"
                            class="af-v2-icon-btn"
                            data-variant="ghost"
                            aria-label="Close edit playlist details"
                            on:click=move |_| close()
                        >
                            <Icon name=IconName::X class="af-icon--sm" />
                        </button>
                    </div>
                    <form on:submit=submit>
                        <div class="mh-dialog-body">
                            {move || err_msg.get().map(|e| view! {
                                <Callout tone="bad" title="Could not update playlist" body=e />
                            })}
                            <label class="af-v2-field">
                                <span class="mu-field-label"><span>"Title"</span></span>
                                <input
                                    type="text"
                                    class="af-v2-input"
                                    maxlength="200"
                                    required=true
                                    prop:value=move || title.get()
                                    on:input=move |ev| title.set(event_target_value(&ev))
                                />
                            </label>
                            <label class="af-v2-field">
                                <span class="mu-field-label"><span>"Description"</span></span>
                                <textarea
                                    class="af-v2-input mu-textarea"
                                    rows="3"
                                    maxlength="2000"
                                    prop:value=move || description.get()
                                    on:input=move |ev| description.set(event_target_value(&ev))
                                ></textarea>
                            </label>
                            <label class="af-v2-field">
                                <span class="mu-field-label"><span>"Folder"</span></span>
                                <select
                                    class="af-v2-select"
                                    prop:value=move || folder_id.get()
                                    on:change=move |ev| folder_id.set(event_target_value(&ev))
                                >
                                    <option value="">"None (Top level)"</option>
                                    {move || {
                                        let flat = flatten_folder_tree(&folders.get(), &[]);
                                        flat.into_iter().map(|row| {
                                            let lbl = format!("{}{}", "  ".repeat(row.depth), row.folder.title);
                                            let sel = folder_id.get_untracked() == row.folder.id;
                                            view! { <option value=row.folder.id selected=sel>{lbl}</option> }
                                        }).collect_view()
                                    }}
                                </select>
                            </label>
                            <Show when=move || is_user_pl.get()>
                                <label class="mu-checkbox-label">
                                    <input
                                        type="checkbox"
                                        prop:checked=move || collaborative.get()
                                        on:change=move |ev| collaborative.set(event_target_checked(&ev))
                                    />
                                    <span>"Allow collaborators to add and reorder songs"</span>
                                </label>
                                <p class="mh-pref-hint">
                                    "Turning collaboration off removes everyone else and ends the invite link."
                                </p>
                            </Show>
                        </div>
                        <div class="mh-dialog-foot">
                            <button
                                type="button"
                                class="af-v2-btn"
                                disabled=move || saving.get()
                                on:click=move |_| close()
                            >
                                "Cancel"
                            </button>
                            <button
                                type="submit"
                                class="af-v2-btn-primary"
                                disabled=move || saving.get()
                            >
                                {move || if saving.get() { "Saving…" } else { "Save" }}
                            </button>
                        </div>
                    </form>
                </div>
            </div>
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_item(item_id: &str, track_ref: &str, title: &str) -> MusicPlaylistItem {
        MusicPlaylistItem {
            item_id: item_id.to_string(),
            track: MusicTrack {
                track_ref: track_ref.to_string(),
                title: title.to_string(),
                ..Default::default()
            },
            added_by: None,
            added_at: None,
        }
    }

    #[test]
    fn duplicate_detection_marks_all_copies_and_extracts_extras() {
        let items = vec![
            mk_item("pli_1", "trk_a", "Beacon"),
            mk_item("pli_2", "trk_b", "Drift"),
            mk_item("pli_3", "trk_a", "Beacon"),
            mk_item("pli_4", "trk_a", "Beacon"),
        ];
        let (all_dups, extras) = find_duplicate_items(&items);
        assert!(all_dups.contains("pli_1"));
        assert!(all_dups.contains("pli_3"));
        assert!(all_dups.contains("pli_4"));
        assert!(!all_dups.contains("pli_2"));
        assert_eq!(extras, vec!["pli_3".to_string(), "pli_4".to_string()]);
        assert_eq!(copy_places(&items), vec![(0, 3), (0, 1), (1, 3), (2, 3)]);
    }

    #[test]
    fn reorder_conflict_reapply_moves_item_on_refreshed_server_state() {
        // Server added `pli_4` concurrently before our move of `pli_3` -> index 0.
        let latest = vec![
            mk_item("pli_1", "trk_1", "Alpha"),
            mk_item("pli_2", "trk_2", "Beta"),
            mk_item("pli_3", "trk_3", "Gamma"),
            mk_item("pli_4", "trk_4", "Delta"),
        ];
        let intent = ReorderIntent::MoveItem {
            item_id: "pli_3".to_string(),
            target_index: 0,
        };
        let next = apply_reorder_intent(&latest, &intent).expect("reapply move");
        assert_eq!(next, vec!["pli_3", "pli_1", "pli_2", "pli_4"]);
    }

    #[test]
    fn sort_playlist_items_respects_apple_music_sort_keys() {
        let items = vec![
            mk_item("p1", "t1", "404 Signal"),
            mk_item("p2", "t2", "The Midnight Hour"),
            mk_item("p3", "t3", "Élan"),
        ];
        let sorted = sort_playlist_items(&items, PlaylistSortField::Title, SortDir::Asc);
        let titles: Vec<&str> = sorted.iter().map(|i| i.track.title.as_str()).collect();
        assert_eq!(titles, vec!["Élan", "The Midnight Hour", "404 Signal"]);
    }

    #[test]
    fn matching_playlist_revision_filters_unrelated_playlists() {
        let ev = ("pl_other".to_string(), 9);
        assert_eq!(matching_playlist_revision(Some(&ev), "pl_mine"), None);
        assert_eq!(matching_playlist_revision(Some(&ev), "pl_other"), Some(9));
        assert_eq!(matching_playlist_revision(None, "pl_other"), None);
    }

    #[test]
    fn playlist_revision_gate_handles_contiguous_gaps_full_replies_and_cancelled_refreshes() {
        // 1. Contiguous partial reply (DELETE rev 11 when applied=10) counts as applied; WS 11 skipped.
        let mut gate = PlaylistRevisionGate::default();
        assert!(!gate.on_full_page_revision(10));
        gate.begin_local_mutation();
        assert_eq!(
            gate.on_matching_ws_revision(Some(11)),
            RevisionAction::DeferWhileInFlight
        );
        assert!(!gate.finish_local_partial_mutation(Some(11)));
        assert_eq!(gate.applied_rev, 11);
        assert!(!gate.should_execute_coalesced_refresh());

        // 2. Gap in partial reply: collaborator added a song as rev 12, our DELETE answers rev 13.
        // Because 13 != 11 + 1, rev 13 must NOT be marked applied and MUST schedule a quiet refresh!
        gate.begin_local_mutation();
        assert!(gate.finish_local_partial_mutation(Some(13)));
        assert_eq!(gate.applied_rev, 11);
        assert_eq!(gate.latest_ws_rev, 13);
        assert!(gate.should_execute_coalesced_refresh());

        // 3. Full-list reply (POST /items or POST /reorder extended) at rev 14 DOES apply past the gap!
        gate.begin_local_mutation();
        assert!(!gate.finish_local_full_mutation(14));
        assert_eq!(gate.applied_rev, 14);
        assert_eq!(gate.on_matching_ws_revision(Some(14)), RevisionAction::Skip);

        // 4. In-flight quiet refresh cancelled when a local mutation starts -> rescheduled when local ends.
        gate.on_refresh_started();
        gate.begin_local_mutation();
        assert!(!gate.refresh_in_flight);
        assert!(gate.reschedule_after_local);
        assert!(gate.finish_local_partial_mutation(Some(15))); // rev 15 contiguous, yet cancelled refresh must still reschedule!
        assert!(gate.should_execute_coalesced_refresh());
        assert!(!gate.on_full_page_revision(15));
        assert!(!gate.should_execute_coalesced_refresh());

        // 5. No-op partial reply (unchanged revision) leaves no credit and never swallows the next WS bump.
        gate.begin_local_mutation();
        assert!(!gate.finish_local_partial_mutation(Some(15)));
        assert_eq!(gate.applied_rev, 15);
        assert_eq!(
            gate.on_matching_ws_revision(Some(16)),
            RevisionAction::ScheduleQuietRefresh
        );
    }

    #[test]
    fn find_newly_added_item_id_locates_restored_song_beyond_200_items() {
        // Simulate a 255-song playlist where song #5 was deleted and then re-added at index 254 (position 255),
        // AND the same track_ref also exists as a duplicate at index 10.
        let mut before_items: Vec<MusicPlaylistItem> = (0..254)
            .map(|i| {
                mk_item(
                    &format!("pli_{i:03}"),
                    &format!("trk_{i:03}"),
                    &format!("Song {i}"),
                )
            })
            .collect();
        // Existing duplicate of `trk_target` at index 10
        before_items[10] = mk_item("pli_dup_existing", "trk_target", "Restored Song");
        let before_ids: HashSet<String> = before_items.iter().map(|i| i.item_id.clone()).collect();

        let mut after_items = before_items;
        // Song 200 (index 199) is NOT the new item! The newly restored item is at index 254 (beyond 200).
        after_items.push(mk_item("pli_restored_255", "trk_target", "Restored Song"));

        let found = find_newly_added_item_id(&before_ids, &after_items, "trk_target");
        assert_eq!(found.as_deref(), Some("pli_restored_255"));
        assert_ne!(found.as_deref(), Some("pli_199"));
        assert_ne!(found.as_deref(), Some("pli_dup_existing"));
    }

    #[test]
    fn playlist_target_loaded_preserves_extra_loaded_pages() {
        assert_eq!(playlist_target_loaded(50, 1), 200);
        assert_eq!(playlist_target_loaded(260, 0), 260);
        assert_eq!(playlist_target_loaded(260, 1), 261);
        assert_eq!(playlist_target_loaded(260, -1), 259);
    }

    #[test]
    fn ytm_playlist_ids_back_targets_and_description_clamp_behave_cleanly() {
        assert!(is_local_playlist_id("pl_demo_collab"));
        assert!(is_local_playlist_id("favorites"));
        assert!(!is_local_playlist_id("RDCLAK5uy_abc123"));
        assert!(!is_local_playlist_id("PLdemo_midnight_01"));
        assert!(!is_local_playlist_id("OLAK5uy_xyz"));

        assert_eq!(
            playlist_back_target(true, Some("/music/search?q=lofi")),
            ("/music/library/playlists".to_string(), "Playlists")
        );
        assert_eq!(
            playlist_back_target(false, Some("/music/search?q=lofi")),
            ("/music/search?q=lofi".to_string(), "Search")
        );
        assert_eq!(
            playlist_back_target(false, Some("/music/artist/UC_test")),
            ("/music/artist/UC_test".to_string(), "Artist")
        );
        assert_eq!(
            playlist_back_target(false, Some("/music")),
            ("/music".to_string(), "Listen Now")
        );
        assert_eq!(
            playlist_back_target(false, None),
            ("/music".to_string(), "Listen Now")
        );

        assert!(!description_needs_clamp("Short curated mix."));
        assert!(description_needs_clamp(&"a".repeat(160)));
        assert!(description_needs_clamp("Line 1\nLine 2\nLine 3"));
    }

    #[test]
    fn merge_playlist_followup_page_preserves_cover_title_and_stops_when_ytm_ends_early() {
        let mut page1 = MusicPlaylistPage {
            playlist: MusicPlaylistSummary {
                id: "PLdemo_midnight_01".to_string(),
                source: MusicPlaylistSource::Ytm,
                kind: MusicPlaylistKind::User,
                title: "Editorial Midnight Mix".to_string(),
                description: "Curated night tracks.".to_string(),
                owner: Some("YouTube Music".to_string()),
                art: Some(mchub_models::MusicArt {
                    url: "/art/cover.jpg".to_string(),
                    thumb_url: None,
                    tint: Some("#2e4078".to_string()),
                }),
                track_count: 248,
                ..Default::default()
            },
            items: (0..100)
                .map(|i| {
                    mk_item(
                        &format!("yt_{i}"),
                        &format!("yt:v{i}"),
                        &format!("Song {i}"),
                    )
                })
                .collect(),
            next_cursor: Some("cur_2".to_string()),
            rules: None,
        };

        // Follow-up page carries empty title/owner/art (like YTM continuation responses) and 144 more songs,
        // then stops with next_cursor = None (244 delivered of 248 announced).
        let page2 = MusicPlaylistPage {
            playlist: MusicPlaylistSummary {
                id: "PLdemo_midnight_01".to_string(),
                source: MusicPlaylistSource::Ytm,
                title: String::new(),
                description: String::new(),
                owner: None,
                art: None,
                track_count: 0,
                ..Default::default()
            },
            items: (100..244)
                .map(|i| {
                    mk_item(
                        &format!("yt_{i}"),
                        &format!("yt:v{i}"),
                        &format!("Song {i}"),
                    )
                })
                .collect(),
            next_cursor: None,
            rules: None,
        };

        merge_playlist_followup_page(&mut page1, page2);
        assert_eq!(page1.playlist.title, "Editorial Midnight Mix");
        assert_eq!(page1.playlist.owner.as_deref(), Some("YouTube Music"));
        assert_eq!(
            page1.playlist.art.as_ref().map(|a| a.url.as_str()),
            Some("/art/cover.jpg")
        );
        assert_eq!(page1.items.len(), 244);
        assert_eq!(page1.next_cursor, None);
        // Never waits for the announced 248 once paging ends!
        assert_eq!(display_playlist_song_count(&page1), 244);
        assert!(!should_continue_playlist_paging(
            page1.items.len(),
            page1.next_cursor.as_deref(),
            144,
            &HashSet::new(),
            MUSIC_QUEUE_MAX_ITEMS
        ));

        // Empty follow-up page with a stray cursor also halts immediately.
        let mut page_empty_tail = page1.clone();
        page_empty_tail.next_cursor = Some("cur_stray".to_string());
        merge_playlist_followup_page(
            &mut page_empty_tail,
            MusicPlaylistPage {
                next_cursor: Some("cur_stray_2".to_string()),
                ..Default::default()
            },
        );
        assert_eq!(page_empty_tail.next_cursor, None);
        assert_eq!(page_empty_tail.playlist.title, "Editorial Midnight Mix");

        // Cap at 1,000 tracks stops further paging.
        assert!(!should_continue_playlist_paging(
            1_000,
            Some("cur_more"),
            100,
            &HashSet::new(),
            MUSIC_QUEUE_MAX_ITEMS
        ));
    }

    #[test]
    fn resolve_ytm_import_state_detects_in_progress_existing_and_deleted_imports() {
        let local_pl = MusicPlaylistSummary {
            id: "pl_imported_1".to_string(),
            title: "Midnight Mix (Library)".to_string(),
            track_count: 12,
            ..Default::default()
        };
        let completed_job = MusicPlaylistImportJob {
            job_id: "imp_1".to_string(),
            playlist_id: Some("pl_imported_1".to_string()),
            source_playlist_id: "PLdemo_midnight_01".to_string(),
            title: "Editorial Midnight Mix".to_string(),
            status: MusicPlaylistImportStatus::Completed,
            imported_tracks: 12,
            total_tracks: Some(12),
            ..Default::default()
        };

        // Matches both `PL...` and `VLPL...` when the local playlist exists.
        assert_eq!(
            resolve_ytm_import_state(
                "VLPLdemo_midnight_01",
                std::slice::from_ref(&completed_job),
                std::slice::from_ref(&local_pl),
                true
            ),
            YtmImportState::AlreadyImported {
                playlist_id: "pl_imported_1".to_string(),
                title: "Midnight Mix (Library)".to_string(),
                imported_tracks: 12,
            }
        );

        // If user later deleted the local playlist, it is no longer treated as already imported.
        assert_eq!(
            resolve_ytm_import_state(
                "PLdemo_midnight_01",
                std::slice::from_ref(&completed_job),
                &[],
                true
            ),
            YtmImportState::NotImported
        );

        // Active job takes priority so progress is shown.
        let running_job = MusicPlaylistImportJob {
            job_id: "imp_2".to_string(),
            playlist_id: Some("pl_new".to_string()),
            source_playlist_id: "PLdemo_midnight_01".to_string(),
            status: MusicPlaylistImportStatus::Running,
            imported_tracks: 100,
            total_tracks: Some(248),
            ..Default::default()
        };
        assert!(matches!(
            resolve_ytm_import_state(
                "PLdemo_midnight_01",
                &[running_job, completed_job],
                &[local_pl],
                true
            ),
            YtmImportState::InProgress(_)
        ));
    }
}
