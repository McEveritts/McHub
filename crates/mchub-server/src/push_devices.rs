//! Web Push Device Management endpoints (`/api/hub/push-devices/*`).

use std::sync::Arc;

use axum::Router;
use mchub_models::PushDeviceSummary;

use crate::auth::derive_device_label;
use crate::db::StoredWebPushSubscription;
use crate::state::AppState;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
}

pub fn summaries_from_stored(rows: &[StoredWebPushSubscription]) -> Vec<PushDeviceSummary> {
    rows.iter()
        .map(|row| PushDeviceSummary {
            id: row.id.clone(),
            device_label: derive_device_label(row.user_agent.as_deref()),
            created_at: row.created_at.clone(),
            last_used_at: row.last_used_at.clone(),
            is_current: false,
        })
        .collect()
}
