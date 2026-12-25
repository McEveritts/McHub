//! Ephemeral `{data_dir}/tube-cache.sqlite` (kept out of `mchub.sqlite` so backups stay small)
//! plus a bounded on-disk thumbnail cache under `{data_dir}/tube-thumbs/`.
//!
//! Every timestamp in this database is stored as INTEGER unix seconds. The whole file is
//! disposable: an unknown schema version is dropped and recreated on open.

use super::taste::YouTubeFacts;
use super::{proxied_img_url, relative_time_text, unix_to_iso, video_thumbnail_url};
use crate::crypto::Crypto;
use crate::error::{ApiError, ApiResult};
use anyhow::Context;
use bytes::Bytes;
use mchub_models::{TubeClientHealthEntry, TubeVideoKind, TubeVideoSummary};
use mchub_youtube::music::RawTrack;
use r2d2::{CustomizeConnection, Pool, PooledConnection};
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

pub const TUBE_CACHE_FILE_NAME: &str = "tube-cache.sqlite";
pub const TUBE_THUMB_DIR_NAME: &str = "tube-thumbs";
const CACHE_SCHEMA_VERSION: i64 = 2;

/// `player_cache.client` namespace used for persisted audio-only extractions.
pub const AUDIO_PLAYER_CACHE_CLIENT: &str = "audio";
/// Maximum entries kept in `music_kv_cache`.
pub const MUSIC_KV_MAX_ENTRIES: usize = 4_000;
/// Maximum total payload bytes kept in `music_kv_cache` (64 MiB).
pub const MUSIC_KV_MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;
/// Maximum single payload accepted into `music_kv_cache` (4 MiB).
pub const MUSIC_KV_MAX_ENTRY_BYTES: usize = 4 * 1024 * 1024;

/// Max cached feed videos kept per channel.
pub const FEED_MAX_VIDEOS_PER_CHANNEL: usize = 30;
/// Feed video retention window.
pub const FEED_RETENTION_DAYS: i64 = 120;
/// DeArrow / Return YouTube Dislike cache TTL.
pub const BRANDING_TTL_SECS: i64 = 24 * 3_600;
/// Channels not polled within this window count as stale in feed health.
pub const FEED_STALE_AFTER_SECS: i64 = 6 * 3_600;
/// From this many channels on, the feed is read by date instead of channel by channel.
const FEED_BY_DATE_FROM_CHANNELS: usize = 400;

const POLL_HOT_SECS: i64 = 15 * 60;
const POLL_WARM_SECS: i64 = 60 * 60;
const POLL_MAX_BACKOFF_SECS: i64 = 24 * 3_600;
const CLIENT_BASE_BACKOFF_SECS: i64 = 30;
const CLIENT_MAX_BACKOFF_SECS: i64 = 30 * 60;
const PLAYER_JS_KEEP: i64 = 4;
const JSC_RESULT_MAX_AGE_SECS: i64 = 30 * 86_400;
const BRANDING_PRUNE_AGE_SECS: i64 = 7 * 86_400;

/// Related videos kept per source video.
pub const RELATED_PER_SOURCE: usize = 30;
const TAGS_PER_VIDEO: usize = 15;
/// Fewest videos with a view count before a channel's usual views mean anything.
const USUAL_VIEWS_FROM: usize = 5;
/// A stored related list is refreshed when the video is opened again after this long.
const RELATED_FRESH_SECS: i64 = 86_400;
const RELATED_MAX_AGE_SECS: i64 = 120 * 86_400;
const RELATED_MAX_SOURCES: i64 = 5_000;
const KNOWN_MAX_VIDEOS: i64 = 60_000;

const CACHE_TABLES: [&str; 15] = [
    "visitor_session",
    "player_cache",
    "player_js",
    "jsc_results",
    "client_health",
    "rss_cache",
    "pot_cache",
    "tube_channels",
    "tube_videos",
    "tube_branding_cache",
    "tube_channel_kinds",
    "music_kv_cache",
    "tube_known_videos",
    "tube_related_sources",
    "tube_related_edges",
];

const CACHE_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS visitor_session (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    visitor_data TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS player_cache (
    video_id TEXT NOT NULL,
    client TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    expires_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (video_id, client)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS idx_player_cache_expires ON player_cache(expires_at);
CREATE TABLE IF NOT EXISTS player_js (
    sts INTEGER PRIMARY KEY,
    variant TEXT NOT NULL,
    player_hash TEXT NOT NULL,
    preprocessed_js TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS jsc_results (
    sts INTEGER NOT NULL,
    kind TEXT NOT NULL,
    input TEXT NOT NULL,
    output TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (sts, kind, input)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS client_health (
    client TEXT PRIMARY KEY,
    consecutive_failures INTEGER NOT NULL DEFAULT 0,
    backoff_until INTEGER,
    last_error TEXT,
    updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS rss_cache (
    channel_id TEXT PRIMARY KEY,
    etag TEXT,
    last_polled_at INTEGER,
    next_poll_at INTEGER,
    poll_failures INTEGER NOT NULL DEFAULT 0,
    last_error TEXT
);
CREATE TABLE IF NOT EXISTS pot_cache (
    binding TEXT PRIMARY KEY,
    po_token TEXT NOT NULL,
    expires_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS tube_channels (
    channel_id TEXT PRIMARY KEY,
    name TEXT NOT NULL DEFAULT '',
    handle TEXT,
    avatar_url TEXT,
    verified INTEGER NOT NULL DEFAULT 0,
    subscriber_count_text TEXT,
    last_upload_at INTEGER,
    next_poll_at INTEGER NOT NULL DEFAULT 0,
    poll_failures INTEGER NOT NULL DEFAULT 0,
    enriched_at INTEGER,
    updated_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_tube_channels_next_poll ON tube_channels(next_poll_at);
CREATE TABLE IF NOT EXISTS tube_videos (
    video_id TEXT PRIMARY KEY,
    channel_id TEXT NOT NULL,
    title TEXT NOT NULL DEFAULT '',
    published_at INTEGER NOT NULL,
    duration_secs INTEGER,
    kind TEXT NOT NULL DEFAULT 'video',
    views INTEGER,
    is_members_only INTEGER NOT NULL DEFAULT 0,
    first_seen_at INTEGER NOT NULL,
    enriched_at INTEGER
);
CREATE INDEX IF NOT EXISTS idx_tube_videos_channel_published
    ON tube_videos(channel_id, published_at DESC);
CREATE INDEX IF NOT EXISTS idx_tube_videos_published
    ON tube_videos(published_at DESC, video_id DESC, channel_id, kind);
CREATE INDEX IF NOT EXISTS idx_tube_videos_channel_views ON tube_videos(channel_id, views);
CREATE TABLE IF NOT EXISTS tube_branding_cache (
    video_id TEXT PRIMARY KEY,
    dearrow_title TEXT,
    dearrow_thumbnail_url TEXT,
    dislike_count INTEGER,
    fetched_at INTEGER NOT NULL,
    dearrow_fetched_at INTEGER,
    dislikes_fetched_at INTEGER
);
CREATE TABLE IF NOT EXISTS tube_channel_kinds (
    channel_id TEXT PRIMARY KEY,
    kind TEXT,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_attempt_at INTEGER NOT NULL DEFAULT 0,
    checked_at INTEGER
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS music_kv_cache (
    cache_key TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    expires_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS idx_music_kv_cache_expires ON music_kv_cache(expires_at);
CREATE TABLE IF NOT EXISTS tube_known_videos (
    video_id TEXT PRIMARY KEY,
    channel_id TEXT NOT NULL,
    channel_name TEXT NOT NULL DEFAULT '',
    channel_avatar_url TEXT,
    channel_verified INTEGER NOT NULL DEFAULT 0,
    title TEXT NOT NULL DEFAULT '',
    published_at INTEGER NOT NULL DEFAULT 0,
    duration_secs INTEGER,
    kind TEXT NOT NULL DEFAULT 'video',
    views INTEGER,
    is_members_only INTEGER NOT NULL DEFAULT 0,
    updated_at INTEGER NOT NULL
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS idx_tube_known_videos_channel
    ON tube_known_videos(channel_id, published_at DESC);
CREATE INDEX IF NOT EXISTS idx_tube_known_videos_channel_views
    ON tube_known_videos(channel_id, views);
CREATE INDEX IF NOT EXISTS idx_tube_known_videos_updated ON tube_known_videos(updated_at);
CREATE TABLE IF NOT EXISTS tube_related_sources (
    video_id TEXT PRIMARY KEY,
    fetched_at INTEGER NOT NULL,
    tags TEXT NOT NULL DEFAULT ''
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS idx_tube_related_sources_fetched ON tube_related_sources(fetched_at);
CREATE TABLE IF NOT EXISTS tube_related_edges (
    source_id TEXT NOT NULL,
    rank INTEGER NOT NULL,
    related_id TEXT NOT NULL,
    PRIMARY KEY (source_id, rank)
) WITHOUT ROWID;
";

#[derive(Debug)]
struct CachePragmas;

impl CustomizeConnection<Connection, rusqlite::Error> for CachePragmas {
    fn on_acquire(&self, conn: &mut Connection) -> Result<(), rusqlite::Error> {
        conn.execute_batch(
            "PRAGMA busy_timeout = 5000;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -2048;",
        )
    }
}

// ---------------------------------------------------------------------------------------------
// Row types
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlayerJsRow {
    pub sts: i64,
    pub variant: String,
    pub player_hash: String,
    pub preprocessed_js: String,
    pub updated_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientHealthRow {
    pub client: String,
    pub consecutive_failures: u32,
    pub backoff_until: Option<i64>,
    pub last_error: Option<String>,
    pub updated_at: i64,
}

impl ClientHealthRow {
    pub fn is_healthy(&self, now: i64) -> bool {
        self.backoff_until.is_none_or(|until| until <= now)
    }

    pub fn to_entry(&self, now: i64) -> TubeClientHealthEntry {
        TubeClientHealthEntry {
            client: self.client.clone(),
            healthy: self.is_healthy(now),
            backoff_until: self
                .backoff_until
                .filter(|until| *until > now)
                .and_then(unix_to_iso),
            consecutive_failures: self.consecutive_failures,
            trips: 0,
            role: None,
            last_error: self.last_error.clone(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RssCacheRow {
    pub channel_id: String,
    pub etag: Option<String>,
    pub last_polled_at: Option<i64>,
    pub next_poll_at: Option<i64>,
    pub poll_failures: u32,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CachedChannel {
    pub channel_id: String,
    pub name: String,
    pub handle: Option<String>,
    pub avatar_url: Option<String>,
    pub verified: bool,
    pub subscriber_count_text: Option<String>,
    pub last_upload_at: Option<i64>,
    pub next_poll_at: i64,
    pub poll_failures: u32,
    pub enriched_at: Option<i64>,
    pub updated_at: i64,
}

/// Channel metadata write. `None` / empty fields leave the stored value untouched.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChannelMetaUpdate {
    pub channel_id: String,
    pub name: Option<String>,
    pub handle: Option<String>,
    pub avatar_url: Option<String>,
    pub verified: Option<bool>,
    pub subscriber_count_text: Option<String>,
    /// Set `enriched_at = now` (InnerTube browse enrichment completed).
    pub enriched: bool,
}

/// Feed video write. When `enriched` is false (RSS discovery) only `title`/`published_at`
/// are refreshed on conflict; when true (InnerTube enrichment) `kind`, `duration_secs`,
/// `views` and `is_members_only` are authoritative too.
#[derive(Clone, Debug, PartialEq)]
pub struct CachedVideo {
    pub video_id: String,
    pub channel_id: String,
    pub title: String,
    pub published_at: i64,
    pub duration_secs: Option<u64>,
    pub kind: TubeVideoKind,
    pub views: Option<u64>,
    pub is_members_only: bool,
    pub enriched: bool,
}

/// Opaque keyset cursor over `(published_at DESC, video_id DESC)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedCursor {
    pub published_at: i64,
    pub video_id: String,
}

impl FeedCursor {
    pub fn encode(&self) -> String {
        format!("{}.{}", self.published_at, self.video_id)
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let (ts, vid) = raw.trim().split_once('.')?;
        let published_at = ts.parse::<i64>().ok()?;
        if !mchub_models::is_valid_yt_video_id(vid) {
            return None;
        }
        Some(Self {
            published_at,
            video_id: vid.to_string(),
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FeedVideoRow {
    pub video_id: String,
    pub channel_id: String,
    pub title: String,
    pub published_at: i64,
    pub duration_secs: Option<u64>,
    pub kind: TubeVideoKind,
    pub views: Option<u64>,
    pub is_members_only: bool,
    pub channel_name: String,
    pub channel_avatar_url: Option<String>,
    pub channel_verified: bool,
}

impl FeedVideoRow {
    /// Converts a cached row into an API summary with signed proxy image URLs.
    pub fn to_summary(&self, crypto: &Crypto, now: i64) -> TubeVideoSummary {
        TubeVideoSummary {
            video_id: self.video_id.clone(),
            title: self.title.clone(),
            dearrow_title: None,
            channel_id: self.channel_id.clone(),
            channel_name: self.channel_name.clone(),
            channel_verified: self.channel_verified,
            channel_avatar_url: self
                .channel_avatar_url
                .as_deref()
                .and_then(|raw| proxied_img_url(crypto, raw)),
            thumbnail_url: video_thumbnail_url(crypto, &self.video_id),
            dearrow_thumbnail_url: None,
            duration_secs: self.duration_secs,
            published_text: (self.published_at > 0)
                .then(|| relative_time_text(self.published_at, now)),
            published_at: (self.published_at > 0)
                .then(|| unix_to_iso(self.published_at))
                .flatten(),
            views: self.views,
            kind: self.kind,
            is_members_only: self.is_members_only,
            watched_secs: None,
            completed: false,
            branding_pending: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FeedPage {
    pub rows: Vec<FeedVideoRow>,
    pub next_cursor: Option<FeedCursor>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FeedCacheHealth {
    pub total_channels: usize,
    pub stale_channels: usize,
    pub last_poll_at: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BrandingRow {
    pub video_id: String,
    pub dearrow_title: Option<String>,
    pub dearrow_thumbnail_url: Option<String>,
    pub dislike_count: Option<u64>,
    pub fetched_at: i64,
    pub dearrow_fetched_at: Option<i64>,
    pub dislikes_fetched_at: Option<i64>,
}

impl BrandingRow {
    pub fn dearrow_fresh(&self, now: i64) -> bool {
        self.dearrow_fetched_at
            .is_some_and(|at| now - at < BRANDING_TTL_SECS)
    }

    pub fn dislikes_fresh(&self, now: i64) -> bool {
        self.dislikes_fetched_at
            .is_some_and(|at| now - at < BRANDING_TTL_SECS)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CachePruneStats {
    pub players: usize,
    pub pot_tokens: usize,
    pub player_js: usize,
    pub jsc_results: usize,
    pub videos: usize,
    pub branding: usize,
    pub music_kv: usize,
    pub related_sources: usize,
}

// ---------------------------------------------------------------------------------------------
// Adaptive scheduling
// ---------------------------------------------------------------------------------------------

/// Subscription count threshold above which background feed intervals scale up
/// smoothly so large imported lists (e.g. 2,000+ channels) stay polite to
/// YouTube while small/medium subscription lists keep full speed.
pub const FEED_SCALE_THRESHOLD_CHANNELS: usize = 150;
/// Age threshold after which an inactive channel is treated as dormant (24h max).
const POLL_DORMANT_AGE_SECS: i64 = 30 * 86_400;

/// Adaptive feed poll interval: uploads `<24h` old poll every 15m, `<7d` every 60m, else 360m
/// (unknown upload age = 60m). Failures back off exponentially (×2 per failure, max 24h) and
/// `jitter_unit ∈ [-1, 1]` spreads the result by ±10%.
pub fn adaptive_poll_interval_secs_with_base(
    last_upload_at: Option<i64>,
    now: i64,
    poll_failures: u32,
    jitter_unit: f64,
    warm_secs: i64,
) -> i64 {
    adaptive_poll_interval_secs_scaled(
        last_upload_at,
        now,
        poll_failures,
        jitter_unit,
        warm_secs,
        0,
    )
}

/// Fleet-aware adaptive feed poll interval. When `active_channels` exceeds
/// [`FEED_SCALE_THRESHOLD_CHANNELS`], intervals scale gently by `sqrt(N / 150)`
/// (capped at `4×`, max 24h) and dormant channels (`> 30d` since last upload)
/// settle to 24h so large subscription lists never trigger continuous InnerTube
/// scraping. Normal subscription counts (`<= 150`) keep the exact unscaled cadence.
pub fn adaptive_poll_interval_secs_scaled(
    last_upload_at: Option<i64>,
    now: i64,
    poll_failures: u32,
    jitter_unit: f64,
    warm_secs: i64,
    active_channels: usize,
) -> i64 {
    let warm = warm_secs.clamp(15 * 60, 12 * 3_600);
    let hot = (warm / 4).max(POLL_HOT_SECS).min(warm);
    let cold = warm.saturating_mul(6).min(POLL_MAX_BACKOFF_SECS);
    let dormant = if active_channels > FEED_SCALE_THRESHOLD_CHANNELS {
        POLL_MAX_BACKOFF_SECS
    } else if active_channels > 0 {
        warm.saturating_mul(12).min(POLL_MAX_BACKOFF_SECS)
    } else {
        cold
    };
    let raw_base = match last_upload_at {
        Some(at) if now - at < 86_400 => hot,
        Some(at) if now - at < 7 * 86_400 => warm,
        Some(at) if now - at > POLL_DORMANT_AGE_SECS => dormant,
        Some(_) => cold,
        None => warm,
    };
    let scale = if active_channels > FEED_SCALE_THRESHOLD_CHANNELS {
        ((active_channels as f64) / (FEED_SCALE_THRESHOLD_CHANNELS as f64))
            .sqrt()
            .clamp(1.0, 4.0)
    } else {
        1.0
    };
    let base = ((raw_base as f64) * scale).round() as i64;
    let base = base.clamp(60, POLL_MAX_BACKOFF_SECS);
    let backoff = if poll_failures == 0 {
        base
    } else {
        base.saturating_mul(1_i64 << poll_failures.min(6))
            .min(POLL_MAX_BACKOFF_SECS)
    };
    let jitter = if jitter_unit.is_finite() {
        jitter_unit.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    let spread = (backoff as f64 * 0.10 * jitter).round() as i64;
    (backoff + spread).max(60)
}

pub fn adaptive_poll_interval_secs(
    last_upload_at: Option<i64>,
    now: i64,
    poll_failures: u32,
    jitter_unit: f64,
) -> i64 {
    adaptive_poll_interval_secs_with_base(
        last_upload_at,
        now,
        poll_failures,
        jitter_unit,
        POLL_WARM_SECS,
    )
}

/// Deterministic jitter in `[-1, 1]` derived from the channel id and wall clock.
fn jitter_unit_for(channel_id: &str, now: i64) -> f64 {
    let digest = Sha256::digest(format!("{channel_id}:{now}").as_bytes());
    let raw = u16::from_le_bytes([digest[0], digest[1]]);
    (f64::from(raw) / f64::from(u16::MAX)) * 2.0 - 1.0
}

fn client_backoff_secs(consecutive_failures: u32) -> i64 {
    let exp = consecutive_failures.saturating_sub(1).min(10);
    CLIENT_BASE_BACKOFF_SECS
        .saturating_mul(1_i64 << exp)
        .min(CLIENT_MAX_BACKOFF_SECS)
}

fn json_array(values: &[String]) -> ApiResult<String> {
    Ok(serde_json::to_string(values)?)
}

fn i64_to_u64(raw: Option<i64>) -> Option<u64> {
    raw.and_then(|v| u64::try_from(v).ok())
}

fn u64_to_i64(raw: Option<u64>) -> Option<i64> {
    raw.map(|v| i64::try_from(v).unwrap_or(i64::MAX))
}

fn non_empty(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|s| !s.is_empty())
}

// ---------------------------------------------------------------------------------------------
// TubeCache
// ---------------------------------------------------------------------------------------------

#[derive(Clone)]
pub struct TubeCache {
    pool: Pool<SqliteConnectionManager>,
    path: PathBuf,
    warm_poll_secs: i64,
    seen_songs: Arc<Mutex<SeenSongs>>,
    kv_writes: Arc<AtomicU64>,
}

/// Songs met in recently loaded Music pages, so that saving one needs no request to YouTube.
/// When the newer half is full it becomes the older half, and the songs before it are dropped.
#[derive(Default)]
struct SeenSongs {
    newer: HashMap<String, RawTrack>,
    older: HashMap<String, RawTrack>,
}

/// How many writes to `music_kv_cache` pass between two checks of its size.
const KV_WRITES_PER_SIZE_CHECK: u64 = 16;

/// Songs per half of [`SeenSongs`].
const SEEN_SONGS_HALF: usize = 5_000;

impl SeenSongs {
    fn get(&self, video_id: &str) -> Option<&RawTrack> {
        self.newer
            .get(video_id)
            .or_else(|| self.older.get(video_id))
    }

    fn put(&mut self, song: &RawTrack) {
        if song.title.trim().is_empty() || song.artists.is_empty() || song.thumbnails.is_empty() {
            return;
        }
        // Keep the entry that knows more: only some pages name the year.
        let known = self.newer.get(&song.video_id);
        if known.is_some_and(|k| k.year.is_some() || song.year.is_none()) {
            return;
        }
        if self.newer.len() >= SEEN_SONGS_HALF {
            self.older = std::mem::take(&mut self.newer);
        }
        self.newer.insert(song.video_id.clone(), song.clone());
    }
}

impl TubeCache {
    /// Opens (or creates) `{data_dir}/tube-cache.sqlite`.
    pub fn open(data_dir: &Path) -> anyhow::Result<Self> {
        Self::open_at(&data_dir.join(TUBE_CACHE_FILE_NAME))
    }

    pub fn open_at(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("Failed to create tube cache dir {}", parent.display())
                })?;
            }
        }
        let manager = SqliteConnectionManager::file(path);
        let pool = Pool::builder()
            .max_size(8)
            .connection_customizer(Box::new(CachePragmas))
            .build(manager)
            .with_context(|| format!("Failed to open tube cache at {}", path.display()))?;
        let cache = Self {
            pool,
            path: path.to_path_buf(),
            warm_poll_secs: POLL_WARM_SECS,
            seen_songs: Arc::default(),
            kv_writes: Arc::default(),
        };
        cache.init_schema()?;
        crate::db::tighten_db_file_permissions(path);
        Ok(cache)
    }

    /// Configures the base ("warm") adaptive poll cadence from `TUBE_FEED_POLL_MINUTES`.
    pub fn with_poll_minutes(mut self, minutes: u64) -> Self {
        let secs = i64::try_from(minutes.clamp(15, 720))
            .unwrap_or(60)
            .saturating_mul(60);
        self.warm_poll_secs = secs;
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Remembers the details of `songs` for [`Self::seen_song`].
    pub fn note_seen_songs<'a>(&self, songs: impl IntoIterator<Item = &'a RawTrack>) {
        let mut seen = self
            .seen_songs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for song in songs {
            seen.put(song);
        }
    }

    /// Details of a song that was part of a recently loaded page.
    pub fn seen_song(&self, video_id: &str) -> Option<RawTrack> {
        self.seen_songs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(video_id)
            .cloned()
    }

    pub(super) fn conn(&self) -> ApiResult<PooledConnection<SqliteConnectionManager>> {
        self.pool.get().map_err(ApiError::from)
    }

    fn init_schema(&self) -> anyhow::Result<()> {
        let conn = self
            .pool
            .get()
            .context("Failed to acquire tube cache connection")?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version == 1 {
            // Additive v1 -> v2 upgrade: preserves existing v1 cache rows while
            // creating the new `music_kv_cache` table and index below.
            tracing::info!("Upgrading ephemeral tube cache schema from v1 to v2");
        } else if version != 0 && version != CACHE_SCHEMA_VERSION {
            tracing::warn!(
                found = version,
                expected = CACHE_SCHEMA_VERSION,
                "Resetting ephemeral tube cache with unknown schema version"
            );
            for table in CACHE_TABLES {
                conn.execute_batch(&format!("DROP TABLE IF EXISTS {table};"))?;
            }
        }
        conn.execute_batch(CACHE_SCHEMA)
            .context("Failed to create tube cache schema")?;
        conn.execute_batch(&format!("PRAGMA user_version = {CACHE_SCHEMA_VERSION};"))?;
        Ok(())
    }

    // ----- visitor session -------------------------------------------------------------------

    /// The persisted `visitorData` and when it was minted, if younger than `max_age_secs`.
    pub fn get_visitor_data(
        &self,
        max_age_secs: i64,
        now: i64,
    ) -> ApiResult<Option<(String, i64)>> {
        let conn = self.conn()?;
        let row: Option<(String, i64)> = conn
            .query_row(
                "SELECT visitor_data, updated_at FROM visitor_session WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(row.filter(|(_, updated)| now - updated < max_age_secs))
    }

    pub fn set_visitor_data(&self, visitor_data: &str, now: i64) -> ApiResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO visitor_session (id, visitor_data, updated_at) VALUES (1, ?1, ?2)
             ON CONFLICT(id) DO UPDATE SET visitor_data = excluded.visitor_data,
                                           updated_at = excluded.updated_at",
            params![visitor_data, now],
        )?;
        Ok(())
    }

    pub fn clear_visitor_data(&self) -> ApiResult<()> {
        self.conn()?.execute("DELETE FROM visitor_session", [])?;
        Ok(())
    }

    // ----- player responses ------------------------------------------------------------------

    pub fn get_player(&self, video_id: &str, client: &str, now: i64) -> ApiResult<Option<String>> {
        let conn = self.conn()?;
        Ok(conn
            .query_row(
                "SELECT payload_json FROM player_cache
                 WHERE video_id = ?1 AND client = ?2 AND expires_at > ?3",
                params![video_id, client, now],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn put_player(
        &self,
        video_id: &str,
        client: &str,
        payload_json: &str,
        expires_at: i64,
        now: i64,
    ) -> ApiResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO player_cache (video_id, client, payload_json, expires_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(video_id, client) DO UPDATE SET
                 payload_json = excluded.payload_json,
                 expires_at = excluded.expires_at,
                 updated_at = excluded.updated_at",
            params![video_id, client, payload_json, expires_at, now],
        )?;
        Ok(())
    }

    /// Drops every cached player response for `video_id` (all clients).
    pub fn invalidate_player(&self, video_id: &str) -> ApiResult<usize> {
        Ok(self.conn()?.execute(
            "DELETE FROM player_cache WHERE video_id = ?1",
            params![video_id],
        )?)
    }

    pub fn count_players(&self, now: i64) -> ApiResult<usize> {
        let n: i64 = self.conn()?.query_row(
            "SELECT COUNT(*) FROM player_cache WHERE expires_at > ?1",
            params![now],
            |r| r.get(0),
        )?;
        Ok(usize::try_from(n).unwrap_or(0))
    }

    // ----- generic music response cache (`music_kv_cache`) -----------------------------------

    /// Returns a fresh cached Music response payload for `cache_key`.
    pub fn get_music_kv(&self, cache_key: &str) -> ApiResult<Option<String>> {
        self.get_music_kv_at(cache_key, super::now_unix())
    }

    /// Deterministic-clock variant of [`Self::get_music_kv`].
    pub fn get_music_kv_at(&self, cache_key: &str, now: i64) -> ApiResult<Option<String>> {
        let conn = self.conn()?;
        Ok(conn
            .query_row(
                "SELECT payload_json FROM music_kv_cache
                 WHERE cache_key = ?1 AND expires_at > ?2",
                params![cache_key, now],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Stores a Music response payload in `music_kv_cache` with `ttl`, enforcing
    /// the entry-size and total-cache caps. Zero-TTL or oversized payloads are
    /// skipped cleanly without failing the caller.
    pub fn put_music_kv(
        &self,
        cache_key: &str,
        kind: &str,
        payload_json: &str,
        ttl: Duration,
    ) -> ApiResult<()> {
        self.put_music_kv_at(cache_key, kind, payload_json, ttl, super::now_unix())
    }

    /// Deterministic-clock variant of [`Self::put_music_kv`].
    pub fn put_music_kv_at(
        &self,
        cache_key: &str,
        kind: &str,
        payload_json: &str,
        ttl: Duration,
        now: i64,
    ) -> ApiResult<()> {
        let ttl_secs = i64::try_from(ttl.as_secs()).unwrap_or(i64::MAX);
        if cache_key.trim().is_empty()
            || kind.trim().is_empty()
            || ttl_secs <= 0
            || payload_json.len() > MUSIC_KV_MAX_ENTRY_BYTES
        {
            return Ok(());
        }
        let expires_at = now.saturating_add(ttl_secs);
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO music_kv_cache (cache_key, kind, payload_json, expires_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(cache_key) DO UPDATE SET
                 kind = excluded.kind,
                 payload_json = excluded.payload_json,
                 expires_at = excluded.expires_at,
                 updated_at = excluded.updated_at",
            params![cache_key, kind, payload_json, expires_at, now],
        )?;
        // Adding up all sizes reads the whole table, so only some writes do it.
        let writes = self.kv_writes.fetch_add(1, Ordering::Relaxed);
        if !writes.is_multiple_of(KV_WRITES_PER_SIZE_CHECK) {
            return Ok(());
        }
        let (count, total_bytes): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(LENGTH(CAST(payload_json AS BLOB))), 0)
             FROM music_kv_cache",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if usize::try_from(count).unwrap_or(0) > MUSIC_KV_MAX_ENTRIES
            || usize::try_from(total_bytes).unwrap_or(0) > MUSIC_KV_MAX_TOTAL_BYTES
        {
            drop(conn);
            let _ = self.prune_music_kv(now)?;
        }
        Ok(())
    }

    /// Removes one cached entry from `music_kv_cache`.
    pub fn delete_music_kv(&self, cache_key: &str) -> ApiResult<bool> {
        Ok(self.conn()?.execute(
            "DELETE FROM music_kv_cache WHERE cache_key = ?1",
            params![cache_key],
        )? > 0)
    }

    /// Purges all `music_kv_cache` entries (or only those of `kind`).
    pub fn clear_music_kv(&self, kind: Option<&str>) -> ApiResult<usize> {
        let conn = self.conn()?;
        let removed = match kind {
            Some(k) => conn.execute("DELETE FROM music_kv_cache WHERE kind = ?1", params![k])?,
            None => conn.execute("DELETE FROM music_kv_cache", [])?,
        };
        Ok(removed)
    }

    /// Number of unexpired entries in `music_kv_cache`.
    pub fn count_music_kv(&self, now: i64) -> ApiResult<usize> {
        let n: i64 = self.conn()?.query_row(
            "SELECT COUNT(*) FROM music_kv_cache WHERE expires_at > ?1",
            params![now],
            |r| r.get(0),
        )?;
        Ok(usize::try_from(n).unwrap_or(0))
    }

    /// Total payload bytes stored in `music_kv_cache`.
    pub fn music_kv_bytes(&self) -> ApiResult<usize> {
        let n: i64 = self.conn()?.query_row(
            "SELECT COALESCE(SUM(LENGTH(CAST(payload_json AS BLOB))), 0) FROM music_kv_cache",
            [],
            |r| r.get(0),
        )?;
        Ok(usize::try_from(n).unwrap_or(0))
    }

    /// Prunes expired `music_kv_cache` rows and trims the oldest entries to
    /// enforce [`MUSIC_KV_MAX_ENTRIES`] and [`MUSIC_KV_MAX_TOTAL_BYTES`].
    pub fn prune_music_kv(&self, now: i64) -> ApiResult<usize> {
        self.prune_music_kv_with_limits(now, MUSIC_KV_MAX_ENTRIES, MUSIC_KV_MAX_TOTAL_BYTES)
    }

    /// Prunes `music_kv_cache` against explicit entry and byte caps.
    pub fn prune_music_kv_with_limits(
        &self,
        now: i64,
        max_entries: usize,
        max_total_bytes: usize,
    ) -> ApiResult<usize> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut removed = tx.execute(
            "DELETE FROM music_kv_cache WHERE expires_at <= ?1",
            params![now],
        )?;
        let max_entries_i64 = i64::try_from(max_entries).unwrap_or(i64::MAX);
        let count: i64 = tx.query_row("SELECT COUNT(*) FROM music_kv_cache", [], |r| r.get(0))?;
        if count > max_entries_i64 {
            let excess = count - max_entries_i64;
            removed += tx.execute(
                "DELETE FROM music_kv_cache WHERE cache_key IN (
                     SELECT cache_key FROM music_kv_cache
                     ORDER BY updated_at ASC, expires_at ASC, cache_key ASC
                     LIMIT ?1
                 )",
                params![excess],
            )?;
        }
        let mut total_bytes: i64 = tx.query_row(
            "SELECT COALESCE(SUM(LENGTH(CAST(payload_json AS BLOB))), 0) FROM music_kv_cache",
            [],
            |r| r.get(0),
        )?;
        let max_bytes_i64 = i64::try_from(max_total_bytes).unwrap_or(i64::MAX);
        if total_bytes > max_bytes_i64 {
            let victims: Vec<(String, i64)> = {
                let mut stmt = tx.prepare(
                    "SELECT cache_key, LENGTH(CAST(payload_json AS BLOB))
                     FROM music_kv_cache
                     ORDER BY updated_at ASC, expires_at ASC, cache_key ASC",
                )?;
                let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
                rows.collect::<Result<Vec<_>, _>>()?
            };
            let mut del = tx.prepare("DELETE FROM music_kv_cache WHERE cache_key = ?1")?;
            for (key, sz) in victims {
                if total_bytes <= max_bytes_i64 {
                    break;
                }
                removed += del.execute(params![key])?;
                total_bytes = total_bytes.saturating_sub(sz);
            }
        }
        tx.commit()?;
        Ok(removed)
    }

    // ----- player JS -------------------------------------------------------------------------

    pub fn get_player_js(&self, sts: i64) -> ApiResult<Option<PlayerJsRow>> {
        let conn = self.conn()?;
        Ok(conn
            .query_row(
                "SELECT sts, variant, player_hash, preprocessed_js, updated_at
                 FROM player_js WHERE sts = ?1",
                params![sts],
                map_player_js,
            )
            .optional()?)
    }

    pub fn get_player_js_by_hash(&self, player_hash: &str) -> ApiResult<Option<PlayerJsRow>> {
        let conn = self.conn()?;
        Ok(conn
            .query_row(
                "SELECT sts, variant, player_hash, preprocessed_js, updated_at
                 FROM player_js WHERE player_hash = ?1
                 ORDER BY updated_at DESC LIMIT 1",
                params![player_hash],
                map_player_js,
            )
            .optional()?)
    }

    /// Most recently stored player JS (optionally restricted to one `variant`).
    pub fn latest_player_js(&self, variant: Option<&str>) -> ApiResult<Option<PlayerJsRow>> {
        let conn = self.conn()?;
        Ok(conn
            .query_row(
                "SELECT sts, variant, player_hash, preprocessed_js, updated_at
                 FROM player_js WHERE (?1 IS NULL OR variant = ?1)
                 ORDER BY updated_at DESC, sts DESC LIMIT 1",
                params![variant],
                map_player_js,
            )
            .optional()?)
    }

    pub fn put_player_js(&self, row: &PlayerJsRow) -> ApiResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO player_js (sts, variant, player_hash, preprocessed_js, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(sts) DO UPDATE SET
                 variant = excluded.variant,
                 player_hash = excluded.player_hash,
                 preprocessed_js = excluded.preprocessed_js,
                 updated_at = excluded.updated_at",
            params![
                row.sts,
                row.variant,
                row.player_hash,
                row.preprocessed_js,
                row.updated_at
            ],
        )?;
        Ok(())
    }

    // ----- JS challenge results --------------------------------------------------------------

    pub fn get_jsc_result(&self, sts: i64, kind: &str, input: &str) -> ApiResult<Option<String>> {
        let conn = self.conn()?;
        Ok(conn
            .query_row(
                "SELECT output FROM jsc_results WHERE sts = ?1 AND kind = ?2 AND input = ?3",
                params![sts, kind, input],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Batch lookup of solved challenge outputs keyed by input.
    pub fn get_jsc_results(
        &self,
        sts: i64,
        kind: &str,
        inputs: &[String],
    ) -> ApiResult<HashMap<String, String>> {
        if inputs.is_empty() {
            return Ok(HashMap::new());
        }
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT input, output FROM jsc_results
             WHERE sts = ?1 AND kind = ?2 AND input IN (SELECT value FROM json_each(?3))",
        )?;
        let rows = stmt.query_map(params![sts, kind, json_array(inputs)?], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        Ok(rows.collect::<Result<HashMap<_, _>, _>>()?)
    }

    pub fn put_jsc_result(
        &self,
        sts: i64,
        kind: &str,
        input: &str,
        output: &str,
        now: i64,
    ) -> ApiResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO jsc_results (sts, kind, input, output, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(sts, kind, input) DO UPDATE SET
                 output = excluded.output, updated_at = excluded.updated_at",
            params![sts, kind, input, output, now],
        )?;
        Ok(())
    }

    // ----- client health ---------------------------------------------------------------------

    pub fn record_client_success(&self, client: &str, now: i64) -> ApiResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO client_health (client, consecutive_failures, backoff_until, last_error, updated_at)
             VALUES (?1, 0, NULL, NULL, ?2)
             ON CONFLICT(client) DO UPDATE SET
                 consecutive_failures = 0, backoff_until = NULL, last_error = NULL,
                 updated_at = excluded.updated_at",
            params![client, now],
        )?;
        Ok(())
    }

    /// Records a failure and applies exponential backoff (30s × 2^(n-1), max 30m).
    pub fn record_client_failure(
        &self,
        client: &str,
        error: &str,
        now: i64,
    ) -> ApiResult<ClientHealthRow> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let prev: i64 = tx
            .query_row(
                "SELECT consecutive_failures FROM client_health WHERE client = ?1",
                params![client],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        let failures = u32::try_from(prev.saturating_add(1)).unwrap_or(u32::MAX);
        let backoff_until = now + client_backoff_secs(failures);
        let err = super::clean_text(error, 500);
        tx.execute(
            "INSERT INTO client_health (client, consecutive_failures, backoff_until, last_error, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(client) DO UPDATE SET
                 consecutive_failures = excluded.consecutive_failures,
                 backoff_until = excluded.backoff_until,
                 last_error = excluded.last_error,
                 updated_at = excluded.updated_at",
            params![client, i64::from(failures), backoff_until, err, now],
        )?;
        tx.commit()?;
        Ok(ClientHealthRow {
            client: client.to_string(),
            consecutive_failures: failures,
            backoff_until: Some(backoff_until),
            last_error: Some(err),
            updated_at: now,
        })
    }

    /// `Some(until)` while `client` is still in failure backoff.
    pub fn client_backoff_until(&self, client: &str, now: i64) -> ApiResult<Option<i64>> {
        let conn = self.conn()?;
        let until: Option<Option<i64>> = conn
            .query_row(
                "SELECT backoff_until FROM client_health WHERE client = ?1",
                params![client],
                |r| r.get(0),
            )
            .optional()?;
        Ok(until.flatten().filter(|u| *u > now))
    }

    pub fn list_client_health(&self) -> ApiResult<Vec<ClientHealthRow>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT client, consecutive_failures, backoff_until, last_error, updated_at
             FROM client_health ORDER BY client ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ClientHealthRow {
                client: r.get(0)?,
                consecutive_failures: u32::try_from(r.get::<_, i64>(1)?).unwrap_or(u32::MAX),
                backoff_until: r.get(2)?,
                last_error: r.get(3)?,
                updated_at: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn client_health_entries(&self, now: i64) -> ApiResult<Vec<TubeClientHealthEntry>> {
        Ok(self
            .list_client_health()?
            .iter()
            .map(|row| row.to_entry(now))
            .collect())
    }

    // ----- RSS poll state --------------------------------------------------------------------

    pub fn get_rss_state(&self, channel_id: &str) -> ApiResult<Option<RssCacheRow>> {
        let conn = self.conn()?;
        Ok(conn
            .query_row(
                "SELECT channel_id, etag, last_polled_at, next_poll_at, poll_failures, last_error
                 FROM rss_cache WHERE channel_id = ?1",
                params![channel_id],
                |r| {
                    Ok(RssCacheRow {
                        channel_id: r.get(0)?,
                        etag: r.get(1)?,
                        last_polled_at: r.get(2)?,
                        next_poll_at: r.get(3)?,
                        poll_failures: u32::try_from(r.get::<_, i64>(4)?).unwrap_or(u32::MAX),
                        last_error: r.get(5)?,
                    })
                },
            )
            .optional()?)
    }

    /// Records a successful RSS fetch (including `304 Not Modified`) and reschedules the channel.
    /// Returns the channel's next poll time.
    pub fn record_rss_success(
        &self,
        channel_id: &str,
        etag: Option<&str>,
        now: i64,
    ) -> ApiResult<i64> {
        self.record_rss_success_scaled(channel_id, etag, now, 0)
    }

    /// Fleet-aware variant of [`Self::record_rss_success`].
    pub fn record_rss_success_scaled(
        &self,
        channel_id: &str,
        etag: Option<&str>,
        now: i64,
        active_channels: usize,
    ) -> ApiResult<i64> {
        let next = self.reschedule_channel_scaled(channel_id, true, now, active_channels)?;
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO rss_cache (channel_id, etag, last_polled_at, next_poll_at, poll_failures, last_error)
             VALUES (?1, ?2, ?3, ?4, 0, NULL)
             ON CONFLICT(channel_id) DO UPDATE SET
                 etag = COALESCE(excluded.etag, rss_cache.etag),
                 last_polled_at = excluded.last_polled_at,
                 next_poll_at = excluded.next_poll_at,
                 poll_failures = 0,
                 last_error = NULL",
            params![channel_id, non_empty(etag), now, next],
        )?;
        Ok(next)
    }

    /// Records a failed RSS fetch, bumps failure counters and reschedules with backoff.
    pub fn record_rss_failure(&self, channel_id: &str, error: &str, now: i64) -> ApiResult<i64> {
        self.record_rss_failure_scaled(channel_id, error, now, 0)
    }

    /// Fleet-aware variant of [`Self::record_rss_failure`].
    pub fn record_rss_failure_scaled(
        &self,
        channel_id: &str,
        error: &str,
        now: i64,
        active_channels: usize,
    ) -> ApiResult<i64> {
        let next = self.reschedule_channel_scaled(channel_id, false, now, active_channels)?;
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO rss_cache (channel_id, etag, last_polled_at, next_poll_at, poll_failures, last_error)
             VALUES (?1, NULL, ?2, ?3, 1, ?4)
             ON CONFLICT(channel_id) DO UPDATE SET
                 last_polled_at = excluded.last_polled_at,
                 next_poll_at = excluded.next_poll_at,
                 poll_failures = rss_cache.poll_failures + 1,
                 last_error = excluded.last_error",
            params![channel_id, now, next, super::clean_text(error, 500)],
        )?;
        Ok(next)
    }

    /// Feed freshness for the given channel set (never-polled or >6h-old polls are stale).
    pub fn feed_health_for(&self, channel_ids: &[String], now: i64) -> ApiResult<FeedCacheHealth> {
        if channel_ids.is_empty() {
            return Ok(FeedCacheHealth::default());
        }
        let conn = self.conn()?;
        let (total, stale, last): (i64, i64, Option<i64>) = conn.query_row(
            "SELECT COUNT(*),
                    SUM(CASE WHEN r.last_polled_at IS NULL OR r.last_polled_at < ?2
                                  OR r.poll_failures > 0 THEN 1 ELSE 0 END),
                    MAX(r.last_polled_at)
             FROM (SELECT DISTINCT value AS channel_id FROM json_each(?1)) j
             LEFT JOIN rss_cache r ON r.channel_id = j.channel_id",
            params![json_array(channel_ids)?, now - FEED_STALE_AFTER_SECS],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                    r.get(2)?,
                ))
            },
        )?;
        Ok(FeedCacheHealth {
            total_channels: usize::try_from(total).unwrap_or(0),
            stale_channels: usize::try_from(stale).unwrap_or(0),
            last_poll_at: last,
        })
    }

    // ----- PO tokens -------------------------------------------------------------------------

    pub fn get_pot(&self, binding: &str, now: i64) -> ApiResult<Option<String>> {
        let conn = self.conn()?;
        Ok(conn
            .query_row(
                "SELECT po_token FROM pot_cache WHERE binding = ?1 AND expires_at > ?2",
                params![binding, now],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn put_pot(
        &self,
        binding: &str,
        po_token: &str,
        expires_at: i64,
        now: i64,
    ) -> ApiResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO pot_cache (binding, po_token, expires_at, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(binding) DO UPDATE SET
                 po_token = excluded.po_token,
                 expires_at = excluded.expires_at,
                 updated_at = excluded.updated_at",
            params![binding, po_token, expires_at, now],
        )?;
        Ok(())
    }

    pub fn invalidate_pot(&self, binding: &str) -> ApiResult<bool> {
        Ok(self
            .conn()?
            .execute("DELETE FROM pot_cache WHERE binding = ?1", params![binding])?
            > 0)
    }

    // ----- channels --------------------------------------------------------------------------

    pub fn upsert_channel(&self, meta: &ChannelMetaUpdate, now: i64) -> ApiResult<()> {
        let conn = self.conn()?;
        upsert_channel_with(&conn, meta, now)
    }

    /// Inserts placeholder rows (due immediately) for channels not yet cached.
    pub fn ensure_channels(&self, channel_ids: &[String], now: i64) -> ApiResult<usize> {
        if channel_ids.is_empty() {
            return Ok(0);
        }
        let ids = json_array(channel_ids)?;
        let conn = self.conn()?;
        // Every feed request asks, and almost none has anything to add: look first, so reading
        // the feed does not queue behind whoever is writing.
        let missing: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM json_each(?1)
                            WHERE value NOT IN (SELECT channel_id FROM tube_channels))",
            params![ids],
            |r| r.get(0),
        )?;
        if !missing {
            return Ok(0);
        }
        Ok(conn.execute(
            "INSERT OR IGNORE INTO tube_channels (channel_id, next_poll_at, updated_at)
             SELECT DISTINCT value, 0, ?2 FROM json_each(?1)",
            params![ids, now],
        )?)
    }

    pub fn get_channel(&self, channel_id: &str) -> ApiResult<Option<CachedChannel>> {
        let conn = self.conn()?;
        Ok(conn
            .query_row(
                &format!("{CHANNEL_SELECT} WHERE channel_id = ?1"),
                params![channel_id],
                map_channel,
            )
            .optional()?)
    }

    pub fn get_channels(
        &self,
        channel_ids: &[String],
    ) -> ApiResult<HashMap<String, CachedChannel>> {
        if channel_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let conn = self.conn()?;
        let mut stmt = conn.prepare(&format!(
            "{CHANNEL_SELECT} WHERE channel_id IN (SELECT value FROM json_each(?1))"
        ))?;
        let rows = stmt.query_map(params![json_array(channel_ids)?], map_channel)?;
        let mut out = HashMap::new();
        for row in rows {
            let row = row?;
            out.insert(row.channel_id.clone(), row);
        }
        Ok(out)
    }

    /// Channels from `active_channel_ids` that are due for polling (never cached, or
    /// `next_poll_at <= now`), most overdue first.
    pub fn due_channels(
        &self,
        active_channel_ids: &[String],
        now: i64,
        limit: usize,
    ) -> ApiResult<Vec<String>> {
        if active_channel_ids.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT j.channel_id
             FROM (SELECT DISTINCT value AS channel_id FROM json_each(?1)) j
             LEFT JOIN tube_channels c ON c.channel_id = j.channel_id
             WHERE c.channel_id IS NULL OR c.next_poll_at <= ?2
             ORDER BY COALESCE(c.next_poll_at, 0) ASC, j.channel_id ASC
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![
                json_array(active_channel_ids)?,
                now,
                i64::try_from(limit).unwrap_or(i64::MAX)
            ],
            |r| r.get::<_, String>(0),
        )?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Computes and stores the channel's next adaptive poll time after a poll attempt.
    pub fn reschedule_channel(&self, channel_id: &str, success: bool, now: i64) -> ApiResult<i64> {
        self.reschedule_channel_scaled(channel_id, success, now, 0)
    }

    /// Fleet-aware variant of [`Self::reschedule_channel`].
    pub fn reschedule_channel_scaled(
        &self,
        channel_id: &str,
        success: bool,
        now: i64,
        active_channels: usize,
    ) -> ApiResult<i64> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT OR IGNORE INTO tube_channels (channel_id, next_poll_at, updated_at)
             VALUES (?1, 0, ?2)",
            params![channel_id, now],
        )?;
        let (last_upload, failures): (Option<i64>, i64) = tx.query_row(
            "SELECT last_upload_at, poll_failures FROM tube_channels WHERE channel_id = ?1",
            params![channel_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let failures = if success {
            0
        } else {
            u32::try_from(failures.saturating_add(1)).unwrap_or(u32::MAX)
        };
        let next = now
            + adaptive_poll_interval_secs_scaled(
                last_upload,
                now,
                failures,
                jitter_unit_for(channel_id, now),
                self.warm_poll_secs,
                active_channels,
            );
        tx.execute(
            "UPDATE tube_channels SET next_poll_at = ?2, poll_failures = ?3, updated_at = ?4
             WHERE channel_id = ?1",
            params![channel_id, next, i64::from(failures), now],
        )?;
        tx.commit()?;
        Ok(next)
    }

    pub fn count_channels(&self) -> ApiResult<i64> {
        Ok(self
            .conn()?
            .query_row("SELECT COUNT(*) FROM tube_channels", [], |r| r.get(0))?)
    }

    /// Deletes cached channels (and their videos / RSS state) not in `keep_channel_ids`.
    pub fn retain_channels(&self, keep_channel_ids: &[String]) -> ApiResult<usize> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        let keep = json_array(keep_channel_ids)?;
        tx.execute(
            "DELETE FROM tube_videos
             WHERE channel_id NOT IN (SELECT value FROM json_each(?1))",
            params![keep],
        )?;
        tx.execute(
            "DELETE FROM rss_cache WHERE channel_id NOT IN (SELECT value FROM json_each(?1))",
            params![keep],
        )?;
        let removed = tx.execute(
            "DELETE FROM tube_channels
             WHERE channel_id NOT IN (SELECT value FROM json_each(?1))",
            params![keep],
        )?;
        tx.commit()?;
        Ok(removed)
    }

    // ----- videos ----------------------------------------------------------------------------

    /// Upserts feed videos, bumps each channel's `last_upload_at`, and returns the ids that
    /// were newly discovered.
    pub fn upsert_videos(&self, videos: &[CachedVideo], now: i64) -> ApiResult<Vec<String>> {
        if videos.is_empty() {
            return Ok(Vec::new());
        }
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut new_ids = Vec::new();
        let mut latest: HashMap<&str, i64> = HashMap::new();
        {
            let mut exists_stmt =
                tx.prepare_cached("SELECT 1 FROM tube_videos WHERE video_id = ?1")?;
            let mut upsert_stmt = tx.prepare_cached(
                "INSERT INTO tube_videos (
                     video_id, channel_id, title, published_at, duration_secs, kind, views,
                     is_members_only, first_seen_at, enriched_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, CASE WHEN ?10 = 1 THEN ?9 END)
                 ON CONFLICT(video_id) DO UPDATE SET
                     channel_id = excluded.channel_id,
                     title = CASE WHEN excluded.title <> '' THEN excluded.title ELSE tube_videos.title END,
                     published_at = CASE WHEN excluded.published_at > 0
                                         THEN excluded.published_at ELSE tube_videos.published_at END,
                     duration_secs = CASE WHEN ?10 = 1
                                          THEN COALESCE(excluded.duration_secs, tube_videos.duration_secs)
                                          ELSE COALESCE(tube_videos.duration_secs, excluded.duration_secs) END,
                     kind = CASE WHEN ?10 = 1 THEN excluded.kind ELSE tube_videos.kind END,
                     views = CASE WHEN ?10 = 1
                                  THEN COALESCE(excluded.views, tube_videos.views)
                                  ELSE COALESCE(tube_videos.views, excluded.views) END,
                     is_members_only = CASE WHEN ?10 = 1
                                            THEN excluded.is_members_only ELSE tube_videos.is_members_only END,
                     enriched_at = CASE WHEN ?10 = 1 THEN ?9 ELSE tube_videos.enriched_at END",
            )?;
            for video in videos {
                if !mchub_models::is_valid_yt_video_id(&video.video_id)
                    || !mchub_models::is_valid_yt_channel_id(&video.channel_id)
                {
                    continue;
                }
                let existed = exists_stmt
                    .query_row(params![video.video_id], |_| Ok(()))
                    .optional()?
                    .is_some();
                upsert_stmt.execute(params![
                    video.video_id,
                    video.channel_id,
                    super::clean_text(&video.title, 300),
                    video.published_at.max(0),
                    u64_to_i64(video.duration_secs),
                    video.kind.as_str(),
                    u64_to_i64(video.views),
                    i64::from(video.is_members_only),
                    now,
                    i64::from(video.enriched),
                ])?;
                if !existed {
                    new_ids.push(video.video_id.clone());
                }
                let entry = latest.entry(video.channel_id.as_str()).or_insert(0);
                *entry = (*entry).max(video.published_at);
            }
        }
        for (channel_id, published) in latest {
            tx.execute(
                "INSERT INTO tube_channels (channel_id, last_upload_at, next_poll_at, updated_at)
                 VALUES (?1, ?2, 0, ?3)
                 ON CONFLICT(channel_id) DO UPDATE SET
                     last_upload_at = MAX(COALESCE(tube_channels.last_upload_at, 0), excluded.last_upload_at),
                     updated_at = excluded.updated_at",
                params![channel_id, published, now],
            )?;
        }
        tx.commit()?;
        Ok(new_ids)
    }

    /// Videos from `channel_ids` that have not been enriched yet (newest first).
    pub fn unenriched_video_ids(
        &self,
        channel_ids: &[String],
        limit: usize,
    ) -> ApiResult<Vec<String>> {
        if channel_ids.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT video_id FROM tube_videos
             WHERE enriched_at IS NULL AND channel_id IN (SELECT value FROM json_each(?1))
             ORDER BY published_at DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(
            params![
                json_array(channel_ids)?,
                i64::try_from(limit).unwrap_or(i64::MAX)
            ],
            |r| r.get::<_, String>(0),
        )?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Keyset-paginated subscription feed over `(published_at DESC, video_id DESC)`.
    pub fn feed_page(
        &self,
        channel_ids: &[String],
        cursor: Option<&FeedCursor>,
        limit: usize,
    ) -> ApiResult<FeedPage> {
        self.feed_page_filtered(channel_ids, None, cursor, limit)
    }

    /// Keyset-paginated subscription feed with an optional SQL-level `kind` filter applied
    /// before `LIMIT` so filtered tabs (Shorts / Live) always fill a full page.
    pub fn feed_page_filtered(
        &self,
        channel_ids: &[String],
        kinds: Option<&[TubeVideoKind]>,
        cursor: Option<&FeedCursor>,
        limit: usize,
    ) -> ApiResult<FeedPage> {
        let limit = limit.clamp(1, 200);
        if channel_ids.is_empty() {
            return Ok(FeedPage::default());
        }
        let kinds_json: Option<String> = match kinds {
            Some([]) => return Ok(FeedPage::default()),
            Some(list) => {
                let strs: Vec<String> = list.iter().map(|k| k.as_str().to_string()).collect();
                Some(json_array(&strs)?)
            }
            None => None,
        };
        let by_date = channel_ids.len() >= FEED_BY_DATE_FROM_CHANNELS;
        let conn = self.conn()?;
        let mut stmt = conn.prepare_cached(&feed_sql(by_date))?;
        let fetch = i64::try_from(limit + 1).unwrap_or(i64::MAX);
        let rows = stmt.query_map(
            params![
                json_array(channel_ids)?,
                cursor.map_or(i64::MAX, |c| c.published_at),
                cursor.map_or("", |c| c.video_id.as_str()),
                fetch,
                kinds_json.as_deref()
            ],
            map_feed_row,
        )?;
        let mut rows = rows.collect::<Result<Vec<_>, _>>()?;
        let next_cursor = if rows.len() > limit {
            rows.truncate(limit);
            rows.last().map(|r| FeedCursor {
                published_at: r.published_at,
                video_id: r.video_id.clone(),
            })
        } else {
            None
        };
        Ok(FeedPage { rows, next_cursor })
    }

    pub fn get_videos(&self, video_ids: &[String]) -> ApiResult<HashMap<String, FeedVideoRow>> {
        if video_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let conn = self.conn()?;
        let mut stmt = conn.prepare(&format!(
            "{FEED_SELECT} WHERE v.video_id IN (SELECT value FROM json_each(?1))"
        ))?;
        let rows = stmt.query_map(params![json_array(video_ids)?], map_feed_row)?;
        let mut out = HashMap::new();
        for row in rows {
            let row = row?;
            out.insert(row.video_id.clone(), row);
        }
        Ok(out)
    }

    /// Enforces `<= per_channel` videos per channel and the `retention_days` window.
    pub fn prune_videos(
        &self,
        per_channel: usize,
        retention_days: i64,
        now: i64,
    ) -> ApiResult<usize> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        let cutoff = now - retention_days.max(1) * 86_400;
        let mut removed = tx.execute(
            "DELETE FROM tube_videos WHERE published_at < ?1",
            params![cutoff],
        )?;
        removed += tx.execute(
            "DELETE FROM tube_videos WHERE video_id IN (
                 SELECT video_id FROM (
                     SELECT video_id,
                            ROW_NUMBER() OVER (
                                PARTITION BY channel_id
                                ORDER BY published_at DESC, video_id DESC
                            ) AS rn
                     FROM tube_videos
                 ) WHERE rn > ?1
             )",
            params![i64::try_from(per_channel.max(1)).unwrap_or(i64::MAX)],
        )?;
        tx.commit()?;
        Ok(removed)
    }

    // ----- related lists ---------------------------------------------------------------------

    /// Remembers YouTube's related list for `source_id` along with what the videos are.
    /// `videos` may include the source itself; `related` holds ids in YouTube's order and
    /// `tags` the source's own tags, if known. A list that is still fresh is left alone.
    /// Holds no user data.
    pub fn store_related(
        &self,
        source_id: &str,
        related: &[String],
        tags: &[String],
        videos: &[FeedVideoRow],
        now: i64,
    ) -> ApiResult<bool> {
        if !mchub_models::is_valid_yt_video_id(source_id) {
            return Ok(false);
        }
        let tags = tags
            .iter()
            .map(|t| super::clean_text(t, 40))
            .filter(|t| !t.is_empty())
            .take(TAGS_PER_VIDEO)
            .collect::<Vec<_>>()
            .join("\n");
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !tags.is_empty() {
            tx.execute(
                "UPDATE tube_related_sources SET tags = ?2 WHERE video_id = ?1 AND tags <> ?2",
                params![source_id, tags],
            )?;
        }
        let fresh = tx
            .query_row(
                "SELECT 1 FROM tube_related_sources WHERE video_id = ?1 AND fetched_at > ?2",
                params![source_id, now - RELATED_FRESH_SECS],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if fresh {
            tx.commit()?;
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO tube_related_sources (video_id, fetched_at, tags) VALUES (?1, ?2, ?3)
             ON CONFLICT(video_id) DO UPDATE SET fetched_at = excluded.fetched_at",
            params![source_id, now, tags],
        )?;
        // An empty answer keeps the list we already have.
        if !related.is_empty() {
            tx.execute(
                "DELETE FROM tube_related_edges WHERE source_id = ?1",
                params![source_id],
            )?;
            let mut insert = tx.prepare_cached(
                "INSERT INTO tube_related_edges (source_id, rank, related_id) VALUES (?1, ?2, ?3)",
            )?;
            let mut seen = std::collections::HashSet::from([source_id]);
            let ids = related
                .iter()
                .filter(|id| mchub_models::is_valid_yt_video_id(id) && seen.insert(id.as_str()))
                .take(RELATED_PER_SOURCE);
            for (rank, id) in ids.enumerate() {
                insert.execute(params![source_id, i64::try_from(rank).unwrap_or(0), id])?;
            }
        }
        {
            let mut upsert = tx.prepare_cached(
                "INSERT INTO tube_known_videos (
                     video_id, channel_id, channel_name, channel_avatar_url, channel_verified,
                     title, published_at, duration_secs, kind, views, is_members_only, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                 ON CONFLICT(video_id) DO UPDATE SET
                     channel_id = excluded.channel_id,
                     channel_name = excluded.channel_name,
                     channel_avatar_url = COALESCE(excluded.channel_avatar_url,
                                                   tube_known_videos.channel_avatar_url),
                     channel_verified = excluded.channel_verified,
                     title = excluded.title,
                     published_at = CASE WHEN tube_known_videos.published_at > 0
                                         THEN tube_known_videos.published_at
                                         ELSE excluded.published_at END,
                     duration_secs = COALESCE(excluded.duration_secs,
                                              tube_known_videos.duration_secs),
                     kind = excluded.kind,
                     views = COALESCE(excluded.views, tube_known_videos.views),
                     is_members_only = excluded.is_members_only,
                     updated_at = excluded.updated_at",
            )?;
            for v in videos {
                if !mchub_models::is_valid_yt_video_id(&v.video_id)
                    || !mchub_models::is_valid_yt_channel_id(&v.channel_id)
                    || v.title.trim().is_empty()
                {
                    continue;
                }
                upsert.execute(params![
                    v.video_id,
                    v.channel_id,
                    super::clean_text(&v.channel_name, 200),
                    v.channel_avatar_url,
                    i64::from(v.channel_verified),
                    super::clean_text(&v.title, 300),
                    v.published_at.max(0),
                    u64_to_i64(v.duration_secs),
                    v.kind.as_str(),
                    u64_to_i64(v.views),
                    i64::from(v.is_members_only),
                    now,
                ])?;
            }
        }
        tx.commit()?;
        Ok(true)
    }

    /// What YouTube said about `source_ids`: related lists in its own order, the channels in
    /// them, and tags.
    pub fn youtube_facts(&self, source_ids: &[String]) -> ApiResult<YouTubeFacts> {
        let mut facts = YouTubeFacts::default();
        if source_ids.is_empty() {
            return Ok(facts);
        }
        let ids = json_array(source_ids)?;
        let conn = self.conn()?;
        let mut stmt = conn.prepare_cached(
            "SELECT e.source_id, e.related_id, k.channel_id
             FROM tube_related_edges e
             LEFT JOIN tube_known_videos k ON k.video_id = e.related_id
             WHERE e.source_id IN (SELECT value FROM json_each(?1))
             ORDER BY e.source_id, e.rank",
        )?;
        let mut rows = stmt.query(params![ids])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(1)?;
            if let Some(channel) = row.get::<_, Option<String>>(2)? {
                facts.channels.insert(id.clone(), channel);
            }
            facts.related.entry(row.get(0)?).or_default().push(id);
        }
        let mut stmt = conn.prepare_cached(
            "SELECT video_id, tags FROM tube_related_sources
             WHERE video_id IN (SELECT value FROM json_each(?1)) AND tags <> ''",
        )?;
        let mut rows = stmt.query(params![ids])?;
        while let Some(row) = rows.next()? {
            let tags: String = row.get(1)?;
            facts
                .tags
                .insert(row.get(0)?, tags.lines().map(str::to_string).collect());
        }
        Ok(facts)
    }

    /// Median views of each channel's known videos. Channels with too few are left out.
    pub fn usual_views(&self, channel_ids: &[String]) -> ApiResult<HashMap<String, u64>> {
        if channel_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let conn = self.conn()?;
        let mut stmt = conn.prepare_cached(
            "SELECT channel_id, views FROM tube_videos
             WHERE channel_id IN (SELECT value FROM json_each(?1)) AND views > 0
             UNION ALL
             SELECT channel_id, views FROM tube_known_videos
             WHERE channel_id IN (SELECT value FROM json_each(?1)) AND views > 0
               AND video_id NOT IN (SELECT video_id FROM tube_videos)",
        )?;
        let mut views: HashMap<String, Vec<u64>> = HashMap::new();
        let mut rows = stmt.query(params![json_array(channel_ids)?])?;
        while let Some(row) = rows.next()? {
            let count: i64 = row.get(1)?;
            views
                .entry(row.get(0)?)
                .or_default()
                .push(count.unsigned_abs());
        }
        Ok(views
            .into_iter()
            .filter(|(_, views)| views.len() >= USUAL_VIEWS_FROM)
            .map(|(channel, mut views)| {
                let middle = views.len() / 2;
                (channel, *views.select_nth_unstable(middle).1)
            })
            .collect())
    }

    /// Those of `source_ids` whose related list was never fetched, in the given order.
    pub fn without_related(&self, source_ids: &[String]) -> ApiResult<Vec<String>> {
        if source_ids.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.conn()?;
        let mut stmt = conn.prepare_cached(
            "SELECT value FROM json_each(?1)
             WHERE value NOT IN (SELECT video_id FROM tube_related_sources) ORDER BY key",
        )?;
        let rows = stmt.query_map(params![json_array(source_ids)?], |r| r.get(0))?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Everything the cache knows about `video_ids`, from the feed first, then related lists.
    pub fn describe_videos(
        &self,
        video_ids: &[String],
    ) -> ApiResult<HashMap<String, FeedVideoRow>> {
        if video_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut out = HashMap::new();
        {
            let conn = self.conn()?;
            let mut stmt = conn.prepare_cached(&format!(
                "{KNOWN_SELECT} WHERE video_id IN (SELECT value FROM json_each(?1))"
            ))?;
            let rows = stmt.query_map(params![json_array(video_ids)?], map_feed_row)?;
            for row in rows {
                let row = row?;
                out.insert(row.video_id.clone(), row);
            }
        }
        out.extend(self.get_videos(video_ids)?);
        Ok(out)
    }

    pub fn count_videos(&self) -> ApiResult<i64> {
        Ok(self
            .conn()?
            .query_row("SELECT COUNT(*) FROM tube_videos", [], |r| r.get(0))?)
    }

    // ----- branding --------------------------------------------------------------------------

    pub fn get_branding(&self, video_id: &str) -> ApiResult<Option<BrandingRow>> {
        let conn = self.conn()?;
        Ok(conn
            .query_row(
                &format!("{BRANDING_SELECT} WHERE video_id = ?1"),
                params![video_id],
                map_branding,
            )
            .optional()?)
    }

    pub fn get_branding_many(
        &self,
        video_ids: &[String],
    ) -> ApiResult<HashMap<String, BrandingRow>> {
        if video_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let conn = self.conn()?;
        let mut stmt = conn.prepare(&format!(
            "{BRANDING_SELECT} WHERE video_id IN (SELECT value FROM json_each(?1))"
        ))?;
        let rows = stmt.query_map(params![json_array(video_ids)?], map_branding)?;
        let mut out = HashMap::new();
        for row in rows {
            let row = row?;
            out.insert(row.video_id.clone(), row);
        }
        Ok(out)
    }

    /// Stores a DeArrow lookup result (`None`s record "no community branding" so misses are
    /// negatively cached for the TTL too). Dislike data is left untouched.
    pub fn upsert_branding(
        &self,
        video_id: &str,
        dearrow_title: Option<&str>,
        dearrow_thumbnail_url: Option<&str>,
        now: i64,
    ) -> ApiResult<()> {
        self.upsert_branding_many([(video_id, dearrow_title, dearrow_thumbnail_url)], now)
    }

    /// [`Self::upsert_branding`] for several `(video id, title, thumbnail)` at once.
    pub fn upsert_branding_many<'a>(
        &self,
        rows: impl IntoIterator<Item = (&'a str, Option<&'a str>, Option<&'a str>)>,
        now: i64,
    ) -> ApiResult<()> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO tube_branding_cache (video_id, dearrow_title, dearrow_thumbnail_url, fetched_at, dearrow_fetched_at)
                 VALUES (?1, ?2, ?3, ?4, ?4)
                 ON CONFLICT(video_id) DO UPDATE SET
                     dearrow_title = excluded.dearrow_title,
                     dearrow_thumbnail_url = excluded.dearrow_thumbnail_url,
                     fetched_at = excluded.fetched_at,
                     dearrow_fetched_at = excluded.dearrow_fetched_at",
            )?;
            for (video_id, title, thumbnail_url) in rows {
                stmt.execute(params![
                    video_id,
                    non_empty(title),
                    non_empty(thumbnail_url),
                    now
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Stores a Return YouTube Dislike lookup (`None` = unavailable). DeArrow data untouched.
    pub fn upsert_dislikes(
        &self,
        video_id: &str,
        dislike_count: Option<u64>,
        now: i64,
    ) -> ApiResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO tube_branding_cache (video_id, dislike_count, fetched_at, dislikes_fetched_at)
             VALUES (?1, ?2, ?3, ?3)
             ON CONFLICT(video_id) DO UPDATE SET
                 dislike_count = excluded.dislike_count,
                 fetched_at = excluded.fetched_at,
                 dislikes_fetched_at = excluded.dislikes_fetched_at",
            params![video_id, u64_to_i64(dislike_count), now],
        )?;
        Ok(())
    }

    // ----- maintenance -----------------------------------------------------------------------

    /// Prunes expired players/PoTs, stale JS + challenge results, old branding and feed videos.
    pub fn prune(&self, now: i64) -> ApiResult<CachePruneStats> {
        let mut stats = CachePruneStats {
            videos: self.prune_videos(FEED_MAX_VIDEOS_PER_CHANNEL, FEED_RETENTION_DAYS, now)?,
            ..CachePruneStats::default()
        };
        let conn = self.conn()?;
        stats.players = conn.execute(
            "DELETE FROM player_cache WHERE expires_at <= ?1",
            params![now],
        )?;
        stats.pot_tokens =
            conn.execute("DELETE FROM pot_cache WHERE expires_at <= ?1", params![now])?;
        stats.player_js = conn.execute(
            "DELETE FROM player_js WHERE sts NOT IN (
                 SELECT sts FROM player_js ORDER BY updated_at DESC, sts DESC LIMIT ?1
             )",
            params![PLAYER_JS_KEEP],
        )?;
        stats.jsc_results = conn.execute(
            "DELETE FROM jsc_results
             WHERE updated_at < ?1 OR sts NOT IN (SELECT sts FROM player_js)",
            params![now - JSC_RESULT_MAX_AGE_SECS],
        )?;
        stats.branding = conn.execute(
            "DELETE FROM tube_branding_cache WHERE fetched_at < ?1",
            params![now - BRANDING_PRUNE_AGE_SECS],
        )?;
        stats.related_sources = conn.execute(
            "DELETE FROM tube_related_sources WHERE fetched_at < ?1 OR video_id NOT IN (
                 SELECT video_id FROM tube_related_sources ORDER BY fetched_at DESC LIMIT ?2
             )",
            params![now - RELATED_MAX_AGE_SECS, RELATED_MAX_SOURCES],
        )?;
        conn.execute(
            "DELETE FROM tube_related_edges
             WHERE source_id NOT IN (SELECT video_id FROM tube_related_sources)",
            [],
        )?;
        conn.execute(
            "DELETE FROM tube_known_videos WHERE updated_at < ?1 OR video_id NOT IN (
                 SELECT video_id FROM tube_known_videos ORDER BY updated_at DESC LIMIT ?2
             )",
            params![now - RELATED_MAX_AGE_SECS, KNOWN_MAX_VIDEOS],
        )?;
        drop(conn);
        stats.music_kv = self.prune_music_kv(now)?;
        Ok(stats)
    }

    pub fn checkpoint(&self) {
        if let Ok(conn) = self.conn() {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE); PRAGMA optimize;");
        }
    }
}

const CHANNEL_SELECT: &str = "SELECT channel_id, name, handle, avatar_url, verified,
    subscriber_count_text, last_upload_at, next_poll_at, poll_failures, enriched_at, updated_at
    FROM tube_channels";

const FEED_SELECT: &str = "SELECT v.video_id, v.channel_id, v.title, v.published_at,
    v.duration_secs, v.kind, v.views, v.is_members_only,
    COALESCE(c.name, ''), c.avatar_url, COALESCE(c.verified, 0)
    FROM tube_videos v
    LEFT JOIN tube_channels c ON c.channel_id = v.channel_id";

/// One page of the feed. With many channels nearly every recent video qualifies, so `by_date`
/// walks the videos newest first and stops when the page is full; the `+` keeps SQLite off the
/// per-channel index, which would read and sort everything those channels ever posted. With few
/// channels that is the short way round.
fn feed_sql(by_date: bool) -> String {
    let plus = if by_date { "+" } else { "" };
    format!(
        "{FEED_SELECT}
         WHERE {plus}v.channel_id IN (SELECT value FROM json_each(?1))
           AND (v.published_at, v.video_id) < (?2, ?3)
           AND (?5 IS NULL OR v.kind IN (SELECT value FROM json_each(?5)))
         ORDER BY v.published_at DESC, v.video_id DESC
         LIMIT ?4"
    )
}

/// Same columns as [`FEED_SELECT`].
const KNOWN_SELECT: &str = "SELECT video_id, channel_id, title, published_at, duration_secs,
    kind, views, is_members_only, channel_name, channel_avatar_url, channel_verified
    FROM tube_known_videos";

const BRANDING_SELECT: &str = "SELECT video_id, dearrow_title, dearrow_thumbnail_url,
    dislike_count, fetched_at, dearrow_fetched_at, dislikes_fetched_at
    FROM tube_branding_cache";

fn upsert_channel_with(conn: &Connection, meta: &ChannelMetaUpdate, now: i64) -> ApiResult<()> {
    if !mchub_models::is_valid_yt_channel_id(&meta.channel_id) {
        return Err(ApiError::BadRequest("Invalid YouTube channel id".into()));
    }
    let name = meta
        .name
        .as_deref()
        .map(|n| super::clean_text(n, 200))
        .unwrap_or_default();
    conn.execute(
        "INSERT INTO tube_channels (
             channel_id, name, handle, avatar_url, verified, subscriber_count_text,
             next_poll_at, enriched_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, COALESCE(?5, 0), ?6, 0, CASE WHEN ?7 = 1 THEN ?8 END, ?8)
         ON CONFLICT(channel_id) DO UPDATE SET
             name = CASE WHEN excluded.name <> '' THEN excluded.name ELSE tube_channels.name END,
             handle = COALESCE(excluded.handle, tube_channels.handle),
             avatar_url = COALESCE(excluded.avatar_url, tube_channels.avatar_url),
             verified = COALESCE(?5, tube_channels.verified),
             subscriber_count_text = COALESCE(excluded.subscriber_count_text, tube_channels.subscriber_count_text),
             enriched_at = CASE WHEN ?7 = 1 THEN ?8 ELSE tube_channels.enriched_at END,
             updated_at = ?8",
        params![
            meta.channel_id,
            name,
            non_empty(meta.handle.as_deref()),
            non_empty(meta.avatar_url.as_deref()),
            meta.verified.map(i64::from),
            non_empty(meta.subscriber_count_text.as_deref()),
            i64::from(meta.enriched),
            now
        ],
    )?;
    Ok(())
}

fn map_player_js(r: &rusqlite::Row<'_>) -> rusqlite::Result<PlayerJsRow> {
    Ok(PlayerJsRow {
        sts: r.get(0)?,
        variant: r.get(1)?,
        player_hash: r.get(2)?,
        preprocessed_js: r.get(3)?,
        updated_at: r.get(4)?,
    })
}

fn map_channel(r: &rusqlite::Row<'_>) -> rusqlite::Result<CachedChannel> {
    Ok(CachedChannel {
        channel_id: r.get(0)?,
        name: r.get(1)?,
        handle: r.get(2)?,
        avatar_url: r.get(3)?,
        verified: r.get::<_, i64>(4)? != 0,
        subscriber_count_text: r.get(5)?,
        last_upload_at: r.get(6)?,
        next_poll_at: r.get(7)?,
        poll_failures: u32::try_from(r.get::<_, i64>(8)?).unwrap_or(u32::MAX),
        enriched_at: r.get(9)?,
        updated_at: r.get(10)?,
    })
}

fn map_feed_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<FeedVideoRow> {
    Ok(FeedVideoRow {
        video_id: r.get(0)?,
        channel_id: r.get(1)?,
        title: r.get(2)?,
        published_at: r.get(3)?,
        duration_secs: i64_to_u64(r.get(4)?),
        kind: TubeVideoKind::parse(&r.get::<_, String>(5)?),
        views: i64_to_u64(r.get(6)?),
        is_members_only: r.get::<_, i64>(7)? != 0,
        channel_name: r.get(8)?,
        channel_avatar_url: r.get(9)?,
        channel_verified: r.get::<_, i64>(10)? != 0,
    })
}

fn map_branding(r: &rusqlite::Row<'_>) -> rusqlite::Result<BrandingRow> {
    Ok(BrandingRow {
        video_id: r.get(0)?,
        dearrow_title: r.get(1)?,
        dearrow_thumbnail_url: r.get(2)?,
        dislike_count: i64_to_u64(r.get(3)?),
        fetched_at: r.get(4)?,
        dearrow_fetched_at: r.get(5)?,
        dislikes_fetched_at: r.get(6)?,
    })
}

// ---------------------------------------------------------------------------------------------
// Bounded thumbnail disk cache
// ---------------------------------------------------------------------------------------------

/// Default byte cap for `{data_dir}/tube-thumbs/`.
pub const THUMB_CACHE_DEFAULT_MAX_BYTES: u64 = 128 * 1024 * 1024;
/// Largest single image accepted into the disk cache.
pub const THUMB_CACHE_MAX_ENTRY_BYTES: usize = 4 * 1024 * 1024;
const THUMB_TMP_PREFIX: &str = ".tmp-";
const THUMB_EXT: &str = "img";
const THUMB_STALE_TMP_SECS: u64 = 3_600;
/// How old an image's "last used" date may get before reading it writes a new one.
const THUMB_TOUCH_AFTER: Duration = Duration::from_secs(3_600);

struct ThumbInner {
    dir: PathBuf,
    max_bytes: u64,
    total_bytes: AtomicU64,
    evict_lock: Mutex<()>,
}

/// Bounded, LRU-by-mtime thumbnail cache with atomic temp-file + rename writes.
#[derive(Clone)]
pub struct ThumbDiskCache {
    inner: Arc<ThumbInner>,
}

impl ThumbDiskCache {
    /// Opens `{data_dir}/tube-thumbs/` with the default 128 MiB cap.
    pub fn open(data_dir: &Path) -> std::io::Result<Self> {
        Self::with_dir(
            data_dir.join(TUBE_THUMB_DIR_NAME),
            THUMB_CACHE_DEFAULT_MAX_BYTES,
        )
    }

    pub fn with_dir(dir: PathBuf, max_bytes: u64) -> std::io::Result<Self> {
        std::fs::create_dir_all(&dir)?;
        crate::db::tighten_dir_permissions(&dir);
        let cache = Self {
            inner: Arc::new(ThumbInner {
                dir,
                max_bytes: max_bytes.max(64 * 1024),
                total_bytes: AtomicU64::new(0),
                evict_lock: Mutex::new(()),
            }),
        };
        let total = cache.rescan_blocking();
        cache.inner.total_bytes.store(total, Ordering::Relaxed);
        if total > cache.inner.max_bytes {
            cache.evict_blocking();
        }
        Ok(cache)
    }

    pub fn dir(&self) -> &Path {
        &self.inner.dir
    }

    pub fn max_bytes(&self) -> u64 {
        self.inner.max_bytes
    }

    pub fn total_bytes(&self) -> u64 {
        self.inner.total_bytes.load(Ordering::Relaxed)
    }

    /// Maps an arbitrary cache key onto a traversal-proof file name:
    /// `{sanitized-prefix}-{sha256[..16]}.img` using only `[A-Za-z0-9_-]`.
    pub fn sanitize_key(key: &str) -> String {
        let digest = hex::encode(Sha256::digest(key.as_bytes()));
        let prefix: String = key
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .take(64)
            .collect();
        let prefix = prefix.trim_matches('_');
        let prefix = if prefix.is_empty() { "k" } else { prefix };
        format!("{prefix}-{}.{THUMB_EXT}", &digest[..16])
    }

    fn path_for(&self, key: &str) -> PathBuf {
        self.inner.dir.join(Self::sanitize_key(key))
    }

    pub fn get_blocking(&self, key: &str) -> Option<Bytes> {
        use std::io::Read as _;
        let path = self.path_for(key);
        let mut file = std::fs::File::open(&path).ok()?;
        let mut data = Vec::new();
        file.read_to_end(&mut data).ok()?;
        // The date is only there to find what nobody looks at, so it need not be exact: a page
        // of images seen again must not turn into a page of disk writes.
        let used_lately = file
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age < THUMB_TOUCH_AFTER));
        if !used_lately {
            if let Ok(file) = std::fs::File::options().write(true).open(&path) {
                let _ = file.set_modified(SystemTime::now());
            }
        }
        Some(Bytes::from(data))
    }

    pub fn put_blocking(&self, key: &str, data: &[u8]) -> std::io::Result<()> {
        if data.is_empty() || data.len() > THUMB_CACHE_MAX_ENTRY_BYTES {
            return Ok(());
        }
        use std::io::Write as _;
        let final_path = self.path_for(key);
        let previous = std::fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
        let tmp_path = self.inner.dir.join(format!(
            "{THUMB_TMP_PREFIX}{}",
            uuid::Uuid::new_v4().simple()
        ));
        let write_result = (|| {
            let mut file = std::fs::File::create(&tmp_path)?;
            file.write_all(data)?;
            file.flush()?;
            std::fs::rename(&tmp_path, &final_path)
        })();
        if let Err(err) = write_result {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
        let total = self.adjust_total(data.len() as u64, previous);
        if total > self.inner.max_bytes {
            self.evict_blocking();
        }
        Ok(())
    }

    pub fn remove_blocking(&self, key: &str) -> bool {
        let path = self.path_for(key);
        let len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        if std::fs::remove_file(&path).is_ok() {
            self.adjust_total(0, len);
            true
        } else {
            false
        }
    }

    /// Atomically applies `+added -removed` to the tracked byte total and returns the result.
    fn adjust_total(&self, added: u64, removed: u64) -> u64 {
        let apply = |cur: u64| cur.saturating_add(added).saturating_sub(removed);
        match self
            .inner
            .total_bytes
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| Some(apply(cur)))
        {
            Ok(prev) | Err(prev) => apply(prev),
        }
    }

    pub async fn get(&self, key: &str) -> Option<Bytes> {
        let this = self.clone();
        let key = key.to_string();
        tokio::task::spawn_blocking(move || this.get_blocking(&key))
            .await
            .ok()
            .flatten()
    }

    pub async fn put(&self, key: &str, data: Bytes) -> std::io::Result<()> {
        let this = self.clone();
        let key = key.to_string();
        tokio::task::spawn_blocking(move || this.put_blocking(&key, &data))
            .await
            .map_err(std::io::Error::other)?
    }

    /// Sums cached file sizes and removes stale temp files.
    fn rescan_blocking(&self) -> u64 {
        let Ok(entries) = std::fs::read_dir(&self.inner.dir) else {
            return 0;
        };
        let mut total = 0u64;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            if name.starts_with(THUMB_TMP_PREFIX) {
                let stale = meta
                    .modified()
                    .ok()
                    .and_then(|m| m.elapsed().ok())
                    .is_none_or(|age| age > Duration::from_secs(THUMB_STALE_TMP_SECS));
                if stale {
                    let _ = std::fs::remove_file(entry.path());
                }
                continue;
            }
            total += meta.len();
        }
        total
    }

    /// Evicts least-recently-used (oldest mtime) entries until usage is <= 90% of the cap.
    pub fn evict_blocking(&self) -> usize {
        let _guard = self
            .inner
            .evict_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Ok(entries) = std::fs::read_dir(&self.inner.dir) else {
            return 0;
        };
        let mut files: Vec<(SystemTime, u64, PathBuf)> = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name();
                if name.to_string_lossy().starts_with(THUMB_TMP_PREFIX) {
                    return None;
                }
                let meta = entry.metadata().ok()?;
                meta.is_file().then(|| {
                    (
                        meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                        meta.len(),
                        entry.path(),
                    )
                })
            })
            .collect();
        let mut total: u64 = files.iter().map(|(_, len, _)| *len).sum();
        let target = self.inner.max_bytes / 10 * 9;
        files.sort_by_key(|(mtime, _, _)| *mtime);
        let mut removed = 0usize;
        for (_, len, path) in files {
            if total <= target {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                total = total.saturating_sub(len);
                removed += 1;
            }
        }
        self.inner.total_bytes.store(total, Ordering::Relaxed);
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn temp_cache() -> (tempfile::TempDir, TubeCache) {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = TubeCache::open(dir.path()).expect("open cache");
        (dir, cache)
    }

    fn vid(n: usize) -> String {
        format!("vid{n:08}")
    }

    fn chan(n: usize) -> String {
        format!("UC{:022}", n)
    }

    fn video(n: usize, channel: &str, published_at: i64) -> CachedVideo {
        CachedVideo {
            video_id: vid(n),
            channel_id: channel.to_string(),
            title: format!("Video {n}"),
            published_at,
            duration_secs: None,
            kind: TubeVideoKind::Video,
            views: None,
            is_members_only: false,
            enriched: false,
        }
    }

    fn known(n: usize, channel: &str, published_at: i64) -> FeedVideoRow {
        FeedVideoRow {
            video_id: vid(n),
            channel_id: channel.to_string(),
            title: format!("Known {n}"),
            published_at,
            duration_secs: Some(60),
            kind: TubeVideoKind::Video,
            views: Some(5),
            is_members_only: false,
            channel_name: "Known channel".into(),
            channel_avatar_url: None,
            channel_verified: false,
        }
    }

    /// Every page of the feed, as the ids of its videos.
    fn feed_pages(
        cache: &TubeCache,
        channels: &[String],
        kinds: Option<&[TubeVideoKind]>,
    ) -> Vec<Vec<String>> {
        let mut pages = Vec::new();
        let mut cursor = None;
        loop {
            let page = cache
                .feed_page_filtered(channels, kinds, cursor.as_ref(), 7)
                .unwrap();
            pages.push(page.rows.into_iter().map(|r| r.video_id).collect());
            cursor = page.next_cursor;
            if cursor.is_none() {
                return pages;
            }
        }
    }

    #[test]
    fn the_feed_is_the_same_for_few_and_for_many_channels() {
        let (_dir, cache) = temp_cache();
        let videos: Vec<CachedVideo> = (0..90)
            .map(|n| {
                // Several videos share each date, and every third is from a channel not followed.
                let mut video = video(n, &chan(n % 6), 1_000 + (n as i64 * 7) % 20);
                if n % 4 == 0 {
                    video.kind = TubeVideoKind::Short;
                }
                video
            })
            .collect();
        cache.upsert_videos(&videos, 2_000).unwrap();

        let few: Vec<String> = (0..4).map(chan).collect();
        let mut many = few.clone();
        many.extend((100..100 + FEED_BY_DATE_FROM_CHANNELS).map(chan));
        for kinds in [None, Some(&[TubeVideoKind::Short][..])] {
            let pages = feed_pages(&cache, &few, kinds);
            assert_eq!(pages, feed_pages(&cache, &many, kinds));

            let mut expected: Vec<&CachedVideo> = videos
                .iter()
                .filter(|v| few.contains(&v.channel_id))
                .filter(|v| kinds.is_none_or(|kinds| kinds.contains(&v.kind)))
                .collect();
            expected.sort_by_key(|v| std::cmp::Reverse((v.published_at, v.video_id.clone())));
            let expected: Vec<String> = expected.iter().map(|v| v.video_id.clone()).collect();
            assert_eq!(pages.concat(), expected);
        }
    }

    #[test]
    fn a_feed_of_many_channels_does_not_read_them_all() {
        let (_dir, cache) = temp_cache();
        let conn = cache.conn().unwrap();
        let mut stmt = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {}", feed_sql(true)))
            .unwrap();
        let steps: Vec<String> = stmt
            .query_map(params!["[]", 0, "", 31, None::<String>], |row| row.get(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let steps = steps.join("\n");
        assert!(steps.contains("idx_tube_videos_published"), "{steps}");
        assert!(!steps.contains("ORDER BY"), "sorts everything: {steps}");
    }

    #[test]
    fn related_lists_keep_order_refresh_daily_and_age_out() {
        let (_dir, cache) = temp_cache();
        let now = 1_800_000_000;
        let videos: Vec<FeedVideoRow> = (0..4).map(|n| known(n, &chan(1), 100)).collect();
        let list = vec![vid(3), vid(0), vid(2), vid(1), "bad id".to_string()];
        let tags = vec!["Tide pools".to_string(), " \n ".to_string(), "sea".into()];
        assert!(cache
            .store_related(&vid(0), &list, &[], &videos, now)
            .unwrap());
        // The source itself and invalid ids are left out.
        let expected = vec![vid(3), vid(2), vid(1)];
        let facts = cache.youtube_facts(&[vid(0)]).unwrap();
        assert_eq!(facts.related[&vid(0)], expected);
        assert_eq!(facts.channels[&vid(3)], chan(1));
        assert!(facts.tags.is_empty());

        // Fresh lists are left alone but still gain tags; empty answers never wipe anything.
        assert!(!cache
            .store_related(&vid(0), &[vid(1)], &tags, &[], now + 60)
            .unwrap());
        let later = now + RELATED_FRESH_SECS + 1;
        assert!(cache.store_related(&vid(0), &[], &[], &[], later).unwrap());
        let facts = cache.youtube_facts(&[vid(0)]).unwrap();
        assert_eq!(facts.related[&vid(0)], expected);
        assert_eq!(facts.tags[&vid(0)], vec!["Tide pools", "sea"]);

        assert_eq!(
            cache.without_related(&[vid(9), vid(0), vid(8)]).unwrap(),
            vec![vid(9), vid(8)]
        );

        cache.prune(later).unwrap();
        assert_eq!(cache.describe_videos(&[vid(1)]).unwrap().len(), 1);
        cache.prune(later + RELATED_MAX_AGE_SECS + 1).unwrap();
        assert_eq!(
            cache.youtube_facts(&[vid(0)]).unwrap(),
            YouTubeFacts::default()
        );
        assert!(cache.describe_videos(&[vid(1)]).unwrap().is_empty());
    }

    #[test]
    fn usual_views_is_the_median_and_needs_enough_videos() {
        let (_dir, cache) = temp_cache();
        let mut videos: Vec<FeedVideoRow> = (0..5).map(|n| known(n, &chan(1), 100)).collect();
        for (video, views) in videos.iter_mut().zip([10, 9_000_000, 30, 20, 40]) {
            video.views = Some(views);
        }
        videos.push(known(9, &chan(2), 100));
        cache
            .store_related(&vid(8), &[vid(1)], &[], &videos, 1_000)
            .unwrap();
        let usual = cache.usual_views(&[chan(1), chan(2), chan(3)]).unwrap();
        assert_eq!(usual, HashMap::from([(chan(1), 30)]));
        assert!(cache.usual_views(&[]).unwrap().is_empty());
    }

    #[test]
    fn describe_videos_prefers_the_feed_and_omits_unknown_dates() {
        let (_dir, cache) = temp_cache();
        cache
            .store_related(&vid(0), &[vid(1)], &[], &[known(1, &chan(1), 0)], 1_000)
            .unwrap();
        let row = cache.describe_videos(&[vid(1)]).unwrap()[&vid(1)].clone();
        let summary = row.to_summary(&crate::tube::test_crypto(), 2_000);
        assert_eq!((summary.published_at, summary.published_text), (None, None));

        cache
            .upsert_videos(&[video(1, &chan(1), 900)], 1_000)
            .unwrap();
        assert_eq!(
            cache.describe_videos(&[vid(1)]).unwrap()[&vid(1)].title,
            "Video 1"
        );
    }

    #[test]
    fn opens_separate_wal_database() {
        let (dir, cache) = temp_cache();
        assert_eq!(cache.path(), dir.path().join("tube-cache.sqlite"));
        let mode: String = cache
            .conn()
            .unwrap()
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
        // Reopen is idempotent.
        drop(cache);
        TubeCache::open(dir.path()).expect("reopen");
    }

    #[test]
    fn player_visitor_pot_and_jsc_roundtrip() {
        let (_dir, cache) = temp_cache();
        cache.set_visitor_data("CgtWSVM", 100).unwrap();
        assert_eq!(
            cache.get_visitor_data(50, 120).unwrap(),
            Some(("CgtWSVM".to_string(), 100))
        );
        assert_eq!(cache.get_visitor_data(10, 120).unwrap(), None);

        cache
            .put_player("dQw4w9WgXcQ", "ios", "{}", 200, 100)
            .unwrap();
        assert_eq!(
            cache
                .get_player("dQw4w9WgXcQ", "ios", 150)
                .unwrap()
                .as_deref(),
            Some("{}")
        );
        assert_eq!(cache.get_player("dQw4w9WgXcQ", "ios", 250).unwrap(), None);
        assert_eq!(cache.count_players(150).unwrap(), 1);

        cache.put_pot("visitor:abc", "tok", 500, 100).unwrap();
        assert_eq!(
            cache.get_pot("visitor:abc", 400).unwrap().as_deref(),
            Some("tok")
        );
        assert_eq!(cache.get_pot("visitor:abc", 600).unwrap(), None);

        cache
            .put_player_js(&PlayerJsRow {
                sts: 20_000,
                variant: "main".into(),
                player_hash: "abcd1234".into(),
                preprocessed_js: "var x;".into(),
                updated_at: 100,
            })
            .unwrap();
        assert_eq!(
            cache.latest_player_js(Some("main")).unwrap().unwrap().sts,
            20_000
        );
        assert!(cache.get_player_js_by_hash("abcd1234").unwrap().is_some());
        cache
            .put_jsc_result(20_000, "n", "in1", "out1", 100)
            .unwrap();
        cache
            .put_jsc_result(20_000, "n", "in2", "out2", 100)
            .unwrap();
        let batch = cache
            .get_jsc_results(20_000, "n", &["in1".into(), "in2".into(), "in3".into()])
            .unwrap();
        assert_eq!(batch.len(), 2);
        assert_eq!(
            cache.get_jsc_result(20_000, "n", "in1").unwrap().as_deref(),
            Some("out1")
        );

        let stats = cache.prune(1_000).unwrap();
        assert_eq!(stats.players, 1);
        assert_eq!(stats.pot_tokens, 1);
    }

    #[test]
    fn client_health_backoff_grows_and_resets() {
        let (_dir, cache) = temp_cache();
        let first = cache.record_client_failure("ios", "boom", 1_000).unwrap();
        assert_eq!(first.consecutive_failures, 1);
        assert_eq!(first.backoff_until, Some(1_030));
        let second = cache.record_client_failure("ios", "boom", 1_000).unwrap();
        assert_eq!(second.backoff_until, Some(1_060));
        assert_eq!(
            cache.client_backoff_until("ios", 1_010).unwrap(),
            Some(1_060)
        );
        let entries = cache.client_health_entries(1_010).unwrap();
        assert!(!entries[0].healthy);
        cache.record_client_success("ios", 1_020).unwrap();
        assert_eq!(cache.client_backoff_until("ios", 1_020).unwrap(), None);
        assert!(cache.client_health_entries(1_020).unwrap()[0].healthy);
    }

    #[test]
    fn adaptive_schedule_tiers_backoff_and_jitter() {
        let now = 10_000_000;
        assert_eq!(
            adaptive_poll_interval_secs(Some(now - 3_600), now, 0, 0.0),
            15 * 60
        );
        assert_eq!(
            adaptive_poll_interval_secs(Some(now - 3 * 86_400), now, 0, 0.0),
            60 * 60
        );
        assert_eq!(
            adaptive_poll_interval_secs(Some(now - 30 * 86_400), now, 0, 0.0),
            360 * 60
        );
        assert_eq!(adaptive_poll_interval_secs(None, now, 0, 0.0), 60 * 60);
        assert_eq!(
            adaptive_poll_interval_secs(Some(now - 3_600), now, 2, 0.0),
            60 * 60
        );
        assert_eq!(
            adaptive_poll_interval_secs(Some(now), now, 30, 0.0),
            15 * 60 * 64
        );
        assert_eq!(
            adaptive_poll_interval_secs(Some(now - 30 * 86_400), now, 30, 0.0),
            24 * 3_600,
            "backoff is capped at 24h"
        );
        assert_eq!(adaptive_poll_interval_secs(Some(now), now, 0, 1.0), 990);
        assert_eq!(adaptive_poll_interval_secs(Some(now), now, 0, -1.0), 810);

        // Fleet scaling preserves speed for <=150 channels and scales gently for large lists.
        assert_eq!(
            adaptive_poll_interval_secs_scaled(Some(now - 3_600), now, 0, 0.0, POLL_WARM_SECS, 80),
            15 * 60
        );
        let large_hot = adaptive_poll_interval_secs_scaled(
            Some(now - 3_600),
            now,
            0,
            0.0,
            POLL_WARM_SECS,
            2_266,
        );
        assert!(
            (45 * 60..=60 * 60).contains(&large_hot),
            "hot interval for 2266 channels should stay ~1h: {large_hot}s"
        );
        let large_dormant = adaptive_poll_interval_secs_scaled(
            Some(now - 60 * 86_400),
            now,
            0,
            0.0,
            POLL_WARM_SECS,
            2_266,
        );
        assert_eq!(large_dormant, POLL_MAX_BACKOFF_SECS);
        let j = jitter_unit_for("UCabc", 42);
        assert!((-1.0..=1.0).contains(&j));
    }

    #[test]
    fn due_channels_and_rescheduling() {
        let (_dir, cache) = temp_cache();
        let now = 1_000_000;
        let a = chan(1);
        let b = chan(2);
        cache
            .ensure_channels(std::slice::from_ref(&a), now)
            .unwrap();
        let due = cache
            .due_channels(&[a.clone(), b.clone()], now, 10)
            .unwrap();
        assert_eq!(
            due.len(),
            2,
            "uncached and placeholder channels are both due"
        );
        cache
            .upsert_videos(&[video(1, &a, now - 600)], now)
            .unwrap();
        let next = cache.record_rss_success(&a, Some("etag-1"), now).unwrap();
        assert!((now + 810..=now + 990).contains(&next));
        let due = cache
            .due_channels(&[a.clone(), b.clone()], now, 10)
            .unwrap();
        assert_eq!(due, vec![b.clone()]);
        assert_eq!(
            cache.get_rss_state(&a).unwrap().unwrap().etag.as_deref(),
            Some("etag-1")
        );

        let fail_next = cache.record_rss_failure(&b, "timeout", now).unwrap();
        assert!(fail_next > now + 3_000);
        let health = cache.feed_health_for(&[a.clone(), b.clone()], now).unwrap();
        assert_eq!(health.total_channels, 2);
        assert_eq!(health.stale_channels, 1);
        assert_eq!(health.last_poll_at, Some(now));
        assert_eq!(cache.count_channels().unwrap(), 2);
        assert_eq!(cache.retain_channels(std::slice::from_ref(&a)).unwrap(), 1);
        assert_eq!(cache.count_channels().unwrap(), 1);
    }

    #[test]
    fn feed_pagination_enrichment_and_pruning() {
        let (_dir, cache) = temp_cache();
        let now = 50_000_000;
        let a = chan(1);
        let b = chan(2);
        cache
            .upsert_channel(
                &ChannelMetaUpdate {
                    channel_id: a.clone(),
                    name: Some("Alpha".into()),
                    verified: Some(true),
                    ..Default::default()
                },
                now,
            )
            .unwrap();
        let mut videos = Vec::new();
        for i in 0..40 {
            videos.push(video(i, &a, now - (i as i64) * 60));
        }
        for i in 40..45 {
            videos.push(video(i, &b, now - (i as i64) * 60));
        }
        let new_ids = cache.upsert_videos(&videos, now).unwrap();
        assert_eq!(new_ids.len(), 45);
        assert!(cache.upsert_videos(&videos[..2], now).unwrap().is_empty());
        assert_eq!(
            cache.get_channel(&a).unwrap().unwrap().last_upload_at,
            Some(now)
        );

        // Enrichment overwrites kind/duration; plain RSS refresh does not.
        let mut enriched = video(0, &a, now);
        enriched.kind = TubeVideoKind::Short;
        enriched.duration_secs = Some(42);
        enriched.enriched = true;
        cache.upsert_videos(&[enriched], now).unwrap();
        cache.upsert_videos(&[video(0, &a, now)], now).unwrap();
        let row = cache
            .get_videos(&[vid(0)])
            .unwrap()
            .remove(&vid(0))
            .unwrap();
        assert_eq!(row.kind, TubeVideoKind::Short);
        assert_eq!(row.duration_secs, Some(42));
        assert_eq!(row.channel_name, "Alpha");
        assert!(row.channel_verified);
        assert!(!cache
            .unenriched_video_ids(std::slice::from_ref(&a), 5)
            .unwrap()
            .contains(&vid(0)));

        let channels = vec![a.clone(), b.clone()];
        let mut seen = Vec::new();
        let mut cursor = None;
        loop {
            let page = cache.feed_page(&channels, cursor.as_ref(), 10).unwrap();
            seen.extend(page.rows.iter().map(|r| r.video_id.clone()));
            match page.next_cursor {
                Some(c) => {
                    let encoded = c.encode();
                    cursor = Some(FeedCursor::parse(&encoded).unwrap());
                }
                None => break,
            }
        }
        assert_eq!(seen.len(), 45);
        assert_eq!(seen.first(), Some(&vid(0)));
        let unique: HashSet<_> = seen.iter().collect();
        assert_eq!(unique.len(), 45);

        let crypto = crate::tube::test_crypto();
        let summary = row.to_summary(&crypto, now);
        assert!(summary.thumbnail_url.starts_with("/api/hub/tube/img/vi/"));
        assert_eq!(summary.published_text.as_deref(), Some("just now"));

        // Old video beyond retention is removed; channel A capped at 30.
        cache
            .upsert_videos(&[video(99, &b, now - 200 * 86_400)], now)
            .unwrap();
        let removed = cache
            .prune_videos(FEED_MAX_VIDEOS_PER_CHANNEL, FEED_RETENTION_DAYS, now)
            .unwrap();
        assert_eq!(removed, 11);
        assert_eq!(cache.count_videos().unwrap(), 35);
        assert!(FeedCursor::parse("12.bad").is_none());
    }

    #[test]
    fn branding_cache_tracks_sources_independently() {
        let (_dir, cache) = temp_cache();
        cache
            .upsert_branding("dQw4w9WgXcQ", Some("Better title"), None, 1_000)
            .unwrap();
        cache
            .upsert_dislikes("dQw4w9WgXcQ", Some(12), 2_000)
            .unwrap();
        let row = cache.get_branding("dQw4w9WgXcQ").unwrap().unwrap();
        assert_eq!(row.dearrow_title.as_deref(), Some("Better title"));
        assert_eq!(row.dislike_count, Some(12));
        assert!(row.dearrow_fresh(1_000 + BRANDING_TTL_SECS - 1));
        assert!(!row.dearrow_fresh(1_000 + BRANDING_TTL_SECS));
        assert!(row.dislikes_fresh(2_000));
        let many = cache
            .get_branding_many(&["dQw4w9WgXcQ".into(), "aaaaaaaaaaa".into()])
            .unwrap();
        assert_eq!(many.len(), 1);
    }

    #[test]
    fn thumb_cache_sanitizes_keys_and_evicts_lru() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = ThumbDiskCache::with_dir(dir.path().join("thumbs"), 64 * 1024).unwrap();
        let name = ThumbDiskCache::sanitize_key("../../etc/passwd");
        assert!(!name.contains('/') && !name.contains(".."));
        assert!(name.ends_with(".img"));
        assert_ne!(
            ThumbDiskCache::sanitize_key("a/b"),
            ThumbDiskCache::sanitize_key("a_b")
        );

        let chunk = vec![7u8; 20 * 1024];
        let set_age = |key: &str, secs: u64| {
            std::fs::File::options()
                .write(true)
                .open(cache.path_for(key))
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(secs))
                .unwrap();
        };
        cache.put_blocking("first", &chunk).unwrap();
        set_age("first", 600);
        cache.put_blocking("second", &chunk).unwrap();
        set_age("second", 300);
        cache.put_blocking("third", &chunk).unwrap();
        set_age("third", 120);
        assert_eq!(cache.get_blocking("second").as_deref(), Some(&chunk[..]));
        cache.put_blocking("fourth", &chunk).unwrap();
        assert!(cache.total_bytes() <= cache.max_bytes());
        assert!(
            cache.get_blocking("first").is_none(),
            "oldest entry evicted"
        );
        assert!(cache.get_blocking("fourth").is_some());
        assert!(cache.remove_blocking("fourth"));
        let leftovers: Vec<_> = std::fs::read_dir(cache.dir())
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(THUMB_TMP_PREFIX)
            })
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn upgrades_v1_cache_without_losing_data_and_rebuilds_unknown_version() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join(TUBE_CACHE_FILE_NAME);
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE visitor_session (
                     id INTEGER PRIMARY KEY CHECK (id = 1),
                     visitor_data TEXT NOT NULL,
                     updated_at INTEGER NOT NULL
                 );
                 CREATE TABLE player_cache (
                     video_id TEXT NOT NULL,
                     client TEXT NOT NULL,
                     payload_json TEXT NOT NULL,
                     expires_at INTEGER NOT NULL,
                     updated_at INTEGER NOT NULL,
                     PRIMARY KEY (video_id, client)
                 ) WITHOUT ROWID;
                 INSERT INTO visitor_session (id, visitor_data, updated_at)
                     VALUES (1, 'CgtWMVZpc2l0b3I', 100);
                 INSERT INTO player_cache (video_id, client, payload_json, expires_at, updated_at)
                     VALUES ('phLb_SoPBlA', 'audio', '{\"ok\":true}', 9999, 100);
                 PRAGMA user_version = 1;",
            )
            .unwrap();
        }
        let upgraded = TubeCache::open_at(&db_path).expect("v1 -> v2 upgrade succeeds");
        let version: i64 = upgraded
            .conn()
            .unwrap()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, CACHE_SCHEMA_VERSION);
        assert_eq!(
            upgraded.get_visitor_data(1000, 150).unwrap(),
            Some(("CgtWMVZpc2l0b3I".to_string(), 100))
        );
        assert_eq!(
            upgraded
                .get_player("phLb_SoPBlA", AUDIO_PLAYER_CACHE_CLIENT, 200)
                .unwrap()
                .as_deref(),
            Some("{\"ok\":true}")
        );
        upgraded
            .put_music_kv_at(
                "album:MPREb_1",
                "album",
                "{\"title\":\"GNX\"}",
                Duration::from_secs(600),
                200,
            )
            .unwrap();
        assert_eq!(
            upgraded
                .get_music_kv_at("album:MPREb_1", 250)
                .unwrap()
                .as_deref(),
            Some("{\"title\":\"GNX\"}")
        );
        drop(upgraded);

        // Unknown future schema version rebuilds cleanly without failing startup.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch("PRAGMA user_version = 99;").unwrap();
        }
        let rebuilt = TubeCache::open_at(&db_path).expect("unknown version rebuilds");
        let version: i64 = rebuilt
            .conn()
            .unwrap()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, CACHE_SCHEMA_VERSION);
        assert_eq!(rebuilt.get_music_kv_at("album:MPREb_1", 250).unwrap(), None);
    }

    #[test]
    fn music_kv_cache_roundtrip_expiry_and_size_cap_pruning() {
        let (_dir, cache) = temp_cache();
        cache
            .put_music_kv_at(
                "k1",
                "search",
                &"a".repeat(100),
                Duration::from_secs(60),
                1_000,
            )
            .unwrap();
        cache
            .put_music_kv_at(
                "k2",
                "album",
                &"b".repeat(100),
                Duration::from_secs(600),
                1_010,
            )
            .unwrap();
        cache
            .put_music_kv_at(
                "k3",
                "artist",
                &"c".repeat(100),
                Duration::from_secs(600),
                1_020,
            )
            .unwrap();
        assert_eq!(
            cache.get_music_kv_at("k1", 1_050).unwrap().map(|s| s.len()),
            Some(100)
        );
        assert_eq!(cache.get_music_kv_at("k1", 1_060).unwrap(), None);
        assert_eq!(cache.count_music_kv(1_050).unwrap(), 3);
        assert_eq!(cache.music_kv_bytes().unwrap(), 300);

        // Prune expired first (k1), then enforce byte cap of 150 bytes (evicts oldest k2, keeps k3).
        let removed = cache.prune_music_kv_with_limits(1_070, 10, 150).unwrap();
        assert_eq!(removed, 2);
        assert_eq!(cache.get_music_kv_at("k1", 1_070).unwrap(), None);
        assert_eq!(cache.get_music_kv_at("k2", 1_070).unwrap(), None);
        assert!(cache.get_music_kv_at("k3", 1_070).unwrap().is_some());
        assert!(cache.music_kv_bytes().unwrap() <= 150);

        // Entry count cap also trims oldest entries.
        cache
            .put_music_kv_at("k4", "radio", "x", Duration::from_secs(600), 1_080)
            .unwrap();
        cache
            .put_music_kv_at("k5", "radio", "y", Duration::from_secs(600), 1_090)
            .unwrap();
        let removed = cache.prune_music_kv_with_limits(1_095, 1, 10_000).unwrap();
        assert_eq!(removed, 2);
        assert_eq!(
            cache.get_music_kv_at("k5", 1_095).unwrap().as_deref(),
            Some("y")
        );
        assert_eq!(cache.clear_music_kv(Some("radio")).unwrap(), 1);
        assert_eq!(cache.count_music_kv(1_095).unwrap(), 0);
    }
}
