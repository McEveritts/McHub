//! Server-side clutter / content filter engine applied to feeds, search, channel and related
//! video lists before they reach the client.

use super::TubeWatchedMark;
use crate::error::ApiError;
use mchub_models::{
    TubeChannelSummary, TubeFilterPrefs, TubeRemotePlaylistSummary, TubeSearchItem, TubeVideoKind,
    TubeVideoSummary, TubeWatchedMode, TUBE_MAX_BLOCKED_CHANNELS, TUBE_MAX_KEYWORD_FILTERS,
    TUBE_MAX_REGEX_CHARS, TUBE_MAX_REGEX_FILTERS,
};
use regex::{Regex, RegexBuilder};
use std::collections::{HashMap, HashSet};

/// Compiled-program and lazy-DFA size limit for user-supplied filter regexes.
pub const FILTER_REGEX_SIZE_LIMIT: usize = 256 * 1024;
const MAX_KEYWORD_CHARS: usize = 100;
const MAX_BLOCKED_ENTRY_CHARS: usize = 100;

/// Compiles one user regex with the shared resource limits (case-insensitive).
pub fn compile_user_regex(pattern: &str) -> Result<Regex, regex::Error> {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .size_limit(FILTER_REGEX_SIZE_LIMIT)
        .dfa_size_limit(FILTER_REGEX_SIZE_LIMIT)
        .build()
}

#[derive(Clone, Debug, Default)]
pub struct CompiledTubeFilters {
    hide_shorts: bool,
    hide_live: bool,
    hide_upcoming: bool,
    hide_members_only: bool,
    hide_watched: bool,
    min_secs: Option<u64>,
    max_secs: Option<u64>,
    blocked_channel_ids: HashSet<String>,
    blocked_names: HashSet<String>,
    keywords: Vec<String>,
    regexes: Vec<Regex>,
}

impl CompiledTubeFilters {
    /// Validates list caps / regex syntax and compiles the filter set.
    pub fn compile(prefs: &TubeFilterPrefs) -> Result<Self, ApiError> {
        if prefs.blocked_channels.len() > TUBE_MAX_BLOCKED_CHANNELS {
            return Err(ApiError::BadRequest(format!(
                "At most {TUBE_MAX_BLOCKED_CHANNELS} blocked channels are allowed"
            )));
        }
        if prefs.keywords.len() > TUBE_MAX_KEYWORD_FILTERS {
            return Err(ApiError::BadRequest(format!(
                "At most {TUBE_MAX_KEYWORD_FILTERS} keyword filters are allowed"
            )));
        }
        if prefs.regex.len() > TUBE_MAX_REGEX_FILTERS {
            return Err(ApiError::BadRequest(format!(
                "At most {TUBE_MAX_REGEX_FILTERS} regex filters are allowed"
            )));
        }
        if let (Some(min), Some(max)) = (prefs.min_secs, prefs.max_secs) {
            if min > max {
                return Err(ApiError::BadRequest(
                    "Minimum duration filter exceeds the maximum".into(),
                ));
            }
        }

        let mut blocked_channel_ids = HashSet::new();
        let mut blocked_names = HashSet::new();
        for raw in &prefs.blocked_channels {
            let entry = raw.trim();
            if entry.is_empty() {
                continue;
            }
            if entry.chars().count() > MAX_BLOCKED_ENTRY_CHARS {
                return Err(ApiError::BadRequest(
                    "Blocked channel entries must be at most 100 characters".into(),
                ));
            }
            if mchub_models::is_valid_yt_channel_id(entry) {
                blocked_channel_ids.insert(entry.to_string());
            } else {
                blocked_names.insert(entry.trim_start_matches('@').to_lowercase());
            }
        }

        let mut keywords = Vec::new();
        for raw in &prefs.keywords {
            let kw = raw.trim();
            if kw.is_empty() {
                continue;
            }
            if kw.chars().count() > MAX_KEYWORD_CHARS {
                return Err(ApiError::BadRequest(
                    "Keyword filters must be at most 100 characters".into(),
                ));
            }
            let lowered = kw.to_lowercase();
            if !keywords.contains(&lowered) {
                keywords.push(lowered);
            }
        }

        let mut regexes = Vec::new();
        for (idx, raw) in prefs.regex.iter().enumerate() {
            let pattern = raw.trim();
            if pattern.is_empty() {
                continue;
            }
            if pattern.chars().count() > TUBE_MAX_REGEX_CHARS {
                return Err(ApiError::BadRequest(format!(
                    "Regex filter #{} exceeds {TUBE_MAX_REGEX_CHARS} characters",
                    idx + 1
                )));
            }
            let compiled = compile_user_regex(pattern).map_err(|err| {
                ApiError::BadRequest(format!(
                    "Regex filter #{} is invalid: {}",
                    idx + 1,
                    first_line(&err.to_string())
                ))
            })?;
            regexes.push(compiled);
        }

        Ok(Self {
            hide_shorts: prefs.hide_shorts,
            hide_live: prefs.hide_live,
            hide_upcoming: prefs.hide_upcoming,
            hide_members_only: prefs.hide_members_only,
            hide_watched: prefs.watched == TubeWatchedMode::Hide,
            min_secs: prefs.min_secs.filter(|v| *v > 0),
            max_secs: prefs.max_secs.filter(|v| *v > 0),
            blocked_channel_ids,
            blocked_names,
            keywords,
            regexes,
        })
    }

    /// True when no rule can hide anything (callers may skip filtering entirely).
    pub fn is_noop(&self) -> bool {
        !self.hide_shorts
            && !self.hide_live
            && !self.hide_upcoming
            && !self.hide_members_only
            && !self.hide_watched
            && self.min_secs.is_none()
            && self.max_secs.is_none()
            && self.blocked_channel_ids.is_empty()
            && self.blocked_names.is_empty()
            && self.keywords.is_empty()
            && self.regexes.is_empty()
    }

    pub fn is_channel_blocked(&self, channel_id: &str, channel_name: &str) -> bool {
        if self.blocked_channel_ids.contains(channel_id) {
            return true;
        }
        if self.blocked_names.is_empty() {
            return false;
        }
        let name = channel_name.trim().trim_start_matches('@').to_lowercase();
        !name.is_empty() && self.blocked_names.contains(&name)
    }

    fn text_matches(&self, texts: &[&str]) -> bool {
        if !self.keywords.is_empty() {
            let lowered: Vec<String> = texts.iter().map(|t| t.to_lowercase()).collect();
            if self
                .keywords
                .iter()
                .any(|kw| lowered.iter().any(|t| t.contains(kw.as_str())))
            {
                return true;
            }
        }
        self.regexes
            .iter()
            .any(|re| texts.iter().any(|t| !t.is_empty() && re.is_match(t)))
    }

    /// Whether a title alone is reason enough to hide a video.
    pub fn hides_title(&self, title: &str) -> bool {
        self.text_matches(&[title])
    }

    /// Whether a video should be hidden. `watched` is the viewer's progress mark, if any.
    pub fn hides_video(&self, video: &TubeVideoSummary, watched: Option<&TubeWatchedMark>) -> bool {
        match video.kind {
            TubeVideoKind::Short if self.hide_shorts => return true,
            TubeVideoKind::Live if self.hide_live => return true,
            TubeVideoKind::Upcoming if self.hide_upcoming => return true,
            _ => {}
        }
        if self.hide_members_only && video.is_members_only {
            return true;
        }
        if self.hide_watched && (watched.is_some_and(|w| w.completed) || video.completed) {
            return true;
        }
        let duration_applies = matches!(video.kind, TubeVideoKind::Video | TubeVideoKind::Short);
        if duration_applies {
            if let Some(duration) = video.duration_secs.filter(|d| *d > 0) {
                if self.min_secs.is_some_and(|min| duration < min) {
                    return true;
                }
                if self.max_secs.is_some_and(|max| duration > max) {
                    return true;
                }
            }
        }
        if self.is_channel_blocked(&video.channel_id, &video.channel_name) {
            return true;
        }
        let title = video.title.as_str();
        let dearrow = video.dearrow_title.as_deref().unwrap_or("");
        self.text_matches(&[title, dearrow, video.channel_name.as_str()])
    }

    pub fn hides_channel(&self, channel: &TubeChannelSummary) -> bool {
        self.is_channel_blocked(&channel.channel_id, &channel.name)
            || channel
                .handle
                .as_deref()
                .is_some_and(|h| self.is_channel_blocked("", h))
    }

    pub fn hides_playlist(&self, playlist: &TubeRemotePlaylistSummary) -> bool {
        let channel_id = playlist.channel_id.as_deref().unwrap_or("");
        let channel_name = playlist.channel_name.as_deref().unwrap_or("");
        self.is_channel_blocked(channel_id, channel_name)
            || self.text_matches(&[playlist.title.as_str()])
    }
}

fn first_line(msg: &str) -> String {
    let line = msg
        .lines()
        .map(str::trim)
        .rfind(|l| l.starts_with("error:"))
        .or_else(|| msg.lines().map(str::trim).find(|l| !l.is_empty()))
        .unwrap_or("syntax error");
    line.chars().take(160).collect()
}

/// Copies the viewer's progress onto a summary (`watched_secs` / `completed`).
pub fn annotate_watched(video: &mut TubeVideoSummary, watched: Option<&TubeWatchedMark>) {
    if let Some(mark) = watched {
        if mark.position_secs > 0.0 {
            video.watched_secs = Some(mark.position_secs);
        }
        video.completed = video.completed || mark.completed;
    }
}

/// Filters and watch-annotates videos; returns `(kept, filtered_out_count)`.
pub fn filter_videos(
    videos: Vec<TubeVideoSummary>,
    watched_map: &HashMap<String, TubeWatchedMark>,
    compiled: &CompiledTubeFilters,
) -> (Vec<TubeVideoSummary>, usize) {
    let mut kept = Vec::with_capacity(videos.len());
    let mut removed = 0usize;
    for mut video in videos {
        let watched = watched_map.get(&video.video_id);
        if compiled.hides_video(&video, watched) {
            removed += 1;
            continue;
        }
        annotate_watched(&mut video, watched);
        kept.push(video);
    }
    (kept, removed)
}

/// Filters mixed search results; returns `(kept, filtered_out_count)`.
pub fn filter_search_items(
    items: Vec<TubeSearchItem>,
    watched_map: &HashMap<String, TubeWatchedMark>,
    compiled: &CompiledTubeFilters,
) -> (Vec<TubeSearchItem>, usize) {
    let mut kept = Vec::with_capacity(items.len());
    let mut removed = 0usize;
    for item in items {
        let keep = match item {
            TubeSearchItem::Video(mut video) => {
                let watched = watched_map.get(&video.video_id);
                if compiled.hides_video(&video, watched) {
                    None
                } else {
                    annotate_watched(&mut video, watched);
                    Some(TubeSearchItem::Video(video))
                }
            }
            TubeSearchItem::Channel(channel) => {
                (!compiled.hides_channel(&channel)).then_some(TubeSearchItem::Channel(channel))
            }
            TubeSearchItem::Playlist(playlist) => {
                (!compiled.hides_playlist(&playlist)).then_some(TubeSearchItem::Playlist(playlist))
            }
        };
        match keep {
            Some(item) => kept.push(item),
            None => removed += 1,
        }
    }
    (kept, removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video(id: &str, title: &str, kind: TubeVideoKind) -> TubeVideoSummary {
        TubeVideoSummary {
            video_id: id.to_string(),
            title: title.to_string(),
            channel_id: "UCaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            channel_name: "Good Channel".to_string(),
            thumbnail_url: String::new(),
            duration_secs: Some(600),
            kind,
            ..Default::default()
        }
    }

    #[test]
    fn rejects_invalid_and_oversized_regex() {
        let prefs = TubeFilterPrefs {
            regex: vec!["(unclosed".into()],
            ..Default::default()
        };
        let err = CompiledTubeFilters::compile(&prefs).unwrap_err();
        assert!(err.to_string().contains("Regex filter #1 is invalid"));

        let prefs = TubeFilterPrefs {
            regex: vec!["a".repeat(TUBE_MAX_REGEX_CHARS + 1)],
            ..Default::default()
        };
        assert!(CompiledTubeFilters::compile(&prefs).is_err());

        // Huge counted repetition blows the 256 KiB compiled size limit.
        let prefs = TubeFilterPrefs {
            regex: vec![r"(\w{100}){100}".into()],
            ..Default::default()
        };
        assert!(CompiledTubeFilters::compile(&prefs).is_err());

        let prefs = TubeFilterPrefs {
            min_secs: Some(100),
            max_secs: Some(10),
            ..Default::default()
        };
        assert!(CompiledTubeFilters::compile(&prefs).is_err());
        assert!(CompiledTubeFilters::compile(&TubeFilterPrefs::default())
            .unwrap()
            .is_noop());
    }

    #[test]
    fn filters_kinds_durations_channels_keywords_regex_and_watched() {
        let prefs = TubeFilterPrefs {
            hide_shorts: true,
            hide_live: true,
            hide_upcoming: true,
            hide_members_only: true,
            watched: TubeWatchedMode::Hide,
            min_secs: Some(60),
            max_secs: Some(3_600),
            blocked_channels: vec!["UCbbbbbbbbbbbbbbbbbbbbbb".into(), "@Spam Corp".into()],
            keywords: vec!["Reaction".into()],
            regex: vec![r"^\[ad\]".into()],
        };
        let compiled = CompiledTubeFilters::compile(&prefs).unwrap();
        assert!(!compiled.is_noop());

        let mut videos = vec![
            video("keep0000001", "A normal video", TubeVideoKind::Video),
            video("short000001", "Short", TubeVideoKind::Short),
            video("live0000001", "Live", TubeVideoKind::Live),
            video("upcoming001", "Upcoming", TubeVideoKind::Upcoming),
            video("reaction001", "My REACTION to things", TubeVideoKind::Video),
            video("regexad0001", "[AD] buy now", TubeVideoKind::Video),
            video("watched0001", "Seen it", TubeVideoKind::Video),
            video(
                "keep0000002",
                "Live recording but VOD",
                TubeVideoKind::Video,
            ),
        ];
        let mut members = video("members0001", "Members", TubeVideoKind::Video);
        members.is_members_only = true;
        videos.push(members);
        let mut too_short = video("tooshort001", "Tiny", TubeVideoKind::Video);
        too_short.duration_secs = Some(30);
        videos.push(too_short);
        let mut too_long = video("toolong0001", "Huge", TubeVideoKind::Video);
        too_long.duration_secs = Some(7_200);
        videos.push(too_long);
        let mut blocked_id = video("blockedid01", "Blocked", TubeVideoKind::Video);
        blocked_id.channel_id = "UCbbbbbbbbbbbbbbbbbbbbbb".into();
        videos.push(blocked_id);
        let mut blocked_name = video("blockednm01", "Blocked", TubeVideoKind::Video);
        blocked_name.channel_name = "spam corp".into();
        videos.push(blocked_name);
        let mut unknown_dur = video("keep0000003", "No duration", TubeVideoKind::Video);
        unknown_dur.duration_secs = None;
        videos.push(unknown_dur);

        let mut watched = HashMap::new();
        watched.insert(
            "watched0001".to_string(),
            TubeWatchedMark {
                position_secs: 590.0,
                duration_secs: 600.0,
                completed: true,
            },
        );
        watched.insert(
            "keep0000001".to_string(),
            TubeWatchedMark {
                position_secs: 120.0,
                duration_secs: 600.0,
                completed: false,
            },
        );
        let total = videos.len();
        let (kept, removed) = filter_videos(videos, &watched, &compiled);
        let ids: Vec<&str> = kept.iter().map(|v| v.video_id.as_str()).collect();
        assert_eq!(ids, vec!["keep0000001", "keep0000002", "keep0000003"]);
        assert_eq!(removed, total - 3);
        assert_eq!(kept[0].watched_secs, Some(120.0));
    }

    #[test]
    fn filters_search_items() {
        let prefs = TubeFilterPrefs {
            blocked_channels: vec!["UCbbbbbbbbbbbbbbbbbbbbbb".into()],
            keywords: vec!["drama".into()],
            ..Default::default()
        };
        let compiled = CompiledTubeFilters::compile(&prefs).unwrap();
        let items = vec![
            TubeSearchItem::Video(video("keep0000001", "Fine", TubeVideoKind::Video)),
            TubeSearchItem::Video(video("drama000001", "Drama!", TubeVideoKind::Video)),
            TubeSearchItem::Channel(TubeChannelSummary {
                channel_id: "UCbbbbbbbbbbbbbbbbbbbbbb".into(),
                name: "Blocked".into(),
                ..Default::default()
            }),
            TubeSearchItem::Channel(TubeChannelSummary {
                channel_id: "UCcccccccccccccccccccccc".into(),
                name: "Allowed".into(),
                ..Default::default()
            }),
            TubeSearchItem::Playlist(TubeRemotePlaylistSummary {
                playlist_id: "PLxxxxxxxxxxxx".into(),
                title: "Drama compilation".into(),
                ..Default::default()
            }),
        ];
        let (kept, removed) = filter_search_items(items, &HashMap::new(), &compiled);
        assert_eq!(kept.len(), 2);
        assert_eq!(removed, 3);
    }
}
