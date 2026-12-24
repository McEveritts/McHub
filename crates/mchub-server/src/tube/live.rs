//! Broadcasts as DASH, with one upstream poll per broadcast however many people watch.

use crate::state::AppState;
use axum::Router;
use mchub_models::TubeLiveInfo;
use mchub_youtube::ExtractedWatch;
use std::sync::Arc;

/// Every broadcast somebody is watching.
#[derive(Default)]
pub struct LiveHub {}

/// Routes below `/api/hub/tube`.
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
}

/// Same-origin manifest URL for a broadcast (`None`: not a broadcast, or only HLS can play it).
pub fn manifest_url(_state: &AppState, _user_id: &str, _watch: &ExtractedWatch) -> Option<String> {
    None
}

pub fn live_info(_state: &AppState, _watch: &ExtractedWatch) -> Option<TubeLiveInfo> {
    None
}

/// Starts fetching what a player opening this broadcast asks for first. Returns at once.
pub fn warm(_state: &Arc<AppState>, _watch: &ExtractedWatch) {}
