//! Pure in-memory queue operations for Music playback (cap 1000).
//!
//! Guarantees:
//! - Duplicates are allowed (each entry receives a unique client-local `entry_id`).
//! - `filter_playable_with_start` maps the tapped index BEFORE filtering out unavailable
//!   (or restricted explicit) tracks so tapping below an unavailable song starts the exact
//!   song tapped, and tapping an unavailable song starts at the next available song.
//! - Shuffle keeps history and the currently playing track untouched and preserves the
//!   original unshuffled `entry_id` ordering so disabling shuffle restores the exact order
//!   while keeping the currently playing track active.
//! - Autoplay entries always have `source == "autoplay"` or `source.starts_with("autoplay:")`;
//!   no user/context source starts with `"autoplay"`.

use std::collections::{HashMap, HashSet};

use mchub_models::{
    MusicQueueEntry, MusicQueueState, MusicRepeatMode, MusicTrack, MUSIC_QUEUE_MAX_ITEMS,
};

/// Canonical `entry.source` value for radio autoplay tracks.
pub const AUTOPLAY_SOURCE: &str = "autoplay";

/// Number of recent tracks checked to avoid immediate radio autoplay repetitions.
const AUTOPLAY_DEDUP_WINDOW: usize = 25;

/// Minimum history entries retained when trimming the head of a full 1000-track queue for
/// endless autoplay.
const MIN_HISTORY_KEEP: usize = 50;

/// Returns `true` when `source` marks an autoplay-added entry.
pub fn is_autoplay_source(source: &str) -> bool {
    source == AUTOPLAY_SOURCE || source.starts_with("autoplay:")
}

/// Ensures non-autoplay callers never emit a `source` starting with `"autoplay"`.
pub fn sanitize_non_autoplay_source(source: &str) -> String {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return "queue".to_string();
    }
    if trimmed.starts_with("autoplay") {
        format!("queue:{trimmed}")
    } else {
        trimmed.to_string()
    }
}

/// Ensures an autoplay caller's `source` is `"autoplay"` or starts with `"autoplay:"`.
pub fn normalize_autoplay_source(source: &str) -> String {
    let trimmed = source.trim();
    if trimmed.is_empty() || trimmed == AUTOPLAY_SOURCE {
        AUTOPLAY_SOURCE.to_string()
    } else if trimmed.starts_with("autoplay:") {
        trimmed.to_string()
    } else {
        format!("autoplay:{trimmed}")
    }
}

/// True when `track` can be played under the current `allow_explicit` setting.
pub fn is_track_playable(track: &MusicTrack, allow_explicit: bool) -> bool {
    !track.state.unavailable && (allow_explicit || !track.explicit)
}

/// Scans restored `q_<n>` entry ids and returns the highest numeric suffix so newly minted
/// ids never collide with restored server queue entries.
pub fn max_entry_seq(queue: &MusicQueueState) -> u64 {
    queue
        .items
        .iter()
        .filter_map(|e| e.entry_id.strip_prefix("q_")?.parse::<u64>().ok())
        .max()
        .unwrap_or(0)
}

/// Maps `start` to the tapped song BEFORE filtering out unavailable/restricted tracks, then
/// enforces `MUSIC_QUEUE_MAX_ITEMS` while keeping the mapped starting track inside the window.
///
/// - If the track at `start` is playable, the returned index points to that exact track.
/// - If the track at `start` is unavailable/restricted, the returned index points to the next
///   playable track after `start` (wrapping to `0` if none exists after `start`).
/// - Returns `None` if zero tracks are playable.
pub fn filter_playable_with_start(
    tracks: Vec<MusicTrack>,
    start: usize,
    allow_explicit: bool,
) -> Option<(Vec<MusicTrack>, usize)> {
    if tracks.is_empty() {
        return None;
    }
    let clamped_start = start.min(tracks.len() - 1);
    let mut playable = Vec::with_capacity(tracks.len());
    let mut mapped_start: Option<usize> = None;

    for (orig_idx, track) in tracks.into_iter().enumerate() {
        if is_track_playable(&track, allow_explicit) {
            if mapped_start.is_none() && orig_idx >= clamped_start {
                mapped_start = Some(playable.len());
            }
            playable.push(track);
        }
    }

    if playable.is_empty() {
        return None;
    }
    let mut final_start = mapped_start.unwrap_or(0);

    if playable.len() > MUSIC_QUEUE_MAX_ITEMS {
        if final_start < MUSIC_QUEUE_MAX_ITEMS {
            playable.truncate(MUSIC_QUEUE_MAX_ITEMS);
        } else {
            let window_start = final_start.min(playable.len() - MUSIC_QUEUE_MAX_ITEMS);
            playable = playable
                .into_iter()
                .skip(window_start)
                .take(MUSIC_QUEUE_MAX_ITEMS)
                .collect();
            final_start -= window_start;
        }
    }

    Some((playable, final_start))
}

/// Mints queue entries with unique client-local entry ids.
pub fn make_entries(
    tracks: Vec<MusicTrack>,
    source: &str,
    next_seq: &mut u64,
) -> Vec<MusicQueueEntry> {
    tracks
        .into_iter()
        .map(|track| {
            *next_seq = next_seq.wrapping_add(1).max(1);
            MusicQueueEntry {
                entry_id: format!("q_{}", *next_seq),
                track,
                source: source.to_string(),
            }
        })
        .collect()
}

/// Replaces the queue with `tracks` starting at `start` (capped at `MUSIC_QUEUE_MAX_ITEMS`).
pub fn replace_queue(
    queue: &mut MusicQueueState,
    tracks: Vec<MusicTrack>,
    start: usize,
    source: &str,
    next_seq: &mut u64,
) {
    let clean_source = sanitize_non_autoplay_source(source);
    let entries = make_entries(
        tracks.into_iter().take(MUSIC_QUEUE_MAX_ITEMS).collect(),
        &clean_source,
        next_seq,
    );
    if entries.is_empty() {
        queue.items.clear();
        queue.current = None;
        queue.position_ms = 0;
    } else {
        let clamped = start.min(entries.len() - 1) as u32;
        queue.items = entries;
        queue.current = Some(clamped);
        queue.position_ms = 0;
    }
    queue.revision = queue.revision.saturating_add(1);
}

/// True when `source` belongs to a song explicitly added by hand via `play_next` or `play_last`
pub fn is_manual_queue_source(source: &str) -> bool {
    matches!(source.trim(), "play_next" | "play_last")
}

/// Formats the toast copy shown when manually queued songs survive starting new music
pub fn kept_queued_songs_toast(count: usize) -> Option<String> {
    match count {
        0 => None,
        1 => Some("Kept 1 queued song".to_string()),
        n => Some(format!("Kept {n} queued songs")),
    }
}

/// Extracts upcoming songs added by hand (`play_next` / `play_last`) after `queue.current`,
/// preserving their exact queue order.
pub fn take_upcoming_manual_entries(queue: &MusicQueueState) -> Vec<MusicQueueEntry> {
    let Some(cur) = queue.current.map(|c| c as usize) else {
        return Vec::new();
    };
    let start = cur.saturating_add(1);
    if start >= queue.items.len() {
        return Vec::new();
    }
    queue.items[start..]
        .iter()
        .filter(|e| is_manual_queue_source(&e.source))
        .cloned()
        .collect()
}

fn splice_kept_manual_after_current(
    queue: &mut MusicQueueState,
    original_order: &mut Vec<String>,
    kept: Vec<MusicQueueEntry>,
) -> Vec<String> {
    if kept.is_empty() {
        return Vec::new();
    }
    let max_kept = MUSIC_QUEUE_MAX_ITEMS.saturating_sub(1);
    let kept: Vec<MusicQueueEntry> = kept.into_iter().take(max_kept).collect();
    if kept.is_empty() {
        return Vec::new();
    }
    let cur_idx = queue.current.map(|c| c as usize).unwrap_or(0);
    let current_id = queue.items.get(cur_idx).map(|e| e.entry_id.clone());
    let insert_at = (cur_idx + 1).min(queue.items.len());
    let kept_count = kept.len();
    let kept_ids: Vec<String> = kept.iter().map(|e| e.entry_id.clone()).collect();

    queue.items.splice(insert_at..insert_at, kept);

    // Enforce `MUSIC_QUEUE_MAX_ITEMS` without dropping `current` or any kept manual entries.
    if queue.items.len() > MUSIC_QUEUE_MAX_ITEMS {
        let mut overflow = queue.items.len() - MUSIC_QUEUE_MAX_ITEMS;
        let protected_end = insert_at + kept_count;
        if queue.items.len() > protected_end {
            let tail_removable = (queue.items.len() - protected_end).min(overflow);
            let new_len = queue.items.len() - tail_removable;
            queue.items.truncate(new_len);
            overflow -= tail_removable;
        }
        if overflow > 0 {
            if let Some(cur) = queue.current.map(|c| c as usize) {
                let head_removable = cur.min(overflow);
                if head_removable > 0 {
                    queue.items.drain(0..head_removable);
                    queue.current = Some((cur - head_removable) as u32);
                    overflow -= head_removable;
                }
            }
        }
        if overflow > 0 {
            queue.items.truncate(MUSIC_QUEUE_MAX_ITEMS);
        }
    }

    let orig_pos = current_id
        .as_deref()
        .and_then(|cid| original_order.iter().position(|id| id == cid))
        .map(|i| i + 1)
        .unwrap_or(0)
        .min(original_order.len());
    original_order.splice(orig_pos..orig_pos, kept_ids.iter().cloned());
    sync_original_order(queue, original_order);

    let present: HashSet<&str> = queue.items.iter().map(|e| e.entry_id.as_str()).collect();
    kept_ids
        .into_iter()
        .filter(|id| present.contains(id.as_str()))
        .collect()
}

/// Filters unavailable/restricted tracks mapping `start` first, replaces the queue while preserving
/// upcoming manually queued songs (`play_next` / `play_last`) immediately after the new current
/// track, resets shuffle to `false`, applies `default_autoplay`, and
/// snapshots `original_order`.
///
/// Returns `None` (leaving `queue` untouched) if no playable tracks remain; otherwise returns
/// `Some(kept_entry_ids)`.
#[allow(clippy::too_many_arguments)]
pub fn replace_queue_playable_preserving_manual(
    queue: &mut MusicQueueState,
    original_order: &mut Vec<String>,
    tracks: Vec<MusicTrack>,
    start: usize,
    source: &str,
    allow_explicit: bool,
    default_autoplay: bool,
    next_seq: &mut u64,
) -> Option<Vec<String>> {
    let (playable, mapped_start) = filter_playable_with_start(tracks, start, allow_explicit)?;
    let kept = take_upcoming_manual_entries(queue);
    replace_queue(queue, playable, mapped_start, source, next_seq);
    queue.shuffle = false;
    queue.autoplay = default_autoplay;
    *original_order = queue.items.iter().map(|e| e.entry_id.clone()).collect();
    let kept_ids = splice_kept_manual_after_current(queue, original_order, kept);
    Some(kept_ids)
}

/// Filters unavailable/restricted tracks mapping `start` first, replaces the queue (preserving
/// upcoming `play_next` / `play_last` songs), resets shuffle to `false`, applies `default_autoplay`,
/// and snapshots `original_order`. Returns `false` if no playable tracks remain.
#[allow(clippy::too_many_arguments)]
pub fn replace_queue_playable(
    queue: &mut MusicQueueState,
    original_order: &mut Vec<String>,
    tracks: Vec<MusicTrack>,
    start: usize,
    source: &str,
    allow_explicit: bool,
    default_autoplay: bool,
    next_seq: &mut u64,
) -> bool {
    replace_queue_playable_preserving_manual(
        queue,
        original_order,
        tracks,
        start,
        source,
        allow_explicit,
        default_autoplay,
        next_seq,
    )
    .is_some()
}

/// Filters playable tracks, snapshots their original unshuffled order, shuffles the entire list,
/// starts at index 0 with `shuffle = true`, and moves any upcoming manually queued songs
/// (`play_next` / `play_last`) immediately after the new current track.
///
/// Returns `None` if no playable tracks remain; otherwise returns `Some(kept_entry_ids)`.
#[allow(clippy::too_many_arguments)]
pub fn replace_queue_shuffled_preserving_manual(
    queue: &mut MusicQueueState,
    original_order: &mut Vec<String>,
    tracks: Vec<MusicTrack>,
    source: &str,
    allow_explicit: bool,
    default_autoplay: bool,
    seed: u64,
    next_seq: &mut u64,
) -> Option<Vec<String>> {
    let playable: Vec<MusicTrack> = tracks
        .into_iter()
        .filter(|t| is_track_playable(t, allow_explicit))
        .take(MUSIC_QUEUE_MAX_ITEMS)
        .collect();
    if playable.is_empty() {
        return None;
    }
    let kept = take_upcoming_manual_entries(queue);
    let clean_source = sanitize_non_autoplay_source(source);
    let mut entries = make_entries(playable, &clean_source, next_seq);
    *original_order = entries.iter().map(|e| e.entry_id.clone()).collect();
    shuffle_slice_with_seed(&mut entries, seed);
    queue.items = entries;
    queue.current = Some(0);
    queue.position_ms = 0;
    queue.shuffle = true;
    queue.autoplay = default_autoplay;
    queue.revision = queue.revision.saturating_add(1);
    let kept_ids = splice_kept_manual_after_current(queue, original_order, kept);
    Some(kept_ids)
}

/// Filters playable tracks, snapshots their original unshuffled order, shuffles the entire list,
/// and starts at index 0 with `shuffle = true` so disabling shuffle later restores the original
/// order while keeping the currently playing track active.
#[allow(clippy::too_many_arguments)]
pub fn replace_queue_shuffled(
    queue: &mut MusicQueueState,
    original_order: &mut Vec<String>,
    tracks: Vec<MusicTrack>,
    source: &str,
    allow_explicit: bool,
    default_autoplay: bool,
    seed: u64,
    next_seq: &mut u64,
) -> bool {
    replace_queue_shuffled_preserving_manual(
        queue,
        original_order,
        tracks,
        source,
        allow_explicit,
        default_autoplay,
        seed,
        next_seq,
    )
    .is_some()
}

/// Deterministic Fisher-Yates shuffle over `items` seeded by `seed`.
pub fn shuffle_slice_with_seed<T>(items: &mut [T], mut seed: u64) {
    if items.len() <= 1 {
        return;
    }
    if seed == 0 {
        seed = 0x9E37_79B9_7F4A_7C15;
    }
    for i in (1..items.len()).rev() {
        // xorshift64*
        seed ^= seed >> 12;
        seed ^= seed << 25;
        seed ^= seed >> 27;
        let rnd = seed.wrapping_mul(0x2545_F491_4F6C_DD1D);
        let j = (rnd as usize) % (i + 1);
        items.swap(i, j);
    }
}

/// Index where the trailing contiguous autoplay section begins in `items` (after `min_idx`).
fn trailing_autoplay_start(items: &[MusicQueueEntry], min_idx: usize) -> usize {
    let mut split = items.len();
    while split > min_idx && is_autoplay_source(&items[split - 1].source) {
        split -= 1;
    }
    split
}

/// Reconciles `original_order` with the current `queue.items` before shuffling or restoring.
fn sync_original_order(queue: &MusicQueueState, original_order: &mut Vec<String>) {
    let present: HashSet<&str> = queue.items.iter().map(|e| e.entry_id.as_str()).collect();
    original_order.retain(|id| present.contains(id.as_str()));
    let tracked: HashSet<String> = original_order.iter().cloned().collect();
    for entry in &queue.items {
        if !tracked.contains(&entry.entry_id) {
            original_order.push(entry.entry_id.clone());
        }
    }
}

/// Enables or disables shuffle while keeping the currently playing track active.
///
/// - Enabling shuffle snapshots `original_order` (if not already shuffled), leaves history and
///   the current track in place, and shuffles upcoming tracks (keeping trailing autoplay tracks
///   after user tracks unless playback is already inside autoplay).
/// - Disabling shuffle restores the original unshuffled order and repositions `queue.current`
///   to the currently playing `entry_id`.
pub fn toggle_shuffle(
    queue: &mut MusicQueueState,
    original_order: &mut Vec<String>,
    enable: bool,
    seed: u64,
) {
    if enable {
        if !queue.shuffle || original_order.is_empty() {
            *original_order = queue.items.iter().map(|e| e.entry_id.clone()).collect();
        } else {
            sync_original_order(queue, original_order);
        }
        queue.shuffle = true;
        if let Some(cur) = queue.current.map(|c| c as usize) {
            let start = (cur + 1).min(queue.items.len());
            if start < queue.items.len() {
                let ap_start = trailing_autoplay_start(&queue.items, start);
                let shuffle_end = if ap_start > start {
                    ap_start
                } else {
                    queue.items.len()
                };
                if shuffle_end > start + 1 {
                    shuffle_slice_with_seed(&mut queue.items[start..shuffle_end], seed);
                }
            }
        } else if queue.items.len() > 1 {
            shuffle_slice_with_seed(&mut queue.items, seed);
        }
        queue.revision = queue.revision.saturating_add(1);
        return;
    }

    // Disabling shuffle: restore original order while preserving the current entry.
    let current_id = queue
        .current
        .and_then(|c| queue.items.get(c as usize))
        .map(|e| e.entry_id.clone());

    if !original_order.is_empty() && !queue.items.is_empty() {
        sync_original_order(queue, original_order);
        let mut by_id: HashMap<String, MusicQueueEntry> = queue
            .items
            .drain(..)
            .map(|e| (e.entry_id.clone(), e))
            .collect();
        let mut restored_user = Vec::with_capacity(by_id.len());
        let mut restored_autoplay = Vec::new();
        for id in original_order.iter() {
            if let Some(entry) = by_id.remove(id) {
                if is_autoplay_source(&entry.source) {
                    restored_autoplay.push(entry);
                } else {
                    restored_user.push(entry);
                }
            }
        }
        for (_, entry) in by_id {
            if is_autoplay_source(&entry.source) {
                restored_autoplay.push(entry);
            } else {
                restored_user.push(entry);
            }
        }
        restored_user.extend(restored_autoplay);
        queue.items = restored_user;
    }

    if let Some(cid) = current_id {
        queue.current = queue
            .items
            .iter()
            .position(|e| e.entry_id == cid)
            .map(|i| i as u32);
    }
    queue.shuffle = false;
    queue.revision = queue.revision.saturating_add(1);
}

/// Inserts `tracks` immediately after the current track (or at index 0 if idle).
pub fn insert_play_next(queue: &mut MusicQueueState, tracks: Vec<MusicTrack>, next_seq: &mut u64) {
    let mut ignored = Vec::new();
    let _ = insert_play_next_tracked(queue, &mut ignored, tracks, next_seq);
}

/// Inserts `tracks` immediately after the current track while keeping `original_order` in sync
/// and enforcing `MUSIC_QUEUE_MAX_ITEMS` without evicting `current`.
pub fn insert_play_next_tracked(
    queue: &mut MusicQueueState,
    original_order: &mut Vec<String>,
    tracks: Vec<MusicTrack>,
    next_seq: &mut u64,
) -> usize {
    if tracks.is_empty() {
        return 0;
    }
    let current_id = queue
        .current
        .and_then(|c| queue.items.get(c as usize))
        .map(|e| e.entry_id.clone());

    let max_insert = if queue.current.is_some() {
        MUSIC_QUEUE_MAX_ITEMS.saturating_sub(1)
    } else {
        MUSIC_QUEUE_MAX_ITEMS
    };
    let entries = make_entries(
        tracks.into_iter().take(max_insert).collect(),
        "play_next",
        next_seq,
    );
    let inserted_count = entries.len();
    let inserted_ids: Vec<String> = entries.iter().map(|e| e.entry_id.clone()).collect();

    let insert_at = queue
        .current
        .map(|c| (c as usize + 1).min(queue.items.len()))
        .unwrap_or(0);
    queue.items.splice(insert_at..insert_at, entries);

    // Trim overflow from the tail first (preferring autoplay/upcoming tail), then oldest history
    // before `current` if `current` itself sits near the 1000 cap.
    if queue.items.len() > MUSIC_QUEUE_MAX_ITEMS {
        let mut overflow = queue.items.len() - MUSIC_QUEUE_MAX_ITEMS;
        let protected_end = insert_at + inserted_count;
        if queue.items.len() > protected_end {
            let tail_removable = (queue.items.len() - protected_end).min(overflow);
            let new_len = queue.items.len() - tail_removable;
            queue.items.truncate(new_len);
            overflow -= tail_removable;
        }
        if overflow > 0 {
            if let Some(cur) = queue.current.map(|c| c as usize) {
                let head_removable = cur.min(overflow);
                if head_removable > 0 {
                    queue.items.drain(0..head_removable);
                    queue.current = Some((cur - head_removable) as u32);
                    overflow -= head_removable;
                }
            }
        }
        if overflow > 0 {
            queue.items.truncate(MUSIC_QUEUE_MAX_ITEMS);
        }
    }

    if queue.current.is_none() && !queue.items.is_empty() {
        queue.current = Some(0);
    }

    // Mirror into original_order right after current_id so unshuffle preserves Play Next order.
    if !original_order.is_empty() || !queue.items.is_empty() {
        let pos = current_id
            .as_deref()
            .and_then(|cid| original_order.iter().position(|id| id == cid))
            .map(|i| i + 1)
            .unwrap_or(0)
            .min(original_order.len());
        original_order.splice(pos..pos, inserted_ids);
        sync_original_order(queue, original_order);
    }

    queue.revision = queue.revision.saturating_add(1);
    inserted_count
}

/// Appends `tracks` to the end of the user's queue (before trailing autoplay tracks, respecting
/// the 1000-track cap).
pub fn append_play_last(queue: &mut MusicQueueState, tracks: Vec<MusicTrack>, next_seq: &mut u64) {
    let mut ignored = Vec::new();
    let _ = append_play_last_tracked(queue, &mut ignored, tracks, next_seq);
}

/// Appends `tracks` to the end of the user's queue (ahead of any trailing `"autoplay"` entries),
/// trimming trailing autoplay entries if needed to respect `MUSIC_QUEUE_MAX_ITEMS`.
pub fn append_play_last_tracked(
    queue: &mut MusicQueueState,
    original_order: &mut Vec<String>,
    tracks: Vec<MusicTrack>,
    next_seq: &mut u64,
) -> usize {
    if tracks.is_empty() {
        return 0;
    }
    let min_idx = queue
        .current
        .map(|c| (c as usize + 1).min(queue.items.len()))
        .unwrap_or(0);
    let ap_start = trailing_autoplay_start(&queue.items, min_idx);
    let autoplay_count = queue.items.len().saturating_sub(ap_start);

    // User Play Last may evict trailing autoplay entries to stay within 1000 items.
    let non_autoplay_len = queue.items.len().saturating_sub(autoplay_count);
    let available = MUSIC_QUEUE_MAX_ITEMS.saturating_sub(non_autoplay_len);
    if available == 0 {
        return 0;
    }

    let entries = make_entries(
        tracks.into_iter().take(available).collect(),
        "play_last",
        next_seq,
    );
    let added = entries.len();
    let added_ids: Vec<String> = entries.iter().map(|e| e.entry_id.clone()).collect();

    queue.items.splice(ap_start..ap_start, entries);
    if queue.items.len() > MUSIC_QUEUE_MAX_ITEMS {
        queue.items.truncate(MUSIC_QUEUE_MAX_ITEMS);
    }

    if queue.current.is_none() && !queue.items.is_empty() {
        queue.current = Some(0);
    }

    // Mirror into original_order before trailing autoplay ids.
    let orig_ap_start = original_order
        .iter()
        .position(|id| {
            queue
                .items
                .iter()
                .find(|e| &e.entry_id == id)
                .is_some_and(|e| is_autoplay_source(&e.source))
        })
        .unwrap_or(original_order.len());
    original_order.splice(orig_ap_start..orig_ap_start, added_ids);
    sync_original_order(queue, original_order);

    queue.revision = queue.revision.saturating_add(1);
    added
}

/// Adds the songs of a long list (`source`) that were still loading when it started playing.
/// They follow the list's own songs, ahead of songs the user added by hand at the end, and count
/// as part of the list. Adds nothing when the list is no longer in the queue.
pub fn append_to_list_tracked(
    queue: &mut MusicQueueState,
    original_order: &mut Vec<String>,
    tracks: Vec<MusicTrack>,
    source: &str,
    next_seq: &mut u64,
) -> usize {
    let Some(last) = queue.items.iter().rposition(|e| e.source == source) else {
        return 0;
    };
    let after_current = queue.current.map_or(0, |c| c as usize + 1);
    let at = (last + 1).max(after_current).min(queue.items.len());
    let kept = queue
        .items
        .iter()
        .filter(|e| !is_autoplay_source(&e.source))
        .count();
    let room = MUSIC_QUEUE_MAX_ITEMS.saturating_sub(kept);
    let entries = make_entries(tracks.into_iter().take(room).collect(), source, next_seq);
    if entries.is_empty() {
        return 0;
    }
    let added = entries.len();
    let added_ids: Vec<String> = entries.iter().map(|e| e.entry_id.clone()).collect();

    let orig_at = {
        let list: HashSet<&str> = queue
            .items
            .iter()
            .filter(|e| e.source == source)
            .map(|e| e.entry_id.as_str())
            .collect();
        original_order
            .iter()
            .rposition(|id| list.contains(id.as_str()))
            .map_or(original_order.len(), |i| i + 1)
    };
    original_order.splice(orig_at..orig_at, added_ids);
    queue.items.splice(at..at, entries);
    // Only autoplay songs can be over the limit, and they come last.
    queue.items.truncate(MUSIC_QUEUE_MAX_ITEMS);
    sync_original_order(queue, original_order);
    queue.revision = queue.revision.saturating_add(1);
    added
}

/// Appends radio autoplay tracks tagged with `autoplay` / `autoplay:*` source, filtering out
/// unavailable/restricted tracks and recently played duplicates, trimming oldest history if
/// necessary so endless autoplay never stalls at the 1000-item cap.
pub fn append_autoplay(
    queue: &mut MusicQueueState,
    original_order: &mut Vec<String>,
    tracks: Vec<MusicTrack>,
    source: &str,
    allow_explicit: bool,
    next_seq: &mut u64,
) -> usize {
    if tracks.is_empty() {
        return 0;
    }
    let recent_refs: HashSet<String> = queue
        .items
        .iter()
        .rev()
        .take(AUTOPLAY_DEDUP_WINDOW)
        .map(|e| e.track.track_ref.clone())
        .collect();

    let mut seen_batch = HashSet::new();
    let filtered: Vec<MusicTrack> = tracks
        .into_iter()
        .filter(|t| {
            is_track_playable(t, allow_explicit)
                && !recent_refs.contains(&t.track_ref)
                && seen_batch.insert(t.track_ref.clone())
        })
        .collect();
    if filtered.is_empty() {
        return 0;
    }

    // If the queue is full and we have deep history before `current`, drop oldest history entries
    // so endless autoplay can keep rolling without hitting a permanent wall at 1000 items.
    let needed = filtered.len().min(MUSIC_QUEUE_MAX_ITEMS);
    if queue.items.len() + needed > MUSIC_QUEUE_MAX_ITEMS {
        if let Some(cur) = queue.current.map(|c| c as usize) {
            let excess = (queue.items.len() + needed) - MUSIC_QUEUE_MAX_ITEMS;
            let trimmable_history = cur.saturating_sub(MIN_HISTORY_KEEP);
            let trim = excess.min(trimmable_history);
            if trim > 0 {
                queue.items.drain(0..trim);
                queue.current = Some((cur - trim) as u32);
            }
        }
    }

    let available = MUSIC_QUEUE_MAX_ITEMS.saturating_sub(queue.items.len());
    if available == 0 {
        return 0;
    }

    let ap_source = normalize_autoplay_source(source);
    let entries = make_entries(
        filtered.into_iter().take(available).collect(),
        &ap_source,
        next_seq,
    );
    let added = entries.len();
    for entry in &entries {
        original_order.push(entry.entry_id.clone());
    }
    queue.items.extend(entries);
    if queue.current.is_none() && !queue.items.is_empty() {
        queue.current = Some(0);
    }
    sync_original_order(queue, original_order);
    queue.revision = queue.revision.saturating_add(1);
    added
}

/// Jumps the active cursor to `entry_id`, returning `true` if found.
pub fn jump_to_entry(queue: &mut MusicQueueState, entry_id: &str) -> bool {
    let Some(idx) = queue.items.iter().position(|e| e.entry_id == entry_id) else {
        return false;
    };
    queue.current = Some(idx as u32);
    queue.position_ms = 0;
    queue.revision = queue.revision.saturating_add(1);
    true
}

/// Moves `entry_id` to `to_index`, keeping `queue.current` pointing at the same playing track.
pub fn move_entry(queue: &mut MusicQueueState, entry_id: &str, to_index: usize) -> bool {
    let mut ignored = Vec::new();
    move_entry_tracked(queue, &mut ignored, entry_id, to_index)
}

/// Moves `entry_id` to `to_index`, updating `original_order` when not shuffled.
pub fn move_entry_tracked(
    queue: &mut MusicQueueState,
    original_order: &mut Vec<String>,
    entry_id: &str,
    to_index: usize,
) -> bool {
    let Some(from_index) = queue.items.iter().position(|e| e.entry_id == entry_id) else {
        return false;
    };
    if queue.items.is_empty() {
        return false;
    }
    let target = to_index.min(queue.items.len() - 1);
    if from_index == target {
        return true;
    }
    let current_id = queue
        .current
        .and_then(|c| queue.items.get(c as usize))
        .map(|e| e.entry_id.clone());
    let entry = queue.items.remove(from_index);
    queue.items.insert(target, entry);
    if let Some(cid) = current_id {
        queue.current = queue
            .items
            .iter()
            .position(|e| e.entry_id == cid)
            .map(|i| i as u32);
    }
    if !queue.shuffle {
        *original_order = queue.items.iter().map(|e| e.entry_id.clone()).collect();
    }
    queue.revision = queue.revision.saturating_add(1);
    true
}

/// Removes `entry_id`. Returns `Some(true)` if the currently playing entry was removed.
pub fn remove_entry(queue: &mut MusicQueueState, entry_id: &str) -> Option<bool> {
    let mut ignored = Vec::new();
    remove_entry_tracked(queue, &mut ignored, entry_id)
}

/// Removes `entry_id` and removes it from `original_order`.
pub fn remove_entry_tracked(
    queue: &mut MusicQueueState,
    original_order: &mut Vec<String>,
    entry_id: &str,
) -> Option<bool> {
    let idx = queue.items.iter().position(|e| e.entry_id == entry_id)?;
    queue.items.remove(idx);
    original_order.retain(|id| id != entry_id);
    let mut removed_current = false;
    if let Some(cur) = queue.current.map(|c| c as usize) {
        if idx < cur {
            queue.current = Some((cur - 1) as u32);
        } else if idx == cur {
            removed_current = true;
            if queue.items.is_empty() {
                queue.current = None;
            } else {
                queue.current = Some(cur.min(queue.items.len() - 1) as u32);
            }
            queue.position_ms = 0;
        }
    }
    queue.revision = queue.revision.saturating_add(1);
    Some(removed_current)
}

/// Removes upcoming entries (strictly after `queue.current`) whose `entry_id` is in `entry_ids`.
/// Used by the `"Kept N queued songs"` toast `"Clear"` action without
/// disturbing the currently playing song or the newly started context.
pub fn remove_upcoming_entries_by_ids_tracked(
    queue: &mut MusicQueueState,
    original_order: &mut Vec<String>,
    entry_ids: &[String],
) -> usize {
    if entry_ids.is_empty() || queue.items.is_empty() {
        return 0;
    }
    let remove_set: HashSet<&str> = entry_ids.iter().map(String::as_str).collect();
    let keep_prefix = queue
        .current
        .map(|c| (c as usize + 1).min(queue.items.len()))
        .unwrap_or(0);
    let before = queue.items.len();
    let mut idx = 0usize;
    queue.items.retain(|e| {
        let keep = idx < keep_prefix || !remove_set.contains(e.entry_id.as_str());
        idx += 1;
        keep
    });
    let removed = before.saturating_sub(queue.items.len());
    if removed > 0 {
        sync_original_order(queue, original_order);
        queue.revision = queue.revision.saturating_add(1);
    }
    removed
}

/// Clears every entry after the currently playing track (or all entries if nothing is active).
pub fn clear_upcoming(queue: &mut MusicQueueState) {
    let mut ignored = Vec::new();
    clear_upcoming_tracked(queue, &mut ignored);
}

/// Clears upcoming entries and synchronizes `original_order`.
pub fn clear_upcoming_tracked(queue: &mut MusicQueueState, original_order: &mut Vec<String>) {
    match queue.current {
        Some(cur) => {
            let keep = (cur as usize + 1).min(queue.items.len());
            queue.items.truncate(keep);
        }
        None => {
            queue.items.clear();
        }
    }
    sync_original_order(queue, original_order);
    queue.revision = queue.revision.saturating_add(1);
}

/// Computes the next index on track end or Next press.
pub fn next_index(queue: &MusicQueueState, user_triggered: bool) -> Option<usize> {
    if queue.items.is_empty() {
        return None;
    }
    let cur = queue.current.unwrap_or(0) as usize;
    if !user_triggered && queue.repeat == MusicRepeatMode::One {
        return Some(cur.min(queue.items.len() - 1));
    }
    if cur + 1 < queue.items.len() {
        return Some(cur + 1);
    }
    if queue.repeat == MusicRepeatMode::All {
        return Some(0);
    }
    None
}

/// Computes the previous index (or `None` when the caller should restart from 0 ms).
pub fn prev_index(queue: &MusicQueueState, position_ms: u64) -> Option<usize> {
    if queue.items.is_empty() {
        return None;
    }
    if position_ms > 3_000 {
        return None;
    }
    let cur = queue.current.unwrap_or(0) as usize;
    if cur > 0 {
        return Some(cur - 1);
    }
    if queue.repeat == MusicRepeatMode::All {
        return Some(queue.items.len() - 1);
    }
    None
}

/// Outcome when the user presses Play on a queue that may have previously reached its end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayAfterEnd {
    /// Queue had not ended; resume current track at its current position.
    ResumeCurrent,
    /// Queue had ended and now has a next track (e.g., added via Play Next / Play Last or
    /// Repeat All); cursor has advanced to `usize` at `position_ms = 0`.
    AdvanceTo(usize),
    /// Queue had ended and still has no next track; restart the current track from `0 ms`.
    RestartCurrent,
}

/// Resolves Play pressed on a queue whose final track finished naturally.
///
/// If tracks were added via `play_next` or `play_last` after the last track finished, pressing
/// Play advances into the first newly added track instead of staying silent or replaying the
/// finished track.
pub fn resolve_play_after_end(queue: &mut MusicQueueState, queue_ended: bool) -> PlayAfterEnd {
    if !queue_ended {
        return PlayAfterEnd::ResumeCurrent;
    }
    if queue.items.is_empty() {
        return PlayAfterEnd::ResumeCurrent;
    }
    let Some(cur) = queue.current.map(|c| c as usize) else {
        queue.current = Some(0);
        queue.position_ms = 0;
        queue.revision = queue.revision.saturating_add(1);
        return PlayAfterEnd::AdvanceTo(0);
    };
    if cur + 1 < queue.items.len() {
        let next = cur + 1;
        queue.current = Some(next as u32);
        queue.position_ms = 0;
        queue.revision = queue.revision.saturating_add(1);
        return PlayAfterEnd::AdvanceTo(next);
    }
    if queue.repeat == MusicRepeatMode::All {
        queue.current = Some(0);
        queue.position_ms = 0;
        queue.revision = queue.revision.saturating_add(1);
        return PlayAfterEnd::AdvanceTo(0);
    }
    queue.position_ms = 0;
    PlayAfterEnd::RestartCurrent
}

/// True when transitioning from `finished_idx` to `next_idx` crosses an album boundary
/// (used by `MusicSleepTimer::EndOfAlbum`).
pub fn is_end_of_album_boundary(
    queue: &MusicQueueState,
    finished_idx: usize,
    next_idx: Option<usize>,
) -> bool {
    let Some(next) = next_idx else {
        return true;
    };
    let Some(cur_entry) = queue.items.get(finished_idx) else {
        return true;
    };
    let Some(next_entry) = queue.items.get(next) else {
        return true;
    };
    let Some(cur_album) = cur_entry.track.album.as_ref() else {
        return true;
    };
    let Some(next_album) = next_entry.track.album.as_ref() else {
        return true;
    };
    match (&cur_album.id, &next_album.id) {
        (Some(a), Some(b)) if !a.is_empty() && !b.is_empty() => a != b,
        _ => !cur_album
            .name
            .trim()
            .eq_ignore_ascii_case(next_album.name.trim()),
    }
}

/// Played history entries preceding `queue.current`.
pub fn history_slice(queue: &MusicQueueState) -> &[MusicQueueEntry] {
    match queue.current.map(|c| c as usize) {
        Some(cur) if cur <= queue.items.len() => &queue.items[..cur],
        _ => &[],
    }
}

/// Upcoming entries strictly after `queue.current`.
pub fn upcoming_slice(queue: &MusicQueueState) -> &[MusicQueueEntry] {
    match queue.current.map(|c| c as usize) {
        Some(cur) if cur + 1 < queue.items.len() => &queue.items[cur + 1..],
        _ => &[],
    }
}

/// Splits upcoming entries into `(user_up_next, trailing_autoplay)`.
pub fn split_upcoming_user_and_autoplay(
    queue: &MusicQueueState,
) -> (&[MusicQueueEntry], &[MusicQueueEntry]) {
    let up = upcoming_slice(queue);
    let split = trailing_autoplay_start(up, 0);
    (&up[..split], &up[split..])
}

/// True when the active cursor is on the very last item of the queue.
pub fn is_at_last_entry(queue: &MusicQueueState) -> bool {
    match queue.current.map(|c| c as usize) {
        Some(cur) if !queue.items.is_empty() => cur + 1 >= queue.items.len(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::MusicAlbumRef;

    fn track(id: &str) -> MusicTrack {
        MusicTrack {
            track_ref: format!("trk_{id}"),
            title: format!("Song {id}"),
            ..Default::default()
        }
    }

    fn unavailable_track(id: &str) -> MusicTrack {
        let mut t = track(id);
        t.state.unavailable = true;
        t
    }

    fn explicit_track(id: &str) -> MusicTrack {
        let mut t = track(id);
        t.explicit = true;
        t
    }

    fn album_track(id: &str, album_id: &str, album_name: &str) -> MusicTrack {
        let mut t = track(id);
        t.album = Some(MusicAlbumRef {
            id: Some(album_id.to_string()),
            name: album_name.to_string(),
        });
        t
    }

    #[test]
    fn defect1_play_now_maps_start_before_filtering_unavailable() {
        // [U0, A1, U2, A3, A4]: tapping index 3 (A3) must start on A3 (index 1 in filtered list).
        let tracks = vec![
            unavailable_track("u000"),
            track("a001"),
            unavailable_track("u002"),
            track("a003"),
            track("a004"),
        ];
        let (filtered, start) = filter_playable_with_start(tracks.clone(), 3, true).unwrap();
        let refs: Vec<&str> = filtered.iter().map(|t| t.track_ref.as_str()).collect();
        assert_eq!(refs, vec!["trk_a001", "trk_a003", "trk_a004"]);
        assert_eq!(start, 1);
        assert_eq!(filtered[start].track_ref, "trk_a003");

        // Tapping unavailable index 2 (U2) must start on the next available track (A3 -> index 1).
        let (filtered, start) = filter_playable_with_start(tracks.clone(), 2, true).unwrap();
        assert_eq!(filtered[start].track_ref, "trk_a003");

        // Tapping unavailable index 0 (U0) starts on A1 -> index 0.
        let (filtered, start) = filter_playable_with_start(tracks, 0, true).unwrap();
        assert_eq!(filtered[start].track_ref, "trk_a001");

        // Tapping an unavailable tail track with nothing playable after it wraps to first available.
        let tail_unavail = vec![track("a001"), track("a002"), unavailable_track("u003")];
        let (filtered, start) = filter_playable_with_start(tail_unavail, 2, true).unwrap();
        assert_eq!(start, 0);
        assert_eq!(filtered[start].track_ref, "trk_a001");

        // All unavailable returns None.
        let none_avail = vec![unavailable_track("u001"), unavailable_track("u002")];
        assert!(filter_playable_with_start(none_avail, 0, true).is_none());
    }

    #[test]
    fn play_now_respects_allow_explicit_and_keeps_start_above_cap() {
        let tracks = vec![
            explicit_track("e001"),
            track("c002"),
            explicit_track("e003"),
        ];
        let (filtered, start) = filter_playable_with_start(tracks.clone(), 0, false).unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(start, 0);
        assert_eq!(filtered[0].track_ref, "trk_c002");

        // With allow_explicit = true, explicit track at 0 plays.
        let (filtered, start) = filter_playable_with_start(tracks, 0, true).unwrap();
        assert_eq!(filtered.len(), 3);
        assert_eq!(filtered[start].track_ref, "trk_e001");

        // Over-cap list with start >= 1000 still starts on the tapped song.
        let big: Vec<MusicTrack> = (0..1200).map(|i| track(&format!("s{i:04}"))).collect();
        let (filtered, start) = filter_playable_with_start(big, 1050, true).unwrap();
        assert_eq!(filtered.len(), MUSIC_QUEUE_MAX_ITEMS);
        assert_eq!(filtered[start].track_ref, "trk_s1050");
    }

    #[test]
    fn duplicates_receive_distinct_entry_ids_and_can_be_addressed_independently() {
        let mut seq = 0u64;
        let mut q = MusicQueueState::default();
        let mut orig = Vec::new();
        assert!(replace_queue_playable(
            &mut q,
            &mut orig,
            vec![track("dup1"), track("mid2"), track("dup1")],
            0,
            "playlist:pl_1",
            true,
            true,
            &mut seq,
        ));
        assert_eq!(q.items.len(), 3);
        assert_ne!(q.items[0].entry_id, q.items[2].entry_id);
        let second_dup_id = q.items[2].entry_id.clone();
        assert!(jump_to_entry(&mut q, &second_dup_id));
        assert_eq!(q.current, Some(2));
        assert_eq!(
            remove_entry_tracked(&mut q, &mut orig, &second_dup_id),
            Some(true)
        );
        assert_eq!(q.items.len(), 2);
        assert_eq!(q.items[0].track.track_ref, "trk_dup1");
    }

    #[test]
    fn shuffle_keeps_current_song_and_unshuffle_restores_exact_original_order() {
        let mut seq = 0u64;
        let mut q = MusicQueueState::default();
        let mut orig = Vec::new();
        let tracks: Vec<MusicTrack> = (1..=12).map(|i| track(&format!("t{i:03}"))).collect();
        assert!(replace_queue_playable(
            &mut q,
            &mut orig,
            tracks,
            2, // currently playing t003
            "album:alb_1",
            true,
            true,
            &mut seq,
        ));
        let original_refs: Vec<String> =
            q.items.iter().map(|e| e.track.track_ref.clone()).collect();
        let cur_id = q.items[2].entry_id.clone();

        // Enable shuffle: indices 0..=2 (history + current) must stay untouched.
        toggle_shuffle(&mut q, &mut orig, true, 42);
        assert!(q.shuffle);
        assert_eq!(q.current, Some(2));
        assert_eq!(q.items[0].track.track_ref, "trk_t001");
        assert_eq!(q.items[1].track.track_ref, "trk_t002");
        assert_eq!(q.items[2].entry_id, cur_id);
        let shuffled_tail: Vec<String> = q.items[3..]
            .iter()
            .map(|e| e.track.track_ref.clone())
            .collect();
        assert_ne!(shuffled_tail, original_refs[3..]);

        // Advance to the next shuffled track, then turn shuffle OFF:
        // original order must return and cursor must follow the active track.
        q.current = Some(3);
        let playing_id = q.items[3].entry_id.clone();
        let playing_ref = q.items[3].track.track_ref.clone();
        toggle_shuffle(&mut q, &mut orig, false, 99);
        assert!(!q.shuffle);
        let restored_refs: Vec<String> =
            q.items.iter().map(|e| e.track.track_ref.clone()).collect();
        assert_eq!(restored_refs, original_refs);
        let restored_cur = q.current.unwrap() as usize;
        assert_eq!(q.items[restored_cur].entry_id, playing_id);
        assert_eq!(q.items[restored_cur].track.track_ref, playing_ref);
    }

    #[test]
    fn shuffle_play_can_be_unshuffled_back_to_source_order() {
        let mut seq = 0u64;
        let mut q = MusicQueueState::default();
        let mut orig = Vec::new();
        let tracks: Vec<MusicTrack> = (1..=10).map(|i| track(&format!("a{i:03}"))).collect();
        let expected: Vec<String> = tracks.iter().map(|t| t.track_ref.clone()).collect();

        assert!(replace_queue_shuffled(
            &mut q,
            &mut orig,
            tracks,
            "album:alb_2",
            true,
            false,
            1337,
            &mut seq,
        ));
        assert!(q.shuffle);
        assert!(!q.autoplay);
        assert_eq!(q.current, Some(0));
        let active_ref = q.items[0].track.track_ref.clone();

        toggle_shuffle(&mut q, &mut orig, false, 0);
        assert!(!q.shuffle);
        let restored: Vec<String> = q.items.iter().map(|e| e.track.track_ref.clone()).collect();
        assert_eq!(restored, expected);
        assert_eq!(
            q.items[q.current.unwrap() as usize].track.track_ref,
            active_ref
        );
    }

    #[test]
    fn play_next_and_play_last_preserve_order_autoplay_boundary_and_cap() {
        let mut seq = 0u64;
        let mut q = MusicQueueState::default();
        replace_queue(
            &mut q,
            vec![track("a001"), track("b002")],
            0,
            "album",
            &mut seq,
        );
        let mut orig: Vec<String> = q.items.iter().map(|e| e.entry_id.clone()).collect();
        assert_eq!(q.current, Some(0));
        insert_play_next_tracked(&mut q, &mut orig, vec![track("c003")], &mut seq);
        append_play_last_tracked(&mut q, &mut orig, vec![track("d004")], &mut seq);
        let refs: Vec<&str> = q.items.iter().map(|e| e.track.track_ref.as_str()).collect();
        assert_eq!(refs, vec!["trk_a001", "trk_c003", "trk_b002", "trk_d004"]);

        // Append autoplay tracks: Play Last must insert BEFORE trailing autoplay tracks.
        assert_eq!(
            append_autoplay(
                &mut q,
                &mut orig,
                vec![track("r001"), track("r002")],
                "radio",
                true,
                &mut seq
            ),
            2
        );
        assert!(is_autoplay_source(&q.items[4].source));
        assert!(is_autoplay_source(&q.items[5].source));
        append_play_last_tracked(&mut q, &mut orig, vec![track("e005")], &mut seq);
        let (user_up, ap_up) = split_upcoming_user_and_autoplay(&q);
        let user_refs: Vec<&str> = user_up.iter().map(|e| e.track.track_ref.as_str()).collect();
        let ap_refs: Vec<&str> = ap_up.iter().map(|e| e.track.track_ref.as_str()).collect();
        assert_eq!(
            user_refs,
            vec!["trk_c003", "trk_b002", "trk_d004", "trk_e005"]
        );
        assert_eq!(ap_refs, vec!["trk_r001", "trk_r002"]);

        // Cap at MUSIC_QUEUE_MAX_ITEMS.
        let flood: Vec<MusicTrack> = (0..1200).map(|i| track(&format!("f{i:04}"))).collect();
        append_play_last_tracked(&mut q, &mut orig, flood, &mut seq);
        assert_eq!(q.items.len(), MUSIC_QUEUE_MAX_ITEMS);
    }

    #[test]
    fn defect5_play_next_and_play_last_after_queue_ended_continue_on_next_play() {
        let mut seq = 0u64;
        let mut q = MusicQueueState::default();
        let mut orig = Vec::new();
        replace_queue_playable(
            &mut q,
            &mut orig,
            vec![track("a001"), track("b002")],
            1, // playing last song b002
            "album:alb_1",
            true,
            false,
            &mut seq,
        );
        q.repeat = MusicRepeatMode::Off;
        // b002 ends naturally -> queue_ended = true.
        assert_eq!(next_index(&q, false), None);

        // Without adding tracks, Play restarts current from 0.
        q.position_ms = 28_000;
        assert_eq!(
            resolve_play_after_end(&mut q, true),
            PlayAfterEnd::RestartCurrent
        );
        assert_eq!(q.position_ms, 0);

        // User calls Play Next on C, then Play Last on D while queue_ended is true.
        insert_play_next_tracked(&mut q, &mut orig, vec![track("c003")], &mut seq);
        append_play_last_tracked(&mut q, &mut orig, vec![track("d004")], &mut seq);
        assert_eq!(q.current, Some(1)); // still on finished b002 until Play is pressed

        // Pressing Play advances directly into C (index 2), NOT replaying B!
        assert_eq!(
            resolve_play_after_end(&mut q, true),
            PlayAfterEnd::AdvanceTo(2)
        );
        assert_eq!(q.current, Some(2));
        assert_eq!(q.items[2].track.track_ref, "trk_c003");
        assert_eq!(q.position_ms, 0);

        // If user added only via Play Last after ending on D (index 3):
        q.current = Some(3);
        append_play_last_tracked(&mut q, &mut orig, vec![track("e005")], &mut seq);
        assert_eq!(
            resolve_play_after_end(&mut q, true),
            PlayAfterEnd::AdvanceTo(4)
        );
        assert_eq!(q.items[4].track.track_ref, "trk_e005");
    }

    #[test]
    fn autoplay_dedups_recent_and_trims_old_history_at_cap() {
        let mut seq = 0u64;
        let mut q = MusicQueueState::default();
        let mut orig = Vec::new();
        let initial: Vec<MusicTrack> = (0..MUSIC_QUEUE_MAX_ITEMS)
            .map(|i| track(&format!("h{i:04}")))
            .collect();
        replace_queue_playable(
            &mut q,
            &mut orig,
            initial,
            999,
            "station:st_1",
            true,
            true,
            &mut seq,
        );
        assert_eq!(q.items.len(), MUSIC_QUEUE_MAX_ITEMS);
        assert_eq!(q.current, Some(999));

        // Duplicate of h0999 (recent) and unavailable track are skipped; fresh radio tracks trim
        // oldest history from the head so endless autoplay continues cleanly.
        let added = append_autoplay(
            &mut q,
            &mut orig,
            vec![
                track("h0999"),
                unavailable_track("u999"),
                track("radio01"),
                track("radio02"),
            ],
            "autoplay:radio",
            true,
            &mut seq,
        );
        assert_eq!(added, 2);
        assert_eq!(q.items.len(), MUSIC_QUEUE_MAX_ITEMS);
        assert_eq!(q.current, Some(997));
        assert_eq!(q.items[997].track.track_ref, "trk_h0999");
        assert_eq!(q.items[998].track.track_ref, "trk_radio01");
        assert_eq!(q.items[999].track.track_ref, "trk_radio02");
        assert_eq!(q.items[998].source, "autoplay:radio");
    }

    #[test]
    fn source_prefix_invariant_separates_user_and_autoplay_sources() {
        assert!(is_autoplay_source("autoplay"));
        assert!(is_autoplay_source("autoplay:radio"));
        assert!(!is_autoplay_source("album:alb_1"));
        assert!(!is_autoplay_source("play_next"));
        assert!(!is_autoplay_source(&sanitize_non_autoplay_source(
            "autoplay"
        )));
        assert!(!is_autoplay_source(&sanitize_non_autoplay_source(
            "autoplay:sneaky"
        )));
        assert_eq!(normalize_autoplay_source(""), "autoplay");
        assert_eq!(normalize_autoplay_source("radio"), "autoplay:radio");
        assert_eq!(normalize_autoplay_source("autoplay:mix"), "autoplay:mix");
    }

    #[test]
    fn move_remove_jump_and_clear_upcoming_keep_cursor_consistent() {
        let mut seq = 0u64;
        let mut q = MusicQueueState::default();
        replace_queue(
            &mut q,
            vec![track("t001"), track("t002"), track("t003"), track("t004")],
            1,
            "playlist",
            &mut seq,
        );
        let id_playing = q.items[1].entry_id.clone();
        let id_last = q.items[3].entry_id.clone();

        // Moving last track ahead of currently playing shifts current index from 1 to 2.
        assert!(move_entry(&mut q, &id_last, 0));
        assert_eq!(q.current, Some(2));
        assert_eq!(q.items[2].entry_id, id_playing);

        // Removing an earlier item shifts current back down.
        let removed_cur = remove_entry(&mut q, &id_last);
        assert_eq!(removed_cur, Some(false));
        assert_eq!(q.current, Some(1));

        // Jump to third item.
        let id_third = q.items[2].entry_id.clone();
        assert!(jump_to_entry(&mut q, &id_third));
        assert_eq!(q.current, Some(2));

        // Clear upcoming from index 0 keeps only index 0.
        q.current = Some(0);
        clear_upcoming(&mut q);
        assert_eq!(q.items.len(), 1);
        assert_eq!(q.current, Some(0));
    }

    #[test]
    fn repeat_modes_and_prev_threshold_behave_like_apple_music() {
        let mut seq = 0u64;
        let mut q = MusicQueueState::default();
        replace_queue(
            &mut q,
            vec![track("t001"), track("t002")],
            1,
            "album",
            &mut seq,
        );

        // Repeat Off at end stops.
        q.repeat = MusicRepeatMode::Off;
        assert_eq!(next_index(&q, false), None);

        // Repeat One replays current on track end, but user Next still advances/stops.
        q.repeat = MusicRepeatMode::One;
        assert_eq!(next_index(&q, false), Some(1));
        assert_eq!(next_index(&q, true), None);

        // Repeat All wraps around in both directions.
        q.repeat = MusicRepeatMode::All;
        assert_eq!(next_index(&q, false), Some(0));
        q.current = Some(0);
        assert_eq!(prev_index(&q, 1_500), Some(1));
        // Over 3 seconds restarts current track instead of skipping back.
        assert_eq!(prev_index(&q, 4_500), None);
    }

    #[test]
    fn end_of_album_boundary_and_max_entry_seq_work_accurately() {
        let mut seq = 41u64;
        let mut q = MusicQueueState::default();
        replace_queue(
            &mut q,
            vec![
                album_track("s1", "alb_1", "First Album"),
                album_track("s2", "alb_1", "First Album"),
                album_track("s3", "alb_2", "Second Album"),
            ],
            0,
            "album:alb_1",
            &mut seq,
        );
        assert_eq!(max_entry_seq(&q), 44);
        assert!(!is_end_of_album_boundary(&q, 0, Some(1)));
        assert!(is_end_of_album_boundary(&q, 1, Some(2)));
        assert!(is_end_of_album_boundary(&q, 2, None));
        assert_eq!(history_slice(&q).len(), 0);
        assert_eq!(upcoming_slice(&q).len(), 2);
        assert!(!is_at_last_entry(&q));
        q.current = Some(2);
        assert!(is_at_last_entry(&q));
        assert_eq!(history_slice(&q).len(), 2);
    }

    #[test]
    fn manual_queued_songs_survive_new_play_and_shuffle_with_clear_action() {
        let mut seq = 0u64;
        let mut q = MusicQueueState::default();
        let mut orig = Vec::new();

        // Start Album 1 [a1, a2, a3], add manual Play Next [m1] and Play Last [m2].
        assert!(replace_queue_playable_preserving_manual(
            &mut q,
            &mut orig,
            vec![track("a1"), track("a2"), track("a3")],
            0,
            "album:alb_1",
            true,
            false,
            &mut seq,
        )
        .unwrap()
        .is_empty());
        insert_play_next_tracked(&mut q, &mut orig, vec![track("m1")], &mut seq);
        append_play_last_tracked(&mut q, &mut orig, vec![track("m2")], &mut seq);
        // Queue is [a1(cur), m1(play_next), a2, a3, m2(play_last)].

        // Starting Album 2 [b1, b2, b3] at index 1 (b2) keeps [m1, m2] right after b2 in order!
        let kept_ids = replace_queue_playable_preserving_manual(
            &mut q,
            &mut orig,
            vec![track("b1"), track("b2"), track("b3")],
            1,
            "album:alb_2",
            true,
            false,
            &mut seq,
        )
        .expect("playable album 2");
        assert_eq!(kept_ids.len(), 2);
        assert_eq!(
            kept_queued_songs_toast(kept_ids.len()).as_deref(),
            Some("Kept 2 queued songs")
        );
        assert_eq!(
            kept_queued_songs_toast(1).as_deref(),
            Some("Kept 1 queued song")
        );
        assert_eq!(kept_queued_songs_toast(0), None);
        assert_eq!(q.current, Some(1));
        let refs: Vec<&str> = q.items.iter().map(|e| e.track.track_ref.as_str()).collect();
        assert_eq!(refs, vec!["trk_b1", "trk_b2", "trk_m1", "trk_m2", "trk_b3"]);

        // Starting Shuffle Play on Album 3 [c1, c2, c3] ALSO preserves [m1, m2] right after index 0!
        let kept_after_shuffle = replace_queue_shuffled_preserving_manual(
            &mut q,
            &mut orig,
            vec![track("c1"), track("c2"), track("c3")],
            "album:alb_3",
            true,
            false,
            77,
            &mut seq,
        )
        .expect("shuffled album 3");
        assert_eq!(kept_after_shuffle, kept_ids);
        assert_eq!(q.current, Some(0));
        assert_eq!(q.items[1].track.track_ref, "trk_m1");
        assert_eq!(q.items[2].track.track_ref, "trk_m2");

        // Toast "Clear" removes ONLY the kept manual entries, leaving the newly started context intact.
        let removed =
            remove_upcoming_entries_by_ids_tracked(&mut q, &mut orig, &kept_after_shuffle);
        assert_eq!(removed, 2);
        assert_eq!(q.items.len(), 3);
        assert!(!q.items.iter().any(|e| is_manual_queue_source(&e.source)));

        // Re-add a manual entry, then verify "Clear queue" (`clear_upcoming_tracked`) clears EVERYTHING.
        insert_play_next_tracked(&mut q, &mut orig, vec![track("m3")], &mut seq);
        assert_eq!(q.items.len(), 4);
        clear_upcoming_tracked(&mut q, &mut orig);
        assert_eq!(q.items.len(), 1);
    }

    #[test]
    fn manual_history_entries_are_not_resurrected_when_starting_new_music() {
        let mut seq = 0u64;
        let mut q = MusicQueueState::default();
        let mut orig = Vec::new();
        replace_queue_playable(
            &mut q,
            &mut orig,
            vec![track("a1"), track("a2")],
            0,
            "album:alb_1",
            true,
            false,
            &mut seq,
        );
        insert_play_next_tracked(&mut q, &mut orig, vec![track("m_old")], &mut seq);
        // User already finished m_old and is now on a2 (index 2).
        q.current = Some(2);
        let kept = replace_queue_playable_preserving_manual(
            &mut q,
            &mut orig,
            vec![track("b1")],
            0,
            "album:alb_2",
            true,
            false,
            &mut seq,
        )
        .unwrap();
        assert!(kept.is_empty());
        assert_eq!(q.items.len(), 1);
        assert_eq!(q.items[0].track.track_ref, "trk_b1");
    }

    #[test]
    fn late_pages_of_a_list_join_the_list_and_are_not_manual_songs() {
        let mut seq = 0u64;
        let mut q = MusicQueueState::default();
        let mut orig = Vec::new();
        let play = |q: &mut MusicQueueState,
                    orig: &mut Vec<String>,
                    seq: &mut u64,
                    refs: &[&str],
                    source: &str| {
            replace_queue_playable_preserving_manual(
                q,
                orig,
                refs.iter().map(|r| track(r)).collect(),
                0,
                source,
                true,
                false,
                seq,
            )
            .expect("playable list")
        };
        play(&mut q, &mut orig, &mut seq, &["a1", "a2"], "playlist:long");
        append_play_last_tracked(&mut q, &mut orig, vec![track("m1")], &mut seq);
        let added = append_to_list_tracked(
            &mut q,
            &mut orig,
            vec![track("a3"), track("a4")],
            "playlist:long",
            &mut seq,
        );
        assert_eq!(added, 2);
        let refs = |q: &MusicQueueState| -> Vec<String> {
            q.items.iter().map(|e| e.track.track_ref.clone()).collect()
        };
        assert_eq!(refs(&q), ["trk_a1", "trk_a2", "trk_a3", "trk_a4", "trk_m1"]);
        let order: Vec<&str> = q.items.iter().map(|e| e.entry_id.as_str()).collect();
        assert_eq!(orig, order);

        // Other music keeps only the song added by hand, not the late pages of the old list.
        let kept = play(&mut q, &mut orig, &mut seq, &["b1", "b2"], "album:next");
        assert_eq!(kept.len(), 1);
        assert_eq!(refs(&q), ["trk_b1", "trk_m1", "trk_b2"]);
        // Pages that arrive after the list was replaced are dropped.
        let late = vec![track("a5")];
        assert_eq!(
            append_to_list_tracked(&mut q, &mut orig, late, "playlist:long", &mut seq),
            0
        );
        assert_eq!(q.items.len(), 3);
    }
}
