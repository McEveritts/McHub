//! Background official-artist lookups for pending subscription import reviews.

use crate::state::AppState;
use std::sync::Arc;
use tokio::sync::{watch, Notify};

/// Wakes the classifier when a review appears, so it does not have to poll quickly.
#[derive(Debug, Default)]
pub struct ImportClassifier {
    wake: Notify,
}

impl ImportClassifier {
    /// Call after a review is created or replaced.
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    pub async fn woken(&self) {
        self.wake.notified().await;
    }
}

/// Runs the classifier until `shutdown_rx` turns `true`.
pub async fn run_import_classifier(_state: Arc<AppState>, mut shutdown_rx: watch::Receiver<bool>) {
    let _ = shutdown_rx.wait_for(|v| *v).await;
}

/// True while lookups are held back by upstream rate limits or bot checks.
pub fn check_paused(_state: &AppState) -> bool {
    false
}
