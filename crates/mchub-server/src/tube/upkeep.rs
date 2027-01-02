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

/// Records `fingerprint` as alerted and returns `true` only if this dead session has not yet been
/// alerted in this process (preventing repeated alerts on subsequent upkeep ticks after delivery).
pub fn claim_signed_out_alert(state: &AppState, fingerprint: &str) -> bool {
    let mut last = state
        .tube
        .last_signed_out_alert_fp
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if last.as_deref() == Some(fingerprint) {
        return false;
    }
    *last = Some(fingerprint.to_string());
    true
}

/// Clears the remembered signed-out alert fingerprint after sign-in, recovery, or removal.
pub fn clear_signed_out_alert(state: &AppState) {
    *state
        .tube
        .last_signed_out_alert_fp
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
}

/// If the shared YouTube account is signed out, enqueues at most one admin alert per dead session
/// (keyed by its opaque cookie fingerprint so each outage notifies once, even after delivery).
pub async fn handle_signed_out_if_needed(state: &Arc<AppState>) {
    let Some(account) = state.tube.engine.account() else {
        return;
    };
    let Some(fingerprint) = account.signed_out_fingerprint() else {
        clear_signed_out_alert(state);
        return;
    };
    if !claim_signed_out_alert(state, &fingerprint) {
        return;
    }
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
                    () = async {
                        state.tube.engine.upkeep().await;
                        handle_signed_out_if_needed(&state).await;
                    } => {}
                }
            }
            _ = state.tube.signed_out_notify.notified() => {
                tokio::select! {
                    _ = shutdown.changed() => return,
                    () = handle_signed_out_if_needed(&state) => {}
                }
            }
        }
    }
}
