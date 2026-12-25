//! Unified `Ctrl/Cmd+K` Command Palette across Media, Chat, Issues, and Live TV.

use std::collections::HashSet;

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    is_safe_media_id, is_valid_channel_slug, ChatMessage, IssueListResponse, IssueStatus,
    IssueSummary, MediaItem, MediaKind, MediaSearchResponse, MusicItem, MusicTrack,
    MAX_SEARCH_QUERY_CHARS,
};
use serde::{Deserialize, Serialize};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    clean_display_name, encode_uri_component, focus_by_id, format_runtime, get_json_cancellable,
    ApiErr, RequestCanceler,
};
use crate::components::Chip;
use crate::icons::{Icon, IconName};
use crate::{read_storage, save_storage};

const DEBOUNCE_MS: u32 = 180;
const SEARCH_RESULT_LIMIT: usize = 6;
const PALETTE_RECENTS_STORAGE_KEY: &str = "mchub_command_palette_recents";
const MAX_RECENT_ENTRIES: usize = 6;

const PALETTE_TRIGGER_ID: &str = "header-palette-btn";
const PALETTE_TITLE_ID: &str = "mh-palette-title";
const PALETTE_INPUT_ID: &str = "mh-palette-input";
const PALETTE_LISTBOX_ID: &str = "mh-palette-listbox";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PaletteCategory {
    #[default]
    All,
    Media,
    Chat,
    Issues,
    LiveTv,
}

impl PaletteCategory {
    pub const ALL_TABS: [PaletteCategory; 5] = [
        PaletteCategory::All,
        PaletteCategory::Media,
        PaletteCategory::Chat,
        PaletteCategory::Issues,
        PaletteCategory::LiveTv,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            PaletteCategory::All => "all",
            PaletteCategory::Media => "media",
            PaletteCategory::Chat => "chat",
            PaletteCategory::Issues => "issues",
            PaletteCategory::LiveTv => "live_tv",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "all" | "" => Some(PaletteCategory::All),
            "media" => Some(PaletteCategory::Media),
            "chat" => Some(PaletteCategory::Chat),
            "issues" => Some(PaletteCategory::Issues),
            "live_tv" | "live-tv" | "live" => Some(PaletteCategory::LiveTv),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            PaletteCategory::All => "All",
            PaletteCategory::Media => "Movies & shows",
            PaletteCategory::Chat => "Chat",
            PaletteCategory::Issues => "Problems",
            PaletteCategory::LiveTv => "Live TV",
        }
    }

    /// Whether a source category should be queried and displayed under `self`.
    pub fn includes(self, source: PaletteCategory) -> bool {
        match self {
            PaletteCategory::All => source != PaletteCategory::All,
            other => other == source,
        }
    }

    fn search_placeholder(self) -> &'static str {
        match self {
            PaletteCategory::All => "Search movies, shows, live TV, chat, or problems…",
            PaletteCategory::Media => "Search movies, TV shows, and episodes…",
            PaletteCategory::Chat => "Search household chat messages…",
            PaletteCategory::Issues => "Search playback problems and fixes…",
            PaletteCategory::LiveTv => "Filter live channels by number, name, or show…",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupError {
    RateLimited(String),
    Unavailable(String),
}

impl GroupError {
    fn badge_label(&self) -> &'static str {
        match self {
            GroupError::RateLimited(_) => "Too many searches",
            GroupError::Unavailable(_) => "Couldn't load",
        }
    }

    fn badge_tone(&self) -> &'static str {
        match self {
            GroupError::RateLimited(_) => "warn",
            GroupError::Unavailable(_) => "bad",
        }
    }

    fn message(&self) -> &str {
        match self {
            GroupError::RateLimited(msg) | GroupError::Unavailable(msg) => msg,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum GroupLoadState<T> {
    #[default]
    Idle,
    Loading,
    Ready(Vec<T>),
    Error(GroupError),
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RecentPaletteEntry {
    Search {
        query: String,
        #[serde(default)]
        category: Option<String>,
    },
    Navigate {
        label: String,
        #[serde(default)]
        subtitle: Option<String>,
        path: String,
        #[serde(default)]
        category: String,
    },
    QuickConnect {
        label: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteAction {
    Navigate {
        path: String,
        label: String,
        subtitle: Option<String>,
        category: String,
    },
    OpenQuickConnect,
    RunRecentSearch {
        query: String,
        category: PaletteCategory,
    },
    /// Triggers on-demand YouTube Music search inside the Command Palette.
    SearchMusic {
        query: String,
    },
    /// Plays a chosen song immediately via `MusicUiContext` (single track + autoplay).
    PlayMusicTrack {
        track: Box<MusicTrack>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaletteOption {
    pub flat_index: usize,
    pub title: String,
    pub subtitle: String,
    pub badge: Option<(String, String)>,
    pub trailing: Option<String>,
    pub icon: IconName,
    pub thumb_url: Option<String>,
    pub action: PaletteAction,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaletteGroupView {
    pub id: &'static str,
    pub label: &'static str,
    pub retry_category: Option<PaletteCategory>,
    pub is_recent: bool,
    pub loading: bool,
    pub error: Option<GroupError>,
    pub options: Vec<PaletteOption>,
}

#[derive(Clone, Debug, Deserialize)]
struct ChatSearchResponse {
    #[serde(default)]
    #[allow(dead_code)]
    query: String,
    #[serde(default)]
    messages: Vec<ChatMessage>,
    #[serde(default)]
    #[allow(dead_code)]
    has_more: bool,
}

/// Normalize a search query by trimming outer whitespace, collapsing internal
/// whitespace runs to a single space, and capping length at `MAX_SEARCH_QUERY_CHARS`.
pub fn normalize_query(raw: &str) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= MAX_SEARCH_QUERY_CHARS {
        collapsed
    } else {
        collapsed.chars().take(MAX_SEARCH_QUERY_CHARS).collect()
    }
}

/// Choose the concise shortcut hint (`⌘K` on Apple devices, `Ctrl K` elsewhere).
pub fn shortcut_hint_for_user_agent(ua: &str) -> &'static str {
    let lower = ua.to_ascii_lowercase();
    let is_apple = (lower.contains("macintosh")
        || lower.contains("mac os x")
        || lower.contains("iphone")
        || lower.contains("ipad"))
        && !lower.contains("windows");
    if is_apple {
        "⌘K"
    } else {
        "Ctrl K"
    }
}

fn detect_shortcut_hint() -> &'static str {
    let ua = web_sys::window()
        .and_then(|w| w.navigator().user_agent().ok())
        .unwrap_or_default();
    shortcut_hint_for_user_agent(&ua)
}

/// Build a safe deep-link for a Jellyfin media item (`/watch/{id}`, or `/` fallback).
pub fn media_deep_link(item_id: &str) -> String {
    let trimmed = item_id.trim();
    if is_safe_media_id(trimmed) {
        format!("/watch/{trimmed}")
    } else {
        "/".to_string()
    }
}

/// Build a safe deep-link for a Live TV channel (`/watch/{id}`, or `/` fallback).
pub fn live_tv_deep_link(item_id: &str) -> String {
    media_deep_link(item_id)
}

/// Build a deep-link for a chat message: `/discuss?channel={slug}` for root messages,
/// or `/discuss?channel={slug}&thread={parent_id}` for thread replies.
pub fn chat_deep_link(channel_slug: &str, parent_id: Option<&str>) -> String {
    let slug = channel_slug.trim();
    if !is_valid_channel_slug(slug) {
        return "/discuss".to_string();
    }
    let encoded_slug = encode_uri_component(slug);
    match parent_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(pid) => format!(
            "/discuss?channel={encoded_slug}&thread={}",
            encode_uri_component(pid)
        ),
        None => format!("/discuss?channel={encoded_slug}"),
    }
}

/// Build a deep-link for an issue: `/issues?issue={id}` (or `/issues` fallback).
pub fn issue_deep_link(issue_id: &str) -> String {
    let trimmed = issue_id.trim();
    if trimmed.is_empty() {
        "/issues".to_string()
    } else {
        format!("/issues?issue={}", encode_uri_component(trimmed))
    }
}

/// Validate an in-app navigation path loaded from storage before navigating.
pub fn is_safe_palette_path(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || !trimmed.starts_with('/')
        || trimmed.starts_with("//")
        || trimmed.starts_with("/\\")
        || trimmed.contains('\r')
        || trimmed.contains('\n')
        || trimmed.contains('\t')
        || trimmed.contains('\0')
    {
        return false;
    }
    let path_only = trimmed.split('?').next().unwrap_or("/");
    path_only != "/login" && !path_only.starts_with("/login/")
}

/// Compute the next selected listbox option index with wrapping on `ArrowDown`/`ArrowUp`
/// and jump-to-bounds on `Home`/`End`.
pub fn move_active_index(current: Option<usize>, len: usize, key: &str) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let cur = current.map(|i| i.min(len - 1));
    match key {
        "ArrowDown" => Some(cur.map_or(0, |i| (i + 1) % len)),
        "ArrowUp" => Some(cur.map_or(len - 1, |i| if i == 0 { len - 1 } else { i - 1 })),
        "Home" => Some(0),
        "End" => Some(len - 1),
        _ => cur,
    }
}

/// Filter and rank cached Live TV channels client-side by channel number, title,
/// current program, and subtitle.
pub fn filter_live_channels(channels: &[MediaItem], query: &str, limit: usize) -> Vec<MediaItem> {
    let norm = normalize_query(query);
    if norm.is_empty() {
        return channels.iter().take(limit).cloned().collect();
    }
    let needle = norm.to_ascii_lowercase();
    let tokens: Vec<&str> = needle.split_whitespace().collect();

    let mut ranked: Vec<(u8, usize, &MediaItem)> = Vec::new();
    for (idx, item) in channels.iter().enumerate() {
        let num = item
            .channel_number
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let title = item.title.to_ascii_lowercase();
        let program = item
            .current_program
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase();
        let subtitle = item.subtitle.as_deref().unwrap_or("").to_ascii_lowercase();

        let all_match = tokens.iter().all(|tok| {
            num.contains(tok)
                || title.contains(tok)
                || program.contains(tok)
                || subtitle.contains(tok)
        });
        if !all_match {
            continue;
        }

        let rank = if !num.is_empty() && num == needle {
            0
        } else if (!num.is_empty() && num.starts_with(&needle)) || title.starts_with(&needle) {
            1
        } else if title.contains(&needle) {
            2
        } else {
            3
        };
        ranked.push((rank, idx, item));
    }

    ranked.sort_by_key(|(rank, idx, _)| (*rank, *idx));
    ranked
        .into_iter()
        .take(limit)
        .map(|(_, _, item)| item.clone())
        .collect()
}

pub fn classify_api_error(err: &ApiErr) -> GroupError {
    if err.status == 429 {
        GroupError::RateLimited("Too many searches. Wait a moment and try again.".to_string())
    } else if err.status == 0 {
        GroupError::Unavailable("Couldn't connect. Check your internet and try again.".to_string())
    } else {
        GroupError::Unavailable(
            "Couldn't load results right now. Try again in a moment.".to_string(),
        )
    }
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = collapsed.chars().take(keep).collect();
    out.push('…');
    out
}

fn media_kind_icon(kind: MediaKind) -> IconName {
    match kind {
        MediaKind::Movie => IconName::Film,
        MediaKind::Series | MediaKind::Episode => IconName::Tv,
        MediaKind::LiveTv => IconName::Radio,
        MediaKind::YouTube => IconName::Play,
        MediaKind::Music => IconName::Music,
        MediaKind::General | MediaKind::Unknown => IconName::Tag,
    }
}

fn issue_status_tone(status: IssueStatus) -> &'static str {
    match status {
        IssueStatus::Open => "warn",
        IssueStatus::Investigating => "accent",
        IssueStatus::Resolved => "ok",
        IssueStatus::WontFix => "idle",
    }
}

fn format_media_subtitle(item: &MediaItem) -> String {
    let mut parts: Vec<String> = Vec::new();
    parts.push(item.kind.label().to_string());
    if let Some(series) = item
        .series_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != item.title)
    {
        parts.push(series.to_string());
    }
    match (item.season_number, item.episode_number) {
        (Some(s), Some(e)) => parts.push(format!("S{s} E{e}")),
        (Some(s), None) => parts.push(format!("Season {s}")),
        _ => {}
    }
    if let Some(year) = item.year {
        parts.push(year.to_string());
    }
    if let Some(mins) = item.runtime_minutes.filter(|m| *m > 0) {
        let rt = format_runtime(mins);
        if !rt.is_empty() {
            parts.push(rt);
        }
    }
    if parts.len() == 1 {
        if let Some(sub) = item
            .subtitle
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parts.push(truncate_chars(sub, 48));
        }
    }
    parts.join(" · ")
}

fn format_live_subtitle(item: &MediaItem) -> String {
    if let Some(prog) = item
        .current_program
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return truncate_chars(prog, 72);
    }
    if let Some(sub) = item
        .subtitle
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return truncate_chars(sub, 72);
    }
    "Live channel".to_string()
}

/// How far into a chat hit's line (thread title, " — ", then the message) the
/// search term may start before the message is windowed around it: past this
/// the row's width can cut the line inside the very term that matched.
const CHAT_MATCH_LEAD_CHARS: usize = 40;
/// Words of context kept before the term when the message is windowed.
const CHAT_MATCH_LEAD_WORDS: usize = 2;

/// The message as a chat hit shows it: whole, or, when the search term starts
/// more than `budget` characters in, from a couple of words before the term
/// behind an ellipsis ("…to watching Dune: Part Two with…"), so the matched
/// term stays on the visible part of the row.
fn chat_body_window(body: &str, query: &str, budget: usize) -> String {
    let collapsed = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return collapsed;
    }
    let lower = collapsed.to_lowercase();
    // Byte offsets carry over only when lower-casing kept every byte length.
    if lower.len() != collapsed.len() {
        return collapsed;
    }
    let Some(pos) = lower.find(&needle) else {
        return collapsed;
    };
    if !collapsed.is_char_boundary(pos) || collapsed[..pos].chars().count() <= budget {
        return collapsed;
    }
    let before: Vec<&str> = collapsed[..pos]
        .split(' ')
        .filter(|w| !w.is_empty())
        .collect();
    if before.len() <= CHAT_MATCH_LEAD_WORDS {
        return collapsed;
    }
    let lead = before[before.len() - CHAT_MATCH_LEAD_WORDS..].join(" ");
    format!("…{lead} {}", &collapsed[pos..])
}

fn format_chat_title(msg: &ChatMessage, query: &str) -> String {
    let thread = msg
        .thread_title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let prefix_chars = thread.map_or(0, |t| t.chars().count() + 3);
    let budget = CHAT_MATCH_LEAD_CHARS.saturating_sub(prefix_chars);
    let body = truncate_chars(&chat_body_window(&msg.body, query, budget), 88);
    match (thread, body.is_empty()) {
        (Some(t), false) => truncate_chars(&format!("{t} — {body}"), 96),
        (Some(t), true) => truncate_chars(t, 96),
        (None, false) => body,
        (None, true) => msg
            .media_ref
            .as_ref()
            .map(|m| format!("Shared {}", m.title))
            .unwrap_or_else(|| "Chat message".to_string()),
    }
}

fn format_chat_subtitle(msg: &ChatMessage) -> String {
    let raw_author = if !msg.author.display_name.trim().is_empty() {
        msg.author.display_name.as_str()
    } else {
        msg.author.username.as_str()
    };
    let author = clean_display_name(raw_author);
    let channel = if msg.channel_slug.trim().is_empty() {
        "chat"
    } else {
        msg.channel_slug.trim()
    };
    if author.is_empty() {
        format!("#{channel}")
    } else {
        format!("#{channel} · {author}")
    }
}

fn format_issue_subtitle(issue: &IssueSummary) -> String {
    let mut parts: Vec<String> = Vec::new();
    let summary_lower = issue.summary.trim().to_ascii_lowercase();
    let media = issue.media_title.trim();
    if !media.is_empty() && !summary_lower.contains(&media.to_ascii_lowercase()) {
        parts.push(truncate_chars(media, 42));
    }
    let platform = issue.platform.label();
    if !summary_lower.contains(&platform.to_ascii_lowercase()) {
        parts.push(platform.to_string());
    }
    if let Some(symptom) = issue
        .symptom
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !summary_lower.contains(&symptom.to_ascii_lowercase()) {
            parts.push(truncate_chars(symptom, 32));
        }
    }
    if parts.is_empty() {
        platform.to_string()
    } else {
        parts.join(" · ")
    }
}

fn safe_relative_time(iso: &str) -> Option<String> {
    #[cfg(target_arch = "wasm32")]
    {
        let rel = crate::api::fmt_relative_time(iso);
        if rel == "—" || rel.is_empty() {
            None
        } else {
            Some(rel)
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = iso;
        None
    }
}

fn recent_matches_key(a: &RecentPaletteEntry, b: &RecentPaletteEntry) -> bool {
    match (a, b) {
        (
            RecentPaletteEntry::Search {
                query: qa,
                category: ca,
            },
            RecentPaletteEntry::Search {
                query: qb,
                category: cb,
            },
        ) => {
            qa.eq_ignore_ascii_case(qb)
                && ca.as_deref().unwrap_or("all") == cb.as_deref().unwrap_or("all")
        }
        (
            RecentPaletteEntry::Navigate { path: pa, .. },
            RecentPaletteEntry::Navigate { path: pb, .. },
        ) => pa == pb,
        (RecentPaletteEntry::QuickConnect { .. }, RecentPaletteEntry::QuickConnect { .. }) => true,
        _ => false,
    }
}

fn normalize_recent_entry(entry: RecentPaletteEntry) -> Option<RecentPaletteEntry> {
    match entry {
        RecentPaletteEntry::Search { query, category } => {
            let norm = normalize_query(&query);
            if norm.is_empty() {
                return None;
            }
            let norm_cat = category
                .as_deref()
                .and_then(PaletteCategory::parse)
                .filter(|c| *c != PaletteCategory::All)
                .map(|c| c.as_str().to_string());
            Some(RecentPaletteEntry::Search {
                query: norm,
                category: norm_cat,
            })
        }
        RecentPaletteEntry::Navigate {
            label,
            subtitle,
            path,
            category,
        } => {
            let trimmed_label = label.trim();
            let trimmed_path = path.trim();
            if trimmed_label.is_empty() || !is_safe_palette_path(trimmed_path) {
                return None;
            }
            Some(RecentPaletteEntry::Navigate {
                label: trimmed_label.to_string(),
                subtitle: subtitle
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
                path: trimmed_path.to_string(),
                category: category.trim().to_string(),
            })
        }
        RecentPaletteEntry::QuickConnect { label } => {
            let trimmed_label = label.trim();
            if trimmed_label.is_empty() {
                return None;
            }
            Some(RecentPaletteEntry::QuickConnect {
                label: trimmed_label.to_string(),
            })
        }
    }
}

pub fn parse_recent_entries(raw: &str) -> Vec<RecentPaletteEntry> {
    let Ok(parsed) = serde_json::from_str::<Vec<RecentPaletteEntry>>(raw) else {
        return Vec::new();
    };
    let mut out: Vec<RecentPaletteEntry> = Vec::new();
    for entry in parsed {
        let Some(norm) = normalize_recent_entry(entry) else {
            continue;
        };
        if !out
            .iter()
            .any(|existing| recent_matches_key(existing, &norm))
        {
            out.push(norm);
            if out.len() >= MAX_RECENT_ENTRIES {
                break;
            }
        }
    }
    out
}

pub fn record_recent_entry(
    existing: &[RecentPaletteEntry],
    next: RecentPaletteEntry,
) -> Vec<RecentPaletteEntry> {
    let Some(norm_next) = normalize_recent_entry(next) else {
        return existing.to_vec();
    };
    let mut out = Vec::with_capacity(MAX_RECENT_ENTRIES);
    out.push(norm_next.clone());
    for entry in existing {
        if out.len() >= MAX_RECENT_ENTRIES {
            break;
        }
        if let Some(norm_existing) = normalize_recent_entry(entry.clone()) {
            if !recent_matches_key(&norm_existing, &norm_next) {
                out.push(norm_existing);
            }
        }
    }
    out
}

fn load_recents() -> Vec<RecentPaletteEntry> {
    read_storage(PALETTE_RECENTS_STORAGE_KEY)
        .map(|raw| parse_recent_entries(&raw))
        .unwrap_or_default()
}

fn save_recents(entries: &[RecentPaletteEntry]) {
    if let Ok(json) = serde_json::to_string(entries) {
        save_storage(PALETTE_RECENTS_STORAGE_KEY, &json);
    }
}

fn clear_recents_storage() {
    if let Some(storage) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
        let _ = storage.remove_item(PALETTE_RECENTS_STORAGE_KEY);
    }
}

fn recent_icon(entry: &RecentPaletteEntry) -> IconName {
    match entry {
        RecentPaletteEntry::Search { .. } => IconName::Search,
        RecentPaletteEntry::QuickConnect { .. } => IconName::Tv,
        RecentPaletteEntry::Navigate { category, path, .. } => match category.as_str() {
            "media" => IconName::Film,
            "chat" => IconName::MessageSquare,
            "issues" => IconName::CircleAlert,
            "live_tv" => IconName::Radio,
            _ => match path.split('?').next().unwrap_or("/") {
                "/epg" => IconName::Calendar,
                "/seerr" => IconName::Sparkles,
                "/discuss" => IconName::MessageSquare,
                "/issues" => IconName::CircleAlert,
                "/guide" => IconName::BookOpen,
                p if crate::music::is_music_path(p) => IconName::Music,
                p if p.starts_with("/watch/") => IconName::Play,
                _ => IconName::Clock,
            },
        },
    }
}

fn recent_matches_category(entry: &RecentPaletteEntry, cat: PaletteCategory) -> bool {
    if cat == PaletteCategory::All {
        return true;
    }
    match entry {
        RecentPaletteEntry::Search { category, .. } => {
            category.as_deref().and_then(PaletteCategory::parse) == Some(cat)
        }
        RecentPaletteEntry::Navigate { category, .. } => {
            PaletteCategory::parse(category) == Some(cat)
        }
        RecentPaletteEntry::QuickConnect { .. } => false,
    }
}

fn quick_actions_list(music_allowed: bool) -> Vec<(String, String, IconName, PaletteAction)> {
    let mut actions = vec![
        (
            "Home".to_string(),
            "Continue watching and library".to_string(),
            IconName::Home,
            PaletteAction::Navigate {
                path: "/".to_string(),
                label: "Home".to_string(),
                subtitle: Some("Continue watching and library".to_string()),
                category: "action".to_string(),
            },
        ),
        (
            "TV Guide".to_string(),
            "Live TV schedule".to_string(),
            IconName::Calendar,
            PaletteAction::Navigate {
                path: "/epg".to_string(),
                label: "TV Guide".to_string(),
                subtitle: Some("Live TV schedule".to_string()),
                category: "action".to_string(),
            },
        ),
        (
            "Requests".to_string(),
            "Ask for movies and shows".to_string(),
            IconName::Sparkles,
            PaletteAction::Navigate {
                path: "/seerr".to_string(),
                label: "Requests".to_string(),
                subtitle: Some("Ask for movies and shows".to_string()),
                category: "action".to_string(),
            },
        ),
        (
            "Chat".to_string(),
            "Household channels".to_string(),
            IconName::MessageSquare,
            PaletteAction::Navigate {
                path: "/discuss".to_string(),
                label: "Chat".to_string(),
                subtitle: Some("Household channels".to_string()),
                category: "action".to_string(),
            },
        ),
        (
            "Help & Fixes".to_string(),
            "Report problems and check fixes".to_string(),
            IconName::CircleAlert,
            PaletteAction::Navigate {
                path: "/issues".to_string(),
                label: "Help & Fixes".to_string(),
                subtitle: Some("Report problems and check fixes".to_string()),
                category: "action".to_string(),
            },
        ),
        (
            "TV & App Setup".to_string(),
            "Set up your TV or phone".to_string(),
            IconName::BookOpen,
            PaletteAction::Navigate {
                path: "/guide".to_string(),
                label: "TV & App Setup".to_string(),
                subtitle: Some("Set up your TV or phone".to_string()),
                category: "action".to_string(),
            },
        ),
        (
            "Connect a TV".to_string(),
            "Sign in with a 6-digit code".to_string(),
            IconName::Tv,
            PaletteAction::OpenQuickConnect,
        ),
    ];
    if music_allowed {
        actions.insert(
            1,
            (
                "Music".to_string(),
                "Listen, browse, and your library".to_string(),
                IconName::Music,
                PaletteAction::Navigate {
                    path: "/music".to_string(),
                    label: "Music".to_string(),
                    subtitle: Some("Listen, browse, and your library".to_string()),
                    category: "action".to_string(),
                },
            ),
        );
        actions.insert(
            2,
            (
                "Music Library".to_string(),
                "Saved songs, albums, artists, and playlists".to_string(),
                IconName::ListMusic,
                PaletteAction::Navigate {
                    path: "/music/library".to_string(),
                    label: "Music Library".to_string(),
                    subtitle: Some("Saved songs, albums, artists, and playlists".to_string()),
                    category: "action".to_string(),
                },
            ),
        );
        actions.insert(
            3,
            (
                "Search Music".to_string(),
                "Find songs, albums, and artists".to_string(),
                IconName::Search,
                PaletteAction::Navigate {
                    path: "/music/search".to_string(),
                    label: "Search Music".to_string(),
                    subtitle: Some("Find songs, albums, and artists".to_string()),
                    category: "action".to_string(),
                },
            ),
        );
    }
    actions
}

fn push_recent_option(entry: &RecentPaletteEntry, next_idx: &mut usize) -> PaletteOption {
    let flat_index = *next_idx;
    *next_idx += 1;
    let icon = recent_icon(entry);
    match entry {
        RecentPaletteEntry::Search { query, category } => {
            let cat = category
                .as_deref()
                .and_then(PaletteCategory::parse)
                .unwrap_or(PaletteCategory::All);
            let sub = if cat == PaletteCategory::All {
                "Recent search".to_string()
            } else {
                format!("Recent {} search", cat.label())
            };
            PaletteOption {
                flat_index,
                title: query.clone(),
                subtitle: sub,
                badge: None,
                trailing: Some("Search".to_string()),
                icon,
                thumb_url: None,
                action: PaletteAction::RunRecentSearch {
                    query: query.clone(),
                    category: cat,
                },
            }
        }
        RecentPaletteEntry::Navigate {
            label,
            subtitle,
            path,
            category,
        } => {
            let badge = PaletteCategory::parse(category)
                .filter(|c| *c != PaletteCategory::All)
                .map(|c| (c.label().to_string(), "idle".to_string()));
            PaletteOption {
                flat_index,
                title: label.clone(),
                subtitle: subtitle
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("Recent item")
                    .to_string(),
                badge,
                trailing: None,
                icon,
                thumb_url: None,
                action: PaletteAction::Navigate {
                    path: path.clone(),
                    label: label.clone(),
                    subtitle: subtitle.clone(),
                    category: category.clone(),
                },
            }
        }
        RecentPaletteEntry::QuickConnect { label } => PaletteOption {
            flat_index,
            title: label.clone(),
            subtitle: "Sign in on a TV with a 6-digit code".to_string(),
            badge: None,
            trailing: None,
            icon,
            thumb_url: None,
            action: PaletteAction::OpenQuickConnect,
        },
    }
}

fn live_item_to_option(item: &MediaItem, next_idx: &mut usize) -> PaletteOption {
    let flat_index = *next_idx;
    *next_idx += 1;
    let path = live_tv_deep_link(&item.id);
    let subtitle = format_live_subtitle(item);
    let trailing = item
        .channel_number
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|n| format!("Ch {n}"));
    PaletteOption {
        flat_index,
        title: item.title.clone(),
        subtitle: subtitle.clone(),
        badge: Some(("Live".to_string(), "ok".to_string())),
        trailing,
        icon: IconName::Radio,
        thumb_url: item.image_url.clone().filter(|u| !u.trim().is_empty()),
        action: PaletteAction::Navigate {
            path,
            label: item.title.clone(),
            subtitle: Some(subtitle),
            category: PaletteCategory::LiveTv.as_str().to_string(),
        },
    }
}

/// Build the ordered, grouped, and flat-indexed palette sections for rendering
/// and keyboard navigation.
pub fn build_palette_groups(
    normalized_query: &str,
    active_category: PaletteCategory,
    recents: &[RecentPaletteEntry],
    media_state: &GroupLoadState<MediaItem>,
    chat_state: &GroupLoadState<ChatMessage>,
    issues_state: &GroupLoadState<IssueSummary>,
    live_state: &GroupLoadState<MediaItem>,
) -> Vec<PaletteGroupView> {
    build_palette_groups_with_access(
        normalized_query,
        active_category,
        recents,
        media_state,
        chat_state,
        issues_state,
        live_state,
        false,
    )
}

fn push_music_palette_section(
    groups: &mut Vec<PaletteGroupView>,
    normalized_query: &str,
    music_state: &GroupLoadState<MusicItem>,
    next_idx: &mut usize,
) {
    let mut group = crate::pages::music::search::build_music_palette_group(music_state, next_idx)
        .unwrap_or(PaletteGroupView {
            id: "music",
            label: "Music",
            retry_category: None,
            is_recent: false,
            loading: false,
            error: None,
            options: Vec::new(),
        });

    let flat_index = *next_idx;
    *next_idx += 1;
    let search_row = match music_state {
        GroupLoadState::Idle => PaletteOption {
            flat_index,
            title: format!("Search Music for {normalized_query}"),
            subtitle: "Ask YouTube Music for songs, albums, and artists".to_string(),
            badge: None,
            trailing: None,
            icon: IconName::Music,
            thumb_url: None,
            action: PaletteAction::SearchMusic {
                query: normalized_query.to_string(),
            },
        },
        GroupLoadState::Ready(items) if items.is_empty() => PaletteOption {
            flat_index,
            title: format!("Search Music for {normalized_query}"),
            subtitle: "No quick matches — open Music Search".to_string(),
            badge: None,
            trailing: None,
            icon: IconName::Search,
            thumb_url: None,
            action: PaletteAction::Navigate {
                path: format!("/music/search?q={}", encode_uri_component(normalized_query)),
                label: format!("Search Music for {normalized_query}"),
                subtitle: Some("Music Search".to_string()),
                category: "music".to_string(),
            },
        },
        GroupLoadState::Loading | GroupLoadState::Ready(_) | GroupLoadState::Error(_) => {
            PaletteOption {
                flat_index,
                title: format!("Search Music for {normalized_query}"),
                subtitle: "Open full Music Search".to_string(),
                badge: None,
                trailing: None,
                icon: IconName::Search,
                thumb_url: None,
                action: PaletteAction::Navigate {
                    path: format!("/music/search?q={}", encode_uri_component(normalized_query)),
                    label: format!("Search Music for {normalized_query}"),
                    subtitle: Some("Music Search".to_string()),
                    category: "music".to_string(),
                },
            }
        }
    };
    group.options.push(search_row);
    groups.push(group);
}

#[allow(clippy::too_many_arguments)]
pub fn build_palette_groups_with_access(
    normalized_query: &str,
    active_category: PaletteCategory,
    recents: &[RecentPaletteEntry],
    media_state: &GroupLoadState<MediaItem>,
    chat_state: &GroupLoadState<ChatMessage>,
    issues_state: &GroupLoadState<IssueSummary>,
    live_state: &GroupLoadState<MediaItem>,
    music_allowed: bool,
) -> Vec<PaletteGroupView> {
    build_palette_groups_with_music(
        normalized_query,
        active_category,
        recents,
        media_state,
        chat_state,
        issues_state,
        live_state,
        &GroupLoadState::Idle,
        music_allowed,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_palette_groups_with_music(
    normalized_query: &str,
    active_category: PaletteCategory,
    recents: &[RecentPaletteEntry],
    media_state: &GroupLoadState<MediaItem>,
    chat_state: &GroupLoadState<ChatMessage>,
    issues_state: &GroupLoadState<IssueSummary>,
    live_state: &GroupLoadState<MediaItem>,
    music_state: &GroupLoadState<MusicItem>,
    music_allowed: bool,
    on_music_page: bool,
) -> Vec<PaletteGroupView> {
    let mut groups: Vec<PaletteGroupView> = Vec::new();
    let mut next_idx: usize = 0;

    if normalized_query.is_empty() {
        let filtered_recents: Vec<&RecentPaletteEntry> = recents
            .iter()
            .filter(|e| recent_matches_category(e, active_category))
            .collect();

        if !filtered_recents.is_empty() {
            let options = filtered_recents
                .into_iter()
                .map(|entry| push_recent_option(entry, &mut next_idx))
                .collect();
            groups.push(PaletteGroupView {
                id: "recent",
                label: "Recent",
                retry_category: None,
                is_recent: true,
                loading: false,
                error: None,
                options,
            });
        }

        match active_category {
            PaletteCategory::All => {
                let options = quick_actions_list(music_allowed)
                    .into_iter()
                    .map(|(title, subtitle, icon, action)| {
                        let flat_index = next_idx;
                        next_idx += 1;
                        PaletteOption {
                            flat_index,
                            title,
                            subtitle,
                            badge: None,
                            trailing: None,
                            icon,
                            thumb_url: None,
                            action,
                        }
                    })
                    .collect();
                groups.push(PaletteGroupView {
                    id: "quick-actions",
                    label: "Quick actions",
                    retry_category: None,
                    is_recent: false,
                    loading: false,
                    error: None,
                    options,
                });
            }
            PaletteCategory::LiveTv => {
                let (loading, error, options) = match live_state {
                    GroupLoadState::Loading => (true, None, Vec::new()),
                    GroupLoadState::Error(err) => (false, Some(err.clone()), Vec::new()),
                    GroupLoadState::Ready(items) => {
                        let opts = items
                            .iter()
                            .take(SEARCH_RESULT_LIMIT)
                            .map(|item| live_item_to_option(item, &mut next_idx))
                            .collect();
                        (false, None, opts)
                    }
                    GroupLoadState::Idle => (false, None, Vec::new()),
                };
                if loading || error.is_some() || !options.is_empty() {
                    groups.push(PaletteGroupView {
                        id: "live-tv",
                        label: "Live TV",
                        retry_category: Some(PaletteCategory::LiveTv),
                        is_recent: false,
                        loading,
                        error,
                        options,
                    });
                }
                let flat_index = next_idx;
                groups.push(PaletteGroupView {
                    id: "quick-actions",
                    label: "Quick actions",
                    retry_category: None,
                    is_recent: false,
                    loading: false,
                    error: None,
                    options: vec![PaletteOption {
                        flat_index,
                        title: "Open TV Guide".to_string(),
                        subtitle: "See the full Live TV schedule and upcoming shows".to_string(),
                        badge: None,
                        trailing: None,
                        icon: IconName::Calendar,
                        thumb_url: None,
                        action: PaletteAction::Navigate {
                            path: "/epg".to_string(),
                            label: "TV Guide".to_string(),
                            subtitle: Some("Live TV schedule and upcoming shows".to_string()),
                            category: "action".to_string(),
                        },
                    }],
                });
            }
            PaletteCategory::Media => {
                let flat_index = next_idx;
                groups.push(PaletteGroupView {
                    id: "quick-actions",
                    label: "Quick actions",
                    retry_category: None,
                    is_recent: false,
                    loading: false,
                    error: None,
                    options: vec![PaletteOption {
                        flat_index,
                        title: "Browse Home library".to_string(),
                        subtitle: "Movies, TV shows, and continue watching".to_string(),
                        badge: None,
                        trailing: None,
                        icon: IconName::Home,
                        thumb_url: None,
                        action: PaletteAction::Navigate {
                            path: "/".to_string(),
                            label: "Home".to_string(),
                            subtitle: Some("Continue watching, library, and live TV".to_string()),
                            category: "action".to_string(),
                        },
                    }],
                });
            }
            PaletteCategory::Chat => {
                let flat_index = next_idx;
                groups.push(PaletteGroupView {
                    id: "quick-actions",
                    label: "Quick actions",
                    retry_category: None,
                    is_recent: false,
                    loading: false,
                    error: None,
                    options: vec![PaletteOption {
                        flat_index,
                        title: "Open Chat".to_string(),
                        subtitle: "Show talk and household channels".to_string(),
                        badge: None,
                        trailing: None,
                        icon: IconName::MessageSquare,
                        thumb_url: None,
                        action: PaletteAction::Navigate {
                            path: "/discuss".to_string(),
                            label: "Chat".to_string(),
                            subtitle: Some("Show talk and household channels".to_string()),
                            category: "action".to_string(),
                        },
                    }],
                });
            }
            PaletteCategory::Issues => {
                let flat_index = next_idx;
                groups.push(PaletteGroupView {
                    id: "quick-actions",
                    label: "Quick actions",
                    retry_category: None,
                    is_recent: false,
                    loading: false,
                    error: None,
                    options: vec![PaletteOption {
                        flat_index,
                        title: "Open Help & Fixes".to_string(),
                        subtitle: "Report playback problems and track fixes".to_string(),
                        badge: None,
                        trailing: None,
                        icon: IconName::CircleAlert,
                        thumb_url: None,
                        action: PaletteAction::Navigate {
                            path: "/issues".to_string(),
                            label: "Help & Fixes".to_string(),
                            subtitle: Some("Report playback problems and track fixes".to_string()),
                            category: "action".to_string(),
                        },
                    }],
                });
            }
        }

        return groups;
    }

    // Precompute filtered Live TV matches so `All` mode avoids duplicating a Live TV
    // channel that also appears inside `/api/hub/media/search`.
    let filtered_live: Vec<MediaItem> = match live_state {
        GroupLoadState::Ready(items) if active_category.includes(PaletteCategory::LiveTv) => {
            filter_live_channels(items, normalized_query, SEARCH_RESULT_LIMIT)
        }
        _ => Vec::new(),
    };
    let live_ids: HashSet<&str> = filtered_live.iter().map(|i| i.id.as_str()).collect();

    let show_music_group = music_allowed && active_category == PaletteCategory::All;
    if show_music_group && on_music_page {
        push_music_palette_section(&mut groups, normalized_query, music_state, &mut next_idx);
    }

    // 1. Media
    if active_category.includes(PaletteCategory::Media) {
        let (loading, error, options) = match media_state {
            GroupLoadState::Loading => (true, None, Vec::new()),
            GroupLoadState::Error(err) => (false, Some(err.clone()), Vec::new()),
            GroupLoadState::Ready(items) => {
                let mut seen: HashSet<&str> = HashSet::new();
                let mut opts = Vec::new();
                for item in items {
                    if !seen.insert(item.id.as_str()) {
                        continue;
                    }
                    if active_category == PaletteCategory::All
                        && item.kind == MediaKind::LiveTv
                        && live_ids.contains(item.id.as_str())
                    {
                        continue;
                    }
                    let flat_index = next_idx;
                    next_idx += 1;
                    let subtitle = format_media_subtitle(item);
                    let path = media_deep_link(&item.id);
                    opts.push(PaletteOption {
                        flat_index,
                        title: item.title.clone(),
                        subtitle: subtitle.clone(),
                        badge: None,
                        trailing: None,
                        icon: media_kind_icon(item.kind),
                        thumb_url: item.image_url.clone().filter(|u| !u.trim().is_empty()),
                        action: PaletteAction::Navigate {
                            path,
                            label: item.title.clone(),
                            subtitle: Some(subtitle),
                            category: PaletteCategory::Media.as_str().to_string(),
                        },
                    });
                    if opts.len() >= SEARCH_RESULT_LIMIT {
                        break;
                    }
                }
                (false, None, opts)
            }
            GroupLoadState::Idle => (false, None, Vec::new()),
        };
        if loading || error.is_some() || !options.is_empty() {
            groups.push(PaletteGroupView {
                id: "media",
                label: "Movies & shows",
                retry_category: Some(PaletteCategory::Media),
                is_recent: false,
                loading,
                error,
                options,
            });
        }
    }

    // 2. Chat
    if active_category.includes(PaletteCategory::Chat) {
        let (loading, error, options) = match chat_state {
            GroupLoadState::Loading => (true, None, Vec::new()),
            GroupLoadState::Error(err) => (false, Some(err.clone()), Vec::new()),
            GroupLoadState::Ready(messages) => {
                let mut opts = Vec::new();
                for msg in messages.iter().take(SEARCH_RESULT_LIMIT) {
                    let flat_index = next_idx;
                    next_idx += 1;
                    let title = format_chat_title(msg, normalized_query);
                    let subtitle = format_chat_subtitle(msg);
                    let path = chat_deep_link(&msg.channel_slug, msg.parent_id.as_deref());
                    let is_reply = msg
                        .parent_id
                        .as_deref()
                        .is_some_and(|p| !p.trim().is_empty());
                    let badge = if is_reply {
                        Some(("Reply".to_string(), "accent".to_string()))
                    } else {
                        None
                    };
                    opts.push(PaletteOption {
                        flat_index,
                        title: title.clone(),
                        subtitle: subtitle.clone(),
                        badge,
                        trailing: safe_relative_time(&msg.created_at),
                        icon: if is_reply {
                            IconName::CornerDownRight
                        } else {
                            IconName::MessageSquare
                        },
                        thumb_url: None,
                        action: PaletteAction::Navigate {
                            path,
                            label: title,
                            subtitle: Some(subtitle),
                            category: PaletteCategory::Chat.as_str().to_string(),
                        },
                    });
                }
                (false, None, opts)
            }
            GroupLoadState::Idle => (false, None, Vec::new()),
        };
        if loading || error.is_some() || !options.is_empty() {
            groups.push(PaletteGroupView {
                id: "chat",
                label: "Chat",
                retry_category: Some(PaletteCategory::Chat),
                is_recent: false,
                loading,
                error,
                options,
            });
        }
    }

    // 3. Issues
    if active_category.includes(PaletteCategory::Issues) {
        let (loading, error, options) = match issues_state {
            GroupLoadState::Loading => (true, None, Vec::new()),
            GroupLoadState::Error(err) => (false, Some(err.clone()), Vec::new()),
            GroupLoadState::Ready(issues) => {
                let mut opts = Vec::new();
                for issue in issues.iter().take(SEARCH_RESULT_LIMIT) {
                    let flat_index = next_idx;
                    next_idx += 1;
                    let title = if !issue.summary.trim().is_empty() {
                        truncate_chars(&issue.summary, 96)
                    } else if !issue.media_title.trim().is_empty() {
                        truncate_chars(&issue.media_title, 96)
                    } else {
                        "Playback issue".to_string()
                    };
                    let subtitle = format_issue_subtitle(issue);
                    let path = issue_deep_link(&issue.id);
                    opts.push(PaletteOption {
                        flat_index,
                        title: title.clone(),
                        subtitle: subtitle.clone(),
                        badge: Some((
                            issue.status.label().to_string(),
                            issue_status_tone(issue.status).to_string(),
                        )),
                        trailing: safe_relative_time(&issue.updated_at),
                        icon: if issue.status == IssueStatus::Resolved {
                            IconName::Check
                        } else {
                            IconName::CircleAlert
                        },
                        thumb_url: None,
                        action: PaletteAction::Navigate {
                            path,
                            label: title,
                            subtitle: Some(subtitle),
                            category: PaletteCategory::Issues.as_str().to_string(),
                        },
                    });
                }
                (false, None, opts)
            }
            GroupLoadState::Idle => (false, None, Vec::new()),
        };
        if loading || error.is_some() || !options.is_empty() {
            groups.push(PaletteGroupView {
                id: "issues",
                label: "Problems",
                retry_category: Some(PaletteCategory::Issues),
                is_recent: false,
                loading,
                error,
                options,
            });
        }
    }

    // 4. Live TV
    if active_category.includes(PaletteCategory::LiveTv) {
        let (loading, error, options) = match live_state {
            GroupLoadState::Loading => (true, None, Vec::new()),
            GroupLoadState::Error(err) => (false, Some(err.clone()), Vec::new()),
            GroupLoadState::Ready(_) => {
                let opts = filtered_live
                    .iter()
                    .map(|item| live_item_to_option(item, &mut next_idx))
                    .collect();
                (false, None, opts)
            }
            GroupLoadState::Idle => (false, None, Vec::new()),
        };
        if loading || error.is_some() || !options.is_empty() {
            groups.push(PaletteGroupView {
                id: "live-tv",
                label: "Live TV",
                retry_category: Some(PaletteCategory::LiveTv),
                is_recent: false,
                loading,
                error,
                options,
            });
        }
    }

    if show_music_group && !on_music_page {
        push_music_palette_section(&mut groups, normalized_query, music_state, &mut next_idx);
    }

    groups
}

fn count_media_results(
    media_state: &GroupLoadState<MediaItem>,
    live_state: &GroupLoadState<MediaItem>,
    norm_q: &str,
    dedup_live: bool,
) -> Option<usize> {
    let GroupLoadState::Ready(items) = media_state else {
        return None;
    };
    let live_ids: HashSet<String> = if dedup_live {
        match live_state {
            GroupLoadState::Ready(live_items) => {
                filter_live_channels(live_items, norm_q, SEARCH_RESULT_LIMIT)
                    .into_iter()
                    .map(|i| i.id)
                    .collect()
            }
            _ => HashSet::new(),
        }
    } else {
        HashSet::new()
    };
    let mut seen: HashSet<&str> = HashSet::new();
    let mut count = 0usize;
    for item in items {
        if !seen.insert(item.id.as_str()) {
            continue;
        }
        if dedup_live && item.kind == MediaKind::LiveTv && live_ids.contains(item.id.as_str()) {
            continue;
        }
        count += 1;
        if count >= SEARCH_RESULT_LIMIT {
            break;
        }
    }
    Some(count)
}

#[allow(clippy::too_many_arguments)]
fn category_result_count(
    tab: PaletteCategory,
    active_category: PaletteCategory,
    norm_q: &str,
    media_state: &GroupLoadState<MediaItem>,
    chat_state: &GroupLoadState<ChatMessage>,
    issues_state: &GroupLoadState<IssueSummary>,
    live_state: &GroupLoadState<MediaItem>,
    music_state: &GroupLoadState<MusicItem>,
    music_allowed: bool,
) -> Option<usize> {
    if norm_q.is_empty() {
        return None;
    }
    let dedup_media_live = active_category == PaletteCategory::All;
    match tab {
        PaletteCategory::Media => {
            count_media_results(media_state, live_state, norm_q, dedup_media_live)
        }
        PaletteCategory::Chat => match chat_state {
            GroupLoadState::Ready(v) => Some(v.len().min(SEARCH_RESULT_LIMIT)),
            _ => None,
        },
        PaletteCategory::Issues => match issues_state {
            GroupLoadState::Ready(v) => Some(v.len().min(SEARCH_RESULT_LIMIT)),
            _ => None,
        },
        PaletteCategory::LiveTv => match live_state {
            GroupLoadState::Ready(v) => {
                Some(filter_live_channels(v, norm_q, SEARCH_RESULT_LIMIT).len())
            }
            _ => None,
        },
        PaletteCategory::All => {
            let m = count_media_results(media_state, live_state, norm_q, true);
            let c = match chat_state {
                GroupLoadState::Ready(v) => Some(v.len().min(SEARCH_RESULT_LIMIT)),
                _ => None,
            };
            let i = match issues_state {
                GroupLoadState::Ready(v) => Some(v.len().min(SEARCH_RESULT_LIMIT)),
                _ => None,
            };
            let l = match live_state {
                GroupLoadState::Ready(v) => {
                    Some(filter_live_channels(v, norm_q, SEARCH_RESULT_LIMIT).len())
                }
                _ => None,
            };
            let mu = if music_allowed {
                match music_state {
                    GroupLoadState::Ready(v) => Some(v.len().min(SEARCH_RESULT_LIMIT)),
                    _ => None,
                }
            } else {
                None
            };
            if m.is_none() && c.is_none() && i.is_none() && l.is_none() && mu.is_none() {
                None
            } else {
                Some(
                    m.unwrap_or(0)
                        + c.unwrap_or(0)
                        + i.unwrap_or(0)
                        + l.unwrap_or(0)
                        + mu.unwrap_or(0),
                )
            }
        }
    }
}

fn active_html_element() -> Option<web_sys::HtmlElement> {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element())
        .and_then(|el| el.dyn_into::<web_sys::HtmlElement>().ok())
}

fn restore_previous_focus(prev: StoredValue<Option<web_sys::HtmlElement>, LocalStorage>) {
    let saved = prev.try_get_value().flatten();
    let _ = prev.try_set_value(None);
    if let Some(el) = saved {
        let is_body = el.tag_name().eq_ignore_ascii_case("BODY");
        if !is_body && el.is_connected() {
            let _ = el.focus();
            return;
        }
    }
    focus_by_id(PALETTE_TRIGGER_ID);
}

fn scroll_option_into_view(idx: usize) {
    let id = format!("mh-palette-opt-{idx}");
    if let Some(el) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id(&id))
    {
        let opts = web_sys::ScrollIntoViewOptions::new();
        opts.set_block(web_sys::ScrollLogicalPosition::Nearest);
        el.scroll_into_view_with_scroll_into_view_options(&opts);
    }
}

#[component]
fn PaletteThumb(url: Option<String>, icon: IconName) -> impl IntoView {
    let img_failed = RwSignal::new(false);
    view! {
        <span class="mh-palette-thumb" aria-hidden="true">
            {move || match (&url, img_failed.get()) {
                (Some(src), false) => view! {
                    <img
                        class="mh-palette-thumb-img"
                        src=src.clone()
                        alt=""
                        loading="lazy"
                        on:error=move |_| img_failed.set(true)
                    />
                }
                .into_any(),
                _ => view! { <Icon name=icon class="af-icon--sm" /> }.into_any(),
            }}
        </span>
    }
}

#[component]
pub fn CommandPaletteTrigger(open: RwSignal<bool>) -> impl IntoView {
    let ctx = crate::app();
    let shortcut = detect_shortcut_hint();
    let aria_label = format!("Search McHub ({shortcut})");
    let title = format!("Search movies, live TV, chat, and problems ({shortcut})");

    view! {
        <button
            id=PALETTE_TRIGGER_ID
            type="button"
            class="af-header-palette-btn"
            aria-haspopup="dialog"
            aria-expanded=move || open.get().to_string()
            aria-keyshortcuts="Control+K Meta+K"
            aria-label=aria_label
            title=title
            on:click=move |_| {
                let _ = ctx.notif_popover_open.try_set(false);
                open.set(true);
            }
        >
            <Icon name=IconName::Search class="af-icon--sm" />
            <span class="af-header-btn-label">"Search"</span>
            <kbd class="af-v2-kbd af-header-palette-kbd" aria-hidden="true">
                {shortcut}
            </kbd>
        </button>
    }
}

#[component]
pub fn CommandPalette(open: RwSignal<bool>) -> impl IntoView {
    let ctx = crate::app();
    let music = crate::music::music_ctx();

    let query = RwSignal::new(String::new());
    let category = RwSignal::new(PaletteCategory::All);
    let active_index = RwSignal::new(Some(0usize));
    let recents = RwSignal::new(load_recents());

    let music_allowed = Memo::new(move |_| {
        ctx.session
            .with(|s| s.as_ref().is_some_and(|sess| sess.music.allowed))
    });
    let on_music_page = Memo::new(move |_| ctx.path.with(|p| crate::music::is_music_path(p)));

    let media_state = RwSignal::new(GroupLoadState::<MediaItem>::Idle);
    let chat_state = RwSignal::new(GroupLoadState::<ChatMessage>::Idle);
    let issues_state = RwSignal::new(GroupLoadState::<IssueSummary>::Idle);
    let live_state = RwSignal::new(GroupLoadState::<MediaItem>::Idle);
    let music_state = RwSignal::new(GroupLoadState::<MusicItem>::Idle);

    let media_fetched_q = RwSignal::new(None::<String>);
    let chat_fetched_q = RwSignal::new(None::<String>);
    let issues_fetched_q = RwSignal::new(None::<String>);
    let music_fetched_q = RwSignal::new(None::<String>);
    let media_inflight_q = RwSignal::new(None::<String>);
    let chat_inflight_q = RwSignal::new(None::<String>);
    let issues_inflight_q = RwSignal::new(None::<String>);
    let music_inflight_q = RwSignal::new(None::<String>);
    let debouncing = RwSignal::new(false);

    let open_seq = RwSignal::new(0u64);
    let debounce_seq = RwSignal::new(0u64);
    let media_seq = RwSignal::new(0u64);
    let chat_seq = RwSignal::new(0u64);
    let issues_seq = RwSignal::new(0u64);
    let live_seq = RwSignal::new(0u64);
    let music_seq = RwSignal::new(0u64);

    let media_canceler = StoredValue::new_local(RequestCanceler::new());
    let chat_canceler = StoredValue::new_local(RequestCanceler::new());
    let issues_canceler = StoredValue::new_local(RequestCanceler::new());
    let live_canceler = StoredValue::new_local(RequestCanceler::new());
    let music_canceler = StoredValue::new_local(RequestCanceler::new());

    let dialog_ref = NodeRef::<leptos::html::Div>::new();
    let input_ref = NodeRef::<leptos::html::Input>::new();
    let backdrop_pressed = StoredValue::new(false);
    let previous_focus = StoredValue::new_local(None::<web_sys::HtmlElement>);
    let suppress_focus_restore = StoredValue::new(false);
    let last_pointer_pos = StoredValue::new(None::<(i32, i32)>);

    let abort_query_requests = move || {
        media_canceler.with_value(RequestCanceler::abort);
        chat_canceler.with_value(RequestCanceler::abort);
        issues_canceler.with_value(RequestCanceler::abort);
        music_canceler.with_value(RequestCanceler::abort);
        let _ = media_inflight_q.try_set(None);
        let _ = chat_inflight_q.try_set(None);
        let _ = issues_inflight_q.try_set(None);
        let _ = music_inflight_q.try_set(None);
        if media_state.with_untracked(|s| matches!(s, GroupLoadState::Loading)) {
            let _ = media_state.try_set(GroupLoadState::Idle);
        }
        if chat_state.with_untracked(|s| matches!(s, GroupLoadState::Loading)) {
            let _ = chat_state.try_set(GroupLoadState::Idle);
        }
        if issues_state.with_untracked(|s| matches!(s, GroupLoadState::Loading)) {
            let _ = issues_state.try_set(GroupLoadState::Idle);
        }
        if music_state.with_untracked(|s| matches!(s, GroupLoadState::Loading)) {
            let _ = music_state.try_set(GroupLoadState::Idle);
        }
    };

    let abort_all_requests = move || {
        abort_query_requests();
        live_canceler.with_value(RequestCanceler::abort);
        if live_state.with_untracked(|s| matches!(s, GroupLoadState::Loading)) {
            let _ = live_state.try_set(GroupLoadState::Idle);
        }
    };

    let fetch_media = move |q: String| {
        let seq = media_seq.try_get_untracked().unwrap_or(0).wrapping_add(1);
        let _ = media_seq.try_set(seq);
        let _ = media_fetched_q.try_set(None);
        let _ = media_inflight_q.try_set(Some(q.clone()));
        let _ = media_state.try_set(GroupLoadState::Loading);
        let canceler = media_canceler.get_value();
        let url = format!(
            "/api/hub/media/search?q={}&limit={SEARCH_RESULT_LIMIT}",
            encode_uri_component(&q)
        );
        spawn_local(async move {
            let Some(outcome) = get_json_cancellable::<MediaSearchResponse>(&url, &canceler).await
            else {
                return;
            };
            if !open.try_get_untracked().unwrap_or(false)
                || media_seq.try_get_untracked() != Some(seq)
            {
                return;
            }
            let _ = media_inflight_q.try_set(None);
            match outcome {
                Ok(resp) => {
                    let jf_err = resp.jellyfin_error.filter(|msg| !msg.trim().is_empty());
                    if resp.items.is_empty() && jf_err.is_some() {
                        let _ =
                            media_state.try_set(GroupLoadState::Error(GroupError::Unavailable(
                                "Couldn't reach your media library right now.".to_string(),
                            )));
                        let _ = media_fetched_q.try_set(None);
                        return;
                    }
                    let _ = media_state.try_set(GroupLoadState::Ready(resp.items));
                    let _ = media_fetched_q.try_set(Some(q));
                }
                Err(err) => {
                    let _ = media_state.try_set(GroupLoadState::Error(classify_api_error(&err)));
                    let _ = media_fetched_q.try_set(None);
                }
            }
        });
    };

    let fetch_chat = move |q: String| {
        let seq = chat_seq.try_get_untracked().unwrap_or(0).wrapping_add(1);
        let _ = chat_seq.try_set(seq);
        let _ = chat_fetched_q.try_set(None);
        let _ = chat_inflight_q.try_set(Some(q.clone()));
        let _ = chat_state.try_set(GroupLoadState::Loading);
        let canceler = chat_canceler.get_value();
        let url = format!(
            "/api/hub/chat/search?q={}&limit={SEARCH_RESULT_LIMIT}",
            encode_uri_component(&q)
        );
        spawn_local(async move {
            let Some(outcome) = get_json_cancellable::<ChatSearchResponse>(&url, &canceler).await
            else {
                return;
            };
            if !open.try_get_untracked().unwrap_or(false)
                || chat_seq.try_get_untracked() != Some(seq)
            {
                return;
            }
            let _ = chat_inflight_q.try_set(None);
            match outcome {
                Ok(resp) => {
                    let _ = chat_state.try_set(GroupLoadState::Ready(resp.messages));
                    let _ = chat_fetched_q.try_set(Some(q));
                }
                Err(err) => {
                    let _ = chat_state.try_set(GroupLoadState::Error(classify_api_error(&err)));
                    let _ = chat_fetched_q.try_set(None);
                }
            }
        });
    };

    let fetch_issues = move |q: String| {
        let seq = issues_seq.try_get_untracked().unwrap_or(0).wrapping_add(1);
        let _ = issues_seq.try_set(seq);
        let _ = issues_fetched_q.try_set(None);
        let _ = issues_inflight_q.try_set(Some(q.clone()));
        let _ = issues_state.try_set(GroupLoadState::Loading);
        let canceler = issues_canceler.get_value();
        let url = format!(
            "/api/hub/issues?q={}&limit={SEARCH_RESULT_LIMIT}",
            encode_uri_component(&q)
        );
        spawn_local(async move {
            let Some(outcome) = get_json_cancellable::<IssueListResponse>(&url, &canceler).await
            else {
                return;
            };
            if !open.try_get_untracked().unwrap_or(false)
                || issues_seq.try_get_untracked() != Some(seq)
            {
                return;
            }
            let _ = issues_inflight_q.try_set(None);
            match outcome {
                Ok(resp) => {
                    let _ = issues_state.try_set(GroupLoadState::Ready(resp.issues));
                    let _ = issues_fetched_q.try_set(Some(q));
                }
                Err(err) => {
                    let _ = issues_state.try_set(GroupLoadState::Error(classify_api_error(&err)));
                    let _ = issues_fetched_q.try_set(None);
                }
            }
        });
    };

    let fetch_music = move |q: String| {
        if !music_allowed.try_get_untracked().unwrap_or(false) {
            return;
        }
        let seq = music_seq.try_get_untracked().unwrap_or(0).wrapping_add(1);
        let _ = music_seq.try_set(seq);
        let _ = music_fetched_q.try_set(None);
        let _ = music_inflight_q.try_set(Some(q.clone()));
        let _ = music_state.try_set(GroupLoadState::Loading);
        let canceler = music_canceler.get_value();
        spawn_local(async move {
            let Some(outcome) =
                crate::pages::music::search::fetch_music_palette_results(&q, &canceler).await
            else {
                return;
            };
            if !open.try_get_untracked().unwrap_or(false)
                || music_seq.try_get_untracked() != Some(seq)
            {
                return;
            }
            let _ = music_inflight_q.try_set(None);
            match outcome {
                Ok(items) => {
                    let _ = music_state.try_set(GroupLoadState::Ready(items));
                    let _ = music_fetched_q.try_set(Some(q));
                }
                Err(err) => {
                    let _ = music_state.try_set(GroupLoadState::Error(classify_api_error(&err)));
                    let _ = music_fetched_q.try_set(None);
                }
            }
        });
    };

    let ensure_live_loaded = move |force_retry: bool| {
        if !force_retry {
            let already_loaded_or_loading = live_state.with_untracked(|s| {
                matches!(s, GroupLoadState::Loading | GroupLoadState::Ready(_))
            });
            if already_loaded_or_loading {
                return;
            }
        }
        let seq = live_seq.try_get_untracked().unwrap_or(0).wrapping_add(1);
        let _ = live_seq.try_set(seq);
        let _ = live_state.try_set(GroupLoadState::Loading);
        let canceler = live_canceler.get_value();
        spawn_local(async move {
            let Some(outcome) =
                get_json_cancellable::<Vec<MediaItem>>("/api/hub/media/live", &canceler).await
            else {
                return;
            };
            if !open.try_get_untracked().unwrap_or(false)
                || live_seq.try_get_untracked() != Some(seq)
            {
                return;
            }
            match outcome {
                Ok(items) => {
                    let _ = live_state.try_set(GroupLoadState::Ready(items));
                }
                Err(err) => {
                    let _ = live_state.try_set(GroupLoadState::Error(classify_api_error(&err)));
                }
            }
        });
    };

    let dispatch_selected_sources = move |norm_q: String, cat: PaletteCategory| {
        let _ = debouncing.try_set(false);
        if norm_q.is_empty() {
            if cat == PaletteCategory::LiveTv {
                ensure_live_loaded(false);
            }
            return;
        }

        if cat.includes(PaletteCategory::Media) {
            let ready_for_q = media_state.with_untracked(|s| matches!(s, GroupLoadState::Ready(_)))
                && media_fetched_q.try_get_untracked().flatten().as_deref()
                    == Some(norm_q.as_str());
            let inflight_for_q = media_state
                .with_untracked(|s| matches!(s, GroupLoadState::Loading))
                && media_inflight_q.try_get_untracked().flatten().as_deref()
                    == Some(norm_q.as_str());
            if !ready_for_q && !inflight_for_q {
                fetch_media(norm_q.clone());
            }
        } else {
            media_canceler.with_value(RequestCanceler::abort);
            let _ = media_inflight_q.try_set(None);
            if media_state.with_untracked(|s| matches!(s, GroupLoadState::Loading)) {
                let _ = media_state.try_set(GroupLoadState::Idle);
            }
        }

        if cat.includes(PaletteCategory::Chat) {
            let ready_for_q = chat_state.with_untracked(|s| matches!(s, GroupLoadState::Ready(_)))
                && chat_fetched_q.try_get_untracked().flatten().as_deref() == Some(norm_q.as_str());
            let inflight_for_q = chat_state
                .with_untracked(|s| matches!(s, GroupLoadState::Loading))
                && chat_inflight_q.try_get_untracked().flatten().as_deref()
                    == Some(norm_q.as_str());
            if !ready_for_q && !inflight_for_q {
                fetch_chat(norm_q.clone());
            }
        } else {
            chat_canceler.with_value(RequestCanceler::abort);
            let _ = chat_inflight_q.try_set(None);
            if chat_state.with_untracked(|s| matches!(s, GroupLoadState::Loading)) {
                let _ = chat_state.try_set(GroupLoadState::Idle);
            }
        }

        if cat.includes(PaletteCategory::Issues) {
            let ready_for_q = issues_state
                .with_untracked(|s| matches!(s, GroupLoadState::Ready(_)))
                && issues_fetched_q.try_get_untracked().flatten().as_deref()
                    == Some(norm_q.as_str());
            let inflight_for_q = issues_state
                .with_untracked(|s| matches!(s, GroupLoadState::Loading))
                && issues_inflight_q.try_get_untracked().flatten().as_deref()
                    == Some(norm_q.as_str());
            if !ready_for_q && !inflight_for_q {
                fetch_issues(norm_q.clone());
            }
        } else {
            issues_canceler.with_value(RequestCanceler::abort);
            let _ = issues_inflight_q.try_set(None);
            if issues_state.with_untracked(|s| matches!(s, GroupLoadState::Loading)) {
                let _ = issues_state.try_set(GroupLoadState::Idle);
            }
        }

        if cat.includes(PaletteCategory::LiveTv) {
            ensure_live_loaded(false);
        }

        // Ask YouTube Music automatically only when the user is on a Music page.
        // Outside Music, keep the "Search Music for …" row ready without querying YTM until chosen.
        let allow_music = music_allowed.try_get_untracked().unwrap_or(false);
        let in_music = on_music_page.try_get_untracked().unwrap_or(false);
        let music_ready_for_q = music_state
            .with_untracked(|s| matches!(s, GroupLoadState::Ready(_)))
            && music_fetched_q.try_get_untracked().flatten().as_deref() == Some(norm_q.as_str());
        let music_inflight_for_q = music_state
            .with_untracked(|s| matches!(s, GroupLoadState::Loading))
            && music_inflight_q.try_get_untracked().flatten().as_deref() == Some(norm_q.as_str());
        if allow_music && in_music && cat == PaletteCategory::All {
            if !music_ready_for_q && !music_inflight_for_q {
                fetch_music(norm_q.clone());
            }
        } else if !music_ready_for_q {
            music_canceler.with_value(RequestCanceler::abort);
            let _ = music_inflight_q.try_set(None);
            let _ = music_fetched_q.try_set(None);
            let _ = music_state.try_set(GroupLoadState::Idle);
        }
    };

    let clear_search_states = move || {
        let _ = debouncing.try_set(false);
        abort_query_requests();
        let _ = media_seq.try_update(|s| *s = s.wrapping_add(1));
        let _ = chat_seq.try_update(|s| *s = s.wrapping_add(1));
        let _ = issues_seq.try_update(|s| *s = s.wrapping_add(1));
        let _ = music_seq.try_update(|s| *s = s.wrapping_add(1));
        let _ = media_state.try_set(GroupLoadState::Idle);
        let _ = chat_state.try_set(GroupLoadState::Idle);
        let _ = issues_state.try_set(GroupLoadState::Idle);
        let _ = music_state.try_set(GroupLoadState::Idle);
        let _ = media_fetched_q.try_set(None);
        let _ = chat_fetched_q.try_set(None);
        let _ = issues_fetched_q.try_set(None);
        let _ = music_fetched_q.try_set(None);
    };

    let schedule_search = move |raw: String| {
        let norm = normalize_query(&raw);
        let seq = debounce_seq
            .try_get_untracked()
            .unwrap_or(0)
            .wrapping_add(1);
        let _ = debounce_seq.try_set(seq);
        let _ = active_index.try_set(Some(0));

        if norm.is_empty() {
            clear_search_states();
            if category.try_get_untracked() == Some(PaletteCategory::LiveTv) {
                ensure_live_loaded(false);
            }
            return;
        }

        let _ = debouncing.try_set(true);
        abort_query_requests();
        spawn_local(async move {
            TimeoutFuture::new(DEBOUNCE_MS).await;
            if !open.try_get_untracked().unwrap_or(false)
                || debounce_seq.try_get_untracked() != Some(seq)
            {
                return;
            }
            let _ = debouncing.try_set(false);
            let cat = category.try_get_untracked().unwrap_or(PaletteCategory::All);
            dispatch_selected_sources(norm, cat);
        });
    };

    let run_search_now = move |raw: String, cat: PaletteCategory| {
        let norm = normalize_query(&raw);
        let _ = debounce_seq.try_update(|s| *s = s.wrapping_add(1));
        let _ = debouncing.try_set(false);
        let _ = active_index.try_set(Some(0));
        if norm.is_empty() {
            clear_search_states();
            if cat == PaletteCategory::LiveTv {
                ensure_live_loaded(false);
            }
            return;
        }
        dispatch_selected_sources(norm, cat);
    };

    let retry_group = move |cat: PaletteCategory| {
        let norm = normalize_query(&query.try_get_untracked().unwrap_or_default());
        match cat {
            PaletteCategory::Media if !norm.is_empty() => fetch_media(norm),
            PaletteCategory::Chat if !norm.is_empty() => fetch_chat(norm),
            PaletteCategory::Issues if !norm.is_empty() => fetch_issues(norm),
            PaletteCategory::LiveTv => ensure_live_loaded(true),
            _ => {}
        }
    };

    // Lifecycle effect: capture/restore focus, reset per-open state, abort stale requests.
    Effect::new(move |prev: Option<bool>| {
        let is_open = open.get();
        if is_open && prev != Some(true) {
            previous_focus.set_value(active_html_element());
            suppress_focus_restore.set_value(false);
            query.set(String::new());
            category.set(PaletteCategory::All);
            active_index.set(Some(0));
            recents.set(load_recents());
            clear_search_states();
            live_canceler.with_value(RequestCanceler::abort);
            let _ = live_seq.try_update(|s| *s = s.wrapping_add(1));
            let _ = live_state.try_set(GroupLoadState::Idle);

            let seq = open_seq.get_untracked().wrapping_add(1);
            open_seq.set(seq);
            spawn_local(async move {
                TimeoutFuture::new(0).await;
                if open_seq.try_get_untracked() != Some(seq)
                    || !open.try_get_untracked().unwrap_or(false)
                {
                    return;
                }
                if let Some(input) = input_ref.try_get_untracked().flatten() {
                    let _ = input.focus();
                } else {
                    focus_by_id(PALETTE_INPUT_ID);
                }
            });
        } else if !is_open && prev == Some(true) {
            let _ = debounce_seq.try_update(|s| *s = s.wrapping_add(1));
            let _ = debouncing.try_set(false);
            abort_all_requests();
            let _ = media_seq.try_update(|s| *s = s.wrapping_add(1));
            let _ = chat_seq.try_update(|s| *s = s.wrapping_add(1));
            let _ = issues_seq.try_update(|s| *s = s.wrapping_add(1));
            let _ = live_seq.try_update(|s| *s = s.wrapping_add(1));
            let _ = music_seq.try_update(|s| *s = s.wrapping_add(1));
            let _ = live_state.try_set(GroupLoadState::Idle);
            let _ = music_state.try_set(GroupLoadState::Idle);
            let _ = music_fetched_q.try_set(None);
            if !suppress_focus_restore.get_value() {
                restore_previous_focus(previous_focus);
            } else {
                let _ = previous_focus.try_set_value(None);
                suppress_focus_restore.set_value(false);
            }
        }
        is_open
    });

    // Global Escape fallback so closing works even if focus sits on the backdrop.
    let escape_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() == "Escape" && !ev.is_composing() && open.try_get_untracked().unwrap_or(false) {
            ev.prevent_default();
            ev.stop_propagation();
            let _ = open.try_set(false);
        }
    });
    on_cleanup(move || {
        escape_handle.remove();
        abort_all_requests();
    });

    let normalized_query = Memo::new(move |_| normalize_query(&query.get()));

    let groups_memo = Memo::new(move |_| {
        let q = normalized_query.get();
        let cat = category.get();
        let rec = recents.get();
        let allow_music = music_allowed.get();
        let in_music = on_music_page.get();
        media_state.with(|m| {
            chat_state.with(|c| {
                issues_state.with(|i| {
                    live_state.with(|l| {
                        music_state.with(|mu| {
                            build_palette_groups_with_music(
                                &q,
                                cat,
                                &rec,
                                m,
                                c,
                                i,
                                l,
                                mu,
                                allow_music,
                                in_music,
                            )
                        })
                    })
                })
            })
        })
    });

    let total_options = Memo::new(move |_| {
        groups_memo.with(|gs| gs.iter().map(|g| g.options.len()).sum::<usize>())
    });

    let any_loading = Memo::new(move |_| groups_memo.with(|gs| gs.iter().any(|g| g.loading)));

    // Keep active_index within bounds whenever the flattened options list changes.
    Effect::new(move |_| {
        let count = total_options.get();
        if count == 0 {
            if active_index.get_untracked().is_some() {
                active_index.set(None);
            }
        } else {
            let next = match active_index.get_untracked() {
                Some(idx) if idx < count => idx,
                Some(_) | None => 0,
            };
            if active_index.get_untracked() != Some(next) {
                active_index.set(Some(next));
            }
        }
    });

    let active_option_id = Memo::new(move |_| {
        let count = total_options.get();
        active_index
            .get()
            .filter(|&idx| idx < count)
            .map(|idx| format!("mh-palette-opt-{idx}"))
    });

    let persist_recent = move |entry: RecentPaletteEntry| {
        let updated = recents.with_untracked(|cur| record_recent_entry(cur, entry));
        save_recents(&updated);
        let _ = recents.try_set(updated);
    };

    let activate_option = move |opt: PaletteOption| match opt.action {
        PaletteAction::Navigate {
            path,
            label,
            subtitle,
            category: item_cat,
        } => {
            let safe_path = if is_safe_palette_path(&path) {
                path
            } else {
                "/".to_string()
            };
            let current_q = normalized_query.get_untracked();
            if current_q.chars().count() >= 2 && !current_q.eq_ignore_ascii_case(&label) {
                let active_cat = category.get_untracked();
                persist_recent(RecentPaletteEntry::Search {
                    query: current_q,
                    category: (active_cat != PaletteCategory::All)
                        .then(|| active_cat.as_str().to_string()),
                });
            }
            persist_recent(RecentPaletteEntry::Navigate {
                label,
                subtitle,
                path: safe_path.clone(),
                category: item_cat,
            });
            suppress_focus_restore.set_value(true);
            open.set(false);
            ctx.navigate(&safe_path);
        }
        PaletteAction::OpenQuickConnect => {
            persist_recent(RecentPaletteEntry::QuickConnect {
                label: "Connect a TV".to_string(),
            });
            suppress_focus_restore.set_value(true);
            open.set(false);
            // Move focus to the persistent header button before opening Quick Connect so
            // closing Quick Connect restores focus to a connected element.
            focus_by_id(PALETTE_TRIGGER_ID);
            ctx.quick_connect_open.set(true);
        }
        PaletteAction::RunRecentSearch {
            query: recent_q,
            category: recent_cat,
        } => {
            category.set(recent_cat);
            query.set(recent_q.clone());
            run_search_now(recent_q, recent_cat);
            if let Some(input) = input_ref.get_untracked() {
                let _ = input.focus();
            }
        }
        PaletteAction::SearchMusic { query: mq } => {
            let norm = normalize_query(&mq);
            if !norm.is_empty() {
                fetch_music(norm);
            }
            if let Some(input) = input_ref.get_untracked() {
                let _ = input.focus();
            }
        }
        PaletteAction::PlayMusicTrack { track } => {
            let current_q = normalized_query.get_untracked();
            if current_q.chars().count() >= 2 && !current_q.eq_ignore_ascii_case(&track.title) {
                let active_cat = category.get_untracked();
                persist_recent(RecentPaletteEntry::Search {
                    query: current_q,
                    category: (active_cat != PaletteCategory::All)
                        .then(|| active_cat.as_str().to_string()),
                });
            }
            if track.state.unavailable {
                let path = format!("/music/track/{}", encode_uri_component(&track.track_ref));
                suppress_focus_restore.set_value(true);
                open.set(false);
                ctx.navigate(&path);
            } else {
                if let Some(m) = music {
                    m.play_now(vec![*track], 0, "palette");
                }
                suppress_focus_restore.set_value(true);
                open.set(false);
            }
        }
    };

    let activate_current_option = move || {
        let Some(idx) = active_index.get_untracked() else {
            return;
        };
        let target = groups_memo.with_untracked(|gs| {
            gs.iter()
                .flat_map(|g| g.options.iter())
                .find(|opt| opt.flat_index == idx)
                .cloned()
        });
        if let Some(opt) = target {
            activate_option(opt);
        }
    };

    let on_dialog_keydown = move |ev: web_sys::KeyboardEvent| {
        if ev.is_composing() {
            return;
        }
        let key = ev.key();
        if key == "Escape" {
            ev.prevent_default();
            ev.stop_propagation();
            open.set(false);
            return;
        }
        if key == "Tab" {
            if let Some(el) = dialog_ref.get_untracked() {
                crate::dialog::trap_tab_in_element(&ev, el.as_ref());
            }
            return;
        }
        let target_is_input = ev
            .target()
            .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
            .is_some_and(|el| el.id() == PALETTE_INPUT_ID);
        let is_arrow = matches!(key.as_str(), "ArrowDown" | "ArrowUp")
            && !ev.ctrl_key()
            && !ev.meta_key()
            && !ev.alt_key()
            && !ev.shift_key();
        let is_home_end = matches!(key.as_str(), "Home" | "End")
            && !ev.meta_key()
            && !ev.alt_key()
            && !ev.shift_key()
            && (ev.ctrl_key() || !target_is_input || query.with_untracked(String::is_empty));
        if is_arrow || is_home_end {
            let count = total_options.get_untracked();
            if count > 0 {
                ev.prevent_default();
                let next = move_active_index(active_index.get_untracked(), count, &key);
                active_index.set(next);
                if let Some(idx) = next {
                    scroll_option_into_view(idx);
                }
            }
            return;
        }
        if key == "Enter" && !ev.ctrl_key() && !ev.meta_key() && !ev.alt_key() && target_is_input {
            ev.prevent_default();
            activate_current_option();
        }
    };

    let live_status_announcement = Memo::new(move |_| {
        let q = normalized_query.get();
        let error_notes: Vec<String> = groups_memo.with(|gs| {
            gs.iter()
                .filter_map(|g| {
                    g.error
                        .as_ref()
                        .map(|e| format!("{}: {}", g.label, e.message()))
                })
                .collect()
        });
        if q.is_empty() {
            return error_notes.join(" ");
        }
        if debouncing.get() || any_loading.get() {
            return format!("Searching for {q}…");
        }
        let count = total_options.get();
        if count == 0 && !error_notes.is_empty() {
            return error_notes.join(" ");
        }
        let mut msg = if count == 0 {
            format!("No results for {q}.")
        } else if count == 1 {
            format!("1 result for {q}.")
        } else {
            format!("{count} results for {q}.")
        };
        if !error_notes.is_empty() {
            msg.push(' ');
            msg.push_str(&error_notes.join(" "));
        }
        msg
    });

    view! {
        <Show when=move || open.get()>
            <div
                class="mh-backdrop mh-palette-backdrop"
                on:pointerdown=move |ev| {
                    let is_backdrop = ev.target() == ev.current_target();
                    backdrop_pressed.set_value(is_backdrop);
                }
                on:click=move |ev| {
                    if backdrop_pressed.get_value() && ev.target() == ev.current_target() {
                        open.set(false);
                    }
                    backdrop_pressed.set_value(false);
                }
            >
                <div
                    node_ref=dialog_ref
                    class="mh-modal mh-palette-dialog"
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby=PALETTE_TITLE_ID
                    on:keydown=on_dialog_keydown
                >
                    <h2 id=PALETTE_TITLE_ID class="af-sr-only">
                        "Search McHub"
                    </h2>

                    <div class="mh-palette-search-bar">
                        <span class="mh-palette-search-icon" aria-hidden="true">
                            <Icon name=IconName::Search class="af-icon--sm" />
                        </span>
                        <input
                            node_ref=input_ref
                            id=PALETTE_INPUT_ID
                            type="search"
                            class="mh-palette-input"
                            role="combobox"
                            aria-expanded="true"
                            aria-controls=PALETTE_LISTBOX_ID
                            aria-autocomplete="list"
                            aria-activedescendant=move || active_option_id.get()
                            aria-label="Search movies, shows, live TV, chat, and problems"
                            autocomplete="off"
                            autocapitalize="off"
                            spellcheck="false"
                            maxlength=MAX_SEARCH_QUERY_CHARS.to_string()
                            placeholder=move || category.get().search_placeholder()
                            prop:value=move || query.get()
                            on:input=move |ev| {
                                let val = event_target_value(&ev);
                                query.set(val.clone());
                                schedule_search(val);
                            }
                        />
                        <Show when=move || !query.with(String::is_empty)>
                            <button
                                type="button"
                                class="af-v2-btn af-v2-btn--xs mh-palette-clear-btn"
                                data-variant="ghost"
                                aria-label="Clear search"
                                on:click=move |_| {
                                    query.set(String::new());
                                    schedule_search(String::new());
                                    if let Some(input) = input_ref.get_untracked() {
                                        let _ = input.focus();
                                    }
                                }
                            >
                                "Clear"
                            </button>
                        </Show>
                        <button
                            type="button"
                            class="af-v2-icon-btn af-v2-icon-btn--sm mh-palette-close-btn"
                            data-variant="ghost"
                            aria-label="Close search"
                            title="Close (Esc)"
                            on:click=move |_| open.set(false)
                        >
                            <Icon name=IconName::X class="af-icon--sm" />
                        </button>
                    </div>

                    <div
                        class="mh-palette-chips"
                        role="group"
                        aria-label="Filter search categories"
                    >
                        {PaletteCategory::ALL_TABS
                            .into_iter()
                            .map(|tab| {
                                let is_active = move || category.get() == tab;
                                let count_memo = Memo::new(move |_| {
                                    let q = normalized_query.get();
                                    let active_cat = category.get();
                                    let allow_music = music_allowed.get();
                                    media_state.with(|m| {
                                        chat_state.with(|c| {
                                            issues_state.with(|i| {
                                                live_state.with(|l| {
                                                    music_state.with(|mu| {
                                                        category_result_count(
                                                            tab,
                                                            active_cat,
                                                            &q,
                                                            m,
                                                            c,
                                                            i,
                                                            l,
                                                            mu,
                                                            allow_music,
                                                        )
                                                    })
                                                })
                                            })
                                        })
                                    })
                                });
                                view! {
                                    <button
                                        type="button"
                                        class=move || {
                                            if is_active() {
                                                "mh-palette-chip is-active"
                                            } else {
                                                "mh-palette-chip"
                                            }
                                        }
                                        aria-pressed=move || is_active().to_string()
                                        data-empty=move || (count_memo.get() == Some(0)).then_some("true")
                                        on:click=move |_| {
                                            category.set(tab);
                                            run_search_now(query.get_untracked(), tab);
                                            if let Some(input) = input_ref.get_untracked() {
                                                let _ = input.focus();
                                            }
                                        }
                                    >
                                        <span>{tab.label()}</span>
                                        // Every tab shows its count once results are in (0 included),
                                        // so no tab reads as unloaded next to its siblings.
                                        {move || {
                                            count_memo.get().map(|n| {
                                                view! { <span class="mh-palette-chip-count">{n}</span> }
                                            })
                                        }}
                                    </button>
                                }
                            })
                            .collect_view()}
                    </div>

                    <div class="af-sr-only" aria-live="polite" aria-atomic="true">
                        {move || live_status_announcement.get()}
                    </div>

                    {move || {
                        let groups = groups_memo.get();
                        let errors: Vec<(&'static str, &'static str, GroupError, Option<PaletteCategory>)> = groups
                            .iter()
                            .filter_map(|g| {
                                g.error
                                    .as_ref()
                                    .map(|e| (g.id, g.label, e.clone(), g.retry_category))
                            })
                            .collect();
                        let has_recent = groups.iter().any(|g| g.is_recent && !g.options.is_empty());
                        if errors.is_empty() && !has_recent {
                            return None;
                        }
                        Some(view! {
                            <div class="mh-palette-aux">
                                {errors
                                    .into_iter()
                                    .map(|(gid, label, err, retry_cat)| {
                                        let tone = err.badge_tone();
                                        let badge = err.badge_label();
                                        let msg = err.message().to_string();
                                        let can_retry = retry_cat.is_some() || gid == "music";
                                        view! {
                                            <div class="mh-palette-err-row">
                                                <div class="mh-palette-err-copy">
                                                    <span class="mh-palette-err-source">{label}</span>
                                                    <Chip tone=tone xs=true>{badge}</Chip>
                                                    <span class="mh-palette-err-msg">{msg}</span>
                                                </div>
                                                {can_retry.then(|| view! {
                                                    <button
                                                        type="button"
                                                        class="mh-palette-group-action"
                                                        on:click=move |_| {
                                                            if let Some(rc) = retry_cat {
                                                                retry_group(rc);
                                                            } else if gid == "music" {
                                                                let norm = normalize_query(&query.try_get_untracked().unwrap_or_default());
                                                                if !norm.is_empty() {
                                                                    fetch_music(norm);
                                                                }
                                                            }
                                                        }
                                                    >
                                                        <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                                        <span>"Retry"</span>
                                                    </button>
                                                })}
                                            </div>
                                        }
                                    })
                                    .collect_view()}
                                {has_recent.then(|| view! {
                                    <div class="mh-palette-recent-bar">
                                        <span class="mh-palette-recent-hint">"Recent activity"</span>
                                        <button
                                            type="button"
                                            class="mh-palette-group-action"
                                            aria-label="Clear recent searches and actions"
                                            on:click=move |_| {
                                                clear_recents_storage();
                                                recents.set(Vec::new());
                                            }
                                        >
                                            "Clear recent"
                                        </button>
                                    </div>
                                })}
                            </div>
                        })
                    }}

                    <div
                        id=PALETTE_LISTBOX_ID
                        class="mh-palette-results"
                        role="listbox"
                        aria-label="Search results and quick actions"
                    >
                        {move || {
                            let q = normalized_query.get();
                            let groups = groups_memo.get();
                            let has_errors = groups.iter().any(|g| g.error.is_some());
                            let visible_groups: Vec<PaletteGroupView> = groups
                                .into_iter()
                                .filter(|g| g.loading || !g.options.is_empty())
                                .collect();
                            if !q.is_empty() && visible_groups.is_empty() {
                                if debouncing.get() {
                                    return view! {
                                        <div class="mh-palette-empty" role="presentation">
                                            <p class="mh-palette-empty-hint">"Searching…"</p>
                                        </div>
                                    }
                                    .into_any();
                                }
                                if has_errors {
                                    return ().into_any();
                                }
                                let cat_label = category.get().label();
                                let hint = if category.get() == PaletteCategory::All {
                                    format!("Nothing matched “{q}”. Try a shorter word or another category.")
                                } else {
                                    format!("Nothing matched “{q}” in {cat_label}. Try All or another word.")
                                };
                                return view! {
                                    <div class="mh-palette-empty" role="presentation">
                                        <span class="mh-palette-empty-icon" aria-hidden="true">
                                            <Icon name=IconName::Search class="af-icon--lg" />
                                        </span>
                                        <p class="mh-palette-empty-title">"No matches found"</p>
                                        <p class="mh-palette-empty-hint">{hint}</p>
                                    </div>
                                }
                                .into_any();
                            }

                            visible_groups
                                .into_iter()
                                .map(|group| {
                                    let heading_id = format!("mh-palette-group-{}", group.id);
                                    let heading_id_attr = heading_id.clone();
                                    let group_loading = group.loading;
                                    let options = group.options;
                                    view! {
                                        <div
                                            class="mh-palette-group"
                                            role="group"
                                            aria-labelledby=heading_id_attr
                                        >
                                            <div class="mh-palette-group-head" role="presentation">
                                                <span id=heading_id class="mh-palette-group-label">
                                                    {group.label}
                                                </span>
                                                {group_loading.then(|| view! {
                                                    <span class="mh-palette-group-status">
                                                        "Searching…"
                                                    </span>
                                                })}
                                            </div>

                                            {options
                                                .into_iter()
                                                .map(|opt| {
                                                    let idx = opt.flat_index;
                                                    let opt_id = format!("mh-palette-opt-{idx}");
                                                    let opt_for_click = opt.clone();
                                                    let is_selected = move || active_index.get() == Some(idx);
                                                    view! {
                                                        <button
                                                            id=opt_id
                                                            type="button"
                                                            tabindex="-1"
                                                            role="option"
                                                            aria-selected=move || is_selected().to_string()
                                                            class=move || {
                                                                if is_selected() {
                                                                    "mh-palette-option is-active"
                                                                } else {
                                                                    "mh-palette-option"
                                                                }
                                                            }
                                                            on:pointermove=move |ev| {
                                                                let pos = (ev.client_x(), ev.client_y());
                                                                if last_pointer_pos.get_value() != Some(pos) {
                                                                    last_pointer_pos.set_value(Some(pos));
                                                                    if active_index.get_untracked() != Some(idx) {
                                                                        active_index.set(Some(idx));
                                                                    }
                                                                }
                                                            }
                                                            on:mousedown=|ev| ev.prevent_default()
                                                            on:click=move |_| activate_option(opt_for_click.clone())
                                                        >
                                                            <PaletteThumb url=opt.thumb_url icon=opt.icon />
                                                            <span class="mh-palette-option-copy">
                                                                <span class="mh-palette-option-title">
                                                                    {opt.title}
                                                                </span>
                                                                <span class="mh-palette-option-sub">
                                                                    {opt.subtitle}
                                                                </span>
                                                            </span>
                                                            <span class="mh-palette-option-end">
                                                                {opt.badge.map(|(text, tone)| view! {
                                                                    <Chip tone=tone xs=true>{text}</Chip>
                                                                })}
                                                                {opt.trailing.map(|meta| view! {
                                                                    <span class="mh-palette-option-meta">{meta}</span>
                                                                })}
                                                                <span class="mh-palette-option-chevron" aria-hidden="true">
                                                                    <Icon name=IconName::ChevronRight class="af-icon--sm" />
                                                                </span>
                                                            </span>
                                                        </button>
                                                    }
                                                })
                                                .collect_view()}
                                        </div>
                                    }
                                })
                                .collect_view()
                                .into_any()
                        }}
                    </div>

                    <div class="mh-palette-foot" aria-hidden="true">
                        // Arrow keys are drawn icons: the mono font's arrow glyphs
                        // render far smaller than the "Esc" text beside them.
                        <span class="mh-palette-foot-hint">
                            <kbd class="af-v2-kbd af-v2-kbd--icon">
                                <Icon name=IconName::ArrowUp class="af-icon--xs" />
                            </kbd>
                            <kbd class="af-v2-kbd af-v2-kbd--icon">
                                <Icon name=IconName::ArrowDown class="af-icon--xs" />
                            </kbd>
                            <span>"Move"</span>
                        </span>
                        <span class="mh-palette-foot-hint">
                            <kbd class="af-v2-kbd af-v2-kbd--icon">
                                <Icon name=IconName::CornerDownLeft class="af-icon--xs" />
                            </kbd>
                            <span>"Open"</span>
                        </span>
                        <span class="mh-palette-foot-hint">
                            <kbd class="af-v2-kbd">"Esc"</kbd>
                            <span>"Close"</span>
                        </span>
                    </div>
                </div>
            </div>
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::{IssueSeverity, Platform, UserSummary};

    fn sample_user() -> UserSummary {
        UserSummary {
            id: "u-1".to_string(),
            username: "alex".to_string(),
            display_name: "Alex Rivera (Admin)".to_string(),
            is_admin: true,
            has_avatar: false,
            avatar_url: None,
        }
    }

    fn sample_media(id: &str, title: &str, kind: MediaKind) -> MediaItem {
        MediaItem {
            id: id.to_string(),
            title: title.to_string(),
            subtitle: None,
            kind,
            year: Some(2024),
            series_name: None,
            season_number: None,
            episode_number: None,
            channel_number: None,
            current_program: None,
            current_program_start: None,
            current_program_end: None,
            current_program_progress: None,
            next_program: None,
            next_program_start: None,
            runtime_minutes: Some(115),
            played_percentage: None,
            community_rating: None,
            overview: None,
            image_url: None,
            jellyfin_url: None,
        }
    }

    fn sample_live_channel(
        id: &str,
        num: Option<&str>,
        title: &str,
        program: Option<&str>,
        subtitle: Option<&str>,
    ) -> MediaItem {
        let mut item = sample_media(id, title, MediaKind::LiveTv);
        item.year = None;
        item.runtime_minutes = None;
        item.channel_number = num.map(str::to_string);
        item.current_program = program.map(str::to_string);
        item.subtitle = subtitle.map(str::to_string);
        item
    }

    fn sample_chat_message(
        id: &str,
        channel_slug: &str,
        parent_id: Option<&str>,
        body: &str,
    ) -> ChatMessage {
        ChatMessage {
            id: id.to_string(),
            channel_slug: channel_slug.to_string(),
            parent_id: parent_id.map(str::to_string),
            thread_title: None,
            author: sample_user(),
            body: body.to_string(),
            media_ref: None,
            pinned: false,
            reply_count: 0,
            last_reply_at: None,
            created_at: "2026-04-01T12:00:00Z".to_string(),
            edited_at: None,
            reactions: Vec::new(),
        }
    }

    fn sample_issue(id: &str, summary: &str, status: IssueStatus) -> IssueSummary {
        IssueSummary {
            id: id.to_string(),
            reporter: sample_user(),
            platform: Platform::AppleTv,
            platform_details: None,
            media_kind: MediaKind::Series,
            media_item_id: Some("item-9".to_string()),
            media_title: "Severance".to_string(),
            media_detail: Some("S2 E1".to_string()),
            symptom: Some("Buffering or stuttering".to_string()),
            summary: summary.to_string(),
            description: "Stutters after 10 minutes".to_string(),
            severity: IssueSeverity::Normal,
            status,
            admin_note: None,
            resolved_by: None,
            vote_count: 2,
            viewer_voted: false,
            comment_count: 1,
            has_screenshot: false,
            has_playback_snapshot: false,
            merged_into_id: None,
            created_at: "2026-04-01T12:00:00Z".to_string(),
            updated_at: "2026-04-01T12:30:00Z".to_string(),
        }
    }

    #[test]
    fn chat_hit_windows_the_message_around_a_deep_match() {
        let body = "Finally got around to watching Dune: Part Two with the Atmos track turned up.";
        assert_eq!(
            chat_body_window(body, "dune", 13),
            "…to watching Dune: Part Two with the Atmos track turned up."
        );
        // A match near the start, no match, or no query: the message stays whole.
        assert_eq!(chat_body_window(body, "finally", 13), body);
        assert_eq!(chat_body_window(body, "severance", 13), body);
        assert_eq!(chat_body_window(body, "", 13), body);
        assert_eq!(chat_body_window(body, "dune", 60), body);
    }

    #[test]
    fn normalize_query_trims_collapses_and_caps_unicode_chars() {
        assert_eq!(normalize_query("   "), "");
        assert_eq!(normalize_query("  dune\t\n part   two  "), "dune part two");

        let long = "é".repeat(MAX_SEARCH_QUERY_CHARS + 25);
        let normalized = normalize_query(&long);
        assert_eq!(normalized.chars().count(), MAX_SEARCH_QUERY_CHARS);
    }

    #[test]
    fn shortcut_hint_matches_platform_user_agent() {
        assert_eq!(
            shortcut_hint_for_user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)"),
            "⌘K"
        );
        assert_eq!(
            shortcut_hint_for_user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64)"),
            "Ctrl K"
        );
        assert_eq!(
            shortcut_hint_for_user_agent("Mozilla/5.0 (X11; Linux x86_64)"),
            "Ctrl K"
        );
    }

    #[test]
    fn deep_links_cover_media_chat_issues_and_live_tv() {
        // Media + Live TV safe vs unsafe IDs
        assert_eq!(media_deep_link("abc-123_XYZ"), "/watch/abc-123_XYZ");
        assert_eq!(live_tv_deep_link("ch_live-04"), "/watch/ch_live-04");
        assert_eq!(media_deep_link("../etc/passwd"), "/");
        assert_eq!(media_deep_link("bad/id?x=1"), "/");
        assert_eq!(media_deep_link(""), "/");

        // Chat root vs thread reply + invalid slug fallback
        assert_eq!(chat_deep_link("movies", None), "/discuss?channel=movies");
        assert_eq!(
            chat_deep_link("live-tv", Some("   ")),
            "/discuss?channel=live-tv"
        );
        assert_eq!(
            chat_deep_link("tv", Some("msg-42")),
            "/discuss?channel=tv&thread=msg-42"
        );
        assert_eq!(
            chat_deep_link("tv", Some("msg/42&x=1")),
            "/discuss?channel=tv&thread=msg%2F42%26x%3D1"
        );
        assert_eq!(chat_deep_link("BAD SLUG!", Some("msg-1")), "/discuss");

        // Issues
        assert_eq!(issue_deep_link("iss-789"), "/issues?issue=iss-789");
        assert_eq!(issue_deep_link("  "), "/issues");
        assert_eq!(issue_deep_link("a&b=c"), "/issues?issue=a%26b%3Dc");
    }

    #[test]
    fn keyboard_index_wrapping_and_bounds() {
        assert_eq!(move_active_index(None, 0, "ArrowDown"), None);
        assert_eq!(move_active_index(Some(0), 0, "ArrowUp"), None);

        // ArrowDown wraps from end -> 0
        assert_eq!(move_active_index(None, 4, "ArrowDown"), Some(0));
        assert_eq!(move_active_index(Some(0), 4, "ArrowDown"), Some(1));
        assert_eq!(move_active_index(Some(3), 4, "ArrowDown"), Some(0));

        // ArrowUp wraps from 0 -> end
        assert_eq!(move_active_index(None, 4, "ArrowUp"), Some(3));
        assert_eq!(move_active_index(Some(0), 4, "ArrowUp"), Some(3));
        assert_eq!(move_active_index(Some(2), 4, "ArrowUp"), Some(1));

        // Home & End
        assert_eq!(move_active_index(Some(2), 4, "Home"), Some(0));
        assert_eq!(move_active_index(Some(0), 4, "End"), Some(3));

        // Out-of-bounds current index clamps cleanly
        assert_eq!(move_active_index(Some(99), 3, "ArrowDown"), Some(0));
        assert_eq!(move_active_index(Some(99), 3, "ArrowUp"), Some(1));
    }

    #[test]
    fn filter_live_channels_matches_all_four_fields_and_ranks_exact_channel() {
        let channels = vec![
            sample_live_channel(
                "ch-40",
                Some("40"),
                "Movie Classic",
                Some("Casablanca"),
                Some("HD"),
            ),
            sample_live_channel(
                "ch-4",
                Some("4"),
                "Local News 4",
                Some("Evening Weather"),
                Some("NBC Affiliate"),
            ),
            sample_live_channel(
                "ch-7",
                Some("7"),
                "SportsNet",
                Some("NBA Live"),
                Some("Basketball Arena"),
            ),
        ];

        // Exact channel number "4" ranks ahead of "40"
        let num_hits = filter_live_channels(&channels, "4", 6);
        assert_eq!(num_hits.len(), 2);
        assert_eq!(num_hits[0].id, "ch-4");
        assert_eq!(num_hits[1].id, "ch-40");

        // Matches current_program
        let prog_hits = filter_live_channels(&channels, "weather", 6);
        assert_eq!(prog_hits.len(), 1);
        assert_eq!(prog_hits[0].id, "ch-4");

        // Matches subtitle + multi-token across fields
        let sub_hits = filter_live_channels(&channels, "nba arena", 6);
        assert_eq!(sub_hits.len(), 1);
        assert_eq!(sub_hits[0].id, "ch-7");
    }

    #[test]
    fn category_filtering_and_grouping_preserve_contiguous_indices_and_dedup_live() {
        let media = GroupLoadState::Ready(vec![
            sample_media("mov-1", "Dune", MediaKind::Movie),
            sample_media("mov-1", "Dune Duplicate", MediaKind::Movie),
            sample_live_channel("ch-4", Some("4"), "Dune Live", Some("Special"), None),
        ]);
        let chat = GroupLoadState::Ready(vec![
            sample_chat_message("m-1", "movies", None, "Dune looked incredible"),
            sample_chat_message("m-2", "movies", Some("m-1"), "Agreed on the sound"),
        ]);
        let issues = GroupLoadState::Ready(vec![sample_issue(
            "iss-1",
            "Dune subtitles missing",
            IssueStatus::Investigating,
        )]);
        let live = GroupLoadState::Ready(vec![sample_live_channel(
            "ch-4",
            Some("4"),
            "Dune Live",
            Some("Special"),
            None,
        )]);

        // `All` shows all 4 groups, deduplicates `mov-1` and avoids duplicating `ch-4` across Media & Live TV
        let all_groups = build_palette_groups(
            "dune",
            PaletteCategory::All,
            &[],
            &media,
            &chat,
            &issues,
            &live,
        );
        assert_eq!(
            all_groups.iter().map(|g| g.id).collect::<Vec<_>>(),
            vec!["media", "chat", "issues", "live-tv"]
        );
        assert_eq!(all_groups[0].options.len(), 1);
        assert_eq!(all_groups[1].options.len(), 2);
        assert_eq!(all_groups[2].options.len(), 1);
        assert_eq!(all_groups[3].options.len(), 1);

        // Flat indices must be strictly contiguous 0..5
        let flat: Vec<usize> = all_groups
            .iter()
            .flat_map(|g| g.options.iter().map(|o| o.flat_index))
            .collect();
        assert_eq!(flat, vec![0, 1, 2, 3, 4]);

        // Chat deep links distinguish root vs thread reply
        assert_eq!(
            all_groups[1].options[0].action,
            PaletteAction::Navigate {
                path: "/discuss?channel=movies".to_string(),
                label: "Dune looked incredible".to_string(),
                subtitle: Some("#movies · Alex Rivera".to_string()),
                category: "chat".to_string(),
            }
        );
        assert_eq!(
            all_groups[1].options[1].action,
            PaletteAction::Navigate {
                path: "/discuss?channel=movies&thread=m-1".to_string(),
                label: "Agreed on the sound".to_string(),
                subtitle: Some("#movies · Alex Rivera".to_string()),
                category: "chat".to_string(),
            }
        );

        // Single-category filter shows only that group with indices starting at 0
        let issues_only = build_palette_groups(
            "dune",
            PaletteCategory::Issues,
            &[],
            &media,
            &chat,
            &issues,
            &live,
        );
        assert_eq!(issues_only.len(), 1);
        assert_eq!(issues_only[0].id, "issues");
        assert_eq!(issues_only[0].options[0].flat_index, 0);
        assert!(PaletteCategory::Media.includes(PaletteCategory::Media));
        assert!(!PaletteCategory::Media.includes(PaletteCategory::Chat));
        assert!(!PaletteCategory::Media.includes(PaletteCategory::Issues));
        assert!(!PaletteCategory::Media.includes(PaletteCategory::LiveTv));
    }

    #[test]
    fn empty_query_shows_recents_and_all_seven_quick_actions() {
        let recents = vec![RecentPaletteEntry::Search {
            query: "severance".to_string(),
            category: None,
        }];
        let groups = build_palette_groups(
            "",
            PaletteCategory::All,
            &recents,
            &GroupLoadState::Idle,
            &GroupLoadState::Idle,
            &GroupLoadState::Idle,
            &GroupLoadState::Idle,
        );
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].id, "recent");
        assert_eq!(groups[0].options.len(), 1);
        assert_eq!(groups[1].id, "quick-actions");
        assert_eq!(groups[1].options.len(), 7);
        assert_eq!(
            groups[1].options.last().unwrap().action,
            PaletteAction::OpenQuickConnect
        );
    }

    #[test]
    fn recents_sanitize_deduplicate_and_cap() {
        let raw = r#"[
            {"kind":"navigate","label":"Bad","path":"https://evil.example","category":"media"},
            {"kind":"navigate","label":"Login","path":"/login","category":"action"},
            {"kind":"search","query":"  dune  "},
            {"kind":"search","query":"DUNE"},
            {"kind":"navigate","label":"TV Guide","path":"/epg","category":"action"}
        ]"#;
        let parsed = parse_recent_entries(raw);
        assert_eq!(parsed.len(), 2);

        let mut list = parsed;
        for i in 0..10 {
            list = record_recent_entry(
                &list,
                RecentPaletteEntry::Navigate {
                    label: format!("Item {i}"),
                    subtitle: None,
                    path: format!("/watch/item-{i}"),
                    category: "media".to_string(),
                },
            );
        }
        assert_eq!(list.len(), MAX_RECENT_ENTRIES);
    }

    #[test]
    fn group_error_classifies_429_without_breaking_other_groups() {
        let rate_err = classify_api_error(&ApiErr {
            status: 429,
            code: "too_many_requests".to_string(),
            message: "Wait 5s".to_string(),
        });
        assert!(matches!(rate_err, GroupError::RateLimited(_)));

        let groups = build_palette_groups(
            "severance",
            PaletteCategory::All,
            &[],
            &GroupLoadState::Ready(vec![sample_media("s-1", "Severance", MediaKind::Series)]),
            &GroupLoadState::Error(rate_err),
            &GroupLoadState::Idle,
            &GroupLoadState::Idle,
        );
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].id, "media");
        assert_eq!(groups[0].options.len(), 1);
        assert_eq!(groups[1].id, "chat");
        assert!(matches!(groups[1].error, Some(GroupError::RateLimited(_))));
    }

    #[test]
    fn music_quick_actions_appear_only_when_music_allowed() {
        let without_music = build_palette_groups_with_access(
            "",
            PaletteCategory::All,
            &[],
            &GroupLoadState::Idle,
            &GroupLoadState::Idle,
            &GroupLoadState::Idle,
            &GroupLoadState::Idle,
            false,
        );
        assert!(without_music[0]
            .options
            .iter()
            .all(|o| !o.title.contains("Music")));

        let with_music = build_palette_groups_with_access(
            "",
            PaletteCategory::All,
            &[],
            &GroupLoadState::Idle,
            &GroupLoadState::Idle,
            &GroupLoadState::Idle,
            &GroupLoadState::Idle,
            true,
        );
        let titles: Vec<&str> = with_music[0]
            .options
            .iter()
            .map(|o| o.title.as_str())
            .collect();
        assert!(titles.contains(&"Music"));
        assert!(titles.contains(&"Music Library"));
        assert!(titles.contains(&"Search Music"));
    }

    #[test]
    fn music_search_row_appears_off_music_pages_and_plays_songs_when_loaded() {
        let idle_off_music = build_palette_groups_with_music(
            "midnight",
            PaletteCategory::All,
            &[],
            &GroupLoadState::Ready(vec![sample_media("mov-1", "Midnight", MediaKind::Movie)]),
            &GroupLoadState::Idle,
            &GroupLoadState::Idle,
            &GroupLoadState::Idle,
            &GroupLoadState::Idle,
            true,
            false,
        );
        assert_eq!(
            idle_off_music.iter().map(|g| g.id).collect::<Vec<_>>(),
            vec!["media", "music"]
        );
        assert_eq!(idle_off_music[1].options.len(), 1);
        assert_eq!(
            idle_off_music[1].options[0].title,
            "Search Music for midnight"
        );
        assert_eq!(idle_off_music[1].options[0].flat_index, 1);
        assert_eq!(
            idle_off_music[1].options[0].action,
            PaletteAction::SearchMusic {
                query: "midnight".to_string()
            }
        );

        let track = MusicTrack {
            track_ref: "trk_demo_001".to_string(),
            title: "Beacon Over West Pier".to_string(),
            duration_ms: Some(185_000),
            ..Default::default()
        };
        let on_music = build_palette_groups_with_music(
            "midnight",
            PaletteCategory::All,
            &[],
            &GroupLoadState::Ready(vec![sample_media("mov-1", "Midnight", MediaKind::Movie)]),
            &GroupLoadState::Idle,
            &GroupLoadState::Idle,
            &GroupLoadState::Idle,
            &GroupLoadState::Ready(vec![MusicItem::Track(track.clone())]),
            true,
            true,
        );
        assert_eq!(
            on_music.iter().map(|g| g.id).collect::<Vec<_>>(),
            vec!["music", "media"]
        );
        assert_eq!(on_music[0].options.len(), 2);
        assert!(matches!(
            &on_music[0].options[0].action,
            PaletteAction::PlayMusicTrack { track: t } if t.track_ref == track.track_ref
        ));
        assert!(matches!(
            &on_music[0].options[1].action,
            PaletteAction::Navigate { path, .. } if path == "/music/search?q=midnight"
        ));
        let flat: Vec<usize> = on_music
            .iter()
            .flat_map(|g| g.options.iter().map(|o| o.flat_index))
            .collect();
        assert_eq!(flat, vec![0, 1, 2]);
    }
}
