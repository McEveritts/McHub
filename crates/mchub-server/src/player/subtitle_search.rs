//! Remote subtitle search and download (`/api/hub/media/{item_id}/subtitles/{search,download}`).

use crate::state::AppState;
use axum::Router;
use std::sync::Arc;

/// Sub-router merged into `crate::player::router()` under `/api/hub`.
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
}
