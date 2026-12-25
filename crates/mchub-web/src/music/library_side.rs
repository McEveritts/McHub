//! What the side column of the library shows: pins, folders, playlists and which kinds of
//! content exist. It lives as long as the signed-in shell, so moving between library pages
//! neither empties the column nor makes its rows jump.

use leptos::prelude::*;
use mchub_models::{
    MusicComposerSummary, MusicGenreSummary, MusicLibraryPage, MusicPin, MusicPlaylistFolder,
    MusicPlaylistSummary,
};
use wasm_bindgen_futures::spawn_local;

use crate::api::api_get;
use crate::pages::music::folders::has_meaningful_genres;

#[derive(Clone, Copy)]
pub struct LibrarySide {
    pub pins: RwSignal<Vec<MusicPin>>,
    pub folders: RwSignal<Vec<MusicPlaylistFolder>>,
    pub playlists: RwSignal<Vec<MusicPlaylistSummary>>,
    /// The playlists came from the server at least once.
    pub playlists_loaded: RwSignal<bool>,
    /// The first request for the playlists has ended, with or without an answer.
    pub playlists_settled: RwSignal<bool>,
    pub has_genres: RwSignal<bool>,
    pub has_composers: RwSignal<bool>,
    /// The server has said once which of genres and composers exist.
    pub kinds_settled: RwSignal<bool>,
    /// How far the column is scrolled.
    pub scroll_top: StoredValue<i32>,
}

impl LibrarySide {
    fn new() -> Self {
        Self {
            pins: RwSignal::new(Vec::new()),
            folders: RwSignal::new(Vec::new()),
            playlists: RwSignal::new(Vec::new()),
            playlists_loaded: RwSignal::new(false),
            playlists_settled: RwSignal::new(false),
            has_genres: RwSignal::new(false),
            has_composers: RwSignal::new(false),
            kinds_settled: RwSignal::new(false),
            scroll_top: StoredValue::new(0),
        }
    }

    pub fn set_playlists(&self, list: Vec<MusicPlaylistSummary>) {
        let _ = self.playlists.try_set(list);
        let _ = self.playlists_loaded.try_set(true);
        let _ = self.playlists_settled.try_set(true);
    }

    /// Asks in the background which optional kinds of content the library has. Without an answer
    /// (offline, server away) the rows stay: a missing row would say that there are none.
    pub fn load_kinds(self) {
        spawn_local(async move {
            let genres = api_get::<MusicLibraryPage<MusicGenreSummary>>(
                "/api/hub/music/library/genres?limit=2",
            )
            .await;
            let composers = api_get::<MusicLibraryPage<MusicComposerSummary>>(
                "/api/hub/music/library/composers?limit=1",
            )
            .await;
            let answered = genres.is_ok() && composers.is_ok();
            if let Ok(page) = genres {
                let _ = self.has_genres.try_set(has_meaningful_genres(&page));
            }
            if let Ok(page) = composers {
                let _ = self.has_composers.try_set(page.total > 0);
            }
            if answered {
                let _ = self.kinds_settled.try_set(true);
            }
        });
    }
}

/// Call once in the signed-in shell.
pub fn provide_library_side() {
    provide_context(LibrarySide::new());
}

pub fn library_side() -> LibrarySide {
    use_context::<LibrarySide>().unwrap_or_else(LibrarySide::new)
}
