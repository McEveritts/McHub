use std::collections::{HashMap, HashSet};

use gloo_events::EventListener;
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    is_valid_channel_slug, parse_message_segments, reaction_meta, ChannelMessagesResponse,
    ChannelSummary, ChannelsResponse, ChatMessage, EditMessageRequest, MarkChannelReadRequest,
    MarkChannelReadResponse, MediaItem, MediaKind, MediaRef, MediaSearchResponse, MessageSegment,
    PinMessageRequest, ReactionSummary, SendMessageRequest, ThreadResponse, ToggleReactionRequest,
    UserSummary, WsClientEvent, WsServerEvent, DEFAULT_CHAT_PAGE_LIMIT, MAX_CHAT_BODY_CHARS,
    MAX_CHAT_PAGE_LIMIT, MAX_SEARCH_QUERY_CHARS, MAX_THREAD_TITLE_CHARS, REACTION_CHOICES,
};
use serde::{Deserialize, Serialize};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    api_delete, api_get, api_patch, api_post, clean_display_name, copy_to_clipboard,
    current_search, encode_uri_component, event_within, fmt_date_time, fmt_day_separator,
    fmt_relative_time, fmt_short_time, focus_by_id, iso_to_ms, local_day_key, query_param,
    replace_url, search_chat_messages, ApiErr, ChatSearchResponse, RequestCanceler,
    CHAT_SEARCH_MAX_OFFSET,
};
use crate::components::{Avatar, Callout, Chip, Dot, EmptyState, MediaTagChip};
use crate::icons::{Icon, IconName};
use crate::report_modal::{ReportMessageModal, ReportMessageTarget};
use crate::Route;

/// Consecutive messages from one author within this window collapse into a
/// compact group (no repeated avatar / header).
const GROUP_WINDOW_MS: f64 = 5.0 * 60.0 * 1000.0;
/// Distance from the bottom (px) that still counts as "reading the latest".
const NEAR_BOTTOM_PX: i32 = 80;
/// Active typing protection window (ms) before incoming remote drafts overwrite the textarea.
const ACTIVE_TYPING_GUARD_MS: f64 = 2_500.0;
/// Maximum number of top-level messages rendered simultaneously in the DOM stream.
const MAX_DOM_MESSAGES: usize = 240;
/// Initial number of replies requested when opening a thread; expands on demand up to 250.
const INITIAL_THREAD_REPLY_LIMIT: usize = 50;
/// Maximum number of replies the server returns per thread request.
const MAX_THREAD_REPLY_LIMIT: usize = 250;
const TAG_MEDIA_BTN_ID: &str = "discuss-tag-media-btn";
const PICKER_SEARCH_ID: &str = "discuss-picker-search";
const RAIL_TOGGLE_BTN_ID: &str = "discuss-rail-toggle";
const CHAT_SEARCH_INPUT_ID: &str = "discuss-channel-search";
const CHAT_SEARCH_PANEL_ID: &str = "discuss-search-panel";
const CHAT_SEARCH_PAGE_SIZE: usize = 25;
const CHAT_SEARCH_MAX_RETRY_COUNTDOWN_SECS: u64 = 60;
const CHAT_SEARCH_SNIPPET_MAX_CHARS: usize = 240;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SearchScope {
    AllChannels,
    CurrentChannel,
}

impl SearchScope {
    fn channel_param(self, active_channel: &str) -> Option<&str> {
        match self {
            Self::AllChannels => None,
            Self::CurrentChannel => Some(active_channel),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ChatSearchError {
    RateLimited {
        message: String,
        retry_secs: Option<u64>,
    },
    TooLong {
        max_chars: usize,
    },
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ChatSearchPageUpdate {
    messages: Vec<ChatMessage>,
    offset: usize,
    has_more: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SearchChannelMeta {
    slug: String,
    label: String,
    icon: IconName,
    archived: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SearchHitKind {
    ChannelMessage {
        thread_title: Option<String>,
        reply_count: i64,
    },
    ThreadReply {
        parent_id: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SearchJumpTarget {
    ChannelMessage {
        channel_slug: String,
        message_id: String,
        archived: bool,
    },
    Thread {
        channel_slug: String,
        root_message_id: String,
        highlight_message_id: Option<String>,
        archived: bool,
    },
    ChannelOnly {
        channel_slug: String,
        archived: bool,
    },
}

fn extract_retry_seconds(message: &str) -> Option<u64> {
    let mut prev_lower = String::new();
    for raw in message.split_whitespace() {
        let trimmed =
            raw.trim_matches(|c: char| matches!(c, '.' | ',' | ';' | ':' | '(' | ')' | '!'));
        if let Some(num) = trimmed
            .strip_suffix('s')
            .or_else(|| trimmed.strip_suffix('S'))
        {
            if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) {
                if let Ok(secs) = num.parse::<u64>() {
                    if secs > 0 {
                        return Some(secs);
                    }
                }
            }
        }
        let lower = trimmed.to_ascii_lowercase();
        if matches!(lower.as_str(), "second" | "seconds" | "sec" | "secs") {
            if let Ok(secs) = prev_lower.parse::<u64>() {
                if secs > 0 {
                    return Some(secs);
                }
            }
        }
        prev_lower = lower;
    }
    None
}

fn classify_search_error(err: &ApiErr) -> ChatSearchError {
    if err.status == 429 || err.code == "too_many_requests" {
        let retry_secs = extract_retry_seconds(&err.message);
        let trimmed = err.message.trim();
        let message = if !trimmed.is_empty() {
            trimmed.to_string()
        } else if let Some(secs) = retry_secs {
            format!("Too many search requests. Wait {secs}s and try again.")
        } else {
            "Too many search requests. Wait a moment and try again.".to_string()
        };
        ChatSearchError::RateLimited {
            message,
            retry_secs,
        }
    } else {
        let trimmed = err.message.trim();
        let message = if trimmed.is_empty() {
            "Search failed. Try again.".to_string()
        } else {
            trimmed.to_string()
        };
        ChatSearchError::Failed(message)
    }
}

fn apply_search_page(
    existing: &[ChatMessage],
    current_offset: usize,
    resp: ChatSearchResponse,
    append: bool,
) -> ChatSearchPageUpdate {
    let incoming_len = resp.messages.len();
    let messages = if append {
        let mut merged = existing.to_vec();
        let mut seen: HashSet<String> = existing.iter().map(|m| m.id.clone()).collect();
        for msg in resp.messages {
            if seen.insert(msg.id.clone()) {
                merged.push(msg);
            }
        }
        merged
    } else {
        let mut deduped = Vec::with_capacity(incoming_len);
        let mut seen: HashSet<String> = HashSet::with_capacity(incoming_len);
        for msg in resp.messages {
            if seen.insert(msg.id.clone()) {
                deduped.push(msg);
            }
        }
        deduped
    };
    let next_offset = if append {
        current_offset
            .saturating_add(incoming_len)
            .min(CHAT_SEARCH_MAX_OFFSET)
    } else {
        incoming_len.min(CHAT_SEARCH_MAX_OFFSET)
    };
    let has_more = resp.has_more && incoming_len > 0 && next_offset < CHAT_SEARCH_MAX_OFFSET;
    ChatSearchPageUpdate {
        messages,
        offset: next_offset,
        has_more,
    }
}

fn resolve_search_channel_meta(
    slug: &str,
    active_channels: &[ChannelSummary],
    loaded_channel: Option<&ChannelSummary>,
    channels_loaded: bool,
) -> SearchChannelMeta {
    if let Some(ch) = active_channels.iter().find(|c| c.slug == slug) {
        return SearchChannelMeta {
            slug: ch.slug.clone(),
            label: channel_label(&ch.slug, &ch.name),
            icon: channel_icon(&ch.icon),
            archived: ch.is_archived(),
        };
    }
    if let Some(ch) = loaded_channel.filter(|c| c.slug == slug) {
        return SearchChannelMeta {
            slug: ch.slug.clone(),
            label: channel_label(&ch.slug, &ch.name),
            icon: channel_icon(&ch.icon),
            archived: ch.is_archived(),
        };
    }
    SearchChannelMeta {
        slug: slug.to_string(),
        label: channel_label(slug, ""),
        icon: IconName::Hash,
        archived: channels_loaded,
    }
}

fn classify_search_hit(msg: &ChatMessage) -> SearchHitKind {
    if let Some(pid) = msg
        .parent_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        SearchHitKind::ThreadReply {
            parent_id: pid.to_string(),
        }
    } else {
        SearchHitKind::ChannelMessage {
            thread_title: msg
                .thread_title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            reply_count: msg.reply_count,
        }
    }
}

fn primary_jump_target(msg: &ChatMessage, archived: bool) -> Option<SearchJumpTarget> {
    if !is_valid_channel_slug(&msg.channel_slug) || msg.id.trim().is_empty() {
        return None;
    }
    match classify_search_hit(msg) {
        SearchHitKind::ThreadReply { parent_id } => Some(SearchJumpTarget::Thread {
            channel_slug: msg.channel_slug.clone(),
            root_message_id: parent_id,
            highlight_message_id: Some(msg.id.clone()),
            archived,
        }),
        SearchHitKind::ChannelMessage { .. } => Some(SearchJumpTarget::ChannelMessage {
            channel_slug: msg.channel_slug.clone(),
            message_id: msg.id.clone(),
            archived,
        }),
    }
}

fn thread_jump_target(msg: &ChatMessage, archived: bool) -> Option<SearchJumpTarget> {
    if !is_valid_channel_slug(&msg.channel_slug) || msg.id.trim().is_empty() {
        return None;
    }
    match classify_search_hit(msg) {
        SearchHitKind::ThreadReply { parent_id } => Some(SearchJumpTarget::Thread {
            channel_slug: msg.channel_slug.clone(),
            root_message_id: parent_id,
            highlight_message_id: Some(msg.id.clone()),
            archived,
        }),
        SearchHitKind::ChannelMessage { .. } => Some(SearchJumpTarget::Thread {
            channel_slug: msg.channel_slug.clone(),
            root_message_id: msg.id.clone(),
            highlight_message_id: None,
            archived,
        }),
    }
}

fn channel_jump_target(msg: &ChatMessage, archived: bool) -> Option<SearchJumpTarget> {
    if !is_valid_channel_slug(&msg.channel_slug) {
        return None;
    }
    Some(SearchJumpTarget::ChannelOnly {
        channel_slug: msg.channel_slug.clone(),
        archived,
    })
}

/// Roving keyboard navigation step for search results.
/// Returns `Some(Some(next_idx))` to focus result `next_idx`, `Some(None)` to return focus
/// to the search input, or `None` when the key is not handled.
fn search_result_step(current: Option<usize>, len: usize, key: &str) -> Option<Option<usize>> {
    if len == 0 {
        return None;
    }
    match key {
        "ArrowDown" => match current {
            None => Some(Some(0)),
            Some(i) => Some(Some((i + 1) % len)),
        },
        "ArrowUp" => match current {
            None => Some(Some(len - 1)),
            Some(0) => Some(None),
            Some(i) => Some(Some(i - 1)),
        },
        "Home" => Some(Some(0)),
        "End" => Some(Some(len - 1)),
        _ => None,
    }
}

fn search_media_icon(kind: MediaKind) -> IconName {
    match kind {
        MediaKind::Movie => IconName::Film,
        MediaKind::Series | MediaKind::Episode => IconName::Tv,
        MediaKind::LiveTv => IconName::Radio,
        MediaKind::YouTube => IconName::Play,
        MediaKind::Music => IconName::Music,
        MediaKind::General | MediaKind::Unknown => IconName::Tag,
    }
}

fn mask_spoilers_for_snippet(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    for seg in parse_message_segments(body) {
        match seg {
            MessageSegment::Text(txt) => out.push_str(&txt),
            MessageSegment::Mention(name) => {
                out.push('@');
                out.push_str(&name);
            }
            MessageSegment::Spoiler(_) => out.push_str("[spoiler]"),
        }
    }
    out
}

fn extract_highlight_tokens(query: &str) -> Vec<String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    for ch in trimmed.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            if !tokens.contains(&cur) {
                tokens.push(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
            if tokens.len() >= 12 {
                break;
            }
        }
    }
    if !cur.is_empty() && tokens.len() < 12 && !tokens.contains(&cur) {
        tokens.push(cur);
    }
    if tokens.is_empty() {
        tokens.push(trimmed.to_lowercase());
    } else {
        tokens.sort_by(|a, b| {
            b.chars()
                .count()
                .cmp(&a.chars().count())
                .then_with(|| a.cmp(b))
        });
    }
    tokens
}

fn match_token_at_chars(chars: &[char], start: usize, token_lower: &str) -> Option<usize> {
    let mut token_iter = token_lower.chars().peekable();
    token_iter.peek()?;
    let mut idx = start;
    while token_iter.peek().is_some() {
        let ch = *chars.get(idx)?;
        for lc in ch.to_lowercase() {
            if token_iter.next() != Some(lc) {
                return None;
            }
        }
        idx += 1;
    }
    Some(idx - start)
}

fn excerpt_around_match(text: &str, query: &str, max_chars: usize) -> String {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = normalized.chars().collect();
    if chars.len() <= max_chars || max_chars < 16 {
        return normalized;
    }
    let tokens = extract_highlight_tokens(query);
    let first_hit = (0..chars.len()).find(|&idx| {
        tokens
            .iter()
            .any(|tok| match_token_at_chars(&chars, idx, tok).is_some())
    });
    let mut start = match first_hit {
        Some(pos) => pos.saturating_sub(max_chars / 3),
        None => 0,
    };
    let mut end = (start + max_chars).min(chars.len());
    start = end.saturating_sub(max_chars);

    if start > 0 {
        let limit = first_hit.unwrap_or(end).min(start + 20);
        if let Some(rel_ws) = (start..limit).find(|&i| chars[i].is_whitespace()) {
            if rel_ws + 1 < end {
                start = rel_ws + 1;
            }
        }
    }
    if end < chars.len() {
        let floor = end.saturating_sub(20).max(start);
        if let Some(rel_ws) = (floor..end).rev().find(|&i| chars[i].is_whitespace()) {
            if rel_ws > start {
                end = rel_ws;
            }
        }
    }

    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(chars[start..end].iter());
    if end < chars.len() {
        out.push('…');
    }
    out
}

fn split_highlight_spans(text: &str, query: &str) -> Vec<(String, bool)> {
    if text.is_empty() {
        return Vec::new();
    }
    let tokens = extract_highlight_tokens(query);
    if tokens.is_empty() {
        return vec![(text.to_string(), false)];
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out: Vec<(String, bool)> = Vec::new();
    let mut plain_buf = String::new();
    let mut i = 0usize;
    while i < chars.len() {
        let mut matched_len = None;
        for token in &tokens {
            if let Some(len) = match_token_at_chars(&chars, i, token) {
                matched_len = Some(len);
                break;
            }
        }
        if let Some(len) = matched_len {
            if !plain_buf.is_empty() {
                out.push((std::mem::take(&mut plain_buf), false));
            }
            let matched: String = chars[i..i + len].iter().collect();
            out.push((matched, true));
            i += len;
        } else {
            plain_buf.push(chars[i]);
            i += 1;
        }
    }
    if !plain_buf.is_empty() {
        out.push((plain_buf, false));
    }
    out
}

fn render_highlighted_text(text: &str, query: &str) -> AnyView {
    let nodes = split_highlight_spans(text, query)
        .into_iter()
        .map(|(chunk, matched)| {
            if matched {
                view! { <mark class="mh-search-mark">{chunk}</mark> }.into_any()
            } else {
                view! { <span>{chunk}</span> }.into_any()
            }
        })
        .collect_view();
    view! { <>{nodes}</> }.into_any()
}

fn format_search_count_summary(
    count: usize,
    has_more: bool,
    scope: SearchScope,
    channel_label: &str,
) -> String {
    let noun = if count == 1 && !has_more {
        "match"
    } else {
        "matches"
    };
    let count_str = if has_more {
        format!("{count}+ {noun}")
    } else {
        format!("{count} {noun}")
    };
    match scope {
        SearchScope::AllChannels => format!("{count_str} across all channels & threads"),
        SearchScope::CurrentChannel => format!("{count_str} in {channel_label}"),
    }
}

fn next_thread_limit(current: usize) -> usize {
    current
        .saturating_mul(2)
        .clamp(INITIAL_THREAD_REPLY_LIMIT, MAX_THREAD_REPLY_LIMIT)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ThreadFetchMode {
    Initial,
    LoadEarlier,
    Resync,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ThreadOpenSource {
    User,
    DeepLink,
    WorkspaceSync,
}

pub(crate) fn should_clear_stale_thread(status: u16, still_open: bool) -> bool {
    status == 404 && still_open
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                out.push(((hi << 4) | lo) as u8);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn extract_discuss_thread_id(path_and_query: &str) -> Option<String> {
    let without_hash = path_and_query
        .split_once('#')
        .map_or(path_and_query, |(b, _)| b);
    let (base, query) = without_hash.split_once('?')?;
    if base.trim_end_matches('/') != "/discuss" {
        return None;
    }
    for part in query.split('&') {
        if part.is_empty() {
            continue;
        }
        let (raw_key, raw_val) = part.split_once('=').unwrap_or((part, ""));
        if percent_decode(raw_key) == "thread" {
            let decoded = percent_decode(raw_val);
            if !decoded.trim().is_empty() {
                return Some(decoded);
            }
        }
    }
    None
}

pub(crate) fn strip_thread_query(path_and_query: &str) -> String {
    let (without_hash, hash) = match path_and_query.split_once('#') {
        Some((before, frag)) => (before, Some(frag)),
        None => (path_and_query, None),
    };
    let (base, query) = match without_hash.split_once('?') {
        Some((b, q)) => (b, q),
        None => return path_and_query.to_string(),
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|part| {
            if part.is_empty() {
                return false;
            }
            let key = part.split_once('=').map_or(*part, |(k, _)| k);
            percent_decode(key) != "thread"
        })
        .collect();
    let mut out = if kept.is_empty() {
        base.to_string()
    } else {
        format!("{base}?{}", kept.join("&"))
    };
    if let Some(frag) = hash {
        out.push('#');
        out.push_str(frag);
    }
    out
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
struct ChatComposerDraft {
    #[serde(default)]
    body: String,
    #[serde(default)]
    thread_title: String,
    #[serde(default)]
    media_ref: Option<MediaRef>,
}

impl ChatComposerDraft {
    fn is_empty(&self) -> bool {
        self.body.trim().is_empty()
            && self.thread_title.trim().is_empty()
            && self.media_ref.is_none()
    }

    /// Attaches something shared from another page. Text that was typed but not sent stays, with
    /// the shared text below it.
    fn with_shared(mut self, media_ref: MediaRef, prefill: Option<String>) -> Self {
        self.media_ref = Some(media_ref);
        if let Some(text) = prefill {
            if self.body.trim().is_empty() {
                self.body = text;
            } else if !self.body.contains(&text) {
                self.body = format!("{}\n{text}", self.body.trim_end());
            }
        }
        self
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
struct ThreadReplyDraft {
    #[serde(default)]
    body: String,
}

pub(crate) fn channel_icon(icon: &str) -> IconName {
    IconName::from_channel_icon_key(icon)
}

/// Human-readable channel name (never the raw `#slug`), respecting admin renames.
pub(crate) fn channel_label(slug: &str, name: &str) -> String {
    let trimmed = name.trim();
    if !trimmed.is_empty() {
        if slug == "tv" && trimmed == "TV Shows" {
            "TV shows".to_string()
        } else {
            trimmed.to_string()
        }
    } else {
        match slug {
            "tv" => "TV shows".to_string(),
            "movies" => "Movies".to_string(),
            "live-tv" => "Live TV".to_string(),
            _ => slug.replace('-', " "),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ChannelListState {
    Loading,
    Failed(String),
    Ready,
}

/// A list that has loaded once stays up when a later refresh fails.
fn channel_list_state(loaded: bool, error: Option<String>) -> ChannelListState {
    match error {
        _ if loaded => ChannelListState::Ready,
        Some(message) => ChannelListState::Failed(message),
        None => ChannelListState::Loading,
    }
}

/// Channel for a draft handed over from another page. Before the list has loaded there is
/// nothing to check the requested channel against, so it is taken as is.
fn draft_channel(requested: &str, channels: &[ChannelSummary], loaded: bool) -> String {
    if is_valid_channel_slug(requested) && (!loaded || channels.iter().any(|c| c.slug == requested))
    {
        return requested.to_string();
    }
    channels
        .first()
        .map(|c| c.slug.clone())
        .unwrap_or_else(|| "tv".to_string())
}

/// Whether the composer has yet to load `target`'s own draft, which replaces an attached title.
/// `drafted` is the channel whose draft it loaded last.
fn channel_draft_pending(target: &str, active: &str, drafted: Option<&str>) -> bool {
    active != target || drafted != Some(target)
}

fn media_item_to_ref(item: &MediaItem) -> MediaRef {
    MediaRef {
        item_id: Some(item.id.clone()),
        title: item.title.clone(),
        kind: item.kind,
        subtitle: item
            .subtitle
            .clone()
            .or_else(|| item.current_program.clone()),
        year: item.year,
        tmdb_id: None,
    }
}

fn format_typing_line(users: &[UserSummary]) -> Option<String> {
    match users.len() {
        0 => None,
        1 => Some(format!("{} is typing…", users[0].display_name)),
        2 => Some(format!(
            "{} and {} are typing…",
            users[0].display_name, users[1].display_name
        )),
        n => Some(format!("{n} people are typing…")),
    }
}

fn reply_count_label(n: i64) -> String {
    if n == 1 {
        "1 reply".to_string()
    } else {
        format!("{n} replies")
    }
}

#[derive(Clone, Debug)]
enum StreamRow {
    /// `anchor` is the id of the first message of the day, keeping keys unique
    /// even if an out-of-order message makes a calendar day appear twice.
    Day {
        key: i64,
        anchor: String,
        label: String,
        /// The first unread message opens this day: one combined "New" row
        /// instead of a day line stacked on an unread line.
        unread: bool,
    },
    UnreadDivider {
        anchor: String,
    },
    Msg {
        msg: Box<ChatMessage>,
        compact: bool,
    },
}

fn reactions_fingerprint(reactions: &[ReactionSummary]) -> String {
    reactions
        .iter()
        .map(|r| format!("{}:{}:{}", r.reaction, r.count, r.viewer_reacted))
        .collect::<Vec<_>>()
        .join(",")
}

impl StreamRow {
    fn key(&self) -> String {
        match self {
            StreamRow::Day {
                key,
                anchor,
                unread,
                ..
            } => format!("d:{key}:{anchor}:{unread}"),
            StreamRow::UnreadDivider { anchor } => format!("u:{anchor}"),
            StreamRow::Msg { msg, compact } => format!(
                "m:{}:{}:{}:{}:{}:{}",
                msg.id,
                msg.edited_at.as_deref().unwrap_or(""),
                msg.pinned,
                msg.reply_count,
                compact,
                reactions_fingerprint(&msg.reactions)
            ),
        }
    }
}

/// Caches parsed local day keys, epoch ms, and formatted day headers per ISO timestamp
/// so `build_rows` avoids O(N) `js_sys::Date` JS-WASM interop on every reactive update.
#[derive(Default)]
struct TimestampCache {
    parsed: HashMap<String, (Option<i64>, Option<f64>)>,
    day_labels: HashMap<i64, String>,
}

impl TimestampCache {
    fn get_or_parse(&mut self, iso: &str) -> (Option<i64>, Option<f64>) {
        if let Some(entry) = self.parsed.get(iso) {
            return *entry;
        }
        if self.parsed.len() > 2048 {
            self.parsed.clear();
            self.day_labels.clear();
        }
        let val = (local_day_key(iso), iso_to_ms(iso));
        self.parsed.insert(iso.to_string(), val);
        val
    }

    fn day_label(&mut self, day_key: i64, iso: &str) -> String {
        if let Some(label) = self.day_labels.get(&day_key) {
            return label.clone();
        }
        let label = fmt_day_separator(iso);
        self.day_labels.insert(day_key, label.clone());
        label
    }
}

/// Convert a UTF-16 code-unit offset (from `HTMLTextAreaElement::selectionStart/End`)
/// to a valid UTF-8 byte index in `s`.
fn utf16_to_byte_idx(s: &str, utf16_offset: usize) -> usize {
    let mut seen = 0usize;
    for (byte_idx, ch) in s.char_indices() {
        if seen >= utf16_offset {
            return byte_idx;
        }
        seen += ch.len_utf16();
    }
    s.len()
}

/// Interleave calendar-day separators, optional `"New"` unread divider, and
/// mark compact same-author runs. Never places `"New"` immediately above a
/// message authored by the current logged-in viewer.
fn build_rows(
    list: &[ChatMessage],
    unread_marker: Option<&(Option<String>, Option<String>)>,
    viewer_id: &str,
    ts_cache: &mut TimestampCache,
) -> Vec<StreamRow> {
    let raw_divider_index: Option<usize> = unread_marker.and_then(|(last_id, last_ts)| {
        if let Some(target_id) = last_id {
            if let Some(pos) = list.iter().position(|m| m.id == *target_id) {
                (pos + 1 < list.len()).then_some(pos + 1)
            } else if let Some(ts) = last_ts {
                list.iter()
                    .position(|m| m.created_at.as_str() > ts.as_str())
            } else {
                (!list.is_empty()).then_some(0)
            }
        } else if let Some(ts) = last_ts {
            list.iter()
                .position(|m| m.created_at.as_str() > ts.as_str())
        } else {
            (!list.is_empty()).then_some(0)
        }
    });
    let divider_index: Option<usize> = raw_divider_index.and_then(|start| {
        if viewer_id.is_empty() {
            Some(start)
        } else {
            list.get(start..)?
                .iter()
                .position(|m| m.author.id != viewer_id)
                .map(|offset| start + offset)
        }
    });

    let mut rows = Vec::with_capacity(list.len() + 5);
    let mut prev: Option<(&ChatMessage, Option<i64>, Option<f64>)> = None;
    for (idx, msg) in list.iter().enumerate() {
        let (day, ts) = ts_cache.get_or_parse(&msg.created_at);
        let new_day = match prev {
            Some((_, prev_day, _)) => prev_day != day,
            None => true,
        };
        let unread_here = divider_index == Some(idx);
        let mut unread_shown = false;
        if new_day {
            if let Some(key) = day {
                let label = ts_cache.day_label(key, &msg.created_at);
                rows.push(StreamRow::Day {
                    key,
                    anchor: msg.id.clone(),
                    label,
                    unread: unread_here,
                });
                unread_shown = unread_here;
            }
        }
        if unread_here && !unread_shown {
            rows.push(StreamRow::UnreadDivider {
                anchor: msg.id.clone(),
            });
        }
        let compact = match prev {
            Some((p, _, p_ts)) if !new_day && !unread_here => {
                p.author.id == msg.author.id
                    && !p.pinned
                    && !msg.pinned
                    && msg.thread_title.is_none()
                    && matches!((p_ts, ts), (Some(a), Some(b)) if b >= a && b - a <= GROUP_WINDOW_MS)
            }
            _ => false,
        };
        rows.push(StreamRow::Msg {
            msg: Box::new(msg.clone()),
            compact,
        });
        prev = Some((msg, day, ts));
    }
    rows
}

/// If `text` ends inside an `@username` token preceded by start-of-text or whitespace,
/// returns `(byte_index_of_at, lowercase_query)`.
fn active_mention_query(text: &str) -> Option<(usize, String)> {
    let at_idx = text.rfind('@')?;
    if at_idx > 0 {
        let prev = text[..at_idx].chars().next_back()?;
        if !prev.is_whitespace() {
            return None;
        }
    }
    let query = &text[at_idx + 1..];
    if query.len() > 32
        || !query
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    {
        return None;
    }
    Some((at_idx, query.to_ascii_lowercase()))
}

fn render_rich_body(
    msg_id: &str,
    body: &str,
    revealed_spoilers: RwSignal<HashSet<String>>,
    viewer_username: Option<&str>,
    edited_suffix: bool,
) -> AnyView {
    let segments = parse_message_segments(body);
    let viewer_lower = viewer_username.map(|u| u.to_ascii_lowercase());
    let nodes = segments
        .into_iter()
        .enumerate()
        .map(|(idx, seg)| match seg {
            MessageSegment::Text(txt) => view! { <span>{txt}</span> }.into_any(),
            MessageSegment::Mention(name) => {
                let is_self = viewer_lower
                    .as_deref()
                    .is_some_and(|v| v == name.to_ascii_lowercase());
                let cls = if is_self {
                    "mh-mention mh-mention--self"
                } else {
                    "mh-mention"
                };
                let label = format!("@{name}");
                view! { <span class=cls>{label}</span> }.into_any()
            }
            MessageSegment::Spoiler(secret) => {
                let key_cls = format!("{msg_id}:{idx}");
                let key_pressed = key_cls.clone();
                let key_aria = key_cls.clone();
                let key_title = key_cls.clone();
                let key_body = key_cls.clone();
                let key_click = key_cls.clone();
                view! {
                    <button
                        type="button"
                        class=move || {
                            if revealed_spoilers.with(|s| s.contains(&key_cls)) {
                                "mh-spoiler mh-spoiler--revealed"
                            } else {
                                "mh-spoiler"
                            }
                        }
                        aria-pressed=move || {
                            revealed_spoilers
                                .with(|s| s.contains(&key_pressed))
                                .to_string()
                        }
                        aria-label=move || {
                            if revealed_spoilers.with(|s| s.contains(&key_aria)) {
                                "Hide spoiler"
                            } else {
                                "Reveal spoiler"
                            }
                        }
                        title=move || {
                            if revealed_spoilers.with(|s| s.contains(&key_title)) {
                                "Spoiler revealed — click to hide"
                            } else {
                                "Spoiler — click to reveal"
                            }
                        }
                        on:click=move |ev| {
                            ev.stop_propagation();
                            revealed_spoilers.update(|set| {
                                if !set.remove(&key_click) {
                                    set.insert(key_click.clone());
                                }
                            });
                        }
                    >
                        {move || {
                            if revealed_spoilers.with(|s| s.contains(&key_body)) {
                                view! { <span class="mh-spoiler-secret">{secret.clone()}</span> }
                                    .into_any()
                            } else {
                                view! {
                                    <span class="mh-spoiler-cue">
                                        <Icon name=IconName::EyeOff class="af-icon--sm" />
                                        <span>"Spoiler · show"</span>
                                    </span>
                                }
                                .into_any()
                            }
                        }}
                    </button>
                }
                .into_any()
            }
        })
        .collect_view();

    view! {
        <div class="mh-msg-body">
            {nodes}
            {edited_suffix.then(|| view! { <span class="mh-msg-edited">" (edited)"</span> })}
        </div>
    }
    .into_any()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamState {
    Skeleton,
    /// Nothing to show but the error above the stream.
    Failed,
    Empty,
    List,
}

fn stream_state_for(empty: bool, loading: bool, failed: bool) -> StreamState {
    match (empty, loading, failed) {
        (false, _, _) => StreamState::List,
        (true, true, _) => StreamState::Skeleton,
        (true, false, true) => StreamState::Failed,
        (true, false, false) => StreamState::Empty,
    }
}

#[component]
pub fn DiscussPage() -> impl IntoView {
    let ctx = crate::app();

    // Shared channel/thread while this device mirrors the others; its own otherwise.
    let initial_ws = ctx.hydration_workspace_state();
    let url_channel = query_param("channel").filter(|s| is_valid_channel_slug(s));
    let url_thread = query_param("thread").filter(|s| !s.trim().is_empty());

    let initial_slug = url_channel
        .clone()
        .or_else(|| {
            is_valid_channel_slug(&initial_ws.discuss_channel)
                .then(|| initial_ws.discuss_channel.clone())
        })
        .unwrap_or_else(|| "tv".to_string());

    let initial_thread: Option<(String, ThreadOpenSource)> = url_thread
        .map(|tid| (tid, ThreadOpenSource::DeepLink))
        .or_else(|| {
            if url_channel.is_none()
                || url_channel.as_deref() == Some(initial_ws.discuss_channel.as_str())
            {
                initial_ws
                    .discuss_thread_id
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .map(|tid| (tid, ThreadOpenSource::WorkspaceSync))
            } else {
                None
            }
        });

    let channels = RwSignal::new(Vec::<ChannelSummary>::new());
    let channels_loaded = RwSignal::new(false);
    let channels_error = RwSignal::new(None::<String>);
    let channel_list =
        Memo::new(move |_| channel_list_state(channels_loaded.get(), channels_error.get()));
    let loaded_channel = RwSignal::new(None::<ChannelSummary>);
    let active_channel = RwSignal::new(initial_slug);
    let opened_via_url_channel = RwSignal::new(url_channel.is_some());
    let preserved_draft_once = RwSignal::new(None::<ChatComposerDraft>);
    let unread_divider = RwSignal::new(None::<(Option<String>, Option<String>)>);
    let pending_thread_open = RwSignal::new(initial_thread);
    let suppress_deep_link_path = RwSignal::new(None::<String>);
    let revealed_spoilers = RwSignal::new(HashSet::<String>::new());
    let reaction_picker_id = RwSignal::new(None::<String>);
    let reaction_picker_up = RwSignal::new(false);
    let mention_users = RwSignal::new(Vec::<UserSummary>::new());
    let mention_users_error = RwSignal::new(None::<String>);
    let mention_dismissed = RwSignal::new(false);
    let mention_index = RwSignal::new(0usize);
    let rail_open = RwSignal::new(false);
    let ts_cache = StoredValue::new(TimestampCache::default());

    let messages = RwSignal::new(Vec::<ChatMessage>::new());
    let pinned = RwSignal::new(Vec::<ChatMessage>::new());
    let pinned_open = RwSignal::new(false);
    let has_more = RwSignal::new(false);
    let next_before = RwSignal::new(None::<String>);
    let has_newer_truncated = RwSignal::new(false);
    let loading_messages = RwSignal::new(true);
    let loading_more = RwSignal::new(false);
    let chat_error = RwSignal::new(None::<String>);
    let has_new_messages = RwSignal::new(false);
    let highlight_msg_id = RwSignal::new(None::<String>);
    let highlight_seq = RwSignal::new(0u64);
    let pending_jump_target = RwSignal::new(None::<(String, String)>);
    let pending_reply_highlight = RwSignal::new(None::<String>);

    // Global FTS5 Chat Search state
    let search_open = RwSignal::new(false);
    let search_scope = RwSignal::new(SearchScope::AllChannels);
    let search_query = RwSignal::new(String::new());
    let search_committed_query = RwSignal::new(String::new());
    let search_committed_scope = RwSignal::new(SearchScope::AllChannels);
    let search_committed_channel = RwSignal::new(None::<String>);
    let search_results = RwSignal::new(Vec::<ChatMessage>::new());
    let search_offset = RwSignal::new(0usize);
    let search_has_more = RwSignal::new(false);
    let search_has_run = RwSignal::new(false);
    let search_loading = RwSignal::new(false);
    let search_loading_more = RwSignal::new(false);
    let search_error = RwSignal::new(None::<ChatSearchError>);
    let search_load_more_error = RwSignal::new(None::<ChatSearchError>);
    let search_retry_countdown = RwSignal::new(0u64);
    let search_retry_gen = RwSignal::new(0u64);
    let search_active_index = RwSignal::new(None::<usize>);
    let suppress_search_focus_open = RwSignal::new(false);
    let search_canceler = StoredValue::new_local(RequestCanceler::new());
    on_cleanup(move || {
        let _ = search_canceler.try_with_value(RequestCanceler::abort);
    });

    let search_seq = RwSignal::new(0u64);
    let channels_load_gen = RwSignal::new(0u64);
    let load_seq = RwSignal::new(0u64);
    let older_load_gen = RwSignal::new(0u64);

    let stream_ref = NodeRef::<leptos::html::Div>::new();
    let thread_replies_ref = NodeRef::<leptos::html::Div>::new();

    // Composer state
    let composer_body = RwSignal::new(String::new());
    let composer_thread_title = RwSignal::new(String::new());
    let show_thread_title = RwSignal::new(false);
    let composer_media = RwSignal::new(None::<MediaRef>);
    let sending = RwSignal::new(false);
    let last_typing_ms = RwSignal::new(0.0_f64);

    // Media picker popover state
    let picker_open = RwSignal::new(false);
    let picker_query = RwSignal::new(String::new());
    let picker_results = RwSignal::new(Vec::<MediaItem>::new());
    let picker_loading = RwSignal::new(false);
    let picker_error = RwSignal::new(None::<String>);
    let picker_seq = RwSignal::new(0u64);

    // Per-message overflow menu, inline edit and delete confirmation
    let menu_open_id = RwSignal::new(None::<String>);
    let menu_up = RwSignal::new(false);
    let editing_id = RwSignal::new(None::<String>);
    let editing_body = RwSignal::new(String::new());
    let editing_original = RwSignal::new(String::new());
    let saving_edit = RwSignal::new(false);
    let confirm_delete_id = RwSignal::new(None::<String>);
    // Pending moderation confirmation: (msg_id, user_id, display_name, minutes)
    let confirm_mute = RwSignal::new(None::<(String, String, String, i64)>);
    // Report message modal target
    let report_modal_target = RwSignal::new(None::<ReportMessageTarget>);
    // Recent admin timeout with one-click undo: (seq, user_id, display_name, minutes)
    let recent_mute = RwSignal::new(None::<(u64, String, String, i64)>);
    let mute_seq = RwSignal::new(0u64);

    // Typing indicators: (channel, parent_id, user, timestamp_ms)
    let typing_entries = RwSignal::new(Vec::<(String, Option<String>, UserSummary, f64)>::new());

    // Thread pane state
    let active_thread_id = RwSignal::new(None::<String>);
    let thread_root = RwSignal::new(None::<ChatMessage>);
    let thread_replies = RwSignal::new(Vec::<ChatMessage>::new());
    let thread_has_more = RwSignal::new(false);
    let thread_limit = RwSignal::new(INITIAL_THREAD_REPLY_LIMIT);
    let thread_loading = RwSignal::new(false);
    let thread_loading_more = RwSignal::new(false);
    let thread_seq = RwSignal::new(0u64);
    let reply_body = RwSignal::new(String::new());
    let reply_sending = RwSignal::new(false);

    // Multi-device live draft sync state
    let last_main_edit_ms = RwSignal::new(0.0_f64);
    let last_reply_edit_ms = RwSignal::new(0.0_f64);
    let main_draft_seq = RwSignal::new(0u64);
    let reply_draft_seq = RwSignal::new(0u64);
    let drafted_channel = RwSignal::new(None::<String>);
    let main_draft_notice = RwSignal::new(None::<(String, Option<ChatComposerDraft>)>);
    let reply_draft_notice = RwSignal::new(None::<(String, Option<String>)>);

    let viewer_id_untracked = move || {
        ctx.session
            .try_get_untracked()
            .flatten()
            .map(|s| s.user.id)
            .unwrap_or_default()
    };
    let viewer_username_untracked = move || {
        ctx.session
            .try_get_untracked()
            .flatten()
            .map(|s| s.user.username)
    };
    let viewer_is_admin = move || ctx.session.get().is_some_and(|s| s.user.is_admin);

    let sync_unread_chat_count = move || {
        // Without the list the total is unknown, not zero: leave the badge alone.
        if !channels_loaded.try_get_untracked().unwrap_or(false) {
            return;
        }
        let total = channels
            .try_with_untracked(|list| list.iter().map(|c| c.unread_count.max(0)).sum::<i64>())
            .unwrap_or(0);
        ctx.unread_chat_count.try_set(total);
    };

    let mark_channel_read = move |slug: String, last_id: Option<String>| {
        spawn_local(async move {
            let url = format!("/api/hub/chat/channels/{slug}/read");
            let req = MarkChannelReadRequest {
                last_read_message_id: last_id,
            };
            if let Ok(resp) =
                api_post::<MarkChannelReadRequest, MarkChannelReadResponse>(&url, &req).await
            {
                let _ = channels.try_update(|list| {
                    if let Some(ch) = list.iter_mut().find(|c| c.slug == resp.channel_slug) {
                        ch.unread_count = resp.unread_count;
                        ch.last_read_message_id = resp.last_read_message_id.clone();
                    }
                });
                sync_unread_chat_count();
            }
        });
    };

    let stream_near_bottom = move || {
        stream_ref
            .try_get_untracked()
            .flatten()
            .map(|el| el.scroll_height() - el.scroll_top() - el.client_height() <= NEAR_BOTTOM_PX)
            .unwrap_or(true)
    };

    let scroll_stream_bottom = move || {
        spawn_local(async move {
            TimeoutFuture::new(20).await;
            if let Some(el) = stream_ref.try_get_untracked().flatten() {
                el.set_scroll_top(el.scroll_height());
            }
            let _ = has_new_messages.try_set(false);
        });
    };

    let thread_near_bottom = move || {
        thread_replies_ref
            .try_get_untracked()
            .flatten()
            .map(|el| el.scroll_height() - el.scroll_top() - el.client_height() <= NEAR_BOTTOM_PX)
            .unwrap_or(true)
    };

    let scroll_thread_bottom = move || {
        spawn_local(async move {
            TimeoutFuture::new(20).await;
            if let Some(el) = thread_replies_ref.try_get_untracked().flatten() {
                el.set_scroll_top(el.scroll_height());
            }
        });
    };

    let scroll_and_highlight = move |msg_id: String| {
        let Some(prev_seq) = highlight_seq.try_get_untracked() else {
            return;
        };
        let seq = prev_seq.wrapping_add(1);
        let _ = highlight_seq.try_set(seq);
        spawn_local(async move {
            TimeoutFuture::new(30).await;
            if highlight_seq.try_get_untracked() != Some(seq) {
                return;
            }
            if let Some(el) = web_sys::window().and_then(|w| w.document()).and_then(|d| {
                d.get_element_by_id(&format!("chat-msg-{msg_id}"))
                    .or_else(|| d.get_element_by_id(&format!("chat-reply-{msg_id}")))
            }) {
                let opts = web_sys::ScrollIntoViewOptions::new();
                opts.set_block(web_sys::ScrollLogicalPosition::Center);
                el.scroll_into_view_with_scroll_into_view_options(&opts);
                if let Ok(html) = el.dyn_into::<web_sys::HtmlElement>() {
                    let _ = html.focus();
                }
            }
            let _ = highlight_msg_id.try_set(Some(msg_id));
            TimeoutFuture::new(1_800).await;
            if highlight_seq.try_get_untracked() == Some(seq) {
                let _ = highlight_msg_id.try_set(None);
            }
        });
    };

    let fetch_channels = move || {
        let Some(prev_gen) = channels_load_gen.try_get_untracked() else {
            return;
        };
        let token = prev_gen.wrapping_add(1);
        let _ = channels_load_gen.try_set(token);
        let _ = channels_error.try_set(None);
        spawn_local(async move {
            let res = api_get::<ChannelsResponse>("/api/hub/chat/channels").await;
            if channels_load_gen.try_get_untracked() != Some(token) {
                return;
            }
            let _ = channels_error.try_set(res.as_ref().err().map(|err| err.message.clone()));
            if let Ok(resp) = res {
                let _ = channels_loaded.try_set(true);
                if !resp.channels.is_empty() {
                    let Some(cur) = active_channel.try_get_untracked() else {
                        return;
                    };
                    let cur_in_active = resp.channels.iter().any(|c| c.slug == cur);
                    let first_slug = resp.channels[0].slug.clone();
                    let _ = channels.try_set(resp.channels);
                    sync_unread_chat_count();
                    if !cur_in_active
                        && !opened_via_url_channel.try_get_untracked().unwrap_or(false)
                    {
                        let _ = active_channel.try_set(first_slug);
                    }
                }
                if ctx
                    .online_users
                    .try_get_untracked()
                    .is_some_and(|u| u.is_empty())
                    && !resp.online.is_empty()
                {
                    let _ = ctx.online_users.try_set(resp.online);
                }
            }
        });
    };

    let fetch_mention_users = move || {
        let _ = mention_users_error.try_set(None);
        spawn_local(async move {
            match api_get::<Vec<UserSummary>>("/api/hub/chat/users").await {
                Ok(users) => {
                    let _ = mention_users.try_set(users);
                }
                Err(err) => {
                    let _ = mention_users_error.try_set(Some(err.message));
                }
            }
        });
    };

    let fetch_messages = move |slug: String, limit: i64, scroll_to_end: bool| {
        let Some(prev_seq) = load_seq.try_get_untracked() else {
            return;
        };
        let seq = prev_seq.wrapping_add(1);
        let _ = load_seq.try_set(seq);
        let _ = older_load_gen.try_update(|g| *g = g.wrapping_add(1));
        let _ = loading_messages.try_set(true);
        let _ = loading_more.try_set(false);
        let _ = chat_error.try_set(None);
        let eff_limit = limit.clamp(1, MAX_CHAT_PAGE_LIMIT);

        spawn_local(async move {
            let url = format!("/api/hub/chat/channels/{slug}/messages?limit={eff_limit}");
            let res = api_get::<ChannelMessagesResponse>(&url).await;
            if load_seq.try_get_untracked() != Some(seq)
                || active_channel.try_get_untracked().as_deref() != Some(slug.as_str())
            {
                return;
            }
            match res {
                Ok(resp) => {
                    let prev_scroll_top = if !scroll_to_end {
                        stream_ref
                            .try_get_untracked()
                            .flatten()
                            .map(|el| el.scroll_top())
                    } else {
                        None
                    };
                    let prev_newest_id = messages
                        .try_with_untracked(|list| list.last().map(|m| m.id.clone()))
                        .flatten();
                    let prev_unread = channels
                        .try_with_untracked(|list| {
                            list.iter()
                                .find(|c| c.slug == resp.channel.slug)
                                .map(|c| c.unread_count)
                        })
                        .flatten()
                        .unwrap_or(resp.channel.unread_count);
                    let had_unread = resp.channel.unread_count > 0 || prev_unread > 0;
                    if had_unread && !resp.messages.is_empty() {
                        let _ = unread_divider.try_set(Some((
                            resp.channel.last_read_message_id.clone(),
                            resp.last_read_at.clone(),
                        )));
                    } else {
                        let _ = unread_divider.try_set(None);
                    }
                    let newest_id = resp.messages.last().map(|m| m.id.clone());
                    let channel_is_archived = resp.channel.is_archived();
                    let _ = loaded_channel.try_set(Some(resp.channel.clone()));
                    let _ = channels.try_update(|list| {
                        if let Some(existing) =
                            list.iter_mut().find(|c| c.slug == resp.channel.slug)
                        {
                            *existing = resp.channel.clone();
                        }
                    });
                    sync_unread_chat_count();

                    let jump_id_for_slug = pending_jump_target
                        .try_get_untracked()
                        .flatten()
                        .filter(|(target_slug, _)| target_slug == &slug)
                        .map(|(_, mid)| mid);
                    let jump_in_window = jump_id_for_slug
                        .as_deref()
                        .is_some_and(|jid| resp.messages.iter().any(|m| m.id == jid));
                    if let Some(ref jump_id) = jump_id_for_slug {
                        let _ = pending_jump_target.try_set(None);
                        if !jump_in_window {
                            // Message predates the fetched window; open it in the thread pane
                            // once loading_messages clears so the user lands directly on it.
                            let _ = pending_thread_open
                                .try_set(Some((jump_id.clone(), ThreadOpenSource::User)));
                            ctx.show_toast("accent", "Opened older message in thread view.");
                        }
                    }

                    let _ = messages.try_set(resp.messages);
                    let _ = pinned.try_set(resp.pinned);
                    let _ = has_more.try_set(resp.has_more);
                    let _ = next_before.try_set(resp.next_before);
                    let _ = has_newer_truncated.try_set(false);
                    let _ = loading_messages.try_set(false);
                    if let Some(jump_id) = jump_id_for_slug.filter(|_| jump_in_window) {
                        scroll_and_highlight(jump_id);
                    } else if scroll_to_end {
                        scroll_stream_bottom();
                        if !channel_is_archived && !search_open.try_get_untracked().unwrap_or(false)
                        {
                            mark_channel_read(slug, newest_id);
                        }
                    } else {
                        if prev_newest_id.is_some()
                            && newest_id.is_some()
                            && prev_newest_id != newest_id
                        {
                            let _ = has_new_messages.try_set(true);
                        }
                        if let Some(saved_top) = prev_scroll_top {
                            request_animation_frame(move || {
                                if let Some(el) = stream_ref.try_get_untracked().flatten() {
                                    el.set_scroll_top(saved_top);
                                }
                            });
                        }
                    }
                }
                Err(err) => {
                    let _ = pending_jump_target.try_set(None);
                    let _ = chat_error.try_set(Some(err.message));
                    let _ = loading_messages.try_set(false);
                }
            }
        });
    };

    let load_earlier = move |_| {
        if loading_more.get_untracked() {
            return;
        }
        let Some(cursor) = next_before.get_untracked().or_else(|| {
            messages
                .with_untracked(|list| list.first().map(|m| format!("{}|{}", m.created_at, m.id)))
        }) else {
            return;
        };
        let slug = active_channel.get_untracked();
        let expected_seq = load_seq.get_untracked();
        let older_token = older_load_gen.get_untracked().wrapping_add(1);
        older_load_gen.set(older_token);
        loading_more.set(true);

        spawn_local(async move {
            let url = format!(
                "/api/hub/chat/channels/{slug}/messages?limit={DEFAULT_CHAT_PAGE_LIMIT}&before={}",
                encode_uri_component(&cursor)
            );
            let res = api_get::<ChannelMessagesResponse>(&url).await;
            if older_load_gen.try_get_untracked() != Some(older_token) {
                return;
            }
            if load_seq.try_get_untracked() != Some(expected_seq)
                || active_channel.try_get_untracked().as_deref() != Some(slug.as_str())
            {
                let _ = loading_more.try_set(false);
                return;
            }
            match res {
                Ok(resp) => {
                    // Keep the reader's place: remember geometry before prepending,
                    // then offset by the added height once the DOM has updated.
                    let (prev_height, prev_top) = stream_ref
                        .try_get_untracked()
                        .flatten()
                        .map(|el| (el.scroll_height(), el.scroll_top()))
                        .unwrap_or((0, 0));
                    let _ = has_more.try_set(resp.has_more);
                    let _ = next_before.try_set(resp.next_before);
                    let mut trimmed_tail = false;
                    let _ = messages.try_update(|existing| {
                        let mut merged = resp.messages;
                        for msg in existing.drain(..) {
                            if !merged.iter().any(|m| m.id == msg.id) {
                                merged.push(msg);
                            }
                        }
                        if merged.len() > MAX_DOM_MESSAGES {
                            merged.truncate(MAX_DOM_MESSAGES);
                            trimmed_tail = true;
                        }
                        *existing = merged;
                    });
                    if trimmed_tail {
                        let _ = has_newer_truncated.try_set(true);
                    }
                    request_animation_frame(move || {
                        if let Some(el) = stream_ref.try_get_untracked().flatten() {
                            el.set_scroll_top(prev_top + (el.scroll_height() - prev_height));
                        }
                    });
                }
                Err(err) => {
                    ctx.show_toast("bad", err.message);
                }
            }
            let _ = loading_more.try_set(false);
        });
    };

    let sync_discuss_workspace = move |slug: String, thread_id: Option<String>| {
        let label = channels
            .try_with_untracked(|list| {
                list.iter()
                    .find(|c| c.slug == slug)
                    .map(|c| channel_label(&c.slug, &c.name))
            })
            .flatten()
            .unwrap_or_else(|| channel_label(&slug, ""));
        let path = match thread_id.as_deref() {
            Some(tid) => format!(
                "/discuss?channel={slug}&thread={}",
                encode_uri_component(tid)
            ),
            None => format!("/discuss?channel={slug}"),
        };
        let summary = format!("Chat · {label}");
        let _ = ctx.workspace_state.try_update(|ws| {
            ws.discuss_channel = slug.clone();
            ws.discuss_thread_id = thread_id.clone();
            ws.last_path = path.clone();
            ws.last_activity_summary = summary.clone();
        });
        let mut patch = ctx.new_workspace_patch();
        patch.discuss_channel = Some(slug);
        patch.discuss_thread_id = Some(thread_id);
        patch.last_path = Some(path);
        patch.last_activity_summary = Some(summary);
        ctx.push_workspace_patch(patch);
    };

    let apply_main_draft = move |draft: &ChatComposerDraft| {
        composer_body.set(draft.body.clone());
        composer_thread_title.set(draft.thread_title.clone());
        show_thread_title.set(!draft.thread_title.trim().is_empty());
        composer_media.set(draft.media_ref.clone());
    };

    let hydrate_main_draft = move |slug: &str| {
        drafted_channel.set(Some(slug.to_string()));
        if let Some(preserved) = preserved_draft_once.get_untracked() {
            preserved_draft_once.set(None);
            main_draft_notice.set(None);
            apply_main_draft(&preserved);
            return;
        }
        main_draft_notice.set(None);
        let scope = format!("chat:{slug}");
        if let Some(synced) = ctx.get_synced_draft(&scope) {
            if let Ok(parsed) = serde_json::from_str::<ChatComposerDraft>(&synced.payload_json) {
                apply_main_draft(&parsed);
                if synced.updated_by_device_id != ctx.local_device_id() && !parsed.is_empty() {
                    let dev = if synced.updated_by_device_label.trim().is_empty() {
                        "another device".to_string()
                    } else {
                        synced.updated_by_device_label
                    };
                    main_draft_notice.set(Some((dev, None)));
                }
                return;
            }
        }
        composer_body.set(String::new());
        composer_thread_title.set(String::new());
        show_thread_title.set(false);
        composer_media.set(None);
    };

    let hydrate_reply_draft = move |root_id: &str| {
        reply_draft_notice.set(None);
        let scope = format!("chat:thread:{root_id}");
        if let Some(synced) = ctx.get_synced_draft(&scope) {
            if let Ok(parsed) = serde_json::from_str::<ThreadReplyDraft>(&synced.payload_json) {
                reply_body.set(parsed.body.clone());
                if synced.updated_by_device_id != ctx.local_device_id()
                    && !parsed.body.trim().is_empty()
                {
                    let dev = if synced.updated_by_device_label.trim().is_empty() {
                        "another device".to_string()
                    } else {
                        synced.updated_by_device_label
                    };
                    reply_draft_notice.set(Some((dev, None)));
                }
                return;
            }
        }
        reply_body.set(String::new());
    };

    let schedule_main_draft_push = move || {
        last_main_edit_ms.set(js_sys::Date::now());
        main_draft_notice.set(None);
        let Some(prev_seq) = main_draft_seq.try_get_untracked() else {
            return;
        };
        let seq = prev_seq.wrapping_add(1);
        main_draft_seq.set(seq);
        spawn_local(async move {
            TimeoutFuture::new(200).await;
            if main_draft_seq.try_get_untracked() != Some(seq) {
                return;
            }
            let Some(slug) = active_channel.try_get_untracked() else {
                return;
            };
            let draft = ChatComposerDraft {
                body: composer_body.try_get_untracked().unwrap_or_default(),
                thread_title: if show_thread_title.try_get_untracked().unwrap_or(false) {
                    composer_thread_title
                        .try_get_untracked()
                        .unwrap_or_default()
                } else {
                    String::new()
                },
                media_ref: composer_media.try_get_untracked().flatten(),
            };
            let scope = format!("chat:{slug}");
            if draft.is_empty() {
                ctx.clear_draft(&scope);
            } else if let Ok(json) = serde_json::to_string(&draft) {
                ctx.push_draft(&scope, json);
            }
        });
    };

    let schedule_reply_draft_push = move || {
        last_reply_edit_ms.set(js_sys::Date::now());
        reply_draft_notice.set(None);
        let Some(prev_seq) = reply_draft_seq.try_get_untracked() else {
            return;
        };
        let seq = prev_seq.wrapping_add(1);
        reply_draft_seq.set(seq);
        spawn_local(async move {
            TimeoutFuture::new(200).await;
            if reply_draft_seq.try_get_untracked() != Some(seq) {
                return;
            }
            let Some(Some(root_id)) = active_thread_id.try_get_untracked() else {
                return;
            };
            let body = reply_body.try_get_untracked().unwrap_or_default();
            let scope = format!("chat:thread:{root_id}");
            if body.trim().is_empty() {
                ctx.clear_draft(&scope);
            } else if let Ok(json) = serde_json::to_string(&ThreadReplyDraft { body }) {
                ctx.push_draft(&scope, json);
            }
        });
    };

    let clear_thread_url_param = move || {
        if ctx.route.try_get_untracked() != Some(Route::Discuss) {
            return;
        }
        if query_param("thread").is_some() {
            let current = format!("/discuss{}", current_search());
            let cleaned = strip_thread_query(&current);
            let _ = suppress_deep_link_path.try_set(Some(cleaned.clone()));
            replace_url(&cleaned);
            let _ = ctx.path.try_set(cleaned);
        }
    };

    let close_thread_inner = move |sync_ws: bool| {
        if active_thread_id.try_get_untracked().flatten().is_none() {
            return;
        }
        let _ = thread_seq.try_update(|s| *s = s.wrapping_add(1));
        active_thread_id.set(None);
        thread_has_more.set(false);
        thread_limit.set(INITIAL_THREAD_REPLY_LIMIT);
        thread_loading.set(false);
        thread_loading_more.set(false);
        reply_draft_notice.set(None);
        clear_thread_url_param();
        if sync_ws {
            sync_discuss_workspace(active_channel.get_untracked(), None);
        }
    };

    let close_thread = move || close_thread_inner(true);

    let fetch_thread = move |message_id: String,
                             limit: usize,
                             mode: ThreadFetchMode,
                             source: ThreadOpenSource| {
        let Some(prev_seq) = thread_seq.try_get_untracked() else {
            return;
        };
        let seq = prev_seq.wrapping_add(1);
        let _ = thread_seq.try_set(seq);
        let eff_limit = limit.clamp(1, MAX_THREAD_REPLY_LIMIT);
        match mode {
            ThreadFetchMode::Initial => {
                let _ = thread_loading.try_set(true);
                let _ = thread_loading_more.try_set(false);
            }
            ThreadFetchMode::LoadEarlier => {
                let _ = thread_loading_more.try_set(true);
            }
            ThreadFetchMode::Resync => {}
        }
        let was_near_bottom = mode == ThreadFetchMode::Resync && thread_near_bottom();

        spawn_local(async move {
            let url = format!(
                "/api/hub/chat/messages/{}/thread?limit={eff_limit}",
                encode_uri_component(&message_id)
            );
            let res = api_get::<ThreadResponse>(&url).await;
            if thread_seq.try_get_untracked() != Some(seq)
                || active_thread_id.try_get_untracked().flatten().as_deref()
                    != Some(message_id.as_str())
            {
                return;
            }
            match res {
                Ok(resp) => {
                    let (prev_height, prev_top) = thread_replies_ref
                        .try_get_untracked()
                        .flatten()
                        .map(|el| (el.scroll_height(), el.scroll_top()))
                        .unwrap_or((0, 0));
                    let _ = thread_root.try_set(Some(resp.root));
                    let _ = thread_replies.try_set(resp.replies);
                    let _ = thread_has_more.try_set(resp.has_more);
                    let _ = thread_limit.try_set(eff_limit);
                    let _ = thread_loading.try_set(false);
                    let _ = thread_loading_more.try_set(false);
                    match mode {
                        ThreadFetchMode::Initial => {
                            if let Some(target_reply_id) =
                                pending_reply_highlight.try_get_untracked().flatten()
                            {
                                let _ = pending_reply_highlight.try_set(None);
                                let found = thread_replies
                                    .try_with_untracked(|list| {
                                        list.iter().any(|r| r.id == target_reply_id)
                                    })
                                    .unwrap_or(false);
                                if found {
                                    scroll_and_highlight(target_reply_id);
                                } else {
                                    scroll_thread_bottom();
                                    ctx.show_toast(
                                        "accent",
                                        "That reply is earlier than the latest 250 replies in this thread.",
                                    );
                                }
                            } else {
                                scroll_thread_bottom();
                            }
                        }
                        ThreadFetchMode::LoadEarlier => {
                            request_animation_frame(move || {
                                if let Some(el) = thread_replies_ref.try_get_untracked().flatten() {
                                    el.set_scroll_top(
                                        prev_top + (el.scroll_height() - prev_height),
                                    );
                                }
                            });
                        }
                        ThreadFetchMode::Resync => {
                            if was_near_bottom {
                                scroll_thread_bottom();
                            } else {
                                request_animation_frame(move || {
                                    if let Some(el) =
                                        thread_replies_ref.try_get_untracked().flatten()
                                    {
                                        el.set_scroll_top(prev_top);
                                    }
                                });
                            }
                        }
                    }
                }
                Err(err) => {
                    let _ = pending_reply_highlight.try_set(None);
                    let _ = thread_loading.try_set(false);
                    let _ = thread_loading_more.try_set(false);
                    if should_clear_stale_thread(err.status, true) {
                        let _ = active_thread_id.try_set(None);
                        let _ = thread_root.try_set(None);
                        let _ = thread_replies.try_set(Vec::new());
                        let _ = thread_has_more.try_set(false);
                        let _ = thread_limit.try_set(INITIAL_THREAD_REPLY_LIMIT);
                        let _ = reply_draft_notice.try_set(None);
                        clear_thread_url_param();
                        if let Some(slug) = active_channel.try_get_untracked() {
                            sync_discuss_workspace(slug, None);
                        }
                        if mode != ThreadFetchMode::Resync
                            && source != ThreadOpenSource::WorkspaceSync
                        {
                            ctx.show_toast(
                                "warn",
                                "That thread was deleted or is no longer available.",
                            );
                        }
                    } else if mode != ThreadFetchMode::Resync {
                        ctx.show_toast("bad", err.message);
                    }
                }
            }
        });
    };

    let open_thread_inner = move |message_id: String, sync_ws: bool, source: ThreadOpenSource| {
        rail_open.set(false);
        menu_open_id.set(None);
        let initial_limit = if pending_reply_highlight.get_untracked().is_some() {
            MAX_THREAD_REPLY_LIMIT
        } else {
            INITIAL_THREAD_REPLY_LIMIT
        };
        active_thread_id.set(Some(message_id.clone()));
        thread_replies.set(Vec::new());
        thread_has_more.set(false);
        thread_limit.set(initial_limit);
        hydrate_reply_draft(&message_id);
        if sync_ws {
            sync_discuss_workspace(active_channel.get_untracked(), Some(message_id.clone()));
        }
        let local = messages
            .get_untracked()
            .into_iter()
            .find(|m| m.id == message_id)
            .or_else(|| {
                pinned
                    .get_untracked()
                    .into_iter()
                    .find(|m| m.id == message_id)
            });
        thread_root.set(local);

        fetch_thread(message_id, initial_limit, ThreadFetchMode::Initial, source);
    };

    let open_thread =
        move |message_id: String| open_thread_inner(message_id, true, ThreadOpenSource::User);

    let load_earlier_thread_replies = move |_| {
        if thread_loading_more.get_untracked() || thread_loading.get_untracked() {
            return;
        }
        let Some(tid) = active_thread_id.get_untracked() else {
            return;
        };
        let current = thread_limit.get_untracked();
        if current >= MAX_THREAD_REPLY_LIMIT {
            return;
        }
        let next_limit = next_thread_limit(current);
        fetch_thread(
            tid,
            next_limit,
            ThreadFetchMode::LoadEarlier,
            ThreadOpenSource::User,
        );
    };

    // ---- Global Chat FTS5 Search actions ----

    let clear_retry_countdown = move || {
        let _ = search_retry_gen.try_update(|g| *g = g.wrapping_add(1));
        let _ = search_retry_countdown.try_set(0);
    };

    let start_retry_countdown = move |secs: u64| {
        let capped = secs.clamp(1, CHAT_SEARCH_MAX_RETRY_COUNTDOWN_SECS);
        let Some(prev_gen) = search_retry_gen.try_get_untracked() else {
            return;
        };
        let token = prev_gen.wrapping_add(1);
        let _ = search_retry_gen.try_set(token);
        let _ = search_retry_countdown.try_set(capped);
        spawn_local(async move {
            let mut rem = capped;
            while rem > 0 {
                TimeoutFuture::new(1_000).await;
                if search_retry_gen.try_get_untracked() != Some(token) {
                    return;
                }
                rem -= 1;
                let _ = search_retry_countdown.try_set(rem);
            }
        });
    };

    let reset_search_results_state = move || {
        let _ = search_canceler.try_with_value(RequestCanceler::abort);
        clear_retry_countdown();
        let _ = search_results.try_set(Vec::new());
        let _ = search_offset.try_set(0);
        let _ = search_has_more.try_set(false);
        let _ = search_has_run.try_set(false);
        let _ = search_loading.try_set(false);
        let _ = search_loading_more.try_set(false);
        let _ = search_error.try_set(None);
        let _ = search_load_more_error.try_set(None);
        let _ = search_active_index.try_set(None);
        let _ = search_committed_query.try_set(String::new());
        let _ = search_committed_channel.try_set(None);
    };

    let run_chat_search = move |raw_query: String, scope: SearchScope, append: bool| {
        let Some(prev_seq) = search_seq.try_get_untracked() else {
            return;
        };
        let trimmed = raw_query.trim().to_string();
        if trimmed.is_empty() {
            let _ = search_seq.try_set(prev_seq.wrapping_add(1));
            reset_search_results_state();
            return;
        }
        if trimmed.chars().count() > MAX_SEARCH_QUERY_CHARS {
            let _ = search_seq.try_set(prev_seq.wrapping_add(1));
            let _ = search_canceler.try_with_value(RequestCanceler::abort);
            clear_retry_countdown();
            let _ = search_loading.try_set(false);
            let _ = search_loading_more.try_set(false);
            let _ = search_error.try_set(Some(ChatSearchError::TooLong {
                max_chars: MAX_SEARCH_QUERY_CHARS,
            }));
            return;
        }
        if append
            && (search_loading_more.get_untracked()
                || search_loading.get_untracked()
                || !search_has_more.get_untracked())
        {
            return;
        }

        let seq = prev_seq.wrapping_add(1);
        let _ = search_seq.try_set(seq);

        let cur_channel = active_channel.get_untracked();
        let channel_opt: Option<String> = scope.channel_param(&cur_channel).map(str::to_string);
        let offset = if append {
            search_offset.get_untracked()
        } else {
            0
        };

        clear_retry_countdown();
        if append {
            let _ = search_loading_more.try_set(true);
            let _ = search_load_more_error.try_set(None);
        } else {
            let scope_or_channel_changed = search_committed_scope.get_untracked() != scope
                || search_committed_channel.get_untracked() != channel_opt;
            if scope_or_channel_changed {
                let _ = search_results.try_set(Vec::new());
                let _ = search_offset.try_set(0);
                let _ = search_has_more.try_set(false);
                let _ = search_has_run.try_set(false);
            }
            let _ = search_loading.try_set(true);
            let _ = search_loading_more.try_set(false);
            let _ = search_error.try_set(None);
            let _ = search_load_more_error.try_set(None);
            let _ = search_active_index.try_set(None);
        }

        let canceler = search_canceler.with_value(Clone::clone);
        spawn_local(async move {
            let outcome = search_chat_messages(
                &trimmed,
                channel_opt.as_deref(),
                CHAT_SEARCH_PAGE_SIZE,
                offset,
                &canceler,
            )
            .await;
            let Some(res) = outcome else {
                return;
            };
            if search_seq.try_get_untracked() != Some(seq) {
                return;
            }
            match res {
                Ok(resp) => {
                    let existing = search_results.try_get_untracked().unwrap_or_default();
                    let base_offset = if append { offset } else { 0 };
                    let page = apply_search_page(&existing, base_offset, resp, append);
                    let _ = search_results.try_set(page.messages);
                    let _ = search_offset.try_set(page.offset);
                    let _ = search_has_more.try_set(page.has_more);
                    let _ = search_has_run.try_set(true);
                    let _ = search_committed_query.try_set(trimmed);
                    let _ = search_committed_scope.try_set(scope);
                    let _ = search_committed_channel.try_set(channel_opt);
                    let _ = search_error.try_set(None);
                    let _ = search_load_more_error.try_set(None);
                    let _ = search_loading.try_set(false);
                    let _ = search_loading_more.try_set(false);
                }
                Err(err) => {
                    let classified = classify_search_error(&err);
                    if let ChatSearchError::RateLimited {
                        retry_secs: Some(secs),
                        ..
                    } = &classified
                    {
                        start_retry_countdown(*secs);
                    }
                    if append {
                        let _ = search_load_more_error.try_set(Some(classified));
                        let _ = search_loading_more.try_set(false);
                    } else {
                        let _ = search_error.try_set(Some(classified));
                        let _ = search_loading.try_set(false);
                    }
                }
            }
        });
    };

    let clear_chat_search = move || {
        let _ = search_seq.try_update(|s| *s = s.wrapping_add(1));
        search_query.set(String::new());
        reset_search_results_state();
    };

    let open_search_panel = move || {
        search_open.set(true);
        pinned_open.set(false);
        menu_open_id.set(None);
        reaction_picker_id.set(None);
        picker_open.set(false);
        let q = search_query.get_untracked();
        let trimmed = q.trim();
        if !trimmed.is_empty() {
            let scope = search_scope.get_untracked();
            let cur_ch = active_channel.get_untracked();
            let needs_refresh = !search_has_run.get_untracked()
                || search_committed_query.get_untracked() != trimmed
                || search_committed_scope.get_untracked() != scope
                || (scope == SearchScope::CurrentChannel
                    && search_committed_channel.get_untracked().as_deref()
                        != Some(cur_ch.as_str()));
            if needs_refresh && !search_loading.get_untracked() {
                run_chat_search(q, scope, false);
            }
        }
    };

    let close_search_panel = move |restore_input_focus: bool| {
        if !search_open.try_get_untracked().unwrap_or(false) {
            return;
        }
        let _ = search_seq.try_update(|s| *s = s.wrapping_add(1));
        let _ = search_canceler.try_with_value(RequestCanceler::abort);
        let _ = search_loading.try_set(false);
        let _ = search_loading_more.try_set(false);
        let _ = search_active_index.try_set(None);
        search_open.set(false);
        if restore_input_focus {
            suppress_search_focus_open.set(true);
            focus_by_id(CHAT_SEARCH_INPUT_ID);
            spawn_local(async move {
                TimeoutFuture::new(0).await;
                let _ = suppress_search_focus_open.try_set(false);
            });
        }
    };

    let switch_search_scope = move |next_scope: SearchScope| {
        if search_scope.get_untracked() == next_scope {
            return;
        }
        search_scope.set(next_scope);
        let q = search_query.get_untracked();
        if !q.trim().is_empty() {
            run_chat_search(q, next_scope, false);
        } else {
            reset_search_results_state();
        }
    };

    let load_more_search = move || {
        let q = search_committed_query.get_untracked();
        let effective_q = if q.trim().is_empty() {
            search_query.get_untracked()
        } else {
            q
        };
        let scope = search_scope.get_untracked();
        run_chat_search(effective_q, scope, true);
    };

    let execute_search_jump = move |target: SearchJumpTarget| {
        close_search_panel(false);
        pinned_open.set(false);
        rail_open.set(false);
        menu_open_id.set(None);
        reaction_picker_id.set(None);

        match target {
            SearchJumpTarget::ChannelMessage {
                channel_slug,
                message_id,
                archived,
            } => {
                if !is_valid_channel_slug(&channel_slug) {
                    return;
                }
                if active_channel.get_untracked() == channel_slug {
                    if active_thread_id.get_untracked().as_deref() != Some(message_id.as_str()) {
                        close_thread_inner(true);
                    }
                    let in_stream =
                        messages.with_untracked(|list| list.iter().any(|m| m.id == message_id));
                    if in_stream {
                        scroll_and_highlight(message_id);
                    } else {
                        pending_jump_target.set(Some((channel_slug.clone(), message_id)));
                        fetch_messages(channel_slug, MAX_CHAT_PAGE_LIMIT, false);
                    }
                } else {
                    opened_via_url_channel.set(archived);
                    pending_thread_open.set(None);
                    pending_reply_highlight.set(None);
                    pending_jump_target.set(Some((channel_slug.clone(), message_id)));
                    active_channel.set(channel_slug.clone());
                    sync_discuss_workspace(channel_slug, None);
                }
            }
            SearchJumpTarget::Thread {
                channel_slug,
                root_message_id,
                highlight_message_id,
                archived,
            } => {
                if !is_valid_channel_slug(&channel_slug) {
                    return;
                }
                pending_reply_highlight.set(highlight_message_id);
                if active_channel.get_untracked() == channel_slug {
                    if loading_messages.get_untracked() {
                        pending_thread_open
                            .set(Some((root_message_id.clone(), ThreadOpenSource::User)));
                    } else {
                        pending_thread_open.set(None);
                        open_thread_inner(root_message_id.clone(), true, ThreadOpenSource::User);
                    }
                } else {
                    opened_via_url_channel.set(archived);
                    pending_jump_target.set(None);
                    pending_thread_open
                        .set(Some((root_message_id.clone(), ThreadOpenSource::User)));
                    active_channel.set(channel_slug.clone());
                    sync_discuss_workspace(channel_slug, Some(root_message_id));
                }
            }
            SearchJumpTarget::ChannelOnly {
                channel_slug,
                archived,
            } => {
                if !is_valid_channel_slug(&channel_slug) {
                    return;
                }
                if active_channel.get_untracked() != channel_slug {
                    opened_via_url_channel.set(archived);
                    pending_thread_open.set(None);
                    pending_reply_highlight.set(None);
                    pending_jump_target.set(None);
                    active_channel.set(channel_slug.clone());
                    sync_discuss_workspace(channel_slug, None);
                }
            }
        }
    };

    fetch_channels();
    fetch_mention_users();

    // Open thread from `?channel=...&thread=...` deep links reactively (including from Notifications)
    Effect::new(move |_| {
        if ctx.route.get() != Route::Discuss {
            return;
        }
        let path = ctx.path.get();
        if let Some(ignored) = suppress_deep_link_path.try_get_untracked().flatten() {
            let _ = suppress_deep_link_path.try_set(None);
            if ignored == path {
                return;
            }
        }
        if let Some(ch) = query_param("channel").filter(|s| is_valid_channel_slug(s)) {
            opened_via_url_channel.set(true);
            if active_channel.get_untracked() != ch {
                active_channel.set(ch);
            }
        }
        if let Some(tid) = query_param("thread").filter(|s| !s.trim().is_empty()) {
            if active_thread_id.get_untracked().as_deref() != Some(tid.as_str()) {
                if loading_messages.get_untracked() {
                    pending_thread_open.set(Some((tid, ThreadOpenSource::DeepLink)));
                } else {
                    pending_thread_open.set(None);
                    open_thread_inner(tid, true, ThreadOpenSource::DeepLink);
                }
            }
        }
    });

    // Finish pending deep-linked, search-jumped, or workspace-synced thread open once the channel finishes loading
    Effect::new(move |_| {
        if !loading_messages.get() {
            if let Some((tid, source)) = pending_thread_open.get_untracked() {
                pending_thread_open.set(None);
                open_thread_inner(tid, source == ThreadOpenSource::User, source);
            }
        }
    });

    // Watch pending draft from HomePage "Chat" buttons
    Effect::new(move |_| {
        if let Some(draft) = ctx.discuss_draft.get() {
            let target = channels.with_untracked(|list| {
                draft_channel(&draft.channel, list, channels_loaded.get_untracked())
            });
            let prefill = draft.prefill_body.filter(|b| !b.trim().is_empty());
            let active = active_channel.get_untracked();
            // Loading the channel's own draft replaces the composer after this effect, also when the
            // link has put the page on this channel already. Hand the shared draft over so it
            // survives that.
            let draft_pending = drafted_channel.with_untracked(|drafted| {
                channel_draft_pending(&target, &active, drafted.as_deref())
            });
            if draft_pending {
                let unsent = ctx
                    .get_synced_draft(&format!("chat:{target}"))
                    .and_then(|d| serde_json::from_str::<ChatComposerDraft>(&d.payload_json).ok())
                    .unwrap_or_default();
                preserved_draft_once.set(Some(unsent.with_shared(draft.media_ref, prefill)));
                if active != target {
                    active_channel.set(target);
                }
            } else {
                let unsent = ChatComposerDraft {
                    body: composer_body.get_untracked(),
                    ..Default::default()
                };
                composer_media.set(Some(draft.media_ref.clone()));
                composer_body.set(unsent.with_shared(draft.media_ref, prefill).body);
            }
            ctx.discuss_draft.set(None);
            schedule_main_draft_push();
        }
    });

    // Reload messages, hydrate channel draft & subscribe via WebSocket whenever active_channel changes
    Effect::new(move |_| {
        let slug = active_channel.get();
        let _ = older_load_gen.try_update(|g| *g = g.wrapping_add(1));
        let _ = thread_seq.try_update(|s| *s = s.wrapping_add(1));
        let _ = highlight_seq.try_update(|s| *s = s.wrapping_add(1));
        loading_more.set(false);
        thread_loading.set(false);
        unread_divider.set(None);
        reaction_picker_id.set(None);
        pinned_open.set(false);
        if pending_thread_open.get_untracked().is_none() {
            active_thread_id.set(None);
            thread_root.set(None);
            thread_replies.set(Vec::new());
            thread_has_more.set(false);
            thread_limit.set(INITIAL_THREAD_REPLY_LIMIT);
            thread_loading_more.set(false);
            reply_draft_notice.set(None);
            pending_reply_highlight.set(None);
        }
        editing_id.set(None);
        confirm_delete_id.set(None);
        confirm_mute.set(None);
        menu_open_id.set(None);
        has_new_messages.set(false);
        next_before.set(None);
        has_newer_truncated.set(false);
        let keep_jump = pending_jump_target
            .get_untracked()
            .as_ref()
            .is_some_and(|(target_slug, _)| target_slug == &slug);
        if !keep_jump {
            pending_jump_target.set(None);
        }
        highlight_msg_id.set(None);
        rail_open.set(false);
        ts_cache.update_value(|cache| {
            cache.parsed.clear();
            cache.day_labels.clear();
        });

        let had_preserved = preserved_draft_once.get_untracked().is_some();
        hydrate_main_draft(&slug);
        if had_preserved {
            schedule_main_draft_push();
        }
        ctx.send_ws(WsClientEvent::Subscribe {
            channel: slug.clone(),
        });
        let limit = if keep_jump {
            MAX_CHAT_PAGE_LIMIT
        } else {
            DEFAULT_CHAT_PAGE_LIMIT
        };
        fetch_messages(slug, limit, !keep_jump);
    });

    // Re-fetch current channel, unread counts, and any open thread on WS reconnect / 4000 resync.
    let initial_resync_epoch = ctx.resync_epoch.get_untracked();
    let last_resync_epoch = RwSignal::new(initial_resync_epoch);
    Effect::new(move |_| {
        let epoch = ctx.resync_epoch.get();
        if epoch == last_resync_epoch.get_untracked() {
            return;
        }
        last_resync_epoch.set(epoch);
        let slug = active_channel.get_untracked();
        let follow = stream_near_bottom();
        fetch_channels();
        ctx.send_ws(WsClientEvent::Subscribe {
            channel: slug.clone(),
        });
        fetch_messages(slug, DEFAULT_CHAT_PAGE_LIMIT, follow);
        if let Some(tid) = active_thread_id.get_untracked() {
            let limit = thread_limit.get_untracked();
            fetch_thread(
                tid,
                limit,
                ThreadFetchMode::Resync,
                ThreadOpenSource::WorkspaceSync,
            );
        }
    });

    // Real-time WebSocket event handling. Start from the current sequence so a
    // re-mount never replays the last historical event.
    let initial_ws_seq = ctx
        .ws_event
        .get_untracked()
        .map(|(seq, _)| seq)
        .unwrap_or(0);
    let last_ws_seq = RwSignal::new(initial_ws_seq);
    Effect::new(move |_| {
        let Some((seq, ev)) = ctx.ws_event.get() else {
            return;
        };
        if seq <= last_ws_seq.get_untracked() {
            return;
        }
        last_ws_seq.set(seq);

        match ev {
            WsServerEvent::MessageCreated { message } => {
                if message.parent_id.is_none() {
                    let is_active = message.channel_slug == active_channel.get_untracked();
                    let from_self = message.author.id == viewer_id_untracked();
                    channels.update(|list| {
                        if let Some(ch) = list.iter_mut().find(|c| c.slug == message.channel_slug) {
                            ch.message_count += 1;
                            if message.thread_title.is_some() {
                                ch.thread_count += 1;
                            }
                            ch.last_message_at = Some(message.created_at.clone());
                            if !is_active && !from_self {
                                ch.unread_count += 1;
                            }
                        }
                    });
                    if !is_active && !from_self {
                        sync_unread_chat_count();
                    }
                    if is_active {
                        if has_newer_truncated.get_untracked() {
                            has_new_messages.set(true);
                        } else {
                            let follow =
                                !search_open.get_untracked() && (stream_near_bottom() || from_self);
                            let mut inserted = false;
                            let mut trimmed_oldest = false;
                            messages.update(|list| {
                                if !list.iter().any(|m| m.id == message.id) {
                                    list.push(message.clone());
                                    inserted = true;
                                    if follow && list.len() > MAX_DOM_MESSAGES {
                                        let excess = list.len() - MAX_DOM_MESSAGES;
                                        list.drain(..excess);
                                        trimmed_oldest = true;
                                    }
                                }
                            });
                            if trimmed_oldest {
                                has_more.set(true);
                                let cursor = messages.with_untracked(|list| {
                                    list.first().map(|m| format!("{}|{}", m.created_at, m.id))
                                });
                                next_before.set(cursor);
                            }
                            if inserted {
                                if follow {
                                    scroll_stream_bottom();
                                    mark_channel_read(
                                        message.channel_slug.clone(),
                                        Some(message.id.clone()),
                                    );
                                } else {
                                    has_new_messages.set(true);
                                    if !from_self {
                                        channels.update(|list| {
                                            if let Some(ch) = list
                                                .iter_mut()
                                                .find(|c| c.slug == message.channel_slug)
                                            {
                                                ch.unread_count += 1;
                                            }
                                        });
                                        sync_unread_chat_count();
                                    }
                                }
                            }
                        }
                    }
                } else if let Some(pid) = message.parent_id.clone() {
                    let reply_ts = message.created_at.clone();
                    messages.update(|list| {
                        if let Some(root) = list.iter_mut().find(|m| m.id == pid) {
                            root.reply_count += 1;
                            root.last_reply_at = Some(reply_ts.clone());
                        }
                    });
                    pinned.update(|list| {
                        if let Some(root) = list.iter_mut().find(|m| m.id == pid) {
                            root.reply_count += 1;
                            root.last_reply_at = Some(reply_ts.clone());
                        }
                    });
                    if active_thread_id.get_untracked().as_deref() == Some(pid.as_str()) {
                        thread_root.update(|opt| {
                            if let Some(root) = opt {
                                root.reply_count += 1;
                                root.last_reply_at = Some(reply_ts);
                            }
                        });
                        let mut added = false;
                        thread_replies.update(|list| {
                            if !list.iter().any(|r| r.id == message.id) {
                                list.push(message);
                                added = true;
                            }
                        });
                        if added {
                            scroll_thread_bottom();
                        }
                    }
                }
            }
            WsServerEvent::MessageUpdated { message } => {
                // Preserve viewer-specific reactions (`viewer_reacted`) when edits or pins broadcast.
                messages.update(|list| {
                    if let Some(m) = list.iter_mut().find(|m| m.id == message.id) {
                        let reactions = m.reactions.clone();
                        *m = message.clone();
                        m.reactions = reactions;
                    }
                });
                pinned.update(|list| {
                    if message.pinned && message.parent_id.is_none() {
                        if let Some(m) = list.iter_mut().find(|m| m.id == message.id) {
                            let reactions = m.reactions.clone();
                            *m = message.clone();
                            m.reactions = reactions;
                        } else if message.channel_slug == active_channel.get_untracked() {
                            let mut next = message.clone();
                            if let Some(existing) = messages.with_untracked(|ms| {
                                ms.iter().find(|m| m.id == message.id).cloned()
                            }) {
                                next.reactions = existing.reactions;
                            }
                            list.insert(0, next);
                        }
                    } else {
                        list.retain(|m| m.id != message.id);
                    }
                });
                thread_root.update(|opt| {
                    if let Some(root) = opt {
                        if root.id == message.id {
                            let reactions = root.reactions.clone();
                            *root = message.clone();
                            root.reactions = reactions;
                        }
                    }
                });
                thread_replies.update(|list| {
                    if let Some(r) = list.iter_mut().find(|r| r.id == message.id) {
                        let reactions = r.reactions.clone();
                        *r = message.clone();
                        r.reactions = reactions;
                    }
                });
                search_results.update(|list| {
                    if let Some(s) = list.iter_mut().find(|s| s.id == message.id) {
                        let reactions = s.reactions.clone();
                        *s = message;
                        s.reactions = reactions;
                    }
                });
            }
            WsServerEvent::MessageReactionUpdated {
                message_id,
                reaction,
                count,
                actor_id,
                added,
                ..
            } => {
                let viewer_id = viewer_id_untracked();
                let apply = |m: &mut ChatMessage| {
                    if m.id == message_id {
                        let prev_viewer_reacted = m
                            .reactions
                            .iter()
                            .find(|r| r.reaction == reaction)
                            .is_some_and(|r| r.viewer_reacted);
                        let next_viewer_reacted = if actor_id == viewer_id {
                            added
                        } else {
                            prev_viewer_reacted
                        };
                        m.reactions.retain(|r| r.reaction != reaction);
                        if count > 0 {
                            m.reactions.push(ReactionSummary {
                                reaction: reaction.clone(),
                                count,
                                viewer_reacted: next_viewer_reacted,
                            });
                            m.reactions.sort_by_key(|r| {
                                REACTION_CHOICES
                                    .iter()
                                    .position(|(k, _, _)| *k == r.reaction)
                                    .unwrap_or(usize::MAX)
                            });
                        }
                    }
                };
                messages.update(|list| {
                    for m in list.iter_mut() {
                        apply(m);
                    }
                });
                pinned.update(|list| {
                    for m in list.iter_mut() {
                        apply(m);
                    }
                });
                thread_root.update(|opt| {
                    if let Some(root) = opt {
                        apply(root);
                    }
                });
                thread_replies.update(|list| {
                    for r in list.iter_mut() {
                        apply(r);
                    }
                });
            }
            WsServerEvent::ChannelReadUpdated {
                channel_slug,
                last_read_message_id,
                unread_count,
            } => {
                channels.update(|list| {
                    if let Some(ch) = list.iter_mut().find(|c| c.slug == channel_slug) {
                        ch.last_read_message_id = last_read_message_id.clone();
                        ch.unread_count = unread_count;
                    }
                });
                sync_unread_chat_count();
            }
            WsServerEvent::ChannelsUpdated {
                channels: updated_channels,
            } => {
                let cur_slug = active_channel.get_untracked();
                let prev_list = channels.get_untracked();
                let prev_cur = prev_list.iter().find(|c| c.slug == cur_slug).cloned();
                let mut merged = updated_channels;
                for ch in merged.iter_mut() {
                    if let Some(prev) = prev_list.iter().find(|p| p.slug == ch.slug) {
                        ch.unread_count = prev.unread_count;
                        ch.last_read_message_id = prev.last_read_message_id.clone();
                    }
                }
                let still_active = merged.iter().find(|c| c.slug == cur_slug).cloned();
                let first_active = merged.first().cloned();
                channels.set(merged);
                sync_unread_chat_count();
                fetch_channels();

                if let Some(ref updated_cur) = still_active {
                    loaded_channel.update(|opt| {
                        if let Some(loaded) = opt.as_mut() {
                            if loaded.slug == cur_slug {
                                *loaded = updated_cur.clone();
                            }
                        }
                    });
                } else if let Some(prev_ch) = prev_cur {
                    // The channel the user was actively viewing was just archived.
                    // Move gracefully to the first active channel and preserve any unsent draft.
                    if let Some(dest) = first_active {
                        let unsent = ChatComposerDraft {
                            body: composer_body.get_untracked(),
                            thread_title: if show_thread_title.get_untracked() {
                                composer_thread_title.get_untracked()
                            } else {
                                String::new()
                            },
                            media_ref: composer_media.get_untracked(),
                        };
                        let kept_draft = !unsent.is_empty();
                        if kept_draft {
                            preserved_draft_once.set(Some(unsent));
                        }
                        opened_via_url_channel.set(false);
                        pending_thread_open.set(None);
                        active_channel.set(dest.slug.clone());
                        sync_discuss_workspace(dest.slug.clone(), None);
                        let prev_label = channel_label(&prev_ch.slug, &prev_ch.name);
                        let dest_label = channel_label(&dest.slug, &dest.name);
                        let notice = if kept_draft {
                            format!(
                                "{prev_label} was archived. Switched to {dest_label} and kept your draft."
                            )
                        } else {
                            format!("{prev_label} was archived. Switched to {dest_label}.")
                        };
                        ctx.show_toast("accent", notice);
                    }
                }
            }
            WsServerEvent::MessageDeleted {
                id,
                channel_slug,
                parent_id,
            } => {
                messages.update(|list| list.retain(|m| m.id != id));
                pinned.update(|list| list.retain(|m| m.id != id));
                thread_replies.update(|list| list.retain(|r| r.id != id));
                search_results.update(|list| {
                    list.retain(|m| m.id != id && m.parent_id.as_deref() != Some(id.as_str()));
                });

                if parent_id.is_none() {
                    channels.update(|list| {
                        if let Some(ch) = list.iter_mut().find(|c| c.slug == channel_slug) {
                            ch.message_count = (ch.message_count - 1).max(0);
                        }
                    });
                } else if let Some(pid) = parent_id {
                    messages.update(|list| {
                        if let Some(root) = list.iter_mut().find(|m| m.id == pid) {
                            root.reply_count = (root.reply_count - 1).max(0);
                        }
                    });
                    pinned.update(|list| {
                        if let Some(root) = list.iter_mut().find(|m| m.id == pid) {
                            root.reply_count = (root.reply_count - 1).max(0);
                        }
                    });
                    thread_root.update(|opt| {
                        if let Some(root) = opt {
                            if root.id == pid {
                                root.reply_count = (root.reply_count - 1).max(0);
                            }
                        }
                    });
                }

                if active_thread_id.get_untracked().as_deref() == Some(id.as_str()) {
                    let _ = thread_seq.try_update(|s| *s = s.wrapping_add(1));
                    active_thread_id.set(None);
                    thread_root.set(None);
                    thread_replies.set(Vec::new());
                    thread_has_more.set(false);
                    thread_limit.set(INITIAL_THREAD_REPLY_LIMIT);
                    thread_loading.set(false);
                    thread_loading_more.set(false);
                    reply_draft_notice.set(None);
                    clear_thread_url_param();
                }
                let _ = ctx.workspace_state.try_update(|ws| {
                    if ws.discuss_thread_id.as_deref() == Some(id.as_str()) {
                        ws.discuss_thread_id = None;
                    }
                    if extract_discuss_thread_id(&ws.last_path).as_deref() == Some(id.as_str()) {
                        ws.last_path = strip_thread_query(&ws.last_path);
                    }
                });
            }
            WsServerEvent::MessagesPurged {
                messages: purged, ..
            } => {
                let purged_ids: HashSet<&str> = purged.iter().map(|m| m.id.as_str()).collect();
                if purged_ids.is_empty() {
                    return;
                }
                messages.update(|list| list.retain(|m| !purged_ids.contains(m.id.as_str())));
                pinned.update(|list| list.retain(|m| !purged_ids.contains(m.id.as_str())));
                thread_replies.update(|list| list.retain(|r| !purged_ids.contains(r.id.as_str())));
                search_results.update(|list| {
                    list.retain(|m| {
                        !purged_ids.contains(m.id.as_str())
                            && !m
                                .parent_id
                                .as_deref()
                                .is_some_and(|pid| purged_ids.contains(pid))
                    });
                });

                let mut channel_decrements: HashMap<&str, i64> = HashMap::new();
                let mut reply_decrements: HashMap<&str, i64> = HashMap::new();
                for item in &purged {
                    match item.parent_id.as_deref() {
                        None => {
                            *channel_decrements
                                .entry(item.channel_slug.as_str())
                                .or_insert(0) += 1;
                        }
                        Some(pid) => {
                            *reply_decrements.entry(pid).or_insert(0) += 1;
                        }
                    }
                }

                if !channel_decrements.is_empty() {
                    channels.update(|list| {
                        for ch in list.iter_mut() {
                            if let Some(&delta) = channel_decrements.get(ch.slug.as_str()) {
                                ch.message_count = (ch.message_count - delta).max(0);
                            }
                        }
                    });
                }

                if !reply_decrements.is_empty() {
                    messages.update(|list| {
                        for root in list.iter_mut() {
                            if let Some(&delta) = reply_decrements.get(root.id.as_str()) {
                                root.reply_count = (root.reply_count - delta).max(0);
                            }
                        }
                    });
                    pinned.update(|list| {
                        for root in list.iter_mut() {
                            if let Some(&delta) = reply_decrements.get(root.id.as_str()) {
                                root.reply_count = (root.reply_count - delta).max(0);
                            }
                        }
                    });
                    thread_root.update(|opt| {
                        if let Some(root) = opt {
                            if !purged_ids.contains(root.id.as_str()) {
                                if let Some(&delta) = reply_decrements.get(root.id.as_str()) {
                                    root.reply_count = (root.reply_count - delta).max(0);
                                }
                            }
                        }
                    });
                }

                if active_thread_id
                    .get_untracked()
                    .as_deref()
                    .is_some_and(|tid| purged_ids.contains(tid))
                {
                    let _ = thread_seq.try_update(|s| *s = s.wrapping_add(1));
                    active_thread_id.set(None);
                    thread_root.set(None);
                    thread_replies.set(Vec::new());
                    thread_has_more.set(false);
                    thread_limit.set(INITIAL_THREAD_REPLY_LIMIT);
                    thread_loading.set(false);
                    thread_loading_more.set(false);
                    reply_draft_notice.set(None);
                    clear_thread_url_param();
                }
                let _ = ctx.workspace_state.try_update(|ws| {
                    if ws
                        .discuss_thread_id
                        .as_deref()
                        .is_some_and(|tid| purged_ids.contains(tid))
                    {
                        ws.discuss_thread_id = None;
                    }
                    if extract_discuss_thread_id(&ws.last_path)
                        .as_deref()
                        .is_some_and(|tid| purged_ids.contains(tid))
                    {
                        ws.last_path = strip_thread_query(&ws.last_path);
                    }
                });
            }
            WsServerEvent::UserContentAnonymized {
                user_id,
                former_member,
                removed_body,
                ..
            } => {
                let anonymize = |m: &mut ChatMessage| {
                    if m.author.id == user_id {
                        m.author = former_member.clone();
                        m.body = removed_body.clone();
                        m.media_ref = None;
                        m.thread_title = None;
                        m.edited_at = None;
                    }
                };
                messages.update(|list| {
                    for m in list.iter_mut() {
                        anonymize(m);
                    }
                });
                pinned.update(|list| {
                    for m in list.iter_mut() {
                        anonymize(m);
                    }
                });
                thread_root.update(|opt| {
                    if let Some(root) = opt {
                        anonymize(root);
                    }
                });
                thread_replies.update(|list| {
                    for r in list.iter_mut() {
                        anonymize(r);
                    }
                });
                search_results.update(|list| {
                    for s in list.iter_mut() {
                        anonymize(s);
                    }
                });
                typing_entries.update(|list| list.retain(|(_, _, u, _)| u.id != user_id));
            }
            WsServerEvent::Typing {
                channel,
                parent_id,
                user,
            } => {
                if user.id == viewer_id_untracked() {
                    return;
                }
                let now = js_sys::Date::now();
                typing_entries.update(|list| {
                    list.retain(|(c, p, u, _)| {
                        !(c == &channel && p == &parent_id && u.id == user.id)
                    });
                    list.push((channel, parent_id, user, now));
                });
                // Prune on a timer so the indicator clears without another event.
                spawn_local(async move {
                    TimeoutFuture::new(4_100).await;
                    let cutoff = js_sys::Date::now() - 4_000.0;
                    let _ = typing_entries
                        .try_update(|list| list.retain(|(_, _, _, ts)| *ts >= cutoff));
                });
            }
            WsServerEvent::WorkspaceStateSynced {
                state,
                origin_device_id,
                ..
            } if origin_device_id != ctx.local_device_id()
                && ctx.follow_live_devices.get_untracked() =>
            {
                let synced_thread = state.discuss_thread_id.filter(|s| !s.trim().is_empty());
                let cur_ch = active_channel.get_untracked();
                if is_valid_channel_slug(&state.discuss_channel) && state.discuss_channel != cur_ch
                {
                    pending_thread_open
                        .set(synced_thread.map(|tid| (tid, ThreadOpenSource::WorkspaceSync)));
                    active_channel.set(state.discuss_channel);
                } else if synced_thread != active_thread_id.get_untracked() {
                    match synced_thread {
                        Some(tid) => open_thread_inner(tid, false, ThreadOpenSource::WorkspaceSync),
                        None => close_thread_inner(false),
                    }
                }
            }
            WsServerEvent::SyncSnapshot { .. } => {
                let untouched_main = last_main_edit_ms.get_untracked() == 0.0
                    && composer_body.get_untracked().trim().is_empty()
                    && composer_thread_title.get_untracked().trim().is_empty()
                    && composer_media.get_untracked().is_none();
                if untouched_main {
                    hydrate_main_draft(&active_channel.get_untracked());
                }
                if let Some(tid) = active_thread_id.get_untracked() {
                    if last_reply_edit_ms.get_untracked() == 0.0
                        && reply_body.get_untracked().trim().is_empty()
                    {
                        hydrate_reply_draft(&tid);
                    }
                }
            }
            WsServerEvent::DraftSynced { draft } => {
                if draft.updated_by_device_id == ctx.local_device_id() {
                    return;
                }
                let dev_label = if draft.updated_by_device_label.trim().is_empty() {
                    "another device".to_string()
                } else {
                    draft.updated_by_device_label.clone()
                };
                let main_scope = format!("chat:{}", active_channel.get_untracked());
                if draft.scope == main_scope {
                    if let Ok(parsed) =
                        serde_json::from_str::<ChatComposerDraft>(&draft.payload_json)
                    {
                        let elapsed = js_sys::Date::now() - last_main_edit_ms.get_untracked();
                        if elapsed >= ACTIVE_TYPING_GUARD_MS {
                            apply_main_draft(&parsed);
                            if parsed.is_empty() {
                                main_draft_notice.set(None);
                            } else {
                                main_draft_notice.set(Some((dev_label, None)));
                            }
                        } else {
                            main_draft_notice.set(Some((dev_label, Some(parsed))));
                        }
                    }
                    return;
                }
                if let Some(tid) = active_thread_id.get_untracked() {
                    let reply_scope = format!("chat:thread:{tid}");
                    if draft.scope == reply_scope {
                        if let Ok(parsed) =
                            serde_json::from_str::<ThreadReplyDraft>(&draft.payload_json)
                        {
                            let elapsed = js_sys::Date::now() - last_reply_edit_ms.get_untracked();
                            if elapsed >= ACTIVE_TYPING_GUARD_MS {
                                reply_body.set(parsed.body.clone());
                                if parsed.body.trim().is_empty() {
                                    reply_draft_notice.set(None);
                                } else {
                                    reply_draft_notice.set(Some((dev_label, None)));
                                }
                            } else {
                                reply_draft_notice.set(Some((dev_label, Some(parsed.body))));
                            }
                        }
                    }
                }
            }
            WsServerEvent::DraftCleared {
                scope,
                origin_device_id,
                ..
            } => {
                if origin_device_id == ctx.local_device_id() {
                    return;
                }
                let main_scope = format!("chat:{}", active_channel.get_untracked());
                if scope == main_scope {
                    let elapsed = js_sys::Date::now() - last_main_edit_ms.get_untracked();
                    if elapsed >= ACTIVE_TYPING_GUARD_MS {
                        composer_body.set(String::new());
                        composer_thread_title.set(String::new());
                        show_thread_title.set(false);
                        composer_media.set(None);
                        main_draft_notice.set(None);
                    }
                } else if let Some(tid) = active_thread_id.get_untracked() {
                    if scope == format!("chat:thread:{tid}") {
                        let elapsed = js_sys::Date::now() - last_reply_edit_ms.get_untracked();
                        if elapsed >= ACTIVE_TYPING_GUARD_MS {
                            reply_body.set(String::new());
                            reply_draft_notice.set(None);
                        }
                    }
                }
            }
            _ => {}
        }
    });

    // Keyboard shortcuts: `/` opens & focuses global search when not editing text.
    // Escape precedence: reaction picker -> message menu -> mention autocomplete ->
    // media picker -> inline edit / delete confirmation -> search panel -> pinned panel ->
    // thread pane -> mobile channel rail.
    let keydown_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        let has_open_modal = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.query_selector("[aria-modal='true']").ok().flatten())
            .is_some();
        if has_open_modal {
            return;
        }
        let key = ev.key();
        if key == "/"
            && !ev.ctrl_key()
            && !ev.meta_key()
            && !ev.alt_key()
            && !ev.is_composing()
            && ctx.route.try_get_untracked() == Some(Route::Discuss)
            && report_modal_target.try_get_untracked().flatten().is_none()
        {
            let in_editable = web_sys::window()
                .and_then(|w| w.document())
                .and_then(|d| d.active_element())
                .is_some_and(|el| {
                    let tag = el.tag_name();
                    tag.eq_ignore_ascii_case("input")
                        || tag.eq_ignore_ascii_case("textarea")
                        || tag.eq_ignore_ascii_case("select")
                        || el
                            .dyn_ref::<web_sys::HtmlElement>()
                            .is_some_and(web_sys::HtmlElement::is_content_editable)
                });
            if !in_editable {
                ev.prevent_default();
                open_search_panel();
                focus_by_id(CHAT_SEARCH_INPUT_ID);
            }
            return;
        }
        if key != "Escape" {
            return;
        }
        if let Some(id) = reaction_picker_id.try_get_untracked().flatten() {
            reaction_picker_id.set(None);
            focus_by_id(&format!("msg-react-{id}"));
        } else if let Some(id) = menu_open_id.try_get_untracked().flatten() {
            menu_open_id.set(None);
            focus_by_id(&format!("msg-more-{id}"));
        } else if !mention_dismissed.try_get_untracked().unwrap_or(true)
            && composer_body
                .try_with_untracked(|b| active_mention_query(b).is_some())
                .unwrap_or(false)
        {
            mention_dismissed.set(true);
        } else if picker_open.try_get_untracked().unwrap_or(false) {
            picker_open.set(false);
            focus_by_id(TAG_MEDIA_BTN_ID);
        } else if let Some(id) = confirm_delete_id.try_get_untracked().flatten() {
            confirm_delete_id.set(None);
            focus_by_id(&format!("msg-more-{id}"));
        } else if let Some((id, _, _, _)) = confirm_mute.try_get_untracked().flatten() {
            confirm_mute.set(None);
            focus_by_id(&format!("msg-more-{id}"));
        } else if let Some(id) = editing_id.try_get_untracked().flatten() {
            editing_id.set(None);
            focus_by_id(&format!("msg-more-{id}"));
        } else if search_open.try_get_untracked().unwrap_or(false) {
            close_search_panel(true);
        } else if pinned_open.try_get_untracked().unwrap_or(false) {
            pinned_open.set(false);
        } else if active_thread_id.try_get_untracked().flatten().is_some() {
            close_thread();
        } else if rail_open.try_get_untracked().unwrap_or(false) {
            rail_open.set(false);
            focus_by_id(RAIL_TOGGLE_BTN_ID);
        }
    });
    on_cleanup(move || keydown_handle.remove());

    // Close mobile drawers & floating popovers across fold/unfold or desktop resize transitions.
    let mq_listener = StoredValue::new_local(None::<EventListener>);
    if let Some(mql) = web_sys::window()
        .and_then(|w| w.match_media("(min-width: 1024px)").ok())
        .flatten()
    {
        let listener = EventListener::new(&mql, "change", move |_| {
            let _ = rail_open.try_set(false);
            let _ = picker_open.try_set(false);
            let _ = menu_open_id.try_set(None);
            let _ = reaction_picker_id.try_set(None);
        });
        mq_listener.set_value(Some(listener));
        on_cleanup(move || mq_listener.set_value(None));
    }

    // Outside-click dismissal for the media picker, message menus, reaction picker, and mention popover.
    let outside_handle = window_event_listener(leptos::ev::pointerdown, move |ev| {
        if !ev.is_primary() || ev.button() != 0 {
            return;
        }
        if picker_open.try_get_untracked().unwrap_or(false) && !event_within(&ev, ".mh-pop-wrap") {
            picker_open.set(false);
        }
        if menu_open_id.try_get_untracked().flatten().is_some()
            && !event_within(&ev, ".mh-msg-menu-wrap")
        {
            menu_open_id.set(None);
        }
        if reaction_picker_id.try_get_untracked().flatten().is_some()
            && !event_within(&ev, ".mh-reaction-wrap")
        {
            reaction_picker_id.set(None);
        }
        if !mention_dismissed.try_get_untracked().unwrap_or(true)
            && !event_within(&ev, ".mh-composer-wrap")
        {
            mention_dismissed.set(true);
        }
    });
    on_cleanup(move || outside_handle.remove());

    let emit_typing = move |parent_id: Option<String>| {
        let now = js_sys::Date::now();
        if now - last_typing_ms.get_untracked() < 2000.0 {
            return;
        }
        last_typing_ms.set(now);
        ctx.send_ws(WsClientEvent::Typing {
            channel: active_channel.get_untracked(),
            parent_id,
        });
    };

    let send_main_message = move || {
        if sending.get_untracked() {
            return;
        }
        let body = composer_body.get_untracked();
        if body.trim().is_empty() {
            return;
        }
        let thread_title = if show_thread_title.get_untracked() {
            let t = composer_thread_title.get_untracked();
            if t.trim().is_empty() {
                None
            } else {
                Some(t.trim().to_string())
            }
        } else {
            None
        };
        let media_ref = composer_media.get_untracked();
        let slug = active_channel.get_untracked();

        sending.set(true);
        let req = SendMessageRequest {
            body: body.trim().to_string(),
            parent_id: None,
            thread_title,
            media_ref,
        };

        spawn_local(async move {
            let url = format!("/api/hub/chat/channels/{slug}/messages");
            match api_post::<SendMessageRequest, ChatMessage>(&url, &req).await {
                Ok(msg) => {
                    let msg_id = msg.id.clone();
                    ctx.clear_draft(&format!("chat:{slug}"));
                    let _ = main_draft_notice.try_set(None);
                    let _ = composer_body.try_set(String::new());
                    let _ = composer_thread_title.try_set(String::new());
                    let _ = show_thread_title.try_set(false);
                    let _ = composer_media.try_set(None);
                    let _ = picker_open.try_set(false);
                    let _ = mention_dismissed.try_set(false);
                    if active_channel.try_get_untracked().as_deref() == Some(slug.as_str()) {
                        let _ = messages.try_update(|list| {
                            if !list.iter().any(|m| m.id == msg.id) {
                                list.push(msg);
                            }
                        });
                        // Authored by the reader: always follow (the WS echo may
                        // have inserted it first).
                        scroll_stream_bottom();
                        mark_channel_read(slug, Some(msg_id));
                    }
                }
                Err(err) => {
                    ctx.show_toast("bad", err.message);
                }
            }
            let _ = sending.try_set(false);
        });
    };

    let send_thread_reply = move || {
        if reply_sending.get_untracked() {
            return;
        }
        let Some(root_id) = active_thread_id.get_untracked() else {
            return;
        };
        let body = reply_body.get_untracked();
        if body.trim().is_empty() {
            return;
        }
        let slug = active_channel.get_untracked();
        reply_sending.set(true);
        let req = SendMessageRequest {
            body: body.trim().to_string(),
            parent_id: Some(root_id.clone()),
            thread_title: None,
            media_ref: None,
        };

        spawn_local(async move {
            let url = format!("/api/hub/chat/channels/{slug}/messages");
            match api_post::<SendMessageRequest, ChatMessage>(&url, &req).await {
                Ok(msg) => {
                    ctx.clear_draft(&format!("chat:thread:{root_id}"));
                    let _ = reply_draft_notice.try_set(None);
                    let _ = reply_body.try_set(String::new());
                    if active_thread_id.try_get_untracked().flatten().as_deref()
                        == Some(root_id.as_str())
                    {
                        let mut added = false;
                        let _ = thread_replies.try_update(|list| {
                            if !list.iter().any(|r| r.id == msg.id) {
                                list.push(msg);
                                added = true;
                            }
                        });
                        if added {
                            scroll_thread_bottom();
                        }
                    }
                }
                Err(err) => {
                    ctx.show_toast("bad", err.message);
                }
            }
            let _ = reply_sending.try_set(false);
        });
    };

    let trigger_picker_search = move |q: String| {
        let seq = picker_seq.get_untracked().wrapping_add(1);
        picker_seq.set(seq);
        picker_error.set(None);
        let trimmed = q.trim().to_string();
        if trimmed.is_empty() {
            picker_results.set(Vec::new());
            picker_loading.set(false);
            return;
        }
        picker_loading.set(true);
        spawn_local(async move {
            TimeoutFuture::new(220).await;
            if picker_seq.try_get_untracked() != Some(seq) {
                return;
            }
            let url = format!(
                "/api/hub/media/search?q={}&limit=8",
                encode_uri_component(&trimmed)
            );
            let res = api_get::<MediaSearchResponse>(&url).await;
            if picker_seq.try_get_untracked() != Some(seq) {
                return;
            }
            match res {
                Ok(resp) => {
                    let _ = picker_results.try_set(resp.items);
                }
                Err(_) => {
                    let _ = picker_results.try_set(Vec::new());
                    let _ = picker_error.try_set(Some("Could not search Jellyfin".to_string()));
                }
            }
            let _ = picker_loading.try_set(false);
        });
    };

    let toggle_picker = move || {
        let opening = !picker_open.get_untracked();
        picker_open.set(opening);
        if opening {
            menu_open_id.set(None);
            spawn_local(async move {
                TimeoutFuture::new(0).await;
                if picker_open.try_get_untracked().unwrap_or(false) {
                    focus_by_id(PICKER_SEARCH_ID);
                }
            });
        }
    };

    let save_message_edit = move |id: String| {
        if saving_edit.get_untracked() {
            return;
        }
        let body = editing_body.get_untracked().trim().to_string();
        if body.is_empty() || body == editing_original.get_untracked().trim() {
            return;
        }
        saving_edit.set(true);
        spawn_local(async move {
            let url = format!("/api/hub/chat/messages/{id}");
            let req = EditMessageRequest { body };
            match api_patch::<EditMessageRequest, ChatMessage>(&url, &req).await {
                Ok(updated) => {
                    let _ = messages.try_update(|list| {
                        if let Some(m) = list.iter_mut().find(|m| m.id == updated.id) {
                            *m = updated.clone();
                        }
                    });
                    let _ = pinned.try_update(|list| {
                        if let Some(m) = list.iter_mut().find(|m| m.id == updated.id) {
                            *m = updated.clone();
                        }
                    });
                    let _ = thread_replies.try_update(|list| {
                        if let Some(r) = list.iter_mut().find(|r| r.id == updated.id) {
                            *r = updated.clone();
                        }
                    });
                    let _ = thread_root.try_update(|opt| {
                        if let Some(root) = opt {
                            if root.id == updated.id {
                                *root = updated.clone();
                            }
                        }
                    });
                    let _ = search_results.try_update(|list| {
                        if let Some(s) = list.iter_mut().find(|s| s.id == updated.id) {
                            *s = updated;
                        }
                    });
                    let _ = editing_id.try_set(None);
                    let _ = editing_body.try_set(String::new());
                }
                Err(err) => ctx.show_toast("bad", err.message),
            }
            let _ = saving_edit.try_set(false);
        });
    };

    let toggle_pin = move |id: String, target_pinned: bool| {
        spawn_local(async move {
            let url = format!("/api/hub/chat/messages/{id}/pin");
            let req = PinMessageRequest {
                pinned: target_pinned,
            };
            match api_patch::<PinMessageRequest, ChatMessage>(&url, &req).await {
                Ok(updated) => {
                    let _ = messages.try_update(|list| {
                        if let Some(m) = list.iter_mut().find(|m| m.id == updated.id) {
                            *m = updated.clone();
                        }
                    });
                    let _ = pinned.try_update(|list| {
                        if updated.pinned {
                            if !list.iter().any(|m| m.id == updated.id) {
                                list.insert(0, updated);
                            }
                        } else {
                            list.retain(|m| m.id != updated.id);
                        }
                    });
                }
                Err(err) => ctx.show_toast("bad", err.message),
            }
        });
    };

    let delete_message = move |id: String| {
        confirm_delete_id.set(None);
        spawn_local(async move {
            let url = format!("/api/hub/chat/messages/{id}");
            match api_delete::<serde_json::Value>(&url).await {
                Ok(_) => {
                    let _ = messages.try_update(|list| list.retain(|m| m.id != id));
                    let _ = pinned.try_update(|list| list.retain(|m| m.id != id));
                    let _ = thread_replies.try_update(|list| list.retain(|r| r.id != id));
                    let _ = search_results.try_update(|list| {
                        list.retain(|m| m.id != id && m.parent_id.as_deref() != Some(id.as_str()));
                    });
                    if active_thread_id.try_get_untracked().flatten().as_deref()
                        == Some(id.as_str())
                    {
                        let _ = thread_seq.try_update(|s| *s = s.wrapping_add(1));
                        let _ = active_thread_id.try_set(None);
                        let _ = thread_root.try_set(None);
                        let _ = thread_replies.try_set(Vec::new());
                        let _ = thread_has_more.try_set(false);
                        let _ = thread_limit.try_set(INITIAL_THREAD_REPLY_LIMIT);
                        let _ = thread_loading.try_set(false);
                        let _ = thread_loading_more.try_set(false);
                        let _ = reply_draft_notice.try_set(None);
                        clear_thread_url_param();
                        if let Some(slug) = active_channel.try_get_untracked() {
                            sync_discuss_workspace(slug, None);
                        }
                    }
                    ctx.show_toast("ok", "Message deleted.");
                }
                Err(err) => ctx.show_toast("bad", err.message),
            }
        });
    };

    let is_current_channel_archived = Memo::new(move |_| {
        let slug = active_channel.get();
        if channels.with(|list| list.iter().any(|c| c.slug == slug && !c.is_archived())) {
            return false;
        }
        loaded_channel.with(|opt| {
            opt.as_ref()
                .is_some_and(|c| c.slug == slug && c.is_archived())
        })
    });

    let current_channel_info = move || {
        let slug = active_channel.get();
        if let Some(found) = channels.get().into_iter().find(|c| c.slug == slug) {
            return found;
        }
        if let Some(loaded) = loaded_channel.get() {
            if loaded.slug == slug {
                return loaded;
            }
        }
        ChannelSummary {
            slug,
            name: String::new(),
            description: String::new(),
            icon: "hash".to_string(),
            sort_order: 0,
            message_count: 0,
            thread_count: 0,
            last_message_at: None,
            unread_count: 0,
            last_read_message_id: None,
            archived_at: None,
            created_by: None,
        }
    };
    let current_channel_label = move || {
        let info = current_channel_info();
        channel_label(&info.slug, &info.name)
    };

    let stream_state = Memo::new(move |_| {
        stream_state_for(
            messages.with(|m| m.is_empty()),
            loading_messages.get(),
            chat_error.with(Option::is_some),
        )
    });

    // ---- Per-message pieces shared by the main stream and thread replies ----

    let open_menu = move |id: String, ev: leptos::ev::MouseEvent| {
        if menu_open_id.get_untracked().as_deref() == Some(id.as_str()) {
            menu_open_id.set(None);
            return;
        }
        picker_open.set(false);
        reaction_picker_id.set(None);
        let open_up = ev
            .current_target()
            .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
            .map(|btn| {
                let btn_rect = btn.get_bounding_client_rect();
                if let Ok(Some(scroller)) = btn.closest(".mh-chat-stream, .mh-thread-replies") {
                    let sc_rect = scroller.get_bounding_client_rect();
                    let room_below = sc_rect.bottom() - btn_rect.bottom();
                    let room_above = btn_rect.top() - sc_rect.top();
                    room_below < 148.0 && room_above > room_below
                } else {
                    let viewport_h = web_sys::window()
                        .and_then(|w| w.inner_height().ok())
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0);
                    let room_below = viewport_h - btn_rect.bottom();
                    room_below < 148.0 && btn_rect.top() > room_below
                }
            })
            .unwrap_or(false);
        menu_up.set(open_up);
        menu_open_id.set(Some(id.clone()));
        spawn_local(async move {
            TimeoutFuture::new(0).await;
            if menu_open_id.try_get_untracked().flatten().as_deref() != Some(id.as_str()) {
                return;
            }
            let menu = web_sys::window()
                .and_then(|w| w.document())
                .and_then(|d| d.get_element_by_id(&format!("msg-menu-{id}")));
            if let Some(menu) = menu {
                let opts = web_sys::ScrollIntoViewOptions::new();
                opts.set_block(web_sys::ScrollLogicalPosition::Nearest);
                menu.scroll_into_view_with_scroll_into_view_options(&opts);
                // The first item the layout shows (touch-only items are hidden
                // with a mouse, and a hidden element takes no focus).
                let mut child = menu.first_element_child();
                while let Some(el) = child {
                    let next = el.next_element_sibling();
                    if let Ok(item) = el.dyn_into::<web_sys::HtmlElement>() {
                        if item.offset_parent().is_some() {
                            let _ = item.focus();
                            break;
                        }
                    }
                    child = next;
                }
            }
        });
    };

    // Arrow-key roving focus inside an open menu (skipping separators).
    let menu_keydown = move |ev: leptos::ev::KeyboardEvent| {
        let key = ev.key();
        if key != "ArrowDown" && key != "ArrowUp" {
            return;
        }
        ev.prevent_default();
        let Some(current) = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.active_element())
        else {
            return;
        };
        let mut next = if key == "ArrowDown" {
            current.next_element_sibling()
        } else {
            current.previous_element_sibling()
        };
        while let Some(sib) = next {
            let after = if key == "ArrowDown" {
                sib.next_element_sibling()
            } else {
                sib.previous_element_sibling()
            };
            if sib.tag_name().eq_ignore_ascii_case("button") {
                if let Ok(el) = sib.dyn_into::<web_sys::HtmlElement>() {
                    // Skip items the layout hides (touch-only ones with a mouse).
                    if el.offset_parent().is_some() {
                        let _ = el.focus();
                        break;
                    }
                }
            }
            next = after;
        }
    };

    // Arrow-key roving focus inside the quick reaction picker.
    let reaction_picker_keydown = move |ev: leptos::ev::KeyboardEvent| {
        let key = ev.key();
        if !matches!(
            key.as_str(),
            "ArrowRight" | "ArrowLeft" | "ArrowDown" | "ArrowUp"
        ) {
            return;
        }
        ev.prevent_default();
        let Some(current) = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.active_element())
        else {
            return;
        };
        let forward = matches!(key.as_str(), "ArrowRight" | "ArrowDown");
        let target = if forward {
            current.next_element_sibling().or_else(|| {
                current
                    .parent_element()
                    .and_then(|p| p.first_element_child())
            })
        } else {
            current.previous_element_sibling().or_else(|| {
                current
                    .parent_element()
                    .and_then(|p| p.last_element_child())
            })
        };
        if let Some(el) = target.and_then(|el| el.dyn_into::<web_sys::HtmlElement>().ok()) {
            let _ = el.focus();
        }
    };

    let open_reaction_picker = move |id: String, ev: leptos::ev::MouseEvent| {
        if reaction_picker_id.get_untracked().as_deref() == Some(id.as_str()) {
            reaction_picker_id.set(None);
            return;
        }
        picker_open.set(false);
        menu_open_id.set(None);
        let viewport_h = web_sys::window()
            .and_then(|w| w.inner_height().ok())
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let y = f64::from(ev.client_y());
        reaction_picker_up.set(y > 0.0 && viewport_h - y < 220.0);
        reaction_picker_id.set(Some(id.clone()));
        spawn_local(async move {
            TimeoutFuture::new(0).await;
            if reaction_picker_id.try_get_untracked().flatten().as_deref() != Some(id.as_str()) {
                return;
            }
            if let Some(first) = web_sys::window()
                .and_then(|w| w.document())
                .and_then(|d| d.get_element_by_id(&format!("msg-react-picker-{id}")))
                .and_then(|p| p.first_element_child())
                .and_then(|el| el.dyn_into::<web_sys::HtmlElement>().ok())
            {
                let _ = first.focus();
            }
        });
    };

    let toggle_reaction = move |message_id: String, reaction_key: String| {
        if is_current_channel_archived.get_untracked() {
            return;
        }
        reaction_picker_id.set(None);
        spawn_local(async move {
            let url = format!("/api/hub/chat/messages/{message_id}/reactions");
            let req = ToggleReactionRequest {
                reaction: reaction_key,
            };
            match api_post::<ToggleReactionRequest, mchub_models::MessageReactionsResponse>(
                &url, &req,
            )
            .await
            {
                Ok(resp) => {
                    let apply = |m: &mut ChatMessage| {
                        if m.id == resp.message_id {
                            m.reactions = resp.reactions.clone();
                        }
                    };
                    let _ = messages.try_update(|list| {
                        for m in list.iter_mut() {
                            apply(m);
                        }
                    });
                    let _ = pinned.try_update(|list| {
                        for m in list.iter_mut() {
                            apply(m);
                        }
                    });
                    let _ = thread_root.try_update(|opt| {
                        if let Some(root) = opt {
                            apply(root);
                        }
                    });
                    let _ = thread_replies.try_update(|list| {
                        for r in list.iter_mut() {
                            apply(r);
                        }
                    });
                }
                Err(err) => ctx.show_toast("bad", err.message),
            }
        });
    };

    let insert_spoiler_into = move |textarea_id: &'static str, body_sig: RwSignal<String>| {
        let current = body_sig.get_untracked();
        let selection = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.get_element_by_id(textarea_id))
            .and_then(|el| el.dyn_into::<web_sys::HtmlTextAreaElement>().ok())
            .and_then(|ta| {
                let s = ta.selection_start().ok().flatten()? as usize;
                let e = ta.selection_end().ok().flatten()? as usize;
                Some((s, e))
            });

        let (next_body, sel_start_u16, sel_end_u16) = match selection {
            Some((s_u16, e_u16)) if e_u16 > s_u16 => {
                let s = utf16_to_byte_idx(&current, s_u16);
                let e = utf16_to_byte_idx(&current, e_u16);
                let wrapped = format!("{}||{}||{}", &current[..s], &current[s..e], &current[e..]);
                let after = (e_u16 + 4) as u32;
                (wrapped, after, after)
            }
            Some((s_u16, _)) => {
                let s = utf16_to_byte_idx(&current, s_u16);
                let prefix_space = if s > 0
                    && !current[..s].ends_with(char::is_whitespace)
                    && !current[..s].ends_with('(')
                {
                    " "
                } else {
                    ""
                };
                let snippet = format!("{prefix_space}||spoiler text||");
                let inserted = format!("{}{snippet}{}", &current[..s], &current[s..]);
                let hl_start = (s_u16 + prefix_space.len() + 2) as u32;
                let hl_end = hl_start + "spoiler text".len() as u32;
                (inserted, hl_start, hl_end)
            }
            None => {
                let prefix_space = if !current.is_empty() && !current.ends_with(char::is_whitespace)
                {
                    " "
                } else {
                    ""
                };
                let base_u16 = current.encode_utf16().count();
                let inserted = format!("{current}{prefix_space}||spoiler text||");
                let hl_start = (base_u16 + prefix_space.len() + 2) as u32;
                let hl_end = hl_start + "spoiler text".len() as u32;
                (inserted, hl_start, hl_end)
            }
        };

        body_sig.set(next_body);
        spawn_local(async move {
            TimeoutFuture::new(0).await;
            if let Some(ta) = web_sys::window()
                .and_then(|w| w.document())
                .and_then(|d| d.get_element_by_id(textarea_id))
                .and_then(|el| el.dyn_into::<web_sys::HtmlTextAreaElement>().ok())
            {
                let _ = ta.focus();
                let _ = ta.set_selection_range(sel_start_u16, sel_end_u16);
            }
        });
    };

    let insert_spoiler_snippet = move || {
        insert_spoiler_into("discuss-composer-input", composer_body);
        schedule_main_draft_push();
    };

    let insert_thread_spoiler_snippet = move || {
        insert_spoiler_into("discuss-thread-reply", reply_body);
        schedule_reply_draft_push();
    };

    let insert_mention = move |username: String| {
        composer_body.update(|b| {
            if let Some((at_idx, _)) = active_mention_query(b) {
                b.replace_range(at_idx.., &format!("@{username} "));
            }
        });
        mention_dismissed.set(false);
        mention_index.set(0);
        schedule_main_draft_push();
        focus_by_id("discuss-composer-input");
    };

    let current_mention_candidates = move |body: &str| -> Vec<UserSummary> {
        let Some((_, q)) = active_mention_query(body) else {
            return Vec::new();
        };
        let self_id = viewer_id_untracked();
        mention_users
            .get_untracked()
            .into_iter()
            .filter(|u| {
                u.id != self_id
                    && (q.is_empty()
                        || u.username.to_ascii_lowercase().contains(&q)
                        || u.display_name.to_ascii_lowercase().contains(&q))
            })
            .take(6)
            .collect()
    };

    let jump_to_message = move |msg_id: String| {
        pinned_open.set(false);
        close_search_panel(false);
        let slug = active_channel.get_untracked();
        let in_stream = messages.with_untracked(|list| list.iter().any(|m| m.id == msg_id));
        if !in_stream {
            pending_jump_target.set(Some((slug.clone(), msg_id)));
            fetch_messages(slug, MAX_CHAT_PAGE_LIMIT, false);
        } else {
            scroll_and_highlight(msg_id);
        }
    };

    let undo_recent_mute = move |uid: String, display_name: String| {
        recent_mute.set(None);
        spawn_local(async move {
            let url = format!("/api/hub/admin/mutes/{}", encode_uri_component(&uid));
            match api_delete::<serde_json::Value>(&url).await {
                Ok(_) => ctx.show_toast("ok", format!("Timeout removed for {display_name}.")),
                Err(err) => ctx.show_toast("bad", err.message),
            }
        });
    };

    let render_actions = move |id: String,
                               body: String,
                               can_edit: bool,
                               pin_state: Option<bool>,
                               can_delete: bool,
                               show_reply: bool,
                               mute_target: Option<(String, String)>,
                               report_author: Option<String>| {
        let timeout_member = move |uid: String, display_name: String, mins: i64| {
            confirm_mute.set(None);
            spawn_local(async move {
                let req = mchub_models::CreateMuteRequest {
                    user_id: uid.clone(),
                    duration_minutes: mins,
                    reason: Some("Timed out from Discuss moderation menu".to_string()),
                };
                match crate::api::api_post::<mchub_models::CreateMuteRequest, mchub_models::UserMute>(
                    "/api/hub/admin/mutes",
                    &req,
                )
                .await
                {
                    Ok(_) => {
                        ctx.show_toast("ok", format!("Timed out {display_name} for {mins}m"));
                        let Some(prev_seq) = mute_seq.try_get_untracked() else {
                            return;
                        };
                        let seq = prev_seq.wrapping_add(1);
                        let _ = mute_seq.try_set(seq);
                        let _ = recent_mute.try_set(Some((seq, uid, display_name, mins)));
                        spawn_local(async move {
                            TimeoutFuture::new(10_000).await;
                            if recent_mute
                                .try_get_untracked()
                                .flatten()
                                .is_some_and(|(s, _, _, _)| s == seq)
                            {
                                let _ = recent_mute.try_set(None);
                            }
                        });
                    }
                    Err(err) => {
                        ctx.show_toast("bad", err.message);
                    }
                }
            });
        };
        view! {
            <div class="mh-msg-actions">
                {move || {
                    if confirm_delete_id.get().as_deref() == Some(id.as_str()) {
                        let del_id = id.clone();
                        let cancel_focus = id.clone();
                        return view! {
                            <button
                                type="button"
                                class="af-v2-btn af-v2-btn--xs"
                                data-tone="bad"
                                on:click=move |_| delete_message(del_id.clone())
                            >
                                "Confirm delete"
                            </button>
                            <button
                                id=format!("msg-del-cancel-{id}")
                                type="button"
                                class="af-v2-btn af-v2-btn--xs"
                                data-variant="ghost"
                                on:click=move |_| {
                                    confirm_delete_id.set(None);
                                    focus_by_id(&format!("msg-more-{cancel_focus}"));
                                }
                            >
                                "Cancel"
                            </button>
                        }
                        .into_any();
                    }
                    if let Some((mid, uid, dname, mins)) = confirm_mute.get() {
                        if mid == id {
                            let cancel_focus = id.clone();
                            let label = if mins == 60 {
                                "Confirm 1h timeout".to_string()
                            } else {
                                format!("Confirm {mins}m timeout")
                            };
                            return view! {
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--xs"
                                    data-tone="warn"
                                    on:click=move |_| {
                                        timeout_member(uid.clone(), dname.clone(), mins)
                                    }
                                >
                                    {label}
                                </button>
                                <button
                                    id=format!("msg-mute-cancel-{id}")
                                    type="button"
                                    class="af-v2-btn af-v2-btn--xs"
                                    data-variant="ghost"
                                    on:click=move |_| {
                                        confirm_mute.set(None);
                                        focus_by_id(&format!("msg-more-{cancel_focus}"));
                                    }
                                >
                                    "Cancel"
                                </button>
                            }
                            .into_any();
                        }
                    }
                    let react_id = id.clone();
                    let react_check = id.clone();
                    let react_expanded = id.clone();
                    let reply_id = id.clone();
                    let menu_id = id.clone();
                    let menu_check = id.clone();
                    let expanded_check = id.clone();
                    let copy_body = body.clone();
                    let edit_id = id.clone();
                    let edit_body = body.clone();
                    let pin_id = id.clone();
                    let del_id = id.clone();
                    let mute_msg_id = id.clone();
                    let mute_outer = mute_target.clone();
                    let report_msg_id = id.clone();
                    let report_excerpt = body.clone();
                    let report_author_outer = report_author.clone();
                    let has_mod_actions =
                        report_author_outer.is_some() || mute_outer.is_some() || can_delete;
                    let archived_now = is_current_channel_archived.get_untracked();
                    // Touch layouts fold React and Reply into the ⋯ menu (one icon per
                    // message instead of three); these feed its touch-only items.
                    let touch_react_id = id.clone();
                    let touch_reply_id = id.clone();
                    view! {
                        {(!archived_now).then(|| {
                            view! {
                                <div class="mh-reaction-wrap">
                                    <button
                                        id=format!("msg-react-{react_id}")
                                        type="button"
                                        class="mh-card-action mh-msg-react-btn"
                                        aria-label="Add reaction"
                                        aria-haspopup="menu"
                                        aria-expanded=move || {
                                            (reaction_picker_id.get().as_deref()
                                                == Some(react_expanded.as_str()))
                                                .to_string()
                                        }
                                        on:click=move |ev| open_reaction_picker(react_id.clone(), ev)
                                    >
                                        <Icon name=IconName::SmilePlus class="af-icon--sm" />
                                    </button>
                                    {move || {
                                        (reaction_picker_id.get().as_deref() == Some(react_check.as_str()))
                                            .then(|| {
                                                let picker_msg_id = react_check.clone();
                                                let picker_dom_id = format!("msg-react-picker-{picker_msg_id}");
                                                let cls = if reaction_picker_up.get() {
                                                    "mh-reaction-picker mh-reaction-picker--up"
                                                } else {
                                                    "mh-reaction-picker"
                                                };
                                                view! {
                                                    <div
                                                        id=picker_dom_id
                                                        class=cls
                                                        role="menu"
                                                        aria-label="Quick reactions"
                                                        on:keydown=reaction_picker_keydown
                                                    >
                                                        {REACTION_CHOICES
                                                            .iter()
                                                            .map(|(key, emoji, label)| {
                                                                let msg_id = picker_msg_id.clone();
                                                                let rkey = (*key).to_string();
                                                                view! {
                                                                    <button
                                                                        type="button"
                                                                        class="mh-reaction-choice"
                                                                        role="menuitem"
                                                                        aria-label=*label
                                                                        title=*label
                                                                        on:click=move |_| {
                                                                            toggle_reaction(
                                                                                msg_id.clone(),
                                                                                rkey.clone(),
                                                                            )
                                                                        }
                                                                    >
                                                                        {*emoji}
                                                                    </button>
                                                                }
                                                            })
                                                            .collect_view()}
                                                    </div>
                                                }
                                            })
                                    }}
                                </div>
                            }
                        })}
                        {(show_reply && !archived_now).then(|| {
                            view! {
                                <button
                                    type="button"
                                    class="mh-card-action mh-msg-reply-btn"
                                    on:click=move |_| open_thread(reply_id.clone())
                                >
                                    <Icon name=IconName::CornerDownRight class="af-icon--sm" />
                                    <span>"Reply"</span>
                                </button>
                            }
                        })}
                        {
                            let btn_id = format!("msg-more-{menu_id}");
                            let menu_dom_id = format!("msg-menu-{menu_id}");
                            view! {
                                <div class="mh-menu-wrap mh-msg-menu-wrap">
                                    <button
                                        id=btn_id
                                        type="button"
                                        class="mh-card-action"
                                        aria-label="More actions"
                                        aria-haspopup="menu"
                                        aria-expanded=move || {
                                            (menu_open_id.get().as_deref()
                                                == Some(expanded_check.as_str()))
                                                .to_string()
                                        }
                                        on:click=move |ev| open_menu(menu_id.clone(), ev)
                                    >
                                        <Icon name=IconName::MoreHorizontal class="af-icon--sm" />
                                    </button>
                                    {move || {
                                        (menu_open_id.get().as_deref() == Some(menu_check.as_str()))
                                            .then(|| {
                                                let copy_text = copy_body.clone();
                                                let edit_id = edit_id.clone();
                                                let edit_body = edit_body.clone();
                                                let pin_id = pin_id.clone();
                                                let del_id = del_id.clone();
                                                let mute_mid = mute_msg_id.clone();
                                                let mute_info = mute_outer.clone();
                                                let rep_mid = report_msg_id.clone();
                                                let rep_excerpt = report_excerpt.clone();
                                                let rep_author = report_author_outer.clone();
                                                let touch_react = touch_react_id.clone();
                                                let touch_reply = touch_reply_id.clone();
                                                view! {
                                                    <div
                                                        id=menu_dom_id.clone()
                                                        class=move || {
                                                            if menu_up.get() {
                                                                "mh-menu mh-menu--up"
                                                            } else {
                                                                "mh-menu"
                                                            }
                                                        }
                                                        role="menu"
                                                        aria-label="Message actions"
                                                        on:keydown=menu_keydown
                                                    >
                                                        {(!archived_now).then(|| {
                                                            view! {
                                                                <button
                                                                    type="button"
                                                                    class="mh-menu-item mh-menu-item--touch"
                                                                    role="menuitem"
                                                                    on:click=move |ev| {
                                                                        open_reaction_picker(touch_react.clone(), ev)
                                                                    }
                                                                >
                                                                    <Icon name=IconName::SmilePlus class="af-icon--sm" />
                                                                    <span>"Add reaction"</span>
                                                                </button>
                                                            }
                                                        })}
                                                        {(show_reply && !archived_now).then(|| {
                                                            view! {
                                                                <button
                                                                    type="button"
                                                                    class="mh-menu-item mh-menu-item--touch"
                                                                    role="menuitem"
                                                                    on:click=move |_| {
                                                                        menu_open_id.set(None);
                                                                        open_thread(touch_reply.clone());
                                                                    }
                                                                >
                                                                    <Icon name=IconName::CornerDownRight class="af-icon--sm" />
                                                                    <span>"Reply in thread"</span>
                                                                </button>
                                                            }
                                                        })}
                                                        <button
                                                            type="button"
                                                            class="mh-menu-item"
                                                            role="menuitem"
                                                            on:click=move |_| {
                                                                menu_open_id.set(None);
                                                                let text = copy_text.clone();
                                                                spawn_local(async move {
                                                                    if copy_to_clipboard(&text).await {
                                                                        ctx.show_toast("ok", "Copied message text.");
                                                                    } else {
                                                                        ctx.show_toast("bad", "Could not copy text.");
                                                                    }
                                                                });
                                                            }
                                                        >
                                                            <Icon name=IconName::Copy class="af-icon--sm" />
                                                            <span>"Copy text"</span>
                                                        </button>
                                                        {(can_edit && !archived_now).then(|| {
                                                            view! {
                                                                <button
                                                                    type="button"
                                                                    class="mh-menu-item"
                                                                    role="menuitem"
                                                                    on:click=move |_| {
                                                                        menu_open_id.set(None);
                                                                        confirm_delete_id.set(None);
                                                                        confirm_mute.set(None);
                                                                        editing_body.set(edit_body.clone());
                                                                        editing_original.set(edit_body.clone());
                                                                        editing_id.set(Some(edit_id.clone()));
                                                                        let target = format!("msg-edit-{edit_id}");
                                                                        spawn_local(async move {
                                                                            TimeoutFuture::new(0).await;
                                                                            focus_by_id(&target);
                                                                        });
                                                                    }
                                                                >
                                                                    <Icon name=IconName::Pencil class="af-icon--sm" />
                                                                    <span>"Edit"</span>
                                                                </button>
                                                            }
                                                        })}
                                                        {pin_state.map(|is_pinned| {
                                                            view! {
                                                                <button
                                                                    type="button"
                                                                    class="mh-menu-item"
                                                                    role="menuitem"
                                                                    on:click=move |_| {
                                                                        menu_open_id.set(None);
                                                                        toggle_pin(pin_id.clone(), !is_pinned);
                                                                    }
                                                                >
                                                                    <Icon name=IconName::Pin class="af-icon--sm" />
                                                                    <span>{if is_pinned { "Unpin" } else { "Pin" }}</span>
                                                                </button>
                                                            }
                                                        })}
                                                        {has_mod_actions.then(|| {
                                                            view! { <div class="mh-menu-divider" role="separator"></div> }
                                                        })}
                                                        {rep_author.map(|author_name| {
                                                            let target_mid = rep_mid.clone();
                                                            let target_excerpt = rep_excerpt.clone();
                                                            view! {
                                                                <button
                                                                    type="button"
                                                                    class="mh-menu-item"
                                                                    role="menuitem"
                                                                    data-tone="warn"
                                                                    on:click=move |_| {
                                                                        menu_open_id.set(None);
                                                                        confirm_delete_id.set(None);
                                                                        confirm_mute.set(None);
                                                                        editing_id.set(None);
                                                                        report_modal_target.set(Some(ReportMessageTarget {
                                                                            message_id: target_mid.clone(),
                                                                            author_name: author_name.clone(),
                                                                            excerpt: target_excerpt.clone(),
                                                                        }));
                                                                    }
                                                                >
                                                                    <Icon name=IconName::Flag class="af-icon--sm" />
                                                                    <span>"Report message"</span>
                                                                </button>
                                                            }
                                                        })}
                                                        {mute_info.map(|(uid, dname)| {
                                                            let m15 = mute_mid.clone();
                                                            let u15 = uid.clone();
                                                            let n15 = dname.clone();
                                                            let m60 = mute_mid.clone();
                                                            view! {
                                                                <button
                                                                    type="button"
                                                                    class="mh-menu-item"
                                                                    role="menuitem"
                                                                    data-tone="warn"
                                                                    on:click=move |_| {
                                                                        menu_open_id.set(None);
                                                                        confirm_delete_id.set(None);
                                                                        editing_id.set(None);
                                                                        confirm_mute.set(Some((m15.clone(), u15.clone(), n15.clone(), 15)));
                                                                        let target = format!("msg-mute-cancel-{m15}");
                                                                        spawn_local(async move {
                                                                            TimeoutFuture::new(0).await;
                                                                            focus_by_id(&target);
                                                                        });
                                                                    }
                                                                >
                                                                    <Icon name=IconName::VolumeX class="af-icon--sm" />
                                                                    <span>"Timeout 15m"</span>
                                                                </button>
                                                                <button
                                                                    type="button"
                                                                    class="mh-menu-item"
                                                                    role="menuitem"
                                                                    data-tone="warn"
                                                                    on:click=move |_| {
                                                                        menu_open_id.set(None);
                                                                        confirm_delete_id.set(None);
                                                                        editing_id.set(None);
                                                                        confirm_mute.set(Some((m60.clone(), uid.clone(), dname.clone(), 60)));
                                                                        let target = format!("msg-mute-cancel-{m60}");
                                                                        spawn_local(async move {
                                                                            TimeoutFuture::new(0).await;
                                                                            focus_by_id(&target);
                                                                        });
                                                                    }
                                                                >
                                                                    <Icon name=IconName::VolumeX class="af-icon--sm" />
                                                                    <span>"Timeout 1h"</span>
                                                                </button>
                                                            }
                                                        })}
                                                        {can_delete.then(|| {
                                                            view! {
                                                                <button
                                                                    type="button"
                                                                    class="mh-menu-item"
                                                                    role="menuitem"
                                                                    data-tone="bad"
                                                                    on:click=move |_| {
                                                                        menu_open_id.set(None);
                                                                        confirm_mute.set(None);
                                                                        editing_id.set(None);
                                                                        confirm_delete_id.set(Some(del_id.clone()));
                                                                        let target = format!("msg-del-cancel-{del_id}");
                                                                        spawn_local(async move {
                                                                            TimeoutFuture::new(0).await;
                                                                            focus_by_id(&target);
                                                                        });
                                                                    }
                                                                >
                                                                    <Icon name=IconName::Trash2 class="af-icon--sm" />
                                                                    <span>"Delete"</span>
                                                                </button>
                                                            }
                                                        })}
                                                    </div>
                                                }
                                            })
                                    }}
                                </div>
                            }
                        }
                    }
                    .into_any()
                }}
            </div>
        }
        .into_any()
    };

    let render_body = move |id: String, body: String, edited_suffix: bool| {
        move || {
            if editing_id.get().as_deref() == Some(id.as_str()) {
                let save_id = id.clone();
                let key_save_id = id.clone();
                let can_save = move || {
                    let draft = editing_body.get();
                    let trimmed = draft.trim();
                    !saving_edit.get()
                        && !trimmed.is_empty()
                        && trimmed != editing_original.get().trim()
                };
                view! {
                    <div class="mh-msg-edit-box">
                        <textarea
                            id=format!("msg-edit-{id}")
                            class="af-v2-textarea"
                            aria-label="Edit message"
                            maxlength=MAX_CHAT_BODY_CHARS as i64
                            prop:value=move || editing_body.get()
                            on:input=move |ev| editing_body.set(event_target_value(&ev))
                            on:keydown=move |ev: leptos::ev::KeyboardEvent| {
                                if ev.key() == "Enter" && !ev.shift_key() && !ev.is_composing() {
                                    ev.prevent_default();
                                    if can_save() {
                                        save_message_edit(key_save_id.clone());
                                    }
                                }
                            }
                        />
                        <div class="af-v2-toolbar-group">
                            <button
                                type="button"
                                class="af-v2-btn af-v2-btn--sm"
                                data-tone="accent"
                                disabled=move || !can_save()
                                on:click=move |_| save_message_edit(save_id.clone())
                            >
                                {move || if saving_edit.get() { "Saving…" } else { "Save changes" }}
                            </button>
                            <button
                                type="button"
                                class="af-v2-btn af-v2-btn--sm"
                                data-variant="ghost"
                                on:click=move |_| editing_id.set(None)
                            >
                                "Cancel"
                            </button>
                        </div>
                    </div>
                }
                .into_any()
            } else {
                render_rich_body(
                    &id,
                    &body,
                    revealed_spoilers,
                    viewer_username_untracked().as_deref(),
                    edited_suffix,
                )
            }
        }
    };

    let render_msg = move |msg: ChatMessage, compact: bool, in_thread: bool| {
        let admin = ctx
            .session
            .try_get_untracked()
            .flatten()
            .is_some_and(|s| s.user.is_admin);
        let can_edit = viewer_id_untracked() == msg.author.id;
        let can_delete = can_edit || admin;
        let pin_state = (!in_thread && admin && msg.parent_id.is_none()).then_some(msg.pinned);
        let mute_target = (admin
            && !msg.author.is_admin
            && msg.author.id != "system-mchub-bot"
            && msg.author.id != viewer_id_untracked())
        .then(|| (msg.author.id.clone(), msg.author.display_name.clone()));
        let is_pinned = msg.pinned && !in_thread;
        let id = msg.id.clone();
        let cls_id = id.clone();
        let cls = move || {
            let mut c = String::from("mh-msg");
            if compact {
                c.push_str(" mh-msg--compact");
            }
            if is_pinned {
                c.push_str(" mh-msg--pinned");
            }
            if !in_thread && active_thread_id.get().as_deref() == Some(cls_id.as_str()) {
                c.push_str(" mh-msg--thread-active");
            }
            if menu_open_id.get().as_deref() == Some(cls_id.as_str())
                || reaction_picker_id.get().as_deref() == Some(cls_id.as_str())
                || confirm_delete_id.get().as_deref() == Some(cls_id.as_str())
                || confirm_mute
                    .get()
                    .as_ref()
                    .is_some_and(|(mid, _, _, _)| mid == &cls_id)
            {
                c.push_str(" mh-msg--active");
            }
            if highlight_msg_id.get().as_deref() == Some(cls_id.as_str()) {
                c.push_str(" mh-msg--highlight");
            }
            c
        };
        let article_id = if in_thread {
            format!("chat-reply-{id}")
        } else {
            format!("chat-msg-{id}")
        };
        let time_full = fmt_date_time(&msg.created_at);
        let edited = msg.edited_at.is_some();
        let avatar_size = if in_thread { "sm" } else { "" };
        let foot_id = id.clone();
        let reply_count = msg.reply_count;
        let last_reply = msg.last_reply_at.clone();

        view! {
            <article id=article_id class=cls tabindex="-1">
                <div class="mh-msg-avatar">
                    {if compact {
                        view! {
                            <span class="mh-msg-gutter-time" title=time_full.clone()>
                                {fmt_short_time(&msg.created_at)}
                            </span>
                        }
                        .into_any()
                    } else {
                        view! { <Avatar user=msg.author.clone() size=avatar_size /> }.into_any()
                    }}
                </div>
                <div class="mh-msg-main">
                    {(!compact).then(|| {
                        view! {
                            <div class="mh-msg-head">
                                <span class="mh-msg-author">{clean_display_name(&msg.author.display_name)}</span>
                                {msg.author.is_admin.then(|| view! { <Chip tone="accent" xs=true>"Admin"</Chip> })}
                                <span class="mh-msg-time" title=time_full.clone()>
                                    {fmt_relative_time(&msg.created_at)}
                                </span>
                                {edited.then(|| view! { <span class="mh-msg-edited">"(edited)"</span> })}
                                {is_pinned.then(|| {
                                    view! {
                                        <span class="mh-msg-pin-cue">
                                            <Icon name=IconName::Pin class="af-icon--sm" />
                                            <span>"Pinned"</span>
                                        </span>
                                    }
                                })}
                            </div>
                        }
                    })}

                    {msg.thread_title.clone().map(|t| {
                        view! { <div class="mh-msg-thread-title">{t}</div> }
                    })}

                    {render_body(id.clone(), msg.body.clone(), compact && edited)}

                    {msg.media_ref.clone().map(|media| {
                        view! {
                            <div class="mh-msg-media">
                                <MediaTagChip media=media />
                            </div>
                        }
                    })}

                    {(!msg.reactions.is_empty()).then(|| {
                        let react_msg_id = id.clone();
                        let list = msg.reactions.clone();
                        view! {
                            <div class="mh-reactions-bar" aria-label="Message reactions">
                                {list
                                    .into_iter()
                                    .filter(|r| r.count > 0)
                                    .map(|r| {
                                        let (emoji, label) = reaction_meta(&r.reaction)
                                            .unwrap_or(("👍", "React"));
                                        let rkey = r.reaction.clone();
                                        let mid = react_msg_id.clone();
                                        let cls = if r.viewer_reacted {
                                            "mh-reaction-chip mh-reaction-chip--active"
                                        } else {
                                            "mh-reaction-chip"
                                        };
                                        view! {
                                            <button
                                                type="button"
                                                class=cls
                                                disabled=move || is_current_channel_archived.get()
                                                aria-pressed=r.viewer_reacted.to_string()
                                                aria-label=format!("{label}: {}", r.count)
                                                title=label
                                                on:click=move |_| {
                                                    toggle_reaction(mid.clone(), rkey.clone())
                                                }
                                            >
                                                <span class="mh-reaction-emoji">{emoji}</span>
                                                <span class="mh-reaction-count">{r.count}</span>
                                            </button>
                                        }
                                    })
                                    .collect_view()}
                            </div>
                        }
                    })}

                    {(!in_thread && reply_count > 0).then(|| {
                        let count_label = reply_count_label(reply_count);
                        let full_label = match last_reply.as_deref() {
                            Some(ts) => format!("{count_label} · last {}", fmt_relative_time(ts)),
                            None => count_label,
                        };
                        let foot_open = foot_id.clone();
                        view! {
                            <div class="mh-msg-foot">
                                <button
                                    type="button"
                                    class="mh-msg-thread-btn"
                                    on:click=move |_| open_thread(foot_open.clone())
                                >
                                    <Icon name=IconName::MessageSquare class="af-icon--sm" />
                                    <span>{full_label}</span>
                                </button>
                            </div>
                        }
                    })}
                </div>
                {render_actions(
                    id,
                    msg.body.clone(),
                    can_edit,
                    pin_state,
                    can_delete,
                    !in_thread,
                    mute_target,
                    (!can_edit).then(|| msg.author.display_name.clone()),
                )}
            </article>
        }
        .into_any()
    };

    let render_search_error_callout = move |err: ChatSearchError, is_load_more: bool| match err {
        ChatSearchError::TooLong { max_chars } => view! {
            <Callout
                tone="warn"
                title="Search query is too long"
                body=format!("Keep your search under {max_chars} characters.")
            />
        }
        .into_any(),
        ChatSearchError::RateLimited { message, .. } => view! {
            <Callout tone="warn" title="Search rate limit reached" body=message>
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm"
                    data-variant="ghost"
                    disabled=move || {
                        search_retry_countdown.get() > 0
                            || search_loading.get()
                            || search_loading_more.get()
                    }
                    on:click=move |_| {
                        if is_load_more {
                            load_more_search();
                        } else {
                            run_chat_search(
                                search_query.get_untracked(),
                                search_scope.get_untracked(),
                                false,
                            );
                        }
                    }
                >
                    <Icon name=IconName::RefreshCw class="af-icon--sm" />
                    <span>
                        {move || {
                            let rem = search_retry_countdown.get();
                            if rem > 0 {
                                format!("Try again in {rem}s")
                            } else {
                                "Try again".to_string()
                            }
                        }}
                    </span>
                </button>
            </Callout>
        }
        .into_any(),
        ChatSearchError::Failed(msg) => view! {
            <Callout
                tone="bad"
                title=if is_load_more {
                    "Couldn't load more results"
                } else {
                    "Couldn't search messages"
                }
                body=msg
            >
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm"
                    data-variant="ghost"
                    disabled=move || search_loading.get() || search_loading_more.get()
                    on:click=move |_| {
                        if is_load_more {
                            load_more_search();
                        } else {
                            run_chat_search(
                                search_query.get_untracked(),
                                search_scope.get_untracked(),
                                false,
                            );
                        }
                    }
                >
                    <Icon name=IconName::RefreshCw class="af-icon--sm" />
                    <span>"Retry"</span>
                </button>
            </Callout>
        }
        .into_any(),
    };

    view! {
        <section
            class=move || {
                if active_thread_id.get().is_some() {
                    "af-page af-page--full mh-discuss mh-discuss--with-thread"
                } else {
                    "af-page af-page--full mh-discuss"
                }
            }
            data-ui="v2"
        >
            <aside
                class=move || {
                    if rail_open.get() {
                        "mh-chan-rail mh-chan-rail--open"
                    } else {
                        "mh-chan-rail"
                    }
                }
                aria-label="Channels and online members"
            >
                // Two lines, like the room header beside it: both bands carry a
                // title and a muted line on the same baselines.
                <div class="mh-chan-rail-head">
                    <div class="mh-chan-rail-copy">
                        <span class="mh-chan-rail-title">"Channels"</span>
                        <span class="mh-chan-rail-desc">
                            {move || {
                                match channel_list.get() {
                                    ChannelListState::Loading => return "Loading…".to_string(),
                                    ChannelListState::Failed(_) => return "Unavailable".to_string(),
                                    ChannelListState::Ready => {}
                                }
                                let unread = channels.with(|list| {
                                    list.iter().filter(|c| c.unread_count > 0).count()
                                });
                                match unread {
                                    0 => "All caught up".to_string(),
                                    1 => "1 with new messages".to_string(),
                                    n => format!("{n} with new messages"),
                                }
                            }}
                        </span>
                    </div>
                    <button
                        type="button"
                        class="af-v2-icon-btn af-v2-icon-btn--sm mh-chat-rail-btn"
                        data-variant="ghost"
                        aria-label="Close channels"
                        on:click=move |_| rail_open.set(false)
                    >
                        <Icon name=IconName::X class="af-icon--sm" />
                    </button>
                </div>

                <nav class="mh-chan-list" aria-label="Chat channels">
                    {move || match channel_list.get() {
                        ChannelListState::Loading => (0..3)
                            .map(|_| view! { <div class="af-v2-skeleton" /> })
                            .collect_view()
                            .into_any(),
                        ChannelListState::Failed(err) => view! {
                            <Callout tone="bad" title="Couldn't load channels" body=err>
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm"
                                    data-variant="ghost"
                                    on:click=move |_| fetch_channels()
                                >
                                    <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                    <span>"Retry"</span>
                                </button>
                            </Callout>
                        }
                        .into_any(),
                        ChannelListState::Ready => ().into_any(),
                    }}
                    <For
                        each=move || channels.get()
                        key=|ch| (ch.slug.clone(), ch.name.clone(), ch.icon.clone(), ch.description.clone())
                        children=move |ch| {
                            let slug = ch.slug.clone();
                            let slug_active = slug.clone();
                            let slug_unread = slug.clone();
                            let slug_click = slug.clone();
                            let icon_name = channel_icon(&ch.icon);
                            let label = channel_label(&ch.slug, &ch.name);
                            view! {
                                <button
                                    type="button"
                                    class=move || {
                                        if active_channel.get() == slug_active {
                                            "mh-chan-item mh-chan-item--active"
                                        } else {
                                            "mh-chan-item"
                                        }
                                    }
                                    aria-current=move || {
                                        (active_channel.get() == slug).then_some("page")
                                    }
                                    title=ch.description.clone()
                                    on:click=move |_| {
                                        rail_open.set(false);
                                        close_search_panel(false);
                                        opened_via_url_channel.set(false);
                                        pending_thread_open.set(None);
                                        if active_channel.get_untracked() != slug_click {
                                            active_channel.set(slug_click.clone());
                                            sync_discuss_workspace(slug_click.clone(), None);
                                        }
                                    }
                                >
                                    <Icon name=icon_name class="af-icon--sm" />
                                    <span class="mh-chan-name">{label}</span>
                                    {move || {
                                        let unread = channels
                                            .get()
                                            .into_iter()
                                            .find(|c| c.slug == slug_unread)
                                            .map(|c| c.unread_count)
                                            .unwrap_or(0);
                                        (unread > 0).then(|| {
                                            view! {
                                                <Dot tone="accent" />
                                                <span class="af-sr-only">
                                                    {format!("{unread} unread messages")}
                                                </span>
                                            }
                                        })
                                    }}
                                </button>
                            }
                        }
                    />
                </nav>

                <div class="mh-presence">
                    <div class="mh-chan-group-label">
                        {move || {
                            let count = ctx.online_users.with(Vec::len);
                            if count == 1 {
                                "Online · Just you".to_string()
                            } else {
                                format!("Online · {count}")
                            }
                        }}
                    </div>
                    <div class="mh-presence-list">
                        {move || {
                            let users = ctx.online_users.get();
                            if users.is_empty() {
                                view! {
                                    <span class="af-v2-section-meta">"No one else online"</span>
                                }
                                .into_any()
                            } else {
                                users
                                    .into_iter()
                                    .map(|u| {
                                        let name = clean_display_name(&u.display_name);
                                        let is_admin = u.is_admin;
                                        view! {
                                            <div class="mh-presence-row">
                                                <Avatar user=u size="sm" />
                                                <span class="mh-presence-name">{name}</span>
                                                {is_admin.then(|| view! { <Chip tone="accent" xs=true>"Admin"</Chip> })}
                                                <Dot tone="ok" />
                                            </div>
                                        }
                                    })
                                    .collect_view()
                                    .into_any()
                            }
                        }}
                    </div>
                </div>
            </aside>

            <div class="mh-chat-col">
                <header class="mh-chat-head">
                    <div class="mh-chat-head-left">
                        <button
                            id=RAIL_TOGGLE_BTN_ID
                            type="button"
                            class="af-v2-icon-btn af-v2-icon-btn--sm mh-chat-rail-btn"
                            data-variant="ghost"
                            aria-label=move || {
                                let cur = active_channel.get();
                                let other_unread: i64 = channels
                                    .get()
                                    .iter()
                                    .filter(|c| c.slug != cur)
                                    .map(|c| c.unread_count.max(0))
                                    .sum();
                                if other_unread > 0 {
                                    format!("Open channels ({other_unread} unread in other channels)")
                                } else {
                                    "Open channels".to_string()
                                }
                            }
                            aria-expanded=move || rail_open.get().to_string()
                            on:click=move |_| {
                                let opening = !rail_open.get_untracked();
                                rail_open.set(opening);
                                if opening {
                                    close_thread();
                                    spawn_local(async move {
                                        TimeoutFuture::new(50).await;
                                        if !rail_open.try_get_untracked().unwrap_or(false) {
                                            return;
                                        }
                                        if let Some(el) = web_sys::window()
                                            .and_then(|w| w.document())
                                            .and_then(|d| {
                                                d.query_selector(".mh-chan-item--active").ok().flatten()
                                            })
                                            .and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok())
                                        {
                                            let _ = el.focus();
                                        }
                                    });
                                }
                            }
                        >
                            <Icon name=IconName::PanelLeft class="af-icon--sm" />
                            {move || {
                                let cur = active_channel.get();
                                let other_unread = channels
                                    .get()
                                    .iter()
                                    .any(|c| c.slug != cur && c.unread_count > 0);
                                other_unread.then(|| {
                                    view! { <span class="mh-rail-unread-dot" aria-hidden="true"></span> }
                                })
                            }}
                        </button>
                        <div class="mh-chat-head-copy">
                            <div class="mh-chat-head-title-row">
                                <h1 class="mh-chat-head-title">{current_channel_label}</h1>
                                {move || {
                                    is_current_channel_archived.get().then(|| {
                                        view! { <Chip tone="neutral" xs=true>"Archived"</Chip> }
                                    })
                                }}
                            </div>
                            <p class="mh-chat-head-desc">
                                {move || current_channel_info().description}
                            </p>
                        </div>
                    </div>

                    <div class="mh-chat-head-actions">
                        <div class="af-v2-search mh-chat-search-box">
                            <Icon name=IconName::Search class="af-icon af-v2-search-icon" />
                            <input
                                id=CHAT_SEARCH_INPUT_ID
                                type="search"
                                class="af-v2-input mh-chat-search-input"
                                maxlength=MAX_SEARCH_QUERY_CHARS as i64
                                placeholder=move || match search_scope.get() {
                                    SearchScope::AllChannels => "Search chat".to_string(),
                                    SearchScope::CurrentChannel => {
                                        format!("Search {}", current_channel_label())
                                    }
                                }
                                aria-label=move || match search_scope.get() {
                                    SearchScope::AllChannels => {
                                        "Search all channels and threads".to_string()
                                    }
                                    SearchScope::CurrentChannel => {
                                        format!("Search messages in {}", current_channel_label())
                                    }
                                }
                                aria-expanded=move || search_open.get().to_string()
                                aria-controls=CHAT_SEARCH_PANEL_ID
                                prop:value=move || search_query.get()
                                on:focus=move |_| {
                                    if !suppress_search_focus_open.get_untracked() {
                                        open_search_panel();
                                    }
                                }
                                on:click=move |_| {
                                    open_search_panel();
                                }
                                on:input=move |ev| {
                                    let val = event_target_value(&ev);
                                    search_query.set(val.clone());
                                    if !search_open.get_untracked() {
                                        search_open.set(true);
                                        pinned_open.set(false);
                                    }
                                    if val.trim().is_empty() {
                                        run_chat_search(
                                            String::new(),
                                            search_scope.get_untracked(),
                                            false,
                                        );
                                        return;
                                    }
                                    let seq = search_seq.get_untracked().wrapping_add(1);
                                    search_seq.set(seq);
                                    let scope = search_scope.get_untracked();
                                    let slug = active_channel.get_untracked();
                                    spawn_local(async move {
                                        TimeoutFuture::new(260).await;
                                        if search_seq.try_get_untracked() != Some(seq)
                                            || search_scope.try_get_untracked() != Some(scope)
                                            || search_query.try_get_untracked().as_deref()
                                                != Some(val.as_str())
                                            || (scope == SearchScope::CurrentChannel
                                                && active_channel.try_get_untracked().as_deref()
                                                    != Some(slug.as_str()))
                                        {
                                            return;
                                        }
                                        run_chat_search(val, scope, false);
                                    });
                                }
                                on:keydown=move |ev: leptos::ev::KeyboardEvent| {
                                    if ev.is_composing() {
                                        return;
                                    }
                                    let key = ev.key();
                                    match key.as_str() {
                                        "Enter" => {
                                            ev.prevent_default();
                                            if !search_open.get_untracked() {
                                                open_search_panel();
                                            }
                                            run_chat_search(
                                                search_query.get_untracked(),
                                                search_scope.get_untracked(),
                                                false,
                                            );
                                        }
                                        "ArrowDown" | "ArrowUp" => {
                                            if search_open.get_untracked() {
                                                let len = search_results.with_untracked(Vec::len);
                                                if let Some(Some(idx)) =
                                                    search_result_step(None, len, &key)
                                                {
                                                    ev.prevent_default();
                                                    search_active_index.set(Some(idx));
                                                    focus_by_id(&format!(
                                                        "discuss-search-hit-{idx}"
                                                    ));
                                                }
                                            }
                                        }
                                        "Escape" => {
                                            if search_open.get_untracked() {
                                                ev.prevent_default();
                                                ev.stop_propagation();
                                                close_search_panel(true);
                                            } else if !search_query.get_untracked().is_empty() {
                                                ev.prevent_default();
                                                ev.stop_propagation();
                                                clear_chat_search();
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            />
                            <Show when=move || !search_query.get().is_empty()>
                                <button
                                    type="button"
                                    class="mh-search-clear-btn"
                                    aria-label="Clear search"
                                    title="Clear search"
                                    on:click=move |_| {
                                        clear_chat_search();
                                        focus_by_id(CHAT_SEARCH_INPUT_ID);
                                    }
                                >
                                    <Icon name=IconName::X class="af-icon--sm" />
                                </button>
                            </Show>
                        </div>
                        <button
                            type="button"
                            class=move || {
                                if pinned_open.get() {
                                    "af-v2-btn af-v2-btn--sm af-v2-btn--active"
                                } else {
                                    "af-v2-btn af-v2-btn--sm"
                                }
                            }
                            data-variant="ghost"
                            aria-pressed=move || pinned_open.get().to_string()
                            on:click=move |_| {
                                let opening = !pinned_open.get_untracked();
                                if opening {
                                    close_search_panel(false);
                                }
                                pinned_open.set(opening);
                            }
                        >
                            <Icon name=IconName::Pin class="af-icon--sm" />
                            <span class="mh-chat-pinned-label">"Pinned"</span>
                            {move || {
                                let count = pinned.with(|p| p.len());
                                (count > 0).then(|| {
                                    view! { <span class="af-v2-section-count">{count}</span> }
                                })
                            }}
                        </button>
                        <button
                            type="button"
                            class="af-v2-icon-btn af-v2-icon-btn--sm"
                            data-variant="ghost"
                            aria-label="Refresh messages"
                            title="Refresh messages"
                            on:click=move |_| {
                                if search_open.get_untracked()
                                    && !search_query.get_untracked().trim().is_empty()
                                {
                                    run_chat_search(
                                        search_query.get_untracked(),
                                        search_scope.get_untracked(),
                                        false,
                                    );
                                } else {
                                    fetch_messages(
                                        active_channel.get_untracked(),
                                        DEFAULT_CHAT_PAGE_LIMIT,
                                        false,
                                    );
                                }
                            }
                        >
                            <Icon name=IconName::RefreshCw class="af-icon--sm" />
                        </button>
                    </div>
                </header>

                {move || {
                    pinned_open.get().then(|| {
                        let list = pinned.get();
                        let is_admin = viewer_is_admin();
                        view! {
                            <div class="mh-pinned-panel" role="region" aria-label="Pinned messages">
                                <div class="mh-pinned-head">
                                    <span class="mh-pinned-head-title">"Pinned messages"</span>
                                    <button
                                        type="button"
                                        class="af-v2-icon-btn af-v2-icon-btn--sm"
                                        data-variant="ghost"
                                        aria-label="Close pinned messages"
                                        on:click=move |_| pinned_open.set(false)
                                    >
                                        <Icon name=IconName::X class="af-icon--sm" />
                                    </button>
                                </div>
                                {if list.is_empty() {
                                    view! {
                                        <span class="af-v2-section-meta">
                                            "No pinned messages in this channel."
                                        </span>
                                    }
                                    .into_any()
                                } else {
                                    list.into_iter()
                                        .map(|pm| {
                                            let pm_id_jump = pm.id.clone();
                                            let pm_id_open = pm.id.clone();
                                            let pm_id_unpin = pm.id.clone();
                                            view! {
                                                <div class="mh-pinned-item">
                                                    <div class="mh-pinned-copy">
                                                        <div class="mh-msg-head">
                                                            <span class="mh-msg-author">{clean_display_name(&pm.author.display_name)}</span>
                                                            <span class="mh-msg-time" title=fmt_date_time(&pm.created_at)>
                                                                {fmt_relative_time(&pm.created_at)}
                                                            </span>
                                                        </div>
                                                        {pm.thread_title.clone().map(|t| {
                                                            view! { <div class="mh-msg-thread-title">{t}</div> }
                                                        })}
                                                        <div class="mh-pinned-body">
                                                            {render_rich_body(
                                                                &pm.id,
                                                                &pm.body,
                                                                revealed_spoilers,
                                                                viewer_username_untracked().as_deref(),
                                                                false,
                                                            )}
                                                        </div>
                                                        {pm.media_ref.clone().map(|media| {
                                                            view! {
                                                                <div class="mh-msg-media">
                                                                    <MediaTagChip media=media />
                                                                </div>
                                                            }
                                                        })}
                                                    </div>
                                                    <div class="af-v2-toolbar-group">
                                                        <button
                                                            type="button"
                                                            class="af-v2-btn af-v2-btn--xs"
                                                            data-variant="ghost"
                                                            on:click=move |_| jump_to_message(pm_id_jump.clone())
                                                        >
                                                            "Jump to message"
                                                        </button>
                                                        <button
                                                            type="button"
                                                            class="af-v2-btn af-v2-btn--xs"
                                                            data-variant="ghost"
                                                            on:click=move |_| {
                                                                pinned_open.set(false);
                                                                open_thread(pm_id_open.clone());
                                                            }
                                                        >
                                                            "Open thread"
                                                        </button>
                                                        {is_admin.then(|| {
                                                            view! {
                                                                <button
                                                                    type="button"
                                                                    class="af-v2-btn af-v2-btn--xs"
                                                                    data-variant="ghost"
                                                                    on:click=move |_| toggle_pin(pm_id_unpin.clone(), false)
                                                                >
                                                                    "Unpin"
                                                                </button>
                                                            }
                                                        })}
                                                    </div>
                                                </div>
                                            }
                                        })
                                        .collect_view()
                                        .into_any()
                                }}
                            </div>
                        }
                    })
                }}

                <div class="mh-chat-body">
                    <div
                        class="mh-chat-live"
                        inert=move || search_open.get()
                        aria-hidden=move || search_open.get().to_string()
                    >
                <div
                    node_ref=stream_ref
                    class="mh-chat-stream af-v2-scroll"
                    on:scroll=move |_| {
                        if stream_near_bottom() {
                            if has_new_messages.get_untracked() {
                                has_new_messages.set(false);
                            }
                            let slug = active_channel.get_untracked();
                            let has_unread = channels.with_untracked(|list| {
                                list.iter()
                                    .find(|c| c.slug == slug)
                                    .is_some_and(|c| c.unread_count > 0)
                            });
                            if has_unread {
                                let last_id = messages.with_untracked(|m| m.last().map(|x| x.id.clone()));
                                mark_channel_read(slug, last_id);
                            }
                        }
                    }
                >
                    {move || {
                        chat_error.get().map(|err| {
                            view! {
                                <Callout tone="bad" title="Couldn't load messages" body=err>
                                    <button
                                        type="button"
                                        class="af-v2-btn af-v2-btn--sm"
                                        data-variant="ghost"
                                        on:click=move |_| {
                                            fetch_messages(
                                                active_channel.get_untracked(),
                                                DEFAULT_CHAT_PAGE_LIMIT,
                                                true,
                                            );
                                        }
                                    >
                                        <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                        <span>"Retry"</span>
                                    </button>
                                </Callout>
                            }
                        })
                    }}

                    {move || {
                        has_more.get().then(|| {
                            view! {
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm mh-load-earlier"
                                    data-variant="ghost"
                                    disabled=move || loading_more.get()
                                    on:click=load_earlier
                                >
                                    {move || {
                                        if loading_more.get() {
                                            "Loading earlier…"
                                        } else {
                                            "Load earlier messages"
                                        }
                                    }}
                                </button>
                            }
                        })
                    }}

                    {move || match stream_state.get() {
                        StreamState::Skeleton => view! {
                            <div class="mh-chat-skeleton-list">
                                {(0..4).map(|_| view! { <div class="af-v2-skeleton" /> }).collect_view()}
                            </div>
                        }
                        .into_any(),
                        StreamState::Failed => ().into_any(),
                        StreamState::Empty => view! {
                            <EmptyState
                                icon=IconName::MessageSquare
                                title="Start the conversation"
                                hint="Share a quick reaction, or add a topic to start a thread."
                            />
                        }
                        .into_any(),
                        StreamState::List => view! {
                            <For
                                each=move || {
                                    let marker = unread_divider.get();
                                    let self_id = viewer_id_untracked();
                                    messages.with(|list| {
                                        let mut out = Vec::new();
                                        ts_cache.update_value(|cache| {
                                            out = build_rows(list, marker.as_ref(), &self_id, cache);
                                        });
                                        out
                                    })
                                }
                                key=|row| row.key()
                                children=move |row| match row {
                                    StreamRow::Day { label, unread: false, .. } => view! {
                                        <div class="mh-day-sep">
                                            <span>{label}</span>
                                        </div>
                                    }
                                    .into_any(),
                                    StreamRow::Day { label, unread: true, .. } => view! {
                                        <div
                                            class="mh-unread-sep"
                                            role="separator"
                                            aria-label=format!("New messages, {label}")
                                        >
                                            <span>{format!("New · {label}")}</span>
                                        </div>
                                    }
                                    .into_any(),
                                    StreamRow::UnreadDivider { .. } => view! {
                                        <div
                                            class="mh-unread-sep"
                                            role="separator"
                                            aria-label="New messages"
                                        >
                                            <span>"New"</span>
                                        </div>
                                    }
                                    .into_any(),
                                    StreamRow::Msg { msg, compact } => render_msg(*msg, compact, false),
                                }
                            />
                        }
                        .into_any(),
                    }}
                </div>

                <div class="mh-new-msgs-anchor">
                    <Show when=move || has_new_messages.get() || has_newer_truncated.get()>
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--sm mh-new-msgs"
                            data-tone="accent"
                            on:click=move |_| {
                                let slug = active_channel.get_untracked();
                                if has_newer_truncated.get_untracked() {
                                    has_new_messages.set(false);
                                    fetch_messages(slug, DEFAULT_CHAT_PAGE_LIMIT, true);
                                } else {
                                    scroll_stream_bottom();
                                    let last_id =
                                        messages.with_untracked(|m| m.last().map(|x| x.id.clone()));
                                    mark_channel_read(slug, last_id);
                                }
                            }
                        >
                            <Icon name=IconName::ArrowDown class="af-icon--sm" />
                            <span>
                                {move || {
                                    if has_newer_truncated.get() && !has_new_messages.get() {
                                        "Jump to latest"
                                    } else {
                                        "New messages"
                                    }
                                }}
                            </span>
                        </button>
                    </Show>
                </div>

                <div class="mh-typing-bar" aria-live="polite">
                    {move || {
                        let ch = active_channel.get();
                        let now = js_sys::Date::now();
                        let active_typers: Vec<UserSummary> = typing_entries
                            .get()
                            .into_iter()
                            .filter(|(c, p, _, ts)| {
                                c == &ch && p.is_none() && now - *ts <= 4000.0
                            })
                            .map(|(_, _, u, _)| u)
                            .collect();
                        format_typing_line(&active_typers).unwrap_or_default()
                    }}
                </div>

                <div class="mh-composer-wrap">
                    {move || {
                        recent_mute.get().map(|(_, uid, dname, mins)| {
                            let label = if mins == 60 {
                                format!("Timed out {dname} for 1h.")
                            } else {
                                format!("Timed out {dname} for {mins}m.")
                            };
                            view! {
                                <div class="mh-mute-undo-bar" role="status">
                                    <span>{label}</span>
                                    <div class="af-v2-toolbar-group">
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--xs"
                                            data-tone="warn"
                                            on:click=move |_| undo_recent_mute(uid.clone(), dname.clone())
                                        >
                                            "Undo"
                                        </button>
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--xs"
                                            data-variant="ghost"
                                            on:click=move |_| recent_mute.set(None)
                                        >
                                            "Dismiss"
                                        </button>
                                    </div>
                                </div>
                            }
                        })
                    }}
                    {move || {
                        if is_current_channel_archived.get() {
                            return None;
                        }
                        main_draft_notice.get().map(|(dev_label, pending_draft)| {
                            view! {
                                <div class="mh-draft-sync-bar" role="status">
                                    <span>
                                        {if pending_draft.is_some() {
                                            format!("Draft updated on {dev_label}")
                                        } else {
                                            format!("Live draft from {dev_label}")
                                        }}
                                    </span>
                                    {pending_draft.map(|draft| {
                                        view! {
                                            <button
                                                type="button"
                                                class="af-v2-btn af-v2-btn--xs"
                                                data-tone="accent"
                                                on:click=move |_| {
                                                    apply_main_draft(&draft);
                                                    main_draft_notice.set(Some((dev_label.clone(), None)));
                                                }
                                            >
                                                "Apply"
                                            </button>
                                        }
                                    })}
                                </div>
                            }
                        })
                    }}
                    <Show
                        when=move || !is_current_channel_archived.get()
                        fallback=move || {
                            view! {
                                <div class="mh-archived-banner" role="status">
                                    <Icon name=IconName::Lock class="af-icon--sm" />
                                    <div class="mh-archived-banner-copy">
                                        <strong>"This channel was archived"</strong>
                                        <span>"Past messages remain readable here, but posting, replying, and reactions are turned off."</span>
                                    </div>
                                </div>
                            }
                        }
                    >
                    <div class="mh-composer">
                        {move || {
                            composer_media.get().map(|media| {
                                view! {
                                    <div class="mh-composer-top">
                                        <MediaTagChip
                                            media=media
                                            on_remove=Callback::new(move |_| {
                                                composer_media.set(None);
                                                schedule_main_draft_push();
                                            })
                                        />
                                    </div>
                                }
                            })
                        }}

                        {move || {
                            show_thread_title.get().then(|| {
                                view! {
                                    <div class="mh-composer-top">
                                        <input
                                            id="discuss-thread-title"
                                            type="text"
                                            class="af-v2-input mh-composer-thread-input"
                                            placeholder="Topic, e.g. Severance finale reactions"
                                            aria-label="Topic"
                                            maxlength=MAX_THREAD_TITLE_CHARS as i64
                                            prop:value=move || composer_thread_title.get()
                                            on:input=move |ev| {
                                                composer_thread_title.set(event_target_value(&ev));
                                                schedule_main_draft_push();
                                            }
                                        />
                                    </div>
                                }
                            })
                        }}

                        {move || {
                            if mention_dismissed.get() {
                                return None;
                            }
                            let body = composer_body.get();
                            let (_, q) = active_mention_query(&body)?;
                            if let Some(err) = mention_users_error.get() {
                                return Some(view! {
                                    <div class="mh-mention-popover">
                                        <Callout tone="bad" title="Couldn't load members" body=err>
                                            <button
                                                type="button"
                                                class="af-v2-btn af-v2-btn--sm"
                                                data-variant="ghost"
                                                on:click=move |_| {
                                                    fetch_mention_users();
                                                    focus_by_id("discuss-composer-input");
                                                }
                                            >
                                                <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                                <span>"Retry"</span>
                                            </button>
                                        </Callout>
                                    </div>
                                }.into_any());
                            }
                            let self_id = viewer_id_untracked();
                            let candidates: Vec<UserSummary> = mention_users
                                .get()
                                .into_iter()
                                .filter(|u| {
                                    u.id != self_id
                                        && (q.is_empty()
                                            || u.username.to_ascii_lowercase().contains(&q)
                                            || u.display_name.to_ascii_lowercase().contains(&q))
                                })
                                .take(6)
                                .collect();
                            let count = candidates.len();
                            (!candidates.is_empty()).then(|| {
                                view! {
                                    <div
                                        class="mh-mention-popover"
                                        role="listbox"
                                        aria-label="Mention a member"
                                    >
                                        {candidates
                                            .into_iter()
                                            .enumerate()
                                            .map(|(i, u)| {
                                                let uname = u.username.clone();
                                                let handle = format!("@{}", u.username);
                                                let display = u.display_name.clone();
                                                view! {
                                                    <button
                                                        type="button"
                                                        class=move || {
                                                            let active = mention_index.get() % count == i;
                                                            if active {
                                                                "mh-mention-item mh-mention-item--active"
                                                            } else {
                                                                "mh-mention-item"
                                                            }
                                                        }
                                                        role="option"
                                                        aria-selected=move || {
                                                            (mention_index.get() % count == i).to_string()
                                                        }
                                                        on:mouseenter=move |_| mention_index.set(i)
                                                        on:click=move |_| {
                                                            insert_mention(uname.clone())
                                                        }
                                                    >
                                                        <Avatar user=u size="sm" />
                                                        <span class="mh-mention-name">{display}</span>
                                                        <span class="mh-mention-handle">{handle}</span>
                                                    </button>
                                                }
                                            })
                                            .collect_view()}
                                    </div>
                                }
                                .into_any()
                            })
                        }}

                        <textarea
                            id="discuss-composer-input"
                            class="mh-composer-input"
                            rows=2
                            placeholder=move || format!("Message {}", current_channel_label())
                            aria-label="Write a message"
                            maxlength=MAX_CHAT_BODY_CHARS as i64
                            prop:value=move || composer_body.get()
                            on:input=move |ev| {
                                mention_dismissed.set(false);
                                mention_index.set(0);
                                composer_body.set(event_target_value(&ev));
                                emit_typing(None);
                                schedule_main_draft_push();
                            }
                            on:keydown=move |ev: leptos::ev::KeyboardEvent| {
                                if ev.is_composing() {
                                    return;
                                }
                                let key = ev.key();
                                if !mention_dismissed.get_untracked() {
                                    let body_now = composer_body.get_untracked();
                                    let candidates = current_mention_candidates(&body_now);
                                    if !candidates.is_empty() {
                                        let len = candidates.len();
                                        let cur = mention_index.get_untracked() % len;
                                        match key.as_str() {
                                            "ArrowDown" => {
                                                ev.prevent_default();
                                                mention_index.set((cur + 1) % len);
                                                return;
                                            }
                                            "ArrowUp" => {
                                                ev.prevent_default();
                                                mention_index.set((cur + len - 1) % len);
                                                return;
                                            }
                                            "Enter" | "Tab" => {
                                                ev.prevent_default();
                                                insert_mention(candidates[cur].username.clone());
                                                return;
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                if key == "Enter"
                                    && !ev.shift_key()
                                    && !composer_body.get_untracked().trim().is_empty()
                                {
                                    ev.prevent_default();
                                    send_main_message();
                                }
                            }
                        />

                        <div class="mh-composer-bar">
                            <div class="mh-composer-tools">
                                <div class="mh-pop-wrap">
                                    <button
                                        id=TAG_MEDIA_BTN_ID
                                        type="button"
                                        class="af-v2-btn af-v2-btn--sm"
                                        data-variant="ghost"
                                        aria-label="Link a show or movie"
                                        title="Link a show or movie"
                                        aria-haspopup="dialog"
                                        aria-expanded=move || picker_open.get().to_string()
                                        on:click=move |_| toggle_picker()
                                    >
                                        <Icon name=IconName::Tag class="af-icon--sm" />
                                        <span class="mh-tool-full">"Link show/movie"</span>
                                        <span class="mh-tool-short" aria-hidden="true">"Tag"</span>
                                    </button>

                                    <Show when=move || picker_open.get()>
                                        <div class="mh-popover" role="dialog" aria-label="Tag Jellyfin media">
                                            <div class="af-v2-search">
                                                <Icon name=IconName::Search class="af-icon af-v2-search-icon" />
                                                <input
                                                    id=PICKER_SEARCH_ID
                                                    type="search"
                                                    class="af-v2-input"
                                                    placeholder="Search movies, shows, channels"
                                                    aria-label="Search media to tag"
                                                    prop:value=move || picker_query.get()
                                                    on:input=move |ev| {
                                                        let val = event_target_value(&ev);
                                                        picker_query.set(val.clone());
                                                        trigger_picker_search(val);
                                                    }
                                                />
                                            </div>
                                            <div class="mh-picker-results" aria-live="polite">
                                                {move || {
                                                    if picker_loading.get() {
                                                        return view! {
                                                            <span class="af-v2-section-meta">"Searching Jellyfin…"</span>
                                                        }
                                                        .into_any();
                                                    }
                                                    if let Some(err) = picker_error.get() {
                                                        return view! {
                                                            <span class="af-v2-section-meta mh-picker-error">{err}</span>
                                                        }
                                                        .into_any();
                                                    }
                                                    let items = picker_results.get();
                                                    if items.is_empty() {
                                                        let msg = if picker_query.get().trim().is_empty() {
                                                            "Type a title to tag it in your message."
                                                        } else {
                                                            "No matching titles found."
                                                        };
                                                        return view! {
                                                            <span class="af-v2-section-meta">{msg}</span>
                                                        }
                                                        .into_any();
                                                    }
                                                    items
                                                        .into_iter()
                                                        .map(|item| {
                                                            let mref = media_item_to_ref(&item);
                                                            let meta = match (item.year, item.subtitle.as_deref()) {
                                                                (Some(y), Some(s)) => format!("{} · {y} · {s}", item.kind.label()),
                                                                (Some(y), None) => format!("{} · {y}", item.kind.label()),
                                                                (None, Some(s)) => format!("{} · {s}", item.kind.label()),
                                                                (None, None) => item.kind.label().to_string(),
                                                            };
                                                            view! {
                                                                <button
                                                                    type="button"
                                                                    class="mh-picker-item"
                                                                    on:click=move |_| {
                                                                        composer_media.set(Some(mref.clone()));
                                                                        picker_open.set(false);
                                                                        schedule_main_draft_push();
                                                                        focus_by_id("discuss-composer-input");
                                                                    }
                                                                >
                                                                    <span class="mh-picker-item-title">{item.title}</span>
                                                                    <span class="mh-picker-item-meta">{meta}</span>
                                                                </button>
                                                            }
                                                        })
                                                        .collect_view()
                                                        .into_any()
                                                }}
                                            </div>
                                        </div>
                                    </Show>
                                </div>

                                <button
                                    type="button"
                                    class=move || {
                                        if show_thread_title.get() {
                                            "af-v2-btn af-v2-btn--sm af-v2-btn--active"
                                        } else {
                                            "af-v2-btn af-v2-btn--sm"
                                        }
                                    }
                                    data-variant="ghost"
                                    aria-label="Add a topic headline"
                                    title="Add a topic headline"
                                    aria-pressed=move || show_thread_title.get().to_string()
                                    on:click=move |_| {
                                        let opening = !show_thread_title.get_untracked();
                                        show_thread_title.set(opening);
                                        if opening {
                                            spawn_local(async move {
                                                TimeoutFuture::new(0).await;
                                                focus_by_id("discuss-thread-title");
                                            });
                                        } else {
                                            schedule_main_draft_push();
                                        }
                                    }
                                >
                                    <Icon name=IconName::Hash class="af-icon--sm" />
                                    <span class="mh-tool-full">"Add headline"</span>
                                    <span class="mh-tool-short" aria-hidden="true">"Topic"</span>
                                </button>

                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm"
                                    data-variant="ghost"
                                    aria-label="Hide spoiler text"
                                    title="Hide spoiler text"
                                    on:click=move |_| insert_spoiler_snippet()
                                >
                                    <Icon name=IconName::EyeOff class="af-icon--sm" />
                                    <span class="mh-tool-full">"Hide spoiler"</span>
                                    <span class="mh-tool-short" aria-hidden="true">"Spoiler"</span>
                                </button>

                                {move || {
                                    let len = composer_body.with(|b| b.chars().count());
                                    (len >= MAX_CHAT_BODY_CHARS.saturating_sub(500)).then(|| {
                                        view! {
                                            <span class="af-v2-section-meta">
                                                {format!("{len}/{MAX_CHAT_BODY_CHARS}")}
                                            </span>
                                        }
                                    })
                                }}
                            </div>

                            <div class="af-v2-toolbar-group">
                                <span class="mh-composer-hint">
                                    "Enter to send · Shift+Enter for new line"
                                </span>
                                <button
                                    type="button"
                                    class="af-v2-btn-primary af-v2-btn-primary--sm"
                                    disabled=move || {
                                        sending.get() || composer_body.with(|b| b.trim().is_empty())
                                    }
                                    on:click=move |_| send_main_message()
                                >
                                    <Icon name=IconName::Send class="af-icon--sm" />
                                    <span>"Send"</span>
                                </button>
                            </div>
                        </div>
                    </div>
                    </Show>
                </div>
                    </div>

                    <Show when=move || search_open.get()>
                        <section
                            id=CHAT_SEARCH_PANEL_ID
                            class="mh-search-panel"
                            role="region"
                            aria-label="Chat search"
                        >
                            <div class="mh-search-panel-bar">
                                <div
                                    class="af-v2-seg mh-search-scope"
                                    role="group"
                                    aria-label="Search scope"
                                >
                                    <button
                                        type="button"
                                        class=move || {
                                            if search_scope.get() == SearchScope::AllChannels {
                                                "af-v2-seg-btn mh-search-scope-btn af-v2-seg-btn--active"
                                            } else {
                                                "af-v2-seg-btn mh-search-scope-btn"
                                            }
                                        }
                                        aria-pressed=move || {
                                            (search_scope.get() == SearchScope::AllChannels)
                                                .to_string()
                                        }
                                        on:click=move |_| {
                                            switch_search_scope(SearchScope::AllChannels)
                                        }
                                    >
                                        <Icon name=IconName::Globe class="af-icon--sm" />
                                        <span>"All channels & threads"</span>
                                    </button>
                                    <button
                                        type="button"
                                        class=move || {
                                            if search_scope.get() == SearchScope::CurrentChannel {
                                                "af-v2-seg-btn mh-search-scope-btn af-v2-seg-btn--active"
                                            } else {
                                                "af-v2-seg-btn mh-search-scope-btn"
                                            }
                                        }
                                        aria-pressed=move || {
                                            (search_scope.get() == SearchScope::CurrentChannel)
                                                .to_string()
                                        }
                                        on:click=move |_| {
                                            switch_search_scope(SearchScope::CurrentChannel)
                                        }
                                    >
                                        {move || {
                                            let info = current_channel_info();
                                            let icon_name = channel_icon(&info.icon);
                                            view! { <Icon name=icon_name class="af-icon--sm" /> }
                                        }}
                                        <span class="mh-search-scope-ch-label">
                                            {current_channel_label}
                                        </span>
                                        {move || {
                                            is_current_channel_archived.get().then(|| {
                                                view! { <Chip tone="neutral" xs=true>"Archived"</Chip> }
                                            })
                                        }}
                                    </button>
                                </div>
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm mh-search-close-btn"
                                    data-variant="ghost"
                                    aria-label="Close search"
                                    title="Close search (Esc)"
                                    on:click=move |_| close_search_panel(true)
                                >
                                    <Icon name=IconName::X class="af-icon--sm" />
                                    <span>"Close"</span>
                                </button>
                            </div>

                            <div class="mh-search-meta-bar">
                                <div class="mh-search-status" role="status" aria-live="polite">
                                    {move || {
                                        let q = search_query.get();
                                        let trimmed = q.trim();
                                        let scope = search_scope.get();
                                        let ch_label = current_channel_label();
                                        let ch_archived = is_current_channel_archived.get();
                                        if search_loading.get() {
                                            if search_results.with(Vec::is_empty) {
                                                "Searching messages…".to_string()
                                            } else {
                                                "Updating results…".to_string()
                                            }
                                        } else if search_error.get().is_some() {
                                            "Search paused".to_string()
                                        } else if trimmed.is_empty() {
                                            match (scope, ch_archived) {
                                                (SearchScope::AllChannels, true) => {
                                                    "Global search covers active channels & threads. Switch to this channel to search archived history.".to_string()
                                                }
                                                (SearchScope::AllChannels, false) => {
                                                    "Search across all active channels and thread replies".to_string()
                                                }
                                                (SearchScope::CurrentChannel, true) => {
                                                    format!("Searching archived channel {ch_label} (read-only)")
                                                }
                                                (SearchScope::CurrentChannel, false) => {
                                                    format!("Search messages and thread replies in {ch_label}")
                                                }
                                            }
                                        } else if search_has_run.get() {
                                            let count = search_results.with(Vec::len);
                                            format_search_count_summary(
                                                count,
                                                search_has_more.get(),
                                                search_committed_scope.get(),
                                                &ch_label,
                                            )
                                        } else {
                                            "Press Enter or pause typing to search".to_string()
                                        }
                                    }}
                                </div>
                                <span class="mh-search-kbd-hint" aria-hidden="true">
                                    "↑↓ navigate · Enter open · Esc close"
                                </span>
                            </div>

                            <div class="mh-search-body af-v2-scroll">
                                {move || {
                                    let q_raw = search_query.get();
                                    let trimmed = q_raw.trim().to_string();
                                    let scope = search_scope.get();
                                    let ch_label = current_channel_label();
                                    let ch_archived = is_current_channel_archived.get();

                                    if trimmed.is_empty() {
                                        let title = match scope {
                                            SearchScope::AllChannels => {
                                                "Search all channels & threads".to_string()
                                            }
                                            SearchScope::CurrentChannel => {
                                                format!("Search in {ch_label}")
                                            }
                                        };
                                        let hint = match (scope, ch_archived) {
                                            (SearchScope::AllChannels, true) => {
                                                "Type keywords, a topic, or a movie/show title. Global search covers active channels; switch scope to search this archived channel.".to_string()
                                            }
                                            (SearchScope::AllChannels, false) => {
                                                "Type keywords, a topic, or a tagged show or movie. Matches both top-level messages and thread replies.".to_string()
                                            }
                                            (SearchScope::CurrentChannel, true) => {
                                                "Search past messages and thread replies in this archived, read-only channel.".to_string()
                                            }
                                            (SearchScope::CurrentChannel, false) => {
                                                format!("Search top-level messages and thread replies in {ch_label}.")
                                            }
                                        };
                                        return view! {
                                            <EmptyState icon=IconName::Search title=title hint=hint>
                                                {(scope == SearchScope::AllChannels && ch_archived).then(|| {
                                                    let btn_label = format!("Search {ch_label} (archived)");
                                                    view! {
                                                        <button
                                                            type="button"
                                                            class="af-v2-btn af-v2-btn--sm"
                                                            on:click=move |_| {
                                                                switch_search_scope(SearchScope::CurrentChannel);
                                                                focus_by_id(CHAT_SEARCH_INPUT_ID);
                                                            }
                                                        >
                                                            {btn_label}
                                                        </button>
                                                    }
                                                })}
                                            </EmptyState>
                                        }
                                        .into_any();
                                    }

                                    let results = search_results.get();
                                    if let Some(err) = search_error.get() {
                                        if results.is_empty() || !search_loading.get() {
                                            return view! {
                                                <div class="mh-search-callout-wrap">
                                                    {render_search_error_callout(err, false)}
                                                </div>
                                            }
                                            .into_any();
                                        }
                                    }

                                    if search_loading.get() && results.is_empty() {
                                        return view! {
                                            <div class="mh-search-skeleton-list" aria-hidden="true">
                                                {(0..4)
                                                    .map(|_| view! { <div class="af-v2-skeleton mh-search-skeleton-row" /> })
                                                    .collect_view()}
                                            </div>
                                        }
                                        .into_any();
                                    }

                                    if search_has_run.get() && results.is_empty() {
                                        let committed_q = search_committed_query.get();
                                        let display_q = if committed_q.is_empty() {
                                            trimmed
                                        } else {
                                            committed_q
                                        };
                                        let committed_scope = search_committed_scope.get();
                                        let hint = match (committed_scope, ch_archived) {
                                            (SearchScope::CurrentChannel, _) => {
                                                format!("Nothing matched “{display_q}” in {ch_label}.")
                                            }
                                            (SearchScope::AllChannels, true) => {
                                                format!("Nothing matched “{display_q}” in active channels. Archived channels are excluded from global search.")
                                            }
                                            (SearchScope::AllChannels, false) => {
                                                format!("Nothing matched “{display_q}” across active channels and threads. Try fewer keywords or a shorter prefix.")
                                            }
                                        };
                                        return view! {
                                            <EmptyState
                                                icon=IconName::Search
                                                title="No matching messages"
                                                hint=hint
                                            >
                                                <div class="af-v2-toolbar-group">
                                                    {(committed_scope == SearchScope::CurrentChannel).then(|| {
                                                        view! {
                                                            <button
                                                                type="button"
                                                                class="af-v2-btn af-v2-btn--sm"
                                                                data-tone="accent"
                                                                on:click=move |_| {
                                                                    switch_search_scope(SearchScope::AllChannels)
                                                                }
                                                            >
                                                                <Icon name=IconName::Globe class="af-icon--sm" />
                                                                <span>"Search all channels & threads"</span>
                                                            </button>
                                                        }
                                                    })}
                                                    {(committed_scope == SearchScope::AllChannels && ch_archived).then(|| {
                                                        let btn_label = format!("Search {ch_label} (archived)");
                                                        view! {
                                                            <button
                                                                type="button"
                                                                class="af-v2-btn af-v2-btn--sm"
                                                                data-tone="accent"
                                                                on:click=move |_| {
                                                                    switch_search_scope(SearchScope::CurrentChannel)
                                                                }
                                                            >
                                                                {btn_label}
                                                            </button>
                                                        }
                                                    })}
                                                    <button
                                                        type="button"
                                                        class="af-v2-btn af-v2-btn--sm"
                                                        data-variant="ghost"
                                                        on:click=move |_| {
                                                            clear_chat_search();
                                                            focus_by_id(CHAT_SEARCH_INPUT_ID);
                                                        }
                                                    >
                                                        "Clear search"
                                                    </button>
                                                </div>
                                            </EmptyState>
                                        }
                                        .into_any();
                                    }

                                    let active_q = search_committed_query.get();
                                    let active_channels = channels.get();
                                    let loaded_ch = loaded_channel.get();
                                    let chs_loaded = channels_loaded.get();
                                    let total_results = results.len();

                                    view! {
                                        <ul
                                            id="discuss-search-results"
                                            class="mh-search-hit-list"
                                            aria-label="Search results"
                                        >
                                            {results
                                                .into_iter()
                                                .enumerate()
                                                .map(|(idx, msg)| {
                                                    let meta = resolve_search_channel_meta(
                                                        &msg.channel_slug,
                                                        &active_channels,
                                                        loaded_ch.as_ref(),
                                                        chs_loaded,
                                                    );
                                                    let hit_kind = classify_search_hit(&msg);
                                                    let primary_target =
                                                        primary_jump_target(&msg, meta.archived);
                                                    let secondary_thread_target = match &hit_kind {
                                                        SearchHitKind::ChannelMessage {
                                                            thread_title,
                                                            reply_count,
                                                        } if *reply_count > 0
                                                            || thread_title.is_some() =>
                                                        {
                                                            thread_jump_target(&msg, meta.archived)
                                                        }
                                                        _ => None,
                                                    };
                                                    let secondary_channel_target = match &hit_kind {
                                                        SearchHitKind::ThreadReply { .. } => {
                                                            channel_jump_target(&msg, meta.archived)
                                                        }
                                                        _ => None,
                                                    };

                                                    let masked_body =
                                                        mask_spoilers_for_snippet(&msg.body);
                                                    let snippet = excerpt_around_match(
                                                        &masked_body,
                                                        &active_q,
                                                        CHAT_SEARCH_SNIPPET_MAX_CHARS,
                                                    );
                                                    let time_full = fmt_date_time(&msg.created_at);
                                                    let time_rel = fmt_relative_time(&msg.created_at);
                                                    let author_name = clean_display_name(&msg.author.display_name);
                                                    let author_is_admin = msg.author.is_admin;
                                                    let edited = msg.edited_at.is_some();
                                                    let is_pinned = msg.pinned && msg.parent_id.is_none();
                                                    let media_ref = msg.media_ref.clone();
                                                    let (kind_cls, kind_icon, kind_label, cue_label) =
                                                        match &hit_kind {
                                                            SearchHitKind::ThreadReply { .. } => (
                                                                "mh-search-kind-badge mh-search-kind-badge--reply",
                                                                IconName::CornerDownRight,
                                                                "Thread reply".to_string(),
                                                                "Open reply in thread",
                                                            ),
                                                            SearchHitKind::ChannelMessage {
                                                                thread_title,
                                                                reply_count,
                                                            } if *reply_count > 0
                                                                || thread_title.is_some() =>
                                                            {
                                                                let lbl = if *reply_count > 0 {
                                                                    format!(
                                                                        "Thread · {}",
                                                                        reply_count_label(*reply_count)
                                                                    )
                                                                } else {
                                                                    "Thread".to_string()
                                                                };
                                                                (
                                                                    "mh-search-kind-badge mh-search-kind-badge--thread",
                                                                    IconName::MessageSquare,
                                                                    lbl,
                                                                    "Jump to channel message",
                                                                )
                                                            }
                                                            SearchHitKind::ChannelMessage { .. } => (
                                                                "mh-search-kind-badge",
                                                                IconName::Hash,
                                                                "Channel message".to_string(),
                                                                "Jump to message",
                                                            ),
                                                        };
                                                    let topic_title = match &hit_kind {
                                                        SearchHitKind::ChannelMessage {
                                                            thread_title,
                                                            ..
                                                        } => thread_title.clone(),
                                                        SearchHitKind::ThreadReply { .. } => None,
                                                    };
                                                    let hit_dom_id =
                                                        format!("discuss-search-hit-{idx}");
                                                    let active_q_topic = active_q.clone();
                                                    let active_q_snip = active_q.clone();
                                                    let active_q_media = active_q.clone();
                                                    let meta_label = meta.label.clone();
                                                    let meta_label_ch_btn = meta.label.clone();

                                                    view! {
                                                        <li
                                                            class=move || {
                                                                if search_active_index.get() == Some(idx) {
                                                                    "mh-search-hit mh-search-hit--active"
                                                                } else {
                                                                    "mh-search-hit"
                                                                }
                                                            }
                                                        >
                                                            <button
                                                                id=hit_dom_id
                                                                type="button"
                                                                class="mh-search-hit-main"
                                                                on:focus=move |_| {
                                                                    search_active_index.set(Some(idx));
                                                                }
                                                                on:keydown=move |ev: leptos::ev::KeyboardEvent| {
                                                                    let key = ev.key();
                                                                    if let Some(next) = search_result_step(
                                                                        Some(idx),
                                                                        total_results,
                                                                        &key,
                                                                    ) {
                                                                        ev.prevent_default();
                                                                        match next {
                                                                            Some(next_idx) => {
                                                                                search_active_index
                                                                                    .set(Some(next_idx));
                                                                                focus_by_id(&format!(
                                                                                    "discuss-search-hit-{next_idx}"
                                                                                ));
                                                                            }
                                                                            None => {
                                                                                search_active_index.set(None);
                                                                                focus_by_id(CHAT_SEARCH_INPUT_ID);
                                                                            }
                                                                        }
                                                                    }
                                                                }
                                                                on:click=move |_| {
                                                                    if let Some(target) = primary_target.clone() {
                                                                        execute_search_jump(target);
                                                                    }
                                                                }
                                                            >
                                                                <span class="mh-search-hit-context">
                                                                    <span class="mh-search-channel-tag">
                                                                        <Icon name=meta.icon class="af-icon--sm" />
                                                                        <span>{meta_label}</span>
                                                                    </span>
                                                                    {meta.archived.then(|| {
                                                                        view! { <Chip tone="neutral" xs=true>"Archived"</Chip> }
                                                                    })}
                                                                    <span class=kind_cls>
                                                                        <Icon name=kind_icon class="af-icon--sm" />
                                                                        <span>{kind_label}</span>
                                                                    </span>
                                                                    <span
                                                                        class="mh-search-hit-time"
                                                                        title=time_full
                                                                    >
                                                                        {time_rel}
                                                                    </span>
                                                                </span>

                                                                <span class="mh-search-hit-author-row">
                                                                    <Avatar user=msg.author.clone() size="sm" />
                                                                    <span class="mh-msg-author">{author_name}</span>
                                                                    {author_is_admin.then(|| {
                                                                        view! { <Chip tone="accent" xs=true>"Admin"</Chip> }
                                                                    })}
                                                                    {edited.then(|| {
                                                                        view! { <span class="mh-msg-edited">"(edited)"</span> }
                                                                    })}
                                                                    {is_pinned.then(|| {
                                                                        view! {
                                                                            <span class="mh-msg-pin-cue">
                                                                                <Icon name=IconName::Pin class="af-icon--sm" />
                                                                                <span>"Pinned"</span>
                                                                            </span>
                                                                        }
                                                                    })}
                                                                </span>

                                                                {topic_title.map(|t| {
                                                                    view! {
                                                                        <span class="mh-search-hit-topic">
                                                                            {render_highlighted_text(&t, &active_q_topic)}
                                                                        </span>
                                                                    }
                                                                })}

                                                                <span class="mh-search-hit-snippet">
                                                                    {render_highlighted_text(&snippet, &active_q_snip)}
                                                                </span>

                                                                {media_ref.map(|media| {
                                                                    let m_icon = search_media_icon(media.kind);
                                                                    let m_kind = media.kind.label();
                                                                    let m_title = match media.year {
                                                                        Some(y) => format!("{} ({y})", media.title),
                                                                        None => media.title,
                                                                    };
                                                                    view! {
                                                                        <span class="mh-search-hit-media">
                                                                            <Icon name=m_icon class="af-icon--sm" />
                                                                            <span class="mh-search-hit-media-kind">{m_kind}</span>
                                                                            <span class="mh-search-hit-media-title">
                                                                                {render_highlighted_text(&m_title, &active_q_media)}
                                                                            </span>
                                                                        </span>
                                                                    }
                                                                })}

                                                                <span class="mh-search-hit-cue">
                                                                    <span>{cue_label}</span>
                                                                    <Icon name=IconName::ChevronRight class="af-icon--sm" />
                                                                </span>
                                                            </button>

                                                            {(secondary_thread_target.is_some()
                                                                || secondary_channel_target.is_some())
                                                            .then(|| {
                                                                view! {
                                                                    <div class="mh-search-hit-actions">
                                                                        {secondary_thread_target.map(|target| {
                                                                            view! {
                                                                                <button
                                                                                    type="button"
                                                                                    class="af-v2-btn af-v2-btn--xs mh-search-hit-action"
                                                                                    data-variant="ghost"
                                                                                    on:click=move |_| {
                                                                                        execute_search_jump(target.clone())
                                                                                    }
                                                                                >
                                                                                    <Icon name=IconName::MessageSquare class="af-icon--sm" />
                                                                                    <span>"Open thread"</span>
                                                                                </button>
                                                                            }
                                                                        })}
                                                                        {secondary_channel_target.map(|target| {
                                                                            let ch_aria = format!(
                                                                                "Open channel {meta_label_ch_btn}"
                                                                            );
                                                                            view! {
                                                                                <button
                                                                                    type="button"
                                                                                    class="af-v2-btn af-v2-btn--xs mh-search-hit-action"
                                                                                    data-variant="ghost"
                                                                                    aria-label=ch_aria
                                                                                    on:click=move |_| {
                                                                                        execute_search_jump(target.clone())
                                                                                    }
                                                                                >
                                                                                    <Icon name=IconName::Hash class="af-icon--sm" />
                                                                                    <span>"View channel"</span>
                                                                                </button>
                                                                            }
                                                                        })}
                                                                    </div>
                                                                }
                                                            })}
                                                        </li>
                                                    }
                                                })
                                                .collect_view()}
                                        </ul>

                                        <div class="mh-search-footer">
                                            {move || {
                                                search_load_more_error.get().map(|err| {
                                                    render_search_error_callout(err, true)
                                                })
                                            }}
                                            {move || {
                                                if search_has_more.get() {
                                                    Some(
                                                        view! {
                                                            <button
                                                                type="button"
                                                                class="af-v2-btn af-v2-btn--sm mh-search-load-more"
                                                                data-variant="ghost"
                                                                disabled=move || {
                                                                    search_loading_more.get()
                                                                        || search_loading.get()
                                                                        || search_retry_countdown.get() > 0
                                                                }
                                                                on:click=move |_| load_more_search()
                                                            >
                                                                {move || {
                                                                    if search_loading_more.get() {
                                                                        "Loading more results…"
                                                                    } else {
                                                                        "Load more results"
                                                                    }
                                                                }}
                                                            </button>
                                                        }
                                                        .into_any(),
                                                    )
                                                } else if search_offset.get() > CHAT_SEARCH_PAGE_SIZE {
                                                    Some(
                                                        view! {
                                                            <span class="af-v2-section-meta mh-search-end-note">
                                                                "End of results"
                                                            </span>
                                                        }
                                                        .into_any(),
                                                    )
                                                } else {
                                                    None
                                                }
                                            }}
                                        </div>
                                    }
                                    .into_any()
                                }}
                            </div>
                        </section>
                    </Show>
                </div>
            </div>

            {move || {
                let rail = rail_open.get();
                let thread = active_thread_id.with(|t| t.is_some());
                (rail || thread).then(|| {
                    let mut cls = String::from("mh-discuss-scrim");
                    if rail {
                        cls.push_str(" mh-discuss-scrim--rail");
                    }
                    if thread {
                        cls.push_str(" mh-discuss-scrim--thread");
                    }
                    view! {
                        <div
                            class=cls
                            aria-hidden="true"
                            on:click=move |_| {
                                rail_open.set(false);
                                close_thread();
                            }
                        />
                    }
                })
            }}

            {move || {
                active_thread_id.get().map(|tid| {
                    view! {
                        <aside class="mh-thread-pane" aria-label="Thread">
                            <div class="mh-thread-head">
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm mh-thread-back"
                                    data-variant="ghost"
                                    on:click=move |_| close_thread()
                                >
                                    <Icon name=IconName::ChevronLeft class="af-icon--sm" />
                                    <span>"Back"</span>
                                </button>
                                <div class="mh-thread-head-copy">
                                    <h2 class="mh-dialog-title">
                                        {move || {
                                            thread_root
                                                .get()
                                                .and_then(|r| r.thread_title)
                                                .unwrap_or_else(|| "Thread".to_string())
                                        }}
                                    </h2>
                                    <span class="af-v2-section-meta">
                                        {move || format!("in {}", current_channel_label())}
                                    </span>
                                </div>
                                <button
                                    type="button"
                                    class="af-v2-icon-btn af-v2-icon-btn--sm mh-thread-close"
                                    data-variant="ghost"
                                    aria-label="Close thread"
                                    on:click=move |_| close_thread()
                                >
                                    <Icon name=IconName::X class="af-icon--sm" />
                                </button>
                            </div>

                            <div node_ref=thread_replies_ref class="mh-thread-replies af-v2-scroll">
                                {move || {
                                    thread_root.get().map(|root| {
                                        view! {
                                            <div class="mh-thread-root">
                                                <div class="mh-msg-head">
                                                    <Avatar user=root.author.clone() size="sm" />
                                                    <span class="mh-msg-author">{clean_display_name(&root.author.display_name)}</span>
                                                    {root.author.is_admin.then(|| view! { <Chip tone="accent" xs=true>"Admin"</Chip> })}
                                                    <span class="mh-msg-time" title=fmt_date_time(&root.created_at)>
                                                        {fmt_relative_time(&root.created_at)}
                                                    </span>
                                                    {root.edited_at.as_ref().map(|_| view! { <span class="mh-msg-edited">"(edited)"</span> })}
                                                </div>
                                                {render_rich_body(
                                                    &root.id,
                                                    &root.body,
                                                    revealed_spoilers,
                                                    viewer_username_untracked().as_deref(),
                                                    false,
                                                )}
                                                {root.media_ref.map(|media| {
                                                    view! {
                                                        <div class="mh-msg-media">
                                                            <MediaTagChip media=media />
                                                        </div>
                                                    }
                                                })}
                                            </div>
                                        }
                                    })
                                }}

                                <div class="mh-thread-divider">
                                    {move || {
                                        let loaded = thread_replies.with(|r| r.len());
                                        let total = thread_root
                                            .with(|opt| opt.as_ref().map(|r| r.reply_count).unwrap_or(0))
                                            .max(loaded as i64);
                                        if thread_loading.get() && loaded == 0 {
                                            "Loading replies…".to_string()
                                        } else if loaded == 0 {
                                            "No replies yet".to_string()
                                        } else if thread_has_more.get() && total > loaded as i64 {
                                            format!("Showing {loaded} of {total} replies")
                                        } else {
                                            reply_count_label(total)
                                        }
                                    }}
                                </div>

                                {move || {
                                    thread_has_more.get().then(|| {
                                        if thread_limit.get() < MAX_THREAD_REPLY_LIMIT {
                                            view! {
                                                <button
                                                    type="button"
                                                    class="af-v2-btn af-v2-btn--sm mh-load-earlier mh-thread-load-earlier"
                                                    data-variant="ghost"
                                                    disabled=move || thread_loading_more.get()
                                                    on:click=load_earlier_thread_replies
                                                >
                                                    {move || {
                                                        if thread_loading_more.get() {
                                                            "Loading earlier replies…"
                                                        } else {
                                                            "Show earlier replies"
                                                        }
                                                    }}
                                                </button>
                                            }
                                            .into_any()
                                        } else {
                                            view! {
                                                <div class="mh-thread-limit-note" role="note">
                                                    {format!(
                                                        "Showing the latest {MAX_THREAD_REPLY_LIMIT} replies"
                                                    )}
                                                </div>
                                            }
                                            .into_any()
                                        }
                                    })
                                }}

                                <For
                                    each=move || thread_replies.get()
                                    key=|r| {
                                        (
                                            r.id.clone(),
                                            r.edited_at.clone(),
                                            reactions_fingerprint(&r.reactions),
                                        )
                                    }
                                    children=move |reply| render_msg(reply, false, true)
                                />
                            </div>

                            <div class="mh-composer-wrap">
                                <div class="mh-typing-bar" aria-live="polite">
                                    {move || {
                                        let ch = active_channel.get();
                                        let now = js_sys::Date::now();
                                        let typers: Vec<UserSummary> = typing_entries
                                            .get()
                                            .into_iter()
                                            .filter(|(c, p, _, ts)| {
                                                c == &ch
                                                    && p.as_deref() == Some(tid.as_str())
                                                    && now - *ts <= 4000.0
                                            })
                                            .map(|(_, _, u, _)| u)
                                            .collect();
                                        format_typing_line(&typers).unwrap_or_default()
                                    }}
                                </div>
                                {move || {
                                    reply_draft_notice.get().map(|(dev_label, pending_reply)| {
                                        view! {
                                            <div class="mh-draft-sync-bar" role="status">
                                                <span>
                                                    {if pending_reply.is_some() {
                                                        format!("Draft updated on {dev_label}")
                                                    } else {
                                                        format!("Live draft from {dev_label}")
                                                    }}
                                                </span>
                                                {pending_reply.map(|body| {
                                                    view! {
                                                        <button
                                                            type="button"
                                                            class="af-v2-btn af-v2-btn--xs"
                                                            data-tone="accent"
                                                            on:click=move |_| {
                                                                reply_body.set(body.clone());
                                                                reply_draft_notice.set(Some((dev_label.clone(), None)));
                                                            }
                                                        >
                                                            "Apply"
                                                        </button>
                                                    }
                                                })}
                                            </div>
                                        }
                                    })
                                }}
                                <Show
                                    when=move || !is_current_channel_archived.get()
                                    fallback=move || {
                                        view! {
                                            <div class="mh-archived-banner mh-archived-banner--compact" role="status">
                                                <Icon name=IconName::Lock class="af-icon--sm" />
                                                <div class="mh-archived-banner-copy">
                                                    <strong>"This channel was archived"</strong>
                                                    <span>"Replies are turned off for archived channels."</span>
                                                </div>
                                            </div>
                                        }
                                    }
                                >
                                <div class="mh-composer">
                                    <textarea
                                        id="discuss-thread-reply"
                                        class="mh-composer-input"
                                        rows=2
                                        placeholder="Reply in thread"
                                        aria-label="Reply in thread"
                                        maxlength=MAX_CHAT_BODY_CHARS as i64
                                        prop:value=move || reply_body.get()
                                        on:input=move |ev| {
                                            reply_body.set(event_target_value(&ev));
                                            emit_typing(active_thread_id.get_untracked());
                                            schedule_reply_draft_push();
                                        }
                                        on:keydown=move |ev: leptos::ev::KeyboardEvent| {
                                            if ev.key() == "Enter"
                                                && !ev.shift_key()
                                                && !ev.is_composing()
                                                && !reply_body.get_untracked().trim().is_empty()
                                            {
                                                ev.prevent_default();
                                                send_thread_reply();
                                            }
                                        }
                                    />
                                    <div class="mh-composer-bar">
                                        <div class="mh-composer-tools">
                                            <button
                                                type="button"
                                                class="af-v2-btn af-v2-btn--sm"
                                                data-variant="ghost"
                                                aria-label="Hide spoiler text"
                                                title="Hide spoiler text"
                                                on:click=move |_| insert_thread_spoiler_snippet()
                                            >
                                                <Icon name=IconName::EyeOff class="af-icon--sm" />
                                                <span class="mh-tool-full">"Hide spoiler"</span>
                                                <span class="mh-tool-short" aria-hidden="true">"Spoiler"</span>
                                            </button>
                                        </div>
                                        <div class="af-v2-toolbar-group">
                                            <span class="mh-composer-hint">"Enter to reply"</span>
                                            <button
                                                type="button"
                                                class="af-v2-btn af-v2-btn--sm"
                                                data-tone="accent"
                                                disabled=move || {
                                                    reply_sending.get() || reply_body.with(|b| b.trim().is_empty())
                                                }
                                                on:click=move |_| send_thread_reply()
                                            >
                                                <Icon name=IconName::Send class="af-icon--sm" />
                                                <span>"Reply"</span>
                                            </button>
                                        </div>
                                    </div>
                                </div>
                                </Show>
                            </div>
                        </aside>
                    }
                })
            }}
            <ReportMessageModal target=report_modal_target />
        </section>
    }
}

#[cfg(test)]
mod tests {
    use mchub_models::{ChannelSummary, ChatMessage, UserSummary, MAX_SEARCH_QUERY_CHARS};

    use super::{
        apply_search_page, channel_draft_pending, channel_jump_target, channel_list_state,
        classify_search_error, classify_search_hit, draft_channel, excerpt_around_match,
        extract_discuss_thread_id, extract_retry_seconds, format_search_count_summary,
        mask_spoilers_for_snippet, next_thread_limit, primary_jump_target,
        resolve_search_channel_meta, search_result_step, should_clear_stale_thread,
        split_highlight_spans, stream_state_for, strip_thread_query, thread_jump_target,
        ChannelListState, ChatComposerDraft, ChatSearchError, SearchHitKind, SearchJumpTarget,
        SearchScope, StreamState, INITIAL_THREAD_REPLY_LIMIT, MAX_THREAD_REPLY_LIMIT,
    };
    use crate::api::{build_chat_search_url, ApiErr, ChatSearchResponse, CHAT_SEARCH_MAX_OFFSET};
    use crate::icons::IconName;

    #[test]
    fn sharing_to_chat_keeps_text_that_was_not_sent() {
        let song = || mchub_models::MediaRef {
            item_id: None,
            title: "Night Ferry".to_string(),
            kind: mchub_models::MediaKind::Music,
            subtitle: None,
            year: None,
            tmdb_id: None,
        };
        let empty = ChatComposerDraft::default().with_shared(song(), Some("A lyric".to_string()));
        assert_eq!(empty.body, "A lyric");
        assert!(empty.media_ref.is_some());

        let typed = ChatComposerDraft {
            body: "Dinner at eight?\n".to_string(),
            thread_title: "Tonight".to_string(),
            media_ref: None,
        };
        let shared = typed.clone().with_shared(song(), None);
        assert_eq!(shared.body, typed.body);
        let shared = typed.with_shared(song(), Some("A lyric".to_string()));
        assert_eq!(shared.body, "Dinner at eight?\nA lyric");
        assert_eq!(shared.thread_title, "Tonight");
        // Sharing the same line twice does not repeat it.
        let again = shared.with_shared(song(), Some("A lyric".to_string()));
        assert_eq!(again.body, "Dinner at eight?\nA lyric");
    }

    fn sample_user() -> UserSummary {
        UserSummary {
            id: "u1".to_string(),
            username: "alex".to_string(),
            display_name: "Alex".to_string(),
            is_admin: false,
            has_avatar: false,
            avatar_url: None,
        }
    }

    fn sample_message(id: &str, channel_slug: &str, parent_id: Option<&str>) -> ChatMessage {
        ChatMessage {
            id: id.to_string(),
            channel_slug: channel_slug.to_string(),
            parent_id: parent_id.map(str::to_string),
            thread_title: None,
            author: sample_user(),
            body: format!("Body for {id}"),
            media_ref: None,
            pinned: false,
            reply_count: 0,
            last_reply_at: None,
            created_at: "2026-12-12T18:00:00Z".to_string(),
            edited_at: None,
            reactions: Vec::new(),
        }
    }

    fn sample_channel(slug: &str, name: &str, icon: &str, archived: bool) -> ChannelSummary {
        ChannelSummary {
            slug: slug.to_string(),
            name: name.to_string(),
            description: String::new(),
            icon: icon.to_string(),
            sort_order: 0,
            message_count: 10,
            thread_count: 2,
            last_message_at: None,
            unread_count: 0,
            last_read_message_id: None,
            archived_at: archived.then(|| "2026-12-10T00:00:00Z".to_string()),
            created_by: None,
        }
    }

    #[test]
    fn thread_limit_steps_up_to_server_cap() {
        assert_eq!(next_thread_limit(0), INITIAL_THREAD_REPLY_LIMIT);
        assert_eq!(next_thread_limit(50), 100);
        assert_eq!(next_thread_limit(100), 200);
        assert_eq!(next_thread_limit(200), MAX_THREAD_REPLY_LIMIT);
        assert_eq!(next_thread_limit(250), MAX_THREAD_REPLY_LIMIT);
    }

    #[test]
    fn should_clear_stale_thread_only_for_active_404() {
        assert!(should_clear_stale_thread(404, true));
        assert!(!should_clear_stale_thread(404, false));
        assert!(!should_clear_stale_thread(500, true));
        assert!(!should_clear_stale_thread(401, true));
        assert!(!should_clear_stale_thread(403, true));
        assert!(!should_clear_stale_thread(0, true));
    }

    #[test]
    fn strip_thread_query_removes_only_thread_param() {
        assert_eq!(
            strip_thread_query("/discuss?channel=tv&thread=m1"),
            "/discuss?channel=tv"
        );
        assert_eq!(
            strip_thread_query("/discuss?thread=m1&channel=movies"),
            "/discuss?channel=movies"
        );
        assert_eq!(strip_thread_query("/discuss?thread=m1"), "/discuss");
        assert_eq!(
            strip_thread_query("/discuss?channel=tv&%74hread=m1"),
            "/discuss?channel=tv"
        );
        assert_eq!(
            strip_thread_query("/discuss?channel=tv"),
            "/discuss?channel=tv"
        );
        assert_eq!(strip_thread_query("/discuss"), "/discuss");
        assert_eq!(
            strip_thread_query("/discuss?channel=tv&thread=m1&foo=bar"),
            "/discuss?channel=tv&foo=bar"
        );
    }

    #[test]
    fn extract_discuss_thread_id_decodes_and_filters_routes() {
        assert_eq!(
            extract_discuss_thread_id("/discuss?channel=tv&thread=m1").as_deref(),
            Some("m1")
        );
        assert_eq!(
            extract_discuss_thread_id("/discuss?channel=tv&thread=m%2F1").as_deref(),
            Some("m/1")
        );
        assert_eq!(
            extract_discuss_thread_id("/discuss/?%74hread=m1#top").as_deref(),
            Some("m1")
        );
        assert_eq!(extract_discuss_thread_id("/discuss?channel=tv"), None);
        assert_eq!(extract_discuss_thread_id("/issues?thread=m1"), None);
    }

    #[test]
    fn search_url_builder_handles_global_scoped_encoding_clamps_and_validation() {
        assert_eq!(
            build_chat_search_url("  shield neb  ", None, 25, 0).as_deref(),
            Some("/api/hub/chat/search?q=shield%20neb&limit=25&offset=0")
        );
        assert_eq!(
            build_chat_search_url("???!", Some("movies"), 25, 50).as_deref(),
            Some("/api/hub/chat/search?q=%3F%3F%3F%21&limit=25&offset=50&channel=movies")
        );
        // Limit clamps to 1..=MAX_CHAT_PAGE_LIMIT (150); offset clamps to CHAT_SEARCH_MAX_OFFSET.
        assert_eq!(
            build_chat_search_url("dune", None, 0, 999_999).as_deref(),
            Some(
                format!("/api/hub/chat/search?q=dune&limit=1&offset={CHAT_SEARCH_MAX_OFFSET}")
                    .as_str()
            )
        );
        assert_eq!(
            build_chat_search_url("dune", Some("  "), 500, 10).as_deref(),
            Some("/api/hub/chat/search?q=dune&limit=150&offset=10")
        );
        // Empty, whitespace-only, overlong queries, and unsafe channel slugs are rejected.
        assert_eq!(build_chat_search_url("", None, 25, 0), None);
        assert_eq!(build_chat_search_url("   \t\n ", Some("tv"), 25, 0), None);
        let overlong = "a".repeat(MAX_SEARCH_QUERY_CHARS + 1);
        assert_eq!(build_chat_search_url(&overlong, None, 25, 0), None);
        assert_eq!(build_chat_search_url("dune", Some("../admin"), 25, 0), None);
        assert_eq!(
            build_chat_search_url("dune", Some("tv&admin=1"), 25, 0),
            None
        );
    }

    #[test]
    fn search_scope_switching_maps_channel_param_and_summary() {
        assert_eq!(SearchScope::AllChannels.channel_param("tv"), None);
        assert_eq!(SearchScope::CurrentChannel.channel_param("tv"), Some("tv"));
        assert_eq!(
            SearchScope::CurrentChannel.channel_param("vault"),
            Some("vault")
        );

        assert_eq!(
            format_search_count_summary(1, false, SearchScope::AllChannels, "TV shows"),
            "1 match across all channels & threads"
        );
        assert_eq!(
            format_search_count_summary(25, true, SearchScope::AllChannels, "TV shows"),
            "25+ matches across all channels & threads"
        );
        assert_eq!(
            format_search_count_summary(1, true, SearchScope::CurrentChannel, "Movies"),
            "1+ matches in Movies"
        );
        assert_eq!(
            format_search_count_summary(4, false, SearchScope::CurrentChannel, "Vault"),
            "4 matches in Vault"
        );
    }

    #[test]
    fn search_pagination_advances_offset_deduplicates_and_respects_has_more_caps() {
        let m1 = sample_message("m1", "tv", None);
        let m2 = sample_message("m2", "movies", Some("r1"));
        let page1 = apply_search_page(
            &[],
            0,
            ChatSearchResponse {
                query: "dune".to_string(),
                messages: vec![m1.clone(), m2.clone()],
                has_more: true,
            },
            false,
        );
        assert_eq!(page1.messages.len(), 2);
        assert_eq!(page1.offset, 2);
        assert!(page1.has_more);

        // Append page 2 with one overlapping row (e.g. concurrent insert shifted offset)
        // and one new row: dedupes in UI while advancing SQL offset by incoming count.
        let m3 = sample_message("m3", "tv", None);
        let page2 = apply_search_page(
            &page1.messages,
            page1.offset,
            ChatSearchResponse {
                query: "dune".to_string(),
                messages: vec![m2.clone(), m3.clone()],
                has_more: true,
            },
            true,
        );
        let ids: Vec<&str> = page2.messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["m1", "m2", "m3"]);
        assert_eq!(page2.offset, 4);
        assert!(page2.has_more);

        // Empty page terminates pagination even if server unexpectedly flags has_more.
        let page_empty = apply_search_page(
            &page2.messages,
            page2.offset,
            ChatSearchResponse {
                query: "dune".to_string(),
                messages: Vec::new(),
                has_more: true,
            },
            true,
        );
        assert_eq!(page_empty.messages.len(), 3);
        assert_eq!(page_empty.offset, 4);
        assert!(!page_empty.has_more);

        // Reaching server max offset terminates pagination.
        let page_capped = apply_search_page(
            &[m1],
            CHAT_SEARCH_MAX_OFFSET - 1,
            ChatSearchResponse {
                query: "dune".to_string(),
                messages: vec![m3],
                has_more: true,
            },
            true,
        );
        assert_eq!(page_capped.offset, CHAT_SEARCH_MAX_OFFSET);
        assert!(!page_capped.has_more);
    }

    #[test]
    fn search_response_deserializes_with_backward_compatible_defaults() {
        let minimal: ChatSearchResponse =
            serde_json::from_str("{}").expect("empty object defaults");
        assert_eq!(minimal.query, "");
        assert!(minimal.messages.is_empty());
        assert!(!minimal.has_more);

        let full: ChatSearchResponse =
            serde_json::from_str(r#"{"query":"chronosync","messages":[],"has_more":true}"#)
                .expect("standard response");
        assert_eq!(full.query, "chronosync");
        assert!(full.has_more);
    }

    #[test]
    fn archived_channel_metadata_resolves_across_active_loaded_and_fallback_states() {
        let active = vec![
            sample_channel("tv", "TV Shows", "tv", false),
            sample_channel("movies", "Movies", "film", false),
        ];
        let archived_loaded = sample_channel("vault", "Vault", "film", true);

        let tv = resolve_search_channel_meta("tv", &active, Some(&archived_loaded), true);
        assert_eq!(tv.label, "TV shows");
        assert_eq!(tv.icon, IconName::Tv);
        assert!(!tv.archived);

        let vault = resolve_search_channel_meta("vault", &active, Some(&archived_loaded), true);
        assert_eq!(vault.label, "Vault");
        assert_eq!(vault.icon, IconName::Film);
        assert!(vault.archived);

        // Channel missing from active list after channels have loaded is treated as archived.
        let old_loaded = resolve_search_channel_meta("old-room", &active, None, true);
        assert_eq!(old_loaded.label, "old room");
        assert!(old_loaded.archived);

        // Before channels finish loading, unknown slug is not prematurely flagged archived.
        let old_loading = resolve_search_channel_meta("old-room", &active, None, false);
        assert!(!old_loading.archived);
    }

    #[test]
    fn rate_limit_429_and_error_classification_extract_retry_guidance() {
        assert_eq!(
            extract_retry_seconds("Too many search requests. Wait 12s and try again."),
            Some(12)
        );
        assert_eq!(extract_retry_seconds("Please wait 5 seconds."), Some(5));
        assert_eq!(extract_retry_seconds("Wait 0s"), None);
        assert_eq!(extract_retry_seconds("Rate limit exceeded"), None);

        let err_429 = ApiErr {
            status: 429,
            code: "too_many_requests".to_string(),
            message: "Too many search requests. Wait 9s and try again.".to_string(),
        };
        assert_eq!(
            classify_search_error(&err_429),
            ChatSearchError::RateLimited {
                message: "Too many search requests. Wait 9s and try again.".to_string(),
                retry_secs: Some(9),
            }
        );

        let err_429_empty = ApiErr {
            status: 429,
            code: "http_429".to_string(),
            message: "   ".to_string(),
        };
        assert_eq!(
            classify_search_error(&err_429_empty),
            ChatSearchError::RateLimited {
                message: "Too many search requests. Wait a moment and try again.".to_string(),
                retry_secs: None,
            }
        );

        let err_500 = ApiErr {
            status: 500,
            code: "internal_error".to_string(),
            message: "Database busy".to_string(),
        };
        assert_eq!(
            classify_search_error(&err_500),
            ChatSearchError::Failed("Database busy".to_string())
        );
    }

    #[test]
    fn jump_target_helpers_distinguish_channel_messages_threads_replies_and_reject_unsafe_slugs() {
        let mut starter = sample_message("root-1", "tv", None);
        starter.thread_title = Some("Finale talk".to_string());
        starter.reply_count = 3;

        assert_eq!(
            classify_search_hit(&starter),
            SearchHitKind::ChannelMessage {
                thread_title: Some("Finale talk".to_string()),
                reply_count: 3,
            }
        );
        assert_eq!(
            primary_jump_target(&starter, false),
            Some(SearchJumpTarget::ChannelMessage {
                channel_slug: "tv".to_string(),
                message_id: "root-1".to_string(),
                archived: false,
            })
        );
        assert_eq!(
            thread_jump_target(&starter, false),
            Some(SearchJumpTarget::Thread {
                channel_slug: "tv".to_string(),
                root_message_id: "root-1".to_string(),
                highlight_message_id: None,
                archived: false,
            })
        );

        let reply = sample_message("rep-9", "vault", Some("root-1"));
        assert_eq!(
            classify_search_hit(&reply),
            SearchHitKind::ThreadReply {
                parent_id: "root-1".to_string(),
            }
        );
        assert_eq!(
            primary_jump_target(&reply, true),
            Some(SearchJumpTarget::Thread {
                channel_slug: "vault".to_string(),
                root_message_id: "root-1".to_string(),
                highlight_message_id: Some("rep-9".to_string()),
                archived: true,
            })
        );
        assert_eq!(
            channel_jump_target(&reply, true),
            Some(SearchJumpTarget::ChannelOnly {
                channel_slug: "vault".to_string(),
                archived: true,
            })
        );

        // Unsafe channel slug or empty message ID never produces a jump target.
        let unsafe_msg = sample_message("m1", "../etc", None);
        assert_eq!(primary_jump_target(&unsafe_msg, false), None);
        assert_eq!(thread_jump_target(&unsafe_msg, false), None);
        assert_eq!(channel_jump_target(&unsafe_msg, false), None);

        let empty_id_msg = sample_message("   ", "tv", None);
        assert_eq!(primary_jump_target(&empty_id_msg, false), None);
    }

    #[test]
    fn search_keyboard_navigation_steps_and_wraps_cleanly() {
        assert_eq!(search_result_step(None, 0, "ArrowDown"), None);
        assert_eq!(search_result_step(None, 3, "ArrowDown"), Some(Some(0)));
        assert_eq!(search_result_step(Some(0), 3, "ArrowDown"), Some(Some(1)));
        assert_eq!(search_result_step(Some(2), 3, "ArrowDown"), Some(Some(0)));
        assert_eq!(search_result_step(Some(2), 3, "ArrowUp"), Some(Some(1)));
        // ArrowUp from the first result returns focus cleanly to the search input.
        assert_eq!(search_result_step(Some(0), 3, "ArrowUp"), Some(None));
        assert_eq!(search_result_step(None, 3, "ArrowUp"), Some(Some(2)));
        assert_eq!(search_result_step(Some(1), 3, "Home"), Some(Some(0)));
        assert_eq!(search_result_step(Some(1), 3, "End"), Some(Some(2)));
        assert_eq!(search_result_step(Some(1), 3, "Tab"), None);
    }

    #[test]
    fn snippet_masks_spoilers_excerpts_around_match_and_highlights_unicode_safely() {
        assert_eq!(
            mask_spoilers_for_snippet("Watch out @alex: ||secret twist|| was wild"),
            "Watch out @alex: [spoiler] was wild"
        );

        let long_text = format!(
            "{} chronosync drift detected {}",
            "alpha ".repeat(40),
            "omega ".repeat(40)
        );
        let snippet = excerpt_around_match(&long_text, "chronosync", 90);
        assert!(snippet.contains("chronosync"));
        assert!(snippet.starts_with('…'));
        assert!(snippet.ends_with('…'));

        let spans = split_highlight_spans("Quasar DirectPlay on Shield", "shield quasar");
        assert_eq!(
            spans,
            vec![
                ("Quasar".to_string(), true),
                (" DirectPlay on ".to_string(), false),
                ("Shield".to_string(), true),
            ]
        );

        // Punctuation fallback and Unicode case-expanding characters never panic.
        let punct = split_highlight_spans("Wait ???! really?", "???!");
        assert!(punct.iter().any(|(s, hit)| s == "???!" && *hit));
        let unicode_spans = split_highlight_spans("İSTANBUL Café 🍿 千と千尋", "café İSTANBUL");
        assert!(unicode_spans.iter().any(|(s, hit)| s == "Café" && *hit));
        assert!(unicode_spans.iter().any(|(s, hit)| s == "İSTANBUL" && *hit));
    }

    #[test]
    fn channel_list_says_when_it_could_not_load_and_keeps_a_loaded_list() {
        let offline = || Some("Network request failed.".to_string());

        assert_eq!(channel_list_state(false, None), ChannelListState::Loading);
        assert_eq!(
            channel_list_state(false, offline()),
            ChannelListState::Failed("Network request failed.".to_string())
        );
        assert_eq!(channel_list_state(true, None), ChannelListState::Ready);
        assert_eq!(
            channel_list_state(true, offline()),
            ChannelListState::Ready,
            "a failed refresh keeps the list already on screen"
        );
    }

    #[test]
    fn a_failed_channel_does_not_look_like_an_empty_one() {
        assert_eq!(stream_state_for(true, false, true), StreamState::Failed);
        assert_eq!(stream_state_for(true, false, false), StreamState::Empty);
        assert_eq!(stream_state_for(true, true, false), StreamState::Skeleton);
        // Messages already on screen stay there when a refresh fails.
        assert_eq!(stream_state_for(false, false, true), StreamState::List);
    }

    #[test]
    fn an_attached_title_outlives_the_first_draft_load() {
        // "Chat about …" opens Discuss on the title's channel before any draft has loaded.
        assert!(channel_draft_pending("tv", "tv", None));
        assert!(channel_draft_pending("tv", "tv", Some("movies")));
        assert!(channel_draft_pending("tv", "movies", Some("movies")));
        // Nothing left to load: holding on would carry the title into the next channel.
        assert!(!channel_draft_pending("tv", "tv", Some("tv")));
    }

    #[test]
    fn draft_keeps_its_channel_until_the_real_list_can_be_checked() {
        let list = [
            sample_channel("general", "General", "hash", false),
            sample_channel("movies", "Movies", "film", false),
        ];

        assert_eq!(draft_channel("movies", &[], false), "movies");
        assert_eq!(draft_channel("movies", &list, true), "movies");
        assert_eq!(draft_channel("live-tv", &list, true), "general");
        assert_eq!(draft_channel("not a slug", &[], false), "tv");
    }
}
