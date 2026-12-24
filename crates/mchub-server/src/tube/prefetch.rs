//! `POST /prefetch/{id}`: gets a video ready that the viewer is about to open.
//!
//! A prefetch is a guess, and a wrong one costs a request YouTube counts. So it never waits for
//! a turn, and is left out whenever there is anything better to do: see
//! [`mchub_youtube::Lane::Likely`] for the limits towards YouTube.

use super::routes::{require_video_id, start_position, viewer_for, StartQuery};
use super::service::TubeAuthUser;
use super::warm::warm_guess;
use crate::error::ApiResult;
use crate::state::{AppState, LoginRateLimiter};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use mchub_youtube::Lane;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Prefetches one person may start per minute, one at a time.
pub const PER_MINUTE: usize = 20;
/// Prefetches running at the same time on this server.
pub const AT_ONCE: usize = 2;

pub struct Prefetches {
    limiter: LoginRateLimiter,
    busy: Arc<Mutex<HashSet<String>>>,
    slots: Arc<Semaphore>,
}

impl Default for Prefetches {
    fn default() -> Self {
        Self {
            limiter: LoginRateLimiter::new(PER_MINUTE, Duration::from_secs(60)),
            busy: Arc::default(),
            slots: Arc::new(Semaphore::new(AT_ONCE)),
        }
    }
}

/// Permission for one prefetch, given back when dropped.
#[derive(Debug)]
struct Turn {
    busy: Arc<Mutex<HashSet<String>>>,
    user_id: String,
    _slot: OwnedSemaphorePermit,
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut busy = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        busy.remove(&self.user_id);
    }
}

impl Prefetches {
    /// A turn, or `None` if this one has to be left out.
    fn turn(&self, user_id: &str) -> Option<Turn> {
        let slot = Arc::clone(&self.slots).try_acquire_owned().ok()?;
        let mut busy = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        if busy.contains(user_id) || self.limiter.check_and_record(user_id).is_err() {
            return None;
        }
        busy.insert(user_id.to_string());
        Some(Turn {
            busy: Arc::clone(&self.busy),
            user_id: user_id.to_string(),
            _slot: slot,
        })
    }
}

/// Always answers at once: whether the video gets prefetched is nobody's concern.
pub(super) async fn prefetch_handler(
    State(state): State<Arc<AppState>>,
    auth: TubeAuthUser,
    Path(video_id): Path<String>,
    Query(query): Query<StartQuery>,
) -> ApiResult<StatusCode> {
    require_video_id(&video_id)?;
    if !state.config.demo_mode {
        if let Some(turn) = state.tube.prefetches.turn(&auth.user_id) {
            tokio::spawn(async move {
                let _turn = turn;
                prefetch(&state, &auth.user_id, &video_id, &query).await;
            });
        }
    }
    Ok(StatusCode::ACCEPTED)
}

async fn prefetch(state: &Arc<AppState>, user_id: &str, video_id: &str, query: &StartQuery) {
    let engine = &state.tube.engine;
    if engine.cached_watch(video_id).is_none() && engine.player_under_pressure() {
        return;
    }
    let watch = match engine.extract_play(video_id, Lane::Likely).await {
        Ok(watch) => watch,
        Err(err) => {
            tracing::debug!(error = %err, video_id, "Video not prefetched");
            return;
        }
    };
    let viewer = viewer_for(state, user_id, video_id).await;
    let start = start_position(query, &viewer, watch.player.duration_secs());
    warm_guess(state, &watch, &viewer.prefs, start).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_at_a_time_per_person_and_few_in_total() {
        let prefetches = Prefetches::default();
        let first = prefetches.turn("alex").unwrap();
        assert!(prefetches.turn("alex").is_none(), "one is running");
        let second = prefetches.turn("sam").unwrap();
        assert!(prefetches.turn("kim").is_none(), "the server is busy");
        drop(second);
        assert!(prefetches.turn("alex").is_none());
        drop(first);
        assert!(prefetches.turn("alex").is_some());
    }

    #[test]
    fn a_person_gets_so_many_a_minute() {
        let prefetches = Prefetches::default();
        let granted = (0..50).filter(|_| prefetches.turn("alex").is_some());
        assert_eq!(granted.count(), PER_MINUTE);
        assert!(prefetches.turn("sam").is_some());
    }
}
