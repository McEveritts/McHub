use crate::chat::ChatHub;
use crate::config::Config;
use crate::crypto::Crypto;
use crate::db::Db;
use anyhow::Context;
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

const MAX_KEYS: usize = 4096;
const DEFAULT_MAX_ACCOUNTS_PER_IP: usize = 32;
const MAX_SESSION_VALIDATION_CACHE: usize = 8192;
const MAX_AUTH_SESSION_CACHE: usize = 8192;
const AUTH_SESSION_CACHE_TTL: Duration = Duration::from_secs(10);

struct SlidingWindowBucket {
    max_attempts: usize,
    window: Duration,
    max_keys: usize,
    entries: HashMap<String, VecDeque<Instant>>,
}

impl SlidingWindowBucket {
    fn new(max_attempts: usize, window: Duration, max_keys: usize) -> Self {
        Self {
            max_attempts: max_attempts.max(1),
            window,
            max_keys: max_keys.max(1),
            entries: HashMap::new(),
        }
    }

    fn prune_queue(window: Duration, queue: &mut VecDeque<Instant>, now: Instant) {
        while let Some(&front) = queue.front() {
            if now.duration_since(front) >= window {
                queue.pop_front();
            } else {
                break;
            }
        }
    }

    fn prune_all_expired(&mut self, now: Instant) {
        let window = self.window;
        self.entries.retain(|_, timestamps| {
            Self::prune_queue(window, timestamps, now);
            !timestamps.is_empty()
        });
    }

    fn retry_after_for_queue(window: Duration, queue: &VecDeque<Instant>, now: Instant) -> u64 {
        let oldest = *queue.front().unwrap_or(&now);
        let remaining = window.saturating_sub(now.duration_since(oldest));
        remaining.as_secs().max(1)
    }

    fn ensure_capacity_for_new_key(&mut self, now: Instant) -> Result<(), u64> {
        if self.entries.len() < self.max_keys {
            return Ok(());
        }
        let window = self.window;
        let max_attempts = self.max_attempts;
        self.prune_all_expired(now);
        if self.entries.len() >= self.max_keys {
            // Only evict non-blocking entries; NEVER evict an entry currently blocking.
            let evictable = self
                .entries
                .iter()
                .filter(|(_, q)| q.len() < max_attempts)
                .min_by_key(|(_, q)| q.back().copied().unwrap_or(now))
                .map(|(k, _)| k.clone());
            if let Some(victim) = evictable {
                self.entries.remove(&victim);
            } else {
                let wait = self
                    .entries
                    .values()
                    .map(|q| Self::retry_after_for_queue(window, q, now))
                    .min()
                    .unwrap_or_else(|| window.as_secs().max(1));
                return Err(wait);
            }
        }
        Ok(())
    }

    /// Checks whether `key` is currently allowed (or can be inserted without evicting
    /// any currently-blocking entry). Does not record an attempt.
    fn check_only(&mut self, key: &str, now: Instant) -> Result<(), u64> {
        let window = self.window;
        let max_attempts = self.max_attempts;
        if let Some(queue) = self.entries.get_mut(key) {
            Self::prune_queue(window, queue, now);
            if queue.len() >= max_attempts {
                return Err(Self::retry_after_for_queue(window, queue, now));
            }
            return Ok(());
        }

        self.ensure_capacity_for_new_key(now)
    }

    fn record(&mut self, key: &str, now: Instant) {
        let window = self.window;
        if let Some(queue) = self.entries.get_mut(key) {
            Self::prune_queue(window, queue, now);
            queue.push_back(now);
            return;
        }
        let mut queue = VecDeque::with_capacity(4);
        queue.push_back(now);
        self.entries.insert(key.to_string(), queue);
    }

    /// Single-lookup, zero-allocation hot path for existing keys.
    fn check_and_record(&mut self, key: &str, now: Instant) -> Result<(), u64> {
        let window = self.window;
        let max_attempts = self.max_attempts;
        if let Some(queue) = self.entries.get_mut(key) {
            Self::prune_queue(window, queue, now);
            if queue.len() >= max_attempts {
                return Err(Self::retry_after_for_queue(window, queue, now));
            }
            queue.push_back(now);
            return Ok(());
        }

        self.ensure_capacity_for_new_key(now)?;
        let mut queue = VecDeque::with_capacity(4);
        queue.push_back(now);
        self.entries.insert(key.to_string(), queue);
        Ok(())
    }
}

#[derive(Clone)]
pub struct LoginRateLimiter {
    bucket: Arc<Mutex<SlidingWindowBucket>>,
}

impl LoginRateLimiter {
    pub fn new(max_attempts: usize, window: Duration) -> Self {
        Self::with_max_keys(max_attempts, window, MAX_KEYS)
    }

    pub fn with_max_keys(max_attempts: usize, window: Duration, max_keys: usize) -> Self {
        Self {
            bucket: Arc::new(Mutex::new(SlidingWindowBucket::new(
                max_attempts,
                window,
                max_keys,
            ))),
        }
    }

    pub fn check_only(&self, key: &str) -> Result<(), u64> {
        let now = Instant::now();
        let mut guard = self.bucket.lock().unwrap_or_else(|e| e.into_inner());
        guard.check_only(key, now)
    }

    pub fn record(&self, key: &str) {
        let now = Instant::now();
        let mut guard = self.bucket.lock().unwrap_or_else(|e| e.into_inner());
        let _ = guard.check_and_record(key, now);
    }

    pub fn check_and_record(&self, key: &str) -> Result<(), u64> {
        let now = Instant::now();
        let mut guard = self.bucket.lock().unwrap_or_else(|e| e.into_inner());
        guard.check_and_record(key, now)
    }
}

struct AuthRateLimiterInner {
    per_ip: SlidingWindowBucket,
    per_ip_account: SlidingWindowBucket,
    per_account: SlidingWindowBucket,
    ip_accounts: HashMap<String, HashMap<String, Instant>>,
    max_accounts_per_ip: usize,
}

/// Multi-bucket authentication rate limiter isolating per-IP, per-(IP, account),
/// and per-account (across IPs) sliding windows while capping distinct account keys
/// per IP so a single source cannot evict active lockouts.
#[derive(Clone)]
pub struct AuthRateLimiter {
    inner: Arc<Mutex<AuthRateLimiterInner>>,
}

impl AuthRateLimiter {
    pub fn new(
        per_ip_max: usize,
        per_ip_window: Duration,
        per_ip_account_max: usize,
        per_ip_account_window: Duration,
        per_account_max: usize,
        per_account_window: Duration,
    ) -> Self {
        Self::with_limits(
            per_ip_max,
            per_ip_window,
            per_ip_account_max,
            per_ip_account_window,
            per_account_max,
            per_account_window,
            MAX_KEYS,
            DEFAULT_MAX_ACCOUNTS_PER_IP,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_limits(
        per_ip_max: usize,
        per_ip_window: Duration,
        per_ip_account_max: usize,
        per_ip_account_window: Duration,
        per_account_max: usize,
        per_account_window: Duration,
        max_keys: usize,
        max_accounts_per_ip: usize,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(AuthRateLimiterInner {
                per_ip: SlidingWindowBucket::new(per_ip_max, per_ip_window, max_keys),
                per_ip_account: SlidingWindowBucket::new(
                    per_ip_account_max,
                    per_ip_account_window,
                    max_keys,
                ),
                per_account: SlidingWindowBucket::new(
                    per_account_max,
                    per_account_window,
                    max_keys,
                ),
                ip_accounts: HashMap::new(),
                max_accounts_per_ip: max_accounts_per_ip.max(1),
            })),
        }
    }

    pub fn check_and_record(&self, ip: &str, account: &str) -> Result<(), u64> {
        let now = Instant::now();
        let norm_ip = ip.trim();
        let norm_account = account.trim().to_ascii_lowercase();
        let pair_key = format!("{norm_ip}\0{norm_account}");

        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let pair_window = guard.per_ip_account.window;
        let max_accounts_per_ip = guard.max_accounts_per_ip;

        // 1. Check per-(IP, account) distinct-key cardinality cap so one IP cannot flood maps.
        if let Some(accounts) = guard.ip_accounts.get_mut(norm_ip) {
            accounts.retain(|_, ts| now.duration_since(*ts) < pair_window);
            if !accounts.contains_key(&norm_account) && accounts.len() >= max_accounts_per_ip {
                let oldest = accounts.values().copied().min().unwrap_or(now);
                let remaining = pair_window.saturating_sub(now.duration_since(oldest));
                return Err(remaining.as_secs().max(1));
            }
        }

        // 2. Check all three independent buckets before mutating any of them.
        guard.per_ip.check_only(norm_ip, now)?;
        guard.per_ip_account.check_only(&pair_key, now)?;
        guard.per_account.check_only(&norm_account, now)?;

        // 3. All checks passed; record across all buckets and per-IP account set.
        guard.per_ip.record(norm_ip, now);
        guard.per_ip_account.record(&pair_key, now);
        guard.per_account.record(&norm_account, now);

        if guard.ip_accounts.len() >= guard.per_ip.max_keys
            && !guard.ip_accounts.contains_key(norm_ip)
        {
            guard.ip_accounts.retain(|_, map| {
                map.retain(|_, ts| now.duration_since(*ts) < pair_window);
                !map.is_empty()
            });
        }
        guard
            .ip_accounts
            .entry(norm_ip.to_string())
            .or_default()
            .insert(norm_account, now);

        Ok(())
    }
}

struct CachedAuthEntry {
    auth_user: crate::auth::AuthUser,
    expires_at: chrono::DateTime<chrono::Utc>,
    cached_at: Instant,
}

/// Bounded short-TTL in-memory cache of authenticated sessions (decrypted tokens + user record).
/// Shared with [`Db`] so every SQLite write that mutates sessions, users, or bans immediately
/// invalidates affected entries and bumps `generation` (preventing stale cache fills from racing
/// with concurrent revocations or bans).
#[derive(Default)]
pub struct AuthSessionCache {
    entries: RwLock<HashMap<String, CachedAuthEntry>>,
    generation: AtomicU64,
}

impl AuthSessionCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn get(&self, token_hash: &str) -> Option<crate::auth::AuthUser> {
        let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
        let entry = guard.get(token_hash)?;
        if entry.cached_at.elapsed() < AUTH_SESSION_CACHE_TTL
            && chrono::Utc::now() < entry.expires_at
        {
            Some(entry.auth_user.clone())
        } else {
            None
        }
    }

    pub fn insert_if_generation(
        &self,
        token_hash: String,
        auth_user: crate::auth::AuthUser,
        expires_at: chrono::DateTime<chrono::Utc>,
        expected_gen: u64,
    ) {
        let now = Instant::now();
        let utc_now = chrono::Utc::now();
        if utc_now >= expires_at {
            return;
        }
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        if self.generation.load(Ordering::Acquire) != expected_gen {
            return;
        }
        if guard.len() >= MAX_AUTH_SESSION_CACHE && !guard.contains_key(&token_hash) {
            guard.retain(|_, v| {
                now.duration_since(v.cached_at) < AUTH_SESSION_CACHE_TTL && utc_now < v.expires_at
            });
            if guard.len() >= MAX_AUTH_SESSION_CACHE {
                if let Some(oldest_key) = guard
                    .iter()
                    .min_by_key(|(_, v)| v.cached_at)
                    .map(|(k, _)| k.clone())
                {
                    guard.remove(&oldest_key);
                }
            }
        }
        guard.insert(
            token_hash,
            CachedAuthEntry {
                auth_user,
                expires_at,
                cached_at: now,
            },
        );
    }

    pub fn invalidate_token(&self, token_hash: &str) {
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        self.generation.fetch_add(1, Ordering::AcqRel);
        guard.remove(token_hash);
    }

    pub fn invalidate_user(&self, user_id: &str) {
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        self.generation.fetch_add(1, Ordering::AcqRel);
        guard.retain(|_, v| v.auth_user.session.user.id != user_id);
    }

    pub fn invalidate_other_user_sessions(&self, user_id: &str, keep_token_hash: &str) {
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        self.generation.fetch_add(1, Ordering::AcqRel);
        guard.retain(|tok, v| v.auth_user.session.user.id != user_id || tok == keep_token_hash);
    }

    pub fn clear(&self) {
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        self.generation.fetch_add(1, Ordering::AcqRel);
        guard.clear();
    }
}

#[derive(Clone, Default)]
pub struct SessionValidationCache {
    entries: Arc<Mutex<HashMap<String, Instant>>>,
}

impl SessionValidationCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn mark_validated(&self, token_hash: &str) {
        self.set_last_validated(token_hash, Instant::now());
    }

    pub fn set_last_validated(&self, token_hash: &str, at: Instant) {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_SESSION_VALIDATION_CACHE && !guard.contains_key(token_hash) {
            if let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, ts)| **ts)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        guard.insert(token_hash.to_string(), at);
    }

    pub fn needs_revalidation(&self, token_hash: &str, ttl: Duration) -> bool {
        let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        match guard.get(token_hash) {
            Some(last) => last.elapsed() >= ttl,
            None => true,
        }
    }

    pub fn invalidate(&self, token_hash: &str) {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(token_hash);
    }
}

/// Bounded in-memory throttle preventing `sessions.last_seen_at` writes on every HTTP request.
#[derive(Clone, Default)]
pub struct SessionLastSeenThrottle {
    entries: Arc<Mutex<HashMap<String, Instant>>>,
}

impl SessionLastSeenThrottle {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if `token_hash` has not been touched within `interval` and records
    /// the current timestamp.
    pub fn should_touch(&self, token_hash: &str, interval: Duration) -> bool {
        let now = Instant::now();
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(last) = guard.get(token_hash) {
            if now.duration_since(*last) < interval {
                return false;
            }
        }
        if guard.len() >= MAX_SESSION_VALIDATION_CACHE && !guard.contains_key(token_hash) {
            if let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, ts)| **ts)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        guard.insert(token_hash.to_string(), now);
        true
    }

    pub fn mark_touched(&self, token_hash: &str) {
        let now = Instant::now();
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_SESSION_VALIDATION_CACHE && !guard.contains_key(token_hash) {
            if let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, ts)| **ts)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        guard.insert(token_hash.to_string(), now);
    }

    pub fn invalidate(&self, token_hash: &str) {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(token_hash);
    }
}

#[derive(Clone, Debug)]
pub enum CacheLookup<T> {
    Hit(T),
    NegativeHit,
    Miss,
}

#[derive(Clone, Debug)]
struct CachedUpcoming {
    fetched_at: Instant,
    items: Option<Vec<mchub_models::UpcomingDrop>>,
}

#[derive(Clone)]
pub struct UpcomingCache {
    inner: Arc<Mutex<Option<CachedUpcoming>>>,
    in_flight: Arc<tokio::sync::Mutex<()>>,
}

impl Default for UpcomingCache {
    fn default() -> Self {
        Self::new()
    }
}

impl UpcomingCache {
    pub const NEGATIVE_TTL: Duration = Duration::from_secs(5);

    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(None)),
            in_flight: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    pub async fn lock_fetch(&self) -> tokio::sync::OwnedMutexGuard<()> {
        Arc::clone(&self.in_flight).lock_owned().await
    }

    pub fn get_fresh_state(&self, ttl: Duration) -> CacheLookup<Vec<mchub_models::UpcomingDrop>> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.as_ref() else {
            return CacheLookup::Miss;
        };
        let elapsed = entry.fetched_at.elapsed();
        match &entry.items {
            Some(items) if elapsed < ttl => CacheLookup::Hit(items.clone()),
            None if elapsed < Self::NEGATIVE_TTL => CacheLookup::NegativeHit,
            _ => CacheLookup::Miss,
        }
    }

    pub fn get_fresh(&self, ttl: Duration) -> Option<Vec<mchub_models::UpcomingDrop>> {
        match self.get_fresh_state(ttl) {
            CacheLookup::Hit(items) => Some(items),
            CacheLookup::NegativeHit | CacheLookup::Miss => None,
        }
    }

    pub fn set(&self, items: Vec<mchub_models::UpcomingDrop>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(CachedUpcoming {
            fetched_at: Instant::now(),
            items: Some(items),
        });
    }

    pub fn set_negative(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(CachedUpcoming {
            fetched_at: Instant::now(),
            items: None,
        });
    }
}

#[derive(Clone, Debug)]
struct CachedSnapshotEntry {
    user_id: String,
    snapshot: mchub_models::PlaybackSnapshot,
    created_at: std::time::Instant,
}

#[derive(Debug, Default)]
pub struct PlaybackSnapshotCache {
    entries: std::sync::Mutex<std::collections::HashMap<String, CachedSnapshotEntry>>,
}

impl PlaybackSnapshotCache {
    const TTL: std::time::Duration = std::time::Duration::from_secs(15 * 60);
    const MAX_ENTRIES: usize = 256;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&self, user_id: &str, snapshot: mchub_models::PlaybackSnapshot) -> String {
        let token = uuid::Uuid::new_v4().to_string();
        let now = std::time::Instant::now();
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, entry| now.duration_since(entry.created_at) < Self::TTL);
        if guard.len() >= Self::MAX_ENTRIES {
            if let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, entry)| entry.created_at)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        guard.insert(
            token.clone(),
            CachedSnapshotEntry {
                user_id: user_id.to_string(),
                snapshot,
                created_at: now,
            },
        );
        token
    }

    /// Consumes a cached snapshot token only when unexpired and owned by `user_id`.
    pub fn take_for_user(
        &self,
        token: &str,
        user_id: &str,
    ) -> Option<mchub_models::PlaybackSnapshot> {
        let now = std::time::Instant::now();
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, entry| now.duration_since(entry.created_at) < Self::TTL);
        if guard
            .get(token)
            .is_none_or(|entry| entry.user_id != user_id)
        {
            return None;
        }
        guard.remove(token).map(|entry| entry.snapshot)
    }
}

#[derive(Clone, Debug)]
struct CachedMediaHomeEntry {
    fetched_at: Instant,
    response: Option<mchub_models::MediaHomeResponse>,
}

impl CachedMediaHomeEntry {
    fn is_fresh_at(&self, now: Instant) -> bool {
        let ttl = if self.response.is_some() {
            MediaHomeCache::TTL
        } else {
            MediaHomeCache::NEGATIVE_TTL
        };
        now.duration_since(self.fetched_at) < ttl
    }
}

#[derive(Clone)]
pub struct MediaHomeCache {
    entries: Arc<Mutex<HashMap<String, CachedMediaHomeEntry>>>,
    generation: Arc<std::sync::atomic::AtomicU64>,
    in_flight: KeyedAsyncLocks,
    linked_caches: Vec<SingleflightValueCache>,
}

impl Default for MediaHomeCache {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaHomeCache {
    pub const TTL: Duration = Duration::from_secs(20);
    pub const NEGATIVE_TTL: Duration = Duration::from_secs(5);
    const MAX_ENTRIES: usize = 256;

    pub fn new() -> Self {
        Self::with_linked_caches(Vec::new())
    }

    pub(crate) fn with_linked_caches(linked_caches: Vec<SingleflightValueCache>) -> Self {
        Self {
            entries: Arc::new(Mutex::new(HashMap::new())),
            generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            in_flight: KeyedAsyncLocks::new(),
            linked_caches,
        }
    }

    pub fn generation(&self) -> u64 {
        let _guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        self.generation.load(std::sync::atomic::Ordering::Acquire)
    }

    pub async fn lock_user_fetch(&self, user_id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        self.in_flight.lock_owned(user_id).await
    }

    pub fn get_fresh_state(&self, user_id: &str) -> CacheLookup<mchub_models::MediaHomeResponse> {
        let now = Instant::now();
        let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.get(user_id) else {
            return CacheLookup::Miss;
        };
        if !entry.is_fresh_at(now) {
            return CacheLookup::Miss;
        }
        match &entry.response {
            Some(response) => CacheLookup::Hit(response.clone()),
            None => CacheLookup::NegativeHit,
        }
    }

    pub fn get_fresh(&self, user_id: &str) -> Option<mchub_models::MediaHomeResponse> {
        match self.get_fresh_state(user_id) {
            CacheLookup::Hit(response) => Some(response),
            CacheLookup::NegativeHit | CacheLookup::Miss => None,
        }
    }

    fn insert_entry(&self, user_id: &str, response: Option<mchub_models::MediaHomeResponse>) {
        let now = Instant::now();
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, entry| entry.is_fresh_at(now));
        if guard.len() >= Self::MAX_ENTRIES && !guard.contains_key(user_id) {
            if let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, entry)| entry.fetched_at)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        guard.insert(
            user_id.to_string(),
            CachedMediaHomeEntry {
                fetched_at: now,
                response,
            },
        );
    }

    pub fn set_if_generation(
        &self,
        user_id: &str,
        expected_gen: u64,
        response: mchub_models::MediaHomeResponse,
    ) {
        let now = Instant::now();
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if self.generation.load(std::sync::atomic::Ordering::Acquire) != expected_gen {
            return;
        }
        guard.retain(|_, entry| entry.is_fresh_at(now));
        if guard.len() >= Self::MAX_ENTRIES && !guard.contains_key(user_id) {
            if let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, entry)| entry.fetched_at)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        guard.insert(
            user_id.to_string(),
            CachedMediaHomeEntry {
                fetched_at: now,
                response: Some(response),
            },
        );
    }

    pub fn set_negative_if_generation(&self, user_id: &str, expected_gen: u64) {
        let now = Instant::now();
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if self.generation.load(std::sync::atomic::Ordering::Acquire) != expected_gen {
            return;
        }
        guard.retain(|_, entry| entry.is_fresh_at(now));
        if guard.len() >= Self::MAX_ENTRIES && !guard.contains_key(user_id) {
            if let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, entry)| entry.fetched_at)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        guard.insert(
            user_id.to_string(),
            CachedMediaHomeEntry {
                fetched_at: now,
                response: None,
            },
        );
    }

    pub fn set(&self, user_id: &str, response: mchub_models::MediaHomeResponse) {
        self.insert_entry(user_id, Some(response));
    }

    pub fn set_negative(&self, user_id: &str) {
        self.insert_entry(user_id, None);
    }

    pub fn invalidate_all(&self) {
        {
            let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            self.generation
                .fetch_add(1, std::sync::atomic::Ordering::Release);
            guard.clear();
        }
        for cache in &self.linked_caches {
            cache.clear();
        }
    }

    pub fn invalidate_user(&self, user_id: &str) {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        guard.remove(user_id);
    }
}

type SingleflightValueEntry = (Instant, Duration, Option<serde_json::Value>);

#[derive(Clone)]
pub struct SingleflightValueCache {
    inner: Arc<Mutex<(u64, Option<SingleflightValueEntry>)>>,
    in_flight: Arc<tokio::sync::Mutex<()>>,
}

impl Default for SingleflightValueCache {
    fn default() -> Self {
        Self::new()
    }
}

impl SingleflightValueCache {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new((0, None))),
            in_flight: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    pub async fn lock_fetch(&self) -> tokio::sync::OwnedMutexGuard<()> {
        Arc::clone(&self.in_flight).lock_owned().await
    }

    pub fn generation(&self) -> u64 {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.0
    }

    pub fn get_fresh(&self) -> CacheLookup<serde_json::Value> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some((fetched_at, ttl, value)) = guard.1.as_ref() else {
            return CacheLookup::Miss;
        };
        if fetched_at.elapsed() >= *ttl {
            return CacheLookup::Miss;
        }
        match value {
            Some(v) => CacheLookup::Hit(v.clone()),
            None => CacheLookup::NegativeHit,
        }
    }

    pub fn set(&self, value: serde_json::Value, ttl: Duration) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.1 = Some((Instant::now(), ttl, Some(value)));
    }

    pub fn set_if_generation(&self, expected_gen: u64, value: serde_json::Value, ttl: Duration) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.0 == expected_gen {
            guard.1 = Some((Instant::now(), ttl, Some(value)));
        }
    }

    pub fn set_negative(&self, ttl: Duration) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.1 = Some((Instant::now(), ttl, None));
    }

    pub fn set_negative_if_generation(&self, expected_gen: u64, ttl: Duration) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.0 == expected_gen {
            guard.1 = Some((Instant::now(), ttl, None));
        }
    }

    pub fn clear(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.0 = guard.0.wrapping_add(1);
        guard.1 = None;
    }
}

#[derive(Default)]
struct GenerationTracker {
    epoch: u64,
    next_seq: u64,
    entries: HashMap<String, u64>,
}

#[derive(Clone, Default)]
pub struct KeyedAsyncLocks {
    entries: Arc<Mutex<HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>>,
    generations: Arc<Mutex<GenerationTracker>>,
}

impl KeyedAsyncLocks {
    const PRUNE_THRESHOLD: usize = 256;
    const MAX_GENERATIONS: usize = 8192;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn generation(&self, key: &str) -> u64 {
        let guard = self.generations.lock().unwrap_or_else(|e| e.into_inner());
        guard.entries.get(key).copied().unwrap_or(guard.epoch)
    }

    /// Advances the per-key generation counter (call while holding `lock_owned(key)` on
    /// connect/disconnect/expiry) so in-flight requests from a prior connection cannot merge
    /// cookies into a newly connected account (ABA protection).
    pub fn bump_generation(&self, key: &str) {
        let mut guard = self.generations.lock().unwrap_or_else(|e| e.into_inner());
        if guard.entries.len() >= Self::MAX_GENERATIONS && !guard.entries.contains_key(key) {
            guard.next_seq = guard.next_seq.wrapping_add(1);
            guard.epoch = guard.next_seq;
            guard.entries.clear();
        }
        guard.next_seq = guard.next_seq.wrapping_add(1);
        let next = guard.next_seq;
        guard.entries.insert(key.to_string(), next);
    }

    pub async fn lock_owned(&self, key: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = guard.get(key).and_then(std::sync::Weak::upgrade) {
                existing
            } else {
                if guard.len() >= Self::PRUNE_THRESHOLD {
                    guard.retain(|_, weak| weak.strong_count() > 0);
                }
                let created = Arc::new(tokio::sync::Mutex::new(()));
                guard.insert(key.to_string(), Arc::downgrade(&created));
                created
            }
        };
        lock.lock_owned().await
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct S3BackupLastUpload {
    pub outcome: Option<mchub_models::S3BackupUploadOutcome>,
    pub uploaded_at: Option<String>,
    pub filename: Option<String>,
    pub error: Option<String>,
}

/// Thread-safe in-memory tracker for the most recent off-site S3 SQLite backup upload outcome.
/// Holds only safe operational metadata (never credentials, keys, or signed URLs).
#[derive(Clone, Default)]
pub struct S3BackupStatusTracker {
    inner: Arc<Mutex<S3BackupLastUpload>>,
}

impl S3BackupStatusTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_uploaded(&self, filename: String, uploaded_at: String) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.outcome = Some(mchub_models::S3BackupUploadOutcome::Uploaded);
        guard.uploaded_at = Some(uploaded_at);
        guard.filename = Some(filename);
        guard.error = None;
    }

    pub fn record_failed(&self, filename: String, uploaded_at: String, error: String) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.outcome = Some(mchub_models::S3BackupUploadOutcome::Failed);
        guard.uploaded_at = Some(uploaded_at);
        guard.filename = Some(filename);
        guard.error = Some(error);
    }

    pub fn snapshot(&self) -> S3BackupLastUpload {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

pub struct AppState {
    pub config: Config,
    pub canonical_dist_dir: Option<PathBuf>,
    pub db: Db,
    pub auth_session_cache: Arc<AuthSessionCache>,
    pub crypto: Crypto,
    pub http: reqwest::Client,
    pub s3_http: reqwest::Client,
    pub media_http: reqwest::Client,
    pub web_push: Option<Arc<crate::webpush::WebPushService>>,
    pub chat: ChatHub,
    pub library: Arc<crate::library::LibraryState>,
    pub player: Arc<crate::player::PlayerRegistry>,
    pub requests: Arc<crate::requests::RequestsState>,
    pub media_concurrency: crate::player::MediaConcurrencyGuard,
    pub player_item_limiter: LoginRateLimiter,
    pub player_playback_limiter: LoginRateLimiter,
    pub player_events_limiter: LoginRateLimiter,
    pub player_stats_limiter: LoginRateLimiter,
    pub player_bitrate_limiter: LoginRateLimiter,
    pub login_limiter: AuthRateLimiter,
    pub seerr_connect_limiter: AuthRateLimiter,
    pub quick_connect_limiter: AuthRateLimiter,
    pub webhook_limiter: LoginRateLimiter,
    pub webhook_auth_fail_limiter: LoginRateLimiter,
    pub chat_limiter: LoginRateLimiter,
    pub search_limiter: LoginRateLimiter,
    pub push_sub_limiter: LoginRateLimiter,
    pub report_limiter: LoginRateLimiter,
    pub issue_limiter: LoginRateLimiter,
    pub issue_severity_limiter: LoginRateLimiter,
    pub screenshot_limiter: LoginRateLimiter,
    pub account_export_limiter: LoginRateLimiter,
    pub account_delete_limiter: AuthRateLimiter,
    pub snapshot_cache: PlaybackSnapshotCache,
    pub upcoming_cache: UpcomingCache,
    pub session_validation_cache: SessionValidationCache,
    pub session_last_seen_throttle: SessionLastSeenThrottle,
    pub media_home_cache: MediaHomeCache,
    pub jf_public_info_cache: SingleflightValueCache,
    pub just_added_batcher: Arc<crate::ingest::JustAddedBatcher>,
    pub outbox_worker_lock: Arc<tokio::sync::Mutex<()>>,
    pub outbox_notify: Arc<tokio::sync::Notify>,
    pub seerr_cookie_locks: KeyedAsyncLocks,
    pub backup_lock: Arc<std::sync::Mutex<()>>,
    pub s3_backup_status: S3BackupStatusTracker,
    pub updater: Arc<crate::updater::UpdaterService>,
    pub update_check_limiter: LoginRateLimiter,
    pub update_action_limiter: LoginRateLimiter,
    pub update_password_limiter: AuthRateLimiter,
    pub metrics: Arc<crate::metrics::Metrics>,
    pub epg: Arc<crate::epg::EpgState>,
    pub syncplay: Arc<crate::syncplay::SyncPlayState>,
    /// Native YouTube subsystem (`/api/hub/tube/*`).
    pub tube: Arc<crate::tube::service::TubeService>,
    /// Native Music subsystem (`/api/hub/music/*`).
    pub music: Arc<crate::music::MusicService>,
}

impl AppState {
    pub fn new(config: Config) -> anyhow::Result<Arc<Self>> {
        Self::with_youtube(config, None)
    }

    /// [`Self::new`] on a given YouTube engine. Tests script theirs.
    pub fn with_youtube(
        mut config: Config,
        engine: Option<mchub_youtube::YouTubeEngine>,
    ) -> anyhow::Result<Arc<Self>> {
        config.validate_demo_guard()?;

        // Pin `dist_dir` to its canonical release slot directory once at startup so a
        // mid-flight symlink swap cannot mix an old backend process with a new WASM bundle.
        let canonical_dist_dir = match fs::canonicalize(&config.dist_dir) {
            Ok(canonical_dist) => {
                config.dist_dir = canonical_dist.clone();
                Some(canonical_dist)
            }
            Err(_) => None,
        };

        fs::create_dir_all(&config.data_dir).with_context(|| {
            format!(
                "Failed to create data directory {}",
                config.data_dir.display()
            )
        })?;
        crate::db::tighten_dir_permissions(&config.data_dir);

        let db_path = config.data_dir.join("mchub.sqlite");
        let salt_path = config.data_dir.join("passphrase.salt");
        let early_db = if Crypto::uses_passphrase_secret(config.session_secret.as_deref())
            && !salt_path.exists()
            && db_path.is_file()
        {
            let db = Db::open(&db_path)?;
            if let Some(saved_salt_hex) =
                db.get_app_setting("crypto_passphrase_salt").map_err(|e| {
                    anyhow::anyhow!("Failed to read crypto_passphrase_salt from SQLite: {e}")
                })?
            {
                let restored =
                    Crypto::restore_passphrase_salt_from_hex(&config.data_dir, &saved_salt_hex)
                        .context(
                            "SQLite database contains crypto_passphrase_salt, refusing to generate a replacement passphrase.salt",
                        )?;
                if restored {
                    tracing::info!(
                        "Restored passphrase.salt from SQLite app_settings backup metadata"
                    );
                }
            }
            Some(db)
        } else {
            None
        };

        let crypto = Crypto::from_config(&config.data_dir, config.session_secret.as_deref())?;
        let db = match early_db {
            Some(db) => db,
            None => Db::open(&db_path)?,
        };
        if let Some(salt_hex) = crypto.passphrase_salt_hex() {
            let stored = db
                .set_app_setting_if_absent("crypto_passphrase_salt", salt_hex, None)
                .map_err(|e| {
                    anyhow::anyhow!("Failed to mirror passphrase.salt into SQLite: {e}")
                })?;
            if !stored.trim().eq_ignore_ascii_case(salt_hex.trim()) {
                anyhow::bail!(
                    "passphrase.salt in {} does not match crypto_passphrase_salt stored in mchub.sqlite; \
                     refusing to start and overwrite the database salt. Restore the matching passphrase.salt \
                     (or remove the mismatched newly generated passphrase.salt so McHub restores it from SQLite).",
                    config.data_dir.display()
                );
            }
        }
        if config.demo_mode && config.jellyfin_url.is_none() {
            db.seed_demo_data()?;
            if config.music.enabled {
                crate::music::demo::seed_demo_music_db(&db)?;
            }
        }

        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .tcp_nodelay(true)
            .tcp_keepalive(Some(Duration::from_secs(30)))
            .pool_idle_timeout(Some(Duration::from_secs(90)))
            .pool_max_idle_per_host(64)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("McHub/", env!("MCHUB_EFFECTIVE_VERSION")))
            .build()
            .context("Failed to build HTTP client")?;

        let s3_http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(120))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("McHub/", env!("MCHUB_EFFECTIVE_VERSION")))
            .build()
            .context("Failed to build S3 backup HTTP client")?;

        let media_http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(120))
            .tcp_nodelay(true)
            .tcp_keepalive(Some(Duration::from_secs(30)))
            .pool_idle_timeout(Some(Duration::from_secs(90)))
            .pool_max_idle_per_host(64)
            .redirect(reqwest::redirect::Policy::none())
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .user_agent(concat!("McHub/", env!("MCHUB_EFFECTIVE_VERSION")))
            .build()
            .context("Failed to build media streaming HTTP client")?;

        let web_push = crate::webpush::WebPushService::from_config(&config)?;

        let updater = crate::updater::UpdaterService::new(&config)?;

        let chat_limiter = LoginRateLimiter::new(
            config.chat_rate_limit_max,
            std::time::Duration::from_secs(config.chat_rate_limit_window_secs),
        );
        let issue_limiter = LoginRateLimiter::new(
            config.issue_rate_limit_max,
            std::time::Duration::from_secs(config.issue_rate_limit_window_secs),
        );
        let just_added_batcher = crate::ingest::JustAddedBatcher::new(
            std::time::Duration::from_secs(config.ingest_debounce_secs),
        );
        let jf_public_info_cache = SingleflightValueCache::new();
        let media_home_cache =
            MediaHomeCache::with_linked_caches(vec![jf_public_info_cache.clone()]);

        let auth_session_cache = db.auth_session_cache();

        let tube = Arc::new(
            crate::tube::service::TubeService::new(
                &config,
                db.clone(),
                crypto.clone(),
                http.clone(),
                engine,
            )
            .context("Failed to initialize the Tube subsystem")?,
        );
        if config.demo_mode && config.jellyfin_url.is_none() && config.music.enabled {
            crate::music::demo::seed_demo_music_cache(&tube.cache)?;
        }
        let music = Arc::new(crate::music::MusicService::new(&config, db.clone()));
        if music.is_enabled() {
            db.ensure_music_channel()?;
        }

        Ok(Arc::new(Self {
            config,
            canonical_dist_dir,
            db,
            auth_session_cache,
            crypto,
            http,
            s3_http,
            media_http,
            web_push,
            chat: ChatHub::new(),
            library: Arc::new(crate::library::LibraryState::new()),
            player: Arc::new(crate::player::PlayerRegistry::new()),
            requests: Arc::new(crate::requests::RequestsState::new()),
            media_concurrency: crate::player::MediaConcurrencyGuard::default(),
            player_item_limiter: LoginRateLimiter::new(60, Duration::from_secs(60)),
            player_playback_limiter: LoginRateLimiter::new(30, Duration::from_secs(60)),
            player_events_limiter: LoginRateLimiter::new(240, Duration::from_secs(60)),
            player_stats_limiter: LoginRateLimiter::new(30, Duration::from_secs(60)),
            player_bitrate_limiter: LoginRateLimiter::new(6, Duration::from_secs(60)),
            login_limiter: AuthRateLimiter::new(
                20,
                Duration::from_secs(60),
                10,
                Duration::from_secs(60),
                30,
                Duration::from_secs(300),
            ),
            seerr_connect_limiter: AuthRateLimiter::new(
                20,
                Duration::from_secs(60),
                10,
                Duration::from_secs(60),
                30,
                Duration::from_secs(300),
            ),
            quick_connect_limiter: AuthRateLimiter::new(
                15,
                Duration::from_secs(60),
                6,
                Duration::from_secs(60),
                15,
                Duration::from_secs(300),
            ),
            webhook_limiter: LoginRateLimiter::new(60, Duration::from_secs(60)),
            webhook_auth_fail_limiter: LoginRateLimiter::new(10, Duration::from_secs(60)),
            chat_limiter,
            search_limiter: LoginRateLimiter::new(30, Duration::from_secs(60)),
            push_sub_limiter: LoginRateLimiter::new(20, Duration::from_secs(60)),
            report_limiter: LoginRateLimiter::new(15, Duration::from_secs(300)),
            issue_limiter,
            issue_severity_limiter: LoginRateLimiter::new(4, Duration::from_secs(300)),
            screenshot_limiter: LoginRateLimiter::new(6, Duration::from_secs(60)),
            account_export_limiter: LoginRateLimiter::new(3, Duration::from_secs(3600)),
            account_delete_limiter: AuthRateLimiter::new(
                10,
                Duration::from_secs(300),
                5,
                Duration::from_secs(300),
                10,
                Duration::from_secs(900),
            ),
            snapshot_cache: PlaybackSnapshotCache::new(),
            upcoming_cache: UpcomingCache::new(),
            session_validation_cache: SessionValidationCache::new(),
            session_last_seen_throttle: SessionLastSeenThrottle::new(),
            media_home_cache,
            jf_public_info_cache,
            just_added_batcher,
            outbox_worker_lock: Arc::new(tokio::sync::Mutex::new(())),
            outbox_notify: Arc::new(tokio::sync::Notify::new()),
            seerr_cookie_locks: KeyedAsyncLocks::new(),
            backup_lock: Arc::new(std::sync::Mutex::new(())),
            s3_backup_status: S3BackupStatusTracker::new(),
            updater,
            update_check_limiter: LoginRateLimiter::new(6, Duration::from_secs(60)),
            update_action_limiter: LoginRateLimiter::new(5, Duration::from_secs(300)),
            update_password_limiter: AuthRateLimiter::new(
                10,
                Duration::from_secs(300),
                5,
                Duration::from_secs(300),
                10,
                Duration::from_secs(900),
            ),
            metrics: Arc::new(crate::metrics::Metrics::new()),
            epg: Arc::new(crate::epg::EpgState::new()),
            syncplay: Arc::new(crate::syncplay::SyncPlayState::new()),
            tube,
            music,
        }))
    }

    /// Ends both YouTube watch parties and Music Listen Together parties for `user_id`
    /// and notifies remaining participants (including any host handoff).
    pub fn leave_all_media_parties_and_broadcast(&self, user_id: &str) {
        self.tube
            .leave_all_parties_and_broadcast(&self.chat, user_id);
        self.music
            .leave_all_parties_and_broadcast(&self.chat, user_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_snapshots_still_work_after_a_crash_while_locked() {
        let cache = PlaybackSnapshotCache::new();
        let crash = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = cache.entries.lock();
            panic!("crash while locked");
        }));
        assert!(crash.is_err());
        let snapshot = serde_json::from_value(serde_json::json!({
            "session_id": "s1",
            "suggested_platform": mchub_models::Platform::default(),
            "media_kind": mchub_models::MediaKind::default(),
            "media_title": "Dune",
        }))
        .expect("snapshot");
        let token = cache.insert("u1", snapshot);
        assert!(cache.take_for_user(&token, "u1").is_some());
    }

    #[test]
    fn blocking_entries_are_never_evicted_when_bucket_full() {
        let limiter = LoginRateLimiter::with_max_keys(2, Duration::from_secs(60), 2);
        assert!(limiter.check_and_record("victim-1").is_ok());
        assert!(limiter.check_and_record("victim-1").is_ok());
        assert!(limiter.check_and_record("victim-1").is_err());

        assert!(limiter.check_and_record("victim-2").is_ok());
        assert!(limiter.check_and_record("victim-2").is_ok());
        assert!(limiter.check_and_record("victim-2").is_err());

        // Bucket is full of blocking entries; a new key must fail closed and NOT evict victim-1.
        assert!(limiter.check_and_record("attacker-3").is_err());
        assert!(limiter.check_and_record("victim-1").is_err());
        assert!(limiter.check_and_record("victim-2").is_err());
    }

    #[test]
    fn single_ip_cannot_flush_admin_lockout_via_dummy_usernames() {
        let limiter = AuthRateLimiter::with_limits(
            100,
            Duration::from_secs(60),
            3,
            Duration::from_secs(60),
            20,
            Duration::from_secs(300),
            8,
            4,
        );

        for _ in 0..3 {
            assert!(limiter.check_and_record("203.0.113.10", "admin").is_ok());
        }
        assert!(limiter.check_and_record("203.0.113.10", "admin").is_err());

        // Spray many distinct dummy usernames from the same IP.
        for i in 0..50 {
            let _ = limiter.check_and_record("203.0.113.10", &format!("dummy-{i}"));
        }

        // Original admin lockout must remain intact.
        assert!(limiter.check_and_record("203.0.113.10", "admin").is_err());
        // Another innocent IP + user is still unaffected.
        assert!(limiter.check_and_record("198.51.100.7", "alex").is_ok());
    }

    #[test]
    fn distributed_attempts_hit_per_account_bucket() {
        let limiter = AuthRateLimiter::with_limits(
            10,
            Duration::from_secs(60),
            5,
            Duration::from_secs(60),
            6,
            Duration::from_secs(300),
            64,
            16,
        );

        for i in 0..6 {
            let ip = format!("198.51.100.{}", i + 1);
            assert!(limiter.check_and_record(&ip, "Admin").is_ok());
        }
        // 7th distinct IP targeting same account hits per-account lockout.
        assert!(limiter.check_and_record("198.51.100.99", "admin").is_err());
    }

    #[test]
    fn per_ip_limit_stops_password_spraying() {
        let limiter = AuthRateLimiter::with_limits(
            4,
            Duration::from_secs(60),
            3,
            Duration::from_secs(60),
            20,
            Duration::from_secs(300),
            64,
            32,
        );

        for i in 0..4 {
            assert!(limiter
                .check_and_record("203.0.113.5", &format!("user{i}"))
                .is_ok());
        }
        assert!(limiter.check_and_record("203.0.113.5", "user4").is_err());
    }

    #[tokio::test]
    async fn keyed_async_locks_shares_active_mutex_and_releases_weak_target() {
        let locks = KeyedAsyncLocks::new();
        let guard = locks.lock_owned("user-1").await;
        let first_mutex = Arc::clone(tokio::sync::OwnedMutexGuard::mutex(&guard));
        assert_eq!(Arc::strong_count(&first_mutex), 2);
        let weak_ref = Arc::downgrade(&first_mutex);

        let locks_clone = locks.clone();
        let waiter = tokio::spawn(async move {
            let next_guard = locks_clone.lock_owned("user-1").await;
            let same = Arc::ptr_eq(
                tokio::sync::OwnedMutexGuard::mutex(&next_guard),
                &first_mutex,
            );
            drop(next_guard);
            same
        });

        let other_guard = locks.lock_owned("user-2").await;
        assert!(!Arc::ptr_eq(
            tokio::sync::OwnedMutexGuard::mutex(&guard),
            tokio::sync::OwnedMutexGuard::mutex(&other_guard),
        ));
        drop(other_guard);

        tokio::task::yield_now().await;
        assert!(
            !waiter.is_finished(),
            "second caller for the same key must wait while the first guard is held"
        );

        drop(guard);
        assert!(
            waiter.await.unwrap(),
            "second caller must acquire the exact same underlying mutex"
        );
        assert!(
            weak_ref.upgrade().is_none(),
            "weak target must drop once all guards for the key are released"
        );
        let entries = locks.entries.lock().unwrap();
        assert!(entries.get("user-1").unwrap().upgrade().is_none());
    }

    #[test]
    fn keyed_async_locks_generation_is_monotonic_across_clear() {
        let locks = KeyedAsyncLocks::new();
        assert_eq!(locks.generation("victim"), 0);
        locks.bump_generation("victim");
        let after_first = locks.generation("victim");
        assert!(after_first > 0);

        for i in 0..=KeyedAsyncLocks::MAX_GENERATIONS {
            locks.bump_generation(&format!("other-{i}"));
        }

        let after_clear = locks.generation("victim");
        assert!(
            after_clear > after_first,
            "generation must advance past epoch after clear ({after_clear} <= {after_first})"
        );
        locks.bump_generation("victim");
        assert!(locks.generation("victim") > after_clear);
    }

    #[test]
    fn singleflight_value_cache_hit_negative_expiry_and_clear() {
        let cache = SingleflightValueCache::new();
        assert!(matches!(cache.get_fresh(), CacheLookup::Miss));

        cache.set(
            serde_json::json!({ "name": "MockFin" }),
            Duration::from_secs(30),
        );
        match cache.get_fresh() {
            CacheLookup::Hit(value) => assert_eq!(value["name"], "MockFin"),
            other => panic!("expected positive cache hit, got {other:?}"),
        }

        cache.clear();
        assert!(matches!(cache.get_fresh(), CacheLookup::Miss));

        cache.set_negative(Duration::from_secs(30));
        assert!(matches!(cache.get_fresh(), CacheLookup::NegativeHit));

        cache.clear();
        assert!(matches!(cache.get_fresh(), CacheLookup::Miss));

        cache.set(serde_json::json!(42), Duration::from_millis(5));
        std::thread::sleep(Duration::from_millis(20));
        assert!(matches!(cache.get_fresh(), CacheLookup::Miss));

        cache.set_negative(Duration::from_millis(5));
        std::thread::sleep(Duration::from_millis(20));
        assert!(matches!(cache.get_fresh(), CacheLookup::Miss));
    }

    #[test]
    fn upcoming_cache_records_negative_and_positive_entries() {
        let cache = UpcomingCache::new();
        let ttl = Duration::from_secs(60);
        assert!(matches!(cache.get_fresh_state(ttl), CacheLookup::Miss));
        assert!(cache.get_fresh(ttl).is_none());

        cache.set_negative();
        assert!(matches!(
            cache.get_fresh_state(ttl),
            CacheLookup::NegativeHit
        ));
        assert!(cache.get_fresh(ttl).is_none());

        cache.set(vec![mchub_models::UpcomingDrop {
            id: "sonarr-1".to_string(),
            title: "Severance".to_string(),
            kind: mchub_models::MediaKind::Episode,
            detail: None,
            release_date: "2026-12-12T00:00:00Z".to_string(),
            source: "Sonarr".to_string(),
            monitored: true,
            available: false,
            tmdb_id: None,
        }]);
        match cache.get_fresh_state(ttl) {
            CacheLookup::Hit(items) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].title, "Severance");
            }
            other => panic!("expected upcoming cache hit, got {other:?}"),
        }
        assert!(matches!(
            cache.get_fresh_state(Duration::ZERO),
            CacheLookup::Miss
        ));
    }

    #[test]
    fn media_home_cache_invalidate_user_clears_negative_entry() {
        let linked = SingleflightValueCache::new();
        linked.set(serde_json::json!({ "ok": true }), Duration::from_secs(60));
        let cache = MediaHomeCache::with_linked_caches(vec![linked.clone()]);

        cache.set_negative("user-a");
        cache.set_negative("user-b");
        assert!(matches!(
            cache.get_fresh_state("user-a"),
            CacheLookup::NegativeHit
        ));
        assert!(cache.get_fresh("user-a").is_none());

        cache.invalidate_user("user-a");
        assert!(matches!(cache.get_fresh_state("user-a"), CacheLookup::Miss));
        assert!(matches!(
            cache.get_fresh_state("user-b"),
            CacheLookup::NegativeHit
        ));
        assert!(matches!(linked.get_fresh(), CacheLookup::Hit(_)));

        cache.set(
            "user-a",
            mchub_models::MediaHomeResponse {
                jellyfin_online: true,
                jellyfin_server_name: Some("Mock".to_string()),
                jellyfin_version: Some("10.10.7".to_string()),
                jellyfin_error: None,
                counts: mchub_models::HubCounts::default(),
                library: mchub_models::LibrarySummary::default(),
                continue_watching: Vec::new(),
                up_next: Vec::new(),
                recent_movies: Vec::new(),
                recent_shows: Vec::new(),
                live_channels: Vec::new(),
                upcoming_drops: Vec::new(),
            },
        );
        assert!(matches!(
            cache.get_fresh_state("user-a"),
            CacheLookup::Hit(_)
        ));

        cache.invalidate_all();
        assert!(matches!(cache.get_fresh_state("user-a"), CacheLookup::Miss));
        assert!(matches!(cache.get_fresh_state("user-b"), CacheLookup::Miss));
        assert!(matches!(linked.get_fresh(), CacheLookup::Miss));
    }

    #[test]
    fn auth_session_cache_generation_guard_and_immediate_invalidation() {
        let cache = AuthSessionCache::new();
        let make_user = |uid: &str, tok: &str| crate::auth::AuthUser {
            session: crate::db::SessionRecord {
                token_hash: tok.to_string(),
                user: mchub_models::UserSummary {
                    id: uid.to_string(),
                    username: uid.to_string(),
                    display_name: uid.to_string(),
                    is_admin: false,
                    has_avatar: false,
                    avatar_url: None,
                },
                jf_token_enc: vec![1, 2, 3],
                jf_device_id: "dev-1".to_string(),
                seerr_cookies_enc: None,
                seerr_username: None,
                seerr_email: None,
                seerr_last_error: None,
                expires_at: "2099-01-01T00:00:00Z".to_string(),
            },
            jf_access_token: "tok".to_string(),
            seerr_cookies: None,
        };
        let future = chrono::Utc::now() + chrono::Duration::hours(1);

        let gen0 = cache.generation();
        cache.insert_if_generation(
            "hash-1".to_string(),
            make_user("u1", "hash-1"),
            future,
            gen0,
        );
        assert!(cache.get("hash-1").is_some());

        // Simulated concurrent read captured gen1, then an invalidation ran before insert.
        let gen1 = cache.generation();
        cache.invalidate_user("u1");
        assert!(cache.get("hash-1").is_none());
        cache.insert_if_generation(
            "hash-1".to_string(),
            make_user("u1", "hash-1"),
            future,
            gen1,
        );
        assert!(
            cache.get("hash-1").is_none(),
            "stale read must not repopulate cache after concurrent invalidation"
        );

        // Fresh generation inserts succeed; invalidate_other_user_sessions preserves keep_hash.
        let gen2 = cache.generation();
        cache.insert_if_generation(
            "h-keep".to_string(),
            make_user("u1", "h-keep"),
            future,
            gen2,
        );
        cache.insert_if_generation(
            "h-drop".to_string(),
            make_user("u1", "h-drop"),
            future,
            gen2,
        );
        cache.insert_if_generation("h-u2".to_string(), make_user("u2", "h-u2"), future, gen2);
        cache.invalidate_other_user_sessions("u1", "h-keep");
        assert!(cache.get("h-keep").is_some());
        assert!(cache.get("h-drop").is_none());
        assert!(cache.get("h-u2").is_some());
    }
}
