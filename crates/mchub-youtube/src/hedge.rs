//! When to stop waiting for one player client and ask the next one as well.
//!
//! A client that hangs would otherwise hold up playback until its request times out. The next
//! client is asked once the current one is clearly later than usual, so in the normal case no
//! request is made that would not have been made anyway.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

/// Answers remembered per client.
const SAMPLES: usize = 64;
/// Fewer answers than this say nothing about what is usual.
const MIN_SAMPLES: usize = 8;
/// Patience with a client nothing is known about yet. Good answers take 130 to 180 ms.
const DEFAULT_PATIENCE: Duration = Duration::from_millis(1200);
const MIN_PATIENCE: Duration = Duration::from_millis(500);
const MAX_PATIENCE: Duration = Duration::from_secs(3);

/// How long each client's recent good answers took.
#[derive(Debug, Default)]
pub struct AnswerTimes {
    recent: Mutex<HashMap<String, VecDeque<Duration>>>,
}

impl AnswerTimes {
    pub fn note(&self, client: &str, took: Duration) {
        let mut recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        let times = recent.entry(client.to_string()).or_default();
        if times.len() == SAMPLES {
            times.pop_front();
        }
        times.push_back(took);
    }

    /// How long to wait for `client` alone: half as long again as all but its slowest answers.
    pub fn patience(&self, client: &str) -> Duration {
        let mut times: Vec<Duration> = {
            let recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
            match recent.get(client) {
                Some(times) if times.len() >= MIN_SAMPLES => times.iter().copied().collect(),
                _ => return DEFAULT_PATIENCE,
            }
        };
        times.sort_unstable();
        let p95 = times[(times.len() * 95).div_ceil(100) - 1];
        (p95 * 3 / 2).clamp(MIN_PATIENCE, MAX_PATIENCE)
    }
}

/// When a client was really asked. Time spent before that (queueing at our own politeness gate,
/// fetching a visitor session or the player script) is not the client's fault, and asking yet
/// another client would only make it longer.
#[derive(Debug, Default)]
pub struct AttemptClock {
    started: OnceLock<Instant>,
    running: Notify,
}

impl AttemptClock {
    pub fn start(&self) {
        if self.started.set(Instant::now()).is_ok() {
            self.running.notify_waiters();
        }
    }

    /// Time since the start (zero before it).
    pub fn elapsed(&self) -> Duration {
        self.started.get().map(Instant::elapsed).unwrap_or_default()
    }

    /// Resolves once the attempt has been running for `patience`.
    pub async fn overdue(&self, patience: Duration) {
        let running = self.running.notified();
        tokio::pin!(running);
        // Registered before looking, so a start in between is not missed.
        running.as_mut().enable();
        if self.started.get().is_none() {
            running.await;
        }
        if let Some(started) = self.started.get() {
            tokio::time::sleep_until(*started + patience).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn patience_follows_what_is_usual_for_the_client() {
        let times = AnswerTimes::default();
        assert_eq!(times.patience("a"), DEFAULT_PATIENCE);
        for _ in 0..MIN_SAMPLES - 1 {
            times.note("a", ms(150));
        }
        assert_eq!(times.patience("a"), DEFAULT_PATIENCE, "too few to tell");
        times.note("a", ms(150));
        assert_eq!(times.patience("a"), MIN_PATIENCE);
        assert_eq!(times.patience("b"), DEFAULT_PATIENCE);

        for _ in 0..SAMPLES {
            times.note("a", ms(800));
        }
        assert_eq!(times.patience("a"), ms(1200));
        // One slow answer among many changes nothing, a slow client does up to a limit.
        times.note("a", ms(9000));
        assert_eq!(times.patience("a"), ms(1200));
        for _ in 0..SAMPLES {
            times.note("a", ms(9000));
        }
        assert_eq!(times.patience("a"), MAX_PATIENCE);
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_at_the_gate_does_not_count() {
        let clock = std::sync::Arc::new(AttemptClock::default());
        let begun = Instant::now();
        let watcher = {
            let clock = std::sync::Arc::clone(&clock);
            tokio::spawn(async move {
                clock.overdue(ms(500)).await;
                begun.elapsed()
            })
        };
        tokio::time::sleep(ms(5000)).await;
        assert_eq!(clock.elapsed(), Duration::ZERO);
        clock.start();
        clock.start();
        assert_eq!(watcher.await.unwrap(), ms(5500));
        assert_eq!(clock.elapsed(), ms(500));
    }
}
