//! Keeps the server working when something in it panics.
//!
//! Release builds unwind, so a panic ends only the task it happens in. For one request that is
//! enough (see [`crashed_request`]). A background worker would stay dead while everything else
//! looks healthy, so those run under [`keep_running`], and work that must not take its
//! neighbours down with it goes through [`contain`].

use crate::error::ApiError;
use axum::response::{IntoResponse, Response};
use futures::FutureExt;
use std::any::Any;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::pin;
use std::time::Duration;
use tokio::time::Instant;

const MIN_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(5 * 60);
/// A worker that ran at least this long before it crashed is restarted quickly again.
const SETTLED_AFTER: Duration = Duration::from_secs(10 * 60);

/// Runs `start()` until it returns. When it panics, logs that and starts it again, waiting longer
/// each time it crashes soon after a start. Gives up only once `stop` resolves; a running worker
/// watches for shutdown itself.
pub async fn keep_running<F, Fut>(name: &str, stop: impl Future<Output = ()>, mut start: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = ()>,
{
    let mut stop = pin!(stop);
    let mut backoff = MIN_BACKOFF;
    loop {
        let started = Instant::now();
        let run = AssertUnwindSafe(async { start().await }).catch_unwind();
        let Err(payload) = run.await else {
            return;
        };
        if started.elapsed() >= SETTLED_AFTER {
            backoff = MIN_BACKOFF;
        }
        tracing::error!(
            worker = name,
            panic = panic_message(&*payload),
            retry_in_secs = backoff.as_secs(),
            "Background worker crashed; restarting it"
        );
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = &mut stop => return,
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

/// Runs one piece of work. If it panics, logs that and returns `None`, so the caller carries on.
pub async fn contain<T>(what: &str, work: impl Future<Output = T>) -> Option<T> {
    match AssertUnwindSafe(work).catch_unwind().await {
        Ok(result) => Some(result),
        Err(payload) => {
            tracing::error!(what, panic = panic_message(&*payload), "Task crashed");
            None
        }
    }
}

/// The answer to a request whose handler panicked: a normal `500`, with the cause only in the log.
pub fn crashed_request(payload: Box<dyn Any + Send>) -> Response {
    let message = panic_message(&*payload);
    ApiError::Internal(format!("Request handler crashed: {message}")).into_response()
}

fn panic_message(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown cause")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    #[tokio::test(start_paused = true)]
    async fn crashed_worker_is_restarted_with_growing_waits() {
        let starts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = Arc::clone(&starts);
        let begin = Instant::now();
        keep_running("test", std::future::pending(), move || {
            let log = Arc::clone(&log);
            async move {
                let runs = {
                    let mut log = log.lock().unwrap();
                    log.push(begin.elapsed().as_secs());
                    log.len()
                };
                match runs {
                    1..=3 => panic!("crash {runs}"),
                    // Settled first, so the next wait is short again.
                    4 => {
                        tokio::time::sleep(SETTLED_AFTER).await;
                        panic!("late crash");
                    }
                    _ => {}
                }
            }
        })
        .await;
        assert_eq!(*starts.lock().unwrap(), [0, 1, 3, 7, 608]);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_ends_the_wait_for_a_restart() {
        let runs = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&runs);
        let begin = Instant::now();
        let stop = tokio::time::sleep(Duration::from_secs(20));
        keep_running("test", stop, move || {
            counter.fetch_add(1, Ordering::SeqCst);
            async { panic!("always") }
        })
        .await;
        // Starts at 0, 1, 3, 7 and 15 s; the next would be at 31 s.
        assert_eq!(runs.load(Ordering::SeqCst), 5);
        assert_eq!(begin.elapsed().as_secs(), 20);
    }

    #[tokio::test]
    async fn contained_work_reports_a_crash_as_none() {
        assert_eq!(contain("test", async { 7 }).await, Some(7));
        let crashed: Option<()> = contain("test", async { panic!("boom") }).await;
        assert_eq!(crashed, None);
    }

    #[test]
    fn reads_both_kinds_of_panic_message() {
        assert_eq!(panic_message(&"text"), "text");
        assert_eq!(panic_message(&String::from("owned")), "owned");
        assert_eq!(panic_message(&7_u8), "unknown cause");
    }
}
