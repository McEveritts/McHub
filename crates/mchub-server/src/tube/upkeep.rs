//! Keeps the connection to YouTube ready, so that the first video after a quiet night starts as
//! fast as any other, and alerts admins if YouTube signs the shared account out.

use crate::state::AppState;
use crate::webhooks::{self, AlertEvent};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

/// Pause between two rounds. The visitor session is renewed an hour before it is due, so a
/// round that fails has several successors.
const EVERY: Duration = Duration::from_secs(10 * 60);

/// If the shared YouTube account is signed out, enqueues a deduplicated admin alert (keyed by
/// the dead session's opaque cookie fingerprint so each outage notifies once).
pub async fn handle_signed_out_if_needed(state: &Arc<AppState>) {
    let Some(account) = state.tube.engine.account() else {
        return;
    };
    let Some(fingerprint) = account.signed_out_fingerprint() else {
        return;
    };
    webhooks::enqueue_and_dispatch(
        Arc::clone(state),
        AlertEvent::YouTubeAccountSignedOut {
            fingerprint,
            detail: None,
        },
    )
    .await;
}

/// Runs until shutdown, the first round right away.
pub async fn run_upkeep(state: Arc<AppState>, mut shutdown: watch::Receiver<bool>) {
    if !state.config.tube.enabled || state.config.demo_mode {
        return;
    }
    let mut every = tokio::time::interval(EVERY);
    loop {
        tokio::select! {
            _ = shutdown.changed() => return,
            _ = every.tick() => {
                tokio::select! {
                    _ = shutdown.changed() => return,
                    () = state.tube.engine.upkeep() => {}
                }
                handle_signed_out_if_needed(&state).await;
            }
            _ = state.tube.signed_out_notify.notified() => {
                handle_signed_out_if_needed(&state).await;
            }
        }
    }
}
