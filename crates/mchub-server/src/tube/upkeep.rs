//! Keeps the connection to YouTube ready, so that the first video after a quiet night starts as
//! fast as any other, recovers a signed-out account via the optional keeper socket once, and
//! alerts admins if recovery is unconfigured or fails.

use crate::state::AppState;
use crate::tube::keeper::KeeperRecoveryOutcome;
use crate::webhooks::{self, AlertEvent};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

/// Pause between two rounds. The visitor session is renewed an hour before it is due, so a
/// round that fails has several successors.
const EVERY: Duration = Duration::from_secs(10 * 60);

/// If the shared YouTube account is signed out, tries at most one recovery through the optional
/// Unix-socket keeper (never touching a `Missing` account), and enqueues a deduplicated admin
/// alert if the keeper is unconfigured or cannot recover the session.
pub async fn handle_signed_out_if_needed(state: &Arc<AppState>) {
    let Some(account) = state.tube.engine.account() else {
        return;
    };
    let Some(fingerprint) = account.signed_out_fingerprint() else {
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
            webhooks::enqueue_and_dispatch(
                Arc::clone(state),
                AlertEvent::YouTubeAccountSignedOut {
                    fingerprint,
                    detail: None,
                },
            )
            .await;
        }
        KeeperRecoveryOutcome::Failed(reason) => {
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
