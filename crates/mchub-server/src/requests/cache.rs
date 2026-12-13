//! Bounded, thread-safe in-memory caches for Native Requests.
//!
//! Privacy & isolation contract (see `docs/NATIVE_REQUESTS.md` §3.5):
//! - `StaticTitleMeta` stores strictly user-agnostic TMDB metadata (title, year, poster URL).
//!   Per-user request status, availability overrides, and requester identities are NEVER stored here.
//! - `GlobalFeatures` caches public `/api/v1/status` and `/api/v1/settings/public` flags.
//! - `SessionBootstrapCache` is strictly keyed by the caller's session `token_hash` and
//!   invalidated on mutations, account connect/disconnect, and Seerr webhooks.
//! - `ImageBytesCache` stores validated TMDB raster bytes under both an entry cap (64) and a
//!   total memory cap (16 MiB).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use mchub_models::{RequestBootstrapResponse, RequestMediaKind};

pub const STATIC_TITLE_MAX_ENTRIES: usize = 2_000;
pub const STATIC_TITLE_TTL: Duration = Duration::from_secs(6 * 3600);

pub const GLOBAL_FEATURES_TTL: Duration = Duration::from_secs(5 * 60);

pub const SESSION_BOOTSTRAP_MAX_ENTRIES: usize = 512;
pub const SESSION_BOOTSTRAP_TTL: Duration = Duration::from_secs(60);

pub const IMAGE_CACHE_MAX_ENTRIES: usize = 64;
pub const IMAGE_CACHE_MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;
pub const IMAGE_CACHE_TTL: Duration = Duration::from_secs(3600);

/// Strictly user-agnostic static metadata used to hydrate request lists without repeating
/// `/api/v1/movie/{id}` or `/api/v1/tv/{id}` round-trips.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaticTitleMeta {
    pub title: String,
    pub year: Option<u32>,
    pub poster_url: Option<String>,
}

/// Public Seerr feature flags cached globally across users (no private user data).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CachedGlobalFeatures {
    pub version: Option<String>,
    pub movie_4k_enabled: bool,
    pub series_4k_enabled: bool,
    pub partial_requests_enabled: bool,
    pub enable_special_episodes: bool,
}

/// Validated raster artwork payload cached by `(size, file)`.
#[derive(Clone, Debug)]
pub struct CachedImageBytes {
    pub content_type: &'static str,
    pub bytes: Bytes,
}

struct LruEntry<V> {
    value: V,
    inserted_at: Instant,
    last_used_seq: u64,
}

struct StaticTitleInner {
    seq: u64,
    entries: HashMap<(RequestMediaKind, u64), LruEntry<StaticTitleMeta>>,
}

struct GlobalFeaturesInner {
    entry: Option<(Instant, CachedGlobalFeatures)>,
}

struct SessionBootstrapInner {
    seq: u64,
    entries: HashMap<String, LruEntry<RequestBootstrapResponse>>,
}

struct ImageCacheEntry {
    value: CachedImageBytes,
    inserted_at: Instant,
    last_used_seq: u64,
}

struct ImageCacheInner {
    seq: u64,
    total_bytes: usize,
    entries: HashMap<(String, String), ImageCacheEntry>,
}

#[derive(Clone)]
pub struct RequestsCache {
    static_titles: Arc<Mutex<StaticTitleInner>>,
    global_features: Arc<Mutex<GlobalFeaturesInner>>,
    session_bootstrap: Arc<Mutex<SessionBootstrapInner>>,
    bootstrap_gen: Arc<AtomicU64>,
    images: Arc<Mutex<ImageCacheInner>>,
}

impl Default for RequestsCache {
    fn default() -> Self {
        Self::new()
    }
}

impl RequestsCache {
    pub fn new() -> Self {
        Self {
            static_titles: Arc::new(Mutex::new(StaticTitleInner {
                seq: 0,
                entries: HashMap::new(),
            })),
            global_features: Arc::new(Mutex::new(GlobalFeaturesInner { entry: None })),
            session_bootstrap: Arc::new(Mutex::new(SessionBootstrapInner {
                seq: 0,
                entries: HashMap::new(),
            })),
            bootstrap_gen: Arc::new(AtomicU64::new(0)),
            images: Arc::new(Mutex::new(ImageCacheInner {
                seq: 0,
                total_bytes: 0,
                entries: HashMap::new(),
            })),
        }
    }

    // ---- StaticTitleMeta LRU ----

    pub fn get_static_title(
        &self,
        media_type: RequestMediaKind,
        tmdb_id: u64,
    ) -> Option<StaticTitleMeta> {
        let now = Instant::now();
        let mut guard = self.static_titles.lock().unwrap_or_else(|e| e.into_inner());
        let key = (media_type, tmdb_id);
        let expired = guard
            .entries
            .get(&key)
            .is_some_and(|e| now.duration_since(e.inserted_at) >= STATIC_TITLE_TTL);
        if expired {
            guard.entries.remove(&key);
            return None;
        }
        guard.seq = guard.seq.wrapping_add(1);
        let next_seq = guard.seq;
        let entry = guard.entries.get_mut(&key)?;
        entry.last_used_seq = next_seq;
        Some(entry.value.clone())
    }

    pub fn put_static_title(
        &self,
        media_type: RequestMediaKind,
        tmdb_id: u64,
        meta: StaticTitleMeta,
    ) {
        self.put_static_title_with_cap(media_type, tmdb_id, meta, STATIC_TITLE_MAX_ENTRIES);
    }

    fn put_static_title_with_cap(
        &self,
        media_type: RequestMediaKind,
        tmdb_id: u64,
        meta: StaticTitleMeta,
        max_entries: usize,
    ) {
        let now = Instant::now();
        let key = (media_type, tmdb_id);
        let mut guard = self.static_titles.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .entries
            .retain(|_, e| now.duration_since(e.inserted_at) < STATIC_TITLE_TTL);
        if guard.entries.len() >= max_entries && !guard.entries.contains_key(&key) {
            if let Some(victim) = guard
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used_seq)
                .map(|(k, _)| *k)
            {
                guard.entries.remove(&victim);
            }
        }
        guard.seq = guard.seq.wrapping_add(1);
        let seq = guard.seq;
        guard.entries.insert(
            key,
            LruEntry {
                value: meta,
                inserted_at: now,
                last_used_seq: seq,
            },
        );
    }

    pub fn invalidate_static_title(&self, media_type: RequestMediaKind, tmdb_id: u64) {
        let mut guard = self.static_titles.lock().unwrap_or_else(|e| e.into_inner());
        guard.entries.remove(&(media_type, tmdb_id));
    }

    // ---- GlobalFeatures ----

    pub fn get_global_features(&self) -> Option<CachedGlobalFeatures> {
        let guard = self
            .global_features
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (inserted_at, ref features) = guard.entry.as_ref()?;
        if inserted_at.elapsed() < GLOBAL_FEATURES_TTL {
            Some(features.clone())
        } else {
            None
        }
    }

    pub fn put_global_features(&self, features: CachedGlobalFeatures) {
        let mut guard = self
            .global_features
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.entry = Some((Instant::now(), features));
    }

    pub fn invalidate_global_features(&self) {
        let mut guard = self
            .global_features
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.entry = None;
    }

    // ---- SessionBootstrapCache ----

    pub fn bootstrap_generation(&self) -> u64 {
        self.bootstrap_gen.load(Ordering::Acquire)
    }

    pub fn get_session_bootstrap(&self, token_hash: &str) -> Option<RequestBootstrapResponse> {
        let now = Instant::now();
        let mut guard = self
            .session_bootstrap
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let expired = guard
            .entries
            .get(token_hash)
            .is_some_and(|e| now.duration_since(e.inserted_at) >= SESSION_BOOTSTRAP_TTL);
        if expired {
            guard.entries.remove(token_hash);
            return None;
        }
        guard.seq = guard.seq.wrapping_add(1);
        let next_seq = guard.seq;
        let entry = guard.entries.get_mut(token_hash)?;
        entry.last_used_seq = next_seq;
        Some(entry.value.clone())
    }

    pub fn put_session_bootstrap(&self, token_hash: &str, response: RequestBootstrapResponse) {
        let mut guard = self
            .session_bootstrap
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        insert_session_bootstrap_locked(&mut guard, token_hash, response);
    }

    /// Inserts `response` for `token_hash` only if the bootstrap cache generation still equals
    /// `expected_gen`. Prevents an in-flight `/bootstrap` upstream read from repopulating stale
    /// data after a concurrent mutation, reconnect, disconnect, or webhook invalidation.
    pub fn put_session_bootstrap_if_gen(
        &self,
        token_hash: &str,
        expected_gen: u64,
        response: RequestBootstrapResponse,
    ) -> bool {
        let mut guard = self
            .session_bootstrap
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.bootstrap_gen.load(Ordering::Acquire) != expected_gen {
            return false;
        }
        insert_session_bootstrap_locked(&mut guard, token_hash, response);
        true
    }

    pub fn invalidate_session(&self, token_hash: &str) {
        let mut guard = self
            .session_bootstrap
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.bootstrap_gen.fetch_add(1, Ordering::AcqRel);
        guard.entries.remove(token_hash);
    }

    pub fn invalidate_all_sessions(&self) {
        let mut guard = self
            .session_bootstrap
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.bootstrap_gen.fetch_add(1, Ordering::AcqRel);
        guard.entries.clear();
    }

    // ---- ImageBytesCache ----

    pub fn get_image(&self, size: &str, file: &str) -> Option<CachedImageBytes> {
        let now = Instant::now();
        let key = (size.to_string(), file.to_string());
        let mut guard = self.images.lock().unwrap_or_else(|e| e.into_inner());
        let expired = guard
            .entries
            .get(&key)
            .is_some_and(|e| now.duration_since(e.inserted_at) >= IMAGE_CACHE_TTL);
        if expired {
            if let Some(removed) = guard.entries.remove(&key) {
                guard.total_bytes = guard.total_bytes.saturating_sub(removed.value.bytes.len());
            }
            return None;
        }
        guard.seq = guard.seq.wrapping_add(1);
        let next_seq = guard.seq;
        let entry = guard.entries.get_mut(&key)?;
        entry.last_used_seq = next_seq;
        Some(entry.value.clone())
    }

    pub fn put_image(&self, size: &str, file: &str, content_type: &'static str, bytes: Bytes) {
        self.put_image_with_limits(
            size,
            file,
            content_type,
            bytes,
            IMAGE_CACHE_MAX_ENTRIES,
            IMAGE_CACHE_MAX_TOTAL_BYTES,
        );
    }

    fn put_image_with_limits(
        &self,
        size: &str,
        file: &str,
        content_type: &'static str,
        bytes: Bytes,
        max_entries: usize,
        max_total_bytes: usize,
    ) {
        let new_len = bytes.len();
        if new_len == 0 || new_len > max_total_bytes {
            return;
        }
        let now = Instant::now();
        let key = (size.to_string(), file.to_string());
        let mut guard = self.images.lock().unwrap_or_else(|e| e.into_inner());

        // Prune expired entries while keeping `total_bytes` accurate.
        let mut expired_keys = Vec::new();
        for (k, entry) in &guard.entries {
            if now.duration_since(entry.inserted_at) >= IMAGE_CACHE_TTL {
                expired_keys.push(k.clone());
            }
        }
        for k in expired_keys {
            if let Some(removed) = guard.entries.remove(&k) {
                guard.total_bytes = guard.total_bytes.saturating_sub(removed.value.bytes.len());
            }
        }

        if let Some(prev) = guard.entries.remove(&key) {
            guard.total_bytes = guard.total_bytes.saturating_sub(prev.value.bytes.len());
        }

        while guard.entries.len() >= max_entries
            || guard.total_bytes.saturating_add(new_len) > max_total_bytes
        {
            let Some(victim) = guard
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used_seq)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = guard.entries.remove(&victim) {
                guard.total_bytes = guard.total_bytes.saturating_sub(removed.value.bytes.len());
            }
        }

        guard.seq = guard.seq.wrapping_add(1);
        let seq = guard.seq;
        guard.total_bytes = guard.total_bytes.saturating_add(new_len);
        guard.entries.insert(
            key,
            ImageCacheEntry {
                value: CachedImageBytes {
                    content_type,
                    bytes,
                },
                inserted_at: now,
                last_used_seq: seq,
            },
        );
    }
}

fn insert_session_bootstrap_locked(
    guard: &mut SessionBootstrapInner,
    token_hash: &str,
    response: RequestBootstrapResponse,
) {
    let now = Instant::now();
    guard
        .entries
        .retain(|_, e| now.duration_since(e.inserted_at) < SESSION_BOOTSTRAP_TTL);
    if guard.entries.len() >= SESSION_BOOTSTRAP_MAX_ENTRIES
        && !guard.entries.contains_key(token_hash)
    {
        if let Some(victim) = guard
            .entries
            .iter()
            .min_by_key(|(_, e)| e.last_used_seq)
            .map(|(k, _)| k.clone())
        {
            guard.entries.remove(&victim);
        }
    }
    guard.seq = guard.seq.wrapping_add(1);
    let seq = guard.seq;
    guard.entries.insert(
        token_hash.to_string(),
        LruEntry {
            value: response,
            inserted_at: now,
            last_used_seq: seq,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::{RequestCapabilities, RequestServerFeatures, SeerrStatus};

    #[test]
    fn static_title_lru_evicts_least_recently_used() {
        let cache = RequestsCache::new();
        cache.put_static_title_with_cap(
            RequestMediaKind::Movie,
            1,
            StaticTitleMeta {
                title: "First".to_string(),
                year: Some(2020),
                poster_url: None,
            },
            2,
        );
        cache.put_static_title_with_cap(
            RequestMediaKind::Movie,
            2,
            StaticTitleMeta {
                title: "Second".to_string(),
                year: Some(2021),
                poster_url: None,
            },
            2,
        );
        // Touch ID 1 so ID 2 becomes LRU.
        assert_eq!(
            cache
                .get_static_title(RequestMediaKind::Movie, 1)
                .map(|m| m.title),
            Some("First".to_string())
        );
        cache.put_static_title_with_cap(
            RequestMediaKind::Movie,
            3,
            StaticTitleMeta {
                title: "Third".to_string(),
                year: Some(2022),
                poster_url: None,
            },
            2,
        );
        assert!(cache.get_static_title(RequestMediaKind::Movie, 1).is_some());
        assert!(cache.get_static_title(RequestMediaKind::Movie, 2).is_none());
        assert!(cache.get_static_title(RequestMediaKind::Movie, 3).is_some());
    }

    #[test]
    fn image_cache_enforces_byte_budget_and_lru() {
        let cache = RequestsCache::new();
        let chunk_a = Bytes::from(vec![1u8; 600]);
        let chunk_b = Bytes::from(vec![2u8; 600]);
        let chunk_c = Bytes::from(vec![3u8; 600]);

        cache.put_image_with_limits("w342", "a.jpg", "image/jpeg", chunk_a, 10, 1_200);
        cache.put_image_with_limits("w342", "b.jpg", "image/jpeg", chunk_b, 10, 1_200);
        assert!(cache.get_image("w342", "a.jpg").is_some());
        assert!(cache.get_image("w342", "b.jpg").is_some());

        // Touch `a.jpg` so `b.jpg` is evicted when `c.jpg` exceeds the 1,200-byte cap.
        let _ = cache.get_image("w342", "a.jpg");
        cache.put_image_with_limits("w342", "c.jpg", "image/jpeg", chunk_c, 10, 1_200);

        assert!(cache.get_image("w342", "a.jpg").is_some());
        assert!(cache.get_image("w342", "b.jpg").is_none());
        assert!(cache.get_image("w342", "c.jpg").is_some());
    }

    #[test]
    fn session_bootstrap_cache_isolates_sessions_and_invalidates() {
        let cache = RequestsCache::new();
        let make_resp = |uid: u64| RequestBootstrapResponse {
            status: SeerrStatus {
                configured: true,
                connected: true,
                username: Some(format!("user-{uid}")),
                email: None,
                demo_mode: false,
                proxy_url: "/requests".to_string(),
                public_url: None,
                last_error: None,
            },
            seerr_user_id: Some(uid),
            capabilities: RequestCapabilities::default(),
            quota: None,
            features: RequestServerFeatures::default(),
            counts: None,
        };

        cache.put_session_bootstrap("hash-a", make_resp(1));
        cache.put_session_bootstrap("hash-b", make_resp(2));
        assert_eq!(
            cache
                .get_session_bootstrap("hash-a")
                .and_then(|r| r.seerr_user_id),
            Some(1)
        );
        assert_eq!(
            cache
                .get_session_bootstrap("hash-b")
                .and_then(|r| r.seerr_user_id),
            Some(2)
        );

        cache.invalidate_session("hash-a");
        assert!(cache.get_session_bootstrap("hash-a").is_none());
        assert!(cache.get_session_bootstrap("hash-b").is_some());

        cache.invalidate_all_sessions();
        assert!(cache.get_session_bootstrap("hash-b").is_none());
    }

    #[test]
    fn session_bootstrap_generation_guard_drops_stale_writes() {
        let cache = RequestsCache::new();
        let make_resp = |uid: u64| RequestBootstrapResponse {
            status: SeerrStatus {
                configured: true,
                connected: true,
                username: Some(format!("user-{uid}")),
                email: None,
                demo_mode: false,
                proxy_url: "/requests".to_string(),
                public_url: None,
                last_error: None,
            },
            seerr_user_id: Some(uid),
            capabilities: RequestCapabilities::default(),
            quota: None,
            features: RequestServerFeatures::default(),
            counts: None,
        };

        let gen0 = cache.bootstrap_generation();
        assert!(cache.put_session_bootstrap_if_gen("hash-a", gen0, make_resp(1)));
        assert_eq!(
            cache
                .get_session_bootstrap("hash-a")
                .and_then(|r| r.seerr_user_id),
            Some(1)
        );

        // Concurrent single-session invalidation bumps generation and rejects stale put.
        cache.invalidate_session("hash-a");
        let gen1 = cache.bootstrap_generation();
        assert!(gen1 > gen0);
        assert!(!cache.put_session_bootstrap_if_gen("hash-a", gen0, make_resp(99)));
        assert!(cache.get_session_bootstrap("hash-a").is_none());

        // Matching generation succeeds; subsequent invalidate_all_sessions blocks stale writes.
        assert!(cache.put_session_bootstrap_if_gen("hash-a", gen1, make_resp(2)));
        cache.invalidate_all_sessions();
        let gen2 = cache.bootstrap_generation();
        assert!(gen2 > gen1);
        assert!(!cache.put_session_bootstrap_if_gen("hash-a", gen1, make_resp(100)));
        assert!(cache.get_session_bootstrap("hash-a").is_none());
    }
}
