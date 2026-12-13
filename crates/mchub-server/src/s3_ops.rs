//! S3 Off-Site Backups Phase 2 (listing, health probe, remote retention pruning, download).

use std::sync::Arc;

use axum::Router;

use crate::state::AppState;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
}

pub async fn prune_s3_backups_if_configured(_state: &AppState) {}
