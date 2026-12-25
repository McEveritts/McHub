//! McHub integrations reachable from inside the player: the watch-party chat panel and the
//! "Report a problem" flow. The player UI renders [`WatchPartyPanel`] in its side-panel (or mobile
//! bottom-sheet) slot and calls [`report_problem`]; everything else about these features lives
//! here.

use std::collections::HashSet;
use std::sync::Arc;

use gloo_timers::callback::Timeout;
use leptos::prelude::*;
use mchub_models::{
    is_valid_channel_slug, parse_message_segments, reaction_meta, ticks_to_secs,
    ChannelMessagesResponse, ChannelSummary, ChatMessage, MarkChannelReadRequest,
    MarkChannelReadResponse, MediaKind, MediaRef, MessageReactionsResponse, MessageSegment,
    Platform, PlaybackSession, PlayerItemResponse, ReactionSummary, SendMessageRequest,
    ToggleReactionRequest, WsClientEvent, WsServerEvent, MAX_CHAT_BODY_CHARS,
    MAX_MEDIA_DETAIL_CHARS, MAX_MEDIA_TITLE_CHARS, REACTION_CHOICES,
};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    api_get, api_post, clean_display_name, fmt_date_time, fmt_relative_time,
    humanize_transcode_reason, iso_to_ms,
};
use crate::components::{Avatar, EmptyState};
use crate::icons::{Icon, IconName};
use crate::player::{PlaybackStats, PlayerController, PlayerError};
use crate::PendingIssueDraft;

/// Number of recent top-level messages loaded and retained while following the live bottom.
const MAX_PANEL_MESSAGES: usize = 50;
/// Upper bound on retained messages even while scrolled up on a busy channel.
const MAX_SCROLLED_PANEL_MESSAGES: usize = 300;
/// Distance from the bottom (px) that still counts as following the latest messages.
const NEAR_BOTTOM_PX: i32 = 80;
/// Consecutive same-author messages inside this window reuse compact grouping (matches discuss.rs).
const GROUP_WINDOW_MS: f64 = 5.0 * 60.0 * 1000.0;
/// Show the live character counter once the draft passes this length.
const CHAR_COUNT_WARN_THRESHOLD: usize = 3_500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TitleMatch {
    None,
    Exact,
    Series,
}

impl TitleMatch {
    fn tag(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Exact => 1,
            Self::Series => 2,
        }
    }

    fn badge_label(self, kind: MediaKind) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Exact => Some(match kind {
                MediaKind::Episode => "This episode",
                MediaKind::LiveTv => "This channel",
                _ => "This title",
            }),
            Self::Series => Some("This series"),
        }
    }
}

#[derive(Clone, Debug)]
struct StoredMessage {
    id: Arc<str>,
    version: u32,
    msg: Arc<ChatMessage>,
    created_ms: Option<f64>,
}

impl StoredMessage {
    fn from_msg(msg: ChatMessage) -> Self {
        let id = Arc::<str>::from(msg.id.as_str());
        let created_ms = iso_to_ms(&msg.created_at);
        Self {
            id,
            version: 0,
            msg: Arc::new(msg),
            created_ms,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PanelRow {
    id: Arc<str>,
    version: u32,
    msg: Arc<ChatMessage>,
    compact: bool,
    title_match: TitleMatch,
}

impl PanelRow {
    fn key(&self) -> (Arc<str>, u32, bool, u8) {
        (
            Arc::clone(&self.id),
            self.version,
            self.compact,
            self.title_match.tag(),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamState {
    Loading,
    Error,
    Empty,
    List,
}

fn channel_label(slug: &str, name: &str) -> String {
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

fn default_channel_icon(slug: &str) -> IconName {
    match slug {
        "movies" => IconName::Film,
        "live-tv" => IconName::Radio,
        _ => IconName::Tv,
    }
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

fn apply_reaction_update(
    reactions: &mut Vec<ReactionSummary>,
    reaction: &str,
    count: i64,
    actor_id: &str,
    viewer_id: &str,
    added: bool,
) {
    let prev_viewer_reacted = reactions
        .iter()
        .find(|r| r.reaction == reaction)
        .is_some_and(|r| r.viewer_reacted);
    let next_viewer_reacted = if !viewer_id.is_empty() && actor_id == viewer_id {
        added
    } else {
        prev_viewer_reacted
    };
    reactions.retain(|r| r.reaction != reaction);
    if count > 0 {
        reactions.push(ReactionSummary {
            reaction: reaction.to_string(),
            count,
            viewer_reacted: next_viewer_reacted,
        });
        reactions.sort_by_key(|r| {
            REACTION_CHOICES
                .iter()
                .position(|(k, _, _)| *k == r.reaction)
                .unwrap_or(usize::MAX)
        });
    }
}

/// Format playback seconds as `m:ss` (under an hour) or `h:mm:ss`.
fn format_timestamp_secs(secs: f64) -> String {
    let total = if secs.is_finite() && secs > 0.0 {
        secs.floor() as u64
    } else {
        0
    };
    let hours = total / 3_600;
    let mins = (total % 3_600) / 60;
    let rem = total % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{rem:02}")
    } else {
        format!("{mins}:{rem:02}")
    }
}

/// Parse a leading `[m:ss]` or `[h:mm:ss]` tag (followed by whitespace or end of string),
/// returning `(label, seconds, remaining_slice)`.
fn parse_leading_timestamp(body: &str) -> Option<(&str, f64, &str)> {
    let inner_start = body.strip_prefix('[')?;
    let close_idx = inner_start.find(']')?;
    let label = &inner_start[..close_idx];
    let rest = &inner_start[close_idx + 1..];
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }

    let mut parts = label.split(':');
    let first = parts.next()?;
    let second = parts.next()?;
    let third = parts.next();
    if parts.next().is_some() {
        return None;
    }

    let total_secs: u64 = match third {
        None => {
            if first.is_empty()
                || first.len() > 4
                || second.len() != 2
                || !first.bytes().all(|b| b.is_ascii_digit())
                || !second.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let mins: u64 = first.parse().ok()?;
            let secs: u64 = second.parse().ok()?;
            if secs >= 60 {
                return None;
            }
            mins.checked_mul(60)?.checked_add(secs)?
        }
        Some(sec_str) => {
            if first.is_empty()
                || first.len() > 3
                || second.len() != 2
                || sec_str.len() != 2
                || !first.bytes().all(|b| b.is_ascii_digit())
                || !second.bytes().all(|b| b.is_ascii_digit())
                || !sec_str.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let hours: u64 = first.parse().ok()?;
            let mins: u64 = second.parse().ok()?;
            let secs: u64 = sec_str.parse().ok()?;
            if mins >= 60 || secs >= 60 {
                return None;
            }
            hours
                .checked_mul(3_600)?
                .checked_add(mins * 60)?
                .checked_add(secs)?
        }
    };

    Some((label, total_secs as f64, rest))
}

/// Prefix a trimmed chat body with `[m:ss] ` / `[h:mm:ss] ` when timestamp stamping is active
/// and the message does not already start with a timestamp tag.
fn compose_message_body(raw: &str, timestamp_secs: Option<u64>) -> String {
    let trimmed = raw.trim();
    match timestamp_secs {
        Some(secs) if !trimmed.is_empty() && parse_leading_timestamp(trimmed).is_none() => {
            format!("[{}] {trimmed}", format_timestamp_secs(secs as f64))
        }
        _ => trimmed.to_string(),
    }
}

fn match_message_title(
    media_ref: Option<&MediaRef>,
    item_id: &str,
    series_id: Option<&str>,
    resolved_from: Option<&str>,
) -> TitleMatch {
    let Some(ref_id) = media_ref
        .and_then(|m| m.item_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return TitleMatch::None;
    };
    if !item_id.is_empty() && ref_id == item_id {
        TitleMatch::Exact
    } else if series_id.is_some_and(|sid| !sid.is_empty() && sid == ref_id)
        || resolved_from.is_some_and(|rid| !rid.is_empty() && rid == ref_id)
    {
        TitleMatch::Series
    } else {
        TitleMatch::None
    }
}

fn media_ref_for_player_item(resp: &PlayerItemResponse) -> MediaRef {
    let item = &resp.item;
    let subtitle = item
        .subtitle
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            resp.live
                .as_ref()
                .and_then(|l| l.program_title.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .or_else(|| item.series_name.clone());
    MediaRef {
        item_id: Some(item.id.clone()),
        title: item.title.clone(),
        kind: item.kind,
        subtitle,
        year: item.year,
        tmdb_id: None,
    }
}

fn format_media_tag_text(media: &MediaRef) -> String {
    match (
        media.year,
        media.subtitle.as_deref().filter(|s| !s.trim().is_empty()),
    ) {
        (Some(year), Some(sub)) => format!("{} ({year}) · {sub}", media.title),
        (Some(year), None) => format!("{} ({year})", media.title),
        (None, Some(sub)) => format!("{} · {sub}", media.title),
        (None, None) => media.title.clone(),
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        trimmed.chars().take(max_chars).collect()
    }
}

fn format_diag_bitrate(bps: u64) -> String {
    if bps >= 1_000_000 {
        let mbps = bps as f64 / 1_000_000.0;
        if (mbps - mbps.round()).abs() < 0.05 && mbps >= 10.0 {
            format!("{} Mbps", mbps.round() as u64)
        } else {
            format!("{mbps:.1} Mbps")
        }
    } else if bps >= 1_000 {
        format!("{} kbps", (bps as f64 / 1_000.0).round() as u64)
    } else {
        format!("{bps} bps")
    }
}

/// Build a compact, plain-text player diagnostics summary for `/issues?new=1`.
fn build_player_diagnostics(
    session: Option<&PlaybackSession>,
    stats: &PlaybackStats,
    selected_audio: Option<i32>,
    error: Option<&PlayerError>,
) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    let transcoding = stats.server.as_ref().and_then(|s| s.transcoding.as_ref());

    if let Some(err) = error {
        let title = err.title.trim();
        let detail = err.detail.trim();
        if !title.is_empty() && !detail.is_empty() {
            lines.push(format!("Error: {title} — {detail}"));
        } else if !title.is_empty() {
            lines.push(format!("Error: {title}"));
        } else if !detail.is_empty() {
            lines.push(format!("Error: {detail}"));
        }
    }

    let play_method = stats
        .server
        .as_ref()
        .map(|s| s.play_method)
        .or_else(|| session.map(|s| s.play_method));
    if let Some(pm) = play_method {
        let eng = stats.engine.trim();
        if !eng.is_empty() {
            lines.push(format!("Playback: {eng} · {}", pm.label()));
        } else {
            lines.push(format!("Playback: {}", pm.label()));
        }
    }

    let raw_reasons = transcoding
        .map(|t| t.transcode_reasons.as_slice())
        .filter(|r| !r.is_empty())
        .or_else(|| {
            session
                .map(|s| s.transcode_reasons.as_slice())
                .filter(|r| !r.is_empty())
        })
        .unwrap_or(&[]);
    let reasons: Vec<String> = raw_reasons
        .iter()
        .map(|r| humanize_transcode_reason(r))
        .filter(|r| !r.is_empty())
        .collect();
    if !reasons.is_empty() {
        lines.push(format!("Transcode reasons: {}", reasons.join("; ")));
    }

    let source_video = session.and_then(|s| s.video.as_ref());
    let mut video_parts: Vec<String> = Vec::new();
    if let Some(c) = source_video.and_then(|v| v.codec.as_deref()) {
        let upper = c.to_ascii_uppercase();
        if let Some(p) = source_video.and_then(|v| v.profile.as_deref()) {
            video_parts.push(format!("{upper} {p}"));
        } else {
            video_parts.push(upper);
        }
    }
    if let Some((w, h)) = transcoding
        .and_then(|t| t.width.zip(t.height))
        .or_else(|| source_video.and_then(|v| v.width.zip(v.height)))
        .or(stats.video_resolution)
    {
        video_parts.push(format!("{w}×{h}"));
    }
    let mut video_line = video_parts.join(" · ");
    if let Some(tc) = transcoding {
        if let Some(tc_codec) = tc.video_codec.as_deref() {
            let upper = tc_codec.to_ascii_uppercase();
            if !tc.is_video_direct {
                if video_line.is_empty() {
                    video_line = upper;
                } else {
                    video_line.push_str(&format!(" → {upper}"));
                }
            }
        }
    }
    if !video_line.is_empty() {
        lines.push(format!("Video: {video_line}"));
    }

    let audio_track = session.and_then(|s| {
        selected_audio
            .and_then(|idx| s.audio_tracks.iter().find(|t| t.index == idx))
            .or_else(|| s.audio_tracks.first())
    });
    let mut audio_parts: Vec<String> = Vec::new();
    if let Some(tr) = audio_track {
        if let Some(c) = tr.codec.as_deref() {
            audio_parts.push(c.to_ascii_uppercase());
        }
        if let Some(layout) = tr.channel_layout.as_deref() {
            audio_parts.push(layout.to_string());
        } else if let Some(ch) = tr.channels {
            audio_parts.push(format!("{ch}ch"));
        }
    }
    let mut audio_line = audio_parts.join(" · ");
    if let Some(tc) = transcoding {
        if let Some(tc_audio) = tc.audio_codec.as_deref() {
            if !tc.is_audio_direct {
                let upper = tc_audio.to_ascii_uppercase();
                let ch = tc
                    .audio_channels
                    .map(|n| format!(" {n}ch"))
                    .unwrap_or_default();
                if audio_line.is_empty() {
                    audio_line = format!("{upper}{ch}");
                } else {
                    audio_line.push_str(&format!(" → {upper}{ch}"));
                }
            }
        }
    }
    if !audio_line.is_empty() {
        lines.push(format!("Audio: {audio_line}"));
    }

    if let Some(bps) = transcoding
        .and_then(|t| t.bitrate)
        .or_else(|| session.and_then(|s| s.bitrate))
        .filter(|b| *b > 0)
    {
        lines.push(format!("Bitrate: {}", format_diag_bitrate(bps)));
    }

    if stats.total_frames > 0 || stats.dropped_frames > 0 {
        lines.push(format!(
            "Dropped frames: {} / {}",
            stats.dropped_frames, stats.total_frames
        ));
    }

    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn build_issue_draft(
    resp: &PlayerItemResponse,
    position_secs: f64,
    is_live_signal: bool,
    has_session: bool,
    diagnostics: Option<String>,
) -> PendingIssueDraft {
    let item = &resp.item;
    let is_live = is_live_signal || resp.live.is_some() || item.kind == MediaKind::LiveTv;

    let effective_pos = if is_live {
        None
    } else if position_secs.is_finite() && (position_secs > 0.0 || has_session) {
        Some(position_secs.max(0.0))
    } else if item.resume_position_ticks > 0 {
        Some(ticks_to_secs(item.resume_position_ticks).max(0.0))
    } else {
        None
    };

    if is_live {
        let title = resp
            .live
            .as_ref()
            .map(|l| l.channel_name.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or(item.title.trim());
        let mut parts: Vec<String> = Vec::new();
        if let Some(ch) = resp
            .live
            .as_ref()
            .and_then(|l| l.channel_number.as_deref())
            .or(item.channel_number.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parts.push(format!("Channel {ch}"));
        }
        if let Some(prog) = resp
            .live
            .as_ref()
            .and_then(|l| l.program_title.as_deref())
            .or(item.subtitle.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parts.push(prog.to_string());
        }
        let media_detail =
            (!parts.is_empty()).then(|| truncate_chars(&parts.join(" · "), MAX_MEDIA_DETAIL_CHARS));
        return PendingIssueDraft {
            media_kind: MediaKind::LiveTv,
            media_item_id: Some(item.id.clone()),
            media_title: truncate_chars(title, MAX_MEDIA_TITLE_CHARS),
            media_detail,
            platform: Some(Platform::Web),
            from_native_player: true,
            diagnostics,
            return_position_secs: None,
        };
    }

    let is_episode = item.kind == MediaKind::Episode
        || item
            .series_name
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        || item.episode_number.is_some();

    let (media_kind, raw_title, mut parts) = if is_episode {
        let series = item
            .series_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let ep_title = item.title.trim();
        let chosen_title = series.unwrap_or(ep_title);
        let mut detail_parts = Vec::new();
        match (item.season_number, item.episode_number) {
            (Some(s), Some(e)) => detail_parts.push(format!("S{s:02}E{e:02}")),
            (None, Some(e)) => detail_parts.push(format!("E{e:02}")),
            (Some(s), None) => detail_parts.push(format!("Season {s}")),
            (None, None) => {
                if series.is_some() && !ep_title.is_empty() && ep_title != chosen_title {
                    detail_parts.push(ep_title.to_string());
                }
            }
        }
        (MediaKind::Series, chosen_title, detail_parts)
    } else {
        (item.kind, item.title.trim(), Vec::new())
    };

    if let Some(pos) = effective_pos {
        parts.push(format!("at {}", format_timestamp_secs(pos)));
    }
    let media_detail =
        (!parts.is_empty()).then(|| truncate_chars(&parts.join(" · "), MAX_MEDIA_DETAIL_CHARS));

    PendingIssueDraft {
        media_kind,
        media_item_id: Some(item.id.clone()),
        media_title: truncate_chars(raw_title, MAX_MEDIA_TITLE_CHARS),
        media_detail,
        platform: Some(Platform::Web),
        from_native_player: true,
        diagnostics,
        return_position_secs: effective_pos.map(|p| p.floor() as u64),
    }
}

fn render_rich_segments(
    msg_id: &str,
    text: &str,
    revealed_spoilers: RwSignal<HashSet<String>>,
    viewer_username: Option<&str>,
) -> AnyView {
    let viewer_lower = viewer_username.map(str::to_ascii_lowercase);
    parse_message_segments(text)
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
                view! { <span class=cls>{format!("@{name}")}</span> }.into_any()
            }
            MessageSegment::Spoiler(secret) => {
                let key_cls = format!("wp:{msg_id}:{idx}");
                let key_pressed = key_cls.clone();
                let key_aria = key_cls.clone();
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
        .collect_view()
        .into_any()
}

/// How a message's `media_ref` is rendered inside [`WatchPartyPanel`].
///
/// Per `docs/NATIVE_PLAYER.md` §9, media tags inside the in-player watch party
/// panel must never navigate away from `/watch/{id}` or interrupt active playback:
/// - Exact matches omit the redundant tag because the row already carries a match badge.
/// - Series-level and unrelated tags render as static, non-navigating `<span>` chips
///   even when their `item_id` is a safe playable identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WatchPartyMediaTagMode {
    Hidden,
    StaticNonNavigating,
}

fn watch_party_media_tag_mode(
    title_match: TitleMatch,
    media_ref: Option<&MediaRef>,
) -> WatchPartyMediaTagMode {
    match (title_match, media_ref) {
        (TitleMatch::Exact, _) | (_, None) => WatchPartyMediaTagMode::Hidden,
        (TitleMatch::Series | TitleMatch::None, Some(_)) => {
            WatchPartyMediaTagMode::StaticNonNavigating
        }
    }
}

fn watch_party_leading_timestamp(title_match: TitleMatch, body: &str) -> Option<(&str, f64, &str)> {
    (title_match == TitleMatch::Exact)
        .then(|| parse_leading_timestamp(body))
        .flatten()
}

/// Compact non-navigating media reference tag so tapping an unrelated title inside the player
/// never leaves `/watch/{id}` and interrupts playback.
fn render_static_media_tag(media: &MediaRef) -> impl IntoView {
    let icon = media_kind_icon(media.kind);
    let kind_label = media.kind.label();
    let title_text = format_media_tag_text(media);
    let title_attr = title_text.clone();
    view! {
        <span class="mh-media-tag mh-wp-media-tag">
            <Icon name=icon class="af-icon--sm" />
            <span class="mh-media-tag-kind">{kind_label}</span>
            <span class="mh-media-tag-title" title=title_attr>{title_text}</span>
        </span>
    }
}

/// In-player chat for the current title ("watch party"): shows the last 50 messages from the
/// title's default channel (`MediaKind::default_channel()`), streams live WebSocket updates,
/// highlights messages matching this item (or its series), turns leading timestamps on matching
/// messages into seek buttons, and tags outbound messages with the current title.
#[component]
pub fn WatchPartyPanel(
    controller: PlayerController,
    #[prop(into)] on_close: Callback<()>,
    /// When true, the host sheet renders the single header & close button and owns initial focus.
    #[prop(optional)]
    embedded: bool,
    /// Optional signal updated with the channel + watching subtitle when `embedded` is true.
    #[prop(optional)]
    channel_subtitle: Option<RwSignal<Option<String>>>,
) -> impl IntoView {
    let ctx = crate::app();

    let channel_info = RwSignal::new(None::<ChannelSummary>);
    let messages = RwSignal::new(Vec::<StoredMessage>::new());
    let loading = RwSignal::new(true);
    let load_error = RwSignal::new(None::<String>);
    let load_seq = RwSignal::new(0u64);
    let has_new_messages = RwSignal::new(false);
    let following_bottom = RwSignal::new(true);
    let revealed_spoilers = RwSignal::new(HashSet::<String>::new());

    let composer_body = RwSignal::new(String::new());
    let pinned_timestamp_secs = RwSignal::new(Option::<u64>::None);
    let sending = RwSignal::new(false);
    let composer_error = RwSignal::new(None::<String>);

    let stream_ref = NodeRef::<leptos::html::Div>::new();
    let close_btn_ref = NodeRef::<leptos::html::Button>::new();
    let standalone_focus_timer = StoredValue::new_local(Option::<Timeout>::None);
    let scroll_raf_id = StoredValue::new_local(Option::<i32>::None);
    let scroll_raf_cb = StoredValue::new_local(Closure::<dyn FnMut()>::new(move || {
        let _ = scroll_raf_id.try_set_value(None);
        if let Some(el) = stream_ref.try_get_untracked().flatten() {
            el.set_scroll_top(el.scroll_height());
        }
        if has_new_messages.try_get_untracked() == Some(true) {
            let _ = has_new_messages.try_set(false);
        }
    }));

    on_cleanup(move || {
        let _ = standalone_focus_timer.try_update_value(|slot| slot.take());
        let pending_raf = scroll_raf_id.try_update_value(|slot| slot.take()).flatten();
        if let Some(id) = pending_raf {
            if let Some(win) = web_sys::window() {
                let _ = win.cancel_animation_frame(id);
            }
        }
        if let Some(sub_sig) = channel_subtitle {
            let _ = sub_sig.try_set(None);
        }
    });

    // Only focus the standalone close button when not embedded; in embedded mode PlayerPanelHost
    // is the sole focus owner so timers never compete.
    if !embedded {
        let timer = Timeout::new(0, move || {
            if let Some(btn) = close_btn_ref.try_get_untracked().flatten() {
                let _ = btn.focus();
            }
        });
        let _ = standalone_focus_timer.try_set_value(Some(timer));
    }

    let channel_slug = Memo::new(move |_| {
        controller.item.with(|opt| {
            opt.as_ref()
                .map(|r| r.item.kind.default_channel().to_string())
        })
    });

    let current_match_ctx = Memo::new(move |_| {
        controller.item.with(|opt| {
            opt.as_ref().map(|r| {
                (
                    r.item.id.clone(),
                    r.item.series_id.clone(),
                    r.resolved_from.clone(),
                    r.item.kind,
                )
            })
        })
    });

    let is_live = Memo::new(move |_| {
        controller.is_live.get()
            || controller.item.with(|opt| {
                opt.as_ref()
                    .is_some_and(|r| r.live.is_some() || r.item.kind == MediaKind::LiveTv)
            })
    });

    let can_seek = Memo::new(move |_| {
        !is_live.get()
            && controller
                .session
                .with(|s| s.as_ref().is_some_and(|s| s.can_seek))
    });

    let current_whole_secs = Memo::new(move |_| {
        let secs = controller.position_secs.get();
        if secs.is_finite() && secs > 0.0 {
            secs.floor() as u64
        } else {
            0
        }
    });

    let is_archived = Memo::new(move |_| {
        channel_info.with(|opt| opt.as_ref().is_some_and(ChannelSummary::is_archived))
    });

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

    let stream_near_bottom = move || {
        stream_ref
            .try_get_untracked()
            .flatten()
            .map(|el| el.scroll_height() - el.scroll_top() - el.client_height() <= NEAR_BOTTOM_PX)
            .unwrap_or(true)
    };

    let scroll_stream_bottom = move || {
        if following_bottom.try_get_untracked() != Some(true) {
            let _ = following_bottom.try_set(true);
        }
        if scroll_raf_id.try_get_value().flatten().is_some() {
            return;
        }
        if let Some(win) = web_sys::window() {
            let id = scroll_raf_cb.try_with_value(|cb| {
                win.request_animation_frame(cb.as_ref().unchecked_ref())
                    .ok()
            });
            if let Some(Some(raf_id)) = id {
                let _ = scroll_raf_id.try_set_value(Some(raf_id));
            }
        }
    };

    // Keep the newest message pinned when the host sheet resizes (e.g. phone rotation).
    let resize_handle = window_event_listener(leptos::ev::resize, move |_| {
        if following_bottom.try_get_untracked().unwrap_or(false) {
            if let Some(el) = stream_ref.try_get_untracked().flatten() {
                el.set_scroll_top(el.scroll_height());
            }
        }
    });
    on_cleanup(move || resize_handle.remove());

    // Match discuss.rs: mark active (non-archived) channel read once latest messages are shown.
    // shell.rs listens for the echoed WsServerEvent::ChannelReadUpdated to refresh the nav badge.
    let mark_channel_read = move |slug: String, last_id: Option<String>| {
        if !is_valid_channel_slug(&slug) {
            return;
        }
        spawn_local(async move {
            let url = format!("/api/hub/chat/channels/{slug}/read");
            let req = MarkChannelReadRequest {
                last_read_message_id: last_id,
            };
            let _ = api_post::<MarkChannelReadRequest, MarkChannelReadResponse>(&url, &req).await;
        });
    };

    let fetch_messages = move |slug: String, scroll_to_end: bool| {
        if !is_valid_channel_slug(&slug) {
            return;
        }
        let Some(prev_seq) = load_seq.try_get_untracked() else {
            return;
        };
        let seq = prev_seq.wrapping_add(1);
        load_seq.set(seq);
        if messages.with_untracked(Vec::is_empty) {
            loading.set(true);
        }
        load_error.set(None);

        spawn_local(async move {
            let url = format!("/api/hub/chat/channels/{slug}/messages?limit={MAX_PANEL_MESSAGES}");
            let res = api_get::<ChannelMessagesResponse>(&url).await;
            if load_seq.try_get_untracked() != Some(seq)
                || channel_slug.try_get_untracked().flatten().as_deref() != Some(slug.as_str())
            {
                return;
            }
            match res {
                Ok(resp) => {
                    let prev_newest = messages
                        .try_with_untracked(|list| list.last().map(|m| m.msg.id.clone()))
                        .flatten();
                    let newest_id = resp.messages.last().map(|m| m.id.clone());
                    let archived = resp.channel.is_archived();
                    let mut stored: Vec<StoredMessage> = resp
                        .messages
                        .into_iter()
                        .map(StoredMessage::from_msg)
                        .collect();
                    if stored.len() > MAX_PANEL_MESSAGES {
                        let excess = stored.len() - MAX_PANEL_MESSAGES;
                        stored.drain(..excess);
                    }
                    let _ = channel_info.try_set(Some(resp.channel));
                    let _ = messages.try_set(stored);
                    let _ = loading.try_set(false);
                    if scroll_to_end {
                        scroll_stream_bottom();
                        if !archived {
                            mark_channel_read(slug, newest_id);
                        }
                    } else if prev_newest.is_some()
                        && newest_id.is_some()
                        && prev_newest != newest_id
                    {
                        let _ = has_new_messages.try_set(true);
                    }
                }
                Err(err) => {
                    let _ = load_error.try_set(Some(err.message));
                    let _ = loading.try_set(false);
                }
            }
        });
    };

    // Load the default channel once item metadata resolves (and if the viewer switches media kind).
    Effect::new(move |_| {
        let Some(slug) = channel_slug.get() else {
            loading.set(true);
            return;
        };
        channel_info.set(None);
        messages.set(Vec::new());
        load_error.set(None);
        composer_error.set(None);
        has_new_messages.set(false);
        loading.set(true);
        ctx.send_ws(WsClientEvent::Subscribe {
            channel: slug.clone(),
        });
        fetch_messages(slug, true);
    });

    // Clear pinned timestamp when switching to a live broadcast or another item.
    Effect::new(move |prev_item: Option<Option<String>>| {
        let cur_item = current_match_ctx.with(|c| c.as_ref().map(|x| x.0.clone()));
        let live = is_live.get();
        let item_changed = prev_item.is_some_and(|p| p != cur_item);
        if (live || item_changed) && pinned_timestamp_secs.with_untracked(Option::is_some) {
            pinned_timestamp_secs.set(None);
        }
        cur_item
    });

    // Re-sync after WebSocket reconnect or server lag close (4000 resync).
    let initial_resync = ctx.resync_epoch.get_untracked();
    let last_resync = RwSignal::new(initial_resync);
    Effect::new(move |_| {
        let epoch = ctx.resync_epoch.get();
        if epoch == last_resync.get_untracked() {
            return;
        }
        last_resync.set(epoch);
        let Some(slug) = channel_slug.get_untracked() else {
            return;
        };
        let follow = stream_near_bottom();
        ctx.send_ws(WsClientEvent::Subscribe {
            channel: slug.clone(),
        });
        fetch_messages(slug, follow);
    });

    // Stream live updates from AppContext's shared WebSocket event bus.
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

        let Some(cur_slug) = channel_slug.get_untracked() else {
            return;
        };

        match ev {
            WsServerEvent::MessageCreated { message } if message.channel_slug == cur_slug => {
                if message.parent_id.is_none() {
                    let from_self = message.author.id == viewer_id_untracked();
                    let follow = stream_near_bottom() || from_self;
                    let msg_id = message.id.clone();
                    let mut inserted = false;
                    messages.update(|list| {
                        if !list.iter().any(|m| m.msg.id == message.id) {
                            list.push(StoredMessage::from_msg(message));
                            inserted = true;
                            let cap = if follow {
                                MAX_PANEL_MESSAGES
                            } else {
                                MAX_SCROLLED_PANEL_MESSAGES
                            };
                            if list.len() > cap {
                                let excess = list.len() - cap;
                                list.drain(..excess);
                            }
                        }
                    });
                    if inserted {
                        if follow {
                            scroll_stream_bottom();
                            if !is_archived.get_untracked() {
                                mark_channel_read(cur_slug, Some(msg_id));
                            }
                        } else {
                            has_new_messages.set(true);
                        }
                    }
                } else if let Some(pid) = message.parent_id {
                    let reply_ts = message.created_at;
                    messages.update(|list| {
                        if let Some(root) = list.iter_mut().find(|m| m.msg.id == pid) {
                            let inner = Arc::make_mut(&mut root.msg);
                            inner.reply_count += 1;
                            inner.last_reply_at = Some(reply_ts);
                            root.version = root.version.wrapping_add(1);
                        }
                    });
                }
            }
            WsServerEvent::MessageUpdated { message }
                if message.channel_slug == cur_slug && message.parent_id.is_none() =>
            {
                // Preserve viewer-specific `viewer_reacted` flags across edit/pin broadcasts.
                messages.update(|list| {
                    if let Some(existing) = list.iter_mut().find(|m| m.msg.id == message.id) {
                        let reactions = existing.msg.reactions.clone();
                        let created_ms = existing.created_ms;
                        let mut updated = message;
                        updated.reactions = reactions;
                        existing.msg = Arc::new(updated);
                        existing.created_ms = created_ms;
                        existing.version = existing.version.wrapping_add(1);
                    }
                });
            }
            WsServerEvent::MessageDeleted {
                id,
                channel_slug: ev_slug,
                parent_id,
            } if ev_slug == cur_slug => {
                if parent_id.is_none() {
                    messages.update(|list| list.retain(|m| m.msg.id != id));
                } else if let Some(pid) = parent_id {
                    messages.update(|list| {
                        if let Some(root) = list.iter_mut().find(|m| m.msg.id == pid) {
                            let inner = Arc::make_mut(&mut root.msg);
                            inner.reply_count = (inner.reply_count - 1).max(0);
                            root.version = root.version.wrapping_add(1);
                        }
                    });
                }
            }
            WsServerEvent::MessageReactionUpdated {
                message_id,
                channel_slug: ev_slug,
                parent_id: None,
                reaction,
                count,
                actor_id,
                added,
            } if ev_slug == cur_slug => {
                let viewer_id = viewer_id_untracked();
                messages.update(|list| {
                    if let Some(entry) = list.iter_mut().find(|m| m.msg.id == message_id) {
                        let inner = Arc::make_mut(&mut entry.msg);
                        apply_reaction_update(
                            &mut inner.reactions,
                            &reaction,
                            count,
                            &actor_id,
                            &viewer_id,
                            added,
                        );
                        entry.version = entry.version.wrapping_add(1);
                    }
                });
            }
            WsServerEvent::ChannelsUpdated { channels } => {
                if let Some(updated) = channels.into_iter().find(|c| c.slug == cur_slug) {
                    channel_info.set(Some(updated));
                } else if channel_info
                    .with_untracked(|c| c.as_ref().is_some_and(|x| !x.is_archived()))
                {
                    // Refresh to pick up the authoritative `archived_at` marker.
                    fetch_messages(cur_slug, false);
                }
            }
            _ => {}
        }
    });

    let toggle_reaction = move |message_id: String, reaction_key: String| {
        if is_archived.get_untracked() {
            return;
        }
        let slug_snapshot = channel_slug.get_untracked();
        spawn_local(async move {
            let url = format!("/api/hub/chat/messages/{message_id}/reactions");
            let req = ToggleReactionRequest {
                reaction: reaction_key,
            };
            match api_post::<ToggleReactionRequest, MessageReactionsResponse>(&url, &req).await {
                Ok(resp) => {
                    let _ = messages.try_update(|list| {
                        if let Some(entry) = list.iter_mut().find(|m| m.msg.id == resp.message_id) {
                            Arc::make_mut(&mut entry.msg).reactions = resp.reactions;
                            entry.version = entry.version.wrapping_add(1);
                        }
                    });
                }
                Err(err) => {
                    let status = err.status;
                    let _ = composer_error.try_set(Some(err.message));
                    if status == 409 {
                        if let Some(slug) = slug_snapshot {
                            fetch_messages(slug, false);
                        }
                    }
                }
            }
        });
    };

    let send_message = move || {
        if sending.get_untracked() || is_archived.get_untracked() {
            return;
        }
        let Some(slug) = channel_slug.get_untracked() else {
            return;
        };
        if !is_valid_channel_slug(&slug) {
            return;
        }
        let raw = composer_body.get_untracked();
        let ts_secs = (!is_live.get_untracked())
            .then(|| pinned_timestamp_secs.get_untracked())
            .flatten();
        let body = compose_message_body(&raw, ts_secs);
        if body.is_empty() {
            return;
        }
        if body.chars().count() > MAX_CHAT_BODY_CHARS {
            composer_error.set(Some(format!(
                "Message exceeds {MAX_CHAT_BODY_CHARS} characters."
            )));
            return;
        }

        let media_ref = controller
            .item
            .with_untracked(|opt| opt.as_ref().map(media_ref_for_player_item));
        let req = SendMessageRequest {
            body,
            parent_id: None,
            thread_title: None,
            media_ref,
        };

        sending.set(true);
        composer_error.set(None);
        spawn_local(async move {
            let url = format!("/api/hub/chat/channels/{slug}/messages");
            match api_post::<SendMessageRequest, ChatMessage>(&url, &req).await {
                Ok(msg) => {
                    let msg_id = msg.id.clone();
                    let _ = composer_body.try_set(String::new());
                    let _ = pinned_timestamp_secs.try_set(None);
                    if channel_slug.try_get_untracked().flatten().as_deref() == Some(slug.as_str())
                    {
                        let _ = messages.try_update(|list| {
                            if !list.iter().any(|m| m.msg.id == msg.id) {
                                list.push(StoredMessage::from_msg(msg));
                                if list.len() > MAX_PANEL_MESSAGES {
                                    let excess = list.len() - MAX_PANEL_MESSAGES;
                                    list.drain(..excess);
                                }
                            }
                        });
                        scroll_stream_bottom();
                        mark_channel_read(slug, Some(msg_id));
                    }
                }
                Err(err) => {
                    let status = err.status;
                    let _ = composer_error.try_set(Some(err.message));
                    if status == 409 {
                        fetch_messages(slug, false);
                    }
                }
            }
            let _ = sending.try_set(false);
        });
    };

    let rows = Memo::new(move |_| {
        let match_ctx = current_match_ctx.get();
        messages.with(|list| {
            let mut out = Vec::with_capacity(list.len());
            let mut prev: Option<(&str, Option<f64>, TitleMatch, bool)> = None;
            for entry in list {
                let msg = &entry.msg;
                let title_match = match match_ctx.as_ref() {
                    Some((iid, sid, rfrom, _)) => match_message_title(
                        msg.media_ref.as_ref(),
                        iid,
                        sid.as_deref(),
                        rfrom.as_deref(),
                    ),
                    None => TitleMatch::None,
                };
                let ts = entry.created_ms;
                let compact = match prev {
                    Some((p_author, p_ts, p_match, p_pinned)) => {
                        p_author == msg.author.id.as_str()
                            && !p_pinned
                            && !msg.pinned
                            && msg.thread_title.is_none()
                            && p_match == title_match
                            && matches!((p_ts, ts), (Some(a), Some(b)) if b >= a && b - a <= GROUP_WINDOW_MS)
                    }
                    None => false,
                };
                prev = Some((msg.author.id.as_str(), ts, title_match, msg.pinned));
                out.push(PanelRow {
                    id: Arc::clone(&entry.id),
                    version: entry.version,
                    msg: Arc::clone(msg),
                    compact,
                    title_match,
                });
            }
            out
        })
    });

    let stream_state = Memo::new(move |_| {
        let empty = messages.with(Vec::is_empty);
        if !empty {
            StreamState::List
        } else if loading.get() {
            StreamState::Loading
        } else if load_error.with(Option::is_some) {
            StreamState::Error
        } else {
            StreamState::Empty
        }
    });

    let header_title = Memo::new(move |_| {
        let slug = channel_slug.get().unwrap_or_else(|| "tv".to_string());
        let name = channel_info
            .with(|opt| opt.as_ref().map(|c| c.name.clone()))
            .unwrap_or_default();
        channel_label(&slug, &name)
    });

    let header_icon = move || {
        channel_info
            .with(|opt| {
                opt.as_ref()
                    .map(|c| IconName::from_channel_icon_key(&c.icon))
            })
            .unwrap_or_else(|| {
                let slug = channel_slug.get().unwrap_or_else(|| "tv".to_string());
                default_channel_icon(&slug)
            })
    };

    let current_title_label = Memo::new(move |_| {
        controller.item.with(|opt| {
            opt.as_ref()
                .map(|r| r.item.title.trim().to_string())
                .filter(|s| !s.is_empty())
        })
    });

    if let Some(sub_sig) = channel_subtitle {
        Effect::new(move |_| {
            let chan = header_title.get();
            let line = match current_title_label.get() {
                Some(t) => format!("{chan} · {t}"),
                None => chan,
            };
            let _ = sub_sig.try_set(Some(line));
        });
    }

    let can_send = Memo::new(move |_| {
        !sending.get()
            && !is_archived.get()
            && channel_slug.with(Option::is_some)
            && !composer_body.with(|b| b.trim().is_empty())
    });

    let jump_to_latest = move |_| {
        messages.update(|list| {
            if list.len() > MAX_PANEL_MESSAGES {
                let excess = list.len() - MAX_PANEL_MESSAGES;
                list.drain(..excess);
            }
        });
        scroll_stream_bottom();
        if !is_archived.get_untracked() {
            if let Some(slug) = channel_slug.get_untracked() {
                let newest = messages.with_untracked(|list| list.last().map(|m| m.msg.id.clone()));
                mark_channel_read(slug, newest);
            }
        }
    };

    view! {
        <section
            class=if embedded {
                "mh-watch-party mh-watch-party--embedded"
            } else {
                "mh-watch-party"
            }
            data-ui="v2"
            aria-label=move || format!("{} chat", header_title.get())
            on:keydown=move |ev: web_sys::KeyboardEvent| {
                if ev.key() == "Escape" && !ev.is_composing() {
                    ev.prevent_default();
                    ev.stop_propagation();
                    on_close.run(());
                }
            }
        >
            {(!embedded).then(|| view! {
                <header class="mh-wp-head">
                    <div class="mh-wp-head-copy">
                        <div class="mh-wp-head-title-row">
                            {move || view! { <Icon name=header_icon() class="af-icon--sm mh-wp-chan-icon" /> }}
                            <h2 class="mh-wp-title">{move || header_title.get()}</h2>
                            {move || (!ctx.ws_connected.get()).then(|| view! {
                                <span class="mh-wp-status-tag" role="status">"Reconnecting"</span>
                            })}
                        </div>
                        {move || current_title_label.get().map(|title| {
                            let title_attr = title.clone();
                            view! {
                                <p class="mh-wp-subtitle" title=title_attr>
                                    {format!("Watching {title}")}
                                </p>
                            }
                        })}
                    </div>
                    <button
                        node_ref=close_btn_ref
                        type="button"
                        class="af-v2-icon-btn af-v2-icon-btn--sm mh-wp-close-btn"
                        data-variant="ghost"
                        aria-label="Close chat"
                        title="Close chat"
                        on:click=move |_| on_close.run(())
                    >
                        <Icon name=IconName::X class="af-icon--sm" />
                    </button>
                </header>
            })}

            <div class="mh-wp-stream-wrap">
                <div
                    node_ref=stream_ref
                    class="mh-wp-stream af-v2-scroll"
                    role="log"
                    aria-label="Channel messages"
                    aria-live="polite"
                    aria-relevant="additions text"
                    tabindex="0"
                    on:scroll=move |_| {
                        let at_bottom = stream_near_bottom();
                        if following_bottom.get_untracked() != at_bottom {
                            following_bottom.set(at_bottom);
                        }
                        if at_bottom {
                            let need_trim = messages.with_untracked(|list| list.len() > MAX_PANEL_MESSAGES);
                            if need_trim {
                                messages.update(|list| {
                                    if list.len() > MAX_PANEL_MESSAGES {
                                        let excess = list.len() - MAX_PANEL_MESSAGES;
                                        list.drain(..excess);
                                    }
                                });
                            }
                        }
                        if has_new_messages.get_untracked() && at_bottom {
                            has_new_messages.set(false);
                            if !is_archived.get_untracked() {
                                if let Some(slug) = channel_slug.get_untracked() {
                                    let newest = messages
                                        .with_untracked(|list| list.last().map(|m| m.msg.id.clone()));
                                    mark_channel_read(slug, newest);
                                }
                            }
                        }
                    }
                >
                    {move || match stream_state.get() {
                        StreamState::Loading => view! {
                            <div class="mh-wp-skeletons" aria-busy="true" aria-label="Loading messages">
                                {(0..5)
                                    .map(|_| view! {
                                        <div class="mh-wp-skeleton-row">
                                            <span class="af-v2-skeleton mh-wp-skeleton-avatar"></span>
                                            <div class="mh-wp-skeleton-lines">
                                                <span class="af-v2-skeleton mh-wp-skeleton-head"></span>
                                                <span class="af-v2-skeleton mh-wp-skeleton-body"></span>
                                            </div>
                                        </div>
                                    })
                                    .collect_view()}
                            </div>
                        }
                        .into_any(),
                        StreamState::Error => {
                            let err_text = load_error
                                .get()
                                .unwrap_or_else(|| "Could not load chat messages.".to_string());
                            view! {
                                <div class="mh-wp-state">
                                    <EmptyState
                                        icon=IconName::CircleAlert
                                        title="Chat unavailable"
                                        hint=err_text
                                    >
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            on:click=move |_| {
                                                if let Some(slug) = channel_slug.get_untracked() {
                                                    fetch_messages(slug, true);
                                                }
                                            }
                                        >
                                            "Try again"
                                        </button>
                                    </EmptyState>
                                </div>
                            }
                            .into_any()
                        }
                        StreamState::Empty => view! {
                            <div class="mh-wp-state">
                                <EmptyState
                                    icon=IconName::MessageSquare
                                    title="No messages yet"
                                    hint="Say something — posts here automatically tag what you're watching."
                                />
                            </div>
                        }
                        .into_any(),
                        StreamState::List => view! {
                            <div class="mh-wp-list">
                                <For
                                    each=move || rows.get()
                                    key=PanelRow::key
                                    children=move |row| {
                                        let msg = row.msg.as_ref();
                                        let msg_id = msg.id.as_str();
                                        let compact = row.compact;
                                        let title_match = row.title_match;
                                        let item_kind = current_match_ctx
                                            .with_untracked(|c| c.as_ref().map(|x| x.3))
                                            .unwrap_or(MediaKind::General);
                                        let match_badge = title_match.badge_label(item_kind);
                                        let row_cls = match (compact, title_match) {
                                            (true, TitleMatch::Exact) => {
                                                "mh-msg mh-msg--compact mh-wp-msg mh-wp-msg--match"
                                            }
                                            (false, TitleMatch::Exact) => {
                                                "mh-msg mh-wp-msg mh-wp-msg--match"
                                            }
                                            (true, TitleMatch::Series) => {
                                                "mh-msg mh-msg--compact mh-wp-msg mh-wp-msg--match mh-wp-msg--series"
                                            }
                                            (false, TitleMatch::Series) => {
                                                "mh-msg mh-wp-msg mh-wp-msg--match mh-wp-msg--series"
                                            }
                                            (true, TitleMatch::None) => {
                                                "mh-msg mh-msg--compact mh-wp-msg"
                                            }
                                            (false, TitleMatch::None) => "mh-msg mh-wp-msg",
                                        };
                                        let raw_author = if msg.author.display_name.trim().is_empty() {
                                            msg.author.username.as_str()
                                        } else {
                                            msg.author.display_name.as_str()
                                        };
                                        let author_name = clean_display_name(raw_author);
                                        let short_time = fmt_relative_time(&msg.created_at);
                                        let full_time = fmt_date_time(&msg.created_at);
                                        let edited = msg.edited_at.is_some();
                                        let viewer_user = viewer_username_untracked();

                                        let leading_ts =
                                            watch_party_leading_timestamp(title_match, &msg.body)
                                                .map(|(lbl, secs, rest)| {
                                                    (lbl.to_string(), secs, rest.to_string())
                                                });
                                        let body_view = match leading_ts {
                                            Some((label, secs, rest)) => {
                                                let static_label = label.clone();
                                                let btn_label = label.clone();
                                                let aria_seek = format!("Jump to {label}");
                                                let title_seek = label.clone();
                                                let display_rest =
                                                    rest.strip_prefix(' ').unwrap_or(&rest);
                                                let rest_view = render_rich_segments(
                                                    msg_id,
                                                    display_rest,
                                                    revealed_spoilers,
                                                    viewer_user.as_deref(),
                                                );
                                                view! {
                                                    <div class="mh-msg-body mh-wp-msg-body">
                                                        {move || if is_live.get() {
                                                            view! {
                                                                <span class="mh-wp-ts-static">
                                                                    {static_label.clone()}
                                                                </span>
                                                            }
                                                            .into_any()
                                                        } else {
                                                            let title_for_tip = title_seek.clone();
                                                            view! {
                                                                <button
                                                                    type="button"
                                                                    class="mh-wp-ts-btn"
                                                                    disabled=move || !can_seek.get()
                                                                    aria-label=aria_seek.clone()
                                                                    title=move || {
                                                                        if can_seek.get() {
                                                                            format!("Jump to {title_for_tip}")
                                                                        } else {
                                                                            format!("Start playback to jump to {title_for_tip}")
                                                                        }
                                                                    }
                                                                    on:click=move |_| {
                                                                        controller.seek_to(secs);
                                                                        if super::ui::is_compact_viewport() {
                                                                            on_close.run(());
                                                                        }
                                                                    }
                                                                >
                                                                    <Icon name=IconName::Clock class="af-icon--sm" />
                                                                    <span>{btn_label.clone()}</span>
                                                                </button>
                                                            }
                                                            .into_any()
                                                        }}
                                                        {rest_view}
                                                        {edited.then(|| view! {
                                                            <span class="mh-msg-edited">" (edited)"</span>
                                                        })}
                                                    </div>
                                                }
                                                .into_any()
                                            }
                                            None => {
                                                let seg_view = render_rich_segments(
                                                    msg_id,
                                                    &msg.body,
                                                    revealed_spoilers,
                                                    viewer_user.as_deref(),
                                                );
                                                view! {
                                                    <div class="mh-msg-body mh-wp-msg-body">
                                                        {seg_view}
                                                        {edited.then(|| view! {
                                                            <span class="mh-msg-edited">" (edited)"</span>
                                                        })}
                                                    </div>
                                                }
                                                .into_any()
                                            }
                                        };

                                        let media_tag_view = match watch_party_media_tag_mode(
                                            title_match,
                                            msg.media_ref.as_ref(),
                                        ) {
                                            WatchPartyMediaTagMode::Hidden => None,
                                            WatchPartyMediaTagMode::StaticNonNavigating => {
                                                msg.media_ref.as_ref().map(|mref| {
                                                    view! {
                                                        <div class="mh-msg-media">
                                                            {render_static_media_tag(mref)}
                                                        </div>
                                                    }
                                                })
                                            }
                                        };
                                        let reply_label = (msg.reply_count > 0).then(|| {
                                            if msg.reply_count == 1 {
                                                "1 reply in Chat".to_string()
                                            } else {
                                                format!("{} replies in Chat", msg.reply_count)
                                            }
                                        });
                                        let thread_title = msg
                                            .thread_title
                                            .as_deref()
                                            .filter(|t| !t.trim().is_empty())
                                            .map(str::to_string);
                                        let reactions_view = (!msg.reactions.is_empty()).then(|| {
                                            view! {
                                                <div class="mh-reactions-bar mh-wp-reactions">
                                                    {msg.reactions
                                                        .iter()
                                                        .filter_map(|rx| {
                                                            let (emoji, label) = reaction_meta(&rx.reaction)?;
                                                            let key_click = rx.reaction.clone();
                                                            let mid = msg.id.clone();
                                                            let cls = if rx.viewer_reacted {
                                                                "mh-reaction-chip mh-reaction-chip--active mh-wp-reaction-chip"
                                                            } else {
                                                                "mh-reaction-chip mh-wp-reaction-chip"
                                                            };
                                                            let aria = format!(
                                                                "{label}, {} reaction{}",
                                                                rx.count,
                                                                if rx.count == 1 { "" } else { "s" }
                                                            );
                                                            let pressed = rx.viewer_reacted.to_string();
                                                            let count = rx.count;
                                                            Some(view! {
                                                                <button
                                                                    type="button"
                                                                    class=cls
                                                                    aria-label=aria
                                                                    aria-pressed=pressed
                                                                    disabled=move || is_archived.get()
                                                                    on:click=move |_| toggle_reaction(mid.clone(), key_click.clone())
                                                                >
                                                                    <span class="mh-reaction-emoji" aria-hidden="true">{emoji}</span>
                                                                    <span class="mh-reaction-count">{count}</span>
                                                                </button>
                                                            })
                                                        })
                                                        .collect_view()}
                                                </div>
                                            }
                                        });

                                        view! {
                                            <article
                                                class=row_cls
                                                data-title-match=match title_match {
                                                    TitleMatch::Exact => Some("exact"),
                                                    TitleMatch::Series => Some("series"),
                                                    TitleMatch::None => None,
                                                }
                                            >
                                                <div class="mh-msg-avatar mh-wp-avatar">
                                                    {if compact {
                                                        view! {
                                                            <span class="mh-msg-gutter-time" title=full_time.clone()>
                                                                {short_time.clone()}
                                                            </span>
                                                        }
                                                        .into_any()
                                                    } else {
                                                        view! { <Avatar user=msg.author.clone() size="sm" /> }.into_any()
                                                    }}
                                                </div>
                                                <div class="mh-msg-main mh-wp-msg-main">
                                                    {(!compact).then(|| view! {
                                                        <div class="mh-msg-head mh-wp-msg-head">
                                                            <span class="mh-msg-author">{author_name}</span>
                                                            <span class="mh-msg-time" title=full_time>{short_time}</span>
                                                            {match_badge.map(|badge| view! {
                                                                <span class="mh-wp-match-badge">{badge}</span>
                                                            })}
                                                        </div>
                                                    })}
                                                    {thread_title.map(|tt| {
                                                        view! { <div class="mh-msg-thread-title mh-wp-thread-title">{tt}</div> }
                                                    })}
                                                    {body_view}
                                                    {media_tag_view}
                                                    {reactions_view}
                                                    {reply_label.map(|label| view! {
                                                        <span class="mh-wp-reply-meta">{label}</span>
                                                    })}
                                                </div>
                                            </article>
                                        }
                                    }
                                />
                            </div>
                        }
                        .into_any(),
                    }}
                </div>
                {move || has_new_messages.get().then(|| view! {
                    <button
                        type="button"
                        class="af-v2-btn af-v2-btn--xs mh-wp-jump-btn"
                        data-tone="accent"
                        on:click=jump_to_latest
                    >
                        <Icon name=IconName::ArrowDown class="af-icon--sm" />
                        <span>"New messages"</span>
                    </button>
                })}
            </div>

            <footer class="mh-wp-foot">
                {move || composer_error.get().map(|err| view! {
                    <div class="mh-wp-error" role="alert">
                        <Icon name=IconName::CircleAlert class="af-icon--sm mh-wp-error-icon" />
                        <span class="mh-wp-error-text">{err}</span>
                        <button
                            type="button"
                            class="mh-wp-error-dismiss"
                            aria-label="Dismiss error"
                            on:click=move |_| composer_error.set(None)
                        >
                            <Icon name=IconName::X class="af-icon--sm" />
                        </button>
                    </div>
                })}
                <Show
                    when=move || !is_archived.get()
                    fallback=move || view! {
                        <div class="mh-archived-banner mh-archived-banner--compact" role="status">
                            <Icon name=IconName::Lock class="af-icon--sm" />
                            <div class="mh-archived-banner-copy">
                                <strong>"This channel was archived"</strong>
                                <span>"Past messages remain readable here, but posting and reactions are turned off."</span>
                            </div>
                        </div>
                    }
                >
                    <div class="mh-wp-composer">
                        <div class="mh-wp-composer-meta">
                            {move || controller.item.with(|opt| opt.as_ref().map(|r| {
                                let icon = media_kind_icon(r.item.kind);
                                let title = r.item.title.clone();
                                let title_attr = format!("Tagged with {title}");
                                view! {
                                    <span class="mh-wp-attach-pill" title=title_attr>
                                        <Icon name=icon class="af-icon--sm" />
                                        <span class="mh-wp-attach-title">{title}</span>
                                    </span>
                                }
                            }))}
                            {move || (!is_live.get() && controller.item.with(Option::is_some)).then(|| {
                                let is_pinned = move || pinned_timestamp_secs.with(Option::is_some);
                                let ts_label = move || {
                                    let secs = pinned_timestamp_secs
                                        .get()
                                        .unwrap_or_else(|| current_whole_secs.get());
                                    format!("at {}", format_timestamp_secs(secs as f64))
                                };
                                view! {
                                    <button
                                        type="button"
                                        class=move || {
                                            if is_pinned() {
                                                "mh-wp-ts-chip mh-wp-ts-chip--active"
                                            } else {
                                                "mh-wp-ts-chip"
                                            }
                                        }
                                        aria-pressed=move || is_pinned().to_string()
                                        title=move || {
                                            if is_pinned() {
                                                "Timestamp pinned — click to clear"
                                            } else {
                                                "Pin the current playback timestamp to your message"
                                            }
                                        }
                                        on:click=move |_| {
                                            pinned_timestamp_secs.update(|slot| {
                                                if slot.is_some() {
                                                    *slot = None;
                                                } else {
                                                    *slot = Some(current_whole_secs.get_untracked());
                                                }
                                            });
                                        }
                                    >
                                        <Icon name=IconName::Clock class="af-icon--sm" />
                                        <span>{ts_label}</span>
                                    </button>
                                }
                            })}
                        </div>
                        <div class="mh-wp-composer-row">
                            <textarea
                                class="af-v2-textarea mh-wp-input"
                                rows="2"
                                maxlength=MAX_CHAT_BODY_CHARS as i64
                                placeholder=move || format!("Message {}…", header_title.get())
                                aria-label=move || format!("Message {}", header_title.get())
                                disabled=move || sending.get() || channel_slug.with(Option::is_none)
                                prop:value=move || composer_body.get()
                                on:input=move |ev| {
                                    composer_body.set(event_target_value(&ev));
                                    if composer_error.with_untracked(Option::is_some) {
                                        composer_error.set(None);
                                    }
                                }
                                on:keydown=move |ev: web_sys::KeyboardEvent| {
                                    if matches!(ev.key().as_str(), "Escape" | "Tab") {
                                        return;
                                    }
                                    // Keep player shortcuts from intercepting keys while typing.
                                    ev.stop_propagation();
                                    if ev.key() == "Enter" && !ev.shift_key() && !ev.is_composing() {
                                        ev.prevent_default();
                                        send_message();
                                    }
                                }
                            ></textarea>
                            <button
                                type="button"
                                class="af-v2-btn-primary af-v2-btn-primary--sm mh-wp-send-btn"
                                aria-label="Send message"
                                title="Send message"
                                disabled=move || !can_send.get()
                                on:click=move |_| send_message()
                            >
                                <Icon name=IconName::Send class="af-icon--sm" />
                            </button>
                        </div>
                        <div class="mh-wp-composer-foot">
                            <span class="mh-wp-hint">"Enter to send · Shift+Enter for new line"</span>
                            {move || {
                                let len = composer_body.with(|b| b.chars().count());
                                (len >= CHAR_COUNT_WARN_THRESHOLD).then(|| view! {
                                    <span class="mh-wp-char-count">
                                        {format!("{len}/{MAX_CHAT_BODY_CHARS}")}
                                    </span>
                                })
                            }}
                        </div>
                    </div>
                </Show>
            </footer>
        </section>
    }
}

/// Pause playback, exit fullscreen/PiP, populate `AppContext.issue_draft` with the active title,
/// position, Web platform preselection, and player diagnostics, and navigate to `/issues?new=1`.
pub fn report_problem(controller: PlayerController) {
    controller.pause();
    super::ui::leave_media_modes(controller);
    let Some(ctx) = use_context::<crate::AppContext>() else {
        return;
    };
    let session = controller.session.get_untracked();
    let stats = super::engine::snapshot_stats(controller);
    let selected_audio = controller.selected_audio.get_untracked();
    let error = controller.error.get_untracked();
    let diagnostics =
        build_player_diagnostics(session.as_ref(), &stats, selected_audio, error.as_ref());

    let item = controller.item.get_untracked();
    let draft = if let Some(resp) = item {
        let pos = controller.position_secs.get_untracked();
        let is_live = controller.is_live.get_untracked();
        build_issue_draft(&resp, pos, is_live, session.is_some(), diagnostics)
    } else {
        PendingIssueDraft {
            media_kind: MediaKind::General,
            media_item_id: controller.requested_item_id.get_untracked(),
            media_title: String::new(),
            media_detail: None,
            platform: Some(Platform::Web),
            from_native_player: true,
            diagnostics,
            return_position_secs: None,
        }
    };
    let return_item_id = draft.media_item_id.clone();
    ctx.issue_draft.set(Some(draft));
    ctx.navigate_to_report_from_watch("/issues?new=1", return_item_id.as_deref());
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::{secs_to_ticks, PlayerItem, PlayerLiveInfo};

    #[test]
    fn formats_timestamps_for_minutes_and_hours() {
        assert_eq!(format_timestamp_secs(-5.0), "0:00");
        assert_eq!(format_timestamp_secs(f64::NAN), "0:00");
        assert_eq!(format_timestamp_secs(0.0), "0:00");
        assert_eq!(format_timestamp_secs(5.9), "0:05");
        assert_eq!(format_timestamp_secs(754.2), "12:34");
        assert_eq!(format_timestamp_secs(3_723.0), "1:02:03");
    }

    #[test]
    fn parses_valid_leading_timestamps_only() {
        assert_eq!(
            parse_leading_timestamp("[12:34] great twist"),
            Some(("12:34", 754.0, " great twist"))
        );
        assert_eq!(
            parse_leading_timestamp("[1:02:03] sound dip"),
            Some(("1:02:03", 3_723.0, " sound dip"))
        );
        assert_eq!(parse_leading_timestamp("[0:00]"), Some(("0:00", 0.0, "")));
        assert_eq!(parse_leading_timestamp("[12:60] bad seconds"), None);
        assert_eq!(parse_leading_timestamp("[1:60:00] bad minutes"), None);
        assert_eq!(parse_leading_timestamp("[12:3] short seconds"), None);
        assert_eq!(parse_leading_timestamp("[12:34]attached"), None);
        assert_eq!(parse_leading_timestamp("midline [12:34]"), None);
        assert_eq!(parse_leading_timestamp("[1:2:3:4] too many"), None);
    }

    #[test]
    fn compose_message_prefixes_timestamp_without_doubling() {
        assert_eq!(compose_message_body("  nice shot  ", None), "nice shot");
        assert_eq!(
            compose_message_body("  nice shot  ", Some(754)),
            "[12:34] nice shot"
        );
        assert_eq!(
            compose_message_body("[0:45] already stamped", Some(754)),
            "[0:45] already stamped"
        );
        assert_eq!(compose_message_body("   ", Some(754)), "");
    }

    #[test]
    fn matches_exact_item_series_and_resolved_origin() {
        let mk_ref = |id: &str| MediaRef {
            item_id: Some(id.to_string()),
            title: "Title".into(),
            kind: MediaKind::Episode,
            subtitle: None,
            year: None,
            tmdb_id: None,
        };
        assert_eq!(
            match_message_title(
                Some(&mk_ref("ep-2")),
                "ep-2",
                Some("series-1"),
                Some("season-1")
            ),
            TitleMatch::Exact
        );
        assert_eq!(
            match_message_title(
                Some(&mk_ref("series-1")),
                "ep-2",
                Some("series-1"),
                Some("season-1")
            ),
            TitleMatch::Series
        );
        assert_eq!(
            match_message_title(
                Some(&mk_ref("season-1")),
                "ep-2",
                Some("series-1"),
                Some("season-1")
            ),
            TitleMatch::Series
        );
        assert_eq!(
            match_message_title(
                Some(&mk_ref("ep-1")),
                "ep-2",
                Some("series-1"),
                Some("season-1")
            ),
            TitleMatch::None
        );
        assert_eq!(
            match_message_title(None, "ep-2", Some("series-1"), None),
            TitleMatch::None
        );
    }

    #[test]
    fn builds_issue_drafts_for_episode_movie_and_live() {
        let ep = PlayerItemResponse {
            item: PlayerItem {
                id: "ep-2".into(),
                title: "Fog Signals".into(),
                kind: MediaKind::Episode,
                series_name: Some("Harbor Lights".into()),
                season_number: Some(1),
                episode_number: Some(2),
                resume_position_ticks: secs_to_ticks(734.0),
                ..PlayerItem::default()
            },
            ..PlayerItemResponse::default()
        };
        let ep_draft = build_issue_draft(&ep, 754.0, false, true, None);
        assert_eq!(ep_draft.media_kind, MediaKind::Series);
        assert_eq!(ep_draft.media_item_id.as_deref(), Some("ep-2"));
        assert_eq!(ep_draft.media_title, "Harbor Lights");
        assert_eq!(ep_draft.media_detail.as_deref(), Some("S01E02 · at 12:34"));
        assert_eq!(ep_draft.platform, Some(Platform::Web));
        assert!(ep_draft.from_native_player);

        // Before playback starts, fall back to the resume timestamp when present.
        let ep_resume = build_issue_draft(&ep, 0.0, false, false, None);
        assert_eq!(ep_resume.media_detail.as_deref(), Some("S01E02 · at 12:14"));

        let movie = PlayerItemResponse {
            item: PlayerItem {
                id: "mov-1".into(),
                title: "The Long Crossing".into(),
                kind: MediaKind::Movie,
                ..PlayerItem::default()
            },
            ..PlayerItemResponse::default()
        };
        let movie_draft = build_issue_draft(
            &movie,
            3_723.0,
            false,
            true,
            Some("Playback: Direct".into()),
        );
        assert_eq!(movie_draft.media_kind, MediaKind::Movie);
        assert_eq!(movie_draft.media_title, "The Long Crossing");
        assert_eq!(movie_draft.media_detail.as_deref(), Some("at 1:02:03"));
        assert_eq!(movie_draft.diagnostics.as_deref(), Some("Playback: Direct"));

        let live = PlayerItemResponse {
            item: PlayerItem {
                id: "ch-101".into(),
                title: "McHub News".into(),
                kind: MediaKind::LiveTv,
                channel_number: Some("101".into()),
                ..PlayerItem::default()
            },
            live: Some(PlayerLiveInfo {
                channel_id: "ch-101".into(),
                channel_name: "McHub News".into(),
                channel_number: Some("101".into()),
                program_title: Some("Evening Bulletin".into()),
                ..PlayerLiveInfo::default()
            }),
            ..PlayerItemResponse::default()
        };
        let live_draft = build_issue_draft(&live, 420.0, true, true, None);
        assert_eq!(live_draft.media_kind, MediaKind::LiveTv);
        assert_eq!(live_draft.media_title, "McHub News");
        assert_eq!(
            live_draft.media_detail.as_deref(),
            Some("Channel 101 · Evening Bulletin")
        );
    }

    #[test]
    fn builds_player_diagnostics_from_session_stats_and_error() {
        use mchub_models::{PlayMethodKind, PlayerAudioTrack, PlayerVideoStream};
        let session = PlaybackSession {
            play_method: PlayMethodKind::Transcode,
            bitrate: Some(8_400_000),
            transcode_reasons: vec!["AudioCodecNotSupported".into()],
            video: Some(PlayerVideoStream {
                codec: Some("hevc".into()),
                profile: Some("Main 10".into()),
                width: Some(1920),
                height: Some(1080),
                ..PlayerVideoStream::default()
            }),
            audio_tracks: vec![PlayerAudioTrack {
                index: 1,
                codec: Some("ac3".into()),
                channel_layout: Some("5.1".into()),
                ..PlayerAudioTrack::default()
            }],
            ..PlaybackSession::default()
        };
        let stats = PlaybackStats {
            engine: "hls.js".into(),
            dropped_frames: 4,
            total_frames: 1200,
            ..PlaybackStats::default()
        };
        let err = PlayerError {
            title: "Stream interrupted".into(),
            detail: "Connection timed out.".into(),
            ..PlayerError::default()
        };
        let diag = build_player_diagnostics(Some(&session), &stats, Some(1), Some(&err)).unwrap();
        assert!(diag.contains("Error: Stream interrupted"));
        assert!(diag.contains("Playback: hls.js"));
        assert!(diag.contains("HEVC Main 10"));
        assert!(diag.contains("AC3 · 5.1"));
        assert!(diag.contains("8.4 Mbps"));
        assert!(diag.contains("4 / 1200"));
    }

    #[test]
    fn reaction_update_preserves_other_viewers_flag_and_orders_palette() {
        let mut list = vec![ReactionSummary {
            reaction: "fire".into(),
            count: 2,
            viewer_reacted: true,
        }];
        apply_reaction_update(&mut list, "fire", 3, "other-user", "me", true);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].count, 3);
        assert!(list[0].viewer_reacted);

        apply_reaction_update(&mut list, "thumbs_up", 1, "me", "me", true);
        assert_eq!(list[0].reaction, "thumbs_up");
        assert!(list[0].viewer_reacted);
        assert_eq!(list[1].reaction, "fire");

        apply_reaction_update(&mut list, "thumbs_up", 0, "me", "me", false);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].reaction, "fire");
    }

    #[test]
    fn watch_party_keeps_non_matching_and_series_media_chips_non_interrupting() {
        let mk_ref = |kind: MediaKind, id: &str, title: &str| MediaRef {
            item_id: Some(id.to_string()),
            title: title.to_string(),
            kind,
            subtitle: Some("S01E01".to_string()),
            year: Some(2024),
            tmdb_id: None,
        };

        // Exact match hides the redundant tag (row already has the match badge).
        let exact_ref = mk_ref(MediaKind::Episode, "ep-2", "Fog Signals");
        let exact_match =
            match_message_title(Some(&exact_ref), "ep-2", Some("series-1"), Some("season-1"));
        assert_eq!(exact_match, TitleMatch::Exact);
        assert_eq!(
            watch_party_media_tag_mode(exact_match, Some(&exact_ref)),
            WatchPartyMediaTagMode::Hidden
        );

        // Series/season match stays static & non-navigating even though series-1 is playable.
        let series_ref = mk_ref(MediaKind::Series, "series-1", "Harbor Lights");
        assert!(
            crate::components::playable_watch_path(series_ref.item_id.as_deref(), series_ref.kind)
                .is_some(),
            "outside the player, series-1 is directly playable"
        );
        let series_match = match_message_title(
            Some(&series_ref),
            "ep-2",
            Some("series-1"),
            Some("season-1"),
        );
        assert_eq!(series_match, TitleMatch::Series);
        assert_eq!(
            watch_party_media_tag_mode(series_match, Some(&series_ref)),
            WatchPartyMediaTagMode::StaticNonNavigating
        );

        // Different playable items of every playable kind MUST render statically inside
        // WatchPartyPanel so tapping them cannot navigate away or interrupt active playback.
        for (kind, other_id, title) in [
            (
                MediaKind::Movie,
                "b778646b861175bb94a71cdc9bb5561f",
                "Other Movie",
            ),
            (MediaKind::Series, "series-99", "Other Show"),
            (MediaKind::Episode, "ep-1", "Previous Episode"),
            (MediaKind::LiveTv, "ch-102", "Sports HD"),
        ] {
            let other_ref = mk_ref(kind, other_id, title);
            assert!(
                crate::components::playable_watch_path(
                    other_ref.item_id.as_deref(),
                    other_ref.kind
                )
                .is_some(),
                "outside the player, {kind:?} ({other_id}) is directly playable"
            );
            let chat_action = crate::components::resolve_media_tag_action(&other_ref, false, false);
            if kind == MediaKind::Series {
                assert!(
                    matches!(
                        chat_action,
                        crate::components::MediaTagAction::LibraryTitle { .. }
                    ),
                    "in Chat outside the player, series ({other_id}) opens its Library title"
                );
            } else {
                assert!(
                    matches!(chat_action, crate::components::MediaTagAction::Watch { .. }),
                    "in Chat outside the player, {kind:?} ({other_id}) resolves to direct Watch"
                );
            }
            let m =
                match_message_title(Some(&other_ref), "ep-2", Some("series-1"), Some("season-1"));
            assert_eq!(m, TitleMatch::None);
            assert_eq!(
                watch_party_media_tag_mode(m, Some(&other_ref)),
                WatchPartyMediaTagMode::StaticNonNavigating
            );
            assert_eq!(
                format_media_tag_text(&other_ref),
                format!("{title} (2024) · S01E01")
            );
            // Non-matching messages also never turn leading timestamps into seek buttons.
            assert_eq!(watch_party_leading_timestamp(m, "[12:34] jump there"), None);
        }

        // Exact matches do expose leading timestamp seek targets; series-only matches do not.
        assert_eq!(
            watch_party_leading_timestamp(TitleMatch::Exact, "[12:34] great scene"),
            Some(("12:34", 754.0, " great scene"))
        );
        assert_eq!(
            watch_party_leading_timestamp(TitleMatch::Series, "[12:34] another ep"),
            None
        );

        // Messages without a media_ref hide the tag slot.
        assert_eq!(
            watch_party_media_tag_mode(TitleMatch::None, None),
            WatchPartyMediaTagMode::Hidden
        );
    }

    #[test]
    fn watch_party_panel_never_mounts_navigating_media_chips_or_links() {
        let src = include_str!("integrations.rs");
        let prod_src = src
            .split("#[cfg(test)]")
            .next()
            .expect("production source precedes #[cfg(test)]");

        assert!(
            !prod_src.contains("MediaTagChip"),
            "WatchPartyPanel must never mount navigating MediaTagChip inside active playback"
        );
        assert!(
            !prod_src.contains("open_watch("),
            "player integrations must never navigate directly via open_watch inside active playback"
        );
        assert!(
            !prod_src.contains("<a "),
            "WatchPartyPanel must not render anchor links that could navigate away from /watch"
        );

        let tag_fn_start = prod_src
            .find("fn render_static_media_tag(")
            .expect("render_static_media_tag must exist");
        let tag_fn_body = &prod_src[tag_fn_start..];
        let tag_fn_end = tag_fn_body
            .find("\n#[component]")
            .expect("component follows render_static_media_tag");
        let tag_fn = &tag_fn_body[..tag_fn_end];
        assert!(tag_fn.contains("<span class=\"mh-media-tag mh-wp-media-tag\">"));
        assert!(!tag_fn.contains("<button"));
        assert!(!tag_fn.contains("href="));
        assert!(!tag_fn.contains("on:click="));
    }
}
