//! Shared DTOs and window-normalization helpers for Live TV Electronic Program Guide (EPG).

use serde::{Deserialize, Serialize};

pub const EPG_DEFAULT_HOURS: u32 = 6;
pub const EPG_MIN_HOURS: u32 = 1;
pub const EPG_MAX_HOURS: u32 = 24;
pub const EPG_ALLOWED_BUCKETS: [u32; 3] = [6, 12, 24];

/// Validates `raw` (`1..=24`) and normalizes it onto the supported EPG window buckets (`6`, `12`, `24`).
/// Returns `None` when `raw` is outside `1..=24`.
pub fn normalize_epg_hours(raw: u32) -> Option<u32> {
    if !(EPG_MIN_HOURS..=EPG_MAX_HOURS).contains(&raw) {
        return None;
    }
    if raw <= 6 {
        Some(6)
    } else if raw <= 12 {
        Some(12)
    } else {
        Some(24)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct EpgProgram {
    pub id: String,
    pub channel_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overview: Option<String>,
    pub start_at: String,
    pub end_at: String,
    #[serde(default)]
    pub is_live: bool,
    #[serde(default)]
    pub is_new: bool,
    #[serde(default)]
    pub is_movie: bool,
    #[serde(default)]
    pub is_sports: bool,
    #[serde(default)]
    pub is_news: bool,
    #[serde(default)]
    pub is_kids: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub official_rating: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct EpgChannel {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_url: Option<String>,
    #[serde(default)]
    pub programs: Vec<EpgProgram>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct EpgGuideResponse {
    pub window_start: String,
    pub window_end: String,
    pub generated_at: String,
    pub hours: u32,
    pub demo_mode: bool,
    #[serde(default)]
    pub channels: Vec<EpgChannel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jellyfin_error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_epg_hours_clamps_to_allowed_buckets_and_rejects_out_of_range() {
        assert_eq!(normalize_epg_hours(0), None);
        assert_eq!(normalize_epg_hours(25), None);
        assert_eq!(normalize_epg_hours(100), None);

        assert_eq!(normalize_epg_hours(1), Some(6));
        assert_eq!(normalize_epg_hours(6), Some(6));
        assert_eq!(normalize_epg_hours(7), Some(12));
        assert_eq!(normalize_epg_hours(12), Some(12));
        assert_eq!(normalize_epg_hours(13), Some(24));
        assert_eq!(normalize_epg_hours(24), Some(24));
    }
}
