//! Keeps the connection to YouTube ready, so that the first video after a quiet night starts as
//! fast as any other, recovers a signed-out account via the optional keeper socket once, and
//! alerts admins at most once per dead session if recovery is unconfigured or fails.

use crate::state::AppState;
use crate::tube::keeper::KeeperRecoveryOutcome;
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

/// If the shared YouTube account is signed out, tries recovery through the optional Unix-socket
/// keeper (never touching a `Missing` account), and enqueues at most one admin alert per dead
/// session if the keeper is unconfigured or cannot recover the session.
pub async fn handle_signed_out_if_needed(state: &Arc<AppState>) {
    let Some(account) = state.tube.engine.account() else {
        return;
    };
    let Some(fingerprint) = account.signed_out_fingerprint() else {
        clear_signed_out_alert(state);
        return;
    };
    match state
        .tube
        .keeper
        .try_recover_signed_out(
            &state.tube.engine,
            &state.tube.youtube_account,
            &fingerprint,
        )
        .await
    {
        KeeperRecoveryOutcome::Recovered => {
            clear_signed_out_alert(state);
            let db = state.db.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let _ = db.record_audit(
                    None,
                    "tube_account_refreshed",
                    "tube",
                    "account",
                    "Refreshed McHub's YouTube account from the keeper",
                    None,
                );
            })
            .await;
        }
        KeeperRecoveryOutcome::Aborted | KeeperRecoveryOutcome::AlreadyAttempted => {}
        KeeperRecoveryOutcome::NotConfigured => {
            if claim_signed_out_alert(state, &fingerprint) {
                webhooks::enqueue_and_dispatch(
                    Arc::clone(state),
                    AlertEvent::YouTubeAccountSignedOut {
                        fingerprint,
                        detail: None,
                    },
                )
                .await;
            }
        }
        KeeperRecoveryOutcome::Failed(reason) => {
            if claim_signed_out_alert(state, &fingerprint) {
                webhooks::enqueue_and_dispatch(
                    Arc::clone(state),
                    AlertEvent::YouTubeAccountSignedOut {
                        fingerprint,
                        detail: Some(reason),
                    },
                )
                .await;
            }
        }
    }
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
