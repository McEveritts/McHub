//! Play on TV: server-proxied Jellyfin session remote control (`/api/hub/media/remote/...`).

use crate::state::AppState;
use axum::Router;
use std::sync::Arc;

/// Sub-router merged into `crate::player::router()` under `/api/hub`.
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
}
