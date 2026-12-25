//! `/music` Home page and shared Browse infrastructure (cache, scroll restoration,
//! horizontal paging shelves, Apple Music hero/video cards, live playing indicators,
//! and right-click / long-press entity context menus).

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::sync::Arc;

use leptos::prelude::*;
use mchub_models::{
    music_chat_media_id, MediaKind, MediaRef, MusicAlbumPage, MusicAlbumSummary, MusicArt,
    MusicArtistPage, MusicArtistRef, MusicArtistSummary, MusicChartsPage, MusicCredits,
    MusicEntityFavoriteRequest, MusicForYouPage, MusicItem, MusicLibrarySearchResponse,
    MusicLyrics, MusicPlaylistPage, MusicPlaylistSource, MusicPlaylistSummary, MusicSearchResponse,
    MusicSectionToken, MusicShelf, MusicShelfPage, MusicShelfStyle, MusicStation, MusicTrack,
};
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    api_delete, api_get, api_put, encode_uri_component, event_within, get_json_cancellable, ApiErr,
    RequestCanceler,
};
use crate::icons::{Icon, IconName};
use crate::music::components::{
    format_duration_ms, is_on_artist_page, menu_placement, navigate_from_menu,
    normalize_artist_subtitle, normalize_music_heading, use_rail_pager, AlbumCard, ArtistCard,
    CardTitle, ExplicitBadge, MenuPlacement, MenuSheetPortal, MoodChip, MusicArtwork,
    MusicArtworkShape, MusicBackLink, MusicEmptyState, PlaylistCard, ShelfPagerButtons,
    StationCard, TrackRow, TrackRowProps,
};
use crate::music::state::{music_ctx, MusicStationSeed, MusicUiContext};
use crate::music::ui::{
    MusicLoadFailed, MusicLoading, MusicLoadingKind, MusicOffline, MusicPageHeader,
    MusicSectionHead, MusicSectionHeadProps,
};

// =============================================================================================
// Shared Browse Cache, Scroll Restoration & Offline Helpers (used by all 9 browse pages)
// =============================================================================================

pub(crate) mod browse {
    use super::*;

    pub(crate) use crate::music::components::{is_album_current, CardPlayingMark};

    const MAX_CACHE_ENTRIES: usize = 48;
    const MAX_TRACK_INDEX: usize = 600;
    #[cfg(any(target_arch = "wasm32", test))]
    const MAX_SCROLL_ENTRIES: usize = 64;
    const MAX_RAIL_SCROLL_ENTRIES: usize = 128;
    const REVALIDATE_AFTER_MS: f64 = 60_000.0;
    const LONG_PRESS_MS: u32 = 500;
    const LONG_PRESS_MOVE_PX: f64 = 10.0;
    const LONG_PRESS_SWALLOW_RESET_MS: u32 = 400;

    #[derive(Clone)]
    pub(crate) struct CachedValue<T> {
        pub value: T,
        pub cached_at_ms: f64,
        pub library_rev: i64,
    }

    impl<T> CachedValue<T> {
        pub fn needs_refresh(&self, current_lib_rev: i64) -> bool {
            self.library_rev != current_lib_rev
                || (now_ms() - self.cached_at_ms) >= REVALIDATE_AFTER_MS
        }
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub(crate) struct SearchUiState {
        pub scope_library: bool,
        pub filter: String,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct SeeAllShelfState {
        pub title: String,
        pub shelf: MusicShelf,
    }

    struct BrowseStore {
        user_id: Option<String>,
        user_epoch: u64,
        for_you: Option<CachedValue<MusicForYouPage>>,
        shelf_pages: HashMap<String, CachedValue<MusicShelfPage>>,
        shelf_order: VecDeque<String>,
        albums: HashMap<String, CachedValue<MusicAlbumPage>>,
        album_order: VecDeque<String>,
        artists: HashMap<String, CachedValue<MusicArtistPage>>,
        artist_order: VecDeque<String>,
        charts: HashMap<String, CachedValue<MusicChartsPage>>,
        charts_order: VecDeque<String>,
        searches: HashMap<String, CachedValue<MusicSearchResponse>>,
        search_order: VecDeque<String>,
        library_searches: HashMap<String, CachedValue<MusicLibrarySearchResponse>>,
        library_search_order: VecDeque<String>,
        lyrics: HashMap<String, CachedValue<MusicLyrics>>,
        lyrics_order: VecDeque<String>,
        credits: HashMap<String, CachedValue<MusicCredits>>,
        credits_order: VecDeque<String>,
        tracks: HashMap<String, MusicTrack>,
        track_order: VecDeque<String>,
        scroll_top: HashMap<String, f64>,
        scroll_top_order: VecDeque<String>,
        rail_scroll: HashMap<(String, String), f64>,
        rail_scroll_order: VecDeque<(String, String)>,
        see_all: HashMap<String, SeeAllShelfState>,
        see_all_order: VecDeque<String>,
        new_kind_filter: String,
        search_ui: SearchUiState,
    }

    impl Default for BrowseStore {
        fn default() -> Self {
            Self {
                user_id: None,
                user_epoch: 1,
                for_you: None,
                shelf_pages: HashMap::new(),
                shelf_order: VecDeque::new(),
                albums: HashMap::new(),
                album_order: VecDeque::new(),
                artists: HashMap::new(),
                artist_order: VecDeque::new(),
                charts: HashMap::new(),
                charts_order: VecDeque::new(),
                searches: HashMap::new(),
                search_order: VecDeque::new(),
                library_searches: HashMap::new(),
                library_search_order: VecDeque::new(),
                lyrics: HashMap::new(),
                lyrics_order: VecDeque::new(),
                credits: HashMap::new(),
                credits_order: VecDeque::new(),
                tracks: HashMap::new(),
                track_order: VecDeque::new(),
                scroll_top: HashMap::new(),
                scroll_top_order: VecDeque::new(),
                rail_scroll: HashMap::new(),
                rail_scroll_order: VecDeque::new(),
                see_all: HashMap::new(),
                see_all_order: VecDeque::new(),
                new_kind_filter: String::new(),
                search_ui: SearchUiState::default(),
            }
        }
    }

    impl BrowseStore {
        fn clear_all(&mut self) {
            self.for_you = None;
            self.shelf_pages.clear();
            self.shelf_order.clear();
            self.albums.clear();
            self.album_order.clear();
            self.artists.clear();
            self.artist_order.clear();
            self.charts.clear();
            self.charts_order.clear();
            self.searches.clear();
            self.search_order.clear();
            self.library_searches.clear();
            self.library_search_order.clear();
            self.lyrics.clear();
            self.lyrics_order.clear();
            self.credits.clear();
            self.credits_order.clear();
            self.tracks.clear();
            self.track_order.clear();
            self.scroll_top.clear();
            self.scroll_top_order.clear();
            self.rail_scroll.clear();
            self.rail_scroll_order.clear();
            self.see_all.clear();
            self.see_all_order.clear();
            self.new_kind_filter.clear();
            self.search_ui = SearchUiState::default();
        }

        fn switch_user(&mut self, uid: Option<String>) -> u64 {
            if self.user_id != uid {
                self.clear_all();
                self.user_id = uid;
                self.user_epoch = self.user_epoch.wrapping_add(1).max(1);
            }
            self.user_epoch
        }

        fn insert_bounded_kv<K: Eq + Hash + Clone, V>(
            map: &mut HashMap<K, V>,
            order: &mut VecDeque<K>,
            max: usize,
            key: K,
            val: V,
        ) {
            if map.contains_key(&key) {
                if let Some(pos) = order.iter().position(|k| k == &key) {
                    order.remove(pos);
                }
            }
            order.push_back(key.clone());
            while order.len() > max {
                if let Some(evict) = order.pop_front() {
                    map.remove(&evict);
                }
            }
            map.insert(key, val);
        }

        fn index_track(&mut self, track: &MusicTrack) {
            let key = track.track_ref.clone();
            if key.is_empty() {
                return;
            }
            Self::insert_bounded_kv(
                &mut self.tracks,
                &mut self.track_order,
                MAX_TRACK_INDEX,
                key,
                track.clone(),
            );
            if let Some(ref vid) = track.video_id {
                let yt_key = format!("yt:{vid}");
                if yt_key != track.track_ref {
                    Self::insert_bounded_kv(
                        &mut self.tracks,
                        &mut self.track_order,
                        MAX_TRACK_INDEX,
                        yt_key,
                        track.clone(),
                    );
                }
            }
        }

        fn index_items(&mut self, items: &[MusicItem]) {
            for item in items {
                match item {
                    MusicItem::Track(t) | MusicItem::Video(t) => self.index_track(t),
                    _ => {}
                }
            }
        }

        fn index_shelves(&mut self, shelves: &[MusicShelf]) {
            for s in shelves {
                self.index_items(&s.items);
            }
        }
    }

    thread_local! {
        static STORE: RefCell<BrowseStore> = RefCell::new(BrowseStore::default());
    }

    pub(crate) fn now_ms() -> f64 {
        #[cfg(target_arch = "wasm32")]
        {
            js_sys::Date::now()
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            0.0
        }
    }

    /// Small `Copy` handle to the user-scoped session browse cache, captured at component setup
    /// so async `spawn_local` tasks and DOM event listeners never call `use_context` at call time.
    #[derive(Clone, Copy)]
    pub(crate) struct BrowseCache {
        user_epoch: u64,
        music: Option<MusicUiContext>,
    }

    impl BrowseCache {
        /// Creates a handle scoped to `user_id`. Switching to a different user clears the store
        /// and invalidates all earlier handles so late async replies are silently dropped.
        pub(crate) fn for_user(user_id: Option<String>, music: Option<MusicUiContext>) -> Self {
            let user_epoch = STORE.with(|cell| cell.borrow_mut().switch_user(user_id));
            Self { user_epoch, music }
        }

        pub(crate) fn library_rev(self) -> i64 {
            self.music
                .and_then(|m| m.library_revision.try_get_untracked())
                .unwrap_or(0)
        }

        fn read<R>(self, f: impl FnOnce(&BrowseStore) -> R) -> Option<R> {
            STORE.with(|cell| {
                let store = cell.borrow();
                (store.user_epoch == self.user_epoch).then(|| f(&store))
            })
        }

        fn write(self, f: impl FnOnce(&mut BrowseStore)) {
            STORE.with(|cell| {
                let mut store = cell.borrow_mut();
                if store.user_epoch == self.user_epoch {
                    f(&mut store);
                }
            });
        }

        pub(crate) fn get_for_you(self) -> Option<CachedValue<MusicForYouPage>> {
            self.read(|s| s.for_you.clone()).flatten()
        }

        pub(crate) fn put_for_you(self, page: MusicForYouPage) {
            let lib_rev = self.library_rev();
            self.write(|s| {
                s.index_items(&page.top_picks);
                s.index_items(&page.recently_played);
                s.index_items(&page.heavy_rotation);
                s.index_shelves(&page.more_like);
                s.for_you = Some(CachedValue {
                    value: page,
                    cached_at_ms: now_ms(),
                    library_rev: lib_rev,
                });
            });
        }

        pub(crate) fn get_shelf_page(self, key: &str) -> Option<CachedValue<MusicShelfPage>> {
            self.read(|s| s.shelf_pages.get(key).cloned()).flatten()
        }

        pub(crate) fn put_shelf_page(self, key: String, page: MusicShelfPage) {
            let rev = self.library_rev();
            self.write(|s| {
                s.index_shelves(&page.shelves);
                BrowseStore::insert_bounded_kv(
                    &mut s.shelf_pages,
                    &mut s.shelf_order,
                    MAX_CACHE_ENTRIES,
                    key,
                    CachedValue {
                        value: page,
                        cached_at_ms: now_ms(),
                        library_rev: rev,
                    },
                );
            });
        }

        pub(crate) fn get_album_page(self, id: &str) -> Option<CachedValue<MusicAlbumPage>> {
            self.read(|s| s.albums.get(id).cloned()).flatten()
        }

        pub(crate) fn put_album_page(self, id: String, page: MusicAlbumPage) {
            let rev = self.library_rev();
            self.write(|s| {
                for t in &page.tracks {
                    s.index_track(t);
                }
                BrowseStore::insert_bounded_kv(
                    &mut s.albums,
                    &mut s.album_order,
                    MAX_CACHE_ENTRIES,
                    id,
                    CachedValue {
                        value: page,
                        cached_at_ms: now_ms(),
                        library_rev: rev,
                    },
                );
            });
        }

        pub(crate) fn get_artist_page(self, id: &str) -> Option<CachedValue<MusicArtistPage>> {
            self.read(|s| s.artists.get(id).cloned()).flatten()
        }

        pub(crate) fn put_artist_page(self, id: String, page: MusicArtistPage) {
            let rev = self.library_rev();
            self.write(|s| {
                s.index_shelves(&page.shelves);
                BrowseStore::insert_bounded_kv(
                    &mut s.artists,
                    &mut s.artist_order,
                    MAX_CACHE_ENTRIES,
                    id,
                    CachedValue {
                        value: page,
                        cached_at_ms: now_ms(),
                        library_rev: rev,
                    },
                );
            });
        }

        pub(crate) fn get_charts_page(self, country: &str) -> Option<CachedValue<MusicChartsPage>> {
            self.read(|s| s.charts.get(country).cloned()).flatten()
        }

        pub(crate) fn put_charts_page(self, country: String, page: MusicChartsPage) {
            let rev = self.library_rev();
            self.write(|s| {
                s.index_shelves(&page.shelves);
                BrowseStore::insert_bounded_kv(
                    &mut s.charts,
                    &mut s.charts_order,
                    MAX_CACHE_ENTRIES,
                    country,
                    CachedValue {
                        value: page,
                        cached_at_ms: now_ms(),
                        library_rev: rev,
                    },
                );
            });
        }

        pub(crate) fn get_search_page(self, key: &str) -> Option<CachedValue<MusicSearchResponse>> {
            self.read(|s| s.searches.get(key).cloned()).flatten()
        }

        pub(crate) fn put_search_page(self, key: String, resp: MusicSearchResponse) {
            let rev = self.library_rev();
            self.write(|s| {
                if let Some(ref top) = resp.top {
                    s.index_items(std::slice::from_ref(top));
                }
                for t in &resp.songs {
                    s.index_track(t);
                }
                for t in &resp.videos {
                    s.index_track(t);
                }
                BrowseStore::insert_bounded_kv(
                    &mut s.searches,
                    &mut s.search_order,
                    MAX_CACHE_ENTRIES,
                    key,
                    CachedValue {
                        value: resp,
                        cached_at_ms: now_ms(),
                        library_rev: rev,
                    },
                );
            });
        }

        pub(crate) fn get_library_search(
            self,
            key: &str,
        ) -> Option<CachedValue<MusicLibrarySearchResponse>> {
            self.read(|s| s.library_searches.get(key).cloned())
                .flatten()
        }

        pub(crate) fn put_library_search(self, key: String, resp: MusicLibrarySearchResponse) {
            let rev = self.library_rev();
            self.write(|s| {
                for t in &resp.songs {
                    s.index_track(t);
                }
                BrowseStore::insert_bounded_kv(
                    &mut s.library_searches,
                    &mut s.library_search_order,
                    MAX_CACHE_ENTRIES,
                    key,
                    CachedValue {
                        value: resp,
                        cached_at_ms: now_ms(),
                        library_rev: rev,
                    },
                );
            });
        }

        pub(crate) fn get_lyrics(self, track_ref: &str) -> Option<CachedValue<MusicLyrics>> {
            self.read(|s| s.lyrics.get(track_ref).cloned()).flatten()
        }

        pub(crate) fn put_lyrics(self, track_ref: String, lyrics: MusicLyrics) {
            let rev = self.library_rev();
            self.write(|s| {
                BrowseStore::insert_bounded_kv(
                    &mut s.lyrics,
                    &mut s.lyrics_order,
                    MAX_CACHE_ENTRIES,
                    track_ref,
                    CachedValue {
                        value: lyrics,
                        cached_at_ms: now_ms(),
                        library_rev: rev,
                    },
                );
            });
        }

        pub(crate) fn get_credits(self, track_ref: &str) -> Option<CachedValue<MusicCredits>> {
            self.read(|s| s.credits.get(track_ref).cloned()).flatten()
        }

        pub(crate) fn put_credits(self, track_ref: String, credits: MusicCredits) {
            let rev = self.library_rev();
            self.write(|s| {
                BrowseStore::insert_bounded_kv(
                    &mut s.credits,
                    &mut s.credits_order,
                    MAX_CACHE_ENTRIES,
                    track_ref,
                    CachedValue {
                        value: credits,
                        cached_at_ms: now_ms(),
                        library_rev: rev,
                    },
                );
            });
        }

        pub(crate) fn index_track(self, track: &MusicTrack) {
            self.write(|s| s.index_track(track));
        }

        pub(crate) fn lookup_cached_track(self, track_ref: &str) -> Option<MusicTrack> {
            self.read(|s| s.tracks.get(track_ref).cloned()).flatten()
        }

        pub(crate) fn get_see_all(self, route_key: &str) -> Option<SeeAllShelfState> {
            self.read(|s| s.see_all.get(route_key).cloned()).flatten()
        }

        /// Opens or closes the full list of a section. The list opens at its top; closing it goes
        /// back to where the page was.
        pub(crate) fn set_see_all(self, route_key: String, state: Option<SeeAllShelfState>) {
            #[cfg(target_arch = "wasm32")]
            if state.is_some() != self.get_see_all(&route_key).is_some() {
                self.scroll_for_see_all(route_key.clone(), state.is_some());
            }
            self.write(|s| {
                if let Some(st) = state {
                    BrowseStore::insert_bounded_kv(
                        &mut s.see_all,
                        &mut s.see_all_order,
                        MAX_CACHE_ENTRIES,
                        route_key,
                        st,
                    );
                } else {
                    s.see_all.remove(&route_key);
                    if let Some(pos) = s.see_all_order.iter().position(|k| k == &route_key) {
                        s.see_all_order.remove(pos);
                    }
                }
            });
        }

        #[cfg(target_arch = "wasm32")]
        fn scroll_for_see_all(self, route_key: String, opens: bool) {
            let left_at = format!("{route_key}#see-all");
            let to = if opens {
                let top = main_scroll_el().map_or(0.0, |el| f64::from(el.scroll_top()));
                self.save_scroll_top(&left_at, top);
                0
            } else {
                self.get_scroll_top(&left_at).unwrap_or(0.0).round() as i32
            };
            spawn_local(async move {
                gloo_timers::future::TimeoutFuture::new(16).await;
                if current_route_matches(&route_key) {
                    if let Some(el) = main_scroll_el() {
                        el.set_scroll_top(to);
                    }
                }
            });
        }

        pub(crate) fn get_new_kind_filter(self) -> String {
            self.read(|s| s.new_kind_filter.clone()).unwrap_or_default()
        }

        pub(crate) fn set_new_kind_filter(self, filter: String) {
            self.write(|s| s.new_kind_filter = filter);
        }

        pub(crate) fn get_search_ui(self) -> SearchUiState {
            self.read(|s| s.search_ui.clone()).unwrap_or_default()
        }

        pub(crate) fn set_search_ui(self, ui: SearchUiState) {
            self.write(|s| s.search_ui = ui);
        }

        #[cfg(any(target_arch = "wasm32", test))]
        pub(crate) fn save_scroll_top(self, route_key: &str, top: f64) {
            if top.is_finite() && top >= 0.0 {
                self.write(|s| {
                    BrowseStore::insert_bounded_kv(
                        &mut s.scroll_top,
                        &mut s.scroll_top_order,
                        MAX_SCROLL_ENTRIES,
                        route_key.to_string(),
                        top,
                    );
                });
            }
        }

        pub(crate) fn get_scroll_top(self, route_key: &str) -> Option<f64> {
            self.read(|s| s.scroll_top.get(route_key).copied())
                .flatten()
        }

        pub(crate) fn save_rail_scroll(self, route_key: &str, shelf_id: &str, left: f64) {
            if left.is_finite() && left >= 0.0 {
                self.write(|s| {
                    BrowseStore::insert_bounded_kv(
                        &mut s.rail_scroll,
                        &mut s.rail_scroll_order,
                        MAX_RAIL_SCROLL_ENTRIES,
                        (route_key.to_string(), shelf_id.to_string()),
                        left,
                    );
                });
            }
        }

        pub(crate) fn get_rail_scroll(self, route_key: &str, shelf_id: &str) -> Option<f64> {
            self.read(|s| {
                s.rail_scroll
                    .get(&(route_key.to_string(), shelf_id.to_string()))
                    .copied()
            })
            .flatten()
        }
    }

    /// Captures the active session user and `MusicUiContext` at component setup, clearing the
    /// session browse cache whenever the signed-in user changes or signs out.
    pub(crate) fn use_browse_cache() -> BrowseCache {
        let app = crate::app();
        let music = music_ctx();
        let uid = app
            .session
            .with_untracked(|s| s.as_ref().map(|sess| sess.user.id.clone()));
        let cache = BrowseCache::for_user(uid, music);
        Effect::new(move |_| {
            let next_uid = app
                .session
                .with(|s| s.as_ref().map(|sess| sess.user.id.clone()));
            STORE.with(|cell| {
                cell.borrow_mut().switch_user(next_uid);
            });
        });
        cache
    }

    fn main_scroll_el() -> Option<web_sys::Element> {
        web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.get_element_by_id("main-content"))
    }

    fn current_route_matches(route_key: &str) -> bool {
        let expected_path = route_key.split('?').next().unwrap_or(route_key);
        web_sys::window()
            .and_then(|w| w.location().pathname().ok())
            .is_some_and(|p| p == expected_path)
    }

    #[cfg(any(target_arch = "wasm32", test))]
    pub(crate) fn is_scroll_key(key: &str) -> bool {
        matches!(
            key,
            "ArrowUp" | "ArrowDown" | "PageUp" | "PageDown" | "Home" | "End" | " "
        )
    }

    #[cfg(any(target_arch = "wasm32", test))]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn is_scrollbar_pointer_hit(
        client_x: f64,
        client_y: f64,
        rect_left: f64,
        rect_top: f64,
        rect_right: f64,
        rect_bottom: f64,
        client_w: f64,
        client_h: f64,
        scroll_w: f64,
        scroll_h: f64,
    ) -> bool {
        let overlay_gutter = 16.0;
        let has_vscroll = scroll_h > client_h + 1.0;
        let has_hscroll = scroll_w > client_w + 1.0;
        let v_hit = has_vscroll
            && client_x >= rect_left + (client_w - overlay_gutter).max(0.0)
            && client_x <= rect_right;
        let h_hit = has_hscroll
            && client_y >= rect_top + (client_h - overlay_gutter).max(0.0)
            && client_y <= rect_bottom;
        v_hit || h_hit
    }

    #[cfg(target_arch = "wasm32")]
    const RESTORE_GUARD_STEP_MS: u32 = 50;
    #[cfg(target_arch = "wasm32")]
    const RESTORE_GUARD_STEPS: usize = 44; // ~2.2 s covers 1.5 s delayed shelves cleanly

    /// Restores `#main-content` scroll position for `route_key` once content is mounted
    /// and saves scroll position continuously while this route stays active.
    ///
    /// During a restore (when a saved offset > 0 exists), only real user scroll input
    /// (`wheel`, `touchmove`, scroll keys, or `pointerdown` on the scrollbar area) unlocks
    /// saving. Until real input arrives (or ~2.2 s elapse), any height change or browser
    /// scroll-anchoring shift puts the saved offset back without overwriting it.
    pub(crate) fn use_scroll_restoration(
        cache: BrowseCache,
        route_key: String,
        ready: Signal<bool>,
    ) {
        let key_restore = route_key.clone();
        let restored = RwSignal::new(false);
        let guard_active = RwSignal::new(false);
        let user_scrolled = RwSignal::new(false);
        let saved_target = RwSignal::new(0.0f64);

        #[cfg(target_arch = "wasm32")]
        type ResizeObserverGuard = (
            web_sys::ResizeObserver,
            wasm_bindgen::closure::Closure<dyn FnMut(js_sys::Array)>,
        );

        #[cfg(target_arch = "wasm32")]
        let resize_obs_slot: StoredValue<Option<ResizeObserverGuard>, LocalStorage> =
            StoredValue::new_local(None);

        Effect::new(move |_| {
            if !ready.get() || restored.get_untracked() {
                return;
            }
            restored.set(true);
            let saved = cache.get_scroll_top(&key_restore).unwrap_or(0.0);
            let target_top = if saved > 0.5 { saved.round() as i32 } else { 0 };
            saved_target.set(saved);
            user_scrolled.set(false);
            guard_active.set(true);
            let key_async = key_restore.clone();

            spawn_local(async move {
                gloo_timers::future::TimeoutFuture::new(16).await;
                if !current_route_matches(&key_async) {
                    let _ = guard_active.try_set(false);
                    return;
                }
                if !user_scrolled.try_get_untracked().unwrap_or(false) {
                    if let Some(el) = main_scroll_el() {
                        el.set_scroll_top(target_top);
                    }
                }
                if saved <= 0.5 {
                    gloo_timers::future::TimeoutFuture::new(32).await;
                    let _ = guard_active.try_set(false);
                    return;
                }
                #[cfg(target_arch = "wasm32")]
                {
                    if let Some(main_el) = main_scroll_el() {
                        if let Some(content_el) = main_el.first_element_child() {
                            let key_obs = key_async.clone();
                            let cb =
                                wasm_bindgen::closure::Closure::<dyn FnMut(js_sys::Array)>::new(
                                    move |_entries: js_sys::Array| {
                                        if !guard_active.try_get_untracked().unwrap_or(false)
                                            || user_scrolled.try_get_untracked().unwrap_or(true)
                                            || !current_route_matches(&key_obs)
                                        {
                                            return;
                                        }
                                        if let Some(el) = main_scroll_el() {
                                            let want =
                                                saved_target.try_get_untracked().unwrap_or(0.0);
                                            if want > 0.5
                                                && (f64::from(el.scroll_top()) - want).abs() > 1.0
                                            {
                                                el.set_scroll_top(want.round() as i32);
                                            }
                                        }
                                    },
                                );
                            if let Ok(obs) = web_sys::ResizeObserver::new(
                                wasm_bindgen::JsCast::unchecked_ref(cb.as_ref()),
                            ) {
                                obs.observe(&content_el);
                                let _ = resize_obs_slot.try_set_value(Some((obs, cb)));
                            }
                        }
                    }

                    let mut last_height = main_scroll_el().map(|e| e.scroll_height()).unwrap_or(0);
                    for _ in 0..RESTORE_GUARD_STEPS {
                        gloo_timers::future::TimeoutFuture::new(RESTORE_GUARD_STEP_MS).await;
                        if !current_route_matches(&key_async)
                            || user_scrolled.try_get_untracked().unwrap_or(true)
                            || !guard_active.try_get_untracked().unwrap_or(false)
                        {
                            break;
                        }
                        if let Some(el) = main_scroll_el() {
                            let h = el.scroll_height();
                            let drifted = (f64::from(el.scroll_top()) - saved).abs() > 1.0;
                            if h != last_height || drifted {
                                last_height = h;
                                el.set_scroll_top(target_top);
                            }
                        }
                    }
                    let _ = guard_active.try_set(false);
                    let _ = resize_obs_slot.try_update_value(|slot| {
                        if let Some((obs, _)) = slot.take() {
                            obs.disconnect();
                        }
                    });
                }
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let _ = guard_active.try_set(false);
                }
            });
        });

        #[cfg(target_arch = "wasm32")]
        {
            // Attach inside an Effect (after `<main id="main-content">` is mounted into `document`)
            // so cold initial loads like `/music` also capture scroll offsets.
            let listeners_slot = StoredValue::new_local(Vec::<gloo_events::EventListener>::new());
            let key_listen = route_key;
            let attach_listeners = move || -> bool {
                if listeners_slot
                    .try_with_value(|v| !v.is_empty())
                    .unwrap_or(true)
                {
                    return true;
                }
                let Some(main_el) = main_scroll_el() else {
                    return false;
                };
                let mut attached = Vec::with_capacity(5);

                let mark_user_input = move || {
                    let _ = user_scrolled.try_set(true);
                    let _ = guard_active.try_set(false);
                };

                // 1. Wheel input on main scroll container
                let wheel_l = gloo_events::EventListener::new(&main_el, "wheel", move |_| {
                    mark_user_input();
                });
                attached.push(wheel_l);

                // 2. Touch drag on main scroll container
                let touch_l = gloo_events::EventListener::new(&main_el, "touchmove", move |_| {
                    mark_user_input();
                });
                attached.push(touch_l);

                // 3. Pointerdown in scrollbar area of main scroll container
                let ptr_l = gloo_events::EventListener::new(&main_el, "pointerdown", move |ev| {
                    let Ok(pe) =
                        wasm_bindgen::JsCast::dyn_ref::<web_sys::PointerEvent>(ev).ok_or(())
                    else {
                        return;
                    };
                    let Some(el) = main_scroll_el() else {
                        return;
                    };
                    let rect = el.get_bounding_client_rect();
                    if is_scrollbar_pointer_hit(
                        f64::from(pe.client_x()),
                        f64::from(pe.client_y()),
                        rect.left(),
                        rect.top(),
                        rect.right(),
                        rect.bottom(),
                        f64::from(el.client_width()),
                        f64::from(el.client_height()),
                        f64::from(el.scroll_width()),
                        f64::from(el.scroll_height()),
                    ) {
                        mark_user_input();
                    }
                });
                attached.push(ptr_l);

                // 4. Scroll keys on window (ignoring text inputs)
                if let Some(win) = web_sys::window() {
                    let key_l = gloo_events::EventListener::new(&win, "keydown", move |ev| {
                        let Some(ke) = wasm_bindgen::JsCast::dyn_ref::<web_sys::KeyboardEvent>(ev)
                        else {
                            return;
                        };
                        if !is_scroll_key(&ke.key()) {
                            return;
                        }
                        let in_input = ke
                            .target()
                            .and_then(|t| {
                                wasm_bindgen::JsCast::dyn_into::<web_sys::Element>(t).ok()
                            })
                            .is_some_and(|el| {
                                matches!(
                                    el.tag_name().to_ascii_uppercase().as_str(),
                                    "INPUT" | "TEXTAREA" | "SELECT"
                                ) || wasm_bindgen::JsCast::dyn_ref::<web_sys::HtmlElement>(&el)
                                    .is_some_and(|h| h.is_content_editable())
                            });
                        if !in_input {
                            mark_user_input();
                        }
                    });
                    attached.push(key_l);
                }

                // 5. Scroll listener: ignores & reverts browser scroll-anchoring during restore guard
                let kl = key_listen.clone();
                let scroll_l = gloo_events::EventListener::new(&main_el, "scroll", move |_| {
                    if !current_route_matches(&kl) {
                        return;
                    }
                    let Some(el) = main_scroll_el() else {
                        return;
                    };
                    if guard_active.try_get_untracked().unwrap_or(false)
                        && !user_scrolled.try_get_untracked().unwrap_or(false)
                    {
                        let want = saved_target.try_get_untracked().unwrap_or(0.0);
                        if want > 0.5 && (f64::from(el.scroll_top()) - want).abs() > 1.0 {
                            el.set_scroll_top(want.round() as i32);
                        }
                        return;
                    }
                    cache.save_scroll_top(&kl, f64::from(el.scroll_top()));
                });
                attached.push(scroll_l);

                let _ = listeners_slot.try_set_value(attached);
                true
            };
            Effect::new(move |_| {
                if !attach_listeners() {
                    let retry = attach_listeners.clone();
                    spawn_local(async move {
                        gloo_timers::future::TimeoutFuture::new(16).await;
                        let _ = retry();
                    });
                }
            });
            on_cleanup(move || {
                let _ = guard_active.try_set(false);
                let _ = listeners_slot.try_update_value(Vec::clear);
                let _ = resize_obs_slot.try_update_value(|slot| {
                    if let Some((obs, _)) = slot.take() {
                        obs.disconnect();
                    }
                });
            });
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = (route_key, user_scrolled, saved_target);
        }
    }

    /// Reactive browser online/offline state.
    pub(crate) fn use_online_signal() -> RwSignal<bool> {
        let initial = web_sys::window()
            .map(|w| w.navigator().on_line())
            .unwrap_or(true);
        let online = RwSignal::new(initial);
        let on_h = window_event_listener(leptos::ev::online, move |_| {
            let _ = online.try_set(true);
        });
        let off_h = window_event_listener(leptos::ev::offline, move |_| {
            let _ = online.try_set(false);
        });
        on_cleanup(move || {
            on_h.remove();
            off_h.remove();
        });
        online
    }

    pub(crate) fn classify_error_message(err: &ApiErr, is_online: bool) -> String {
        if !is_online || err.status == 0 {
            "Check your connection and try again.".to_string()
        } else if err.status == 429 {
            "Too many requests right now. Wait a moment and try again.".to_string()
        } else if err.status == 404 || err.code.eq_ignore_ascii_case("not_found") {
            let msg = err.message.trim();
            if msg.is_empty() {
                "Not found.".to_string()
            } else if is_not_found_error(msg) {
                msg.to_string()
            } else {
                format!("Not found: {msg}")
            }
        } else {
            err.message.clone()
        }
    }

    pub(crate) fn is_not_found_error(msg: &str) -> bool {
        let lower = msg.to_ascii_lowercase();
        lower.contains("not found")
            || lower.contains("doesn't exist")
            || lower.contains("does not exist")
            || lower.contains("no longer available")
    }

    pub(crate) fn not_found_copy(
        entity_kind: Option<&str>,
        message: &str,
    ) -> (&'static str, &'static str, IconName) {
        let lower = message.to_ascii_lowercase();
        let kind = entity_kind.unwrap_or_else(|| {
            if lower.contains("album") {
                "album"
            } else if lower.contains("artist") {
                "artist"
            } else if lower.contains("song") || lower.contains("track") {
                "song"
            } else if lower.contains("playlist") {
                "playlist"
            } else {
                "page"
            }
        });
        match kind {
            "album" => (
                "Album unavailable",
                "This album is no longer available.",
                IconName::Disc3,
            ),
            "artist" => (
                "Artist unavailable",
                "This artist is no longer available.",
                IconName::Mic2,
            ),
            "song" | "track" => (
                "Song unavailable",
                "This song is no longer available.",
                IconName::Music,
            ),
            "playlist" => (
                "Playlist unavailable",
                "This playlist is no longer available.",
                IconName::ListMusic,
            ),
            _ => (
                "Page unavailable",
                "This page is no longer available.",
                IconName::Music,
            ),
        }
    }

    /// What a page shows when its content did not load: offline, gone, or failed. Back online, it
    /// tries again by itself.
    #[component]
    pub(crate) fn BrowseErrorView(
        message: String,
        online: RwSignal<bool>,
        on_retry: Callback<()>,
        #[prop(optional)] entity_kind: Option<&'static str>,
    ) -> impl IntoView {
        let app = crate::app();
        let what = match entity_kind {
            Some("album") => "this album",
            Some("artist") => "this artist",
            Some("song" | "track") => "this song",
            Some("playlist") => "this playlist",
            Some("search") => "the search results",
            _ => "this page",
        };
        Effect::new(move |was: Option<bool>| {
            let now = online.get();
            if now && was == Some(false) {
                on_retry.run(());
            }
            now
        });
        view! {
            {move || if !online.get() {
                view! { <MusicOffline /> }.into_any()
            } else if is_not_found_error(&message) {
                let (title, hint, icon) = not_found_copy(entity_kind, &message);
                view! {
                    <MusicEmptyState icon=icon title=title hint=hint>
                        <a
                            href="/music/search"
                            class="af-v2-btn-primary"
                            on:click=crate::pages::tube_views::go(app, "/music/search".to_string())
                        >
                            "Search Music"
                        </a>
                    </MusicEmptyState>
                }.into_any()
            } else {
                view! {
                    <MusicLoadFailed what=what message=message.clone() on_retry=on_retry />
                }.into_any()
            }}
        }
    }

    // -- Live playing-state selectors ----------------------------------------------------------

    pub(crate) fn is_track_current(music: Option<MusicUiContext>, track_ref: &str) -> bool {
        let Some(m) = music else {
            return false;
        };
        m.queue.with(|q| {
            q.current
                .and_then(|c| q.items.get(c as usize))
                .is_some_and(|e| e.track.track_ref == track_ref)
        })
    }

    pub(crate) fn is_artist_current(music: Option<MusicUiContext>, artist_id: &str) -> bool {
        let Some(m) = music else {
            return false;
        };
        let src_artist = format!("artist:{artist_id}");
        let src_station = format!("station:artist:{artist_id}");
        m.queue.with(|q| {
            q.current
                .and_then(|c| q.items.get(c as usize))
                .is_some_and(|e| {
                    e.source == src_artist
                        || e.source == src_station
                        || e.track
                            .artists
                            .iter()
                            .any(|a| a.id.as_deref() == Some(artist_id))
                })
        })
    }

    /// True while the current song was started from `source` (`"playlist:…"`, `"mix:…"`).
    pub(crate) fn is_source_current(music: Option<MusicUiContext>, source: &str) -> bool {
        let Some(m) = music else {
            return false;
        };
        m.queue.with(|q| {
            q.current
                .and_then(|c| q.items.get(c as usize))
                .is_some_and(|e| e.source == source)
        })
    }

    pub(crate) fn is_playlist_current(music: Option<MusicUiContext>, playlist_id: &str) -> bool {
        is_source_current(music, &format!("playlist:{playlist_id}"))
    }

    pub(crate) fn is_station_current(music: Option<MusicUiContext>, station_id: &str) -> bool {
        is_source_current(music, &format!("station:{station_id}"))
    }

    // -- Long-press + right-click context menu coordination ------------------------------------

    pub(crate) fn open_menu_key(music: Option<MusicUiContext>, key: String) {
        if let Some(m) = music {
            m.open_track_menu.set(Some(key));
        }
    }

    pub(crate) fn toggle_menu_key(music: Option<MusicUiContext>, key: String) {
        if let Some(m) = music {
            m.open_track_menu.update(|cur| {
                if cur.as_deref() == Some(key.as_str()) {
                    *cur = None;
                } else {
                    *cur = Some(key);
                }
            });
        }
    }

    #[derive(Clone, Copy)]
    pub(crate) struct LongPressState {
        music: Option<MusicUiContext>,
        seq: RwSignal<u64>,
        start_x: RwSignal<f64>,
        start_y: RwSignal<f64>,
        triggered: RwSignal<bool>,
    }

    impl LongPressState {
        pub fn new(music: Option<MusicUiContext>) -> Self {
            Self {
                music,
                seq: RwSignal::new(0),
                start_x: RwSignal::new(0.0),
                start_y: RwSignal::new(0.0),
                triggered: RwSignal::new(false),
            }
        }

        pub fn on_pointer_down(&self, ev: &web_sys::PointerEvent, menu_key: String) {
            // Any new press (including tapping an item in an already-open menu) ends the
            // prior long-press click-swallow guard so intentional follow-up taps work.
            self.triggered.set(false);
            if ev.pointer_type() != "touch" && ev.pointer_type() != "pen" {
                return;
            }
            if event_within(ev, "[data-mu-track-menu]") {
                return;
            }
            let next_seq = self.seq.get_untracked().wrapping_add(1);
            self.seq.set(next_seq);
            self.start_x.set(f64::from(ev.client_x()));
            self.start_y.set(f64::from(ev.client_y()));
            let seq_sig = self.seq;
            let trig_sig = self.triggered;
            let music = self.music;
            spawn_local(async move {
                gloo_timers::future::TimeoutFuture::new(LONG_PRESS_MS).await;
                if seq_sig.try_get_untracked() == Some(next_seq) {
                    let _ = trig_sig.try_set(true);
                    open_menu_key(music, menu_key);
                }
            });
        }

        pub fn on_pointer_move(&self, ev: &web_sys::PointerEvent) {
            if ev.pointer_type() != "touch" && ev.pointer_type() != "pen" {
                return;
            }
            let dx = f64::from(ev.client_x()) - self.start_x.get_untracked();
            let dy = f64::from(ev.client_y()) - self.start_y.get_untracked();
            if dx.hypot(dy) > LONG_PRESS_MOVE_PX {
                self.cancel();
            }
        }

        pub fn cancel(&self) {
            let next_seq = self
                .seq
                .try_update(|s| {
                    *s = s.wrapping_add(1);
                    *s
                })
                .unwrap_or(0);
            if self.triggered.try_get_untracked().unwrap_or(false) {
                let seq_sig = self.seq;
                let trig_sig = self.triggered;
                spawn_local(async move {
                    gloo_timers::future::TimeoutFuture::new(LONG_PRESS_SWALLOW_RESET_MS).await;
                    if seq_sig.try_get_untracked() == Some(next_seq) {
                        let _ = trig_sig.try_set(false);
                    }
                });
            }
        }

        pub fn swallow_click_if_triggered(&self, ev: &web_sys::MouseEvent) -> bool {
            if self.triggered.try_get_untracked().unwrap_or(false) {
                let _ = self.triggered.try_set(false);
                ev.prevent_default();
                ev.stop_propagation();
                ev.stop_immediate_propagation();
                true
            } else {
                false
            }
        }
    }

    /// Wraps the shared `<TrackRow>` to add right-click (desktop) and long-press (phone)
    /// gestures opening the exact shared `<TrackMenu>` via `MusicUiContext::open_track_menu`.
    #[component]
    pub(crate) fn BrowseTrackWrap(
        track: MusicTrack,
        #[prop(optional)] index: Option<u32>,
        #[prop(default = true)] show_art: bool,
        #[prop(default = true)] show_album: bool,
        #[prop(default = true)] show_artist: bool,
        #[prop(optional)] show_in_library_mark: bool,
        #[prop(optional, into)] queue_tracks: Option<Arc<Vec<MusicTrack>>>,
        #[prop(default = 0)] queue_index: usize,
        #[prop(default = "track".to_string(), into)] queue_source: String,
        #[prop(into)] menu_key: String,
        #[prop(optional)] popular: bool,
        #[prop(optional)] reserve_popular_gutter: bool,
        #[prop(default = None)] rank: Option<u32>,
        #[prop(optional)] show_radio_btn: bool,
        #[prop(optional)] album_line: bool,
        #[prop(optional)] on_state_change: Option<Callback<MusicTrack>>,
    ) -> impl IntoView {
        let music = music_ctx();
        let lp = LongPressState::new(music);
        let mk_ctx = menu_key.clone();
        let mk_lp = menu_key.clone();
        let show_pop_gutter = popular || reserve_popular_gutter;

        view! {
            <div
                class=move || {
                    let mut c = String::from("mu-br-track-wrap");
                    if show_pop_gutter {
                        c.push_str(" mu-br-track-wrap--popular");
                    }
                    if rank.is_some() {
                        c.push_str(" mu-br-track-wrap--ranked");
                    }
                    if show_radio_btn {
                        c.push_str(" mu-br-track-wrap--radio");
                    }
                    c
                }
                on:contextmenu=move |ev: web_sys::MouseEvent| {
                    ev.prevent_default();
                    open_menu_key(music, mk_ctx.clone());
                }
                on:pointerdown=move |ev: web_sys::PointerEvent| {
                    lp.on_pointer_down(&ev, mk_lp.clone());
                }
                on:pointermove=move |ev: web_sys::PointerEvent| lp.on_pointer_move(&ev)
                on:pointerup=move |_| lp.cancel()
                on:pointercancel=move |_| lp.cancel()
                on:click:capture=move |ev: web_sys::MouseEvent| {
                    lp.swallow_click_if_triggered(&ev);
                }
            >
                {rank.map(|r| view! {
                    <span class="mu-br-chart-rank" aria-label=format!("Rank {r}")>{r}</span>
                })}
                {show_pop_gutter.then(|| {
                    if popular {
                        view! {
                            <span
                                class="mu-br-pop-mark"
                                title="Popular track"
                                aria-label="Popular"
                            >
                                <Icon name=IconName::Star class="mu-br-pop-icon" />
                            </span>
                        }.into_any()
                    } else {
                        view! {
                            <span class="mu-br-pop-mark" aria-hidden="true"></span>
                        }.into_any()
                    }
                })}
                <div class="mu-br-track-slot">
                    {TrackRow(TrackRowProps {
                        track,
                        index,
                        show_art,
                        show_album,
                        show_artist,
                        album_line,
                        mark_current: true,
                        stat: None,
                        show_in_library_mark,
                        show_radio_btn,
                        queue_tracks,
                        queue_index,
                        queue_source,
                        menu_key,
                        on_add_to_playlist: None,
                        on_get_info: None,
                        on_replace: None,
                        on_state_change,
                    })}
                </div>
            </div>
        }
    }

    /// Entity target for the shared browse context menu (Albums, Artists, Playlists, Stations, Videos).
    #[derive(Clone, Debug)]
    pub(crate) enum BrowseEntity {
        Album(MusicAlbumSummary),
        Artist(MusicArtistSummary),
        Playlist(MusicPlaylistSummary),
        Station(MusicStation),
        Video(MusicTrack),
    }

    impl BrowseEntity {
        pub fn aria_label(&self) -> String {
            match self {
                Self::Album(a) => format!("More actions for album {}", a.title),
                Self::Artist(a) => format!("More actions for artist {}", a.name),
                Self::Playlist(p) => format!("More actions for playlist {}", p.title),
                Self::Station(s) => format!("More actions for station {}", s.title),
                Self::Video(v) => format!("More actions for video {}", v.title),
            }
        }

        pub fn menu_aria_label(&self) -> &'static str {
            match self {
                Self::Album(_) => "Album actions",
                Self::Artist(_) => "Artist actions",
                Self::Playlist(_) => "Playlist actions",
                Self::Station(_) => "Station actions",
                Self::Video(_) => "Music video actions",
            }
        }

        pub fn sheet_title(&self) -> String {
            match self {
                Self::Album(a) => a.title.clone(),
                Self::Artist(a) => a.name.clone(),
                Self::Playlist(p) => p.title.clone(),
                Self::Station(s) => s.title.clone(),
                Self::Video(v) => v.title.clone(),
            }
        }

        pub fn sheet_subtitle(&self) -> String {
            match self {
                Self::Album(a) => {
                    let artists = a
                        .artists
                        .iter()
                        .map(|ar| ar.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    if artists.is_empty() {
                        "Album".to_string()
                    } else {
                        artists
                    }
                }
                Self::Artist(a) => normalize_artist_subtitle(a.subtitle.as_deref())
                    .unwrap_or_else(|| "Artist".to_string()),
                Self::Playlist(p) => p.owner.clone().unwrap_or_else(|| "Playlist".to_string()),
                Self::Station(_) => "Station".to_string(),
                Self::Video(v) => v.artist_display(),
            }
        }
    }

    async fn fetch_playlist_tracks(pl: &MusicPlaylistSummary) -> Result<Vec<MusicTrack>, ApiErr> {
        let enc = encode_uri_component(&pl.id);
        match pl.source {
            MusicPlaylistSource::Ytm => {
                let url = format!("/api/hub/music/playlists/ytm/{enc}");
                let page = api_get::<MusicPlaylistPage>(&url).await?;
                Ok(page.items.into_iter().map(|i| i.track).collect())
            }
            MusicPlaylistSource::Local => {
                let mut all = Vec::new();
                let mut cursor: Option<String> = None;
                for _ in 0..10 {
                    let url = match &cursor {
                        Some(c) => format!(
                            "/api/hub/music/playlists/{enc}?limit=1000&cursor={}",
                            encode_uri_component(c)
                        ),
                        None => format!("/api/hub/music/playlists/{enc}?limit=1000"),
                    };
                    let page = api_get::<MusicPlaylistPage>(&url).await?;
                    all.extend(page.items.into_iter().map(|i| i.track));
                    match page.next_cursor {
                        Some(next) if !next.is_empty() => cursor = Some(next),
                        _ => break,
                    }
                }
                Ok(all)
            }
        }
    }

    /// Context menu popover for Albums, Artists, Playlists, Stations, and Videos,
    /// sharing `MusicUiContext::open_track_menu` and `.mh-popover .mu-track-menu` styling.
    #[component]
    pub(crate) fn BrowseEntityMenu(
        entity: BrowseEntity,
        #[prop(into)] menu_key: String,
        #[prop(optional)] button_class: String,
        #[prop(optional)] on_album_updated: Option<Callback<MusicAlbumSummary>>,
        #[prop(optional)] on_artist_updated: Option<Callback<MusicArtistSummary>>,
    ) -> impl IntoView {
        let app = crate::app();
        let music = music_ctx();
        let key_cmp = menu_key.clone();
        let is_open = Memo::new(move |_| {
            music.is_some_and(|m| {
                m.open_track_menu
                    .with(|cur| cur.as_deref() == Some(key_cmp.as_str()))
            })
        });

        let tube_allowed = Memo::new(move |_| {
            app.session
                .with(|s| s.as_ref().is_some_and(|sess| sess.tube.allowed))
        });

        let busy = RwSignal::new(false);
        let placement = RwSignal::new(MenuPlacement::default());
        let trigger_ref = NodeRef::<leptos::html::Button>::new();
        let entity_in_lib = RwSignal::new(match &entity {
            BrowseEntity::Album(a) => a.in_library,
            BrowseEntity::Artist(a) => a.in_library,
            _ => false,
        });
        let entity_fav = RwSignal::new(match &entity {
            BrowseEntity::Album(a) => a.favorite,
            BrowseEntity::Artist(a) => a.favorite,
            _ => false,
        });

        let close_menu = move || {
            if let Some(m) = music {
                let _ = m.open_track_menu.try_set(None);
            }
        };

        Effect::new(move |prev: Option<bool>| {
            let open = is_open.get();
            if open && prev != Some(true) {
                if let Some(btn) = trigger_ref.get_untracked() {
                    placement.set(menu_placement(&btn));
                }
            }
            open
        });

        let aria_label = entity.aria_label();
        let entity_val = StoredValue::new(entity);
        let key_toggle = menu_key.clone();
        let key_keydown = menu_key;
        let btn_cls = if button_class.is_empty() {
            "af-v2-icon-btn mu-br-card-menu-btn".to_string()
        } else {
            format!("af-v2-icon-btn mu-br-card-menu-btn {button_class}")
        };

        view! {
            <div
                class="mu-menu-wrap mu-br-entity-menu"
                data-mu-track-menu="1"
            >
                <button
                    node_ref=trigger_ref
                    type="button"
                    class=btn_cls
                    data-variant="ghost"
                    aria-haspopup="menu"
                    aria-expanded=move || is_open.get().to_string()
                    aria-label=aria_label
                    on:click=move |ev| {
                        ev.stop_propagation();
                        toggle_menu_key(music, key_toggle.clone());
                    }
                    on:keydown=move |ev: web_sys::KeyboardEvent| {
                        if matches!(ev.key().as_str(), "ArrowDown" | "ArrowUp")
                            && !is_open.get_untracked()
                        {
                            ev.prevent_default();
                            ev.stop_propagation();
                            open_menu_key(music, key_keydown.clone());
                        }
                    }
                >
                    <Icon name=IconName::MoreHorizontal class="af-icon--sm" />
                </button>

                <Show when=move || is_open.get()>
                    {move || {
                        let e0 = entity_val.get_value();
                        view! {
                            <MenuSheetPortal
                                placement=placement.into()
                                trigger_ref=trigger_ref
                                title=e0.sheet_title()
                                subtitle=e0.sheet_subtitle()
                                aria_label=e0.menu_aria_label()
                                on_close=Callback::new(move |()| close_menu())
                            >
                                {move || {
                                    let entity_now = entity_val.get_value();
                                    let cur_path = app.path.get();
                                    match entity_now {
                        BrowseEntity::Album(alb) => {
                            let id_play = alb.id.clone();
                            let id_shuf = alb.id.clone();
                            let id_next = alb.id.clone();
                            let id_last = alb.id.clone();
                            let id_pl = alb.id.clone();
                            let id_stn = alb.id.clone();
                            let id_lib = alb.id.clone();
                            let id_fav = alb.id.clone();
                            let alb_lib = alb.clone();
                            let alb_fav = alb.clone();
                            let alb_share = alb.clone();
                            let primary_artist_id = alb
                                .artists
                                .first()
                                .and_then(|a| a.id.clone())
                                .filter(|aid| !is_on_artist_page(&cur_path, aid));
                            let href = format!("/music/album/{}", encode_uri_component(&alb.id));
                            view! {
                                <>
                                    <button
                                        type="button"
                                        class="mh-menu-item"
                                        role="menuitem"
                                        on:click=move |ev| {
                                            ev.stop_propagation();
                                            close_menu();
                                            let Some(m) = music else {
                                                return;
                                            };
                                            let id = id_play.clone();
                                            let ticket = m.unlock_for_upcoming_play();
                                            spawn_local(async move {
                                                let url = format!("/api/hub/music/albums/{}", encode_uri_component(&id));
                                                let res = api_get::<MusicAlbumPage>(&url).await;
                                                if !m.is_play_wanted(ticket) {
                                                    return;
                                                }
                                                match res {
                                                    Ok(p) => {
                                                        m.play_now(p.tracks, 0, format!("album:{id}"));
                                                    }
                                                    Err(e) => {
                                                        app.show_toast("bad", &e.message);
                                                    }
                                                }
                                            });
                                        }
                                    >
                                        <Icon name=IconName::Play class="af-icon--sm" />
                                        <span>"Play Album"</span>
                                    </button>
                                    <button
                                        type="button"
                                        class="mh-menu-item"
                                        role="menuitem"
                                        on:click=move |ev| {
                                            ev.stop_propagation();
                                            close_menu();
                                            let Some(m) = music else {
                                                return;
                                            };
                                            let id = id_shuf.clone();
                                            let ticket = m.unlock_for_upcoming_play();
                                            spawn_local(async move {
                                                let url = format!("/api/hub/music/albums/{}", encode_uri_component(&id));
                                                let res = api_get::<MusicAlbumPage>(&url).await;
                                                if !m.is_play_wanted(ticket) {
                                                    return;
                                                }
                                                match res {
                                                    Ok(p) => {
                                                        m.shuffle_play(p.tracks, format!("album:{id}"));
                                                    }
                                                    Err(e) => {
                                                        app.show_toast("bad", &e.message);
                                                    }
                                                }
                                            });
                                        }
                                    >
                                        <Icon name=IconName::Shuffle class="af-icon--sm" />
                                        <span>"Shuffle"</span>
                                    </button>
                                    <button
                                        type="button"
                                        class="mh-menu-item"
                                        role="menuitem"
                                        on:click=move |ev| {
                                            ev.stop_propagation();
                                            close_menu();
                                            let id = id_next.clone();
                                            spawn_local(async move {
                                                let url = format!("/api/hub/music/albums/{}", encode_uri_component(&id));
                                                match api_get::<MusicAlbumPage>(&url).await {
                                                    Ok(p) => {
                                                        if let Some(m) = music {
                                                            m.play_next(p.tracks);
                                                        }
                                                    }
                                                    Err(e) => app.show_toast("bad", &e.message),
                                                }
                                            });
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
                                            let id = id_last.clone();
                                            spawn_local(async move {
                                                let url = format!("/api/hub/music/albums/{}", encode_uri_component(&id));
                                                match api_get::<MusicAlbumPage>(&url).await {
                                                    Ok(p) => {
                                                        if let Some(m) = music {
                                                            m.play_last(p.tracks);
                                                        }
                                                    }
                                                    Err(e) => app.show_toast("bad", &e.message),
                                                }
                                            });
                                        }
                                    >
                                        <Icon name=IconName::ListEnd class="af-icon--sm" />
                                        <span>"Play Last"</span>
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
                                            let removing = entity_in_lib.get_untracked();
                                            let id = id_lib.clone();
                                            let mut updated = alb_lib.clone();
                                            busy.set(true);
                                            spawn_local(async move {
                                                let url = format!("/api/hub/music/library/albums/{}", encode_uri_component(&id));
                                                let res = if removing {
                                                    api_delete::<serde_json::Value>(&url).await.map(|_| ())
                                                } else {
                                                    api_put::<serde_json::Value, MusicAlbumPage>(&url, &serde_json::json!({}))
                                                        .await
                                                        .map(|_| ())
                                                };
                                                let _ = busy.try_set(false);
                                                match res {
                                                    Ok(()) => {
                                                        let _ = entity_in_lib.try_set(!removing);
                                                        updated.in_library = !removing;
                                                        if let Some(cb) = on_album_updated {
                                                            let _ = cb.try_run(updated);
                                                        }
                                                        app.show_toast(
                                                            "ok",
                                                            if removing { "Removed album from Library." } else { "Added album to Library." },
                                                        );
                                                    }
                                                    Err(e) => app.show_toast("bad", &e.message),
                                                }
                                            });
                                        }
                                    >
                                        {move || if entity_in_lib.get() {
                                            view! { <Icon name=IconName::Trash2 class="af-icon--sm" /> }.into_any()
                                        } else {
                                            view! { <Icon name=IconName::Plus class="af-icon--sm" /> }.into_any()
                                        }}
                                        <span>{move || if entity_in_lib.get() { "Remove from Library" } else { "Add to Library" }}</span>
                                    </button>
                                    <button
                                        type="button"
                                        class="mh-menu-item"
                                        role="menuitem"
                                        disabled=move || busy.get()
                                        on:click=move |ev| {
                                            ev.stop_propagation();
                                            close_menu();
                                            let next = !entity_fav.get_untracked();
                                            let id = id_fav.clone();
                                            let mut updated = alb_fav.clone();
                                            busy.set(true);
                                            spawn_local(async move {
                                                let url = format!("/api/hub/music/albums/{}/favorite", encode_uri_component(&id));
                                                let res = api_put::<MusicEntityFavoriteRequest, MusicAlbumSummary>(
                                                    &url,
                                                    &MusicEntityFavoriteRequest { favorite: next },
                                                ).await;
                                                let _ = busy.try_set(false);
                                                match res {
                                                    Ok(server_alb) => {
                                                        let _ = entity_fav.try_set(server_alb.favorite);
                                                        let _ = entity_in_lib.try_set(server_alb.in_library);
                                                        updated.favorite = server_alb.favorite;
                                                        updated.in_library = server_alb.in_library;
                                                        if let Some(cb) = on_album_updated {
                                                            let _ = cb.try_run(updated);
                                                        }
                                                        app.show_toast(
                                                            "ok",
                                                            if next { "Added to Favorites." } else { "Removed from Favorites." },
                                                        );
                                                    }
                                                    Err(e) => app.show_toast("bad", &e.message),
                                                }
                                            });
                                        }
                                    >
                                        {move || {
                                            let name = if entity_fav.get() { IconName::HeartOff } else { IconName::Heart };
                                            view! { <Icon name=name class="af-icon--sm" /> }
                                        }}
                                        <span>{move || if entity_fav.get() { "Undo Favorite" } else { "Favorite" }}</span>
                                    </button>
                                    <button
                                        type="button"
                                        class="mh-menu-item"
                                        role="menuitem"
                                        on:click=move |ev| {
                                            ev.stop_propagation();
                                            close_menu();
                                            let id = id_pl.clone();
                                            spawn_local(async move {
                                                let url = format!("/api/hub/music/albums/{}", encode_uri_component(&id));
                                                match api_get::<MusicAlbumPage>(&url).await {
                                                    Ok(p) if p.tracks.is_empty() => {
                                                        app.show_toast("warn", "No songs to add from this album.");
                                                    }
                                                    Ok(p) => {
                                                        if let Some(m) = music {
                                                            m.open_add_to_playlist(p.tracks);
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
                                        on:click=move |ev| {
                                            ev.stop_propagation();
                                            close_menu();
                                            if let Some(m) = music {
                                                m.start_station(MusicStationSeed::Album(id_stn.clone()));
                                            }
                                        }
                                    >
                                        <Icon name=IconName::Radio class="af-icon--sm" />
                                        <span>"Start Station"</span>
                                    </button>
                                    <div class="mh-menu-divider" role="separator"></div>
                                    <a
                                        href=href.clone()
                                        class="mh-menu-item"
                                        role="menuitem"
                                        on:click=move |ev| {
                                            ev.stop_propagation();
                                            close_menu();
                                            if crate::pages::tube_views::is_plain_click(&ev) {
                                                ev.prevent_default();
                                                navigate_from_menu(&app, &href);
                                            }
                                        }
                                    >
                                        <Icon name=IconName::Disc3 class="af-icon--sm" />
                                        <span>"View Album"</span>
                                    </a>
                                    {primary_artist_id.map(|aid| {
                                        let artist_href = format!("/music/artist/{}", encode_uri_component(&aid));
                                        let artist_href_click = artist_href.clone();
                                        view! {
                                            <a
                                                href=artist_href
                                                class="mh-menu-item"
                                                role="menuitem"
                                                on:click=move |ev| {
                                                    ev.stop_propagation();
                                                    close_menu();
                                                    if crate::pages::tube_views::is_plain_click(&ev) {
                                                        ev.prevent_default();
                                                        navigate_from_menu(&app, &artist_href_click);
                                                    }
                                                }
                                            >
                                                <Icon name=IconName::Mic2 class="af-icon--sm" />
                                                <span>"Go to Artist"</span>
                                            </a>
                                        }
                                    })}
                                    <button
                                        type="button"
                                        class="mh-menu-item"
                                        role="menuitem"
                                        on:click=move |ev| {
                                            ev.stop_propagation();
                                            close_menu();
                                            let sub = alb_share
                                                .artists
                                                .iter()
                                                .map(|a| a.name.as_str())
                                                .collect::<Vec<_>>()
                                                .join(", ");
                                            let media_ref = MediaRef {
                                                item_id: music_chat_media_id("album", &alb_share.id),
                                                title: alb_share.title.clone(),
                                                kind: MediaKind::Music,
                                                subtitle: (!sub.is_empty()).then_some(sub),
                                                year: alb_share.year.map(u32::from),
                                                tmdb_id: None,
                                            };
                                            app.open_discuss_with_media_ref_and_body(media_ref, None);
                                        }
                                    >
                                        <Icon name=IconName::Share2 class="af-icon--sm" />
                                        <span>"Share to Chat"</span>
                                    </button>
                                </>
                            }.into_any()
                        }
                        BrowseEntity::Artist(art) => {
                            let id_play = art.id.clone();
                            let id_stn = art.id.clone();
                            let id_lib = art.id.clone();
                            let id_fav = art.id.clone();
                            let art_lib = art.clone();
                            let art_fav = art.clone();
                            let art_share = art.clone();
                            let href = format!("/music/artist/{}", encode_uri_component(&art.id));
                            view! {
                                <>
                                    <button
                                        type="button"
                                        class="mh-menu-item"
                                        role="menuitem"
                                        on:click=move |ev| {
                                            ev.stop_propagation();
                                            close_menu();
                                            if let Some(m) = music {
                                                play_artist_top_songs(app, m, id_play.clone());
                                            }
                                        }
                                    >
                                        <Icon name=IconName::Play class="af-icon--sm" />
                                        <span>"Play Top Songs"</span>
                                    </button>
                                    <button
                                        type="button"
                                        class="mh-menu-item"
                                        role="menuitem"
                                        on:click=move |ev| {
                                            ev.stop_propagation();
                                            close_menu();
                                            if let Some(m) = music {
                                                m.start_station(MusicStationSeed::Artist(id_stn.clone()));
                                            }
                                        }
                                    >
                                        <Icon name=IconName::Radio class="af-icon--sm" />
                                        <span>"Start Artist Station"</span>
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
                                            let removing = entity_in_lib.get_untracked();
                                            let id = id_lib.clone();
                                            let mut updated = art_lib.clone();
                                            busy.set(true);
                                            spawn_local(async move {
                                                let url = format!("/api/hub/music/library/artists/{}", encode_uri_component(&id));
                                                let res = if removing {
                                                    api_delete::<serde_json::Value>(&url).await.map(|_| ())
                                                } else {
                                                    api_put::<serde_json::Value, MusicArtistSummary>(&url, &serde_json::json!({}))
                                                        .await
                                                        .map(|_| ())
                                                };
                                                let _ = busy.try_set(false);
                                                match res {
                                                    Ok(()) => {
                                                        let _ = entity_in_lib.try_set(!removing);
                                                        updated.in_library = !removing;
                                                        if let Some(cb) = on_artist_updated {
                                                            let _ = cb.try_run(updated);
                                                        }
                                                        app.show_toast(
                                                            "ok",
                                                            if removing { "Removed artist from Library." } else { "Added artist to Library." },
                                                        );
                                                    }
                                                    Err(e) => app.show_toast("bad", &e.message),
                                                }
                                            });
                                        }
                                    >
                                        {move || if entity_in_lib.get() {
                                            view! { <Icon name=IconName::Trash2 class="af-icon--sm" /> }.into_any()
                                        } else {
                                            view! { <Icon name=IconName::Plus class="af-icon--sm" /> }.into_any()
                                        }}
                                        <span>{move || if entity_in_lib.get() { "Remove from Library" } else { "Add to Library" }}</span>
                                    </button>
                                    <button
                                        type="button"
                                        class="mh-menu-item"
                                        role="menuitem"
                                        disabled=move || busy.get()
                                        on:click=move |ev| {
                                            ev.stop_propagation();
                                            close_menu();
                                            let next = !entity_fav.get_untracked();
                                            let id = id_fav.clone();
                                            let mut updated = art_fav.clone();
                                            busy.set(true);
                                            spawn_local(async move {
                                                let url = format!("/api/hub/music/artists/{}/favorite", encode_uri_component(&id));
                                                let res = api_put::<MusicEntityFavoriteRequest, MusicArtistSummary>(
                                                    &url,
                                                    &MusicEntityFavoriteRequest { favorite: next },
                                                ).await;
                                                let _ = busy.try_set(false);
                                                match res {
                                                    Ok(server_art) => {
                                                        let _ = entity_fav.try_set(server_art.favorite);
                                                        let _ = entity_in_lib.try_set(server_art.in_library);
                                                        updated.favorite = server_art.favorite;
                                                        updated.in_library = server_art.in_library;
                                                        if let Some(cb) = on_artist_updated {
                                                            let _ = cb.try_run(updated);
                                                        }
                                                        app.show_toast(
                                                            "ok",
                                                            if next { "Added to Favorites." } else { "Removed from Favorites." },
                                                        );
                                                    }
                                                    Err(e) => app.show_toast("bad", &e.message),
                                                }
                                            });
                                        }
                                    >
                                        {move || {
                                            let name = if entity_fav.get() { IconName::HeartOff } else { IconName::Heart };
                                            view! { <Icon name=name class="af-icon--sm" /> }
                                        }}
                                        <span>{move || if entity_fav.get() { "Undo Favorite" } else { "Favorite" }}</span>
                                    </button>
                                    <a
                                        href=href.clone()
                                        class="mh-menu-item"
                                        role="menuitem"
                                        on:click=move |ev| {
                                            ev.stop_propagation();
                                            close_menu();
                                            if crate::pages::tube_views::is_plain_click(&ev) {
                                                ev.prevent_default();
                                                navigate_from_menu(&app, &href);
                                            }
                                        }
                                    >
                                        <Icon name=IconName::Mic2 class="af-icon--sm" />
                                        <span>"View Artist"</span>
                                    </a>
                                    <button
                                        type="button"
                                        class="mh-menu-item"
                                        role="menuitem"
                                        on:click=move |ev| {
                                            ev.stop_propagation();
                                            close_menu();
                                            let media_ref = MediaRef {
                                                item_id: music_chat_media_id("artist", &art_share.id),
                                                title: art_share.name.clone(),
                                                kind: MediaKind::Music,
                                                subtitle: art_share.subtitle.clone(),
                                                year: None,
                                                tmdb_id: None,
                                            };
                                            app.open_discuss_with_media_ref_and_body(media_ref, None);
                                        }
                                    >
                                        <Icon name=IconName::Share2 class="af-icon--sm" />
                                        <span>"Share to Chat"</span>
                                    </button>
                                </>
                            }.into_any()
                        }
                        BrowseEntity::Playlist(pl) => {
                            let pl_play = pl.clone();
                            let pl_shuf = pl.clone();
                            let pl_next = pl.clone();
                            let pl_add = pl.clone();
                            let pl_share = pl.clone();
                            let href = format!("/music/playlist/{}", encode_uri_component(&pl.id));
                            view! {
                                <>
                                    <button
                                        type="button"
                                        class="mh-menu-item"
                                        role="menuitem"
                                        on:click=move |ev| {
                                            ev.stop_propagation();
                                            close_menu();
                                            let Some(m) = music else {
                                                return;
                                            };
                                            let p = pl_play.clone();
                                            let ticket = m.unlock_for_upcoming_play();
                                            spawn_local(async move {
                                                let res = fetch_playlist_tracks(&p).await;
                                                if !m.is_play_wanted(ticket) {
                                                    return;
                                                }
                                                match res {
                                                    Ok(tracks) => {
                                                        m.play_now(tracks, 0, format!("playlist:{}", p.id));
                                                    }
                                                    Err(e) => {
                                                        app.show_toast("bad", &e.message);
                                                    }
                                                }
                                            });
                                        }
                                    >
                                        <Icon name=IconName::Play class="af-icon--sm" />
                                        <span>"Play Playlist"</span>
                                    </button>
                                    <button
                                        type="button"
                                        class="mh-menu-item"
                                        role="menuitem"
                                        on:click=move |ev| {
                                            ev.stop_propagation();
                                            close_menu();
                                            let Some(m) = music else {
                                                return;
                                            };
                                            let p = pl_shuf.clone();
                                            let ticket = m.unlock_for_upcoming_play();
                                            spawn_local(async move {
                                                let res = fetch_playlist_tracks(&p).await;
                                                if !m.is_play_wanted(ticket) {
                                                    return;
                                                }
                                                match res {
                                                    Ok(tracks) => {
                                                        m.shuffle_play(tracks, format!("playlist:{}", p.id));
                                                    }
                                                    Err(e) => {
                                                        app.show_toast("bad", &e.message);
                                                    }
                                                }
                                            });
                                        }
                                    >
                                        <Icon name=IconName::Shuffle class="af-icon--sm" />
                                        <span>"Shuffle"</span>
                                    </button>
                                    <button
                                        type="button"
                                        class="mh-menu-item"
                                        role="menuitem"
                                        on:click=move |ev| {
                                            ev.stop_propagation();
                                            close_menu();
                                            let p = pl_next.clone();
                                            spawn_local(async move {
                                                match fetch_playlist_tracks(&p).await {
                                                    Ok(tracks) => {
                                                        if let Some(m) = music {
                                                            m.play_next(tracks);
                                                        }
                                                    }
                                                    Err(e) => app.show_toast("bad", &e.message),
                                                }
                                            });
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
                                            let p = pl_add.clone();
                                            spawn_local(async move {
                                                match fetch_playlist_tracks(&p).await {
                                                    Ok(tracks) if tracks.is_empty() => {
                                                        app.show_toast("warn", "No songs to add from this playlist.");
                                                    }
                                                    Ok(tracks) => {
                                                        if let Some(m) = music {
                                                            m.open_add_to_playlist(tracks);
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
                                    <div class="mh-menu-divider" role="separator"></div>
                                    <a
                                        href=href.clone()
                                        class="mh-menu-item"
                                        role="menuitem"
                                        on:click=move |ev| {
                                            ev.stop_propagation();
                                            close_menu();
                                            if crate::pages::tube_views::is_plain_click(&ev) {
                                                ev.prevent_default();
                                                navigate_from_menu(&app, &href);
                                            }
                                        }
                                    >
                                        <Icon name=IconName::ListMusic class="af-icon--sm" />
                                        <span>"Open Playlist"</span>
                                    </a>
                                    <button
                                        type="button"
                                        class="mh-menu-item"
                                        role="menuitem"
                                        on:click=move |ev| {
                                            ev.stop_propagation();
                                            close_menu();
                                            let media_ref = MediaRef {
                                                item_id: music_chat_media_id("playlist", &pl_share.id),
                                                title: pl_share.title.clone(),
                                                kind: MediaKind::Music,
                                                subtitle: pl_share.owner.clone(),
                                                year: None,
                                                tmdb_id: None,
                                            };
                                            app.open_discuss_with_media_ref_and_body(media_ref, None);
                                        }
                                    >
                                        <Icon name=IconName::Share2 class="af-icon--sm" />
                                        <span>"Share to Chat"</span>
                                    </button>
                                </>
                            }.into_any()
                        }
                        BrowseEntity::Station(st) => {
                            let st_id = st.id.clone();
                            let href = format!("/music/station/{}", encode_uri_component(&st.id));
                            view! {
                                <>
                                    <button
                                        type="button"
                                        class="mh-menu-item"
                                        role="menuitem"
                                        on:click=move |ev| {
                                            ev.stop_propagation();
                                            close_menu();
                                            if let Some(m) = music {
                                                m.start_station(MusicStationSeed::Station(st_id.clone()));
                                            }
                                        }
                                    >
                                        <Icon name=IconName::Radio class="af-icon--sm" />
                                        <span>"Play Station"</span>
                                    </button>
                                    <a
                                        href=href.clone()
                                        class="mh-menu-item"
                                        role="menuitem"
                                        on:click=move |ev| {
                                            ev.stop_propagation();
                                            close_menu();
                                            if crate::pages::tube_views::is_plain_click(&ev) {
                                                ev.prevent_default();
                                                navigate_from_menu(&app, &href);
                                            }
                                        }
                                    >
                                        <Icon name=IconName::ExternalLink class="af-icon--sm" />
                                        <span>"Open Station"</span>
                                    </a>
                                </>
                            }.into_any()
                        }
                        BrowseEntity::Video(vid_track) => {
                            let mv_id = video_target_id(&vid_track);
                            let t_play = vid_track.clone();
                            let t_next = vid_track.clone();
                            let t_share = vid_track.clone();
                            let primary_artist_id = vid_track
                                .artists
                                .first()
                                .and_then(|a| a.id.clone())
                                .filter(|aid| !is_on_artist_page(&cur_path, aid));
                            view! {
                                <>
                                    {move || tube_allowed.get().then(|| mv_id.clone().map(|vid| {
                                        let watch_href = format!("/watch?v={}", encode_uri_component(&vid));
                                        let watch_href_click = watch_href.clone();
                                        view! {
                                            <a
                                                href=watch_href
                                                class="mh-menu-item"
                                                role="menuitem"
                                                on:click=move |ev| {
                                                    ev.stop_propagation();
                                                    close_menu();
                                                    if crate::pages::tube_views::is_plain_click(&ev) {
                                                        ev.prevent_default();
                                                        navigate_from_menu(&app, &watch_href_click);
                                                    }
                                                }
                                            >
                                                <Icon name=IconName::Video class="af-icon--sm" />
                                                <span>"Watch in YouTube"</span>
                                            </a>
                                        }
                                    }))}
                                    {(!vid_track.state.unavailable).then(|| view! {
                                        <button
                                            type="button"
                                            class="mh-menu-item"
                                            role="menuitem"
                                            on:click=move |ev| {
                                                ev.stop_propagation();
                                                close_menu();
                                                if let Some(m) = music {
                                                    m.play_now(vec![t_play.clone()], 0, "video");
                                                }
                                            }
                                        >
                                            <Icon name=IconName::Headphones class="af-icon--sm" />
                                            <span>"Listen to Audio"</span>
                                        </button>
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
                                    })}
                                    {primary_artist_id.map(|aid| {
                                        let artist_href = format!("/music/artist/{}", encode_uri_component(&aid));
                                        let artist_href_click = artist_href.clone();
                                        view! {
                                            <a
                                                href=artist_href
                                                class="mh-menu-item"
                                                role="menuitem"
                                                on:click=move |ev| {
                                                    ev.stop_propagation();
                                                    close_menu();
                                                    if crate::pages::tube_views::is_plain_click(&ev) {
                                                        ev.prevent_default();
                                                        navigate_from_menu(&app, &artist_href_click);
                                                    }
                                                }
                                            >
                                                <Icon name=IconName::Mic2 class="af-icon--sm" />
                                                <span>"Go to Artist"</span>
                                            </a>
                                        }
                                    })}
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
                                </>
                            }.into_any()
                        }
                    }
                                }}
                            </MenuSheetPortal>
                        }
                    }}
                </Show>
            </div>
        }
    }

    pub(crate) fn video_target_id(track: &MusicTrack) -> Option<String> {
        track
            .music_video_id
            .clone()
            .or_else(|| track.video_id.clone())
            .or_else(|| track.track_ref.strip_prefix("yt:").map(str::to_string))
    }

    pub(crate) fn extract_artist_top_tracks(page: &MusicArtistPage) -> Vec<MusicTrack> {
        page.shelves
            .iter()
            .flat_map(|s| s.items.iter())
            .filter_map(|it| match it {
                MusicItem::Track(t) if !t.state.unavailable => Some(t.clone()),
                _ => None,
            })
            .collect()
    }

    /// What "Play" on an artist does everywhere outside the artist page: loads the artist, plays the
    /// top songs, and starts the artist's station only when the page lists no songs.
    pub(crate) fn play_artist_top_songs(
        app: crate::AppContext,
        music: MusicUiContext,
        artist_id: String,
    ) {
        let ticket = music.unlock_for_upcoming_play();
        spawn_local(async move {
            let url = format!(
                "/api/hub/music/artists/{}",
                encode_uri_component(&artist_id)
            );
            let res = api_get::<MusicArtistPage>(&url).await;
            if !music.is_play_wanted(ticket) {
                return;
            }
            match res {
                Ok(page) => {
                    let tracks = extract_artist_top_tracks(&page);
                    if tracks.is_empty() {
                        music.start_station(MusicStationSeed::Artist(artist_id));
                    } else {
                        music.play_now(tracks, 0, format!("artist:{artist_id}"));
                    }
                }
                Err(err) => {
                    if music.is_play_wanted(ticket) {
                        app.show_toast("bad", &err.message);
                    }
                }
            }
        });
    }

    // -- Cards with the playing mark, the "…" menu, right-click and long-press -----------------

    /// What a card needs from the player: the playing mark, the "…" menu, and the right-click and
    /// long-press that open it.
    #[component]
    pub(crate) fn CardShell(
        /// `None` when the card shows the mark itself.
        active: Option<Memo<bool>>,
        #[prop(into)] menu_key: String,
        menu: AnyView,
        #[prop(optional)] class: &'static str,
        children: Children,
    ) -> impl IntoView {
        let music = music_ctx();
        let lp = LongPressState::new(music);
        let mk_lp = menu_key.clone();
        view! {
            <div
                class=format!("mu-br-card-wrap {class}")
                class=("mu-br-card--active", move || active.is_some_and(|a| a.get()))
                on:contextmenu=move |ev: web_sys::MouseEvent| {
                    ev.prevent_default();
                    open_menu_key(music, menu_key.clone());
                }
                on:pointerdown=move |ev: web_sys::PointerEvent| lp.on_pointer_down(&ev, mk_lp.clone())
                on:pointermove=move |ev: web_sys::PointerEvent| lp.on_pointer_move(&ev)
                on:pointerup=move |_| lp.cancel()
                on:pointercancel=move |_| lp.cancel()
                on:click:capture=move |ev: web_sys::MouseEvent| {
                    lp.swallow_click_if_triggered(&ev);
                }
            >
                {children()}
                {active.map(|active| view! { <CardPlayingMark active=active /> })}
                <div class="mu-br-card-menu-overlay">{menu}</div>
            </div>
        }
    }

    #[component]
    pub(crate) fn BrowseVideoCard(
        track: MusicTrack,
        #[prop(into)] menu_key: String,
    ) -> impl IntoView {
        let app = crate::app();
        let music = music_ctx();
        let lp = LongPressState::new(music);
        let mv_id = video_target_id(&track);
        let tube_allowed = Memo::new(move |_| {
            app.session
                .with(|s| s.as_ref().is_some_and(|sess| sess.tube.allowed))
        });
        let tref = track.track_ref.clone();
        let is_active = Memo::new(move |_| is_track_current(music, &tref));

        let mk_ctx = menu_key.clone();
        let mk_lp = menu_key.clone();
        let track_play = track.clone();
        let track_menu = track.clone();
        let dur_label = track.duration_ms.map(format_duration_ms);
        let artist_line = track.artist_display();
        let title = track.title.clone();
        let explicit = track.explicit;
        let art = track.art.clone();

        let watch_href = Memo::new(move |_| {
            if tube_allowed.get() {
                mv_id
                    .as_ref()
                    .map(|vid| format!("/watch?v={}", encode_uri_component(vid)))
            } else {
                None
            }
        });

        let play_audio_fallback = Callback::new(move |()| {
            if !track_play.state.unavailable {
                if let Some(m) = music {
                    m.play_now(vec![track_play.clone()], 0, "video");
                }
            }
        });

        let title_thumb = title.clone();
        let art_thumb = art.clone();
        let dur_thumb = dur_label.clone();
        let title_body = title;
        let artist_body = artist_line;

        view! {
            <article
                class=move || {
                    if is_active.get() && watch_href.get().is_none() {
                        "mu-card mu-br-video-card mu-br-card--active"
                    } else {
                        "mu-card mu-br-video-card"
                    }
                }
                on:contextmenu=move |ev: web_sys::MouseEvent| {
                    ev.prevent_default();
                    open_menu_key(music, mk_ctx.clone());
                }
                on:pointerdown=move |ev: web_sys::PointerEvent| lp.on_pointer_down(&ev, mk_lp.clone())
                on:pointermove=move |ev: web_sys::PointerEvent| lp.on_pointer_move(&ev)
                on:pointerup=move |_| lp.cancel()
                on:pointercancel=move |_| lp.cancel()
                on:click:capture=move |ev: web_sys::MouseEvent| {
                    lp.swallow_click_if_triggered(&ev);
                }
            >
                <div class="mu-br-video-media">
                    {move || {
                        let t_lbl = title_thumb.clone();
                        let a_img = art_thumb.clone();
                        let d_lbl = dur_thumb.clone();
                        let media_inner = view! {
                            <>
                                <MusicArtwork
                                    art=a_img
                                    alt=t_lbl.clone()
                                    size=240
                                    shape=MusicArtworkShape::Hero
                                    class="mu-br-video-art"
                                />
                                <span class="mu-br-video-badge" aria-hidden="true">
                                    <Icon name=IconName::Video class="af-icon--sm" />
                                </span>
                                {d_lbl.map(|d| view! {
                                    <span class="mu-br-video-dur">{d}</span>
                                })}
                            </>
                        };
                        match watch_href.get() {
                            Some(href) => view! {
                                <a
                                    href=href.clone()
                                    class="mu-br-video-thumb-btn"
                                    aria-label=format!("Watch music video {t_lbl}")
                                    on:click=crate::pages::tube_views::go(app, href)
                                >
                                    {media_inner}
                                </a>
                            }.into_any(),
                            None => view! {
                                <button
                                    type="button"
                                    class="mu-br-video-thumb-btn"
                                    aria-label=format!("Play music video {t_lbl}")
                                    on:click=move |_| play_audio_fallback.run(())
                                >
                                    {media_inner}
                                </button>
                            }.into_any(),
                        }
                    }}
                    // The mark of a playing song only where Music plays the sound: a video opens in YouTube.
                    {move || watch_href.get().is_none().then(|| view! { <CardPlayingMark active=is_active /> })}
                    <div class="mu-br-card-menu-overlay">
                        <BrowseEntityMenu
                            entity=BrowseEntity::Video(track_menu)
                            menu_key=menu_key
                        />
                    </div>
                </div>
                {move || {
                    let t_body = title_body.clone();
                    let a_body = artist_body.clone();
                    let copy_inner = view! {
                        <>
                            <CardTitle title=t_body explicit=explicit />
                            <span class="mu-card-sub">{a_body}</span>
                        </>
                    };
                    match watch_href.get() {
                        Some(href) => view! {
                            <a
                                href=href.clone()
                                class="mu-card-body-btn"
                                on:click=crate::pages::tube_views::go(app, href)
                            >
                                {copy_inner}
                            </a>
                        }.into_any(),
                        None => view! {
                            <button
                                type="button"
                                class="mu-card-body-btn"
                                on:click=move |_| play_audio_fallback.run(())
                            >
                                {copy_inner}
                            </button>
                        }.into_any(),
                    }
                }}
            </article>
        }
    }

    /// Whether the player is on this album, artist or playlist.
    pub(crate) fn is_entity_current(music: Option<MusicUiContext>, entity: &BrowseEntity) -> bool {
        match entity {
            BrowseEntity::Album(a) => is_album_current(music, &a.id),
            BrowseEntity::Artist(a) => is_artist_current(music, &a.id),
            BrowseEntity::Playlist(p) => is_playlist_current(music, &p.id),
            BrowseEntity::Station(s) => is_station_current(music, &s.id),
            BrowseEntity::Video(v) => is_track_current(music, &v.track_ref),
        }
    }

    /// Plays an album, a playlist or an artist's top songs from the start.
    pub(crate) fn play_entity(app: crate::AppContext, music: MusicUiContext, entity: BrowseEntity) {
        if let BrowseEntity::Artist(artist) = entity {
            play_artist_top_songs(app, music, artist.id);
            return;
        }
        let ticket = music.unlock_for_upcoming_play();
        spawn_local(async move {
            let loaded = match &entity {
                BrowseEntity::Album(a) => {
                    let url = format!("/api/hub/music/albums/{}", encode_uri_component(&a.id));
                    api_get::<MusicAlbumPage>(&url)
                        .await
                        .map(|page| (page.tracks, format!("album:{}", a.id)))
                }
                BrowseEntity::Playlist(p) => fetch_playlist_tracks(p)
                    .await
                    .map(|tracks| (tracks, format!("playlist:{}", p.id))),
                _ => return,
            };
            if !music.is_play_wanted(ticket) {
                return;
            }
            match loaded {
                Ok((tracks, source)) => music.play_now(tracks, 0, source),
                Err(err) => app.show_toast("bad", &err.message),
            }
        });
    }

    /// Wide card for the featured shelf: big cover, what it is, and Play.
    #[component]
    pub(crate) fn BrowseHeroCard(item: MusicItem, #[prop(into)] menu_key: String) -> impl IntoView {
        let app = crate::app();
        let music = music_ctx();
        let lp = LongPressState::new(music);
        let mk_ctx = menu_key.clone();
        let mk_lp = menu_key.clone();

        let entity = match &item {
            MusicItem::Album(a) => BrowseEntity::Album(a.clone()),
            MusicItem::Playlist(p) => BrowseEntity::Playlist(p.clone()),
            _ => return render_browse_card_item(item, menu_key),
        };
        let target = StoredValue::new(entity.clone());
        let is_active =
            Memo::new(move |_| target.with_value(|entity| is_entity_current(music, entity)));
        let is_playing =
            Memo::new(move |_| is_active.get() && music.is_some_and(|m| m.playing.get()));
        let (href, title, explicit, kicker, sub, art, tiles) = match item {
            MusicItem::Album(a) => {
                let artists = a
                    .artists
                    .iter()
                    .map(|x| x.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                (
                    format!("/music/album/{}", encode_uri_component(&a.id)),
                    a.title,
                    a.explicit,
                    match a.year {
                        Some(y) => format!("{} · {y}", a.kind.label()),
                        None => a.kind.label().to_string(),
                    },
                    if artists.is_empty() {
                        "Various Artists".to_string()
                    } else {
                        artists
                    },
                    a.art,
                    Vec::new(),
                )
            }
            MusicItem::Playlist(p) => (
                format!("/music/playlist/{}", encode_uri_component(&p.id)),
                p.title,
                false,
                "Playlist".to_string(),
                if p.description.trim().is_empty() {
                    format!("{} songs", p.track_count)
                } else {
                    p.description
                },
                p.art,
                p.cover_arts,
            ),
            _ => return ().into_any(),
        };
        let play = move |_| {
            let Some(m) = music else {
                return;
            };
            if is_active.get_untracked() {
                m.toggle();
            } else {
                play_entity(app, m, target.get_value());
            }
        };

        view! {
            <article
                class="mu-hero-card mu-br-hero-card"
                class=("mu-br-card--active", move || is_active.get())
                on:contextmenu=move |ev: web_sys::MouseEvent| {
                    ev.prevent_default();
                    open_menu_key(music, mk_ctx.clone());
                }
                on:pointerdown=move |ev: web_sys::PointerEvent| lp.on_pointer_down(&ev, mk_lp.clone())
                on:pointermove=move |ev: web_sys::PointerEvent| lp.on_pointer_move(&ev)
                on:pointerup=move |_| lp.cancel()
                on:pointercancel=move |_| lp.cancel()
                on:click:capture=move |ev: web_sys::MouseEvent| {
                    lp.swallow_click_if_triggered(&ev);
                }
            >
                <a
                    class="mu-hero-cover"
                    href=href.clone()
                    tabindex="-1"
                    aria-hidden="true"
                    on:click=crate::pages::tube_views::go(app, href.clone())
                >
                    <MusicArtwork art=art tiles=tiles alt=title.clone() size=200 class="mu-hero-art" />
                    <CardPlayingMark active=is_active />
                </a>
                <div class="mu-hero-copy">
                    <span class="mu-hero-kicker">{kicker}</span>
                    <a
                        href=href.clone()
                        class="mu-br-hero-title-btn mu-hero-title"
                        on:click=crate::pages::tube_views::go(app, href)
                    >
                        {title}
                        {explicit.then(|| view! { "\u{a0}" <ExplicitBadge /> })}
                    </a>
                    <p class="mu-hero-sub">{sub}</p>
                    <div class="mu-hero-actions">
                        <button type="button" class="af-v2-btn-primary" on:click=play>
                            {play_pause_label(is_playing)}
                        </button>
                        <BrowseEntityMenu entity=entity menu_key=menu_key />
                    </div>
                </div>
            </article>
        }
        .into_any()
    }

    /// Station card; `covers` stand in for a station without artwork.
    pub(crate) fn station_card(
        station: MusicStation,
        menu_key: String,
        covers: Vec<MusicArt>,
    ) -> AnyView {
        let music = music_ctx();
        let id = station.id.clone();
        let active = Memo::new(move |_| is_station_current(music, &id));
        let menu = view! {
            <BrowseEntityMenu
                entity=BrowseEntity::Station(station.clone())
                menu_key=menu_key.clone()
            />
        };
        view! {
            <CardShell active=Some(active) menu_key=menu_key menu=menu.into_any()>
                <StationCard station=station fallback_tiles=covers />
            </CardShell>
        }
        .into_any()
    }

    /// Any [`MusicItem`] as it appears in a shelf or grid.
    pub(crate) fn render_browse_card_item(item: MusicItem, menu_key: String) -> AnyView {
        render_card(item, menu_key, false)
    }

    /// Like [`render_browse_card_item`]; `years` shows the year of an album instead of its artist.
    pub(crate) fn render_card(item: MusicItem, menu_key: String, years: bool) -> AnyView {
        render_card_with(item, menu_key, years, false)
    }

    /// Like [`render_card`]; `kinds` names the kind of an album before its artist.
    pub(crate) fn render_card_with(
        item: MusicItem,
        menu_key: String,
        years: bool,
        kinds: bool,
    ) -> AnyView {
        let music = music_ctx();
        let shell = |entity: BrowseEntity,
                     active: Option<Memo<bool>>,
                     class: &'static str,
                     card: AnyView| {
            let menu = view! { <BrowseEntityMenu entity=entity menu_key=menu_key.clone() /> };
            view! {
                <CardShell active=active menu_key=menu_key.clone() menu=menu.into_any() class=class>
                    {card}
                </CardShell>
            }
            .into_any()
        };
        match item {
            MusicItem::Album(alb) => {
                let entity = BrowseEntity::Album(alb.clone());
                shell(
                    entity,
                    None,
                    "",
                    view! { <AlbumCard album=alb show_year=years show_kind=kinds /> }.into_any(),
                )
            }
            // A person is not something that plays; songs, albums and lists carry the mark.
            MusicItem::Artist(art) => {
                let entity = BrowseEntity::Artist(art.clone());
                shell(
                    entity,
                    None,
                    "mu-br-card-wrap--artist",
                    view! { <ArtistCard artist=art /> }.into_any(),
                )
            }
            MusicItem::Playlist(pl) => {
                let id = pl.id.clone();
                let active = Memo::new(move |_| is_playlist_current(music, &id));
                let entity = BrowseEntity::Playlist(pl.clone());
                shell(
                    entity,
                    Some(active),
                    "",
                    view! { <PlaylistCard playlist=pl /> }.into_any(),
                )
            }
            MusicItem::Station(st) => station_card(st, menu_key, Vec::new()),
            MusicItem::Mood(mood) => {
                // Keys of shelf items end with their place in the shelf.
                let place = menu_key
                    .rsplit(':')
                    .next()
                    .and_then(|n| n.parse().ok())
                    .unwrap_or_default();
                view! { <MoodChip mood=mood place=place /> }.into_any()
            }
            MusicItem::Video(track) => view! {
                <BrowseVideoCard track=track menu_key=menu_key />
            }
            .into_any(),
            MusicItem::Track(track) => view! {
                <BrowseTrackWrap track=track menu_key=menu_key />
            }
            .into_any(),
        }
    }

    /// Text cut to two lines (four with `long`) until "More" is pressed; the button only shows when
    /// something is cut.
    #[component]
    pub(crate) fn MoreText(
        #[prop(into)] text: String,
        #[prop(optional)] long: bool,
    ) -> impl IntoView {
        let expanded = RwSignal::new(false);
        let clamped = RwSignal::new(false);
        let node = NodeRef::<leptos::html::P>::new();
        #[cfg(target_arch = "wasm32")]
        {
            use wasm_bindgen::JsCast;
            type ResizeGuard = (
                web_sys::ResizeObserver,
                wasm_bindgen::closure::Closure<dyn FnMut(js_sys::Array)>,
            );
            let observer: StoredValue<Option<ResizeGuard>, LocalStorage> =
                StoredValue::new_local(None);
            let measure = move || {
                if expanded.try_get_untracked().unwrap_or(false) {
                    return;
                }
                if let Some(el) = node.try_get_untracked().flatten() {
                    let dom: &web_sys::Element = el.as_ref();
                    let _ = clamped.try_set(dom.scroll_height() > dom.client_height() + 2);
                }
            };
            let stop = move || {
                let _ = observer.try_update_value(|slot| {
                    if let Some((obs, _)) = slot.take() {
                        obs.disconnect();
                    }
                });
            };
            Effect::new(move |_| {
                stop();
                let Some(el) = node.get() else {
                    return;
                };
                let dom: &web_sys::Element = el.as_ref();
                measure();
                let cb = wasm_bindgen::closure::Closure::<dyn FnMut(js_sys::Array)>::new(
                    move |_entries: js_sys::Array| measure(),
                );
                if let Ok(obs) = web_sys::ResizeObserver::new(cb.as_ref().unchecked_ref()) {
                    obs.observe(dom);
                    let _ = observer.try_set_value(Some((obs, cb)));
                }
                spawn_local(async move {
                    gloo_timers::future::TimeoutFuture::new(32).await;
                    measure();
                });
            });
            on_cleanup(stop);
        }
        view! {
            <div class="mu-br-desc-block">
                <p
                    node_ref=node
                    class="mu-br-desc"
                    class=("mu-br-desc--long", long)
                    class=("mu-br-desc--full", move || expanded.get())
                >
                    {text}
                </p>
                <Show when=move || expanded.get() || clamped.get()>
                    <button
                        type="button"
                        class="mu-inline-link mu-br-more-btn"
                        aria-expanded=move || expanded.get().to_string()
                        on:click=move |_| expanded.update(|v| *v = !*v)
                    >
                        {move || if expanded.get() { "Less" } else { "More" }}
                    </button>
                </Show>
            </div>
        }
    }

    /// Top of a detail page: the cover with the title, a line of facts and the buttons beside it,
    /// on phones below it. `children` are the buttons, Play first.
    #[component]
    pub(crate) fn DetailHead(
        cover: AnyView,
        #[prop(into)] title: String,
        #[prop(optional)] explicit: bool,
        #[prop(optional)] class: &'static str,
        #[prop(optional)] actions_class: &'static str,
        /// Who made it, and for a song where it is from.
        #[prop(optional)]
        by: Option<AnyView>,
        #[prop(default = String::new(), into)] facts: String,
        #[prop(default = String::new(), into)] about: String,
        #[prop(optional)] children: Option<Children>,
    ) -> impl IntoView {
        view! {
            <header class=format!("mu-detail-head {class}")>
                <div class="mu-detail-cover">{cover}</div>
                <div class="mu-detail-meta">
                    <h1 class="mu-page-title mu-detail-title">
                        {title}
                        {explicit.then(|| view! { "\u{a0}" <ExplicitBadge /> })}
                    </h1>
                    {by.map(|by| view! { <div class="mu-detail-by">{by}</div> })}
                    {(!facts.trim().is_empty()).then(|| view! { <p class="mu-detail-facts">{facts}</p> })}
                    {(!about.trim().is_empty()).then(|| view! { <MoreText text=about /> })}
                    {children.map(|buttons| view! {
                        <div class=format!("mu-detail-actions {actions_class}")>{buttons()}</div>
                    })}
                </div>
            </header>
        }
    }

    /// Artist names of an album or song as links.
    pub(crate) fn artist_links(artists: Vec<MusicArtistRef>) -> AnyView {
        let app = crate::app();
        let n = artists.len();
        artists
            .into_iter()
            .enumerate()
            .map(|(i, artist)| {
                let sep = (i + 1 < n).then_some(", ");
                match artist.id {
                    Some(id) => {
                        let href = format!("/music/artist/{}", encode_uri_component(&id));
                        view! {
                            <a
                                href=href.clone()
                                class="mu-br-accent-link"
                                on:click=crate::pages::tube_views::go(app, href)
                            >
                                {artist.name}
                            </a>
                            {sep}
                        }
                        .into_any()
                    }
                    None => view! {
                        <span class="mu-br-album-artist-plain">{artist.name}</span>
                        {sep}
                    }
                    .into_any(),
                }
            })
            .collect_view()
            .into_any()
    }

    /// "Play", or "Pause" while `playing`.
    pub(crate) fn play_pause_label(playing: Memo<bool>) -> impl IntoView {
        move || {
            let (icon, text) = if playing.get() {
                (IconName::Pause, "Pause")
            } else {
                (IconName::Play, "Play")
            };
            view! {
                <Icon name=icon class="af-icon--sm" />
                <span>{text}</span>
            }
        }
    }

    /// Icon and word of the Library button on a detail page. Phones show the icon only.
    pub(crate) fn library_label(in_library: bool, incomplete: bool) -> impl IntoView {
        let (icon, text) = if incomplete {
            (IconName::Plus, "Add All")
        } else if in_library {
            (IconName::Check, "In Library")
        } else {
            (IconName::Plus, "Add")
        };
        view! {
            <Icon name=icon class="af-icon--sm" />
            <span>{text}</span>
        }
    }

    /// Play and Shuffle for a list of songs, for the right end of a page title.
    pub(crate) fn play_shuffle_buttons(tracks: Vec<MusicTrack>, source: String) -> impl IntoView {
        let music = music_ctx();
        let shuffled = tracks.clone();
        let source_shuffled = source.clone();
        view! {
            <button
                type="button"
                class="af-v2-btn-primary"
                on:click=move |_| {
                    if let Some(m) = music {
                        m.play_now(tracks.clone(), 0, source.clone());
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
                        m.shuffle_play(shuffled.clone(), source_shuffled.clone());
                    }
                }
            >
                <Icon name=IconName::Shuffle class="af-icon--sm" />
                <span>"Shuffle"</span>
            </button>
        }
    }

    /// One shelf of a page. Its heading opens the full list when there is more than the shelf shows;
    /// the scroll position is kept for the way back.
    #[component]
    pub(crate) fn BrowseShelf(
        shelf: MusicShelf,
        #[prop(into)] route_key: String,
        #[prop(optional)] ranked: bool,
        #[prop(optional)] show_song_radio: bool,
        #[prop(optional)] two_row_grid: bool,
        #[prop(optional)] hide_play_controls: bool,
        #[prop(optional)] years: bool,
        /// The album under each song title, on the page of the artist.
        #[prop(optional)]
        songs_by_album: bool,
        #[prop(optional)] on_see_all: Option<Callback<(MusicShelf, Option<MusicSectionToken>)>>,
    ) -> impl IntoView {
        let music = music_ctx();
        let cache = use_browse_cache();
        let rail_ref = NodeRef::<leptos::html::Div>::new();
        let restoring_rail = RwSignal::new(false);

        let shelf_id = shelf.id.clone();
        let shelf_title = normalize_music_heading(&shelf.title);
        let style = shelf.style;
        let item_count = shelf.items.len();
        let is_video_shelf = shelf
            .items
            .iter()
            .all(|it| matches!(it, MusicItem::Video(_)))
            && !shelf.items.is_empty();
        let use_paging =
            matches!(
                style,
                MusicShelfStyle::Hero
                    | MusicShelfStyle::Cards
                    | MusicShelfStyle::Circles
                    | MusicShelfStyle::SongRows
            ) || (style == MusicShelfStyle::SquareGrid && two_row_grid && item_count >= 6);

        let rk_page = route_key.clone();
        let sid_page = shelf_id.clone();
        let on_pager_scroll = Callback::new(move |target: f64| {
            cache.save_rail_scroll(&rk_page, &sid_page, target);
        });
        let pager = use_rail_pager(rail_ref, Some(on_pager_scroll));

        let rk_for_restore = route_key.clone();
        let sid_for_restore = shelf_id.clone();

        Effect::new(move |_| {
            if !use_paging {
                return;
            }
            let rk = rk_for_restore.clone();
            let sid = sid_for_restore.clone();
            let saved = cache.get_rail_scroll(&rk, &sid).unwrap_or(0.0);
            if saved > 0.5 {
                restoring_rail.set(true);
            }
            spawn_local(async move {
                gloo_timers::future::TimeoutFuture::new(32).await;
                if let Some(el) = rail_ref.try_get_untracked().flatten() {
                    let dom: &web_sys::Element = el.as_ref();
                    if saved > 0.5 {
                        dom.set_scroll_left(saved.round() as i32);
                    }
                    pager.sync();
                }
                if saved > 0.5 {
                    gloo_timers::future::TimeoutFuture::new(32).await;
                    let _ = restoring_rail.try_set(false);
                }
            });
        });

        let rk_scroll = route_key;
        let sid_scroll = shelf_id.clone();
        let on_rail_scroll = Callback::new(move |()| {
            if restoring_rail.try_get_untracked().unwrap_or(false) {
                return;
            }
            if let Some(el) = rail_ref.get_untracked() {
                let dom: &web_sys::Element = el.as_ref();
                cache.save_rail_scroll(&rk_scroll, &sid_scroll, f64::from(dom.scroll_left()));
            }
            pager.sync();
        });

        let song_tracks: Vec<MusicTrack> = if style == MusicShelfStyle::SongRows {
            shelf
                .items
                .iter()
                .filter_map(|it| match it {
                    MusicItem::Track(t) | MusicItem::Video(t) => Some(t.clone()),
                    _ => None,
                })
                .collect()
        } else {
            Vec::new()
        };
        // Rows that start a station are not a list to play from top to bottom.
        let has_playable_songs = !hide_play_controls
            && !show_song_radio
            && song_tracks.iter().any(|t| !t.state.unavailable);
        let song_preview_cap: usize = 20;
        let song_total_count = song_tracks.len();
        let shelf_for_see_all = StoredValue::new(shelf.clone());
        let see_all_token = StoredValue::new(shelf.see_all.clone());
        let has_see_all_token = shelf.see_all.is_some();
        let see_all_direct_route = resolve_known_see_all_route(shelf.see_all.as_ref());
        let show_see_all = Memo::new(move |_| {
            if on_see_all.is_none() {
                return false;
            }
            if see_all_direct_route.is_some() {
                return true;
            }
            if style == MusicShelfStyle::SongRows && song_total_count > song_preview_cap {
                return true;
            }
            // The same at every width: a longer list than a wide screen shows, or one with its own page.
            item_count > 6 || (has_see_all_token && item_count >= 5)
        });
        let open_all = Callback::new(move |()| {
            if let Some(cb) = on_see_all {
                cb.run((shelf_for_see_all.get_value(), see_all_token.get_value()));
            }
        });
        let title_aria = shelf_title.clone();

        let play_songs = song_tracks.clone();
        let shuf_songs = song_tracks.clone();
        let play_src = format!("shelf:{shelf_id}");
        let shuf_src = play_src.clone();

        view! {
            <section class="mu-shelf mu-br-shelf" data-shelf-id=shelf_id.clone()>
                {MusicSectionHead(MusicSectionHeadProps {
                    title: shelf_title.clone(),
                    href: see_all_direct_route.map(str::to_string),
                    on_open: Some(open_all),
                    linked: Some(show_see_all.into()),
                    facts: None,
                    children: Some(ToChildren::to_children(move || view! {
                    {has_playable_songs.then(|| view! {
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--sm mu-br-shelf-song-action"
                            data-variant="ghost"
                            aria-label=format!("Play all in {title_aria}")
                            on:click=move |_| {
                                if let Some(m) = music {
                                    m.play_now(play_songs.clone(), 0, play_src.clone());
                                }
                            }
                        >
                            <Icon name=IconName::Play class="af-icon--sm" />
                            <span>"Play"</span>
                        </button>
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--sm mu-br-shelf-song-action"
                            data-variant="ghost"
                            aria-label=format!("Shuffle {title_aria}")
                            on:click=move |_| {
                                if let Some(m) = music {
                                    m.shuffle_play(shuf_songs.clone(), shuf_src.clone());
                                }
                            }
                        >
                            <Icon name=IconName::Shuffle class="af-icon--sm" />
                            <span>"Shuffle"</span>
                        </button>
                    })}
                    {use_paging.then(|| view! {
                        <ShelfPagerButtons pager=pager label=title_aria.clone() />
                    })}
                    })),
                })}

                {match style {
                    MusicShelfStyle::Hero => view! {
                        <div
                            node_ref=rail_ref
                            class="mu-br-hero-rail"
                            on:scroll=move |_| on_rail_scroll.run(())
                        >
                            {shelf.items.into_iter().enumerate().map(|(i, it)| {
                                let mk = format!("hero:{}:{i}", shelf_id);
                                view! { <BrowseHeroCard item=it menu_key=mk /> }
                            }).collect_view()}
                        </div>
                    }.into_any(),
                    MusicShelfStyle::Cards => {
                        let rail_cls = if is_video_shelf {
                            "mu-br-video-rail"
                        } else {
                            "mu-shelf-rail mu-br-rail"
                        };
                        view! {
                            <div
                                node_ref=rail_ref
                                class=rail_cls
                                on:scroll=move |_| on_rail_scroll.run(())
                            >
                                {shelf.items.into_iter().enumerate().map(|(i, it)| {
                                    let mk = format!("card:{}:{i}", shelf_id);
                                    render_card(it, mk, years)
                                }).collect_view()}
                            </div>
                        }.into_any()
                    }
                    MusicShelfStyle::SquareGrid => {
                        if two_row_grid && shelf.items.len() >= 6 {
                            view! {
                                <div
                                    node_ref=rail_ref
                                    class="mu-br-two-row-rail"
                                    on:scroll=move |_| on_rail_scroll.run(())
                                >
                                    {shelf.items.into_iter().enumerate().map(|(i, it)| {
                                        let mk = format!("grid2:{}:{i}", shelf_id);
                                        render_card(it, mk, years)
                                    }).collect_view()}
                                </div>
                            }.into_any()
                        } else {
                            view! {
                                <div class="mu-shelf-grid mu-br-grid">
                                    {shelf.items.into_iter().enumerate().map(|(i, it)| {
                                        let mk = format!("grid:{}:{i}", shelf_id);
                                        render_card(it, mk, years)
                                    }).collect_view()}
                                </div>
                            }.into_any()
                        }
                    }
                    MusicShelfStyle::Circles => view! {
                        <div
                            node_ref=rail_ref
                            class="mu-shelf-circles mu-br-circles"
                            on:scroll=move |_| on_rail_scroll.run(())
                        >
                            {shelf.items.into_iter().enumerate().map(|(i, it)| {
                                let mk = format!("circle:{}:{i}", shelf_id);
                                render_card(it, mk, years)
                            }).collect_view()}
                        </div>
                    }.into_any(),
                    MusicShelfStyle::Chips => view! {
                        <div class="mu-shelf-chips mu-br-chips">
                            {shelf.items.into_iter().enumerate().map(|(i, it)| {
                                let mk = format!("chip:{}:{i}", shelf_id);
                                render_browse_card_item(it, mk)
                            }).collect_view()}
                        </div>
                    }.into_any(),
                    MusicShelfStyle::SongRows => {
                        let all_tracks = Arc::new(song_tracks.clone());
                        let src = format!("shelf:{shelf_id}");
                        let cols_cls = match song_tracks.len() {
                            0..=3 => "mu-track-list mu-br-song-single",
                            4 => "mu-br-song-cols mu-br-song-cols--two",
                            5 | 6 => "mu-br-song-cols mu-br-song-cols--three",
                            _ => "mu-br-song-cols",
                        };
                        view! {
                            <div
                                node_ref=rail_ref
                                class=cols_cls
                                on:scroll=move |_| on_rail_scroll.run(())
                            >
                                {song_tracks.into_iter().take(song_preview_cap).enumerate().map(|(idx, track)| {
                                    let mk = format!("{}:{}:{idx}", src, track.track_ref);
                                    let rank_no = track.track_no.map(u32::from).unwrap_or(idx as u32 + 1);
                                    view! {
                                        <BrowseTrackWrap
                                            track=track
                                            index=rank_no
                                            show_art=true
                                            show_album=false
                                            queue_tracks=all_tracks.clone()
                                            queue_index=idx
                                            queue_source=src.clone()
                                            menu_key=mk
                                            rank=ranked.then_some(rank_no)
                                            show_radio_btn=show_song_radio
                                            album_line=songs_by_album
                                        />
                                    }
                                }).collect_view()}
                            </div>
                        }.into_any()
                    }
                }}
            </section>
        }
    }

    /// The full list behind a shelf heading.
    #[component]
    pub(crate) fn BrowseSeeAllView(
        #[prop(into)] back_label: String,
        #[prop(into)] title: String,
        shelf: MusicShelf,
        #[prop(optional)] ranked: bool,
        #[prop(optional)] years: bool,
        #[prop(optional)] loading_more: Option<Signal<bool>>,
        #[prop(optional)] has_more: Option<Signal<bool>>,
        #[prop(optional)] on_load_more: Option<Callback<()>>,
        on_back: Callback<()>,
    ) -> impl IntoView {
        let music = music_ctx();
        let esc = window_event_listener(leptos::ev::keydown, move |ev| {
            if ev.key() == "Escape"
                && !music.is_some_and(|m| m.open_track_menu.with_untracked(Option::is_some))
            {
                on_back.run(());
            }
        });
        on_cleanup(move || esc.remove());

        let tracks: Vec<MusicTrack> = shelf
            .items
            .iter()
            .filter_map(|it| match it {
                MusicItem::Track(t) => Some(t.clone()),
                _ => None,
            })
            .collect();
        let is_song_list = !tracks.is_empty() && tracks.len() == shelf.items.len();
        let src = format!("see_all:{}", shelf.id);
        let actions = is_song_list.then(|| play_shuffle_buttons(tracks.clone(), src));

        let heading = normalize_music_heading(&title);

        view! {
            <section class="mu-section mu-br-see-all">
                <MusicBackLink label=back_label on_click=on_back />

                <MusicPageHeader title=heading>{actions}</MusicPageHeader>

                {if shelf.items.is_empty() {
                    view! {
                        <MusicEmptyState
                            title="Nothing here yet"
                            hint="This section does not have any items right now."
                        />
                    }.into_any()
                } else if is_song_list {
                    let all_tracks = Arc::new(tracks.clone());
                    let row_src = format!("see_all:{}", shelf.id);
                    view! {
                        <div class="mu-track-list">
                            {tracks.into_iter().enumerate().map(|(i, t)| {
                                let mk = format!("{}:{}:{i}", row_src, t.track_ref);
                                let rank_no = t.track_no.map(u32::from).unwrap_or(i as u32 + 1);
                                view! {
                                    <BrowseTrackWrap
                                        track=t
                                        index=rank_no
                                        show_art=true
                                        show_album=true
                                        queue_tracks=all_tracks.clone()
                                        queue_index=i
                                        queue_source=row_src.clone()
                                        menu_key=mk
                                        rank=ranked.then_some(rank_no)
                                    />
                                }
                            }).collect_view()}
                        </div>
                    }.into_any()
                } else {
                    let is_videos = shelf.items.iter().all(|it| matches!(it, MusicItem::Video(_)));
                    let grid_cls = if is_videos {
                        "mu-br-video-grid"
                    } else if shelf.style == MusicShelfStyle::Chips {
                        "mu-shelf-chips mu-br-chips"
                    } else {
                        "mu-shelf-grid mu-br-grid"
                    };
                    let sid = shelf.id.clone();
                    view! {
                        <div class=grid_cls>
                            {shelf.items.into_iter().enumerate().map(|(i, it)| {
                                let mk = format!("see_all:{sid}:{i}");
                                render_card(it, mk, years)
                            }).collect_view()}
                        </div>
                    }.into_any()
                }}

                {move || {
                    let more = has_more.is_some_and(|s| s.get());
                    let busy = loading_more.is_some_and(|s| s.get());
                    (more || busy).then(|| view! {
                        <div class="mu-br-load-more-row">
                            <button
                                type="button"
                                class="af-v2-btn"
                                disabled=busy
                                on:click=move |_| {
                                    if let Some(cb) = on_load_more {
                                        cb.run(());
                                    }
                                }
                            >
                                {if busy { "Loading more…" } else { "Load More" }}
                            </button>
                        </div>
                    })
                }}
            </section>
        }
    }

    /// Maps well-known `MusicSectionToken` shortcuts to direct routes if applicable.
    pub(crate) fn resolve_known_see_all_route(
        token: Option<&MusicSectionToken>,
    ) -> Option<&'static str> {
        let raw = token?.as_str().trim();
        match raw {
            "new_releases" => Some("/music/new"),
            "moods" => Some("/music/moods"),
            "charts" => Some("/music/charts"),
            "radio" => Some("/music/radio"),
            _ => None,
        }
    }
}

use browse::{
    classify_error_message, resolve_known_see_all_route, use_browse_cache, use_online_signal,
    use_scroll_restoration, BrowseErrorView, BrowseSeeAllView, BrowseShelf, SeeAllShelfState,
};

/// Normalized shelf titles already owned and rendered by `<ForYouShelves />` at the top of Home.
const PERSONAL_HOME_SHELF_TITLES: &[&str] = &[
    "top picks",
    "top picks for you",
    "made for you",
    "recently played",
    "heavy rotation",
    "stations for you",
    "friends are listening to",
];

/// Deduplicates editorial shelves from `/api/hub/music/home` against the personal shelves
/// rendered above them by `<ForYouShelves />` and against duplicate shelf IDs/titles.
pub(crate) fn dedupe_editorial_home_shelves(shelves: Vec<MusicShelf>) -> Vec<MusicShelf> {
    let mut seen_ids = std::collections::HashSet::new();
    let mut seen_titles = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(shelves.len());

    for shelf in shelves {
        let norm_title = shelf.title.trim().to_ascii_lowercase();
        if PERSONAL_HOME_SHELF_TITLES.contains(&norm_title.as_str()) {
            continue;
        }
        let norm_id = shelf.id.trim().to_ascii_lowercase();
        if !norm_id.is_empty() && !seen_ids.insert(norm_id) {
            continue;
        }
        if !norm_title.is_empty() && !seen_titles.insert(norm_title) {
            continue;
        }
        out.push(shelf);
    }

    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HomeErrorPlan {
    /// Neither section is showing a consolidated or partial error.
    Normal,
    /// Both sections failed (or editorial has nothing to show when For You failed):
    /// show one full error card that reloads both.
    Combined { message: String },
    /// For You failed while editorial shelves are ready: quiet inline note for For You.
    ForYouQuiet,
    /// Editorial failed while For You is ready/warming up: quiet inline note for Editorial.
    EditorialQuiet,
    /// One section failed while the other is still loading: hold off rendering the error card
    /// until the peer settles so Home never flashes a duplicate red box.
    WaitForPeer,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HomeEditorialOutcome {
    Loading,
    HasShelves,
    Empty,
    Error(String),
}

pub(crate) fn plan_home_errors(
    for_you: &crate::pages::music::for_you::ForYouHomeStatus,
    editorial: &HomeEditorialOutcome,
) -> HomeErrorPlan {
    use crate::pages::music::for_you::ForYouHomeStatus;
    match (for_you, editorial) {
        (ForYouHomeStatus::Error(fy_err), HomeEditorialOutcome::Error(ed_msg)) => {
            let message = if !ed_msg.trim().is_empty() {
                ed_msg.clone()
            } else {
                fy_err.message.clone()
            };
            HomeErrorPlan::Combined { message }
        }
        (ForYouHomeStatus::Error(fy_err), HomeEditorialOutcome::Empty) => HomeErrorPlan::Combined {
            message: fy_err.message.clone(),
        },
        (ForYouHomeStatus::Error(_), HomeEditorialOutcome::HasShelves) => {
            HomeErrorPlan::ForYouQuiet
        }
        (ForYouHomeStatus::Ready | ForYouHomeStatus::Empty, HomeEditorialOutcome::Error(_)) => {
            HomeErrorPlan::EditorialQuiet
        }
        (ForYouHomeStatus::Error(_), HomeEditorialOutcome::Loading)
        | (ForYouHomeStatus::Loading, HomeEditorialOutcome::Error(_)) => HomeErrorPlan::WaitForPeer,
        _ => HomeErrorPlan::Normal,
    }
}

#[component]
pub fn MusicHomePage() -> impl IntoView {
    use crate::pages::music::for_you::{ForYouHomeStatus, ForYouShelves};
    let app = crate::app();
    let music = music_ctx();
    let cache = use_browse_cache();
    let online = use_online_signal();
    let route_key = "/music".to_string();

    let cached_home = cache.get_shelf_page("home");
    let data = RwSignal::new(cached_home.as_ref().map(|c| Ok(c.value.clone())));
    let see_all_view = RwSignal::new(cache.get_see_all(&route_key));
    let reload = RwSignal::new(0u64);
    let for_you_status = RwSignal::new(ForYouHomeStatus::Loading);
    let for_you_reload = RwSignal::new(0u64);
    let canceler = StoredValue::new_local(RequestCanceler::new());

    on_cleanup(move || {
        canceler.with_value(RequestCanceler::abort);
    });

    let ready = Signal::derive(move || data.with(|d| matches!(d, Some(Ok(_)))));
    use_scroll_restoration(cache, route_key.clone(), ready);

    Effect::new(move |_| {
        let rev = reload.get();
        let cur_lib_rev = cache.library_rev();
        let existing = cache.get_shelf_page("home");
        let must_fetch = rev > 0
            || existing
                .as_ref()
                .is_none_or(|c| c.needs_refresh(cur_lib_rev));

        if let Some(c) = existing.as_ref() {
            if data.with_untracked(Option::is_none) {
                data.set(Some(Ok(c.value.clone())));
            }
        }
        if must_fetch {
            if existing.is_none() {
                data.set(None);
            }
            let c = canceler.get_value();
            spawn_local(async move {
                if let Some(res) =
                    get_json_cancellable::<MusicShelfPage>("/api/hub/music/home", &c).await
                {
                    match res {
                        Ok(page) => {
                            cache.put_shelf_page("home".to_string(), page.clone());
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
        }
    });

    let open_see_all = Callback::new({
        let rk = route_key.clone();
        move |(shelf, token): (MusicShelf, Option<MusicSectionToken>)| {
            if let Some(path) = resolve_known_see_all_route(token.as_ref()) {
                app.navigate(path);
                return;
            }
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

    view! {
        {move || {
            if let Some(sa) = see_all_view.get() {
                return view! {
                    <BrowseSeeAllView
                        back_label="Listen Now"
                        title=sa.title
                        shelf=sa.shelf
                        on_back=close_see_all
                    />
                }.into_any();
            }

            let error_plan = Memo::new(move |_| {
                let fy = for_you_status.get();
                let ed = data.with(|d| match d {
                    None => HomeEditorialOutcome::Loading,
                    Some(Err(msg)) => HomeEditorialOutcome::Error(msg.clone()),
                    Some(Ok(page)) => {
                        if dedupe_editorial_home_shelves(page.shelves.clone()).is_empty() {
                            HomeEditorialOutcome::Empty
                        } else {
                            HomeEditorialOutcome::HasShelves
                        }
                    }
                });
                plan_home_errors(&fy, &ed)
            });
            let suppress_for_you_err = Signal::derive(move || {
                matches!(
                    error_plan.get(),
                    HomeErrorPlan::Combined { .. } | HomeErrorPlan::WaitForPeer
                )
            });
            let retry_both = Callback::new(move |()| {
                for_you_reload.update(|v| *v += 1);
                reload.update(|v| *v += 1);
            });

            let rk = route_key.clone();
            view! {
                <section class="mu-section mu-br-home">
                    <MusicPageHeader title="Listen Now">
                        <div class="mu-br-home-links">
                            <a
                                href="/music/friends"
                                class="af-v2-btn"
                                on:click=crate::pages::tube_views::go(app, "/music/friends".to_string())
                            >
                                <Icon name=IconName::Headphones class="af-icon--sm" />
                                <span>"Friends"</span>
                            </a>
                            <a
                                href="/music/replay"
                                class="af-v2-btn"
                                on:click=crate::pages::tube_views::go(app, "/music/replay".to_string())
                            >
                                <Icon name=IconName::Award class="af-icon--sm" />
                                <span>"Replay"</span>
                            </a>
                            <a
                                href="/music/history"
                                class="af-v2-btn"
                                on:click=crate::pages::tube_views::go(app, "/music/history".to_string())
                            >
                                <Icon name=IconName::History class="af-icon--sm" />
                                <span>"History"</span>
                            </a>
                        </div>
                        <button
                            type="button"
                            class="af-v2-icon-btn mu-br-settings-btn"
                            data-variant="ghost"
                            aria-label="Music settings"
                            title="Music settings"
                            aria-haspopup="dialog"
                            aria-expanded=move || {
                                music
                                    .is_some_and(|m| m.audio_settings_open.get())
                                    .to_string()
                            }
                            on:click=move |_| {
                                if let Some(m) = music {
                                    m.audio_settings_open.set(true);
                                }
                            }
                        >
                            <Icon name=IconName::Settings class="af-icon--sm" />
                        </button>
                    </MusicPageHeader>

                    <ForYouShelves
                        status_out=for_you_status
                        reload_trigger=for_you_reload
                        suppress_error=suppress_for_you_err
                    />

                    {move || match error_plan.get() {
                        HomeErrorPlan::Combined { message } => view! {
                            <BrowseErrorView
                                message=message
                                online=online
                                on_retry=retry_both
                            />
                        }.into_any(),
                        HomeErrorPlan::EditorialQuiet => view! {
                            <MusicLoadFailed
                                what="more music"
                                on_retry=Callback::new(move |()| reload.update(|v| *v += 1))
                            />
                        }.into_any(),
                        _ => match data.get() {
                            // "For you" above shows the page's loading shape until it is here.
                            None if for_you_status.get() == ForYouHomeStatus::Loading => ().into_any(),
                            None => view! { <MusicLoading kind=MusicLoadingKind::Shelves /> }.into_any(),
                            Some(Err(_)) => ().into_any(),
                            Some(Ok(page)) => {
                                let editorial_shelves = dedupe_editorial_home_shelves(page.shelves);
                                if editorial_shelves.is_empty() {
                                    return ().into_any();
                                }

                                let rk_ed = rk.clone();
                                view! {
                                    <>
                                        {editorial_shelves
                                            .into_iter()
                                            .map(|shelf| {
                                                let is_two_row = shelf.style == MusicShelfStyle::SquareGrid;
                                                view! {
                                                    <BrowseShelf
                                                        shelf=shelf
                                                        route_key=rk_ed.clone()
                                                        two_row_grid=is_two_row
                                                        on_see_all=open_see_all
                                                    />
                                                }
                                            })
                                            .collect_view()}
                                    </>
                                }.into_any()
                            }
                        },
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
    fn resolves_known_see_all_shortcut_tokens() {
        assert_eq!(
            resolve_known_see_all_route(Some(&MusicSectionToken("new_releases".to_string()))),
            Some("/music/new")
        );
        assert_eq!(
            resolve_known_see_all_route(Some(&MusicSectionToken("moods".to_string()))),
            Some("/music/moods")
        );
        assert_eq!(
            resolve_known_see_all_route(Some(&MusicSectionToken("opaque_token_xyz".to_string()))),
            None
        );
        assert_eq!(resolve_known_see_all_route(None), None);
    }

    #[test]
    fn formats_missing_entity_copy_without_repeating_not_found() {
        assert_eq!(
            browse::not_found_copy(Some("album"), "Album not found"),
            (
                "Album unavailable",
                "This album is no longer available.",
                IconName::Disc3
            )
        );
        assert_eq!(
            browse::not_found_copy(Some("artist"), "Artist not found"),
            (
                "Artist unavailable",
                "This artist is no longer available.",
                IconName::Mic2
            )
        );
        assert_eq!(
            browse::not_found_copy(None, "Song not found"),
            (
                "Song unavailable",
                "This song is no longer available.",
                IconName::Music
            )
        );
    }

    #[test]
    fn dedupes_editorial_home_shelves_against_for_you_and_duplicates() {
        let mk = |id: &str, title: &str| MusicShelf {
            id: id.to_string(),
            title: title.to_string(),
            subtitle: None,
            style: MusicShelfStyle::Cards,
            items: Vec::new(),
            see_all: None,
        };
        let input = vec![
            mk("fy_dup_1", "Recently Played"),
            mk("fy_dup_2", "Made for You"),
            mk("fy_dup_3", "Top Picks for You"),
            mk("fy_dup_4", "Stations for You"),
            mk("fy_dup_5", "Heavy Rotation"),
            mk("home_hero", "Featured Albums"),
            mk("home_hero", "Featured Albums Duplicate Id"),
            mk("home_hero_2", "featured albums"),
            mk("home_new", "New Releases"),
        ];
        let out = dedupe_editorial_home_shelves(input);
        let titles: Vec<&str> = out.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(titles, vec!["Featured Albums", "New Releases"]);
    }

    #[test]
    fn browse_track_index_caches_by_track_ref_and_video_id() {
        let cache = browse::BrowseCache::for_user(Some("u-track-idx".to_string()), None);
        let trk = MusicTrack {
            track_ref: "trk_demo_001".to_string(),
            video_id: Some("mdmAtv00001".to_string()),
            title: "Beacon Over West Pier".to_string(),
            ..Default::default()
        };
        cache.index_track(&trk);
        assert_eq!(
            cache.lookup_cached_track("trk_demo_001").map(|t| t.title),
            Some("Beacon Over West Pier".to_string())
        );
        assert_eq!(
            cache.lookup_cached_track("yt:mdmAtv00001").map(|t| t.title),
            Some("Beacon Over West Pier".to_string())
        );
    }

    #[test]
    fn browse_scroll_and_rail_offsets_round_trip() {
        let cache = browse::BrowseCache::for_user(Some("u-scroll".to_string()), None);
        cache.save_scroll_top("/music/new", 420.5);
        cache.save_rail_scroll("/music/new", "new_hero", 312.0);
        assert_eq!(cache.get_scroll_top("/music/new"), Some(420.5));
        assert_eq!(cache.get_rail_scroll("/music/new", "new_hero"), Some(312.0));
    }

    #[test]
    fn browse_cache_put_without_owner_keeps_earlier_entries() {
        // Simulates async spawn_local / DOM event listeners (no Leptos Owner active):
        // handles created for the same user share and retain earlier cached entries.
        let h1 = browse::BrowseCache::for_user(Some("u-alex".to_string()), None);
        h1.put_shelf_page(
            "home".to_string(),
            MusicShelfPage {
                title: Some("Home".to_string()),
                shelves: Vec::new(),
                next_cursor: None,
            },
        );
        h1.save_scroll_top("/music", 360.0);

        // Second put from a copied handle without Owner keeps earlier entries intact.
        let h2 = h1;
        h2.put_shelf_page(
            "new".to_string(),
            MusicShelfPage {
                title: Some("New".to_string()),
                shelves: Vec::new(),
                next_cursor: None,
            },
        );

        let h3 = browse::BrowseCache::for_user(Some("u-alex".to_string()), None);
        assert_eq!(
            h3.get_shelf_page("home").and_then(|c| c.value.title),
            Some("Home".to_string())
        );
        assert_eq!(
            h3.get_shelf_page("new").and_then(|c| c.value.title),
            Some("New".to_string())
        );
        assert_eq!(h3.get_scroll_top("/music"), Some(360.0));
    }

    #[test]
    fn browse_cache_drops_late_put_after_user_switch_and_starts_empty() {
        let alex = browse::BrowseCache::for_user(Some("u-alex-switch".to_string()), None);
        alex.put_shelf_page(
            "home".to_string(),
            MusicShelfPage {
                title: Some("Alex Home".to_string()),
                shelves: Vec::new(),
                next_cursor: None,
            },
        );
        alex.save_scroll_top("/music", 250.0);

        // Sign out and sign in as Sam -> cache starts empty.
        let _signed_out = browse::BrowseCache::for_user(None, None);
        let sam = browse::BrowseCache::for_user(Some("u-sam-switch".to_string()), None);
        assert!(sam.get_shelf_page("home").is_none());
        assert!(sam.get_scroll_top("/music").is_none());

        // Late async reply arriving for Alex's stale handle is silently dropped.
        alex.put_shelf_page(
            "home".to_string(),
            MusicShelfPage {
                title: Some("Stale Alex Reply".to_string()),
                shelves: Vec::new(),
                next_cursor: None,
            },
        );
        alex.save_scroll_top("/music", 999.0);
        assert!(sam.get_shelf_page("home").is_none());
        assert!(sam.get_scroll_top("/music").is_none());
        assert!(alex.get_shelf_page("home").is_none());
    }

    #[test]
    fn browse_cache_bounds_lyrics_credits_library_searches_and_scroll_maps() {
        let cache = browse::BrowseCache::for_user(Some("u-bounds".to_string()), None);
        for i in 0..70 {
            let key = format!("k{i}");
            cache.put_lyrics(key.clone(), MusicLyrics::default());
            cache.put_credits(key.clone(), MusicCredits::default());
            cache.put_library_search(key.clone(), MusicLibrarySearchResponse::default());
            cache.save_scroll_top(&format!("/music/r/{i}"), i as f64);
        }
        for i in 0..150 {
            cache.save_rail_scroll("/music", &format!("shelf_{i}"), i as f64);
        }

        // Oldest keys evicted, newest keys retained.
        assert!(cache.get_lyrics("k0").is_none());
        assert!(cache.get_lyrics("k69").is_some());
        assert!(cache.get_credits("k0").is_none());
        assert!(cache.get_credits("k69").is_some());
        assert!(cache.get_library_search("k0").is_none());
        assert!(cache.get_library_search("k69").is_some());
        assert!(cache.get_scroll_top("/music/r/0").is_none());
        assert_eq!(cache.get_scroll_top("/music/r/69"), Some(69.0));
        assert!(cache.get_rail_scroll("/music", "shelf_0").is_none());
        assert_eq!(cache.get_rail_scroll("/music", "shelf_149"), Some(149.0));
    }

    #[test]
    fn classifies_404_as_not_found_for_search_music_cta() {
        let err = crate::api::ApiErr {
            status: 404,
            code: "not_found".to_string(),
            message: "Album not found".to_string(),
        };
        let msg = browse::classify_error_message(&err, true);
        assert!(browse::is_not_found_error(&msg));

        let generic_404 = crate::api::ApiErr {
            status: 404,
            code: String::new(),
            message: "Missing item".to_string(),
        };
        let msg2 = browse::classify_error_message(&generic_404, true);
        assert!(browse::is_not_found_error(&msg2));

        let err_500 = crate::api::ApiErr {
            status: 500,
            code: "internal".to_string(),
            message: "Server error".to_string(),
        };
        let msg3 = browse::classify_error_message(&err_500, true);
        assert!(!browse::is_not_found_error(&msg3));
    }

    #[test]
    fn browse_cache_stores_for_you_per_user_and_drops_late_puts() {
        let alex = browse::BrowseCache::for_user(Some("u-fy-alex".to_string()), None);
        alex.put_for_you(MusicForYouPage {
            onboarding_needed: false,
            top_picks: vec![MusicItem::Track(MusicTrack {
                track_ref: "trk_fy_1".to_string(),
                title: "Cached Pick".to_string(),
                ..Default::default()
            })],
            ..Default::default()
        });
        assert_eq!(alex.get_for_you().map(|c| c.value.top_picks.len()), Some(1));
        assert_eq!(
            alex.lookup_cached_track("trk_fy_1").map(|t| t.title),
            Some("Cached Pick".to_string())
        );

        let sam = browse::BrowseCache::for_user(Some("u-fy-sam".to_string()), None);
        assert!(sam.get_for_you().is_none());

        // Late put from Alex's stale handle is silently dropped.
        alex.put_for_you(MusicForYouPage::default());
        assert!(sam.get_for_you().is_none());
    }

    #[test]
    fn scroll_input_helpers_identify_keys_and_scrollbar_hits() {
        assert!(browse::is_scroll_key("ArrowDown"));
        assert!(browse::is_scroll_key("PageDown"));
        assert!(browse::is_scroll_key(" "));
        assert!(!browse::is_scroll_key("a"));
        assert!(!browse::is_scroll_key("/"));

        // Vertical scrollbar area on right edge of 1000px container (clientWidth=985)
        assert!(browse::is_scrollbar_pointer_hit(
            992.0, 200.0, 0.0, 0.0, 1000.0, 800.0, 985.0, 800.0, 985.0, 2400.0
        ));
        // Middle of page is not a scrollbar hit
        assert!(!browse::is_scrollbar_pointer_hit(
            500.0, 200.0, 0.0, 0.0, 1000.0, 800.0, 985.0, 800.0, 985.0, 2400.0
        ));
        // No overflow -> never a scrollbar hit
        assert!(!browse::is_scrollbar_pointer_hit(
            992.0, 200.0, 0.0, 0.0, 1000.0, 800.0, 1000.0, 800.0, 1000.0, 800.0
        ));
    }

    #[test]
    fn consolidates_home_error_states_for_dual_and_partial_failures() {
        use crate::pages::music::for_you::{ForYouHomeStatus, PersonalError, PersonalErrorKind};
        let fy_err = ForYouHomeStatus::Error(PersonalError {
            kind: PersonalErrorKind::Server,
            title: "Something went wrong".to_string(),
            message: "YouTube Music did not answer.".to_string(),
            can_retry: true,
        });
        assert_eq!(
            plan_home_errors(
                &fy_err,
                &HomeEditorialOutcome::Error("YouTube Music did not answer.".to_string())
            ),
            HomeErrorPlan::Combined {
                message: "YouTube Music did not answer.".to_string()
            }
        );
        assert_eq!(
            plan_home_errors(&fy_err, &HomeEditorialOutcome::HasShelves),
            HomeErrorPlan::ForYouQuiet
        );
        assert_eq!(
            plan_home_errors(
                &ForYouHomeStatus::Ready,
                &HomeEditorialOutcome::Error("502".to_string())
            ),
            HomeErrorPlan::EditorialQuiet
        );
        assert_eq!(
            plan_home_errors(&fy_err, &HomeEditorialOutcome::Loading),
            HomeErrorPlan::WaitForPeer
        );
        assert_eq!(
            plan_home_errors(
                &ForYouHomeStatus::Loading,
                &HomeEditorialOutcome::Error("502".to_string())
            ),
            HomeErrorPlan::WaitForPeer
        );
        assert_eq!(
            plan_home_errors(&ForYouHomeStatus::Ready, &HomeEditorialOutcome::HasShelves),
            HomeErrorPlan::Normal
        );
    }
}
