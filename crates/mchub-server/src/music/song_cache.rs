//! Optional server-side audio song cache (OFF by default).
//!
//! Layout inside `{dir}` (`{data_dir}/music-cache` or `MUSIC_SONG_CACHE_DIR`):
//! - `{video_id}.m4a` (or `.weba` for `audio/webm`): full audio file, written to
//!   `.{video_id}.part` and atomically renamed once `bytes_written == expected_bytes`.
//! - `{video_id}.meta.json`: JSON metadata sidecar written atomically AFTER the audio file
//!   rename so an unclean shutdown never leaves a metadata record pointing to a missing file.
//!
//! Concurrency & safety invariants:
//! - Disabled by default (`MUSIC_SONG_CACHE=false`); when off, creates no directory and stores
//!   nothing.
//! - At most ONE background download runs at a time (`fill_gate` semaphore with 1 permit).
//! - Every lookup and serve verifies the audio file is a regular file (never a symlink) whose
//!   byte length exactly matches `meta.expected_bytes`, evicting corrupt/truncated files cleanly.
//! - Evicts least-recently-hit entries (`last_hit_ms`) to stay under `MUSIC_SONG_CACHE_MAX_MB`.

use crate::config::MusicConfig;
use crate::crypto::Crypto;
use crate::state::AppState;
use crate::tube::proxy::{resolve_range, RangeSpec, RangeUnsatisfiable};
use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use chrono::Utc;
use mchub_models::is_valid_yt_video_id;
use mchub_youtube::{
    classify_media_status, DirectRangeStreamSource, Lane, MediaStatus, RangeRequest, StreamSource,
    MAX_MEDIA_REMINTS,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const CACHE_SIG_DOMAIN: &str = "mchub-music-song-cache-v1";
const CACHE_ROUTE_PREFIX: &str = "/api/hub/music/cache";
const ALLOWED_AUDIO_MIMES: [&str; 2] = ["audio/mp4", "audio/webm"];
/// Hard ceiling on a single cached audio file (256 MiB).
pub const MAX_CACHED_SONG_BYTES: u64 = 256 * 1024 * 1024;
const STREAM_READ_CHUNK: usize = 64 * 1024;
const STALE_PART_AGE: Duration = Duration::from_secs(10 * 60);

/// Persistent metadata stored alongside each cached song (`{video_id}.meta.json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedSongMeta {
    pub video_id: String,
    pub mime: String,
    pub expected_bytes: u64,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loudness_centi_db: Option<i32>,
    #[serde(default)]
    pub itag: u32,
    pub cached_at: i64,
    pub last_hit_ms: i64,
}

/// Snapshot of on-disk song cache usage for `/api/hub/admin/music/health`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SongCacheStats {
    pub enabled: bool,
    pub max_mb: u64,
    pub used_bytes: u64,
    pub entries: u64,
}

#[derive(Default)]
struct CacheIndex {
    entries: HashMap<String, CachedSongMeta>,
    total_bytes: u64,
    last_hit_clock_ms: i64,
}

impl CacheIndex {
    fn next_hit_ms(&mut self) -> i64 {
        let now = Utc::now().timestamp_millis();
        let next = self
            .last_hit_clock_ms
            .max(now.saturating_sub(1))
            .saturating_add(1);
        self.last_hit_clock_ms = next;
        next
    }

    fn insert(&mut self, meta: CachedSongMeta) {
        self.last_hit_clock_ms = self.last_hit_clock_ms.max(meta.last_hit_ms);
        if let Some(prev) = self.entries.insert(meta.video_id.clone(), meta.clone()) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.expected_bytes);
        }
        self.total_bytes = self.total_bytes.saturating_add(meta.expected_bytes);
    }

    fn remove(&mut self, video_id: &str) -> Option<CachedSongMeta> {
        let removed = self.entries.remove(video_id)?;
        self.total_bytes = self.total_bytes.saturating_sub(removed.expected_bytes);
        Some(removed)
    }
}

struct SongCacheInner {
    enabled: bool,
    dir: PathBuf,
    max_mb: u64,
    max_bytes: u64,
    index: Mutex<CacheIndex>,
    /// Strictly enforces at most ONE background song download at a time.
    fill_gate: Arc<Semaphore>,
    inflight: Mutex<HashSet<String>>,
}

/// Optional LRU disk cache for Music audio files (OFF by default).
#[derive(Clone)]
pub struct MusicSongCache {
    inner: Arc<SongCacheInner>,
}

impl std::fmt::Debug for MusicSongCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let stats = self.stats();
        f.debug_struct("MusicSongCache")
            .field("enabled", &stats.enabled)
            .field("dir", &self.inner.dir)
            .field("max_mb", &stats.max_mb)
            .field("entries", &stats.entries)
            .field("used_bytes", &stats.used_bytes)
            .finish()
    }
}

struct InflightGuard {
    inner: Arc<SongCacheInner>,
    video_id: String,
    _permit: OwnedSemaphorePermit,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.inner
            .inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.video_id);
    }
}

fn extension_for_mime(mime: &str) -> Option<&'static str> {
    match mime.trim().to_ascii_lowercase().as_str() {
        "audio/mp4" => Some("m4a"),
        "audio/webm" => Some("weba"),
        _ => None,
    }
}

fn audio_path_for(dir: &Path, video_id: &str, mime: &str) -> Option<PathBuf> {
    if !is_valid_yt_video_id(video_id) {
        return None;
    }
    let ext = extension_for_mime(mime)?;
    Some(dir.join(format!("{video_id}.{ext}")))
}

fn meta_path_for(dir: &Path, video_id: &str) -> PathBuf {
    dir.join(format!("{video_id}.meta.json"))
}

fn part_path_for(dir: &Path, video_id: &str) -> PathBuf {
    dir.join(format!(".{video_id}.part"))
}

/// Whether `name` is a temporary file (audio or details) of `video_id`.
fn is_part_of(name: &str, video_id: &str) -> bool {
    name.strip_prefix('.')
        .and_then(|rest| rest.strip_prefix(video_id))
        .is_some_and(|rest| rest.starts_with('.') && rest.ends_with(".part"))
}

fn verify_file_on_disk(path: &Path, expected_bytes: u64) -> bool {
    if expected_bytes == 0 || expected_bytes > MAX_CACHED_SONG_BYTES {
        return false;
    }
    match std::fs::symlink_metadata(path) {
        Ok(m) => m.file_type().is_file() && m.len() == expected_bytes,
        Err(_) => false,
    }
}

fn remove_song_files(dir: &Path, video_id: &str) {
    let _ = std::fs::remove_file(meta_path_for(dir, video_id));
    let _ = std::fs::remove_file(dir.join(format!("{video_id}.m4a")));
    let _ = std::fs::remove_file(dir.join(format!("{video_id}.weba")));
}

fn write_meta_atomic(dir: &Path, meta: &CachedSongMeta) -> std::io::Result<()> {
    // Two requests for one song may write at the same time; each needs its own temporary file.
    static WRITES: AtomicU64 = AtomicU64::new(0);
    let n = WRITES.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{}.{n}.meta.part", meta.video_id));
    let final_path = meta_path_for(dir, &meta.video_id);
    let bytes = serde_json::to_vec(meta)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    std::fs::write(&tmp, &bytes)?;
    std::fs::rename(&tmp, &final_path)?;
    Ok(())
}

/// Computes the deterministic per-user HMAC signature for `/api/hub/music/cache/{video_id}?sig=`.
pub fn sign_cache_sig(crypto: &Crypto, user_id: &str, video_id: &str) -> String {
    crypto.sign_deterministic_hex(CACHE_SIG_DOMAIN, &format!("{user_id}:{video_id}"))
}

/// Constant-time verification of `/api/hub/music/cache/{video_id}?sig=`.
pub fn verify_cache_sig(crypto: &Crypto, user_id: &str, video_id: &str, sig: &str) -> bool {
    crypto.verify_deterministic_hex(CACHE_SIG_DOMAIN, &format!("{user_id}:{video_id}"), sig)
}

/// Signed same-origin playback URL for a cached song.
pub fn signed_cache_url(crypto: &Crypto, user_id: &str, video_id: &str) -> String {
    let sig = sign_cache_sig(crypto, user_id, video_id);
    format!("{CACHE_ROUTE_PREFIX}/{video_id}?sig={sig}")
}

impl MusicSongCache {
    pub fn new(cfg: &MusicConfig, data_dir: &Path) -> Self {
        let max_bytes = cfg.song_cache_max_mb.saturating_mul(1024 * 1024);
        Self::build(
            cfg.song_cache,
            cfg.song_cache_dir(data_dir),
            cfg.song_cache_max_mb,
            max_bytes,
        )
    }

    #[cfg(test)]
    pub(crate) fn with_max_bytes(enabled: bool, dir: PathBuf, max_bytes: u64) -> Self {
        let max_mb = max_bytes.div_ceil(1024 * 1024).max(1);
        Self::build(enabled, dir, max_mb, max_bytes)
    }

    fn build(enabled: bool, dir: PathBuf, max_mb: u64, max_bytes: u64) -> Self {
        let cache = Self {
            inner: Arc::new(SongCacheInner {
                enabled,
                dir,
                max_mb,
                max_bytes,
                index: Mutex::new(CacheIndex::default()),
                fill_gate: Arc::new(Semaphore::new(1)),
                inflight: Mutex::new(HashSet::new()),
            }),
        };
        if enabled {
            cache.load_from_disk();
        }
        cache
    }

    pub fn enabled(&self) -> bool {
        self.inner.enabled
    }

    pub fn dir(&self) -> &Path {
        &self.inner.dir
    }

    pub fn max_mb(&self) -> u64 {
        self.inner.max_mb
    }

    pub fn max_bytes(&self) -> u64 {
        self.inner.max_bytes
    }

    /// True while a background fill is currently running.
    pub fn is_filling(&self) -> bool {
        self.inner.fill_gate.available_permits() == 0
    }

    /// Current usage snapshot for admin health reporting.
    pub fn stats(&self) -> SongCacheStats {
        let guard = self.inner.index.lock().unwrap_or_else(|e| e.into_inner());
        SongCacheStats {
            enabled: self.inner.enabled,
            max_mb: self.inner.max_mb,
            used_bytes: guard.total_bytes,
            entries: guard.entries.len() as u64,
        }
    }

    /// Scans `self.dir` on startup so valid cached songs survive restarts while
    /// corrupt, truncated, orphaned, or leftover `.part` files are cleaned up.
    fn load_from_disk(&self) {
        let dir = &self.inner.dir;
        let Ok(read_dir) = std::fs::read_dir(dir) else {
            return;
        };
        let mut meta_files = Vec::new();
        let mut audio_files = Vec::new();
        for entry in read_dir.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if name.ends_with(".part") {
                let _ = std::fs::remove_file(&path);
            } else if name.ends_with(".meta.json") {
                meta_files.push(path);
            } else if name.ends_with(".m4a") || name.ends_with(".weba") {
                audio_files.push(path);
            }
        }

        let mut valid_audio_paths: HashSet<PathBuf> = HashSet::new();
        {
            let mut idx = self.inner.index.lock().unwrap_or_else(|e| e.into_inner());
            for meta_path in meta_files {
                let Ok(raw) = std::fs::read(&meta_path) else {
                    let _ = std::fs::remove_file(&meta_path);
                    continue;
                };
                let Ok(meta) = serde_json::from_slice::<CachedSongMeta>(&raw) else {
                    let _ = std::fs::remove_file(&meta_path);
                    continue;
                };
                let Some(expected_meta) = is_valid_yt_video_id(&meta.video_id)
                    .then(|| meta_path_for(dir, &meta.video_id))
                else {
                    let _ = std::fs::remove_file(&meta_path);
                    continue;
                };
                if expected_meta != meta_path
                    || !ALLOWED_AUDIO_MIMES.contains(&meta.mime.as_str())
                    || meta.expected_bytes > self.inner.max_bytes
                {
                    let _ = std::fs::remove_file(&meta_path);
                    continue;
                }
                let Some(audio_path) = audio_path_for(dir, &meta.video_id, &meta.mime) else {
                    let _ = std::fs::remove_file(&meta_path);
                    continue;
                };
                if !verify_file_on_disk(&audio_path, meta.expected_bytes) {
                    remove_song_files(dir, &meta.video_id);
                    continue;
                }
                valid_audio_paths.insert(audio_path);
                idx.insert(meta);
            }
        }

        // Delete any orphaned audio files lacking valid metadata.
        for audio_path in audio_files {
            if !valid_audio_paths.contains(&audio_path) {
                let _ = std::fs::remove_file(&audio_path);
            }
        }

        let _ = self.evict_to_budget();
    }

    /// Looks up a cached song, verifies its on-disk byte length matches
    /// `expected_bytes`, updates its LRU hit timestamp, and returns `(meta, path)`.
    /// Corrupt or missing files are evicted transparently.
    pub fn open_verified(&self, video_id: &str) -> Option<(CachedSongMeta, PathBuf)> {
        if !self.inner.enabled || !is_valid_yt_video_id(video_id) {
            return None;
        }
        let meta = {
            let guard = self.inner.index.lock().unwrap_or_else(|e| e.into_inner());
            guard.entries.get(video_id).cloned()?
        };
        let audio_path = audio_path_for(&self.inner.dir, &meta.video_id, &meta.mime)?;
        if !verify_file_on_disk(&audio_path, meta.expected_bytes) {
            {
                let mut guard = self.inner.index.lock().unwrap_or_else(|e| e.into_inner());
                guard.remove(video_id);
            }
            remove_song_files(&self.inner.dir, video_id);
            tracing::warn!(
                video_id,
                expected_bytes = meta.expected_bytes,
                "Evicted corrupt or truncated cached music file"
            );
            return None;
        }
        let updated = {
            let mut guard = self.inner.index.lock().unwrap_or_else(|e| e.into_inner());
            let hit_ms = guard.next_hit_ms();
            let entry = guard.entries.get_mut(video_id)?;
            entry.last_hit_ms = hit_ms;
            entry.clone()
        };
        if let Err(err) = write_meta_atomic(&self.inner.dir, &updated) {
            tracing::debug!(error = %err, video_id, "Failed to persist song cache LRU hit");
        }
        Some((updated, audio_path))
    }

    /// Checks whether `video_id` has a valid, integrity-verified cached file
    /// without bumping LRU (used to avoid redundant fills).
    pub fn has_valid_entry(&self, video_id: &str) -> bool {
        if !self.inner.enabled || !is_valid_yt_video_id(video_id) {
            return false;
        }
        let meta = {
            let guard = self.inner.index.lock().unwrap_or_else(|e| e.into_inner());
            guard.entries.get(video_id).cloned()
        };
        let Some(meta) = meta else {
            return false;
        };
        let Some(audio_path) = audio_path_for(&self.inner.dir, &meta.video_id, &meta.mime) else {
            return false;
        };
        verify_file_on_disk(&audio_path, meta.expected_bytes)
    }

    /// Evicts least-recently-hit entries until `total_bytes <= max_bytes`.
    fn evict_to_budget(&self) -> usize {
        let mut victims: Vec<String> = Vec::new();
        {
            let mut guard = self.inner.index.lock().unwrap_or_else(|e| e.into_inner());
            if guard.total_bytes <= self.inner.max_bytes {
                return 0;
            }
            let mut ordered: Vec<(i64, i64, String)> = guard
                .entries
                .values()
                .map(|m| (m.last_hit_ms, m.cached_at, m.video_id.clone()))
                .collect();
            ordered.sort();
            for (_, _, vid) in ordered {
                if guard.total_bytes <= self.inner.max_bytes {
                    break;
                }
                if guard.remove(&vid).is_some() {
                    victims.push(vid);
                }
            }
        }
        for vid in &victims {
            remove_song_files(&self.inner.dir, vid);
        }
        victims.len()
    }

    /// Atomically commits a completed `.part` file into the cache after verifying
    /// its exact size matches `meta.expected_bytes`, then enforces LRU budget.
    pub(crate) fn commit_part_file(
        &self,
        part_path: &Path,
        mut meta: CachedSongMeta,
    ) -> std::io::Result<bool> {
        if !self.inner.enabled
            || !is_valid_yt_video_id(&meta.video_id)
            || !ALLOWED_AUDIO_MIMES.contains(&meta.mime.as_str())
            || meta.expected_bytes == 0
            || meta.expected_bytes > MAX_CACHED_SONG_BYTES
            || meta.expected_bytes > self.inner.max_bytes
        {
            let _ = std::fs::remove_file(part_path);
            return Ok(false);
        }
        if !verify_file_on_disk(part_path, meta.expected_bytes) {
            let _ = std::fs::remove_file(part_path);
            return Ok(false);
        }
        let Some(final_audio) = audio_path_for(&self.inner.dir, &meta.video_id, &meta.mime) else {
            let _ = std::fs::remove_file(part_path);
            return Ok(false);
        };
        std::fs::create_dir_all(&self.inner.dir)?;
        // Remove any alternate extension from an earlier cached format for this video_id.
        let alt_ext = if meta.mime == "audio/mp4" {
            "weba"
        } else {
            "m4a"
        };
        let _ = std::fs::remove_file(self.inner.dir.join(format!("{}.{alt_ext}", meta.video_id)));
        // Order: audio file rename FIRST, metadata rename SECOND (atomic commit point).
        std::fs::rename(part_path, &final_audio)?;
        {
            let mut guard = self.inner.index.lock().unwrap_or_else(|e| e.into_inner());
            let hit_ms = guard.next_hit_ms();
            meta.last_hit_ms = hit_ms;
            if let Err(err) = write_meta_atomic(&self.inner.dir, &meta) {
                let _ = std::fs::remove_file(&final_audio);
                return Err(err);
            }
            guard.insert(meta);
        }
        let _ = self.evict_to_budget();
        Ok(true)
    }

    #[cfg(test)]
    pub(crate) fn store_bytes_sync(
        &self,
        video_id: &str,
        mime: &str,
        bytes: &[u8],
        duration_ms: u64,
        loudness_centi_db: Option<i32>,
    ) -> std::io::Result<bool> {
        if !self.inner.enabled {
            return Ok(false);
        }
        std::fs::create_dir_all(&self.inner.dir)?;
        let part = part_path_for(&self.inner.dir, video_id);
        std::fs::write(&part, bytes)?;
        let now = Utc::now().timestamp();
        self.commit_part_file(
            &part,
            CachedSongMeta {
                video_id: video_id.to_string(),
                mime: mime.to_string(),
                expected_bytes: bytes.len() as u64,
                duration_ms,
                loudness_centi_db,
                itag: if mime == "audio/mp4" { 140 } else { 251 },
                cached_at: now,
                last_hit_ms: 0,
            },
        )
    }

    /// Periodic cache maintenance hook: cleans stale `.part` files not currently
    /// being filled, drops any corrupted entries, and enforces the LRU byte cap.
    pub fn prune(&self) -> usize {
        if !self.inner.enabled {
            return 0;
        }
        let mut removed = 0usize;
        // 1. Verify existing entries against disk.
        let snapshot: Vec<(String, String, u64)> = {
            let guard = self.inner.index.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .entries
                .values()
                .map(|m| (m.video_id.clone(), m.mime.clone(), m.expected_bytes))
                .collect()
        };
        for (vid, mime, expected) in snapshot {
            let ok = audio_path_for(&self.inner.dir, &vid, &mime)
                .is_some_and(|p| verify_file_on_disk(&p, expected));
            if !ok {
                let mut guard = self.inner.index.lock().unwrap_or_else(|e| e.into_inner());
                if guard.remove(&vid).is_some() {
                    removed += 1;
                }
                remove_song_files(&self.inner.dir, &vid);
            }
        }
        // 2. Clean stale `.part` files not actively in flight.
        if let Ok(entries) = std::fs::read_dir(&self.inner.dir) {
            let active: HashSet<String> = self
                .inner
                .inflight
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let now = SystemTime::now();
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if !name.ends_with(".part") {
                    continue;
                }
                let is_active = active.iter().any(|vid| is_part_of(name, vid));
                if is_active {
                    continue;
                }
                let stale = entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|m| now.duration_since(m).ok())
                    .is_none_or(|age| age >= STALE_PART_AGE);
                if stale {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        // 3. Enforce LRU size cap.
        removed + self.evict_to_budget()
    }

    /// Removes every cached song file from disk and clears the in-memory index.
    /// Returns `(removed_entries, freed_bytes)`.
    pub fn purge(&self) -> (u64, u64) {
        let (entries, bytes, vids): (u64, u64, Vec<String>) = {
            let mut guard = self.inner.index.lock().unwrap_or_else(|e| e.into_inner());
            let entries = guard.entries.len() as u64;
            let bytes = guard.total_bytes;
            let vids: Vec<String> = guard.entries.keys().cloned().collect();
            guard.entries.clear();
            guard.total_bytes = 0;
            (entries, bytes, vids)
        };
        for vid in vids {
            remove_song_files(&self.inner.dir, &vid);
        }
        let active: HashSet<String> = self
            .inner
            .inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Ok(read_dir) = std::fs::read_dir(&self.inner.dir) {
            for entry in read_dir.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                let is_active_part = active.iter().any(|vid| is_part_of(name, vid));
                if !is_active_part
                    && (name.ends_with(".m4a")
                        || name.ends_with(".weba")
                        || name.ends_with(".meta.json")
                        || name.ends_with(".part"))
                {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        (entries, bytes)
    }

    /// Attempts to claim the single background-fill slot for `video_id`.
    /// Returns `None` if disabled, already cached, invalid id, already in flight,
    /// or another fill is currently running (never fills more than one song at a time).
    fn try_begin_fill(&self, video_id: &str) -> Option<InflightGuard> {
        if !self.inner.enabled || !is_valid_yt_video_id(video_id) {
            return None;
        }
        if self.has_valid_entry(video_id) {
            return None;
        }
        let permit = self.inner.fill_gate.clone().try_acquire_owned().ok()?;
        {
            let mut inflight = self
                .inner
                .inflight
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !inflight.insert(video_id.to_string()) {
                return None;
            }
        }
        Some(InflightGuard {
            inner: Arc::clone(&self.inner),
            video_id: video_id.to_string(),
            _permit: permit,
        })
    }

    /// Schedules a single background download for `video_id` after a play counts.
    /// Returns `true` if a fill task was started, `false` if skipped (cache off,
    /// demo mode, already cached, YouTube throttled, or another fill is active).
    pub fn schedule_fill(&self, state: Arc<AppState>, video_id: String) -> bool {
        if !self.inner.enabled
            || state.config.demo_mode
            || state.tube.is_shutting_down()
            || state.tube.engine.player_under_pressure()
        {
            return false;
        }
        let Some(guard) = self.try_begin_fill(&video_id) else {
            return false;
        };
        let cache = self.clone();
        tokio::spawn(async move {
            let _guard = guard;
            if let Err(err) = cache.download_song(&state, &video_id).await {
                tracing::debug!(error = %err, video_id, "Background music song cache fill skipped");
            }
        });
        true
    }

    async fn download_song(&self, state: &AppState, video_id: &str) -> Result<(), String> {
        let mut shutdown = state.tube.shutdown_rx();
        if *shutdown.borrow_and_update() {
            return Err("server shutting down".into());
        }
        let audio = state
            .tube
            .extract_audio_cached(video_id, false, Lane::Background)
            .await
            .map_err(|e| e.to_string())?;
        let mime = audio.format.mime_type.trim().to_ascii_lowercase();
        if !ALLOWED_AUDIO_MIMES.contains(&mime.as_str()) {
            return Err(format!("unsupported mime {mime}"));
        }
        let total = audio
            .format
            .effective_content_length()
            .filter(|len| *len > 0)
            .ok_or_else(|| "audio stream length unknown".to_string())?;
        if total > MAX_CACHED_SONG_BYTES || total > self.inner.max_bytes {
            return Err(format!("audio stream ({total} bytes) exceeds cache cap"));
        }
        tokio::fs::create_dir_all(&self.inner.dir)
            .await
            .map_err(|e| format!("create cache dir: {e}"))?;
        let part_path = part_path_for(&self.inner.dir, video_id);
        let mut file = tokio::fs::File::create(&part_path)
            .await
            .map_err(|e| format!("create part file: {e}"))?;

        let chunk_bytes = state
            .config
            .tube
            .range_chunk_bytes
            .clamp(256 * 1024, 4 * 1024 * 1024);
        let mut format = audio.format.clone();
        let mut profile = audio.client_profile.clone();
        let client_key = profile.key.clone();
        let itag = format.itag;
        let xtags_hash = format.xtags_hash();

        let write_result: Result<(), String> = async {
            use futures::StreamExt as _;
            let source = DirectRangeStreamSource::default();
            let mut pos = 0u64;
            let mut remints = 0u8;
            let mut stalls = 0u8;
            while pos < total {
                if *shutdown.borrow_and_update() {
                    return Err("server shutting down".into());
                }
                if state.tube.engine.player_under_pressure() {
                    return Err("YouTube player under pressure; deferring cache fill".into());
                }
                let end = (pos + chunk_bytes - 1).min(total - 1);
                let resp = source
                    .fetch_range(
                        state.tube.engine.media_http(),
                        &format,
                        &profile,
                        RangeRequest {
                            start: pos,
                            end_inclusive: Some(end),
                        },
                    )
                    .await
                    .map_err(|e| format!("range fetch failed: {e}"))?;
                match classify_media_status(resp.status().as_u16()) {
                    MediaStatus::Ok => {}
                    MediaStatus::Expired if remints < MAX_MEDIA_REMINTS => {
                        remints += 1;
                        state
                            .tube
                            .engine
                            .note_media_refused(video_id, &profile.key, &format);
                        let (fresh, fresh_profile) = state
                            .tube
                            .engine
                            .remint_format_with_lane(
                                video_id,
                                &client_key,
                                itag,
                                &xtags_hash,
                                Lane::Background,
                            )
                            .await
                            .map_err(|e| format!("remint failed: {e}"))?;
                        if fresh.effective_content_length() != Some(total) {
                            return Err("stream length changed on remint".into());
                        }
                        format = fresh;
                        profile = fresh_profile;
                        continue;
                    }
                    MediaStatus::RateLimited => {
                        return Err("upstream rate limited during song cache fill".into());
                    }
                    other => {
                        return Err(format!(
                            "upstream media error ({other:?}, HTTP {})",
                            resp.status().as_u16()
                        ));
                    }
                }
                let before = pos;
                let mut body = resp.bytes_stream();
                loop {
                    let next = tokio::select! {
                        biased;
                        changed = shutdown.changed() => {
                            if changed.is_err() || *shutdown.borrow() {
                                return Err("server shutting down".into());
                            }
                            continue;
                        }
                        item = body.next() => item,
                    };
                    let Some(item) = next else { break };
                    let mut bytes = item.map_err(|e| format!("stream interrupted: {e}"))?;
                    let remaining = end + 1 - pos;
                    if bytes.len() as u64 > remaining {
                        bytes.truncate(usize::try_from(remaining).unwrap_or(usize::MAX));
                    }
                    if bytes.is_empty() {
                        break;
                    }
                    file.write_all(&bytes)
                        .await
                        .map_err(|e| format!("write part file: {e}"))?;
                    pos += bytes.len() as u64;
                    if pos > end {
                        break;
                    }
                }
                if pos == before {
                    stalls += 1;
                    if stalls >= 3 {
                        return Err("upstream stalled during song cache fill".into());
                    }
                } else {
                    stalls = 0;
                }
            }
            if pos != total {
                return Err(format!("short download ({pos}/{total} bytes)"));
            }
            file.flush().await.map_err(|e| format!("flush part: {e}"))?;
            file.sync_all()
                .await
                .map_err(|e| format!("sync part: {e}"))?;
            Ok(())
        }
        .await;
        drop(file);

        if let Err(err) = write_result {
            let _ = tokio::fs::remove_file(&part_path).await;
            return Err(err);
        }

        let duration_ms = if audio.duration_secs.is_finite() && audio.duration_secs > 0.0 {
            (audio.duration_secs * 1000.0).round() as u64
        } else {
            0
        };
        let loudness_centi_db = audio
            .loudness_db
            .filter(|v| v.is_finite())
            .map(|v| (v * 100.0).round() as i32);
        let meta = CachedSongMeta {
            video_id: video_id.to_string(),
            mime,
            expected_bytes: total,
            duration_ms,
            loudness_centi_db,
            itag,
            cached_at: Utc::now().timestamp(),
            last_hit_ms: 0,
        };
        let cache_clone = self.clone();
        let part_clone = part_path.clone();
        let committed =
            tokio::task::spawn_blocking(move || cache_clone.commit_part_file(&part_clone, meta))
                .await
                .map_err(|e| format!("commit task join: {e}"))?
                .map_err(|e| format!("commit part file: {e}"))?;
        if !committed {
            let _ = tokio::fs::remove_file(&part_path).await;
            return Err("integrity check failed on commit".into());
        }
        Ok(())
    }
}

/// Streams a verified cached audio file with full HTTP `Range` (`200` / `206` / `416`)
/// and `HEAD` support without loading the file into memory.
pub async fn serve_cached_file(
    mut file: tokio::fs::File,
    meta: &CachedSongMeta,
    method: &Method,
    headers: &HeaderMap,
) -> Response {
    let total = meta.expected_bytes;
    let range_hdr = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let spec = match resolve_range(range_hdr, total, None) {
        Ok(spec) => spec,
        Err(RangeUnsatisfiable) => {
            let mut resp = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            if let Ok(v) = HeaderValue::from_str(&format!("bytes */{total}")) {
                resp.headers_mut().insert(header::CONTENT_RANGE, v);
            }
            return resp;
        }
    };

    let mut out_headers = HeaderMap::new();
    let content_type =
        HeaderValue::from_str(&meta.mime).unwrap_or_else(|_| HeaderValue::from_static("audio/mp4"));
    out_headers.insert(header::CONTENT_TYPE, content_type);
    out_headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    out_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=3600"),
    );
    out_headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    out_headers.insert(
        header::HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("same-origin"),
    );

    let (status, start, remaining) = match spec {
        RangeSpec::Full => {
            out_headers.insert(header::CONTENT_LENGTH, HeaderValue::from(total));
            (StatusCode::OK, 0u64, total)
        }
        RangeSpec::Partial { start, end } => {
            let len = end - start + 1;
            out_headers.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
            if let Ok(v) = HeaderValue::from_str(&format!("bytes {start}-{end}/{total}")) {
                out_headers.insert(header::CONTENT_RANGE, v);
            }
            (StatusCode::PARTIAL_CONTENT, start, len)
        }
    };

    if *method == Method::HEAD {
        return (status, out_headers).into_response();
    }

    if start > 0 {
        if let Err(err) = file.seek(std::io::SeekFrom::Start(start)).await {
            tracing::warn!(error = %err, video_id = %meta.video_id, "Failed to seek cached song");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }

    let stream = futures::stream::try_unfold((file, remaining), |(mut f, rem)| async move {
        if rem == 0 {
            return Ok::<Option<(Bytes, (tokio::fs::File, u64))>, std::io::Error>(None);
        }
        let want = usize::try_from(rem.min(STREAM_READ_CHUNK as u64)).unwrap_or(STREAM_READ_CHUNK);
        let mut buf = vec![0u8; want];
        let n = f.read(&mut buf).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "cached song ended early",
            ));
        }
        buf.truncate(n);
        Ok(Some((Bytes::from(buf), (f, rem - n as u64))))
    });

    (status, out_headers, Body::from_stream(stream)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    #[test]
    fn disabled_cache_stays_inert_and_creates_no_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("music-cache");
        let cfg = MusicConfig {
            enabled: true,
            song_cache: false,
            song_cache_max_mb: 64,
            song_cache_dir: Some(dir.clone()),
        };
        let cache = MusicSongCache::new(&cfg, tmp.path());
        assert!(!cache.enabled());
        assert!(!dir.exists());
        assert!(!cache
            .store_bytes_sync("phLb_SoPBlA", "audio/mp4", b"0123456789", 180_000, None)
            .unwrap());
        assert!(!dir.exists());
        assert!(cache.open_verified("phLb_SoPBlA").is_none());
        assert_eq!(cache.stats().entries, 0);
        assert_eq!(cache.prune(), 0);
    }

    #[test]
    fn put_lookup_lru_eviction_survives_restart_and_purge() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("music-cache");
        // Budget fits exactly 2 songs of 100 bytes each (200 bytes total).
        let cache = MusicSongCache::with_max_bytes(true, dir.clone(), 200);
        let a = vec![b'A'; 100];
        let b = vec![b'B'; 100];
        let c = vec![b'C'; 100];

        assert!(cache
            .store_bytes_sync("TrackA00001", "audio/mp4", &a, 180_000, Some(-1400))
            .unwrap());
        assert!(cache
            .store_bytes_sync("TrackB00002", "audio/mp4", &b, 190_000, Some(-1200))
            .unwrap());
        assert_eq!(cache.stats().entries, 2);
        assert_eq!(cache.stats().used_bytes, 200);

        // Touch A so B becomes least-recently-hit.
        let (meta_a, _) = cache.open_verified("TrackA00001").expect("hit A");
        assert_eq!(meta_a.loudness_centi_db, Some(-1400));

        // Adding C must evict B (oldest hit), keeping A and C.
        assert!(cache
            .store_bytes_sync("TrackC00003", "audio/webm", &c, 200_000, None)
            .unwrap());
        assert_eq!(cache.stats().entries, 2);
        assert_eq!(cache.stats().used_bytes, 200);
        assert!(cache.has_valid_entry("TrackA00001"));
        assert!(!cache.has_valid_entry("TrackB00002"));
        assert!(cache.has_valid_entry("TrackC00003"));
        assert!(!dir.join("TrackB00002.m4a").exists());
        assert!(!dir.join("TrackB00002.meta.json").exists());

        // Drop a leftover `.part` file + orphan `.m4a` and simulate restart.
        std::fs::write(dir.join(".CrashLeft01.part"), b"partial").unwrap();
        std::fs::write(dir.join("Orphan00001.m4a"), b"orphan").unwrap();
        let restarted = MusicSongCache::with_max_bytes(true, dir.clone(), 200);
        assert_eq!(restarted.stats().entries, 2);
        assert_eq!(restarted.stats().used_bytes, 200);
        assert!(restarted.open_verified("TrackA00001").is_some());
        assert!(restarted.open_verified("TrackC00003").is_some());
        assert!(!dir.join(".CrashLeft01.part").exists());
        assert!(!dir.join("Orphan00001.m4a").exists());

        // Purge removes everything and reports exact freed bytes.
        let (removed, freed) = restarted.purge();
        assert_eq!(removed, 2);
        assert_eq!(freed, 200);
        assert_eq!(restarted.stats().entries, 0);
        assert_eq!(restarted.stats().used_bytes, 0);
        assert!(restarted.open_verified("TrackA00001").is_none());
    }

    #[test]
    fn integrity_check_rejects_and_cleans_truncated_or_oversized_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("music-cache");
        let cache = MusicSongCache::with_max_bytes(true, dir.clone(), 1024);

        assert!(cache
            .store_bytes_sync("TrackInt001", "audio/mp4", &[7u8; 128], 120_000, None)
            .unwrap());
        assert!(cache.open_verified("TrackInt001").is_some());

        // Truncate the audio file on disk -> integrity check must fail and evict.
        std::fs::write(dir.join("TrackInt001.m4a"), [7u8; 64]).unwrap();
        assert!(cache.open_verified("TrackInt001").is_none());
        assert_eq!(cache.stats().entries, 0);
        assert!(!dir.join("TrackInt001.m4a").exists());
        assert!(!dir.join("TrackInt001.meta.json").exists());

        // Committing a `.part` whose size disagrees with `expected_bytes` fails cleanly.
        let bad_part = part_path_for(&dir, "TrackBad001");
        std::fs::write(&bad_part, b"short").unwrap();
        let committed = cache
            .commit_part_file(
                &bad_part,
                CachedSongMeta {
                    video_id: "TrackBad001".into(),
                    mime: "audio/mp4".into(),
                    expected_bytes: 500,
                    duration_ms: 100_000,
                    loudness_centi_db: None,
                    itag: 140,
                    cached_at: 1,
                    last_hit_ms: 1,
                },
            )
            .unwrap();
        assert!(!committed);
        assert!(!bad_part.exists());
        assert_eq!(cache.stats().entries, 0);
    }

    #[test]
    fn single_fill_gate_never_allows_more_than_one_concurrent_fill() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cache = MusicSongCache::with_max_bytes(true, tmp.path().join("music-cache"), 4096);
        assert!(!cache.is_filling());

        let first = cache
            .try_begin_fill("TrackOne001")
            .expect("first fill slot");
        assert!(cache.is_filling());
        assert!(
            cache.try_begin_fill("TrackTwo002").is_none(),
            "second concurrent fill must be rejected"
        );
        assert!(
            cache.try_begin_fill("TrackOne001").is_none(),
            "duplicate fill of same track must be rejected"
        );

        drop(first);
        assert!(!cache.is_filling());
        let second = cache
            .try_begin_fill("TrackTwo002")
            .expect("slot free after drop");
        drop(second);
    }

    #[tokio::test]
    async fn range_serving_handles_full_partial_suffix_head_and_416() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cache = MusicSongCache::with_max_bytes(true, tmp.path().join("music-cache"), 4096);
        let payload: Vec<u8> = (0..100u8).collect();
        assert!(cache
            .store_bytes_sync("TrackRng001", "audio/mp4", &payload, 30_000, None)
            .unwrap());
        let (meta, path) = cache.open_verified("TrackRng001").expect("verified");

        // Full 200
        let f = tokio::fs::File::open(&path).await.unwrap();
        let resp = serve_cached_file(f, &meta, &Method::GET, &HeaderMap::new()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "audio/mp4"
        );
        assert_eq!(resp.headers().get(header::ACCEPT_RANGES).unwrap(), "bytes");
        let body = to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(body.as_ref(), payload.as_slice());

        // Partial 206
        let mut hdrs = HeaderMap::new();
        hdrs.insert(header::RANGE, HeaderValue::from_static("bytes=10-24"));
        let f = tokio::fs::File::open(&path).await.unwrap();
        let resp = serve_cached_file(f, &meta, &Method::GET, &hdrs).await;
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            resp.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes 10-24/100"
        );
        let body = to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(body.as_ref(), &payload[10..=24]);

        // Suffix 206
        let mut hdrs = HeaderMap::new();
        hdrs.insert(header::RANGE, HeaderValue::from_static("bytes=-10"));
        let f = tokio::fs::File::open(&path).await.unwrap();
        let resp = serve_cached_file(f, &meta, &Method::GET, &hdrs).await;
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            resp.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes 90-99/100"
        );
        let body = to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(body.as_ref(), &payload[90..=99]);

        // HEAD 206 returns headers with empty body
        let mut hdrs = HeaderMap::new();
        hdrs.insert(header::RANGE, HeaderValue::from_static("bytes=0-15"));
        let f = tokio::fs::File::open(&path).await.unwrap();
        let resp = serve_cached_file(f, &meta, &Method::HEAD, &hdrs).await;
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(resp.headers().get(header::CONTENT_LENGTH).unwrap(), "16");
        let body = to_bytes(resp.into_body(), 1024).await.unwrap();
        assert!(body.is_empty());

        // Out-of-bounds 416
        let mut hdrs = HeaderMap::new();
        hdrs.insert(header::RANGE, HeaderValue::from_static("bytes=100-150"));
        let f = tokio::fs::File::open(&path).await.unwrap();
        let resp = serve_cached_file(f, &meta, &Method::GET, &hdrs).await;
        assert_eq!(resp.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            resp.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes */100"
        );
    }

    #[test]
    fn cache_signatures_bind_user_and_video_id() {
        let crypto = crate::tube::test_crypto();
        let sig = sign_cache_sig(&crypto, "u-alice", "phLb_SoPBlA");
        assert!(verify_cache_sig(&crypto, "u-alice", "phLb_SoPBlA", &sig));
        assert!(!verify_cache_sig(&crypto, "u-bob", "phLb_SoPBlA", &sig));
        assert!(!verify_cache_sig(&crypto, "u-alice", "OtherVid001", &sig));
        assert!(!verify_cache_sig(&crypto, "u-alice", "phLb_SoPBlA", "bad"));
        let url = signed_cache_url(&crypto, "u-alice", "phLb_SoPBlA");
        assert!(url.starts_with("/api/hub/music/cache/phLb_SoPBlA?sig="));
    }
}
