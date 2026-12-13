//! Live TV EPG Timetable Guide (`/api/hub/epg/*`).

pub mod demo;
pub mod jf;

use std::sync::Arc;

use axum::Router;

use crate::state::AppState;

#[derive(Default)]
pub struct EpgState {}

impl EpgState {
    pub fn new() -> Self {
        Self::default()
    }
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
}
