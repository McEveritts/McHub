//! Device-local player preferences (`localStorage["mchub_player_prefs_v1"]`) and cached
//! automatic-quality bitrate measurement (`sessionStorage["mchub_player_auto_bitrate_v1"]`).

#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

#[cfg(target_arch = "wasm32")]
use std::cell::RefCell;

#[cfg(target_arch = "wasm32")]
use gloo_timers::callback::Timeout;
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
    if prefs.skip_back_secs == 0 {
        prefs.skip_back_secs = defaults.skip_back_secs;
    } else {
        prefs.skip_back_secs = prefs.skip_back_secs.min(300);
    }
    if prefs.skip_forward_secs == 0 {
        prefs.skip_forward_secs = defaults.skip_forward_secs;
    } else {
        prefs.skip_forward_secs = prefs.skip_forward_secs.min(300);
    }
    prefs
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
fn write_prefs_now(prefs: &PlayerLocalPrefs) {
    let Some(json) = serialize_prefs(prefs) else {
        return;
    };
    if let Some(storage) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
        let _ = storage.set_item(PREFS_STORAGE_KEY, &json);
    }
}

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

/// Cancel any queued debounce timer and persist pending preferences immediately.
#[cfg(target_arch = "wasm32")]
pub(crate) fn flush_pending_prefs() {
    SAVE_TIMER.with(|slot| *slot.borrow_mut() = None);
    if let Some(pending) = PENDING_PREFS.with(|slot| slot.borrow_mut().take()) {
        write_prefs_now(&pending);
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
    use crate::player::controller::{AspectMode, QualityPreference, SegmentAction};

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
