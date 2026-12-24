//! Upstream politeness: rate lanes, per-client circuit breakers, single-flight.

use chrono::{DateTime, SecondsFormat, Utc};
use futures::future::{BoxFuture, FutureExt, Shared};
use mchub_models::TubeClientHealthEntry;
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::hash::Hash;
use std::panic::{resume_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

/// Foreground lane burst size.
pub const FOREGROUND_BURST: f64 = 6.0;
/// Foreground lane concurrency.
pub const FOREGROUND_CONCURRENCY: usize = 4;
/// Background lane burst size.
pub const BACKGROUND_BURST: f64 = 2.0;
/// Background lane concurrency.
pub const BACKGROUND_CONCURRENCY: usize = 1;
/// Breaker backoff ladder base (doubles per trip, capped at 64 minutes).
pub const BREAKER_BASE: Duration = Duration::from_secs(120);
pub const BREAKER_MAX: Duration = Duration::from_secs(64 * 60);
/// Ordinary (non bot/429) failures needed before a breaker trips.
pub const BREAKER_FAILURE_THRESHOLD: u32 = 3;

/// Which lane an upstream call travels in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum Lane {
    /// User-facing requests (watch page, search, channel browse).
    #[default]
    Foreground,
    /// Prefetch / feed polling; yields to any waiting foreground request.
    Background,
    /// Best-effort: proceed only if a foreground slot is free right now.
    Opportunistic,
}

/// Classic token bucket (tokens refill continuously at `rate` per second).
#[derive(Debug)]
pub struct TokenBucket {
    rate: f64,
    burst: f64,
    state: Mutex<(f64, Instant)>,
}

impl TokenBucket {
    pub fn new(rate: f64, burst: f64) -> Self {
        let rate = if rate.is_finite() && rate > 0.0 {
            rate
        } else {
            1.0
        };
        let burst = burst.max(1.0);
        Self {
            rate,
            burst,
            state: Mutex::new((burst, Instant::now())),
        }
    }

    fn refill(&self, state: &mut (f64, Instant)) {
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(state.1).as_secs_f64();
        state.0 = (state.0 + elapsed * self.rate).min(self.burst);
        state.1 = now;
    }

    /// Take a token if one is available right now.
    pub fn try_acquire(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.refill(&mut state);
        if state.0 >= 1.0 {
            state.0 -= 1.0;
            true
        } else {
            false
        }
    }

    /// Wait until a token is available, then take it.
    pub async fn acquire(&self) {
        loop {
            let wait = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                self.refill(&mut state);
                if state.0 >= 1.0 {
                    state.0 -= 1.0;
                    return;
                }
                Duration::from_secs_f64(((1.0 - state.0) / self.rate).max(0.001))
            };
            tokio::time::sleep(wait).await;
        }
    }

    pub fn available(&self) -> f64 {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.refill(&mut state);
        state.0
    }
}

/// RAII permit for one upstream request.
#[derive(Debug)]
pub struct GatePermit {
    lane: Lane,
    _permit: OwnedSemaphorePermit,
}

impl GatePermit {
    pub fn lane(&self) -> Lane {
        self.lane
    }
}

#[derive(Clone, Debug, Default)]
struct BreakerState {
    consecutive_failures: u32,
    trips: u32,
    open_until: Option<Instant>,
    open_until_wall: Option<DateTime<Utc>>,
    tripped_by_pressure: bool,
    last_error: Option<String>,
}

struct WaiterGuard<'a> {
    count: &'a AtomicUsize,
    notify: &'a Notify,
}

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        if self.count.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.notify.notify_waiters();
        }
    }
}

/// Global politeness gate shared by every InnerTube call.
#[derive(Debug)]
pub struct PolitenessGate {
    fg_bucket: TokenBucket,
    fg_sem: Arc<Semaphore>,
    bg_bucket: TokenBucket,
    bg_sem: Arc<Semaphore>,
    fg_waiters: AtomicUsize,
    fg_idle: Notify,
    breakers: Mutex<BTreeMap<String, BreakerState>>,
}

impl PolitenessGate {
    pub fn new(innertube_rps: f64, background_rps: f64) -> Self {
        Self {
            fg_bucket: TokenBucket::new(innertube_rps, FOREGROUND_BURST),
            fg_sem: Arc::new(Semaphore::new(FOREGROUND_CONCURRENCY)),
            bg_bucket: TokenBucket::new(background_rps, BACKGROUND_BURST),
            bg_sem: Arc::new(Semaphore::new(BACKGROUND_CONCURRENCY)),
            fg_waiters: AtomicUsize::new(0),
            fg_idle: Notify::new(),
            breakers: Mutex::new(BTreeMap::new()),
        }
    }

    /// Number of foreground requests currently waiting for a slot or token.
    pub fn foreground_waiters(&self) -> usize {
        self.fg_waiters.load(Ordering::SeqCst)
    }

    /// Acquire a foreground slot (semaphore first, then a rate token).
    pub async fn foreground(&self) -> GatePermit {
        self.fg_waiters.fetch_add(1, Ordering::SeqCst);
        let _guard = WaiterGuard {
            count: &self.fg_waiters,
            notify: &self.fg_idle,
        };
        let permit = self
            .fg_sem
            .clone()
            .acquire_owned()
            .await
            .expect("politeness semaphore is never closed");
        self.fg_bucket.acquire().await;
        GatePermit {
            lane: Lane::Foreground,
            _permit: permit,
        }
    }

    /// Acquire a background slot; yields while any foreground request waits.
    pub async fn background(&self) -> GatePermit {
        loop {
            self.wait_foreground_idle().await;
            let permit = self
                .bg_sem
                .clone()
                .acquire_owned()
                .await
                .expect("politeness semaphore is never closed");
            if self.foreground_waiters() > 0 {
                drop(permit);
                continue;
            }
            self.bg_bucket.acquire().await;
            if self.foreground_waiters() > 0 {
                // Preempted while waiting for a token: give the slot back.
                // The token is spent, which only makes background traffic slower.
                drop(permit);
                continue;
            }
            return GatePermit {
                lane: Lane::Background,
                _permit: permit,
            };
        }
    }

    async fn wait_foreground_idle(&self) {
        while self.foreground_waiters() > 0 {
            let notified = self.fg_idle.notified();
            if self.foreground_waiters() == 0 {
                break;
            }
            // The timeout guards against a missed wake-up between the check and await.
            let _ = tokio::time::timeout(Duration::from_millis(250), notified).await;
        }
    }

    /// Opportunistic lane: a foreground slot right now, or `None`.
    pub fn opportunistic(&self) -> Option<GatePermit> {
        if self.foreground_waiters() > 0 {
            return None;
        }
        let permit = self.fg_sem.clone().try_acquire_owned().ok()?;
        if !self.fg_bucket.try_acquire() {
            return None;
        }
        Some(GatePermit {
            lane: Lane::Opportunistic,
            _permit: permit,
        })
    }

    /// Acquire a permit for `lane` (`None` only for a busy opportunistic lane).
    pub async fn acquire(&self, lane: Lane) -> Option<GatePermit> {
        match lane {
            Lane::Foreground => Some(self.foreground().await),
            Lane::Background => Some(self.background().await),
            Lane::Opportunistic => self.opportunistic(),
        }
    }

    /// Make sure a client appears in health snapshots before its first use.
    pub fn register_client(&self, client: &str) {
        self.breakers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(client.to_string())
            .or_default();
    }

    pub fn record_success(&self, client: &str) {
        let mut map = self.breakers.lock().unwrap_or_else(|e| e.into_inner());
        let state = map.entry(client.to_string()).or_default();
        state.consecutive_failures = 0;
        state.trips = 0;
        state.open_until = None;
        state.open_until_wall = None;
        state.tripped_by_pressure = false;
        state.last_error = None;
    }

    /// Record a failure. Bot checks / 429s trip the breaker immediately;
    /// other failures trip it after [`BREAKER_FAILURE_THRESHOLD`] in a row.
    pub fn record_failure(&self, client: &str, err: &str, is_bot_or_429: bool) {
        let mut map = self.breakers.lock().unwrap_or_else(|e| e.into_inner());
        let state = map.entry(client.to_string()).or_default();
        state.consecutive_failures = state.consecutive_failures.saturating_add(1);
        let truncated = truncate(err, 300);
        state.last_error = Some(truncated.clone());
        if is_bot_or_429 || state.consecutive_failures >= BREAKER_FAILURE_THRESHOLD {
            let backoff = jittered(breaker_backoff(state.trips));
            state.trips = state.trips.saturating_add(1);
            state.open_until = Some(Instant::now() + backoff);
            state.open_until_wall = Some(
                Utc::now()
                    + chrono::Duration::from_std(backoff).unwrap_or(chrono::Duration::minutes(64)),
            );
            state.tripped_by_pressure = is_bot_or_429;
            if !is_bot_or_429 {
                state.consecutive_failures = 0;
            }
            tracing::warn!(
                client,
                backoff_secs = backoff.as_secs(),
                trips = state.trips,
                is_bot_or_429,
                error = %truncated,
                "tube client circuit breaker opened"
            );
        }
    }

    /// False while the client's breaker is open.
    pub fn is_available(&self, client: &str) -> bool {
        let map = self.breakers.lock().unwrap_or_else(|e| e.into_inner());
        match map.get(client).and_then(|s| s.open_until) {
            Some(until) => Instant::now() >= until,
            None => true,
        }
    }

    /// True when the listed player clients are experiencing upstream bot-check /
    /// rate-limit pressure (any listed client has an active bot/429 breaker, or
    /// every listed client is currently cooling down). Background tasks yield
    /// while this is true so foreground playback can recover.
    pub fn has_active_pressure(&self, clients: &[&str]) -> bool {
        if clients.is_empty() {
            return false;
        }
        let now = Instant::now();
        let map = self.breakers.lock().unwrap_or_else(|e| e.into_inner());
        let mut all_open = true;
        for &client in clients {
            let Some(state) = map.get(client) else {
                all_open = false;
                continue;
            };
            let open = state.open_until.is_some_and(|until| until > now);
            if open && state.tripped_by_pressure {
                return true;
            }
            if !open {
                all_open = false;
            }
        }
        all_open
    }

    /// Among `clients` with an open breaker, returns the one whose cooldown
    /// expires soonest (used for a single-client admin canary probe).
    pub fn earliest_open_client(&self, clients: &[&str]) -> Option<String> {
        let now = Instant::now();
        let map = self.breakers.lock().unwrap_or_else(|e| e.into_inner());
        clients
            .iter()
            .filter_map(|&client| {
                let until = map.get(client)?.open_until.filter(|u| *u > now)?;
                Some((until, client))
            })
            .min_by_key(|(until, _)| *until)
            .map(|(_, client)| client.to_string())
    }

    /// Clear every client's breaker cooldown and failure counters (keeps
    /// registered client keys intact). Returns how many clients were reset.
    pub fn reset_breakers(&self) -> usize {
        let now = Instant::now();
        let mut map = self.breakers.lock().unwrap_or_else(|e| e.into_inner());
        let mut cleared = 0usize;
        for state in map.values_mut() {
            let had_state = state.open_until.is_some_and(|u| u > now)
                || state.consecutive_failures > 0
                || state.trips > 0
                || state.last_error.is_some();
            if had_state {
                cleared += 1;
            }
            state.consecutive_failures = 0;
            state.trips = 0;
            state.open_until = None;
            state.open_until_wall = None;
            state.tripped_by_pressure = false;
            state.last_error = None;
        }
        cleared
    }

    pub fn health_snapshot(&self) -> Vec<TubeClientHealthEntry> {
        let now = Instant::now();
        let map = self.breakers.lock().unwrap_or_else(|e| e.into_inner());
        map.iter()
            .map(|(client, state)| {
                let open = state.open_until.is_some_and(|until| until > now);
                TubeClientHealthEntry {
                    client: client.clone(),
                    healthy: !open,
                    backoff_until: if open {
                        state
                            .open_until_wall
                            .map(|t| t.to_rfc3339_opts(SecondsFormat::Secs, true))
                    } else {
                        None
                    },
                    consecutive_failures: state.consecutive_failures,
                    trips: state.trips,
                    role: None,
                    last_error: state.last_error.clone(),
                }
            })
            .collect()
    }
}

/// Backoff for the n-th consecutive trip: 2m, 4m, 8m, 16m, 32m, 64m, 64m...
pub fn breaker_backoff(trips_so_far: u32) -> Duration {
    let factor = 1u64 << trips_so_far.min(5);
    (BREAKER_BASE * factor as u32).min(BREAKER_MAX)
}

/// Downward-only jitter (×0.85–1.0): clients that trip together do not all
/// re-probe upstream at the same instant, and the documented schedule stays
/// an upper bound.
fn jittered(backoff: Duration) -> Duration {
    backoff.mul_f64(rand::random_range(0.85..=1.0))
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// Deduplicates concurrent work for the same key: the first caller runs the
/// future, every concurrent caller awaits the same shared result.
pub struct SingleFlight<K, V>
where
    V: Clone,
{
    inflight: Mutex<HashMap<K, Shared<BoxFuture<'static, V>>>>,
}

impl<K, V> Default for SingleFlight<K, V>
where
    K: Eq + Hash + Clone,
    V: Clone + Send + Sync + 'static,
{
    fn default() -> Self {
        Self::new()
    }
}

impl<K, V> SingleFlight<K, V>
where
    K: Eq + Hash + Clone,
    V: Clone + Send + Sync + 'static,
{
    pub fn new() -> Self {
        Self {
            inflight: Mutex::new(HashMap::new()),
        }
    }

    /// Number of keys with work in flight.
    pub fn in_flight(&self) -> usize {
        self.inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Run `make()` unless a call for `key` is already in flight, in which
    /// case await that call's result instead.
    pub async fn run<F, Fut>(&self, key: K, make: F) -> V
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = V> + Send + 'static,
    {
        let shared = {
            let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
            match map.get(&key) {
                Some(existing) => existing.clone(),
                None => {
                    let fut: BoxFuture<'static, V> = make().boxed();
                    let shared = fut.shared();
                    map.insert(key.clone(), shared.clone());
                    shared
                }
            }
        };
        let result = AssertUnwindSafe(shared.clone()).catch_unwind().await;
        {
            // Also after a panic: the shared future would panic again for every later caller.
            let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
            if map.get(&key).is_some_and(|current| current.ptr_eq(&shared)) {
                map.remove(&key);
            }
        }
        result.unwrap_or_else(|payload| resume_unwind(payload))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    #[test]
    fn backoff_ladder() {
        let mins: Vec<u64> = (0..8).map(|n| breaker_backoff(n).as_secs() / 60).collect();
        assert_eq!(mins, vec![2, 4, 8, 16, 32, 64, 64, 64]);
    }

    #[test]
    fn jitter_only_shortens_backoff() {
        for trips in 0..8 {
            let nominal = breaker_backoff(trips);
            for _ in 0..50 {
                let j = jittered(nominal);
                assert!(
                    j <= nominal && j >= nominal.mul_f64(0.85),
                    "{j:?} vs {nominal:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn token_bucket_rate() {
        let bucket = TokenBucket::new(10.0, 2.0);
        let start = Instant::now();
        bucket.acquire().await;
        bucket.acquire().await;
        assert!(!bucket.try_acquire());
        bucket.acquire().await;
        let elapsed = start.elapsed();
        assert!(elapsed >= Duration::from_millis(80), "{elapsed:?}");
        assert!(elapsed < Duration::from_millis(1500), "{elapsed:?}");
    }

    #[tokio::test]
    async fn foreground_concurrency_and_opportunistic() {
        let gate = PolitenessGate::new(100.0, 1.0);
        let mut held = Vec::new();
        for _ in 0..FOREGROUND_CONCURRENCY {
            held.push(gate.foreground().await);
        }
        assert!(gate.opportunistic().is_none(), "no free slot");
        held.pop();
        let opp = gate.opportunistic();
        assert!(opp.is_some());
        assert_eq!(opp.unwrap().lane(), Lane::Opportunistic);
    }

    #[tokio::test]
    async fn background_yields_to_foreground_waiters() {
        let gate = Arc::new(PolitenessGate::new(100.0, 100.0));
        // Saturate the foreground lane so a new foreground request must wait.
        let mut held = Vec::new();
        for _ in 0..FOREGROUND_CONCURRENCY {
            held.push(gate.foreground().await);
        }
        let g2 = gate.clone();
        let fg_waiter = tokio::spawn(async move { g2.foreground().await });
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(gate.foreground_waiters(), 1);

        let g3 = gate.clone();
        let bg = tokio::spawn(async move { g3.background().await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !bg.is_finished(),
            "background must wait while foreground waits"
        );

        held.pop();
        let fg_permit = fg_waiter.await.unwrap();
        assert_eq!(fg_permit.lane(), Lane::Foreground);
        let bg_permit = tokio::time::timeout(Duration::from_secs(2), bg)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bg_permit.lane(), Lane::Background);
    }

    #[test]
    fn circuit_breaker_trips_and_recovers() {
        let gate = PolitenessGate::new(2.0, 0.2);
        gate.register_client("visionos");
        assert!(gate.is_available("visionos"));
        gate.record_failure("visionos", "timeout", false);
        gate.record_failure("visionos", "timeout", false);
        assert!(gate.is_available("visionos"), "below threshold");
        gate.record_failure("visionos", "timeout", false);
        assert!(!gate.is_available("visionos"));

        gate.record_failure("tv_samsung", "Sign in to confirm you're not a bot", true);
        assert!(!gate.is_available("tv_samsung"));
        let snap = gate.health_snapshot();
        let tv = snap.iter().find(|e| e.client == "tv_samsung").unwrap();
        assert!(!tv.healthy);
        assert!(tv.backoff_until.is_some());
        assert_eq!(tv.consecutive_failures, 1);
        assert!(tv.last_error.as_deref().unwrap().contains("bot"));

        gate.record_success("tv_samsung");
        assert!(gate.is_available("tv_samsung"));
        let snap = gate.health_snapshot();
        let tv_ok = snap.iter().find(|e| e.client == "tv_samsung").unwrap();
        assert!(tv_ok.healthy);
        assert_eq!(tv_ok.trips, 0);
        assert!(tv_ok.last_error.is_none());
        assert_eq!(snap.len(), 2);
    }

    #[test]
    fn pressure_detection_and_breaker_reset() {
        let gate = PolitenessGate::new(2.0, 0.2);
        gate.register_client("visionos");
        gate.register_client("ios_producer");
        assert!(!gate.has_active_pressure(&["visionos", "ios_producer"]));

        // One ordinary (non-pressure) trip while another client stays available is not pressure.
        for _ in 0..BREAKER_FAILURE_THRESHOLD {
            gate.record_failure("visionos", "timeout", false);
        }
        assert!(!gate.is_available("visionos"));
        assert!(!gate.has_active_pressure(&["visionos", "ios_producer"]));

        // Once every listed player client is open, pressure is active.
        for _ in 0..BREAKER_FAILURE_THRESHOLD {
            gate.record_failure("ios_producer", "timeout", false);
        }
        assert!(gate.has_active_pressure(&["visionos", "ios_producer"]));
        assert!(gate
            .earliest_open_client(&["visionos", "ios_producer"])
            .is_some());

        // Reset clears all breakers while keeping client registrations.
        assert_eq!(gate.reset_breakers(), 2);
        assert!(gate.is_available("visionos"));
        assert!(gate.is_available("ios_producer"));
        assert!(!gate.has_active_pressure(&["visionos", "ios_producer"]));
        assert_eq!(gate.health_snapshot().len(), 2);

        // A single bot-check / 429 trip immediately counts as active pressure.
        gate.record_failure("visionos", "bot check", true);
        assert!(gate.has_active_pressure(&["visionos", "ios_producer"]));
        assert_eq!(gate.reset_breakers(), 1);
        assert!(!gate.has_active_pressure(&["visionos", "ios_producer"]));
    }

    #[tokio::test]
    async fn single_flight_dedupes_concurrent_calls() {
        let sf: Arc<SingleFlight<String, Result<u32, String>>> = Arc::new(SingleFlight::new());
        let calls = Arc::new(AtomicU32::new(0));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let sf = sf.clone();
            let calls = calls.clone();
            handles.push(tokio::spawn(async move {
                sf.run("dQw4w9WgXcQ".to_string(), move || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Ok::<u32, String>(42)
                })
                .await
            }));
        }
        for h in handles {
            assert_eq!(h.await.unwrap(), Ok(42));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(sf.in_flight(), 0);

        // A later call runs again.
        let again = sf
            .run("dQw4w9WgXcQ".to_string(), || async { Ok::<u32, String>(7) })
            .await;
        assert_eq!(again, Ok(7));
    }

    #[tokio::test]
    async fn single_flight_runs_again_after_a_crash() {
        let sf: Arc<SingleFlight<String, u32>> = Arc::new(SingleFlight::new());
        let crashing = sf.clone();
        let crashed = tokio::spawn(async move {
            crashing
                .run("dQw4w9WgXcQ".to_string(), || async { panic!("parser bug") })
                .await
        });
        assert!(crashed.await.unwrap_err().is_panic());
        assert_eq!(sf.in_flight(), 0);
        assert_eq!(sf.run("dQw4w9WgXcQ".to_string(), || async { 7 }).await, 7);
    }
}
