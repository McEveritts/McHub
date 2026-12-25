//! Personalized For You shelves, data loading, state classification, and shared personal-page
//! error/load helpers.

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    MusicArt, MusicForYouPage, MusicFriendActivity, MusicItem, MusicMix, MusicPlaylistPage,
    MusicShelf, MusicStation, MusicTrack,
};
use std::collections::HashSet;
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    api_get, clean_display_name, encode_uri_component, fmt_relative_time, get_json_cancellable,
    ApiErr, RequestCanceler,
};
use crate::components::Avatar;
use crate::icons::{Icon, IconName};
use crate::music::components::{
    collect_unique_music_arts, normalize_music_heading, use_rail_pager, CardTitle, MusicArtwork,
    MusicArtworkShape, MusicEmptyState, ShelfPagerButtons, TrackMenu,
};
use crate::music::music_ctx;
use crate::music::state::MusicUiContext;
use crate::music::tint::{tile_color, tile_color_for_hue};
use crate::music::ui::{
    MusicLoadFailed, MusicLoading, MusicLoadingKind, MusicOffline, MusicSectionHead,
    MusicSectionHeadProps,
};
use crate::pages::music::home::browse::{
    is_source_current, is_track_current, render_card_with, station_card, use_browse_cache,
    BrowseCache, CardPlayingMark, CardShell,
};
use crate::pages::tube_views::go;

/// Canonical API route for the personalized For You payload.
pub const FOR_YOU_API_URL: &str = "/api/hub/music/for-you";

/// Machine-classified failure modes shared across For You, Mix, Station, Replay,
/// History, and Onboarding views.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PersonalErrorKind {
    Offline,
    Throttled,
    Unavailable,
    NotFound,
    Forbidden,
    Server,
}

/// User-facing error banner descriptor (never swallows server messages).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PersonalError {
    pub kind: PersonalErrorKind,
    pub title: String,
    pub message: String,
    pub can_retry: bool,
}

/// Generic page load lifecycle shared by personal views.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LoadState<T> {
    #[default]
    Loading,
    Ready(T),
    Empty,
    Error(PersonalError),
}

impl<T> LoadState<T> {
    pub fn is_loading(&self) -> bool {
        matches!(self, Self::Loading)
    }

    pub fn data(&self) -> Option<&T> {
        match self {
            Self::Ready(v) => Some(v),
            _ => None,
        }
    }

    pub fn error(&self) -> Option<&PersonalError> {
        match self {
            Self::Error(e) => Some(e),
            _ => None,
        }
    }
}

/// Classifies an [`ApiErr`] into an explicit offline, throttled, unavailable, not-found,
/// forbidden, or server error state with actionable copy.
pub fn classify_api_error(err: &ApiErr) -> PersonalError {
    let code_lc = err.code.trim().to_ascii_lowercase();
    let msg_lc = err.message.trim().to_ascii_lowercase();
    let trimmed_msg = err.message.trim();

    if err.status == 0 || code_lc == "network_error" || msg_lc.contains("failed to fetch") {
        return PersonalError {
            kind: PersonalErrorKind::Offline,
            title: "You appear to be offline".to_string(),
            message: "Check your connection and try again.".to_string(),
            can_retry: true,
        };
    }

    if err.status == 429
        || code_lc.contains("rate_limit")
        || code_lc.contains("throttl")
        || msg_lc.contains("rate limit")
        || msg_lc.contains("try again later")
    {
        return PersonalError {
            kind: PersonalErrorKind::Throttled,
            title: "YouTube is temporarily rate-limited".to_string(),
            message: if trimmed_msg.is_empty() {
                "Showing what is available locally. Try again in a few minutes.".to_string()
            } else {
                trimmed_msg.to_string()
            },
            can_retry: true,
        };
    }

    if err.status == 404 || code_lc == "not_found" {
        return PersonalError {
            kind: PersonalErrorKind::NotFound,
            title: "Not found".to_string(),
            message: if trimmed_msg.is_empty() {
                "This music item could not be found.".to_string()
            } else {
                trimmed_msg.to_string()
            },
            can_retry: false,
        };
    }

    if err.status == 403 || code_lc == "music_access_disabled" || code_lc == "forbidden" {
        return PersonalError {
            kind: PersonalErrorKind::Forbidden,
            title: "Music access unavailable".to_string(),
            message: if trimmed_msg.is_empty() {
                "You do not have permission to view this page.".to_string()
            } else {
                trimmed_msg.to_string()
            },
            can_retry: false,
        };
    }

    if err.status == 503 || code_lc == "music_disabled" || code_lc == "service_unavailable" {
        return PersonalError {
            kind: PersonalErrorKind::Unavailable,
            title: "Music is temporarily unavailable".to_string(),
            message: if trimmed_msg.is_empty() {
                "Music service is unavailable right now.".to_string()
            } else {
                trimmed_msg.to_string()
            },
            can_retry: true,
        };
    }

    PersonalError {
        kind: PersonalErrorKind::Server,
        title: "Something went wrong".to_string(),
        message: if trimmed_msg.is_empty() {
            "Could not load personalized music right now.".to_string()
        } else {
            trimmed_msg.to_string()
        },
        can_retry: true,
    }
}

/// True when the For You payload contains at least one playable/navigable recommendation surface.
pub fn has_for_you_content(page: &MusicForYouPage) -> bool {
    !page.top_picks.is_empty()
        || !page.recently_played.is_empty()
        || !page.heavy_rotation.is_empty()
        || !page.stations.is_empty()
        || !page.more_like.is_empty()
        || !page.friends_listening.is_empty()
        || page.mixes.iter().any(|m| m.track_count > 0)
}

/// Filters mixes to those with tracks, preserving server order; falls back to all mixes
/// when every mix is still warming up so the UI can explain how mixes fill.
pub fn display_mixes(page: &MusicForYouPage) -> Vec<MusicMix> {
    let populated: Vec<MusicMix> = page
        .mixes
        .iter()
        .filter(|m| m.track_count > 0)
        .cloned()
        .collect();
    if populated.is_empty() {
        page.mixes.clone()
    } else {
        populated
    }
}

/// Decides whether onboarding should be presented for this user.
/// Once `onboarding_done` is true in synced prefs or locally completed, it is never shown again.
pub fn should_show_onboarding(
    page: &MusicForYouPage,
    prefs_onboarding_done: bool,
    locally_completed: bool,
) -> bool {
    page.onboarding_needed && !prefs_onboarding_done && !locally_completed
}

/// Maps a loaded [`MusicForYouPage`] into [`LoadState`].
pub fn evaluate_for_you_state(page: MusicForYouPage) -> LoadState<MusicForYouPage> {
    if page.onboarding_needed || has_for_you_content(&page) {
        LoadState::Ready(page)
    } else {
        LoadState::Empty
    }
}

/// Quiet background refresh delays (ms) after finishing onboarding so Home renders at once
/// and Top Picks pops in as the server's 5-artist background warmup completes.
pub const POST_ONBOARDING_REFRESH_DELAYS_MS: [u32; 3] = [2_000, 3_500, 5_500];

/// True when `ForYouShelves` should keep gently refreshing after onboarding finishes
/// (still waiting for background-warmed `top_picks` to appear).
pub fn needs_post_onboarding_refresh(state: &LoadState<MusicForYouPage>) -> bool {
    match state {
        LoadState::Ready(page) => page.top_picks.is_empty(),
        LoadState::Empty => true,
        LoadState::Loading | LoadState::Error(_) => false,
    }
}

/// True when any interactive Music menu or sheet is open so quiet refreshes must wait until it closes.
pub fn is_menu_blocking_refresh(open_track_menu: bool, add_to_playlist_open: bool) -> bool {
    open_track_menu || add_to_playlist_open
}

/// Stable shelf, mix, and `More Like` ordering captured during a single Music Home visit.
/// Quiet background refreshes may append newly ready shelves or mixes, but never reorder
/// shelves or mixes the user is already viewing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ForYouVisitOrder {
    pub shelf_order: Vec<String>,
    pub mix_order: Vec<String>,
    pub more_like_order: Vec<String>,
    /// Decided on the first load of a visit, so a card never changes shelves while it is on screen.
    pub stations_in_mixes: Option<bool>,
}

/// Fewer stations than this do not fill a shelf of their own; they lead "Made for You" instead.
const MIN_STATION_SHELF: usize = 3;

fn canonical_visible_shelf_keys(
    page: &MusicForYouPage,
    mixes: &[MusicMix],
    stations_in_mixes: bool,
) -> Vec<String> {
    let mut keys = Vec::new();
    if !page.top_picks.is_empty() {
        keys.push("top-picks".to_string());
    }
    if !page.recently_played.is_empty() {
        keys.push("recently-played".to_string());
    }
    if !mixes.is_empty() || (stations_in_mixes && !page.stations.is_empty()) {
        keys.push("mixes".to_string());
    }
    if !stations_in_mixes && !page.stations.is_empty() {
        keys.push("stations".to_string());
    }
    if !page.heavy_rotation.is_empty() {
        keys.push("heavy-rotation".to_string());
    }
    for shelf in &page.more_like {
        if !shelf.items.is_empty() {
            keys.push(format!("more-like:{}", shelf.id));
        }
    }
    if !page.friends_listening.is_empty() {
        keys.push("friends".to_string());
    }
    keys
}

/// Applies the visit's locked ordering to an incoming [`MusicForYouPage`], preserving the exact
/// relative order of already-shown mixes, `More Like` shelves, and top-level shelves while
/// allowing newly arrived shelves/mixes to appear cleanly at the end without jumping.
pub fn merge_for_you_preserving_visit_order(
    mut incoming: MusicForYouPage,
    order: &mut ForYouVisitOrder,
) -> (MusicForYouPage, Vec<String>, Vec<MusicMix>) {
    // 1. Preserve mix order for this visit; append newly ready mixes (e.g. background mood mixes).
    let raw_mixes = display_mixes(&incoming);
    let mut ordered_mixes: Vec<MusicMix> = Vec::with_capacity(raw_mixes.len());
    let mut seen_mix_slugs: HashSet<String> = HashSet::new();
    for slug in &order.mix_order {
        if let Some(m) = raw_mixes.iter().find(|m| &m.slug == slug) {
            if seen_mix_slugs.insert(m.slug.clone()) {
                ordered_mixes.push(m.clone());
            }
        }
    }
    for m in &raw_mixes {
        if seen_mix_slugs.insert(m.slug.clone()) {
            order.mix_order.push(m.slug.clone());
            ordered_mixes.push(m.clone());
        }
    }

    // 2. Preserve `More Like` shelf order for this visit; append newly arrived shelves.
    let mut ordered_more_like: Vec<MusicShelf> = Vec::with_capacity(incoming.more_like.len());
    let mut seen_ml_ids: HashSet<String> = HashSet::new();
    for id in &order.more_like_order {
        if let Some(sh) = incoming.more_like.iter().find(|s| &s.id == id) {
            if !sh.items.is_empty() && seen_ml_ids.insert(sh.id.clone()) {
                ordered_more_like.push(sh.clone());
            }
        }
    }
    for sh in incoming.more_like.drain(..) {
        if !sh.items.is_empty() && seen_ml_ids.insert(sh.id.clone()) {
            order.more_like_order.push(sh.id.clone());
            ordered_more_like.push(sh);
        }
    }
    incoming.more_like = ordered_more_like;

    // 3. Preserve top-level shelf order for this visit; append newly appearing shelves.
    let stations_in_mixes = *order
        .stations_in_mixes
        .get_or_insert(incoming.stations.len() < MIN_STATION_SHELF);
    let present = canonical_visible_shelf_keys(&incoming, &ordered_mixes, stations_in_mixes);
    let present_set: HashSet<String> = present.iter().cloned().collect();
    if order.shelf_order.is_empty() {
        order.shelf_order = present;
    } else {
        for key in present {
            if !order.shelf_order.iter().any(|k| k == &key) {
                order.shelf_order.push(key);
            }
        }
    }
    let visible_order: Vec<String> = order
        .shelf_order
        .iter()
        .filter(|k| present_set.contains(k.as_str()))
        .cloned()
        .collect();

    (incoming, visible_order, ordered_mixes)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum ForYouViewMode {
    #[default]
    Loading,
    Ready,
    Empty,
    Error(PersonalError),
}

#[cfg(target_arch = "wasm32")]
struct QuietScrollSnapshot {
    anchor_shelf_id: Option<String>,
    anchor_top: f64,
    rail_scrolls: Vec<(String, i32)>,
}

#[cfg(target_arch = "wasm32")]
fn capture_quiet_scroll_snapshot() -> Option<QuietScrollSnapshot> {
    use wasm_bindgen::JsCast;
    let win = web_sys::window()?;
    let doc = win.document()?;
    let scroll_y = win.scroll_y().unwrap_or(0.0);

    let mut anchor_shelf_id: Option<String> = None;
    let mut anchor_top: f64 = 0.0;
    let mut rail_scrolls: Vec<(String, i32)> = Vec::new();

    if let Ok(nodes) = doc.query_selector_all(".mu-p-for-you [data-shelf-id]") {
        for i in 0..nodes.length() {
            let Some(node) = nodes.item(i) else {
                continue;
            };
            let Ok(el) = node.dyn_into::<web_sys::Element>() else {
                continue;
            };
            let Some(sid) = el.get_attribute("data-shelf-id") else {
                continue;
            };
            if scroll_y > 1.0 && anchor_shelf_id.is_none() {
                let top = el.get_bounding_client_rect().top();
                if top >= -24.0 {
                    anchor_shelf_id = Some(sid.clone());
                    anchor_top = top;
                }
            }
            if let Ok(Some(rail)) = el.query_selector(".mu-shelf-rail, .mu-p-friends-rail") {
                let left = rail.scroll_left();
                if left > 0 {
                    rail_scrolls.push((sid, left));
                }
            }
        }
    }

    Some(QuietScrollSnapshot {
        anchor_shelf_id,
        anchor_top,
        rail_scrolls,
    })
}

#[cfg(target_arch = "wasm32")]
fn restore_quiet_scroll_snapshot(snap: QuietScrollSnapshot) {
    use wasm_bindgen::JsCast;
    spawn_local(async move {
        TimeoutFuture::new(0).await;
        let Some(win) = web_sys::window() else {
            return;
        };
        let Some(doc) = win.document() else {
            return;
        };
        for (sid, left) in snap.rail_scrolls {
            let sel = format!(
                ".mu-p-for-you [data-shelf-id=\"{}\"] .mu-shelf-rail, .mu-p-for-you [data-shelf-id=\"{}\"] .mu-p-friends-rail",
                sid.replace('"', ""),
                sid.replace('"', "")
            );
            if let Ok(Some(rail)) = doc.query_selector(&sel) {
                rail.set_scroll_left(left);
            }
        }
        if let Some(sid) = snap.anchor_shelf_id {
            let sel = format!(".mu-p-for-you [data-shelf-id=\"{}\"]", sid.replace('"', ""));
            if let Ok(Some(el)) = doc.query_selector(&sel) {
                let new_top = el.get_bounding_client_rect().top();
                let delta = new_top - snap.anchor_top;
                if delta.abs() >= 1.0 {
                    win.scroll_by_with_x_and_y(0.0, delta);
                }
            }
        }
        let _ = win.dyn_ref::<web_sys::Window>();
    });
}

/// Reactive data loader and state controller for the For You shelves.
#[derive(Clone, Copy)]
pub struct ForYouController {
    pub state: RwSignal<LoadState<MusicForYouPage>>,
    pub refreshing: RwSignal<bool>,
    pub onboarding_completed: RwSignal<bool>,
    pub pending_refresh: RwSignal<bool>,
    view_mode: RwSignal<ForYouViewMode>,
    onboarding_needed: RwSignal<bool>,
    shelf_order: RwSignal<Vec<String>>,
    top_picks: RwSignal<Vec<MusicItem>>,
    recently_played: RwSignal<Vec<MusicItem>>,
    mixes: RwSignal<Vec<MusicMix>>,
    stations: RwSignal<Vec<MusicStation>>,
    stations_in_mixes: RwSignal<bool>,
    heavy_rotation: RwSignal<Vec<MusicItem>>,
    more_like: RwSignal<Vec<MusicShelf>>,
    friends_listening: RwSignal<Vec<MusicFriendActivity>>,
    visit_order: StoredValue<ForYouVisitOrder>,
    deferred_page: StoredValue<Option<MusicForYouPage>>,
    warmup_poll_seq: RwSignal<u32>,
    canceler: StoredValue<RequestCanceler, LocalStorage>,
    cache: Option<BrowseCache>,
    /// Taken at creation: a context lookup finds nothing after an `await`.
    music: Option<MusicUiContext>,
}

impl ForYouController {
    pub fn new() -> Self {
        Self {
            state: RwSignal::new(LoadState::Loading),
            refreshing: RwSignal::new(false),
            onboarding_completed: RwSignal::new(false),
            pending_refresh: RwSignal::new(false),
            view_mode: RwSignal::new(ForYouViewMode::Loading),
            onboarding_needed: RwSignal::new(false),
            shelf_order: RwSignal::new(Vec::new()),
            top_picks: RwSignal::new(Vec::new()),
            recently_played: RwSignal::new(Vec::new()),
            mixes: RwSignal::new(Vec::new()),
            stations: RwSignal::new(Vec::new()),
            stations_in_mixes: RwSignal::new(false),
            heavy_rotation: RwSignal::new(Vec::new()),
            more_like: RwSignal::new(Vec::new()),
            friends_listening: RwSignal::new(Vec::new()),
            visit_order: StoredValue::new(ForYouVisitOrder::default()),
            deferred_page: StoredValue::new(None),
            warmup_poll_seq: RwSignal::new(0),
            canceler: StoredValue::new_local(RequestCanceler::new()),
            cache: None,
            music: music_ctx(),
        }
    }

    /// True while a song menu or the playlist picker is open; shelves must not move then.
    fn menu_open(&self) -> bool {
        self.music.is_some_and(|m| {
            is_menu_blocking_refresh(
                m.open_track_menu
                    .try_with_untracked(Option::is_some)
                    .unwrap_or(false),
                m.add_to_playlist
                    .try_with_untracked(Option::is_some)
                    .unwrap_or(false),
            )
        })
    }

    /// Creates a controller pre-hydrated from `BrowseCache` so returning to Music Home
    /// draws the For You shelves on the first frame with zero layout shift above editorial shelves.
    pub(crate) fn with_cache(cache: BrowseCache) -> Self {
        let controller = Self {
            cache: Some(cache),
            ..Self::new()
        };
        if let Some(saved) = cache.get_for_you() {
            controller.apply_page(saved.value, false);
        }
        controller
    }

    fn apply_page(&self, mut page: MusicForYouPage, silent: bool) {
        if self
            .onboarding_completed
            .try_get_untracked()
            .unwrap_or(false)
        {
            page.onboarding_needed = false;
        }
        let next_load_state = evaluate_for_you_state(page.clone());
        let _ = self.state.try_set(next_load_state.clone());

        match next_load_state {
            LoadState::Empty => {
                let _ = self.view_mode.try_set(ForYouViewMode::Empty);
                return;
            }
            LoadState::Error(err) => {
                let _ = self.view_mode.try_set(ForYouViewMode::Error(err));
                return;
            }
            LoadState::Loading => {
                let _ = self.view_mode.try_set(ForYouViewMode::Loading);
                return;
            }
            LoadState::Ready(_) => {}
        }

        #[cfg(target_arch = "wasm32")]
        let snap = if silent
            && self
                .view_mode
                .try_get_untracked()
                .is_some_and(|m| m == ForYouViewMode::Ready)
        {
            capture_quiet_scroll_snapshot()
        } else {
            None
        };
        #[cfg(not(target_arch = "wasm32"))]
        let _ = silent;

        let mut merged_out: Option<(MusicForYouPage, Vec<String>, Vec<MusicMix>)> = None;
        let mut stations_joined = false;
        let _ = self.visit_order.try_update_value(|ord| {
            merged_out = Some(merge_for_you_preserving_visit_order(page, ord));
            stations_joined = ord.stations_in_mixes.unwrap_or(false);
        });
        let Some((merged, visible_order, ordered_mixes)) = merged_out else {
            return;
        };

        if self.onboarding_needed.try_get_untracked() != Some(merged.onboarding_needed) {
            let _ = self.onboarding_needed.try_set(merged.onboarding_needed);
        }
        if self
            .top_picks
            .try_with_untracked(|cur| cur != &merged.top_picks)
            .unwrap_or(true)
        {
            let _ = self.top_picks.try_set(merged.top_picks);
        }
        if self
            .recently_played
            .try_with_untracked(|cur| cur != &merged.recently_played)
            .unwrap_or(true)
        {
            let _ = self.recently_played.try_set(merged.recently_played);
        }
        if self
            .mixes
            .try_with_untracked(|cur| cur != &ordered_mixes)
            .unwrap_or(true)
        {
            let _ = self.mixes.try_set(ordered_mixes);
        }
        if self
            .stations
            .try_with_untracked(|cur| cur != &merged.stations)
            .unwrap_or(true)
        {
            let _ = self.stations.try_set(merged.stations);
        }
        if self.stations_in_mixes.try_get_untracked() != Some(stations_joined) {
            let _ = self.stations_in_mixes.try_set(stations_joined);
        }
        if self
            .heavy_rotation
            .try_with_untracked(|cur| cur != &merged.heavy_rotation)
            .unwrap_or(true)
        {
            let _ = self.heavy_rotation.try_set(merged.heavy_rotation);
        }
        if self
            .more_like
            .try_with_untracked(|cur| cur != &merged.more_like)
            .unwrap_or(true)
        {
            let _ = self.more_like.try_set(merged.more_like);
        }
        if self
            .friends_listening
            .try_with_untracked(|cur| cur != &merged.friends_listening)
            .unwrap_or(true)
        {
            let _ = self.friends_listening.try_set(merged.friends_listening);
        }
        if self
            .shelf_order
            .try_with_untracked(|cur| cur != &visible_order)
            .unwrap_or(true)
        {
            let _ = self.shelf_order.try_set(visible_order);
        }
        if self.view_mode.try_get_untracked() != Some(ForYouViewMode::Ready) {
            let _ = self.view_mode.try_set(ForYouViewMode::Ready);
        }

        #[cfg(target_arch = "wasm32")]
        if let Some(s) = snap {
            restore_quiet_scroll_snapshot(s);
        }
    }

    /// Queues a quiet refresh, deferring it automatically if the user currently has a menu open.
    pub fn request_quiet_refresh(&self, menu_open: bool) {
        if menu_open {
            let _ = self.pending_refresh.try_set(true);
            return;
        }
        let _ = self.pending_refresh.try_set(false);
        self.load(true);
    }

    /// Flushes any deferred quiet refresh once all menus/sheets have closed.
    pub fn flush_deferred_if_ready(&self, menu_open: bool) {
        if menu_open {
            return;
        }
        let mut stashed: Option<MusicForYouPage> = None;
        let _ = self.deferred_page.try_update_value(|slot| {
            stashed = slot.take();
        });
        if let Some(page) = stashed {
            self.apply_page(page, true);
            return;
        }
        if self.pending_refresh.try_get_untracked().unwrap_or(false) {
            let _ = self.pending_refresh.try_set(false);
            self.load(true);
        }
    }

    /// Loads `/api/hub/music/for-you`, aborting any superseded in-flight fetch.
    /// When `silent` is true and data is already loaded, keeps the current shelves visible
    /// with zero spinner, zero scroll jump, and defers DOM updates if a menu is open.
    pub fn load(&self, silent: bool) {
        let already_ready = self
            .view_mode
            .try_get_untracked()
            .is_some_and(|m| m == ForYouViewMode::Ready);
        if silent && already_ready {
            if self.menu_open() {
                let _ = self.pending_refresh.try_set(true);
                return;
            }
            let _ = self.refreshing.try_set(true);
        } else {
            let _ = self.state.try_set(LoadState::Loading);
            let _ = self.view_mode.try_set(ForYouViewMode::Loading);
        }
        let Some(canceler) = self.canceler.try_get_value() else {
            return;
        };
        let this = *self;
        spawn_local(async move {
            let outcome = get_json_cancellable::<MusicForYouPage>(FOR_YOU_API_URL, &canceler).await;
            let _ = this.refreshing.try_set(false);
            let Some(res) = outcome else {
                return;
            };
            match res {
                Ok(page) => {
                    if let Some(cache) = this.cache {
                        cache.put_for_you(page.clone());
                    }
                    if silent && already_ready && this.menu_open() {
                        let _ = this.deferred_page.try_set_value(Some(page));
                        return;
                    }
                    this.apply_page(page, silent && already_ready);
                }
                Err(err) => {
                    if !silent || !already_ready {
                        let classified = classify_api_error(&err);
                        let _ = this.state.try_set(LoadState::Error(classified.clone()));
                        let _ = this.view_mode.try_set(ForYouViewMode::Error(classified));
                    }
                }
            }
        });
    }

    /// Marks onboarding finished locally, keeps Home visible immediately without blocking,
    /// and quietly refreshes as the server's 5-artist background warmup populates Top Picks.
    pub fn on_onboarding_done(&self) {
        let _ = self.onboarding_completed.try_set(true);
        let _ = self.onboarding_needed.try_set(false);
        let _ = self.state.try_update(|st| {
            if let LoadState::Ready(page) = st {
                page.onboarding_needed = false;
                if let Some(cache) = self.cache {
                    cache.put_for_you(page.clone());
                }
            }
        });
        // Reset locked visit order when onboarding closes so newly warmed Top Picks can sit first.
        let _ = self.visit_order.try_set_value(ForYouVisitOrder::default());
        self.load(true);
        let seq = self.warmup_poll_seq.get_untracked().wrapping_add(1);
        self.warmup_poll_seq.set(seq);
        let this = *self;
        spawn_local(async move {
            for delay_ms in POST_ONBOARDING_REFRESH_DELAYS_MS {
                TimeoutFuture::new(delay_ms).await;
                if this.warmup_poll_seq.try_get_untracked() != Some(seq) {
                    return;
                }
                let still_waiting = this
                    .state
                    .try_with_untracked(needs_post_onboarding_refresh)
                    .unwrap_or(false);
                if !still_waiting {
                    return;
                }
                this.request_quiet_refresh(this.menu_open());
            }
        });
    }

    pub fn abort(&self) {
        let _ = self.warmup_poll_seq.try_update(|s| *s = s.wrapping_add(1));
        if let Some(canceler) = self.canceler.try_get_value() {
            canceler.abort();
        }
    }
}

impl Default for ForYouController {
    fn default() -> Self {
        Self::new()
    }
}

/// A failed or offline personal page, in the shared look. `what` completes "Could not load …".
#[component]
pub fn PersonalErrorBanner(
    err: PersonalError,
    #[prop(default = "this page")] what: &'static str,
    #[prop(optional)] on_retry: Option<Callback<()>>,
) -> impl IntoView {
    if err.kind == PersonalErrorKind::Offline {
        return view! { <MusicOffline /> }.into_any();
    }
    let retry = if err.can_retry { on_retry } else { None };
    match retry {
        Some(retry) => view! {
            <MusicLoadFailed what=what message=err.message on_retry=retry />
        }
        .into_any(),
        None => view! { <MusicLoadFailed what=what message=err.message /> }.into_any(),
    }
}

/// On a touch screen there is no play button on covers, so a tap on a song's cover plays it.
fn is_touch_only() -> bool {
    web_sys::window()
        .and_then(|w| w.match_media("(hover: none)").ok().flatten())
        .is_some_and(|m| m.matches())
}

/// A song in a row of covers.
#[component]
fn SongQuickCard(
    track: MusicTrack,
    #[prop(into)] queue_source: String,
    #[prop(into)] menu_key: String,
) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();
    let unavailable = track.state.unavailable;
    let nav_href = track
        .album
        .as_ref()
        .and_then(|a| a.id.as_deref())
        .map(|aid| format!("/music/album/{}", encode_uri_component(aid)))
        .unwrap_or_else(|| format!("/music/track/{}", encode_uri_component(&track.track_ref)));
    let sub = match track.artist_display() {
        artist if artist.trim().is_empty() => "Song".to_string(),
        artist => format!("Song · {artist}"),
    };
    let track_ref = track.track_ref.clone();
    let active = Memo::new(move |_| is_track_current(music, &track_ref));
    let menu = view! { <TrackMenu track=track.clone() menu_key=menu_key.clone() /> };
    let play_track = StoredValue::new(track.clone());
    let play = move || {
        if unavailable {
            app.show_toast("warn", "This song is currently unavailable.");
        } else if let Some(m) = music {
            m.play_now(vec![play_track.get_value()], 0, queue_source.clone());
        }
    };
    let play_cover = play.clone();
    let open = go(app, nav_href.clone());

    view! {
        <CardShell
            active=Some(active)
            menu_key=menu_key
            menu=menu.into_any()
            class="mu-br-card-wrap--song"
        >
            <article class="mu-card mu-p-track-card">
                <div class="mu-card-media">
                    // The text below is the same link; one Tab stop is enough.
                    <a
                        class="mu-card-art-btn"
                        href=nav_href.clone()
                        tabindex="-1"
                        aria-hidden="true"
                        on:click=move |ev: web_sys::MouseEvent| {
                            if is_touch_only() {
                                ev.prevent_default();
                                play_cover();
                            } else {
                                open(ev);
                            }
                        }
                    >
                        <MusicArtwork
                            art=track.art.clone()
                            alt=track.title.clone()
                            size=180
                            shape=MusicArtworkShape::Square
                            class="mu-card-art"
                        />
                    </a>
                    <button
                        type="button"
                        class="af-v2-icon-btn mu-card-play-btn"
                        disabled=unavailable
                        aria-label=format!("Play {}", track.title)
                        on:click=move |ev| {
                            ev.stop_propagation();
                            play();
                        }
                    >
                        <Icon name=IconName::Play class="af-icon--sm" />
                    </button>
                </div>
                <a class="mu-card-body-btn" href=nav_href.clone() on:click=go(app, nav_href)>
                    <CardTitle title=track.title explicit=track.explicit />
                    <span class="mu-card-sub">{sub}</span>
                </a>
            </article>
        </CardShell>
    }
}

fn render_personal_rail_item(item: MusicItem, source: &str, index: usize, mixed: bool) -> AnyView {
    match item {
        MusicItem::Track(track) | MusicItem::Video(track) => {
            let menu_key = format!("{source}:{}:{index}", track.track_ref);
            view! {
                <SongQuickCard track=track queue_source=source.to_string() menu_key=menu_key />
            }
            .into_any()
        }
        other => render_card_with(other, format!("{source}:{index}"), false, mixed),
    }
}

/// Every mix has its own colour, so mixes are told apart before their names are read.
fn mix_color(slug: &str) -> String {
    let key = slug.trim().to_ascii_lowercase().replace('-', "_");
    let hue = match key.as_str() {
        "favorites" | "favourites" => 5.0,
        "heavy_rotation" | "heavy" => 262.0,
        "new_music" | "new" => 325.0,
        "discovery" | "discover" => 180.0,
        "chill" => 228.0,
        "focus" => 148.0,
        "energy" | "get_up" | "workout" => 48.0,
        "late_night" | "night" => 290.0,
        "friends" => 90.0,
        _ => return tile_color(None, &key),
    };
    tile_color_for_hue(hue)
}

/// Cover of a mix: its name in large letters on the mix's own colour, with one small album cover.
#[component]
pub(crate) fn MixCover(
    #[prop(into)] slug: String,
    #[prop(into)] title: String,
    art: Option<MusicArt>,
    #[prop(optional)] class: &'static str,
) -> impl IntoView {
    view! {
        <span
            class=format!("mu-art mu-art--square mu-art-mix {class}")
            style:--mu-tint=mix_color(&slug)
            aria-hidden="true"
        >
            <span class="mu-art-mix-name">{title}</span>
            {art.map(|art| view! {
                <MusicArtwork art=Some(art) alt="" size=64 thumb=true class="mu-art-mix-thumb" />
            })}
        </span>
    }
}

/// Personal mix in a row of covers.
#[component]
fn MixCard(mix: MusicMix) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();
    let slug = mix.slug.clone();
    let href = format!("/music/mix/{}", encode_uri_component(&slug));
    let subtitle = if mix.track_count == 0 {
        "Getting ready".to_string()
    } else {
        mix.subtitle
            .clone()
            .or_else(|| mix.description.clone())
            .unwrap_or_else(|| format!("{} songs", mix.track_count))
    };
    let play_slug = slug.clone();
    let can_play = mix.track_count > 0;
    let source = format!("mix:{slug}");
    let active = Memo::new(move |_| is_source_current(music, &source));

    view! {
        <div class="mu-br-card-wrap" class=("mu-br-card--active", move || active.get())>
            <article class="mu-card mu-p-mix-card">
                <div class="mu-card-media">
                    // The text below is the same link; one Tab stop is enough.
                    <a
                        class="mu-card-art-btn"
                        href=href.clone()
                        tabindex="-1"
                        aria-hidden="true"
                        on:click=go(app, href.clone())
                    >
                        <MixCover
                            slug=slug
                            title=mix.title.clone()
                            art=mix.art.clone()
                            class="mu-card-art"
                        />
                    </a>
                    {can_play.then(|| view! {
                        <button
                            type="button"
                            class="af-v2-icon-btn mu-card-play-btn"
                            aria-label=format!("Play {}", mix.title)
                            on:click=move |ev| {
                                ev.stop_propagation();
                                let Some(m) = music else {
                                    return;
                                };
                                let s = play_slug.clone();
                                let url = format!("/api/hub/music/mixes/{}", encode_uri_component(&s));
                                let ticket = m.unlock_for_upcoming_play();
                                spawn_local(async move {
                                    let res = api_get::<MusicPlaylistPage>(&url).await;
                                    if !m.is_play_wanted(ticket) {
                                        return;
                                    }
                                    match res {
                                        Ok(page) => {
                                            let tracks: Vec<MusicTrack> = page
                                                .items
                                                .into_iter()
                                                .map(|i| i.track)
                                                .filter(|t| !t.state.unavailable)
                                                .collect();
                                            m.play_now(tracks, 0, format!("mix:{s}"));
                                        }
                                        Err(err) => app.show_toast("bad", &err.message),
                                    }
                                });
                            }
                        >
                            <Icon name=IconName::Play class="af-icon--sm" />
                        </button>
                    })}
                </div>
                <a class="mu-card-body-btn" href=href.clone() on:click=go(app, href)>
                    <CardTitle title=mix.title />
                    <span class="mu-card-sub mu-card-sub--two">{subtitle}</span>
                </a>
            </article>
            <CardPlayingMark active=active />
        </div>
    }
}

/// What a friend played last: the song, then who and when.
#[component]
fn FriendListeningCard(activity: MusicFriendActivity) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();
    let display_name = clean_display_name(&activity.user.display_name);
    let when = if activity.listening_now {
        "Listening now".to_string()
    } else {
        fmt_relative_time(&activity.played_at)
    };
    let track = activity.track;
    let unavailable = track.state.unavailable;
    let artist_line = track.artist_display();
    let play_track = track.clone();
    let track_title = track.title.clone();

    view! {
        <article class="mu-p-friend-card">
            <button
                type="button"
                class="mu-p-friend-track"
                disabled=unavailable
                aria-label=format!("Play {track_title}")
                on:click=move |_| {
                    if unavailable {
                        app.show_toast("warn", "This song is currently unavailable.");
                        return;
                    }
                    if let Some(m) = music {
                        m.play_now(vec![play_track.clone()], 0, "for-you:friends");
                    }
                }
            >
                <MusicArtwork
                    art=track.art.clone()
                    alt=track.title.clone()
                    size=72
                    shape=MusicArtworkShape::Square
                    thumb=true
                />
                <span class="mu-p-friend-track-copy">
                    <span class="mu-card-title">{track.title}</span>
                    <span class="mu-card-sub">{artist_line}</span>
                    <span class="mu-p-friend-who" class=("mu-p-friend-who--now", activity.listening_now)>
                        <Avatar user=activity.user size="sm" />
                        <span class="mu-p-friend-name">{format!("{display_name} · {when}")}</span>
                    </span>
                </span>
            </button>
        </article>
    }
}

/// One shelf of the personal part of Home. `count` is read to refresh the arrows when the cards
/// change; `cards` draws them.
fn personal_shelf(
    id: String,
    title: String,
    href: Option<&'static str>,
    rail_class: &'static str,
    count: impl Fn() -> usize + 'static,
    cards: impl Fn() -> AnyView + Send + 'static,
) -> AnyView {
    let rail_ref = NodeRef::<leptos::html::Div>::new();
    let pager = use_rail_pager(rail_ref, None);
    Effect::new(move |_| {
        count();
        pager.sync_soon();
    });
    view! {
        <section class="mu-shelf" data-shelf-id=id>
            {MusicSectionHead(MusicSectionHeadProps {
                title: title.clone(),
                href: href.map(str::to_string),
                on_open: None,
                linked: None,
                facts: None,
                children: Some(ToChildren::to_children(move || view! {
                    <ShelfPagerButtons pager=pager label=title />
                })),
            })}
            <div node_ref=rail_ref class=rail_class on:scroll=move |_| pager.sync()>
                {cards}
            </div>
        </section>
    }
    .into_any()
}

fn station_cards(stations: Vec<MusicStation>, covers: &[MusicArt]) -> AnyView {
    stations
        .into_iter()
        .enumerate()
        .map(|(i, station)| station_card(station, format!("for-you:station:{i}"), covers.to_vec()))
        .collect_view()
        .into_any()
}

fn personal_rail(items: Vec<MusicItem>, source: &str) -> AnyView {
    // Beside songs an album says that it is one.
    let mixed = items.iter().any(|it| matches!(it, MusicItem::Track(_)));
    items
        .into_iter()
        .enumerate()
        .map(|(i, item)| render_personal_rail_item(item, source, i, mixed))
        .collect_view()
        .into_any()
}

fn render_more_like_shelf(shelf: MusicShelf) -> AnyView {
    let source = format!("for-you:{}", shelf.id);
    let heading = normalize_music_heading(&shelf.title);
    let items = shelf.items;
    let count = items.len();
    personal_shelf(
        shelf.id,
        heading,
        None,
        "mu-shelf-rail",
        move || count,
        move || personal_rail(items.clone(), &source),
    )
}

/// Coarse load status shared with Music Home so Home can combine dual-failure errors
/// and soften single-part failures into a quiet inline note.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ForYouHomeStatus {
    #[default]
    Loading,
    Ready,
    Empty,
    Error(PersonalError),
}

/// Embeddable For You shelves component mounted by Music Home (`home.rs`).
#[component]
pub fn ForYouShelves(
    #[prop(optional)] status_out: Option<RwSignal<ForYouHomeStatus>>,
    #[prop(optional)] reload_trigger: Option<RwSignal<u64>>,
    #[prop(optional)] suppress_error: Option<Signal<bool>>,
) -> impl IntoView {
    let app = crate::app();
    let cache = use_browse_cache();
    let controller = ForYouController::with_cache(cache);
    let music = music_ctx();

    if let Some(out) = status_out {
        Effect::new(move |_| {
            let next = match controller.view_mode.get() {
                ForYouViewMode::Loading => ForYouHomeStatus::Loading,
                ForYouViewMode::Ready => ForYouHomeStatus::Ready,
                ForYouViewMode::Empty => ForYouHomeStatus::Empty,
                ForYouViewMode::Error(err) => ForYouHomeStatus::Error(err),
            };
            out.set(next);
        });
    }

    if let Some(trigger) = reload_trigger {
        let last_trigger = StoredValue::new(trigger.get_untracked());
        Effect::new(move |_| {
            let rev = trigger.get();
            if rev > last_trigger.get_value() {
                last_trigger.set_value(rev);
                controller.load(false);
            }
        });
    }

    Effect::new(move |_| {
        let cur_lib_rev = cache.library_rev();
        match cache.get_for_you() {
            Some(c) if !c.needs_refresh(cur_lib_rev) => {
                // Fresh cached payload is already drawn on frame 0; avoid refetching on Back.
            }
            Some(_) => {
                // Stale cached payload stays visible while refreshing quietly in the background.
                controller.load(true);
            }
            None => {
                controller.load(false);
            }
        }
    });

    // React to synced preference updates (e.g. onboarding finished on another tab/device).
    Effect::new(move |_| {
        if let Some(m) = music {
            let done = m.prefs.with(|env| env.prefs.onboarding_done);
            if done {
                controller.onboarding_completed.set(true);
            }
        }
    });

    // React quietly whenever any server background task (shared mood pools, personal radio/artist
    // refresh, onboarding warmup, or library updates) bumps `library_revision`.
    // Defers automatically while a track or playlist menu is open.
    let last_lib_rev = StoredValue::new(
        music
            .map(|m| m.library_revision.get_untracked())
            .unwrap_or(0),
    );
    Effect::new(move |_| {
        let Some(m) = music else {
            return;
        };
        let rev = m.library_revision.get();
        let prev = last_lib_rev.get_value();
        if rev > prev {
            last_lib_rev.set_value(rev);
            let menu_open = is_menu_blocking_refresh(
                m.open_track_menu.with_untracked(|v| v.is_some()),
                m.add_to_playlist.with_untracked(|v| v.is_some()),
            );
            controller.request_quiet_refresh(menu_open);
        }
    });

    // Once all open track/playlist menus close, apply any deferred quiet update cleanly.
    Effect::new(move |_| {
        let Some(m) = music else {
            return;
        };
        let menu_open = is_menu_blocking_refresh(
            m.open_track_menu.with(|v| v.is_some()),
            m.add_to_playlist.with(|v| v.is_some()),
        );
        if !menu_open {
            controller.flush_deferred_if_ready(false);
        }
    });

    on_cleanup(move || controller.abort());

    view! {
        {move || match controller.view_mode.get() {
            ForYouViewMode::Error(_) if suppress_error.is_some_and(|s| s.get()) => ().into_any(),
            mode => view! {
                <section class="mu-p-for-you" aria-label="For You">
                    {match mode {
                        ForYouViewMode::Loading => view! {
                            <MusicLoading kind=MusicLoadingKind::Shelves />
                        }.into_any(),
                        ForYouViewMode::Empty => view! {
                            <MusicEmptyState
                                icon=IconName::Sparkles
                                title="Play a few songs to get started"
                                hint="Your picks and mixes appear here once you have listened a little."
                            >
                                <a
                                    href="/music/new"
                                    class="af-v2-btn"
                                    on:click=go(app, "/music/new".to_string())
                                >
                                    "See what's new"
                                </a>
                            </MusicEmptyState>
                        }.into_any(),
                        ForYouViewMode::Error(err) => {
                            view! {
                                <PersonalErrorBanner
                                    err=err
                                    what="your picks"
                                    on_retry=Callback::new(move |()| controller.load(false))
                                />
                            }.into_any()
                        }
                        ForYouViewMode::Ready => {
                    let show_onb = Memo::new(move |_| {
                        let prefs_done = music
                            .map(|m| m.prefs.with(|p| p.prefs.onboarding_done))
                            .unwrap_or(false);
                        controller.onboarding_needed.get()
                            && !prefs_done
                            && !controller.onboarding_completed.get()
                    });
                    let station_fallback_tiles = Memo::new(move |_| {
                        let mut pool: Vec<MusicItem> = Vec::new();
                        controller.top_picks.with(|v| pool.extend(v.iter().cloned()));
                        controller
                            .recently_played
                            .with(|v| pool.extend(v.iter().cloned()));
                        controller
                            .heavy_rotation
                            .with(|v| pool.extend(v.iter().cloned()));
                        let tiles: Vec<MusicArt> = collect_unique_music_arts(&pool, 4);
                        tiles
                    });

                    view! {
                        <div class="mu-p-shelves-stack">
                            <Show when=move || show_onb.get()>
                                <crate::pages::music::onboarding::MusicOnboardingDialog
                                    on_done=Callback::new(move |()| controller.on_onboarding_done())
                                />
                            </Show>

                            <For
                                // Nothing here is personal before the first choice is made.
                                each=move || {
                                    if show_onb.get() {
                                        Vec::new()
                                    } else {
                                        controller.shelf_order.get()
                                    }
                                }
                                key=|shelf_key| shelf_key.clone()
                                children=move |shelf_key| match shelf_key.as_str() {
                                    "top-picks" => personal_shelf(
                                        "for-you-top-picks".to_string(),
                                        "Top Picks for You".to_string(),
                                        None,
                                        "mu-shelf-rail",
                                        move || controller.top_picks.with(Vec::len),
                                        move || personal_rail(controller.top_picks.get(), "for-you:top-picks"),
                                    ),
                                    "recently-played" => personal_shelf(
                                        "for-you-recently-played".to_string(),
                                        "Recently Played".to_string(),
                                        Some("/music/history"),
                                        "mu-shelf-rail",
                                        move || controller.recently_played.with(Vec::len),
                                        move || personal_rail(controller.recently_played.get(), "for-you:recent"),
                                    ),
                                    "mixes" => personal_shelf(
                                        "for-you-mixes".to_string(),
                                        "Made for You".to_string(),
                                        None,
                                        "mu-shelf-rail mu-p-mix-rail",
                                        move || controller.mixes.with(Vec::len) + controller.stations.with(Vec::len),
                                        move || {
                                            let stations = controller.stations_in_mixes.get().then(|| {
                                                station_cards(controller.stations.get(), &station_fallback_tiles.get())
                                            });
                                            let mixes = controller
                                                .mixes
                                                .get()
                                                .into_iter()
                                                .map(|mix| view! { <MixCard mix=mix /> })
                                                .collect_view();
                                            view! { {stations} {mixes} }.into_any()
                                        },
                                    ),
                                    "stations" => personal_shelf(
                                        "for-you-stations".to_string(),
                                        "Stations for You".to_string(),
                                        Some("/music/radio"),
                                        "mu-shelf-rail",
                                        move || controller.stations.with(Vec::len),
                                        move || station_cards(controller.stations.get(), &station_fallback_tiles.get()),
                                    ),
                                    "heavy-rotation" => personal_shelf(
                                        "for-you-heavy-rotation".to_string(),
                                        "Heavy Rotation".to_string(),
                                        Some("/music/replay"),
                                        "mu-shelf-rail",
                                        move || controller.heavy_rotation.with(Vec::len),
                                        move || personal_rail(controller.heavy_rotation.get(), "for-you:heavy"),
                                    ),
                                    "friends" => personal_shelf(
                                        "for-you-friends".to_string(),
                                        "Friends Are Listening To".to_string(),
                                        Some("/music/friends"),
                                        "mu-p-friends-rail",
                                        move || controller.friends_listening.with(Vec::len),
                                        move || {
                                            controller
                                                .friends_listening
                                                .get()
                                                .into_iter()
                                                .map(|act| view! { <FriendListeningCard activity=act /> })
                                                .collect_view()
                                                .into_any()
                                        },
                                    ),
                                    other => {
                                        let ml_id = other
                                            .strip_prefix("more-like:")
                                            .unwrap_or(other)
                                            .to_string();
                                        view! {
                                            {move || {
                                                controller
                                                    .more_like
                                                    .with(|shelves| {
                                                        shelves.iter().find(|s| s.id == ml_id).cloned()
                                                    })
                                                    .map(render_more_like_shelf)
                                            }}
                                        }.into_any()
                                    }
                                }
                            />
                        </div>
                    }.into_any()
                }
            }}
                </section>
            }.into_any(),
        }}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::{MusicItem, MusicStation, MusicTrack};

    fn err(status: u16, code: &str, message: &str) -> ApiErr {
        ApiErr {
            status,
            code: code.to_string(),
            message: message.to_string(),
        }
    }

    #[test]
    fn classify_api_error_distinguishes_offline_throttled_not_found_forbidden_and_server() {
        let off = classify_api_error(&err(0, "network_error", "TypeError: Failed to fetch"));
        assert_eq!(off.kind, PersonalErrorKind::Offline);
        assert!(off.can_retry);

        let thr = classify_api_error(&err(429, "rate_limited", "Too many requests"));
        assert_eq!(thr.kind, PersonalErrorKind::Throttled);
        assert!(thr.can_retry);

        let thr_msg = classify_api_error(&err(
            502,
            "bad_gateway",
            "This content isn't available, try again later",
        ));
        assert_eq!(thr_msg.kind, PersonalErrorKind::Throttled);

        let nf = classify_api_error(&err(404, "not_found", "Mix not found"));
        assert_eq!(nf.kind, PersonalErrorKind::NotFound);
        assert!(!nf.can_retry);
        assert_eq!(nf.message, "Mix not found");

        let forb = classify_api_error(&err(403, "music_access_disabled", "Disabled"));
        assert_eq!(forb.kind, PersonalErrorKind::Forbidden);
        assert!(!forb.can_retry);

        let unavail = classify_api_error(&err(503, "music_disabled", "Music is disabled"));
        assert_eq!(unavail.kind, PersonalErrorKind::Unavailable);
        assert!(unavail.can_retry);

        let srv = classify_api_error(&err(500, "internal_error", "Internal server error"));
        assert_eq!(srv.kind, PersonalErrorKind::Server);
        assert!(srv.can_retry);
    }

    #[test]
    fn evaluate_for_you_state_handles_empty_and_populated_pages() {
        let empty = MusicForYouPage::default();
        assert!(!has_for_you_content(&empty));
        assert_eq!(evaluate_for_you_state(empty), LoadState::Empty);

        let onb_only = MusicForYouPage {
            onboarding_needed: true,
            ..Default::default()
        };
        assert!(matches!(
            evaluate_for_you_state(onb_only),
            LoadState::Ready(_)
        ));

        let with_station = MusicForYouPage {
            stations: vec![MusicStation {
                id: "personal".into(),
                title: "Your Station".into(),
                seed_kind: "personal".into(),
                seed_id: "personal".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(has_for_you_content(&with_station));
        assert!(matches!(
            evaluate_for_you_state(with_station),
            LoadState::Ready(_)
        ));
    }

    #[test]
    fn onboarding_visibility_never_reappears_once_completed_or_synced() {
        let page = MusicForYouPage {
            onboarding_needed: true,
            ..Default::default()
        };
        assert!(should_show_onboarding(&page, false, false));
        assert!(!should_show_onboarding(&page, true, false));
        assert!(!should_show_onboarding(&page, false, true));

        let done_page = MusicForYouPage {
            onboarding_needed: false,
            ..Default::default()
        };
        assert!(!should_show_onboarding(&done_page, false, false));
    }

    #[test]
    fn display_mixes_prefers_populated_mixes_and_falls_back_when_all_empty() {
        let m1 = MusicMix {
            slug: "favorites".into(),
            title: "Favorites Mix".into(),
            track_count: 20,
            ..Default::default()
        };
        let m2 = MusicMix {
            slug: "chill".into(),
            title: "Chill Mix".into(),
            track_count: 0,
            ..Default::default()
        };
        let page = MusicForYouPage {
            mixes: vec![m1.clone(), m2.clone()],
            ..Default::default()
        };
        assert_eq!(display_mixes(&page), vec![m1]);

        let all_empty = MusicForYouPage {
            mixes: vec![m2.clone()],
            ..Default::default()
        };
        assert_eq!(display_mixes(&all_empty), vec![m2]);
    }

    #[test]
    fn post_onboarding_refresh_stops_once_top_picks_arrive() {
        assert!(!needs_post_onboarding_refresh(&LoadState::Loading));
        assert!(needs_post_onboarding_refresh(&LoadState::Empty));
        let empty_picks = MusicForYouPage::default();
        assert!(needs_post_onboarding_refresh(&LoadState::Ready(
            empty_picks
        )));
        let filled_picks = MusicForYouPage {
            top_picks: vec![MusicItem::Track(MusicTrack {
                track_ref: "yt:warm0000001".into(),
                title: "Warmed Song".into(),
                ..Default::default()
            })],
            ..Default::default()
        };
        assert!(!needs_post_onboarding_refresh(&LoadState::Ready(
            filled_picks
        )));
    }

    #[test]
    fn quiet_refresh_preserves_visit_shelf_and_mix_order_and_respects_open_menu() {
        assert!(!is_menu_blocking_refresh(false, false));
        assert!(is_menu_blocking_refresh(true, false));
        assert!(is_menu_blocking_refresh(false, true));

        let mut order = ForYouVisitOrder::default();
        let trk = |id: &str| {
            MusicItem::Track(MusicTrack {
                track_ref: id.into(),
                title: id.into(),
                ..Default::default()
            })
        };
        let initial = MusicForYouPage {
            recently_played: vec![trk("t1")],
            mixes: vec![
                MusicMix {
                    slug: "favorites".into(),
                    title: "Favorites Mix".into(),
                    track_count: 10,
                    ..Default::default()
                },
                MusicMix {
                    slug: "discovery".into(),
                    title: "Discovery Mix".into(),
                    track_count: 8,
                    ..Default::default()
                },
            ],
            more_like: vec![MusicShelf {
                id: "more_like:art_b".into(),
                title: "More Like B".into(),
                items: vec![trk("t_b")],
                ..Default::default()
            }],
            ..Default::default()
        };
        let (_, order1, mixes1) = merge_for_you_preserving_visit_order(initial, &mut order);
        assert_eq!(
            order1,
            vec!["recently-played", "mixes", "more-like:more_like:art_b"]
        );
        assert_eq!(
            mixes1.iter().map(|m| m.slug.as_str()).collect::<Vec<_>>(),
            vec!["favorites", "discovery"]
        );

        // Background task completes: Top Picks & Chill mix & a new More Like A shelf arrive,
        // and server returns mixes/more_like in a different order. Existing items MUST keep their
        // visit order while newly arrived shelves & mixes append cleanly!
        let refreshed = MusicForYouPage {
            top_picks: vec![trk("t_top")],
            recently_played: vec![trk("t1")],
            mixes: vec![
                MusicMix {
                    slug: "chill".into(),
                    title: "Chill Mix".into(),
                    track_count: 12,
                    ..Default::default()
                },
                MusicMix {
                    slug: "discovery".into(),
                    title: "Discovery Mix".into(),
                    track_count: 15,
                    ..Default::default()
                },
                MusicMix {
                    slug: "favorites".into(),
                    title: "Favorites Mix".into(),
                    track_count: 10,
                    ..Default::default()
                },
            ],
            more_like: vec![
                MusicShelf {
                    id: "more_like:art_a".into(),
                    title: "More Like A".into(),
                    items: vec![trk("t_a")],
                    ..Default::default()
                },
                MusicShelf {
                    id: "more_like:art_b".into(),
                    title: "More Like B".into(),
                    items: vec![trk("t_b")],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let (merged2, order2, mixes2) = merge_for_you_preserving_visit_order(refreshed, &mut order);
        // Existing shelves stay first in their exact visit order; new shelves append without jumping!
        assert_eq!(
            order2,
            vec![
                "recently-played",
                "mixes",
                "more-like:more_like:art_b",
                "top-picks",
                "more-like:more_like:art_a",
            ]
        );
        // Existing mixes keep their order (`favorites`, `discovery`) and newly ready `chill` appends!
        assert_eq!(
            mixes2.iter().map(|m| m.slug.as_str()).collect::<Vec<_>>(),
            vec!["favorites", "discovery", "chill"]
        );
        // Existing `more_like:art_b` stays before newly arrived `more_like:art_a`!
        assert_eq!(
            merged2
                .more_like
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>(),
            vec!["more_like:art_b", "more_like:art_a"]
        );
    }

    #[test]
    fn few_stations_join_made_for_you_and_stay_there_for_the_visit() {
        let station = |id: &str| MusicStation {
            id: id.into(),
            title: id.into(),
            ..Default::default()
        };
        let mix = MusicMix {
            slug: "chill".into(),
            title: "Chill Mix".into(),
            track_count: 25,
            ..Default::default()
        };
        let new_user = MusicForYouPage {
            mixes: vec![mix.clone()],
            stations: vec![station("personal")],
            ..Default::default()
        };
        let mut order = ForYouVisitOrder::default();
        let (_, keys, _) = merge_for_you_preserving_visit_order(new_user, &mut order);
        assert_eq!(keys, vec!["mixes"]);

        // More stations during the same visit must not move the card that is already on screen.
        let four = vec![
            station("personal"),
            station("a"),
            station("b"),
            station("c"),
        ];
        let grown = MusicForYouPage {
            mixes: vec![mix],
            stations: four.clone(),
            ..Default::default()
        };
        let (_, keys, _) = merge_for_you_preserving_visit_order(grown.clone(), &mut order);
        assert_eq!(keys, vec!["mixes"]);

        // The next visit gives them a shelf of their own.
        let (_, keys, _) =
            merge_for_you_preserving_visit_order(grown, &mut ForYouVisitOrder::default());
        assert_eq!(keys, vec!["mixes", "stations"]);

        // A station without any mixes is still shown.
        let only_station = MusicForYouPage {
            stations: vec![station("personal")],
            ..Default::default()
        };
        let (_, keys, _) =
            merge_for_you_preserving_visit_order(only_station, &mut ForYouVisitOrder::default());
        assert_eq!(keys, vec!["mixes"]);
    }
}
