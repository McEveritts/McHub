//! Shared DTOs for Live TV Electronic Program Guide (EPG) timetable.

use serde::{Deserialize, Serialize};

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
