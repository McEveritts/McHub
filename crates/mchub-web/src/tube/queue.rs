//! Play queue, "Are you still watching?" guard, and per-device playback preferences for the
//! native YouTube dock. Pure Rust (only [`TubeDevicePrefs::load`] / [`TubeDevicePrefs::save`]
//! touch `localStorage`, and only on `wasm32`).

use mchub_models::{TubeBranding, TubePlaylistItem, TubeVideoSummary, TubeWatchHistoryItem};
use serde::{Deserialize, Serialize};

/// Upper bound on queued items (keeps the queue UI and `localStorage` snapshots small).
pub const MAX_QUEUE_ITEMS: usize = 500;
/// Autoplayed videos in a row before asking "Still watching?".
pub const MAX_CONSECUTIVE_AUTOPLAY: u32 = 10;
/// Milliseconds without user interaction before asking "Still watching?" (3 hours).
pub const MAX_IDLE_MS: u64 = 3 * 3600 * 1000;
/// `localStorage` key for [`TubeDevicePrefs`].
pub const TUBE_DEVICE_PREFS_STORAGE_KEY: &str = "mchub_tube_device_prefs";

pub const MIN_PLAYBACK_RATE: f64 = 0.25;
pub const MAX_PLAYBACK_RATE: f64 = 4.0;
pub const MIN_DATA_SAVER_HEIGHT: u16 = 144;
pub const MAX_DATA_SAVER_HEIGHT: u16 = 4320;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TubeQueueItem {
    pub video_id: String,
    pub title: String,
    pub channel_id: String,
    pub channel_name: String,
    pub thumbnail_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<u64>,
}

impl From<&TubeVideoSummary> for TubeQueueItem {
    fn from(v: &TubeVideoSummary) -> Self {
        Self {
            video_id: v.video_id.clone(),
            title: v.dearrow_title.clone().unwrap_or_else(|| v.title.clone()),
            channel_id: v.channel_id.clone(),
            channel_name: v.channel_name.clone(),
            thumbnail_url: v.thumbnail_url.clone(),
            duration_secs: v.duration_secs,
        }
    }
}

impl From<&TubePlaylistItem> for TubeQueueItem {
    fn from(v: &TubePlaylistItem) -> Self {
        Self {
            video_id: v.video_id.clone(),
            title: v.title.clone(),
            channel_id: v.channel_id.clone(),
            channel_name: v.channel_name.clone(),
            thumbnail_url: v.thumbnail_url.clone(),
            duration_secs: v.duration_secs,
        }
    }
}

impl From<&TubeWatchHistoryItem> for TubeQueueItem {
    fn from(v: &TubeWatchHistoryItem) -> Self {
        let duration = v.duration_secs;
        Self {
            video_id: v.video_id.clone(),
            title: v.title.clone(),
            channel_id: v.channel_id.clone(),
            channel_name: v.channel_name.clone(),
            thumbnail_url: v.thumbnail_url.clone(),
            duration_secs: (duration.is_finite() && duration > 0.0)
                .then(|| duration.round() as u64),
        }
    }
}

/// Ordered play queue with a cursor. A video id appears at most once.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TubeQueueState {
    items: Vec<TubeQueueItem>,
    current_index: Option<usize>,
}

impl TubeQueueState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn items(&self) -> &[TubeQueueItem] {
        &self.items
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn current_index(&self) -> Option<usize> {
        self.current_index
    }

    pub fn current(&self) -> Option<&TubeQueueItem> {
        self.current_index.and_then(|i| self.items.get(i))
    }

    pub fn position_of(&self, video_id: &str) -> Option<usize> {
        self.items.iter().position(|i| i.video_id == video_id)
    }

    /// Gives entries the community titles and thumbnails that arrived after they were queued. True
    /// if there were any.
    pub fn rebrand(&mut self, found: &[TubeBranding]) -> bool {
        let mut changed = false;
        for item in &mut self.items {
            let Some(late) = found.iter().find(|b| b.video_id == item.video_id) else {
                continue;
            };
            for (shown, new) in [
                (&mut item.title, &late.title),
                (&mut item.thumbnail_url, &late.thumbnail_url),
            ] {
                if let Some(new) = new {
                    shown.clone_from(new);
                    changed = true;
                }
            }
        }
        changed
    }

    /// Index the next item would be inserted at by [`TubeQueueState::add_next`].
    fn next_slot(&self) -> usize {
        self.current_index.map_or(0, |i| i + 1)
    }

    /// Inserts `item` right after the current one ("Play next"). An item already queued is
    /// moved there instead of duplicated. Returns `false` when the queue is full or `item` is
    /// the current video.
    pub fn add_next(&mut self, item: TubeQueueItem) -> bool {
        if let Some(existing) = self.position_of(&item.video_id) {
            if Some(existing) == self.current_index {
                return false;
            }
            let slot = self.next_slot();
            let to = if existing < slot { slot - 1 } else { slot };
            self.move_item(existing, to);
            self.items[to] = item;
            return true;
        }
        if self.items.len() >= MAX_QUEUE_ITEMS {
            return false;
        }
        let slot = self.next_slot().min(self.items.len());
        self.items.insert(slot, item);
        true
    }

    /// Appends `item` ("Add to queue"). Returns `false` if already queued or the queue is full.
    pub fn enqueue(&mut self, item: TubeQueueItem) -> bool {
        if self.items.len() >= MAX_QUEUE_ITEMS || self.position_of(&item.video_id).is_some() {
            return false;
        }
        self.items.push(item);
        true
    }

    /// Removes the item at `index`. Removing the current item keeps the cursor just before the
    /// slot it vacated, so [`TubeQueueState::next_item`] still plays what followed it.
    pub fn remove(&mut self, index: usize) -> Option<TubeQueueItem> {
        if index >= self.items.len() {
            return None;
        }
        let removed = self.items.remove(index);
        self.current_index = match self.current_index {
            Some(cur) if index < cur => Some(cur - 1),
            Some(cur) if index == cur => cur.checked_sub(1),
            other => other,
        };
        if self.items.is_empty() {
            self.current_index = None;
        }
        Some(removed)
    }

    pub fn remove_video(&mut self, video_id: &str) -> Option<TubeQueueItem> {
        self.position_of(video_id).and_then(|i| self.remove(i))
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.current_index = None;
    }

    /// Replaces the queue with a playlist and starts at `start_index` (clamped). Duplicate
    /// video ids keep their first occurrence; the list is capped at [`MAX_QUEUE_ITEMS`].
    pub fn replace_from_playlist(&mut self, items: Vec<TubeQueueItem>, start_index: usize) {
        let start_id = items.get(start_index).map(|i| i.video_id.clone());
        let mut seen = std::collections::HashSet::new();
        self.items = items
            .into_iter()
            .filter(|i| seen.insert(i.video_id.clone()))
            .take(MAX_QUEUE_ITEMS)
            .collect();
        self.current_index = if self.items.is_empty() {
            None
        } else {
            Some(
                start_id
                    .and_then(|id| self.position_of(&id))
                    .unwrap_or(start_index.min(self.items.len() - 1)),
            )
        };
    }

    /// Moves an item, keeping the cursor on the same video. Returns `false` for bad indices.
    pub fn move_item(&mut self, from: usize, to: usize) -> bool {
        let len = self.items.len();
        if from >= len || to >= len {
            return false;
        }
        if from == to {
            return true;
        }
        let item = self.items.remove(from);
        self.items.insert(to, item);
        if let Some(cur) = self.current_index {
            self.current_index = Some(if cur == from {
                to
            } else if from < cur && to >= cur {
                cur - 1
            } else if from > cur && to <= cur {
                cur + 1
            } else {
                cur
            });
        }
        true
    }

    /// Points the cursor at `video_id` (e.g. the user opened a queued video directly).
    pub fn set_current(&mut self, video_id: &str) -> bool {
        match self.position_of(video_id) {
            Some(i) => {
                self.current_index = Some(i);
                true
            }
            None => false,
        }
    }

    pub fn has_next(&self) -> bool {
        self.next_slot() < self.items.len()
    }

    pub fn has_prev(&self) -> bool {
        self.current_index.is_some_and(|i| i > 0)
    }

    pub fn peek_next(&self) -> Option<&TubeQueueItem> {
        self.items.get(self.next_slot())
    }

    /// Advances the cursor and returns the new current item.
    pub fn next_item(&mut self) -> Option<&TubeQueueItem> {
        if !self.has_next() {
            return None;
        }
        let next = self.next_slot();
        self.current_index = Some(next);
        self.items.get(next)
    }

    /// Moves the cursor back and returns the new current item.
    pub fn prev_item(&mut self) -> Option<&TubeQueueItem> {
        let prev = self.current_index?.checked_sub(1)?;
        self.current_index = Some(prev);
        self.items.get(prev)
    }
}

/// "Are you still watching?" guard: blocks autoplay after [`MAX_CONSECUTIVE_AUTOPLAY`] videos
/// in a row or [`MAX_IDLE_MS`] without any user interaction. Times are `Date.now()` ms.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StillWatchingGuard {
    consecutive_autoplays: u32,
    last_interaction_ms: Option<u64>,
    last_autoplay_ms: Option<u64>,
}

impl StillWatchingGuard {
    pub fn new(now_ms: u64) -> Self {
        Self {
            last_interaction_ms: Some(now_ms),
            ..Self::default()
        }
    }

    /// Any deliberate input (play/pause, seek, click, key press, "Yes, keep watching").
    pub fn record_user_interaction(&mut self, now_ms: u64) {
        self.consecutive_autoplays = 0;
        self.last_interaction_ms = Some(now_ms);
    }

    pub fn record_autoplay(&mut self, now_ms: u64) {
        self.consecutive_autoplays = self.consecutive_autoplays.saturating_add(1);
        self.last_autoplay_ms = Some(now_ms);
    }

    pub fn consecutive_autoplays(&self) -> u32 {
        self.consecutive_autoplays
    }

    pub fn last_autoplay_ms(&self) -> Option<u64> {
        self.last_autoplay_ms
    }

    pub fn idle_ms(&self, now_ms: u64) -> Option<u64> {
        self.last_interaction_ms.map(|t| now_ms.saturating_sub(t))
    }

    pub fn can_autoplay_next(&self, now_ms: u64) -> bool {
        self.consecutive_autoplays < MAX_CONSECUTIVE_AUTOPLAY
            && self.idle_ms(now_ms).is_none_or(|idle| idle < MAX_IDLE_MS)
    }
}

/// Per-device playback preferences (never synced), stored under
/// [`TUBE_DEVICE_PREFS_STORAGE_KEY`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TubeDevicePrefs {
    pub volume: f64,
    pub muted: bool,
    pub playback_rate: f64,
    pub audio_only: bool,
    /// `"normal"` or `"large"`.
    pub caption_size: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_saver_max_height: Option<u16>,
    pub theater_mode: bool,
}

impl Default for TubeDevicePrefs {
    fn default() -> Self {
        Self {
            volume: 1.0,
            muted: false,
            playback_rate: 1.0,
            audio_only: false,
            caption_size: "normal".to_string(),
            data_saver_max_height: None,
            theater_mode: false,
        }
    }
}

pub fn clamp_volume(v: f64) -> f64 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

pub fn clamp_playback_rate(rate: f64) -> f64 {
    if rate.is_finite() && rate > 0.0 {
        rate.clamp(MIN_PLAYBACK_RATE, MAX_PLAYBACK_RATE)
    } else {
        1.0
    }
}

pub fn normalize_caption_size(raw: &str) -> String {
    if raw.trim().eq_ignore_ascii_case("large") {
        "large".to_string()
    } else {
        "normal".to_string()
    }
}

/// `0` / out-of-range heights mean "no data-saver cap".
pub fn normalize_data_saver_height(h: Option<u64>) -> Option<u16> {
    h.filter(|h| (MIN_DATA_SAVER_HEIGHT as u64..=MAX_DATA_SAVER_HEIGHT as u64).contains(h))
        .map(|h| h as u16)
}

impl TubeDevicePrefs {
    /// Clamps every field into its valid range.
    pub fn sanitized(mut self) -> Self {
        self.volume = clamp_volume(self.volume);
        self.playback_rate = clamp_playback_rate(self.playback_rate);
        self.caption_size = normalize_caption_size(&self.caption_size);
        self.data_saver_max_height =
            normalize_data_saver_height(self.data_saver_max_height.map(u64::from));
        self
    }

    /// Lenient parse: missing, mistyped or out-of-range fields fall back to defaults one by one,
    /// so a single corrupted field never resets the rest.
    pub fn from_storage_json(raw: Option<&str>) -> Self {
        let defaults = Self::default();
        let Some(serde_json::Value::Object(map)) =
            raw.and_then(|r| serde_json::from_str::<serde_json::Value>(r).ok())
        else {
            return defaults;
        };
        let f64_field = |k: &str| map.get(k).and_then(serde_json::Value::as_f64);
        let bool_field = |k: &str| map.get(k).and_then(serde_json::Value::as_bool);
        Self {
            volume: f64_field("volume").map_or(defaults.volume, clamp_volume),
            muted: bool_field("muted").unwrap_or(defaults.muted),
            playback_rate: f64_field("playback_rate")
                .map_or(defaults.playback_rate, clamp_playback_rate),
            audio_only: bool_field("audio_only").unwrap_or(defaults.audio_only),
            caption_size: map
                .get("caption_size")
                .and_then(serde_json::Value::as_str)
                .map_or(defaults.caption_size, normalize_caption_size),
            data_saver_max_height: normalize_data_saver_height(
                map.get("data_saver_max_height")
                    .and_then(serde_json::Value::as_u64),
            ),
            theater_mode: bool_field("theater_mode").unwrap_or(defaults.theater_mode),
        }
    }

    pub fn to_storage_json(&self) -> String {
        serde_json::to_string(&self.clone().sanitized()).unwrap_or_else(|_| "{}".to_string())
    }

    /// Effective quality cap: the smaller of the data-saver cap and `account_max_height`
    /// (`0` = uncapped on both sides).
    pub fn effective_max_height(&self, account_max_height: u16) -> u16 {
        match (self.data_saver_max_height, account_max_height) {
            (Some(ds), 0) => ds,
            (Some(ds), acc) => ds.min(acc),
            (None, acc) => acc,
        }
    }

    /// Reads `localStorage` (defaults on the host or when storage is unavailable).
    pub fn load() -> Self {
        #[cfg(target_arch = "wasm32")]
        {
            let raw = web_sys::window()
                .and_then(|w| w.local_storage().ok().flatten())
                .and_then(|s| s.get_item(TUBE_DEVICE_PREFS_STORAGE_KEY).ok().flatten());
            Self::from_storage_json(raw.as_deref())
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            Self::default()
        }
    }

    /// Writes `localStorage` (no-op on the host; storage failures are ignored).
    pub fn save(&self) {
        #[cfg(target_arch = "wasm32")]
        {
            if let Some(storage) = web_sys::window().and_then(|w| w.local_storage().ok().flatten())
            {
                let _ = storage.set_item(TUBE_DEVICE_PREFS_STORAGE_KEY, &self.to_storage_json());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str) -> TubeQueueItem {
        TubeQueueItem {
            video_id: id.to_string(),
            title: format!("Video {id}"),
            channel_id: "UC_x5XG1OV2P6uZZ5FSM9Ttw".into(),
            channel_name: "Chan".into(),
            thumbnail_url: format!("/thumb/{id}.jpg"),
            duration_secs: Some(60),
        }
    }

    fn ids(q: &TubeQueueState) -> Vec<&str> {
        q.items().iter().map(|i| i.video_id.as_str()).collect()
    }

    fn queue(list: &[&str], start: usize) -> TubeQueueState {
        let mut q = TubeQueueState::new();
        q.replace_from_playlist(list.iter().map(|id| item(id)).collect(), start);
        q
    }

    #[test]
    fn enqueue_appends_without_duplicates() {
        let mut q = TubeQueueState::new();
        assert!(q.enqueue(item("a")));
        assert!(q.enqueue(item("b")));
        assert!(!q.enqueue(item("a")));
        assert_eq!(ids(&q), vec!["a", "b"]);
        assert_eq!(q.current_index(), None);
        assert!(q.has_next());
        assert!(!q.has_prev());
        assert_eq!(q.next_item().map(|i| i.video_id.as_str()), Some("a"));
        assert_eq!(q.current_index(), Some(0));
    }

    #[test]
    fn add_next_inserts_after_current_and_moves_existing() {
        let mut q = queue(&["a", "b", "c", "d"], 1);
        assert!(q.add_next(item("x")));
        assert_eq!(ids(&q), vec!["a", "b", "x", "c", "d"]);
        // Already queued later: moved up to "next".
        assert!(q.add_next(item("d")));
        assert_eq!(ids(&q), vec!["a", "b", "d", "x", "c"]);
        // Already queued earlier: moved after current, cursor follows the current video.
        assert!(q.add_next(item("a")));
        assert_eq!(ids(&q), vec!["b", "a", "d", "x", "c"]);
        assert_eq!(q.current().map(|i| i.video_id.as_str()), Some("b"));
        // The current video cannot be "played next".
        assert!(!q.add_next(item("b")));
        // Empty queue: add_next puts it first.
        let mut empty = TubeQueueState::new();
        assert!(empty.add_next(item("z")));
        assert_eq!(ids(&empty), vec!["z"]);
    }

    #[test]
    fn next_and_prev_walk_the_queue() {
        let mut q = queue(&["a", "b", "c"], 0);
        assert!(!q.has_prev());
        assert_eq!(q.peek_next().map(|i| i.video_id.as_str()), Some("b"));
        assert_eq!(q.next_item().map(|i| i.video_id.as_str()), Some("b"));
        assert_eq!(q.next_item().map(|i| i.video_id.as_str()), Some("c"));
        assert!(!q.has_next());
        assert!(q.next_item().is_none());
        assert_eq!(q.current_index(), Some(2));
        assert_eq!(q.prev_item().map(|i| i.video_id.as_str()), Some("b"));
        assert_eq!(q.prev_item().map(|i| i.video_id.as_str()), Some("a"));
        assert!(q.prev_item().is_none());
        assert_eq!(q.current_index(), Some(0));
    }

    #[test]
    fn remove_adjusts_cursor() {
        let mut q = queue(&["a", "b", "c", "d"], 2);
        assert_eq!(q.remove(0).map(|i| i.video_id), Some("a".to_string()));
        assert_eq!(q.current().map(|i| i.video_id.as_str()), Some("c"));
        assert_eq!(q.remove(9), None);
        // Removing the current item: "next" still plays what followed it.
        assert_eq!(q.current_index(), Some(1));
        q.remove(1);
        assert_eq!(ids(&q), vec!["b", "d"]);
        assert_eq!(q.next_item().map(|i| i.video_id.as_str()), Some("d"));
        // Removing the current first item resets the cursor before the start.
        let mut q = queue(&["a", "b"], 0);
        q.remove(0);
        assert_eq!(q.current_index(), None);
        assert_eq!(q.next_item().map(|i| i.video_id.as_str()), Some("b"));
        assert_eq!(
            q.remove_video("b").map(|i| i.video_id),
            Some("b".to_string())
        );
        assert!(q.is_empty());
        assert_eq!(q.current_index(), None);
    }

    #[test]
    fn move_item_keeps_cursor_on_same_video() {
        let mut q = queue(&["a", "b", "c", "d"], 1);
        assert!(q.move_item(3, 0));
        assert_eq!(ids(&q), vec!["d", "a", "b", "c"]);
        assert_eq!(q.current().map(|i| i.video_id.as_str()), Some("b"));
        assert!(q.move_item(0, 3));
        assert_eq!(ids(&q), vec!["a", "b", "c", "d"]);
        assert_eq!(q.current().map(|i| i.video_id.as_str()), Some("b"));
        assert!(q.move_item(1, 3));
        assert_eq!(q.current_index(), Some(3));
        assert!(!q.move_item(0, 9));
        assert!(q.move_item(2, 2));
    }

    #[test]
    fn replace_from_playlist_clamps_and_dedupes() {
        let q = queue(&["a", "b", "a", "c"], 3);
        assert_eq!(ids(&q), vec!["a", "b", "c"]);
        assert_eq!(q.current().map(|i| i.video_id.as_str()), Some("c"));
        let q = queue(&["a", "b"], 99);
        assert_eq!(q.current_index(), Some(1));
        let q = queue(&[], 0);
        assert_eq!(q.current_index(), None);
        let mut q = queue(&["a", "b"], 0);
        assert!(q.set_current("b"));
        assert!(!q.set_current("zz"));
        q.clear();
        assert!(q.is_empty() && q.current_index().is_none());
    }

    #[test]
    fn queue_is_capped() {
        let mut q = TubeQueueState::new();
        for i in 0..MAX_QUEUE_ITEMS {
            assert!(q.enqueue(item(&format!("v{i}"))));
        }
        assert!(!q.enqueue(item("overflow")));
        assert!(!q.add_next(item("overflow")));
        assert_eq!(q.len(), MAX_QUEUE_ITEMS);
    }

    #[test]
    fn queue_items_convert_from_models() {
        let summary = TubeVideoSummary {
            video_id: "dQw4w9WgXcQ".into(),
            title: "Original".into(),
            dearrow_title: Some("Better title".into()),
            duration_secs: Some(212),
            ..TubeVideoSummary::default()
        };
        let q = TubeQueueItem::from(&summary);
        assert_eq!(q.title, "Better title");
        assert_eq!(q.duration_secs, Some(212));
        let history = TubeWatchHistoryItem {
            video_id: "dQw4w9WgXcQ".into(),
            title: "T".into(),
            channel_id: "c".into(),
            channel_name: "n".into(),
            thumbnail_url: "u".into(),
            position_secs: 1.0,
            duration_secs: 211.6,
            completed: false,
            watched_at: "2026-01-01T00:00:00Z".into(),
            updated_by_device_id: String::new(),
        };
        assert_eq!(TubeQueueItem::from(&history).duration_secs, Some(212));
    }

    #[test]
    fn still_watching_blocks_after_ten_autoplays() {
        let mut g = StillWatchingGuard::new(0);
        for n in 0..MAX_CONSECUTIVE_AUTOPLAY {
            assert!(
                g.can_autoplay_next(1_000),
                "autoplay #{n} should be allowed"
            );
            g.record_autoplay(1_000);
        }
        assert_eq!(g.consecutive_autoplays(), 10);
        assert!(!g.can_autoplay_next(1_000));
        g.record_user_interaction(2_000);
        assert!(g.can_autoplay_next(2_000));
        assert_eq!(g.consecutive_autoplays(), 0);
        assert_eq!(g.last_autoplay_ms(), Some(1_000));
    }

    #[test]
    fn still_watching_blocks_after_three_idle_hours() {
        let start = 1_700_000_000_000;
        let mut g = StillWatchingGuard::new(start);
        assert!(g.can_autoplay_next(start + MAX_IDLE_MS - 1));
        assert!(!g.can_autoplay_next(start + MAX_IDLE_MS));
        g.record_user_interaction(start + MAX_IDLE_MS);
        assert!(g.can_autoplay_next(start + MAX_IDLE_MS + 5));
        // A clock that goes backwards never blocks.
        assert!(g.can_autoplay_next(0));
        // No interaction recorded yet: only the autoplay count applies.
        assert!(StillWatchingGuard::default().can_autoplay_next(u64::MAX));
    }

    #[test]
    fn device_prefs_round_trip_and_defaults() {
        let prefs = TubeDevicePrefs {
            volume: 0.4,
            muted: true,
            playback_rate: 1.5,
            audio_only: true,
            caption_size: "large".into(),
            data_saver_max_height: Some(480),
            theater_mode: true,
        };
        let json = prefs.to_storage_json();
        assert_eq!(TubeDevicePrefs::from_storage_json(Some(&json)), prefs);
        assert_eq!(
            TubeDevicePrefs::from_storage_json(None),
            TubeDevicePrefs::default()
        );
        assert_eq!(
            TubeDevicePrefs::from_storage_json(Some("garbage")),
            TubeDevicePrefs::default()
        );
        assert_eq!(
            TubeDevicePrefs::from_storage_json(Some("[1,2]")),
            TubeDevicePrefs::default()
        );
        assert_eq!(TubeDevicePrefs::load(), TubeDevicePrefs::default());
    }

    #[test]
    fn device_prefs_clamp_and_survive_corrupt_fields() {
        let raw = r#"{"volume": 7, "muted": "yes", "playback_rate": 16, "audio_only": true,
                      "caption_size": "HUGE", "data_saver_max_height": 99999, "theater_mode": 1}"#;
        let p = TubeDevicePrefs::from_storage_json(Some(raw));
        assert_eq!(p.volume, 1.0);
        assert!(!p.muted);
        assert_eq!(p.playback_rate, MAX_PLAYBACK_RATE);
        assert!(p.audio_only);
        assert_eq!(p.caption_size, "normal");
        assert_eq!(p.data_saver_max_height, None);
        assert!(!p.theater_mode);

        let p = TubeDevicePrefs::from_storage_json(Some(
            r#"{"volume": -1, "playback_rate": 0.1, "caption_size": "Large", "data_saver_max_height": 360}"#,
        ));
        assert_eq!(p.volume, 0.0);
        assert_eq!(p.playback_rate, MIN_PLAYBACK_RATE);
        assert_eq!(p.caption_size, "large");
        assert_eq!(p.data_saver_max_height, Some(360));

        let sanitized = TubeDevicePrefs {
            volume: f64::NAN,
            playback_rate: f64::INFINITY,
            data_saver_max_height: Some(0),
            ..TubeDevicePrefs::default()
        }
        .sanitized();
        assert_eq!(sanitized.volume, 1.0);
        assert_eq!(sanitized.playback_rate, 1.0);
        assert_eq!(sanitized.data_saver_max_height, None);
    }

    #[test]
    fn effective_max_height_combines_caps() {
        let mut p = TubeDevicePrefs::default();
        assert_eq!(p.effective_max_height(0), 0);
        assert_eq!(p.effective_max_height(1080), 1080);
        p.data_saver_max_height = Some(480);
        assert_eq!(p.effective_max_height(0), 480);
        assert_eq!(p.effective_max_height(1080), 480);
        assert_eq!(p.effective_max_height(360), 360);
    }
}
