//! Synchronized Watch Party (SyncPlay Rooms) REST + WebSocket engine (`/api/hub/syncplay/*`).

use std::sync::Arc;

use axum::Router;

use crate::state::AppState;

#[derive(Default)]
pub struct SyncPlayState {}

impl SyncPlayState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn disconnect_session(&self, _user_id: &str, _session_hash: &str) {}

    pub fn disconnect_other_sessions(&self, _user_id: &str, _keep_session_hash: &str) {}

    pub fn disconnect_user(&self, _user_id: &str) {}

    pub fn reap_idle_rooms(&self) -> usize {
        0
    }

    pub fn close_all(&self) {}
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
}
