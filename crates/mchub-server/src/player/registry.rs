use crate::error::ApiError;
use crate::jellyfin;
use crate::player::hls::AllowedHlsVariant;
use chrono::{SecondsFormat, Utc};
use mchub_models::{
    ClientBrowserFamily, MediaKind, Platform, PlayMethodKind, PlaybackSnapshot,
    MAX_PLAYER_HANDLES_PER_USER,
};
use rand::rngs::SysRng;
use rand::TryRng;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};

const RECENT_SNAPSHOT_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_RECENT_SNAPSHOTS: usize = 2048;
const ITEM_META_TTL: Duration = Duration::from_secs(5 * 60);
const MAX_ITEM_META_ENTRIES: usize = 2048;
const TOMBSTONE_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_TOMBSTONES: usize = 8192;

pub fn new_cancel_signal() -> Arc<watch::Sender<bool>> {
    Arc::new(watch::channel(false).0)
}

/// Snapshot of the monotonic clock and registry revocation sequence taken at the start of
/// playback negotiation so [`PlayerRegistry::insert_if_active`] can atomically reject handles
/// whose session or user was revoked while awaiting Jellyfin.
#[derive(Clone, Copy, Debug)]
pub struct PlaybackStartStamp {
    started_at: Instant,
    seq: u64,
}

/// Handles displaced atomically by [`PlayerRegistry::insert_if_active`].
pub struct InsertOutcome {
    pub replaced: Option<StreamHandle>,
    pub evicted: Vec<StreamHandle>,
}

pub const MAX_CONCURRENT_MEDIA_PER_USER: usize = 16;
pub const MAX_CONCURRENT_MEDIA_GLOBAL: usize = 256;
const MAX_CONCURRENCY_USERS: usize = 4096;

/// Maps a [`PlayMethodKind`] onto a bounded low-cardinality Prometheus label.
pub const fn play_method_metric_label(method: PlayMethodKind) -> &'static str {
    match method {
        PlayMethodKind::DirectPlay => "direct_play",
        PlayMethodKind::DirectStream => "direct_stream",
        PlayMethodKind::Transcode => "transcode",
        PlayMethodKind::Unknown => "unknown",
    }
}

/// Maps live vs on-demand playback onto a bounded low-cardinality Prometheus label (`live` vs `vod`).
pub const fn media_kind_stream_label(is_live: bool) -> &'static str {
    if is_live {
        "live"
    } else {
        "vod"
    }
}

/// Low-cardinality snapshot of active native-player stream handles for Prometheus `/metrics`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlayerActiveMetricsSnapshot {
    pub active_handles_total: usize,
    pub by_method_and_kind: BTreeMap<(&'static str, &'static str), usize>,
}

/// Safe, secret-free metadata for one active native-player handle used to build Admin Live Pulse.
/// Never carries Jellyfin tokens, session hashes, device IDs, play session IDs, upstream URLs,
/// or raw capability handles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdminHandleRecord {
    pub admin_id: String,
    pub user_id: String,
    pub browser: ClientBrowserFamily,
    pub media_title: String,
    pub media_detail: Option<String>,
    pub media_kind: MediaKind,
    pub play_method: PlayMethodKind,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub bitrate_kbps: Option<u64>,
    pub position_label: Option<String>,
    pub subtitle_burn_in: bool,
    pub is_paused: bool,
    pub is_live: bool,
    pub is_demo: bool,
    pub age_secs: u64,
    pub idle_secs: u64,
}

/// Safe metadata returned when an admin terminates a native-player handle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoppedHandleSummary {
    pub user_id: String,
    pub item_id: String,
    pub media_title: String,
    pub play_method: PlayMethodKind,
    pub is_live: bool,
}

/// Validates an opaque admin-facing handle identifier (canonical lowercase hyphenated UUID).
pub fn is_valid_admin_handle_id(raw: &str) -> bool {
    raw.len() == 36 && uuid::Uuid::parse_str(raw).is_ok_and(|u| u.hyphenated().to_string() == raw)
}

/// Validates a 128-bit lowercase-hex capability handle emitted by [`generate_handle`].
pub fn is_valid_handle(raw: &str) -> bool {
    raw.len() == 32 && raw.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Generates a fresh 128-bit CSPRNG stream handle encoded as 32 lowercase hex characters.
pub fn generate_handle() -> Result<String, ApiError> {
    let mut bytes = [0u8; 16];
    SysRng
        .try_fill_bytes(&mut bytes)
        .map_err(|e| ApiError::Internal(format!("OS RNG failure generating stream handle: {e}")))?;
    Ok(hex::encode(bytes))
}

#[derive(Clone, Debug)]
pub enum UpstreamStream {
    Direct {
        /// Validated Jellyfin-relative path and auth-stripped query string starting with `/`.
        path_and_query: String,
        mime_type: String,
    },
    Hls {
        /// Validated Jellyfin-relative directory path starting and ending with `/`.
        base_path: String,
        /// Validated Jellyfin-relative master playlist path starting with `/`.
        master_path: String,
        /// Auth-stripped query string for `master.m3u8`.
        master_query: String,
    },
    Demo {
        mime_type: String,
    },
}

#[derive(Clone, Debug)]
pub struct StoredSubtitleTrack {
    pub index: i32,
    pub codec: Option<String>,
    pub is_text: bool,
    pub is_bitmap: bool,
    pub is_burn_in: bool,
    /// Validated Jellyfin-relative delivery URL (auth parameters removed), when supplied.
    pub delivery_url: Option<String>,
}

/// Server-held capability record for one active playback session.
/// Holds the decrypted Jellyfin token strictly in memory (redacted by [`fmt::Debug`]) so the
/// idle reaper and revocation hooks can report `Stopped` upstream.
#[derive(Clone)]
pub struct StreamHandle {
    pub handle: String,
    pub session_token_hash: String,
    pub user_id: String,
    pub item_id: String,
    pub is_demo: bool,
    pub jf_access_token: String,
    pub jf_device_id: String,
    pub play_session_id: String,
    pub media_source_id: String,
    pub live_stream_id: Option<String>,
    pub upstream: UpstreamStream,
    /// Canonicalized HLS variant URIs extracted from the latest served `master.m3u8`.
    pub allowed_hls_variants: Option<Vec<AllowedHlsVariant>>,
    pub subtitles: HashMap<i32, StoredSubtitleTrack>,
    pub font_attachments: HashMap<i32, Option<String>>,
    pub play_method: PlayMethodKind,
    pub is_live: bool,
    pub can_seek: bool,
    pub browser: ClientBrowserFamily,
    pub media_kind: MediaKind,
    pub media_title: String,
    pub media_detail: Option<String>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub container: Option<String>,
    pub bitrate: Option<u64>,
    pub transcode_reasons: Vec<String>,
    pub audio_track_codecs: HashMap<i32, Option<String>>,
    pub selected_audio_index: Option<i32>,
    pub selected_subtitle_index: Option<i32>,
    pub burn_in_subtitles: bool,
    pub position_ticks: i64,
    pub is_paused: bool,
    pub created_at: Instant,
    pub last_activity: Instant,
    /// Broadcast signal flipped to `true` when the handle is stopped, evicted, reaped, or revoked
    /// so any in-flight upstream proxy pump terminates immediately.
    pub cancel_tx: Arc<watch::Sender<bool>>,
}

impl fmt::Debug for StreamHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamHandle")
            .field("handle", &self.handle)
            .field("user_id", &self.user_id)
            .field("item_id", &self.item_id)
            .field("is_demo", &self.is_demo)
            .field("jf_access_token", &"[REDACTED]")
            .field("jf_device_id", &self.jf_device_id)
            .field("play_session_id", &self.play_session_id)
            .field("media_source_id", &self.media_source_id)
            .field("live_stream_id", &self.live_stream_id)
            .field("play_method", &self.play_method)
            .field("is_live", &self.is_live)
            .field("position_ticks", &self.position_ticks)
            .field("is_paused", &self.is_paused)
            .finish()
    }
}

impl StreamHandle {
    pub fn cancel(&self) {
        self.cancel_tx.send_replace(true);
    }

    pub fn subscribe_cancel(&self) -> watch::Receiver<bool> {
        self.cancel_tx.subscribe()
    }

    pub fn to_playback_snapshot(&self, stopped: bool) -> PlaybackSnapshot {
        let device_name = match self.browser {
            ClientBrowserFamily::Chromium => "Chromium",
            ClientBrowserFamily::Firefox => "Firefox",
            ClientBrowserFamily::Safari => "Safari",
            ClientBrowserFamily::Other => "Browser",
        };
        let audio_codec = self
            .selected_audio_index
            .and_then(|idx| self.audio_track_codecs.get(&idx))
            .and_then(|c| c.clone())
            .or_else(|| self.audio_codec.clone());
        let selected_sub = self
            .selected_subtitle_index
            .filter(|&i| i >= 0)
            .and_then(|idx| self.subtitles.get(&idx));
        let subtitle_burn_in = self.burn_in_subtitles
            || selected_sub.is_some_and(|s| s.is_burn_in)
            || self
                .transcode_reasons
                .iter()
                .any(|r| r.to_ascii_lowercase().contains("subtitle"));
        let position_label = if self.is_live || self.position_ticks <= 0 {
            None
        } else {
            Some(jellyfin::format_ticks_hms(self.position_ticks))
        };

        PlaybackSnapshot {
            session_id: self.play_session_id.clone(),
            captured_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            client_name: Some("McHub Web".to_string()),
            device_name: Some(device_name.to_string()),
            app_version: Some(env!("MCHUB_EFFECTIVE_VERSION").to_string()),
            suggested_platform: Platform::Web,
            media_kind: self.media_kind,
            media_item_id: Some(self.item_id.clone()),
            media_title: self.media_title.clone(),
            media_detail: self.media_detail.clone(),
            play_method: self.play_method,
            transcode_reasons: self.transcode_reasons.clone(),
            video_codec: self.video_codec.clone(),
            audio_codec,
            container: self.container.clone(),
            bitrate_kbps: self.bitrate.map(|b| b / 1000),
            subtitle_codec: selected_sub.and_then(|s| s.codec.clone()),
            subtitle_burn_in,
            position_label,
            is_paused: if stopped { true } else { self.is_paused },
            is_live: self.is_live,
        }
    }
}

/// Brief per-(user, item) summary cached when serving `GET /media/{id}/player` so the immediately
/// following `POST /media/{id}/playback` knows whether the item is live and captures clean display
/// metadata for `/api/hub/issues/playback-context` without a redundant round-trip.
#[derive(Clone, Debug)]
pub struct ItemSummaryMeta {
    pub is_live: bool,
    pub default_media_source_id: Option<String>,
    pub media_kind: MediaKind,
    pub media_title: String,
    pub media_detail: Option<String>,
    pub runtime_ticks: Option<i64>,
    cached_at: Instant,
}

impl ItemSummaryMeta {
    pub fn new(
        is_live: bool,
        default_media_source_id: Option<String>,
        media_kind: MediaKind,
        media_title: String,
        media_detail: Option<String>,
        runtime_ticks: Option<i64>,
    ) -> Self {
        Self {
            is_live,
            default_media_source_id,
            media_kind,
            media_title,
            media_detail,
            runtime_ticks,
            cached_at: Instant::now(),
        }
    }
}

#[derive(Default)]
struct RegistryInner {
    handles: HashMap<String, StreamHandle>,
    admin_to_handle: HashMap<String, String>,
    handle_to_admin: HashMap<String, String>,
    recently_stopped: HashMap<String, (Instant, PlaybackSnapshot)>,
    item_meta: HashMap<(String, String), ItemSummaryMeta>,
    revocation_seq: u64,
    session_tombstones: HashMap<String, (Instant, u64)>,
    user_tombstones: HashMap<String, (Instant, u64)>,
}

impl RegistryInner {
    fn insert_handle(&mut self, entry: StreamHandle) -> String {
        let key = entry.handle.clone();
        if let Some(old_admin) = self.handle_to_admin.remove(&key) {
            self.admin_to_handle.remove(&old_admin);
        }
        let admin_id = uuid::Uuid::new_v4().to_string();
        self.admin_to_handle.insert(admin_id.clone(), key.clone());
        self.handle_to_admin.insert(key.clone(), admin_id.clone());
        self.handles.insert(key, entry);
        admin_id
    }

    fn remove_handle(&mut self, handle_key: &str) -> Option<StreamHandle> {
        if let Some(admin_id) = self.handle_to_admin.remove(handle_key) {
            self.admin_to_handle.remove(&admin_id);
        }
        self.handles.remove(handle_key)
    }

    fn record_tombstone(
        map: &mut HashMap<String, (Instant, u64)>,
        key: String,
        now: Instant,
        seq: u64,
    ) {
        map.retain(|_, (ts, _)| now.duration_since(*ts) < TOMBSTONE_TTL);
        if map.len() >= MAX_TOMBSTONES && !map.contains_key(&key) {
            if let Some(oldest) = map
                .iter()
                .min_by_key(|(_, (ts, s))| (*ts, *s))
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest);
            }
        }
        map.insert(key, (now, seq));
    }

    fn is_tombstoned(
        &self,
        session_token_hash: &str,
        user_id: &str,
        stamp: PlaybackStartStamp,
        now: Instant,
    ) -> bool {
        if let Some(&(ts, _)) = self.session_tombstones.get(session_token_hash) {
            if now.duration_since(ts) < TOMBSTONE_TTL {
                return true;
            }
        }
        if let Some(&(ts, seq)) = self.user_tombstones.get(user_id) {
            if now.duration_since(ts) < TOMBSTONE_TTL && (ts > stamp.started_at || seq > stamp.seq)
            {
                return true;
            }
        }
        false
    }

    fn record_stopped(&mut self, handle: &StreamHandle, now: Instant) {
        self.recently_stopped
            .retain(|_, (ts, _)| now.duration_since(*ts) < RECENT_SNAPSHOT_TTL);
        if self.recently_stopped.len() >= MAX_RECENT_SNAPSHOTS
            && !self.recently_stopped.contains_key(&handle.user_id)
        {
            if let Some(oldest) = self
                .recently_stopped
                .iter()
                .min_by_key(|(_, (ts, _))| *ts)
                .map(|(k, _)| k.clone())
            {
                self.recently_stopped.remove(&oldest);
            }
        }
        self.recently_stopped.insert(
            handle.user_id.clone(),
            (now, handle.to_playback_snapshot(true)),
        );
    }
}

/// Prune dead per-device report locks once the map grows past this many entries.
const REPORT_LOCK_PRUNE_THRESHOLD: usize = 256;

#[derive(Default)]
pub struct PlayerRegistry {
    inner: Mutex<RegistryInner>,
    report_locks: Mutex<HashMap<String, Weak<tokio::sync::RwLock<()>>>>,
}

impl PlayerRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Lock that orders Jellyfin session reports for one Jellyfin device id (one McHub login).
    /// Jellyfin's `Stopped` clears the device session's Now Playing whatever item it names, so a
    /// stop still in flight (it first kills the transcode, and may be retried) must land before
    /// the next item's `Start` or progress on the same device. Stops take it shared; `Start` and
    /// progress-type reports take it exclusively. Callers bound their wait, so a hung upstream
    /// call delays the other side instead of blocking it.
    pub fn device_report_lock(&self, device_id: &str) -> Arc<tokio::sync::RwLock<()>> {
        let mut map = self.report_locks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(lock) = map.get(device_id).and_then(Weak::upgrade) {
            return lock;
        }
        if map.len() >= REPORT_LOCK_PRUNE_THRESHOLD {
            map.retain(|_, weak| weak.strong_count() > 0);
        }
        let lock = Arc::new(tokio::sync::RwLock::new(()));
        map.insert(device_id.to_string(), Arc::downgrade(&lock));
        lock
    }

    pub fn cache_item_meta(&self, user_id: &str, item_id: &str, meta: ItemSummaryMeta) {
        let now = Instant::now();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .item_meta
            .retain(|_, v| now.duration_since(v.cached_at) < ITEM_META_TTL);
        let key = (user_id.to_string(), item_id.to_string());
        if guard.item_meta.len() >= MAX_ITEM_META_ENTRIES && !guard.item_meta.contains_key(&key) {
            if let Some(oldest) = guard
                .item_meta
                .iter()
                .min_by_key(|(_, v)| v.cached_at)
                .map(|(k, _)| k.clone())
            {
                guard.item_meta.remove(&oldest);
            }
        }
        guard.item_meta.insert(key, meta);
    }

    pub fn get_item_meta(&self, user_id: &str, item_id: &str) -> Option<ItemSummaryMeta> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard
            .item_meta
            .get(&(user_id.to_string(), item_id.to_string()))?;
        if entry.cached_at.elapsed() < ITEM_META_TTL {
            Some(entry.clone())
        } else {
            None
        }
    }

    /// Captures the revocation stamp prior to negotiating a new playback session.
    pub fn begin_start(&self) -> PlaybackStartStamp {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        PlaybackStartStamp {
            started_at: Instant::now(),
            seq: guard.revocation_seq,
        }
    }

    /// Atomically verifies no matching revocation tombstone supersedes `stamp`, optionally removes
    /// `replaces_handle` (without cancelling its stream or recording a stopped snapshot), inserts
    /// `entry`, and evicts (cancelling and recording stopped snapshots for) the user's oldest
    /// *other* handle(s) if the user exceeds [`MAX_PLAYER_HANDLES_PER_USER`].
    ///
    /// Returns `Err(entry)` if refused due to a session or user revocation tombstone.
    pub fn insert_if_active(
        &self,
        entry: StreamHandle,
        stamp: PlaybackStartStamp,
        replaces_handle: Option<&str>,
    ) -> Result<InsertOutcome, Box<StreamHandle>> {
        let now = Instant::now();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_tombstoned(&entry.session_token_hash, &entry.user_id, stamp, now) {
            return Err(Box::new(entry));
        }

        let replaced = replaces_handle
            .filter(|id| is_valid_handle(id))
            .and_then(|old_id| {
                let matches = guard.handles.get(old_id).is_some_and(|h| {
                    h.session_token_hash == entry.session_token_hash && h.user_id == entry.user_id
                });
                matches.then(|| guard.remove_handle(old_id)).flatten()
            });

        let inserted_key = entry.handle.clone();
        let user_id = entry.user_id.clone();
        guard.insert_handle(entry);

        let mut evicted = Vec::new();
        loop {
            let user_count = guard
                .handles
                .values()
                .filter(|h| h.user_id == user_id)
                .count();
            if user_count <= MAX_PLAYER_HANDLES_PER_USER {
                break;
            }
            let oldest_key = guard
                .handles
                .values()
                .filter(|h| h.user_id == user_id && h.handle != inserted_key)
                .min_by_key(|h| (h.last_activity, h.created_at))
                .map(|h| h.handle.clone());
            if let Some(oldest_key) = oldest_key {
                if let Some(removed) = guard.remove_handle(&oldest_key) {
                    removed.cancel();
                    guard.record_stopped(&removed, now);
                    evicted.push(removed);
                }
            } else {
                break;
            }
        }
        Ok(InsertOutcome { replaced, evicted })
    }

    /// Replaces the allowed HLS variant set for an owned handle (called when serving
    /// `master.m3u8`). Returns `false` if the handle no longer exists or ownership does not match.
    pub fn set_hls_variants(
        &self,
        handle_id: &str,
        session_token_hash: &str,
        user_id: &str,
        item_id: &str,
        variants: Vec<AllowedHlsVariant>,
    ) -> bool {
        if !is_valid_handle(handle_id) {
            return false;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.handles.get_mut(handle_id) else {
            return false;
        };
        if entry.session_token_hash != session_token_hash
            || entry.user_id != user_id
            || entry.item_id != item_id
        {
            return false;
        }
        entry.allowed_hls_variants = Some(variants);
        true
    }

    /// Removes a handle being replaced by a renegotiation for the same session and user, without
    /// recording it as a stopped snapshot (the newly negotiated handle takes its place).
    pub fn take_for_replace(
        &self,
        handle_id: &str,
        session_token_hash: &str,
        user_id: &str,
    ) -> Option<StreamHandle> {
        if !is_valid_handle(handle_id) {
            return None;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let matches = guard
            .handles
            .get(handle_id)
            .is_some_and(|h| h.session_token_hash == session_token_hash && h.user_id == user_id);
        if matches {
            guard.remove_handle(handle_id)
        } else {
            None
        }
    }

    /// Looks up a handle verifying session hash, user id, and item id, updating `last_activity`.
    pub fn get_and_touch(
        &self,
        handle_id: &str,
        session_token_hash: &str,
        user_id: &str,
        item_id: &str,
    ) -> Option<StreamHandle> {
        if !is_valid_handle(handle_id) {
            return None;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.handles.get_mut(handle_id)?;
        if entry.session_token_hash != session_token_hash
            || entry.user_id != user_id
            || entry.item_id != item_id
        {
            return None;
        }
        entry.last_activity = Instant::now();
        Some(entry.clone())
    }

    /// Applies playback telemetry from a non-stop event, refreshing `last_activity` and preserving
    /// stored `position_ticks` / `is_paused` when omitted (`None`). Returns the updated handle copy.
    #[allow(clippy::too_many_arguments)]
    pub fn update_state(
        &self,
        handle_id: &str,
        session_token_hash: &str,
        user_id: &str,
        item_id: &str,
        position_ticks: Option<i64>,
        is_paused: Option<bool>,
        audio_stream_index: Option<i32>,
        subtitle_stream_index: Option<i32>,
    ) -> Option<StreamHandle> {
        if !is_valid_handle(handle_id) {
            return None;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.handles.get_mut(handle_id)?;
        if entry.session_token_hash != session_token_hash
            || entry.user_id != user_id
            || entry.item_id != item_id
        {
            return None;
        }
        entry.last_activity = Instant::now();
        if let Some(pos) = position_ticks {
            entry.position_ticks = pos.max(0);
        }
        if let Some(paused) = is_paused {
            entry.is_paused = paused;
        }
        if let Some(audio_idx) = audio_stream_index {
            entry.selected_audio_index = Some(audio_idx);
        }
        if let Some(sub_idx) = subtitle_stream_index {
            entry.selected_subtitle_index = if sub_idx < 0 { None } else { Some(sub_idx) };
        }
        Some(entry.clone())
    }

    /// Removes and cancels a handle on explicit `stop`, updating its last position when provided
    /// and recording a recently stopped snapshot for issue playback context.
    pub fn remove_stopped(
        &self,
        handle_id: &str,
        session_token_hash: &str,
        user_id: &str,
        item_id: &str,
        position_ticks: Option<i64>,
    ) -> Option<StreamHandle> {
        if !is_valid_handle(handle_id) {
            return None;
        }
        let now = Instant::now();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let matches = guard.handles.get(handle_id).is_some_and(|h| {
            h.session_token_hash == session_token_hash
                && h.user_id == user_id
                && h.item_id == item_id
        });
        if !matches {
            return None;
        }
        let mut removed = guard.remove_handle(handle_id)?;
        removed.cancel();
        if let Some(pos) = position_ticks {
            removed.position_ticks = pos.max(0);
        }
        removed.is_paused = true;
        guard.record_stopped(&removed, now);
        Some(removed)
    }

    /// Drains and cancels handles idle for at least `idle_timeout` and prunes expired caches and
    /// revocation tombstones.
    pub fn drain_idle(&self, idle_timeout: Duration) -> Vec<StreamHandle> {
        let now = Instant::now();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let expired_keys: Vec<String> = guard
            .handles
            .iter()
            .filter(|(_, h)| now.duration_since(h.last_activity) >= idle_timeout)
            .map(|(k, _)| k.clone())
            .collect();
        let mut expired = Vec::with_capacity(expired_keys.len());
        for key in expired_keys {
            if let Some(mut handle) = guard.remove_handle(&key) {
                handle.cancel();
                handle.is_paused = true;
                guard.record_stopped(&handle, now);
                expired.push(handle);
            }
        }
        guard
            .recently_stopped
            .retain(|_, (ts, _)| now.duration_since(*ts) < RECENT_SNAPSHOT_TTL);
        guard
            .item_meta
            .retain(|_, v| now.duration_since(v.cached_at) < ITEM_META_TTL);
        guard
            .session_tombstones
            .retain(|_, (ts, _)| now.duration_since(*ts) < TOMBSTONE_TTL);
        guard
            .user_tombstones
            .retain(|_, (ts, _)| now.duration_since(*ts) < TOMBSTONE_TTL);
        expired
    }

    /// Records a session revocation tombstone and removes/cancels all handles bound to
    /// `session_token_hash` (on logout or revocation).
    pub fn drain_session(&self, session_token_hash: &str) -> Vec<StreamHandle> {
        let now = Instant::now();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.revocation_seq = guard.revocation_seq.saturating_add(1);
        let seq = guard.revocation_seq;
        RegistryInner::record_tombstone(
            &mut guard.session_tombstones,
            session_token_hash.to_string(),
            now,
            seq,
        );
        let keys: Vec<String> = guard
            .handles
            .iter()
            .filter(|(_, h)| h.session_token_hash == session_token_hash)
            .map(|(k, _)| k.clone())
            .collect();
        keys.into_iter()
            .filter_map(|k| {
                let handle = guard.remove_handle(&k)?;
                handle.cancel();
                Some(handle)
            })
            .collect()
    }

    /// Records a user revocation tombstone, removes cached snapshots/metadata, and removes/cancels
    /// all handles belonging to `user_id` (on ban or account deletion).
    pub fn drain_user(&self, user_id: &str) -> Vec<StreamHandle> {
        let now = Instant::now();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.revocation_seq = guard.revocation_seq.saturating_add(1);
        let seq = guard.revocation_seq;
        RegistryInner::record_tombstone(&mut guard.user_tombstones, user_id.to_string(), now, seq);
        let keys: Vec<String> = guard
            .handles
            .iter()
            .filter(|(_, h)| h.user_id == user_id)
            .map(|(k, _)| k.clone())
            .collect();
        guard.recently_stopped.remove(user_id);
        guard.item_meta.retain(|(uid, _), _| uid != user_id);
        keys.into_iter()
            .filter_map(|k| {
                let handle = guard.remove_handle(&k)?;
                handle.cancel();
                Some(handle)
            })
            .collect()
    }

    /// Returns a [`PlaybackSnapshot`] built from the user's most recently active live native
    /// player handle, or falling back to their most recently stopped handle within 10 minutes.
    pub fn latest_snapshot_for_user(&self, user_id: &str) -> Option<PlaybackSnapshot> {
        let now = Instant::now();
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(live) = guard
            .handles
            .values()
            .filter(|h| h.user_id == user_id)
            .max_by_key(|h| (h.last_activity, h.created_at))
        {
            return Some(live.to_playback_snapshot(false));
        }
        if let Some((stopped_at, snap)) = guard.recently_stopped.get(user_id) {
            if now.duration_since(*stopped_at) < RECENT_SNAPSHOT_TTL {
                return Some(snap.clone());
            }
        }
        None
    }

    /// Backdates a handle's `last_activity` timestamp for deterministic idle-reaper testing.
    #[doc(hidden)]
    pub fn backdate_handle_for_test(&self, handle_id: &str, age: Duration) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.handles.get_mut(handle_id) else {
            return false;
        };
        if let Some(earlier) = Instant::now().checked_sub(age) {
            entry.last_activity = earlier;
            true
        } else {
            false
        }
    }

    /// Returns the number of currently active stream handles.
    pub fn active_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .handles
            .len()
    }

    /// Returns a low-cardinality snapshot of active stream handles for Prometheus `/metrics`.
    pub fn active_metrics_snapshot(&self) -> PlayerActiveMetricsSnapshot {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut by_method_and_kind: BTreeMap<(&'static str, &'static str), usize> = BTreeMap::new();
        for handle in guard.handles.values() {
            let key = (
                play_method_metric_label(handle.play_method),
                media_kind_stream_label(handle.is_live),
            );
            *by_method_and_kind.entry(key).or_insert(0) += 1;
        }
        PlayerActiveMetricsSnapshot {
            active_handles_total: guard.handles.len(),
            by_method_and_kind,
        }
    }

    /// Lists safe, secret-free metadata for all currently active native-player handles
    /// sorted by most recently active first.
    pub fn list_admin_handles(&self) -> Vec<AdminHandleRecord> {
        let now = Instant::now();
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<AdminHandleRecord> = guard
            .handles
            .values()
            .filter_map(|h| {
                let admin_id = guard.handle_to_admin.get(&h.handle)?.clone();
                let audio_codec = h
                    .selected_audio_index
                    .and_then(|idx| h.audio_track_codecs.get(&idx))
                    .and_then(|c| c.clone())
                    .or_else(|| h.audio_codec.clone());
                let selected_sub = h
                    .selected_subtitle_index
                    .filter(|&i| i >= 0)
                    .and_then(|idx| h.subtitles.get(&idx));
                let subtitle_burn_in = h.burn_in_subtitles
                    || selected_sub.is_some_and(|s| s.is_burn_in)
                    || h.transcode_reasons
                        .iter()
                        .any(|r| r.to_ascii_lowercase().contains("subtitle"));
                let position_label = if h.is_live || h.position_ticks <= 0 {
                    None
                } else {
                    Some(jellyfin::format_ticks_hms(h.position_ticks))
                };
                Some(AdminHandleRecord {
                    admin_id,
                    user_id: h.user_id.clone(),
                    browser: h.browser,
                    media_title: h.media_title.clone(),
                    media_detail: h.media_detail.clone(),
                    media_kind: h.media_kind,
                    play_method: h.play_method,
                    video_codec: h.video_codec.clone(),
                    audio_codec,
                    bitrate_kbps: h.bitrate.map(|b| b / 1000),
                    position_label,
                    subtitle_burn_in,
                    is_paused: h.is_paused,
                    is_live: h.is_live,
                    is_demo: h.is_demo,
                    age_secs: now.duration_since(h.created_at).as_secs(),
                    idle_secs: now.duration_since(h.last_activity).as_secs(),
                })
            })
            .collect();
        out.sort_by(|a, b| {
            a.idle_secs
                .cmp(&b.idle_secs)
                .then_with(|| a.age_secs.cmp(&b.age_secs))
                .then_with(|| a.admin_id.cmp(&b.admin_id))
        });
        out
    }

    /// Removes and cancels a single handle by its opaque admin-scoped ID (`admin_id`),
    /// recording a stopped snapshot so issue context stays consistent.
    pub fn remove_by_admin_id(&self, admin_id: &str) -> Option<StreamHandle> {
        if !is_valid_admin_handle_id(admin_id) {
            return None;
        }
        let now = Instant::now();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let handle_key = guard.admin_to_handle.get(admin_id)?.clone();
        let mut removed = guard.remove_handle(&handle_key)?;
        removed.cancel();
        removed.is_paused = true;
        guard.record_stopped(&removed, now);
        Some(removed)
    }
}

/// Enforces per-user (16) and global (256) caps on concurrent upstream media requests.
/// Permits remain held until the returned [`MediaConcurrencyPermit`] (typically moved into the
/// response body stream) is dropped.
#[derive(Clone)]
pub struct MediaConcurrencyGuard {
    global: Arc<Semaphore>,
    per_user: Arc<Mutex<HashMap<String, Arc<Semaphore>>>>,
    max_per_user: usize,
}

#[derive(Debug)]
pub struct MediaConcurrencyPermit {
    _global: OwnedSemaphorePermit,
    _user: OwnedSemaphorePermit,
}

impl Default for MediaConcurrencyGuard {
    fn default() -> Self {
        Self::new(MAX_CONCURRENT_MEDIA_PER_USER, MAX_CONCURRENT_MEDIA_GLOBAL)
    }
}

impl MediaConcurrencyGuard {
    pub fn new(max_per_user: usize, max_global: usize) -> Self {
        Self {
            global: Arc::new(Semaphore::new(max_global)),
            per_user: Arc::new(Mutex::new(HashMap::new())),
            max_per_user,
        }
    }

    pub fn try_acquire(&self, user_id: &str) -> Option<MediaConcurrencyPermit> {
        let global_permit = Arc::clone(&self.global).try_acquire_owned().ok()?;
        let user_sem = {
            let mut guard = self.per_user.lock().unwrap_or_else(|e| e.into_inner());
            if guard.len() >= MAX_CONCURRENCY_USERS && !guard.contains_key(user_id) {
                let cap = self.max_per_user;
                guard.retain(|_, sem| Arc::strong_count(sem) > 1 || sem.available_permits() < cap);
                if guard.len() >= MAX_CONCURRENCY_USERS {
                    return None;
                }
            }
            Arc::clone(
                guard
                    .entry(user_id.to_string())
                    .or_insert_with(|| Arc::new(Semaphore::new(self.max_per_user))),
            )
        };
        let user_permit = user_sem.try_acquire_owned().ok()?;
        Some(MediaConcurrencyPermit {
            _global: global_permit,
            _user: user_permit,
        })
    }

    /// Returns the number of currently available global media stream permits.
    pub fn available_global_permits(&self) -> usize {
        self.global.available_permits()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_handle(handle: &str, user_id: &str, token: &str) -> StreamHandle {
        let now = Instant::now();
        StreamHandle {
            handle: handle.to_string(),
            session_token_hash: format!("sess-{user_id}"),
            user_id: user_id.to_string(),
            item_id: "item1234567890abcdef1234567890ab".to_string(),
            is_demo: false,
            jf_access_token: token.to_string(),
            jf_device_id: "dev-1".to_string(),
            play_session_id: format!("ps-{handle}"),
            media_source_id: "ms-1".to_string(),
            live_stream_id: None,
            upstream: UpstreamStream::Demo {
                mime_type: "video/mp4".to_string(),
            },
            allowed_hls_variants: None,
            subtitles: HashMap::new(),
            font_attachments: HashMap::new(),
            play_method: PlayMethodKind::DirectPlay,
            is_live: false,
            can_seek: true,
            browser: ClientBrowserFamily::Chromium,
            media_kind: MediaKind::Movie,
            media_title: "Sample".to_string(),
            media_detail: None,
            video_codec: Some("h264".to_string()),
            audio_codec: Some("aac".to_string()),
            container: Some("mp4".to_string()),
            bitrate: Some(5_000_000),
            transcode_reasons: Vec::new(),
            audio_track_codecs: HashMap::new(),
            selected_audio_index: Some(1),
            selected_subtitle_index: None,
            burn_in_subtitles: false,
            position_ticks: 900_000_000,
            is_paused: false,
            created_at: now,
            last_activity: now,
            cancel_tx: new_cancel_signal(),
        }
    }

    #[test]
    fn debug_redacts_jellyfin_access_token() {
        let secret = "super-secret-jf-token-value";
        let h = sample_handle(&"a".repeat(32), "u1", secret);
        let formatted = format!("{h:?}");
        assert!(!formatted.contains(secret));
        assert!(formatted.contains("[REDACTED]"));
    }

    #[test]
    fn seventh_handle_evicts_oldest_and_never_evicts_newly_inserted() {
        let reg = PlayerRegistry::new();
        let stamp = reg.begin_start();
        for i in 0..MAX_PLAYER_HANDLES_PER_USER {
            let id = format!("{i:032x}");
            let mut h = sample_handle(&id, "u1", "tok");
            h.last_activity = Instant::now() - Duration::from_secs((20 - i) as u64);
            assert!(reg
                .insert_if_active(h, stamp, None)
                .unwrap()
                .evicted
                .is_empty());
        }
        // Even with timestamps older than every existing handle, the newly inserted handle survives.
        let new_id = format!("{:032x}", 99);
        let mut newest = sample_handle(&new_id, "u1", "tok");
        newest.created_at = Instant::now() - Duration::from_secs(3600);
        newest.last_activity = Instant::now() - Duration::from_secs(3600);
        let new_rx = newest.subscribe_cancel();
        let outcome = reg.insert_if_active(newest, stamp, None).unwrap();
        assert_eq!(outcome.evicted.len(), 1);
        assert_eq!(outcome.evicted[0].handle, format!("{:032x}", 0));
        assert!(*outcome.evicted[0].subscribe_cancel().borrow());
        assert!(!*new_rx.borrow());
        assert_eq!(reg.active_count(), MAX_PLAYER_HANDLES_PER_USER);
    }

    #[test]
    fn tombstones_reject_inflight_inserts_but_allow_later_sessions() {
        let reg = PlayerRegistry::new();
        let before_drain = reg.begin_start();
        let _ = reg.drain_session("sess-u1");
        let h_sess = sample_handle(&"b".repeat(32), "u1", "tok");
        assert!(reg.insert_if_active(h_sess, before_drain, None).is_err());

        let before_ban = reg.begin_start();
        let _ = reg.drain_user("u2");
        let h_banned = sample_handle(&"c".repeat(32), "u2", "tok");
        assert!(reg.insert_if_active(h_banned, before_ban, None).is_err());

        // A new session started after drain_user is permitted.
        let after_ban = reg.begin_start();
        let mut h_new = sample_handle(&"d".repeat(32), "u2", "tok");
        h_new.session_token_hash = "sess-u2-new".to_string();
        assert!(reg.insert_if_active(h_new, after_ban, None).is_ok());
    }

    #[test]
    fn take_for_replace_does_not_cancel_stream_signal() {
        let reg = PlayerRegistry::new();
        let stamp = reg.begin_start();
        let old_id = "e".repeat(32);
        let old = sample_handle(&old_id, "u1", "tok");
        let old_rx = old.subscribe_cancel();
        reg.insert_if_active(old, stamp, None).unwrap();
        let new_h = sample_handle(&"f".repeat(32), "u1", "tok");
        let outcome = reg.insert_if_active(new_h, stamp, Some(&old_id)).unwrap();
        assert_eq!(outcome.replaced.unwrap().handle, old_id);
        assert!(!*old_rx.borrow());
    }

    #[test]
    fn concurrency_guard_enforces_user_and_global_caps() {
        let guard = MediaConcurrencyGuard::new(2, 3);
        let p1 = guard.try_acquire("u1").unwrap();
        let p2 = guard.try_acquire("u1").unwrap();
        assert!(guard.try_acquire("u1").is_none());
        let _p3 = guard.try_acquire("u2").unwrap();
        assert!(guard.try_acquire("u3").is_none());
        drop(p1);
        assert!(guard.try_acquire("u1").is_some());
        drop(p2);
    }

    #[test]
    fn active_metrics_snapshot_and_admin_handle_lifecycle_keep_capability_handles_private() {
        let reg = PlayerRegistry::new();
        let stamp = reg.begin_start();

        let cap_vod = "1".repeat(32);
        let mut h_vod = sample_handle(&cap_vod, "u1", "jf-secret-token-vod");
        h_vod.play_method = PlayMethodKind::DirectPlay;
        h_vod.is_live = false;
        let vod_cancel = h_vod.subscribe_cancel();
        reg.insert_if_active(h_vod, stamp, None).unwrap();

        let cap_live = "2".repeat(32);
        let mut h_live = sample_handle(&cap_live, "u2", "jf-secret-token-live");
        h_live.play_method = PlayMethodKind::Transcode;
        h_live.is_live = true;
        h_live.media_kind = MediaKind::LiveTv;
        reg.insert_if_active(h_live, stamp, None).unwrap();

        let snap = reg.active_metrics_snapshot();
        assert_eq!(snap.active_handles_total, 2);
        assert_eq!(
            snap.by_method_and_kind.get(&("direct_play", "vod")),
            Some(&1)
        );
        assert_eq!(
            snap.by_method_and_kind.get(&("transcode", "live")),
            Some(&1)
        );

        let listed = reg.list_admin_handles();
        assert_eq!(listed.len(), 2);
        for rec in &listed {
            assert!(is_valid_admin_handle_id(&rec.admin_id));
            assert_ne!(rec.admin_id, cap_vod);
            assert_ne!(rec.admin_id, cap_live);
            let dbg = format!("{rec:?}");
            assert!(!dbg.contains(&cap_vod));
            assert!(!dbg.contains(&cap_live));
            assert!(!dbg.contains("jf-secret-token"));
        }

        // Raw capability handles and invalid IDs must NOT match remove_by_admin_id.
        assert!(reg.remove_by_admin_id(&cap_vod).is_none());
        assert!(reg.remove_by_admin_id("../etc/passwd").is_none());
        assert_eq!(reg.active_count(), 2);

        let vod_admin_id = listed
            .iter()
            .find(|r| r.user_id == "u1")
            .expect("vod admin handle")
            .admin_id
            .clone();
        let removed = reg
            .remove_by_admin_id(&vod_admin_id)
            .expect("admin stop removes handle");
        assert_eq!(removed.handle, cap_vod);
        assert!(
            *vod_cancel.borrow(),
            "admin stop must cancel in-flight stream"
        );
        assert_eq!(reg.active_count(), 1);
        assert!(reg.remove_by_admin_id(&vod_admin_id).is_none());

        let snap_after = reg.active_metrics_snapshot();
        assert_eq!(snap_after.active_handles_total, 1);
        assert_eq!(
            snap_after.by_method_and_kind.get(&("direct_play", "vod")),
            None
        );
        assert_eq!(
            snap_after.by_method_and_kind.get(&("transcode", "live")),
            Some(&1)
        );

        let guard = reg.inner.lock().unwrap();
        assert_eq!(guard.admin_to_handle.len(), 1);
        assert_eq!(guard.handle_to_admin.len(), 1);
    }
}
