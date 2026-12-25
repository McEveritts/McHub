//! Upstream politeness: rate lanes, per-client circuit breakers, single-flight.
//!
//! What gets an address limited is how much it asks for per hour, not how close together a
//! handful of requests are: a browser opening one YouTube page sends dozens at once. So the
//! foreground lane has a low sustained rate and a burst large enough that somebody opening
//! several videos in a row never waits for a token. When there is a queue anyway, whoever
//! pressed play goes first.

use chrono::{DateTime, SecondsFormat, Utc};
use futures::future::{BoxFuture, FutureExt, Shared};
use mchub_models::TubeClientHealthEntry;
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::hash::Hash;
use std::panic::{resume_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::{oneshot, Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

/// Foreground burst size. Opening a video takes two requests, so eight videos in a row.
pub const FOREGROUND_BURST: f64 = 16.0;
/// Foreground requests at a time, playback aside.
pub const FOREGROUND_CONCURRENCY: usize = 6;
/// Slots on top of [`FOREGROUND_CONCURRENCY`] that only playback may use.
pub const PLAYBACK_EXTRA_SLOTS: usize = 2;
/// Tokens the other foreground requests leave for playback.
pub const PLAYBACK_RESERVE: f64 = 4.0;
/// Background lane burst size.
pub const BACKGROUND_BURST: f64 = 2.0;
/// Background lane concurrency.
pub const BACKGROUND_CONCURRENCY: usize = 1;
/// Wrong guesses that may be made in a row (see [`Lane::Likely`]).
pub const LIKELY_BURST: f64 = 8.0;
/// Share of the foreground rate that wrong guesses may use up: one every 15 s at the default
/// 2 requests per second.
pub const LIKELY_SHARE: f64 = 1.0 / 30.0;
/// Foreground tokens that must be left for a guess to be made.
pub const LIKELY_MIN_TOKENS: f64 = FOREGROUND_BURST / 2.0;
/// Breaker backoff ladder base (doubles per trip, capped at 64 minutes).
pub const BREAKER_BASE: Duration = Duration::from_secs(120);
pub const BREAKER_MAX: Duration = Duration::from_secs(64 * 60);
/// Ordinary (non bot/429) failures needed before a breaker trips.
pub const BREAKER_FAILURE_THRESHOLD: u32 = 3;

/// Which lane an upstream call travels in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum Lane {
    /// Somebody pressed play and sees nothing yet. Same budget as `Foreground`, first in line.
    Playback,
    /// User-facing requests (watch page, search, channel browse).
    #[default]
    Foreground,
    /// Feed polling and other work nobody waits for; yields to any waiting foreground request.
    Background,
    /// Best-effort: proceed only if a foreground slot is free right now.
    Opportunistic,
    /// Somebody will probably ask for this in a moment. Never waits, and proceeds only while
    /// there is plenty to spare. The request comes out of the foreground budget, so guessing
    /// never raises the total. A second, small budget pays for wrong guesses only: a guess that
    /// comes true is given back, because the viewer would have made the request anyway.
    Likely,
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

    /// The bucket, refilled up to now.
    fn refilled(&self) -> MutexGuard<'_, (f64, Instant)> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(state.1).as_secs_f64();
        state.0 = (state.0 + elapsed * self.rate).min(self.burst);
        state.1 = now;
        state
    }

    /// Takes a token when that leaves at least `reserve`, or says how long until it would.
    fn take_above(&self, reserve: f64) -> Result<(), Duration> {
        let mut state = self.refilled();
        let missing = 1.0 + reserve - state.0;
        if missing <= 0.0 {
            state.0 -= 1.0;
            Ok(())
        } else {
            Err(Duration::from_secs_f64((missing / self.rate).max(0.001)))
        }
    }

    /// Take a token if one is available right now.
    pub fn try_acquire(&self) -> bool {
        self.take_above(0.0).is_ok()
    }

    /// Wait until a token is available, then take it.
    pub async fn acquire(&self) {
        while let Err(wait) = self.take_above(0.0) {
            tokio::time::sleep(wait).await;
        }
    }

    /// Gives a token back.
    pub fn refund(&self) {
        let mut state = self.refilled();
        state.0 = (state.0 + 1.0).min(self.burst);
    }

    pub fn available(&self) -> f64 {
        self.refilled().0
    }
}

/// Place in the foreground queue: playback before the rest, then first come, first served.
type Place = (u8, u64);

#[derive(Debug, Default)]
struct ForegroundState {
    running: usize,
    arrivals: u64,
    waiting: BTreeMap<Place, Arc<Notify>>,
}

/// The foreground lanes: one budget, one queue.
#[derive(Debug)]
struct Foreground {
    bucket: TokenBucket,
    state: Mutex<ForegroundState>,
    /// Signalled when the queue empties.
    idle: Notify,
}

/// Why a foreground request cannot start yet.
enum Hold {
    /// Not its turn, or every slot is taken: somebody will wake it.
    Turn,
    Token(Duration),
}

impl Foreground {
    fn lock(&self) -> MutexGuard<'_, ForegroundState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn waiters(&self) -> usize {
        self.lock().waiting.len()
    }

    /// Starts a request at `place` in the queue if nobody is before it.
    fn try_start(&self, place: Place) -> Result<(), Hold> {
        let mut state = self.lock();
        let playback = place.0 == rank(Lane::Playback);
        let (slots, reserve) = if playback {
            (FOREGROUND_CONCURRENCY + PLAYBACK_EXTRA_SLOTS, 0.0)
        } else {
            (FOREGROUND_CONCURRENCY, PLAYBACK_RESERVE)
        };
        let first = state.waiting.keys().next().is_none_or(|k| *k >= place);
        if !first || state.running >= slots {
            return Err(Hold::Turn);
        }
        self.bucket.take_above(reserve).map_err(Hold::Token)?;
        state.running += 1;
        Ok(())
    }

    /// Lets the first in line look again.
    fn wake_first(&self, state: &ForegroundState) {
        match state.waiting.values().next() {
            Some(first) => first.notify_one(),
            None => self.idle.notify_waiters(),
        }
    }
}

fn rank(lane: Lane) -> u8 {
    u8::from(lane != Lane::Playback)
}

/// A place in the queue, given up when dropped.
struct Ticket<'a> {
    lane: &'a Foreground,
    place: Place,
    wake: Arc<Notify>,
}

impl<'a> Ticket<'a> {
    fn draw(lane: &'a Foreground, rank: u8) -> Self {
        let wake = Arc::new(Notify::new());
        let mut state = lane.lock();
        state.arrivals += 1;
        let place = (rank, state.arrivals);
        state.waiting.insert(place, Arc::clone(&wake));
        Self { lane, place, wake }
    }
}

impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        let mut state = self.lane.lock();
        state.waiting.remove(&self.place);
        self.lane.wake_first(&state);
    }
}

/// Gives a foreground slot back when dropped.
#[derive(Debug)]
struct ForegroundSlot(Arc<Foreground>);

impl Drop for ForegroundSlot {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.running -= 1;
        self.0.wake_first(&state);
    }
}

#[derive(Debug)]
enum Slot {
    Foreground { _slot: ForegroundSlot },
    Background { _permit: OwnedSemaphorePermit },
}

/// RAII permit for one upstream request.
#[derive(Debug)]
pub struct GatePermit {
    lane: Lane,
    _slot: Slot,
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
    pressure_seq: u64,
    success_seq: u64,
    last_error: Option<String>,
}

#[derive(Debug, Default)]
struct BreakerRegistry {
    seq: u64,
    clients: BTreeMap<String, BreakerState>,
}

/// Global politeness gate shared by every InnerTube call.
#[derive(Debug)]
pub struct PolitenessGate {
    fg: Arc<Foreground>,
    likely_bucket: TokenBucket,
    bg_bucket: TokenBucket,
    bg_sem: Arc<Semaphore>,
    breaker_base: Duration,
    breakers: Mutex<BreakerRegistry>,
}

impl PolitenessGate {
    pub fn new(innertube_rps: f64, background_rps: f64) -> Self {
        Self::with_breaker_base(innertube_rps, background_rps, BREAKER_BASE)
    }

    /// Construct a politeness gate with a custom circuit-breaker base window
    /// (used by tests to exercise recovery without sleeping for minutes).
    pub fn with_breaker_base(
        innertube_rps: f64,
        background_rps: f64,
        breaker_base: Duration,
    ) -> Self {
        Self {
            fg: Arc::new(Foreground {
                bucket: TokenBucket::new(innertube_rps, FOREGROUND_BURST),
                state: Mutex::default(),
                idle: Notify::new(),
            }),
            likely_bucket: TokenBucket::new(innertube_rps * LIKELY_SHARE, LIKELY_BURST),
            bg_bucket: TokenBucket::new(background_rps, BACKGROUND_BURST),
            bg_sem: Arc::new(Semaphore::new(BACKGROUND_CONCURRENCY)),
            breaker_base: breaker_base.max(Duration::from_millis(1)),
            breakers: Mutex::new(BreakerRegistry::default()),
        }
    }

    pub fn breaker_base(&self) -> Duration {
        self.breaker_base
    }

    /// Number of foreground requests currently waiting for a slot or token.
    pub fn foreground_waiters(&self) -> usize {
        self.fg.waiters()
    }

    fn started(&self, lane: Lane) -> GatePermit {
        GatePermit {
            lane,
            _slot: Slot::Foreground {
                _slot: ForegroundSlot(Arc::clone(&self.fg)),
            },
        }
    }

    /// Acquire a foreground slot and a rate token.
    #[cfg(test)]
    async fn foreground(&self) -> GatePermit {
        self.queued(Lane::Foreground).await
    }

    async fn queued(&self, lane: Lane) -> GatePermit {
        // Behind everybody already waiting in this rank, so a free slot is only taken at once
        // when nobody else wants it.
        if self.fg.try_start((rank(lane), u64::MAX)).is_ok() {
            return self.started(lane);
        }
        let ticket = Ticket::draw(&self.fg, rank(lane));
        loop {
            match self.fg.try_start(ticket.place) {
                Ok(()) => return self.started(lane),
                Err(Hold::Turn) => ticket.wake.notified().await,
                Err(Hold::Token(wait)) => {
                    // Somebody more urgent may arrive meanwhile; the next look finds out.
                    tokio::time::sleep(wait).await;
                }
            }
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
                _slot: Slot::Background { _permit: permit },
            };
        }
    }

    async fn wait_foreground_idle(&self) {
        while self.foreground_waiters() > 0 {
            let notified = self.fg.idle.notified();
            if self.foreground_waiters() == 0 {
                break;
            }
            // The timeout guards against a missed wake-up between the check and await.
            let _ = tokio::time::timeout(Duration::from_millis(250), notified).await;
        }
    }

    /// Opportunistic lane: a foreground slot right now, or `None`.
    pub fn opportunistic(&self) -> Option<GatePermit> {
        self.right_now(Lane::Opportunistic)
    }

    fn right_now(&self, lane: Lane) -> Option<GatePermit> {
        // Last in every queue: anybody waiting goes first.
        self.fg.try_start((u8::MAX, u64::MAX)).ok()?;
        Some(self.started(lane))
    }

    /// Whether a guess may be made now (see [`Lane::Likely`]). Pays for it out of the budget for
    /// wrong guesses; the request itself still has to go through the gate.
    pub fn admit_likely(&self) -> bool {
        let busy = {
            let state = self.fg.lock();
            !state.waiting.is_empty() || state.running > FOREGROUND_CONCURRENCY / 2
        };
        !busy && self.fg.bucket.available() >= LIKELY_MIN_TOKENS && self.likely_bucket.try_acquire()
    }

    /// A guess came true.
    pub fn refund_likely(&self) {
        self.likely_bucket.refund();
    }

    /// Acquire a permit for `lane` (`None` only for a busy opportunistic or likely lane).
    pub async fn acquire(&self, lane: Lane) -> Option<GatePermit> {
        match lane {
            Lane::Playback | Lane::Foreground => Some(self.queued(lane).await),
            Lane::Background => Some(self.background().await),
            Lane::Opportunistic => self.opportunistic(),
            Lane::Likely => self.admit_likely().then(|| self.right_now(lane)).flatten(),
        }
    }

    /// Make sure a client appears in health snapshots before its first use.
    pub fn register_client(&self, client: &str) {
        self.breakers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clients
            .entry(client.to_string())
            .or_default();
    }

    pub fn record_success(&self, client: &str) {
        let mut reg = self.breakers.lock().unwrap_or_else(|e| e.into_inner());
        reg.seq = reg.seq.saturating_add(1);
        let seq = reg.seq;
        let state = reg.clients.entry(client.to_string()).or_default();
        state.consecutive_failures = 0;
        state.trips = 0;
        state.open_until = None;
        state.open_until_wall = None;
        state.tripped_by_pressure = false;
        state.pressure_seq = 0;
        state.success_seq = seq;
        state.last_error = None;
    }

    /// Record a failure. Bot checks / 429s trip the breaker immediately;
    /// other failures trip it after [`BREAKER_FAILURE_THRESHOLD`] in a row.
    pub fn record_failure(&self, client: &str, err: &str, is_bot_or_429: bool) {
        let mut reg = self.breakers.lock().unwrap_or_else(|e| e.into_inner());
        let pressure_seq = if is_bot_or_429 {
            reg.seq = reg.seq.saturating_add(1);
            reg.seq
        } else {
            0
        };
        let state = reg.clients.entry(client.to_string()).or_default();
        state.consecutive_failures = state.consecutive_failures.saturating_add(1);
        let truncated = truncate(err, 300);
        state.last_error = Some(truncated.clone());
        if is_bot_or_429 || state.consecutive_failures >= BREAKER_FAILURE_THRESHOLD {
            let backoff = jittered(breaker_backoff_from(self.breaker_base, state.trips));
            state.trips = state.trips.saturating_add(1);
            state.open_until = Some(Instant::now() + backoff);
            state.open_until_wall = Some(
                Utc::now()
                    + chrono::Duration::from_std(backoff).unwrap_or(chrono::Duration::minutes(64)),
            );
            state.tripped_by_pressure = is_bot_or_429;
            if is_bot_or_429 {
                state.pressure_seq = pressure_seq;
            } else {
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
        let reg = self.breakers.lock().unwrap_or_else(|e| e.into_inner());
        match reg.clients.get(client).and_then(|s| s.open_until) {
            Some(until) => Instant::now() >= until,
            None => true,
        }
    }

    /// Remaining cooldown duration if `client`'s breaker is currently open.
    pub fn open_remaining(&self, client: &str) -> Option<Duration> {
        let now = Instant::now();
        let reg = self.breakers.lock().unwrap_or_else(|e| e.into_inner());
        let until = reg.clients.get(client)?.open_until?;
        until.checked_duration_since(now).filter(|d| !d.is_zero())
    }

    /// True if at least one of `clients` currently has an open breaker.
    pub fn any_open(&self, clients: &[&str]) -> bool {
        let now = Instant::now();
        let reg = self.breakers.lock().unwrap_or_else(|e| e.into_inner());
        clients.iter().any(|&client| {
            reg.clients
                .get(client)
                .and_then(|s| s.open_until)
                .is_some_and(|until| until > now)
        })
    }

    /// True when the listed player clients are experiencing upstream bot-check /
    /// rate-limit pressure: either every listed client is currently cooling
    /// down, or a listed client has an active bot/429 breaker that has not been
    /// superseded by a more recent successful extraction on a healthy listed
    /// client. Background tasks yield while this is true so foreground playback
    /// can recover, while a single odd video or single broken client cannot
    /// stall background polling once a reserve client proves playback works.
    pub fn has_active_pressure(&self, clients: &[&str]) -> bool {
        if clients.is_empty() {
            return false;
        }
        let now = Instant::now();
        let reg = self.breakers.lock().unwrap_or_else(|e| e.into_inner());
        let mut all_open = true;
        let mut latest_pressure_seq: Option<u64> = None;
        let mut latest_healthy_success_seq: Option<u64> = None;
        for &client in clients {
            let Some(state) = reg.clients.get(client) else {
                all_open = false;
                continue;
            };
            let open = state.open_until.is_some_and(|until| until > now);
            if open {
                if state.tripped_by_pressure {
                    latest_pressure_seq = Some(
                        latest_pressure_seq
                            .map_or(state.pressure_seq, |prev| prev.max(state.pressure_seq)),
                    );
                }
            } else {
                all_open = false;
                if state.success_seq > 0 {
                    latest_healthy_success_seq = Some(
                        latest_healthy_success_seq
                            .map_or(state.success_seq, |prev| prev.max(state.success_seq)),
                    );
                }
            }
        }
        if all_open {
            return true;
        }
        latest_pressure_seq.is_some_and(|p| latest_healthy_success_seq.is_none_or(|s| p > s))
    }

    /// Among `clients` with an open breaker, returns the one whose cooldown
    /// expires soonest (used for a single-client admin canary probe).
    pub fn earliest_open_client(&self, clients: &[&str]) -> Option<String> {
        let now = Instant::now();
        let reg = self.breakers.lock().unwrap_or_else(|e| e.into_inner());
        clients
            .iter()
            .filter_map(|&client| {
                let until = reg.clients.get(client)?.open_until.filter(|u| *u > now)?;
                Some((until, client))
            })
            .min_by_key(|(until, _)| *until)
            .map(|(_, client)| client.to_string())
    }

    /// Clear every client's breaker cooldown and failure counters (keeps
    /// registered client keys intact). Returns how many clients were reset.
    pub fn reset_breakers(&self) -> usize {
        let now = Instant::now();
        let mut reg = self.breakers.lock().unwrap_or_else(|e| e.into_inner());
        let mut cleared = 0usize;
        for state in reg.clients.values_mut() {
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
            state.pressure_seq = 0;
            state.success_seq = 0;
            state.last_error = None;
        }
        cleared
    }

    pub fn health_snapshot(&self) -> Vec<TubeClientHealthEntry> {
        let now = Instant::now();
        let reg = self.breakers.lock().unwrap_or_else(|e| e.into_inner());
        reg.clients
            .iter()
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
    breaker_backoff_from(BREAKER_BASE, trips_so_far)
}

fn breaker_backoff_from(base: Duration, trips_so_far: u32) -> Duration {
    let factor = 1u32 << trips_so_far.min(5);
    base.saturating_mul(factor).min(BREAKER_MAX)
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

/// Work under way for one key; resolves for everybody who holds one.
pub type Flight<V> = Shared<BoxFuture<'static, V>>;

type Inflight<K, V> = Arc<Mutex<HashMap<K, Flight<V>>>>;

/// Deduplicates concurrent work for the same key: the first caller starts it, everybody else
/// who asks meanwhile gets the same result.
///
/// The work runs on a task of its own, so it always finishes. A browser that goes away drops its
/// request, and work that lived inside that request would stop half way, keep its place at the
/// politeness gate and make the next caller for the same key inherit a dead transfer.
pub struct SingleFlight<K, V>
where
    V: Clone,
{
    inflight: Inflight<K, V>,
}

impl<K, V> Default for SingleFlight<K, V>
where
    K: Eq + Hash + Clone + Send + 'static,
    V: Clone + Send + Sync + 'static,
{
    fn default() -> Self {
        Self::new()
    }
}

/// Forgets a flight when its work ends, also when it panics.
struct Landing<K: Eq + Hash, V: Clone> {
    inflight: Inflight<K, V>,
    key: K,
}

impl<K: Eq + Hash, V: Clone> Drop for Landing<K, V> {
    fn drop(&mut self) {
        self.inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
    }
}

impl<K, V> SingleFlight<K, V>
where
    K: Eq + Hash + Clone + Send + 'static,
    V: Clone + Send + Sync + 'static,
{
    pub fn new() -> Self {
        Self {
            inflight: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Number of keys with work in flight.
    #[cfg(test)]
    fn in_flight(&self) -> usize {
        self.inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Whether work for `key` is under way.
    pub fn is_running(&self, key: &K) -> bool {
        let map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
        map.contains_key(key)
    }

    /// Joins the work for `key` or starts it with `make()`, without waiting for it. Needs a
    /// Tokio runtime.
    pub fn start<F, Fut>(&self, key: K, make: F) -> Flight<V>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = V> + Send + 'static,
    {
        let (done, result) = oneshot::channel();
        let flight = {
            let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get(&key) {
                return existing.clone();
            }
            let flight = result
                .map(|value| value.expect("the shared work panicked"))
                .boxed()
                .shared();
            map.insert(key.clone(), flight.clone());
            flight
        };
        let landing = Landing {
            inflight: Arc::clone(&self.inflight),
            key,
        };
        let work = make();
        tokio::spawn(async move {
            let value = AssertUnwindSafe(work).catch_unwind().await;
            // Whoever comes from here on finds the outcome in the caches, or starts again after
            // a panic, which ends only those who were waiting for it.
            drop(landing);
            match value {
                Ok(value) => {
                    let _ = done.send(value);
                }
                Err(payload) => {
                    drop(done);
                    resume_unwind(payload);
                }
            }
        });
        flight
    }

    /// [`Self::start`] and wait for the result.
    pub async fn run<F, Fut>(&self, key: K, make: F) -> V
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = V> + Send + 'static,
    {
        self.start(key, make).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Lets every spawned task run until it waits for something.
    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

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
        // Once another healthy player client succeeds afterward, global pressure
        // clears while the tripped client finishes its own cooldown.
        gate.record_success("ios_producer");
        assert!(!gate.is_available("visionos"));
        assert!(!gate.has_active_pressure(&["visionos", "ios_producer"]));
        assert_eq!(gate.reset_breakers(), 1);
        assert!(!gate.has_active_pressure(&["visionos", "ios_producer"]));
    }

    #[tokio::test]
    async fn breaker_recovers_after_window() {
        let gate = PolitenessGate::with_breaker_base(10.0, 1.0, Duration::from_millis(40));
        gate.register_client("visionos");
        gate.register_client("ios_producer");
        gate.record_failure("visionos", "try again later", true);
        assert!(!gate.is_available("visionos"));
        assert!(gate.has_active_pressure(&["visionos", "ios_producer"]));
        tokio::time::sleep(Duration::from_millis(55)).await;
        assert!(gate.is_available("visionos"));
        assert!(!gate.has_active_pressure(&["visionos", "ios_producer"]));
        gate.record_success("visionos");
        let snap = gate.health_snapshot();
        let v = snap.iter().find(|e| e.client == "visionos").unwrap();
        assert!(v.healthy);
        assert_eq!(v.trips, 0);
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

    #[tokio::test(start_paused = true)]
    async fn abandoned_work_finishes_and_leaves_nothing_behind() {
        let gate = Arc::new(PolitenessGate::new(2.0, 0.2));
        let sf: SingleFlight<u8, u32> = SingleFlight::new();
        let landed = Arc::new(AtomicU32::new(0));
        let work = |answer: u32| {
            let (gate, landed) = (gate.clone(), landed.clone());
            move || async move {
                let _permit = gate.foreground().await;
                tokio::time::sleep(ms(200)).await;
                landed.store(answer, Ordering::SeqCst);
                answer
            }
        };
        // A browser that goes away in the middle.
        let gone = tokio::time::timeout(ms(50), sf.run(1, work(7))).await;
        assert!(gone.is_err());
        assert_eq!(sf.in_flight(), 1);
        // Whoever asks next gets the work already under way, at the pace it was going.
        let asked = Instant::now();
        assert_eq!(sf.run(1, work(8)).await, 7);
        assert_eq!(asked.elapsed(), ms(150));

        let gone = tokio::time::timeout(ms(50), sf.run(2, work(9))).await;
        assert!(gone.is_err());
        tokio::time::sleep(ms(200)).await;
        assert_eq!(landed.load(Ordering::SeqCst), 9, "finished all the same");
        assert_eq!(sf.in_flight(), 0);
        assert_eq!(gate.fg.lock().running, 0, "no slot is lost");
    }

    #[tokio::test(start_paused = true)]
    async fn eight_videos_in_a_row_start_without_waiting() {
        let gate = PolitenessGate::new(2.0, 0.2);
        let begun = Instant::now();
        for _ in 0..8 {
            // `/player` and `/next`.
            drop(gate.acquire(Lane::Playback).await);
            drop(gate.acquire(Lane::Foreground).await);
        }
        assert!(begun.elapsed() < ms(2100), "{:?}", begun.elapsed());

        let gate = PolitenessGate::new(2.0, 0.2);
        let begun = Instant::now();
        for _ in 0..8 {
            drop(gate.acquire(Lane::Playback).await);
        }
        assert_eq!(begun.elapsed(), Duration::ZERO);
        // The sustained rate is what it always was.
        for _ in 0..100 {
            drop(gate.acquire(Lane::Playback).await);
        }
        let took = begun.elapsed();
        assert!(took >= Duration::from_secs(45), "{took:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn playback_goes_first_and_has_tokens_of_its_own() {
        let gate = Arc::new(PolitenessGate::new(2.0, 0.2));
        // Browsing uses up everything but the reserve.
        let ordinary = (FOREGROUND_BURST - PLAYBACK_RESERVE) as usize;
        for _ in 0..ordinary {
            drop(gate.foreground().await);
        }
        let begun = Instant::now();
        let order = Arc::new(Mutex::new(Vec::new()));
        let ask = |lane: Lane| {
            let (gate, order) = (gate.clone(), order.clone());
            tokio::spawn(async move {
                let _permit = gate.acquire(lane).await;
                order.lock().unwrap().push((lane, begun.elapsed()));
            })
        };
        let browsing = [ask(Lane::Foreground), ask(Lane::Foreground)];
        settle().await;
        assert_eq!(gate.foreground_waiters(), 2);
        ask(Lane::Playback).await.unwrap();
        for waiting in browsing {
            waiting.await.unwrap();
        }
        let order = order.lock().unwrap().clone();
        assert_eq!(order[0], (Lane::Playback, Duration::ZERO));
        assert_eq!(order[1].0, Lane::Foreground);
        // The token playback took has to come back as well.
        assert!(order[1].1 >= ms(990), "{order:?}");
        assert!(order[2].1 >= ms(1490), "{order:?}");
        assert_eq!(gate.foreground_waiters(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn playback_has_slots_of_its_own() {
        let gate = Arc::new(PolitenessGate::new(100.0, 1.0));
        let mut held = Vec::new();
        for _ in 0..FOREGROUND_CONCURRENCY {
            held.push(gate.foreground().await);
        }
        let mut playing = Vec::new();
        for _ in 0..PLAYBACK_EXTRA_SLOTS {
            playing.push(gate.acquire(Lane::Playback).await);
        }
        let ask = |lane: Lane| {
            let gate = gate.clone();
            tokio::spawn(async move { gate.acquire(lane).await })
        };
        let browse = ask(Lane::Foreground);
        settle().await;
        let play = ask(Lane::Playback);
        settle().await;
        assert!(!play.is_finished() && !browse.is_finished());
        held.pop();
        settle().await;
        assert!(play.is_finished(), "first in line although it came last");
        assert!(!browse.is_finished());

        // Somebody who gives up does not block those behind.
        let impatient = ask(Lane::Playback);
        settle().await;
        impatient.abort();
        held.pop();
        held.pop();
        held.pop();
        settle().await;
        assert!(browse.is_finished());
        assert_eq!(gate.foreground_waiters(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn guesses_never_wait_and_only_wrong_ones_cost() {
        let gate = PolitenessGate::new(2.0, 0.2);
        let guess = || gate.admit_likely();
        // Right every time: only the ordinary budget limits it.
        for _ in 0..20 {
            assert!(guess());
            gate.refund_likely();
        }
        // Wrong every time: the burst, then one per 15 seconds.
        let right_away = (0..20).filter(|_| guess()).count();
        assert_eq!(right_away, LIKELY_BURST as usize);
        tokio::time::sleep(ms(15_100)).await;
        assert!(guess());
        assert!(!guess());

        // Never at the expense of somebody else.
        let gate = PolitenessGate::new(2.0, 0.2);
        for _ in 0..=(FOREGROUND_BURST - LIKELY_MIN_TOKENS) as usize {
            drop(gate.foreground().await);
        }
        assert!(!gate.admit_likely(), "tokens are running low");
        assert!(gate.acquire(Lane::Likely).await.is_none());

        let gate = PolitenessGate::new(2.0, 0.2);
        let mut held = Vec::new();
        for _ in 0..=FOREGROUND_CONCURRENCY / 2 {
            held.push(gate.foreground().await);
        }
        assert!(!gate.admit_likely(), "slots are busy");
        held.clear();
        assert_eq!(
            gate.acquire(Lane::Likely).await.map(|p| p.lane()),
            Some(Lane::Likely)
        );
    }
}
