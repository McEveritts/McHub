//! Keeps the connection to YouTube ready, so that the first video after a quiet night starts as
//! fast as any other.

use crate::state::AppState;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

/// Pause between two rounds. The visitor session is renewed an hour before it is due, so a
/// round that fails has several successors.
const EVERY: Duration = Duration::from_secs(10 * 60);

/// Runs until shutdown, the first round right away.
pub async fn run_upkeep(state: Arc<AppState>, mut shutdown: watch::Receiver<bool>) {
    if !state.config.tube.enabled || state.config.demo_mode {
        return;
    }
    let mut every = tokio::time::interval(EVERY);
    loop {
        tokio::select! {
            _ = shutdown.changed() => return,
            _ = every.tick() => {}
        }
        tokio::select! {
            _ = shutdown.changed() => return,
            () = state.tube.engine.upkeep() => {}
        }
    }
}
