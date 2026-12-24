//! Tube service container wired into [`AppState`]: the shared [`YouTubeEngine`], the
//! ephemeral caches, per-user stores, the cookie-session fast path ([`TubeAuthCache`] /
//! [`TubeAuthUser`]), the 3-level streaming semaphore ([`TubeStreamGuard`]), the cross-channel
//! RSS circuit breaker, and the native "Save to Jellyfin" downloader.

use super::account::TubeAccountStore;
use super::archive::{
    sanitize_path_component, TubeArchiveDownloader, TubeArchiveStore,
    TUBE_ARCHIVE_MAX_GLOBAL_CONCURRENT,
};
use super::cache::{ThumbDiskCache, TubeCache};
use super::classify::ImportClassifier;
use super::dearrow::BrandingClient;
use super::extras::ExtrasFlights;
use super::for_you::ForYouCache;
use super::hls::HlsHub;
use super::images::ImageProxy;
use super::live::LiveHub;
use super::media_cache::{MediaCache, MediaFetchError};
use super::pages::TubePages;
use super::party::TubePartyHub;
use super::pot_helper::PotHelperStatus;
use super::prefetch::Prefetches;
use super::ranges::{open_range, EngineUpstream, MediaFile, Patience, RangeUpstream};
use super::relay::Relay;
use super::sponsorblock::SponsorBlockClient;
use super::{demo, now_unix};
use crate::auth::{extract_session_token_ref, AuthUser};
use crate::config::{Config, TubeConfig};
use crate::crypto::Crypto;
use crate::db::Db;
use crate::error::{ApiError, ApiResult};
use crate::state::{AppState, LoginRateLimiter};
use anyhow::Context;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, TimeZone, Utc};
use futures::future::BoxFuture;
use futures::StreamExt;
use mchub_models::{ApiErrorResponse, TubeArchiveJob, UserSummary};
use mchub_youtube::{
    ClientProfile, EgressFamily, JscMode, Lane, MediaFormat, YouTubeEngine, YouTubeEngineConfig,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};

// =============================================================================================
// TubeAuthCache ("AuthLite")
// =============================================================================================

/// How long a validated session stays in the tube fast-path cache.
pub const TUBE_AUTH_CACHE_TTL: Duration = Duration::from_secs(60);
/// Upper bound on cached sessions.
pub const TUBE_AUTH_CACHE_MAX: usize = 8192;

/// Minimal validated session view used by high-frequency tube routes (media ranges, images).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthLite {
    pub user_id: String,
    pub tube_enabled: bool,
    pub expires_at_unix: i64,
    pub user: UserSummary,
}

struct AuthLiteEntry {
    lite: AuthLite,
    cached_at: Instant,
    /// `AppState::auth_session_cache` generation observed before the session was loaded: any
    /// core session/user/ban invalidation since then forces a full revalidation.
    auth_generation: u64,
}

/// Bounded 60-second cache `token_hash -> AuthLite`. Only successful validations are cached;
/// every hit re-checks both the TTL and the session's own `expires_at`.
#[derive(Default)]
pub struct TubeAuthCache {
    entries: RwLock<HashMap<String, AuthLiteEntry>>,
    generation: AtomicU64,
}

impl TubeAuthCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bumped by every eviction so in-flight fills cannot resurrect evicted state.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn len(&self) -> usize {
        self.entries.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the cached session when it is younger than the TTL, the session itself has
    /// not expired, and no core auth invalidation happened since it was cached.
    pub fn get(&self, token_hash: &str, current_auth_generation: u64) -> Option<AuthLite> {
        let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
        let entry = guard.get(token_hash)?;
        let fresh = entry.cached_at.elapsed() < TUBE_AUTH_CACHE_TTL
            && now_unix() < entry.lite.expires_at_unix
            && entry.auth_generation == current_auth_generation;
        fresh.then(|| entry.lite.clone())
    }

    /// Caches a successful validation unless an eviction happened after `expected_generation`
    /// was read (prevents a slow fill from racing a logout / admin toggle).
    pub fn insert_if_generation(
        &self,
        token_hash: String,
        lite: AuthLite,
        expected_generation: u64,
        auth_generation: u64,
    ) {
        if now_unix() >= lite.expires_at_unix {
            return;
        }
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        if self.generation.load(Ordering::Acquire) != expected_generation {
            return;
        }
        if guard.len() >= TUBE_AUTH_CACHE_MAX && !guard.contains_key(&token_hash) {
            let now = now_unix();
            guard.retain(|_, e| {
                e.cached_at.elapsed() < TUBE_AUTH_CACHE_TTL && now < e.lite.expires_at_unix
            });
            if guard.len() >= TUBE_AUTH_CACHE_MAX {
                if let Some(oldest) = guard
                    .iter()
                    .min_by_key(|(_, e)| e.cached_at)
                    .map(|(k, _)| k.clone())
                {
                    guard.remove(&oldest);
                }
            }
        }
        guard.insert(
            token_hash,
            AuthLiteEntry {
                lite,
                cached_at: Instant::now(),
                auth_generation,
            },
        );
    }

    /// Drops one session (logout / session revocation).
    pub fn evict_session(&self, token_hash: &str) {
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        self.generation.fetch_add(1, Ordering::AcqRel);
        guard.remove(token_hash);
    }

    /// Drops every session of a user (admin access toggle, ban, account deletion).
    pub fn evict_user(&self, user_id: &str) {
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        self.generation.fetch_add(1, Ordering::AcqRel);
        guard.retain(|_, e| e.lite.user_id != user_id);
    }

    pub fn clear(&self) {
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        self.generation.fetch_add(1, Ordering::AcqRel);
        guard.clear();
    }
}

/// Authenticated, tube-enabled viewer. Rejections: `401` without a valid session, `503` when
/// `TUBE_ENABLED=false`, `403` when an admin disabled tube access for this user.
#[derive(Clone, Debug)]
pub struct TubeAuthUser {
    pub user_id: String,
    pub token_hash: String,
    pub user: UserSummary,
}

impl TubeAuthUser {
    /// Stable per-session key for the stream guard (never the raw token).
    pub fn session_key(&self) -> &str {
        &self.token_hash
    }
}

fn tube_disabled_error() -> ApiError {
    ApiError::with_code(
        StatusCode::SERVICE_UNAVAILABLE,
        "tube_disabled",
        "YouTube is disabled on this server",
    )
}

fn tube_forbidden_error() -> ApiError {
    ApiError::with_code(
        StatusCode::FORBIDDEN,
        "tube_access_disabled",
        "YouTube access has been disabled for your account",
    )
}

impl FromRequestParts<Arc<AppState>> for TubeAuthUser {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        let raw_token = extract_session_token_ref(&parts.headers)
            .ok_or_else(|| ApiError::Unauthorized("Authentication required".into()))?;
        if !state.config.tube.enabled {
            return Err(tube_disabled_error());
        }
        let token_hash = Crypto::hash_token(raw_token);
        let cache = &state.tube.auth_cache;
        let auth_generation = state.auth_session_cache.generation();
        if let Some(lite) = cache.get(&token_hash, auth_generation) {
            if !lite.tube_enabled {
                return Err(tube_forbidden_error());
            }
            return Ok(Self {
                user_id: lite.user_id,
                token_hash,
                user: lite.user,
            });
        }

        let tube_generation = cache.generation();
        let auth = AuthUser::from_request_parts(parts, state).await?;
        let db = state.db.clone();
        let uid = auth.session.user.id.clone();
        let tube_enabled = tokio::task::spawn_blocking(move || db.is_user_tube_enabled(&uid))
            .await
            .map_err(|e| ApiError::Internal(format!("Tube auth task failed: {e}")))??;
        if let Ok(expires) = DateTime::parse_from_rfc3339(&auth.session.expires_at) {
            cache.insert_if_generation(
                token_hash.clone(),
                AuthLite {
                    user_id: auth.session.user.id.clone(),
                    tube_enabled,
                    expires_at_unix: expires.timestamp(),
                    user: auth.session.user.clone(),
                },
                tube_generation,
                auth_generation,
            );
        }
        if !tube_enabled {
            return Err(tube_forbidden_error());
        }
        Ok(Self {
            user_id: auth.session.user.id.clone(),
            token_hash,
            user: auth.session.user,
        })
    }
}

// =============================================================================================
// TubeStreamGuard
// =============================================================================================

/// How long a media request waits for a streaming slot before `503 Retry-After: 2`.
pub const TUBE_STREAM_WAIT: Duration = Duration::from_secs(4);

struct StreamGuardInner {
    global: Arc<Semaphore>,
    global_max: usize,
    per_user_max: usize,
    per_session_max: usize,
    users: Mutex<HashMap<String, Arc<Semaphore>>>,
    sessions: Mutex<HashMap<String, Arc<Semaphore>>>,
    wait: Duration,
}

impl StreamGuardInner {
    fn semaphore_for(
        map: &Mutex<HashMap<String, Arc<Semaphore>>>,
        key: &str,
        max: usize,
    ) -> Arc<Semaphore> {
        let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(Semaphore::new(max)))
            .clone()
    }

    /// Removes per-key semaphores nobody holds or waits on (only the map's own reference).
    fn release_idle(&self, user_key: &str, session_key: &str) {
        for (map, key) in [(&self.users, user_key), (&self.sessions, session_key)] {
            let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
            if guard
                .get(key)
                .is_some_and(|sem| Arc::strong_count(sem) == 1)
            {
                guard.remove(key);
            }
        }
    }
}

/// 3-level streaming concurrency limiter (per session, per user, global).
#[derive(Clone)]
pub struct TubeStreamGuard {
    inner: Arc<StreamGuardInner>,
}

/// Held for the lifetime of one proxied media response body.
pub struct TubeStreamPermit {
    inner: Arc<StreamGuardInner>,
    user_key: String,
    session_key: String,
    permits: Option<(
        OwnedSemaphorePermit,
        OwnedSemaphorePermit,
        OwnedSemaphorePermit,
    )>,
}

impl std::fmt::Debug for TubeStreamPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TubeStreamPermit").finish_non_exhaustive()
    }
}

impl Drop for TubeStreamPermit {
    fn drop(&mut self) {
        drop(self.permits.take());
        self.inner.release_idle(&self.user_key, &self.session_key);
    }
}

/// Every streaming slot stayed busy for [`TUBE_STREAM_WAIT`]: `503` + `Retry-After: 2`.
#[derive(Debug, Clone, Copy)]
pub struct TubeStreamBusy;

impl IntoResponse for TubeStreamBusy {
    fn into_response(self) -> Response {
        let mut resp = (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ApiErrorResponse {
                error: "Too many concurrent YouTube streams; retry shortly".into(),
                code: "tube_streams_busy".into(),
            }),
        )
            .into_response();
        resp.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("2"));
        resp
    }
}

impl TubeStreamGuard {
    pub fn new(per_session: usize, per_user: usize, global: usize) -> Self {
        Self::with_wait(per_session, per_user, global, TUBE_STREAM_WAIT)
    }

    pub fn with_wait(per_session: usize, per_user: usize, global: usize, wait: Duration) -> Self {
        let global = global.max(1);
        Self {
            inner: Arc::new(StreamGuardInner {
                global: Arc::new(Semaphore::new(global)),
                global_max: global,
                per_user_max: per_user.max(1),
                per_session_max: per_session.max(1),
                users: Mutex::new(HashMap::new()),
                sessions: Mutex::new(HashMap::new()),
                wait,
            }),
        }
    }

    pub fn from_config(cfg: &TubeConfig) -> Self {
        Self::new(
            cfg.max_streams_per_session,
            cfg.max_streams_per_user,
            cfg.max_streams_global,
        )
    }

    /// Streams currently holding a global slot.
    pub fn active_count(&self) -> usize {
        self.inner
            .global_max
            .saturating_sub(self.inner.global.available_permits())
    }

    /// Acquires session, user and global slots (in that fixed order), waiting at most
    /// [`TUBE_STREAM_WAIT`] in total.
    pub async fn acquire(
        &self,
        user_id: &str,
        session_key: &str,
    ) -> Result<TubeStreamPermit, TubeStreamBusy> {
        let inner = &self.inner;
        let session_sem =
            StreamGuardInner::semaphore_for(&inner.sessions, session_key, inner.per_session_max);
        let user_sem = StreamGuardInner::semaphore_for(&inner.users, user_id, inner.per_user_max);
        let global_sem = inner.global.clone();
        let acquire_all = async move {
            let session = session_sem.acquire_owned().await.ok()?;
            let user = user_sem.acquire_owned().await.ok()?;
            let global = global_sem.acquire_owned().await.ok()?;
            Some((session, user, global))
        };
        match tokio::time::timeout(inner.wait, acquire_all).await {
            Ok(Some(permits)) => Ok(TubeStreamPermit {
                inner: Arc::clone(inner),
                user_key: user_id.to_string(),
                session_key: session_key.to_string(),
                permits: Some(permits),
            }),
            _ => {
                inner.release_idle(user_id, session_key);
                Err(TubeStreamBusy)
            }
        }
    }
}

// =============================================================================================
// Cross-channel RSS circuit breaker
// =============================================================================================

/// Rolling sample window considered by the error-rate rule.
pub const RSS_BREAKER_WINDOW: usize = 20;
/// Minimum samples before the error-rate rule applies.
pub const RSS_BREAKER_MIN_SAMPLES: usize = 8;
/// Error rate (strictly greater) that opens the breaker.
pub const RSS_BREAKER_ERROR_RATE: f64 = 0.6;
/// Consecutive failures across this many distinct channels open the breaker.
pub const RSS_BREAKER_DISTINCT_FAILURES: usize = 5;
/// How long an open breaker routes polls to InnerTube instead of RSS.
pub const RSS_BREAKER_OPEN_FOR: Duration = Duration::from_secs(45 * 60);
const RSS_SAMPLE_MAX_AGE: Duration = Duration::from_secs(30 * 60);

/// Tracks the rolling cross-channel RSS error rate. YouTube's feed endpoint intermittently
/// answers 5xx for every channel at once; while open, pollers fall back to channel browse.
#[derive(Debug, Default)]
pub struct RssBreakerState {
    samples: VecDeque<(Instant, bool)>,
    consecutive_failed_channels: HashSet<String>,
    open_until: Option<Instant>,
    open_until_wall: Option<DateTime<Utc>>,
    trips: u32,
}

impl RssBreakerState {
    pub fn is_open(&self, now: Instant) -> bool {
        self.open_until.is_some_and(|until| now < until)
    }

    pub fn open_until_iso(&self, now: Instant) -> Option<String> {
        if self.is_open(now) {
            self.open_until_wall
                .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        } else {
            None
        }
    }

    pub fn trips(&self) -> u32 {
        self.trips
    }

    /// Clears the RSS breaker immediately. Returns `true` if it was open.
    pub fn reset(&mut self, now: Instant) -> bool {
        let was_open = self.is_open(now);
        self.samples.clear();
        self.consecutive_failed_channels.clear();
        self.open_until = None;
        self.open_until_wall = None;
        was_open
    }

    /// Records one RSS poll result; returns `true` when this result tripped the breaker open.
    pub fn record(&mut self, channel_id: &str, ok: bool, now: Instant) -> bool {
        if self.is_open(now) {
            return false;
        }
        while self
            .samples
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) > RSS_SAMPLE_MAX_AGE)
        {
            self.samples.pop_front();
        }
        self.samples.push_back((now, ok));
        while self.samples.len() > RSS_BREAKER_WINDOW {
            self.samples.pop_front();
        }
        if ok {
            self.consecutive_failed_channels.clear();
            return false;
        }
        self.consecutive_failed_channels
            .insert(channel_id.to_string());
        let failures = self.samples.iter().filter(|(_, ok)| !ok).count();
        let error_rate = failures as f64 / self.samples.len().max(1) as f64;
        let trip = self.consecutive_failed_channels.len() >= RSS_BREAKER_DISTINCT_FAILURES
            || (self.samples.len() >= RSS_BREAKER_MIN_SAMPLES
                && error_rate > RSS_BREAKER_ERROR_RATE);
        if trip {
            self.open_until = Some(now + RSS_BREAKER_OPEN_FOR);
            self.open_until_wall = Some(
                Utc::now()
                    + chrono::Duration::from_std(RSS_BREAKER_OPEN_FOR)
                        .unwrap_or_else(|_| chrono::Duration::minutes(45)),
            );
            self.trips = self.trips.saturating_add(1);
            self.samples.clear();
            self.consecutive_failed_channels.clear();
        }
        trip
    }
}

// =============================================================================================
// Re-minted format cache
// =============================================================================================

const REMINT_CACHE_MAX: usize = 1024;
const REMINT_MIN_LIFETIME_SECS: i64 = 120;

/// Formats re-minted by a *different* client than the one sealed into the stream token (the
/// engine's own player cache is keyed by the original client, so these would otherwise be
/// re-extracted on every range request).
#[derive(Default)]
pub struct FormatRemintCache {
    entries: Mutex<HashMap<String, (MediaFormat, ClientProfile, Instant)>>,
    /// `(video, client)` to the other client that last re-minted one of its formats. That
    /// extraction holds fresh URLs of all the other formats too.
    stand_ins: Mutex<HashMap<(String, String), (String, Instant)>>,
}

impl FormatRemintCache {
    fn key(video_id: &str, client: &str, itag: u32, xtags_hash: &str) -> String {
        format!("{video_id}\0{client}\0{itag}\0{xtags_hash}")
    }

    pub fn get(
        &self,
        video_id: &str,
        client: &str,
        itag: u32,
        xtags_hash: &str,
    ) -> Option<(MediaFormat, ClientProfile)> {
        let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let (fmt, profile, _) = guard.get(&Self::key(video_id, client, itag, xtags_hash))?;
        let fresh = fmt
            .url_expiry()
            .is_none_or(|exp| exp > now_unix() + REMINT_MIN_LIFETIME_SECS);
        fresh.then(|| (fmt.clone(), profile.clone()))
    }

    pub fn put(
        &self,
        video_id: &str,
        client: &str,
        itag: u32,
        xtags_hash: &str,
        format: MediaFormat,
        profile: ClientProfile,
    ) {
        self.note_stand_in(video_id, client, &profile.key);
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= REMINT_CACHE_MAX {
            let now = now_unix();
            guard.retain(|_, (f, _, _)| {
                f.url_expiry()
                    .is_none_or(|exp| exp > now + REMINT_MIN_LIFETIME_SECS)
            });
            if guard.len() >= REMINT_CACHE_MAX {
                if let Some(oldest) = guard
                    .iter()
                    .min_by_key(|(_, (_, _, at))| *at)
                    .map(|(k, _)| k.clone())
                {
                    guard.remove(&oldest);
                }
            }
        }
        guard.insert(
            Self::key(video_id, client, itag, xtags_hash),
            (format, profile, Instant::now()),
        );
    }

    fn note_stand_in(&self, video_id: &str, client: &str, minted_by: &str) {
        let key = (video_id.to_string(), client.to_string());
        let mut guard = self.stand_ins.lock().unwrap_or_else(|e| e.into_inner());
        if minted_by == client {
            guard.remove(&key);
            return;
        }
        if guard.len() >= REMINT_CACHE_MAX && !guard.contains_key(&key) {
            if let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, (_, at))| *at)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest);
            }
        }
        guard.insert(key, (minted_by.to_string(), Instant::now()));
    }

    /// The client that took over `video_id` from `client`, if any did.
    pub fn stand_in(&self, video_id: &str, client: &str) -> Option<String> {
        self.stand_ins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(video_id.to_string(), client.to_string()))
            .map(|(other, _)| other.clone())
    }

    pub fn len(&self) -> usize {
        self.entries.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

// =============================================================================================
// TubeService
// =============================================================================================

/// Maximum single-file size the native archive downloader accepts.
pub const TUBE_ARCHIVE_MAX_BYTES: u64 = 16 * 1024 * 1024 * 1024;

/// Every long-lived tube component, shared through `AppState::tube`.
pub struct TubeService {
    pub engine: YouTubeEngine,
    pub pot_helper: PotHelperStatus,
    pub cache: TubeCache,
    pub thumbs: ThumbDiskCache,
    pub images: ImageProxy,
    /// Recent answers for search, channel, playlist and comment pages.
    pub pages: TubePages,
    pub account: TubeAccountStore,
    pub sponsorblock: SponsorBlockClient,
    pub branding: BrandingClient,
    pub extras: ExtrasFlights,
    pub prefetches: Prefetches,
    pub party: TubePartyHub,
    pub archive: TubeArchiveStore,
    pub import_classifier: ImportClassifier,
    pub for_you: ForYouCache,
    pub auth_cache: TubeAuthCache,
    pub stream_guard: TubeStreamGuard,
    pub rss_breaker: Arc<Mutex<RssBreakerState>>,
    pub feed_refresh_limiter: LoginRateLimiter,
    pub search_limiter: LoginRateLimiter,
    /// The page asks at most once for each list it shows, so nobody gets near this.
    pub branding_limiter: LoginRateLimiter,
    /// Videos opened that nobody had opened lately.
    pub extraction_limiter: LoginRateLimiter,
    pub sponsorblock_write_limiter: LoginRateLimiter,
    pub archive_slots: Arc<Semaphore>,
    /// Media bytes shared between viewers, rewinds and read-ahead.
    pub media: MediaCache,
    /// Serves the video files through `media`.
    pub relay: Relay,
    media_upstream: Arc<dyn RangeUpstream>,
    pub live: LiveHub,
    pub hls: HlsHub,
    pub demo_mode: bool,
    shutdown_tx: watch::Sender<bool>,
}

impl std::fmt::Debug for TubeService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TubeService")
            .field("engine", &self.engine)
            .field("demo_mode", &self.demo_mode)
            .finish_non_exhaustive()
    }
}

/// Maps `TubeConfig` onto the engine configuration.
pub fn engine_config(cfg: &TubeConfig) -> YouTubeEngineConfig {
    YouTubeEngineConfig {
        egress_family: EgressFamily::parse(&cfg.egress_family),
        clients: cfg.clients.clone(),
        clients_override_file: cfg.clients_override_file.clone(),
        jsc_mode: JscMode::parse(&cfg.jsc_mode),
        jsc_worker_exe: None,
        pot_provider_url: cfg.pot_provider_url.clone(),
        pot_allow_remote: cfg.pot_allow_remote,
        innertube_rps: cfg.innertube_rps,
        background_rps: cfg.background_rps,
        max_height: cfg.max_height,
        hl: cfg.hl.clone(),
        gl: cfg.gl.clone(),
        ..YouTubeEngineConfig::default()
    }
}

fn build_engine(cfg: &TubeConfig) -> anyhow::Result<YouTubeEngine> {
    let engine_cfg = engine_config(cfg);
    match YouTubeEngine::new(engine_cfg.clone()) {
        Ok(engine) => Ok(engine),
        Err(err) if engine_cfg.jsc_mode != JscMode::Off => {
            tracing::error!(
                error = %err,
                "Failed to initialise the YouTube engine; retrying with the JS solver disabled"
            );
            YouTubeEngine::new(YouTubeEngineConfig {
                jsc_mode: JscMode::Off,
                ..engine_cfg
            })
            .map_err(|e| anyhow::anyhow!("Failed to initialise the YouTube engine: {e}"))
        }
        Err(err) => Err(anyhow::anyhow!(
            "Failed to initialise the YouTube engine: {err}"
        )),
    }
}

/// A persisted visitor session older than this is not worth picking up again.
const VISITOR_MAX_AGE_SECS: i64 = 23 * 3_600;

/// Seeds `visitorData` from `tube-cache.sqlite` and persists every rotation back to it.
fn wire_visitor_session(engine: &YouTubeEngine, cache: &TubeCache) {
    match cache.get_visitor_data(VISITOR_MAX_AGE_SECS, now_unix()) {
        Ok(Some((data, updated_at))) => {
            if let Some(at) = Utc.timestamp_opt(updated_at, 0).single() {
                engine.visitor_session().seed_visitor_data(&data, at);
            }
        }
        Ok(None) => {}
        Err(err) => tracing::debug!(error = %err, "Failed to read persisted visitorData"),
    }
    let persist_cache = cache.clone();
    engine.visitor_session().set_persist_callback(Arc::new(
        move |visitor_data: &str, at: DateTime<Utc>| {
            let cache = persist_cache.clone();
            let visitor_data = visitor_data.to_string();
            let ts = at.timestamp();
            let write = move || {
                if let Err(err) = cache.set_visitor_data(&visitor_data, ts) {
                    tracing::debug!(error = %err, "Failed to persist visitorData");
                }
            };
            match tokio::runtime::Handle::try_current() {
                Ok(handle) => {
                    handle.spawn_blocking(write);
                }
                Err(_) => write(),
            }
        },
    ));
}

impl TubeService {
    /// Builds every component around one engine: `engine`, or without it the one `config` asks
    /// for. Performs no network I/O. The PO-token helper is only looked up here:
    /// `pot_helper::run_pot_helper` starts it.
    pub fn new(
        config: &Config,
        db: Db,
        crypto: Crypto,
        http: reqwest::Client,
        engine: Option<YouTubeEngine>,
    ) -> anyhow::Result<Self> {
        let tube_cfg = &config.tube;
        let cache = TubeCache::open(&config.data_dir)
            .context("Failed to open tube cache")?
            .with_poll_minutes(tube_cfg.feed_poll_minutes);
        let thumbs = ThumbDiskCache::open(&config.data_dir)
            .context("Failed to open tube thumbnail cache")?;
        let pot_helper = PotHelperStatus::detect(config);
        let engine = match engine {
            Some(engine) => engine,
            None => build_engine(&TubeConfig {
                pot_provider_url: pot_helper
                    .ready()
                    .map(|h| h.url())
                    .or_else(|| tube_cfg.pot_provider_url.clone()),
                ..tube_cfg.clone()
            })?,
        };
        wire_visitor_session(&engine, &cache);
        if config.demo_mode {
            if let Err(err) = demo::seed_demo_branding(&cache) {
                tracing::warn!(error = %err, "Failed to seed demo DeArrow branding");
            }
            if let Err(err) = super::for_you::seed_demo(&cache, &crypto) {
                tracing::warn!(error = %err, "Failed to seed demo related videos");
            }
        }
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let media = MediaCache::new(tube_cfg.media_cache_mb.saturating_mul(1024 * 1024));
        let media_upstream: Arc<dyn RangeUpstream> = Arc::new(EngineUpstream::new(engine.clone()));
        let relay = Relay::new(
            media.clone(),
            Arc::clone(&media_upstream),
            tube_cfg.range_chunk_bytes.max(64 * 1024),
            shutdown_rx,
        );
        Ok(Self {
            hls: HlsHub::new(engine.clone(), media.clone()),
            engine,
            pot_helper,
            cache,
            thumbs,
            images: ImageProxy::default(),
            pages: TubePages::default(),
            account: TubeAccountStore::new(db.clone(), crypto.clone()),
            sponsorblock: SponsorBlockClient::from_config(http.clone(), tube_cfg),
            branding: BrandingClient::from_config(http, tube_cfg, crypto),
            extras: ExtrasFlights::default(),
            prefetches: Prefetches::default(),
            party: TubePartyHub::new(),
            archive: TubeArchiveStore::new(db),
            import_classifier: ImportClassifier::default(),
            for_you: ForYouCache::default(),
            auth_cache: TubeAuthCache::new(),
            stream_guard: TubeStreamGuard::from_config(tube_cfg),
            rss_breaker: Arc::new(Mutex::new(RssBreakerState::default())),
            feed_refresh_limiter: LoginRateLimiter::new(1, Duration::from_secs(60)),
            search_limiter: LoginRateLimiter::new(30, Duration::from_secs(60)),
            branding_limiter: LoginRateLimiter::new(120, Duration::from_secs(60)),
            extraction_limiter: LoginRateLimiter::new(60, Duration::from_secs(60)),
            sponsorblock_write_limiter: LoginRateLimiter::new(15, Duration::from_secs(60)),
            archive_slots: Arc::new(Semaphore::new(TUBE_ARCHIVE_MAX_GLOBAL_CONCURRENT)),
            media,
            relay,
            media_upstream,
            live: LiveHub::default(),
            demo_mode: config.demo_mode,
            shutdown_tx,
        })
    }

    /// Receiver flipped to `true` by [`Self::signal_shutdown`].
    pub fn shutdown_rx(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    /// Aborts every in-flight media relay and archive download.
    pub fn signal_shutdown(&self) {
        self.shutdown_tx.send_replace(true);
    }

    pub fn is_shutting_down(&self) -> bool {
        *self.shutdown_tx.borrow()
    }

    pub fn rss_breaker_open(&self) -> bool {
        self.rss_breaker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_open(Instant::now())
    }

    pub fn rss_breaker_until_iso(&self) -> Option<String> {
        self.rss_breaker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .open_until_iso(Instant::now())
    }

    /// Resets the cross-channel RSS breaker. Returns `true` if it was open.
    pub fn reset_rss_breaker(&self) -> bool {
        self.rss_breaker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset(Instant::now())
    }

    /// Human-readable reason when background feed polling is paused to protect playback.
    pub fn feed_poll_paused_reason(&self) -> Option<&'static str> {
        if self.engine.player_under_pressure() {
            Some("Paused while player clients recover from upstream rate-limits or bot checks")
        } else {
            None
        }
    }

    /// Records an RSS poll outcome; returns `true` when it tripped the breaker open.
    pub fn record_rss_result(&self, channel_id: &str, ok: bool) -> bool {
        let tripped = self
            .rss_breaker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record(channel_id, ok, Instant::now());
        if tripped {
            tracing::warn!(
                open_for_mins = RSS_BREAKER_OPEN_FOR.as_secs() / 60,
                "YouTube RSS circuit breaker opened; falling back to channel browse"
            );
        }
        tripped
    }

    /// Removes `user_id` from every watch party and notifies remaining participants
    /// (including any host handoff).
    pub fn leave_all_parties_and_broadcast(&self, chat: &crate::chat::ChatHub, user_id: &str) {
        for room in self.party.leave_all_rooms(user_id) {
            TubePartyHub::broadcast_room_state_to(chat, &room, &[user_id]);
        }
    }

    /// Native archive downloader backed by this engine.
    pub fn archive_downloader(&self, chunk_bytes: u64) -> Arc<dyn TubeArchiveDownloader> {
        Arc::new(EngineArchiveDownloader {
            engine: self.engine.clone(),
            upstream: Arc::clone(&self.media_upstream),
            stream_guard: self.stream_guard.clone(),
            chunk_bytes: chunk_bytes.max(256 * 1024),
            shutdown: self.shutdown_rx(),
        })
    }
}

// =============================================================================================
// Native archive downloader
// =============================================================================================

/// Downloads one stream into `TUBE_ARCHIVE_DIR`.
pub struct EngineArchiveDownloader {
    engine: YouTubeEngine,
    upstream: Arc<dyn RangeUpstream>,
    stream_guard: TubeStreamGuard,
    chunk_bytes: u64,
    shutdown: watch::Receiver<bool>,
}

/// Picks the archived stream: audio-only jobs take the single-file m4a (else best audio);
/// video jobs take the muxed progressive file (complete with audio), else the best adaptive
/// video stream.
pub fn pick_archive_format(
    watch: &mchub_youtube::ExtractedWatch,
    audio_only: bool,
) -> Option<MediaFormat> {
    let selection = &watch.selection;
    if audio_only {
        selection
            .audio_only_m4a
            .clone()
            .or_else(|| selection.audio.first().cloned())
    } else {
        selection
            .progressive
            .clone()
            .or_else(|| selection.video.first().cloned())
            .or_else(|| selection.audio_only_m4a.clone())
    }
}

fn archive_extension(mime: &str) -> &'static str {
    match mime {
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "audio/mp4" => "m4a",
        "audio/webm" => "weba",
        _ => "bin",
    }
}

impl EngineArchiveDownloader {
    async fn run(
        &self,
        job: &TubeArchiveJob,
        target_dir: &Path,
        audio_only: bool,
    ) -> Result<PathBuf, String> {
        let _stream_permit = self
            .stream_guard
            .acquire(&job.user_id, &format!("archive:{}", job.id))
            .await
            .map_err(|_| "Too many active YouTube streams; retry shortly".to_string())?;
        let watch = self
            .engine
            .extract_watch_with(&job.video_id, true, Lane::Background)
            .await
            .map_err(|e| format!("Extraction failed: {e}"))?;
        let format = pick_archive_format(&watch, audio_only)
            .ok_or_else(|| "No downloadable stream is available".to_string())?;
        let stream = MediaFile::of(&job.video_id, &watch.client_profile.key, &format)
            .ok_or_else(|| "Stream size is unknown".to_string())?;
        if stream.len > TUBE_ARCHIVE_MAX_BYTES {
            return Err("Stream is too large to archive".into());
        }
        let name = format!(
            "{} [{}].{}",
            sanitize_path_component(&job.title),
            job.video_id,
            archive_extension(&format.mime_type)
        );
        let final_path = target_dir.join(&name);
        let part_path = target_dir.join(format!(".{name}.part"));
        let mut file = tokio::fs::File::create(&part_path)
            .await
            .map_err(|e| format!("Failed to create archive file: {e}"))?;

        let mut shutdown = self.shutdown.clone();
        let result = tokio::select! {
            biased;
            // An error means the service is gone, which is a shutdown too.
            _ = shutdown.wait_for(|stopping| *stopping) => {
                Err("Server is shutting down".to_string())
            }
            saved = save_stream(&self.upstream, stream, self.chunk_bytes, &mut file) => saved,
        };
        drop(file);

        match result {
            Ok(()) => {
                tokio::fs::rename(&part_path, &final_path)
                    .await
                    .map_err(|e| format!("Failed to finalise archive file: {e}"))?;
                Ok(final_path)
            }
            Err(err) => {
                let _ = tokio::fs::remove_file(&part_path).await;
                Err(err)
            }
        }
    }
}

/// Writes all of `stream` to `file`.
async fn save_stream(
    upstream: &Arc<dyn RangeUpstream>,
    stream: MediaFile,
    chunk_bytes: u64,
    file: &mut tokio::fs::File,
) -> Result<(), String> {
    let failed = |err: MediaFetchError| match err {
        MediaFetchError::Expired => "Stream URL expired and could not be renewed".to_string(),
        other => format!("Download failed: {other}"),
    };
    let whole = (0, stream.len - 1);
    let opened = open_range(
        Arc::clone(upstream),
        stream,
        whole,
        chunk_bytes,
        Patience::ARCHIVE,
    );
    let mut body = opened.await.map_err(failed)?.body;
    while let Some(bytes) = body.next().await {
        file.write_all(&bytes.map_err(failed)?)
            .await
            .map_err(|e| format!("Failed to write archive file: {e}"))?;
    }
    file.flush()
        .await
        .map_err(|e| format!("Failed to flush archive file: {e}"))?;
    file.sync_all()
        .await
        .map_err(|e| format!("Failed to sync archive file: {e}"))
}

impl TubeArchiveDownloader for EngineArchiveDownloader {
    fn download<'a>(
        &'a self,
        job: &'a TubeArchiveJob,
        target_dir: &'a Path,
        audio_only: bool,
    ) -> BoxFuture<'a, Result<PathBuf, String>> {
        Box::pin(self.run(job, target_dir, audio_only))
    }
}

/// Runs a blocking closure (SQLite) on the blocking pool.
pub async fn blocking<T, F>(f: F) -> ApiResult<T>
where
    F: FnOnce() -> ApiResult<T> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(id: &str) -> UserSummary {
        UserSummary {
            id: id.to_string(),
            username: id.to_string(),
            display_name: id.to_string(),
            is_admin: false,
            has_avatar: false,
            avatar_url: None,
        }
    }

    fn lite(id: &str, enabled: bool) -> AuthLite {
        AuthLite {
            user_id: id.to_string(),
            tube_enabled: enabled,
            expires_at_unix: now_unix() + 3_600,
            user: user(id),
        }
    }

    #[test]
    fn auth_cache_hits_evicts_and_rejects_stale_fills() {
        let cache = TubeAuthCache::new();
        let gen = cache.generation();
        cache.insert_if_generation("t1".into(), lite("u1", true), gen, 7);
        assert_eq!(cache.get("t1", 7).map(|l| l.user_id), Some("u1".into()));
        // A core auth invalidation (generation change) forces revalidation.
        assert!(cache.get("t1", 8).is_none());

        cache.evict_session("t1");
        assert!(cache.get("t1", 7).is_none());

        // A fill that started before an eviction is dropped.
        let stale_gen = cache.generation();
        cache.evict_user("u2");
        cache.insert_if_generation("t2".into(), lite("u2", true), stale_gen, 7);
        assert!(cache.get("t2", 7).is_none());

        let gen = cache.generation();
        cache.insert_if_generation("t3".into(), lite("u3", true), gen, 7);
        cache.insert_if_generation("t4".into(), lite("u3", true), gen, 7);
        cache.evict_user("u3");
        assert!(cache.is_empty());

        // Expired sessions are never cached.
        let gen = cache.generation();
        let mut expired = lite("u4", true);
        expired.expires_at_unix = now_unix() - 1;
        cache.insert_if_generation("t5".into(), expired, gen, 7);
        assert!(cache.get("t5", 7).is_none());
    }

    #[tokio::test]
    async fn stream_guard_enforces_levels_and_cleans_up() {
        let guard = TubeStreamGuard::with_wait(1, 2, 3, Duration::from_millis(50));
        let a = guard.acquire("u1", "s1").await.expect("first slot");
        assert_eq!(guard.active_count(), 1);
        // Same session is capped at 1.
        assert!(guard.acquire("u1", "s1").await.is_err());
        let b = guard.acquire("u1", "s2").await.expect("second session");
        // Same user is capped at 2.
        assert!(guard.acquire("u1", "s3").await.is_err());
        let c = guard.acquire("u2", "s4").await.expect("other user");
        // Global is capped at 3.
        assert!(guard.acquire("u3", "s5").await.is_err());
        assert_eq!(guard.active_count(), 3);
        drop((a, b, c));
        assert_eq!(guard.active_count(), 0);
        assert!(guard.inner.users.lock().unwrap().is_empty());
        assert!(guard.inner.sessions.lock().unwrap().is_empty());
    }

    #[test]
    fn rss_breaker_trips_on_distinct_failures_and_error_rate() {
        let now = Instant::now();
        let mut breaker = RssBreakerState::default();
        for i in 0..4 {
            assert!(!breaker.record(&format!("c{i}"), false, now));
        }
        // Repeated failures of the same channel do not count as distinct.
        assert!(!breaker.record("c0", false, now));
        assert!(breaker.record("c4", false, now));
        assert!(breaker.is_open(now));
        assert!(!breaker.is_open(now + RSS_BREAKER_OPEN_FOR));

        let mut breaker = RssBreakerState::default();
        // Interleaved successes reset the distinct streak, but the error rate still trips.
        let pattern = [false, false, true, false, false, true, false, false];
        let mut tripped = false;
        for (i, ok) in pattern.iter().enumerate() {
            tripped |= breaker.record(&format!("c{}", i % 2), *ok, now);
        }
        assert!(tripped, "6/8 failures (>60%) must trip");
        assert_eq!(breaker.trips(), 1);
    }

    #[tokio::test]
    async fn an_archive_download_survives_a_limited_session_and_a_broken_line() {
        use crate::tube::ranges::fake::{FakeFile, FakeUpstream, Step};
        const MIB: u32 = 1024 * 1024;
        let file = FakeFile::new(18, Some(360), &[(3 * MIB, 60_000)]);
        let up = Arc::new(FakeUpstream::new(vec![file]));
        up.limited(&[1]);
        up.script([Step::Break(5_000), Step::Status(503)]);
        let source: Arc<dyn RangeUpstream> = Arc::clone(&up) as _;
        let stream = up.file(18).file.clone();
        let whole = up.file(18).bytes(0, stream.len - 1);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("video.part");
        let mut out = tokio::fs::File::create(&path).await.unwrap();
        save_stream(&source, stream.clone(), u64::from(MIB), &mut out)
            .await
            .expect("saved");
        assert!(std::fs::read(&path).unwrap() == whole);
        assert_eq!(up.refused(), [1]);

        up.renew_fails(MediaFetchError::Expired);
        up.dead(&[1, 2]);
        let err = save_stream(&source, stream, u64::from(MIB), &mut out).await;
        assert!(err.unwrap_err().contains("expired"));
    }

    #[test]
    fn a_reminting_client_stands_in_for_the_whole_video() {
        let cache = FormatRemintCache::default();
        assert_eq!(cache.stand_in("v", "visionos"), None);
        cache.note_stand_in("v", "visionos", "tv_downgraded");
        assert_eq!(
            cache.stand_in("v", "visionos").as_deref(),
            Some("tv_downgraded")
        );
        assert_eq!(cache.stand_in("other", "visionos"), None);
        // The first client works again.
        cache.note_stand_in("v", "visionos", "visionos");
        assert_eq!(cache.stand_in("v", "visionos"), None);
        for n in 0..REMINT_CACHE_MAX + 5 {
            cache.note_stand_in(&n.to_string(), "a", "b");
        }
        assert_eq!(cache.stand_ins.lock().unwrap().len(), REMINT_CACHE_MAX);
    }
}
