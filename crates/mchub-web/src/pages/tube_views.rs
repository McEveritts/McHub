//! Native YouTube sub-views rendered by `<TubePage />`: feed, watch details, search, channel,
//! playlists, history, library and settings.
//!
//! Every view follows its parameters through the page's `Memo<TubeView>`, so moving between
//! two channels, two searches or two videos refetches in place instead of remounting.

use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_CARD_MENU_ID: AtomicU64 = AtomicU64::new(1);

use gloo_timers::callback::Timeout;
use leptos::ev;
use leptos::prelude::*;
use mchub_models::{
    MediaKind, MediaRef, SponsorAction, TubeArchiveJob, TubeArchiveRequest, TubeArchiveStatus,
    TubeBranding, TubeChannelDetail, TubeChannelGroup, TubeChannelGroupRequest, TubeChannelSummary,
    TubeCodecPref, TubeComment, TubeCommentsResponse, TubeCreatePlaylistRequest, TubeFeedHealth,
    TubeFeedResponse, TubeForYouItem, TubeForYouReason, TubeForYouResponse, TubeHistoryResponse,
    TubeImportHistoryEntry, TubeImportResult, TubeImportReview, TubeImportReviewCreateRequest,
    TubeLayoutMode, TubePlaylistDetail, TubePlaylistItem, TubePlaylistItemAddRequest,
    TubePlaylistItemReorderRequest, TubePlaylistKind, TubePlaylistSummary, TubePopularResponse,
    TubePrefs, TubePrefsEnvelope, TubeQualityPref, TubeRemotePlaylistDetail,
    TubeRemotePlaylistSummary, TubeSearchItem, TubeSearchResponse, TubeSubscriptionItem,
    TubeSubscriptionSnapshot, TubeTasteStage, TubeTasteStatus, TubeUpdatePlaylistRequest,
    TubeVideoKind, TubeVideoSummary, TubeWatchHistoryItem, TubeWatchResponse, TubeWatchedMode,
    SPONSORBLOCK_CATEGORIES, TUBE_MAX_BLOCKED_CHANNELS, TUBE_MAX_GROUP_NAME_CHARS,
    TUBE_MAX_IMPORT_REVIEW_CHANNELS, TUBE_MAX_KEYWORD_FILTERS, TUBE_MAX_PLAYLIST_DESC_CHARS,
    TUBE_MAX_PLAYLIST_TITLE_CHARS, TUBE_MAX_REGEX_CHARS, TUBE_MAX_REGEX_FILTERS,
};
use serde::de::DeserializeOwned;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::{spawn_local, JsFuture};

use crate::api::{
    api_delete, api_get, api_patch, api_post, api_put, copy_to_clipboard, encode_uri_component,
    event_within, fmt_relative_time, initials, ApiErr,
};
use crate::components::{Callout, EmptyState};
use crate::icons::{Icon, IconName};
use crate::pages::tube_import::PendingImportNotice;
use crate::tube::branding::put_on;
use crate::tube::importer::{
    chunk_history_batches, parse_import, TubeImportData, TubeImportParsed, IMPORT_MAX_BATCH_BYTES,
    IMPORT_MAX_BATCH_ITEMS,
};
use crate::tube::player_host::TubeDialog;
use crate::tube::queue::{normalize_data_saver_height, TubeQueueItem};
use crate::tube::routing::{
    tube_channel_href, tube_playlist_href, tube_search_href, tube_watch_href, TubeView,
    CHANNEL_TABS, DEFAULT_CHANNEL_TAB,
};
use crate::tube::seen;
use crate::tube::sponsorblock::category_label;
use crate::tube::state::{
    api_get_list, api_get_list_strict, fmt_clock, fmt_count, provide_tube_context, set_if_changed,
    toggle_builtin_playlist, tube_ctx, TubeLoadState, TubeUiContext, PLAYBACK_RATES,
    QUALITY_HEIGHTS,
};
use crate::tube::subscriptions::format_thousands;
use crate::AppContext;

const API: &str = "/api/hub/tube";
const DESCRIPTION_PREVIEW_CHARS: usize = 300;
const DESCRIPTION_PREVIEW_LINES: usize = 4;
const MAX_IMPORT_FILE_BYTES: f64 = 64.0 * 1024.0 * 1024.0;
const HISTORY_SEARCH_DEBOUNCE_MS: u32 = 300;
const DATA_SAVER_HEIGHTS: [u16; 6] = [1080, 720, 480, 360, 240, 144];

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn tube() -> TubeUiContext {
    tube_ctx().unwrap_or_else(provide_tube_context)
}

/// A primary-button click without modifier keys (those keep the browser's default).
pub(crate) fn is_plain_click(ev: &web_sys::MouseEvent) -> bool {
    ev.button() == 0 && !ev.meta_key() && !ev.ctrl_key() && !ev.shift_key() && !ev.alt_key()
}

/// Click handler for in-app links: plain clicks route client-side.
pub(crate) fn go(app: AppContext, href: String) -> impl Fn(web_sys::MouseEvent) + Clone + 'static {
    move |ev| {
        if is_plain_click(&ev) {
            ev.prevent_default();
            app.navigate(&href);
        }
    }
}

/// McHub playlists use UUID v4 ids; anything else is a YouTube playlist id.
pub(crate) fn is_local_playlist_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// `path?k=v&…`, skipping empty values.
pub(crate) fn query_path(path: &str, params: &[(&str, Option<&str>)]) -> String {
    let mut out = path.to_string();
    let mut sep = '?';
    for (key, value) in params {
        if let Some(value) = value.filter(|v| !v.trim().is_empty()) {
            out.push(sep);
            out.push_str(key);
            out.push('=');
            out.push_str(&encode_uri_component(value));
            sep = '&';
        }
    }
    out
}

fn views_text(views: Option<u64>) -> Option<String> {
    views.map(|n| match n {
        1 => "1 view".to_string(),
        n => format!("{} views", fmt_count(n)),
    })
}

fn video_count_text(n: u64) -> String {
    match n {
        1 => "1 video".to_string(),
        n => format!("{} videos", fmt_count(n)),
    }
}

/// Joins the non-empty parts with ` · `.
pub(crate) fn meta_line<I: IntoIterator<Item = Option<String>>>(parts: I) -> String {
    parts
        .into_iter()
        .flatten()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

fn video_watch_href(video: &TubeVideoSummary, playlist_id: Option<&str>) -> String {
    match playlist_id {
        Some(list) => tube_watch_href(&video.video_id, None, Some(list)),
        None => TubeView::Watch {
            video_id: video.video_id.clone(),
            start_secs: None,
            playlist_id: None,
            party_code: None,
            is_short: video.kind == TubeVideoKind::Short,
        }
        .to_href(),
    }
}

fn item_add_request(video: &TubeVideoSummary) -> TubePlaylistItemAddRequest {
    TubePlaylistItemAddRequest {
        video_id: video.video_id.clone(),
        title: video.title.clone(),
        channel_id: video.channel_id.clone(),
        channel_name: video.channel_name.clone(),
        duration_secs: video.duration_secs,
    }
}

/// First lines of a long description.
pub(crate) fn description_preview(text: &str) -> Option<String> {
    let trimmed = text.trim();
    let lines: Vec<&str> = trimmed.lines().collect();
    let long_lines = lines.len() > DESCRIPTION_PREVIEW_LINES;
    let long_chars = trimmed.chars().count() > DESCRIPTION_PREVIEW_CHARS;
    if !long_lines && !long_chars {
        return None;
    }
    let head = lines
        .into_iter()
        .take(DESCRIPTION_PREVIEW_LINES)
        .collect::<Vec<_>>()
        .join("\n");
    let mut preview: String = head.chars().take(DESCRIPTION_PREVIEW_CHARS).collect();
    preview = preview
        .trim_end()
        .trim_end_matches(['.', ',', ';', ':'])
        .trim_end()
        .to_string();
    preview.push('…');
    Some(preview)
}

/// One entry per line: trimmed, de-duplicated, overlong lines dropped, capped at `max_items`.
pub(crate) fn parse_lines(raw: &str, max_items: usize, max_chars: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    raw.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && l.chars().count() <= max_chars)
        .filter(|l| seen.insert(l.to_lowercase()))
        .take(max_items)
        .map(str::to_string)
        .collect()
}

/// Whole minutes typed by the user → seconds (`0`/empty/invalid = no limit).
pub(crate) fn parse_minutes(raw: &str) -> Option<u64> {
    let minutes = raw.trim().parse::<f64>().ok()?;
    (minutes.is_finite() && minutes > 0.0).then(|| (minutes.min(24.0 * 60.0) * 60.0).round() as u64)
}

/// BCP-47-ish language tag or `None` for "original / automatic".
pub(crate) fn normalize_lang(raw: &str) -> Option<String> {
    let tag: String = raw
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(16)
        .collect();
    (!tag.is_empty()).then_some(tag)
}

fn quality_label(height: u16) -> String {
    match height {
        0 => "Automatic".to_string(),
        2160 => "2160p (4K)".to_string(),
        1440 => "1440p (2K)".to_string(),
        h => format!("{h}p"),
    }
}

fn sb_action_value(action: SponsorAction) -> &'static str {
    match action {
        SponsorAction::AutoSkip => "auto_skip",
        SponsorAction::ManualPrompt => "manual_prompt",
        SponsorAction::Mute => "mute",
        SponsorAction::ShowOnly => "show_only",
        SponsorAction::Off | SponsorAction::Unknown => "off",
    }
}

pub(crate) fn parse_sb_action(raw: &str) -> SponsorAction {
    match raw {
        "auto_skip" => SponsorAction::AutoSkip,
        "manual_prompt" => SponsorAction::ManualPrompt,
        "mute" => SponsorAction::Mute,
        "show_only" => SponsorAction::ShowOnly,
        _ => SponsorAction::Off,
    }
}

/// The actions offered for a SponsorBlock category (highlights and full-video labels can
/// only be shown or hidden).
pub(crate) fn sb_action_options(category: &str) -> &'static [(SponsorAction, &'static str)] {
    const FULL: [(SponsorAction, &str); 5] = [
        (SponsorAction::AutoSkip, "Skip automatically"),
        (SponsorAction::ManualPrompt, "Ask to skip"),
        (SponsorAction::Mute, "Mute"),
        (SponsorAction::ShowOnly, "Show on the seek bar"),
        (SponsorAction::Off, "Off"),
    ];
    const SHOW: [(SponsorAction, &str); 2] = [
        (SponsorAction::ShowOnly, "Show"),
        (SponsorAction::Off, "Off"),
    ];
    match category {
        "poi_highlight" | "exclusive_access" => &SHOW,
        _ => &FULL,
    }
}

fn sb_action_selected(category: &str, action: SponsorAction) -> SponsorAction {
    match (category, action) {
        ("poi_highlight" | "exclusive_access", SponsorAction::Off) => SponsorAction::Off,
        ("poi_highlight" | "exclusive_access", _) => SponsorAction::ShowOnly,
        (_, SponsorAction::Unknown) => SponsorAction::ShowOnly,
        (_, action) => action,
    }
}

/// Feed health chip: tone and label.
pub(crate) fn feed_health_chip(health: &TubeFeedHealth) -> (&'static str, String) {
    if health.rss_breaker_open {
        ("bad", "Updates paused for a while".to_string())
    } else if health.stale_channels > 0 {
        (
            "warn",
            format!(
                "{} of {} channels catching up",
                health.stale_channels, health.total_channels
            ),
        )
    } else if health.total_channels == 1 {
        ("ok", "1 channel up to date".to_string())
    } else {
        (
            "ok",
            format!("{} channels up to date", health.total_channels),
        )
    }
}

pub(crate) fn import_summary(parsed: &TubeImportParsed) -> String {
    let count = parsed.len();
    let noun = match (&parsed.data, count) {
        (TubeImportData::Subscriptions(_), 1) => "channel",
        (TubeImportData::Subscriptions(_), _) => "channels",
        (TubeImportData::History(_), 1) => "video",
        (TubeImportData::History(_), _) => "videos",
    };
    let next = match parsed.data {
        TubeImportData::Subscriptions(_) => "review",
        TubeImportData::History(_) => "import",
    };
    let mut text = format!(
        "{}: {} {noun} ready to {next}",
        parsed.format.label(),
        format_thousands(count)
    );
    if parsed.skipped > 0 {
        text.push_str(&format!(" ({} skipped)", format_thousands(parsed.skipped)));
    }
    text
}

fn search_item_key(item: &TubeSearchItem) -> String {
    match item {
        TubeSearchItem::Video(v) => format!("v:{}", v.video_id),
        TubeSearchItem::Channel(c) => format!("c:{}", c.channel_id),
        TubeSearchItem::Playlist(p) => format!("p:{}", p.playlist_id),
    }
}

fn channel_tab_label(tab: &str) -> &'static str {
    match tab {
        "shorts" => "Shorts",
        "streams" => "Live",
        "playlists" => "Playlists",
        "about" => "About",
        _ => "Videos",
    }
}

pub(crate) fn verified_badge() -> impl IntoView {
    view! {
        <span class="mh-tube-verified" role="img" aria-label="Verified" title="Verified">
            <Icon name=IconName::CheckCircle class="af-icon--sm" />
        </span>
    }
}

pub(crate) fn channel_initials(name: &str) -> String {
    let letters: String = name
        .split_whitespace()
        .filter_map(|w| w.chars().next())
        .take(2)
        .collect();
    if letters.is_empty() {
        "YT".to_string()
    } else {
        letters.to_uppercase()
    }
}

/// Formats an ISO date prefix (`YYYY-MM-DD`) as `"Dec 15, 2026"` for Watch metadata.
fn fmt_upload_date(raw: &str) -> String {
    let date = raw.trim().split('T').next().unwrap_or("");
    let mut parts = date.split('-');
    let (Some(y), Some(m), Some(d)) = (parts.next(), parts.next(), parts.next()) else {
        return raw.trim().to_string();
    };
    let Ok(year) = y.parse::<u32>() else {
        return raw.trim().to_string();
    };
    let Ok(month) = m.parse::<usize>() else {
        return raw.trim().to_string();
    };
    let Ok(day) = d.parse::<u32>() else {
        return raw.trim().to_string();
    };
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    if (1..=12).contains(&month) && (1..=31).contains(&day) {
        format!("{} {day}, {year}", MONTHS[month - 1])
    } else {
        raw.trim().to_string()
    }
}

fn layout_class(layout: TubeLayoutMode) -> &'static str {
    match layout {
        TubeLayoutMode::List => "mh-tube-list",
        _ => "mh-tube-grid",
    }
}

fn grid_skeleton(count: usize) -> impl IntoView {
    view! {
        <div class="mh-tube-grid" aria-hidden="true">
            {(0..count)
                .map(|_| {
                    view! {
                        <div class="mh-tube-card">
                            <div class="mh-tube-thumb af-v2-skeleton"></div>
                            <div class="mh-tube-card-body">
                                <span class="mh-tube-card-title af-v2-skeleton">"\u{a0}"</span>
                                <span class="mh-tube-card-meta af-v2-skeleton">"\u{a0}"</span>
                            </div>
                        </div>
                    }
                })
                .collect_view()}
        </div>
    }
}

fn load_list<T>(
    target: RwSignal<Option<Result<Vec<T>, String>>>,
    path: String,
    keys: &'static [&'static str],
) where
    T: DeserializeOwned + Send + Sync + 'static,
{
    spawn_local(async move {
        let result = api_get_list::<T>(&path, keys).await.map_err(|e| e.message);
        let _ = target.try_set(Some(result));
    });
}

/// Loads a playlist into the queue when a watch page names one (`&list=`).
pub(crate) fn load_playlist_queue(tube: TubeUiContext, list: String, video_id: String) {
    let already = tube.playlist_id.get_untracked().as_deref() == Some(list.as_str())
        && tube
            .queue
            .with_untracked(|q| q.position_of(&video_id).is_some());
    if already {
        tube.queue.update(|q| {
            q.set_current(&video_id);
        });
        return;
    }
    spawn_local(async move {
        let encoded = encode_uri_component(&list);
        let items: Result<Vec<TubeQueueItem>, ApiErr> = if is_local_playlist_id(&list) {
            api_get::<TubePlaylistDetail>(&format!("{API}/playlists/{encoded}"))
                .await
                .map(|d| d.items.iter().map(TubeQueueItem::from).collect())
        } else {
            api_get::<TubeRemotePlaylistDetail>(&format!("{API}/playlist/{encoded}"))
                .await
                .map(|d| {
                    tube.ask_branding(&d.items);
                    d.items.iter().map(|v| tube.queue_item(v)).collect()
                })
        };
        match items {
            Ok(items) => {
                let current = tube.video_id.try_get_untracked().flatten();
                if current.as_deref() != Some(video_id.as_str()) {
                    return;
                }
                let Some(start) = items.iter().position(|i| i.video_id == video_id) else {
                    return;
                };
                let _ = tube
                    .queue
                    .try_update(|q| q.replace_from_playlist(items, start));
                let _ = tube.playlist_id.try_set(Some(list));
            }
            Err(err) => tube.toast(
                "warn",
                format!("Couldn't load the playlist queue: {}", err.message),
            ),
        }
    });
}

/// Toggles Watch later / Liked membership and reports it.
fn toggle_builtin_flag(
    tube: TubeUiContext,
    kind: &'static str,
    video: TubeVideoSummary,
    state: RwSignal<bool>,
    busy: RwSignal<bool>,
) {
    if busy.get_untracked() {
        return;
    }
    busy.set(true);
    spawn_local(async move {
        let result = toggle_builtin_playlist(kind, &video).await;
        let _ = busy.try_set(false);
        match result {
            Ok(added) => {
                let Some(previous) = state.try_get_untracked() else {
                    return;
                };
                let now = added.unwrap_or(!previous);
                let _ = state.try_set(now);
                let message = match (kind, now) {
                    ("liked", true) => "Added to Liked videos",
                    ("liked", false) => "Removed from Liked videos",
                    (_, true) => "Saved to Watch later",
                    (_, false) => "Removed from Watch later",
                };
                tube.toast("ok", message);
            }
            Err(err) => tube.toast(
                "bad",
                format!("Couldn't update the playlist: {}", err.message),
            ),
        }
    });
}

// ---------------------------------------------------------------------------
// Paged lists
// ---------------------------------------------------------------------------

/// Cursor-paged list state with stale-response protection.
struct Paged<T: Send + Sync + 'static> {
    items: RwSignal<Vec<T>>,
    cursor: RwSignal<Option<String>>,
    loading: RwSignal<bool>,
    loaded: RwSignal<bool>,
    error: RwSignal<Option<String>>,
    seq: StoredValue<u64>,
    key: fn(&T) -> String,
}

impl<T: Send + Sync + 'static> Clone for Paged<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: Send + Sync + 'static> Copy for Paged<T> {}

impl<T: Clone + Send + Sync + 'static> Paged<T> {
    fn new(key: fn(&T) -> String) -> Self {
        Self {
            items: RwSignal::new(Vec::new()),
            cursor: RwSignal::new(None),
            loading: RwSignal::new(false),
            loaded: RwSignal::new(false),
            error: RwSignal::new(None),
            seq: StoredValue::new(0),
            key,
        }
    }

    fn bump(&self) -> u64 {
        let seq = self.seq.try_get_value().unwrap_or(0).wrapping_add(1);
        let _ = self.seq.try_set_value(seq);
        seq
    }

    /// Starts a first-page load; current items stay until it lands.
    fn begin(&self) -> u64 {
        let seq = self.bump();
        let _ = self.loading.try_set(true);
        let _ = self.error.try_set(None);
        seq
    }

    fn clear(&self) {
        self.bump();
        let _ = self.items.try_set(Vec::new());
        let _ = self.cursor.try_set(None);
        let _ = self.loading.try_set(false);
        let _ = self.loaded.try_set(false);
        let _ = self.error.try_set(None);
    }

    fn begin_more(&self) -> Option<(u64, String)> {
        if self.loading.get_untracked() {
            return None;
        }
        let cursor = self.cursor.get_untracked()?;
        self.loading.set(true);
        self.error.set(None);
        Some((self.seq.get_value(), cursor))
    }

    fn is_current(&self, seq: u64) -> bool {
        self.seq.try_get_value() == Some(seq)
    }

    fn finish(&self, seq: u64, append: bool, result: Result<(Vec<T>, Option<String>), ApiErr>) {
        if !self.is_current(seq) {
            return;
        }
        let _ = self.loading.try_set(false);
        let _ = self.loaded.try_set(true);
        match result {
            Ok((items, next)) => {
                let key = self.key;
                let _ = self.items.try_update(|list| {
                    if !append {
                        list.clear();
                    }
                    let mut seen: HashSet<String> = list.iter().map(key).collect();
                    list.extend(items.into_iter().filter(|i| seen.insert(key(i))));
                });
                let _ = self.cursor.try_set(next.filter(|c| !c.is_empty()));
            }
            Err(err) => {
                let _ = self.error.try_set(Some(err.message));
            }
        }
    }

    fn remove_where(&self, pred: impl Fn(&T) -> bool) {
        self.items.update(|list| list.retain(|i| !pred(i)));
    }

    fn is_empty_now(&self) -> bool {
        self.items.with(Vec::is_empty)
    }
}

fn pager_footer<T, M, R>(pager: Paged<T>, more: M, retry: R) -> impl IntoView
where
    T: Clone + Send + Sync + 'static,
    M: Fn() + Copy + Send + Sync + 'static,
    R: Fn() + Copy + Send + Sync + 'static,
{
    view! {
        {move || {
            pager
                .error
                .get()
                .map(|message| {
                    view! {
                        <Callout tone="bad" title="Something went wrong" body=message>
                            <button
                                type="button"
                                class="af-v2-btn af-v2-btn--sm"
                                on:click=move |_| {
                                    if pager.cursor.with_untracked(Option::is_some) {
                                        more();
                                    } else {
                                        retry();
                                    }
                                }
                            >
                                <Icon name=IconName::RefreshCw />
                                "Try again"
                            </button>
                        </Callout>
                    }
                })
        }}
        <Show when=move || pager.cursor.with(Option::is_some) && pager.error.with(Option::is_none)>
            <div class="af-v2-toolbar">
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm"
                    disabled=move || pager.loading.get()
                    on:click=move |_| more()
                >
                    {move || if pager.loading.get() { "Loading…" } else { "Load more" }}
                </button>
            </div>
        </Show>
    }
}

// ---------------------------------------------------------------------------
// Shared building blocks
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
struct ChannelRef {
    channel_id: String,
    name: String,
    handle: Option<String>,
    avatar_url: Option<String>,
    verified: bool,
}

impl From<&TubeChannelSummary> for ChannelRef {
    fn from(c: &TubeChannelSummary) -> Self {
        Self {
            channel_id: c.channel_id.clone(),
            name: c.name.clone(),
            handle: c.handle.clone(),
            avatar_url: c.avatar_url.clone(),
            verified: c.verified,
        }
    }
}

impl From<&TubeVideoSummary> for ChannelRef {
    fn from(v: &TubeVideoSummary) -> Self {
        Self {
            channel_id: v.channel_id.clone(),
            name: v.channel_name.clone(),
            handle: None,
            avatar_url: v.channel_avatar_url.clone(),
            verified: v.channel_verified,
        }
    }
}

#[component]
fn SubscribeButton(
    channel: ChannelRef,
    subscribed: bool,
    #[prop(optional)] regular: bool,
    #[prop(optional)] on_change: Option<Callback<bool>>,
) -> impl IntoView {
    let tube = tube();
    let state = RwSignal::new(subscribed);
    let busy = RwSignal::new(false);
    let click = move |_| {
        if busy.get_untracked() || channel.channel_id.is_empty() {
            return;
        }
        busy.set(true);
        let ch = channel.clone();
        let was = state.get_untracked();
        spawn_local(async move {
            let path = format!(
                "{API}/subscriptions/{}",
                encode_uri_component(&ch.channel_id)
            );
            let result = if was {
                api_delete::<serde_json::Value>(&path).await.map(|_| false)
            } else {
                let body = serde_json::json!({
                    "name": ch.name,
                    "handle": ch.handle,
                    "avatar_url": ch.avatar_url,
                    "verified": ch.verified,
                });
                api_put::<_, serde_json::Value>(&path, &body)
                    .await
                    .map(|_| true)
            };
            let _ = busy.try_set(false);
            match result {
                Ok(now) => {
                    let _ = state.try_set(now);
                    tube.toast(
                        "ok",
                        if now {
                            format!("Subscribed to {}", ch.name)
                        } else {
                            format!("Unsubscribed from {}", ch.name)
                        },
                    );
                    if let Some(cb) = on_change {
                        cb.run(now);
                    }
                }
                Err(err) => tube.toast(
                    "bad",
                    format!("Couldn't update your subscription: {}", err.message),
                ),
            }
        });
    };
    view! {
        <button
            type="button"
            class=move || match (regular, state.get()) {
                (true, true) => "af-v2-btn",
                (true, false) => "af-v2-btn af-v2-btn-primary",
                (false, true) => "af-v2-btn af-v2-btn--sm",
                (false, false) => "af-v2-btn af-v2-btn--sm af-v2-btn-primary",
            }
            aria-pressed=move || state.get().to_string()
            disabled=move || busy.get()
            on:click=click
        >
            {move || {
                if state.get() {
                    view! { <Icon name=IconName::Check class="af-icon--sm" /> }
                } else {
                    view! { <Icon name=IconName::Bell class="af-icon--sm" /> }
                }
            }}
            {move || if state.get() { "Subscribed" } else { "Subscribe" }}
        </button>
    }
}

fn card_badge(video: &TubeVideoSummary) -> Option<AnyView> {
    match video.kind {
        TubeVideoKind::Live => {
            Some(view! { <span class="mh-tube-live-badge">"LIVE"</span> }.into_any())
        }
        TubeVideoKind::Upcoming => {
            Some(view! { <span class="mh-tube-upcoming-badge">"Upcoming"</span> }.into_any())
        }
        TubeVideoKind::Short => {
            let dur = video
                .duration_secs
                .filter(|d| *d > 0)
                .map(|d| fmt_clock(d as f64));
            Some(
                view! {
                    <span class="mh-tube-duration">
                        {match dur {
                            Some(t) => format!("Short · {t}"),
                            None => "Short".to_string(),
                        }}
                    </span>
                }
                .into_any(),
            )
        }
        _ => video.duration_secs.filter(|d| *d > 0).map(|d| {
            view! { <span class="mh-tube-duration">{fmt_clock(d as f64)}</span> }.into_any()
        }),
    }
}

/// Where a suggestion is shown.
#[derive(Clone, Debug, PartialEq)]
enum Place {
    ForYou,
    /// In the related list of this video, counted from 0.
    Beside(String, u16),
    /// "Popular on this server" is the same for everyone, so passing it over is not noted.
    Popular,
}

/// Extras for a card McHub suggested, as opposed to one the viewer went looking for.
#[derive(Clone, Debug)]
pub struct Suggestion {
    place: Place,
    /// One short line on why it is here.
    reason: Option<&'static str>,
    /// Names the video behind `reason`.
    similar_to: Option<String>,
}

impl Suggestion {
    fn new(place: Place) -> Self {
        Self {
            place,
            reason: None,
            similar_to: None,
        }
    }

    fn for_you(reason: TubeForYouReason) -> Self {
        let (reason, similar_to) = match reason {
            TubeForYouReason::SimilarTo { title } => (Some("More like"), Some(title)),
            TubeForYouReason::Subscribed => (Some("You follow this channel"), None),
            TubeForYouReason::WatchedChannel => (Some("You've watched this channel"), None),
            TubeForYouReason::SomethingNew => (Some("New channel for you"), None),
            TubeForYouReason::Other => (None, None),
        };
        Self {
            reason,
            similar_to,
            ..Self::new(Place::ForYou)
        }
    }

    fn text(&self) -> Option<String> {
        let reason = self.reason?;
        Some(match &self.similar_to {
            Some(title) => format!("{reason} “{title}”"),
            None => reason.to_string(),
        })
    }
}

/// Replaces a card after "Not interested", so the choice is visible and can be undone in place.
fn rejected_card(tube: TubeUiContext, video_id: String) -> impl IntoView {
    view! {
        <article class="mh-tube-card">
            <div class="mh-tube-gone" role="status">
                <p>"You'll see less like this."</p>
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm"
                    on:click=move |_| tube.set_not_interested(video_id.clone(), false)
                >
                    "Undo"
                </button>
            </div>
        </article>
    }
}

/// A video card; honours DeArrow titles/thumbnails and the watched-video filter.
#[component]
pub(crate) fn VideoCard(
    video: TubeVideoSummary,
    #[prop(optional)] playlist_id: Option<String>,
    #[prop(optional)] compact: bool,
    #[prop(optional)] suggestion: Option<Suggestion>,
    /// On a page of one channel or playlist, which shows everything whatever the filters say.
    #[prop(optional)]
    unfiltered: bool,
) -> impl IntoView {
    let app = crate::app();
    let tube = tube();
    let progress = Memo::new({
        let v = video.clone();
        move |_| tube.progress_fraction(&v)
    });
    let mode = Memo::new(move |_| tube.prefs.with(|e| e.prefs.filters.watched));
    let watched = Memo::new(move |_| progress.get().is_some_and(|f| f >= 0.9));
    let branding = late_branding(tube, &video);
    let hidden = Memo::new(move |_| {
        mode.get() == TubeWatchedMode::Hide && watched.get()
            || !unfiltered && branding.with(|b| b.as_ref().is_some_and(|b| b.filtered))
    });
    let dimmed = Memo::new(move |_| mode.get() == TubeWatchedMode::Dim && watched.get());
    let rejected = Memo::new({
        let id = video.video_id.clone();
        let suggested = suggestion.is_some();
        move |_| suggested && tube.not_interested.with(|set| set.contains(&id))
    });
    move || {
        (!hidden.get()).then(|| {
            if rejected.get() {
                return rejected_card(tube, video.video_id.clone()).into_any();
            }
            video_card_body(
                app,
                tube,
                video.clone(),
                playlist_id.clone(),
                compact,
                progress,
                dimmed,
                branding,
                suggestion.clone(),
            )
            .into_any()
        })
    }
}

/// The community title and thumbnail of a card that was sent before they were known.
fn late_branding(tube: TubeUiContext, video: &TubeVideoSummary) -> Memo<Option<TubeBranding>> {
    tube.ask_branding(std::slice::from_ref(video));
    let video = video.clone();
    Memo::new(move |_| tube.late_branding(&video))
}

/// `srcset` for a thumbnail shown larger than its 320 pixels, or on a sharper screen. Only YouTube's
/// own thumbnails come in two sizes.
fn thumb_srcset(url: &str) -> Option<String> {
    let resizable = url.starts_with("/api/hub/tube/img/vi/") && url.contains("?sig=");
    resizable.then(|| format!("{url} 320w, {url}&q=sd 640w"))
}

/// Browsers that know `auto` use the width the lazy image really has.
const THUMB_SIZES: &str = "auto, (max-width: 640px) 100vw, 320px";

#[allow(clippy::too_many_arguments)]
fn video_card_body(
    app: AppContext,
    tube: TubeUiContext,
    video: TubeVideoSummary,
    playlist_id: Option<String>,
    compact: bool,
    progress: Memo<Option<f64>>,
    dimmed: Memo<bool>,
    branding: Memo<Option<TubeBranding>>,
    suggestion: Option<Suggestion>,
) -> impl IntoView {
    let href = video_watch_href(&video, playlist_id.as_deref());
    let channel_href = tube_channel_href(&video.channel_id);
    let shown = Memo::new({
        let v = video.clone();
        move |_| {
            let mut v = v.clone();
            if let Some(late) = branding.get() {
                put_on(&mut v, &late);
            }
            (tube.display_title(&v), tube.display_thumb(&v))
        }
    });
    let title = Signal::derive(move || shown.with(|(title, _)| title.clone()));
    let thumb = Signal::derive(move || shown.with(|(_, thumb)| thumb.clone()));
    // Shorts are framed differently in the larger size, and beside the player 320 pixels are enough.
    let larger_thumb = !compact && video.kind != TubeVideoKind::Short;
    let badge = card_badge(&video);
    let meta = meta_line([views_text(video.views), video.published_text.clone()]);
    let kind = video.kind.as_str();
    let queue_video = video.clone();
    let in_wl = RwSignal::new(false);
    let wl_busy = RwSignal::new(false);
    let menu_key = format!(
        "{}-{}",
        video.video_id,
        NEXT_CARD_MENU_ID.fetch_add(1, Ordering::Relaxed)
    );
    let menu_key_check = menu_key.clone();
    let card_menu_open = Memo::new(move |_| {
        tube.open_card_menu
            .with(|cur| cur.as_deref() == Some(menu_key_check.as_str()))
    });
    let menu_key_toggle = menu_key;
    let on_watch_later = Callback::new({
        let wl_video = video.clone();
        move |()| toggle_builtin_flag(tube, "watch_later", wl_video.clone(), in_wl, wl_busy)
    });
    let on_enqueue = Callback::new(move |()| {
        let _ = tube.enqueue(tube.queue_item(&queue_video));
    });
    let suggested = suggestion.is_some();
    let place = suggestion.as_ref().map(|s| s.place.clone());
    let noted = !matches!(place, None | Some(Place::Popular));
    let (beside, place) = match place {
        Some(Place::Beside(beside, place)) => (Some(beside), Some(place)),
        _ => (None, None),
    };
    let reason = suggestion.and_then(|s| s.text());
    // Only offered while learning is on: without it there is nothing to teach.
    let can_reject = Memo::new(move |_| suggested && tube.prefs.with(|e| e.prefs.personalize));
    let on_reject = Callback::new({
        let id = video.video_id.clone();
        move |()| tube.set_not_interested(id.clone(), true)
    });
    // Beside the player, pictures leave the connection to the video until it shows something.
    let show_thumb = Memo::new(move |shown: Option<&bool>| {
        !compact || shown == Some(&true) || tube.settled.get()
    });
    let card_ref = NodeRef::<leptos::html::Article>::new();
    if noted {
        card_ref.on_load(move |card| {
            let card: web_sys::Element = card.unchecked_into();
            seen::watch(tube, &card);
        });
        on_cleanup(move || {
            if let Some(card) = card_ref.try_get_untracked().flatten() {
                let card: web_sys::Element = card.unchecked_into();
                seen::unwatch(&card);
            }
        });
    }
    let avatar_url = video
        .channel_avatar_url
        .clone()
        .filter(|u| !u.trim().is_empty());
    let inline_avatar_url = avatar_url.clone();
    let avatar_initials = channel_initials(&video.channel_name);
    let inline_avatar_initials = avatar_initials.clone();
    let avatar_href = channel_href.clone();
    let avatar_name = video.channel_name.clone();
    view! {
        <article
            class="mh-tube-card"
            class:mh-tube-card--watched=move || dimmed.get()
            data-kind=kind
            data-video-id=video.video_id.clone()
            data-beside=beside
            data-place=place
            node_ref=card_ref
        >
            <div class="mh-tube-thumb-wrap">
                <a
                    class="mh-tube-thumb"
                    href=href.clone()
                    tabindex="-1"
                    aria-hidden="true"
                    on:click=go(app, href.clone())
                >
                    // `src` last: Safari and Firefox start loading as soon as it is set.
                    <img
                        class="mh-tube-thumb-img"
                        loading="lazy"
                        decoding="async"
                        fetchpriority=compact.then_some("low")
                        sizes=THUMB_SIZES
                        srcset=move || {
                            (larger_thumb && show_thumb.get())
                                .then(|| thumb_srcset(&thumb.get()))
                                .flatten()
                        }
                        src=move || show_thumb.get().then(|| thumb.get())
                        alt=""
                    />
                    {badge}
                    {move || {
                        progress
                            .get()
                            .filter(|f| *f > 0.01)
                            .map(|f| {
                                view! {
                                    <span class="mh-tube-card-progress">
                                        <span
                                            class="mh-tube-card-progress-fill"
                                            style:width=format!("{:.1}%", f * 100.0)
                                        ></span>
                                    </span>
                                }
                            })
                    }}
                </a>
                <div class="mh-tube-thumb-actions">
                    <button
                        type="button"
                        class="af-v2-icon-btn"
                        aria-label="Watch later"
                        title="Watch later"
                        aria-pressed=move || in_wl.get().to_string()
                        disabled=move || wl_busy.get()
                        on:click=move |_| on_watch_later.run(())
                    >
                        <Icon name=IconName::Clock class="af-icon--sm" />
                    </button>
                    <button
                        type="button"
                        class="af-v2-icon-btn"
                        aria-label="Add to queue"
                        title="Add to queue"
                        on:click=move |_| on_enqueue.run(())
                    >
                        <Icon name=IconName::ListVideo class="af-icon--sm" />
                    </button>
                    <Show when=move || can_reject.get()>
                        <button
                            type="button"
                            class="af-v2-icon-btn"
                            aria-label="Not interested"
                            title="Not interested"
                            on:click=move |_| on_reject.run(())
                        >
                            <Icon name=IconName::EyeOff class="af-icon--sm" />
                        </button>
                    </Show>
                </div>
            </div>
            <div class="mh-tube-card-row">
                {(!compact).then(|| {
                    view! {
                        <a
                            class="mh-tube-card-avatar"
                            href=avatar_href.clone()
                            tabindex="-1"
                            aria-hidden="true"
                            title=avatar_name
                            on:click=go(app, avatar_href)
                        >
                            {match avatar_url {
                                Some(url) => view! {
                                    <img src=url alt="" loading="lazy" decoding="async" />
                                }
                                .into_any(),
                                None => view! { <span>{avatar_initials}</span> }.into_any(),
                            }}
                        </a>
                    }
                })}
                <div class="mh-tube-card-body">
                    <a class="mh-tube-card-title" href=href.clone() on:click=go(app, href)>
                        {move || title.get()}
                    </a>
                    <div class="mh-tube-card-meta mh-tube-card-channel">
                        {(!compact).then(|| {
                            view! {
                                <span class="mh-tube-list-avatar" aria-hidden="true">
                                    {match inline_avatar_url {
                                        Some(url) => view! {
                                            <img src=url alt="" loading="lazy" decoding="async" />
                                        }
                                        .into_any(),
                                        None => view! { <span>{inline_avatar_initials}</span> }.into_any(),
                                    }}
                                </span>
                            }
                        })}
                        <a href=channel_href.clone() on:click=go(app, channel_href)>
                            {video.channel_name.clone()}
                        </a>
                        {video.channel_verified.then(verified_badge)}
                    </div>
                    {(!meta.is_empty()).then(|| view! { <div class="mh-tube-card-meta">{meta}</div> })}
                    {reason.map(|text| view! { <div class="mh-tube-card-meta mh-tube-card-reason">{text}</div> })}
                    {video
                        .is_members_only
                        .then(|| view! { <span class="af-v2-chip af-v2-chip--xs">"Members only"</span> })}
                </div>
                <div class="mh-tube-card-more" data-tube-card-menu="">
                    <button
                        type="button"
                        class="af-v2-icon-btn"
                        data-variant="ghost"
                        aria-label="Video actions"
                        aria-haspopup="menu"
                        aria-expanded=move || card_menu_open.get().to_string()
                        on:click=move |_| {
                            if card_menu_open.get_untracked() {
                                tube.open_card_menu.set(None);
                            } else {
                                tube.open_card_menu.set(Some(menu_key_toggle.clone()));
                            }
                        }
                    >
                        <Icon name=IconName::MoreHorizontal />
                    </button>
                    <Show when=move || card_menu_open.get()>
                        <div class="mh-menu mh-tube-card-popover" role="menu">
                            <button
                                type="button"
                                class="mh-menu-item"
                                role="menuitem"
                                disabled=move || wl_busy.get()
                                on:click=move |_| {
                                    tube.open_card_menu.set(None);
                                    on_watch_later.run(());
                                }
                            >
                                <Icon name=IconName::Clock class="af-icon--sm" />
                                <span>
                                    {move || {
                                        if in_wl.get() {
                                            "Remove from Watch later"
                                        } else {
                                            "Watch later"
                                        }
                                    }}
                                </span>
                            </button>
                            <button
                                type="button"
                                class="mh-menu-item"
                                role="menuitem"
                                on:click=move |_| {
                                    tube.open_card_menu.set(None);
                                    on_enqueue.run(());
                                }
                            >
                                <Icon name=IconName::ListVideo class="af-icon--sm" />
                                <span>"Add to queue"</span>
                            </button>
                            <Show when=move || can_reject.get()>
                                <button
                                    type="button"
                                    class="mh-menu-item"
                                    role="menuitem"
                                    on:click=move |_| {
                                        tube.open_card_menu.set(None);
                                        on_reject.run(());
                                    }
                                >
                                    <Icon name=IconName::EyeOff class="af-icon--sm" />
                                    <span>"Not interested"</span>
                                </button>
                            </Show>
                        </div>
                    </Show>
                </div>
            </div>
        </article>
    }
}

#[component]
fn ChannelCard(channel: TubeChannelSummary) -> impl IntoView {
    let app = crate::app();
    let href = tube_channel_href(&channel.channel_id);
    let meta = meta_line([
        channel.handle.clone(),
        channel.subscriber_count_text.clone(),
    ]);
    let cref = ChannelRef::from(&channel);
    view! {
        <article class="mh-tube-card" data-kind="channel">
            <a
                class="mh-tube-thumb"
                href=href.clone()
                tabindex="-1"
                aria-hidden="true"
                on:click=go(app, href.clone())
            >
                {channel
                    .avatar_url
                    .clone()
                    .filter(|u| !u.trim().is_empty())
                    .map(|url| {
                        view! {
                            <img class="mh-tube-thumb-img" src=url alt="" loading="lazy" decoding="async" />
                        }
                    })}
            </a>
            <div class="mh-tube-card-body">
                <a class="mh-tube-card-title" href=href.clone() on:click=go(app, href)>
                    {channel.name.clone()}
                    {channel.verified.then(verified_badge)}
                </a>
                {(!meta.is_empty()).then(|| view! { <div class="mh-tube-card-meta">{meta}</div> })}
                {channel
                    .description_snippet
                    .clone()
                    .filter(|d| !d.trim().is_empty())
                    .map(|d| view! { <div class="mh-tube-card-meta mh-tube-channel-snippet">{d}</div> })}
            </div>
            <div class="mh-tube-actions mh-tube-channel-card-cta">
                <SubscribeButton channel=cref subscribed=channel.subscribed />
            </div>
        </article>
    }
}

#[component]
fn RemotePlaylistCard(
    playlist: TubeRemotePlaylistSummary,
    #[prop(optional)] on_remove: Option<Callback<()>>,
) -> impl IntoView {
    let app = crate::app();
    let href = tube_playlist_href(&playlist.playlist_id);
    let mut meta = meta_line([
        playlist.channel_name.clone(),
        playlist.video_count.map(video_count_text),
    ]);
    if meta.is_empty() {
        meta = "YouTube playlist".to_string();
    }
    view! {
        <article class="mh-tube-card" data-kind="playlist">
            <div class="mh-tube-thumb-wrap">
                <a
                    class="mh-tube-thumb mh-tube-playlist-thumb"
                    href=href.clone()
                    tabindex="-1"
                    aria-hidden="true"
                    on:click=go(app, href.clone())
                >
                    {match playlist
                        .thumbnail_url
                        .clone()
                        .filter(|u| !u.trim().is_empty())
                    {
                        Some(url) => view! {
                            <img class="mh-tube-thumb-img" src=url alt="" loading="lazy" decoding="async" />
                        }
                        .into_any(),
                        None => view! {
                            <span class="mh-tube-thumb-empty" aria-hidden="true">
                                <Icon name=IconName::ListVideo />
                            </span>
                        }
                        .into_any(),
                    }}
                    {playlist.video_count.filter(|n| *n > 0).map(|n| {
                        view! {
                            <span class="mh-tube-duration">
                                <Icon name=IconName::ListVideo />
                                {format!(" {}", fmt_count(n))}
                            </span>
                        }
                    })}
                </a>
                {on_remove.map(|cb| {
                    view! {
                        <div class="mh-tube-thumb-actions">
                            <button
                                type="button"
                                class="af-v2-icon-btn"
                                aria-label="Remove saved playlist"
                                title="Remove saved playlist"
                                on:click=move |_| cb.run(())
                            >
                                <Icon name=IconName::Trash2 class="af-icon--sm" />
                            </button>
                        </div>
                    }
                })}
            </div>
            <div class="mh-tube-card-body">
                <a class="mh-tube-card-title" href=href.clone() on:click=go(app, href)>
                    {playlist.title.clone()}
                </a>
                <div class="mh-tube-card-meta">{meta}</div>
            </div>
        </article>
    }
}

fn search_item_view(item: TubeSearchItem, unfiltered: bool) -> AnyView {
    match item {
        TubeSearchItem::Video(video) => {
            view! { <VideoCard video=video unfiltered=unfiltered /> }.into_any()
        }
        TubeSearchItem::Channel(channel) => view! { <ChannelCard channel=channel /> }.into_any(),
        TubeSearchItem::Playlist(playlist) => {
            view! { <RemotePlaylistCard playlist=playlist /> }.into_any()
        }
    }
}

#[component]
fn PrefSwitch(
    #[prop(into)] title: String,
    #[prop(optional, into)] hint: String,
    #[prop(into)] checked: Signal<bool>,
    on_toggle: Callback<bool>,
    #[prop(optional, into)] disabled: Signal<bool>,
) -> impl IntoView {
    view! {
        <button
            type="button"
            class="mh-pref-row"
            role="switch"
            aria-checked=move || checked.get().to_string()
            disabled=move || disabled.get()
            on:click=move |_| on_toggle.run(!checked.get_untracked())
        >
            <span class="mh-pref-copy">
                <span class="mh-pref-title">{title}</span>
                {(!hint.is_empty()).then(|| view! { <span class="mh-pref-hint">{hint}</span> })}
            </span>
            <span class="mh-switch" class:mh-switch--on=move || checked.get() aria-hidden="true">
                <span class="mh-switch-thumb"></span>
            </span>
        </button>
    }
}

fn pref_switch(
    tube: TubeUiContext,
    title: &'static str,
    hint: &'static str,
    get: fn(&TubePrefs) -> bool,
    set: fn(&mut TubePrefs, bool),
) -> impl IntoView {
    let checked = Signal::derive(move || tube.prefs.with(|e| get(&e.prefs)));
    let on_toggle = Callback::new(move |value: bool| tube.update_prefs(|p| set(p, value)));
    view! { <PrefSwitch title=title hint=hint checked=checked on_toggle=on_toggle /> }
}

#[component]
pub(crate) fn ConfirmDialog(
    #[prop(into)] title: String,
    #[prop(into)] title_id: String,
    #[prop(into)] body: String,
    #[prop(into)] confirm_label: String,
    #[prop(into)] busy: Signal<bool>,
    on_confirm: Callback<()>,
    on_close: Callback<()>,
) -> impl IntoView {
    view! {
        <TubeDialog title=title title_id=title_id on_close=on_close>
            <div class="mh-dialog-body">
                <p>{body}</p>
            </div>
            <div class="mh-dialog-foot">
                <button type="button" class="af-v2-btn af-v2-btn--sm" on:click=move |_| on_close.run(())>
                    "Cancel"
                </button>
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm"
                    data-tone="bad"
                    disabled=move || busy.get()
                    on:click=move |_| on_confirm.run(())
                >
                    {confirm_label}
                </button>
            </div>
        </TubeDialog>
    }
}

#[component]
fn CreatePlaylistDialog(
    on_close: Callback<()>,
    on_created: Callback<TubePlaylistSummary>,
) -> impl IntoView {
    let tube = tube();
    let title = RwSignal::new(String::new());
    let description = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let submit = move |ev: web_sys::SubmitEvent| {
        ev.prevent_default();
        let name = title.get_untracked().trim().to_string();
        if name.is_empty() {
            error.set(Some("Give the playlist a name.".to_string()));
            return;
        }
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        let desc = description.get_untracked().trim().to_string();
        let req = TubeCreatePlaylistRequest {
            title: name,
            description: (!desc.is_empty()).then_some(desc),
        };
        spawn_local(async move {
            let result =
                api_post::<_, TubePlaylistSummary>(&format!("{API}/playlists"), &req).await;
            let _ = busy.try_set(false);
            match result {
                Ok(playlist) => {
                    tube.toast("ok", format!("Created {}", playlist.title));
                    on_created.run(playlist);
                }
                Err(err) => {
                    let _ = error.try_set(Some(err.message));
                }
            }
        });
    };
    view! {
        <TubeDialog title="New playlist" title_id="mh-tube-new-playlist-title" on_close=on_close>
            <form class="mh-drawer-form" on:submit=submit>
                <div class="mh-dialog-body">
                    <label class="af-v2-field">
                        <span class="af-v2-label">"Name"</span>
                        <input
                            class="af-v2-input"
                            type="text"
                            maxlength=TUBE_MAX_PLAYLIST_TITLE_CHARS.to_string()
                            prop:value=move || title.get()
                            on:input=move |ev| {
                                title.set(event_target_value(&ev));
                                error.set(None);
                            }
                        />
                    </label>
                    <label class="af-v2-field">
                        <span class="af-v2-label">"Description (optional)"</span>
                        <textarea
                            class="af-v2-textarea"
                            rows="3"
                            maxlength=TUBE_MAX_PLAYLIST_DESC_CHARS.to_string()
                            prop:value=move || description.get()
                            on:input=move |ev| description.set(event_target_value(&ev))
                        ></textarea>
                    </label>
                    {move || error.get().map(|e| view! { <p class="af-v2-hint" role="alert">{e}</p> })}
                </div>
                <div class="mh-dialog-foot">
                    <button type="button" class="af-v2-btn af-v2-btn--sm" on:click=move |_| on_close.run(())>
                        "Cancel"
                    </button>
                    <button
                        type="submit"
                        class="af-v2-btn af-v2-btn--sm af-v2-btn-primary"
                        disabled=move || busy.get()
                    >
                        "Create"
                    </button>
                </div>
            </form>
        </TubeDialog>
    }
}

// ---------------------------------------------------------------------------
// Feed
// ---------------------------------------------------------------------------

const FEED_KINDS: [(&str, &str); 4] = [
    ("", "All"),
    ("video", "Videos"),
    ("short", "Shorts"),
    ("live,upcoming", "Live"),
];

#[component]
pub(crate) fn FeedView(view: Memo<TubeView>) -> impl IntoView {
    let app = crate::app();
    let tube = tube();
    let group = Memo::new(move |_| {
        view.with(|v| match v {
            TubeView::Feed { group_id } => group_id.clone(),
            _ => None,
        })
    });
    let kinds = RwSignal::new(String::new());
    let pager = Paged::<TubeVideoSummary>::new(|v| v.video_id.clone());
    let health = RwSignal::new(None::<TubeFeedHealth>);
    let filtered_out = RwSignal::new(0usize);
    let groups = RwSignal::new(None::<Result<Vec<TubeChannelGroup>, String>>);
    let refreshing = RwSignal::new(false);
    let layout = Memo::new(move |_| tube.prefs.with(|e| e.prefs.layout));

    let load_groups = move || {
        spawn_local(async move {
            let result = api_get_list_strict::<TubeChannelGroup>(
                &format!("{API}/groups"),
                &["groups", "items"],
            )
            .await
            .map_err(|e| e.message);
            let _ = groups.try_set(Some(result));
        });
    };
    load_groups();

    Effect::new(move |prev: Option<u64>| {
        let rev = tube.subscriptions_revision.get();
        if prev.is_some() && prev != Some(rev) {
            untrack(load_groups);
        }
        rev
    });

    let fetch = move |append: bool| {
        let (seq, cursor) = if append {
            match pager.begin_more() {
                Some((seq, cursor)) => (seq, Some(cursor)),
                None => return,
            }
        } else {
            (pager.begin(), None)
        };
        let path = query_path(
            &format!("{API}/feed"),
            &[
                ("group", group.get_untracked().as_deref()),
                ("kinds", Some(kinds.get_untracked().as_str())),
                ("cursor", cursor.as_deref()),
            ],
        );
        spawn_local(async move {
            let result = api_get::<TubeFeedResponse>(&path).await;
            if !pager.is_current(seq) {
                return;
            }
            let result = result.map(|resp| {
                let _ = health.try_set(Some(resp.health.clone()));
                if append {
                    let _ = filtered_out.try_update(|n| *n += resp.filtered_out);
                } else {
                    let _ = filtered_out.try_set(resp.filtered_out);
                }
                (resp.items, resp.next_cursor)
            });
            pager.finish(seq, append, result);
        });
    };

    Effect::new(move |_| {
        group.track();
        kinds.track();
        untrack(|| fetch(false));
    });

    let do_refresh = Callback::new(move |()| {
        if refreshing.get_untracked() {
            return;
        }
        refreshing.set(true);
        spawn_local(async move {
            let result =
                crate::api::api_post_empty::<serde_json::Value>(&format!("{API}/feed/refresh"))
                    .await;
            let _ = refreshing.try_set(false);
            match result {
                Ok(_) => fetch(false),
                Err(err) => tube.toast("bad", format!("Couldn't refresh: {}", err.message)),
            }
        });
    });

    let select_group = move |id: Option<String>| {
        app.navigate(&TubeView::Feed { group_id: id }.to_href());
    };

    view! {
        <header class="af-v2-page-head">
            <div class="af-v2-page-head-copy">
                <h1 class="af-v2-page-title">"Subscriptions"</h1>
                <p class="af-v2-lede">"New uploads from the channels you follow."</p>
            </div>
            <div class="af-v2-toolbar">
                {move || {
                    health
                        .get()
                        .map(|h| {
                            let (tone, label) = feed_health_chip(&h);
                            let title = h
                                .last_poll_at
                                .as_deref()
                                .map(|t| format!("Last checked {}", fmt_relative_time(t)));
                            view! {
                                <span class="af-v2-chip af-v2-chip--sm mh-tube-feed-status" data-tone=tone title=title>
                                    {label}
                                </span>
                            }
                        })
                }}
                <div class="af-v2-seg mh-tube-layout-toggle" role="group" aria-label="Layout">
                    <button
                        type="button"
                        class="af-v2-seg-btn"
                        class:af-v2-seg-btn--active=move || layout.get() != TubeLayoutMode::List
                        aria-pressed=move || (layout.get() != TubeLayoutMode::List).to_string()
                        aria-label="Grid"
                        title="Grid"
                        on:click=move |_| tube.update_prefs(|p| p.layout = TubeLayoutMode::Grid)
                    >
                        <Icon name=IconName::LayoutGrid />
                    </button>
                    <button
                        type="button"
                        class="af-v2-seg-btn"
                        class:af-v2-seg-btn--active=move || layout.get() == TubeLayoutMode::List
                        aria-pressed=move || (layout.get() == TubeLayoutMode::List).to_string()
                        aria-label="List"
                        title="List"
                        on:click=move |_| tube.update_prefs(|p| p.layout = TubeLayoutMode::List)
                    >
                        <Icon name=IconName::ListOrdered />
                    </button>
                </div>
                <a
                    class="af-v2-btn"
                    href=TubeView::Subscriptions.to_href()
                    aria-label="Manage channels"
                    title="Manage channels"
                    on:click=go(app, TubeView::Subscriptions.to_href())
                >
                    <Icon name=IconName::Layers />
                    <span class="mh-tube-subs-btn-label">"Manage channels"</span>
                </a>
                <button
                    type="button"
                    class="af-v2-btn"
                    disabled=move || refreshing.get()
                    on:click=move |_| do_refresh.run(())
                >
                    <Icon name=IconName::RefreshCw />
                    {move || if refreshing.get() { "Refreshing…" } else { "Refresh" }}
                </button>
            </div>
        </header>
        <div class="mh-tube-filter-bar">
            {move || {
                groups
                    .get()
                    .and_then(Result::ok)
                    .filter(|g| !g.is_empty())
                    .map(|list| {
                        view! {
                            <nav class="mh-tube-group-bar" aria-label="Channel groups">
                                <button
                                    type="button"
                                    aria-pressed=move || group.with(Option::is_none).to_string()
                                    on:click=move |_| select_group(None)
                                >
                                    "All channels"
                                </button>
                                {list
                                    .into_iter()
                                    .map(|g| {
                                        let id = g.id.clone();
                                        let pick = g.id.clone();
                                        view! {
                                            <button
                                                type="button"
                                                aria-pressed=move || {
                                                    (group.with(|cur| cur.as_deref() == Some(id.as_str())))
                                                        .to_string()
                                                }
                                                on:click=move |_| select_group(Some(pick.clone()))
                                            >
                                                {g.name}
                                            </button>
                                        }
                                    })
                                    .collect_view()}
                                <a
                                    href=TubeView::Subscriptions.to_href()
                                    on:click=go(app, TubeView::Subscriptions.to_href())
                                >
                                    <Icon name=IconName::SlidersHorizontal class="af-icon--sm" />
                                    "Manage"
                                </a>
                            </nav>
                        }
                    })
            }}
            <div class="af-v2-seg" role="group" aria-label="Video types">
                {FEED_KINDS
                    .iter()
                    .map(|&(value, label)| {
                        view! {
                            <button
                                type="button"
                                class="af-v2-seg-btn"
                                class:af-v2-seg-btn--active=move || kinds.with(|k| k == value)
                                aria-pressed=move || kinds.with(|k| k == value).to_string()
                                on:click=move |_| set_if_changed(kinds, value.to_string())
                            >
                                {label}
                            </button>
                        }
                    })
                    .collect_view()}
            </div>
            <button
                type="button"
                class="af-v2-icon-btn mh-tube-feed-refresh-m"
                aria-label="Refresh subscriptions"
                title="Refresh subscriptions"
                disabled=move || refreshing.get()
                on:click=move |_| do_refresh.run(())
            >
                <Icon name=IconName::RefreshCw />
            </button>
        </div>
        {move || {
            let hidden = filtered_out.get();
            (hidden > 0)
                .then(|| {
                    let settings = TubeView::Settings.to_href();
                    view! {
                        <p class="af-v2-hint">
                            {format!(
                                "{hidden} {} hidden by your filters. ",
                                if hidden == 1 { "video" } else { "videos" },
                            )}
                            <a href=settings.clone() on:click=go(app, settings)>
                                "Change filters"
                            </a>
                        </p>
                    }
                })
        }}
        {move || (pager.loading.get() && pager.is_empty_now()).then(|| grid_skeleton(8))}
        {move || {
            let empty = pager.loaded.get() && pager.is_empty_now() && pager.error.with(Option::is_none);
            empty
                .then(|| {
                    let no_subs = health.with(|h| h.as_ref().is_some_and(|h| h.total_channels == 0));
                    let channels_href = TubeView::Subscriptions.to_href();
                    let settings = TubeView::Settings.to_href();
                    if no_subs {
                        view! {
                            <EmptyState
                                icon=IconName::TvMinimalPlay
                                title="No subscriptions yet"
                                hint="Add a channel, search YouTube, or import your subscriptions from Google Takeout, NewPipe or Piped."
                            >
                                <a
                                    class="af-v2-btn af-v2-btn--sm af-v2-btn-primary"
                                    href=channels_href.clone()
                                    on:click=go(app, channels_href)
                                >
                                    <Icon name=IconName::Layers class="af-icon--sm" />
                                    "Manage channels"
                                </a>
                                <a class="af-v2-btn af-v2-btn--sm" href=settings.clone() on:click=go(app, settings)>
                                    "Import subscriptions"
                                </a>
                            </EmptyState>
                        }
                            .into_any()
                    } else {
                        view! {
                            <EmptyState
                                icon=IconName::Sparkles
                                title="Nothing new here"
                                hint="New uploads from your channels will show up here."
                            />
                        }
                            .into_any()
                    }
                })
        }}
        <div class=move || layout_class(layout.get())>
            <For each=move || pager.items.get() key=|v| v.video_id.clone() let:video>
                <VideoCard video=video />
            </For>
        </div>
        {pager_footer(pager, move || fetch(true), move || fetch(false))}
    }
}

// ---------------------------------------------------------------------------
// For you
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum ForYouList {
    Personal,
    Popular,
}

#[component]
pub(crate) fn ForYouView() -> impl IntoView {
    let list = RwSignal::new(ForYouList::Personal);
    let tab = move |target: ForYouList, label: &'static str| {
        view! {
            <button
                type="button"
                class="af-v2-seg-btn"
                class:af-v2-seg-btn--active=move || list.get() == target
                aria-pressed=move || (list.get() == target).to_string()
                on:click=move |_| set_if_changed(list, target)
            >
                {label}
            </button>
        }
    };
    let refresh = RwSignal::new(0u32);
    view! {
        <header class="af-v2-page-head">
            <div class="af-v2-page-head-copy">
                <h1 class="af-v2-page-title">"For you"</h1>
                <p class="af-v2-lede">
                    {move || match list.get() {
                        ForYouList::Personal => "Picked from what you watch. Only you see this page.",
                        ForYouList::Popular => "What several people here finished in the last month.",
                    }}
                </p>
            </div>
            <div class="af-v2-toolbar">
                <button type="button" class="af-v2-btn" on:click=move |_| refresh.update(|n| *n += 1)>
                    <Icon name=IconName::RefreshCw />
                    "Refresh"
                </button>
            </div>
        </header>
        <div class="af-v2-seg" role="group" aria-label="Suggestions">
            {tab(ForYouList::Personal, "Picked for you")}
            {tab(ForYouList::Popular, "Popular on this server")}
        </div>
        {move || match list.get() {
            ForYouList::Personal => view! { <PersonalPicks refresh=refresh /> }.into_any(),
            ForYouList::Popular => view! { <PopularHere refresh=refresh /> }.into_any(),
        }}
    }
}

#[component]
fn PersonalPicks(refresh: RwSignal<u32>) -> impl IntoView {
    let app = crate::app();
    let tube = tube();
    let pager = Paged::<TubeForYouItem>::new(|i| i.video.video_id.clone());
    let stage = RwSignal::new(None::<TubeTasteStage>);
    let layout = Memo::new(move |_| tube.prefs.with(|e| e.prefs.layout));

    let fetch = move |append: bool, choose_again: bool| {
        let (seq, cursor) = if append {
            match pager.begin_more() {
                Some((seq, cursor)) => (seq, Some(cursor)),
                None => return,
            }
        } else {
            (pager.begin(), None)
        };
        let path = query_path(
            &format!("{API}/for-you"),
            &[
                ("cursor", cursor.as_deref()),
                ("refresh", choose_again.then_some("1")),
            ],
        );
        spawn_local(async move {
            let result = api_get::<TubeForYouResponse>(&path).await;
            if !pager.is_current(seq) {
                return;
            }
            let result = result.map(|resp| {
                let _ = stage.try_set(Some(resp.stage));
                (resp.items, resp.next_cursor)
            });
            pager.finish(seq, append, result);
        });
    };

    // The server drops its picks whenever preferences are saved, so follow the saved revision
    // for the two settings that change this page.
    let settings = Memo::new(move |_| {
        tube.prefs
            .with(|e| (e.prefs.personalize, e.prefs.history_paused))
    });
    let saved = Memo::new(move |_| tube.prefs.with(|e| e.revision));
    Effect::new(move |prev: Option<(u32, (bool, bool), i64)>| {
        let now = (refresh.get(), settings.get(), saved.get());
        match prev {
            None => untrack(|| fetch(false, false)),
            Some((refreshes, _, _)) if refreshes != now.0 => untrack(|| fetch(false, true)),
            // Changed here first, saved a moment later: wait for the save.
            Some((_, before, revision)) if before != now.1 && revision == now.2 => {
                return (now.0, before, revision);
            }
            Some((_, before, _)) if before != now.1 => untrack(|| fetch(false, false)),
            Some(_) => {}
        }
        now
    });

    let more = move || fetch(true, false);
    let retry = move || fetch(false, false);
    view! {
        {move || {
            (stage.get() == Some(TubeTasteStage::Paused))
                .then(|| {
                    view! {
                        <p class="af-v2-hint">
                            "Watch history is paused, so what you watch isn't being learned from."
                        </p>
                    }
                })
        }}
        {move || (pager.loading.get() && pager.items.with(Vec::is_empty)).then(|| grid_skeleton(8))}
        {move || {
            let empty = pager.loaded.get() && pager.items.with(Vec::is_empty)
                && !pager.loading.get() && pager.error.with(Option::is_none);
            empty
                .then(|| {
                    if stage.get() == Some(TubeTasteStage::Off) {
                        return view! {
                            <EmptyState
                                icon=IconName::Sparkles
                                title="Suggestions are off"
                                hint="Turn on “Learn from what I watch” to get suggestions here."
                            >
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm af-v2-btn-primary"
                                    disabled=move || !tube.prefs_loaded.get()
                                    on:click=move |_| tube.update_prefs(|p| p.personalize = true)
                                >
                                    "Turn on"
                                </button>
                            </EmptyState>
                        }
                            .into_any();
                    }
                    let channels = TubeView::Subscriptions.to_href();
                    view! {
                        <EmptyState
                            icon=IconName::Sparkles
                            title="Nothing to go on yet"
                            hint="Watch a few videos or follow some channels, and suggestions will show up here."
                        >
                            <a
                                class="af-v2-btn af-v2-btn--sm af-v2-btn-primary"
                                href=channels.clone()
                                on:click=go(app, channels)
                            >
                                <Icon name=IconName::Layers class="af-icon--sm" />
                                "Manage channels"
                            </a>
                        </EmptyState>
                    }
                        .into_any()
                })
        }}
        <div class=move || layout_class(layout.get())>
            <For each=move || pager.items.get() key=|i| i.video.video_id.clone() let:item>
                <VideoCard video=item.video suggestion=Suggestion::for_you(item.reason) unfiltered=true />
            </For>
        </div>
        {pager_footer(pager, more, retry)}
    }
}

#[component]
fn PopularHere(refresh: RwSignal<u32>) -> impl IntoView {
    let tube = tube();
    let videos = RwSignal::new(None::<Result<Vec<TubeVideoSummary>, String>>);
    let layout = Memo::new(move |_| tube.prefs.with(|e| e.prefs.layout));
    let load = move || {
        spawn_local(async move {
            let result = api_get::<TubePopularResponse>(&format!("{API}/for-you/popular"))
                .await
                .map(|resp| resp.items)
                .map_err(|e| e.message);
            let _ = videos.try_set(Some(result));
        });
    };
    Effect::new(move |_| {
        refresh.track();
        untrack(load);
    });
    view! {
        {move || match videos.get() {
            None => grid_skeleton(8).into_any(),
            Some(Err(message)) => {
                view! {
                    <Callout tone="bad" title="Something went wrong" body=message>
                        <button type="button" class="af-v2-btn af-v2-btn--sm" on:click=move |_| load()>
                            <Icon name=IconName::RefreshCw />
                            "Try again"
                        </button>
                    </Callout>
                }
                    .into_any()
            }
            Some(Ok(items)) if items.is_empty() => {
                view! {
                    <EmptyState
                        icon=IconName::Users
                        title="Nothing here yet"
                        hint="When at least three other people here finish the same video, it shows up here."
                    />
                }
                    .into_any()
            }
            Some(Ok(items)) => {
                view! {
                    <div class=move || layout_class(layout.get())>
                        <For each=move || items.clone() key=|v| v.video_id.clone() let:video>
                            <VideoCard video=video suggestion=Suggestion::new(Place::Popular) />
                        </For>
                    </div>
                }
                    .into_any()
            }
        }}
    }
}

// ---------------------------------------------------------------------------
// Watch details
// ---------------------------------------------------------------------------

#[component]
pub(crate) fn WatchDetails(view: Memo<TubeView>) -> impl IntoView {
    let tube = tube();
    let video_id = Memo::new(move |_| {
        view.with(|v| match v {
            TubeView::Watch { video_id, .. } => video_id.clone(),
            _ => String::new(),
        })
    });
    let page = Memo::new(move |_| {
        let known = tube.page_known.get();
        let id = video_id.get();
        tube.watch
            .with(|w| page_state(known, w.as_ref().filter(|w| w.video.video_id == id)))
    });
    move || match (page.get(), tube.watch.get_untracked()) {
        (PageState::Pending, _) | (_, None) => {
            view! { <WatchPending video_id=video_id /> }.into_any()
        }
        (_, Some(watch)) => view! { <WatchInfo watch=watch /> }.into_any(),
    }
}

/// How much of the page under the player is there. It is drawn anew when this changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PageState {
    /// What `/play` knows is enough to start, but not to fill the page.
    Pending,
    /// `/watch` answered without what YouTube sends separately, such as the related videos.
    Short,
    Complete,
}

/// `known`: `/watch` has answered, however completely.
fn page_state(known: bool, watch: Option<&TubeWatchResponse>) -> PageState {
    match watch {
        Some(watch) if !watch.partial => PageState::Complete,
        Some(_) if known => PageState::Short,
        _ => PageState::Pending,
    }
}

/// Says that part of the page is missing, once that is certain.
fn details_notice(tube: TubeUiContext) -> impl IntoView {
    move || {
        tube.details_error.get().map(|message| {
            view! {
                <Callout tone="warn" title="The details couldn't be loaded" body=message>
                    <button
                        type="button"
                        class="af-v2-btn af-v2-btn--sm"
                        on:click=move |_| tube.retry_details()
                    >
                        <Icon name=IconName::RefreshCw />
                        "Try again"
                    </button>
                </Callout>
            }
        })
    }
}

#[component]
fn WatchPending(video_id: Memo<String>) -> impl IntoView {
    let tube = tube();
    let failed = Memo::new(move |_| tube.load_state.with(|s| s.error().map(str::to_string)));
    // The video may already play while the rest of the page is still on its way.
    let known = Memo::new(move |_| {
        let id = video_id.get();
        tube.watch.with(|w| {
            w.as_ref()
                .filter(|w| w.video.video_id == id && !w.video.title.trim().is_empty())
                .map(|w| w.video.clone())
        })
    });
    // The player says what it is waiting for; there may be nothing to add until it starts.
    let waiting = Memo::new(move |_| {
        tube.load_state
            .with(|s| matches!(s, TubeLoadState::Waiting(_)))
    });
    let title = move || match known.get() {
        Some(video) => {
            let title = tube.display_title(&video);
            let channel = video.channel_name.clone();
            view! {
                <h1>{title}</h1>
                <span class="mh-tube-card-meta">{channel}</span>
            }
            .into_any()
        }
        None => view! {
            <span class="mh-tube-card-title af-v2-skeleton">"\u{a0}"</span>
            <span class="mh-tube-card-meta af-v2-skeleton">"\u{a0}"</span>
        }
        .into_any(),
    };
    move || {
        if let Some(message) = failed.get() {
            return view! {
                <Callout tone="bad" title="This video couldn't be loaded" body=message>
                    <button
                        type="button"
                        class="af-v2-btn af-v2-btn--sm"
                        on:click=move |_| tube.try_again()
                    >
                        <Icon name=IconName::RefreshCw />
                        "Try again"
                    </button>
                </Callout>
            }
            .into_any();
        }
        if waiting.get() {
            return known
                .with(Option::is_some)
                .then(|| view! { <div class="mh-tube-watch-main">{title}</div> })
                .into_any();
        }
        if tube.details_error.with(Option::is_some) {
            return view! { <div class="mh-tube-watch-main">{title} {details_notice(tube)}</div> }
                .into_any();
        }
        view! {
            <div class="mh-tube-watch-main" aria-busy="true">
                {title}
                <span class="mh-tube-card-meta af-v2-skeleton">"\u{a0}"</span>
            </div>
        }
        .into_any()
    }
}

#[component]
fn WatchInfo(watch: TubeWatchResponse) -> impl IntoView {
    let app = crate::app();
    let tube = tube();
    let video = watch.video.clone();
    // Titles, dislikes and the ad warning from the community may arrive after the page.
    let latest = Memo::new({
        let id = video.video_id.clone();
        let first = (
            video.dearrow_title.clone(),
            watch.dislike_count,
            watch.ssai_suspected,
        );
        move |known: Option<&(Option<String>, Option<u64>, bool)>| {
            tube.watch
                .with(|w| {
                    w.as_ref().filter(|w| w.video.video_id == id).map(|w| {
                        (
                            w.video.dearrow_title.clone(),
                            w.dislike_count,
                            w.ssai_suspected,
                        )
                    })
                })
                .or_else(|| known.cloned())
                .unwrap_or_else(|| first.clone())
        }
    });
    let title = Signal::derive({
        let video = video.clone();
        move || {
            let mut v = video.clone();
            v.dearrow_title = latest.with(|l| l.0.clone());
            tube.display_title(&v)
        }
    });
    let liked = RwSignal::new(watch.liked);
    let like_busy = RwSignal::new(false);
    let in_wl = RwSignal::new(watch.in_watch_later);
    let wl_busy = RwSignal::new(false);
    let playlist_ids = RwSignal::new(watch.playlist_ids.clone());
    let archive_busy = RwSignal::new(false);
    let expanded = RwSignal::new(false);
    let show_dislikes = Memo::new(move |_| tube.prefs.with(|e| e.prefs.dearrow.return_dislikes));

    let channel_href = tube_channel_href(&video.channel_id);
    let meta = meta_line([
        views_text(video.views),
        watch
            .upload_date
            .as_deref()
            .map(fmt_upload_date)
            .or_else(|| video.published_text.clone()),
    ]);
    let like_count = watch.like_count;
    let preview = description_preview(&watch.description);
    let description = watch.description.trim().to_string();
    let chapters = watch.chapters.clone();
    let related = watch.related.clone();

    let like_video = video.clone();
    let wl_video = video.clone();
    let queue_video = video.clone();
    let share_video = video.clone();
    let report_video = video.clone();
    let archive_video = video.clone();
    let copy_id = video.video_id.clone();

    let share = Callback::new(move |_: web_sys::MouseEvent| {
        app.open_discuss_with_media_ref(MediaRef {
            item_id: Some(share_video.video_id.clone()),
            title: share_video.title.clone(),
            kind: MediaKind::YouTube,
            subtitle: Some(share_video.channel_name.clone()),
            year: None,
            tmdb_id: None,
        });
    });
    let report = Callback::new(move |_: web_sys::MouseEvent| {
        app.open_issue_for_title(
            MediaKind::YouTube,
            Some(report_video.video_id.clone()),
            report_video.title.clone(),
            Some(format!(
                "{} · youtube.com/watch?v={}",
                report_video.channel_name, report_video.video_id
            )),
        );
    });
    let archive = Callback::new(move |_: web_sys::MouseEvent| {
        if archive_busy.get_untracked() {
            return;
        }
        archive_busy.set(true);
        let req = TubeArchiveRequest {
            video_id: archive_video.video_id.clone(),
            title: Some(archive_video.title.clone()),
            channel_name: Some(archive_video.channel_name.clone()),
            audio_only: Some(false),
        };
        spawn_local(async move {
            let result = api_post::<_, TubeArchiveJob>(&format!("{API}/archive"), &req).await;
            let _ = archive_busy.try_set(false);
            match result {
                Ok(_) => tube.toast(
                    "ok",
                    "Saving to Jellyfin. Track it under Playlists › Saved to Jellyfin.",
                ),
                Err(err) => {
                    tube.toast("bad", format!("Couldn't save to Jellyfin: {}", err.message))
                }
            }
        });
    });
    let copy_link = Callback::new(move |_: web_sys::MouseEvent| {
        let id = copy_id.clone();
        spawn_local(async move {
            let url = format!("https://www.youtube.com/watch?v={id}");
            if copy_to_clipboard(&url).await {
                tube.toast("ok", "Link copied");
            } else {
                tube.toast("bad", "Couldn't copy the link");
            }
        });
    });
    let party = Callback::new(move |_: web_sys::MouseEvent| {
        tube.queue_open.set(false);
        tube.party_open.set(true);
    });

    let more_open = RwSignal::new(false);
    let more_outside = window_event_listener(ev::pointerdown, move |ev| {
        if more_open.try_get_untracked() == Some(true) && !event_within(&ev, "[data-tube-more]") {
            more_open.set(false);
        }
    });
    let more_escape = window_event_listener(ev::keydown, move |ev| {
        if ev.key() == "Escape" && more_open.try_get_untracked() == Some(true) {
            ev.prevent_default();
            more_open.set(false);
        }
    });
    on_cleanup(move || {
        more_outside.remove();
        more_escape.remove();
    });

    let main = view! {
        <div class="mh-tube-watch-main">
            <h1>{move || title.get()}</h1>
            {details_notice(tube)}
            <Show when=move || latest.with(|l| l.2)>
                <Callout
                    tone="warn"
                    title="Ads may be stitched into this stream"
                    body="SponsorBlock timings can be off for this video."
                />
            </Show>
            {watch
                .quality_note
                .clone()
                .filter(|n| !n.trim().is_empty())
                .map(|note| view! { <p class="af-v2-hint">{note}</p> })}
            <div class="mh-tube-channel-head">
                {video
                    .channel_avatar_url
                    .clone()
                    .filter(|u| !u.trim().is_empty())
                    .map(|url| view! { <img src=url alt="" loading="lazy" decoding="async" /> })}
                <div class="af-v2-page-head-copy">
                    <a class="mh-tube-card-title" href=channel_href.clone() on:click=go(app, channel_href)>
                        {video.channel_name.clone()}
                        {video.channel_verified.then(verified_badge)}
                    </a>
                    {(!meta.is_empty()).then(|| view! { <span class="mh-tube-card-meta">{meta.clone()}</span> })}
                </div>
                <SubscribeButton channel=ChannelRef::from(&video) subscribed=watch.subscribed />
            </div>
            <div class="mh-tube-actions">
                <div class="mh-tube-vote-pill">
                    <button
                        type="button"
                        class="af-v2-btn af-v2-btn--sm"
                        aria-pressed=move || liked.get().to_string()
                        disabled=move || like_busy.get()
                        on:click=move |_| {
                            toggle_builtin_flag(tube, "liked", like_video.clone(), liked, like_busy)
                        }
                    >
                        <Icon name=IconName::ThumbsUp />
                        {move || {
                            let base = like_count.unwrap_or(0);
                            let shown = if liked.get() && !watch.liked {
                                base + 1
                            } else if !liked.get() && watch.liked {
                                base.saturating_sub(1)
                            } else {
                                base
                            };
                            if like_count.is_some() { fmt_count(shown) } else { "Like".to_string() }
                        }}
                    </button>
                    {move || {
                        (show_dislikes.get())
                            .then(|| latest.with(|l| l.1))
                            .flatten()
                            .map(|n| {
                                let formatted = fmt_count(n);
                                let aria = format!("{formatted} dislikes");
                                view! {
                                    <span
                                        class="mh-tube-dislike-count"
                                        title="Estimated dislikes (Return YouTube Dislike)"
                                        aria-label=aria
                                    >
                                        <Icon name=IconName::ThumbsDown class="af-icon--sm" />
                                        {formatted}
                                    </span>
                                }
                            })
                    }}
                </div>
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm"
                    aria-label="Watch later"
                    title="Watch later"
                    aria-pressed=move || in_wl.get().to_string()
                    disabled=move || wl_busy.get()
                    on:click=move |_| {
                        toggle_builtin_flag(tube, "watch_later", wl_video.clone(), in_wl, wl_busy)
                    }
                >
                    <Icon name=IconName::Clock />
                    <span class="mh-tube-wl-label">"Watch later"</span>
                </button>
                <SaveToPlaylist video=video.clone() playlist_ids=playlist_ids />
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm"
                    aria-label="Add to queue"
                    title="Add to queue"
                    on:click=move |_| {
                        // Its community title may have come after the page.
                        let latest = tube.watch.with_untracked(|w| {
                            w.as_ref()
                                .map(|w| w.video.clone())
                                .filter(|v| v.video_id == queue_video.video_id)
                        });
                        let video = latest.as_ref().unwrap_or(&queue_video);
                        let _ = tube.enqueue(tube.queue_item(video));
                    }
                >
                    <Icon name=IconName::ListVideo />
                    <span class="mh-tube-queue-full">"Add to queue"</span>
                    <span class="mh-tube-queue-short" aria-hidden="true">"Queue"</span>
                </button>
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm mh-tube-share-inline"
                    on:click=move |ev| share.run(ev)
                >
                    <Icon name=IconName::Send />
                    "Share to chat"
                </button>
                <div class="mh-pop-wrap" data-tube-more="">
                    <button
                        type="button"
                        class="af-v2-btn af-v2-btn--sm"
                        aria-haspopup="menu"
                        aria-expanded=move || more_open.get().to_string()
                        aria-label="More actions"
                        title="More actions"
                        on:click=move |_| more_open.update(|v| *v = !*v)
                    >
                        <Icon name=IconName::MoreHorizontal />
                    </button>
                    <Show when=move || more_open.get()>
                        <div
                            class="mh-tube-sheet-scrim"
                            aria-hidden="true"
                            on:click=move |_| more_open.set(false)
                        ></div>
                        <div class="mh-menu mh-menu--up mh-tube-more-menu" role="menu" aria-label="More actions">
                            <button
                                type="button"
                                class="mh-menu-item mh-tube-share-sheet"
                                role="menuitem"
                                on:click=move |ev| {
                                    more_open.set(false);
                                    share.run(ev);
                                }
                            >
                                <span class="mh-tube-menu-item-label">
                                    <Icon name=IconName::Send class="af-icon--sm" />
                                    "Share to chat"
                                </span>
                            </button>
                            <button
                                type="button"
                                class="mh-menu-item"
                                role="menuitem"
                                on:click=move |ev| {
                                    more_open.set(false);
                                    party.run(ev);
                                }
                            >
                                <span class="mh-tube-menu-item-label">
                                    <Icon name=IconName::Users class="af-icon--sm" />
                                    {move || if tube.party.with(Option::is_some) { "Open watch party" } else { "Watch party" }}
                                </span>
                            </button>
                            <Show when=move || {
                                app.session
                                    .with(|s| s.as_ref().is_some_and(|s| s.user.is_admin))
                            }>
                                <button
                                    type="button"
                                    class="mh-menu-item"
                                    role="menuitem"
                                    disabled=move || archive_busy.get()
                                    on:click=move |ev| {
                                        more_open.set(false);
                                        archive.run(ev);
                                    }
                                >
                                    <span class="mh-tube-menu-item-label">
                                        <Icon name=IconName::HardDrive class="af-icon--sm" />
                                        "Save to Jellyfin"
                                    </span>
                                </button>
                            </Show>
                            <button
                                type="button"
                                class="mh-menu-item"
                                role="menuitem"
                                on:click=move |ev| {
                                    more_open.set(false);
                                    copy_link.run(ev);
                                }
                            >
                                <span class="mh-tube-menu-item-label">
                                    <Icon name=IconName::Link class="af-icon--sm" />
                                    "Copy link"
                                </span>
                            </button>
                            <button
                                type="button"
                                class="mh-menu-item"
                                role="menuitem"
                                on:click=move |ev| {
                                    more_open.set(false);
                                    report.run(ev);
                                }
                            >
                                <span class="mh-tube-menu-item-label">
                                    <Icon name=IconName::Flag class="af-icon--sm" />
                                    "Report a problem"
                                </span>
                            </button>
                        </div>
                    </Show>
                </div>
            </div>
            {(!description.is_empty())
                .then(|| {
                    let full = description.clone();
                    let short = preview.clone();
                    let collapsible = short.is_some();
                    view! {
                        <section class="af-v2-panel af-v2-panel--pad mh-tube-desc" aria-label="Description">
                            <p class="mh-tube-card-meta" style:white-space="pre-line">
                                {move || {
                                    match (&short, expanded.get()) {
                                        (Some(s), false) => s.clone(),
                                        _ => full.clone(),
                                    }
                                }}
                            </p>
                            {collapsible
                                .then(|| {
                                    view! {
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--xs"
                                            aria-expanded=move || expanded.get().to_string()
                                            on:click=move |_| expanded.update(|e| *e = !*e)
                                        >
                                            {move || if expanded.get() { "Show less" } else { "Show more" }}
                                        </button>
                                    }
                                })}
                        </section>
                    }
                })}
            {(!chapters.is_empty()).then(|| chapters_view(tube, chapters))}
            <CommentsSection video_id=video.video_id.clone() />
        </div>
    };

    let playing = video.video_id.clone();
    let rail = view! {
        <aside class="mh-tube-watch-rail" aria-label="Up next">
            {move || {
                let count = tube.queue.with(|q| q.len());
                (count > 0)
                    .then(|| {
                        view! {
                            <div class="af-v2-toolbar">
                                <span class="af-v2-hint">
                                    {format!(
                                        "{count} {} in your queue",
                                        if count == 1 { "video" } else { "videos" },
                                    )}
                                </span>
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--xs"
                                    aria-pressed=move || tube.queue_open.get().to_string()
                                    on:click=move |_| {
                                        tube.party_open.set(false);
                                        tube.queue_open.update(|o| *o = !*o);
                                    }
                                >
                                    <Icon name=IconName::ListVideo />
                                    {move || if tube.queue_open.get() { "Hide queue" } else { "Show queue" }}
                                </button>
                            </div>
                        }
                    })
            }}
            <div class="mh-pref-list">
                {pref_switch(
                    tube,
                    "Autoplay",
                    "Play your queue, then a related video, when this one ends.",
                    |p| p.autoplay,
                    |p, v| p.autoplay = v,
                )}
            </div>
            <h2 class="af-v2-section-title">"Related"</h2>
            {related
                .into_iter()
                .zip(0..)
                .map(|(v, place)| {
                    let place = Place::Beside(playing.clone(), place);
                    view! { <VideoCard video=v compact=true suggestion=Suggestion::new(place) /> }
                })
                .collect_view()}
        </aside>
    };

    view! { <div class="mh-tube-watch-layout">{main}{rail}</div> }
}

fn chapters_view(tube: TubeUiContext, chapters: Vec<mchub_models::TubeChapter>) -> impl IntoView {
    let starts: Vec<f64> = chapters.iter().map(|c| c.start_secs).collect();
    let active = Memo::new(move |_| {
        let t = tube.current_time.get();
        starts.iter().rposition(|s| *s <= t + 0.25)
    });
    view! {
        <section aria-labelledby="mh-tube-chapters-title">
            <h2 id="mh-tube-chapters-title" class="af-v2-section-title">
                "Chapters"
            </h2>
            <ol class="mh-tube-chapters">
                {chapters
                    .into_iter()
                    .enumerate()
                    .map(|(i, chapter)| {
                        let start = chapter.start_secs;
                        view! {
                            <li>
                                <button
                                    type="button"
                                    aria-current=move || (active.get() == Some(i)).then_some("true")
                                    on:click=move |_| tube.seek_to(start)
                                >
                                    <time>{fmt_clock(start)}</time>
                                    <span>{chapter.title}</span>
                                </button>
                            </li>
                        }
                    })
                    .collect_view()}
            </ol>
        </section>
    }
}

#[component]
fn SaveToPlaylist(video: TubeVideoSummary, playlist_ids: RwSignal<Vec<String>>) -> impl IntoView {
    let tube = tube();
    let open = RwSignal::new(false);
    let creating = RwSignal::new(false);
    let playlists = RwSignal::new(None::<Vec<TubePlaylistSummary>>);
    let load_error = RwSignal::new(None::<String>);
    let busy = RwSignal::new(None::<String>);

    let load = move || {
        load_error.set(None);
        spawn_local(async move {
            let result = api_get_list::<TubePlaylistSummary>(
                &format!("{API}/playlists"),
                &["playlists", "items"],
            )
            .await;
            match result {
                Ok(list) => {
                    let mine: Vec<TubePlaylistSummary> = list
                        .into_iter()
                        .filter(|p| p.kind == TubePlaylistKind::User)
                        .collect();
                    let _ = playlists.try_set(Some(mine));
                }
                Err(err) => {
                    let _ = load_error.try_set(Some(err.message));
                }
            }
        });
    };

    let toggle = Callback::new(move |playlist: TubePlaylistSummary| {
        if busy.with_untracked(Option::is_some) {
            return;
        }
        let member = playlist_ids.with_untracked(|ids| ids.contains(&playlist.id));
        busy.set(Some(playlist.id.clone()));
        let req = item_add_request(&video);
        spawn_local(async move {
            let base = format!(
                "{API}/playlists/{}/items",
                encode_uri_component(&playlist.id)
            );
            let result = if member {
                api_delete::<serde_json::Value>(&format!(
                    "{base}/{}",
                    encode_uri_component(&req.video_id)
                ))
                .await
            } else {
                api_post::<_, serde_json::Value>(&base, &req).await
            };
            let _ = busy.try_set(None);
            match result {
                Ok(_) => {
                    let _ = playlist_ids.try_update(|ids| {
                        if member {
                            ids.retain(|i| i != &playlist.id);
                        } else if !ids.contains(&playlist.id) {
                            ids.push(playlist.id.clone());
                        }
                    });
                    tube.toast(
                        "ok",
                        if member {
                            format!("Removed from {}", playlist.title)
                        } else {
                            format!("Saved to {}", playlist.title)
                        },
                    );
                }
                Err(err) => tube.toast(
                    "bad",
                    format!("Couldn't update {}: {}", playlist.title, err.message),
                ),
            }
        });
    });

    let outside = window_event_listener(ev::pointerdown, move |ev| {
        if open.try_get_untracked() == Some(true) && !event_within(&ev, "[data-tube-save]") {
            open.set(false);
        }
    });
    let save_escape = window_event_listener(ev::keydown, move |ev| {
        if ev.key() == "Escape" && open.try_get_untracked() == Some(true) {
            open.set(false);
        }
    });
    on_cleanup(move || {
        outside.remove();
        save_escape.remove();
    });

    view! {
        <div class="mh-pop-wrap" data-tube-save="">
            <button
                type="button"
                class="af-v2-btn af-v2-btn--sm"
                aria-haspopup="menu"
                aria-expanded=move || open.get().to_string()
                on:click=move |_| {
                    let next = !open.get_untracked();
                    open.set(next);
                    if next && playlists.with_untracked(Option::is_none) {
                        load();
                    }
                }
            >
                <Icon name=IconName::Bookmark />
                "Save"
            </button>
            <Show when=move || open.get()>
                <div
                    class="mh-tube-sheet-scrim"
                    aria-hidden="true"
                    on:click=move |_| open.set(false)
                ></div>
                <div
                    class="mh-popover"
                    role="menu"
                    aria-label="Save to playlist"
                >
                    {move || match playlists.get() {
                        None => match load_error.get() {
                            Some(err) => view! {
                                <p class="af-v2-hint" role="alert">
                                    {format!("Couldn't load your playlists: {err}")}
                                </p>
                                <button
                                    type="button"
                                    class="mh-menu-item"
                                    role="menuitem"
                                    on:click=move |_| load()
                                >
                                    <Icon name=IconName::RefreshCw />
                                    "Retry"
                                </button>
                            }
                            .into_any(),
                            None => view! { <p class="af-v2-hint">"Loading playlists…"</p> }.into_any(),
                        },
                        Some(list) if list.is_empty() => {
                            view! { <p class="af-v2-hint">"You don't have any playlists yet."</p> }
                                .into_any()
                        }
                        Some(list) => {
                            list.into_iter()
                                .map(|playlist| {
                                    let id = playlist.id.clone();
                                    let busy_id = playlist.id.clone();
                                    let label = playlist.title.clone();
                                    let checked = Memo::new(move |_| {
                                        playlist_ids.with(|ids| ids.contains(&id))
                                    });
                                    view! {
                                        <button
                                            type="button"
                                            class="mh-menu-item"
                                            role="menuitemcheckbox"
                                            aria-checked=move || checked.get().to_string()
                                            disabled=move || {
                                                busy.with(|b| b.as_deref() == Some(busy_id.as_str()))
                                            }
                                            on:click=move |_| toggle.run(playlist.clone())
                                        >
                                            {move || {
                                                if checked.get() {
                                                    view! { <Icon name=IconName::Check /> }
                                                } else {
                                                    view! { <Icon name=IconName::Plus /> }
                                                }
                                            }}
                                            <span>{label}</span>
                                        </button>
                                    }
                                })
                                .collect_view()
                                .into_any()
                        }
                    }}
                    <button
                        type="button"
                        class="mh-menu-item"
                        role="menuitem"
                        on:click=move |_| {
                            open.set(false);
                            creating.set(true);
                        }
                    >
                        <Icon name=IconName::Plus />
                        "New playlist…"
                    </button>
                </div>
            </Show>
            <Show when=move || creating.get()>
                <CreatePlaylistDialog
                    on_close=Callback::new(move |_| creating.set(false))
                    on_created=Callback::new(move |playlist: TubePlaylistSummary| {
                        creating.set(false);
                        playlists
                            .update(|list| {
                                if let Some(list) = list {
                                    list.push(playlist.clone());
                                }
                            });
                        toggle.run(playlist);
                    })
                />
            </Show>
        </div>
    }
}

#[component]
fn CommentsSection(video_id: String) -> impl IntoView {
    let open = RwSignal::new(false);
    let pager = Paged::<TubeComment>::new(|c| c.id.clone());
    let total = RwSignal::new(None::<String>);
    let id = StoredValue::new(video_id);
    let fetch = move |append: bool| {
        let (seq, cursor) = if append {
            match pager.begin_more() {
                Some((seq, cursor)) => (seq, Some(cursor)),
                None => return,
            }
        } else {
            (pager.begin(), None)
        };
        let path = query_path(
            &format!("{API}/comments/{}", encode_uri_component(&id.get_value())),
            &[("cursor", cursor.as_deref())],
        );
        spawn_local(async move {
            let result = api_get::<TubeCommentsResponse>(&path).await;
            let result = result.map(|resp| {
                if resp.total_count_text.is_some() {
                    let _ = total.try_set(resp.total_count_text.clone());
                }
                (resp.comments, resp.next_cursor)
            });
            pager.finish(seq, append, result);
        });
    };
    view! {
        <section class="mh-tube-comments" aria-labelledby="mh-tube-comments-title">
            <h2 id="mh-tube-comments-title" class="af-v2-section-title">
                "Comments"
                {move || total.get().map(|t| view! { <span class="af-v2-hint">{t}</span> })}
            </h2>
            <Show
                when=move || open.get()
                fallback=move || {
                    view! {
                        <div>
                            <button
                                type="button"
                                class="af-v2-btn af-v2-btn--sm"
                                on:click=move |_| {
                                    open.set(true);
                                    fetch(false);
                                }
                            >
                                <Icon name=IconName::MessageSquare />
                                "Show comments"
                            </button>
                        </div>
                    }
                }
            >
                {move || {
                    (pager.loaded.get() && pager.is_empty_now() && pager.error.with(Option::is_none))
                        .then(|| view! { <p class="af-v2-hint">"No comments to show."</p> })
                }}
                {move || {
                    (pager.loading.get() && pager.is_empty_now())
                        .then(|| view! { <p class="af-v2-hint" role="status">"Loading comments…"</p> })
                }}
                <For each=move || pager.items.get() key=|c| c.id.clone() let:comment>
                    <CommentItem comment=comment video_id=id.get_value() />
                </For>
                {pager_footer(pager, move || fetch(true), move || fetch(false))}
            </Show>
        </section>
    }
}

#[component]
fn CommentItem(comment: TubeComment, video_id: String) -> impl IntoView {
    let replies = Paged::<TubeComment>::new(|c| c.id.clone());
    let replies_open = RwSignal::new(false);
    let first_cursor = comment.replies_cursor.clone();
    let fetch_replies = move |append: bool| {
        let (seq, cursor) = if append {
            match replies.begin_more() {
                Some((seq, cursor)) => (seq, Some(cursor)),
                None => return,
            }
        } else {
            (replies.begin(), first_cursor.clone())
        };
        let Some(cursor) = cursor else {
            return;
        };
        let path = query_path(
            &format!("{API}/comments/{}", encode_uri_component(&video_id)),
            &[("cursor", Some(cursor.as_str()))],
        );
        spawn_local(async move {
            let result = api_get::<TubeCommentsResponse>(&path)
                .await
                .map(|resp| (resp.comments, resp.next_cursor));
            replies.finish(seq, append, result);
        });
    };
    let fetch_more = fetch_replies.clone();
    let reply_count = comment.reply_count;
    let has_replies = reply_count > 0 && comment.replies_cursor.is_some();
    let meta = meta_line([
        Some(comment.published_text.clone()),
        comment.is_pinned.then(|| "Pinned".to_string()),
    ]);
    let footer = meta_line([
        comment
            .like_count_text
            .clone()
            .map(|l| format!("{l} likes")),
        comment
            .is_hearted
            .then(|| "Hearted by the creator".to_string()),
    ]);
    view! {
        <article>
            {match comment.author_avatar_url.clone().filter(|u| !u.trim().is_empty()) {
                Some(url) => view! { <img src=url alt="" loading="lazy" decoding="async" /> }.into_any(),
                None => {
                    view! {
                        <span class="af-v2-avatar af-v2-avatar--sm" aria-hidden="true">
                            {initials(&comment.author)}
                        </span>
                    }
                        .into_any()
                }
            }}
            <div>
                <div class="mh-tube-card-meta">
                    <strong>{comment.author.clone()}</strong>
                    {comment
                        .is_channel_owner
                        .then(|| view! { " " <span class="af-v2-chip af-v2-chip--xs">"Creator"</span> })}
                    {(!meta.is_empty()).then(|| format!(" · {meta}"))}
                </div>
                <p>{comment.text.clone()}</p>
                {(!footer.is_empty()).then(|| view! { <div class="mh-tube-card-meta">{footer}</div> })}
                {has_replies
                    .then(|| {
                        view! {
                            <button
                                type="button"
                                class="af-v2-btn af-v2-btn--xs"
                                aria-expanded=move || replies_open.get().to_string()
                                on:click=move |_| {
                                    let next = !replies_open.get_untracked();
                                    replies_open.set(next);
                                    if next && !replies.loaded.get_untracked() {
                                        fetch_replies(false);
                                    }
                                }
                            >
                                {move || {
                                    if replies_open.get() {
                                        "Hide replies".to_string()
                                    } else if reply_count == 1 {
                                        "Show 1 reply".to_string()
                                    } else {
                                        format!("Show {} replies", fmt_count(reply_count))
                                    }
                                }}
                            </button>
                        }
                    })}
                <Show when=move || replies_open.get()>
                    <div class="mh-tube-comments">
                        {move || {
                            replies
                                .items
                                .get()
                                .into_iter()
                                .map(reply_view)
                                .collect_view()
                        }}
                        {move || {
                            (replies.loading.get())
                                .then(|| view! { <p class="af-v2-hint" role="status">"Loading replies…"</p> })
                        }}
                        {
                            let more = fetch_more.clone();
                            move || {
                                let more = more.clone();
                                (replies.cursor.with(Option::is_some) && !replies.loading.get())
                                    .then(move || {
                                        view! {
                                            <button
                                                type="button"
                                                class="af-v2-btn af-v2-btn--xs"
                                                on:click=move |_| more(true)
                                            >
                                                "More replies"
                                            </button>
                                        }
                                    })
                            }
                        }
                    </div>
                </Show>
            </div>
        </article>
    }
}

fn reply_view(reply: TubeComment) -> impl IntoView {
    let meta = meta_line([
        Some(reply.published_text.clone()),
        reply.like_count_text.clone().map(|l| format!("{l} likes")),
    ]);
    view! {
        <article>
            {match reply.author_avatar_url.clone().filter(|u| !u.trim().is_empty()) {
                Some(url) => view! { <img src=url alt="" loading="lazy" decoding="async" /> }.into_any(),
                None => {
                    view! {
                        <span class="af-v2-avatar af-v2-avatar--sm" aria-hidden="true">
                            {initials(&reply.author)}
                        </span>
                    }
                        .into_any()
                }
            }}
            <div>
                <div class="mh-tube-card-meta">
                    <strong>{reply.author.clone()}</strong>
                    {(!meta.is_empty()).then(|| format!(" · {meta}"))}
                </div>
                <p>{reply.text}</p>
            </div>
        </article>
    }
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

const SEARCH_FILTERS: [(&str, &str); 4] = [
    ("", "All"),
    ("videos", "Videos"),
    ("channels", "Channels"),
    ("playlists", "Playlists"),
];

#[component]
pub(crate) fn SearchView(view: Memo<TubeView>) -> impl IntoView {
    let app = crate::app();
    let query = Memo::new(move |_| {
        view.with(|v| match v {
            TubeView::Search { query, .. } => query.trim().to_string(),
            _ => String::new(),
        })
    });
    let filter = Memo::new(move |_| {
        view.with(|v| match v {
            TubeView::Search { filter, .. } => filter.clone(),
            _ => String::new(),
        })
    });
    let pager = Paged::<TubeSearchItem>::new(search_item_key);
    let filtered_out = RwSignal::new(0usize);

    let fetch = move |append: bool| {
        let q = query.get_untracked();
        if q.is_empty() {
            pager.clear();
            return;
        }
        let (seq, cursor) = if append {
            match pager.begin_more() {
                Some((seq, cursor)) => (seq, Some(cursor)),
                None => return,
            }
        } else {
            (pager.begin(), None)
        };
        let path = query_path(
            &format!("{API}/search"),
            &[
                ("q", Some(q.as_str())),
                ("filter", Some(filter.get_untracked().as_str())),
                ("cursor", cursor.as_deref()),
            ],
        );
        spawn_local(async move {
            let result = api_get::<TubeSearchResponse>(&path).await;
            if !pager.is_current(seq) {
                return;
            }
            let result = result.map(|resp| {
                if append {
                    let _ = filtered_out.try_update(|n| *n += resp.filtered_out);
                } else {
                    let _ = filtered_out.try_set(resp.filtered_out);
                }
                (resp.items, resp.next_cursor)
            });
            pager.finish(seq, append, result);
        });
    };

    Effect::new(move |_| {
        query.track();
        filter.track();
        untrack(|| {
            pager.clear();
            fetch(false);
        });
    });

    view! {
        <header class="af-v2-page-head">
            <div class="af-v2-page-head-copy">
                <h1 class="af-v2-page-title">
                    {move || {
                        let q = query.get();
                        if q.is_empty() { "Search".to_string() } else { format!("Results for “{q}”") }
                    }}
                </h1>
            </div>
        </header>
        <Show
            when=move || !query.with(String::is_empty)
            fallback=|| {
                view! {
                    <EmptyState
                        icon=IconName::Search
                        title="Search YouTube"
                        hint="Find videos, channels and playlists, or paste a YouTube link."
                    />
                }
            }
        >
            <div class="af-v2-seg" role="group" aria-label="Result type">
                {SEARCH_FILTERS
                    .iter()
                    .map(|&(value, label)| {
                        view! {
                            <button
                                type="button"
                                class="af-v2-seg-btn"
                                class:af-v2-seg-btn--active=move || filter.with(|f| f == value)
                                aria-pressed=move || filter.with(|f| f == value).to_string()
                                on:click=move |_| {
                                    app.navigate(&tube_search_href(&query.get_untracked(), value))
                                }
                            >
                                {label}
                            </button>
                        }
                    })
                    .collect_view()}
            </div>
            {move || {
                let hidden = filtered_out.get();
                (hidden > 0)
                    .then(|| {
                        let settings = TubeView::Settings.to_href();
                        view! {
                            <p class="af-v2-hint">
                                {format!(
                                    "{hidden} {} hidden by your filters. ",
                                    if hidden == 1 { "result" } else { "results" },
                                )}
                                <a href=settings.clone() on:click=go(app, settings)>
                                    "Change filters"
                                </a>
                            </p>
                        }
                    })
            }}
            {move || (pager.loading.get() && pager.is_empty_now()).then(|| grid_skeleton(6))}
            {move || {
                (pager.loaded.get() && pager.is_empty_now() && pager.error.with(Option::is_none))
                    .then(|| {
                        view! {
                            <EmptyState
                                icon=IconName::Search
                                title="No results"
                                hint="Try different words or another result type."
                            />
                        }
                    })
            }}
            <div class="mh-tube-list">
                <For each=move || pager.items.get() key=search_item_key let:item>
                    {search_item_view(item, false)}
                </For>
            </div>
            {pager_footer(pager, move || fetch(true), move || fetch(false))}
        </Show>
    }
}

// ---------------------------------------------------------------------------
// Channel
// ---------------------------------------------------------------------------

#[component]
pub(crate) fn ChannelView(view: Memo<TubeView>) -> impl IntoView {
    let app = crate::app();
    let tube = tube();
    let target = Memo::new(move |_| {
        view.with(|v| match v {
            TubeView::Channel { id_or_handle, .. } => id_or_handle.clone(),
            _ => String::new(),
        })
    });
    let tab = Memo::new(move |_| {
        view.with(|v| match v {
            TubeView::Channel { tab, .. } if !tab.is_empty() => tab.clone(),
            _ => DEFAULT_CHANNEL_TAB.to_string(),
        })
    });
    let detail = RwSignal::new(None::<TubeChannelDetail>);
    let pager = Paged::<TubeSearchItem>::new(search_item_key);
    let last_target = StoredValue::new(String::new());
    let layout = Memo::new(move |_| tube.prefs.with(|e| e.prefs.layout));

    let fetch = move |append: bool| {
        let id = target.get_untracked();
        if id.is_empty() {
            return;
        }
        let (seq, cursor) = if append {
            match pager.begin_more() {
                Some((seq, cursor)) => (seq, Some(cursor)),
                None => return,
            }
        } else {
            (pager.begin(), None)
        };
        let path = query_path(
            &format!("{API}/channel/{}", encode_uri_component(&id)),
            &[
                ("tab", Some(tab.get_untracked().as_str())),
                ("cursor", cursor.as_deref()),
            ],
        );
        spawn_local(async move {
            let result = api_get::<TubeChannelDetail>(&path).await;
            if !pager.is_current(seq) {
                return;
            }
            let result = result.map(|mut d| {
                let items: Vec<TubeSearchItem> = std::mem::take(&mut d.videos)
                    .into_iter()
                    .map(TubeSearchItem::Video)
                    .chain(
                        std::mem::take(&mut d.playlists)
                            .into_iter()
                            .map(TubeSearchItem::Playlist),
                    )
                    .collect();
                let next = d.next_cursor.take();
                if !append {
                    let _ = detail.try_set(Some(d));
                }
                (items, next)
            });
            pager.finish(seq, append, result);
        });
    };

    Effect::new(move |_| {
        let id = target.get();
        tab.track();
        untrack(|| {
            if last_target.get_value() != id {
                last_target.set_value(id);
                detail.set(None);
            }
            pager.clear();
            fetch(false);
        });
    });

    let header = Memo::new(move |_| {
        detail.with(|d| {
            d.as_ref().map(|d| {
                (
                    d.channel.clone(),
                    d.banner_url.clone(),
                    d.description.clone(),
                )
            })
        })
    });
    let about = Memo::new(move |_| {
        detail.with(|d| {
            d.as_ref()
                .map(|d| d.description.clone())
                .unwrap_or_default()
        })
    });

    view! {
        {move || header.get().map(|(channel, banner, desc)| channel_header(tube, channel, banner, desc))}
        {move || {
            (header.with(Option::is_none) && pager.loading.get())
                .then(|| {
                    view! {
                        <div class="mh-tube-channel-head" aria-busy="true">
                            <span class="mh-tube-card-title af-v2-skeleton">"\u{a0}"</span>
                        </div>
                    }
                })
        }}
        <nav class="mh-tube-subnav" aria-label="Channel sections">
            {CHANNEL_TABS
                .iter()
                .map(|&t| {
                    let href = move || {
                        TubeView::Channel {
                            id_or_handle: target.get(),
                            tab: t.to_string(),
                        }
                            .to_href()
                    };
                    view! {
                        <a
                            href=href
                            aria-current=move || (tab.get() == t).then_some("page")
                            on:click=move |ev: web_sys::MouseEvent| {
                                if is_plain_click(&ev) {
                                    ev.prevent_default();
                                    app.navigate(&href());
                                }
                            }
                        >
                            {channel_tab_label(t)}
                        </a>
                    }
                })
                .collect_view()}
        </nav>
        {move || {
            if tab.get() == "about" {
                let text = about.get();
                view! {
                    <section class="af-v2-panel af-v2-panel--pad" aria-label="About">
                        <p class="mh-tube-card-meta" style:white-space="pre-line">
                            {if text.trim().is_empty() {
                                "This channel hasn't added a description.".to_string()
                            } else {
                                text
                            }}
                        </p>
                    </section>
                }
                    .into_any()
            } else {
                view! {
                    {move || (pager.loading.get() && pager.is_empty_now()).then(|| grid_skeleton(8))}
                    {move || {
                        (pager.loaded.get() && pager.is_empty_now()
                            && pager.error.with(Option::is_none))
                            .then(|| {
                                view! {
                                    <EmptyState
                                        icon=IconName::TvMinimalPlay
                                        title="Nothing here yet"
                                        hint="This channel hasn't posted anything in this section."
                                    />
                                }
                            })
                    }}
                    <div class=move || layout_class(layout.get())>
                        <For each=move || pager.items.get() key=search_item_key let:item>
                            {search_item_view(item, true)}
                        </For>
                    </div>
                    {pager_footer(pager, move || fetch(true), move || fetch(false))}
                }
                    .into_any()
            }
        }}
    }
}

fn channel_header(
    tube: TubeUiContext,
    channel: TubeChannelSummary,
    banner: Option<String>,
    description: String,
) -> impl IntoView {
    let meta = meta_line([
        channel.handle.clone(),
        channel.subscriber_count_text.clone(),
    ]);
    let bio = description
        .lines()
        .find(|l| !l.trim().is_empty())
        .map(|l| l.trim().to_string())
        .or_else(|| channel.description_snippet.clone())
        .filter(|s| !s.trim().is_empty());
    let cref = ChannelRef::from(&channel);
    let channel_id = channel.channel_id.clone();
    let block_id = channel.channel_id.clone();
    let blocked = Memo::new(move |_| {
        tube.prefs.with(|e| {
            e.prefs
                .filters
                .blocked_channels
                .iter()
                .any(|c| c == &channel_id)
        })
    });
    let toggle_block = move |_| {
        let id = block_id.clone();
        tube.update_prefs(|p| {
            let list = &mut p.filters.blocked_channels;
            if let Some(pos) = list.iter().position(|c| c == &id) {
                list.remove(pos);
            } else if list.len() < TUBE_MAX_BLOCKED_CHANNELS {
                list.push(id);
            }
        });
    };
    view! {
        {banner
            .filter(|u| !u.trim().is_empty())
            .map(|url| {
                view! {
                    <div class="mh-tube-channel-banner">
                        <img src=url alt="" loading="lazy" decoding="async" />
                    </div>
                }
            })}
        <header class="mh-tube-channel-head">
            {channel
                .avatar_url
                .clone()
                .filter(|u| !u.trim().is_empty())
                .map(|url| view! { <img src=url alt="" loading="lazy" decoding="async" /> })}
            <div class="af-v2-page-head-copy">
                <h1>{channel.name.clone()}{channel.verified.then(verified_badge)}</h1>
                {(!meta.is_empty()).then(|| view! { <p class="af-v2-hint">{meta}</p> })}
                {bio.map(|text| view! { <p class="af-v2-hint mh-tube-channel-bio">{text}</p> })}
            </div>
            <div class="mh-tube-actions">
                <SubscribeButton channel=cref subscribed=channel.subscribed regular=true />
                <button
                    type="button"
                    class="af-v2-btn"
                    aria-pressed=move || blocked.get().to_string()
                    title="Hide this channel's videos from your feed and search"
                    on:click=toggle_block
                >
                    <Icon name=IconName::Ban />
                    {move || if blocked.get() { "Unhide channel" } else { "Hide channel" }}
                </button>
            </div>
        </header>
    }
}

// ---------------------------------------------------------------------------
// Playlists
// ---------------------------------------------------------------------------

#[component]
pub(crate) fn PlaylistView(view: Memo<TubeView>) -> impl IntoView {
    let id = Memo::new(move |_| {
        view.with(|v| match v {
            TubeView::Playlist { playlist_id } => playlist_id.clone(),
            _ => String::new(),
        })
    });
    let local = Memo::new(move |_| is_local_playlist_id(&id.get()));
    move || {
        if local.get() {
            view! { <LocalPlaylistView id=id /> }.into_any()
        } else {
            view! { <RemotePlaylistView id=id /> }.into_any()
        }
    }
}

fn playlist_kind_label(kind: TubePlaylistKind) -> &'static str {
    match kind {
        TubePlaylistKind::WatchLater => "Watch later",
        TubePlaylistKind::Liked => "Liked videos",
        _ => "Playlist",
    }
}

fn playlist_display_title(playlist: &TubePlaylistSummary) -> String {
    if playlist.title.trim().is_empty() {
        playlist_kind_label(playlist.kind).to_string()
    } else {
        playlist.title.clone()
    }
}

#[component]
fn LocalPlaylistView(id: Memo<String>) -> impl IntoView {
    let app = crate::app();
    let tube = tube();
    let detail = RwSignal::new(None::<TubePlaylistDetail>);
    let loading = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let seq = StoredValue::new(0u64);
    let renaming = RwSignal::new(false);
    let deleting = RwSignal::new(false);
    let delete_busy = RwSignal::new(false);

    let load = move || {
        let pid = id.get_untracked();
        if pid.is_empty() {
            return;
        }
        let current = seq.get_value().wrapping_add(1);
        seq.set_value(current);
        loading.set(true);
        error.set(None);
        spawn_local(async move {
            let result = api_get::<TubePlaylistDetail>(&format!(
                "{API}/playlists/{}",
                encode_uri_component(&pid)
            ))
            .await;
            if seq.try_get_value() != Some(current) {
                return;
            }
            let _ = loading.try_set(false);
            match result {
                Ok(d) => {
                    let _ = detail.try_set(Some(d));
                }
                Err(err) => {
                    let _ = error.try_set(Some(err.message));
                }
            }
        });
    };

    Effect::new(move |_| {
        id.track();
        untrack(|| {
            detail.set(None);
            load();
        });
    });

    let on_move = Callback::new(move |(video_id, new_index): (String, usize)| {
        let Some(list_id) = detail.with_untracked(|d| d.as_ref().map(|d| d.playlist.id.clone()))
        else {
            return;
        };
        detail.update(|d| {
            if let Some(d) = d {
                if let Some(from) = d.items.iter().position(|i| i.video_id == video_id) {
                    let item = d.items.remove(from);
                    let to = new_index.min(d.items.len());
                    d.items.insert(to, item);
                }
            }
        });
        spawn_local(async move {
            let req = TubePlaylistItemReorderRequest {
                video_id,
                new_index,
            };
            let result = api_post::<_, TubePlaylistDetail>(
                &format!("{API}/playlists/{}/reorder", encode_uri_component(&list_id)),
                &req,
            )
            .await;
            match result {
                Ok(fresh) => {
                    let _ = detail.try_set(Some(fresh));
                }
                Err(err) => {
                    tube.toast("bad", format!("Couldn't reorder: {}", err.message));
                    load();
                }
            }
        });
    });

    let on_remove = Callback::new(move |video_id: String| {
        let Some(list_id) = detail.with_untracked(|d| d.as_ref().map(|d| d.playlist.id.clone()))
        else {
            return;
        };
        detail.update(|d| {
            if let Some(d) = d {
                d.items.retain(|i| i.video_id != video_id);
                d.playlist.item_count = d.items.len() as i64;
            }
        });
        spawn_local(async move {
            let result = api_delete::<serde_json::Value>(&format!(
                "{API}/playlists/{}/items/{}",
                encode_uri_component(&list_id),
                encode_uri_component(&video_id)
            ))
            .await;
            if let Err(err) = result {
                tube.toast("bad", format!("Couldn't remove the video: {}", err.message));
                load();
            }
        });
    });

    let play_all = move |_| {
        let Some((pid, items)) = detail.with_untracked(|d| {
            d.as_ref().map(|d| {
                (
                    d.playlist.id.clone(),
                    d.items.iter().map(TubeQueueItem::from).collect::<Vec<_>>(),
                )
            })
        }) else {
            return;
        };
        tube.play_all(items, 0, Some(pid));
    };

    let confirm_delete = Callback::new(move |_| {
        let Some(pid) = detail.with_untracked(|d| d.as_ref().map(|d| d.playlist.id.clone())) else {
            return;
        };
        if delete_busy.get_untracked() {
            return;
        }
        delete_busy.set(true);
        spawn_local(async move {
            let result = api_delete::<serde_json::Value>(&format!(
                "{API}/playlists/{}",
                encode_uri_component(&pid)
            ))
            .await;
            let _ = delete_busy.try_set(false);
            match result {
                Ok(_) => {
                    let _ = deleting.try_set(false);
                    tube.toast("ok", "Playlist deleted");
                    app.navigate(&TubeView::Playlists.to_href());
                }
                Err(err) => tube.toast("bad", format!("Couldn't delete: {}", err.message)),
            }
        });
    });

    let summary = Memo::new(move |_| detail.with(|d| d.as_ref().map(|d| d.playlist.clone())));

    view! {
        {move || {
            summary
                .get()
                .map(|playlist| {
                    let editable = playlist.kind == TubePlaylistKind::User;
                    let count = playlist.item_count.max(0) as u64;
                    view! {
                        <header class="af-v2-page-head">
                            <div class="af-v2-page-head-copy">
                                <h1 class="af-v2-page-title">{playlist_display_title(&playlist)}</h1>
                                <p class="af-v2-lede">
                                    {meta_line([
                                        Some(playlist_kind_label(playlist.kind).to_string()),
                                        Some(video_count_text(count)),
                                    ])}
                                </p>
                                {(!playlist.description.trim().is_empty())
                                    .then(|| view! { <p class="af-v2-hint">{playlist.description.clone()}</p> })}
                            </div>
                            <div class="af-v2-toolbar">
                                <button
                                    type="button"
                                    class="af-v2-btn-primary"
                                    disabled=count == 0
                                    on:click=play_all
                                >
                                    <Icon name=IconName::Play />
                                    "Play all"
                                </button>
                                {editable
                                    .then(|| {
                                        view! {
                                            <button
                                                type="button"
                                                class="af-v2-btn"
                                                on:click=move |_| renaming.set(true)
                                            >
                                                <Icon name=IconName::Pencil />
                                                "Rename"
                                            </button>
                                            <button
                                                type="button"
                                                class="af-v2-btn"
                                                data-tone="bad"
                                                on:click=move |_| deleting.set(true)
                                            >
                                                <Icon name=IconName::Trash2 />
                                                "Delete"
                                            </button>
                                        }
                                    })}
                            </div>
                        </header>
                    }
                })
        }}
        {move || error.get().map(|message| {
            view! {
                <Callout tone="bad" title="Couldn't load this playlist" body=message>
                    <button type="button" class="af-v2-btn af-v2-btn--sm" on:click=move |_| load()>
                        <Icon name=IconName::RefreshCw />
                        "Try again"
                    </button>
                </Callout>
            }
        })}
        {move || (loading.get() && detail.with(Option::is_none)).then(|| grid_skeleton(4))}
        {move || {
            detail
                .with(|d| d.as_ref().is_some_and(|d| d.items.is_empty()))
                .then(|| {
                    view! {
                        <EmptyState
                            icon=IconName::ListVideo
                            title="This playlist is empty"
                            hint="Use Save on any video to add it here."
                        />
                    }
                })
        }}
        <ol class="mh-tube-list">
            {move || {
                detail
                    .get()
                    .map(|d| {
                        let len = d.items.len();
                        let list_id = d.playlist.id.clone();
                        d.items
                            .into_iter()
                            .enumerate()
                            .map(|(index, item)| {
                                playlist_row(app, list_id.clone(), item, index, len, on_move, on_remove)
                                    .into_any()
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            }}
        </ol>
        <Show when=move || renaming.get()>
            {move || {
                summary
                    .get_untracked()
                    .map(|playlist| {
                        view! {
                            <RenamePlaylistDialog
                                playlist=playlist
                                on_close=Callback::new(move |_| renaming.set(false))
                                on_saved=Callback::new(move |saved: TubePlaylistSummary| {
                                    renaming.set(false);
                                    detail
                                        .update(|d| {
                                            if let Some(d) = d {
                                                d.playlist = saved.clone();
                                            }
                                        });
                                })
                            />
                        }
                    })
            }}
        </Show>
        <Show when=move || deleting.get()>
            <ConfirmDialog
                title="Delete this playlist?"
                title_id="mh-tube-delete-playlist-title"
                body="The playlist and its order are removed. The videos stay on YouTube."
                confirm_label="Delete playlist"
                busy=delete_busy
                on_confirm=confirm_delete
                on_close=Callback::new(move |_| deleting.set(false))
            />
        </Show>
    }
}

fn playlist_row(
    app: AppContext,
    list_id: String,
    item: TubePlaylistItem,
    index: usize,
    len: usize,
    on_move: Callback<(String, usize)>,
    on_remove: Callback<String>,
) -> impl IntoView {
    let href = tube_watch_href(&item.video_id, None, Some(&list_id));
    let channel_href = tube_channel_href(&item.channel_id);
    let up_id = item.video_id.clone();
    let down_id = item.video_id.clone();
    let remove_id = item.video_id.clone();
    view! {
        <li>
            <article class="mh-tube-card">
                <a
                    class="mh-tube-thumb"
                    href=href.clone()
                    tabindex="-1"
                    aria-hidden="true"
                    on:click=go(app, href.clone())
                >
                    <img
                        class="mh-tube-thumb-img"
                        src=item.thumbnail_url.clone()
                        alt=""
                        loading="lazy"
                        decoding="async"
                    />
                    {item
                        .duration_secs
                        .filter(|d| *d > 0)
                        .map(|d| view! { <span class="mh-tube-duration">{fmt_clock(d as f64)}</span> })}
                </a>
                <div class="mh-tube-card-body">
                    <a class="mh-tube-card-title" href=href.clone() on:click=go(app, href)>
                        {format!("{}. {}", index + 1, item.title)}
                    </a>
                    <div class="mh-tube-card-meta">
                        <a href=channel_href.clone() on:click=go(app, channel_href)>
                            {item.channel_name.clone()}
                        </a>
                    </div>
                    <div class="mh-tube-actions">
                        <button
                            type="button"
                            class="af-v2-icon-btn"
                            aria-label="Move up"
                            title="Move up"
                            disabled={index == 0}
                            on:click=move |_| on_move.run((up_id.clone(), index.saturating_sub(1)))
                        >
                            <Icon name=IconName::ArrowUp />
                        </button>
                        <button
                            type="button"
                            class="af-v2-icon-btn"
                            aria-label="Move down"
                            title="Move down"
                            disabled={index + 1 >= len}
                            on:click=move |_| on_move.run((down_id.clone(), index + 1))
                        >
                            <Icon name=IconName::ArrowDown />
                        </button>
                        <button
                            type="button"
                            class="af-v2-icon-btn"
                            aria-label="Remove from playlist"
                            title="Remove from playlist"
                            on:click=move |_| on_remove.run(remove_id.clone())
                        >
                            <Icon name=IconName::Trash2 />
                        </button>
                    </div>
                </div>
            </article>
        </li>
    }
}

#[component]
fn RenamePlaylistDialog(
    playlist: TubePlaylistSummary,
    on_close: Callback<()>,
    on_saved: Callback<TubePlaylistSummary>,
) -> impl IntoView {
    let tube = tube();
    let title = RwSignal::new(playlist.title.clone());
    let description = RwSignal::new(playlist.description.clone());
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let pid = playlist.id.clone();
    let submit = move |ev: web_sys::SubmitEvent| {
        ev.prevent_default();
        let name = title.get_untracked().trim().to_string();
        if name.is_empty() {
            error.set(Some("Give the playlist a name.".to_string()));
            return;
        }
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        let req = TubeUpdatePlaylistRequest {
            title: Some(name),
            description: Some(description.get_untracked().trim().to_string()),
        };
        let path = format!("{API}/playlists/{}", encode_uri_component(&pid));
        spawn_local(async move {
            let result = api_patch::<_, TubePlaylistSummary>(&path, &req).await;
            let _ = busy.try_set(false);
            match result {
                Ok(saved) => {
                    tube.toast("ok", "Playlist updated");
                    on_saved.run(saved);
                }
                Err(err) => {
                    let _ = error.try_set(Some(err.message));
                }
            }
        });
    };
    view! {
        <TubeDialog title="Edit playlist" title_id="mh-tube-rename-playlist-title" on_close=on_close>
            <form class="mh-drawer-form" on:submit=submit>
                <div class="mh-dialog-body">
                    <label class="af-v2-field">
                        <span class="af-v2-label">"Name"</span>
                        <input
                            class="af-v2-input"
                            type="text"
                            maxlength=TUBE_MAX_PLAYLIST_TITLE_CHARS.to_string()
                            prop:value=move || title.get()
                            on:input=move |ev| {
                                title.set(event_target_value(&ev));
                                error.set(None);
                            }
                        />
                    </label>
                    <label class="af-v2-field">
                        <span class="af-v2-label">"Description"</span>
                        <textarea
                            class="af-v2-textarea"
                            rows="3"
                            maxlength=TUBE_MAX_PLAYLIST_DESC_CHARS.to_string()
                            prop:value=move || description.get()
                            on:input=move |ev| description.set(event_target_value(&ev))
                        ></textarea>
                    </label>
                    {move || error.get().map(|e| view! { <p class="af-v2-hint" role="alert">{e}</p> })}
                </div>
                <div class="mh-dialog-foot">
                    <button type="button" class="af-v2-btn af-v2-btn--sm" on:click=move |_| on_close.run(())>
                        "Cancel"
                    </button>
                    <button
                        type="submit"
                        class="af-v2-btn af-v2-btn--sm af-v2-btn-primary"
                        disabled=move || busy.get()
                    >
                        "Save"
                    </button>
                </div>
            </form>
        </TubeDialog>
    }
}

#[component]
fn RemotePlaylistView(id: Memo<String>) -> impl IntoView {
    let tube = tube();
    let header = RwSignal::new(None::<TubeRemotePlaylistSummary>);
    let pager = Paged::<TubeVideoSummary>::new(|v| v.video_id.clone());
    let saved = RwSignal::new(false);
    let save_busy = RwSignal::new(false);

    let fetch = move |append: bool| {
        let pid = id.get_untracked();
        if pid.is_empty() {
            return;
        }
        let (seq, cursor) = if append {
            match pager.begin_more() {
                Some((seq, cursor)) => (seq, Some(cursor)),
                None => return,
            }
        } else {
            (pager.begin(), None)
        };
        let path = query_path(
            &format!("{API}/playlist/{}", encode_uri_component(&pid)),
            &[("cursor", cursor.as_deref())],
        );
        spawn_local(async move {
            let result = api_get::<TubeRemotePlaylistDetail>(&path).await;
            if !pager.is_current(seq) {
                return;
            }
            let result = result.map(|d| {
                if !append {
                    let _ = saved.try_set(d.playlist.saved);
                    let _ = header.try_set(Some(d.playlist.clone()));
                }
                (d.items, d.next_cursor)
            });
            pager.finish(seq, append, result);
        });
    };

    Effect::new(move |_| {
        id.track();
        untrack(|| {
            header.set(None);
            pager.clear();
            fetch(false);
        });
    });

    let toggle_saved = move |_| {
        let Some(summary) = header.get_untracked() else {
            return;
        };
        if save_busy.get_untracked() {
            return;
        }
        save_busy.set(true);
        let was = saved.get_untracked();
        spawn_local(async move {
            let result = if was {
                api_delete::<serde_json::Value>(&format!(
                    "{API}/remote-playlists/{}",
                    encode_uri_component(&summary.playlist_id)
                ))
                .await
                .map(|_| false)
            } else {
                api_post::<_, serde_json::Value>(&format!("{API}/remote-playlists"), &summary)
                    .await
                    .map(|_| true)
            };
            let _ = save_busy.try_set(false);
            match result {
                Ok(now) => {
                    let _ = saved.try_set(now);
                    tube.toast(
                        "ok",
                        if now {
                            "Saved to your library"
                        } else {
                            "Removed from your library"
                        },
                    );
                }
                Err(err) => tube.toast(
                    "bad",
                    format!("Couldn't update your library: {}", err.message),
                ),
            }
        });
    };

    let play_all = move |_| {
        let items: Vec<TubeQueueItem> = pager
            .items
            .with_untracked(|list| list.iter().map(|v| tube.queue_item(v)).collect());
        tube.play_all(items, 0, Some(id.get_untracked()));
    };

    view! {
        <header class="af-v2-page-head">
            <div class="af-v2-page-head-copy">
                <h1 class="af-v2-page-title">
                    {move || {
                        header
                            .with(|h| h.as_ref().map(|h| h.title.clone()))
                            .unwrap_or_else(|| "Playlist".to_string())
                    }}
                </h1>
                <p class="af-v2-lede">
                    {move || {
                        header
                            .with(|h| {
                                h.as_ref()
                                    .map(|h| {
                                        meta_line([
                                            h.channel_name.clone(),
                                            h.video_count.map(video_count_text),
                                        ])
                                    })
                            })
                            .unwrap_or_default()
                    }}
                </p>
            </div>
            <div class="af-v2-toolbar">
                <button
                    type="button"
                    class="af-v2-btn-primary"
                    disabled=move || pager.is_empty_now()
                    on:click=play_all
                >
                    <Icon name=IconName::Play />
                    "Play all"
                </button>
                <button
                    type="button"
                    class="af-v2-btn"
                    aria-pressed=move || saved.get().to_string()
                    disabled=move || save_busy.get() || header.with(Option::is_none)
                    on:click=toggle_saved
                >
                    <Icon name=IconName::Bookmark />
                    {move || if saved.get() { "Saved" } else { "Save to library" }}
                </button>
            </div>
        </header>
        {move || (pager.loading.get() && pager.is_empty_now()).then(|| grid_skeleton(6))}
        {move || {
            (pager.loaded.get() && pager.is_empty_now() && pager.error.with(Option::is_none))
                .then(|| {
                    view! {
                        <EmptyState
                            icon=IconName::ListVideo
                            title="This playlist is empty"
                            hint="It may be private or all of its videos were removed."
                        />
                    }
                })
        }}
        <div class="mh-tube-list">
            <For each=move || pager.items.get() key=|v| v.video_id.clone() let:video>
                <VideoCard video=video playlist_id=id.get_untracked() unfiltered=true />
            </For>
        </div>
        {pager_footer(pager, move || fetch(true), move || fetch(false))}
    }
}

// ---------------------------------------------------------------------------
// History
// ---------------------------------------------------------------------------

#[component]
pub(crate) fn HistoryView() -> impl IntoView {
    let app = crate::app();
    let tube = tube();
    let pager = Paged::<TubeWatchHistoryItem>::new(|i| i.video_id.clone());
    let search = RwSignal::new(String::new());
    let query = RwSignal::new(String::new());
    let timer = StoredValue::new_local(None::<Timeout>);
    let paused = RwSignal::new(tube.prefs.with_untracked(|e| e.prefs.history_paused));
    let pause_busy = RwSignal::new(false);
    let clearing = RwSignal::new(false);
    let clear_busy = RwSignal::new(false);

    Effect::new(move |_| {
        let p = tube.prefs.with(|e| e.prefs.history_paused);
        untrack(|| set_if_changed(paused, p));
    });
    on_cleanup(move || {
        let _ = timer.try_set_value(None);
    });

    let fetch = move |append: bool| {
        let (seq, cursor) = if append {
            match pager.begin_more() {
                Some((seq, cursor)) => (seq, Some(cursor)),
                None => return,
            }
        } else {
            (pager.begin(), None)
        };
        let q = query.get_untracked();
        let path = query_path(
            &format!("{API}/history"),
            &[("q", Some(q.trim())), ("cursor", cursor.as_deref())],
        );
        spawn_local(async move {
            let result = api_get::<TubeHistoryResponse>(&path).await;
            if !pager.is_current(seq) {
                return;
            }
            let result = result.map(|resp| {
                let _ = paused.try_set(resp.paused);
                (resp.items, resp.next_cursor)
            });
            pager.finish(seq, append, result);
        });
    };

    Effect::new(move |_| {
        query.track();
        untrack(|| fetch(false));
    });

    let toggle_pause = move |_| {
        if pause_busy.get_untracked() {
            return;
        }
        let next = !paused.get_untracked();
        pause_busy.set(true);
        spawn_local(async move {
            let result = api_post::<_, TubePrefsEnvelope>(
                &format!("{API}/history/pause"),
                &serde_json::json!({ "paused": next }),
            )
            .await;
            let _ = pause_busy.try_set(false);
            match result {
                Ok(env) => {
                    let _ = paused.try_set(env.prefs.history_paused);
                    let _ = tube.prefs.try_update(|current| {
                        if env.revision >= current.revision {
                            *current = env;
                        }
                    });
                    tube.toast(
                        "ok",
                        if next {
                            "Watch history paused"
                        } else {
                            "Watch history resumed"
                        },
                    );
                }
                Err(err) => tube.toast("bad", format!("Couldn't update history: {}", err.message)),
            }
        });
    };

    let remove = Callback::new(move |video_id: String| {
        pager.remove_where(|i| i.video_id == video_id);
        let _ = tube.progress_marks.try_update(|m| m.remove(&video_id));
        spawn_local(async move {
            let result = api_delete::<serde_json::Value>(&format!(
                "{API}/history/{}",
                encode_uri_component(&video_id)
            ))
            .await;
            if let Err(err) = result {
                tube.toast("bad", format!("Couldn't remove it: {}", err.message));
                fetch(false);
            }
        });
    });

    let confirm_clear = Callback::new(move |_| {
        if clear_busy.get_untracked() {
            return;
        }
        clear_busy.set(true);
        spawn_local(async move {
            let result = api_delete::<serde_json::Value>(&format!("{API}/history")).await;
            let _ = clear_busy.try_set(false);
            match result {
                Ok(_) => {
                    let _ = clearing.try_set(false);
                    pager.clear();
                    let _ = pager.loaded.try_set(true);
                    let _ = tube.progress_marks.try_update(|m| m.clear());
                    tube.toast("ok", "Watch history cleared");
                }
                Err(err) => tube.toast("bad", format!("Couldn't clear history: {}", err.message)),
            }
        });
    });

    view! {
        <header class="af-v2-page-head">
            <div class="af-v2-page-head-copy">
                <h1 class="af-v2-page-title">"History"</h1>
                <p class="af-v2-lede">"Videos you've watched on any of your devices."</p>
            </div>
            <div class="af-v2-toolbar">
                <button
                    type="button"
                    class="af-v2-btn"
                    aria-pressed=move || paused.get().to_string()
                    disabled=move || pause_busy.get()
                    on:click=toggle_pause
                >
                    {move || {
                        if paused.get() {
                            view! { <Icon name=IconName::Play /> }
                        } else {
                            view! { <Icon name=IconName::Pause /> }
                        }
                    }}
                    {move || if paused.get() { "Resume history" } else { "Pause history" }}
                </button>
                <button
                    type="button"
                    class="af-v2-btn"
                    data-tone="bad"
                    disabled=move || pager.is_empty_now()
                    on:click=move |_| clearing.set(true)
                >
                    <Icon name=IconName::Trash2 />
                    "Clear all"
                </button>
            </div>
        </header>
        <Show when=move || paused.get()>
            <Callout
                tone="warn"
                title="Watch history is paused"
                body="New videos aren't added to your history or used to resume playback."
            />
        </Show>
        <div class="mh-tube-search-row mh-tube-history-search">
            <label class="af-sr-only" for="mh-tube-history-search">
                "Search your history"
            </label>
            <div class="af-v2-search mh-tube-search-field">
                <Icon name=IconName::Search class="af-icon--sm mh-tube-search-icon" />
                <input
                    id="mh-tube-history-search"
                    class="af-v2-input"
                    type="search"
                    placeholder="Search your history"
                    autocomplete="off"
                    maxlength="200"
                    prop:value=move || search.get()
                    on:input=move |ev| {
                        let value = event_target_value(&ev);
                        search.set(value.clone());
                        let handle = Timeout::new(HISTORY_SEARCH_DEBOUNCE_MS, move || {
                            let next = value.trim().to_string();
                            if query.try_get_untracked().is_some_and(|q| q != next) {
                                query.set(next);
                            }
                        });
                        timer.set_value(Some(handle));
                    }
                />
            </div>
        </div>
        {move || (pager.loading.get() && pager.is_empty_now()).then(|| grid_skeleton(4))}
        {move || {
            (pager.loaded.get() && pager.is_empty_now() && pager.error.with(Option::is_none))
                .then(|| {
                    if query.with(String::is_empty) {
                        view! {
                            <EmptyState
                                icon=IconName::Clock
                                title="No watch history yet"
                                hint="Videos you watch show up here, with where you left off."
                            />
                        }
                            .into_any()
                    } else {
                        view! {
                            <EmptyState
                                icon=IconName::Search
                                title="Nothing matches"
                                hint="Try a different title or channel name."
                            />
                        }
                            .into_any()
                    }
                })
        }}
        <ol class="mh-tube-list">
            <For each=move || pager.items.get() key=|i| i.video_id.clone() let:item>
                {history_row(app, tube, item, remove)}
            </For>
        </ol>
        {pager_footer(pager, move || fetch(true), move || fetch(false))}
        <Show when=move || clearing.get()>
            <ConfirmDialog
                title="Clear your watch history?"
                title_id="mh-tube-clear-history-title"
                body="This removes every video from your history on all of your devices. It can't be undone."
                confirm_label="Clear history"
                busy=clear_busy
                on_confirm=confirm_clear
                on_close=Callback::new(move |_| clearing.set(false))
            />
        </Show>
    }
}

fn history_row(
    app: AppContext,
    tube: TubeUiContext,
    item: TubeWatchHistoryItem,
    on_remove: Callback<String>,
) -> impl IntoView {
    let start =
        (!item.completed && item.position_secs >= 5.0).then(|| item.position_secs.floor() as u64);
    let href = tube_watch_href(&item.video_id, start, None);
    let channel_href = tube_channel_href(&item.channel_id);
    let fraction = if item.completed {
        1.0
    } else if item.duration_secs > 0.0 {
        (item.position_secs / item.duration_secs).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let completed = item.completed;
    let progress_text = if completed {
        "Finished".to_string()
    } else if item.duration_secs > 0.0 {
        format!(
            "{} of {}",
            fmt_clock(item.position_secs),
            fmt_clock(item.duration_secs)
        )
    } else {
        String::new()
    };
    let meta = meta_line([
        Some(progress_text),
        Some(fmt_relative_time(&item.watched_at)),
    ]);
    let queue_item = TubeQueueItem::from(&item);
    let remove_id = item.video_id.clone();
    view! {
        <li>
            <article class="mh-tube-card" class:mh-tube-card--watched=move || completed>
                <a
                    class="mh-tube-thumb"
                    href=href.clone()
                    tabindex="-1"
                    aria-hidden="true"
                    on:click=go(app, href.clone())
                >
                    <img
                        class="mh-tube-thumb-img"
                        src=item.thumbnail_url.clone()
                        alt=""
                        loading="lazy"
                        decoding="async"
                    />
                    {(item.duration_secs > 0.0)
                        .then(|| view! { <span class="mh-tube-duration">{fmt_clock(item.duration_secs)}</span> })}
                    {(fraction > 0.01)
                        .then(|| {
                            view! {
                                <span class="mh-tube-card-progress">
                                    <span
                                        class="mh-tube-card-progress-fill"
                                        style:width=format!("{:.1}%", fraction * 100.0)
                                    ></span>
                                </span>
                            }
                        })}
                </a>
                <div class="mh-tube-card-body">
                    <a class="mh-tube-card-title" href=href.clone() on:click=go(app, href)>
                        {item.title.clone()}
                    </a>
                    <div class="mh-tube-card-meta">
                        <a href=channel_href.clone() on:click=go(app, channel_href)>
                            {item.channel_name.clone()}
                        </a>
                    </div>
                    <div class="mh-tube-card-meta">{meta}</div>
                    <div class="mh-tube-actions">
                        <button
                            type="button"
                            class="af-v2-icon-btn"
                            aria-label="Add to queue"
                            title="Add to queue"
                            on:click=move |_| {
                                let _ = tube.enqueue(queue_item.clone());
                            }
                        >
                            <Icon name=IconName::ListVideo />
                        </button>
                        <button
                            type="button"
                            class="af-v2-icon-btn"
                            aria-label="Remove from history"
                            title="Remove from history"
                            on:click=move |_| on_remove.run(remove_id.clone())
                        >
                            <Icon name=IconName::Trash2 />
                        </button>
                    </div>
                </div>
            </article>
        </li>
    }
}

// ---------------------------------------------------------------------------
// Library (playlists, saved playlists, groups, subscriptions, archive)
// ---------------------------------------------------------------------------

fn playlist_kind_rank(kind: TubePlaylistKind) -> u8 {
    match kind {
        TubePlaylistKind::WatchLater => 0,
        TubePlaylistKind::Liked => 1,
        _ => 2,
    }
}

fn local_playlist_card(app: AppContext, playlist: TubePlaylistSummary) -> impl IntoView {
    let href = tube_playlist_href(&playlist.id);
    let icon = match playlist.kind {
        TubePlaylistKind::WatchLater => IconName::Clock,
        TubePlaylistKind::Liked => IconName::ThumbsUp,
        _ => IconName::ListVideo,
    };
    let count = playlist.item_count.max(0) as u64;
    let meta = meta_line([
        Some(playlist_kind_label(playlist.kind).to_string()),
        Some(video_count_text(count)),
    ]);
    let title = playlist_display_title(&playlist);
    view! {
        <article class="mh-tube-card" data-kind=playlist.kind.as_str()>
            <a
                class="mh-tube-thumb mh-tube-playlist-thumb"
                href=href.clone()
                tabindex="-1"
                aria-hidden="true"
                on:click=go(app, href.clone())
            >
                {match playlist
                    .cover_thumbnail_url
                    .clone()
                    .filter(|u| !u.trim().is_empty())
                {
                    Some(url) => view! {
                        <img class="mh-tube-thumb-img" src=url alt="" loading="lazy" decoding="async" />
                    }
                    .into_any(),
                    None => view! {
                        <span class="mh-tube-thumb-empty" aria-hidden="true">
                            <Icon name=icon />
                        </span>
                    }
                    .into_any(),
                }}
                {(count > 0).then(|| {
                    view! {
                        <span class="mh-tube-duration">
                            <Icon name=icon />
                            {format!(" {}", fmt_count(count))}
                        </span>
                    }
                })}
            </a>
            <div class="mh-tube-card-body">
                <a class="mh-tube-card-title" href=href.clone() on:click=go(app, href)>
                    {title}
                </a>
                <div class="mh-tube-card-meta">{meta}</div>
            </div>
        </article>
    }
}

fn archive_tone(status: TubeArchiveStatus) -> &'static str {
    match status {
        TubeArchiveStatus::Completed => "ok",
        TubeArchiveStatus::Failed => "bad",
        _ => "warn",
    }
}

fn archive_label(status: TubeArchiveStatus) -> &'static str {
    match status {
        TubeArchiveStatus::Running => "Saving",
        TubeArchiveStatus::Completed => "Saved",
        TubeArchiveStatus::Failed => "Failed",
        _ => "Queued",
    }
}

pub(crate) fn section_error(message: String) -> impl IntoView {
    view! { <Callout tone="bad" title="Couldn't load this section" body=message /> }
}

#[component]
pub(crate) fn LibraryView() -> impl IntoView {
    let app = crate::app();
    let tube = tube();
    let playlists = RwSignal::new(None::<Result<Vec<TubePlaylistSummary>, String>>);
    let remote = RwSignal::new(None::<Result<Vec<TubeRemotePlaylistSummary>, String>>);
    let sub_summary = RwSignal::new(None::<Result<(usize, usize), String>>);
    let archive = RwSignal::new(None::<Result<Vec<TubeArchiveJob>, String>>);
    let creating = RwSignal::new(false);

    load_list(
        playlists,
        format!("{API}/playlists"),
        &["playlists", "items"],
    );
    load_list(
        remote,
        format!("{API}/remote-playlists"),
        &["playlists", "items"],
    );
    load_list(archive, format!("{API}/archive"), &["jobs", "items"]);
    spawn_local(async move {
        let result = api_get::<TubeSubscriptionSnapshot>(&format!("{API}/subscriptions/snapshot"))
            .await
            .map(|snap| (snap.total, snap.groups.len()))
            .map_err(|e| e.message);
        let _ = sub_summary.try_set(Some(result));
    });

    let remove_remote = Callback::new(move |playlist_id: String| {
        remote.update(|r| {
            if let Some(Ok(list)) = r {
                list.retain(|p| p.playlist_id != playlist_id);
            }
        });
        spawn_local(async move {
            let result = api_delete::<serde_json::Value>(&format!(
                "{API}/remote-playlists/{}",
                encode_uri_component(&playlist_id)
            ))
            .await;
            if let Err(err) = result {
                tube.toast("bad", format!("Couldn't remove it: {}", err.message));
                load_list(
                    remote,
                    format!("{API}/remote-playlists"),
                    &["playlists", "items"],
                );
            }
        });
    });

    let channels_href = TubeView::Subscriptions.to_href();

    view! {
        <header class="af-v2-page-head">
            <div class="af-v2-page-head-copy">
                <h1 class="af-v2-page-title">"Playlists & library"</h1>
                <p class="af-v2-lede">"Your playlists, saved YouTube playlists and videos saved to Jellyfin."</p>
            </div>
            <div class="af-v2-toolbar">
                <button
                    type="button"
                    class="af-v2-btn-primary"
                    on:click=move |_| creating.set(true)
                >
                    <Icon name=IconName::Plus />
                    "New playlist"
                </button>
            </div>
        </header>

        <section class="mh-tube-lib-section" aria-labelledby="mh-tube-lib-subs-link">
            <div class="af-v2-panel af-v2-panel--pad mh-tube-lib-subs-card">
                <div class="mh-tube-settings-head">
                    <h2 id="mh-tube-lib-subs-link" class="af-v2-section-title">
                        "Subscriptions & channel groups"
                    </h2>
                    <p class="af-v2-hint">
                        {move || match sub_summary.get() {
                            None => "View all subscribed channels, organize groups or bulk-unsubscribe.".to_string(),
                            Some(Err(_)) => "Open the channels manager to view and organize your subscriptions.".to_string(),
                            Some(Ok((0, 0))) => "No subscribed channels yet.".to_string(),
                            Some(Ok((channels, groups))) => {
                                let fmt_n = |n: usize| {
                                    let raw = n.to_string();
                                    let len = raw.len();
                                    if len <= 3 {
                                        return raw;
                                    }
                                    let mut out = String::with_capacity(len + (len - 1) / 3);
                                    for (idx, ch) in raw.chars().enumerate() {
                                        if idx > 0 && (len - idx).is_multiple_of(3) {
                                            out.push(',');
                                        }
                                        out.push(ch);
                                    }
                                    out
                                };
                                let ch_label = if channels == 1 {
                                    "1 channel".to_string()
                                } else {
                                    format!("{} channels", fmt_n(channels))
                                };
                                if groups == 0 {
                                    ch_label
                                } else {
                                    let grp_label = if groups == 1 {
                                        "1 group".to_string()
                                    } else {
                                        format!("{} groups", fmt_n(groups))
                                    };
                                    format!("{ch_label} · {grp_label}")
                                }
                            }
                        }}
                    </p>
                </div>
                <a
                    class="af-v2-btn af-v2-btn--sm"
                    href=channels_href.clone()
                    on:click=go(app, channels_href)
                >
                    <Icon name=IconName::Layers class="af-icon--sm" />
                    "Manage"
                    <Icon name=IconName::ChevronRight class="af-icon--sm" />
                </a>
            </div>
        </section>

        <section class="mh-tube-lib-section" aria-labelledby="mh-tube-lib-playlists">
            <h2 id="mh-tube-lib-playlists" class="af-v2-section-title">
                "Your playlists"
            </h2>
            {move || match playlists.get() {
                None => grid_skeleton(3).into_any(),
                Some(Err(message)) => section_error(message).into_any(),
                Some(Ok(mut list)) => {
                    list.sort_by(|a, b| {
                        playlist_kind_rank(a.kind)
                            .cmp(&playlist_kind_rank(b.kind))
                            .then_with(|| b.updated_at.cmp(&a.updated_at))
                    });
                    view! {
                        <div class="mh-tube-grid">
                            {list
                                .into_iter()
                                .map(|p| local_playlist_card(app, p))
                                .collect_view()}
                        </div>
                    }
                        .into_any()
                }
            }}
        </section>

        <section class="mh-tube-lib-section" aria-labelledby="mh-tube-lib-saved">
            <h2 id="mh-tube-lib-saved" class="af-v2-section-title">
                "Saved from YouTube"
            </h2>
            {move || match remote.get() {
                None => grid_skeleton(2).into_any(),
                Some(Err(message)) => section_error(message).into_any(),
                Some(Ok(list)) if list.is_empty() => {
                    view! {
                        <p class="af-v2-hint">
                            "Open a YouTube playlist and choose “Save to library” to keep it here."
                        </p>
                    }
                        .into_any()
                }
                Some(Ok(list)) => {
                    view! {
                        <div class="mh-tube-grid">
                            {list
                                .into_iter()
                                .map(|p| {
                                    let id = p.playlist_id.clone();
                                    let on_remove = Callback::new(move |()| remove_remote.run(id.clone()));
                                    view! { <RemotePlaylistCard playlist=p on_remove=on_remove /> }
                                })
                                .collect_view()}
                        </div>
                    }
                        .into_any()
                }
            }}
        </section>

        <section class="mh-tube-lib-section" aria-labelledby="mh-tube-lib-archive">
            <h2 id="mh-tube-lib-archive" class="af-v2-section-title">
                "Saved to Jellyfin"
            </h2>
            {move || match archive.get() {
                None => view! { <p class="af-v2-hint">"Loading…"</p> }.into_any(),
                Some(Err(message)) => section_error(message).into_any(),
                Some(Ok(list)) if list.is_empty() => {
                    view! {
                        <div class="mh-tube-lib-empty">
                            <p class="af-v2-hint">
                                "Use “Save to Jellyfin” on a video to keep a copy in your media library."
                            </p>
                        </div>
                    }
                        .into_any()
                }
                Some(Ok(list)) => {
                    view! {
                        <ul class="mh-tube-list">
                            {list
                                .into_iter()
                                .map(|job| {
                                    let meta = meta_line([
                                        Some(job.channel_name.clone()),
                                        Some(fmt_relative_time(&job.updated_at)),
                                    ]);
                                    view! {
                                        <li class="mh-tube-card-body">
                                            <span class="mh-tube-card-title">{job.title.clone()}</span>
                                            <div class="mh-tube-card-meta">
                                                <span
                                                    class="af-v2-chip af-v2-chip--xs"
                                                    data-tone=archive_tone(job.status)
                                                >
                                                    {archive_label(job.status)}
                                                </span>
                                                {format!(" {meta}")}
                                            </div>
                                            {job
                                                .detail
                                                .clone()
                                                .filter(|d| !d.trim().is_empty())
                                                .map(|d| view! { <div class="af-v2-hint">{d}</div> })}
                                        </li>
                                    }
                                })
                                .collect_view()}
                        </ul>
                    }
                        .into_any()
                }
            }}
        </section>

        <Show when=move || creating.get()>
            <CreatePlaylistDialog
                on_close=Callback::new(move |_| creating.set(false))
                on_created=Callback::new(move |playlist: TubePlaylistSummary| {
                    creating.set(false);
                    playlists
                        .update(|p| {
                            if let Some(Ok(list)) = p {
                                list.push(playlist.clone());
                            }
                        });
                })
            />
        </Show>
    }
}

#[component]
pub(crate) fn GroupDialog(
    group: Option<TubeChannelGroup>,
    subs: Vec<TubeSubscriptionItem>,
    #[prop(optional)] initial_channel_ids: Option<Vec<String>>,
    on_close: Callback<()>,
    on_saved: Callback<TubeChannelGroup>,
) -> impl IntoView {
    let tube = tube();
    let editing_id = group.as_ref().map(|g| g.id.clone());
    let heading = if group.is_some() {
        "Edit group"
    } else {
        "New channel group"
    };
    let name = RwSignal::new(group.as_ref().map(|g| g.name.clone()).unwrap_or_default());
    let initial_selected: BTreeSet<String> = match group.as_ref() {
        Some(g) => g.channel_ids.iter().cloned().collect(),
        None => initial_channel_ids
            .unwrap_or_default()
            .into_iter()
            .collect(),
    };
    let selected = RwSignal::new(initial_selected);
    let filter = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let mut sorted = subs;
    sorted.sort_by(|a, b| {
        a.display_name()
            .to_lowercase()
            .cmp(&b.display_name().to_lowercase())
            .then_with(|| a.channel_id.cmp(&b.channel_id))
    });
    let channels = StoredValue::new(sorted);

    let submit = move |ev: web_sys::SubmitEvent| {
        ev.prevent_default();
        let label = name.get_untracked().trim().to_string();
        if label.is_empty() {
            error.set(Some("Give the group a name.".to_string()));
            return;
        }
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        let req = TubeChannelGroupRequest {
            name: label,
            channel_ids: selected.get_untracked().into_iter().collect(),
        };
        let editing = editing_id.clone();
        spawn_local(async move {
            let result = match editing {
                Some(id) => {
                    api_put::<_, TubeChannelGroup>(
                        &format!("{API}/groups/{}", encode_uri_component(&id)),
                        &req,
                    )
                    .await
                }
                None => api_post::<_, TubeChannelGroup>(&format!("{API}/groups"), &req).await,
            };
            let _ = busy.try_set(false);
            match result {
                Ok(saved) => {
                    tube.toast("ok", format!("Saved {}", saved.name));
                    on_saved.run(saved);
                }
                Err(err) => {
                    let _ = error.try_set(Some(err.message));
                }
            }
        });
    };

    view! {
        <TubeDialog title=heading title_id="mh-tube-group-dialog-title" on_close=on_close>
            <form class="mh-drawer-form" on:submit=submit>
                <div class="mh-dialog-body">
                    <label class="af-v2-field">
                        <span class="af-v2-label">"Name"</span>
                        <input
                            class="af-v2-input"
                            type="text"
                            maxlength=TUBE_MAX_GROUP_NAME_CHARS.to_string()
                            prop:value=move || name.get()
                            on:input=move |ev| {
                                name.set(event_target_value(&ev));
                                error.set(None);
                            }
                        />
                    </label>
                    <label class="af-v2-field">
                        <span class="af-v2-label">
                            {move || format!("Channels ({} selected)", selected.with(BTreeSet::len))}
                        </span>
                        <input
                            class="af-v2-input"
                            type="search"
                            placeholder="Filter channels"
                            prop:value=move || filter.get()
                            on:input=move |ev| filter.set(event_target_value(&ev))
                        />
                    </label>
                    <div class="mh-tube-chapters" role="group" aria-label="Channels">
                        {move || {
                            let needle = filter.get().trim().to_lowercase();
                            channels
                                .with_value(|list| {
                                    list.iter()
                                        .filter(|c| {
                                            needle.is_empty()
                                                || c.display_name().to_lowercase().contains(&needle)
                                                || c.handle
                                                    .as_deref()
                                                    .is_some_and(|h| h.to_lowercase().contains(&needle))
                                                || c.channel_id.to_lowercase().contains(&needle)
                                        })
                                        .map(|c| {
                                            let id = c.channel_id.clone();
                                            let toggle_id = c.channel_id.clone();
                                            let label = c.display_name().to_string();
                                            view! {
                                                <label class="mh-menu-item">
                                                    <input
                                                        type="checkbox"
                                                        class="mh-tube-subs-check"
                                                        prop:checked=move || selected.with(|s| s.contains(&id))
                                                        on:change=move |_| {
                                                            selected
                                                                .update(|s| {
                                                                    if !s.remove(&toggle_id) {
                                                                        s.insert(toggle_id.clone());
                                                                    }
                                                                })
                                                        }
                                                    />
                                                    <span>{label}</span>
                                                </label>
                                            }
                                        })
                                        .collect_view()
                                })
                        }}
                    </div>
                    {move || error.get().map(|e| view! { <p class="af-v2-hint" role="alert">{e}</p> })}
                </div>
                <div class="mh-dialog-foot">
                    <button type="button" class="af-v2-btn af-v2-btn--sm" on:click=move |_| on_close.run(())>
                        "Cancel"
                    </button>
                    <button
                        type="submit"
                        class="af-v2-btn af-v2-btn--sm af-v2-btn-primary"
                        disabled=move || busy.get()
                    >
                        "Save group"
                    </button>
                </div>
            </form>
        </TubeDialog>
    }
}

// ---------------------------------------------------------------------------
// Settings & filters
// ---------------------------------------------------------------------------

fn settings_panel(
    id: &'static str,
    title: &'static str,
    hint: &'static str,
    body: impl IntoView,
) -> impl IntoView {
    view! {
        <section class="af-v2-panel af-v2-panel--pad mh-tube-settings-card" aria-labelledby=id>
            <div class="mh-tube-settings-head">
                <h2 id=id class="af-v2-section-title">
                    {title}
                </h2>
                {(!hint.is_empty()).then(|| view! { <p class="af-v2-hint">{hint}</p> })}
            </div>
            {body}
        </section>
    }
}

#[component]
pub(crate) fn SettingsView() -> impl IntoView {
    let tube = tube();
    view! {
        <header class="af-v2-page-head">
            <div class="af-v2-page-head-copy">
                <h1 class="af-v2-page-title">"Settings & filters"</h1>
                <p class="af-v2-lede">
                    "These follow you to every device, except the “This device” section."
                </p>
            </div>
        </header>
        <Show
            when=move || tube.prefs_loaded.get()
            fallback=move || {
                view! {
                    <div class="af-v2-toolbar" role="status">
                        <span class="af-v2-hint">"Loading your settings…"</span>
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--xs"
                            on:click=move |_| tube.ensure_prefs_loaded()
                        >
                            "Retry"
                        </button>
                    </div>
                }
            }
        >
            <div class="mh-tube-settings-grid">
                <PlaybackSettings />
                <RecommendationSettings />
                <DeviceSettings />
                <SponsorBlockSettings />
                <FilterSettings />
                <DisplaySettings />
                <ImportExportSettings />
            </div>
        </Show>
    }
}

fn taste_text(status: TubeTasteStatus) -> String {
    let videos = |n: usize| match n {
        1 => "1 video".to_string(),
        n => format!("{} videos", format_thousands(n)),
    };
    match status.stage {
        TubeTasteStage::Off => "Nothing is recorded or used.".to_string(),
        TubeTasteStage::Paused => {
            "Watch history is paused, so what you watch isn't being learned from.".to_string()
        }
        TubeTasteStage::Starting if status.examples == 0 => "Nothing learned yet.".to_string(),
        TubeTasteStage::Starting => {
            format!("Still learning, from {} so far.", videos(status.examples))
        }
        TubeTasteStage::Personal if status.up_next => format!(
            "Tuned to you from {}. Autoplay uses your picks too.",
            videos(status.examples)
        ),
        TubeTasteStage::Personal => {
            format!("Tuned to you from {}.", videos(status.examples))
        }
    }
}

#[component]
fn RecommendationSettings() -> impl IntoView {
    let tube = tube();
    let status = RwSignal::new(None::<TubeTasteStatus>);
    let asking = RwSignal::new(false);
    let busy = RwSignal::new(false);
    let revision = Memo::new(move |_| tube.prefs.with(|e| e.revision));
    Effect::new(move |_| {
        let current = revision.get();
        spawn_local(async move {
            let result = api_get::<TubeTasteStatus>(&format!("{API}/for-you/taste")).await;
            if revision.try_get_untracked() == Some(current) {
                let _ = status.try_set(result.ok());
            }
        });
    });
    let reset = Callback::new(move |()| {
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        spawn_local(async move {
            let result = api_delete::<TubeTasteStatus>(&format!("{API}/for-you/taste")).await;
            let _ = busy.try_set(false);
            match result {
                Ok(fresh) => {
                    let _ = asking.try_set(false);
                    let _ = status.try_set(Some(fresh));
                    let _ = tube.not_interested.try_update(HashSet::clear);
                    tube.toast("ok", "Recommendations reset");
                }
                Err(err) => tube.toast("bad", format!("Couldn't reset: {}", err.message)),
            }
        });
    });
    let body = view! {
        <div class="mh-pref-list">
            {pref_switch(
                tube,
                "Learn from what I watch",
                "Uses your history, likes, and suggestions you open, skip or hide.",
                |p| p.personalize,
                |p, v| p.personalize = v,
            )}
        </div>
        <p class="af-v2-hint">
            "While this is on, videos that at least three people here finish can appear in “Popular on this server”, without names."
        </p>
        <div class="af-v2-toolbar">
            <button type="button" class="af-v2-btn af-v2-btn--sm" on:click=move |_| asking.set(true)>
                "Reset recommendations"
            </button>
            <span class="af-v2-hint" role="status">
                {move || status.get().map(taste_text)}
            </span>
        </div>
        <Show when=move || asking.get()>
            <ConfirmDialog
                title="Reset your recommendations?"
                title_id="mh-tube-reset-taste"
                body="McHub forgets what it has learned about you, including videos you marked “Not interested”. Your history, likes and channels stay."
                confirm_label="Reset"
                busy=busy
                on_confirm=reset
                on_close=Callback::new(move |()| asking.set(false))
            />
        </Show>
    };
    settings_panel(
        "mh-tube-set-taste",
        "Recommendations",
        "For “For you” and autoplay. McHub never shows anyone else what it learns about you.",
        body,
    )
}

#[component]
fn PlaybackSettings() -> impl IntoView {
    let tube = tube();
    let quality = Memo::new(move |_| {
        tube.prefs.with(|e| match e.prefs.quality {
            TubeQualityPref::MaxHeight(h) => h,
            _ => 0,
        })
    });
    let codec = Memo::new(move |_| tube.prefs.with(|e| e.prefs.codec));
    const CODECS: [(TubeCodecPref, &str, &str); 4] = [
        (TubeCodecPref::Auto, "auto", "Automatic"),
        (TubeCodecPref::H264, "h264", "H.264 (most compatible)"),
        (TubeCodecPref::Vp9, "vp9", "VP9"),
        (TubeCodecPref::Av1, "av1", "AV1 (most efficient)"),
    ];
    let body = view! {
        <div class="mh-pref-list">
            {pref_switch(
                tube,
                "Autoplay",
                "Play your queue, then a related video.",
                |p| p.autoplay,
                |p, v| p.autoplay = v,
            )}
            {pref_switch(
                tube,
                "Resume where you left off",
                "",
                |p| p.resume_enabled,
                |p, v| p.resume_enabled = v,
            )}
            {pref_switch(
                tube,
                "Pause watch history",
                "New videos aren't added to your history.",
                |p| p.history_paused,
                |p, v| p.history_paused = v,
            )}
            {pref_switch(
                tube,
                "Captions on by default",
                "",
                |p| p.captions_enabled,
                |p, v| p.captions_enabled = v,
            )}
            {pref_switch(
                tube,
                "Allow auto-generated captions",
                "",
                |p| p.captions_allow_auto,
                |p, v| p.captions_allow_auto = v,
            )}
        </div>
        <label class="af-v2-field">
            <span class="af-v2-label">"Preferred quality"</span>
            <select
                class="af-v2-select"
                on:change=move |ev| {
                    let h = event_target_value(&ev).parse::<u16>().unwrap_or(0);
                    tube.update_prefs(|p| {
                        p.quality = if h == 0 { TubeQualityPref::Auto } else { TubeQualityPref::MaxHeight(h) };
                    });
                }
            >
                {QUALITY_HEIGHTS
                    .iter()
                    .map(|&h| {
                        view! {
                            <option value=h.to_string() prop:selected=move || quality.get() == h>
                                {quality_label(h)}
                            </option>
                        }
                    })
                    .collect_view()}
            </select>
        </label>
        <label class="af-v2-field">
            <span class="af-v2-label">"Video codec"</span>
            <select
                class="af-v2-select"
                on:change=move |ev| {
                    let value = event_target_value(&ev);
                    let next = CODECS
                        .iter()
                        .find(|(_, v, _)| *v == value)
                        .map(|(c, _, _)| *c)
                        .unwrap_or(TubeCodecPref::Auto);
                    tube.update_prefs(|p| p.codec = next);
                }
            >
                {CODECS
                    .iter()
                    .map(|&(c, value, label)| {
                        view! {
                            <option value=value prop:selected=move || codec.get() == c>
                                {label}
                            </option>
                        }
                    })
                    .collect_view()}
            </select>
        </label>
        <label class="af-v2-field">
            <span class="af-v2-label">"Audio language"</span>
            <input
                class="af-v2-input"
                type="text"
                maxlength="16"
                placeholder="English (default)"
                autocomplete="off"
                prop:value=move || tube.prefs.with(|e| e.prefs.audio_lang.clone().unwrap_or_default())
                on:change=move |ev| {
                    let lang = normalize_lang(&event_target_value(&ev));
                    tube.update_prefs(|p| p.audio_lang = lang);
                }
            />
            <span class="af-v2-hint">"A language code like en or es. Leave empty to default to English when available (otherwise the original audio)."</span>
        </label>
        <label class="af-v2-field">
            <span class="af-v2-label">"Caption language"</span>
            <input
                class="af-v2-input"
                type="text"
                maxlength="16"
                placeholder="Automatic"
                autocomplete="off"
                prop:value=move || tube.prefs.with(|e| e.prefs.captions_lang.clone().unwrap_or_default())
                on:change=move |ev| {
                    let lang = normalize_lang(&event_target_value(&ev));
                    tube.update_prefs(|p| p.captions_lang = lang);
                }
            />
        </label>
    };
    settings_panel(
        "mh-tube-set-playback",
        "Playback",
        "Default quality, codec, autoplay and captions across devices.",
        body,
    )
}

#[component]
fn DeviceSettings() -> impl IntoView {
    let tube = tube();
    let device = tube.device_prefs;
    let saver = Memo::new(move |_| device.with(|d| d.data_saver_max_height.unwrap_or(0)));
    let rate = Memo::new(move |_| device.with(|d| d.playback_rate));
    let large = Memo::new(move |_| device.with(|d| d.caption_size == "large"));
    let body = view! {
        <div class="mh-pref-list">
            <PrefSwitch
                title="Audio only"
                hint="Saves data: plays sound without video."
                checked=Signal::derive(move || device.with(|d| d.audio_only))
                on_toggle=Callback::new(move |v: bool| tube.set_audio_only(v))
            />
            <PrefSwitch
                title="Wide player"
                hint="Use the full width of the window on watch pages."
                checked=Signal::derive(move || device.with(|d| d.theater_mode))
                on_toggle=Callback::new(move |v: bool| tube.set_wide(v))
            />
        </div>
        <label class="af-v2-field">
            <span class="af-v2-label">"Data saver"</span>
            <select
                class="af-v2-select"
                on:change=move |ev| {
                    let h = event_target_value(&ev).parse::<u64>().ok();
                    tube.update_device_prefs(|d| d.data_saver_max_height = normalize_data_saver_height(h));
                }
            >
                <option value="0" prop:selected=move || saver.get() == 0>
                    "No limit"
                </option>
                {DATA_SAVER_HEIGHTS
                    .iter()
                    .map(|&h| {
                        view! {
                            <option value=h.to_string() prop:selected=move || saver.get() == h>
                                {format!("Up to {h}p")}
                            </option>
                        }
                    })
                    .collect_view()}
            </select>
        </label>
        <label class="af-v2-field">
            <span class="af-v2-label">"Playback speed"</span>
            <select
                class="af-v2-select"
                on:change=move |ev| {
                    if let Ok(r) = event_target_value(&ev).parse::<f64>() {
                        tube.set_rate(r);
                    }
                }
            >
                {PLAYBACK_RATES
                    .iter()
                    .map(|&r| {
                        let label = if (r - 1.0).abs() < f64::EPSILON { "Normal".to_string() } else { format!("{r}×") };
                        view! {
                            <option value=r.to_string() prop:selected=move || (rate.get() - r).abs() < 0.001>
                                {label}
                            </option>
                        }
                    })
                    .collect_view()}
            </select>
        </label>
        <div class="af-v2-field">
            <span class="af-v2-label">"Caption size"</span>
            <div class="af-v2-seg" role="group" aria-label="Caption size">
                <button
                    type="button"
                    class="af-v2-seg-btn"
                    class:af-v2-seg-btn--active=move || !large.get()
                    aria-pressed=move || (!large.get()).to_string()
                    on:click=move |_| tube.update_device_prefs(|d| d.caption_size = "normal".to_string())
                >
                    "Normal"
                </button>
                <button
                    type="button"
                    class="af-v2-seg-btn"
                    class:af-v2-seg-btn--active=move || large.get()
                    aria-pressed=move || large.get().to_string()
                    on:click=move |_| tube.update_device_prefs(|d| d.caption_size = "large".to_string())
                >
                    "Large"
                </button>
            </div>
        </div>
    };
    settings_panel(
        "mh-tube-set-device",
        "This device",
        "Kept on this device only.",
        body,
    )
}

#[component]
fn SponsorBlockSettings() -> impl IntoView {
    let tube = tube();
    let enabled = Memo::new(move |_| tube.prefs.with(|e| e.prefs.sponsorblock.enabled));
    let min_secs = Memo::new(move |_| tube.prefs.with(|e| e.prefs.sponsorblock.min_segment_secs));
    let body = view! {
        <div class="mh-pref-list">
            {pref_switch(
                tube,
                "Use SponsorBlock",
                "Community-submitted segments: sponsors, intros, reminders and more.",
                |p| p.sponsorblock.enabled,
                |p, v| p.sponsorblock.enabled = v,
            )}
            {pref_switch(
                tube,
                "Offer “Undo” after a skip",
                "",
                |p| p.sponsorblock.undo_toast,
                |p, v| p.sponsorblock.undo_toast = v,
            )}
        </div>
        {SPONSORBLOCK_CATEGORIES
            .iter()
            .map(|&category| {
                let current = Memo::new(move |_| {
                    tube.prefs
                        .with(|e| {
                            let action = e
                                .prefs
                                .sponsorblock
                                .categories
                                .get(category)
                                .copied()
                                .unwrap_or(SponsorAction::Off);
                            sb_action_selected(category, action)
                        })
                });
                view! {
                    <label class="af-v2-field">
                        <span class="af-v2-label mh-tube-sb-label">
                            <span class="mh-tube-sb-swatch" data-sb-cat=category aria-hidden="true"></span>
                            <span>{category_label(category)}</span>
                        </span>
                        <select
                            class="af-v2-select"
                            disabled=move || !enabled.get()
                            on:change=move |ev| {
                                let action = parse_sb_action(&event_target_value(&ev));
                                tube.update_prefs(|p| {
                                    p.sponsorblock.categories.insert(category.to_string(), action);
                                });
                            }
                        >
                            {sb_action_options(category)
                                .iter()
                                .map(|&(action, label)| {
                                    view! {
                                        <option
                                            value=sb_action_value(action)
                                            prop:selected=move || current.get() == action
                                        >
                                            {label}
                                        </option>
                                    }
                                })
                                .collect_view()}
                        </select>
                    </label>
                }
            })
            .collect_view()}
        <label class="af-v2-field">
            <span class="af-v2-label">"Ignore segments shorter than (seconds)"</span>
            <input
                class="af-v2-input"
                type="number"
                min="0"
                max="30"
                step="0.5"
                inputmode="decimal"
                disabled=move || !enabled.get()
                prop:value=move || min_secs.get().to_string()
                on:change=move |ev| {
                    let v = event_target_value(&ev).trim().parse::<f64>().unwrap_or(0.0);
                    let v = if v.is_finite() { v.clamp(0.0, 30.0) } else { 0.0 };
                    tube.update_prefs(|p| p.sponsorblock.min_segment_secs = v);
                }
            />
        </label>
    };
    settings_panel(
        "mh-tube-set-sponsorblock",
        "SponsorBlock",
        "Choose what happens for each kind of segment.",
        body,
    )
}

/// A synced newline-separated filter list.
#[derive(Clone, Copy)]
struct ListField {
    id: &'static str,
    label: &'static str,
    hint: &'static str,
    max_items: usize,
    max_chars: usize,
    get: fn(&TubePrefs) -> &Vec<String>,
    set: fn(&mut TubePrefs, Vec<String>),
}

fn list_textarea(tube: TubeUiContext, field: ListField) -> impl IntoView {
    let ListField {
        id,
        label,
        hint,
        max_items,
        max_chars,
        get,
        set,
    } = field;
    let count = Memo::new(move |_| tube.prefs.with(|e| get(&e.prefs).len()));
    view! {
        <div class="af-v2-field">
            <label class="af-v2-label" for=id>
                {label}
            </label>
            <textarea
                id=id
                class="af-v2-textarea"
                rows="4"
                spellcheck="false"
                prop:value=move || tube.prefs.with(|e| get(&e.prefs).join("\n"))
                on:change=move |ev| {
                    let lines = parse_lines(&event_target_value(&ev), max_items, max_chars);
                    tube.update_prefs(|p| set(p, lines));
                }
            ></textarea>
            <span class="af-v2-hint">{move || format!("{hint} {} of {max_items} used.", count.get())}</span>
        </div>
    }
}

#[component]
fn FilterSettings() -> impl IntoView {
    let tube = tube();
    let watched = Memo::new(move |_| tube.prefs.with(|e| e.prefs.filters.watched));
    const WATCHED: [(TubeWatchedMode, &str); 3] = [
        (TubeWatchedMode::Show, "Show"),
        (TubeWatchedMode::Dim, "Dim"),
        (TubeWatchedMode::Hide, "Hide"),
    ];
    let body = view! {
        <div class="mh-pref-list">
            {pref_switch(tube, "Hide Shorts", "", |p| p.filters.hide_shorts, |p, v| p.filters.hide_shorts = v)}
            {pref_switch(tube, "Hide live streams", "", |p| p.filters.hide_live, |p, v| p.filters.hide_live = v)}
            {pref_switch(
                tube,
                "Hide upcoming premieres",
                "",
                |p| p.filters.hide_upcoming,
                |p, v| p.filters.hide_upcoming = v,
            )}
            {pref_switch(
                tube,
                "Hide members-only videos",
                "",
                |p| p.filters.hide_members_only,
                |p, v| p.filters.hide_members_only = v,
            )}
        </div>
        <div class="af-v2-field">
            <span class="af-v2-label">"Videos you've watched"</span>
            <div class="af-v2-seg" role="group" aria-label="Videos you've watched">
                {WATCHED
                    .iter()
                    .map(|&(mode, label)| {
                        view! {
                            <button
                                type="button"
                                class="af-v2-seg-btn"
                                class:af-v2-seg-btn--active=move || watched.get() == mode
                                aria-pressed=move || (watched.get() == mode).to_string()
                                on:click=move |_| tube.update_prefs(|p| p.filters.watched = mode)
                            >
                                {label}
                            </button>
                        }
                    })
                    .collect_view()}
            </div>
        </div>
        <label class="af-v2-field">
            <span class="af-v2-label">"Shortest video (minutes)"</span>
            <input
                class="af-v2-input"
                type="number"
                min="0"
                step="1"
                inputmode="numeric"
                placeholder="Any length"
                prop:value=move || {
                    tube.prefs.with(|e| e.prefs.filters.min_secs.map(|s| (s / 60).to_string()).unwrap_or_default())
                }
                on:change=move |ev| {
                    let v = parse_minutes(&event_target_value(&ev));
                    tube.update_prefs(|p| p.filters.min_secs = v);
                }
            />
        </label>
        <label class="af-v2-field">
            <span class="af-v2-label">"Longest video (minutes)"</span>
            <input
                class="af-v2-input"
                type="number"
                min="0"
                step="1"
                inputmode="numeric"
                placeholder="Any length"
                prop:value=move || {
                    tube.prefs.with(|e| e.prefs.filters.max_secs.map(|s| (s / 60).to_string()).unwrap_or_default())
                }
                on:change=move |ev| {
                    let v = parse_minutes(&event_target_value(&ev));
                    tube.update_prefs(|p| p.filters.max_secs = v);
                }
            />
        </label>
        {list_textarea(
            tube,
            ListField {
                id: "mh-tube-filter-channels",
                label: "Hidden channels",
                hint: "One channel ID per line.",
                max_items: TUBE_MAX_BLOCKED_CHANNELS,
                max_chars: 64,
                get: |p| &p.filters.blocked_channels,
                set: |p, v| p.filters.blocked_channels = v,
            },
        )}
        {list_textarea(
            tube,
            ListField {
                id: "mh-tube-filter-keywords",
                label: "Hidden keywords",
                hint: "One word or phrase per line; matching titles are hidden.",
                max_items: TUBE_MAX_KEYWORD_FILTERS,
                max_chars: 100,
                get: |p| &p.filters.keywords,
                set: |p, v| p.filters.keywords = v,
            },
        )}
        {list_textarea(
            tube,
            ListField {
                id: "mh-tube-filter-regex",
                label: "Hidden title patterns",
                hint: "Advanced: one regular expression per line.",
                max_items: TUBE_MAX_REGEX_FILTERS,
                max_chars: TUBE_MAX_REGEX_CHARS,
                get: |p| &p.filters.regex,
                set: |p, v| p.filters.regex = v,
            },
        )}
    };
    settings_panel(
        "mh-tube-set-filters",
        "Filters",
        "Applied to your feed, search, channels and related videos.",
        body,
    )
}

#[component]
fn DisplaySettings() -> impl IntoView {
    let tube = tube();
    let layout = Memo::new(move |_| tube.prefs.with(|e| e.prefs.layout));
    let body = view! {
        <div class="mh-pref-list">
            {pref_switch(
                tube,
                "Better titles (DeArrow)",
                "Replace clickbait titles with community-written ones.",
                |p| p.dearrow.titles,
                |p, v| p.dearrow.titles = v,
            )}
            {pref_switch(
                tube,
                "Better thumbnails (DeArrow)",
                "",
                |p| p.dearrow.thumbnails,
                |p, v| p.dearrow.thumbnails = v,
            )}
            {pref_switch(
                tube,
                "Show estimated dislikes",
                "From Return YouTube Dislike.",
                |p| p.dearrow.return_dislikes,
                |p, v| p.dearrow.return_dislikes = v,
            )}
        </div>
        <div class="af-v2-field">
            <span class="af-v2-label">"Feed layout"</span>
            <div class="af-v2-seg" role="group" aria-label="Feed layout">
                <button
                    type="button"
                    class="af-v2-seg-btn"
                    class:af-v2-seg-btn--active=move || layout.get() != TubeLayoutMode::List
                    aria-pressed=move || (layout.get() != TubeLayoutMode::List).to_string()
                    on:click=move |_| tube.update_prefs(|p| p.layout = TubeLayoutMode::Grid)
                >
                    <Icon name=IconName::LayoutGrid />
                    "Grid"
                </button>
                <button
                    type="button"
                    class="af-v2-seg-btn"
                    class:af-v2-seg-btn--active=move || layout.get() == TubeLayoutMode::List
                    aria-pressed=move || (layout.get() == TubeLayoutMode::List).to_string()
                    on:click=move |_| tube.update_prefs(|p| p.layout = TubeLayoutMode::List)
                >
                    <Icon name=IconName::ListOrdered />
                    "List"
                </button>
            </div>
        </div>
    };
    settings_panel("mh-tube-set-display", "Titles & layout", "", body)
}

async fn run_history_import(
    tube: TubeUiContext,
    label: String,
    skipped: usize,
    entries: Vec<TubeImportHistoryEntry>,
) -> Result<TubeImportResult, String> {
    let mut total = TubeImportResult {
        imported: 0,
        skipped,
        total_count: 0,
    };
    let batches = chunk_history_batches(&entries, IMPORT_MAX_BATCH_ITEMS, IMPORT_MAX_BATCH_BYTES);
    let count = batches.len();
    let _ = tube
        .import_progress
        .try_set(Some((label.clone(), 0, count)));
    for (i, batch) in batches.into_iter().enumerate() {
        let result = api_post::<_, TubeImportResult>(&format!("{API}/import/history"), &batch)
            .await
            .map_err(|e| e.message)?;
        total.imported += result.imported;
        total.skipped += result.skipped;
        total.total_count = result.total_count;
        let _ = tube
            .import_progress
            .try_set(Some((label.clone(), i + 1, count)));
    }
    Ok(total)
}

/// Why a subscriptions file can't be reviewed, if it can't.
fn review_size_error(parsed: &TubeImportParsed) -> Option<String> {
    matches!(parsed.data, TubeImportData::Subscriptions(_))
        .then(|| parsed.len())
        .filter(|&n| n > TUBE_MAX_IMPORT_REVIEW_CHANNELS)
        .map(|n| {
            format!(
                "This file has {} channels. McHub can review {} at most.",
                format_thousands(n),
                format_thousands(TUBE_MAX_IMPORT_REVIEW_CHANNELS)
            )
        })
}

#[component]
fn ImportExportSettings() -> impl IntoView {
    let app = crate::app();
    let tube = tube();
    let parsed = StoredValue::new(None::<TubeImportParsed>);
    let summary = RwSignal::new(None::<String>);
    let error = RwSignal::new(None::<String>);
    let reading = RwSignal::new(false);
    // Set while a subscriptions list is on its way to the server for review.
    let sending = RwSignal::new(false);
    // Drives the button label; the parsed file itself is not reactive.
    let for_review = RwSignal::new(false);
    let input_ref = NodeRef::<leptos::html::Input>::new();
    let running = Memo::new(move |_| tube.import_progress.with(Option::is_some));

    let reset_input = move || {
        if let Some(input) = input_ref.get_untracked() {
            input.set_value("");
        }
    };

    let on_file = move |ev: web_sys::Event| {
        let Some(input) = ev
            .target()
            .and_then(|t| t.dyn_into::<web_sys::HtmlInputElement>().ok())
        else {
            return;
        };
        let Some(file) = input.files().and_then(|files| files.get(0)) else {
            return;
        };
        error.set(None);
        summary.set(None);
        parsed.set_value(None);
        if file.size() > MAX_IMPORT_FILE_BYTES {
            error.set(Some("That file is too large (64 MB at most).".to_string()));
            input.set_value("");
            return;
        }
        reading.set(true);
        let name = file.name();
        spawn_local(async move {
            let text = JsFuture::from(file.text())
                .await
                .ok()
                .and_then(|v| v.as_string());
            let _ = reading.try_set(false);
            let Some(text) = text else {
                let _ = error.try_set(Some(format!("Couldn't read {name}.")));
                return;
            };
            match parse_import(&text) {
                Ok(result) => {
                    if let Some(message) = review_size_error(&result) {
                        let _ = error.try_set(Some(message));
                        return;
                    }
                    let _ =
                        for_review.try_set(matches!(result.data, TubeImportData::Subscriptions(_)));
                    let _ = summary.try_set(Some(import_summary(&result)));
                    let _ = parsed.try_set_value(Some(result));
                }
                Err(err) => {
                    let _ = error.try_set(Some(err.to_string()));
                }
            }
        });
    };

    let start_import = move |_| {
        if running.get_untracked() || sending.get_untracked() {
            return;
        }
        let Some(data) = parsed.try_update_value(Option::take).flatten() else {
            return;
        };
        let text = summary.get_untracked();
        summary.set(None);
        error.set(None);
        let label = data.format.label().to_string();
        match data.data {
            TubeImportData::Subscriptions(ref channels) => {
                let request = TubeImportReviewCreateRequest {
                    channels: channels.clone(),
                };
                sending.set(true);
                spawn_local(async move {
                    let result =
                        api_put::<_, TubeImportReview>(&format!("{API}/import/review"), &request)
                            .await;
                    let _ = sending.try_set(false);
                    match result {
                        Ok(_) => {
                            // Only follow if the user is still on this page.
                            if summary.try_get_untracked().is_some() {
                                app.navigate(&TubeView::ImportReview.to_href());
                            }
                        }
                        Err(err) => {
                            let _ = error.try_set(Some(err.message));
                            let _ = parsed.try_set_value(Some(data));
                            let _ = summary.try_set(text);
                        }
                    }
                });
            }
            TubeImportData::History(entries) => {
                spawn_local(async move {
                    let result = run_history_import(tube, label, data.skipped, entries).await;
                    let _ = tube.import_progress.try_set(None);
                    match result {
                        Ok(total) => tube.toast(
                            "ok",
                            if total.skipped > 0 {
                                format!("Imported {} ({} skipped)", total.imported, total.skipped)
                            } else {
                                format!("Imported {}", total.imported)
                            },
                        ),
                        Err(message) => {
                            let _ = error.try_set(Some(format!("The import stopped: {message}")));
                        }
                    }
                    reset_input();
                });
            }
        }
    };

    let cancel = move |_| {
        parsed.set_value(None);
        summary.set(None);
        reset_input();
    };

    let body = view! {
        <PendingImportNotice replace_hint=true />
        <label class="mh-tube-import-drop">
            <Icon name=IconName::ArrowUp />
            <span>{move || if reading.get() { "Reading the file…" } else { "Choose a file to import" }}</span>
            <span class="af-v2-hint">
                "Google Takeout subscriptions.csv or watch-history.json, or a NewPipe or Piped export. The file is read on this device. You choose which channels to keep before anything is subscribed."
            </span>
            <input
                node_ref=input_ref
                class="af-sr-only"
                type="file"
                accept=".csv,.json,text/csv,application/json"
                disabled=move || running.get() || reading.get() || sending.get()
                on:change=on_file
            />
        </label>
        {move || error.get().map(|e| view! { <Callout tone="bad" title="Import problem" body=e /> })}
        {move || {
            summary
                .get()
                .map(|text| {
                    view! {
                        <div class="af-v2-toolbar">
                            <span class="af-v2-hint">{text}</span>
                            <button
                                type="button"
                                class="af-v2-btn af-v2-btn--sm af-v2-btn-primary"
                                on:click=start_import
                            >
                                {move || {
                                    if for_review.get() { "Review channels" } else { "Import" }
                                }}
                            </button>
                            <button type="button" class="af-v2-btn af-v2-btn--sm" on:click=cancel>
                                "Cancel"
                            </button>
                        </div>
                    }
                })
        }}
        <Show when=move || sending.get()>
            <p class="af-v2-hint" role="status">"Sending the list…"</p>
        </Show>
        {move || {
            tube.import_progress
                .get()
                .map(|(label, done, total)| {
                    view! {
                        <div role="status" aria-live="polite">
                            <p class="af-v2-hint">
                                {format!("Importing {label}: batch {done} of {total}")}
                            </p>
                            <progress max=total.max(1).to_string() value=done.to_string()></progress>
                        </div>
                    }
                })
        }}
        <div class="af-v2-toolbar">
            <a
                class="af-v2-btn af-v2-btn--sm"
                href="/api/hub/tube/export"
                download="mchub-youtube-export.json"
            >
                <Icon name=IconName::Download class="af-icon--sm" />
                "Export as JSON"
            </a>
            <a
                class="af-v2-btn af-v2-btn--sm"
                href=TubeView::Subscriptions.to_href()
                on:click=go(app, TubeView::Subscriptions.to_href())
            >
                <Icon name=IconName::Layers class="af-icon--sm" />
                "Manage subscriptions"
            </a>
        </div>
        <p class="af-v2-hint">"Exports include subscriptions, groups, playlists, history and settings."</p>
    };
    settings_panel(
        "mh-tube-set-import",
        "Import & export",
        "Bring your subscriptions and history from YouTube, NewPipe or Piped.",
        body,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_playlist_ids_are_uuids() {
        assert!(is_local_playlist_id("3f2504e0-4f89-41d3-9a0c-0305e82c3301"));
        assert!(!is_local_playlist_id("PLrAXtmErZgOeiKm4sgNOknGvNjby9efdf"));
        assert!(!is_local_playlist_id(
            "3f2504e0x4f89-41d3-9a0c-0305e82c3301"
        ));
        assert!(!is_local_playlist_id(""));
    }

    #[test]
    fn the_page_is_shown_with_whatever_watch_answered() {
        let mut watch = TubeWatchResponse {
            partial: true,
            ..TubeWatchResponse::default()
        };
        assert_eq!(page_state(false, None), PageState::Pending);
        assert_eq!(page_state(true, None), PageState::Pending);
        assert_eq!(page_state(false, Some(&watch)), PageState::Pending);
        assert_eq!(page_state(true, Some(&watch)), PageState::Short);
        watch.partial = false;
        assert_eq!(page_state(true, Some(&watch)), PageState::Complete);
    }

    #[test]
    fn only_youtubes_own_thumbnails_have_a_larger_size() {
        assert_eq!(
            thumb_srcset("/api/hub/tube/img/vi/mcdAurora01?sig=abc").as_deref(),
            Some(
                "/api/hub/tube/img/vi/mcdAurora01?sig=abc 320w, \
                 /api/hub/tube/img/vi/mcdAurora01?sig=abc&q=sd 640w"
            )
        );
        assert_eq!(thumb_srcset("/api/hub/tube/img/remote/x?sig=abc"), None);
        assert_eq!(thumb_srcset(""), None);
    }

    #[test]
    fn query_paths_skip_empty_values_and_encode() {
        assert_eq!(
            query_path(
                "/api/x",
                &[("q", Some("a b")), ("cursor", None), ("f", Some(""))]
            ),
            "/api/x?q=a%20b"
        );
        assert_eq!(
            query_path("/api/x", &[("a", Some("1")), ("b", Some("2"))]),
            "/api/x?a=1&b=2"
        );
        assert_eq!(query_path("/api/x", &[]), "/api/x");
    }

    #[test]
    fn meta_lines_join_non_empty_parts() {
        assert_eq!(
            meta_line([
                Some("1K views".into()),
                None,
                Some(" ".into()),
                Some("2 days ago".into())
            ]),
            "1K views · 2 days ago"
        );
        assert_eq!(meta_line([None, None]), "");
        assert_eq!(views_text(Some(1)).as_deref(), Some("1 view"));
        assert_eq!(views_text(Some(1_500)).as_deref(), Some("1.5K views"));
        assert_eq!(video_count_text(1), "1 video");
    }

    #[test]
    fn long_descriptions_get_a_preview() {
        assert_eq!(description_preview("short"), None);
        let many = "a\nb\nc\nd\ne\nf";
        assert_eq!(description_preview(many).as_deref(), Some("a\nb\nc\nd…"));
        let long = "x".repeat(DESCRIPTION_PREVIEW_CHARS + 10);
        let preview = description_preview(&long).unwrap();
        assert_eq!(preview.chars().count(), DESCRIPTION_PREVIEW_CHARS + 1);
    }

    #[test]
    fn filter_lines_are_trimmed_deduped_and_capped() {
        let lines = parse_lines("  foo \n\nFoo\nbar\n", 10, 10);
        assert_eq!(lines, vec!["foo".to_string(), "bar".to_string()]);
        assert_eq!(parse_lines("a\nb\nc", 2, 10).len(), 2);
        assert!(parse_lines("waytoolongvalue", 5, 4).is_empty());
    }

    #[test]
    fn minutes_and_languages_are_normalized() {
        assert_eq!(parse_minutes("2"), Some(120));
        assert_eq!(parse_minutes("0"), None);
        assert_eq!(parse_minutes(""), None);
        assert_eq!(parse_minutes("abc"), None);
        assert_eq!(normalize_lang(" en-US "), Some("en-US".to_string()));
        assert_eq!(normalize_lang("  "), None);
    }

    #[test]
    fn sponsorblock_actions_round_trip() {
        for action in [
            SponsorAction::AutoSkip,
            SponsorAction::ManualPrompt,
            SponsorAction::Mute,
            SponsorAction::ShowOnly,
            SponsorAction::Off,
        ] {
            assert_eq!(parse_sb_action(sb_action_value(action)), action);
        }
        assert_eq!(sb_action_options("sponsor").len(), 5);
        assert_eq!(sb_action_options("poi_highlight").len(), 2);
        assert_eq!(
            sb_action_selected("poi_highlight", SponsorAction::ManualPrompt),
            SponsorAction::ShowOnly
        );
        assert_eq!(
            sb_action_selected("sponsor", SponsorAction::Unknown),
            SponsorAction::ShowOnly
        );
    }

    #[test]
    fn feed_health_chip_reports_the_worst_state() {
        let mut health = TubeFeedHealth {
            source: "rss".into(),
            rss_breaker_open: false,
            stale_channels: 0,
            total_channels: 12,
            last_poll_at: None,
        };
        assert_eq!(feed_health_chip(&health).0, "ok");
        health.stale_channels = 3;
        let (tone, label) = feed_health_chip(&health);
        assert_eq!(tone, "warn");
        assert!(label.contains("3 of 12"));
        health.rss_breaker_open = true;
        assert_eq!(feed_health_chip(&health).0, "bad");
    }

    #[test]
    fn search_item_keys_are_namespaced() {
        let video = TubeSearchItem::Video(TubeVideoSummary {
            video_id: "dQw4w9WgXcQ".into(),
            ..TubeVideoSummary::default()
        });
        assert_eq!(search_item_key(&video), "v:dQw4w9WgXcQ");
        assert_eq!(channel_tab_label("streams"), "Live");
        assert_eq!(quality_label(0), "Automatic");
        assert_eq!(quality_label(720), "720p");
    }
}
