//! Server-side Native Library browse, Title Detail, Season/Episode, and Favorite/Played endpoints
//! (`/api/hub/library/...`).

pub mod demo;
pub mod jf;

use crate::state::AppState;
use axum::Router;
use std::sync::Arc;

/// Per-server state for Native Library rate limiters, Demo Mode user-data overlay,
/// and short-TTL views/genres caches.
#[derive(Default)]
pub struct LibraryState {}

impl LibraryState {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Native Library sub-router merged into `crate::media::router()` under `/api/hub`.
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
}
