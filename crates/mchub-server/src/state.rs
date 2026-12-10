use crate::chat::ChatHub;
use crate::config::Config;
use crate::crypto::Crypto;
use crate::db::Db;
use anyhow::Context;
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_KEYS: usize = 4096;

#[derive(Clone)]
pub struct LoginRateLimiter {
    max_attempts: usize,
    window: Duration,
    entries: Arc<Mutex<HashMap<String, VecDeque<Instant>>>>,
}

impl LoginRateLimiter {
    pub fn new(max_attempts: usize, window: Duration) -> Self {
        Self {
            max_attempts: max_attempts.max(1),
            window,
            entries: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn check_and_record(&self, key: &str) -> Result<(), u64> {
        let now = Instant::now();
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());

        if guard.len() >= MAX_KEYS && !guard.contains_key(key) {
            guard.retain(|_, timestamps| {
                while let Some(&front) = timestamps.front() {
                    if now.duration_since(front) >= self.window {
                        timestamps.pop_front();
                    } else {
                        break;
                    }
                }
                !timestamps.is_empty()
            });

            if guard.len() >= MAX_KEYS {
                if let Some(oldest_key) = guard
                    .iter()
                    .min_by_key(|(_, q)| q.back().copied().unwrap_or(now))
                    .map(|(k, _)| k.clone())
                {
                    guard.remove(&oldest_key);
                }
            }
        }

        let queue = guard.entry(key.to_string()).or_default();
        while let Some(&front) = queue.front() {
            if now.duration_since(front) >= self.window {
                queue.pop_front();
            } else {
                break;
            }
        }

        if queue.len() >= self.max_attempts {
            let oldest = *queue.front().unwrap_or(&now);
            let remaining = self.window.saturating_sub(now.duration_since(oldest));
            let retry_after = remaining.as_secs().max(1);
            return Err(retry_after);
        }

        queue.push_back(now);
        Ok(())
    }
}

type UpcomingEntry = (Instant, Vec<mchub_models::UpcomingDrop>);

#[derive(Clone, Default)]
pub struct UpcomingCache {
    inner: Arc<Mutex<Option<UpcomingEntry>>>,
}

impl UpcomingCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_fresh(&self, ttl: Duration) -> Option<Vec<mchub_models::UpcomingDrop>> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (fetched_at, items) = guard.as_ref()?;
        if fetched_at.elapsed() < ttl {
            Some(items.clone())
        } else {
            None
        }
    }

    pub fn set(&self, items: Vec<mchub_models::UpcomingDrop>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some((Instant::now(), items));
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
        if let Ok(mut guard) = self.entries.lock() {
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
        }
        token
    }

    /// Consumes a cached snapshot token only when unexpired and owned by `user_id`.
    pub fn take_for_user(
        &self,
        token: &str,
        user_id: &str,
    ) -> Option<mchub_models::PlaybackSnapshot> {
        let now = std::time::Instant::now();
        let mut guard = self.entries.lock().ok()?;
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
    response: mchub_models::MediaHomeResponse,
}

#[derive(Clone, Default)]
pub struct MediaHomeCache {
    entries: Arc<Mutex<HashMap<String, CachedMediaHomeEntry>>>,
}

impl MediaHomeCache {
    pub const TTL: Duration = Duration::from_secs(20);
    const MAX_ENTRIES: usize = 256;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_fresh(&self, user_id: &str) -> Option<mchub_models::MediaHomeResponse> {
        let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.get(user_id)?;
        if entry.fetched_at.elapsed() < Self::TTL {
            Some(entry.response.clone())
        } else {
            None
        }
    }

    pub fn set(&self, user_id: &str, response: mchub_models::MediaHomeResponse) {
        let now = Instant::now();
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, entry| now.duration_since(entry.fetched_at) < Self::TTL);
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

    pub fn invalidate_all(&self) {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }
}

pub struct AppState {
    pub config: Config,
    pub db: Db,
    pub crypto: Crypto,
    pub http: reqwest::Client,
    pub proxy_http: reqwest::Client,
    pub chat: ChatHub,
    pub login_limiter: LoginRateLimiter,
    pub chat_limiter: LoginRateLimiter,
    pub issue_limiter: LoginRateLimiter,
    pub issue_severity_limiter: LoginRateLimiter,
    pub screenshot_limiter: LoginRateLimiter,
    pub snapshot_cache: PlaybackSnapshotCache,
    pub upcoming_cache: UpcomingCache,
    pub media_home_cache: MediaHomeCache,
    pub just_added_batcher: Arc<crate::ingest::JustAddedBatcher>,
}

impl AppState {
    pub fn new(config: Config) -> anyhow::Result<Arc<Self>> {
        fs::create_dir_all(&config.data_dir).with_context(|| {
            format!(
                "Failed to create data directory {}",
                config.data_dir.display()
            )
        })?;
        crate::db::tighten_dir_permissions(&config.data_dir);

        let crypto = Crypto::from_config(&config.data_dir, config.session_secret.as_deref())?;
        let db_path = config.data_dir.join("mchub.sqlite");
        let db = Db::open(&db_path)?;
        if config.demo_mode {
            db.seed_demo_data()?;
        }

        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("McHub/0.1")
            .build()
            .context("Failed to build HTTP client")?;

        let proxy_http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("McHub/0.1")
            .build()
            .context("Failed to build proxy HTTP client")?;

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

        Ok(Arc::new(Self {
            config,
            db,
            crypto,
            http,
            proxy_http,
            chat: ChatHub::new(),
            login_limiter: LoginRateLimiter::new(10, Duration::from_secs(60)),
            chat_limiter,
            issue_limiter,
            issue_severity_limiter: LoginRateLimiter::new(4, Duration::from_secs(300)),
            screenshot_limiter: LoginRateLimiter::new(6, Duration::from_secs(60)),
            snapshot_cache: PlaybackSnapshotCache::new(),
            upcoming_cache: UpcomingCache::new(),
            media_home_cache: MediaHomeCache::new(),
            just_added_batcher,
        }))
    }
}
