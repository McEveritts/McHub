//! Local player preference cache (`localStorage["mchub_player_prefs_v1"]`), cross-device portable
//! preference synchronization (`SyncedPlayerPrefs`), and cached automatic-quality bitrate
//! measurement (`sessionStorage["mchub_player_auto_bitrate_v1"]`).

#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

#[cfg(target_arch = "wasm32")]
use std::cell::RefCell;

#[cfg(target_arch = "wasm32")]
use gloo_timers::callback::Timeout;
#[cfg(target_arch = "wasm32")]
use leptos::prelude::*;
use mchub_models::{
    SyncedPlayerPrefs, DEFAULT_PLAYER_SKIP_BACK_SECS, DEFAULT_PLAYER_SKIP_FORWARD_SECS,
    MAX_PLAYER_SKIP_SECS, MIN_PLAYER_SKIP_SECS,
};
use serde::{Deserialize, Serialize};

use super::controller::PlayerLocalPrefs;

pub const PREFS_STORAGE_KEY: &str = "mchub_player_prefs_v1";
pub const AUTO_BITRATE_STORAGE_KEY: &str = "mchub_player_auto_bitrate_v1";
pub const AUTO_BITRATE_TTL_MS: f64 = 30.0 * 60.0 * 1000.0;
pub const MIN_AUTO_BITRATE_BPS: u64 = 420_000;
pub const MAX_AUTO_BITRATE_BPS: u64 = 120_000_000;
pub const AUTO_BITRATE_SAFETY_FACTOR: f64 = 0.8;
#[cfg(target_arch = "wasm32")]
const SAVE_DEBOUNCE_MS: u32 = 300;

#[cfg(target_arch = "wasm32")]
thread_local! {
    static SAVE_TIMER: RefCell<Option<Timeout>> = const { RefCell::new(None) };
    static PENDING_PREFS: RefCell<Option<PlayerLocalPrefs>> = const { RefCell::new(None) };
    static SYNC_TIMER: RefCell<Option<Timeout>> = const { RefCell::new(None) };
    static PENDING_SYNC_PREFS: RefCell<Option<(crate::AppContext, SyncedPlayerPrefs)>> =
        const { RefCell::new(None) };
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct CachedAutoBitrate {
    bps: u64,
    measured_at_ms: f64,
}

/// Sanitize bounds after deserializing or mutating preferences.
pub(crate) fn sanitize_prefs(mut prefs: PlayerLocalPrefs) -> PlayerLocalPrefs {
    let defaults = PlayerLocalPrefs::default();
    prefs.volume = if prefs.volume.is_finite() {
        prefs.volume.clamp(0.0, 1.0)
    } else {
        defaults.volume
    };
    if prefs.skip_back_secs < MIN_PLAYER_SKIP_SECS {
        prefs.skip_back_secs = DEFAULT_PLAYER_SKIP_BACK_SECS;
    } else {
        prefs.skip_back_secs = prefs.skip_back_secs.min(MAX_PLAYER_SKIP_SECS);
    }
    if prefs.skip_forward_secs < MIN_PLAYER_SKIP_SECS {
        prefs.skip_forward_secs = DEFAULT_PLAYER_SKIP_FORWARD_SECS;
    } else {
        prefs.skip_forward_secs = prefs.skip_forward_secs.min(MAX_PLAYER_SKIP_SECS);
    }
    prefs
}

/// Extract only portable, non-hardware player preferences for cross-device sync.
/// Strictly excludes device-local settings (`volume`, `muted`, `quality`, `aspect`).
pub(crate) fn extract_synced_prefs(local: &PlayerLocalPrefs) -> SyncedPlayerPrefs {
    SyncedPlayerPrefs {
        skip_back_secs: local.skip_back_secs,
        skip_forward_secs: local.skip_forward_secs,
        segment_actions: local.segment_actions,
        subtitle_appearance: local.subtitle_appearance,
        autoplay_next: local.autoplay_next,
    }
    .sanitized()
}

/// Merge remotely synced portable preferences into a device's local preferences while
/// strictly preserving device-local settings (`volume`, `muted`, `quality`, `aspect`).
pub(crate) fn merge_synced_prefs(
    local: &PlayerLocalPrefs,
    synced: &SyncedPlayerPrefs,
) -> PlayerLocalPrefs {
    let clean = synced.sanitized();
    sanitize_prefs(PlayerLocalPrefs {
        volume: local.volume,
        muted: local.muted,
        quality: local.quality,
        aspect: local.aspect,
        skip_back_secs: clean.skip_back_secs,
        skip_forward_secs: clean.skip_forward_secs,
        segment_actions: clean.segment_actions,
        subtitle_appearance: clean.subtitle_appearance,
        autoplay_next: clean.autoplay_next,
    })
}

/// True when any portable (cross-device synced) field changed between `prev` and `next`.
/// Device-local edits (volume, mute, bitrate cap, aspect mode) return `false`.
pub(crate) fn portable_prefs_changed(prev: &PlayerLocalPrefs, next: &PlayerLocalPrefs) -> bool {
    extract_synced_prefs(prev) != extract_synced_prefs(next)
}

/// Deserialize stored JSON into [`PlayerLocalPrefs`], returning defaults on absence or error.
pub(crate) fn parse_prefs(raw: Option<&str>) -> PlayerLocalPrefs {
    let Some(raw) = raw else {
        return PlayerLocalPrefs::default();
    };
    serde_json::from_str::<PlayerLocalPrefs>(raw)
        .map(sanitize_prefs)
        .unwrap_or_default()
}

pub(crate) fn serialize_prefs(prefs: &PlayerLocalPrefs) -> Option<String> {
    serde_json::to_string(&sanitize_prefs(prefs.clone())).ok()
}

/// Scale raw measured throughput (bits/s) by 0.8 and clamp to 420 kbps–120 Mbps (§7.7).
pub(crate) fn compute_auto_bitrate_bps(measured_bytes: u64, elapsed_ms: f64) -> Option<u64> {
    if measured_bytes == 0 || !elapsed_ms.is_finite() || elapsed_ms <= 0.0 {
        return None;
    }
    let bits_per_sec = (measured_bytes as f64 * 8.0) / (elapsed_ms / 1000.0);
    if !bits_per_sec.is_finite() || bits_per_sec <= 0.0 {
        return None;
    }
    let scaled = (bits_per_sec * AUTO_BITRATE_SAFETY_FACTOR).round();
    let clamped = scaled.clamp(MIN_AUTO_BITRATE_BPS as f64, MAX_AUTO_BITRATE_BPS as f64);
    Some(clamped as u64)
}

pub(crate) fn is_auto_bitrate_fresh(measured_at_ms: f64, now_ms: f64) -> bool {
    if !measured_at_ms.is_finite() || !now_ms.is_finite() {
        return false;
    }
    let age = now_ms - measured_at_ms;
    (0.0..AUTO_BITRATE_TTL_MS).contains(&age)
}

pub(crate) fn parse_cached_auto_bitrate_entry(
    raw: Option<&str>,
    now_ms: f64,
) -> Option<(u64, f64)> {
    let entry = serde_json::from_str::<CachedAutoBitrate>(raw?).ok()?;
    if !is_auto_bitrate_fresh(entry.measured_at_ms, now_ms) {
        return None;
    }
    Some((
        entry.bps.clamp(MIN_AUTO_BITRATE_BPS, MAX_AUTO_BITRATE_BPS),
        entry.measured_at_ms,
    ))
}

#[cfg(test)]
pub(crate) fn parse_cached_auto_bitrate(raw: Option<&str>, now_ms: f64) -> Option<u64> {
    parse_cached_auto_bitrate_entry(raw, now_ms).map(|(bps, _)| bps)
}

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub(crate) fn format_cached_auto_bitrate(bps: u64, now_ms: f64) -> Option<String> {
    serde_json::to_string(&CachedAutoBitrate {
        bps: bps.clamp(MIN_AUTO_BITRATE_BPS, MAX_AUTO_BITRATE_BPS),
        measured_at_ms: now_ms,
    })
    .ok()
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn load_prefs() -> PlayerLocalPrefs {
    let raw = web_sys::window()
        .and_then(|w| w.local_storage().ok().flatten())
        .and_then(|s| s.get_item(PREFS_STORAGE_KEY).ok().flatten());
    parse_prefs(raw.as_deref())
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn load_prefs() -> PlayerLocalPrefs {
    PlayerLocalPrefs::default()
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn write_prefs_now(prefs: &PlayerLocalPrefs) {
    let Some(json) = serialize_prefs(prefs) else {
        return;
    };
    if let Some(storage) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
        let _ = storage.set_item(PREFS_STORAGE_KEY, &json);
    }
}

/// Merge remotely synced portable preferences into `localStorage["mchub_player_prefs_v1"]`
/// without discarding unsaved local hardware edits or triggering a remote echo.
#[cfg(target_arch = "wasm32")]
pub(crate) fn apply_synced_prefs_to_storage(synced: &SyncedPlayerPrefs) {
    let base = PENDING_PREFS
        .with(|slot| slot.borrow().clone())
        .unwrap_or_else(load_prefs);
    let merged = merge_synced_prefs(&base, synced);
    if merged == base {
        return;
    }
    PENDING_PREFS.with(|slot| {
        if slot.borrow().is_some() {
            *slot.borrow_mut() = Some(merged.clone());
        }
    });
    write_prefs_now(&merged);
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn apply_synced_prefs_to_storage(_synced: &SyncedPlayerPrefs) {}

#[cfg(target_arch = "wasm32")]
fn push_synced_player_prefs_now(ctx: crate::AppContext, synced: SyncedPlayerPrefs) {
    if ctx.session.try_get_untracked().flatten().is_none() {
        return;
    }
    let sanitized = synced.sanitized();
    let already_synced = ctx
        .workspace_state
        .try_with_untracked(|ws| ws.player_prefs == Some(sanitized))
        .unwrap_or(false);
    if already_synced && !ctx.has_pending_player_prefs() {
        return;
    }
    let _ = ctx.workspace_state.try_update(|ws| {
        ws.player_prefs = Some(sanitized);
    });
    let mut patch = ctx.new_workspace_patch();
    patch.player_prefs = Some(sanitized);
    ctx.push_workspace_patch(patch);
}

/// Debounce cross-device workspace sync of portable player preferences by 300 ms.
#[cfg(target_arch = "wasm32")]
pub(crate) fn schedule_sync_player_prefs(ctx: crate::AppContext, synced: SyncedPlayerPrefs) {
    if ctx.session.try_get_untracked().flatten().is_none() {
        return;
    }
    let sanitized = synced.sanitized();
    PENDING_SYNC_PREFS.with(|slot| *slot.borrow_mut() = Some((ctx, sanitized)));
    let timer = Timeout::new(SAVE_DEBOUNCE_MS, || {
        if let Some((pending_ctx, pending_synced)) =
            PENDING_SYNC_PREFS.with(|slot| slot.borrow_mut().take())
        {
            push_synced_player_prefs_now(pending_ctx, pending_synced);
        }
        SYNC_TIMER.with(|slot| *slot.borrow_mut() = None);
    });
    SYNC_TIMER.with(|slot| *slot.borrow_mut() = Some(timer));
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn has_pending_remote_sync() -> bool {
    PENDING_SYNC_PREFS.with(|slot| slot.borrow().is_some())
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn has_pending_remote_sync() -> bool {
    false
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn clear_pending_remote_sync() {
    SYNC_TIMER.with(|slot| *slot.borrow_mut() = None);
    PENDING_SYNC_PREFS.with(|slot| *slot.borrow_mut() = None);
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn clear_pending_remote_sync() {}

/// Debounce writes to `localStorage["mchub_player_prefs_v1"]` by 300 ms (§7.9).
#[cfg(target_arch = "wasm32")]
pub(crate) fn schedule_save_prefs(prefs: PlayerLocalPrefs) {
    let sanitized = sanitize_prefs(prefs);
    PENDING_PREFS.with(|slot| *slot.borrow_mut() = Some(sanitized));
    let timer = Timeout::new(SAVE_DEBOUNCE_MS, || {
        if let Some(pending) = PENDING_PREFS.with(|slot| slot.borrow_mut().take()) {
            write_prefs_now(&pending);
        }
        SAVE_TIMER.with(|slot| *slot.borrow_mut() = None);
    });
    SAVE_TIMER.with(|slot| *slot.borrow_mut() = Some(timer));
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(dead_code)]
pub(crate) fn schedule_save_prefs(_prefs: PlayerLocalPrefs) {}

/// Cancel any queued debounce timers and persist/sync pending preferences immediately.
#[cfg(target_arch = "wasm32")]
pub(crate) fn flush_pending_prefs() {
    SAVE_TIMER.with(|slot| *slot.borrow_mut() = None);
    if let Some(pending) = PENDING_PREFS.with(|slot| slot.borrow_mut().take()) {
        write_prefs_now(&pending);
    }
    SYNC_TIMER.with(|slot| *slot.borrow_mut() = None);
    if let Some((ctx, synced)) = PENDING_SYNC_PREFS.with(|slot| slot.borrow_mut().take()) {
        push_synced_player_prefs_now(ctx, synced);
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn load_cached_auto_bitrate_entry(now_ms: f64) -> Option<(u64, f64)> {
    let raw = web_sys::window()
        .and_then(|w| w.session_storage().ok().flatten())
        .and_then(|s| s.get_item(AUTO_BITRATE_STORAGE_KEY).ok().flatten());
    parse_cached_auto_bitrate_entry(raw.as_deref(), now_ms)
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn save_cached_auto_bitrate_at(bps: u64, now_ms: f64) {
    let Some(json) = format_cached_auto_bitrate(bps, now_ms) else {
        return;
    };
    if let Some(storage) = web_sys::window().and_then(|w| w.session_storage().ok().flatten()) {
        let _ = storage.set_item(AUTO_BITRATE_STORAGE_KEY, &json);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player::controller::{
        AspectMode, QualityPreference, SegmentAction, SubtitleBackground, SubtitleColor,
        SubtitleEdge, SubtitleFont, SubtitlePosition, SubtitleSize,
    };

    #[test]
    fn prefs_defaults_on_missing_or_corrupt_json() {
        assert_eq!(parse_prefs(None), PlayerLocalPrefs::default());
        assert_eq!(parse_prefs(Some("")), PlayerLocalPrefs::default());
        assert_eq!(parse_prefs(Some("{not-json")), PlayerLocalPrefs::default());
    }

    #[test]
    fn prefs_round_trip_and_sanitize_bounds() {
        let mut prefs = PlayerLocalPrefs {
            volume: 0.65,
            muted: true,
            skip_back_secs: 15,
            skip_forward_secs: 45,
            quality: QualityPreference::MaxBitrate(8_000_000),
            aspect: AspectMode::Cover,
            autoplay_next: Some(false),
            ..PlayerLocalPrefs::default()
        };
        prefs.segment_actions.intro = SegmentAction::Skip;
        let json = serialize_prefs(&prefs).unwrap();
        assert_eq!(parse_prefs(Some(&json)), prefs);

        let clamped = parse_prefs(Some(
            r#"{"volume":2.5,"skip_back_secs":0,"skip_forward_secs":9999}"#,
        ));
        assert!((clamped.volume - 1.0).abs() < f64::EPSILON);
        assert_eq!(clamped.skip_back_secs, 10);
        assert_eq!(clamped.skip_forward_secs, 300);
    }

    #[test]
    fn portable_vs_device_local_separation_and_merge() {
        let local = PlayerLocalPrefs {
            volume: 0.35,
            muted: true,
            quality: QualityPreference::MaxBitrate(4_000_000),
            aspect: AspectMode::Cover,
            skip_back_secs: 10,
            skip_forward_secs: 30,
            autoplay_next: None,
            ..PlayerLocalPrefs::default()
        };

        // Hardware/device-local changes must NOT register as portable changes.
        let device_only = PlayerLocalPrefs {
            volume: 0.9,
            muted: false,
            quality: QualityPreference::MaxBitrate(20_000_000),
            aspect: AspectMode::Fill,
            ..local.clone()
        };
        assert!(!portable_prefs_changed(&local, &device_only));

        // Portable changes DO register and extract cleanly.
        let mut portable_edit = local.clone();
        portable_edit.skip_back_secs = 5;
        portable_edit.skip_forward_secs = 60;
        portable_edit.autoplay_next = Some(true);
        portable_edit.segment_actions.intro = SegmentAction::Skip;
        portable_edit.segment_actions.outro = SegmentAction::Ignore;
        portable_edit.subtitle_appearance.size = SubtitleSize::ExtraLarge;
        portable_edit.subtitle_appearance.color = SubtitleColor::Yellow;
        portable_edit.subtitle_appearance.background = SubtitleBackground::Opaque;
        portable_edit.subtitle_appearance.edge = SubtitleEdge::Outline;
        portable_edit.subtitle_appearance.position = SubtitlePosition::Raised;
        portable_edit.subtitle_appearance.font = SubtitleFont::Serif;
        assert!(portable_prefs_changed(&local, &portable_edit));

        let synced = extract_synced_prefs(&portable_edit);
        assert_eq!(synced.skip_back_secs, 5);
        assert_eq!(synced.skip_forward_secs, 60);
        assert_eq!(synced.autoplay_next, Some(true));
        assert_eq!(synced.segment_actions.intro, SegmentAction::Skip);
        assert_eq!(synced.segment_actions.outro, SegmentAction::Ignore);
        assert_eq!(synced.subtitle_appearance.size, SubtitleSize::ExtraLarge);
        assert_eq!(synced.subtitle_appearance.color, SubtitleColor::Yellow);

        // Merging synced prefs into another device preserves that device's hardware settings.
        let other_device = PlayerLocalPrefs {
            volume: 0.2,
            muted: false,
            quality: QualityPreference::MaxBitrate(1_500_000),
            aspect: AspectMode::Fill,
            ..PlayerLocalPrefs::default()
        };
        let merged = merge_synced_prefs(&other_device, &synced);
        assert!((merged.volume - 0.2).abs() < f64::EPSILON);
        assert!(!merged.muted);
        assert_eq!(merged.quality, QualityPreference::MaxBitrate(1_500_000));
        assert_eq!(merged.aspect, AspectMode::Fill);
        assert_eq!(merged.skip_back_secs, 5);
        assert_eq!(merged.skip_forward_secs, 60);
        assert_eq!(merged.autoplay_next, Some(true));
        assert_eq!(merged.segment_actions, synced.segment_actions);
        assert_eq!(merged.subtitle_appearance, synced.subtitle_appearance);

        // Out-of-range synced values clamp during merge.
        let extreme = SyncedPlayerPrefs {
            skip_back_secs: 0,
            skip_forward_secs: 9999,
            ..SyncedPlayerPrefs::default()
        };
        let clamped_merge = merge_synced_prefs(&other_device, &extreme);
        assert_eq!(clamped_merge.skip_back_secs, DEFAULT_PLAYER_SKIP_BACK_SECS);
        assert_eq!(clamped_merge.skip_forward_secs, MAX_PLAYER_SKIP_SECS);
    }

    #[test]
    fn auto_bitrate_scaling_clamping_and_ttl() {
        // 1 MiB in 1 s = 8,388,608 bps * 0.8 = 6,710,886
        assert_eq!(compute_auto_bitrate_bps(1_048_576, 1000.0), Some(6_710_886));
        assert_eq!(
            compute_auto_bitrate_bps(10_000, 1000.0),
            Some(MIN_AUTO_BITRATE_BPS)
        );
        assert_eq!(
            compute_auto_bitrate_bps(100_000_000, 100.0),
            Some(MAX_AUTO_BITRATE_BPS)
        );
        assert_eq!(compute_auto_bitrate_bps(0, 1000.0), None);
        assert_eq!(compute_auto_bitrate_bps(1024, 0.0), None);

        let cached = format_cached_auto_bitrate(15_000_000, 1_000.0).unwrap();
        assert_eq!(
            parse_cached_auto_bitrate(Some(&cached), 1_000.0 + 60_000.0),
            Some(15_000_000)
        );
        assert_eq!(
            parse_cached_auto_bitrate(Some(&cached), 1_000.0 + AUTO_BITRATE_TTL_MS),
            None
        );
        assert_eq!(parse_cached_auto_bitrate(Some(&cached), 500.0), None);
    }
}
